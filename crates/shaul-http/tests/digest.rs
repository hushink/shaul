//! HTTP Digest authentication integration tests.

use std::path::Path;
use std::sync::Arc;

use shaul_core::{
    Auth, ConfigCell, CoreConfig, DownloadEngine, FileTaskStore, Link, ParserRegistry,
    RequestOptions, Router, TaskOptions, backend_arc, parser_arc,
};
use shaul_http::{DirectLinkParser, HttpBackend};
use shaul_testserver::{Route, TestServer, pattern};

fn engine(base: &Path, connections: usize) -> Arc<DownloadEngine> {
    let mut config = CoreConfig::default();
    config.state_dir = Some(base.join("state"));
    config.download.dir = base.join("downloads");
    config.download.connections = connections;
    config.download.file_jobs = 1;
    config.download.resume = true;
    config.download.content_cache = false;
    config.download.disk_space_check = false;
    config.network.retries = 0;
    config.network.proxy = Some(String::new());
    let backend = HttpBackend::with_config_cell(ConfigCell::new(config.clone())).unwrap();
    let mut parsers = ParserRegistry::new();
    parsers.register(parser_arc(DirectLinkParser));
    let router = Router::new(parsers, vec![backend_arc(backend)]);
    let store = Arc::new(FileTaskStore::new(config.state_dir.clone().unwrap()).unwrap());
    Arc::new(DownloadEngine::new(Arc::new(router), store, config))
}

async fn add_task(
    engine: &DownloadEngine,
    url: &str,
    downloads: &Path,
    auth: Auth,
) -> shaul_core::Task {
    engine
        .add(
            Link::new(url).unwrap(),
            downloads.to_path_buf(),
            TaskOptions {
                resume: Some(false),
                request: RequestOptions {
                    auth: Some(auth),
                    ..RequestOptions::default()
                },
                ..TaskOptions::default()
            },
        )
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn downloads_with_digest_authentication() {
    const TOTAL: u64 = 512 * 1024;
    let server = TestServer::builder()
        .route(Route::new("/payload.bin", TOTAL).require_digest("shaul", "nonce-1"))
        .start()
        .await
        .unwrap();
    let base = tempfile::tempdir().unwrap();
    let downloads = base.path().join("downloads");
    std::fs::create_dir_all(&downloads).unwrap();
    let engine = engine(base.path(), 2);
    let task = add_task(
        &engine,
        &server.url("/payload.bin"),
        &downloads,
        Auth::basic("user", "pass"),
    )
    .await;

    engine.run_task(task.id).await.unwrap();
    assert_eq!(
        std::fs::read(downloads.join("payload.bin")).unwrap(),
        pattern(TOTAL, 0)
    );

    let stats = server.stats();
    assert_eq!(stats.requests[0].status, 401);
    assert!(
        stats.requests[0]
            .authorization
            .as_deref()
            .is_some_and(|value| value.starts_with("Basic ")),
        "the first request uses the task's Basic credentials"
    );
    let authenticated: Vec<_> = stats
        .requests
        .iter()
        .filter(|record| record.status == 200 || record.status == 206)
        .collect();
    assert!(!authenticated.is_empty());
    assert!(authenticated.iter().all(|record| {
        record
            .authorization
            .as_deref()
            .is_some_and(|value| value.starts_with("Digest "))
    }));
    assert!(authenticated.iter().any(|record| {
        record
            .authorization
            .as_deref()
            .is_some_and(|value| value.contains("username=\"user\"") && value.contains("qop=auth"))
    }));
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn digest_requires_basic_credentials() {
    const TOTAL: u64 = 64 * 1024;
    let server = TestServer::builder()
        .route(Route::new("/payload.bin", TOTAL).require_digest("shaul", "nonce-1"))
        .start()
        .await
        .unwrap();
    let base = tempfile::tempdir().unwrap();
    let downloads = base.path().join("downloads");
    std::fs::create_dir_all(&downloads).unwrap();
    let engine = engine(base.path(), 1);
    let task = add_task(
        &engine,
        &server.url("/payload.bin"),
        &downloads,
        Auth::bearer("token"),
    )
    .await;

    assert!(engine.run_task(task.id).await.is_err());
    assert!(!downloads.join("payload.bin").exists());
    server.shutdown().await;
}
