//! Which beatmaps and players a repair has to visit.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::DerefMut;
use std::sync::Arc;

use crate::context::Context;
use crate::deploy::rules::{self, Play, RankingMetric};
use crate::deploy::Scope;

/// The beatmaps where the player's best is another of their scores than the stored one, or whose
/// first place is wrong because of the player.
pub async fn for_player(
    user_id: i32,
    scope: Scope,
    ctx: Arc<Context>,
) -> anyhow::Result<BTreeSet<String>> {
    let is_public: Option<bool> =
        sqlx::query_scalar("SELECT privileges & 1 != 0 FROM users WHERE id = ?")
            .bind(user_id)
            .fetch_optional(ctx.database.get().await?.deref_mut())
            .await?;
    let is_public = is_public.unwrap_or(false);

    let mut beatmaps = with_another_best(user_id, scope, ctx.clone()).await?;
    if is_public {
        beatmaps.extend(first_places_without_their_best(user_id, scope, ctx.clone()).await?);
        beatmaps.extend(first_places_they_should_hold(user_id, scope, ctx).await?);
    } else {
        beatmaps.extend(first_places(user_id, scope, ctx).await?);
    }
    Ok(beatmaps)
}

#[derive(sqlx::FromRow)]
struct PlayerScore {
    id: i64,
    beatmap_md5: String,
    pp: f32,
    score: i32,
    time: i32,
    completed: i32,
    chosen: bool,
}

async fn with_another_best(
    user_id: i32,
    scope: Scope,
    ctx: Arc<Context>,
) -> anyhow::Result<BTreeSet<String>> {
    let scores: Vec<PlayerScore> = sqlx::query_as(&format!(
        "SELECT s.id, s.beatmap_md5, s.pp, s.score, s.time, s.completed,
            EXISTS (SELECT 1 FROM chosen_bests c WHERE c.rx = ? AND c.score_id = s.id) AS chosen
        FROM {} s
        INNER JOIN beatmaps b USING(beatmap_md5)
        WHERE s.userid = ? AND s.play_mode = ? AND s.completed IN (2, 3)",
        scope.scores_table()
    ))
    .bind(scope.rx)
    .bind(user_id)
    .bind(scope.mode)
    .fetch_all(ctx.database.get().await?.deref_mut())
    .await?;
    Ok(beatmaps_with_another_best(user_id, &scores))
}

fn beatmaps_with_another_best(user_id: i32, scores: &[PlayerScore]) -> BTreeSet<String> {
    let mut by_beatmap: BTreeMap<&str, Vec<&PlayerScore>> = BTreeMap::new();
    for score in scores {
        by_beatmap
            .entry(&score.beatmap_md5)
            .or_default()
            .push(score);
    }

    by_beatmap
        .into_iter()
        .filter(|(_, scores)| {
            let plays: Vec<Play> = scores
                .iter()
                .map(|score| Play {
                    id: score.id,
                    user_id,
                    pp: score.pp,
                    score: score.score,
                    time: score.time,
                    // Irrelevant to which score is the player's best
                    user_is_public: true,
                    chosen: score.chosen,
                })
                .collect();
            let bests: Vec<i64> = rules::bests(&plays).into_iter().map(|(_, id)| id).collect();
            let stored: Vec<i64> = scores
                .iter()
                .filter(|score| score.completed == 3)
                .map(|score| score.id)
                .collect();
            stored != bests
        })
        .map(|(beatmap_md5, _)| beatmap_md5.to_owned())
        .collect()
}

async fn first_places(
    user_id: i32,
    scope: Scope,
    ctx: Arc<Context>,
) -> anyhow::Result<Vec<String>> {
    let beatmaps = sqlx::query_scalar(
        "SELECT beatmap_md5 FROM scores_first WHERE userid = ? AND mode = ? AND rx = ?",
    )
    .bind(user_id)
    .bind(scope.mode)
    .bind(scope.rx)
    .fetch_all(ctx.database.get().await?.deref_mut())
    .await?;
    Ok(beatmaps)
}

/// First places stored for the player with a score that is gone or is no longer their best.
async fn first_places_without_their_best(
    user_id: i32,
    scope: Scope,
    ctx: Arc<Context>,
) -> anyhow::Result<Vec<String>> {
    let beatmaps = sqlx::query_scalar(&format!(
        "SELECT f.beatmap_md5 FROM scores_first f
        LEFT JOIN {} s ON s.id = f.scoreid AND s.userid = f.userid
            AND s.beatmap_md5 = f.beatmap_md5 AND s.play_mode = f.mode AND s.completed = 3
        WHERE f.userid = ? AND f.mode = ? AND f.rx = ? AND s.id IS NULL",
        scope.scores_table()
    ))
    .bind(user_id)
    .bind(scope.mode)
    .bind(scope.rx)
    .fetch_all(ctx.database.get().await?.deref_mut())
    .await?;
    Ok(beatmaps)
}

/// Beatmaps with leaderboards where the player's best beats the stored first place, or where
/// there is none.
async fn first_places_they_should_hold(
    user_id: i32,
    scope: Scope,
    ctx: Arc<Context>,
) -> anyhow::Result<Vec<String>> {
    let table = scope.scores_table();
    let metric = match RankingMetric::for_rx(scope.rx) {
        RankingMetric::Score => "score",
        RankingMetric::Pp => "pp",
    };
    let beatmaps = sqlx::query_scalar(&format!(
        "SELECT s.beatmap_md5 FROM {table} s
        INNER JOIN beatmaps b USING(beatmap_md5)
        LEFT JOIN scores_first f
            ON f.beatmap_md5 = s.beatmap_md5 AND f.mode = s.play_mode AND f.rx = ?
        LEFT JOIN {table} h ON h.id = f.scoreid
        WHERE s.userid = ? AND s.play_mode = ? AND s.completed = 3 AND b.ranked IN (2, 3, 4, 5)
            AND (h.id IS NULL OR s.{metric} > h.{metric}
                OR (s.{metric} = h.{metric} AND s.time < h.time))"
    ))
    .bind(scope.rx)
    .bind(user_id)
    .bind(scope.mode)
    .fetch_all(ctx.database.get().await?.deref_mut())
    .await?;
    Ok(beatmaps)
}

pub async fn players_with_a_best(
    beatmap_md5: &str,
    scope: Scope,
    ctx: Arc<Context>,
) -> anyhow::Result<Vec<i32>> {
    let players = sqlx::query_scalar(&format!(
        "SELECT DISTINCT userid FROM {}
        WHERE beatmap_md5 = ? AND play_mode = ? AND completed = 3",
        scope.scores_table()
    ))
    .bind(beatmap_md5)
    .bind(scope.mode)
    .fetch_all(ctx.database.get().await?.deref_mut())
    .await?;
    Ok(players)
}

/// When the newest best score on the beatmap was submitted, in Unix seconds.
pub async fn latest_best_on_beatmap(
    beatmap_md5: &str,
    scope: Scope,
    ctx: Arc<Context>,
) -> anyhow::Result<Option<i32>> {
    let time = sqlx::query_scalar(&format!(
        "SELECT MAX(time) FROM {} WHERE beatmap_md5 = ? AND play_mode = ? AND completed = 3",
        scope.scores_table()
    ))
    .bind(beatmap_md5)
    .bind(scope.mode)
    .fetch_one(ctx.database.get().await?.deref_mut())
    .await?;
    Ok(time)
}

/// When the player submitted their newest best score, in Unix seconds.
pub async fn latest_best_of_player(
    user_id: i32,
    scope: Scope,
    ctx: Arc<Context>,
) -> anyhow::Result<Option<i32>> {
    let time = sqlx::query_scalar(&format!(
        "SELECT MAX(time) FROM {} WHERE userid = ? AND play_mode = ? AND completed = 3",
        scope.scores_table()
    ))
    .bind(user_id)
    .bind(scope.mode)
    .fetch_one(ctx.database.get().await?.deref_mut())
    .await?;
    Ok(time)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn score(id: i64, beatmap_md5: &str, pp: f32, completed: i32) -> PlayerScore {
        PlayerScore {
            id,
            beatmap_md5: beatmap_md5.to_owned(),
            pp,
            score: 1000,
            time: id as i32,
            completed,
            chosen: false,
        }
    }

    #[test]
    fn only_beatmaps_whose_stored_best_is_wrong_are_visited() {
        let chosen_over_more_pp = PlayerScore {
            chosen: true,
            ..score(8, "chosen", 50.0, 3)
        };
        let scores = [
            score(1, "right", 100.0, 3),
            score(2, "right", 50.0, 2),
            score(3, "wrong score", 50.0, 3),
            score(4, "wrong score", 100.0, 2),
            score(5, "no best", 100.0, 2),
            score(6, "two bests", 100.0, 3),
            score(9, "two bests", 50.0, 3),
            score(7, "chosen", 100.0, 2),
            chosen_over_more_pp,
        ];

        let beatmaps = beatmaps_with_another_best(1, &scores);

        assert_eq!(
            beatmaps,
            BTreeSet::from(["wrong score", "no best", "two bests"].map(str::to_owned))
        );
    }
}
