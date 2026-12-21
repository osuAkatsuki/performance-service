use crate::context::Context;
use redis::AsyncCommands;
use std::net::{IpAddr, Ipv6Addr};
use std::ops::DerefMut;

// The website, the game server, the score server and the admin panel use the same counts, so that nobody can go on
// guessing in another place. The keys, the fingerprints and the limits have to match.
const LIMIT_PER_ADDRESS: u64 = 20;
const LIMIT_PER_ACCOUNT: u64 = 10;
const LIMIT_PER_KNOWN_ADDRESS: u64 = 100;
const WINDOW_SECS: i64 = 60 * 60;

/// Counts as a wrong password until [`Attempt::undo`] is called. Counting only after checking the password would let
/// many guesses through at the same moment.
pub struct Attempt {
    fingerprint: String,
    added_to: Vec<String>,
}

impl Attempt {
    /// Adds the password to a key. Returns how many there are, and whether it wasn't there yet.
    async fn count(&mut self, context: &Context, key: String) -> anyhow::Result<(u64, bool)> {
        let mut redis = context.redis.get_multiplexed_async_connection().await?;
        let (is_new, count): (bool, u64) = redis::pipe()
            .atomic()
            .sadd(&key, &self.fingerprint)
            .cmd("EXPIRE")
            .arg(&key)
            .arg(WINDOW_SECS)
            .arg("NX")
            .ignore()
            .scard(&key)
            .query_async(&mut redis)
            .await?;
        if is_new {
            self.added_to.push(key);
        }
        Ok((count, is_new))
    }

    /// Has to be called if the password was right.
    pub async fn undo(&self, context: &Context) -> anyhow::Result<()> {
        let mut redis = context.redis.get_multiplexed_async_connection().await?;
        for key in &self.added_to {
            let _: () = redis.srem(key, &self.fingerprint).await?;
        }
        Ok(())
    }
}

/// Has to be called before checking a password, and gives `None` if it may not be checked. It counts the password once
/// for the address and once for the account, however often it's tried.
///
/// Over the limits, only addresses that the account was used from before can go on. So nobody can lock players out by
/// guessing wrong on purpose.
pub async fn begin_attempt(
    context: &Context,
    ip_addr: IpAddr,
    user_id: Option<i32>,
    username_safe: &str,
    password_md5: &str,
) -> anyhow::Result<Option<Attempt>> {
    let account = account_name(user_id, username_safe);
    let mut attempt = Attempt {
        fingerprint: make_fingerprint(&account, password_md5),
        added_to: vec![],
    };

    // The account comes second, so that a refused address never touches its count.
    let address_key = format!("akatsuki:wrong_passwords:address:{}", network(ip_addr));
    let (from_address, is_new) = attempt.count(context, address_key).await?;
    let mut may_go_on = !is_full(from_address, LIMIT_PER_ADDRESS, is_new)
        || (from_address <= LIMIT_PER_KNOWN_ADDRESS
            && is_known_address(context, user_id, ip_addr).await?);
    if may_go_on {
        let account_key = format!("akatsuki:wrong_passwords:account:{account}");
        let (for_account, is_new) = attempt.count(context, account_key).await?;
        may_go_on = !is_full(for_account, LIMIT_PER_ACCOUNT, is_new)
            || is_known_address(context, user_id, ip_addr).await?;
    }
    if may_go_on {
        return Ok(Some(attempt));
    }

    attempt.undo(context).await?;
    log::warn!("Refused a password for {account} after too many wrong ones");
    Ok(None)
}

async fn is_known_address(
    context: &Context,
    user_id: Option<i32>,
    ip_addr: IpAddr,
) -> anyhow::Result<bool> {
    let Some(user_id) = user_id else {
        return Ok(false);
    };
    let known: Vec<String> = sqlx::query_scalar("SELECT ip FROM ip_user WHERE userid = ?")
        .bind(user_id)
        .fetch_all(context.database.get().await?.deref_mut())
        .await?;
    Ok(known
        .iter()
        .filter_map(|known| known.parse().ok())
        .any(|known| network(known) == network(ip_addr)))
}

/// Whether an attempt goes over a limit. Once the limit is reached, every password that isn't counted yet goes over it,
/// and so does every one that is: otherwise the answer would tell which passwords somebody tried.
fn is_full(count: u64, limit: u64, is_new: bool) -> bool {
    count > limit || (count == limit && !is_new)
}

/// Names without an account are counted too, so that it can't be seen which ones exist.
fn account_name(user_id: Option<i32>, username_safe: &str) -> String {
    user_id.map_or_else(
        || format!("unknown:{}", short_md5(username_safe)),
        |user_id| user_id.to_string(),
    )
}

fn make_fingerprint(account: &str, password_md5: &str) -> String {
    short_md5(&format!("{account}:{password_md5}"))
}

/// Long enough that nobody can choose guesses that count as one.
fn short_md5(value: &str) -> String {
    format!("{:x}", md5::compute(value))[..16].to_owned()
}

/// An IPv6 network counts as one address, because one customer gets all of it.
fn network(ip_addr: IpAddr) -> String {
    match ip_addr.to_canonical() {
        IpAddr::V4(ip) => ip.to_string(),
        IpAddr::V6(ip) => {
            let [a, b, c, d, ..] = ip.segments();
            format!("{}/64", Ipv6Addr::new(a, b, c, d, 0, 0, 0, 0))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The website, the game server and the score server have the same test with the same values.
    #[test]
    fn matches_the_other_services() {
        for (ip_addr, expected) in [
            ("1.2.3.4", "1.2.3.4"),
            ("::ffff:1.2.3.4", "1.2.3.4"),
            ("2001:db8:1:2:3:4:5:6", "2001:db8:1:2::/64"),
            ("2001:db8:0:0:ffff::abc", "2001:db8::/64"),
        ] {
            assert_eq!(network(ip_addr.parse().unwrap()), expected);
        }
        assert_eq!(account_name(Some(1001), "some_player"), "1001");
        assert_eq!(account_name(None, "nobody"), "unknown:6e854442cd2a940c");
        assert_eq!(
            make_fingerprint("1001", "5f4dcc3b5aa765d61d8327deb882cf99"),
            "ab5fdef78791e415"
        );
    }

    // The website, the game server, the score server and the admin panel have the same test with the same values.
    #[test]
    fn a_full_set_refuses_every_password_it_doesnt_add() {
        for (count, limit, is_new, full) in [
            (9, 10, true, false),
            (9, 10, false, false),
            (10, 10, true, false),
            (10, 10, false, true),
            (11, 10, true, true),
        ] {
            assert_eq!(
                is_full(count, limit, is_new),
                full,
                "{count} {limit} {is_new}"
            );
        }
    }
}
