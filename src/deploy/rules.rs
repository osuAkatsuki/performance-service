//! score-service's rules for a player's best score on a beatmap, a beatmap's first place, grades
//! and a player's total pp. The recalculation applies the same rules, so that the next submission
//! changes nothing it did not cause.
//!
//! Copied from osuAkatsuki/score-service-rs at a889166, which owns them: personal bests and first
//! places in `src/usecases/scores.rs` and `src/repositories/scores.rs`, accuracy and grades in
//! `src/entities/accuracy.rs`, leaderboard statuses in `src/models/beatmaps.rs`, and total pp in
//! `src/usecases/stats.rs`. A change to one of them there needs the same change here.

use std::cmp::Ordering;
use std::collections::HashMap;

/// The facts of a passed score that the rules read.
#[derive(Clone, Debug, PartialEq)]
pub struct Play {
    pub id: i64,
    pub user_id: i32,
    pub pp: f32,
    pub score: i32,
    pub time: i32,
    pub user_is_public: bool,
    /// Whether the player made it their best with bancho's !overwrite
    pub is_overwrite: bool,
}

/// A player's best score on a beatmap: the most pp, then the highest score, then the earliest.
/// score-service replaces a personal best when a new score has more pp, or the same pp and a higher
/// score.
pub fn better_best(a: &Play, b: &Play) -> Ordering {
    b.pp.total_cmp(&a.pp)
        .then(b.score.cmp(&a.score))
        .then(a.id.cmp(&b.id))
}

/// The id of each player's best score among a beatmap's passed scores in one mode. A play the
/// player chose with !overwrite takes their earlier ones out of the running, whatever their pp.
pub fn bests(plays: &[Play]) -> Vec<(i32, i64)> {
    let mut latest_overwrites: HashMap<i32, i64> = HashMap::new();
    for play in plays.iter().filter(|play| play.is_overwrite) {
        let latest = latest_overwrites.entry(play.user_id).or_insert(play.id);
        *latest = play.id.max(*latest);
    }

    let mut candidates: Vec<&Play> = plays
        .iter()
        .filter(|play| {
            latest_overwrites
                .get(&play.user_id)
                .is_none_or(|overwrite| play.id >= *overwrite)
        })
        .collect();
    candidates.sort_by(|a, b| a.user_id.cmp(&b.user_id).then(better_best(a, b)));

    let mut bests = Vec::new();
    for play in candidates {
        if bests.last().map(|(user_id, _)| *user_id) != Some(play.user_id) {
            bests.push((play.user_id, play.id));
        }
    }
    bests
}

/// What a beatmap's first place is decided by: score for vanilla, pp for relax and autopilot.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RankingMetric {
    Score,
    Pp,
}

impl RankingMetric {
    pub fn for_rx(rx: i32) -> Self {
        if rx == 0 {
            Self::Score
        } else {
            Self::Pp
        }
    }

    fn compare(self, a: &Play, b: &Play) -> Ordering {
        match self {
            Self::Score => b.score.cmp(&a.score),
            Self::Pp => b.pp.total_cmp(&a.pp),
        }
    }
}

/// The beatmap's first place among the given best scores: the best of a public player by the
/// ranking metric, the earliest on a tie. score-service ranks a new score first when no other
/// public player's best is worth as much or more.
pub fn first_place<'a>(best_plays: &[&'a Play], metric: RankingMetric) -> Option<&'a Play> {
    best_plays
        .iter()
        .filter(|play| play.user_is_public)
        .min_by(|a, b| metric.compare(a, b).then(a.time.cmp(&b.time)))
        .copied()
}

/// Beatmap statuses with leaderboards, and so first places: ranked, approved, qualified, loved.
pub fn has_leaderboards(ranked_status: i32) -> bool {
    matches!(ranked_status, 2..=5)
}

/// Beatmap statuses that count towards a player's stats: ranked and approved.
pub fn is_ranked(ranked_status: i32) -> bool {
    matches!(ranked_status, 2 | 3)
}

/// A score's hit counts, as score-service's `Accuracy`.
#[derive(Clone, Copy, Debug)]
pub struct Hits {
    pub count_300: u32,
    pub count_100: u32,
    pub count_50: u32,
    pub count_geki: u32,
    pub count_katu: u32,
    pub count_miss: u32,
}

impl Hits {
    fn total(&self, mode: i32) -> u32 {
        match mode {
            0 => self.count_300 + self.count_100 + self.count_50 + self.count_miss,
            1 => self.count_300 + self.count_100 + self.count_miss,
            2 => {
                self.count_300 + self.count_100 + self.count_50 + self.count_katu + self.count_miss
            }
            _ => {
                self.count_300
                    + self.count_100
                    + self.count_50
                    + self.count_geki
                    + self.count_katu
                    + self.count_miss
            }
        }
    }

    /// Accuracy in percent, computed in single precision as score-service does.
    pub fn accuracy(&self, mode: i32) -> f32 {
        let total_hits = self.total(mode);
        if total_hits == 0 {
            return 0.0;
        }

        match mode {
            0 => {
                let sum = self.count_300 * 300 + self.count_100 * 100 + self.count_50 * 50;
                100.0 * sum as f32 / (total_hits * 300) as f32
            }
            1 => {
                let sum = self.count_300 * 2 + self.count_100;
                100.0 * sum as f32 / (total_hits * 2) as f32
            }
            2 => {
                let sum = self.count_300 + self.count_100 + self.count_50;
                100.0 * sum as f32 / total_hits as f32
            }
            _ => {
                let sum = (self.count_300 + self.count_geki) * 300
                    + self.count_katu * 200
                    + self.count_100 * 100
                    + self.count_50 * 50;
                100.0 * sum as f32 / (total_hits * 300) as f32
            }
        }
    }

    fn std_taiko_grade(&self, silver: bool) -> Grade {
        let total_hits = self.total(0);
        if total_hits == 0 {
            return Grade::D;
        }

        if self.count_300 == total_hits {
            return if silver { Grade::XH } else { Grade::X };
        }

        let total_hits = total_hits as f32;
        let ratio_300 = self.count_300 as f32 / total_hits;
        let ratio_50 = self.count_50 as f32 / total_hits;

        if ratio_300 > 0.9 && ratio_50 <= 0.01 && self.count_miss == 0 {
            if silver {
                Grade::SH
            } else {
                Grade::S
            }
        } else if ratio_300 > 0.9 || (ratio_300 > 0.8 && self.count_miss == 0) {
            Grade::A
        } else if ratio_300 > 0.8 || (ratio_300 > 0.7 && self.count_miss == 0) {
            Grade::B
        } else if ratio_300 > 0.6 {
            Grade::C
        } else {
            Grade::D
        }
    }

    /// The grade score-service counts in a player's stats.
    pub fn grade(&self, mode: i32, mods: i32) -> Grade {
        const HIDDEN: i32 = 1 << 3;
        const FLASHLIGHT: i32 = 1 << 10;
        const FADE_IN: i32 = 1 << 20;
        let silver = mods & (HIDDEN | FLASHLIGHT | FADE_IN) != 0;

        // (minimum accuracy for S, A, B, C) in catch and mania
        let thresholds = match mode {
            0 | 1 => return self.std_taiko_grade(silver),
            2 => (98.0, 94.0, 90.0, 85.0),
            _ => (95.0, 90.0, 80.0, 70.0),
        };

        let accuracy = self.accuracy(mode);
        if accuracy == 100.0 {
            if silver {
                Grade::XH
            } else {
                Grade::X
            }
        } else if accuracy > thresholds.0 {
            if silver {
                Grade::SH
            } else {
                Grade::S
            }
        } else if accuracy > thresholds.1 {
            Grade::A
        } else if accuracy > thresholds.2 {
            Grade::B
        } else if accuracy > thresholds.3 {
            Grade::C
        } else {
            Grade::D
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Grade {
    XH,
    X,
    SH,
    S,
    A,
    B,
    C,
    D,
}

impl Grade {
    /// The `user_stats` column that counts this grade.
    pub fn column(self) -> &'static str {
        match self {
            Grade::XH => "xh_count",
            Grade::X => "x_count",
            Grade::SH => "sh_count",
            Grade::S => "s_count",
            Grade::A => "a_count",
            Grade::B => "b_count",
            Grade::C => "c_count",
            Grade::D => "d_count",
        }
    }
}

/// Bonus pp grows by less than 0.0001 in total past this many ranked scores, so score-service
/// stops counting there.
pub const BONUS_PP_RANKED_SCORES_LIMIT: i64 = 3500;

/// A player's total pp and average accuracy from their top plays, sorted by pp, and their number
/// of ranked best scores, as score-service computes them. Both are 0 without any, which is what
/// score-service leaves until a player's first ranked best.
pub fn total_pp_and_accuracy(top_plays: &[(f64, f64)], ranked_scores: i64) -> (u32, f64) {
    if top_plays.is_empty() {
        return (0, 0.0);
    }

    let mut weighted_pp = 0.0;
    let mut weighted_accuracy = 0.0;
    for (i, (pp, accuracy)) in top_plays.iter().enumerate() {
        let weight = 0.95f64.powi(i as _);
        weighted_pp += pp * weight;
        weighted_accuracy += accuracy * weight;
    }

    // The weights of fewer than 100 scores add up to less than 20
    let total_weight = 20.0 * (1.0 - 0.95f64.powi(top_plays.len() as _));
    let bonus_pp = 416.6667 * (1.0 - 0.995f64.powi(ranked_scores as _));

    (
        (weighted_pp + bonus_pp).round() as u32,
        weighted_accuracy / total_weight,
    )
}

/// How many of a player's bests on ranked beatmaps have each grade.
#[derive(Clone, Copy, Debug, Default, PartialEq, sqlx::FromRow)]
pub struct GradeCounts {
    pub xh_count: u32,
    pub x_count: u32,
    pub sh_count: u32,
    pub s_count: u32,
    pub a_count: u32,
    pub b_count: u32,
    pub c_count: u32,
    pub d_count: u32,
}

impl GradeCounts {
    pub fn add(&mut self, grade: Grade) {
        let count = match grade {
            Grade::XH => &mut self.xh_count,
            Grade::X => &mut self.x_count,
            Grade::SH => &mut self.sh_count,
            Grade::S => &mut self.s_count,
            Grade::A => &mut self.a_count,
            Grade::B => &mut self.b_count,
            Grade::C => &mut self.c_count,
            Grade::D => &mut self.d_count,
        };
        *count += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn play(id: i64, user_id: i32, pp: f32, score: i32, time: i32) -> Play {
        Play {
            id,
            user_id,
            pp,
            score,
            time,
            user_is_public: true,
            is_overwrite: false,
        }
    }

    fn overwrite(play: Play) -> Play {
        Play {
            is_overwrite: true,
            ..play
        }
    }

    #[test]
    fn a_players_best_has_the_most_pp_then_the_highest_score_then_is_earliest() {
        let plays = [
            play(1, 7, 100.0, 500, 0),
            play(2, 7, 120.0, 400, 0),
            play(3, 8, 50.0, 300, 0),
            play(4, 8, 50.0, 900, 0),
            play(5, 9, 10.0, 100, 0),
            play(6, 9, 10.0, 100, 0),
        ];

        assert_eq!(bests(&plays), vec![(7, 2), (8, 4), (9, 5)]);
    }

    #[test]
    fn an_overwrite_stays_the_best_until_a_later_play_is_worth_more() {
        let earlier = play(1, 7, 300.0, 900, 0);
        let overwriting = overwrite(play(2, 7, 100.0, 500, 0));
        let later_and_worse = play(3, 7, 80.0, 400, 0);
        let later_and_better = play(4, 7, 120.0, 600, 0);
        let other_player = play(5, 8, 50.0, 300, 0);

        let mut plays = vec![earlier, overwriting, later_and_worse, other_player];
        assert_eq!(bests(&plays), vec![(7, 2), (8, 5)]);

        plays.push(later_and_better);
        assert_eq!(bests(&plays), vec![(7, 4), (8, 5)]);
    }

    #[test]
    fn the_latest_of_a_players_overwrites_counts() {
        let plays = [
            play(1, 7, 300.0, 900, 0),
            overwrite(play(3, 7, 50.0, 300, 0)),
            overwrite(play(2, 7, 100.0, 500, 0)),
        ];

        assert_eq!(bests(&plays), vec![(7, 3)]);
    }

    #[test]
    fn first_place_goes_to_the_top_public_best_and_to_the_earliest_on_a_tie() {
        let early = play(1, 7, 100.0, 1000, 10);
        let late = play(2, 8, 300.0, 1000, 20);
        let mut hidden = play(3, 9, 500.0, 5000, 5);
        hidden.user_is_public = false;
        let bests = [&early, &late, &hidden];

        assert_eq!(first_place(&bests, RankingMetric::Score), Some(&early));
        assert_eq!(first_place(&bests, RankingMetric::Pp), Some(&late));
        assert_eq!(first_place(&[&hidden], RankingMetric::Pp), None);
    }

    fn hits(
        count_300: u32,
        count_100: u32,
        count_50: u32,
        count_geki: u32,
        count_katu: u32,
        count_miss: u32,
    ) -> Hits {
        Hits {
            count_300,
            count_100,
            count_50,
            count_geki,
            count_katu,
            count_miss,
        }
    }

    // score-service's own grade cases.
    #[test]
    fn grades_follow_score_service() {
        const HIDDEN: i32 = 1 << 3;
        const FLASHLIGHT: i32 = 1 << 10;
        const FADE_IN: i32 = 1 << 20;

        let perfect = hits(100, 0, 0, 0, 0, 0);
        assert_eq!(perfect.grade(0, 0), Grade::X);
        assert_eq!(perfect.grade(0, HIDDEN), Grade::XH);

        let no_miss = hits(95, 5, 0, 0, 0, 0);
        assert_eq!(no_miss.grade(0, 0), Grade::S);
        assert_eq!(no_miss.grade(0, FLASHLIGHT), Grade::SH);

        assert_eq!(hits(95, 4, 0, 0, 0, 1).grade(0, 0), Grade::A);
        assert_eq!(hits(65, 20, 5, 0, 0, 10).grade(0, 0), Grade::C);

        let mania = hits(900, 20, 0, 60, 20, 0);
        assert_eq!(mania.grade(3, 0), Grade::S);
        assert_eq!(mania.grade(3, FADE_IN), Grade::SH);

        assert_eq!(hits(300, 40, 50, 0, 3, 7).grade(2, 0), Grade::A);
    }

    #[test]
    fn total_pp_weighs_each_play_5_percent_less_and_adds_bonus_pp() {
        let (pp, accuracy) = total_pp_and_accuracy(&[(300.0, 100.0), (200.0, 90.0)], 2);
        let bonus = 416.6667 * (1.0 - 0.995f64.powi(2));
        assert_eq!(pp, (300.0 + 190.0 + bonus).round() as u32);
        assert!((accuracy - (100.0 + 85.5) / 1.95).abs() < 1e-9);

        assert_eq!(total_pp_and_accuracy(&[], 0), (0, 0.0));
    }
}
