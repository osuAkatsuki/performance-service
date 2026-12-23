//! Work that the processor does regularly.

use std::future::Future;
use std::time::Duration;

/// Does something again and again, until the process stops. What a failed attempt missed, the next one
/// has to find.
pub async fn repeat<F>(
    what: &str,
    interval: Duration,
    timeout: Duration,
    mut attempt: impl FnMut() -> F,
) where
    F: Future<Output = anyhow::Result<()>>,
{
    let mut interval = tokio::time::interval(interval);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        let failure = match tokio::time::timeout(timeout, attempt()).await {
            Ok(Ok(())) => continue,
            Ok(Err(e)) => format!("{e:#}"),
            Err(_) => format!("still running after {timeout:?}"),
        };
        log::error!(what = what, error = failure; "A periodic task failed");
    }
}
