use std::sync::{Arc, LazyLock};
use std::time::Duration;

use crate::context::Context;

/// One client for every request, so that connections to beatmaps-service are reused instead of opened each time.
/// beatmaps-service keeps idle connections for 2 hours, so the client closes them first.
static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .pool_idle_timeout(Duration::from_secs(60 * 60))
        .build()
        .expect("Failed to build the HTTP client")
});

pub async fn fetch_beatmap_osu_file(
    beatmap_id: i32,
    context: Arc<Context>,
) -> anyhow::Result<Vec<u8>> {
    let base_url = &context.config.beatmaps_service_base_url;
    let url = &format!("{base_url}/api/osu-api/v1/osu-files/{beatmap_id}");
    let osu_response = CLIENT.get(url).send().await?.error_for_status()?;

    let response_bytes = osu_response.bytes().await?.to_vec();

    Ok(response_bytes)
}
