//! Retries passes that have 0 pp. score-service stores 0 when the pp can't be calculated, most often
//! because the `.osu` file is missing, and nothing marks those: most passes with 0 pp are worth it.

use std::ops::DerefMut;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;

use super::{player_jobs, queue};
use crate::context::Context;
use crate::deploy::beatmap::retry_zero_pp;
use crate::deploy::{load_pp_caps, Scope};

/// How long a missing file has to turn up. Each day adds about 120 beatmaps to every retry.
const RETRIED_DAYS: i32 = 7;
/// So that one beatmap can't keep the others from being retried
const BEATMAP_TIMEOUT: Duration = Duration::from_secs(60);

pub async fn retry(ctx: &Arc<Context>) -> anyhow::Result<()> {
    let caps = load_pp_caps(&Scope::ALL, ctx.clone()).await?;
    for scope in Scope::ALL {
        for beatmap_md5 in beatmaps_with_zero_pp(scope, ctx).await? {
            let attempt = retry_zero_pp(&beatmap_md5, scope, &caps[&scope.mode], ctx.clone());
            let result = tokio::time::timeout(BEATMAP_TIMEOUT, attempt)
                .await
                .context("took too long")
                .and_then(|result| result);
            match result {
                Ok(players) => {
                    let players: Vec<i32> = players.into_iter().collect();
                    queue(ctx, "retried pp", player_jobs(&players)).await?;
                }
                // The next retries may still find the file
                Err(e) => {
                    log::info!(beatmap_md5 = beatmap_md5.as_str(), error = format!("{e:#}"); "Couldn't calculate the pp of plays without pp");
                }
            }
        }
    }
    Ok(())
}

/// In random order, so that when a retry runs out of time, it isn't always for the same beatmaps.
async fn beatmaps_with_zero_pp(scope: Scope, ctx: &Context) -> anyhow::Result<Vec<String>> {
    let beatmap_md5s = sqlx::query_scalar(&format!(
        "SELECT s.beatmap_md5 FROM {} s
        INNER JOIN beatmaps b USING(beatmap_md5)
        WHERE s.completed IN (2, 3) AND s.time > UNIX_TIMESTAMP() - ? * 86400 AND s.pp = 0
            AND s.play_mode = ? AND b.ranked IN (2, 3, 4, 5)
        GROUP BY s.beatmap_md5
        ORDER BY RAND()",
        scope.scores_table()
    ))
    .bind(RETRIED_DAYS)
    .bind(scope.mode)
    .fetch_all(ctx.database.get().await?.deref_mut())
    .await?;
    Ok(beatmap_md5s)
}
