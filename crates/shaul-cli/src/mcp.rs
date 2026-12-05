//! Model Context Protocol server over stdio.
//!
//! The server speaks newline-delimited JSON-RPC 2.0. It exposes task creation,
//! listing and control as MCP tools, and runs downloads in the background so a
//! tool call always returns promptly.

use std::path::PathBuf;
use std::sync::Arc;

use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use shaul::{
    Config, DownloadEngine, DownloadRuntime, Error, Link, Result, Task, TaskId, TaskOptions,
    TaskState,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::support::redacted_task;

const PROTOCOL_VERSION: &str = "2024-11-05";

/// Serves MCP requests until stdin closes.
pub async fn serve(config: Config) -> Result<()> {
    let runtime = DownloadRuntime::new(config)?;
    let engine = runtime.engine();
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let mut stdout = tokio::io::stdout();
    while let Some(line) = lines.next_line().await.map_err(stdio_error)? {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let message: Value = match serde_json::from_str(line) {
            Ok(message) => message,
            Err(error) => {
                let response =
                    error_response(Value::Null, -32700, &format!("parse error: {error}"));
                write_response(&mut stdout, &response).await?;
                continue;
            }
        };
        if let Some(response) = handle_message(&engine, message).await {
            write_response(&mut stdout, &response).await?;
        }
    }
    Ok(())
}

fn stdio_error(error: std::io::Error) -> Error {
    Error::Other(format!("MCP stdio error: {error}"))
}

async fn write_response(stdout: &mut tokio::io::Stdout, response: &Value) -> Result<()> {
    let mut line = serde_json::to_vec(response)
        .map_err(|error| Error::Other(format!("could not encode MCP response: {error}")))?;
    line.push(b'\n');
    stdout.write_all(&line).await.map_err(stdio_error)?;
    stdout.flush().await.map_err(stdio_error)
}

async fn handle_message(engine: &Arc<DownloadEngine>, message: Value) -> Option<Value> {
    let id = message.get("id").cloned();
    let Some(method) = message.get("method").and_then(Value::as_str) else {
        return id.map(|id| error_response(id, -32600, "missing method"));
    };
    // Requests without an id are notifications and never receive a response.
    let id = id?;
    let params = message.get("params").cloned().unwrap_or(Value::Null);
    let response = match method {
        "initialize" => success_response(id, initialize_result(&params)),
        "ping" => success_response(id, json!({})),
        "tools/list" => success_response(id, json!({"tools": tool_definitions()})),
        "tools/call" => call_tool(engine, id, params).await,
        _ => error_response(id, -32601, &format!("unknown method: {method}")),
    };
    Some(response)
}

fn success_response(id: Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn error_response(id: Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {"code": code, "message": message},
    })
}

fn initialize_result(params: &Value) -> Value {
    let protocol_version = params
        .get("protocolVersion")
        .and_then(Value::as_str)
        .unwrap_or(PROTOCOL_VERSION);
    json!({
        "protocolVersion": protocol_version,
        "capabilities": {"tools": {}},
        "serverInfo": {
            "name": "shaul",
            "version": env!("CARGO_PKG_VERSION"),
        },
        "instructions": "Add, inspect and control shaul download tasks.",
    })
}

async fn call_tool(engine: &Arc<DownloadEngine>, id: Value, params: Value) -> Value {
    let Some(name) = params.get("name").and_then(Value::as_str) else {
        return error_response(id, -32602, "tools/call requires a tool name");
    };
    let arguments = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let result = match name {
        "add_download" => tool_add_download(engine, arguments).await,
        "list_tasks" => tool_list_tasks(engine, arguments).await,
        "task_status" => tool_task_status(engine, arguments).await,
        "start_task" => tool_control(engine, arguments, Control::Start).await,
        "pause_task" => tool_control(engine, arguments, Control::Pause).await,
        "resume_task" => tool_control(engine, arguments, Control::Resume).await,
        "cancel_task" => tool_control(engine, arguments, Control::Cancel).await,
        _ => return error_response(id, -32602, &format!("unknown tool: {name}")),
    };
    match result {
        Ok(value) => success_response(
            id,
            json!({
                "content": [{"type": "text", "text": value.to_string()}],
            }),
        ),
        Err(message) => success_response(
            id,
            json!({
                "content": [{"type": "text", "text": message}],
                "isError": true,
            }),
        ),
    }
}

type ToolResult = std::result::Result<Value, String>;

#[derive(Deserialize)]
struct AddDownloadArgs {
    link: String,
    dir: Option<PathBuf>,
    #[serde(default = "default_start")]
    start: bool,
    #[serde(default)]
    options: Option<TaskOptions>,
}

fn default_start() -> bool {
    true
}

async fn tool_add_download(engine: &Arc<DownloadEngine>, arguments: Value) -> ToolResult {
    let arguments: AddDownloadArgs = parse_args(arguments)?;
    let link = Link::new(&arguments.link).map_err(|error| error.to_string())?;
    let destination = arguments
        .dir
        .unwrap_or_else(|| engine.config().download.dir.clone());
    let task = engine
        .add(link, destination, arguments.options.unwrap_or_default())
        .await
        .map_err(|error| error.to_string())?;
    if arguments.start {
        maybe_start(engine, &task);
    }
    Ok(task_summary(&task))
}

#[derive(Deserialize, Default)]
struct ListTasksArgs {
    #[serde(default)]
    status: Vec<TaskState>,
}

async fn tool_list_tasks(engine: &Arc<DownloadEngine>, arguments: Value) -> ToolResult {
    let arguments: ListTasksArgs = parse_args(arguments)?;
    let tasks = engine.list().await.map_err(|error| error.to_string())?;
    let tasks: Vec<Value> = tasks
        .iter()
        .filter(|task| arguments.status.is_empty() || arguments.status.contains(&task.state))
        .map(task_summary)
        .collect();
    Ok(Value::Array(tasks))
}

#[derive(Deserialize)]
struct IdArgs {
    id: String,
}

async fn tool_task_status(engine: &Arc<DownloadEngine>, arguments: Value) -> ToolResult {
    let arguments: IdArgs = parse_args(arguments)?;
    let id = parse_id(&arguments.id)?;
    let task = engine.status(id).await.map_err(|error| error.to_string())?;
    Ok(task_summary(&task))
}

enum Control {
    Start,
    Pause,
    Resume,
    Cancel,
}

async fn tool_control(
    engine: &Arc<DownloadEngine>,
    arguments: Value,
    control: Control,
) -> ToolResult {
    let arguments: IdArgs = parse_args(arguments)?;
    let id = parse_id(&arguments.id)?;
    let task = match control {
        Control::Start => {
            let task = engine.status(id).await.map_err(|error| error.to_string())?;
            maybe_start(engine, &task);
            task
        }
        Control::Pause => engine.pause(id).await.map_err(|error| error.to_string())?,
        Control::Resume => engine.resume(id).await.map_err(|error| error.to_string())?,
        Control::Cancel => engine.cancel(id).await.map_err(|error| error.to_string())?,
    };
    Ok(task_summary(&task))
}

fn maybe_start(engine: &Arc<DownloadEngine>, task: &Task) {
    if !matches!(
        task.state,
        TaskState::Pending | TaskState::Paused | TaskState::Failed
    ) {
        return;
    }
    let engine = Arc::clone(engine);
    let id = task.id;
    tokio::spawn(async move {
        if let Err(error) = engine.run_task(id).await {
            eprintln!("shaul mcp: task {id} failed: {error}");
        }
    });
}

fn parse_id(value: &str) -> std::result::Result<TaskId, String> {
    value
        .parse::<TaskId>()
        .map_err(|error| format!("invalid task id {value}: {error}"))
}

fn parse_args<T: DeserializeOwned>(arguments: Value) -> std::result::Result<T, String> {
    serde_json::from_value(arguments).map_err(|error| format!("invalid arguments: {error}"))
}

fn task_summary(task: &Task) -> Value {
    let task = redacted_task(task);
    json!({
        "id": task.id.to_string(),
        "link": task.link.to_string(),
        "backend": task.backend,
        "state": task.state,
        "destination": task.destination,
        "error": task.error,
        "files": task.files.iter().map(|file| json!({
            "path": file.path,
            "size": file.size,
            "downloaded": file.downloaded,
            "state": file.state,
            "selected": file.selected,
        })).collect::<Vec<_>>(),
    })
}

fn tool_definitions() -> Vec<Value> {
    vec![
        json!({
            "name": "add_download",
            "description": "Add a download task and start it unless start is false.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "link": {"type": "string", "description": "HTTP(S), FTP, HLS, DASH, Hub, BitTorrent or ED2K link."},
                    "dir": {"type": "string", "description": "Destination directory; defaults to download.dir."},
                    "start": {"type": "boolean", "default": true, "description": "Start the task in the background."},
                    "options": {"type": "object", "description": "TaskOptions fields such as connections, rate_limit, priority, checksum, output, mirrors, live_duration_secs, live_segments, live_from_start, mux_audio, subtitles, thumbnails, period or remux_periods."}
                },
                "required": ["link"]
            }
        }),
        json!({
            "name": "list_tasks",
            "description": "List known tasks, optionally filtered by state.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "status": {
                        "type": "array",
                        "items": {"type": "string", "enum": ["pending", "running", "paused", "completed", "failed", "cancelled"]}
                    }
                }
            }
        }),
        json!({
            "name": "task_status",
            "description": "Show one task, its state and per-file progress.",
            "inputSchema": {
                "type": "object",
                "properties": {"id": {"type": "string"}},
                "required": ["id"]
            }
        }),
        json!({
            "name": "start_task",
            "description": "Run a pending, paused or failed task in the background.",
            "inputSchema": {
                "type": "object",
                "properties": {"id": {"type": "string"}},
                "required": ["id"]
            }
        }),
        json!({
            "name": "pause_task",
            "description": "Pause a running or pending task.",
            "inputSchema": {
                "type": "object",
                "properties": {"id": {"type": "string"}},
                "required": ["id"]
            }
        }),
        json!({
            "name": "resume_task",
            "description": "Requeue a paused or failed task. Use start_task to run it.",
            "inputSchema": {
                "type": "object",
                "properties": {"id": {"type": "string"}},
                "required": ["id"]
            }
        }),
        json!({
            "name": "cancel_task",
            "description": "Cancel a task; cancelled tasks cannot be resumed.",
            "inputSchema": {
                "type": "object",
                "properties": {"id": {"type": "string"}},
                "required": ["id"]
            }
        }),
    ]
}
