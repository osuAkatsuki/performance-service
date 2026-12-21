//! Recalculating one beatmap in one scope: the pp of its selected scores, each player's best score,
//! the stats a changed best moves, and the beatmap's first place. Its writes share one transaction.

use std::collections::{HashMap, HashSet};
use std::ops::DerefMut;
use std::sync::Arc;

use anyhow::anyhow;
use sqlx::Connection;

use super::rules::{self, Grade, Hits, RankingMetric};
use super::{DeployFilters, RecalculationRun, Scope};
use crate::context::Context;
use crate::usecases::vanilla_performance as vanilla;

#[derive(Clone, sqlx::FromRow)]
pub struct BeatmapScore {
    pub id: i64,
    #[sqlx(rename = "userid")]
    pub user_id: i32,
    pub beatmap_id: i32,
    pub ranked: i32,
    pub mods: i32,
    pub max_combo: i32,
    pub pp: f32,
    pub accuracy: f32,
    pub completed: i32,
    pub time: i32,
    #[sqlx(rename = "misses_count")]
    pub count_miss: i32,
    #[sqlx(rename = "300_count")]
    pub count_300: i32,
    #[sqlx(rename = "100_count")]
    pub count_100: i32,
    #[sqlx(rename = "50_count")]
    pub count_50: i32,
    #[sqlx(rename = "gekis_count")]
    pub count_geki: i32,
    #[sqlx(rename = "katus_count")]
    pub count_katu: i32,
    #[sqlx(rename = "score")]
    pub total_score: i32,
    pub privileges: i32,
}

impl BeatmapScore {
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
}

/// What recalculating a beatmap changed.
#[derive(Default)]
pub struct BeatmapOutcome {
    /// Players whose stats may have moved: any of their scores changed pp or status
    pub affected_users: Vec<i32>,
    pub recalculated_scores: usize,
    pub changed_pp: usize,
    pub changed_statuses: usize,
    pub moved_bests: usize,
    /// Players with no single stored best here, whose ranked score and grades were left alone
    pub inconsistent_bests: usize,
    pub changed_first_place: bool,
    /// The new holder's score id is already another variant's first place. `scores_first` holds a
    /// score id once, and vanilla and relax score ids overlap, so this one is left unchanged.
    pub first_place_conflict: bool,
}

pub async fn recalculate_beatmap(
    beatmap_md5: &str,
    scope: Scope,
    filters: &DeployFilters,
    ctx: Arc<Context>,
    run: &RecalculationRun,
) -> anyhow::Result<BeatmapOutcome> {
    let table = scope.scores_table();
    let scores: Vec<BeatmapScore> = sqlx::query_as(&format!(
        "SELECT s.id, s.userid, b.beatmap_id, b.ranked, s.mods, s.max_combo, s.pp, s.accuracy,
            s.completed, s.time, s.misses_count, s.300_count, s.100_count, s.50_count,
            s.gekis_count, s.katus_count, s.score, COALESCE(u.privileges, 0) AS privileges
        FROM {table} s
        INNER JOIN beatmaps b USING(beatmap_md5)
        LEFT JOIN users u ON u.id = s.userid
        WHERE s.beatmap_md5 = ? AND s.play_mode = ? AND s.completed IN (2, 3)"
    ))
    .bind(beatmap_md5)
    .bind(scope.mode)
    .fetch_all(ctx.database.get().await?.deref_mut())
    .await?;

    let Some(first) = scores.first() else {
        return Ok(BeatmapOutcome::default());
    };
    let (beatmap_id, ranked) = (first.beatmap_id, first.ranked);

    let selected: Vec<&BeatmapScore> = scores.iter().filter(|s| filters.selects(s)).collect();
    let new_pp = if selected.is_empty() {
        HashMap::new()
    } else {
        let bytes = run
            .osu_files
            .read(beatmap_id, beatmap_md5, ctx.clone())
            .await?;
        new_pp(scope, &bytes, &selected)?
    };

    let pp_of = |score: &BeatmapScore| new_pp.get(&score.id).copied().unwrap_or(score.pp);
    let plays: Vec<rules::Play> = scores
        .iter()
        .map(|score| rules::Play {
            id: score.id,
            user_id: score.user_id,
            pp: pp_of(score),
            score: score.total_score,
            time: score.time,
            user_is_public: score.privileges & 1 != 0,
        })
        .collect();
    let best_ids: HashSet<i64> = rules::bests(&plays).into_iter().map(|(_, id)| id).collect();

    let mut outcome = BeatmapOutcome {
        recalculated_scores: selected.len(),
        ..Default::default()
    };
    let mut affected_users = HashSet::new();
    let mut pp_changes = Vec::new();
    let mut status_changes = Vec::new();
    for score in &scores {
        let pp = pp_of(score);
        if pp != score.pp {
            pp_changes.push((score.id, score.pp, pp));
            affected_users.insert(score.user_id);
        }

        let completed = if best_ids.contains(&score.id) { 3 } else { 2 };
        if completed != score.completed {
            status_changes.push((score.id, score.completed, completed));
            affected_users.insert(score.user_id);
        }
    }

    // A best that moves to another score moves the player's ranked score and grades on ranked
    // beatmaps, as a submission would.
    let mut stats_changes = Vec::new();
    for user_id in &affected_users {
        let user_scores: Vec<&BeatmapScore> =
            scores.iter().filter(|s| s.user_id == *user_id).collect();
        let stored_bests: Vec<&&BeatmapScore> =
            user_scores.iter().filter(|s| s.completed == 3).collect();
        let Some(new_best) = user_scores.iter().find(|s| best_ids.contains(&s.id)) else {
            continue;
        };
        let [old_best] = stored_bests.as_slice() else {
            outcome.inconsistent_bests += 1;
            continue;
        };
        if old_best.id == new_best.id {
            continue;
        }

        outcome.moved_bests += 1;
        if rules::is_ranked(ranked) {
            stats_changes.push(StatsChange {
                user_id: *user_id,
                ranked_score: i64::from(new_best.total_score) - i64::from(old_best.total_score),
                old_grade: old_best.hits().grade(scope.mode, old_best.mods),
                new_grade: new_best.hits().grade(scope.mode, new_best.mods),
            });
        }
    }

    let mut first_place_change = if rules::has_leaderboards(ranked) {
        let best_plays: Vec<&rules::Play> =
            plays.iter().filter(|p| best_ids.contains(&p.id)).collect();
        let holder = rules::first_place(&best_plays, RankingMetric::for_rx(scope.rx));
        first_place_change(beatmap_md5, scope, holder, ctx.clone()).await?
    } else {
        None
    };
    if first_place_change
        .as_ref()
        .is_some_and(|change| change.held_elsewhere)
    {
        outcome.first_place_conflict = true;
        log::warn!(
            beatmap_md5 = beatmap_md5,
            mode = scope.mode,
            rx = scope.rx,
            score_id = first_place_change.as_ref().and_then(|change| change.new).map(|(id, _)| id);
            "First place left as it is: its score id is another first place's",
        );
        first_place_change = None;
    }

    outcome.changed_pp = pp_changes.len();
    outcome.changed_statuses = status_changes.len();
    outcome.changed_first_place = first_place_change.is_some();
    outcome.affected_users = affected_users.into_iter().collect();

    if run.dry_run {
        for (id, _, pp) in &pp_changes {
            run.plan_pp(*id, *pp).await?;
        }
        for (id, _, completed) in &status_changes {
            run.plan_completed(*id, *completed).await?;
        }
    } else {
        write_changes(
            scope,
            beatmap_md5,
            &pp_changes,
            &status_changes,
            &stats_changes,
            first_place_change.as_ref(),
            ctx,
        )
        .await?;
    }

    if let Some(changes) = &run.change_log {
        changes
            .record(
                scope,
                beatmap_md5,
                &pp_changes,
                &status_changes,
                first_place_change.as_ref(),
            )
            .await?;
    }

    Ok(outcome)
}

struct StatsChange {
    user_id: i32,
    ranked_score: i64,
    old_grade: Grade,
    new_grade: Grade,
}

/// The first place a beatmap should have, when it differs from the stored one.
pub struct FirstPlaceChange {
    pub old: Option<(i64, i32)>,
    pub new: Option<(i64, i32)>,
    /// Another beatmap or variant's first place has the new holder's score id
    held_elsewhere: bool,
}

async fn first_place_change(
    beatmap_md5: &str,
    scope: Scope,
    holder: Option<&rules::Play>,
    ctx: Arc<Context>,
) -> anyhow::Result<Option<FirstPlaceChange>> {
    let old: Option<(i64, i32)> = sqlx::query_as(
        "SELECT scoreid, userid FROM scores_first WHERE beatmap_md5 = ? AND mode = ? AND rx = ?",
    )
    .bind(beatmap_md5)
    .bind(scope.mode)
    .bind(scope.rx)
    .fetch_optional(ctx.database.get().await?.deref_mut())
    .await?;
    let new = holder.map(|play| (play.id, play.user_id));
    if old.map(|(id, _)| id) == new.map(|(id, _)| id) {
        return Ok(None);
    }

    let held_elsewhere = match new {
        Some((score_id, _)) => {
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM scores_first WHERE scoreid = ?")
                .bind(score_id)
                .fetch_one(ctx.database.get().await?.deref_mut())
                .await?
                > 0
        }
        None => false,
    };

    Ok(Some(FirstPlaceChange {
        old,
        new,
        held_elsewhere,
    }))
}

async fn write_changes(
    scope: Scope,
    beatmap_md5: &str,
    pp_changes: &[(i64, f32, f32)],
    status_changes: &[(i64, i32, i32)],
    stats_changes: &[StatsChange],
    first_place_change: Option<&FirstPlaceChange>,
    ctx: Arc<Context>,
) -> anyhow::Result<()> {
    if pp_changes.is_empty()
        && status_changes.is_empty()
        && stats_changes.is_empty()
        && first_place_change.is_none()
    {
        return Ok(());
    }

    let table = scope.scores_table();
    let mut connection = ctx.database.get().await?;
    let mut transaction = connection.deref_mut().begin().await?;

    for (id, _, pp) in pp_changes {
        sqlx::query(&format!("UPDATE {table} SET pp = ? WHERE id = ?"))
            .bind(pp)
            .bind(id)
            .execute(&mut transaction)
            .await?;
    }

    for (id, _, completed) in status_changes {
        sqlx::query(&format!("UPDATE {table} SET completed = ? WHERE id = ?"))
            .bind(completed)
            .bind(id)
            .execute(&mut transaction)
            .await?;
    }

    // The same updates score-service makes when a submission replaces a best: the columns are
    // unsigned, so they never go below zero.
    for change in stats_changes {
        let amount = change.ranked_score.unsigned_abs();
        let ranked_score = if change.ranked_score >= 0 {
            "ranked_score = ranked_score + ?"
        } else {
            "ranked_score = IF(ranked_score > ?, ranked_score - ?, 0)"
        };
        let grades = if change.old_grade == change.new_grade {
            String::new()
        } else {
            format!(
                ", {old} = IF({old} > 0, {old} - 1, 0), {new} = {new} + 1",
                old = change.old_grade.column(),
                new = change.new_grade.column(),
            )
        };

        let query =
            format!("UPDATE user_stats SET {ranked_score}{grades} WHERE user_id = ? AND mode = ?");
        let mut query = sqlx::query(&query).bind(amount);
        if change.ranked_score < 0 {
            query = query.bind(amount);
        }
        query
            .bind(change.user_id)
            .bind(scope.stats_mode())
            .execute(&mut transaction)
            .await?;
    }

    // Never REPLACE: its delete would also remove another first place with the same score id
    if let Some(change) = first_place_change {
        match (change.old, change.new) {
            (Some(_), Some((score_id, user_id))) => {
                sqlx::query(
                    "UPDATE scores_first SET scoreid = ?, userid = ? WHERE beatmap_md5 = ? AND mode = ? AND rx = ?",
                )
                .bind(score_id)
                .bind(user_id)
                .bind(beatmap_md5)
                .bind(scope.mode)
                .bind(scope.rx)
                .execute(&mut transaction)
                .await?;
            }
            (None, Some((score_id, user_id))) => {
                sqlx::query(
                    "INSERT INTO scores_first (beatmap_md5, mode, rx, scoreid, userid) VALUES (?, ?, ?, ?, ?)",
                )
                .bind(beatmap_md5)
                .bind(scope.mode)
                .bind(scope.rx)
                .bind(score_id)
                .bind(user_id)
                .execute(&mut transaction)
                .await?;
            }
            (_, None) => {
                sqlx::query(
                    "DELETE FROM scores_first WHERE beatmap_md5 = ? AND mode = ? AND rx = ?",
                )
                .bind(beatmap_md5)
                .bind(scope.mode)
                .bind(scope.rx)
                .execute(&mut transaction)
                .await?;
            }
        }
    }

    transaction.commit().await?;
    Ok(())
}

/// The new pp of the selected scores, with the calculator of the scope.
fn new_pp(
    scope: Scope,
    beatmap_bytes: &[u8],
    selected: &[&BeatmapScore],
) -> anyhow::Result<HashMap<i64, f32>> {
    let mut by_mods: HashMap<i32, Vec<&BeatmapScore>> = HashMap::new();
    for score in selected {
        by_mods.entry(score.mods).or_default().push(score);
    }

    let mut pp = HashMap::new();
    match (scope.rx, scope.mode) {
        (0, _) => {
            let beatmap = vanilla_pp::Beatmap::from_bytes(beatmap_bytes)?;
            for (mods, scores) in by_mods {
                let difficulty = vanilla::difficulty(&beatmap, scope.mode, mods as u32)?;
                for score in scores {
                    let hits = score.hits();
                    let play = vanilla::Play {
                        mods: mods as u32,
                        max_combo: score.max_combo.max(0) as u32,
                        misses: hits.count_miss,
                        result: vanilla::PlayResult::HitCounts {
                            n300: hits.count_300,
                            n100: hits.count_100,
                            n50: hits.count_50,
                            n_geki: hits.count_geki,
                            n_katu: hits.count_katu,
                            total_score: score.total_score.max(0) as u32,
                        },
                    };
                    let result = vanilla::performance(difficulty.clone(), &play);
                    pp.insert(score.id, vanilla::stored_value(result.pp()));
                }
            }
        }
        (1, 0) => {
            let beatmap = akatsuki_pp_rs::Beatmap::from_bytes(beatmap_bytes)?;
            for (mods, scores) in by_mods {
                let attributes =
                    akatsuki_pp_rs::osu_2019::stars::stars(&beatmap, (mods as u32).into(), None);
                for score in scores {
                    let result =
                        akatsuki_pp_rs::osu_2019::OsuPP::from_attributes(attributes.clone())
                            .mods(score.mods as u32)
                            .combo(score.max_combo as u32)
                            .misses(score.count_miss as u32)
                            .accuracy(score.accuracy)
                            .calculate();
                    pp.insert(score.id, relax_autopilot_stored_value(result.pp as f32));
                }
            }
        }
        _ => {
            let beatmap = akatsuki_pp_rs::Beatmap::from_bytes(beatmap_bytes)?;
            let mode = match scope.mode {
                0 => akatsuki_pp_rs::model::mode::GameMode::Osu,
                1 => akatsuki_pp_rs::model::mode::GameMode::Taiko,
                2 => akatsuki_pp_rs::model::mode::GameMode::Catch,
                _ => return Err(anyhow!("relax and autopilot have no mode {}", scope.mode)),
            };
            for (mods, scores) in by_mods {
                let attributes = beatmap
                    .performance()
                    .try_mode(mode)
                    .map_err(|_| anyhow!("failed to convert to mode {}", scope.mode))?
                    .mods(mods as u32)
                    .lazer(false)
                    .calculate()
                    .difficulty_attributes();
                for score in scores {
                    let result = attributes
                        .clone()
                        .performance()
                        .try_mode(mode)
                        .map_err(|_| anyhow!("failed to convert to mode {}", scope.mode))?
                        .mods(score.mods as u32)
                        .lazer(false)
                        .combo(score.max_combo as u32)
                        .misses(score.count_miss as u32)
                        .accuracy(f64::from(score.accuracy))
                        .calculate();
                    pp.insert(score.id, relax_autopilot_stored_value(result.pp() as f32));
                }
            }
        }
    }

    Ok(pp)
}

/// Relax and autopilot pp as this service has always stored it: rounded in single precision.
fn relax_autopilot_stored_value(pp: f32) -> f32 {
    let rounded = (pp * 100.0).round() / 100.0;
    if rounded.is_finite() {
        rounded
    } else {
        0.0
    }
}
