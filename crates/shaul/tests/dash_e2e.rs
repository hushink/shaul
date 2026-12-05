#![cfg(feature = "dash")]

use std::sync::Arc;

use shaul::{Config, DownloadEngine, FileTaskStore, Link, TaskOptions, TaskState};
use shaul_testserver::{DashVod, TestServer, pattern_range};

#[test]
fn default_router_registers_the_dash_parser_and_backend() {
    let config = Config::default();
    let router = shaul::default_router(&config).unwrap();
    assert!(
        router
            .parsers()
            .iter()
            .any(|parser| parser.name() == "dash")
    );
    assert!(
        router
            .backends()
            .iter()
            .any(|backend| backend.name() == "dash")
    );
}

#[tokio::test]
async fn testserver_dash_fixture_downloads_through_the_engine() {
    let fixture = DashVod::new("/dash", 4, 128);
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
    let mut expected = pattern_range(0, shaul_testserver::dash::INIT_LEN, 0xff);
    for index in 0..4 {
        expected.extend(pattern_range(0, 128, index as u8));
    }
    assert_eq!(std::fs::read(output).unwrap(), expected);
    server.shutdown().await;
}
