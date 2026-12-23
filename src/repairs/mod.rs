//! Repairs make what is derived from scores right again after something changed the scores, their
//! player or their beatmap: each player's best score on a beatmap, the beatmap's first place, and
//! the player's stats and place on the leaderboards. Scores keep the pp they have; only recent ones
//! with 0 pp are calculated again.
//!
//! A job only names what to check. It reads everything else as it is when the job runs, so running
//! one twice, late, or after its cause was undone is harmless.

mod changes;
mod outdated_beatmaps;
mod queue;

use std::sync::Arc;
use std::time::Duration;

use crate::context::Context;
use crate::deploy::beatmap::BeatmapRepair;
use crate::deploy::shared_redis::SharedRedis;
use crate::deploy::{leaderboards, players, unix_time, wait_out_race_margin};
use crate::deploy::{Scope, MAX_CATCH_UP_PASSES, RACE_MARGIN_SECONDS};
use queue::RepairQueue;

pub use changes::watch as watch_for_changes;
pub use queue::serve;

/// A submission that read the player or the beatmap before it changed may not have stored its score
/// yet when the job starts. This gives it time to, so that the job sees it.
const SUBMISSION_GRACE: Duration = Duration::from_secs(3);
/// A player can hold tens of thousands of first places. A job repairs this many beatmaps and queues
/// the rest as a new one, so that others get their turn and none reaches RabbitMQ's 30 minutes.
const MAX_BEATMAPS_PER_JOB: usize = 2000;

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum RepairJob {
    /// The beatmap changed: its status, its version, or that it exists
    Beatmap { beatmap_md5: String },
    /// The player or their scores changed: a restriction or its end, a wipe, a rollback, or a
    /// score they chose as their best
    Player { user_id: i32 },
    /// The player's best score on some beatmap changed. Beatmap and player jobs queue these.
    PlayerStats { user_id: i32, mode: i32, rx: i32 },
}

/// Whose stats a beatmap's repair queues, of the players whose best it moves.
#[derive(Clone, Copy)]
enum StatsOf {
    /// The caller queues everyone's
    Nobody,
    /// The caller rebuilds this player's itself
    OthersThan(i32),
}

struct Repairer {
    ctx: Arc<Context>,
    redis: SharedRedis,
    queue: RepairQueue,
}

impl Repairer {
    async fn run(&self, job: &RepairJob) -> anyhow::Result<()> {
        match job {
            RepairJob::Beatmap { beatmap_md5 } => self.repair_beatmap(beatmap_md5).await,
            RepairJob::Player { user_id } => self.repair_player(*user_id).await,
            RepairJob::PlayerStats { user_id, mode, rx } => {
                let scope = Scope {
                    mode: *mode,
                    rx: *rx,
                };
                anyhow::ensure!(Scope::ALL.contains(&scope), "there is no {scope:?}");
                self.repair_stats(*user_id, scope).await
            }
        }
    }

    async fn repair_beatmap(&self, beatmap_md5: &str) -> anyhow::Result<()> {
        tokio::time::sleep(SUBMISSION_GRACE).await;
        for scope in Scope::ALL {
            self.repair_bests_and_first_place(beatmap_md5, scope, StatsOf::Nobody)
                .await?;

            // Whether the beatmap counts towards stats may have changed, so everyone's are rebuilt
            let players =
                outdated_beatmaps::players_with_a_best(beatmap_md5, scope, self.ctx.clone())
                    .await?;
            self.queue_stats(&players, scope).await?;
        }
        Ok(())
    }

    async fn repair_player(&self, user_id: i32) -> anyhow::Result<()> {
        tokio::time::sleep(SUBMISSION_GRACE).await;
        // First, because a restricted player's first places can take many minutes to hand over
        for scope in Scope::ALL {
            leaderboards::update_player(user_id, scope, &self.ctx, &self.redis).await?;
        }

        let mut beatmaps_left = MAX_BEATMAPS_PER_JOB;
        for scope in Scope::ALL {
            if !self
                .repair_player_in(user_id, scope, &mut beatmaps_left)
                .await?
            {
                return self.queue.publish(&RepairJob::Player { user_id }).await;
            }
        }
        Ok(())
    }

    /// Repairs the player again while a submission of theirs may have raced the last repair.
    /// Returns false if it stopped because no beatmaps were left to repair in this job.
    async fn repair_player_in(
        &self,
        user_id: i32,
        scope: Scope,
        beatmaps_left: &mut usize,
    ) -> anyhow::Result<bool> {
        for _ in 0..MAX_CATCH_UP_PASSES {
            let started = unix_time()?;
            let beatmaps = outdated_beatmaps::for_player(user_id, scope, self.ctx.clone()).await?;
            log::info!(user_id = user_id, mode = scope.mode, rx = scope.rx, beatmaps = beatmaps.len(); "Repairing player");
            for beatmap_md5 in &beatmaps {
                if *beatmaps_left == 0 {
                    return Ok(false);
                }
                // One whose first place can't be stored stays on the list, and doesn't count
                if self
                    .repair_bests_and_first_place(beatmap_md5, scope, StatsOf::OthersThan(user_id))
                    .await?
                {
                    *beatmaps_left -= 1;
                }
            }
            players::rebuild_stats(user_id, scope, self.ctx.clone(), &self.redis).await?;

            if !self.waited_for_submissions(user_id, scope, started).await? {
                return Ok(true);
            }
        }
        anyhow::bail!("player {user_id} kept submitting scores in {scope:?} during their repair")
    }

    /// Repairs again while a submission may have raced the last repair. Returns whether anything
    /// was wrong.
    async fn repair_bests_and_first_place(
        &self,
        beatmap_md5: &str,
        scope: Scope,
        stats_to_queue: StatsOf,
    ) -> anyhow::Result<bool> {
        for pass in 0..MAX_CATCH_UP_PASSES {
            let started = unix_time()?;
            let repair = BeatmapRepair::plan(beatmap_md5, scope, self.ctx.clone()).await?;
            if !repair.is_needed() {
                return Ok(pass > 0);
            }

            // Before the write, because a retry after it would no longer find these players. This
            // job finishes before the queue gives out the next, so they are read after the write.
            if let StatsOf::OthersThan(user_id) = stats_to_queue {
                let others: Vec<i32> = repair
                    .affected_users()
                    .iter()
                    .copied()
                    .filter(|affected| *affected != user_id)
                    .collect();
                self.queue_stats(&others, scope).await?;
            }
            repair.write(self.ctx.clone()).await?;

            let raced = outdated_beatmaps::newest_pass_on_beatmap(
                beatmap_md5,
                scope,
                started - RACE_MARGIN_SECONDS,
                self.ctx.clone(),
            )
            .await?;
            match raced {
                Some(time) => wait_out_race_margin(time).await?,
                None => return Ok(true),
            }
        }
        anyhow::bail!("scores kept arriving on {beatmap_md5} in {scope:?} while it was repaired")
    }

    /// Rebuilds again while a submission may have raced the last rebuild.
    async fn repair_stats(&self, user_id: i32, scope: Scope) -> anyhow::Result<()> {
        for _ in 0..MAX_CATCH_UP_PASSES {
            let started = unix_time()?;
            players::rebuild_stats(user_id, scope, self.ctx.clone(), &self.redis).await?;
            if !self.waited_for_submissions(user_id, scope, started).await? {
                return Ok(());
            }
        }
        anyhow::bail!("player {user_id} kept submitting scores in {scope:?} during their rebuild")
    }

    /// If a submission of the player may have raced what was read since `started`, waits until all
    /// it writes is written, and returns true.
    async fn waited_for_submissions(
        &self,
        user_id: i32,
        scope: Scope,
        started: i32,
    ) -> anyhow::Result<bool> {
        let newest = outdated_beatmaps::newest_pass_of_player(
            user_id,
            scope,
            started - RACE_MARGIN_SECONDS,
            self.ctx.clone(),
        )
        .await?;
        let Some(time) = newest else {
            return Ok(false);
        };
        wait_out_race_margin(time).await?;
        Ok(true)
    }

    async fn queue_stats(&self, user_ids: &[i32], scope: Scope) -> anyhow::Result<()> {
        for &user_id in user_ids {
            self.queue
                .publish(&RepairJob::PlayerStats {
                    user_id,
                    mode: scope.mode,
                    rx: scope.rx,
                })
                .await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jobs_are_read_from_json() {
        let read = |json: &str| serde_json::from_str::<RepairJob>(json).ok();

        assert_eq!(
            read(r#"{"type": "player", "user_id": 1001}"#),
            Some(RepairJob::Player { user_id: 1001 })
        );
        assert_eq!(
            read(r#"{"type": "beatmap", "beatmap_md5": "f12ed59ad1e48e2003a5edf72a464700"}"#),
            Some(RepairJob::Beatmap {
                beatmap_md5: "f12ed59ad1e48e2003a5edf72a464700".to_owned()
            })
        );
        assert_eq!(read(r#"{"type": "player"}"#), None);
        assert_eq!(read(r#"{"type": "clan", "clan_id": 1}"#), None);
    }
}
