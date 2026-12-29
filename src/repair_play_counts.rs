//! The `repair_play_counts` component makes `beatmapset_play_counts` the same as the beatmaps that
//! it adds up. Triggers in the database do that for every change, so this is only needed to fill
//! the table for the first time, or if it ever differs. It runs while beatmaps keep changing.
//!
//! It prints what it found rather than logging it, because the logger writes in the background and
//! loses the last lines when the process ends.

use std::ops::DerefMut;

use sqlx::{Connection, MySqlConnection};

use crate::context::Context;
use crate::deploy::{is_deadlock, MAX_ATTEMPTS};

/// Nobody can play or change the beatmaps of these sets while they're repaired, which takes some
/// milliseconds.
const SETS_PER_TRANSACTION: usize = 200;
const PRINTED_EXAMPLES: usize = 20;

#[derive(Debug, sqlx::FromRow)]
struct Difference {
    mode: i32,
    is_loved: bool,
    beatmapset_id: i32,
    /// The stored counts are 0 if the row is missing, and the actual ones if it shouldn't exist
    stored_play_count: i64,
    actual_play_count: i64,
    stored_beatmap_count: i64,
    actual_beatmap_count: i64,
}

pub async fn serve(ctx: Context) -> anyhow::Result<()> {
    let dry_run = match std::env::var("REPAIR_PLAY_COUNTS_DRY_RUN").as_deref() {
        Ok("1") => true,
        Ok("0") | Err(_) => false,
        Ok(other) => anyhow::bail!("REPAIR_PLAY_COUNTS_DRY_RUN is {other}, not 0 or 1"),
    };
    let mut connection = ctx.database.get().await?;
    let connection = connection.deref_mut();

    let differences = find_differences(connection).await?;
    print_differences(&differences);
    if dry_run || differences.is_empty() {
        return Ok(());
    }

    let mut beatmapset_ids: Vec<i32> = differences.iter().map(|d| d.beatmapset_id).collect();
    beatmapset_ids.sort_unstable();
    beatmapset_ids.dedup();
    for beatmapset_ids in beatmapset_ids.chunks(SETS_PER_TRANSACTION) {
        repair_unless_deadlocked(beatmapset_ids, connection).await?;
    }
    println!("Counted {} beatmapsets again", beatmapset_ids.len());

    let left = find_differences(connection).await?;
    print_differences(&left);
    anyhow::ensure!(
        left.is_empty(),
        "play counts differ right after the repair: something changes beatmaps without the triggers, or changes the table itself"
    );
    Ok(())
}

fn print_differences(differences: &[Difference]) {
    println!("{} play counts differ from beatmaps", differences.len());
    for difference in differences.iter().take(PRINTED_EXAMPLES) {
        println!(
            "  Set {}, mode {}, {}: {} plays of {} beatmaps, but it should be {} of {}",
            difference.beatmapset_id,
            difference.mode,
            if difference.is_loved {
                "loved"
            } else {
                "ranked"
            },
            difference.stored_play_count,
            difference.stored_beatmap_count,
            difference.actual_play_count,
            difference.actual_beatmap_count,
        );
    }
    if differences.len() > PRINTED_EXAMPLES {
        println!("  ... and {} more", differences.len() - PRINTED_EXAMPLES);
    }
}

/// Reads both tables in one statement, so as they were at one moment. A trigger's change is part of
/// the change to beatmaps, so nothing that happens meanwhile looks like a difference.
async fn find_differences(connection: &mut MySqlConnection) -> anyhow::Result<Vec<Difference>> {
    let differences = sqlx::query_as(
        "WITH actual AS (
            SELECT mode, ranked = 5 AS is_loved, beatmapset_id,
                SUM(playcount) AS play_count, COUNT(*) AS beatmap_count
            FROM beatmaps
            WHERE ranked IN (2, 3, 5)
            GROUP BY mode, ranked = 5, beatmapset_id
        ),
        both_counts AS (
            SELECT mode, is_loved, beatmapset_id,
                0 AS stored_play_count, play_count AS actual_play_count,
                0 AS stored_beatmap_count, beatmap_count AS actual_beatmap_count
            FROM actual
            UNION ALL
            SELECT mode, is_loved, beatmapset_id, play_count, 0, beatmap_count, 0
            FROM beatmapset_play_counts
        )
        SELECT CAST(mode AS SIGNED) AS mode, is_loved = 1 AS is_loved, beatmapset_id,
            CAST(SUM(stored_play_count) AS SIGNED) AS stored_play_count,
            CAST(SUM(actual_play_count) AS SIGNED) AS actual_play_count,
            CAST(SUM(stored_beatmap_count) AS SIGNED) AS stored_beatmap_count,
            CAST(SUM(actual_beatmap_count) AS SIGNED) AS actual_beatmap_count
        FROM both_counts
        GROUP BY mode, is_loved, beatmapset_id
        HAVING SUM(stored_play_count) <> SUM(actual_play_count)
            OR SUM(stored_beatmap_count) <> SUM(actual_beatmap_count)
        ORDER BY beatmapset_id, mode, is_loved",
    )
    .fetch_all(connection)
    .await?;
    Ok(differences)
}

async fn repair_unless_deadlocked(
    beatmapset_ids: &[i32],
    connection: &mut MySqlConnection,
) -> anyhow::Result<()> {
    let mut attempt = 1;
    loop {
        match repair(beatmapset_ids, connection).await {
            Err(e) if attempt < MAX_ATTEMPTS && is_deadlock(&e) => {
                log::warn!(first_beatmapset_id = beatmapset_ids[0], attempt = attempt; "Repairing play counts lost a deadlock; retrying");
                attempt += 1;
            }
            result => return result,
        }
    }
}

/// Counts the sets again. Their beatmaps are locked first, as a play does it, so that the triggers
/// can't change the counts in between.
async fn repair(beatmapset_ids: &[i32], connection: &mut MySqlConnection) -> anyhow::Result<()> {
    let placeholders = vec!["?"; beatmapset_ids.len()].join(", ");
    let mut transaction = connection.begin().await?;

    // Without the index, MySQL could read, and so lock, all beatmaps.
    let lock_beatmaps = format!(
        "SELECT beatmap_id FROM beatmaps FORCE INDEX (beatmapset_id)
        WHERE beatmapset_id IN ({placeholders})
        FOR UPDATE"
    );
    beatmapset_ids
        .iter()
        .fold(sqlx::query(&lock_beatmaps), |query, id| query.bind(id))
        .fetch_all(&mut transaction)
        .await?;

    // The primary key starts with the mode and is_loved, so naming them all finds the rows with it.
    let delete_counts = format!(
        "DELETE FROM beatmapset_play_counts
        WHERE mode IN (0, 1, 2, 3) AND is_loved IN (0, 1) AND beatmapset_id IN ({placeholders})"
    );
    beatmapset_ids
        .iter()
        .fold(sqlx::query(&delete_counts), |query, id| query.bind(id))
        .execute(&mut transaction)
        .await?;

    let insert_counts = format!(
        "INSERT INTO beatmapset_play_counts (mode, is_loved, beatmapset_id, play_count, beatmap_count)
        SELECT mode, ranked = 5, beatmapset_id, SUM(playcount), COUNT(*)
        FROM beatmaps FORCE INDEX (beatmapset_id)
        WHERE beatmapset_id IN ({placeholders}) AND ranked IN (2, 3, 5)
        GROUP BY mode, ranked = 5, beatmapset_id"
    );
    beatmapset_ids
        .iter()
        .fold(sqlx::query(&insert_counts), |query, id| query.bind(id))
        .execute(&mut transaction)
        .await?;

    transaction.commit().await?;
    Ok(())
}
