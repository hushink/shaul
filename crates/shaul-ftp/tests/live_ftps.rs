//! Opt-in live test for explicit or implicit FTPS.
//!
//! Supply a public FTPS URL and run with `--ignored`:
//!
//! ```text
//! $env:SHAUL_FTPS_TEST_URL = 'ftps://user:password@example.com/readme.txt'
//! $env:SHAUL_FTPS_TEST_URL = 'ftpsi://user:password@example.com:990/readme.txt'
//! cargo test -p shaul-ftp --test live_ftps -- --ignored --nocapture
//! ```
//!
//! The server certificate must validate against the operating-system trust
//! store; this test does not disable certificate verification.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use shaul_core::{
    CancellationToken, CoreConfig, DownloadBackend, DownloadOutcome, DownloadRequest, EventSink,
    Link, LinkParser, ParseOptions, Resource, ResourceFile, ResourceKind, ResumeCheckpoint, TaskId,
    TaskOptions, TaskResume,
};
use shaul_ftp::{FTP_PROTOCOL, FtpBackend, FtpParser};

struct NoopCheckpoint;

#[async_trait]
impl ResumeCheckpoint for NoopCheckpoint {
    async fn save(&self, _resume: &TaskResume) -> shaul_core::Result<()> {
        Ok(())
    }
}

#[tokio::test]
#[ignore]
async fn downloads_from_a_public_ftps_server() {
    let raw = std::env::var("SHAUL_FTPS_TEST_URL").unwrap();
    let link = Link::new(&raw).unwrap();
    let parsed = FtpParser
        .parse(&link, &ParseOptions::default())
        .await
        .unwrap();
    let url = parsed.files[0].url.clone();
    let resource = Resource {
        kind: ResourceKind::Custom {
            protocol: FTP_PROTOCOL.to_string(),
        },
        name: parsed.name,
        files: vec![ResourceFile {
            path: "readme.txt".to_string(),
            url,
            size: None,
            checksum: None,
            headers: Vec::new(),
            metadata: BTreeMap::new(),
            use_response_filename: false,
        }],
        request: parsed.request,
        checksum: None,
        revision: None,
        metadata: BTreeMap::new(),
    };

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
        panic!("expected a completed download");
    };
    let bytes = std::fs::read(&files[0].path).unwrap();
    println!("downloaded {} bytes", bytes.len());
    assert!(!bytes.is_empty());
}
