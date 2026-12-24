//! Recalculating one beatmap in one scope: the pp of its selected scores, each player's best score,
//! and the beatmap's first place. Its writes share one transaction.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::ops::DerefMut;
use std::sync::Arc;

use anyhow::anyhow;
use sqlx::mysql::MySqlQueryResult;
use sqlx::Connection;
use vanilla_pp::model::hit_object::HitObjectKind;

use super::osu_files::OsuFiles;
use super::rules::{self, Hits, RankingMetric};
use super::{ChangeLog, DeployFilters, PpCaps, RecalculationRun, Scope};
use crate::context::Context;
use crate::usecases::vanilla_performance as vanilla;

/// `beatmaps.ranked` of a pending beatmap, which stands in for one that no longer exists
const NO_LEADERBOARD_STATUS: i32 = 0;
const TOUCH_DEVICE: i32 = 1 << 2;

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
    pub total_score: i64,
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

/// What a beatmap's stored scores should become, decided from its scores alone.
#[derive(Debug)]
struct Plan {
    mods_changes: Vec<Change<i32>>,
    pp_changes: Vec<Change<f32>>,
    /// The mods of each score, as its pp was calculated with
    mods: HashMap<i64, i32>,
    status_changes: Vec<Change<i32>>,
    /// Who should hold the first place: nobody on a beatmap without leaderboards
    first_place: Option<FirstPlace>,
    affected_users: Vec<i32>,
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
        let plan = plan(scope, ranked, &scores, &HashMap::new());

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
    let (without_pp, new_pp) = calculate(beatmap_md5, scope, without_pp, ctx.clone()).await?;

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
        // It can get or lose TD while its pp is calculated, which then isn't the pp it should have
        let update = sqlx::query(&format!(
            "UPDATE {table} SET pp = ? WHERE id = ? AND mods = ?"
        ))
        .bind(pp)
        .bind(score.id)
        .bind(score.mods)
        .execute(ctx.database.get().await?.deref_mut())
        .await?;
        if update.rows_affected() > 0 {
            gained.insert(score.user_id);
        }
    }
    Ok(gained)
}

/// The plays of a beatmap that get or lose the TD mod, with everything that changes on the beatmap: their
/// pp, and with it their players' bests and the first place.
pub struct TouchDeviceChange {
    scope: Scope,
    beatmap_md5: String,
    plan: Plan,
    first_place_change: Option<FirstPlaceChange>,
}

impl TouchDeviceChange {
    /// `has_touch_device` says for some of the beatmap's plays whether they should have the mod.
    pub async fn plan(
        beatmap_md5: &str,
        scope: Scope,
        has_touch_device: &HashMap<i64, bool>,
        ctx: Arc<Context>,
    ) -> anyhow::Result<Self> {
        let mut changed = fetch_scores(beatmap_md5, scope, "FALSE", ctx.clone()).await?;
        changed.retain_mut(|score| {
            has_touch_device
                .get(&score.id)
                .is_some_and(|&has| set_touch_device(score, has).is_some())
        });
        let (_, new_pp) = calculate(beatmap_md5, scope, changed, ctx.clone()).await?;

        // Read again, for what was submitted while the beatmap's file was downloaded
        let mut scores = fetch_scores(beatmap_md5, scope, "FALSE", ctx.clone()).await?;
        let mods_changes = scores
            .iter_mut()
            .filter(|score| new_pp.contains_key(&score.id))
            .filter_map(|score| set_touch_device(score, has_touch_device[&score.id]))
            .collect();
        let ranked = scores
            .first()
            .map_or(NO_LEADERBOARD_STATUS, |score| score.ranked);
        let plan = Plan {
            mods_changes,
            ..plan(scope, ranked, &scores, &new_pp)
        };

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

    /// Players whose pp or best moves, so whose stats need rebuilding.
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

        for change in &self.plan.mods_changes {
            let pp = self
                .plan
                .pp_changes
                .iter()
                .find(|pp| pp.score_id == change.score_id);
            log::info!(
                beatmap_md5 = self.beatmap_md5.as_str(),
                mode = self.scope.mode,
                rx = self.scope.rx,
                score_id = change.score_id,
                has_touch_device = change.new & TOUCH_DEVICE != 0,
                old_pp = pp.map(|pp| pp.old),
                new_pp = pp.map(|pp| pp.new);
                "Changed whether a play has TD",
            );
        }
        Ok(())
    }
}

/// Returns None if the score's mods are right already.
fn set_touch_device(score: &mut BeatmapScore, has_touch_device: bool) -> Option<Change<i32>> {
    let old = score.mods;
    score.mods = with_touch_device(old, has_touch_device);
    (score.mods != old).then_some(Change {
        score_id: score.id,
        old,
        new: score.mods,
    })
}

fn with_touch_device(mods: i32, has_touch_device: bool) -> i32 {
    if has_touch_device {
        mods | TOUCH_DEVICE
    } else {
        mods & !TOUCH_DEVICE
    }
}

/// The pp of these scores, which are all on this beatmap, with the mods they have here.
async fn calculate(
    beatmap_md5: &str,
    scope: Scope,
    scores: Vec<BeatmapScore>,
    ctx: Arc<Context>,
) -> anyhow::Result<(Vec<BeatmapScore>, HashMap<i64, f32>)> {
    let Some(score) = scores.first() else {
        return Ok((scores, HashMap::new()));
    };
    let bytes = OsuFiles::new(None)
        .read(score.beatmap_id, beatmap_md5, ctx)
        .await?;

    // On a thread of its own, so that a slow calculation blocks nothing and a panic is an error
    let calculation = tokio::task::spawn_blocking(move || {
        check_calculable(&bytes)?;
        let new_pp = new_pp(scope, &bytes, &scores.iter().collect::<Vec<_>>())?;
        anyhow::Ok((scores, new_pp))
    });
    calculation.await?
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
    let mut outcome = BeatmapOutcome {
        affected_users: plan.affected_users.clone(),
        recalculated_scores: selected.len(),
        changed_pp: plan.pp_changes.len(),
        changed_statuses: plan.status_changes.len(),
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

/// Decides each score's pp and status, and who should hold the first place, by score-service's
/// rules.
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
        mods_changes: Vec::new(),
        pp_changes,
        mods: scores.iter().map(|score| (score.id, score.mods)).collect(),
        status_changes,
        first_place,
        affected_users: affected_users.into_iter().collect(),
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
    if plan.mods_changes.is_empty()
        && plan.pp_changes.is_empty()
        && plan.status_changes.is_empty()
        && first_place_change.is_none()
    {
        return Ok(());
    }

    let table = scope.scores_table();
    let mut connection = ctx.database.get().await?;
    let mut transaction = connection.deref_mut().begin().await?;

    for change in &plan.mods_changes {
        let update = sqlx::query(&format!(
            "UPDATE {table} SET mods = ? WHERE id = ? AND mods = ?"
        ))
        .bind(change.new)
        .bind(change.score_id)
        .bind(change.old)
        .execute(&mut transaction)
        .await?;
        ensure_unchanged(change.score_id, &update)?;
    }

    for change in &plan.pp_changes {
        let update = sqlx::query(&format!(
            "UPDATE {table} SET pp = ? WHERE id = ? AND mods = ?"
        ))
        .bind(change.new)
        .bind(change.score_id)
        .bind(plan.mods[&change.score_id])
        .execute(&mut transaction)
        .await?;
        ensure_unchanged(change.score_id, &update)?;
    }

    for change in &plan.status_changes {
        sqlx::query(&format!("UPDATE {table} SET completed = ? WHERE id = ?"))
            .bind(change.new)
            .bind(change.score_id)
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
                first_place_change,
            )
            .await?;
    }
    transaction.commit().await?;
    Ok(())
}

/// A score can get or lose TD, or be removed, while its pp is calculated. The bests and the first place were
/// chosen by that pp, so then none of the beatmap's changes are right.
fn ensure_unchanged(score_id: i64, update: &MySqlQueryResult) -> anyhow::Result<()> {
    anyhow::ensure!(
        update.rows_affected() > 0,
        "score {score_id} changed while its pp was calculated"
    );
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
                            total_score: score.total_score,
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
    const PENDING: i32 = 0;

    fn score(id: i64, user_id: i32, pp: f32, total_score: i64, completed: i32) -> BeatmapScore {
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
    fn a_best_that_moves_moves_statuses() {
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
        assert!(plan.affected_users.is_empty());
    }

    #[test]
    fn a_player_with_two_stored_bests_keeps_the_better_one() {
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
        assert_eq!(plan.affected_users, vec![10]);
    }

    #[test]
    fn a_player_without_a_stored_best_gets_one() {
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
    fn a_score_over_the_32_bit_limit_takes_the_first_place() {
        let scores = [
            score(1, 10, 100.0, 2_100_000_000, 3),
            score(2, 20, 100.0, 5_000_000_000, 3),
        ];
        let plan = plan(VANILLA_STANDARD, RANKED, &scores, &HashMap::new());

        assert_eq!(plan.first_place.map(|holder| holder.score_id), Some(2));
    }

    #[test]
    fn a_leaderboard_without_passed_scores_loses_its_first_place() {
        let plan = plan(VANILLA_STANDARD, RANKED, &[], &HashMap::new());

        assert_eq!(plan.first_place, None);
        assert!(plan.status_changes.is_empty() && plan.affected_users.is_empty());
    }

    #[test]
    fn touch_device_leaves_the_other_mods() {
        const HIDDEN_DOUBLE_TIME: i32 = 8 | 64;

        let marked = with_touch_device(HIDDEN_DOUBLE_TIME, true);
        assert_eq!(marked, HIDDEN_DOUBLE_TIME | 4);
        assert_eq!(with_touch_device(marked, true), marked);
        assert_eq!(with_touch_device(marked, false), HIDDEN_DOUBLE_TIME);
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
