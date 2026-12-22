use redis::aio::MultiplexedConnection;
use redis::AsyncCommands;

use super::id_set::IdSet;
use super::MAX_CHANGES_PER_CHECK;

/// The ids that a property held for at the last check, such as the players who were public. Kept
/// in Redis, so that changes made while nothing was checking are found.
#[derive(Clone, Copy)]
pub struct SeenIds {
    name: &'static str,
}

impl SeenIds {
    pub const fn new(name: &'static str) -> Self {
        Self { name }
    }

    fn seen_key(&self) -> String {
        format!("performance-service:repairs:{}", self.name)
    }

    /// Whose repairs the last check may not have queued
    fn unqueued_key(&self) -> String {
        format!("performance-service:repairs:unqueued_{}", self.name)
    }

    /// The ids whose repairs have to be queued: those that the property started or stopped holding
    /// for, or those that the last check failed to queue. Call `mark_queued` once they are.
    pub async fn changed(
        &self,
        now: &[i32],
        redis: &mut MultiplexedConnection,
    ) -> anyhow::Result<Vec<i32>> {
        // An id has a bit at its place, which a negative one can't have
        anyhow::ensure!(
            now.iter().all(|id| *id >= 0),
            "{} has a negative id",
            self.name
        );
        let now = IdSet::new(now);
        let (seen, unqueued): (Option<Vec<u8>>, Option<Vec<u8>>) =
            redis.mget(&[self.seen_key(), self.unqueued_key()]).await?;
        let Some(mut seen) = seen.map(IdSet) else {
            log::info!(what = self.name; "No earlier check to compare with; watching for changes from now on");
            let _: () = redis.set(self.seen_key(), now.0).await?;
            return Ok(Vec::new());
        };

        let mut changed = IdSet(unqueued.unwrap_or_default()).ids();
        if changed.is_empty() {
            changed = seen.difference(&now);
            changed.truncate(MAX_CHANGES_PER_CHECK);
            for &id in &changed {
                seen.toggle(id);
            }
        }
        if changed.is_empty() {
            return Ok(changed);
        }

        // Saved before they are queued. The other way around, a repair whose save failed would be
        // queued again by every check, and the next change of that id would look like none.
        let _: () = redis
            .mset(&[
                (self.seen_key(), seen.0),
                (self.unqueued_key(), IdSet::new(&changed).0),
            ])
            .await?;
        Ok(changed)
    }

    pub async fn mark_queued(&self, redis: &mut MultiplexedConnection) -> anyhow::Result<()> {
        Ok(redis.del(self.unqueued_key()).await?)
    }
}
