//! Finds what changed since the last check, and queues its repair.
//!
//! Several services restrict players and change beatmaps, and staff can do both in the database.
//! Comparing the database with the last check finds every change, whoever made it, including those
//! made while nothing was checking. Services only have to ask for repairs of players whose scores
//! they changed, which leaves nothing to compare.

mod id_set;
mod seen_ids;

use std::future::Future;
use std::ops::DerefMut;
use std::sync::Arc;
use std::time::Duration;

use redis::AsyncCommands;

use self::seen_ids::SeenIds;
use super::queue::RepairQueue;
use super::RepairJob;
use crate::context::Context;

const CHECK_TIMEOUT: Duration = Duration::from_secs(60);
/// How many changes one check handles, so that it finishes in time. The next ones handle the rest.
const MAX_CHANGES_PER_CHECK: usize = 1000;

const PUBLIC_PLAYERS: SeenIds = SeenIds::new("public_players");
const RANKED_BEATMAPS: SeenIds = SeenIds::new("ranked_beatmaps");
const LOVED_BEATMAPS: SeenIds = SeenIds::new("loved_beatmaps");
/// The Redis set that services add the ids of players to, to have them repaired
const REQUESTED_PLAYERS_KEY: &str = "performance-service:repairs:requested_players";
/// The requests that the last check may not have queued
const UNQUEUED_REQUESTS_KEY: &str = "performance-service:repairs:unqueued_requested_players";

/// Checks until the process stops. What a failed check missed, the next one finds.
pub async fn watch(ctx: Arc<Context>) {
    let seconds = Duration::from_secs;
    tokio::join!(
        repeat("restrictions", seconds(10), || check_restrictions(&ctx)),
        repeat("requests", seconds(10), || check_requests(&ctx)),
        repeat("beatmap statuses", seconds(60), || check_statuses(&ctx)),
        repeat("removed beatmaps", seconds(600), || check_removed(&ctx)),
    );
}

async fn repeat<F>(what: &str, interval: Duration, mut check: impl FnMut() -> F)
where
    F: Future<Output = anyhow::Result<()>>,
{
    let mut interval = tokio::time::interval(interval);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        let failure = match tokio::time::timeout(CHECK_TIMEOUT, check()).await {
            Ok(Ok(())) => continue,
            Ok(Err(e)) => format!("{e:#}"),
            Err(_) => format!("still running after {CHECK_TIMEOUT:?}"),
        };
        log::error!(what = what, error = failure; "Failed to check for changes to repair");
    }
}

/// Players whose restriction started or ended.
async fn check_restrictions(ctx: &Context) -> anyhow::Result<()> {
    let public_players: Vec<i32> = sqlx::query_scalar("SELECT id FROM users WHERE privileges & 1")
        .fetch_all(ctx.database.get().await?.deref_mut())
        .await?;

    let mut redis = ctx.redis.get_multiplexed_async_connection().await?;
    let changed = PUBLIC_PLAYERS.changed(&public_players, &mut redis).await?;
    queue(ctx, "restriction", player_jobs(&changed)).await?;
    PUBLIC_PLAYERS.mark_queued(&mut redis).await
}

/// Players whose scores a service removed, or chose another best among.
async fn check_requests(ctx: &Context) -> anyhow::Result<()> {
    let mut redis = ctx.redis.get_multiplexed_async_connection().await?;
    // Set aside first, so that a request made while these are queued isn't removed with them
    if redis.exists(REQUESTED_PLAYERS_KEY).await? {
        let _: bool = redis
            .rename_nx(REQUESTED_PLAYERS_KEY, UNQUEUED_REQUESTS_KEY)
            .await?;
    }
    let mut requests: Vec<String> = redis.smembers(UNQUEUED_REQUESTS_KEY).await?;
    requests.truncate(MAX_CHANGES_PER_CHECK);
    if requests.is_empty() {
        return Ok(());
    }

    let mut user_ids = Vec::new();
    for request in &requests {
        match request.parse() {
            Ok(user_id) => user_ids.push(user_id),
            Err(_) => {
                log::error!(request = request; "Ignoring a repair request that isn't a player id")
            }
        }
    }
    queue(ctx, "request", player_jobs(&user_ids)).await?;
    Ok(redis.srem(UNQUEUED_REQUESTS_KEY, requests).await?)
}

/// Beatmaps that started or stopped being ranked (or approved), or loved (or qualified). The first
/// two count towards pp, and all four have leaderboards.
async fn check_statuses(ctx: &Context) -> anyhow::Result<()> {
    let ranked: Vec<i32> =
        sqlx::query_scalar("SELECT beatmap_id FROM beatmaps WHERE ranked IN (2, 3)")
            .fetch_all(ctx.database.get().await?.deref_mut())
            .await?;
    let loved: Vec<i32> =
        sqlx::query_scalar("SELECT beatmap_id FROM beatmaps WHERE ranked IN (4, 5)")
            .fetch_all(ctx.database.get().await?.deref_mut())
            .await?;

    let mut redis = ctx.redis.get_multiplexed_async_connection().await?;
    for (seen, now) in [(RANKED_BEATMAPS, ranked), (LOVED_BEATMAPS, loved)] {
        let changed = seen.changed(&now, &mut redis).await?;
        let played = played_beatmaps(&changed, ctx).await?;
        queue(ctx, "beatmap status", beatmap_jobs(played)).await?;
        seen.mark_queued(&mut redis).await?;
    }
    Ok(())
}

/// The md5s of those beatmaps that have scores. Most newly ranked ones don't, and a job for each
/// would hold up the others.
async fn played_beatmaps(beatmap_ids: &[i32], ctx: &Context) -> anyhow::Result<Vec<String>> {
    let mut played = Vec::new();
    for beatmap_id in beatmap_ids {
        let beatmap_md5: Option<String> = sqlx::query_scalar(
            "SELECT b.beatmap_md5 FROM beatmaps b
            WHERE b.beatmap_id = ? AND (
                EXISTS (SELECT 1 FROM scores s WHERE s.beatmap_md5 = b.beatmap_md5)
                OR EXISTS (SELECT 1 FROM scores_relax s WHERE s.beatmap_md5 = b.beatmap_md5)
                OR EXISTS (SELECT 1 FROM scores_ap s WHERE s.beatmap_md5 = b.beatmap_md5)
            )",
        )
        .bind(beatmap_id)
        .fetch_optional(ctx.database.get().await?.deref_mut())
        .await?;
        played.extend(beatmap_md5);
    }
    Ok(played)
}

/// Beatmaps that were updated or deleted. Their scores keep the old md5, which no beatmap has any
/// more, and so do their first places until the repair removes them.
async fn check_removed(ctx: &Context) -> anyhow::Result<()> {
    // They are found until they are repaired, so while jobs wait, some may be queued already
    if open_queue(ctx).await?.has_waiting_jobs().await? {
        return Ok(());
    }

    let removed: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT f.beatmap_md5 FROM scores_first f
        LEFT JOIN beatmaps b ON b.beatmap_md5 = f.beatmap_md5
        WHERE b.beatmap_md5 IS NULL
        LIMIT ?",
    )
    .bind(MAX_CHANGES_PER_CHECK as i64)
    .fetch_all(ctx.database.get().await?.deref_mut())
    .await?;
    queue(ctx, "removed beatmap", beatmap_jobs(removed)).await
}

fn player_jobs(user_ids: &[i32]) -> Vec<RepairJob> {
    user_ids
        .iter()
        .map(|&user_id| RepairJob::Player { user_id })
        .collect()
}

fn beatmap_jobs(beatmap_md5s: Vec<String>) -> Vec<RepairJob> {
    beatmap_md5s
        .into_iter()
        .map(|beatmap_md5| RepairJob::Beatmap { beatmap_md5 })
        .collect()
}

async fn queue(ctx: &Context, cause: &str, jobs: Vec<RepairJob>) -> anyhow::Result<()> {
    if jobs.is_empty() {
        return Ok(());
    }
    let queue = open_queue(ctx).await?;
    for job in jobs {
        log::info!(cause = cause, job:? = job; "Queueing a repair");
        queue.publish(&job).await?;
    }
    Ok(())
}

/// Opens it for each check, so that a lost connection to RabbitMQ doesn't outlive one.
async fn open_queue(ctx: &Context) -> anyhow::Result<RepairQueue> {
    RepairQueue::declare(ctx.amqp.get().await?.create_channel().await?).await
}
