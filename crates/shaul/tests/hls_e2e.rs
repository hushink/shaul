#![cfg(feature = "hls")]

use std::sync::Arc;

use shaul::{Config, DownloadEngine, FileTaskStore, Link, TaskOptions, TaskState};
use shaul_testserver::{HlsVod, TestServer, pattern_range};

#[test]
fn default_router_registers_the_hls_parser_and_backend() {
    let config = Config::default();
    let router = shaul::default_router(&config).unwrap();
    assert!(router.parsers().iter().any(|parser| parser.name() == "hls"));
    assert!(
        router
            .backends()
            .iter()
            .any(|backend| backend.name() == "hls")
    );
}

#[tokio::test]
async fn testserver_hls_fixture_downloads_through_the_engine() {
    let fixture = HlsVod::new("/hls", 3, 256);
    let mut builder = TestServer::builder();
    for route in fixture.routes.iter().cloned() {
        builder = builder.route(route);
    }
    let server = builder.start().await.unwrap();

    let dir = tempfile::tempdir().unwrap();
    let config = Config::default();
    let router = shaul::default_router(&config).unwrap();
    let store = Arc::new(FileTaskStore::new(dir.path().join("state")).unwrap());
    let engine = DownloadEngine::new(Arc::new(router), store, config.core);
    let task = engine
        .add(
            Link::new(server.url(&fixture.path)).unwrap(),
            dir.path().to_path_buf(),
            TaskOptions::default(),
        )
        .await
        .unwrap();
    let task = engine.run_task(task.id).await.unwrap();
    assert_eq!(task.state, TaskState::Completed);

    let output = dir.path().join(&task.files[0].path);
    let mut expected = Vec::new();
    for index in 0..3 {
        expected.extend(pattern_range(0, 256, index as u8));
    }
    assert_eq!(std::fs::read(output).unwrap(), expected);
    server.shutdown().await;
}
