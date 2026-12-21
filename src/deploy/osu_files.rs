//! Where the recalculation reads `.osu` files from.

use std::io::ErrorKind;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use anyhow::anyhow;

use crate::context::Context;
use crate::usecases;

/// Reads a beatmap's `.osu` file from a local folder when the folder has the version the scores
/// were set on, and otherwise from beatmaps-service. A file of another version fails the beatmap:
/// its scores were set on a map that no longer exists, and keep their pp.
pub struct OsuFiles {
    /// A folder of `<beatmap_id>.osu` files, such as one synced from beatmaps-service's storage
    dir: Option<PathBuf>,
    pub read_locally: AtomicU64,
    pub fetched: AtomicU64,
    /// Files whose md5 is not the scores' `beatmap_md5`: the beatmap was updated after the scores
    pub other_version: AtomicU64,
}

impl OsuFiles {
    pub fn new(dir: Option<PathBuf>) -> Self {
        Self {
            dir,
            read_locally: AtomicU64::new(0),
            fetched: AtomicU64::new(0),
            other_version: AtomicU64::new(0),
        }
    }

    pub async fn read(
        &self,
        beatmap_id: i32,
        beatmap_md5: &str,
        ctx: Arc<Context>,
    ) -> anyhow::Result<Vec<u8>> {
        if let Some(dir) = &self.dir {
            match tokio::fs::read(dir.join(format!("{beatmap_id}.osu"))).await {
                Ok(bytes) if md5_hex(&bytes) == beatmap_md5 => {
                    self.read_locally.fetch_add(1, Ordering::Relaxed);
                    return Ok(bytes);
                }
                Ok(_) => {}
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }

        let bytes = usecases::beatmaps::fetch_beatmap_osu_file(beatmap_id, ctx).await?;
        self.fetched.fetch_add(1, Ordering::Relaxed);
        if md5_hex(&bytes) != beatmap_md5 {
            self.other_version.fetch_add(1, Ordering::Relaxed);
            return Err(anyhow!(
                "the .osu file of beatmap {beatmap_id} is another version than the scores were set on"
            ));
        }

        Ok(bytes)
    }
}

fn md5_hex(bytes: &[u8]) -> String {
    format!("{:x}", md5::compute(bytes))
}
