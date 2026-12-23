//! Counts how many active players have a beatmap among their best plays, and with which mods.

use std::collections::{HashMap, HashSet};
use std::ops::DerefMut;
use std::sync::Arc;

use anyhow::Context as _;
use sqlx::Connection;

use super::{DT, EZ, FL, HD, HR, HT};
use crate::context::Context;
use crate::deploy::Scope;

/// The same as on the leaderboards: players who gained pp in this time.
const ACTIVE_DAYS: i32 = 60;
/// Enough to tell 1% from 2%. There are more only in vanilla and relax osu!.
const MAX_PLAYERS: i32 = 1000;
const BEST_PLAYS: i32 = 50;
const BEATMAPS_PER_WRITE: usize = 500;

/// How many of the players have a beatmap among their best plays, by its id and the mods
type Counts = HashMap<i32, HashMap<i32, i32>>;

#[derive(Clone, Copy, Debug, PartialEq, sqlx::FromRow)]
struct Row {
    beatmap_id: i32,
    #[sqlx(try_from = "i16")]
    mods: i32,
    best_plays: i32,
    popularity: f32,
    is_usual: bool,
}

pub async fn count(ctx: &Arc<Context>) -> anyhow::Result<()> {
    for scope in Scope::ALL {
        let players = active_players(scope, ctx).await?;
        let mut counts = Counts::new();
        for &user_id in &players {
            for (beatmap_id, mods) in best_plays(user_id, scope, ctx).await? {
                if let Some(mods) = mods_to_look_for(scope.mode, mods) {
                    *counts
                        .entry(beatmap_id)
                        .or_default()
                        .entry(mods)
                        .or_default() += 1;
                }
            }
        }
        let changed = store(scope, &counts, players.len(), ctx)
            .await
            .with_context(|| format!("couldn't store what players farm in {scope:?}"))?;
        log::info!(mode = scope.mode, rx = scope.rx, players = players.len(), beatmaps = counts.len(), changed = changed; "Counted what players farm");
    }
    Ok(())
}

/// Always the same ones as long as they're active, so that the counts don't jump around.
async fn active_players(scope: Scope, ctx: &Context) -> anyhow::Result<Vec<i32>> {
    let players = sqlx::query_scalar(
        "SELECT s.user_id
        FROM user_stats s
        INNER JOIN users u ON u.id = s.user_id
        WHERE s.mode = ? AND s.latest_pp_awarded > UNIX_TIMESTAMP() - ? * 86400
            AND u.privileges & 1
        ORDER BY CRC32(s.user_id)
        LIMIT ?",
    )
    .bind(scope.stats_mode())
    .bind(ACTIVE_DAYS)
    .bind(MAX_PLAYERS)
    .fetch_all(ctx.database.get().await?.deref_mut())
    .await?;
    Ok(players)
}

/// The beatmaps and mods of a player's best plays, without converted beatmaps.
async fn best_plays(user_id: i32, scope: Scope, ctx: &Context) -> anyhow::Result<Vec<(i32, i32)>> {
    let table = scope.scores_table();
    // Finds the best ones in the index first, because reading all plays of somebody takes seconds.
    let plays = sqlx::query_as(&format!(
        "SELECT b.beatmap_id, s.mods
        FROM (
            SELECT id FROM {table} FORCE INDEX ({table}_idx_userid_play_mode_completed_pp)
            WHERE userid = ? AND play_mode = ? AND completed = 3
            ORDER BY pp DESC
            LIMIT ?
        ) best
        INNER JOIN {table} s ON s.id = best.id
        INNER JOIN beatmaps b
            ON b.beatmap_md5 = s.beatmap_md5 AND b.mode = s.play_mode AND b.ranked IN (2, 3)
        WHERE s.pp > 0"
    ))
    .bind(user_id)
    .bind(scope.mode)
    .bind(BEST_PLAYS)
    .fetch_all(ctx.database.get().await?.deref_mut())
    .await?;
    Ok(plays)
}

/// Which of the mods that somebody can look for a play counts for, if any. Those that don't change
/// how difficult a beatmap is are ignored: HD is with anything but DT, and HD and HR are in mania.
fn mods_to_look_for(mode: i32, mods: i32) -> Option<i32> {
    let ignored = if mode == 3 { HD | HR } else { 0 };
    match mods & (EZ | HD | HR | DT | HT | FL) & !ignored {
        0 | HD => Some(0),
        m if m & !HD == HR => Some(HR),
        m if m & !HD == DT => Some(m),
        _ => None,
    }
}

/// Returns how many rows changed.
async fn store(
    scope: Scope,
    counts: &Counts,
    players: usize,
    ctx: &Context,
) -> anyhow::Result<usize> {
    // Those that somebody farmed before may be farmed by nobody now.
    let farmed_before: Vec<i32> = sqlx::query_scalar(
        "SELECT DISTINCT beatmap_id FROM beatmap_pp
        WHERE mode = ? AND playstyle = ? AND best_plays > 0",
    )
    .bind(scope.mode)
    .bind(scope.rx)
    .fetch_all(ctx.database.get().await?.deref_mut())
    .await?;
    let beatmap_ids: HashSet<i32> = counts.keys().copied().chain(farmed_before).collect();
    let mut beatmap_ids: Vec<i32> = beatmap_ids.into_iter().collect();
    beatmap_ids.sort_unstable();

    let mut changed = 0;
    for beatmap_ids in beatmap_ids.chunks(BEATMAPS_PER_WRITE) {
        let mut connection = ctx.database.get().await?;
        let mut transaction = connection.begin().await?;
        let placeholders = vec!["?"; beatmap_ids.len()].join(", ");
        let query = format!(
            "SELECT beatmap_id, mods, best_plays, popularity, is_usual FROM beatmap_pp
            WHERE beatmap_id IN ({placeholders}) AND playstyle = ?
            ORDER BY beatmap_id, mods"
        );
        let mut query = sqlx::query_as::<_, Row>(&query);
        for beatmap_id in beatmap_ids {
            query = query.bind(beatmap_id);
        }
        let rows = query.bind(scope.rx).fetch_all(&mut transaction).await?;

        for beatmap_rows in rows.chunk_by(|a, b| a.beatmap_id == b.beatmap_id) {
            let counts = counts.get(&beatmap_rows[0].beatmap_id);
            for row in rows_to_change(beatmap_rows, counts, players) {
                sqlx::query(
                    "UPDATE beatmap_pp SET best_plays = ?, popularity = ?, is_usual = ?
                    WHERE beatmap_id = ? AND playstyle = ? AND mods = ?",
                )
                .bind(row.best_plays)
                .bind(row.popularity)
                .bind(row.is_usual)
                .bind(row.beatmap_id)
                .bind(scope.rx)
                .bind(row.mods)
                .execute(&mut transaction)
                .await?;
                changed += 1;
            }
        }
        transaction.commit().await?;
    }
    Ok(changed)
}

/// The rows of a beatmap that the counts change. Its usual mods are those that most play it with,
/// or none if nobody does.
fn rows_to_change(rows: &[Row], counts: Option<&HashMap<i32, i32>>, players: usize) -> Vec<Row> {
    let best_plays = |mods: i32| {
        counts
            .and_then(|counts| counts.get(&mods))
            .copied()
            .unwrap_or(0)
    };
    // With as many for two of them, the first one, which needs fewer mods.
    let usual_mods = rows
        .iter()
        .map(|row| row.mods)
        .rev()
        .max_by_key(|&mods| best_plays(mods));
    rows.iter()
        .map(|row| Row {
            best_plays: best_plays(row.mods),
            popularity: best_plays(row.mods) as f32 / players.max(1) as f32,
            is_usual: Some(row.mods) == usual_mods,
            ..*row
        })
        .zip(rows)
        .filter(|(new, old)| new != *old)
        .map(|(new, _)| new)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plays_count_for_the_mods_that_matter() {
        const NF: i32 = 1 << 0;
        const SD: i32 = 1 << 5;
        const RX: i32 = 1 << 7;
        const NC: i32 = 1 << 9;
        for (mods, wanted) in [
            (0, Some(0)),
            (HD, Some(0)),
            (NF | SD | RX, Some(0)),
            (HR, Some(HR)),
            (HD | HR, Some(HR)),
            (DT, Some(DT)),
            (HD | DT | NC, Some(HD | DT)),
            (HR | DT, None),
            (HD | HR | DT, None),
            (EZ, None),
            (HT, None),
            (HD | FL, None),
        ] {
            assert_eq!(mods_to_look_for(0, mods), wanted, "mods {mods}");
        }
        for (mods, wanted) in [(HR, 0), (HD | DT, DT), (HR | DT, DT)] {
            assert_eq!(
                mods_to_look_for(3, mods),
                Some(wanted),
                "mods {mods} in mania"
            );
        }
    }

    fn row(mods: i32, best_plays: i32, popularity: f32, is_usual: bool) -> Row {
        Row {
            beatmap_id: 1,
            mods,
            best_plays,
            popularity,
            is_usual,
        }
    }

    #[test]
    fn the_usual_mods_are_those_that_most_play_it_with() {
        let rows = [
            row(0, 0, 0.0, true),
            row(HR, 0, 0.0, false),
            row(DT, 0, 0.0, false),
        ];
        assert_eq!(
            rows_to_change(&rows, Some(&HashMap::from([(0, 3), (DT, 20)])), 100),
            [row(0, 3, 0.03, false), row(DT, 20, 0.2, true)]
        );
        // As many with each
        assert_eq!(
            rows_to_change(&rows, Some(&HashMap::from([(0, 5), (HR, 5)])), 100),
            [row(0, 5, 0.05, true), row(HR, 5, 0.05, false)]
        );
    }

    #[test]
    fn a_beatmap_that_nobody_farms_any_more_goes_back_to_no_mods() {
        let rows = [row(0, 0, 0.0, false), row(DT, 4, 0.04, true)];
        assert_eq!(
            rows_to_change(&rows, None, 100),
            [row(0, 0, 0.0, true), row(DT, 0, 0.0, false)]
        );
    }

    /// Without a file, there's only a row without mods.
    #[test]
    fn mods_without_a_row_cannot_be_the_usual_ones() {
        let rows = [row(0, 0, 0.0, true)];
        assert_eq!(
            rows_to_change(&rows, Some(&HashMap::from([(DT, 9)])), 100),
            []
        );
    }
}
