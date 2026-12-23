//! The real total score of an osu!standard play without relax or autopilot.
//!
//! osu! sends total scores as 32-bit numbers, and the longest plays score more than those can hold, so they wrap around:
//! what arrives is the real score minus some multiple of 2^32. The play's hits and combo limit what the real score can
//! be, which usually leaves one multiple.

use std::ops::RangeInclusive;

use vanilla_pp::model::hit_object::HitObjectKind;
use vanilla_pp::osu::OsuDifficultyAttributes;
use vanilla_pp::Beatmap;

const WRAP: i64 = 1 << 32;

/// A completed spin past the ones a spinner needs is worth the most, and osu! counts at most 477 a minute.
const MAX_SPINNER_SCORE_PER_SECOND: f64 = 1100.0 * 477.0 / 60.0;

/// What a play tells about its score, apart from the score itself.
pub struct Hits {
    pub mods: u32,
    pub max_combo: u32,
    pub n300: u32,
    pub n100: u32,
    pub n50: u32,
}

/// The total scores a play can really have, given the one osu! sent. None means that the play can't have been scored
/// like this; more than one that its hits and combo can't tell them apart.
///
/// Doesn't apply to plays with ScoreV2, which scores differently and only goes up to about a million.
pub fn possible_total_scores(
    sent: i64,
    hits: &Hits,
    beatmap: &Beatmap,
    difficulty: &OsuDifficultyAttributes,
) -> Vec<i64> {
    let range = total_score_range(hits, beatmap, difficulty);
    let lowest = *range.start();
    let first = lowest + (sent.rem_euclid(WRAP) - lowest.rem_euclid(WRAP)).rem_euclid(WRAP);
    (first..=*range.end()).step_by(WRAP as usize).collect()
}

/// Every hit is worth its value, plus its value * (the combo before it - 1) * multipliers / 25.
fn total_score_range(
    hits: &Hits,
    beatmap: &Beatmap,
    difficulty: &OsuDifficultyAttributes,
) -> RangeInclusive<i64> {
    let [n300, n100, n50] = [hits.n300, hits.n100, hits.n50].map(f64::from);
    let hit_count = n300 + n100 + n50;
    let hit_value = 300.0 * n300 + 100.0 * n100 + 50.0 * n50;
    let max_combo = f64::from(hits.max_combo);
    let beatmap_max_combo = f64::from(difficulty.max_combo);
    let multiplier = difficulty.legacy_score_base_multiplier * mod_multiplier(hits.mods) / 25.0;
    let full_combo_bonus = difficulty.maximum_legacy_combo_score * mod_multiplier(hits.mods);

    // No hit had more combo than the play's longest, nor more than it has in a full combo.
    let most_combo_bonus = full_combo_bonus.min(300.0 * hit_count * max_combo * multiplier);
    let slider_score = difficulty.nested_score_per_object * f64::from(difficulty.n_objects());
    let most = hit_value + most_combo_bonus + slider_score + max_spinner_score(beatmap, hits.mods);

    // Each combo missing from a full combo costs at most a 300 at the beatmap's full combo, and so does each hit that
    // isn't a 300 cost at most the rest of a 300 at the play's longest combo.
    let missing_combo = (beatmap_max_combo - max_combo).max(0.0);
    let missing_hit_value = 200.0 * n100 + 250.0 * n50;
    let least_combo_bonus = full_combo_bonus
        - 300.0 * missing_combo * beatmap_max_combo * multiplier
        - missing_hit_value * max_combo * multiplier
        // osu! rounds the bonus of every hit down
        - hit_count;
    let least = hit_value + least_combo_bonus.max(0.0);

    least.floor() as i64..=most.ceil() as i64
}

fn max_spinner_score(beatmap: &Beatmap, mods: u32) -> f64 {
    let spinner_seconds: f64 = beatmap
        .hit_objects
        .iter()
        .map(|object| match &object.kind {
            HitObjectKind::Spinner(spinner) => spinner.duration / 1000.0,
            _ => 0.0,
        })
        .sum();
    spinner_seconds / clock_rate(mods) * MAX_SPINNER_SCORE_PER_SECOND
}

const NO_FAIL: u32 = 1;
const EASY: u32 = 1 << 1;
const HIDDEN: u32 = 1 << 3;
const HARD_ROCK: u32 = 1 << 4;
const DOUBLE_TIME: u32 = 1 << 6;
const HALF_TIME: u32 = 1 << 8;
const FLASHLIGHT: u32 = 1 << 10;
const SPUN_OUT: u32 = 1 << 12;
pub const SCORE_V2: u32 = 1 << 29;

/// Nightcore plays have the double time mod as well.
fn clock_rate(mods: u32) -> f64 {
    if mods & DOUBLE_TIME != 0 {
        1.5
    } else if mods & HALF_TIME != 0 {
        0.75
    } else {
        1.0
    }
}

/// What the mods multiply the combo bonus of every hit by.
fn mod_multiplier(mods: u32) -> f64 {
    [
        (NO_FAIL, 0.5),
        (EASY, 0.5),
        (HIDDEN, 1.06),
        (HARD_ROCK, 1.06),
        (DOUBLE_TIME, 1.12),
        (HALF_TIME, 0.3),
        (FLASHLIGHT, 1.12),
        (SPUN_OUT, 0.9),
    ]
    .into_iter()
    .filter(|(flag, _)| mods & flag != 0)
    .map(|(_, multiplier)| multiplier)
    .product()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usecases::vanilla_performance;
    use vanilla_pp::any::DifficultyAttributes;

    const HDHRDTFL: u32 = HIDDEN | HARD_ROCK | DOUBLE_TIME | FLASHLIGHT;

    /// As osu! sends it
    fn wrapped(real: i64) -> i64 {
        i64::from(real as i32)
    }

    /// Circles only, 10 a second, whose difficulty settings and density make osu!'s difficulty multiplier 4
    fn circles(count: u32) -> Beatmap {
        let objects: String = (0..count)
            .map(|i| format!("{},192,{},1,0,0:0:0:0:\n", 100 + i % 2 * 50, i * 100))
            .collect();
        let osu_file = format!(
            "osu file format v14\n\n[General]\nMode: 0\n\n[Difficulty]\nHPDrainRate:5\nCircleSize:5\n\
            OverallDifficulty:5\nApproachRate:9\nSliderMultiplier:1.4\nSliderTickRate:1\n\n\
            [TimingPoints]\n0,300,4,2,0,50,1,0\n\n[HitObjects]\n{objects}"
        );
        Beatmap::from_bytes(osu_file.as_bytes()).unwrap()
    }

    /// osu!'s score for hitting only 300s, with a miss whenever the combo reaches `max_combo`
    fn score_of_300s(hits: u32, max_combo: u32) -> i64 {
        let multiplier = 4.0 * 1.06 * 1.06 * 1.12 * 1.12;
        (0..hits)
            .map(|hit| (hit % max_combo).saturating_sub(1))
            .map(|combo| 300 + (300.0 * f64::from(combo) * multiplier / 25.0) as i64)
            .sum()
    }

    fn answers(objects: u32, n300: u32, max_combo: u32, sent: i64) -> Vec<i64> {
        let beatmap = circles(objects);
        let difficulty = vanilla_performance::difficulty(&beatmap, 0, HDHRDTFL).unwrap();
        let DifficultyAttributes::Osu(difficulty) = difficulty else {
            unreachable!()
        };
        assert_eq!(difficulty.legacy_score_base_multiplier, 4.0);
        let hits = Hits {
            mods: HDHRDTFL,
            max_combo,
            n300,
            n100: 0,
            n50: 0,
        };
        possible_total_scores(sent, &hits, &beatmap, &difficulty)
    }

    #[test]
    fn a_score_that_fits_in_32_bits_is_as_sent() {
        let real = score_of_300s(1000, 1000);
        assert_eq!(answers(1000, 1000, 1000, real), [real]);
    }

    #[test]
    fn a_full_combo_that_wrapped_to_a_negative_number_gets_its_real_score() {
        let real = score_of_300s(9000, 9000);
        assert!(wrapped(real) < 0);
        assert_eq!(answers(9000, 9000, 9000, wrapped(real)), [real]);
    }

    #[test]
    fn a_full_combo_that_wrapped_to_a_positive_number_gets_its_real_score() {
        let real = score_of_300s(12_000, 12_000);
        assert!(real > 1 << 32 && wrapped(real) > 0);
        assert_eq!(answers(12_000, 12_000, 12_000, wrapped(real)), [real]);
    }

    #[test]
    fn many_short_combos_cannot_wrap() {
        let real = score_of_300s(10_000, 5);
        assert_eq!(answers(12_000, 10_000, 5, real), [real]);
        assert!(answers(12_000, 10_000, 5, -1_000_000_000).is_empty());
    }

    #[test]
    fn score_v2_plays_keep_their_score() {
        let beatmap = circles(12_000);
        let possible = |mods| {
            let difficulty = vanilla_performance::difficulty(&beatmap, 0, mods).unwrap();
            let play = vanilla_performance::Play {
                mods,
                max_combo: 12_000,
                misses: 0,
                result: vanilla_performance::PlayResult::HitCounts {
                    n300: 11_760,
                    n100: 240,
                    n50: 0,
                    n_geki: 0,
                    n_katu: 0,
                    total_score: 950_000,
                },
            };
            play.possible_total_scores(&beatmap, &difficulty)
        };

        assert_eq!(possible(SCORE_V2), None);
        // The same number can only have wrapped without it
        assert!(possible(HDHRDTFL).is_some_and(|scores| !scores.contains(&950_000)));
    }

    #[test]
    fn numbers_osu_never_sends_are_handled() {
        for sent in [i64::MIN, i64::MAX] {
            assert!(answers(1000, 1000, 1000, sent).is_empty());
            assert!(answers(1000, u32::MAX, u32::MAX, sent).len() < 1000);
        }
    }

    #[test]
    fn hits_and_combo_cannot_always_tell_scores_apart() {
        // One combo of 9,000 and any number of shorter ones
        let answers = answers(16_000, 15_000, 9000, 1_500_000_000);
        assert_eq!(answers, [1_500_000_000, 1_500_000_000 + (1 << 32)]);
    }
}
