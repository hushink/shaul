//! Opt-in live test for recursive FTP directory downloads.
//!
//! ```text
//! $env:SHAUL_FTP_DIR_TEST_URL = 'ftp://user:password@example.com/pub/'
//! cargo test -p shaul-ftp --test live_ftp_directory -- --ignored --nocapture
//! ```

use std::sync::Arc;

use async_trait::async_trait;
use shaul_core::{
    CancellationToken, CoreConfig, DownloadBackend, DownloadOutcome, DownloadRequest, EventSink,
    Link, LinkParser, ParseOptions, ResumeCheckpoint, TaskId, TaskOptions, TaskResume,
};
use shaul_ftp::{FtpBackend, FtpParser};

struct NoopCheckpoint;

#[async_trait]
impl ResumeCheckpoint for NoopCheckpoint {
    async fn save(&self, _resume: &TaskResume) -> shaul_core::Result<()> {
        Ok(())
    }
}

#[tokio::test]
#[ignore]
async fn downloads_a_public_ftp_directory() {
    let raw = std::env::var("SHAUL_FTP_DIR_TEST_URL").unwrap();
    let link = Link::new(&raw).unwrap();
    let resource = FtpParser
        .parse(&link, &ParseOptions::default())
        .await
        .unwrap();
    assert!(resource.files.is_empty(), "expected a directory resource");

    let backend = FtpBackend::new();
    let dir = tempfile::tempdir().unwrap();
    let core = CoreConfig::default();
    let options = core.resolve(dir.path(), &TaskOptions::default()).unwrap();
    let request = DownloadRequest {
        task_id: TaskId::nil(),
        resource,
        destination: dir.path().to_path_buf(),
        options,
        resume: None,
        cancel: CancellationToken::new(),
        events: EventSink::default(),
        checkpoint: Arc::new(NoopCheckpoint),
    };

    let outcome = backend.download(request).await.unwrap();
    let DownloadOutcome::Completed(files) = outcome else {
        panic!("expected a completed directory download");
    };
    println!("downloaded {} files", files.len());
    for file in &files {
        println!("{}: {} bytes", file.relative_path, file.size);
    }
    assert!(!files.is_empty());
}
