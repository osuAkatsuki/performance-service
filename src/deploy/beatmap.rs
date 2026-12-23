//! Recalculating one beatmap in one scope: the pp of its selected scores, each player's best score,
//! the stats a changed best moves, and the beatmap's first place. Its writes share one transaction.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::ops::DerefMut;
use std::sync::Arc;

use anyhow::anyhow;
use sqlx::Connection;
use vanilla_pp::model::hit_object::HitObjectKind;

use super::osu_files::OsuFiles;
use super::rules::{self, Grade, Hits, RankingMetric};
use super::{ChangeLog, DeployFilters, PpCaps, RecalculationRun, Scope};
use crate::context::Context;
use crate::usecases::vanilla_performance as vanilla;

/// `beatmaps.ranked` of a pending beatmap, which stands in for one that no longer exists
const NO_LEADERBOARD_STATUS: i32 = 0;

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
    /// The variants the player is exempt from automatic restriction in: 1 vanilla, 2 relax, 4 autopilot
    pub whitelist: i32,
    /// Whether the player made it their best with bancho's !overwrite
    pub is_overwrite: bool,
    /// Whether the run's filters select this score for new pp
    pub selected: bool,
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
    /// Players with more than one stored best here, whose ranked score and grades were left alone
    pub inconsistent_bests: usize,
    pub changed_first_place: bool,
    /// Scores whose new pp reaches the pp at which score-service would have restricted their
    /// public player on submission, when their stored pp didn't
    pub scores_reaching_cap: usize,
    /// The new holder's score id is already another variant's first place. `scores_first` holds a
    /// score id once, and vanilla and relax score ids overlap, so this one is left unchanged.
    pub first_place_conflict: bool,
    /// The beatmaps table has no row for the md5, so its scores and first place are left as they are
    pub unknown_beatmap: bool,
}

/// A stored value of a score that the recalculation changes, with the value it had.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Change<T> {
    pub score_id: i64,
    pub old: T,
    pub new: T,
}

/// The score holding a beatmap's first place, and its player.
#[derive(Clone, Copy, Debug, PartialEq, sqlx::FromRow)]
pub struct FirstPlace {
    #[sqlx(rename = "scoreid")]
    pub score_id: i64,
    #[sqlx(rename = "userid")]
    pub user_id: i32,
}

/// A player's ranked score and grade counts moving because their best moved to another score.
#[derive(Debug, PartialEq)]
pub struct StatsChange {
    pub user_id: i32,
    pub ranked_score: i64,
    /// None when the player had no best here, so the new one is their first
    pub old_grade: Option<Grade>,
    pub new_grade: Grade,
}

/// What a beatmap's stored scores and stats should become, decided from its scores alone.
#[derive(Debug)]
struct Plan {
    pp_changes: Vec<Change<f32>>,
    status_changes: Vec<Change<i32>>,
    stats_changes: Vec<StatsChange>,
    /// Who should hold the first place: nobody on a beatmap without leaderboards
    first_place: Option<FirstPlace>,
    affected_users: Vec<i32>,
    /// Bests that moved to another score, or that a player got here for the first time
    moved_bests: usize,
    /// Players with more than one stored best here: their statuses are fixed, but which old best
    /// their stats counted is unknown, so their ranked score and grades are left alone
    inconsistent_best_users: Vec<i32>,
}

/// The first place a beatmap should have, when it differs from the stored one.
pub struct FirstPlaceChange {
    pub old: Option<FirstPlace>,
    pub new: Option<FirstPlace>,
}

/// The passed scores of a beatmap in a scope. `selection` is the SQL condition for new pp.
async fn fetch_scores(
    beatmap_md5: &str,
    scope: Scope,
    selection: &str,
    ctx: Arc<Context>,
) -> anyhow::Result<Vec<BeatmapScore>> {
    let table = scope.scores_table();
    let scores = sqlx::query_as(&format!(
        "SELECT s.id, s.userid, b.beatmap_id, b.ranked, s.mods, s.max_combo, s.pp, s.accuracy,
            s.completed, s.time, s.misses_count, s.300_count, s.100_count, s.50_count,
            s.gekis_count, s.katus_count, s.score, COALESCE(u.privileges, 0) AS privileges,
            COALESCE(u.whitelist, 0) AS whitelist,
            s.is_overwrite,
            {selection} AS selected
        FROM {table} s
        INNER JOIN beatmaps b USING(beatmap_md5)
        LEFT JOIN users u ON u.id = s.userid
        WHERE s.beatmap_md5 = ? AND s.play_mode = ? AND s.completed IN (2, 3)"
    ))
    .bind(beatmap_md5)
    .bind(scope.mode)
    .fetch_all(ctx.database.get().await?.deref_mut())
    .await?;
    Ok(scores)
}

/// The beatmap's status, or None when the beatmaps table has no row for it.
async fn fetch_ranked_status(beatmap_md5: &str, ctx: Arc<Context>) -> anyhow::Result<Option<i32>> {
    let ranked = sqlx::query_scalar("SELECT ranked FROM beatmaps WHERE beatmap_md5 = ?")
        .bind(beatmap_md5)
        .fetch_optional(ctx.database.get().await?.deref_mut())
        .await?;
    Ok(ranked)
}

/// What a beatmap's bests and first place need to be right, by the pp its scores have.
pub struct BeatmapRepair {
    scope: Scope,
    beatmap_md5: String,
    plan: Plan,
    first_place_change: Option<FirstPlaceChange>,
}

impl BeatmapRepair {
    /// Reads a beatmap as it is now. One that no longer exists loses its first place.
    pub async fn plan(beatmap_md5: &str, scope: Scope, ctx: Arc<Context>) -> anyhow::Result<Self> {
        let ranked = fetch_ranked_status(beatmap_md5, ctx.clone())
            .await?
            .unwrap_or(NO_LEADERBOARD_STATUS);
        let scores = fetch_scores(beatmap_md5, scope, "FALSE", ctx.clone()).await?;
        let mut plan = plan(scope, ranked, &scores, &HashMap::new());
        // Whoever repairs the beatmap rebuilds the whole stats of the affected players
        plan.stats_changes.clear();

        let update = first_place_update(beatmap_md5, scope, plan.first_place, ctx).await?;
        let first_place_change = match update {
            FirstPlaceUpdate::Change(change) => Some(change),
            FirstPlaceUpdate::Unchanged | FirstPlaceUpdate::Conflict => None,
        };

        Ok(Self {
            scope,
            beatmap_md5: beatmap_md5.to_owned(),
            plan,
            first_place_change,
        })
    }

    pub fn is_needed(&self) -> bool {
        !self.plan.status_changes.is_empty() || self.first_place_change.is_some()
    }

    /// Players whose best moves, so whose stats need rebuilding.
    pub fn affected_users(&self) -> &[i32] {
        &self.plan.affected_users
    }

    pub async fn write(&self, ctx: Arc<Context>) -> anyhow::Result<()> {
        write_changes(
            self.scope,
            &self.beatmap_md5,
            &self.plan,
            self.first_place_change.as_ref(),
            None,
            ctx,
        )
        .await?;

        let holder = self.first_place_change.as_ref().map(|change| {
            (
                change.old.map(|old| old.score_id),
                change.new.map(|new| new.score_id),
            )
        });
        log::info!(
            beatmap_md5 = self.beatmap_md5.as_str(),
            mode = self.scope.mode,
            rx = self.scope.rx,
            changed_statuses = self.plan.status_changes.len(),
            first_place_change:? = holder;
            "Repaired beatmap",
        );
        Ok(())
    }
}

/// Calculates the pp of all the beatmap's passes that have none, and stores what isn't zero. Returns
/// whose plays got pp. Their bests, first places and stats are left for a repair of these players.
///
/// A play that score-service would have restricted the player for keeps 0 pp, for staff to look at.
pub async fn retry_zero_pp(
    beatmap_md5: &str,
    scope: Scope,
    caps: &PpCaps,
    ctx: Arc<Context>,
) -> anyhow::Result<BTreeSet<i32>> {
    let mut without_pp = fetch_scores(beatmap_md5, scope, "s.pp = 0", ctx.clone()).await?;
    without_pp.retain(|score| score.selected);
    let Some(score) = without_pp.first() else {
        return Ok(BTreeSet::new());
    };
    let bytes = OsuFiles::new(None)
        .read(score.beatmap_id, beatmap_md5, ctx.clone())
        .await?;

    // On a thread of its own, so that a slow calculation blocks nothing and a panic is an error
    let calculation = tokio::task::spawn_blocking(move || {
        check_calculable(&bytes)?;
        let new_pp = new_pp(scope, &bytes, &without_pp.iter().collect::<Vec<_>>())?;
        anyhow::Ok((without_pp, new_pp))
    });
    let (without_pp, new_pp) = calculation.await??;

    let mut gained = BTreeSet::new();
    for score in &without_pp {
        let pp = new_pp[&score.id];
        if pp <= 0.0 {
            continue;
        }
        if reaches_cap(scope, score, pp, caps) {
            log::warn!(
                beatmap_md5 = beatmap_md5,
                mode = scope.mode,
                rx = scope.rx,
                score_id = score.id,
                user_id = score.user_id,
                new_pp = pp;
                "Play without pp left at 0: its pp reaches the automatic restriction cap",
            );
            continue;
        }
        let table = scope.scores_table();
        sqlx::query(&format!("UPDATE {table} SET pp = ? WHERE id = ?"))
            .bind(pp)
            .bind(score.id)
            .execute(ctx.database.get().await?.deref_mut())
            .await?;
        gained.insert(score.user_id);
    }
    Ok(gained)
}

/// Rejects beatmaps that would take too long to calculate. A thread that calculates can't be stopped,
/// so this has to happen before.
fn check_calculable(beatmap_bytes: &[u8]) -> anyhow::Result<()> {
    const DAY_MS: f64 = 24.0 * 60.0 * 60.0 * 1000.0;

    let beatmap = vanilla_pp::Beatmap::from_bytes(beatmap_bytes)?;
    beatmap.check_suspicion()?;
    // The library only looks at when objects start
    let is_within_a_day = beatmap.hit_objects.iter().all(|object| {
        let duration = match &object.kind {
            HitObjectKind::Spinner(spinner) => spinner.duration,
            HitObjectKind::Hold(hold) => hold.duration,
            HitObjectKind::Circle | HitObjectKind::Slider(_) => 0.0,
        };
        object.start_time.abs() <= DAY_MS && duration <= DAY_MS
    });
    if !is_within_a_day {
        return Err(anyhow!("the beatmap is longer than a day"));
    }
    Ok(())
}

/// Whether score-service would have restricted the player, had the score been submitted with this pp.
fn reaches_cap(scope: Scope, score: &BeatmapScore, pp: f32, caps: &PpCaps) -> bool {
    let exempt = 1 << scope.rx;
    rules::is_ranked(score.ranked)
        && score.privileges & 1 != 0
        && score.whitelist & exempt == 0
        && pp >= caps.cap(scope.rx, score.mods)
}

pub(super) async fn recalculate_beatmap(
    beatmap_md5: &str,
    scope: Scope,
    filters: &DeployFilters,
    ctx: Arc<Context>,
    run: &RecalculationRun,
) -> anyhow::Result<BeatmapOutcome> {
    let selection = filters.selection(Some("s"));
    let scores = fetch_scores(beatmap_md5, scope, &selection, ctx.clone()).await?;

    // A leaderboard with no passed scores left is visited only to remove its first place
    let ranked = match scores.first() {
        Some(first) => first.ranked,
        None => {
            let Some(ranked) = fetch_ranked_status(beatmap_md5, ctx.clone()).await? else {
                log::warn!(beatmap_md5 = beatmap_md5, mode = scope.mode, rx = scope.rx; "Beatmap left as it is: the beatmaps table has no row for it");
                return Ok(BeatmapOutcome {
                    unknown_beatmap: true,
                    ..Default::default()
                });
            };
            ranked
        }
    };

    let selected: Vec<&BeatmapScore> = scores.iter().filter(|s| s.selected).collect();
    let new_pp = match selected.first() {
        None => HashMap::new(),
        Some(score) => {
            let bytes = run
                .osu_files
                .read(score.beatmap_id, beatmap_md5, ctx.clone())
                .await?;
            new_pp(scope, &bytes, &selected)?
        }
    };

    let plan = plan(scope, ranked, &scores, &new_pp);
    for user_id in &plan.inconsistent_best_users {
        log::warn!(
            beatmap_md5 = beatmap_md5,
            mode = scope.mode,
            rx = scope.rx,
            user_id = user_id;
            "Player had more than one best on the beatmap: statuses fixed, ranked score and grades left as they are",
        );
    }
    let mut outcome = BeatmapOutcome {
        affected_users: plan.affected_users.clone(),
        recalculated_scores: selected.len(),
        changed_pp: plan.pp_changes.len(),
        changed_statuses: plan.status_changes.len(),
        moved_bests: plan.moved_bests,
        inconsistent_bests: plan.inconsistent_best_users.len(),
        ..Default::default()
    };

    outcome.scores_reaching_cap =
        flag_scores_reaching_cap(scope, beatmap_md5, &scores, &plan.pp_changes, run);

    let first_place_change =
        match first_place_update(beatmap_md5, scope, plan.first_place, ctx.clone()).await? {
            FirstPlaceUpdate::Unchanged => None,
            FirstPlaceUpdate::Change(change) => Some(change),
            FirstPlaceUpdate::Conflict => {
                outcome.first_place_conflict = true;
                None
            }
        };
    outcome.changed_first_place = first_place_change.is_some();

    if run.dry_run {
        for change in &plan.pp_changes {
            run.plan_pp(change.score_id, change.new).await?;
        }
        for change in &plan.status_changes {
            run.plan_completed(change.score_id, change.new).await?;
        }
    } else {
        run.progress
            .record_players(scope, &plan.affected_users)
            .await?;
        write_changes(
            scope,
            beatmap_md5,
            &plan,
            first_place_change.as_ref(),
            run.change_log.as_ref(),
            ctx,
        )
        .await?;
    }

    Ok(outcome)
}

/// Logs each score whose new pp reaches score-service's automatic-restriction cap for a public,
/// non-exempt player on a ranked beatmap, when its stored pp didn't: score-service would have
/// restricted the player had the score been submitted with this pp. Returns how many there are.
fn flag_scores_reaching_cap(
    scope: Scope,
    beatmap_md5: &str,
    scores: &[BeatmapScore],
    pp_changes: &[Change<f32>],
    run: &RecalculationRun,
) -> usize {
    let caps = &run.pp_caps[&scope.mode];
    let mut flagged = 0;
    for change in pp_changes {
        let Some(score) = scores.iter().find(|score| score.id == change.score_id) else {
            continue;
        };
        let cap = caps.cap(scope.rx, score.mods);
        if reaches_cap(scope, score, change.new, caps) && change.old < cap {
            flagged += 1;
            log::warn!(
                beatmap_md5 = beatmap_md5,
                mode = scope.mode,
                rx = scope.rx,
                score_id = score.id,
                user_id = score.user_id,
                old_pp = change.old,
                new_pp = change.new,
                cap = cap;
                "Score reaches the automatic restriction cap",
            );
        }
    }
    flagged
}

/// Decides each score's pp and status, the stats a moved best moves, and who should hold the
/// first place, by score-service's rules.
fn plan(scope: Scope, ranked: i32, scores: &[BeatmapScore], new_pp: &HashMap<i64, f32>) -> Plan {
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
            is_overwrite: score.is_overwrite,
        })
        .collect();
    let best_ids: HashSet<i64> = rules::bests(&plays).into_iter().map(|(_, id)| id).collect();

    let mut affected_users = HashSet::new();
    let mut pp_changes = Vec::new();
    let mut status_changes = Vec::new();
    for score in scores {
        let pp = pp_of(score);
        if pp != score.pp {
            pp_changes.push(Change {
                score_id: score.id,
                old: score.pp,
                new: pp,
            });
            affected_users.insert(score.user_id);
        }

        let completed = if best_ids.contains(&score.id) { 3 } else { 2 };
        if completed != score.completed {
            status_changes.push(Change {
                score_id: score.id,
                old: score.completed,
                new: completed,
            });
            affected_users.insert(score.user_id);
        }
    }

    // A best that moves to another score moves the player's ranked score and grades on ranked
    // beatmaps, as a submission would.
    let mut stats_changes = Vec::new();
    let mut moved_bests = 0;
    let mut inconsistent_best_users = Vec::new();
    let mut affected_users: Vec<i32> = affected_users.into_iter().collect();
    affected_users.sort_unstable();
    for &user_id in &affected_users {
        let user_scores: Vec<&BeatmapScore> =
            scores.iter().filter(|s| s.user_id == user_id).collect();
        let Some(new_best) = user_scores.iter().find(|s| best_ids.contains(&s.id)) else {
            continue;
        };
        let stored_bests: Vec<&&BeatmapScore> =
            user_scores.iter().filter(|s| s.completed == 3).collect();
        let old_best = match stored_bests.as_slice() {
            [] => None,
            [old_best] => Some(old_best),
            _ => {
                inconsistent_best_users.push(user_id);
                continue;
            }
        };
        if old_best.is_some_and(|old_best| old_best.id == new_best.id) {
            continue;
        }

        moved_bests += 1;
        if rules::is_ranked(ranked) {
            let old_score = old_best.map_or(0, |old_best| i64::from(old_best.total_score));
            stats_changes.push(StatsChange {
                user_id,
                ranked_score: i64::from(new_best.total_score) - old_score,
                old_grade: old_best
                    .map(|old_best| old_best.hits().grade(scope.mode, old_best.mods)),
                new_grade: new_best.hits().grade(scope.mode, new_best.mods),
            });
        }
    }

    let first_place = if rules::has_leaderboards(ranked) {
        let best_plays: Vec<&rules::Play> =
            plays.iter().filter(|p| best_ids.contains(&p.id)).collect();
        rules::first_place(&best_plays, RankingMetric::for_rx(scope.rx)).map(|play| FirstPlace {
            score_id: play.id,
            user_id: play.user_id,
        })
    } else {
        None
    };

    Plan {
        pp_changes,
        status_changes,
        stats_changes,
        first_place,
        affected_users,
        moved_bests,
        inconsistent_best_users,
    }
}

/// What has to happen to a beatmap's stored first place.
enum FirstPlaceUpdate {
    Unchanged,
    Change(FirstPlaceChange),
    /// The new holder's score id is already another variant's first place, so it can't be stored
    Conflict,
}

async fn first_place_update(
    beatmap_md5: &str,
    scope: Scope,
    holder: Option<FirstPlace>,
    ctx: Arc<Context>,
) -> anyhow::Result<FirstPlaceUpdate> {
    let old: Option<FirstPlace> = sqlx::query_as(
        "SELECT scoreid, userid FROM scores_first WHERE beatmap_md5 = ? AND mode = ? AND rx = ?",
    )
    .bind(beatmap_md5)
    .bind(scope.mode)
    .bind(scope.rx)
    .fetch_optional(ctx.database.get().await?.deref_mut())
    .await?;
    if old.map(|first| first.score_id) == holder.map(|first| first.score_id) {
        return Ok(FirstPlaceUpdate::Unchanged);
    }

    if let Some(holder) = holder {
        if score_holds_another_first_place(holder.score_id, ctx).await? {
            log::warn!(
                beatmap_md5 = beatmap_md5,
                mode = scope.mode,
                rx = scope.rx,
                score_id = holder.score_id;
                "First place left as it is: its score id is another first place's",
            );
            return Ok(FirstPlaceUpdate::Conflict);
        }
    }
    Ok(FirstPlaceUpdate::Change(FirstPlaceChange {
        old,
        new: holder,
    }))
}

/// Whether some first place, of any beatmap or variant, already has this score id.
async fn score_holds_another_first_place(score_id: i64, ctx: Arc<Context>) -> anyhow::Result<bool> {
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM scores_first WHERE scoreid = ?")
        .bind(score_id)
        .fetch_one(ctx.database.get().await?.deref_mut())
        .await?;
    Ok(count > 0)
}

/// Writes a beatmap's changes in one transaction. The change log records them before the commit,
/// so every committed change is in it; one that then fails to commit is recorded with its current
/// value as the old one, which restores to itself.
async fn write_changes(
    scope: Scope,
    beatmap_md5: &str,
    plan: &Plan,
    first_place_change: Option<&FirstPlaceChange>,
    change_log: Option<&ChangeLog>,
    ctx: Arc<Context>,
) -> anyhow::Result<()> {
    if plan.pp_changes.is_empty()
        && plan.status_changes.is_empty()
        && plan.stats_changes.is_empty()
        && first_place_change.is_none()
    {
        return Ok(());
    }

    let table = scope.scores_table();
    let mut connection = ctx.database.get().await?;
    let mut transaction = connection.deref_mut().begin().await?;

    for change in &plan.pp_changes {
        sqlx::query(&format!("UPDATE {table} SET pp = ? WHERE id = ?"))
            .bind(change.new)
            .bind(change.score_id)
            .execute(&mut transaction)
            .await?;
    }

    for change in &plan.status_changes {
        sqlx::query(&format!("UPDATE {table} SET completed = ? WHERE id = ?"))
            .bind(change.new)
            .bind(change.score_id)
            .execute(&mut transaction)
            .await?;
    }

    // The same updates score-service makes when a submission replaces a best: the columns are
    // unsigned, so they never go below zero.
    for change in &plan.stats_changes {
        let amount = change.ranked_score.unsigned_abs();
        let ranked_score = if change.ranked_score >= 0 {
            "ranked_score = ranked_score + ?"
        } else {
            "ranked_score = IF(ranked_score > ?, ranked_score - ?, 0)"
        };
        let new = change.new_grade.column();
        let grades = match change.old_grade {
            Some(old_grade) if old_grade == change.new_grade => String::new(),
            Some(old_grade) => format!(
                ", {old} = IF({old} > 0, {old} - 1, 0), {new} = {new} + 1",
                old = old_grade.column(),
            ),
            None => format!(", {new} = {new} + 1"),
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
            (Some(_), Some(holder)) => {
                sqlx::query(
                    "UPDATE scores_first SET scoreid = ?, userid = ? WHERE beatmap_md5 = ? AND mode = ? AND rx = ?",
                )
                .bind(holder.score_id)
                .bind(holder.user_id)
                .bind(beatmap_md5)
                .bind(scope.mode)
                .bind(scope.rx)
                .execute(&mut transaction)
                .await?;
            }
            (None, Some(holder)) => {
                sqlx::query(
                    "INSERT INTO scores_first (beatmap_md5, mode, rx, scoreid, userid) VALUES (?, ?, ?, ?, ?)",
                )
                .bind(beatmap_md5)
                .bind(scope.mode)
                .bind(scope.rx)
                .bind(holder.score_id)
                .bind(holder.user_id)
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

    if let Some(change_log) = change_log {
        change_log
            .record(
                scope,
                beatmap_md5,
                &plan.pp_changes,
                &plan.status_changes,
                &plan.stats_changes,
                first_place_change,
            )
            .await?;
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
                            .accuracy(score.hits().accuracy(scope.mode))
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
                        .accuracy(f64::from(score.hits().accuracy(scope.mode)))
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

#[cfg(test)]
mod tests {
    use super::*;

    const VANILLA_STANDARD: Scope = Scope { mode: 0, rx: 0 };
    const RANKED: i32 = 2;
    const LOVED: i32 = 5;
    const PENDING: i32 = 0;

    fn score(id: i64, user_id: i32, pp: f32, total_score: i32, completed: i32) -> BeatmapScore {
        BeatmapScore {
            id,
            user_id,
            beatmap_id: 1,
            ranked: RANKED,
            mods: 0,
            max_combo: 100,
            pp,
            accuracy: 100.0,
            completed,
            time: 1_700_000_000 + id as i32,
            count_miss: 0,
            count_300: 100,
            count_100: 0,
            count_50: 0,
            count_geki: 0,
            count_katu: 0,
            total_score,
            privileges: 3,
            whitelist: 0,
            is_overwrite: false,
            selected: true,
        }
    }

    fn with_ranked(mut scores: Vec<BeatmapScore>, ranked: i32) -> Vec<BeatmapScore> {
        for score in &mut scores {
            score.ranked = ranked;
        }
        scores
    }

    #[test]
    fn a_best_that_moves_moves_status_ranked_score_and_grades() {
        let old_best = score(1, 10, 100.0, 1000, 3);
        let new_best = BeatmapScore {
            count_300: 95,
            count_100: 5,
            ..score(2, 10, 50.0, 900, 2)
        };
        let plan = plan(
            VANILLA_STANDARD,
            RANKED,
            &[old_best, new_best],
            &HashMap::from([(2, 150.0)]),
        );

        assert_eq!(
            plan.pp_changes,
            vec![Change {
                score_id: 2,
                old: 50.0,
                new: 150.0
            }]
        );
        assert_eq!(
            plan.status_changes,
            vec![
                Change {
                    score_id: 1,
                    old: 3,
                    new: 2
                },
                Change {
                    score_id: 2,
                    old: 2,
                    new: 3
                },
            ]
        );
        assert_eq!(
            plan.stats_changes,
            vec![StatsChange {
                user_id: 10,
                ranked_score: -100,
                old_grade: Some(Grade::X),
                new_grade: Grade::S,
            }]
        );
        assert_eq!(
            (plan.moved_bests, plan.inconsistent_best_users.len()),
            (1, 0)
        );
        assert_eq!(plan.affected_users, vec![10]);
    }

    #[test]
    fn unchanged_scores_change_nothing() {
        let scores = [score(1, 10, 100.0, 1000, 3), score(2, 10, 50.0, 900, 2)];
        let plan = plan(
            VANILLA_STANDARD,
            RANKED,
            &scores,
            &HashMap::from([(2, 50.0)]),
        );

        assert!(plan.pp_changes.is_empty());
        assert!(plan.status_changes.is_empty());
        assert!(plan.stats_changes.is_empty());
        assert!(plan.affected_users.is_empty());
    }

    #[test]
    fn a_player_without_a_single_stored_best_gets_statuses_fixed_but_stats_left_alone() {
        let scores = [score(1, 10, 100.0, 1000, 3), score(2, 10, 150.0, 900, 3)];
        let plan = plan(VANILLA_STANDARD, RANKED, &scores, &HashMap::new());

        assert_eq!(
            plan.status_changes,
            vec![Change {
                score_id: 1,
                old: 3,
                new: 2
            }]
        );
        assert!(plan.stats_changes.is_empty());
        assert_eq!(
            (plan.moved_bests, plan.inconsistent_best_users),
            (0, vec![10])
        );
    }

    #[test]
    fn a_players_first_best_adds_its_ranked_score_and_grade() {
        let scores = [score(1, 10, 0.0, 1000, 2)];
        let plan = plan(
            VANILLA_STANDARD,
            RANKED,
            &scores,
            &HashMap::from([(1, 120.0)]),
        );

        assert_eq!(
            plan.status_changes,
            vec![Change {
                score_id: 1,
                old: 2,
                new: 3
            }]
        );
        assert_eq!(
            plan.stats_changes,
            vec![StatsChange {
                user_id: 10,
                ranked_score: 1000,
                old_grade: None,
                new_grade: Grade::X,
            }]
        );
    }

    #[test]
    fn stats_move_only_on_ranked_beatmaps() {
        let scores = with_ranked(
            vec![score(1, 10, 100.0, 1000, 3), score(2, 10, 50.0, 900, 2)],
            LOVED,
        );
        let plan = plan(
            VANILLA_STANDARD,
            LOVED,
            &scores,
            &HashMap::from([(2, 150.0)]),
        );

        assert_eq!(plan.status_changes.len(), 2);
        assert_eq!(plan.moved_bests, 1);
        assert!(plan.stats_changes.is_empty());
    }

    #[test]
    fn first_place_goes_to_the_top_public_best_and_needs_a_leaderboard() {
        let restricted = BeatmapScore {
            privileges: 2,
            ..score(1, 10, 300.0, 5000, 3)
        };
        let public = score(2, 11, 200.0, 4000, 3);
        let scores = [restricted, public];

        let ranked = plan(VANILLA_STANDARD, RANKED, &scores, &HashMap::new());
        assert_eq!(
            ranked.first_place,
            Some(FirstPlace {
                score_id: 2,
                user_id: 11
            })
        );

        let pending = plan(
            VANILLA_STANDARD,
            PENDING,
            &with_ranked(scores.to_vec(), PENDING),
            &HashMap::new(),
        );
        assert_eq!(pending.first_place, None);
    }

    #[test]
    fn a_leaderboard_without_passed_scores_loses_its_first_place() {
        let plan = plan(VANILLA_STANDARD, RANKED, &[], &HashMap::new());

        assert_eq!(plan.first_place, None);
        assert!(plan.status_changes.is_empty() && plan.affected_users.is_empty());
    }

    #[test]
    fn beatmaps_longer_than_a_day_are_not_calculated() {
        let check = |hit_objects: &str| {
            let beatmap = format!("osu file format v14\n\n[HitObjects]\n{hit_objects}");
            check_calculable(beatmap.as_bytes())
        };

        assert!(check("256,192,1000,12,0,5000\n100,100,6000,1,0").is_ok());
        assert!(check("256,192,1000,12,0,100000000\n").is_err());
        assert!(check("100,100,1000,1,0\n100,100,90000000,1,0").is_err());
    }
}
