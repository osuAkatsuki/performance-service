//! A player's stats in one scope after their scores changed, as score-service computes them, and
//! their place on the Redis leaderboards.

use std::ops::DerefMut;
use std::sync::Arc;

use redis::aio::MultiplexedConnection;
use redis::{AsyncCommands, RedisResult, SortedSetAddOptions};

use super::rules::{self, GradeCounts, Hits};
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
    fn hits(&self) -> Hits {
        let count = |value: i32| value.max(0) as u32;
        Hits {
            count_300: count(self.count_300),
            count_100: count(self.count_100),
            count_50: count(self.count_50),
            count_geki: count(self.count_geki),
            count_katu: count(self.count_katu),
            count_miss: count(self.count_miss),
        }
    }

    fn accuracy(&self, mode: i32) -> f64 {
        f64::from(self.hits().accuracy(mode))
    }
}

const SCORE_COLUMNS: &str = "s.id, s.pp, s.completed, s.misses_count, s.300_count, s.100_count,
    s.50_count, s.gekis_count, s.katus_count";

/// Recalculates a player's total pp and accuracy. Ranked score and grade counts already moved with
/// each beatmap.
pub async fn recalculate_total_pp(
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

    if run.dry_run {
        return Ok(());
    }
    if scope.is_mania() {
        rebuild_mania_key_stats(user_id, ctx.clone()).await?;
    }
    update_leaderboards(user_id, scope, total_pp, ctx, redis).await
}

/// A player's best score on a ranked beatmap.
#[derive(sqlx::FromRow)]
struct RankedBest {
    #[sqlx(flatten)]
    score: RankedScore,
    #[sqlx(rename = "score")]
    total_score: i32,
    mods: i32,
}

/// The stats that follow from a player's best scores on ranked beatmaps.
#[derive(Clone, Copy, Debug, PartialEq, sqlx::FromRow)]
struct BestScoreStats {
    pp: u32,
    avg_accuracy: f64,
    ranked_score: u64,
    #[sqlx(flatten)]
    grades: GradeCounts,
}

impl BestScoreStats {
    /// From the player's bests on ranked beatmaps, the most pp first.
    fn new(bests: &[RankedBest], mode: i32) -> Self {
        let top_plays: Vec<(f64, f64)> = bests
            .iter()
            .take(100)
            .map(|best| (f64::from(best.score.pp), best.score.accuracy(mode)))
            .collect();
        let ranked_scores = (bests.len() as i64).min(rules::BONUS_PP_RANKED_SCORES_LIMIT);
        let (pp, accuracy) = rules::total_pp_and_accuracy(&top_plays, ranked_scores);
        // As the column stores it, so that unchanged stats compare equal
        let avg_accuracy = (accuracy * 1e12).round() / 1e12;

        let mut grades = GradeCounts::default();
        for best in bests {
            grades.add(best.score.hits().grade(mode, best.mods));
        }

        Self {
            pp,
            avg_accuracy,
            ranked_score: bests
                .iter()
                .map(|best| u64::from(best.total_score.max(0) as u32))
                .sum(),
            grades,
        }
    }

    /// Whether they are the same, except for how score-service rounds the accuracy.
    fn matches(&self, other: &Self) -> bool {
        is_same_accuracy(self.avg_accuracy, other.avg_accuracy)
            && Self {
                avg_accuracy: other.avg_accuracy,
                ..*self
            } == *other
    }
}

/// Whether two accuracies in percent only differ by how score-service rounds them.
fn is_same_accuracy(a: f64, b: f64) -> bool {
    const TOLERANCE: f64 = 0.01;
    (a - b).abs() < TOLERANCE
}

/// Rebuilds a player's pp, accuracy, ranked score and grade counts from their best scores, and
/// their place on the leaderboards from the pp.
pub async fn rebuild_stats(
    user_id: i32,
    scope: Scope,
    ctx: Arc<Context>,
    redis: &SharedRedis,
) -> anyhow::Result<()> {
    let old = stored_stats(user_id, scope, &ctx).await?;
    let new = stats_from_bests(user_id, scope, &ctx).await?;

    if old != Some(new) {
        sqlx::query(
            "UPDATE user_stats SET pp = ?, avg_accuracy = ?, ranked_score = ?, xh_count = ?,
                x_count = ?, sh_count = ?, s_count = ?, a_count = ?, b_count = ?, c_count = ?,
                d_count = ?
            WHERE user_id = ? AND mode = ?",
        )
        .bind(new.pp)
        .bind(new.avg_accuracy)
        .bind(new.ranked_score)
        .bind(new.grades.xh_count)
        .bind(new.grades.x_count)
        .bind(new.grades.sh_count)
        .bind(new.grades.s_count)
        .bind(new.grades.a_count)
        .bind(new.grades.b_count)
        .bind(new.grades.c_count)
        .bind(new.grades.d_count)
        .bind(user_id)
        .bind(scope.stats_mode())
        .execute(ctx.database.get().await?.deref_mut())
        .await?;
        log::info!(user_id = user_id, mode = scope.mode, rx = scope.rx, old:? = old, new:? = new; "Rebuilt player stats");
    }

    if scope.is_mania() {
        rebuild_mania_key_stats(user_id, ctx.clone()).await?;
    }
    update_leaderboards(user_id, scope, new.pp, ctx, redis).await
}

/// Whether the player's stored stats differ from what their best scores add up to. Their places on
/// the leaderboards aren't compared.
pub async fn stats_are_wrong(user_id: i32, scope: Scope, ctx: &Context) -> anyhow::Result<bool> {
    let Some(stored) = stored_stats(user_id, scope, ctx).await? else {
        return Ok(false);
    };
    if !stored.matches(&stats_from_bests(user_id, scope, ctx).await?) {
        return Ok(true);
    }
    Ok(scope.is_mania() && mania_key_stats_are_wrong(user_id, ctx).await?)
}

async fn stored_stats(
    user_id: i32,
    scope: Scope,
    ctx: &Context,
) -> anyhow::Result<Option<BestScoreStats>> {
    let stats = sqlx::query_as(
        "SELECT pp, avg_accuracy, ranked_score, xh_count, x_count, sh_count, s_count, a_count,
            b_count, c_count, d_count
        FROM user_stats WHERE user_id = ? AND mode = ?",
    )
    .bind(user_id)
    .bind(scope.stats_mode())
    .fetch_optional(ctx.database.get().await?.deref_mut())
    .await?;
    Ok(stats)
}

async fn stats_from_bests(
    user_id: i32,
    scope: Scope,
    ctx: &Context,
) -> anyhow::Result<BestScoreStats> {
    let table = scope.scores_table();
    let bests: Vec<RankedBest> = sqlx::query_as(&format!(
        "SELECT {SCORE_COLUMNS}, s.score, s.mods FROM {table} s
        INNER JOIN beatmaps b USING(beatmap_md5)
        WHERE s.userid = ? AND s.play_mode = ? AND s.completed = 3 AND b.ranked IN (2, 3)
        ORDER BY s.pp DESC"
    ))
    .bind(user_id)
    .bind(scope.mode)
    .fetch_all(ctx.database.get().await?.deref_mut())
    .await?;
    Ok(BestScoreStats::new(&bests, scope.mode))
}

/// The key counts of mania that have a leaderboard of their own.
const RANKED_KEY_COUNTS: [u8; 2] = [4, 7];

/// A player's best score on a ranked mania beatmap that has a key count.
#[derive(sqlx::FromRow)]
struct ManiaBest {
    #[sqlx(flatten)]
    score: RankedScore,
    key_count: u8,
    time: i32,
}

/// What a player's best scores on ranked mania beatmaps with one key count are worth.
#[derive(Debug, PartialEq)]
struct ManiaKeyStats {
    pp: u32,
    accuracy: f64,
    last_best_time: i32,
}

impl ManiaKeyStats {
    /// From the player's bests on ranked mania beatmaps, the most pp first. None if they have none
    /// with this many keys.
    fn new(bests: &[ManiaBest], key_count: u8) -> Option<Self> {
        let bests: Vec<&ManiaBest> = bests
            .iter()
            .filter(|best| best.key_count == key_count)
            .collect();
        let last_best_time = bests.iter().map(|best| best.time).max()?;
        let top_plays: Vec<(f64, f64)> = bests
            .iter()
            .take(100)
            .map(|best| (f64::from(best.score.pp), best.score.accuracy(3)))
            .collect();
        let ranked_scores = (bests.len() as i64).min(rules::BONUS_PP_RANKED_SCORES_LIMIT);
        let (pp, accuracy) = rules::total_pp_and_accuracy(&top_plays, ranked_scores);
        Some(Self {
            pp,
            accuracy,
            last_best_time,
        })
    }
}

#[derive(sqlx::FromRow)]
struct StoredManiaKeyStats {
    key_count: u8,
    pp: u32,
    avg_accuracy: f64,
}

async fn mania_key_stats_are_wrong(user_id: i32, ctx: &Context) -> anyhow::Result<bool> {
    let stored: Vec<StoredManiaKeyStats> = sqlx::query_as(
        "SELECT key_count, pp, avg_accuracy FROM user_mania_key_stats WHERE user_id = ?",
    )
    .bind(user_id)
    .fetch_all(ctx.database.get().await?.deref_mut())
    .await?;
    let bests = mania_bests(user_id, ctx).await?;

    Ok(RANKED_KEY_COUNTS.into_iter().any(|key_count| {
        let stored = stored.iter().find(|stats| stats.key_count == key_count);
        match (stored, ManiaKeyStats::new(&bests, key_count)) {
            (None, None) => false,
            (Some(stored), Some(new)) => {
                stored.pp != new.pp || !is_same_accuracy(stored.avg_accuracy, new.accuracy)
            }
            (Some(_), None) | (None, Some(_)) => true,
        }
    }))
}

/// The player's best scores on ranked mania beatmaps, the most pp first. Beatmaps of other modes
/// have no key count, so they are left out.
async fn mania_bests(user_id: i32, ctx: &Context) -> anyhow::Result<Vec<ManiaBest>> {
    let bests = sqlx::query_as(&format!(
        "SELECT {SCORE_COLUMNS}, b.key_count, s.time FROM scores s
        INNER JOIN beatmaps b USING(beatmap_md5)
        WHERE s.userid = ? AND s.play_mode = 3 AND s.completed = 3 AND b.ranked IN (2, 3)
            AND b.key_count IS NOT NULL
        ORDER BY s.pp DESC"
    ))
    .bind(user_id)
    .fetch_all(ctx.database.get().await?.deref_mut())
    .await?;
    Ok(bests)
}

/// Rebuilds a player's 4K and 7K pp and accuracy from their best scores.
async fn rebuild_mania_key_stats(user_id: i32, ctx: Arc<Context>) -> anyhow::Result<()> {
    let bests = mania_bests(user_id, &ctx).await?;
    for key_count in RANKED_KEY_COUNTS {
        let Some(stats) = ManiaKeyStats::new(&bests, key_count) else {
            sqlx::query("DELETE FROM user_mania_key_stats WHERE user_id = ? AND key_count = ?")
                .bind(user_id)
                .bind(key_count)
                .execute(ctx.database.get().await?.deref_mut())
                .await?;
            continue;
        };
        // score-service knows better when the player last gained pp, if it has saved that
        sqlx::query(
            "INSERT INTO user_mania_key_stats
                (user_id, key_count, pp, avg_accuracy, latest_pp_awarded)
            VALUES (?, ?, ?, ?, ?) AS new
            ON DUPLICATE KEY UPDATE pp = new.pp, avg_accuracy = new.avg_accuracy",
        )
        .bind(user_id)
        .bind(key_count)
        .bind(stats.pp)
        .bind(stats.accuracy)
        .bind(stats.last_best_time)
        .execute(ctx.database.get().await?.deref_mut())
        .await?;
    }
    Ok(())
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

/// Where a player belongs on the Redis leaderboards.
enum Listing {
    /// Public players who set a ranked score in the last 60 days are listed
    Listed { country: String },
    /// Other public players move to where their pp puts them if they are listed, and otherwise
    /// stay off
    KeptIfListed { country: String },
    /// Restricted players, and players without a ranked score, are on none. The country of a
    /// deleted player is unknown.
    Removed { country: Option<String> },
}

async fn update_leaderboards(
    user_id: i32,
    scope: Scope,
    total_pp: u32,
    ctx: Arc<Context>,
    redis: &SharedRedis,
) -> anyhow::Result<()> {
    let user: Option<(String, i32)> =
        sqlx::query_as("SELECT country, privileges FROM users WHERE id = ?")
            .bind(user_id)
            .fetch_optional(ctx.database.get().await?.deref_mut())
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

    let listing = match (user, last_score_time) {
        (Some((country, privileges)), Some(_)) if privileges & 1 != 0 => match active {
            true => Listing::Listed { country },
            false => Listing::KeptIfListed { country },
        },
        (user, _) => Listing::Removed {
            country: user.map(|(country, _)| country),
        },
    };
    let mut connection = redis.connection().await?;
    let written = write_leaderboards(user_id, scope, total_pp, listing, &mut connection).await;
    if written.is_err() {
        redis.discard_connection();
    }

    Ok(written?)
}

/// Updates the player's place on the leaderboards, and tells bancho to reload their stats.
async fn write_leaderboards(
    user_id: i32,
    scope: Scope,
    total_pp: u32,
    listing: Listing,
    redis: &mut MultiplexedConnection,
) -> RedisResult<()> {
    let board = format!("ripple:{}", scope.redis_board());
    // score-service keeps players of an unknown country off the country leaderboards
    let country_board =
        |country: &str| (country != "XX").then(|| format!("{board}:{}", country.to_lowercase()));
    match listing {
        Listing::Listed { country } => {
            let _: () = redis.zadd(&board, user_id.to_string(), total_pp).await?;
            if let Some(country_board) = country_board(&country) {
                let _: () = redis
                    .zadd(country_board, user_id.to_string(), total_pp)
                    .await?;
            }
        }
        Listing::KeptIfListed { country } => {
            let if_listed = SortedSetAddOptions::update_only(None);
            let _: () = redis
                .zadd_options(&board, user_id.to_string(), total_pp, &if_listed)
                .await?;
            if let Some(country_board) = country_board(&country) {
                let _: () = redis
                    .zadd_options(country_board, user_id.to_string(), total_pp, &if_listed)
                    .await?;
            }
        }
        Listing::Removed { country } => {
            let _: () = redis.zrem(&board, user_id.to_string()).await?;
            if let Some(country_board) = country.as_deref().and_then(country_board) {
                let _: () = redis.zrem(country_board, user_id.to_string()).await?;
            }
        }
    }

    redis.publish("peppy:update_cached_stats", user_id).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn best(key_count: u8, pp: f32, count_300: i32, count_miss: i32, time: i32) -> ManiaBest {
        ManiaBest {
            score: RankedScore {
                id: 1,
                pp,
                completed: 3,
                count_miss,
                count_300,
                count_100: 0,
                count_50: 0,
                count_geki: 0,
                count_katu: 0,
            },
            key_count,
            time,
        }
    }

    #[test]
    fn stats_match_despite_rounding_of_the_accuracy() {
        let stats = BestScoreStats::new(&[], 0);
        let with_accuracy = |avg_accuracy| BestScoreStats {
            avg_accuracy,
            ..stats
        };

        assert!(with_accuracy(98.123456).matches(&with_accuracy(98.123457)));
        assert!(!with_accuracy(98.1).matches(&with_accuracy(98.2)));
        assert!(!stats.matches(&BestScoreStats {
            ranked_score: 1,
            ..stats
        }));
    }

    #[test]
    fn every_key_count_has_its_own_stats() {
        let bests = [
            best(7, 300.0, 100, 0, 10),
            best(4, 200.0, 100, 0, 30),
            best(4, 100.0, 50, 50, 20),
        ];

        let bonus = |scores| 416.6667 * (1.0 - 0.995f64.powi(scores));
        let four = ManiaKeyStats::new(&bests, 4).unwrap();
        assert_eq!(four.pp, (200.0 + 95.0 + bonus(2)).round() as u32);
        assert!((four.accuracy - (100.0 + 50.0 * 0.95) / 1.95).abs() < 1e-3);
        assert_eq!(four.last_best_time, 30);

        let seven = ManiaKeyStats::new(&bests, 7).unwrap();
        assert_eq!(seven.pp, (300.0 + bonus(1)).round() as u32);
        assert_eq!(ManiaKeyStats::new(&bests[..1], 4), None);
    }
}
