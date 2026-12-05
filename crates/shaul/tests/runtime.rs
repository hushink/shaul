//! Reloadable runtime coverage: configuration changes rebuild every backend.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use shaul::{
    ByteRange, Config, DownloadRuntime, EventKind, FileResume, Link, Task, TaskOptions, TaskResume,
    TaskState, Validator,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

fn config(base: &std::path::Path) -> Config {
    let mut config = Config::default();
    config.state_dir = Some(base.join("state"));
    config.download.dir = base.join("downloads");
    config.download.connections = 1;
    config.download.file_jobs = 1;
    config.download.resume = false;
    config.download.content_cache = false;
    config.download.disk_space_check = false;
    config.network.proxy = Some(String::new());
    config
}

/// Accepts HTTP requests and answers with the request's `User-Agent` value as
/// the response body, recording every value it sees.
async fn spawn_user_agent_server() -> (SocketAddr, Arc<Mutex<Vec<String>>>, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&seen);
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let log = Arc::clone(&log);
            tokio::spawn(async move {
                let mut request = Vec::new();
                let mut chunk = [0_u8; 1024];
                loop {
                    let read = match stream.read(&mut chunk).await {
                        Ok(0) | Err(_) => return,
                        Ok(read) => read,
                    };
                    request.extend_from_slice(&chunk[..read]);
                    if request.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
                let request = String::from_utf8_lossy(&request);
                let user_agent = request
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("user-agent")
                            .then(|| value.trim().to_string())
                    })
                    .unwrap_or_default();
                log.lock().unwrap().push(user_agent.clone());
                let body = user_agent.as_bytes();
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(body).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    (address, seen, handle)
}

async fn download_once(runtime: &DownloadRuntime, url: &str, destination: PathBuf) {
    let engine = runtime.engine();
    let task = engine
        .add(
            Link::new(url).unwrap(),
            destination,
            TaskOptions {
                resume: Some(false),
                ..TaskOptions::default()
            },
        )
        .await
        .unwrap();
    engine.run_task(task.id).await.unwrap();
}

#[tokio::test]
async fn reload_applies_new_backend_configuration() {
    let (address, seen, server) = spawn_user_agent_server().await;
    let base = tempfile::tempdir().unwrap();
    let mut config = config(base.path());
    config.network.user_agent = "shaul-ua-one".to_string();
    let runtime = DownloadRuntime::new(config.clone()).unwrap();
    let url = format!("http://{address}/file.bin");

    download_once(&runtime, &url, base.path().join("first")).await;
    assert!(
        seen.lock()
            .unwrap()
            .iter()
            .all(|value| value == "shaul-ua-one"),
        "unexpected user agents: {:?}",
        seen.lock().unwrap()
    );

    seen.lock().unwrap().clear();
    let engine_before = runtime.engine();
    let mut updated = config.clone();
    updated.network.user_agent = "shaul-ua-two".to_string();
    runtime.reload(updated).await.unwrap();
    assert!(
        Arc::ptr_eq(&engine_before, &runtime.engine()),
        "a cell-only reload must not replace the engine"
    );

    download_once(&runtime, &url, base.path().join("second")).await;
    assert!(
        !seen.lock().unwrap().is_empty(),
        "the reloaded backend did not issue any request"
    );
    assert!(
        seen.lock()
            .unwrap()
            .iter()
            .all(|value| value == "shaul-ua-two"),
        "unexpected user agents: {:?}",
        seen.lock().unwrap()
    );
    server.abort();
}

#[tokio::test]
async fn reload_keeps_the_store_and_event_subscribers() {
    let base = tempfile::tempdir().unwrap();
    let config = config(base.path());
    let runtime = DownloadRuntime::new(config.clone()).unwrap();
    let mut events = runtime.engine().subscribe();
    let engine = runtime.engine();
    let task = engine
        .add(
            Link::new("https://example.com/file").unwrap(),
            base.path().join("output"),
            TaskOptions::default(),
        )
        .await
        .unwrap();
    let _ = events.recv().await.unwrap();

    runtime.reload(config).await.unwrap();

    let engine = runtime.engine();
    let tasks = engine.list().await.unwrap();
    assert!(tasks.iter().any(|stored| stored.id == task.id));

    engine.events().emit(EventKind::Warning {
        task_id: None,
        message: "after reload".to_string(),
    });
    let event = loop {
        let event = tokio::time::timeout(Duration::from_secs(2), events.recv())
            .await
            .expect("the pre-reload subscriber must survive the swap")
            .unwrap();
        if matches!(event.kind, EventKind::Warning { .. }) {
            break event;
        }
    };
    match event.kind {
        EventKind::Warning { message, .. } => assert_eq!(message, "after reload"),
        other => panic!("unexpected event: {other:?}"),
    }
}

#[tokio::test]
async fn reload_is_shared_by_clones_and_reports_a_generation() {
    let base = tempfile::tempdir().unwrap();
    let config = config(base.path());
    let runtime = DownloadRuntime::new(config.clone()).unwrap();
    let mut events = runtime.engine().subscribe();

    let clone = runtime.clone();
    let mut updated = config.clone();
    updated.network.timeout_secs = 7;
    clone.reload(updated).await.unwrap();

    assert_eq!(runtime.generation(), 1);
    assert_eq!(runtime.config().network.timeout_secs, 7);
    assert_eq!(
        runtime
            .engine()
            .config_cell()
            .load()
            .value
            .network
            .timeout_secs,
        7
    );

    let mut reloaded = false;
    for _ in 0..4 {
        let Ok(Ok(event)) = tokio::time::timeout(Duration::from_secs(1), events.recv()).await
        else {
            break;
        };
        if let EventKind::ConfigReloaded { generation } = event.kind {
            assert_eq!(generation, 1);
            reloaded = true;
            break;
        }
    }
    assert!(reloaded, "ConfigReloaded event was not emitted");
}

#[tokio::test]
async fn reload_when_idle_applies_without_interrupting_running_tasks() {
    let base = tempfile::tempdir().unwrap();
    let config = config(base.path());
    let runtime = DownloadRuntime::new(config.clone()).unwrap();
    let mut task = Task::new(
        Link::new("https://example.com/file").unwrap(),
        base.path().join("output"),
        TaskOptions::default(),
    );
    task.state = TaskState::Running;
    runtime.store().save(&task).await.unwrap();

    let mut updated = config.clone();
    updated.hub.use_cache = !config.hub.use_cache;
    runtime
        .reload_when_idle(updated.clone(), Duration::from_secs(2))
        .await
        .unwrap();

    assert_eq!(runtime.generation(), 1);
    assert_eq!(runtime.config().hub.use_cache, updated.hub.use_cache);
    assert_eq!(
        runtime.store().load(task.id).await.unwrap().state,
        TaskState::Running
    );
}

#[tokio::test]
async fn reload_preserves_paused_tasks_and_resume_manifests() {
    let base = tempfile::tempdir().unwrap();
    let config = config(base.path());
    let runtime = DownloadRuntime::new(config.clone()).unwrap();
    let engine = runtime.engine();
    let task = engine
        .add(
            Link::new("https://example.com/file").unwrap(),
            base.path().join("output"),
            TaskOptions::default(),
        )
        .await
        .unwrap();
    let mut resume = TaskResume::default();
    resume.upsert(
        "https://example.com/file".to_string(),
        FileResume {
            url: "https://example.com/file".to_string(),
            final_path: "file.bin".to_string(),
            part_path: "file.bin.part".to_string(),
            validator: Validator::default(),
            total_size: Some(100),
            segment_size: 8,
            completed: vec![ByteRange::new(0, 40).unwrap()],
            checksum: None,
            metadata: BTreeMap::new(),
            updated_at_ms: 0,
        },
    );
    runtime
        .store()
        .save_resume(task.id, Some(&resume))
        .await
        .unwrap();
    engine.pause(task.id).await.unwrap();

    runtime.reload(config).await.unwrap();

    let engine = runtime.engine();
    let stored = engine.status(task.id).await.unwrap();
    assert_eq!(stored.state, TaskState::Paused);
    assert_eq!(
        stored
            .resume
            .as_ref()
            .expect("resume manifest must survive the reload")
            .downloaded(),
        40
    );

    let resumed = engine.resume(task.id).await.unwrap();
    assert_eq!(resumed.state, TaskState::Pending);
    assert_eq!(resumed.resume.as_ref().unwrap().downloaded(), 40);
}

#[tokio::test]
async fn reload_keeps_stale_task_recovery_working() {
    let base = tempfile::tempdir().unwrap();
    let config = config(base.path());
    let runtime = DownloadRuntime::new(config.clone()).unwrap();
    runtime.reload(config).await.unwrap();

    let mut task = Task::new(
        Link::new("https://example.com/file").unwrap(),
        base.path().join("output"),
        TaskOptions::default(),
    );
    task.state = TaskState::Running;
    runtime.store().save(&task).await.unwrap();

    let engine = runtime.engine();
    let requeued = engine.requeue_stale().await.unwrap();
    assert_eq!(requeued, vec![task.id]);
    assert_eq!(
        engine.status(task.id).await.unwrap().state,
        TaskState::Pending
    );
}

#[cfg(feature = "bt")]
#[tokio::test]
async fn bt_reload_is_allowed_while_a_task_is_running() {
    let base = tempfile::tempdir().unwrap();
    let config = config(base.path());
    let runtime = DownloadRuntime::new(config.clone()).unwrap();
    let mut task = Task::new(
        Link::new("https://example.com/file").unwrap(),
        base.path().join("output"),
        TaskOptions::default(),
    );
    task.state = TaskState::Running;
    runtime.store().save(&task).await.unwrap();

    let mut updated = config.clone();
    updated.bt.peer_limit = Some(5);
    runtime.reload(updated).await.unwrap();

    assert_eq!(runtime.generation(), 1);
    assert_eq!(runtime.config().bt.peer_limit, Some(5));
    assert_eq!(
        runtime.engine().config_cell().generation(),
        0,
        "a BT-only reload must not rebuild core-based backends"
    );
}

#[tokio::test]
async fn reload_rejects_state_dir_changes() {
    let base = tempfile::tempdir().unwrap();
    let config = config(base.path());
    let runtime = DownloadRuntime::new(config.clone()).unwrap();

    let mut updated = config.clone();
    updated.state_dir = Some(base.path().join("other-state"));
    let error = runtime.reload(updated).await.unwrap_err();

    assert!(
        error.to_string().contains("state_dir"),
        "unexpected error: {error}"
    );
    assert_eq!(runtime.generation(), 0);
}

#[tokio::test]
async fn hub_flags_apply_while_a_task_is_running() {
    let base = tempfile::tempdir().unwrap();
    let config = config(base.path());
    let runtime = DownloadRuntime::new(config.clone()).unwrap();
    let mut task = Task::new(
        Link::new("https://example.com/file").unwrap(),
        base.path().join("output"),
        TaskOptions::default(),
    );
    task.state = TaskState::Running;
    runtime.store().save(&task).await.unwrap();
    let engine_before = runtime.engine();

    let mut updated = config.clone();
    updated.hub.use_cache = !config.hub.use_cache;
    runtime.reload(updated.clone()).await.unwrap();

    assert_eq!(runtime.generation(), 1);
    assert_eq!(runtime.config().hub.use_cache, updated.hub.use_cache);
    assert!(Arc::ptr_eq(&engine_before, &runtime.engine()));
    assert_eq!(
        runtime.store().load(task.id).await.unwrap().state,
        TaskState::Running
    );
}

#[tokio::test]
async fn core_reload_is_allowed_while_a_task_is_running() {
    let base = tempfile::tempdir().unwrap();
    let config = config(base.path());
    let runtime = DownloadRuntime::new(config.clone()).unwrap();
    let mut task = Task::new(
        Link::new("https://example.com/file").unwrap(),
        base.path().join("output"),
        TaskOptions::default(),
    );
    task.state = TaskState::Running;
    runtime.store().save(&task).await.unwrap();

    let mut updated = config.clone();
    updated.network.timeout_secs = 12;
    runtime.reload(updated).await.unwrap();

    assert_eq!(runtime.generation(), 1);
    assert_eq!(runtime.config().network.timeout_secs, 12);
    assert_eq!(
        runtime.store().load(task.id).await.unwrap().state,
        TaskState::Running
    );
}

#[tokio::test]
async fn task_handle_exposes_live_controls() {
    let base = tempfile::tempdir().unwrap();
    let config = config(base.path());
    let runtime = DownloadRuntime::new(config).unwrap();
    let engine = runtime.engine();
    let task = engine
        .add(
            Link::new("https://example.com/file").unwrap(),
            base.path().join("out"),
            TaskOptions::default(),
        )
        .await
        .unwrap();

    let handle = engine.handle(task.id).await.unwrap();
    assert_eq!(handle.id(), task.id);
    handle.set_connections(3);
    assert_eq!(handle.connections(), 3);
    handle.set_rate_limit(4096);
    assert_eq!(handle.rate_limit(), 4096);
    assert_eq!(handle.pause().await.unwrap().state, TaskState::Paused);
    assert_eq!(handle.resume().await.unwrap().state, TaskState::Pending);
    assert_eq!(handle.cancel().await.unwrap().state, TaskState::Cancelled);
    assert_eq!(handle.status().await.unwrap().state, TaskState::Cancelled);
}

#[tokio::test]
async fn reload_updates_per_crate_configs_and_keeps_the_old_engine_on_failure() {
    let base = tempfile::tempdir().unwrap();
    let config = config(base.path());
    let runtime = DownloadRuntime::new(config.clone()).unwrap();

    let mut updated = config.clone();
    updated.hub.hf_endpoint = Some("http://127.0.0.1:9".to_string());
    runtime.reload(updated.clone()).await.unwrap();
    assert_eq!(
        runtime.config().hub.hf_endpoint.as_deref(),
        Some("http://127.0.0.1:9")
    );

    #[cfg(feature = "bt")]
    {
        let before = runtime.engine();
        let mut invalid = updated.clone();
        invalid.bt.proxy = Some("http://127.0.0.1:9".to_string());
        assert!(runtime.reload(invalid).await.is_err());
        assert!(Arc::ptr_eq(&before, &runtime.engine()));
        assert_eq!(
            runtime.config().hub.hf_endpoint.as_deref(),
            Some("http://127.0.0.1:9")
        );
    }
}
