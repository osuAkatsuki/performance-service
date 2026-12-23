//! Vanilla pp (plays without relax or autopilot), as osu! computes it for stable scores.

use anyhow::anyhow;

use crate::usecases::total_score::{possible_total_scores, Hits, SCORE_V2};
use vanilla_pp::any::{DifficultyAttributes, PerformanceAttributes};
use vanilla_pp::model::mode::GameMode;
use vanilla_pp::{Beatmap, Difficulty};

/// What a play achieved.
#[derive(Clone)]
pub enum PlayResult {
    /// Its own hit counts and osu!stable total score, as osu! uses them.
    HitCounts {
        n300: u32,
        n100: u32,
        n50: u32,
        n_geki: u32,
        n_katu: u32,
        total_score: i64,
    },
    /// Only its accuracy in percent; the hit counts are estimated from it.
    Accuracy(f64),
}

#[derive(Clone)]
pub struct Play {
    pub mods: u32,
    pub max_combo: u32,
    pub misses: u32,
    pub result: PlayResult,
}

impl Play {
    /// See `total_score::possible_total_scores`. None for the other modes, with ScoreV2, and without hit counts.
    pub fn possible_total_scores(
        &self,
        beatmap: &Beatmap,
        difficulty: &DifficultyAttributes,
    ) -> Option<Vec<i64>> {
        let DifficultyAttributes::Osu(difficulty) = difficulty else {
            return None;
        };
        if self.mods & SCORE_V2 != 0 {
            return None;
        }
        let PlayResult::HitCounts {
            n300,
            n100,
            n50,
            total_score,
            ..
        } = self.result
        else {
            return None;
        };
        let hits = Hits {
            mods: self.mods,
            max_combo: self.max_combo,
            n300,
            n100,
            n50,
        };
        Some(possible_total_scores(
            total_score,
            &hits,
            beatmap,
            difficulty,
        ))
    }

    pub fn with_total_score(&self, real: i64) -> Self {
        let mut play = self.clone();
        if let PlayResult::HitCounts { total_score, .. } = &mut play.result {
            *total_score = real;
        }
        play
    }
}

/// The difficulty of a beatmap played in a mode with mods.
pub fn difficulty(
    beatmap: &Beatmap,
    play_mode: i32,
    mods: u32,
) -> anyhow::Result<DifficultyAttributes> {
    // Converting to mania applies key mods, so the conversion takes the play's mods.
    let converted = beatmap.convert_ref(game_mode(play_mode)?, &mods.into())?;

    Ok(Difficulty::new()
        .mods(mods)
        .lazer(false)
        .calculate(&converted))
}

pub fn performance(difficulty: DifficultyAttributes, play: &Play) -> PerformanceAttributes {
    let performance = difficulty
        .performance()
        .mods(play.mods)
        .lazer(false)
        .combo(play.max_combo)
        .misses(play.misses);

    match play.result {
        PlayResult::HitCounts {
            n300,
            n100,
            n50,
            n_geki,
            n_katu,
            total_score,
        } => performance
            .n300(n300)
            .n100(n100)
            .n50(n50)
            .n_geki(n_geki)
            .n_katu(n_katu)
            // osu! takes it as an unsigned 32-bit number
            .legacy_total_score(total_score.clamp(0, u32::MAX.into()) as u32),
        PlayResult::Accuracy(accuracy) => performance.accuracy(accuracy),
    }
    .calculate()
}

/// A pp value or star rating as this service stores it: two decimals, rounded in double precision
/// as osu!'s values are, and 0 when it is not finite.
pub fn stored_value(value: f64) -> f32 {
    if value.is_finite() {
        ((value * 100.0).round() / 100.0) as f32
    } else {
        log::warn!("Calculated value {value} is not finite, storing 0");
        0.0
    }
}

fn game_mode(play_mode: i32) -> anyhow::Result<GameMode> {
    match play_mode {
        0 => Ok(GameMode::Osu),
        1 => Ok(GameMode::Taiko),
        2 => Ok(GameMode::Catch),
        3 => Ok(GameMode::Mania),
        _ => Err(anyhow!("unknown play mode {play_mode}")),
    }
}
