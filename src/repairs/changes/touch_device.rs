//! Gives plays the TD mod that osu! left out, and takes it off again if staff change their mind.
//!
//! nachalo-konca finds plays that look like touch (`touch_detections`), and staff say whether they
//! are, or that their player plays on touch (`touch_players`). Only these plays are looked at, so TD
//! that osu! gave itself always stays.

use std::collections::{BTreeMap, HashMap};
use std::ops::DerefMut;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use redis::AsyncCommands;

use super::{MAX_CHANGES_PER_CHECK, REQUESTED_PLAYERS_KEY};
use crate::context::Context;
use crate::deploy::beatmap::set_touch_device;
use crate::deploy::Scope;

/// So that one beatmap can't keep the others from being corrected
const BEATMAP_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a beatmap whose pp couldn't be calculated is left alone, most often without a `.osu` file
const RETRY_FAILED_AFTER_SECONDS: u64 = 60 * 60;

/// A play whose TD mod isn't what it should be
#[derive(sqlx::FromRow)]
struct WrongPlay {
    beatmap_md5: String,
    rx: i32,
    score_id: i64,
    should_have_touch_device: bool,
}

pub async fn correct(ctx: &Arc<Context>) -> anyhow::Result<()> {
    let mut beatmaps: BTreeMap<(i32, String), HashMap<i64, bool>> = BTreeMap::new();
    for play in wrong_plays(ctx).await? {
        beatmaps
            .entry((play.rx, play.beatmap_md5))
            .or_default()
            .insert(play.score_id, play.should_have_touch_device);
    }

    let mut redis = ctx.redis.get_multiplexed_async_connection().await?;
    for ((rx, beatmap_md5), plays) in beatmaps {
        let failed_key = format!("performance-service:repairs:failed_touch_device:{beatmap_md5}");
        if redis.exists(&failed_key).await? {
            continue;
        }

        let attempt = set_touch_device(&beatmap_md5, Scope { mode: 0, rx }, &plays, ctx.clone());
        let result = tokio::time::timeout(BEATMAP_TIMEOUT, attempt)
            .await
            .context("took too long")
            .and_then(|result| result);
        match result {
            // Requested for each beatmap, so that a check that is stopped leaves no player unrepaired
            Ok(players) if !players.is_empty() => {
                let _: () = redis.sadd(REQUESTED_PLAYERS_KEY, players).await?;
            }
            Ok(_) => {}
            Err(e) => {
                log::error!(beatmap_md5 = beatmap_md5.as_str(), error = format!("{e:#}"); "Couldn't change whether plays have TD");
                let _: () = redis
                    .set_ex(&failed_key, true, RETRY_FAILED_AFTER_SECONDS)
                    .await?;
            }
        }
    }
    Ok(())
}

/// What staff said about the play itself goes before what they said about its player. In random order,
/// so that beatmaps that keep failing don't always take the places of others.
async fn wrong_plays(ctx: &Context) -> anyhow::Result<Vec<WrongPlay>> {
    let plays = sqlx::query_as(
        "SELECT beatmap_md5, CAST(rx AS SIGNED) AS rx, score_id, should_have_touch_device FROM (
            SELECT s.beatmap_md5, 0 AS rx, s.id AS score_id, s.mods & 4 != 0 AS has_touch_device,
                COALESCE(d.is_touch, p.user_id IS NOT NULL) AS should_have_touch_device
            FROM touch_detections d
            INNER JOIN scores s ON s.id = d.score_id
            INNER JOIN beatmaps b USING(beatmap_md5)
            LEFT JOIN touch_players p ON p.user_id = s.userid
            WHERE d.playstyle = 0 AND s.play_mode = 0 AND s.completed IN (2, 3)
            UNION ALL
            SELECT s.beatmap_md5, 1 AS rx, s.id AS score_id, s.mods & 4 != 0 AS has_touch_device,
                COALESCE(d.is_touch, p.user_id IS NOT NULL) AS should_have_touch_device
            FROM touch_detections d
            INNER JOIN scores_relax s ON s.id = d.score_id
            INNER JOIN beatmaps b USING(beatmap_md5)
            LEFT JOIN touch_players p ON p.user_id = s.userid
            WHERE d.playstyle = 1 AND s.play_mode = 0 AND s.completed IN (2, 3)
        ) detected
        WHERE has_touch_device != should_have_touch_device
        ORDER BY RAND()
        LIMIT ?",
    )
    .bind(MAX_CHANGES_PER_CHECK as i64)
    .fetch_all(ctx.database.get().await?.deref_mut())
    .await?;
    Ok(plays)
}
