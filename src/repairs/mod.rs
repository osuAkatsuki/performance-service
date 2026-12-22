//! Repairs make what is derived from scores right again after something changed the scores, their
//! player or their beatmap: each player's best score on a beatmap, the beatmap's first place, and
//! the player's stats and place on the leaderboards. Scores keep the pp they have.
//!
//! A job only names what to check. It reads everything else as it is when the job runs, so running
//! one twice, late, or after its cause was undone is harmless.

mod outdated_beatmaps;
mod queue;

use std::sync::Arc;

use crate::context::Context;
use crate::deploy::beatmap::BeatmapRepair;
use crate::deploy::shared_redis::SharedRedis;
use crate::deploy::{players, unix_time, wait_out_race_margin};
use crate::deploy::{Scope, MAX_CATCH_UP_PASSES, RACE_MARGIN_SECONDS};
use queue::RepairQueue;

pub use queue::serve;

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
        for scope in Scope::ALL {
            self.repair_bests_and_first_place(beatmap_md5, scope)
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
        let mut beatmaps_left = MAX_BEATMAPS_PER_JOB;
        let mut repaired_any = false;
        let mut finished = true;
        for scope in Scope::ALL {
            let beatmaps = outdated_beatmaps::for_player(user_id, scope, self.ctx.clone()).await?;
            log::info!(user_id = user_id, mode = scope.mode, rx = scope.rx, beatmaps = beatmaps.len(); "Repairing player");
            for beatmap_md5 in beatmaps.iter().take(beatmaps_left) {
                repaired_any |= self
                    .repair_bests_and_first_place(beatmap_md5, scope)
                    .await?;
            }
            finished &= beatmaps.len() <= beatmaps_left;
            beatmaps_left = beatmaps_left.saturating_sub(beatmaps.len());
            self.repair_stats(user_id, scope).await?;
        }

        if finished {
            return Ok(());
        }
        // Beatmaps that can't be repaired stay on the list, so without progress there is no end
        anyhow::ensure!(
            repaired_any,
            "none of {MAX_BEATMAPS_PER_JOB} beatmaps could be repaired"
        );
        self.queue.publish(&RepairJob::Player { user_id }).await
    }

    /// Repairs again while a submission may have raced the last repair. Returns whether anything
    /// was wrong.
    async fn repair_bests_and_first_place(
        &self,
        beatmap_md5: &str,
        scope: Scope,
    ) -> anyhow::Result<bool> {
        for pass in 0..MAX_CATCH_UP_PASSES {
            let started = unix_time()?;
            let repair = BeatmapRepair::plan(beatmap_md5, scope, self.ctx.clone()).await?;
            if !repair.is_needed() {
                return Ok(pass > 0);
            }

            // Before the write, because a retry after it would no longer find these players. This
            // job finishes before the queue gives out the next, so they are read after the write.
            self.queue_stats(repair.affected_users(), scope).await?;
            repair.write(self.ctx.clone()).await?;

            let latest =
                outdated_beatmaps::latest_best_on_beatmap(beatmap_md5, scope, self.ctx.clone())
                    .await?;
            match latest {
                Some(time) if time >= started - RACE_MARGIN_SECONDS => {
                    wait_out_race_margin(time).await?
                }
                _ => return Ok(true),
            }
        }
        log::warn!(beatmap_md5 = beatmap_md5, mode = scope.mode, rx = scope.rx; "Scores kept arriving while the beatmap was repaired");
        Ok(true)
    }

    /// Rebuilds again while a submission may have raced the last rebuild.
    async fn repair_stats(&self, user_id: i32, scope: Scope) -> anyhow::Result<()> {
        for _ in 0..MAX_CATCH_UP_PASSES {
            let started = unix_time()?;
            players::rebuild_stats(user_id, scope, self.ctx.clone(), &self.redis).await?;

            let latest =
                outdated_beatmaps::latest_best_of_player(user_id, scope, self.ctx.clone()).await?;
            match latest {
                Some(time) if time >= started - RACE_MARGIN_SECONDS => {
                    wait_out_race_margin(time).await?
                }
                _ => return Ok(()),
            }
        }
        log::warn!(user_id = user_id, mode = scope.mode, rx = scope.rx; "Scores kept arriving while the player's stats were rebuilt");
        Ok(())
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
    fn jobs_are_read_from_the_json_other_services_send() {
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
