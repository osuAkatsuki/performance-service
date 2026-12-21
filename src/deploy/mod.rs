//! The `deploy` component recalculates scores beatmap by beatmap: their pp, each player's best
//! score and the beatmap's first place. Then it recalculates the stats of every player whose
//! scores changed. It runs while players keep submitting scores.

mod beatmap;
mod osu_files;
mod players;
mod rules;

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::ops::DerefMut;
use std::path::PathBuf;
use std::sync::atomic::Ordering as AtomicOrdering;
use std::sync::Arc;
use std::time::{Instant, SystemTime};

use anyhow::anyhow;
use futures::StreamExt;
use tokio::sync::Mutex;

use crate::context::Context;
use beatmap::{BeatmapOutcome, BeatmapScore, FirstPlaceChange};
use osu_files::OsuFiles;

const MAX_DRY_RUN_TRACKED_SCORE_PPS: i64 = 100_000;
/// Beatmaps that got new scores while their scope was recalculated are recalculated again, until
/// none did or this many passes ran.
const MAX_CATCH_UP_PASSES: usize = 3;
const PROGRESS_LOG_INTERVAL: usize = 1000;

/// A game mode with relax, autopilot or neither: a scores table and its stats.
#[derive(Clone, Copy, Debug)]
pub struct Scope {
    pub mode: i32,
    pub rx: i32,
}

impl Scope {
    pub fn scores_table(self) -> &'static str {
        match self.rx {
            0 => "scores",
            1 => "scores_relax",
            _ => "scores_ap",
        }
    }

    /// The `user_stats.mode` of the scope
    pub fn stats_mode(self) -> i32 {
        self.mode + 4 * self.rx
    }

    /// The Redis leaderboard of the scope, after `ripple:`
    pub fn redis_board(self) -> String {
        let board = match self.rx {
            0 => "leaderboard",
            1 => "relaxboard",
            _ => "autoboard",
        };
        let mode = match self.mode {
            0 => "std",
            1 => "taiko",
            2 => "ctb",
            _ => "mania",
        };
        format!("{board}:{mode}")
    }
}

/// Settings that change how a run works, not what it recalculates.
#[derive(Default)]
struct RunOptions {
    beatmap_concurrency: usize,
    player_concurrency: usize,
    osu_dir: Option<PathBuf>,
    progress_file: Option<PathBuf>,
    changes_file: Option<PathBuf>,
}

impl RunOptions {
    fn from_env() -> anyhow::Result<Self> {
        let path = |name: &str| std::env::var(name).ok().map(PathBuf::from);
        let count = |name: &str, default: usize| -> anyhow::Result<usize> {
            match std::env::var(name) {
                Ok(value) => value
                    .trim()
                    .parse()
                    .map_err(|_| anyhow!("failed to parse {name}")),
                Err(_) => Ok(default),
            }
        };

        Ok(Self {
            beatmap_concurrency: count("DEPLOY_BEATMAP_CONCURRENCY", 10)?,
            player_concurrency: count("DEPLOY_PLAYER_CONCURRENCY", 20)?,
            osu_dir: path("DEPLOY_OSU_DIR"),
            progress_file: path("DEPLOY_PROGRESS_FILE"),
            changes_file: path("DEPLOY_CHANGES_FILE"),
        })
    }

    fn interactive_defaults() -> Self {
        Self {
            beatmap_concurrency: 10,
            player_concurrency: 20,
            ..Default::default()
        }
    }
}

/// The pp and status a dry run would have given each score it changed
type PlannedChanges = HashMap<i64, (Option<f32>, Option<i32>)>;

pub struct RecalculationRun {
    dry_run: bool,
    osu_files: OsuFiles,
    /// In a dry run, the pp and statuses it would have written, for the players' stats
    planned: Option<Mutex<PlannedChanges>>,
    change_log: Option<ChangeLog>,
}

impl RecalculationRun {
    async fn plan_pp(&self, score_id: i64, pp: f32) -> anyhow::Result<()> {
        self.plan(score_id, |entry| entry.0 = Some(pp)).await
    }

    async fn plan_completed(&self, score_id: i64, completed: i32) -> anyhow::Result<()> {
        self.plan(score_id, |entry| entry.1 = Some(completed)).await
    }

    async fn plan(
        &self,
        score_id: i64,
        update: impl FnOnce(&mut (Option<f32>, Option<i32>)),
    ) -> anyhow::Result<()> {
        let Some(planned) = &self.planned else {
            return Ok(());
        };

        let mut planned = planned.lock().await;
        if planned.len() as i64 >= MAX_DRY_RUN_TRACKED_SCORE_PPS && !planned.contains_key(&score_id)
        {
            return Err(anyhow!(
                "the dry run would keep more than {MAX_DRY_RUN_TRACKED_SCORE_PPS} planned changes; narrow the filters or dry-run without DEPLOY_TOTAL_PP"
            ));
        }
        update(planned.entry(score_id).or_default());
        Ok(())
    }

    async fn planned(&self, score_id: i64) -> (Option<f32>, Option<i32>) {
        match &self.planned {
            Some(planned) => planned
                .lock()
                .await
                .get(&score_id)
                .copied()
                .unwrap_or_default(),
            None => (None, None),
        }
    }
}

/// A tab-separated record of every change a run writes, with the old values, to undo it.
pub struct ChangeLog {
    file: Mutex<std::io::BufWriter<std::fs::File>>,
}

impl ChangeLog {
    fn open(path: &PathBuf) -> anyhow::Result<Self> {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?;
        Ok(Self {
            file: Mutex::new(std::io::BufWriter::new(file)),
        })
    }

    async fn record(
        &self,
        scope: Scope,
        beatmap_md5: &str,
        pp_changes: &[(i64, f32, f32)],
        status_changes: &[(i64, i32, i32)],
        first_place_change: Option<&FirstPlaceChange>,
    ) -> anyhow::Result<()> {
        let table = scope.scores_table();
        let mut file = self.file.lock().await;
        for (id, old, new) in pp_changes {
            writeln!(file, "pp\t{table}\t{id}\t{old}\t{new}")?;
        }
        for (id, old, new) in status_changes {
            writeln!(file, "completed\t{table}\t{id}\t{old}\t{new}")?;
        }
        if let Some(change) = first_place_change {
            let id = |holder: Option<(i64, i32)>| match holder {
                Some((score_id, user_id)) => format!("{score_id}\t{user_id}"),
                None => "-\t-".to_owned(),
            };
            writeln!(
                file,
                "first_place\t{beatmap_md5}\t{}\t{}\t{}\t{}",
                scope.mode,
                scope.rx,
                id(change.old),
                id(change.new),
            )?;
        }
        file.flush()?;
        Ok(())
    }
}

/// The beatmaps a run finished, so that a stopped run can resume where it was.
struct Progress {
    done: HashSet<String>,
    file: Option<Mutex<std::fs::File>>,
}

impl Progress {
    fn open(path: Option<&PathBuf>) -> anyhow::Result<Self> {
        let Some(path) = path else {
            return Ok(Self {
                done: HashSet::new(),
                file: None,
            });
        };

        let done = match std::fs::read_to_string(path) {
            Ok(text) => text.lines().map(str::to_owned).collect(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => HashSet::new(),
            Err(e) => return Err(e.into()),
        };
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?;
        Ok(Self {
            done,
            file: Some(Mutex::new(file)),
        })
    }

    fn key(scope: Scope, beatmap_md5: &str) -> String {
        format!("{} {} {beatmap_md5}", scope.mode, scope.rx)
    }

    fn is_done(&self, scope: Scope, beatmap_md5: &str) -> bool {
        self.done.contains(&Self::key(scope, beatmap_md5))
    }

    async fn mark_done(&self, scope: Scope, beatmap_md5: &str) -> anyhow::Result<()> {
        if let Some(file) = &self.file {
            writeln!(file.lock().await, "{}", Self::key(scope, beatmap_md5))?;
        }
        Ok(())
    }
}

#[derive(Default)]
struct ScopeTotals {
    affected_users: HashSet<i32>,
    beatmaps: usize,
    recalculated_scores: usize,
    changed_pp: usize,
    changed_statuses: usize,
    moved_bests: usize,
    inconsistent_bests: usize,
    changed_first_places: usize,
    first_place_conflicts: usize,
    failed: Vec<(String, String)>,
}

impl ScopeTotals {
    fn add(&mut self, outcome: BeatmapOutcome) {
        self.beatmaps += 1;
        self.affected_users.extend(outcome.affected_users);
        self.recalculated_scores += outcome.recalculated_scores;
        self.changed_pp += outcome.changed_pp;
        self.changed_statuses += outcome.changed_statuses;
        self.moved_bests += outcome.moved_bests;
        self.inconsistent_bests += outcome.inconsistent_bests;
        self.changed_first_places += usize::from(outcome.changed_first_place);
        self.first_place_conflicts += usize::from(outcome.first_place_conflict);
    }
}

fn unix_time() -> anyhow::Result<i32> {
    Ok(SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)?
        .as_secs()
        .try_into()?)
}

/// The beatmaps with scores the filters select, the one whose best selected score is worth the
/// most first.
async fn beatmaps_to_recalculate(
    scope: Scope,
    filters: &DeployFilters,
    ctx: Arc<Context>,
) -> anyhow::Result<Vec<String>> {
    let table = scope.scores_table();
    let score_conditions = filters.score_conditions(Some("s"));
    let (join, beatmap_condition) = if filters.mapper_filter.is_some() {
        (
            "INNER JOIN beatmaps b USING(beatmap_md5)",
            "AND b.file_name LIKE ?".to_owned(),
        )
    } else if let Some(maps) = &filters.map_filter {
        let ids: Vec<String> = maps.iter().map(i32::to_string).collect();
        (
            "INNER JOIN beatmaps b USING(beatmap_md5)",
            format!("AND b.beatmap_id IN ({})", ids.join(",")),
        )
    } else {
        ("", String::new())
    };

    let query = format!(
        "SELECT s.beatmap_md5 FROM {table} s {join}
        WHERE s.completed IN (2, 3) AND s.play_mode = ? {score_conditions} {beatmap_condition}
        GROUP BY s.beatmap_md5
        ORDER BY MAX(s.pp) DESC"
    );
    let mut query = sqlx::query_as(&query).bind(scope.mode);
    if let Some(mapper) = &filters.mapper_filter {
        query = query.bind(format!("%({mapper})%"));
    }
    let md5s: Vec<(String,)> = query
        .fetch_all(ctx.database.get().await?.deref_mut())
        .await?;

    Ok(md5s.into_iter().map(|(md5,)| md5).collect())
}

/// The beatmaps that got passed scores since the given time.
async fn beatmaps_with_scores_since(
    scope: Scope,
    since: i32,
    ctx: Arc<Context>,
) -> anyhow::Result<HashSet<String>> {
    let md5s: Vec<(String,)> = sqlx::query_as(&format!(
        "SELECT DISTINCT beatmap_md5 FROM {} WHERE completed IN (2, 3) AND time >= ? AND play_mode = ?",
        scope.scores_table()
    ))
    .bind(since)
    .bind(scope.mode)
    .fetch_all(ctx.database.get().await?.deref_mut())
    .await?;

    Ok(md5s.into_iter().map(|(md5,)| md5).collect())
}

async fn recalculate_beatmaps(
    scope: Scope,
    md5s: Vec<String>,
    deploy_args: &DeployArgs,
    progress: Option<&Progress>,
    ctx: Arc<Context>,
    run: Arc<RecalculationRun>,
    totals: &mut ScopeTotals,
) {
    let total = md5s.len();
    let started = Instant::now();
    let filters = Arc::new(deploy_args.filters.clone());

    let mut outcomes = futures::stream::iter(md5s)
        .map(|md5| {
            let (ctx, run, filters) = (ctx.clone(), run.clone(), filters.clone());
            async move {
                let outcome =
                    tokio::spawn({
                        let md5 = md5.clone();
                        async move {
                            beatmap::recalculate_beatmap(&md5, scope, &filters, ctx, &run).await
                        }
                    })
                    .await;
                (md5, outcome)
            }
        })
        .buffer_unordered(deploy_args.options.beatmap_concurrency.max(1));

    let mut processed = 0;
    while let Some((md5, outcome)) = outcomes.next().await {
        processed += 1;
        match outcome {
            Ok(Ok(outcome)) => {
                if outcome.changed_pp + outcome.changed_statuses > 0 || outcome.changed_first_place
                {
                    log::info!(
                        beatmap_md5 = md5.as_str(),
                        mode = scope.mode,
                        rx = scope.rx,
                        recalculated_scores = outcome.recalculated_scores,
                        changed_pp = outcome.changed_pp,
                        changed_statuses = outcome.changed_statuses,
                        moved_bests = outcome.moved_bests,
                        changed_first_place = outcome.changed_first_place,
                        dry_run = run.dry_run;
                        "Recalculated beatmap",
                    );
                }
                totals.add(outcome);
                if let Some(progress) = progress {
                    if let Err(e) = progress.mark_done(scope, &md5).await {
                        log::error!(error = e.to_string(); "Recording progress failed");
                    }
                }
            }
            Ok(Err(e)) => {
                log::error!(beatmap_md5 = md5.as_str(), mode = scope.mode, rx = scope.rx, error = format!("{e:#}"); "Recalculating beatmap failed");
                totals.failed.push((md5, format!("{e:#}")));
            }
            Err(e) => {
                log::error!(beatmap_md5 = md5.as_str(), mode = scope.mode, rx = scope.rx, error = e.to_string(); "Recalculating beatmap panicked");
                totals.failed.push((md5, e.to_string()));
            }
        }

        if processed % PROGRESS_LOG_INTERVAL == 0 || processed == total {
            let per_second = processed as f64 / started.elapsed().as_secs_f64().max(0.001);
            log::info!(
                mode = scope.mode,
                rx = scope.rx,
                beatmaps_processed = processed,
                beatmaps_left = total - processed,
                beatmaps_per_second = per_second,
                minutes_left = (total - processed) as f64 / per_second / 60.0,
                changed_pp = totals.changed_pp,
                changed_statuses = totals.changed_statuses,
                changed_first_places = totals.changed_first_places,
                failed = totals.failed.len(),
                osu_files_read_locally = run.osu_files.read_locally.load(AtomicOrdering::Relaxed),
                osu_files_fetched = run.osu_files.fetched.load(AtomicOrdering::Relaxed);
                "Beatmap recalculation progress",
            );
        }
    }
}

async fn recalculate_players(
    scope: Scope,
    user_ids: Vec<i32>,
    concurrency: usize,
    ctx: Arc<Context>,
    run: Arc<RecalculationRun>,
) -> usize {
    let total = user_ids.len();
    let mut results = futures::stream::iter(user_ids)
        .map(|user_id| {
            let (ctx, run) = (ctx.clone(), run.clone());
            async move {
                let result = tokio::spawn(async move {
                    players::recalculate_player(user_id, scope, ctx, &run).await
                })
                .await;
                (user_id, result)
            }
        })
        .buffer_unordered(concurrency.max(1));

    let (mut processed, mut failed) = (0, 0);
    while let Some((user_id, result)) = results.next().await {
        processed += 1;
        let error = match result {
            Ok(Ok(())) => None,
            Ok(Err(e)) => Some(format!("{e:#}")),
            Err(e) => Some(e.to_string()),
        };
        if let Some(error) = error {
            failed += 1;
            log::error!(user_id = user_id, mode = scope.mode, rx = scope.rx, error = error; "Recalculating player failed");
        }
        if processed % PROGRESS_LOG_INTERVAL == 0 || processed == total {
            log::info!(mode = scope.mode, rx = scope.rx, players_processed = processed, players_left = total - processed, failed = failed; "Player recalculation progress");
        }
    }
    failed
}

pub async fn serve(context: Context) -> anyhow::Result<()> {
    let deploy_args = retrieve_deploy_args()?;
    let ctx = Arc::new(context);

    if deploy_args.preview {
        return preview_recalculation(&deploy_args, ctx).await;
    }

    validate_dry_run_tracking(&deploy_args, ctx.clone()).await?;

    let options = &deploy_args.options;
    let run = Arc::new(RecalculationRun {
        dry_run: deploy_args.dry_run,
        osu_files: OsuFiles::new(options.osu_dir.clone()),
        planned: dry_run_tracks_score_pp(&deploy_args).then(|| Mutex::new(HashMap::new())),
        change_log: options
            .changes_file
            .as_ref()
            .map(ChangeLog::open)
            .transpose()?,
    });
    let progress = Progress::open(options.progress_file.as_ref())?;

    if run.dry_run {
        log::info!("Dry run started; score, status, stats, first place, leaderboard, and cache writes will be logged but not performed");
    }

    let mut failed_beatmaps = 0;
    let mut failed_players = 0;
    for scope in recalculation_scopes(&deploy_args) {
        let mut totals = ScopeTotals::default();

        if !deploy_args.total_pp_only {
            let started = unix_time()?;
            let all_md5s =
                beatmaps_to_recalculate(scope, &deploy_args.filters, ctx.clone()).await?;
            let todo: Vec<String> = all_md5s
                .iter()
                .filter(|md5| !progress.is_done(scope, md5))
                .cloned()
                .collect();
            log::info!(
                mode = scope.mode,
                rx = scope.rx,
                beatmaps = todo.len(),
                already_done = all_md5s.len() - todo.len(),
                dry_run = run.dry_run;
                "Starting beatmap recalculation",
            );
            recalculate_beatmaps(
                scope,
                todo,
                &deploy_args,
                Some(&progress),
                ctx.clone(),
                run.clone(),
                &mut totals,
            )
            .await;

            // Players kept submitting scores, and a submission between reading a beatmap and
            // writing it can leave it with two bests or a stale first place. Those beatmaps are
            // recalculated again from what is stored now.
            let scope_md5s: HashSet<String> = all_md5s.into_iter().collect();
            let mut since = started;
            for pass in 1..=MAX_CATCH_UP_PASSES {
                let pass_started = unix_time()?;
                let md5s: Vec<String> = beatmaps_with_scores_since(scope, since, ctx.clone())
                    .await?
                    .into_iter()
                    .filter(|md5| scope_md5s.contains(md5))
                    .collect();
                log::info!(mode = scope.mode, rx = scope.rx, pass = pass, beatmaps = md5s.len(); "Catching up with new scores");
                if md5s.is_empty() {
                    break;
                }
                recalculate_beatmaps(
                    scope,
                    md5s,
                    &deploy_args,
                    None,
                    ctx.clone(),
                    run.clone(),
                    &mut totals,
                )
                .await;
                since = pass_started;
            }

            failed_beatmaps += totals.failed.len();
            log::info!(
                mode = scope.mode,
                rx = scope.rx,
                beatmaps = totals.beatmaps,
                recalculated_scores = totals.recalculated_scores,
                changed_pp = totals.changed_pp,
                changed_statuses = totals.changed_statuses,
                moved_bests = totals.moved_bests,
                inconsistent_bests = totals.inconsistent_bests,
                changed_first_places = totals.changed_first_places,
                first_place_conflicts = totals.first_place_conflicts,
                affected_players = totals.affected_users.len(),
                failed_beatmaps = totals.failed.len(),
                failed_beatmap_md5s = totals.failed.iter().map(|(md5, _)| md5.as_str()).collect::<Vec<_>>().join(","),
                dry_run = run.dry_run;
                "Beatmap recalculation finished",
            );
        }

        if deploy_args.total_pp {
            let user_ids: Vec<i32> = if deploy_args.total_pp_only {
                find_affected_user_ids(scope.mode, scope.rx, ctx.clone(), &deploy_args.filters)
                    .await?
            } else {
                totals.affected_users.into_iter().collect()
            };
            log::info!(mode = scope.mode, rx = scope.rx, players = user_ids.len(); "Starting player recalculation");
            failed_players += recalculate_players(
                scope,
                user_ids,
                options.player_concurrency,
                ctx.clone(),
                run.clone(),
            )
            .await;
        }
    }

    log::info!(
        osu_files_read_locally = run.osu_files.read_locally.load(AtomicOrdering::Relaxed),
        osu_files_fetched = run.osu_files.fetched.load(AtomicOrdering::Relaxed),
        osu_files_of_another_version = run.osu_files.other_version.load(AtomicOrdering::Relaxed),
        failed_beatmaps = failed_beatmaps,
        failed_players = failed_players,
        dry_run = run.dry_run;
        "Recalculation finished",
    );

    if failed_beatmaps + failed_players > 0 {
        return Err(anyhow!(
            "{failed_beatmaps} beatmaps and {failed_players} players failed; their errors are logged above, and re-running with the same DEPLOY_PROGRESS_FILE retries them"
        ));
    }
    Ok(())
}

impl DeployFilters {
    /// Whether the filters select a score for new pp. Beatmap filters (mapper, beatmap ids)
    /// select whole beatmaps before this.
    fn selects(&self, score: &BeatmapScore) -> bool {
        self.mods_filter.is_none_or(|mods| score.mods & mods > 0)
            && self
                .neq_mods_filter
                .is_none_or(|mods| score.mods & mods == 0)
            && (!self.pp_zero || score.pp == 0.0)
            && self.after_time.is_none_or(|time| score.time >= time)
    }
}

fn recalculation_scopes(deploy_args: &DeployArgs) -> Vec<Scope> {
    let mut scopes = Vec::new();
    for &mode in &deploy_args.modes {
        // Mania has no relax or autopilot, and only osu!standard has autopilot
        for &rx in &deploy_args.relax_bits {
            if rx == 0 || (rx == 1 && mode != 3) || (rx == 2 && mode == 0) {
                scopes.push(Scope { mode, rx });
            }
        }
    }
    scopes
}

async fn preview_recalculation(deploy_args: &DeployArgs, ctx: Arc<Context>) -> anyhow::Result<()> {
    for scope in recalculation_scopes(deploy_args) {
        let (matching_scores, matching_beatmaps) = count_matching_scores_and_beatmaps(
            scope.mode,
            scope.rx,
            ctx.clone(),
            &deploy_args.filters,
        )
        .await?;

        log::info!(
            mode = scope.mode,
            rx = scope.rx,
            score_recalculation = !deploy_args.total_pp_only,
            total_pp_recalculation = deploy_args.total_pp,
            matching_scores = matching_scores,
            matching_beatmaps = matching_beatmaps;
            "Preview recalculation scope",
        );
    }

    log::info!("Preview complete; nothing was recalculated or written");
    Ok(())
}

fn dry_run_tracks_score_pp(deploy_args: &DeployArgs) -> bool {
    deploy_args.dry_run && deploy_args.total_pp && !deploy_args.total_pp_only
}

async fn validate_dry_run_tracking(
    deploy_args: &DeployArgs,
    ctx: Arc<Context>,
) -> anyhow::Result<()> {
    if !dry_run_tracks_score_pp(deploy_args) {
        return Ok(());
    }

    let mut matching_scores = 0;
    for scope in recalculation_scopes(deploy_args) {
        let (scope_scores, _) = count_matching_scores_and_beatmaps(
            scope.mode,
            scope.rx,
            ctx.clone(),
            &deploy_args.filters,
        )
        .await?;
        matching_scores += scope_scores;
    }

    if matching_scores > MAX_DRY_RUN_TRACKED_SCORE_PPS {
        return Err(anyhow!(
            "DEPLOY_DRY_RUN would need to retain {matching_scores} planned score PP values to simulate player stats; limit is {MAX_DRY_RUN_TRACKED_SCORE_PPS}. Use DEPLOY_PREVIEW=1, narrow the score filters, or dry-run without DEPLOY_TOTAL_PP."
        ));
    }

    Ok(())
}

struct DeployArgs {
    modes: Vec<i32>,
    relax_bits: Vec<i32>,
    total_pp_only: bool,
    total_pp: bool,
    preview: bool,
    dry_run: bool,
    filters: DeployFilters,
    options: RunOptions,
}

#[derive(Clone, Default)]
struct DeployFilters {
    mods_filter: Option<i32>,
    neq_mods_filter: Option<i32>,
    mapper_filter: Option<String>,
    map_filter: Option<Vec<i32>>,
    pp_zero: bool,
    after_time: Option<i32>,
}

impl DeployFilters {
    fn score_column(alias: Option<&str>, column: &str) -> String {
        if let Some(alias) = alias {
            format!("{alias}.{column}")
        } else {
            column.to_string()
        }
    }

    fn score_conditions(&self, alias: Option<&str>) -> String {
        let mut conditions = Vec::new();

        if let Some(mods_value) = self.mods_filter {
            conditions.push(format!(
                "({} & {}) > 0",
                Self::score_column(alias, "mods"),
                mods_value
            ));
        } else if let Some(neq_mods_value) = self.neq_mods_filter {
            conditions.push(format!(
                "({} & {}) = 0",
                Self::score_column(alias, "mods"),
                neq_mods_value
            ));
        }

        if self.pp_zero {
            conditions.push(format!("{} = 0", Self::score_column(alias, "pp")));
        }

        if let Some(after_time) = self.after_time {
            conditions.push(format!(
                "{} >= {}",
                Self::score_column(alias, "time"),
                after_time
            ));
        }

        if conditions.is_empty() {
            "".to_string()
        } else {
            format!("AND {}", conditions.join(" AND "))
        }
    }
}

async fn find_affected_user_ids(
    mode: i32,
    rx: i32,
    ctx: Arc<Context>,
    filters: &DeployFilters,
) -> anyhow::Result<Vec<i32>> {
    let scores_table = match rx {
        0 => "scores",
        1 => "scores_relax",
        2 => "scores_ap",
        _ => unreachable!(),
    };
    let score_conditions = filters.score_conditions(Some("s"));

    let user_ids: Vec<i32> = if let Some(mapper_filter) = &filters.mapper_filter {
        sqlx::query_scalar(&format!(
            "SELECT DISTINCT s.userid FROM {} s INNER JOIN beatmaps b USING(beatmap_md5)
            WHERE s.completed IN (2, 3) AND s.play_mode = ? {} AND b.file_name LIKE ?",
            scores_table, score_conditions,
        ))
        .bind(mode)
        .bind(format!("%({mapper_filter})%"))
        .fetch_all(ctx.database.get().await?.deref_mut())
        .await?
    } else if let Some(map_filter) = &filters.map_filter {
        let formatted_beatmap_ids = format!(
            "({})",
            map_filter
                .iter()
                .map(|map| map.to_string())
                .collect::<Vec<String>>()
                .join(",")
        );
        sqlx::query_scalar(&format!(
            "SELECT DISTINCT s.userid FROM {} s INNER JOIN beatmaps b USING(beatmap_md5)
            WHERE s.completed IN (2, 3) AND s.play_mode = ? {} AND b.beatmap_id IN {}",
            scores_table, score_conditions, formatted_beatmap_ids
        ))
        .bind(mode)
        .fetch_all(ctx.database.get().await?.deref_mut())
        .await?
    } else {
        sqlx::query_scalar(&format!(
            "SELECT DISTINCT s.userid FROM {} s
            WHERE s.completed IN (2, 3) AND s.play_mode = ? {}",
            scores_table, score_conditions,
        ))
        .bind(mode)
        .fetch_all(ctx.database.get().await?.deref_mut())
        .await?
    };

    Ok(user_ids)
}

async fn count_matching_scores_and_beatmaps(
    mode: i32,
    rx: i32,
    ctx: Arc<Context>,
    filters: &DeployFilters,
) -> anyhow::Result<(i64, i64)> {
    let scores_table = match rx {
        0 => "scores",
        1 => "scores_relax",
        2 => "scores_ap",
        _ => unreachable!(),
    };
    let score_conditions = filters.score_conditions(Some("s"));

    let counts: (i64, i64) = if let Some(mapper_filter) = &filters.mapper_filter {
        sqlx::query_as(&format!(
            "SELECT COUNT(s.id), COUNT(DISTINCT s.beatmap_md5)
            FROM {} s INNER JOIN beatmaps b USING(beatmap_md5)
            WHERE s.completed IN (2, 3) AND s.play_mode = ? {} AND b.file_name LIKE ?",
            scores_table, score_conditions,
        ))
        .bind(mode)
        .bind(format!("%({mapper_filter})%"))
        .fetch_one(ctx.database.get().await?.deref_mut())
        .await?
    } else if let Some(map_filter) = &filters.map_filter {
        let formatted_beatmap_ids = format!(
            "({})",
            map_filter
                .iter()
                .map(|map| map.to_string())
                .collect::<Vec<String>>()
                .join(",")
        );
        sqlx::query_as(&format!(
            "SELECT COUNT(s.id), COUNT(DISTINCT s.beatmap_md5)
            FROM {} s INNER JOIN beatmaps b USING(beatmap_md5)
            WHERE s.completed IN (2, 3) AND s.play_mode = ? {} AND b.beatmap_id IN {}",
            scores_table, score_conditions, formatted_beatmap_ids
        ))
        .bind(mode)
        .fetch_one(ctx.database.get().await?.deref_mut())
        .await?
    } else {
        sqlx::query_as(&format!(
            "SELECT COUNT(s.id), COUNT(DISTINCT s.beatmap_md5)
            FROM {} s
            WHERE s.completed IN (2, 3) AND s.play_mode = ? {}",
            scores_table, score_conditions,
        ))
        .bind(mode)
        .fetch_one(ctx.database.get().await?.deref_mut())
        .await?
    };

    Ok(counts)
}

fn deploy_after_time_from_env() -> anyhow::Result<Option<i32>> {
    let after_time_str = std::env::var("DEPLOY_AFTER_TIME").ok();
    let after_date_str = std::env::var("DEPLOY_AFTER_DATE").ok();

    if after_time_str.is_some() && after_date_str.is_some() {
        return Err(anyhow!(
            "DEPLOY_AFTER_TIME and DEPLOY_AFTER_DATE cannot both be set"
        ));
    }

    if let Some(after_time_str) = after_time_str {
        return after_time_str
            .trim()
            .parse::<i32>()
            .map(Some)
            .map_err(|_| anyhow!("failed to parse DEPLOY_AFTER_TIME"));
    }

    if let Some(after_date_str) = after_date_str {
        let after_date = chrono::NaiveDate::parse_from_str(after_date_str.trim(), "%Y-%m-%d")
            .map_err(|_| anyhow!("failed to parse DEPLOY_AFTER_DATE as YYYY-MM-DD"))?;
        let after_time = after_date
            .and_hms_opt(0, 0, 0)
            .ok_or_else(|| anyhow!("failed to build DEPLOY_AFTER_DATE timestamp"))?
            .and_utc()
            .timestamp();
        let after_time = after_time
            .try_into()
            .map_err(|_| anyhow!("DEPLOY_AFTER_DATE is outside the supported timestamp range"))?;

        return Ok(Some(after_time));
    }

    Ok(None)
}

fn deploy_args_from_env() -> anyhow::Result<DeployArgs> {
    let modes_str = std::env::var("DEPLOY_MODES")?;
    let relax_bits_str = std::env::var("DEPLOY_RELAX_BITS")?;
    let total_pp_only_str = std::env::var("DEPLOY_TOTAL_PP_ONLY").unwrap_or("".to_string());
    let total_pp_str = std::env::var("DEPLOY_TOTAL_PP").unwrap_or("".to_string());
    let preview = std::env::var("DEPLOY_PREVIEW")
        .unwrap_or_default()
        .to_lowercase()
        .trim()
        == "1";
    let dry_run = std::env::var("DEPLOY_DRY_RUN")
        .unwrap_or_default()
        .to_lowercase()
        .trim()
        == "1";
    let mods_filter_str = std::env::var("DEPLOY_MODS_FILTER").ok();
    let neq_mods_filter_str = std::env::var("DEPLOY_NEQ_MODS_FILTER").ok();
    let mapper_filter_str = std::env::var("DEPLOY_MAPPER_FILTER").ok();
    let map_filter_str = std::env::var("DEPLOY_MAP_FILTER").ok();
    let pp_zero = std::env::var("DEPLOY_PP_ZERO")
        .unwrap_or_default()
        .to_lowercase()
        .trim()
        == "1";
    let after_time = deploy_after_time_from_env()?;

    if preview && dry_run {
        return Err(anyhow!(
            "DEPLOY_PREVIEW and DEPLOY_DRY_RUN cannot both be set"
        ));
    }

    Ok(DeployArgs {
        modes: modes_str
            .trim()
            .split(',')
            .map(|s| s.parse::<i32>().expect("failed to parse mode"))
            .collect::<Vec<_>>(),
        relax_bits: relax_bits_str
            .trim()
            .split(',')
            .map(|s| s.parse::<i32>().expect("failed to parse relax bits"))
            .collect::<Vec<_>>(),
        total_pp_only: total_pp_only_str.to_lowercase().trim() == "1",
        total_pp: total_pp_str.to_lowercase().trim() == "1",
        preview,
        dry_run,
        options: RunOptions::from_env()?,
        filters: DeployFilters {
            mods_filter: mods_filter_str
                .map(|mods| mods.trim().parse::<i32>().expect("failed to parse mods")),
            neq_mods_filter: neq_mods_filter_str
                .map(|mods| mods.trim().parse::<i32>().expect("failed to parse mods")),
            mapper_filter: mapper_filter_str,
            map_filter: map_filter_str.map(|map_filter| {
                map_filter
                    .trim()
                    .split(',')
                    .map(|map_filter| map_filter.parse::<i32>().expect("failed to parse map"))
                    .collect::<Vec<_>>()
            }),
            pp_zero,
            after_time,
        },
    })
}

fn deploy_args_from_input() -> anyhow::Result<DeployArgs> {
    print!("Enter the modes (comma delimited) to deploy: ");
    std::io::stdout().flush()?;

    let mut modes_str = String::new();
    std::io::stdin().read_line(&mut modes_str)?;
    let modes = modes_str
        .trim()
        .split(',')
        .map(|s| s.parse::<i32>().expect("failed to parse mode"))
        .collect::<Vec<_>>();

    print!("\n");
    std::io::stdout().flush()?;

    print!("Enter the relax bits (comma delimited) to deploy: ");
    std::io::stdout().flush()?;

    let mut relax_str = String::new();
    std::io::stdin().read_line(&mut relax_str)?;
    let relax_bits = relax_str
        .trim()
        .split(',')
        .map(|s| s.parse::<i32>().expect("failed to parse relax bits"))
        .collect::<Vec<_>>();

    print!("\n");
    std::io::stdout().flush()?;

    print!("Total PP recalc only (y/n): ");
    std::io::stdout().flush()?;

    let mut total_only_str = String::new();
    std::io::stdin().read_line(&mut total_only_str)?;
    let total_only = total_only_str.to_lowercase().trim() == "y";

    print!("\n");
    std::io::stdout().flush()?;

    print!("Total PP (y/n): ");
    std::io::stdout().flush()?;

    let mut total_str = String::new();
    std::io::stdin().read_line(&mut total_str)?;
    let total = total_str.to_lowercase().trim() == "y";

    print!("\n");
    std::io::stdout().flush()?;

    print!("Mod value recalc only (y/n): ");
    std::io::stdout().flush()?;

    let mut mod_recalc_value_only_str = String::new();
    std::io::stdin().read_line(&mut mod_recalc_value_only_str)?;
    let mod_recalc_value_only = mod_recalc_value_only_str.to_lowercase().trim() == "y";

    print!("\n");
    std::io::stdout().flush()?;

    let mut mods_value: Option<i32> = None;
    if mod_recalc_value_only {
        print!("Mods value (int): ");
        std::io::stdout().flush()?;

        let mut mods_value_str = String::new();
        std::io::stdin().read_line(&mut mods_value_str)?;
        mods_value = Some(
            mods_value_str
                .trim()
                .parse::<i32>()
                .expect("failed to parse mods"),
        );

        print!("\n");
        std::io::stdout().flush()?;
    }

    print!("Neq mod value recalc only (y/n): ");
    std::io::stdout().flush()?;

    let mut neq_mod_recalc_value_only_str = String::new();
    std::io::stdin().read_line(&mut neq_mod_recalc_value_only_str)?;
    let neq_mod_recalc_value_only = neq_mod_recalc_value_only_str.to_lowercase().trim() == "y";

    print!("\n");
    std::io::stdout().flush()?;

    let mut neq_mods_value: Option<i32> = None;
    if neq_mod_recalc_value_only {
        print!("Neq mods value (int): ");
        std::io::stdout().flush()?;

        let mut neq_mods_value_str = String::new();
        std::io::stdin().read_line(&mut neq_mods_value_str)?;
        neq_mods_value = Some(
            neq_mods_value_str
                .trim()
                .parse::<i32>()
                .expect("failed to parse mods"),
        );

        print!("\n");
        std::io::stdout().flush()?;
    }

    print!("Mapper recalc only (y/n): ");
    std::io::stdout().flush()?;

    let mut mapper_recalc_only_str = String::new();
    std::io::stdin().read_line(&mut mapper_recalc_only_str)?;
    let mapper_recalc_only = mapper_recalc_only_str.to_lowercase().trim() == "y";

    print!("\n");
    std::io::stdout().flush()?;

    let mut mapper_filter: Option<String> = None;
    if mapper_recalc_only {
        print!("Mappers (comma delimited string): ");
        std::io::stdout().flush()?;

        let mut mapper_str = String::new();
        std::io::stdin().read_line(&mut mapper_str)?;
        mapper_filter = Some(mapper_str.trim().to_string());

        print!("\n");
        std::io::stdout().flush()?;
    }

    print!("Map recalc only (y/n): ");
    std::io::stdout().flush()?;

    let mut map_recalc_only_str = String::new();
    std::io::stdin().read_line(&mut map_recalc_only_str)?;
    let map_recalc_only = map_recalc_only_str.to_lowercase().trim() == "y";

    print!("\n");
    std::io::stdout().flush()?;

    let mut map_filter: Option<Vec<i32>> = None;
    if map_recalc_only {
        print!("Maps (comma delimited IDs): ");
        std::io::stdout().flush()?;

        let mut map_str = String::new();
        std::io::stdin().read_line(&mut map_str)?;
        map_filter = Some(
            map_str
                .trim()
                .split(',')
                .map(|s| s.parse::<i32>().expect("failed to parse map"))
                .collect::<Vec<_>>(),
        );

        print!("\n");
        std::io::stdout().flush()?;
    }

    Ok(DeployArgs {
        modes,
        relax_bits,
        total_pp_only: total_only,
        total_pp: total,
        preview: false,
        dry_run: false,
        options: RunOptions::interactive_defaults(),
        filters: DeployFilters {
            mods_filter: mods_value,
            neq_mods_filter: neq_mods_value,
            mapper_filter,
            map_filter,
            ..Default::default()
        },
    })
}

fn retrieve_deploy_args() -> anyhow::Result<DeployArgs> {
    let env_requested = std::env::vars().any(|(key, _)| key.starts_with("DEPLOY_"));

    if env_requested {
        deploy_args_from_env()
    } else {
        deploy_args_from_input()
    }
}
