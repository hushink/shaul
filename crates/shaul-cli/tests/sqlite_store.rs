//! Persistence checks for builds that expose the SQLite task store.

#![cfg(feature = "sqlite")]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn shaul() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_shaul"));
    for key in [
        "SHAUL_CONFIG",
        "SHAUL_STATE_DIR",
        "SHAUL_DIR",
        "SHAUL_STORE",
    ] {
        command.env_remove(key);
    }
    command
}

fn run(command: &mut Command) -> Output {
    let output = command.output().expect("failed to run shaul");
    assert!(
        output.status.success(),
        "shaul failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn write_config(root: &Path, store: Option<&str>) -> PathBuf {
    let state = root.join("state");
    let downloads = root.join("downloads");
    let config = root.join("config.toml");
    let store = store
        .map(|value| format!("store = \"{value}\"\n"))
        .unwrap_or_default();
    fs::write(
        &config,
        format!(
            "state_dir = \"{}\"\n{store}[download]\ndir = \"{}\"\n",
            state.to_string_lossy().replace('\\', "/"),
            downloads.to_string_lossy().replace('\\', "/")
        ),
    )
    .unwrap();
    config
}

fn list_tasks(config: &Path) -> serde_json::Value {
    let output = run(shaul().args(["--config", config.to_str().unwrap(), "--json", "list"]));
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn add_persists_tasks_in_sqlite_across_invocations() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path(), None);

    run(shaul().args([
        "--config",
        config.to_str().unwrap(),
        "add",
        "https://example.com/file.bin",
    ]));

    let state = dir.path().join("state");
    assert!(
        state.join("tasks.sqlite3").exists(),
        "the SQLite store must create its database under state_dir"
    );
    let sidecars: Vec<_> = fs::read_dir(&state)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
        .filter(|name| name.ends_with(".json"))
        .collect();
    assert!(
        sidecars.is_empty(),
        "the SQLite store must not write JSON task sidecars: {sidecars:?}"
    );

    assert_eq!(list_tasks(&config).as_array().map(Vec::len), Some(1));
}

#[test]
fn store_selection_overrides_the_feature_default() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path(), Some("sidecar"));
    run(shaul().args([
        "--config",
        config.to_str().unwrap(),
        "add",
        "https://example.com/file.bin",
    ]));
    let state = dir.path().join("state");
    assert!(
        !state.join("tasks.sqlite3").exists(),
        "store = \"sidecar\" must not create the SQLite database"
    );
    assert!(
        fs::read_dir(&state).unwrap().any(|entry| entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .ends_with(".json")),
        "store = \"sidecar\" must write a JSON sidecar"
    );

    let config = write_config(dir.path(), Some("sqlite"));
    run(shaul().args([
        "--config",
        config.to_str().unwrap(),
        "add",
        "https://example.com/other.bin",
    ]));
    assert!(state.join("tasks.sqlite3").exists());
    assert_eq!(list_tasks(&config).as_array().map(Vec::len), Some(1));
}

#[test]
fn migrates_sidecars_to_sqlite_and_keeps_the_source() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path(), Some("sidecar"));
    run(shaul().args([
        "--config",
        config.to_str().unwrap(),
        "add",
        "https://example.com/file.bin",
    ]));

    let output = run(shaul().args([
        "--config",
        config.to_str().unwrap(),
        "store",
        "migrate",
        "--to",
        "sqlite",
    ]));
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("migrated 1 task(s)"),
        "unexpected output: {}",
        String::from_utf8_lossy(&output.stdout)
    );

    let state = dir.path().join("state");
    assert!(state.join("tasks.sqlite3").exists());
    let sidecars: Vec<_> = fs::read_dir(&state)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
        .filter(|name| name.ends_with(".json"))
        .collect();
    assert!(
        !sidecars.is_empty(),
        "migration must keep the source sidecars unless --remove-source is used"
    );

    let config = write_config(dir.path(), Some("sqlite"));
    assert_eq!(list_tasks(&config).as_array().map(Vec::len), Some(1));
}

#[test]
fn migrate_can_remove_the_source_tasks() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path(), Some("sidecar"));
    run(shaul().args([
        "--config",
        config.to_str().unwrap(),
        "add",
        "https://example.com/file.bin",
    ]));
    run(shaul().args([
        "--config",
        config.to_str().unwrap(),
        "store",
        "migrate",
        "--to",
        "sqlite",
        "--remove-source",
    ]));

    let state = dir.path().join("state");
    let sidecars: Vec<_> = fs::read_dir(&state)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
        .filter(|name| name.ends_with(".json"))
        .collect();
    assert!(
        sidecars.is_empty(),
        "migrated sidecars must be removed: {sidecars:?}"
    );
    let config = write_config(dir.path(), Some("sqlite"));
    assert_eq!(list_tasks(&config).as_array().map(Vec::len), Some(1));
}
