//! Persistence checks for builds that select the SQLite task store.

#![cfg(feature = "sqlite")]

use std::fs;
use std::process::{Command, Output};

fn shaul() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_shaul"));
    for key in ["SHAUL_CONFIG", "SHAUL_STATE_DIR", "SHAUL_DIR"] {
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

#[test]
fn add_persists_tasks_in_sqlite_across_invocations() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let downloads = dir.path().join("downloads");
    let config = dir.path().join("config.toml");
    fs::write(
        &config,
        format!(
            "state_dir = \"{}\"\n[download]\ndir = \"{}\"\n",
            state.to_string_lossy().replace('\\', "/"),
            downloads.to_string_lossy().replace('\\', "/")
        ),
    )
    .unwrap();

    run(shaul().args([
        "--config",
        config.to_str().unwrap(),
        "add",
        "https://example.com/file.bin",
    ]));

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

    let output = run(shaul().args(["--config", config.to_str().unwrap(), "--json", "list"]));
    let tasks: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(tasks.as_array().map(Vec::len), Some(1));
}
