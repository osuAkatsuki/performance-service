# Practical PP Recalculation Guide

The `deploy` component recalculates scores and the stats that depend on them, while players keep
submitting scores. This guide covers how it works and how to run it in production.

## What a run does

For each scope (a mode with vanilla, relax or autopilot), it:

1. **Recalculates each beatmap** that has a score the filters select, the beatmap with the most
   valuable selected score first. Per beatmap, in one transaction:
   - the selected scores get new pp (filters such as `DEPLOY_PP_ZERO` decide which);
   - each player's best score (`completed = 3`) is chosen again from all of the beatmap's passed
     scores: the most pp, then the highest score, then the earliest, as score-service does. A score
     the player chose with bancho's `!overwrite` (`chosen_bests`) takes their earlier ones out of
     the running;
   - where a best moves to another score on a ranked beatmap, the player's ranked score and grade
     counts change by the same amounts a submission would make, and where a player's first best
     appears (a pass whose pp failed to calculate at submission), its score and grade are added;
   - the beatmap's first place is chosen again, on beatmaps with leaderboards: the best of a public
     player by score (vanilla) or pp (relax, autopilot), the earliest on a tie.

   Only rows that change are written. Without score filters, every leaderboard of the scope is
   visited, including those with a first place but no passed scores left, whose first place is
   removed.

   A score whose new pp reaches the pp at which score-service would restrict its public player on
   submission (`pp_limits`, unless the player is exempt in `users.whitelist`), when its stored pp
   didn't, is logged as `Score reaches the automatic restriction cap` and counted; the run doesn't
   restrict anyone. A dry run lists them before the real run.

   A beatmap whose `.osu` file is another version than its scores were set on fails, and its
   scores keep their pp. Scores on a beatmap the `beatmaps` table has no row for are counted as
   `unknown_beatmaps` and left as they are.
2. **Catches up** with submissions that raced it. A score submitted while its beatmap was being
   recalculated could leave two bests or a stale first place, so every beatmap with a score stored
   within 30 seconds of its recalculation is recalculated again, after those 30 seconds have
   passed, until none is left (at most 5 passes). This adds about a minute per scope.
3. **Recalculates the stats of every player whose scores changed** (with `DEPLOY_TOTAL_PP=1`):
   total pp and average accuracy as score-service computes them, their Redis leaderboard places
   (public players with a ranked score in the last 60 days are listed, and restricted ones are taken
   off), and a cached stats refresh.

`scores_first` stores each score id once, and vanilla and relax score ids overlap. A first place
whose score id is already another first place is left as it is and counted as a conflict.

## Hetzner Docker Compose

Run the `deploy` component through the `performance-service-api` compose service, so it uses the
production image, Vault wiring and network. The `-e APP_COMPONENT=deploy` override makes the
container run the recalculation instead of the API server.

```bash
ssh hetzner-new
tmux new -s pp-recalc
# A failed run's exit status, not tee's, for every command below
set -o pipefail
cd /opt/akatsuki
docker compose pull performance-service-api beatmaps-service
```

### 1. Sync .osu files to disk

Fetching each beatmap's `.osu` file through beatmaps-service is the slowest part of a large run.
beatmaps-service's `sync_osu_files` component copies the file of every beatmap with passed scores
from its bucket into a folder first, keeping only the version the scores were set on. Re-running it
downloads only what is missing or changed.

```bash
mkdir -p /opt/akatsuki/osu-files
docker compose run --rm --no-deps \
  -e APP_COMPONENT=sync_osu_files \
  -e OSU_FILES_DIR=/osu-files \
  -e SYNC_CONCURRENCY=32 \
  -v /opt/akatsuki/osu-files:/osu-files \
  beatmaps-service 2>&1 | tee /opt/akatsuki/logs/osu-files-sync-$(date +%Y%m%d-%H%M%S).log
```

The recalculation reads `<beatmap_id>.osu` from `DEPLOY_OSU_DIR` when its md5 is the scores'
`beatmap_md5`, and otherwise fetches it through beatmaps-service. Its final log line counts both.

### 2. Preview

```bash
docker compose run --rm --no-deps \
  -e APP_COMPONENT=deploy -e APP_ENV=production \
  -e DEPLOY_PREVIEW=1 \
  -e DEPLOY_MODES=0,1,2,3 -e DEPLOY_RELAX_BITS=0 \
  performance-service-api
```

`DEPLOY_PREVIEW=1` logs how many scores and beatmaps each scope would recalculate, and exits.

### 3. Try a few beatmaps

A dry run calculates everything and logs it without writing. Then a real run on the same few
beatmaps measures throughput before the full run.

```bash
docker compose run --rm --no-deps \
  -e APP_COMPONENT=deploy -e APP_ENV=production \
  -e DEPLOY_DRY_RUN=1 -e DEPLOY_TOTAL_PP=1 \
  -e DEPLOY_MODES=0 -e DEPLOY_RELAX_BITS=0 \
  -e DEPLOY_MAP_FILTER=75,129891,1816113 \
  -e DEPLOY_OSU_DIR=/osu-files -v /opt/akatsuki/osu-files:/osu-files:ro \
  performance-service-api
```

### 4. Full run

Keep the progress and changes files on the host, so a stopped run can resume and every change can
be undone. The logs go to `/opt/akatsuki/logs/*.log`, which Loki collects.

```bash
mkdir -p /opt/akatsuki/recalc
docker compose run --rm --no-deps \
  -e APP_COMPONENT=deploy -e APP_ENV=production \
  -e DEPLOY_MODES=0,1,2,3 -e DEPLOY_RELAX_BITS=0 \
  -e DEPLOY_TOTAL_PP=1 \
  -e DEPLOY_OSU_DIR=/osu-files -v /opt/akatsuki/osu-files:/osu-files:ro \
  -e DEPLOY_PROGRESS_FILE=/recalc/vanilla.progress \
  -e DEPLOY_CHANGES_FILE=/recalc/vanilla.changes.tsv \
  -v /opt/akatsuki/recalc:/recalc \
  performance-service-api 2>&1 | tee /opt/akatsuki/logs/recalc-vanilla-$(date +%Y%m%d-%H%M%S).log
```

Relax and autopilot scores that are stuck at 0 pp, as a separate run:

```bash
docker compose run --rm --no-deps \
  -e APP_COMPONENT=deploy -e APP_ENV=production \
  -e DEPLOY_MODES=0,1,2 -e DEPLOY_RELAX_BITS=1,2 \
  -e DEPLOY_PP_ZERO=1 -e DEPLOY_TOTAL_PP=1 \
  -e DEPLOY_OSU_DIR=/osu-files -v /opt/akatsuki/osu-files:/osu-files:ro \
  -e DEPLOY_PROGRESS_FILE=/recalc/relax-autopilot-0pp.progress \
  -e DEPLOY_CHANGES_FILE=/recalc/relax-autopilot-0pp.changes.tsv \
  -v /opt/akatsuki/recalc:/recalc \
  performance-service-api 2>&1 | tee /opt/akatsuki/logs/recalc-relax-autopilot-0pp-$(date +%Y%m%d-%H%M%S).log
```

With `DEPLOY_PP_ZERO=1`, only scores at 0 pp get new pp, but best scores and first places are
chosen again on every beatmap that has one, since a repaired score can become either.

### 5. Rebuild every leaderboard from stored pp

`DEPLOY_KEEP_PP=1` gives no score new pp and reads no `.osu` files. It chooses bests, ranked score,
grades and first places again on every leaderboard of the scopes, from the stored pp. This repairs
leaderboards a run didn't visit, such as relax and autopilot ones without a 0 pp score, and drift
from outside the recalculation, such as first places still held by restricted players. It runs at
database speed and can be repeated at any time.

```bash
docker compose run --rm --no-deps \
  -e APP_COMPONENT=deploy -e APP_ENV=production \
  -e DEPLOY_MODES=0,1,2,3 -e DEPLOY_RELAX_BITS=0,1,2 \
  -e DEPLOY_KEEP_PP=1 -e DEPLOY_TOTAL_PP=1 \
  -e DEPLOY_PROGRESS_FILE=/recalc/leaderboards.progress \
  -e DEPLOY_CHANGES_FILE=/recalc/leaderboards.changes.tsv \
  -v /opt/akatsuki/recalc:/recalc \
  performance-service-api 2>&1 | tee /opt/akatsuki/logs/recalc-leaderboards-$(date +%Y%m%d-%H%M%S).log
```

First places on beatmaps without a leaderboard (not ranked, approved, qualified or loved) are
removed.

## From source

Any machine that reaches MySQL, Redis and beatmaps-service can run it from a checkout, with the
same `DEPLOY_*` variables and the service's usual `.env`:

```bash
cargo build --release
DEPLOY_MODES=0 DEPLOY_RELAX_BITS=0 DEPLOY_MAP_FILTER=75 DEPLOY_TOTAL_PP=1 \
  APP_COMPONENT=deploy ./target/release/performance-service
```

## Monitoring

Every 1,000 beatmaps the run logs `Beatmap recalculation progress` with the beatmaps left, the
rate, the minutes left and the changes so far. Each beatmap that changed logs one `Recalculated
beatmap` line. Each scope ends with `Beatmap recalculation finished`, the run with `Recalculation
finished`. Every score that reaches the automatic restriction cap logs a warning with its score id,
player and pp; review them before or after the run.

## When something goes wrong

- **A beatmap or player fails:** the run logs the error, carries on, and exits with an error at the
  end. `Beatmap recalculation finished` lists the failed beatmaps' md5s. Re-running with the same
  `DEPLOY_PROGRESS_FILE` retries only them and the beatmaps not yet done, then recalculates every
  player whose scores any of the runs changed.
- **The run stops:** re-run the same command. Beatmaps in the progress file are skipped, but are
  still checked for submissions that raced them, from the times the progress file keeps.
- **A beatmap may still have raced a submission** after 5 catch-up passes: it is logged and counted
  as failed. It is already in the progress file, so recalculate it on its own:
  `DEPLOY_MAP_FILTER=<beatmap_id>` without `DEPLOY_PROGRESS_FILE`.
- **Undoing a run:** the changes file has one tab-separated line per change, with the old value,
  written before each beatmap's transaction commits:
  - `pp <table> <score_id> <old> <new>` and `completed <table> <score_id> <old> <new>`;
  - `stats <user_stats mode> <user_id> <ranked score change> <old grade column> <new grade column>`;
  - `first_place <beatmap_md5> <mode> <rx> <old_score_id> <old_user_id> <new_score_id> <new_user_id>`,
    with `-` for a first place that didn't exist.

  Restore the old values from it (for `stats`, subtract the ranked score change and move the grade
  back), then recalculate the players' stats with `DEPLOY_TOTAL_PP_ONLY=1`.
- **Player stats only:** `DEPLOY_TOTAL_PP_ONLY=1 DEPLOY_TOTAL_PP=1` recalculates the stats of every
  player with a score the filters select, from the stored score pp.

## Reference: Environment Variables

| Variable | Description | Example |
|----------|-------------|---------|
| `DEPLOY_MODES` | Comma-separated game modes (0=std, 1=taiko, 2=catch, 3=mania) | `0,1,2,3` |
| `DEPLOY_RELAX_BITS` | Comma-separated variants (0=vanilla, 1=relax, 2=autopilot) | `0` |
| `DEPLOY_TOTAL_PP` | `1` = recalculate the stats of players whose scores changed | `1` |
| `DEPLOY_TOTAL_PP_ONLY` | `1` = skip the beatmaps, only recalculate player stats | `0` |
| `DEPLOY_PREVIEW` | `1` = log what would be recalculated, and exit | `1` |
| `DEPLOY_DRY_RUN` | `1` = calculate and log without writing; with `DEPLOY_TOTAL_PP`, limited to 100,000 planned changes. Can't be combined with the progress or changes file | `1` |
| `DEPLOY_MODS_FILTER` | Only scores WITH these mods (bitmask) | `64` |
| `DEPLOY_NEQ_MODS_FILTER` | Only scores WITHOUT these mods (bitmask) | `64` |
| `DEPLOY_MAPPER_FILTER` | Only beatmaps by this mapper (matched in the file name) | `Sotarks` |
| `DEPLOY_MAP_FILTER` | Only these beatmap IDs | `75,129891` |
| `DEPLOY_PP_ZERO` | `1` = only scores at 0 pp get new pp | `1` |
| `DEPLOY_AFTER_DATE` | Only scores submitted on/after a UTC date get new pp | `2026-07-01` |
| `DEPLOY_AFTER_TIME` | Only scores submitted on/after a Unix timestamp get new pp | `1782864000` |
| `DEPLOY_OSU_DIR` | Folder of `<beatmap_id>.osu` files to read before beatmaps-service | `/osu-files` |
| `DEPLOY_PROGRESS_FILE` | File of finished beatmaps, when, and the players they changed; a re-run skips the beatmaps and recalculates the players | `/recalc/vanilla.progress` |
| `DEPLOY_CHANGES_FILE` | File every change is appended to, with old values | `/recalc/vanilla.changes.tsv` |
| `DEPLOY_KEEP_PP` | `1` = give no score new pp; only choose bests, ranked score, grades and first places again from the stored pp. Can't be combined with the score filters or `DEPLOY_TOTAL_PP_ONLY` | `1` |
| `DEPLOY_BEATMAP_CONCURRENCY` | Beatmaps recalculated at once (default 10) | `10` |
| `DEPLOY_PLAYER_CONCURRENCY` | Players recalculated at once (default 20) | `20` |

## Reference: Mod Bitmasks

| Mod | Value |
|-----|-------|
| NoFail | 1 |
| Easy | 2 |
| Hidden | 8 |
| HardRock | 16 |
| SuddenDeath | 32 |
| DoubleTime | 64 |
| Relax | 128 |
| HalfTime | 256 |
| Nightcore | 512 |
| Flashlight | 1024 |
| Autopilot | 8192 |
| Perfect | 16384 |
