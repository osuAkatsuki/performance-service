//! Calculates what a good play gives on every ranked, approved and loved beatmap that is new, or
//! that changed since.

use std::collections::HashMap;
use std::ops::DerefMut;
use std::sync::Arc;

use anyhow::Context as _;
use futures::StreamExt;
use reqwest::StatusCode;
use sqlx::{Connection, QueryBuilder};

use super::searchable_mods;
use crate::api::routes::calculate::{full_combo, AP, RX};
use crate::context::Context;
use crate::deploy::Scope;
use crate::usecases::beatmaps::{fetch_beatmap_osu_file_without_osu, md5_hex, read_local_osu_file};

/// Everything is calculated again when this changes. Count it up when `searchable_mods` changes, or a
/// formula that players get pp with, which `the_formulas_are_those_of_this_version` notices.
const FORMULA_VERSION: i16 = 2;
/// A good play that isn't rare: the accuracy that the website says the pp is for.
const ACCURACY: f32 = 98.0;
/// All 320,000 take a few runs when most files are in the local folder.
const MAX_BEATMAPS_PER_RUN: i32 = 50_000;
/// Each keeps up to one core busy, and the game needs the others.
const CONCURRENT_BEATMAPS: usize = 4;
/// With this many files that couldn't be fetched, something is down, and the next run goes on.
const MAX_FAILURES_PER_RUN: usize = 20;
/// Without the current file. beatmaps-service has it as soon as somebody plays the beatmap.
const DAYS_UNTIL_NEXT_TRY: i32 = 1;

const LOVED: i8 = 5;

#[derive(sqlx::FromRow)]
struct Beatmap {
    beatmap_id: i32,
    beatmap_md5: String,
    mode: i32,
    ranked: i8,
}

/// A row of `beatmap_pp`, without what `popularity` counts.
#[derive(Clone, Debug, PartialEq)]
struct GoodPlay {
    rx: i32,
    mods: i32,
    pp: Option<f32>,
    stars: Option<f32>,
}

struct Calculation {
    beatmap: Beatmap,
    /// Without it, `plays` are unknown.
    has_file: bool,
    plays: Vec<GoodPlay>,
}

/// What `popularity` counted for a playstyle and mods.
#[derive(Clone, Copy, sqlx::FromRow)]
struct Farmed {
    playstyle: i8,
    mods: i16,
    best_plays: i32,
    popularity: f32,
    is_usual: bool,
}

pub async fn calculate_outdated(ctx: &Arc<Context>) -> anyhow::Result<()> {
    let beatmaps = outdated_beatmaps(ctx).await?;
    if beatmaps.is_empty() {
        return Ok(());
    }

    let mut calculations = futures::stream::iter(beatmaps)
        .map(|beatmap| calculate(beatmap, ctx.clone()))
        .buffer_unordered(CONCURRENT_BEATMAPS);
    let (mut calculated, mut without_file) = (0, 0);
    let mut failures = 0;
    while let Some(calculation) = calculations.next().await {
        let calculation = match calculation {
            Ok(calculation) => calculation,
            // It stays outdated, so the next run tries it again.
            Err(e) => {
                failures += 1;
                anyhow::ensure!(
                    failures < MAX_FAILURES_PER_RUN,
                    "gave up after {failures} failures, the last one: {e:#}"
                );
                log::warn!(error = format!("{e:#}"); "Couldn't fetch a beatmap to calculate its pp");
                continue;
            }
        };
        store(&calculation, ctx).await.with_context(|| {
            let beatmap_id = calculation.beatmap.beatmap_id;
            format!("couldn't store the pp of beatmap {beatmap_id}")
        })?;
        calculated += 1;
        without_file += i32::from(!calculation.has_file);
    }
    log::info!(beatmaps = calculated, without_file = without_file, failures = failures; "Calculated the pp of beatmaps");
    Ok(())
}

/// Those that aren't calculated yet, or were from something else, the most played ones first.
async fn outdated_beatmaps(ctx: &Context) -> anyhow::Result<Vec<Beatmap>> {
    let beatmaps = sqlx::query_as(
        "SELECT b.beatmap_id, b.beatmap_md5, CAST(b.mode AS SIGNED) AS mode, b.ranked
        FROM beatmaps b
        LEFT JOIN beatmap_pp_calculations c ON c.beatmap_id = b.beatmap_id
        WHERE b.ranked IN (2, 3, 5)
            AND (
                c.beatmap_id IS NULL
                OR c.beatmap_md5 <> b.beatmap_md5
                OR (c.ranked = 5) <> (b.ranked = 5)
                OR c.formula_version <> ?
                OR c.try_again_at < UTC_TIMESTAMP()
            )
        ORDER BY b.playcount DESC
        LIMIT ?",
    )
    .bind(FORMULA_VERSION)
    .bind(MAX_BEATMAPS_PER_RUN)
    .fetch_all(ctx.database.get().await?.deref_mut())
    .await?;
    Ok(beatmaps)
}

async fn calculate(beatmap: Beatmap, ctx: Arc<Context>) -> anyhow::Result<Calculation> {
    let (beatmap_id, mode, is_loved) = (beatmap.beatmap_id, beatmap.mode, beatmap.ranked == LOVED);
    let file = osu_file(&beatmap, &ctx).await?;
    let has_file = file.is_some();
    let plays = match file {
        Some(file) => tokio::task::spawn_blocking(move || good_plays(&file, mode, is_loved))
            .await?
            .unwrap_or_else(|e| {
                log::warn!(beatmap_id = beatmap_id, error = format!("{e:#}"); "Couldn't calculate the pp of a beatmap");
                unknown_plays(mode)
            }),
        None => unknown_plays(mode),
    };
    Ok(Calculation {
        beatmap,
        has_file,
        plays,
    })
}

/// Returns nothing if neither the local folder nor beatmaps-service has the current version.
/// Whatever else beatmaps-service answers is an error, because it says nothing about the file.
async fn osu_file(beatmap: &Beatmap, ctx: &Context) -> anyhow::Result<Option<Vec<u8>>> {
    if let Some(dir) = &ctx.config.osu_files_dir {
        let file = read_local_osu_file(dir, beatmap.beatmap_id, &beatmap.beatmap_md5).await?;
        if file.is_some() {
            return Ok(file);
        }
    }
    match fetch_beatmap_osu_file_without_osu(beatmap.beatmap_id, ctx).await {
        Ok(file) => Ok((md5_hex(&file) == beatmap.beatmap_md5).then_some(file)),
        Err(e) => match e.downcast_ref::<reqwest::Error>() {
            Some(e) if e.status() == Some(StatusCode::NOT_FOUND) => Ok(None),
            _ => Err(e),
        },
    }
}

/// What a good play gives with each playstyle and mods. Loved beatmaps give no pp.
fn good_plays(file: &[u8], mode: i32, is_loved: bool) -> anyhow::Result<Vec<GoodPlay>> {
    // Some beatmaps were made to take forever, or all the memory.
    vanilla_pp::Beatmap::from_bytes(file)?
        .check_suspicion()
        .map_err(|e| anyhow::anyhow!("the beatmap is suspicious: {e:?}"))?;

    let mut plays = Vec::new();
    for rx in playstyles(mode) {
        let playstyle = match rx {
            0 => 0,
            1 => RX,
            _ => AP,
        };
        for mods in searchable_mods(mode) {
            let result = full_combo(file, mode, mods | playstyle, ACCURACY)?;
            plays.push(GoodPlay {
                rx,
                mods,
                pp: (!is_loved).then_some(result.pp),
                stars: Some(result.stars),
            });
        }
    }
    Ok(plays)
}

/// The search still finds a beatmap that can't be calculated, but without pp and stars.
fn unknown_plays(mode: i32) -> Vec<GoodPlay> {
    playstyles(mode)
        .map(|rx| GoodPlay {
            rx,
            mods: 0,
            pp: None,
            stars: None,
        })
        .collect()
}

fn playstyles(mode: i32) -> impl Iterator<Item = i32> {
    Scope::ALL
        .into_iter()
        .filter(move |scope| scope.mode == mode)
        .map(|scope| scope.rx)
}

async fn store(calculation: &Calculation, ctx: &Context) -> anyhow::Result<()> {
    let Calculation {
        beatmap,
        has_file,
        plays,
    } = calculation;
    let mut connection = ctx.database.get().await?;
    let mut transaction = connection.begin().await?;
    // beatmaps-service also locks it first, so it can't save a new version or its stars meanwhile.
    let current_md5: Option<String> =
        sqlx::query_scalar("SELECT beatmap_md5 FROM beatmaps WHERE beatmap_id = ? FOR UPDATE")
            .bind(beatmap.beatmap_id)
            .fetch_optional(&mut transaction)
            .await?;
    if current_md5.as_ref() != Some(&beatmap.beatmap_md5) {
        // The next run calculates the new version, if there is one.
        return Ok(());
    }
    let farmed: Vec<Farmed> = sqlx::query_as(
        "SELECT playstyle, mods, best_plays, popularity, is_usual FROM beatmap_pp
        WHERE beatmap_id = ?",
    )
    .bind(beatmap.beatmap_id)
    .fetch_all(&mut transaction)
    .await?;
    let osu_stars: Option<Option<f32>> = sqlx::query_scalar(
        "SELECT stars FROM beatmap_pp WHERE beatmap_id = ? AND playstyle = 0 AND mods = 0",
    )
    .bind(beatmap.beatmap_id)
    .fetch_optional(&mut transaction)
    .await?;
    let plays = with_osu_stars(plays, osu_stars.flatten());
    sqlx::query("DELETE FROM beatmap_pp WHERE beatmap_id = ?")
        .bind(beatmap.beatmap_id)
        .execute(&mut transaction)
        .await?;
    QueryBuilder::new(
        "INSERT INTO beatmap_pp
            (beatmap_id, mode, playstyle, mods, pp, stars, best_plays, popularity, is_usual) ",
    )
    .push_values(with_farmed(&plays, &farmed), |mut row, (play, farmed)| {
        row.push_bind(beatmap.beatmap_id)
            .push_bind(beatmap.mode)
            .push_bind(play.rx)
            .push_bind(play.mods)
            .push_bind(play.pp)
            .push_bind(play.stars)
            .push_bind(farmed.best_plays)
            .push_bind(farmed.popularity)
            .push_bind(farmed.is_usual);
    })
    .build()
    .execute(&mut transaction)
    .await?;
    sqlx::query(
        "REPLACE INTO beatmap_pp_calculations
            (beatmap_id, beatmap_md5, ranked, formula_version, try_again_at)
        VALUES (?, ?, ?, ?, UTC_TIMESTAMP() + INTERVAL ? DAY)",
    )
    .bind(beatmap.beatmap_id)
    .bind(&beatmap.beatmap_md5)
    .bind(beatmap.ranked)
    .bind(FORMULA_VERSION)
    .bind((!has_file).then_some(DAYS_UNTIL_NEXT_TRY))
    .execute(&mut transaction)
    .await?;
    transaction.commit().await?;
    Ok(())
}

/// beatmaps-service saves osu!'s stars without mods with every version of a beatmap. They stay if we
/// can't calculate our own, which are the same.
fn with_osu_stars(plays: &[GoodPlay], osu_stars: Option<f32>) -> Vec<GoodPlay> {
    plays
        .iter()
        .cloned()
        .map(|play| match (play.rx, play.mods) {
            (0, 0) => GoodPlay {
                stars: play.stars.or(osu_stars),
                ..play
            },
            _ => play,
        })
        .collect()
}

/// Keeps how many players farm it until they are counted again. Each playstyle has one row with its
/// usual mods, which are none if the ones before are gone.
fn with_farmed(plays: &[GoodPlay], farmed: &[Farmed]) -> Vec<(GoodPlay, Farmed)> {
    let before: HashMap<(i32, i32), Farmed> = farmed
        .iter()
        .map(|farmed| ((farmed.playstyle.into(), farmed.mods.into()), *farmed))
        .collect();
    let usual_mods = |rx: i32| {
        plays
            .iter()
            .filter(|play| play.rx == rx)
            .find(|play| before.get(&(rx, play.mods)).is_some_and(|f| f.is_usual))
            .map_or(0, |play| play.mods)
    };
    plays
        .iter()
        .map(|play| {
            let farmed = before.get(&(play.rx, play.mods));
            let farmed = Farmed {
                playstyle: play.rx as i8,
                mods: play.mods as i16,
                best_plays: farmed.map_or(0, |farmed| farmed.best_plays),
                popularity: farmed.map_or(0.0, |farmed| farmed.popularity),
                is_usual: play.mods == usual_mods(play.rx),
            };
            (play.clone(), farmed)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::{DT, EZ, HD, HR, HT};
    use super::*;

    /// A small osu!standard map written for tests: streams, jumps, sliders and a spinner.
    const SYNTHETIC_MAP: &[u8] = include_bytes!("../../tests/data/synthetic.osu");

    /// If this fails because a formula changed: count up `FORMULA_VERSION`, and put the new values
    /// here. Without that, the search keeps showing the old pp.
    #[test]
    fn the_formulas_are_those_of_this_version() {
        let some_mods = [0, HR, DT, HD | DT, EZ | HD, HT];
        let pp = |mode| -> Vec<f32> {
            let plays = good_plays(SYNTHETIC_MAP, mode, false).unwrap();
            playstyles(mode)
                .flat_map(|rx| some_mods.map(|mods| (rx, mods)))
                .filter_map(|wanted| plays.iter().find(|play| (play.rx, play.mods) == wanted))
                .map(|play| play.pp.unwrap())
                .collect()
        };
        assert_eq!(FORMULA_VERSION, 2);
        // Vanilla, relax and autopilot, each with `some_mods`
        assert_eq!(
            pp(0),
            [
                448.12, 538.68, 1262.18, 1277.73, 403.01, 208.9, 238.04, 332.28, 631.0, 655.12,
                219.93, 118.3, 74.76, 110.31, 210.8, 225.49, 58.45, 36.39
            ]
        );
        assert_eq!(
            pp(1),
            [
                97.69, 181.83, 208.34, 209.71, 42.42, 50.01, 90.49, 126.3, 181.18, 182.89, 51.79,
                54.84
            ]
        );
        assert_eq!(
            pp(2),
            [
                135.76, 180.96, 268.72, 278.58, 164.18, 94.45, 143.19, 190.56, 283.71, 294.11,
                173.5, 99.68
            ]
        );
        // None, DT and HT
        assert_eq!(pp(3), [87.44, 133.96, 65.61]);
    }

    #[test]
    fn loved_beatmaps_have_stars_but_no_pp() {
        let plays = good_plays(SYNTHETIC_MAP, 0, true).unwrap();
        assert_eq!(plays.len(), 54);
        assert!(plays
            .iter()
            .all(|play| play.pp.is_none() && play.stars.is_some()));
    }

    #[test]
    fn osu_stars_stay_if_there_are_none_of_ours() {
        let stars = |plays: &[GoodPlay]| -> Vec<Option<f32>> {
            with_osu_stars(plays, Some(4.0))
                .iter()
                .map(|play| play.stars)
                .collect()
        };
        // Vanilla, relax and autopilot
        assert_eq!(stars(&unknown_plays(0)), [Some(4.0), None, None]);
        assert_eq!(stars(&[play(0, 0), play(0, DT)]), [Some(5.0), Some(5.0)]);
    }

    fn farmed(playstyle: i8, mods: i32, best_plays: i32, is_usual: bool) -> Farmed {
        Farmed {
            playstyle,
            mods: mods as i16,
            best_plays,
            popularity: best_plays as f32 / 100.0,
            is_usual,
        }
    }

    fn play(rx: i32, mods: i32) -> GoodPlay {
        GoodPlay {
            rx,
            mods,
            pp: Some(100.0),
            stars: Some(5.0),
        }
    }

    fn summary(plays: &[GoodPlay], before: &[Farmed]) -> Vec<(i32, i32, i32, bool)> {
        with_farmed(plays, before)
            .into_iter()
            .map(|(play, farmed)| (play.rx, play.mods, farmed.best_plays, farmed.is_usual))
            .collect()
    }

    #[test]
    fn calculating_again_keeps_how_many_farm_it() {
        let before = [farmed(0, 0, 2, false), farmed(0, HD | DT, 7, true)];
        assert_eq!(
            summary(&[play(0, 0), play(0, HR), play(0, HD | DT)], &before),
            [(0, 0, 2, false), (0, HR, 0, false), (0, HD | DT, 7, true)]
        );
    }

    #[test]
    fn every_playstyle_has_usual_mods() {
        let new = [play(0, 0), play(0, DT), play(1, 0), play(1, DT)];
        assert_eq!(
            summary(&new, &[farmed(1, DT, 1, true)]),
            [
                (0, 0, 0, true),
                (0, DT, 0, false),
                (1, 0, 0, false),
                (1, DT, 1, true)
            ]
        );
        // Its file is gone, and with it the mods that were usual.
        assert_eq!(
            summary(&unknown_plays(3), &[farmed(0, DT, 4, true)]),
            [(0, 0, 0, true)]
        );
    }
}
