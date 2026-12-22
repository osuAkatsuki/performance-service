//! Queues a repair of each player whose restriction starts or ends.
//!
//! Several services restrict players, and staff can do it in the database. They all change
//! `users.privileges`, so comparing who is public with who was at the last check finds every one,
//! including those that changed while nothing was checking.

use std::ops::DerefMut;
use std::sync::Arc;
use std::time::Duration;

use redis::AsyncCommands;

use super::queue::RepairQueue;
use super::RepairJob;
use crate::context::Context;

const CHECK_INTERVAL: Duration = Duration::from_secs(10);
const CHECK_TIMEOUT: Duration = Duration::from_secs(60);
/// How many repairs one check queues, so that it finishes in time. The next ones queue the rest.
const MAX_REPAIRS_PER_CHECK: usize = 1000;
/// The `PlayerSet` of who was public at the last check
const PUBLIC_PLAYERS_KEY: &str = "performance-service:repairs:public_players";
/// The `PlayerSet` of whose repairs the last check may not have queued
const UNQUEUED_PLAYERS_KEY: &str = "performance-service:repairs:unqueued_players";

/// Checks until the process stops. What a failed check missed, the next one finds.
pub async fn watch(ctx: Arc<Context>) {
    let mut interval = tokio::time::interval(CHECK_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        let failure = match tokio::time::timeout(CHECK_TIMEOUT, check(&ctx)).await {
            Ok(Ok(())) => continue,
            Ok(Err(e)) => format!("{e:#}"),
            Err(_) => format!("still running after {CHECK_TIMEOUT:?}"),
        };
        log::error!(error = failure; "Failed to check for restricted players");
    }
}

async fn check(ctx: &Context) -> anyhow::Result<()> {
    let mut redis = ctx.redis.get_multiplexed_async_connection().await?;
    let (seen, unqueued): (Option<Vec<u8>>, Option<Vec<u8>>) = redis
        .mget(&[PUBLIC_PLAYERS_KEY, UNQUEUED_PLAYERS_KEY])
        .await?;

    let public_players: Vec<i32> = sqlx::query_scalar("SELECT id FROM users WHERE privileges & 1")
        .fetch_all(ctx.database.get().await?.deref_mut())
        .await?;
    let now = PlayerSet::new(&public_players);

    let Some(mut seen) = seen.map(PlayerSet) else {
        log::info!("No earlier check to compare with; watching for restrictions from now on");
        return Ok(redis.set(PUBLIC_PLAYERS_KEY, now.0).await?);
    };

    let mut to_queue = PlayerSet(unqueued.unwrap_or_default()).players();
    if to_queue.is_empty() {
        to_queue = seen.difference(&now);
        to_queue.truncate(MAX_REPAIRS_PER_CHECK);
        for &user_id in &to_queue {
            seen.toggle(user_id);
        }
    }
    if to_queue.is_empty() {
        return Ok(());
    }

    // Saved before they are queued. The other way around, a repair whose save failed would be
    // queued again by every check, and the next change of that player would look like none.
    let _: () = redis
        .mset(&[
            (PUBLIC_PLAYERS_KEY, seen.0),
            (UNQUEUED_PLAYERS_KEY, PlayerSet::new(&to_queue).0),
        ])
        .await?;
    queue_repairs(ctx, &to_queue).await?;
    Ok(redis.del(UNQUEUED_PLAYERS_KEY).await?)
}

async fn queue_repairs(ctx: &Context, user_ids: &[i32]) -> anyhow::Result<()> {
    // Opened for each change, so that a lost connection to RabbitMQ doesn't outlive a check
    let queue = RepairQueue::declare(ctx.amqp.get().await?.create_channel().await?).await?;
    for &user_id in user_ids {
        log::info!(user_id = user_id; "Player's restriction started or ended; queueing their repair");
        queue.publish(&RepairJob::Player { user_id }).await?;
    }
    Ok(())
}

/// One bit for each user id, from the lowest bit of the first byte.
struct PlayerSet(Vec<u8>);

impl PlayerSet {
    fn new(user_ids: &[i32]) -> Self {
        let mut set = Self(Vec::new());
        for &user_id in user_ids {
            set.toggle(user_id);
        }
        set
    }

    /// Adds the player, or removes them if they are in the set.
    fn toggle(&mut self, user_id: i32) {
        let user_id = user_id as usize;
        let byte = user_id / 8;
        if byte >= self.0.len() {
            self.0.resize(byte + 1, 0);
        }
        self.0[byte] ^= 1 << (user_id % 8);
    }

    fn players(&self) -> Vec<i32> {
        self.difference(&Self(Vec::new()))
    }

    /// The players that are in only one of the two sets.
    fn difference(&self, other: &Self) -> Vec<i32> {
        let byte = |set: &Self, i: usize| set.0.get(i).copied().unwrap_or(0);
        (0..self.0.len().max(other.0.len()))
            .flat_map(|i| {
                let changed = byte(self, i) ^ byte(other, i);
                (0..8)
                    .filter(move |bit| changed & (1 << bit) != 0)
                    .map(move |bit| (i * 8 + bit) as i32)
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_players_that_became_restricted_or_public() {
        let mut seen = PlayerSet::new(&[999, 1001, 1008]);
        assert_eq!(seen.players(), [999, 1001, 1008]);
        assert!(seen
            .difference(&PlayerSet::new(&[1008, 999, 1001]))
            .is_empty());

        let now = PlayerSet::new(&[999, 1007, 1008, 170_000]);
        assert_eq!(seen.difference(&now), [1001, 1007, 170_000]);
        assert_eq!(now.difference(&seen), [1001, 1007, 170_000]);

        seen.toggle(1001);
        seen.toggle(170_000);
        assert_eq!(seen.difference(&now), [1007]);
    }
}
