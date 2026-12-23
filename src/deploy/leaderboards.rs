//! The pp leaderboards in Redis: a global one for each scope, and one for each country in it.
//!
//! They list public players who gained pp in the last 60 days. score-service keeps them up to date
//! as players submit scores. Everything else that changes who belongs on them is handled here.

use std::collections::{HashMap, HashSet};
use std::ops::DerefMut;

use redis::AsyncCommands;

use super::shared_redis::SharedRedis;
use super::Scope;
use crate::context::Context;

/// How long players stay listed after they last gained pp
const LISTED_SECONDS: i64 = 60 * 24 * 60 * 60;
/// How many players of a scope one check corrects. The next ones correct the rest.
const MAX_CORRECTIONS: usize = 1000;

/// Redis keys of leaderboards, with the pp of the players on them
type Leaderboards = HashMap<String, HashMap<i32, f64>>;

/// Puts the player where their pp belongs on the leaderboards, or takes them off.
pub async fn update_player(
    user_id: i32,
    scope: Scope,
    ctx: &Context,
    redis: &SharedRedis,
) -> anyhow::Result<()> {
    move_player(user_id, scope, &[], ctx, redis).await
}

/// Corrects the leaderboards of a scope wherever they differ from the database: for players who
/// haven't gained pp for too long, or changed country, or whom a failed update missed.
pub async fn correct(scope: Scope, ctx: &Context, redis: &SharedRedis) -> anyhow::Result<()> {
    // Redis first: score-service writes there before the database, which then has time to follow
    let stored = stored_leaderboards(scope, redis).await?;
    let expected = expected_leaderboards(scope, ctx).await?;

    let mut wrong_players = players_to_correct(&stored, &expected);
    if wrong_players.is_empty() {
        return Ok(());
    }
    wrong_players.truncate(MAX_CORRECTIONS);

    log::info!(mode = scope.mode, rx = scope.rx, players = wrong_players.len(); "Correcting leaderboards");
    for user_id in wrong_players {
        let listed_on: Vec<&str> = stored
            .iter()
            .filter(|(_, players)| players.contains_key(&user_id))
            .map(|(board, _)| board.as_str())
            .collect();
        move_player(user_id, scope, &listed_on, ctx, redis).await?;
    }
    Ok(())
}

/// Lists the player where the database says they belong, and nowhere else among their own
/// leaderboards and those they are `listed_on`. Then tells bancho to reload their stats.
async fn move_player(
    user_id: i32,
    scope: Scope,
    listed_on: &[&str],
    ctx: &Context,
    redis: &SharedRedis,
) -> anyhow::Result<()> {
    // No pp for players who don't belong on the leaderboards
    let player: Option<(String, Option<u32>)> = sqlx::query_as(
        "SELECT u.country, s.pp
        FROM users u
        LEFT JOIN user_stats s ON s.user_id = u.id AND s.mode = ? AND s.pp > 0
            AND s.latest_pp_awarded > UNIX_TIMESTAMP() - ? AND u.privileges & 1
        WHERE u.id = ?",
    )
    .bind(scope.stats_mode())
    .bind(LISTED_SECONDS)
    .bind(user_id)
    .fetch_optional(ctx.database.get().await?.deref_mut())
    .await?;
    let (country, pp) = match player {
        Some((country, pp)) => (Some(country), pp),
        None => (None, None),
    };

    let mut own_boards = vec![scope.leaderboard()];
    own_boards.extend(country.and_then(|country| scope.country_leaderboard(&country)));

    let mut update = redis::pipe();
    for board in listed_on {
        if !own_boards.iter().any(|own_board| own_board == board) {
            update.zrem(*board, user_id).ignore();
        }
    }
    for board in &own_boards {
        match pp {
            Some(pp) => update.zadd(board, user_id, pp).ignore(),
            None => update.zrem(board, user_id).ignore(),
        };
    }
    update
        .publish("peppy:update_cached_stats", user_id)
        .ignore();

    let mut connection = redis.connection().await?;
    let written: redis::RedisResult<()> = update.query_async(&mut connection).await;
    if written.is_err() {
        redis.discard_connection();
    }
    Ok(written?)
}

async fn stored_leaderboards(scope: Scope, redis: &SharedRedis) -> anyhow::Result<Leaderboards> {
    let mut connection = redis.connection().await?;
    let read = read_leaderboards(scope, &mut connection).await;
    if read.is_err() {
        redis.discard_connection();
    }
    Ok(read?)
}

async fn read_leaderboards(
    scope: Scope,
    redis: &mut redis::aio::MultiplexedConnection,
) -> redis::RedisResult<Leaderboards> {
    let global = scope.leaderboard();
    // Also finds those of countries that nobody belongs to any more
    let mut boards: Vec<String> = redis.keys(format!("{global}:*")).await?;
    boards.push(global);

    let mut leaderboards = Leaderboards::new();
    for board in boards {
        let players: Vec<(i32, f64)> = redis.zrange_withscores(&board, 0, -1).await?;
        leaderboards.insert(board, players.into_iter().collect());
    }
    Ok(leaderboards)
}

async fn expected_leaderboards(scope: Scope, ctx: &Context) -> anyhow::Result<Leaderboards> {
    let players: Vec<(i32, String, u32)> = sqlx::query_as(
        "SELECT u.id, u.country, s.pp
        FROM user_stats s
        INNER JOIN users u ON u.id = s.user_id
        WHERE s.mode = ? AND s.pp > 0 AND s.latest_pp_awarded > UNIX_TIMESTAMP() - ?
            AND u.privileges & 1",
    )
    .bind(scope.stats_mode())
    .bind(LISTED_SECONDS)
    .fetch_all(ctx.database.get().await?.deref_mut())
    .await?;

    let mut leaderboards = Leaderboards::new();
    for (user_id, country, pp) in players {
        let boards = [
            Some(scope.leaderboard()),
            scope.country_leaderboard(&country),
        ];
        for board in boards.into_iter().flatten() {
            leaderboards
                .entry(board)
                .or_default()
                .insert(user_id, f64::from(pp));
        }
    }
    Ok(leaderboards)
}

/// The players who are missing from a leaderboard, are on one they don't belong on, or have other
/// pp there.
fn players_to_correct(stored: &Leaderboards, expected: &Leaderboards) -> Vec<i32> {
    let nobody = HashMap::new();
    let mut wrong_players = HashSet::new();
    let boards: HashSet<&String> = stored.keys().chain(expected.keys()).collect();
    for board in boards {
        let stored = stored.get(board).unwrap_or(&nobody);
        let expected = expected.get(board).unwrap_or(&nobody);
        for user_id in stored.keys().chain(expected.keys()) {
            if stored.get(user_id) != expected.get(user_id) {
                wrong_players.insert(*user_id);
            }
        }
    }
    wrong_players.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn board(key: &str, players: &[(i32, f64)]) -> (String, HashMap<i32, f64>) {
        (key.to_owned(), players.iter().copied().collect())
    }

    #[test]
    fn finds_every_player_whose_entries_differ() {
        let stored = Leaderboards::from([
            board("std", &[(1, 100.0), (2, 200.0), (3, 300.0), (5, 500.0)]),
            board("std:ca", &[(1, 100.0), (5, 500.0)]),
            board("std:gone", &[(3, 300.0)]),
        ]);
        let expected = Leaderboards::from([
            // 2 has other pp, 3 is on a country leaderboard they left, 4 is missing, 5 is inactive
            board("std", &[(1, 100.0), (2, 250.0), (3, 300.0), (4, 400.0)]),
            board("std:ca", &[(1, 100.0)]),
        ]);

        let mut wrong_players = players_to_correct(&stored, &expected);
        wrong_players.sort_unstable();
        assert_eq!(wrong_players, vec![2, 3, 4, 5]);
    }

    #[test]
    fn players_of_an_unknown_country_have_no_country_leaderboard() {
        let scope = Scope { mode: 0, rx: 1 };
        assert_eq!(scope.country_leaderboard("XX"), None);
        assert_eq!(
            scope.country_leaderboard("CA").as_deref(),
            Some("ripple:relaxboard:std:ca")
        );
    }
}
