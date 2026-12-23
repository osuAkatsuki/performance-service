//! The `deploy` component recalculates scores beatmap by beatmap: their pp, each player's best
//! score and the beatmap's first place. Then it recalculates the stats of every player whose
//! scores changed. It runs while players keep submitting scores.

pub(crate) mod beatmap;
pub(crate) mod leaderboards;
mod osu_files;
pub(crate) mod players;
pub(crate) mod rules;
pub(crate) mod shared_redis;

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
use beatmap::{BeatmapOutcome, Change, FirstPlace, FirstPlaceChange, StatsChange};
use osu_files::OsuFiles;
use shared_redis::SharedRedis;

const MAX_DRY_RUN_PLANNED_SCORES: i64 = 100_000;
/// Beatmaps that may have raced a submission are recalculated again, until none did or this many
/// passes ran.
pub(crate) const MAX_CATCH_UP_PASSES: usize = 5;
/// How far a racing submission's stored time can be from its beatmap's recalculation: score-service
/// stores the time it inserts the score, after reading the player's best and before writing the
/// first place, with a few database queries between them (score-service-rs a889166,
/// `src/usecases/scores.rs`). 30 seconds leaves a wide margin over those.
pub(crate) const RACE_MARGIN_SECONDS: i32 = 30;
const PROGRESS_LOG_INTERVAL: usize = 1000;
/// A beatmap whose transaction MySQL rolls back to break a deadlock is recalculated again, up to
/// this many times in all. Beatmaps lock the `user_stats` rows of the players they share in the
/// same order, so only a submission can be the other side.
const MAX_ATTEMPTS: usize = 3;

/// A game mode with relax, autopilot or neither: a scores table and its stats.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Scope {
    pub mode: i32,
    pub rx: i32,
}

impl Scope {
    /// Every scope there is: relax has no mania, and autopilot only has standard
    pub const ALL: [Self; 8] = [
        Self { mode: 0, rx: 0 },
        Self { mode: 1, rx: 0 },
        Self { mode: 2, rx: 0 },
        Self { mode: 3, rx: 0 },
        Self { mode: 0, rx: 1 },
        Self { mode: 1, rx: 1 },
        Self { mode: 2, rx: 1 },
        Self { mode: 0, rx: 2 },
    ];

    pub fn scores_table(self) -> &'static str {
        match self.rx {
            0 => "scores",
            1 => "scores_relax",
            _ => "scores_ap",
        }
    }

    pub fn is_mania(self) -> bool {
        self.mode == 3
    }

    /// The `user_stats.mode` of the scope
    pub fn stats_mode(self) -> i32 {
        self.mode + 4 * self.rx
    }

    /// The Redis key of the scope's global leaderboard
    pub fn leaderboard(self) -> String {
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
        format!("ripple:{board}:{mode}")
    }

    /// The Redis key of a country's leaderboard. Players of an unknown country have none.
    pub fn country_leaderboard(self, country: &str) -> Option<String> {
        (country != "XX").then(|| format!("{}:{}", self.leaderboard(), country.to_lowercase()))
    }
}

/// Settings that change how a run works, not what it recalculates.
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
}

/// The pp and status a dry run would have given each score it changed
type PlannedChanges = HashMap<i64, (Option<f32>, Option<i32>)>;

pub struct RecalculationRun {
    dry_run: bool,
    osu_files: OsuFiles,
    /// score-service's automatic-restriction caps, by mode
    pp_caps: HashMap<i32, PpCaps>,
    /// In a dry run, the pp and statuses it would have written, for the players' stats
    planned: Option<Mutex<PlannedChanges>>,
    change_log: Option<ChangeLog>,
    progress: Progress,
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
        if planned.len() as i64 >= MAX_DRY_RUN_PLANNED_SCORES && !planned.contains_key(&score_id) {
            return Err(anyhow!(
                "the dry run would keep more than {MAX_DRY_RUN_PLANNED_SCORES} planned changes; narrow the filters or dry-run without DEPLOY_TOTAL_PP"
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

/// The pp at which score-service restricts a submitting player automatically (`pp_limits`), in
/// one mode. score-service-rs `src/usecases/performance_caps.rs` picks the cap the same way.
#[derive(sqlx::FromRow)]
pub struct PpCaps {
    gamemode: i64,
    pp: i64,
    relax_pp: i64,
    autopilot_pp: i64,
    flashlight_pp: i64,
    relax_flashlight_pp: i64,
    autopilot_flashlight_pp: i64,
}

impl PpCaps {
    pub fn cap(&self, rx: i32, mods: i32) -> f32 {
        let flashlight = mods & FLASHLIGHT != 0;
        let cap = match (rx, flashlight) {
            (0, false) => self.pp,
            (0, true) => self.flashlight_pp,
            (1, false) => self.relax_pp,
            (1, true) => self.relax_flashlight_pp,
            (_, false) => self.autopilot_pp,
            (_, true) => self.autopilot_flashlight_pp,
        };
        cap as f32
    }
}

const FLASHLIGHT: i32 = 1 << 10;

pub(crate) async fn load_pp_caps(scopes: &[Scope], ctx: Arc<Context>) -> anyhow::Result<HashMap<i32, PpCaps>> {
    let caps: Vec<PpCaps> = sqlx::query_as(
        "SELECT CAST(gamemode AS SIGNED) AS gamemode, CAST(pp AS SIGNED) AS pp,
            CAST(relax_pp AS SIGNED) AS relax_pp, CAST(autopilot_pp AS SIGNED) AS autopilot_pp,
            CAST(flashlight_pp AS SIGNED) AS flashlight_pp,
            CAST(relax_flashlight_pp AS SIGNED) AS relax_flashlight_pp,
            CAST(autopilot_flashlight_pp AS SIGNED) AS autopilot_flashlight_pp
        FROM pp_limits",
    )
    .fetch_all(ctx.database.get().await?.deref_mut())
    .await?;
    let caps: HashMap<i32, PpCaps> = caps
        .into_iter()
        .map(|caps| (caps.gamemode as i32, caps))
        .collect();
    if let Some(scope) = scopes.iter().find(|scope| !caps.contains_key(&scope.mode)) {
        return Err(anyhow!("pp_limits has no row for mode {}", scope.mode));
    }
    Ok(caps)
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
        pp_changes: &[Change<f32>],
        status_changes: &[Change<i32>],
        stats_changes: &[StatsChange],
        first_place_change: Option<&FirstPlaceChange>,
    ) -> anyhow::Result<()> {
        let table = scope.scores_table();
        use std::fmt::Write as _;

        // One write per beatmap, so a failed write cuts off at most its own lines
        let mut lines = String::new();
        for Change { score_id, old, new } in pp_changes {
            writeln!(lines, "pp\t{table}\t{score_id}\t{old}\t{new}")?;
        }
        for Change { score_id, old, new } in status_changes {
            writeln!(lines, "completed\t{table}\t{score_id}\t{old}\t{new}")?;
        }
        for change in stats_changes {
            writeln!(
                lines,
                "stats\t{}\t{}\t{}\t{}\t{}",
                scope.stats_mode(),
                change.user_id,
                change.ranked_score,
                change.old_grade.map_or("-", |grade| grade.column()),
                change.new_grade.column(),
            )?;
        }
        if let Some(change) = first_place_change {
            let holder = |first_place: Option<FirstPlace>| match first_place {
                Some(FirstPlace { score_id, user_id }) => format!("{score_id}\t{user_id}"),
                None => "-\t-".to_owned(),
            };
            writeln!(
                lines,
                "first_place\t{beatmap_md5}\t{}\t{}\t{}\t{}",
                scope.mode,
                scope.rx,
                holder(change.old),
                holder(change.new),
            )?;
        }
        let mut file = self.file.lock().await;
        file.write_all(lines.as_bytes())?;
        file.flush()?;
        Ok(())
    }
}

/// When a beatmap's recalculation started and committed, in Unix seconds.
#[derive(Clone, Copy, Debug)]
struct Window {
    started: i32,
    finished: i32,
}

impl Window {
    /// Whether a score stored at this time may have been submitted while the beatmap was
    /// recalculated, so that one of the two wrote from a stale read: two bests, or a stale first
    /// place.
    fn may_have_raced(self, score_time: i32) -> bool {
        score_time >= self.started - RACE_MARGIN_SECONDS
            && score_time <= self.finished + RACE_MARGIN_SECONDS
    }
}

/// The players whose scores a run is changing, and the beatmaps it finished and when, so that a
/// stopped run can resume where it was, recalculate those players, and still catch up with
/// submissions that raced the beatmaps it finished. A beatmap's players are recorded before its
/// transaction commits, and the beatmap after, so a stop between them only redoes the beatmap.
///
/// Its lines are `players <mode> <rx> <user_id,...>` and
/// `beatmap <mode> <rx> <beatmap_md5> <started> <finished>`, each written in one write.
pub struct Progress {
    done: HashMap<(i32, i32), ScopeProgress>,
    file: Option<Mutex<std::fs::File>>,
}

#[derive(Clone, Default)]
struct ScopeProgress {
    windows: HashMap<String, Window>,
    affected_users: HashSet<i32>,
}

impl Progress {
    fn open(path: Option<&PathBuf>) -> anyhow::Result<Self> {
        let Some(path) = path else {
            return Ok(Self {
                done: HashMap::new(),
                file: None,
            });
        };

        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(e.into()),
        };
        // A last line without its newline was cut off by a stopped run or a full disk: whatever
        // it recorded is redone.
        let complete = text.rfind('\n').map_or(0, |end| end + 1);
        if complete < text.len() {
            log::warn!(line = &text[complete..]; "Ignoring the progress file's last line: its write was cut off");
        }

        let mut done: HashMap<(i32, i32), ScopeProgress> = HashMap::new();
        for (number, line) in text[..complete].lines().enumerate() {
            let fields: Vec<&str> = line.split(' ').collect();
            let invalid = || {
                anyhow!(
                    "{}:{}: expected `players mode rx user_ids` or `beatmap mode rx beatmap_md5 started finished`, got {line:?}",
                    path.display(),
                    number + 1
                )
            };
            match fields[..] {
                ["players", mode, rx, users] => {
                    let scope = done.entry((mode.parse()?, rx.parse()?)).or_default();
                    for user_id in users.split(',') {
                        scope
                            .affected_users
                            .insert(user_id.parse().map_err(|_| invalid())?);
                    }
                }
                ["beatmap", mode, rx, beatmap_md5, started, finished] => {
                    let window = Window {
                        started: started.parse().map_err(|_| invalid())?,
                        finished: finished.parse().map_err(|_| invalid())?,
                    };
                    done.entry((mode.parse()?, rx.parse()?))
                        .or_default()
                        .windows
                        .insert(beatmap_md5.to_owned(), window);
                }
                _ => return Err(invalid()),
            }
        }

        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?;
        file.set_len(complete as u64)?;
        Ok(Self {
            done,
            file: Some(Mutex::new(file)),
        })
    }

    /// What earlier runs did in a scope.
    fn done(&self, scope: Scope) -> ScopeProgress {
        self.done
            .get(&(scope.mode, scope.rx))
            .cloned()
            .unwrap_or_default()
    }

    /// Records players whose scores are about to change, so a resumed run recalculates them.
    pub async fn record_players(&self, scope: Scope, user_ids: &[i32]) -> anyhow::Result<()> {
        if user_ids.is_empty() {
            return Ok(());
        }
        let ids: Vec<String> = user_ids.iter().map(i32::to_string).collect();
        self.write_line(format!(
            "players {} {} {}\n",
            scope.mode,
            scope.rx,
            ids.join(",")
        ))
        .await
    }

    async fn mark_done(
        &self,
        scope: Scope,
        beatmap_md5: &str,
        window: Window,
    ) -> anyhow::Result<()> {
        self.write_line(format!(
            "beatmap {} {} {beatmap_md5} {} {}\n",
            scope.mode, scope.rx, window.started, window.finished
        ))
        .await
    }

    async fn write_line(&self, line: String) -> anyhow::Result<()> {
        if let Some(file) = &self.file {
            file.lock().await.write_all(line.as_bytes())?;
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
    scores_reaching_cap: usize,
    unknown_beatmaps: usize,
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
        self.scores_reaching_cap += outcome.scores_reaching_cap;
        self.unknown_beatmaps += usize::from(outcome.unknown_beatmap);
    }
}

fn is_deadlock(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<sqlx::Error>()
        .and_then(sqlx::Error::as_database_error)
        .and_then(|error| error.code())
        .is_some_and(|code| code == "40001")
}

pub(crate) fn unix_time() -> anyhow::Result<i32> {
    Ok(SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)?
        .as_secs()
        .try_into()?)
}

/// The beatmaps with scores the filters select, the one whose best selected score is worth the
/// most first. Without score filters, also the beatmaps with only a first place.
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

    // Without score filters every leaderboard is visited, including those whose first place
    // outlived all their passed scores
    let first_place_only = if score_conditions.is_empty() {
        format!(
            "UNION ALL
            SELECT f.beatmap_md5, 0 AS top FROM scores_first f {join}
            WHERE f.mode = ? AND f.rx = ? {beatmap_condition}"
        )
    } else {
        String::new()
    };
    let query = format!(
        "SELECT beatmap_md5 FROM (
            SELECT s.beatmap_md5, MAX(s.pp) AS top FROM {table} s {join}
            WHERE s.completed IN (2, 3) AND s.play_mode = ? {score_conditions} {beatmap_condition}
            GROUP BY s.beatmap_md5
            {first_place_only}
        ) beatmaps_to_recalculate
        GROUP BY beatmap_md5
        ORDER BY MAX(top) DESC"
    );
    let mut query = sqlx::query_as(&query).bind(scope.mode);
    if let Some(mapper) = &filters.mapper_filter {
        query = query.bind(format!("%({mapper})%"));
    }
    if score_conditions.is_empty() {
        query = query.bind(scope.mode).bind(scope.rx);
        if let Some(mapper) = &filters.mapper_filter {
            query = query.bind(format!("%({mapper})%"));
        }
    }
    let md5s: Vec<(String,)> = query
        .fetch_all(ctx.database.get().await?.deref_mut())
        .await?;

    Ok(md5s.into_iter().map(|(md5,)| md5).collect())
}

/// Sleeps until `time` is more than RACE_MARGIN_SECONDS ago, so every write of a submission stored
/// at `time` has happened.
pub(crate) async fn wait_out_race_margin(time: i32) -> anyhow::Result<()> {
    let seconds = time + RACE_MARGIN_SECONDS + 1 - unix_time()?;
    if let Ok(seconds) = u64::try_from(seconds) {
        tokio::time::sleep(std::time::Duration::from_secs(seconds)).await;
    }
    Ok(())
}

/// The recalculated beatmaps with a passed score stored while they were recalculated. Returns once
/// every write of those submissions has happened, so recalculating the beatmaps again reads them.
async fn beatmaps_that_may_have_raced(
    scope: Scope,
    windows: &HashMap<String, Window>,
    ctx: Arc<Context>,
) -> anyhow::Result<Vec<String>> {
    let (Some(earliest), Some(latest)) = (
        windows.values().map(|window| window.started).min(),
        windows.values().map(|window| window.finished).max(),
    ) else {
        return Ok(Vec::new());
    };
    wait_out_race_margin(latest).await?;
    let scores: Vec<(String, i32)> = sqlx::query_as(&format!(
        "SELECT beatmap_md5, time FROM {} WHERE completed IN (2, 3) AND time BETWEEN ? AND ? AND play_mode = ?",
        scope.scores_table()
    ))
    .bind(earliest - RACE_MARGIN_SECONDS)
    .bind(latest + RACE_MARGIN_SECONDS)
    .bind(scope.mode)
    .fetch_all(ctx.database.get().await?.deref_mut())
    .await?;

    let raced: Vec<(String, i32)> = scores
        .into_iter()
        .filter(|(md5, time)| {
            windows
                .get(md5)
                .is_some_and(|window| window.may_have_raced(*time))
        })
        .collect();
    if let Some(latest_racing_score) = raced.iter().map(|(_, time)| *time).max() {
        wait_out_race_margin(latest_racing_score).await?;
    }
    let md5s: HashSet<String> = raced.into_iter().map(|(md5, _)| md5).collect();
    Ok(md5s.into_iter().collect())
}

async fn recalculate_beatmaps(
    scope: Scope,
    md5s: Vec<String>,
    deploy_args: &DeployArgs,
    ctx: Arc<Context>,
    run: Arc<RecalculationRun>,
    totals: &mut ScopeTotals,
) -> HashMap<String, Window> {
    let total = md5s.len();
    let mut windows = HashMap::new();
    let started = Instant::now();
    let filters = Arc::new(deploy_args.filters.clone());

    let mut outcomes = futures::stream::iter(md5s)
        .map(|md5| {
            let (ctx, run, filters) = (ctx.clone(), run.clone(), filters.clone());
            async move {
                let result = async {
                    let started = unix_time()?;
                    let outcome = tokio::spawn({
                        let md5 = md5.clone();
                        async move {
                            let mut attempt = 1;
                            loop {
                                let result = beatmap::recalculate_beatmap(
                                    &md5,
                                    scope,
                                    &filters,
                                    ctx.clone(),
                                    &run,
                                )
                                .await;
                                match result {
                                    Err(e) if attempt < MAX_ATTEMPTS && is_deadlock(&e) => {
                                        log::warn!(beatmap_md5 = md5.as_str(), attempt = attempt; "Recalculating beatmap lost a deadlock; retrying");
                                        attempt += 1;
                                    }
                                    result => break result,
                                }
                            }
                        }
                    })
                    .await??;
                    let window = Window {
                        started,
                        finished: unix_time()?,
                    };
                    anyhow::Ok((outcome, window))
                }
                .await;
                (md5, result)
            }
        })
        .buffer_unordered(deploy_args.options.beatmap_concurrency.max(1));

    let mut processed = 0;
    while let Some((md5, result)) = outcomes.next().await {
        processed += 1;
        match result {
            Ok((outcome, window)) => {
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
                // Committed but not recorded as done: a resumed run redoes it, which changes nothing
                if let Err(e) = run.progress.mark_done(scope, &md5, window).await {
                    log::error!(beatmap_md5 = md5.as_str(), error = e.to_string(); "Recording progress failed");
                    totals
                        .failed
                        .push((md5.clone(), format!("recording progress failed: {e}")));
                }
                totals.add(outcome);
                windows.insert(md5, window);
            }
            Err(e) => {
                log::error!(beatmap_md5 = md5.as_str(), mode = scope.mode, rx = scope.rx, error = format!("{e:#}"); "Recalculating beatmap failed");
                totals.failed.push((md5, format!("{e:#}")));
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
    windows
}

async fn recalculate_players(
    scope: Scope,
    user_ids: Vec<i32>,
    concurrency: usize,
    ctx: Arc<Context>,
    run: Arc<RecalculationRun>,
) -> usize {
    let redis = Arc::new(SharedRedis::new(ctx.redis.clone()));
    let total = user_ids.len();
    let mut results = futures::stream::iter(user_ids)
        .map(|user_id| {
            let (ctx, redis, run) = (ctx.clone(), redis.clone(), run.clone());
            async move {
                let result = tokio::spawn(async move {
                    players::recalculate_total_pp(user_id, scope, ctx, &redis, &run).await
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
        pp_caps: load_pp_caps(&recalculation_scopes(&deploy_args), ctx.clone()).await?,
        planned: dry_run_plans_scores(&deploy_args).then(|| Mutex::new(HashMap::new())),
        change_log: options
            .changes_file
            .as_ref()
            .map(ChangeLog::open)
            .transpose()?,
        progress: Progress::open(options.progress_file.as_ref())?,
    });

    if run.dry_run {
        log::info!("Dry run started; score, status, stats, first place, leaderboard, and cache writes will be logged but not performed");
    }

    let mut failed_beatmaps = 0;
    let mut failed_players = 0;
    for scope in recalculation_scopes(&deploy_args) {
        let mut totals = ScopeTotals::default();

        if !deploy_args.total_pp_only {
            let all_md5s =
                beatmaps_to_recalculate(scope, &deploy_args.filters, ctx.clone()).await?;
            let done = run.progress.done(scope);
            let mut windows = done.windows;
            totals.affected_users.extend(done.affected_users);
            let todo: Vec<String> = all_md5s
                .iter()
                .filter(|md5| !windows.contains_key(*md5))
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
            windows.extend(
                recalculate_beatmaps(
                    scope,
                    todo,
                    &deploy_args,
                    ctx.clone(),
                    run.clone(),
                    &mut totals,
                )
                .await,
            );

            // Players kept submitting scores, and a submission that raced a beatmap's
            // recalculation can leave it with two bests or a stale first place. Those beatmaps are
            // recalculated again from what is stored now. A dry run writes nothing to race.
            let mut raced = if run.dry_run {
                Vec::new()
            } else {
                beatmaps_that_may_have_raced(scope, &windows, ctx.clone()).await?
            };
            for pass in 1..=MAX_CATCH_UP_PASSES {
                if raced.is_empty() {
                    break;
                }
                log::info!(mode = scope.mode, rx = scope.rx, pass = pass, beatmaps = raced.len(); "Recalculating beatmaps that may have raced a submission");
                let windows = recalculate_beatmaps(
                    scope,
                    raced,
                    &deploy_args,
                    ctx.clone(),
                    run.clone(),
                    &mut totals,
                )
                .await;
                raced = beatmaps_that_may_have_raced(scope, &windows, ctx.clone()).await?;
            }
            for md5 in raced {
                log::error!(beatmap_md5 = md5.as_str(), mode = scope.mode, rx = scope.rx, passes = MAX_CATCH_UP_PASSES; "Beatmap may still have raced a submission");
                totals
                    .failed
                    .push((md5, "may still have raced a submission".to_owned()));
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
                scores_reaching_cap = totals.scores_reaching_cap,
                unknown_beatmaps = totals.unknown_beatmaps,
                affected_players = totals.affected_users.len(),
                failed_beatmaps = totals.failed.len(),
                failed_beatmap_md5s = totals.failed.iter().map(|(md5, _)| md5.as_str()).collect::<Vec<_>>().join(","),
                dry_run = run.dry_run;
                "Beatmap recalculation finished",
            );
        }

        if deploy_args.total_pp {
            let user_ids: Vec<i32> = if deploy_args.total_pp_only {
                find_affected_user_ids(scope, ctx.clone(), &deploy_args.filters).await?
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
            "{failed_beatmaps} beatmaps and {failed_players} players failed; their errors are logged above. Re-running with the same DEPLOY_PROGRESS_FILE retries the failed beatmaps and recalculates the players again"
        ));
    }
    Ok(())
}

fn recalculation_scopes(deploy_args: &DeployArgs) -> Vec<Scope> {
    let mut scopes = Vec::new();
    for &mode in &deploy_args.modes {
        for &rx in &deploy_args.relax_bits {
            let scope = Scope { mode, rx };
            if Scope::ALL.contains(&scope) {
                scopes.push(scope);
            }
        }
    }
    scopes
}

async fn preview_recalculation(deploy_args: &DeployArgs, ctx: Arc<Context>) -> anyhow::Result<()> {
    for scope in recalculation_scopes(deploy_args) {
        let (matching_scores, matching_beatmaps) =
            count_matching_scores_and_beatmaps(scope, ctx.clone(), &deploy_args.filters).await?;

        log::info!(
            mode = scope.mode,
            rx = scope.rx,
            score_recalculation = !deploy_args.total_pp_only,
            keep_pp = deploy_args.filters.keep_pp,
            total_pp_recalculation = deploy_args.total_pp,
            matching_scores = matching_scores,
            matching_beatmaps = matching_beatmaps;
            "Preview recalculation scope",
        );
    }

    log::info!("Preview complete; nothing was recalculated or written");
    Ok(())
}

fn dry_run_plans_scores(deploy_args: &DeployArgs) -> bool {
    deploy_args.dry_run && deploy_args.total_pp && !deploy_args.total_pp_only
}

async fn validate_dry_run_tracking(
    deploy_args: &DeployArgs,
    ctx: Arc<Context>,
) -> anyhow::Result<()> {
    // Keeping pp plans only status changes, too few to estimate from the scores; the limit on
    // planned changes still applies as they are made
    if !dry_run_plans_scores(deploy_args) || deploy_args.filters.keep_pp {
        return Ok(());
    }

    let mut matching_scores = 0;
    for scope in recalculation_scopes(deploy_args) {
        let (scope_scores, _) =
            count_matching_scores_and_beatmaps(scope, ctx.clone(), &deploy_args.filters).await?;
        matching_scores += scope_scores;
    }

    if matching_scores > MAX_DRY_RUN_PLANNED_SCORES {
        return Err(anyhow!(
            "DEPLOY_DRY_RUN would need to retain {matching_scores} planned score PP values to simulate player stats; limit is {MAX_DRY_RUN_PLANNED_SCORES}. Use DEPLOY_PREVIEW=1, narrow the score filters, or dry-run without DEPLOY_TOTAL_PP."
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
    /// No score gets new pp: the run only chooses bests, ranked score, grades and first places
    /// again, from the stored pp
    keep_pp: bool,
}

impl DeployFilters {
    /// SQL that is true for the scores the run gives new pp.
    fn selection(&self, alias: Option<&str>) -> String {
        if self.keep_pp {
            "FALSE".to_owned()
        } else {
            format!("(TRUE {})", self.score_conditions(alias))
        }
    }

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
        }
        if let Some(neq_mods_value) = self.neq_mods_filter {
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
    scope: Scope,
    ctx: Arc<Context>,
    filters: &DeployFilters,
) -> anyhow::Result<Vec<i32>> {
    let scores_table = scope.scores_table();
    let score_conditions = filters.score_conditions(Some("s"));

    let user_ids: Vec<i32> = if let Some(mapper_filter) = &filters.mapper_filter {
        sqlx::query_scalar(&format!(
            "SELECT DISTINCT s.userid FROM {} s INNER JOIN beatmaps b USING(beatmap_md5)
            WHERE s.completed IN (2, 3) AND s.play_mode = ? {} AND b.file_name LIKE ?",
            scores_table, score_conditions,
        ))
        .bind(scope.mode)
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
        .bind(scope.mode)
        .fetch_all(ctx.database.get().await?.deref_mut())
        .await?
    } else {
        sqlx::query_scalar(&format!(
            "SELECT DISTINCT s.userid FROM {} s
            WHERE s.completed IN (2, 3) AND s.play_mode = ? {}",
            scores_table, score_conditions,
        ))
        .bind(scope.mode)
        .fetch_all(ctx.database.get().await?.deref_mut())
        .await?
    };

    Ok(user_ids)
}

async fn count_matching_scores_and_beatmaps(
    scope: Scope,
    ctx: Arc<Context>,
    filters: &DeployFilters,
) -> anyhow::Result<(i64, i64)> {
    let scores_table = scope.scores_table();
    let score_conditions = filters.score_conditions(Some("s"));

    let counts: (i64, i64) = if let Some(mapper_filter) = &filters.mapper_filter {
        sqlx::query_as(&format!(
            "SELECT COUNT(s.id), COUNT(DISTINCT s.beatmap_md5)
            FROM {} s INNER JOIN beatmaps b USING(beatmap_md5)
            WHERE s.completed IN (2, 3) AND s.play_mode = ? {} AND b.file_name LIKE ?",
            scores_table, score_conditions,
        ))
        .bind(scope.mode)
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
        .bind(scope.mode)
        .fetch_one(ctx.database.get().await?.deref_mut())
        .await?
    } else {
        sqlx::query_as(&format!(
            "SELECT COUNT(s.id), COUNT(DISTINCT s.beatmap_md5)
            FROM {} s
            WHERE s.completed IN (2, 3) AND s.play_mode = ? {}",
            scores_table, score_conditions,
        ))
        .bind(scope.mode)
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
    let keep_pp = std::env::var("DEPLOY_KEEP_PP")
        .unwrap_or_default()
        .to_lowercase()
        .trim()
        == "1";
    let total_pp_only = total_pp_only_str.to_lowercase().trim() == "1";

    if keep_pp
        && (mods_filter_str.is_some()
            || neq_mods_filter_str.is_some()
            || pp_zero
            || after_time.is_some()
            || total_pp_only)
    {
        return Err(anyhow!(
            "DEPLOY_KEEP_PP gives no score new pp, so it can't be combined with the score filters (DEPLOY_MODS_FILTER, DEPLOY_NEQ_MODS_FILTER, DEPLOY_PP_ZERO, DEPLOY_AFTER_DATE/TIME) or DEPLOY_TOTAL_PP_ONLY"
        ));
    }
    if preview && dry_run {
        return Err(anyhow!(
            "DEPLOY_PREVIEW and DEPLOY_DRY_RUN cannot both be set"
        ));
    }
    let options = RunOptions::from_env()?;
    if dry_run && (options.progress_file.is_some() || options.changes_file.is_some()) {
        return Err(anyhow!(
            "DEPLOY_DRY_RUN cannot use DEPLOY_PROGRESS_FILE or DEPLOY_CHANGES_FILE: a dry run would record beatmaps as done and changes that never happened"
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
        total_pp_only,
        total_pp: total_pp_str.to_lowercase().trim() == "1",
        preview,
        dry_run,
        options,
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
            keep_pp,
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
        options: RunOptions::from_env()?,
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
