//! Opt-in acceptance test against the live ED2K network.
//!
//! The test ships no content: point it at a file you are legally allowed to
//! download. It is ignored by default so hermetic test runs never touch the
//! network.
//!
//! ```text
//! $env:SHAUL_ED2K_TEST_LINK = 'ed2k://|file|example.bin|1234|HASH|/'
//! $env:SHAUL_ED2K_TEST_SERVER = 'server.example:4661'
//! cargo test -p shaul-ed2k --test live_network -- --ignored --nocapture
//! ```
//!
//! `SHAUL_ED2K_TEST_SERVER_LIST` may point at a `server.met` file instead of a
//! single server, and `SHAUL_ED2K_TEST_DEST` selects the output directory.

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use shaul_core::{
    CancellationToken, Config, DownloadBackend, DownloadOutcome, DownloadRequest, EventSink, Link,
    LinkParser, ParseOptions, ResumeCheckpoint, TaskOptions, TaskResume,
};
use shaul_ed2k::{Ed2kBackend, Ed2kParser};
use tempfile::tempdir;
use uuid::Uuid;

struct NoopCheckpoint;

#[async_trait]
impl ResumeCheckpoint for NoopCheckpoint {
    async fn save(&self, _resume: &TaskResume) -> shaul_core::Result<()> {
        Ok(())
    }
}

#[tokio::test]
#[ignore = "requires SHAUL_ED2K_TEST_LINK, a configured server, and network access"]
async fn downloads_from_the_live_ed2k_network() {
    let link_text = std::env::var("SHAUL_ED2K_TEST_LINK")
        .expect("set SHAUL_ED2K_TEST_LINK to an ed2k:// file link you may download");

    let mut config = Config::default();
    if let Ok(server) = std::env::var("SHAUL_ED2K_TEST_SERVER") {
        config.ed2k.servers = vec![server];
    }
    if let Ok(path) = std::env::var("SHAUL_ED2K_TEST_SERVER_LIST") {
        config.ed2k.server_list = Some(PathBuf::from(path));
    }
    assert!(
        !config.ed2k.servers.is_empty() || config.ed2k.server_list.is_some(),
        "set SHAUL_ED2K_TEST_SERVER or SHAUL_ED2K_TEST_SERVER_LIST"
    );
    config.ed2k.connect_timeout_secs = 30;
    config.ed2k.io_timeout_secs = 60;

    let link = Link::new(link_text).unwrap();
    let resource = Ed2kParser
        .parse(&link, &ParseOptions::default())
        .await
        .unwrap();
    let expected_size: u64 = resource.metadata["ed2k.size"].parse().unwrap();
    let expected_hash = resource.metadata["ed2k.hash"].clone();

    let temp = std::env::var_os("SHAUL_ED2K_TEST_DEST")
        .is_none()
        .then(|| tempdir().unwrap());
    let destination = temp
        .as_ref()
        .map(|dir| dir.path().to_path_buf())
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("SHAUL_ED2K_TEST_DEST").unwrap()));

    let options = config
        .resolve(&destination, &TaskOptions::default())
        .unwrap();
    let request = DownloadRequest {
        task_id: Uuid::new_v4(),
        resource,
        destination: destination.clone(),
        options,
        resume: None,
        cancel: CancellationToken::new(),
        events: EventSink::default(),
        checkpoint: Arc::new(NoopCheckpoint),
    };

    let backend = Ed2kBackend::new(&config);
    let outcome = backend
        .download(request)
        .await
        .expect("live ED2K download failed");
    let DownloadOutcome::Completed(files) = outcome else {
        panic!("expected a completed download, got a paused task");
    };
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].size, expected_size);
    assert!(files[0].checksum_verified);

    let path = destination.join(&files[0].relative_path);
    let bytes = std::fs::read(&path).unwrap();
    assert_eq!(bytes.len() as u64, expected_size);
    assert_eq!(
        shaul_ed2k::hash::hash_bytes(&bytes).to_hex(),
        expected_hash,
        "downloaded file does not match the link's ED2K hash"
    );
    println!(
        "downloaded {} ({} bytes) to {}",
        files[0].relative_path,
        expected_size,
        path.display()
    );
}
