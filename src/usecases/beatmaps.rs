use std::io::ErrorKind;
use std::path::Path;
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
    download(&format!("{base_url}/api/osu-api/v1/osu-files/{beatmap_id}")).await
}

/// For work on many beatmaps at once, which would use up the requests to osu! that players need.
/// beatmaps-service then only looks in its storage and at Nekoha.
pub async fn fetch_beatmap_osu_file_without_osu(
    beatmap_id: i32,
    context: &Context,
) -> anyhow::Result<Vec<u8>> {
    let base_url = &context.config.beatmaps_service_base_url;
    download(&format!(
        "{base_url}/api/osu-api/v1/osu-files/{beatmap_id}?ask_osu=false"
    ))
    .await
}

async fn download(url: &str) -> anyhow::Result<Vec<u8>> {
    let response = CLIENT.get(url).send().await?.error_for_status()?;
    Ok(response.bytes().await?.to_vec())
}

/// Returns nothing if the folder doesn't have this version of the beatmap.
pub async fn read_local_osu_file(
    dir: &Path,
    beatmap_id: i32,
    beatmap_md5: &str,
) -> anyhow::Result<Option<Vec<u8>>> {
    match tokio::fs::read(dir.join(format!("{beatmap_id}.osu"))).await {
        Ok(file) => Ok((md5_hex(&file) == beatmap_md5).then_some(file)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

pub fn md5_hex(bytes: &[u8]) -> String {
    format!("{:x}", md5::compute(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_the_wanted_version_is_read_from_the_folder() {
        let dir = std::env::temp_dir().join(format!("osu-files-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("75.osu"), b"osu file format v14").unwrap();

        let current = md5_hex(b"osu file format v14");
        let file = read_local_osu_file(&dir, 75, &current).await.unwrap();
        assert_eq!(file.as_deref(), Some(&b"osu file format v14"[..]));
        let other_version = read_local_osu_file(&dir, 75, &md5_hex(b"v15")).await;
        assert_eq!(other_version.unwrap(), None);
        let missing = read_local_osu_file(&dir, 76, &current).await;
        assert_eq!(missing.unwrap(), None);

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
