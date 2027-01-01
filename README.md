# performance-service

Multi-purpose microservice for all things performance, made for Akatsuki.

## Components

The service runs different components based on the `APP_COMPONENT` environment variable:

| Component | Description |
|-----------|-------------|
| `api` | REST API server for PP calculation (default, port 8665) |
| `deploy` | Production PP recalculation tool |
| `processor` | AMQP consumer for the rework recalculation and [repair](#repairs) queues, and keeps the [pp of beatmaps](#pp-of-beatmaps) up to date |
| `mass_recalc` | CLI to queue all users for rework recalculation |
| `individual_recalc` | CLI to queue a single user for rework recalculation |
| `repair_play_counts` | CLI to fill or correct the [play counts of beatmapsets](#play-counts-of-beatmapsets) |

## Building

```bash
cargo build --release
```

## Running

```bash
APP_COMPONENT=api cargo run --release
```

## Configuration

Copy `.env.example` to `.env` and configure:

```bash
# Service
APP_COMPONENT=api
API_HOST=127.0.0.1
API_PORT=8665

# Database
DATABASE_HOST=localhost
DATABASE_PORT=3306
DATABASE_USERNAME=root
DATABASE_PASSWORD=password
DATABASE_NAME=akatsuki
DATABASE_POOL_MAX_SIZE=16

# AMQP (RabbitMQ) - required for processor/mass_recalc/individual_recalc
AMQP_HOST=localhost
AMQP_PORT=5672
AMQP_USERNAME=guest
AMQP_PASSWORD=guest
AMQP_POOL_MAX_SIZE=10

# Redis
REDIS_HOST=localhost
REDIS_PORT=6379
REDIS_DATABASE=0

# External Services
BEATMAPS_SERVICE_BASE_URL=http://localhost:8080
SERVICE_READINESS_TIMEOUT=60
```

## Production PP Recalculation

The `deploy` component recalculates scores beatmap by beatmap, while players keep submitting: their pp with the same calculators as live submissions (see [PP Calculation Algorithm](#pp-calculation-algorithm)), each player's best score and the beatmap's first place. Then it recalculates the stats of every player whose scores changed.

> **See [PRACTICAL_RECALC_GUIDE.md](PRACTICAL_RECALC_GUIDE.md) for how it works, how to run it in production, and its `DEPLOY_*` settings.**

### Game Modes

| Mode | Value | Relax Bit |
|------|-------|-----------|
| osu!std | 0 | 0 (vanilla), 1 (relax), 2 (autopilot) |
| osu!taiko | 1 | 0 (vanilla), 1 (relax) |
| osu!catch | 2 | 0 (vanilla), 1 (relax) |
| osu!mania | 3 | 0 (vanilla) |

### Interactive Mode

Without any `DEPLOY_*` variable set, it asks for the modes, relax bits, whether to recalculate player stats (only, or as well), and the mod, mapper and beatmap filters:

```bash
APP_COMPONENT=deploy cargo run --release
```

## Repairs

What is derived from scores goes out of date when something other than a submission changes the scores, their player or their beatmap. A repair makes it right again: each player's best score on a beatmap, the beatmap's first place, and the player's pp, accuracy, ranked score, grade counts and place on the leaderboards. It doesn't calculate pp, except for recent plays that have none and for plays that get or lose TD.

The `processor` component runs repairs one at a time from the durable RabbitMQ queue `repairs`. It finds most of what to repair itself. For restrictions and beatmap statuses, it compares the database with its last check, which it keeps in Redis:

| What changed | How it notices | Checked every |
|--------------|----------------|---------------|
| A restriction started or ended | `users.privileges` | 10 seconds |
| A beatmap started or stopped being ranked, approved, loved or qualified | `beatmaps.ranked` | minute |
| A beatmap was updated or deleted | First places whose md5 no beatmap has | 10 minutes |
| A player's scores were removed, or another one was made their best | The service that did it asks | 10 seconds |
| Staff said whether a play was made on a touchscreen, or who plays on one | The TD mod of plays in `touch_detections`. It corrects the mod and the pp | 10 seconds |
| A play from the last 7 days got 0 pp because it couldn't be calculated | Calculates the plays with 0 pp on that beatmap again | 6 hours |
| Anything else | A player's bests, first places or stats don't match their scores | week, a few players each minute |

The last one is a safety net. When it finds something, the log says `Queueing a repair` with the cause `check of all players`, and something is changing scores or stats without a repair.

The leaderboards in Redis (`ripple:leaderboard:std`, `ripple:relaxboard:std:ca`, ...) list public players who gained pp in the last 60 days. Players drop off with time and can move to another country, so every 5 minutes the processor compares all of them with the database and corrects the players who differ. The log says `Correcting leaderboards`.

To ask for a player's repair, add their id to a Redis set once the change is committed:

```
SADD performance-service:repairs:requested_players 1001
```

The queue holds these jobs, as JSON:

| Job | What it repairs |
|-----|-----------------|
| `{"type": "player", "user_id": 1001}` | The player's wrong bests, first places held by a score that can't hold them any more, first places the player should gain, and their stats |
| `{"type": "beatmap", "beatmap_md5": "..."}` | The beatmap's bests and first places, and the stats of everyone with a best on it |
| `{"type": "player_stats", "user_id": 1001, "mode": 0, "rx": 1}` | The player's stats in one mode. The other two queue these |

Player jobs go ahead of the others. A job reads the data as it is when it runs, so queueing one twice, or for a change that was undone, does no harm.

A job that fails three times moves to the queue `repairs_error`, with the error in the processor's log.

### Touch device

osu! doesn't always give plays TD that were made on a touchscreen. nachalo-konca records which ones look like it, and staff say in Discord whether they are. A play in `touch_detections` should have TD if staff said that it was touch. If they said nothing about the play, it should have TD if they confirmed its player in `touch_players`.

The processor makes the plays match that, in both directions, so undoing an answer gives a play its old mods back, and the pp it has with them, even if that reaches the cap for automatic restrictions. TD that osu! gave itself is never removed, since those plays aren't in `touch_detections`. The log says `Changed whether a play has TD`, with the pp before and after. When a play's pp can't be calculated, all plays on that beatmap are left as they are for 10 minutes.

## PP of beatmaps

For the website's beatmap search, the `processor` component keeps `beatmap_pp` up to date: what a play without misses and with 98% accuracy gives on each ranked and approved beatmap, for each playstyle and with every combination of EZ, HD, HR, DT and HT. Loved beatmaps only have their stars. beatmaps-service saves osu!'s stars without mods there for every beatmap, which stay for those that can't be calculated. The table is defined in [mysql-database](https://github.com/osuAkatsuki/mysql-database).

| What | When |
|------|------|
| Beatmaps that are new, were updated, or became ranked or loved | Every 10 minutes, 50,000 at most, and the most played ones first |
| All beatmaps, after a formula or the mods changed | The same way, which takes a few hours. Count up `FORMULA_VERSION` in `src/beatmap_pp/calculation.rs` with the change; a test fails until then |
| Beatmaps whose `.osu` file is missing | Again after a day |
| How many players farm each beatmap, and with which mods | Every 3 hours, from the 50 best plays of up to 1,000 active players in each mode |

It reads the `.osu` files from the folder `OSU_FILES_DIR` if that has the current version. For the others it asks beatmaps-service, which then only looks in its storage and at Nekoha: osu! is never asked, because players need those requests. Without the folder it still works, but only as fast as files can be fetched.

## Play counts of beatmapsets

The website's beatmap search sorts sets by how often they were played, which it reads from `beatmapset_play_counts`. Triggers in the database update that table with every change to `beatmaps`. They're defined in [mysql-database](https://github.com/osuAkatsuki/mysql-database).

`repair_play_counts` compares the table with `beatmaps`, prints how many rows differ with the first 20 of them, and counts their sets again. Run it to fill the table for the first time, after a restore from a backup, or whenever the counts look wrong. Players can keep playing meanwhile. With `REPAIR_PLAY_COUNTS_DRY_RUN=1` it changes nothing:

```bash
docker compose run --rm --no-deps \
  -e APP_COMPONENT=repair_play_counts -e APP_ENV=production \
  -e REPAIR_PLAY_COUNTS_DRY_RUN=1 \
  performance-service-api
```

It fails if rows still differ after the repair. Then something changes `beatmaps` without the triggers, or changes the table itself.

## Rework Recalculation

The `mass_recalc` and `processor` components are for testing **experimental PP algorithms** (reworks). These use different calculation formulas than live score submission.

### Available Reworks

The processor supports the following rework IDs, all for osu!std relax (`mode = 0`, `rx = 1`). The names below identify their calculator implementations in `src/processor/mod.rs`; display names come from the `reworks` database table.

| ID | Name | Description |
|----|------|-------------|
| 19 | improved_miss_penalty | Improved miss penalty formula |
| 21 | flashlight_hotfix | Flashlight mod adjustments |
| 22 | remove_accuracy_pp | Removes accuracy PP component |
| 23 | stream_nerf_speed_value | Nerfs stream speed value |
| 24 | remove_manual_adjustments | Removes manual map adjustments |
| 25 | fix_inconsistent_powers | Fixes inconsistent power calculations |
| 26 | aim_accuracy_fix | Aim and accuracy fixes |
| 27 | improved_miss_penalty_and_acc_rework | Combined miss penalty + accuracy rework |
| 28 | everything_at_once | All experimental changes combined |
| 29 | kippy_attempt | Kippy's experimental relax PP formula |
| 30 | merge_test | Merge Test formula from the `merge-test` rosu-pp fork |
| 31 | relax_pp_update | Relax calculation from the `relax-pp-update` rosu-pp branch |

Recalculation also requires a matching entry in the `reworks` table. IDs without an implemented calculator are rejected by the API and CLI enqueue paths.

### Running a Rework Recalculation

1. Start the processor (listens to AMQP queue):
   ```bash
   APP_COMPONENT=processor cargo run --release
   ```

2. Queue all users for a rework:
   ```bash
   APP_COMPONENT=mass_recalc cargo run --release
   # Enter the rework ID when prompted
   ```

   Or via environment:
   ```bash
   MASS_RECALC_REWORK_ID=19 APP_COMPONENT=mass_recalc cargo run --release
   ```

3. Queue a single user:
   ```bash
   APP_COMPONENT=individual_recalc cargo run --release
   # Enter user ID and rework ID when prompted
   ```

### Rework Data Storage

- `rework_scores` - Individual score PP calculations
- `rework_stats` - User total PP for each rework
- `rework_queue` - Processing queue status
- Redis: `rework:leaderboard:{rework_id}` - Rework leaderboards

## API Endpoints

### POST /api/v1/calculate

Calculate PP for one or more scores.

**Request:**
```json
[
  {
    "beatmap_id": 75,
    "beatmap_md5": "a5b99395a42bd55bc5eb1d2411cbdf8b",
    "mode": 0,
    "mods": 0,
    "max_combo": 314,
    "accuracy": 98.5,
    "miss_count": 1
  }
]
```

Or with a play's hit counts, as score-service sends submitted plays. A request may carry both; each calculator takes the input it uses (see below). Vanilla needs all six hit fields to use them, otherwise it uses the accuracy:
```json
[
  {
    "beatmap_id": 75,
    "beatmap_md5": "a5b99395a42bd55bc5eb1d2411cbdf8b",
    "mode": 0,
    "mods": 0,
    "max_combo": 314,
    "accuracy": 98.5,
    "count_300": 200,
    "count_100": 10,
    "count_50": 2,
    "count_geki": 40,
    "count_katu": 5,
    "miss_count": 1,
    "total_score": 1234567
  }
]
```

`count_geki` and `count_katu` are osu!stable's 320s and 200s in mania, and tiny droplet misses (`count_katu`) in catch. `total_score` is the play's osu!stable total score, from which vanilla osu!standard pp estimates slider breaks.

**Response:**
```json
[
  {
    "stars": 5.23,
    "pp": 234.56,
    "ar": 9.0,
    "od": 8.0,
    "max_combo": 315
  }
]
```

## PP Calculation Algorithm

- **Vanilla** (no relax or autopilot), every mode: osu!'s live calculation, from the `vanilla-pp` crate (osuAkatsuki/akatsuki-pp-rs on the `vanilla` branch), in `usecases::vanilla_performance`. It uses a play's hit counts and total score when given all of them, otherwise its accuracy.
- **osu!std Relax**: `akatsuki_pp_rs::osu_2019::OsuPP` (2019 algorithm), from the accuracy when given, otherwise the hit counts.
- **Relax taiko/catch and Autopilot**: `akatsuki_pp_rs` via `beatmap.performance()`, from the accuracy when given, otherwise the hit counts.

Total PP formula:
```
Total PP = SUM(score.pp * 0.95^index) + bonus_pp
Bonus PP = 416.6667 * (1 - 0.995^score_count)
```

Where `index` is the score's position when sorted by PP descending (top 100 scores only).
