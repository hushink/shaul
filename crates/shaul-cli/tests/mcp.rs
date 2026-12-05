use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use shaul_testserver::{Route, TestServer};
use tempfile::TempDir;

struct Mcp {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl Mcp {
    fn start(config: &Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_shaul"))
            .args(["--config", config.to_str().unwrap(), "mcp"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("start shaul mcp");
        let stdin = child.stdin.take().expect("stdin");
        let stdout = BufReader::new(child.stdout.take().expect("stdout"));
        Self {
            child,
            stdin,
            stdout,
            next_id: 0,
        }
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        let message = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        writeln!(self.stdin, "{message}").unwrap();
        self.stdin.flush().unwrap();
        let mut line = String::new();
        self.stdout.read_line(&mut line).unwrap();
        assert!(!line.is_empty(), "mcp closed stdout before responding");
        let response: Value = serde_json::from_str(&line).expect("mcp response was not JSON");
        assert_eq!(response["id"], json!(id));
        response
    }

    fn call(&mut self, name: &str, arguments: Value) -> Value {
        self.request("tools/call", json!({"name": name, "arguments": arguments}))
    }

    fn finish(mut self) {
        drop(self.stdin);
        let status = self.child.wait().expect("wait for shaul mcp");
        assert!(status.success(), "mcp exited with {status}");
    }
}

fn write_config(dir: &TempDir) -> PathBuf {
    let path = dir.path().join("config.toml");
    let state = toml_path(dir.path().join("state"));
    let downloads = toml_path(dir.path().join("downloads"));
    std::fs::write(
        &path,
        format!("state_dir = \"{state}\"\n[download]\ndir = \"{downloads}\"\n"),
    )
    .unwrap();
    path
}

fn toml_path(path: PathBuf) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn tool_text(result: &Value) -> Value {
    let text = result["result"]["content"][0]["text"]
        .as_str()
        .expect("tool result has no text content");
    serde_json::from_str(text).expect("tool text was not JSON")
}

#[test]
fn initializes_lists_tools_and_answers_ping() {
    let dir = tempfile::tempdir().unwrap();
    let mut mcp = Mcp::start(&write_config(&dir));

    let init = mcp.request(
        "initialize",
        json!({
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": {"name": "test", "version": "0"},
        }),
    );
    assert_eq!(init["result"]["serverInfo"]["name"], "shaul");
    assert!(init["result"]["capabilities"]["tools"].is_object());

    let ping = mcp.request("ping", json!({}));
    assert_eq!(ping["result"], json!({}));

    let tools = mcp.request("tools/list", json!({}));
    let names: Vec<&str> = tools["result"]["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    for expected in [
        "add_download",
        "list_tasks",
        "task_status",
        "start_task",
        "pause_task",
        "resume_task",
        "cancel_task",
    ] {
        assert!(
            names.contains(&expected),
            "missing tool {expected}: {names:?}"
        );
    }
    for tool in tools["result"]["tools"].as_array().unwrap() {
        assert_eq!(tool["inputSchema"]["type"], "object");
    }

    mcp.finish();
}

#[test]
fn reports_unknown_methods_and_tools() {
    let dir = tempfile::tempdir().unwrap();
    let mut mcp = Mcp::start(&write_config(&dir));
    mcp.request("initialize", json!({"protocolVersion": "2024-11-05"}));

    let unknown = mcp.request("no/such/method", json!({}));
    assert_eq!(unknown["error"]["code"], -32601);

    let unknown_tool = mcp.call("no_such_tool", json!({}));
    assert_eq!(unknown_tool["error"]["code"], -32602);

    let bad_link = mcp.call("add_download", json!({"link": "not a link"}));
    assert_eq!(bad_link["result"]["isError"], true);

    mcp.finish();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn adds_downloads_and_reports_their_status() {
    let server = TestServer::builder()
        .route(Route::new("/file.bin", 4096))
        .start()
        .await
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut mcp = Mcp::start(&write_config(&dir));
    mcp.request(
        "initialize",
        json!({"protocolVersion": "2024-11-05", "capabilities": {}}),
    );

    let added = mcp.call(
        "add_download",
        json!({
            "link": server.url("/file.bin"),
            "dir": toml_path(dir.path().join("downloads")),
            "start": true,
        }),
    );
    assert_eq!(added["result"]["isError"], json!(null), "{added}");
    let task = tool_text(&added);
    let id = task["id"].as_str().expect("task id").to_string();

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut status = mcp.call("task_status", json!({"id": id}));
    while tool_text(&status)["state"] != "completed" {
        assert!(Instant::now() < deadline, "task did not complete: {status}");
        tokio::time::sleep(Duration::from_millis(50)).await;
        status = mcp.call("task_status", json!({"id": id}));
    }
    let summary = tool_text(&status);
    assert_eq!(summary["files"][0]["size"], 4096);
    assert_eq!(
        std::fs::metadata(dir.path().join("downloads/file.bin"))
            .unwrap()
            .len(),
        4096
    );

    let listed = tool_text(&mcp.call("list_tasks", json!({})));
    assert_eq!(listed.as_array().unwrap().len(), 1);
    assert_eq!(listed[0]["id"], id);

    mcp.finish();
    server.shutdown().await;
}
