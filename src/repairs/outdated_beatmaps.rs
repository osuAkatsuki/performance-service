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

/// A best of the player, and the first place stored for its beatmap. The holder's columns are NULL
/// when there is none, or when its score is gone or no longer a best.
#[derive(sqlx::FromRow)]
struct BestAndHolder {
    beatmap_md5: String,
    ranked: i32,
    id: i64,
    pp: f32,
    score: i32,
    time: i32,
    holder_id: Option<i64>,
    holder_user_id: Option<i32>,
    holder_pp: Option<f32>,
    holder_score: Option<i32>,
    holder_time: Option<i32>,
    holder_is_public: bool,
}

impl BestAndHolder {
    fn should_hold(&self, user_id: i32, metric: RankingMetric) -> bool {
        if !rules::has_leaderboards(self.ranked) || self.holder_id == Some(self.id) {
            return false;
        }

        let best = Play {
            id: self.id,
            user_id,
            pp: self.pp,
            score: self.score,
            time: self.time,
            user_is_public: true,
            chosen: false,
        };
        let holder = self.holder();
        let bests: Vec<&Play> = holder.iter().chain([&best]).collect();
        rules::first_place(&bests, metric).is_some_and(|first| first.id == self.id)
    }

    fn holder(&self) -> Option<Play> {
        Some(Play {
            id: self.holder_id?,
            user_id: self.holder_user_id?,
            pp: self.holder_pp?,
            score: self.holder_score?,
            time: self.holder_time?,
            user_is_public: self.holder_is_public,
            chosen: false,
        })
    }
}

/// Beatmaps where the player's best beats the stored first place, or where there is none.
async fn first_places_they_should_hold(
    user_id: i32,
    scope: Scope,
    ctx: Arc<Context>,
) -> anyhow::Result<Vec<String>> {
    let table = scope.scores_table();
    let bests: Vec<BestAndHolder> = sqlx::query_as(&format!(
        "SELECT s.beatmap_md5, b.ranked, s.id, s.pp, s.score, s.time, h.id AS holder_id,
            h.userid AS holder_user_id, h.pp AS holder_pp, h.score AS holder_score,
            h.time AS holder_time, COALESCE(u.privileges & 1 != 0, FALSE) AS holder_is_public
        FROM {table} s
        INNER JOIN beatmaps b USING(beatmap_md5)
        LEFT JOIN scores_first f
            ON f.beatmap_md5 = s.beatmap_md5 AND f.mode = s.play_mode AND f.rx = ?
        LEFT JOIN {table} h ON h.id = f.scoreid AND h.completed = 3
        LEFT JOIN users u ON u.id = h.userid
        WHERE s.userid = ? AND s.play_mode = ? AND s.completed = 3"
    ))
    .bind(scope.rx)
    .bind(user_id)
    .bind(scope.mode)
    .fetch_all(ctx.database.get().await?.deref_mut())
    .await?;

    let metric = RankingMetric::for_rx(scope.rx);
    Ok(bests
        .into_iter()
        .filter(|best| best.should_hold(user_id, metric))
        .map(|best| best.beatmap_md5)
        .collect())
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

/// Whether a pass on the beatmap was submitted after `since`, in Unix seconds, and when the newest
/// one was. Every pass counts: score-service may have judged it against a best that is gone.
pub async fn newest_pass_on_beatmap(
    beatmap_md5: &str,
    scope: Scope,
    since: i32,
    ctx: Arc<Context>,
) -> anyhow::Result<Option<i32>> {
    let time = sqlx::query_scalar(&format!(
        "SELECT MAX(time) FROM {}
        WHERE beatmap_md5 = ? AND play_mode = ? AND completed IN (2, 3)
            AND time BETWEEN ? AND UNIX_TIMESTAMP()",
        scope.scores_table()
    ))
    .bind(beatmap_md5)
    .bind(scope.mode)
    .bind(since)
    .fetch_one(ctx.database.get().await?.deref_mut())
    .await?;
    Ok(time)
}

/// The same for a pass of the player on any beatmap.
pub async fn newest_pass_of_player(
    user_id: i32,
    scope: Scope,
    since: i32,
    ctx: Arc<Context>,
) -> anyhow::Result<Option<i32>> {
    let time = sqlx::query_scalar(&format!(
        "SELECT MAX(time) FROM {}
        WHERE userid = ? AND play_mode = ? AND completed IN (2, 3)
            AND time BETWEEN ? AND UNIX_TIMESTAMP()",
        scope.scores_table()
    ))
    .bind(user_id)
    .bind(scope.mode)
    .bind(since)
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

    fn best_and_holder(pp: f32, time: i32, holder: Option<(f32, i32, bool)>) -> BestAndHolder {
        BestAndHolder {
            beatmap_md5: "beatmap".to_owned(),
            ranked: 2,
            id: 1,
            pp,
            score: 1000,
            time,
            holder_id: holder.map(|_| 2),
            holder_user_id: holder.map(|_| 20),
            holder_pp: holder.map(|(pp, _, _)| pp),
            holder_score: holder.map(|_| 1000),
            holder_time: holder.map(|(_, time, _)| time),
            holder_is_public: holder.is_some_and(|(_, _, is_public)| is_public),
        }
    }

    #[test]
    fn a_player_should_hold_the_first_places_their_best_beats() {
        let should_hold = |best: BestAndHolder| best.should_hold(10, RankingMetric::for_rx(1));

        assert!(should_hold(best_and_holder(100.0, 50, None)));
        assert!(should_hold(best_and_holder(
            100.0,
            50,
            Some((90.0, 40, true))
        )));
        assert!(should_hold(best_and_holder(
            100.0,
            50,
            Some((100.0, 60, true))
        )));
        assert!(should_hold(best_and_holder(
            100.0,
            50,
            Some((200.0, 40, false))
        )));
        assert!(!should_hold(best_and_holder(
            100.0,
            50,
            Some((200.0, 40, true))
        )));
        assert!(!should_hold(best_and_holder(
            100.0,
            50,
            Some((100.0, 40, true))
        )));
        assert!(!should_hold(BestAndHolder {
            ranked: 0,
            ..best_and_holder(100.0, 50, None)
        }));
    }
}
