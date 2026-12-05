//! Command-line interface for shaul.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod args;
mod config;
mod config_edit;
mod maintenance;
mod render;
mod support;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use shaul::{
    Config, DownloadEngine, DownloadRuntime, Error, Link, Result, TaskId, TaskState,
    is_cross_origin_safe_header,
};
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;

use args::{
    AddServerArgs, Cli, Commands, ConfigArgs, ConfigCmd, DownloadArgs, Ed2kArgs, Ed2kCmd, IdArgs,
    IdsArgs, InfoArgs, ListArgs, RunArgs,
};
use support::{
    acquire_run_lock, collect_links, display_link, human_bytes, parse_task_state, redact_message,
    redacted_resource, redacted_task, resolve_task_id, short_id,
};

#[tokio::main]
async fn main() -> std::process::ExitCode {
    let mut argv: Vec<std::ffi::OsString> = std::env::args_os().collect();
    if argv.get(1).is_some_and(|arg| arg == "completions") {
        argv[1] = std::ffi::OsString::from("completion");
    }
    args::command()
        .silence_errors()
        .run_async_from(argv)
        .await
        .into()
}

/// Runs one parsed command invocation.
pub(crate) fn run_action<'a>(ctx: &'a zora::Ctx<'a>) -> zora::BoxFuture<'a, zora::Result<()>> {
    zora::boxed_future(async move { run_cli(ctx).await })
}

async fn run_cli(ctx: &zora::Ctx<'_>) -> zora::Result<()> {
    let cli = match args::cli_from(ctx.path, ctx.matches) {
        Ok(cli) => cli,
        Err(error) => {
            eprintln!("error: {}", redact_message(&error.to_string()));
            return Err(error);
        }
    };
    init_logging(cli.verbose);
    match run(cli).await {
        Ok(()) => Ok(()),
        Err(error) => {
            eprintln!("error: {}", redact_message(&error.to_string()));
            Err(zora::Error::Runtime(zora::RuntimeError::from(
                error.to_string(),
            )))
        }
    }
}

async fn run(cli: Cli) -> Result<()> {
    let Cli {
        config: config_arg,
        json,
        quiet,
        verbose: _,
        proxy,
        no_proxy,
        global_connections,
        per_host_active,
        per_host_limit,
        retries,
        timeout,
        connect_timeout,
        user_agent,
        cacert,
        no_xet,
        command,
    } = cli;
    let (mut config, config_path) = config::load(config_arg.as_deref())?;
    let overrides = CliOverrides {
        proxy,
        no_proxy,
        global_connections,
        per_host_active,
        per_host_limit,
        retries,
        timeout,
        connect_timeout,
        user_agent,
        cacert,
        no_xet,
    };
    apply_overrides(&mut config, &overrides)?;

    match command {
        Commands::Download(args) => command_download(&mut config, args, json, quiet).await,
        Commands::Add(args) => command_add(&mut config, args, json).await,
        Commands::Run(args) => {
            command_run(&mut config, &config_path, &overrides, args, json, quiet).await
        }
        Commands::List(args) => command_list(&config, args, json).await,
        Commands::Status(args) => command_status(&config, args, json).await,
        Commands::Pause(args) => command_batch(&config, args, BatchOp::Pause).await,
        Commands::Resume(args) => command_batch(&config, args, BatchOp::Resume).await,
        Commands::Cancel(args) => command_batch(&config, args, BatchOp::Cancel).await,
        Commands::Info(args) => command_info(&config, args, json).await,
        Commands::Config(args) => command_config(&config, &config_path, args, json),
        Commands::Store(args) => maintenance::command_store(&config, args).await,
        Commands::Ed2k(args) => command_ed2k(&config, &config_path, args).await,
        Commands::Doctor => maintenance::command_doctor(&config, &config_path, json).await,
        Commands::Stats => maintenance::command_stats(&config, json).await,
        Commands::Clean(args) => maintenance::command_clean(&config, args, json).await,
    }
}

/// Global flag values that stay in effect when the config file is reloaded.
#[derive(Clone, Default)]
struct CliOverrides {
    proxy: Option<String>,
    no_proxy: Option<String>,
    global_connections: Option<usize>,
    per_host_active: Option<usize>,
    per_host_limit: Option<String>,
    retries: Option<u32>,
    timeout: Option<u64>,
    connect_timeout: Option<u64>,
    user_agent: Option<String>,
    cacert: Option<PathBuf>,
    no_xet: bool,
}

fn apply_overrides(config: &mut Config, overrides: &CliOverrides) -> Result<()> {
    if let Some(proxy) = &overrides.proxy {
        config.network.proxy = Some(proxy.clone());
    }
    if let Some(no_proxy) = &overrides.no_proxy {
        config.network.no_proxy = Some(no_proxy.clone());
    }
    if let Some(global) = overrides.global_connections {
        config.download.global = global.max(1);
    }
    if let Some(per_host) = overrides.per_host_active {
        config.download.per_host_active = per_host.max(1);
    }
    if let Some(limit) = &overrides.per_host_limit {
        let rate = shaul::parse_bytes(limit)?;
        config.download.per_host_rate_limit = (rate > 0).then_some(rate);
    }
    if let Some(retries) = overrides.retries {
        config.network.retries = retries;
    }
    if let Some(timeout) = overrides.timeout {
        config.network.timeout_secs = timeout.max(1);
    }
    if let Some(connect_timeout) = overrides.connect_timeout {
        config.network.connect_timeout_secs = connect_timeout.max(1);
    }
    if let Some(user_agent) = &overrides.user_agent {
        config.network.user_agent = user_agent.clone();
    }
    if let Some(cacert) = &overrides.cacert {
        config.network.ca_certificate = Some(cacert.clone());
    }
    if overrides.no_xet {
        config.hub.xet = Some(false);
    }
    Ok(())
}

fn init_logging(verbose: u8) {
    let default = if verbose > 0 { "debug" } else { "warn" };
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();
}

fn build_engine(config: &Config) -> Result<DownloadEngine> {
    shaul::default_engine_with_store(config.clone(), support::open_store(config)?)
}

fn apply_download_overrides(config: &mut Config, args: &DownloadArgs) {
    if let Some(dir) = &args.dir {
        config.download.dir = dir.clone();
    }
    if let Some(connections) = args.connections {
        config.download.connections = connections;
    }
}

async fn command_download(
    config: &mut Config,
    args: DownloadArgs,
    json: bool,
    quiet: bool,
) -> Result<()> {
    let links = collect_links(&args.links, args.input_file.as_deref())?;
    if links.len() > 1 && args.output.is_some() {
        return Err(Error::Config(
            "--output applies to one link; use --dir for multiple links".to_string(),
        ));
    }
    apply_download_overrides(config, &args);
    let options = args.to_task_options()?;
    let destination = args
        .dir
        .clone()
        .unwrap_or_else(|| config.download.dir.clone());
    let engine = build_engine(config)?;

    let (renderer, stop) = render::spawn(json, quiet, engine.subscribe());
    let cancel = CancellationToken::new();
    let ctrl_c = spawn_ctrl_c(cancel.clone());
    let mut failures = 0usize;

    for raw in &links {
        if cancel.is_cancelled() {
            break;
        }
        let link = Link::new(raw.clone())?;
        let task = match engine.add(link, destination.clone(), options.clone()).await {
            Ok(task) => task,
            Err(error) => {
                eprintln!("error: {}", redact_message(&error.to_string()));
                failures += 1;
                continue;
            }
        };
        if task.state == TaskState::Running {
            eprintln!(
                "task {} is already running in another worker",
                short_id(&task.id)
            );
            continue;
        }
        match engine
            .run_task_with_cancel(task.id, Some(cancel.clone()))
            .await
        {
            Ok(task) => {
                if task.state == TaskState::Failed {
                    failures += 1;
                }
                if task.state == TaskState::Paused && cancel.is_cancelled() {
                    eprintln!(
                        "paused {}; continue with `shaul resume {}` and `shaul run`",
                        short_id(&task.id),
                        task.id
                    );
                }
            }
            Err(error) => {
                eprintln!("error: {}", redact_message(&error.to_string()));
                failures += 1;
            }
        }
    }

    stop.cancel();
    let _ = renderer.await;
    ctrl_c.abort();
    if failures > 0 {
        Err(Error::Other(format!("{failures} download(s) failed")))
    } else {
        Ok(())
    }
}

async fn command_add(config: &mut Config, args: DownloadArgs, json: bool) -> Result<()> {
    let links = collect_links(&args.links, args.input_file.as_deref())?;
    if links.len() > 1 && args.output.is_some() {
        return Err(Error::Config(
            "--output applies to one link; use --dir for multiple links".to_string(),
        ));
    }
    apply_download_overrides(config, &args);
    let options = args.to_task_options()?;
    let destination = args
        .dir
        .clone()
        .unwrap_or_else(|| config.download.dir.clone());
    let engine = build_engine(config)?;

    let mut tasks = Vec::new();
    for raw in &links {
        let link = Link::new(raw.clone())?;
        tasks.push(
            engine
                .add(link, destination.clone(), options.clone())
                .await?,
        );
    }

    if json {
        let redacted: Vec<_> = tasks.iter().map(redacted_task).collect();
        println!("{}", serde_json::to_string_pretty(&redacted)?);
    } else {
        for task in &tasks {
            println!(
                "{}  {:?}  {}",
                short_id(&task.id),
                task.state,
                display_link(&task.link)
            );
        }
    }
    Ok(())
}

fn apply_run_overrides(config: &mut Config, args: &RunArgs) -> Result<()> {
    if let Some(limit) = &args.limit {
        let rate = shaul::parse_bytes(limit)?;
        config.download.rate_limit = (rate > 0).then_some(rate);
    }
    if let Some(file_jobs) = args.file_jobs {
        config.download.file_jobs = file_jobs.max(1);
    }
    Ok(())
}

async fn command_run(
    config: &mut Config,
    config_path: &Path,
    overrides: &CliOverrides,
    args: RunArgs,
    json: bool,
    quiet: bool,
) -> Result<()> {
    apply_run_overrides(config, &args)?;
    let state_dir = config.state_dir()?;
    let _lock = acquire_run_lock(&state_dir)?;
    let runtime = DownloadRuntime::with_store(config.clone(), support::open_store(config)?)?;
    runtime.engine().requeue_stale().await?;

    let (renderer, stop) = render::spawn(json, quiet, runtime.engine().subscribe());
    let cancel = CancellationToken::new();
    let ctrl_c = spawn_ctrl_c(cancel.clone());
    let mut idle = false;
    let mut last_stale_check = Instant::now();
    let reload_signal = spawn_reload_signal();
    let mut config_mtime = config::modified(config_path);

    loop {
        if cancel.is_cancelled() {
            break;
        }

        // Apply saved settings between scheduling batches. Changes reach new
        // operations through the shared cells without interrupting running
        // transfers.
        let reload_requested = reload_signal.swap(false, Ordering::SeqCst)
            || (args.reload_on_change && config::changed(config_path, &mut config_mtime));
        if reload_requested {
            let loaded = config::load(Some(config_path)).and_then(|(mut new_config, _)| {
                apply_overrides(&mut new_config, overrides)?;
                apply_run_overrides(&mut new_config, &args)?;
                Ok(new_config)
            });
            match loaded {
                Ok(new_config) => match runtime.reload(new_config).await {
                    Ok(()) => idle = false,
                    Err(error) => eprintln!(
                        "config reload failed: {}",
                        redact_message(&error.to_string())
                    ),
                },
                Err(error) => eprintln!(
                    "config reload failed: {}",
                    redact_message(&error.to_string())
                ),
            }
        }

        if last_stale_check.elapsed() >= Duration::from_secs(30) {
            runtime.engine().requeue_stale().await?;
            last_stale_check = Instant::now();
        }
        let engine = runtime.engine();
        let has_pending = engine
            .list()
            .await?
            .into_iter()
            .any(|task| task.state == TaskState::Pending);
        if has_pending {
            idle = false;
            engine.run_pending(args.jobs.max(1), cancel.clone()).await?;
        } else if args.once {
            break;
        } else {
            if !idle {
                eprintln!("queue is empty; waiting for tasks (Ctrl-C to stop)");
                idle = true;
            }
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = tokio::time::sleep(Duration::from_millis(750)) => {}
            }
        }
    }

    stop.cancel();
    let _ = renderer.await;
    ctrl_c.abort();
    Ok(())
}

#[cfg(unix)]
fn spawn_reload_signal() -> Arc<std::sync::atomic::AtomicBool> {
    use tokio::signal::unix::{SignalKind, signal};

    let flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let signal_flag = Arc::clone(&flag);
    tokio::spawn(async move {
        let Ok(mut stream) = signal(SignalKind::hangup()) else {
            return;
        };
        while stream.recv().await.is_some() {
            signal_flag.store(true, Ordering::SeqCst);
        }
    });
    flag
}

#[cfg(not(unix))]
fn spawn_reload_signal() -> Arc<std::sync::atomic::AtomicBool> {
    Arc::new(std::sync::atomic::AtomicBool::new(false))
}

async fn command_list(config: &Config, args: ListArgs, json: bool) -> Result<()> {
    let states = parse_states(&args.status)?;
    let store = support::open_store(config)?;
    let tasks = if states.is_empty() {
        store.list().await?
    } else {
        store.list_by_state(&states).await?
    };
    if json {
        let redacted: Vec<_> = tasks.iter().map(redacted_task).collect();
        println!("{}", serde_json::to_string_pretty(&redacted)?);
        return Ok(());
    }
    println!("{:<10} {:<10} {:>20}  LINK", "ID", "STATE", "PROGRESS");
    for task in &tasks {
        let progress = match task.total_bytes() {
            Some(total) => format!(
                "{}/{}",
                human_bytes(task.downloaded_bytes()),
                human_bytes(total)
            ),
            None => human_bytes(task.downloaded_bytes()),
        };
        println!(
            "{:<10} {:<10} {:>20}  {}",
            short_id(&task.id),
            format!("{:?}", task.state),
            progress,
            display_link(&task.link)
        );
    }
    Ok(())
}

async fn command_status(config: &Config, args: IdArgs, json: bool) -> Result<()> {
    let engine = build_engine(config)?;
    let id = resolve_task_id(&engine, &args.id).await?;
    let task = engine.status(id).await?;
    if json {
        println!("{}", serde_json::to_string_pretty(&redacted_task(&task))?);
        return Ok(());
    }

    println!("id:          {}", task.id);
    println!("state:       {:?}", task.state);
    println!("link:        {}", display_link(&task.link));
    println!("destination: {}", task.destination.display());
    println!("backend:     {}", task.backend.as_deref().unwrap_or("-"));
    println!(
        "progress:    {}/{}",
        human_bytes(task.downloaded_bytes()),
        task.total_bytes()
            .map(human_bytes)
            .unwrap_or_else(|| "?".to_string())
    );
    if let Some(error) = &task.error {
        println!("error:       {}", redact_message(error));
    }
    for file in &task.files {
        println!(
            "  {:<40} {}/{}  {:?}",
            render::printable(&file.path),
            human_bytes(file.downloaded),
            file.size
                .map(human_bytes)
                .unwrap_or_else(|| "?".to_string()),
            file.state
        );
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum BatchOp {
    Pause,
    Resume,
    Cancel,
}

impl BatchOp {
    fn default_states(self) -> &'static [TaskState] {
        match self {
            Self::Pause => &[TaskState::Pending, TaskState::Running, TaskState::Paused],
            Self::Resume => &[TaskState::Paused, TaskState::Failed],
            Self::Cancel => &[TaskState::Pending, TaskState::Running, TaskState::Paused],
        }
    }
}

async fn command_batch(config: &Config, args: IdsArgs, op: BatchOp) -> Result<()> {
    let engine = build_engine(config)?;
    let ids = batch_ids(&engine, &args, op.default_states()).await?;
    if ids.is_empty() {
        println!("no matching tasks");
        return Ok(());
    }
    let mut failures = 0usize;
    for id in ids {
        let result = match op {
            BatchOp::Pause => engine.pause(id).await,
            BatchOp::Resume => engine.resume(id).await,
            BatchOp::Cancel => engine.cancel(id).await,
        };
        match result {
            Ok(task) => {
                if matches!(op, BatchOp::Resume) {
                    println!(
                        "{}: {:?} (the run worker will pick it up)",
                        short_id(&task.id),
                        task.state
                    );
                } else {
                    println!("{}: {:?}", short_id(&task.id), task.state);
                }
            }
            Err(error) => {
                eprintln!(
                    "{}: error: {}",
                    short_id(&id),
                    redact_message(&error.to_string())
                );
                failures += 1;
            }
        }
    }
    if failures > 0 {
        Err(Error::Other(format!("{failures} task(s) failed")))
    } else {
        Ok(())
    }
}

async fn batch_ids(
    engine: &DownloadEngine,
    args: &IdsArgs,
    default_states: &[TaskState],
) -> Result<Vec<TaskId>> {
    if args.all {
        let states = if args.status.is_empty() {
            default_states.to_vec()
        } else {
            parse_states(&args.status)?
        };
        Ok(engine
            .list()
            .await?
            .into_iter()
            .filter(|task| states.contains(&task.state))
            .map(|task| task.id)
            .collect())
    } else {
        let mut ids = Vec::new();
        for raw in &args.ids {
            let id = resolve_task_id(engine, raw).await?;
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        Ok(ids)
    }
}

fn parse_states(values: &[String]) -> Result<Vec<TaskState>> {
    values.iter().map(|value| parse_task_state(value)).collect()
}

async fn command_info(config: &Config, args: InfoArgs, json: bool) -> Result<()> {
    let engine = build_engine(config)?;
    let link = Link::new(args.link.clone())?;
    let routed = engine.resolve(&link, &args.to_parse_options()?).await?;
    let resource = redacted_resource(&routed.resource);

    if json {
        let value = serde_json::json!({
            "resource": &resource,
            "backend": routed.backend.name(),
            "parser": routed.parser,
        });
        println!("{}", serde_json::to_string_pretty(&value)?);
        return Ok(());
    }

    println!("name:    {}", resource.name);
    println!("kind:    {:?}", resource.kind);
    println!("parser:  {}", routed.parser);
    println!("backend: {}", routed.backend.name());
    if let Some(revision) = &resource.revision {
        println!("revision: {revision}");
    }
    if let Some(checksum) = &resource.checksum {
        println!("checksum: {checksum}");
    }
    for file in &resource.files {
        println!("  {}", render::printable(&file.path));
        println!("    url: {}", file.url);
        if let Some(size) = file.size {
            println!("    size: {}", human_bytes(size));
        }
        if let Some(checksum) = &file.checksum {
            println!("    checksum: {checksum}");
        }
    }
    Ok(())
}

fn command_config(config: &Config, path: &Path, args: ConfigArgs, json: bool) -> Result<()> {
    match args.command {
        ConfigCmd::Path => println!("{}", path.display()),
        ConfigCmd::Show => {
            let display = redacted_config(config);
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&config::config_view(&display))?
                );
            } else {
                println!("{}", config::to_toml(&display)?);
            }
        }
        ConfigCmd::Get { key } => {
            if let Some(name) = key.strip_prefix("headers.")
                && !is_cross_origin_safe_header(name)
            {
                println!("<redacted>");
                return Ok(());
            }
            let value = config::get_value(config, &key)?;
            println!("{}", redact_config_value(&key, &value));
        }
        ConfigCmd::Set { key, value } => {
            config_edit::set_value(path, &key, &value)?;
            println!("{key} = {}", redact_config_value(&key, &value));
        }
        ConfigCmd::Init { force } => {
            if path.exists() && !force {
                return Err(Error::Config(format!(
                    "{} already exists (use --force to overwrite)",
                    path.display()
                )));
            }
            config::save(&Config::default(), path)?;
            println!("{}", path.display());
        }
        ConfigCmd::Edit => {
            if !path.exists() {
                config::save(&Config::default(), path)?;
            }
            open_editor(path)?;
        }
    }
    Ok(())
}

async fn command_ed2k(config: &Config, path: &Path, args: Ed2kArgs) -> Result<()> {
    match args.command {
        Ed2kCmd::AddServer(args) => command_ed2k_add_server(config, path, args),
        Ed2kCmd::UpdateServerlist => command_ed2k_update_serverlist(config).await,
    }
}

fn command_ed2k_add_server(config: &Config, path: &Path, args: AddServerArgs) -> Result<()> {
    let parsed = shaul_ed2k::link::parse(&args.link)
        .map_err(|error| Error::InvalidLink(error.to_string()))?;
    let shaul_ed2k::link::Ed2kLink::Server(server) = parsed else {
        return Err(Error::InvalidLink(
            "expected an ed2k://|server|IP|PORT|/ link".to_string(),
        ));
    };
    let address = server.address.to_string();
    let mut servers = config.ed2k.servers.clone();
    if !servers.iter().any(|existing| existing == &address) {
        servers.push(address.clone());
    }
    config_edit::set_value(path, "ed2k.servers", &servers.join(","))?;
    println!("ED2K server {address} saved to {}", path.display());
    Ok(())
}

async fn command_ed2k_update_serverlist(config: &Config) -> Result<()> {
    let url = config
        .ed2k
        .server_list_url
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| Error::Config("set ed2k.server_list_url first".to_string()))?
        .to_string();
    let target = config
        .ed2k
        .server_list
        .clone()
        .ok_or_else(|| Error::Config("set ed2k.server_list first".to_string()))?;

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|error| Error::Other(format!("http client: {error}")))?;
    let response = client
        .get(&url)
        .send()
        .await
        .map_err(|error| Error::Other(format!("fetching {url}: {error}")))?;
    if !response.status().is_success() {
        return Err(Error::Other(format!(
            "fetching {url}: HTTP {}",
            response.status()
        )));
    }
    let bytes = response
        .bytes()
        .await
        .map_err(|error| Error::Other(format!("reading {url}: {error}")))?;
    if bytes.len() > 10 * 1024 * 1024 {
        return Err(Error::Config(format!(
            "server list from {url} is too large ({} bytes)",
            bytes.len()
        )));
    }
    let entries = shaul_ed2k::server_met::parse_server_met(&bytes)
        .map_err(|error| Error::Config(format!("invalid server list from {url}: {error}")))?;

    if let Some(parent) = target.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let temp = target.with_extension("met.tmp");
    tokio::fs::write(&temp, &bytes).await?;
    if tokio::fs::try_exists(&target).await.unwrap_or(false) {
        tokio::fs::remove_file(&target).await?;
    }
    tokio::fs::rename(&temp, &target).await?;
    println!(
        "wrote {} ED2K servers from {url} to {}",
        entries.len(),
        target.display()
    );
    Ok(())
}

fn redact_proxy(proxy: &str) -> String {
    if proxy.trim().is_empty() {
        return proxy.to_string();
    }
    let Ok(url) = url::Url::parse(proxy) else {
        return "<redacted>".to_string();
    };
    redact_url(url, proxy)
}

fn redact_endpoint(endpoint: &str) -> String {
    let Ok(url) = url::Url::parse(endpoint.trim()) else {
        return endpoint.to_string();
    };
    redact_url(url, endpoint)
}

fn redact_url(mut url: url::Url, original: &str) -> String {
    let has_userinfo = !url.username().is_empty() || url.password().is_some();
    if !has_userinfo && url.query().is_none() {
        return original.to_string();
    }
    if !url.username().is_empty() {
        let _ = url.set_username("redacted");
    }
    if url.password().is_some() {
        let _ = url.set_password(Some("redacted"));
    }
    if url.query().is_some() {
        url.set_query(Some("redacted=1"));
    }
    url.to_string()
}

fn redact_config_value(key: &str, value: &str) -> String {
    match key {
        "network.proxy" | "bt.proxy" => redact_proxy(value),
        "hub.hf_endpoint" | "hub.modelscope_endpoint" | "ed2k.server_list_url" => {
            redact_endpoint(value)
        }
        _ if key.starts_with("headers.") => {
            if is_cross_origin_safe_header(key.trim_start_matches("headers.")) {
                value.to_string()
            } else {
                "<redacted>".to_string()
            }
        }
        _ => value.to_string(),
    }
}

fn redacted_config(config: &Config) -> Config {
    let mut config = config.clone();
    config.network.proxy = config.network.proxy.as_deref().map(redact_proxy);
    config.bt.proxy = config.bt.proxy.as_deref().map(redact_proxy);
    config.hub.hf_endpoint = config.hub.hf_endpoint.as_deref().map(redact_endpoint);
    config.hub.modelscope_endpoint = config
        .hub
        .modelscope_endpoint
        .as_deref()
        .map(redact_endpoint);
    config.ed2k.server_list_url = config.ed2k.server_list_url.as_deref().map(redact_endpoint);
    for (name, value) in &mut config.headers {
        if !is_cross_origin_safe_header(name) {
            *value = "<redacted>".to_string();
        }
    }
    config
}

fn open_editor(path: &Path) -> Result<()> {
    let editor = std::env::var("VISUAL")
        .or_else(|_| std::env::var("EDITOR"))
        .unwrap_or_else(|_| {
            if cfg!(windows) {
                "notepad".to_string()
            } else {
                "vi".to_string()
            }
        });
    let status = Command::new(&editor)
        .arg(path)
        .status()
        .map_err(|error| Error::Other(format!("failed to start {editor}: {error}")))?;
    if !status.success() {
        return Err(Error::Other(format!("{editor} exited with {status}")));
    }
    Ok(())
}

fn spawn_ctrl_c(cancel: CancellationToken) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            eprintln!("\ninterrupt received; checkpointing...");
            cancel.cancel();
        }
    })
}
