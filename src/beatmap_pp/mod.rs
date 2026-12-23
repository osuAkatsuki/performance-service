//! What beatmaps are worth to somebody who wants pp, for the website's search: the pp of a good play
//! with the usual mods, and how many players farm it. akatsuki-api reads `beatmap_pp`.

mod calculation;
mod popularity;

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Mutex;
use tokio::time::Instant;

use crate::context::Context;
use crate::periodic::repeat;

/// The mods that somebody can look for pp with: none, HR, DT, and HD with DT.
const MODS: [i32; 4] = [0, HR, DT, HD | DT];
/// HR doesn't change mania
const MANIA_MODS: [i32; 2] = [0, DT];

const EZ: i32 = 1 << 1;
const HD: i32 = 1 << 3;
const HR: i32 = 1 << 4;
const DT: i32 = 1 << 6;
const HT: i32 = 1 << 8;
const FL: i32 = 1 << 10;

const INTERVAL: Duration = Duration::from_secs(10 * 60);
const TIMEOUT: Duration = Duration::from_secs(60 * 60);
/// What players farm changes slowly
const POPULARITY_INTERVAL: Duration = Duration::from_secs(3 * 60 * 60);

/// Keeps the table up to date until the process stops. One thing after the other, because writing to
/// the same rows from two transactions ends in deadlocks.
pub async fn keep_up_to_date(ctx: Arc<Context>) {
    let last_count = Mutex::new(None::<Instant>);
    repeat("pp of beatmaps", INTERVAL, TIMEOUT, || async {
        let calculated = calculation::calculate_outdated(&ctx).await;

        let mut last_count = last_count.lock().await;
        if last_count.is_none_or(|last| last.elapsed() >= POPULARITY_INTERVAL) {
            popularity::count(&ctx).await?;
            *last_count = Some(Instant::now());
        }
        // Not earlier, because players farm even if some files can't be fetched.
        calculated
    })
    .await
}
