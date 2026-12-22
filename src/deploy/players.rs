//! Recalculating a player's stats in one scope after their scores changed: total pp and average
//! accuracy as score-service computes them, and their place on the Redis leaderboards.

use std::ops::DerefMut;
use std::sync::Arc;

use redis::aio::MultiplexedConnection;
use redis::{AsyncCommands, RedisResult};

use super::rules::{self, Hits};
use super::shared_redis::SharedRedis;
use super::{RecalculationRun, Scope};
use crate::context::Context;

#[derive(sqlx::FromRow)]
struct RankedScore {
    id: i64,
    pp: f32,
    completed: i32,
    #[sqlx(rename = "misses_count")]
    count_miss: i32,
    #[sqlx(rename = "300_count")]
    count_300: i32,
    #[sqlx(rename = "100_count")]
    count_100: i32,
    #[sqlx(rename = "50_count")]
    count_50: i32,
    #[sqlx(rename = "gekis_count")]
    count_geki: i32,
    #[sqlx(rename = "katus_count")]
    count_katu: i32,
}

impl RankedScore {
    fn accuracy(&self, mode: i32) -> f64 {
        let count = |value: i32| value.max(0) as u32;
        let hits = Hits {
            count_300: count(self.count_300),
            count_100: count(self.count_100),
            count_50: count(self.count_50),
            count_geki: count(self.count_geki),
            count_katu: count(self.count_katu),
            count_miss: count(self.count_miss),
        };
        f64::from(hits.accuracy(mode))
    }
}

const SCORE_COLUMNS: &str = "s.id, s.pp, s.completed, s.misses_count, s.300_count, s.100_count,
    s.50_count, s.gekis_count, s.katus_count";

pub async fn recalculate_player(
    user_id: i32,
    scope: Scope,
    ctx: Arc<Context>,
    redis: &SharedRedis,
    run: &RecalculationRun,
) -> anyhow::Result<()> {
    let (top_plays, ranked_scores) = top_plays(user_id, scope, ctx.clone(), run).await?;
    let top_plays: Vec<(f64, f64)> = top_plays
        .iter()
        .map(|score| (f64::from(score.pp), score.accuracy(scope.mode)))
        .collect();
    let (total_pp, accuracy) = rules::total_pp_and_accuracy(&top_plays, ranked_scores);

    if !run.dry_run {
        sqlx::query(
            "UPDATE user_stats SET pp = ?, avg_accuracy = ? WHERE user_id = ? AND mode = ?",
        )
        .bind(total_pp)
        .bind(accuracy)
        .bind(user_id)
        .bind(scope.stats_mode())
        .execute(ctx.database.get().await?.deref_mut())
        .await?;
    }

    log::info!(
        user_id = user_id,
        mode = scope.mode,
        rx = scope.rx,
        total_pp = total_pp,
        accuracy = accuracy,
        ranked_scores = ranked_scores,
        dry_run = run.dry_run;
        "Player stats",
    );

    update_leaderboards(user_id, scope, total_pp, ctx, redis, run).await
}

/// The player's top 100 best scores on ranked beatmaps by pp, and how many they have up to the
/// bonus pp limit, as score-service reads them.
async fn top_plays(
    user_id: i32,
    scope: Scope,
    ctx: Arc<Context>,
    run: &RecalculationRun,
) -> anyhow::Result<(Vec<RankedScore>, i64)> {
    let table = scope.scores_table();

    if !run.dry_run {
        let top_plays = sqlx::query_as(&format!(
            "SELECT {SCORE_COLUMNS} FROM {table} s
            INNER JOIN beatmaps b USING(beatmap_md5)
            WHERE s.userid = ? AND s.play_mode = ? AND s.completed = 3 AND b.ranked IN (2, 3)
            ORDER BY s.pp DESC
            LIMIT 100"
        ))
        .bind(user_id)
        .bind(scope.mode)
        .fetch_all(ctx.database.get().await?.deref_mut())
        .await?;

        let ranked_scores: i64 = sqlx::query_scalar(&format!(
            "SELECT COUNT(*) FROM (
                SELECT 1 FROM {table} s
                INNER JOIN beatmaps b USING(beatmap_md5)
                WHERE s.userid = ? AND s.play_mode = ? AND s.completed = 3 AND b.ranked IN (2, 3)
                LIMIT ?
            ) ranked"
        ))
        .bind(user_id)
        .bind(scope.mode)
        .bind(rules::BONUS_PP_RANKED_SCORES_LIMIT)
        .fetch_one(ctx.database.get().await?.deref_mut())
        .await?;

        return Ok((top_plays, ranked_scores));
    }

    // A dry run wrote nothing, so it applies the planned pp and statuses to every passed score.
    let mut scores: Vec<RankedScore> = sqlx::query_as(&format!(
        "SELECT {SCORE_COLUMNS} FROM {table} s
        INNER JOIN beatmaps b USING(beatmap_md5)
        WHERE s.userid = ? AND s.play_mode = ? AND s.completed IN (2, 3) AND b.ranked IN (2, 3)"
    ))
    .bind(user_id)
    .bind(scope.mode)
    .fetch_all(ctx.database.get().await?.deref_mut())
    .await?;

    for score in &mut scores {
        let (pp, completed) = run.planned(score.id).await;
        score.pp = pp.unwrap_or(score.pp);
        score.completed = completed.unwrap_or(score.completed);
    }
    scores.retain(|score| score.completed == 3);
    scores.sort_by(|a, b| b.pp.total_cmp(&a.pp));

    let ranked_scores = (scores.len() as i64).min(rules::BONUS_PP_RANKED_SCORES_LIMIT);
    scores.truncate(100);
    Ok((scores, ranked_scores))
}

/// Public players who set a ranked score in the last 60 days are on the global and country
/// leaderboards. Others keep their place, as before.
async fn update_leaderboards(
    user_id: i32,
    scope: Scope,
    total_pp: u32,
    ctx: Arc<Context>,
    redis: &SharedRedis,
    run: &RecalculationRun,
) -> anyhow::Result<()> {
    let (country, privileges): (String, i32) =
        sqlx::query_as("SELECT country, privileges FROM users WHERE id = ?")
            .bind(user_id)
            .fetch_one(ctx.database.get().await?.deref_mut())
            .await?;

    let last_score_time: Option<i32> = sqlx::query_scalar(&format!(
        "SELECT MAX(s.time) FROM {} s INNER JOIN beatmaps b USING(beatmap_md5)
        WHERE s.userid = ? AND s.completed = 3 AND b.ranked IN (2, 3) AND s.play_mode = ?",
        scope.scores_table()
    ))
    .bind(user_id)
    .bind(scope.mode)
    .fetch_one(ctx.database.get().await?.deref_mut())
    .await?;

    let now = i64::from(super::unix_time()?);
    let active = last_score_time.is_some_and(|time| now - i64::from(time) < 60 * 24 * 60 * 60);

    if run.dry_run {
        return Ok(());
    }

    let on_leaderboards = privileges & 1 != 0 && active;
    let mut connection = redis.connection().await?;
    let written = write_leaderboards(
        user_id,
        scope,
        total_pp,
        on_leaderboards.then_some(country.as_str()),
        &mut connection,
    )
    .await;
    if written.is_err() {
        redis.discard_connection();
    }

    Ok(written?)
}

/// Puts the player on the leaderboards if `listed_country` is given, and tells bancho to reload
/// their stats either way.
async fn write_leaderboards(
    user_id: i32,
    scope: Scope,
    total_pp: u32,
    listed_country: Option<&str>,
    redis: &mut MultiplexedConnection,
) -> RedisResult<()> {
    if let Some(country) = listed_country {
        let board = format!("ripple:{}", scope.redis_board());
        let _: () = redis.zadd(&board, user_id.to_string(), total_pp).await?;
        // score-service keeps players of an unknown country off the country leaderboards
        if country != "XX" {
            let country_board = format!("{board}:{}", country.to_lowercase());
            let _: () = redis
                .zadd(country_board, user_id.to_string(), total_pp)
                .await?;
        }
    }

    redis.publish("peppy:update_cached_stats", user_id).await
}
