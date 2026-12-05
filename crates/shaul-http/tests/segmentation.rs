//! Dynamic segmentation behaviour against the deterministic test server.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use shaul_core::{
    ConfigCell, CoreConfig, DownloadEngine, FileTaskStore, Link, ParserRegistry, Router,
    TaskOptions, backend_arc, parser_arc,
};
use shaul_http::{DirectLinkParser, HttpBackend};
use shaul_testserver::{Fault, Route, TestServer, pattern};

const MIB: u64 = 1024 * 1024;

fn core_config(base: &Path, connections: usize, retries: u32) -> CoreConfig {
    let mut config = CoreConfig::default();
    config.state_dir = Some(base.join("state"));
    config.download.dir = base.join("downloads");
    config.download.connections = connections;
    config.download.file_jobs = 1;
    config.download.resume = true;
    config.download.content_cache = false;
    config.download.disk_space_check = false;
    config.network.retries = retries;
    config.network.proxy = Some(String::new());
    config
}

fn engine(base: &Path, connections: usize, retries: u32) -> Arc<DownloadEngine> {
    let config = core_config(base, connections, retries);
    let backend = HttpBackend::with_config_cell(ConfigCell::new(config.clone())).unwrap();
    let mut parsers = ParserRegistry::new();
    parsers.register(parser_arc(DirectLinkParser));
    let router = Router::new(parsers, vec![backend_arc(backend)]);
    let store = Arc::new(FileTaskStore::new(config.state_dir.clone().unwrap()).unwrap());
    Arc::new(DownloadEngine::new(Arc::new(router), store, config))
}

fn prepared_downloads(base: &Path) -> PathBuf {
    let downloads = base.join("downloads");
    std::fs::create_dir_all(&downloads).unwrap();
    downloads
}

async fn download(engine: &DownloadEngine, url: &str, destination: &Path) -> PathBuf {
    let task = engine
        .add(
            Link::new(url).unwrap(),
            destination.to_path_buf(),
            TaskOptions {
                resume: Some(false),
                ..TaskOptions::default()
            },
        )
        .await
        .unwrap();
    engine.run_task(task.id).await.unwrap();
    destination.join("payload.bin")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bounded_slices_return_tails_to_the_work_table() {
    const TOTAL: u64 = 16 * MIB;
    let server = TestServer::builder()
        .file("/payload.bin", TOTAL)
        .start()
        .await
        .unwrap();
    let base = tempfile::tempdir().unwrap();
    let downloads = prepared_downloads(base.path());
    let engine = engine(base.path(), 4, 0);

    let output = download(&engine, &server.url("/payload.bin"), &downloads).await;
    assert_eq!(std::fs::read(output).unwrap(), pattern(TOTAL, 0));

    let stats = server.stats();
    let ranges: Vec<_> = stats
        .requests
        .iter()
        .filter(|record| record.path == "/payload.bin" && record.range.is_some())
        .collect();
    let probes = ranges
        .iter()
        .filter(|record| record.bytes_sent <= 1)
        .count();
    assert_eq!(
        probes, 0,
        "the probe must carry the first data slice instead of a 1-byte request"
    );
    let bodies: Vec<_> = ranges
        .iter()
        .filter(|record| record.bytes_sent > 1)
        .collect();
    assert!(
        bodies
            .iter()
            .filter(|record| record.bytes_sent < MIB)
            .count()
            >= 4,
        "every worker must start with a bounded slice"
    );
    assert!(
        bodies.len() > 16,
        "dynamic slicing must return remainders to the table, saw {} requests",
        bodies.len()
    );
    let largest = bodies.iter().map(|record| record.bytes_sent).max().unwrap();
    assert!(largest <= MIB);
    let total_sent: u64 = bodies.iter().map(|record| record.bytes_sent).sum();
    assert_eq!(
        total_sent, TOTAL,
        "range requests must cover every byte exactly once"
    );
    assert!(stats.max_concurrent >= 2);
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fresh_downloads_fold_the_probe_into_the_first_slice() {
    const TOTAL: u64 = 4 * MIB;
    let server = TestServer::builder()
        .file("/payload.bin", TOTAL)
        .start()
        .await
        .unwrap();
    let base = tempfile::tempdir().unwrap();
    let downloads = prepared_downloads(base.path());
    let engine = engine(base.path(), 2, 0);

    let output = download(&engine, &server.url("/payload.bin"), &downloads).await;
    assert_eq!(std::fs::read(output).unwrap(), pattern(TOTAL, 0));

    let stats = server.stats();
    let first = &stats.requests[0];
    assert_eq!(first.range.as_deref(), Some("bytes=0-65535"));
    assert_eq!(first.bytes_sent, 64 * 1024);
    let sent: u64 = stats
        .requests
        .iter()
        .filter(|record| record.range.is_some())
        .map(|record| record.bytes_sent)
        .sum();
    assert_eq!(
        sent, TOTAL,
        "the probe body must be persisted as the first slice, not fetched again"
    );
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dropped_probe_body_falls_back_to_ranged_fetching() {
    const TOTAL: u64 = 2 * MIB;
    let server = TestServer::builder()
        .route(Route::new("/payload.bin", TOTAL).fault(Fault::Truncate {
            after: 1000,
            count: 1,
        }))
        .start()
        .await
        .unwrap();
    let base = tempfile::tempdir().unwrap();
    let downloads = prepared_downloads(base.path());
    let engine = engine(base.path(), 2, 0);

    let output = download(&engine, &server.url("/payload.bin"), &downloads).await;
    assert_eq!(std::fs::read(output).unwrap(), pattern(TOTAL, 0));

    let stats = server.stats();
    assert_eq!(stats.requests[0].range.as_deref(), Some("bytes=0-65535"));
    assert!(stats.requests[0].bytes_sent <= 1000);
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn slow_links_keep_each_request_bounded() {
    const TOTAL: u64 = 4 * MIB;
    const RATE: u64 = 384 * 1024;
    let server = TestServer::builder()
        .route(Route::new("/payload.bin", TOTAL).fault(Fault::Throttle {
            bytes_per_sec: RATE,
        }))
        .start()
        .await
        .unwrap();
    let base = tempfile::tempdir().unwrap();
    let downloads = prepared_downloads(base.path());
    let engine = engine(base.path(), 2, 0);

    let output = download(&engine, &server.url("/payload.bin"), &downloads).await;
    assert_eq!(std::fs::read(output).unwrap(), pattern(TOTAL, 0));

    let stats = server.stats();
    let bodies: Vec<_> = stats
        .requests
        .iter()
        .filter(|record| record.range.is_some() && record.bytes_sent > 1)
        .collect();
    let largest = bodies.iter().map(|record| record.bytes_sent).max().unwrap();
    assert!(
        largest < 512 * 1024,
        "a slow request fetched {largest} bytes of a 512 KiB segment"
    );
    let total_sent: u64 = bodies.iter().map(|record| record.bytes_sent).sum();
    assert_eq!(total_sent, TOTAL);
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_single_connection_keeps_the_single_stream_path() {
    const TOTAL: u64 = 2 * MIB;
    let server = TestServer::builder()
        .file("/payload.bin", TOTAL)
        .start()
        .await
        .unwrap();
    let base = tempfile::tempdir().unwrap();
    let downloads = prepared_downloads(base.path());
    let engine = engine(base.path(), 1, 0);

    let output = download(&engine, &server.url("/payload.bin"), &downloads).await;
    assert_eq!(std::fs::read(output).unwrap(), pattern(TOTAL, 0));

    let stats = server.stats();
    let ranged = stats
        .requests
        .iter()
        .filter(|record| record.range.is_some() && record.bytes_sent > 1)
        .count();
    assert_eq!(
        ranged, 0,
        "connections = 1 must stay on the single-stream path"
    );
    assert!(
        stats
            .requests
            .iter()
            .any(|record| record.range.is_none() && record.bytes_sent == TOTAL),
        "the single stream must fetch the whole body once"
    );
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn retries_a_truncated_slice_without_corrupting_the_file() {
    const TOTAL: u64 = MIB;
    let server = TestServer::builder()
        .route(Route::new("/payload.bin", TOTAL).fault(Fault::Truncate {
            after: 1000,
            count: 2,
        }))
        .start()
        .await
        .unwrap();
    let base = tempfile::tempdir().unwrap();
    let downloads = prepared_downloads(base.path());
    let engine = engine(base.path(), 2, 3);

    let output = download(&engine, &server.url("/payload.bin"), &downloads).await;
    assert_eq!(std::fs::read(output).unwrap(), pattern(TOTAL, 0));

    let stats = server.stats();
    assert!(
        stats
            .requests
            .iter()
            .any(|record| record.bytes_sent > 0 && record.bytes_sent <= 1000),
        "no truncated response was observed"
    );
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancelled_transfer_resumes_from_slice_checkpoints() {
    const TOTAL: u64 = 4 * MIB;
    let server = TestServer::builder()
        .route(Route::new("/payload.bin", TOTAL).fault(Fault::Throttle { bytes_per_sec: MIB }))
        .start()
        .await
        .unwrap();
    let base = tempfile::tempdir().unwrap();
    let downloads = prepared_downloads(base.path());
    let engine = engine(base.path(), 2, 0);
    let task = engine
        .add(
            Link::new(server.url("/payload.bin")).unwrap(),
            downloads.clone(),
            TaskOptions {
                resume: Some(true),
                ..TaskOptions::default()
            },
        )
        .await
        .unwrap();

    let running = Arc::clone(&engine);
    let id = task.id;
    let handle = tokio::spawn(async move { running.run_task(id).await });
    server.wait_for_requests(3, Duration::from_secs(10)).await;
    engine.cancel(task.id).await.unwrap();
    let _ = handle.await.unwrap();

    let partial = engine.status(task.id).await.unwrap();
    let resume = partial.resume.as_ref().expect("resume manifest");
    let completed: u64 = resume
        .files
        .values()
        .map(|file| file.completed_bytes())
        .sum();
    assert!(
        completed > 0 && completed < TOTAL,
        "expected a partial slice checkpoint, got {completed} of {TOTAL}"
    );

    engine.resume(task.id).await.unwrap();
    engine.run_task(task.id).await.unwrap();
    assert_eq!(
        std::fs::read(downloads.join("payload.bin")).unwrap(),
        pattern(TOTAL, 0)
    );
    server.shutdown().await;
}
