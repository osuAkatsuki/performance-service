//! The real total score of an osu!standard play without relax or autopilot.
//!
//! osu! sends total scores as 32-bit numbers, and the longest plays score more than those can hold, so they wrap around:
//! what arrives is the real score minus some multiple of 2^32. The scores it can stand for are so far apart that a rough
//! estimate of the score tells which one is real.

use vanilla_pp::osu::OsuDifficultyAttributes;

const WRAP: i64 = 1 << 32;

/// How far the real score can be from the estimate, as a share of the estimate.
const MAX_ESTIMATE_ERROR: f64 = 0.25;

/// What a play tells about its score, apart from the score itself.
pub struct Hits {
    pub mods: u32,
    pub max_combo: u32,
    pub n300: u32,
    pub n100: u32,
    pub n50: u32,
}

/// The play's real total score, or the one osu! sent if none it can stand for is close to the estimate.
///
/// Doesn't apply to plays with ScoreV2, which scores differently and only goes up to about a million.
pub fn real_total_score(sent: i64, hits: &Hits, difficulty: &OsuDifficultyAttributes) -> i64 {
    let estimate = estimated_total_score(hits, difficulty);
    let wrapped = i64::from(sent as i32);
    let wraps = ((estimate - wrapped as f64) / WRAP as f64).round() as i64;
    let closest = wrapped + wraps * WRAP;

    match (closest as f64 - estimate).abs() <= estimate * MAX_ESTIMATE_ERROR {
        true => closest,
        false => sent,
    }
}

/// A full combo's score, scaled down to the play's accuracy and combo. The combo counts twice: a shorter one has fewer
/// hits, and each of them is worth less.
fn estimated_total_score(hits: &Hits, difficulty: &OsuDifficultyAttributes) -> f64 {
    let [n300, n100, n50] = [hits.n300, hits.n100, hits.n50].map(f64::from);
    let hit_value = 300.0 * n300 + 100.0 * n100 + 50.0 * n50;
    let accuracy = hit_value / (300.0 * (n300 + n100 + n50));
    let combo = f64::from(hits.max_combo) / f64::from(difficulty.max_combo);
    let full_combo_bonus = difficulty.maximum_legacy_combo_score * mod_multiplier(hits.mods);

    hit_value + full_combo_bonus * accuracy * combo.min(1.0).powi(2)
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
    use vanilla_pp::Beatmap;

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

    fn real(objects: u32, n300: u32, max_combo: u32, sent: i64) -> i64 {
        let difficulty = vanilla_performance::difficulty(&circles(objects), 0, HDHRDTFL).unwrap();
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
        real_total_score(sent, &hits, &difficulty)
    }

    #[test]
    fn a_score_that_fits_in_32_bits_is_as_sent() {
        let score = score_of_300s(1000, 1000);
        assert_eq!(real(1000, 1000, 1000, score), score);
    }

    #[test]
    fn a_full_combo_that_wrapped_to_a_negative_number_gets_its_real_score() {
        let score = score_of_300s(9000, 9000);
        assert!(wrapped(score) < 0);
        assert_eq!(real(9000, 9000, 9000, wrapped(score)), score);
    }

    #[test]
    fn a_full_combo_that_wrapped_to_a_positive_number_gets_its_real_score() {
        let score = score_of_300s(12_000, 12_000);
        assert!(score > WRAP && wrapped(score) > 0);
        assert_eq!(real(12_000, 12_000, 12_000, wrapped(score)), score);
    }

    #[test]
    fn a_play_with_a_miss_gets_its_real_score() {
        let score = score_of_300s(9000, 9000) + score_of_300s(1000, 1000);
        assert!(wrapped(score) < 0);
        assert_eq!(real(10_001, 10_000, 9000, wrapped(score)), score);
    }

    #[test]
    fn a_real_score_stays_the_same() {
        let score = score_of_300s(12_000, 12_000);
        assert_eq!(real(12_000, 12_000, 12_000, score), score);
    }

    #[test]
    fn scores_the_play_cannot_have_are_as_sent() {
        for sent in [i32::MIN.into(), -1_000_000_000, -1, i64::MIN, i64::MAX] {
            assert_eq!(real(12_000, 10_000, 5, sent), sent);
            assert_eq!(real(1000, 0, 0, sent), sent);
        }
    }

    #[test]
    fn score_v2_plays_keep_their_score() {
        let beatmap = circles(12_000);
        let difficulty = vanilla_performance::difficulty(&beatmap, 0, SCORE_V2).unwrap();
        let play = vanilla_performance::Play {
            mods: SCORE_V2,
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
        assert_eq!(play.real_total_score(&difficulty), Some(950_000));
    }
}
