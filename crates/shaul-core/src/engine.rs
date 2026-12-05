use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use crate::backend::{
    DownloadBackend, DownloadOutcome, DownloadRequest, FileOutcome, ResumeCheckpoint,
};
use crate::cache::ContentCache;
use crate::config::{CoreConfig, ResolvedOptions};
use crate::config_cell::ConfigCell;
use crate::disk::ensure_free_space;
use crate::error::{Error, Result};
use crate::event::{DownloadEvent, EventKind, EventSink, TaskControl};
use crate::finalizer::{FinalizeContext, FinalizerPipeline};
use crate::link::Link;
use crate::parser::ParseOptions;
use crate::resource::Resource;
use crate::router::{RoutedResource, Router};
use crate::store::TaskStore;
use crate::task::{
    FileItem, FileState, Task, TaskId, TaskOptions, TaskResume, TaskState, VerifyMode, part_path,
};
use crate::telemetry::{NoopTelemetry, Telemetry, metrics};

/// Coordinates the task lifecycle: resolving links, adding and running tasks,
/// pausing, resuming, cancelling and requeueing tasks left behind by a crashed
/// process.
pub struct DownloadEngine {
    router: Arc<Router>,
    store: Arc<dyn TaskStore>,
    config: CoreConfig,
    config_cell: ConfigCell<CoreConfig>,
    events: EventSink,
    running: Arc<Mutex<HashMap<TaskId, CancellationToken>>>,
    finalizers: FinalizerPipeline,
    telemetry: Arc<dyn Telemetry>,
}

impl DownloadEngine {
    /// Creates an engine over the given router, task store and configuration.
    /// Subscribe with [`DownloadEngine::subscribe`] before adding tasks to
    /// observe their events.
    pub fn new(router: Arc<Router>, store: Arc<dyn TaskStore>, config: CoreConfig) -> Self {
        let (events, _) = EventSink::channel(4096);
        Self::new_with_events(router, store, config, events)
    }

    /// Creates an engine that shares `events` with other engines.
    ///
    /// Long-lived runtimes use this to rebuild the engine with a new router
    /// and configuration while keeping existing subscribers attached to the
    /// same event stream.
    pub fn new_with_events(
        router: Arc<Router>,
        store: Arc<dyn TaskStore>,
        config: CoreConfig,
        events: EventSink,
    ) -> Self {
        Self {
            router,
            store,
            config: config.clone(),
            config_cell: ConfigCell::new(config),
            events,
            running: Arc::new(Mutex::new(HashMap::new())),
            finalizers: FinalizerPipeline::default(),
            telemetry: Arc::new(NoopTelemetry),
        }
    }

    /// Uses a shared runtime configuration cell instead of a private one.
    ///
    /// Task-level options still take precedence: [`CoreConfig::resolve`] is
    /// applied to the live snapshot and [`Task::options`] wins on conflicts.
    pub fn with_config_cell(mut self, config_cell: ConfigCell<CoreConfig>) -> Self {
        self.config_cell = config_cell;
        self
    }

    /// Returns the runtime configuration cell used to resolve task defaults.
    pub fn config_cell(&self) -> &ConfigCell<CoreConfig> {
        &self.config_cell
    }

    /// Replaces the no-op telemetry sink. Builder form; use
    /// [`DownloadEngine::set_telemetry`] to change it after construction.
    pub fn with_telemetry(mut self, telemetry: Arc<dyn Telemetry>) -> Self {
        self.telemetry = telemetry.clone();
        self.events.set_telemetry(telemetry);
        self
    }

    /// Replaces the telemetry sink used for subsequent tasks.
    pub fn set_telemetry(&mut self, telemetry: Arc<dyn Telemetry>) {
        self.telemetry = telemetry.clone();
        self.events.set_telemetry(telemetry);
    }

    /// Returns the installed telemetry sink.
    pub fn telemetry(&self) -> &Arc<dyn Telemetry> {
        &self.telemetry
    }

    /// Replaces the post-download finalizer pipeline. The default verifies
    /// checksums and extracts archives.
    pub fn with_finalizers(mut self, finalizers: FinalizerPipeline) -> Self {
        self.finalizers = finalizers;
        self
    }

    /// Replaces the finalizer pipeline used for subsequent tasks.
    pub fn set_finalizers(&mut self, finalizers: FinalizerPipeline) {
        self.finalizers = finalizers;
    }

    /// Returns the installed finalizer pipeline.
    pub fn finalizers(&self) -> &FinalizerPipeline {
        &self.finalizers
    }

    /// Subscribes to the engine's event stream. Only events emitted after the
    /// call are received.
    pub fn subscribe(&self) -> tokio::sync::broadcast::Receiver<crate::event::DownloadEvent> {
        self.events.subscribe()
    }

    /// Returns the configuration this engine was created with.
    ///
    /// When the engine shares a [`ConfigCell`], use [`DownloadEngine::config_cell`]
    /// for the live value.
    pub fn config(&self) -> &CoreConfig {
        &self.config
    }

    /// Returns the event sink backends use to report progress.
    pub fn events(&self) -> &EventSink {
        &self.events
    }

    /// Returns the task store backing the engine.
    pub fn store(&self) -> &Arc<dyn TaskStore> {
        &self.store
    }

    /// Parses `link` and selects a backend without creating a task.
    pub async fn resolve(&self, link: &Link, options: &ParseOptions) -> Result<RoutedResource> {
        self.router.resolve(link, options).await
    }

    /// Resolves `link` and persists a new pending task.
    ///
    /// Unless [`TaskOptions::force`] is set, an active (pending, running or
    /// paused) task with the same canonical link and destination is returned
    /// instead of creating a duplicate.
    #[tracing::instrument(
        name = "shaul.engine.add",
        level = "debug",
        skip(self, link, destination, options)
    )]
    pub async fn add(
        &self,
        link: Link,
        destination: PathBuf,
        options: TaskOptions,
    ) -> Result<Task> {
        let force = options.force;
        if !force {
            let key = format!("{}|{}", link.canonical(), destination.display());
            for task in self.store.list().await? {
                if task.state.is_active() && task.key() == key {
                    return Ok(task);
                }
            }
        }

        let parse_options = ParseOptions {
            request: options.request.clone(),
            checksum: options.checksum.clone(),
            revision: options.revision.clone(),
            include: options.include.clone(),
            exclude: options.exclude.clone(),
            period: options.period.clone(),
            remux_periods: options.remux_periods.unwrap_or(false),
            mirrors: options.mirrors.clone(),
            audio_include: options.audio_include.clone(),
            audio_exclude: options.audio_exclude.clone(),
        };
        let routed = self.router.resolve(&link, &parse_options).await?;
        let mut task = Task::new(link, destination, options);
        task.backend = Some(routed.backend.name().to_string());
        task.set_resource(routed.resource);
        let (task, created) = if force {
            self.store.save(&task).await?;
            (task, true)
        } else {
            self.store.insert_unique(task).await?
        };
        if !created {
            return Ok(task);
        }
        self.events.emit(EventKind::TaskAdded {
            task_id: task.id,
            link: task.link.to_string(),
        });
        let backend = task.backend.as_deref().unwrap_or("unknown");
        self.telemetry
            .counter(metrics::TASKS_ADDED, 1, &[("backend", backend)]);
        tracing::debug!(task_id = %task.id, backend, "task added");
        Ok(task)
    }

    /// Runs a task to a terminal state without an external cancellation token.
    pub async fn run_task(&self, id: TaskId) -> Result<Task> {
        self.run_task_with_cancel(id, None).await
    }

    /// Runs a task, optionally linked to an external cancellation token.
    ///
    /// A task that is already completed is returned unchanged, while running a
    /// cancelled or already-running task is an error. The task is claimed
    /// atomically in the store, so two processes cannot run it at the same
    /// time. A pause or cancel requested through the store (for example by
    /// another process) is observed while the transfer runs and stops it.
    #[tracing::instrument(
        name = "shaul.engine.run_task",
        level = "debug",
        skip(self, external_cancel),
        fields(task_id = %id)
    )]
    pub async fn run_task_with_cancel(
        &self,
        id: TaskId,
        external_cancel: Option<CancellationToken>,
    ) -> Result<Task> {
        let task = self.store.load(id).await?;
        match task.state {
            TaskState::Completed => return Ok(task),
            TaskState::Cancelled => {
                return Err(Error::InvalidState(format!("task {id} was cancelled")));
            }
            TaskState::Running => {
                return Err(Error::InvalidState(format!("task {id} is already running")));
            }
            _ => {}
        }

        if !self.store.supports_run_locks() {
            tracing::warn!(
                task_id = %id,
                "task store does not implement run locks; cross-process exclusion is disabled"
            );
        }
        // Hold this guard for the whole run. The OS releases the lock if the
        // process exits, so another worker can recover the task immediately.
        let Some(_run_lock) = self.store.try_acquire_run_lock(id).await? else {
            return Err(Error::InvalidState(format!("task {id} is already running")));
        };

        let backend_name = task
            .backend
            .clone()
            .unwrap_or_else(|| "unknown".to_string());
        let metric_labels = [("backend", backend_name.as_str())];
        let started = Instant::now();
        let resource = task
            .resource
            .clone()
            .ok_or_else(|| Error::InvalidState(format!("task {id} has no parsed resource")))?;
        let backend = self.router.backend_for(&resource)?;
        let capabilities = backend.capabilities();
        let config = self.config_cell.load();
        let mut options = config.value.resolve(&task.destination, &task.options)?;
        if !capabilities.resume {
            options.resume = false;
        }
        if self.events.control(id).is_none() {
            self.events.register_control(
                id,
                Arc::new(TaskControl::new(
                    options.connections,
                    options.task_rate_limit.unwrap_or(0),
                )),
            );
        }
        let resume = if capabilities.resume && options.resume {
            task.resume.clone()
        } else {
            None
        };
        // Derive a per-run child token. A batch caller (for example
        // `run_pending`) shares one external token between tasks; pausing or
        // cancelling one task must cancel only that task, while cancelling
        // the external token still stops the whole batch.
        let cancel = external_cancel
            .map(|token| token.child_token())
            .unwrap_or_default();

        self.running.lock().await.insert(id, cancel.clone());
        let claimed = self
            .store
            .update(
                id,
                Box::new(move |task| {
                    match task.state {
                        TaskState::Completed => {
                            return Err(Error::InvalidState(format!(
                                "task {id} already completed"
                            )));
                        }
                        TaskState::Cancelled => {
                            return Err(Error::InvalidState(format!("task {id} was cancelled")));
                        }
                        TaskState::Running => {
                            return Err(Error::InvalidState(format!(
                                "task {id} is already running"
                            )));
                        }
                        _ => {}
                    }
                    task.state = TaskState::Running;
                    task.error = None;
                    mark_unfinished_files(task, FileState::Downloading);
                    Ok(())
                }),
            )
            .await;
        if let Err(error) = claimed {
            self.running.lock().await.remove(&id);
            return Err(error);
        }
        self.events.emit(EventKind::TaskStarted {
            task_id: id,
            link: task.link.to_string(),
        });
        self.telemetry
            .counter(metrics::TASKS_STARTED, 1, &metric_labels);
        let active = self.running.lock().await.len() as f64;
        self.telemetry.gauge(metrics::ACTIVE_TASKS, active, &[]);
        tracing::debug!(task_id = %id, backend = %backend_name, "task started");
        if !capabilities.resume && task.resume.is_some() {
            self.events.emit(EventKind::Warning {
                task_id: Some(id),
                message: format!(
                    "backend {backend_name} does not support resume; starting this task from scratch"
                ),
            });
        }

        let checkpoint = Arc::new(StoreCheckpoint {
            store: self.store.clone(),
            task_id: id,
            state: tokio::sync::Mutex::new(CheckpointState::default()),
        });
        let request = DownloadRequest {
            task_id: id,
            resource,
            destination: task.destination.clone(),
            options: options.clone(),
            resume,
            cancel: cancel.clone(),
            events: self.events.clone(),
            checkpoint,
        };

        // A pause/cancel issued by another process only changes the sidecar;
        // this watcher turns that state change into cancellation here.
        let watcher = {
            let store = self.store.clone();
            let token = cancel.clone();
            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = token.cancelled() => break,
                        _ = tokio::time::sleep(Duration::from_millis(500)) => {
                            if let Ok(task) = store.load(id).await
                                && matches!(
                                    task.state,
                                    TaskState::Paused | TaskState::Cancelled
                                ) {
                                    token.cancel();
                                    break;
                                }
                        }
                    }
                }
            })
        };

        let result = self.run_attempts(&request, backend, &options).await;
        watcher.abort();
        self.running.lock().await.remove(&id);

        let state = match &result {
            Ok(task) => match task.state {
                TaskState::Completed => "completed",
                TaskState::Paused => "paused",
                TaskState::Cancelled => "cancelled",
                _ => "unknown",
            },
            Err(_) => "failed",
        };
        let state_labels = [("backend", backend_name.as_str()), ("state", state)];
        self.telemetry.histogram(
            metrics::TASK_DURATION_SECONDS,
            started.elapsed().as_secs_f64(),
            &state_labels,
        );
        match state {
            "completed" => {
                self.telemetry
                    .counter(metrics::TASKS_COMPLETED, 1, &metric_labels);
                if let Ok(task) = &result {
                    self.telemetry.counter(
                        metrics::BYTES_DOWNLOADED,
                        task.downloaded_bytes(),
                        &metric_labels,
                    );
                }
            }
            "paused" => self
                .telemetry
                .counter(metrics::TASKS_PAUSED, 1, &metric_labels),
            "cancelled" => self
                .telemetry
                .counter(metrics::TASKS_CANCELLED, 1, &metric_labels),
            _ => self
                .telemetry
                .counter(metrics::TASKS_FAILED, 1, &metric_labels),
        }
        let active = self.running.lock().await.len() as f64;
        self.telemetry.gauge(metrics::ACTIVE_TASKS, active, &[]);
        tracing::debug!(task_id = %id, backend = %backend_name, state, "task finished");
        result
    }

    #[tracing::instrument(
        name = "shaul.engine.attempt",
        level = "debug",
        skip(self, request, backend, options),
        fields(task_id = %request.task_id)
    )]
    async fn run_attempts(
        &self,
        request: &DownloadRequest,
        backend: Arc<dyn DownloadBackend>,
        options: &ResolvedOptions,
    ) -> Result<Task> {
        let mut verification_retries = 0u32;
        loop {
            if options.disk_space_check
                && let Some(required) = required_download_bytes(request)
                && let Err(error) = ensure_free_space(&request.destination, required)
            {
                self.fail(request.task_id, &error).await?;
                return Err(error);
            }
            let outcome = backend.download(request.clone()).await;
            match outcome {
                Ok(DownloadOutcome::Completed(files)) => {
                    match self
                        .finalize_files(request.task_id, &request.destination, options, &files)
                        .await
                    {
                        Ok(()) => {
                            self.cache_outputs(options, &files).await;
                            let total_bytes: u64 = files.iter().map(|file| file.size).sum();
                            let file_count = files.len();
                            let items = file_items(&files);
                            let task = self
                                .store
                                .update(
                                    request.task_id,
                                    Box::new(move |task| {
                                        task.state = TaskState::Completed;
                                        task.error = None;
                                        task.resume = None;
                                        task.files = items;
                                        Ok(())
                                    }),
                                )
                                .await?;
                            self.events.emit(EventKind::TaskCompleted {
                                task_id: request.task_id,
                                files: file_count,
                                bytes: total_bytes,
                            });
                            return Ok(task);
                        }
                        Err(Error::Verification { .. })
                            if verification_retries < 1 && options.request.is_replay_safe() =>
                        {
                            verification_retries += 1;
                            tracing::warn!(
                                task_id = %request.task_id,
                                "checksum mismatch; retrying once from scratch"
                            );
                            self.events.emit(EventKind::Warning {
                                task_id: Some(request.task_id),
                                message: "checksum mismatch; retrying once from scratch"
                                    .to_string(),
                            });
                            self.reset_outputs(request.task_id, &files).await?;
                            continue;
                        }
                        Err(error) => {
                            if matches!(error, Error::Verification { .. }) {
                                self.quarantine_outputs(request.task_id, &files).await;
                            }
                            self.fail(request.task_id, &error).await?;
                            return Err(error);
                        }
                    }
                }
                Ok(DownloadOutcome::Paused) => {
                    let _ = request.checkpoint.flush().await;
                    return self.mark_paused(request.task_id).await;
                }
                Err(error) if error.is_cancelled() => {
                    let _ = request.checkpoint.flush().await;
                    return self.mark_paused(request.task_id).await;
                }
                Err(error) => {
                    let _ = request.checkpoint.flush().await;
                    self.fail(request.task_id, &error).await?;
                    return Err(error);
                }
            }
        }
    }

    /// Inserts final outputs the backend verified itself into the
    /// content-addressed cache.
    ///
    /// The verify finalizer already caches outputs it verifies; this covers
    /// backends that report `checksum_verified` without the engine re-hashing
    /// (for example a cache hit materialized by the backend). Entries are
    /// reused by size, so a hit is not hashed twice.
    async fn cache_outputs(&self, options: &ResolvedOptions, files: &[FileOutcome]) {
        if !options.content_cache || options.verify == VerifyMode::Disabled {
            return;
        }
        let Ok(cache) = ContentCache::new(&options.content_cache_dir) else {
            return;
        };
        for file in files {
            if !file.checksum_verified {
                continue;
            }
            let (Some(checksum), size) = (file.checksum.as_ref(), file.size) else {
                continue;
            };
            if size == 0 {
                continue;
            }
            if let Err(error) = cache.insert(checksum, &file.path, size).await {
                tracing::debug!(
                    path = %file.path.display(),
                    %error,
                    "could not cache the final output"
                );
            }
        }
    }

    #[tracing::instrument(
        name = "shaul.engine.finalize",
        level = "debug",
        skip(self, destination, options, files),
        fields(task_id = %task_id, files = files.len())
    )]
    async fn finalize_files(
        &self,
        task_id: TaskId,
        destination: &std::path::Path,
        options: &ResolvedOptions,
        files: &[FileOutcome],
    ) -> Result<()> {
        for file in files {
            let context = FinalizeContext {
                task_id,
                destination,
                file,
                options,
                events: &self.events,
            };
            let result = self.finalizers.run(&context).await?;
            self.events.emit(EventKind::FileCompleted {
                task_id,
                file: file.relative_path.clone(),
                path: file.path.clone(),
                size: file.size,
                checksum_verified: result.checksum_verified,
            });
        }
        Ok(())
    }

    /// Move outputs that failed verification to `<name>.shaul.failed` so a
    /// corrupt file cannot be mistaken for a successful download.
    async fn quarantine_outputs(&self, id: TaskId, files: &[FileOutcome]) {
        for file in files {
            let path = &file.path;
            let mut name = path
                .file_name()
                .map(|value| value.to_os_string())
                .unwrap_or_else(|| std::ffi::OsString::from("download"));
            name.push(".shaul.failed");
            let target = path.with_file_name(name);
            let _ = tokio::fs::remove_file(&target).await;
            match tokio::fs::rename(path, &target).await {
                Ok(()) => self.events.emit(EventKind::Warning {
                    task_id: Some(id),
                    message: format!(
                        "checksum verification failed; quarantined {} as {}",
                        path.display(),
                        target.display()
                    ),
                }),
                Err(error) => {
                    tracing::warn!(
                        path = %path.display(),
                        %error,
                        "could not quarantine a failed output"
                    );
                    let _ = tokio::fs::remove_file(path).await;
                }
            }
            let _ = tokio::fs::remove_file(part_path(path)).await;
        }
    }

    async fn reset_outputs(&self, id: TaskId, files: &[FileOutcome]) -> Result<()> {
        for file in files {
            let _ = tokio::fs::remove_file(&file.path).await;
            let _ = tokio::fs::remove_file(part_path(&file.path)).await;
        }
        self.store
            .update(
                id,
                Box::new(|task| {
                    task.resume = None;
                    for file in &mut task.files {
                        file.downloaded = 0;
                        file.state = FileState::Downloading;
                    }
                    Ok(())
                }),
            )
            .await?;
        Ok(())
    }

    #[tracing::instrument(
        name = "shaul.engine.fail",
        level = "debug",
        skip(self, error),
        fields(task_id = %id)
    )]
    async fn fail(&self, id: TaskId, error: &Error) -> Result<()> {
        let message = error.to_string();
        tracing::warn!(task_id = %id, error = %message, "task failed");
        let stored = message.clone();
        self.store
            .update(
                id,
                Box::new(move |task| {
                    if task.state == TaskState::Running {
                        task.state = TaskState::Failed;
                        task.error = Some(stored.clone());
                        mark_unfinished_files(task, FileState::Failed);
                    }
                    Ok(())
                }),
            )
            .await?;
        self.events.emit(EventKind::TaskFailed {
            task_id: id,
            error: message,
        });
        Ok(())
    }

    async fn mark_paused(&self, id: TaskId) -> Result<Task> {
        let task = self.store.load(id).await?;
        match task.state {
            TaskState::Cancelled => {
                self.events.emit(EventKind::TaskCancelled { task_id: id });
                Ok(task)
            }
            TaskState::Paused => {
                self.events.emit(EventKind::TaskPaused { task_id: id });
                Ok(task)
            }
            _ => {
                let task = self
                    .store
                    .update(
                        id,
                        Box::new(|task| {
                            task.state = TaskState::Paused;
                            reset_downloading_files(task);
                            Ok(())
                        }),
                    )
                    .await?;
                self.events.emit(EventKind::TaskPaused { task_id: id });
                Ok(task)
            }
        }
    }

    /// Runs tasks in `Pending` state, at most `jobs` at a time (`jobs` is
    /// clamped to at least one). Higher-priority tasks are selected first,
    /// then older tasks. Tasks added while an earlier batch is still running
    /// are picked up as soon as a slot frees up, so a long download does not
    /// hold back newly queued work. Returns when no pending tasks remain, or
    /// when `cancel` fires; tasks whose run fails are omitted from the result.
    pub async fn run_pending(&self, jobs: usize, cancel: CancellationToken) -> Result<Vec<Task>> {
        let tasks = self.store.list().await?;
        let pending = tasks
            .iter()
            .filter(|task| task.state == TaskState::Pending)
            .count() as f64;
        self.telemetry.gauge(metrics::QUEUE_DEPTH, pending, &[]);
        let jobs = jobs.max(1);
        let mut scheduled: HashSet<TaskId> = HashSet::new();
        let mut running = FuturesUnordered::new();
        let mut results = Vec::new();
        let mut accepting = true;
        loop {
            // On batch cancellation, stop taking new work but keep draining the
            // active futures so each task can flush its checkpoint.
            accepting = accepting && !cancel.is_cancelled();
            while accepting && running.len() < jobs {
                let pending = self.store.list().await?;
                let mut added = false;
                for id in pending_task_ids(pending) {
                    if !scheduled.insert(id) {
                        continue;
                    }
                    running.push(self.run_task_with_cancel(id, Some(cancel.clone())));
                    added = true;
                    if running.len() >= jobs {
                        break;
                    }
                }
                if !added {
                    break;
                }
            }
            if running.is_empty() {
                break;
            }
            // Poll the store periodically so tasks added while a long download
            // occupies every slot start as soon as a slot frees up.
            tokio::select! {
                result = running.next() => {
                    if let Some(Ok(task)) = result {
                        results.push(task);
                    }
                }
                _ = tokio::time::sleep(Duration::from_millis(250)) => {}
            }
        }
        Ok(results)
    }

    /// A previous process may have left tasks in `Running`. A task is
    /// requeued only when no live process holds its cross-process run lock.
    /// The OS releases that lock when its process exits, so a crashed
    /// worker's task is recovered immediately. The CLI calls this while
    /// holding the single-worker lock and periodically thereafter.
    pub async fn requeue_stale(&self) -> Result<Vec<TaskId>> {
        if !self.store.supports_run_locks() {
            tracing::warn!("task store does not implement run locks; skipping stale-task requeue");
            return Ok(Vec::new());
        }
        let mut requeued = Vec::new();
        for task in self.store.list().await? {
            if task.state != TaskState::Running {
                continue;
            }
            let Some(_lock) = self.store.try_acquire_run_lock(task.id).await? else {
                continue;
            };
            let updated = self
                .store
                .update(
                    task.id,
                    Box::new(|task| {
                        if task.state == TaskState::Running {
                            task.state = TaskState::Pending;
                        }
                        reset_downloading_files(task);
                        Ok(())
                    }),
                )
                .await?;
            if updated.state != TaskState::Pending {
                continue;
            }
            requeued.push(task.id);
            self.events.emit(EventKind::Warning {
                task_id: Some(task.id),
                message: "requeued a task left running by a previous process".to_string(),
            });
        }
        Ok(requeued)
    }

    /// Marks a task paused and cancels its in-flight transfer, if any. It can
    /// later be restarted with [`DownloadEngine::resume`] or `run_task`;
    /// pausing a completed task is an error.
    pub async fn pause(&self, id: TaskId) -> Result<Task> {
        pause_task(&self.store, &self.running, &self.events, id).await
    }

    /// Marks a task cancelled and cancels its in-flight transfer, if any. A
    /// cancelled task is not restarted by [`DownloadEngine::run_task`]; use
    /// [`DownloadEngine::resume`] to move it back to pending. Cancelling an
    /// already completed task is an error.
    pub async fn cancel(&self, id: TaskId) -> Result<Task> {
        cancel_task(&self.store, &self.running, &self.events, id).await
    }

    /// Moves a task back to `Pending` and clears its error so the next run
    /// retries it, reusing any saved resume manifest. Resuming a running or
    /// already completed task is an error.
    pub async fn resume(&self, id: TaskId) -> Result<Task> {
        resume_task(&self.store, &self.running, &self.events, id).await
    }

    /// Returns all tasks known to the store, oldest first.
    pub async fn list(&self) -> Result<Vec<Task>> {
        self.store.list().await
    }

    /// Loads a single task by id.
    pub async fn status(&self, id: TaskId) -> Result<Task> {
        self.store.load(id).await
    }

    /// Returns a handle for a stored task.
    ///
    /// The handle exposes the latest status, pause/cancel/resume and live
    /// per-task controls. It registers a control for the task if one does not
    /// exist yet; the control is shared with backends while the task runs.
    pub async fn handle(&self, id: TaskId) -> Result<TaskHandle> {
        let task = self.store.load(id).await?;
        let resolved = self.config.resolve(&task.destination, &task.options)?;
        let control = self.events.control(id).unwrap_or_else(|| {
            let control = Arc::new(TaskControl::new(
                resolved.connections,
                resolved.task_rate_limit.unwrap_or(0),
            ));
            self.events.register_control(id, control.clone());
            control
        });
        Ok(TaskHandle {
            id,
            store: Arc::clone(&self.store),
            running: Arc::clone(&self.running),
            events: self.events.clone(),
            control,
        })
    }
}

/// Cloneable handle to one task's status, events and live controls.
///
/// Obtained from [`DownloadEngine::handle`]. Pausing, cancelling and resuming
/// through the handle mirror the engine methods. Rate-limit changes apply to
/// in-flight HTTP and FTP transfers; connection-limit changes are applied by
/// workers between claims and, when raised above the configured worker pool,
/// on the next run.
#[derive(Clone)]
pub struct TaskHandle {
    id: TaskId,
    store: Arc<dyn TaskStore>,
    running: Arc<Mutex<HashMap<TaskId, CancellationToken>>>,
    events: EventSink,
    control: Arc<TaskControl>,
}

impl TaskHandle {
    /// Task identifier.
    pub fn id(&self) -> TaskId {
        self.id
    }

    /// Loads the latest stored task state, including its resume manifest.
    pub async fn status(&self) -> Result<Task> {
        self.store.load(self.id).await
    }

    /// Opens a new receiver on the engine's event stream.
    pub fn subscribe(&self) -> tokio::sync::broadcast::Receiver<DownloadEvent> {
        self.events.subscribe()
    }

    /// Pauses the task and cancels any in-flight transfer.
    pub async fn pause(&self) -> Result<Task> {
        pause_task(&self.store, &self.running, &self.events, self.id).await
    }

    /// Cancels the task and its in-flight transfer.
    pub async fn cancel(&self) -> Result<Task> {
        cancel_task(&self.store, &self.running, &self.events, self.id).await
    }

    /// Moves the task back to pending. Call [`DownloadEngine::run_task`] to
    /// start it again; the handle does not own the engine.
    pub async fn resume(&self) -> Result<Task> {
        resume_task(&self.store, &self.running, &self.events, self.id).await
    }

    /// Current connection limit for this task.
    pub fn connections(&self) -> usize {
        self.control.connections()
    }

    /// Updates the connection limit for this task.
    pub fn set_connections(&self, connections: usize) {
        self.control.set_connections(connections);
    }

    /// Current per-task rate limit in bytes per second; `0` means unlimited.
    pub fn rate_limit(&self) -> u64 {
        self.control.rate_limit()
    }

    /// Updates the per-task rate limit; `0` removes it.
    pub fn set_rate_limit(&self, bytes_per_second: u64) {
        self.control.set_rate_limit(bytes_per_second);
    }

    /// Returns the shared control used by backends.
    pub fn control(&self) -> &Arc<TaskControl> {
        &self.control
    }
}

async fn pause_task(
    store: &Arc<dyn TaskStore>,
    running: &Arc<Mutex<HashMap<TaskId, CancellationToken>>>,
    events: &EventSink,
    id: TaskId,
) -> Result<Task> {
    let task = store
        .update(
            id,
            Box::new(|task| {
                if task.state == TaskState::Completed {
                    return Err(Error::InvalidState("task already completed".to_string()));
                }
                task.state = TaskState::Paused;
                reset_downloading_files(task);
                Ok(())
            }),
        )
        .await?;
    if let Some(token) = running.lock().await.get(&id) {
        token.cancel();
    }
    events.emit(EventKind::TaskPaused { task_id: id });
    Ok(task)
}

async fn cancel_task(
    store: &Arc<dyn TaskStore>,
    running: &Arc<Mutex<HashMap<TaskId, CancellationToken>>>,
    events: &EventSink,
    id: TaskId,
) -> Result<Task> {
    let task = store
        .update(
            id,
            Box::new(|task| {
                if task.state == TaskState::Completed {
                    return Err(Error::InvalidState("task already completed".to_string()));
                }
                task.state = TaskState::Cancelled;
                reset_downloading_files(task);
                Ok(())
            }),
        )
        .await?;
    if let Some(token) = running.lock().await.get(&id) {
        token.cancel();
    }
    events.emit(EventKind::TaskCancelled { task_id: id });
    Ok(task)
}

async fn resume_task(
    store: &Arc<dyn TaskStore>,
    running: &Arc<Mutex<HashMap<TaskId, CancellationToken>>>,
    events: &EventSink,
    id: TaskId,
) -> Result<Task> {
    let _ = running;
    let task = store
        .update(
            id,
            Box::new(|task| {
                if task.state == TaskState::Running {
                    return Err(Error::InvalidState("task is already running".to_string()));
                }
                if task.state == TaskState::Completed {
                    return Err(Error::InvalidState("task already completed".to_string()));
                }
                task.state = TaskState::Pending;
                task.error = None;
                reset_downloading_files(task);
                Ok(())
            }),
        )
        .await?;
    events.emit(EventKind::TaskStateChanged {
        task_id: id,
        state: TaskState::Pending,
    });
    Ok(task)
}

fn required_download_bytes(request: &DownloadRequest) -> Option<u64> {
    let total = request
        .resource
        .files
        .iter()
        .try_fold(0u64, |sum, file| file.size.map(|size| sum + size))?;
    let completed = request
        .resume
        .as_ref()
        .map(|resume| {
            resume
                .files
                .values()
                .map(crate::task::FileResume::completed_bytes)
                .sum::<u64>()
        })
        .unwrap_or(0);
    Some(total.saturating_sub(completed))
}

fn mark_unfinished_files(task: &mut Task, state: FileState) {
    for file in &mut task.files {
        if file.state != FileState::Completed {
            file.state = state.clone();
        }
    }
}

fn reset_downloading_files(task: &mut Task) {
    for file in &mut task.files {
        if file.state == FileState::Downloading {
            file.state = FileState::Pending;
        }
    }
}

fn pending_task_ids(mut tasks: Vec<Task>) -> Vec<TaskId> {
    tasks.retain(|task| task.state == TaskState::Pending);
    tasks.sort_by(|left, right| {
        right
            .priority
            .cmp(&left.priority)
            .then_with(|| left.created_at_ms.cmp(&right.created_at_ms))
            .then_with(|| left.id.cmp(&right.id))
    });
    tasks.into_iter().map(|task| task.id).collect()
}

const CHECKPOINT_INTERVAL: Duration = Duration::from_secs(1);
const CHECKPOINT_BYTES: u64 = 32 * 1024 * 1024;

#[derive(Default)]
struct CheckpointState {
    last_saved: Option<Instant>,
    last_bytes: u64,
    pending: Option<TaskResume>,
}

struct StoreCheckpoint {
    store: Arc<dyn TaskStore>,
    task_id: TaskId,
    state: tokio::sync::Mutex<CheckpointState>,
}

impl StoreCheckpoint {
    async fn write(&self, resume: &TaskResume) -> Result<()> {
        self.store.save_resume(self.task_id, Some(resume)).await
    }
}

#[async_trait]
impl ResumeCheckpoint for StoreCheckpoint {
    async fn save(&self, resume: &TaskResume) -> Result<()> {
        let mut state = self.state.lock().await;
        state.pending = Some(resume.clone());
        let now = Instant::now();
        let bytes = resume.downloaded();
        let time_due = state
            .last_saved
            .is_none_or(|last| now.duration_since(last) >= CHECKPOINT_INTERVAL);
        let bytes_due = bytes.saturating_sub(state.last_bytes) >= CHECKPOINT_BYTES;
        if !time_due && !bytes_due {
            return Ok(());
        }
        let Some(pending) = state.pending.take() else {
            return Ok(());
        };
        self.write(&pending).await?;
        state.last_saved = Some(now);
        state.last_bytes = bytes;
        Ok(())
    }

    async fn flush(&self) -> Result<()> {
        let mut state = self.state.lock().await;
        let Some(pending) = state.pending.take() else {
            return Ok(());
        };
        let bytes = pending.downloaded();
        self.write(&pending).await?;
        state.last_saved = Some(Instant::now());
        state.last_bytes = bytes;
        Ok(())
    }
}

fn file_items(files: &[FileOutcome]) -> Vec<FileItem> {
    files
        .iter()
        .map(|file| FileItem {
            path: file.relative_path.clone(),
            url: None,
            size: Some(file.size),
            downloaded: file.size,
            state: FileState::Completed,
            checksum: file.checksum.clone(),
            selected: true,
        })
        .collect()
}

#[allow(dead_code)]
fn _assert_resource(_: &Resource) {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::link::Link;
    use crate::parser::{LinkParser, ParserRegistry};
    use crate::store::FileTaskStore;
    use crate::task::VerifyMode;
    use crate::{backend_arc, parser_arc};

    fn engine_with_store(dir: &std::path::Path) -> (DownloadEngine, Arc<FileTaskStore>) {
        let store = Arc::new(FileTaskStore::new(dir).unwrap());
        let router = Router::new(ParserRegistry::new(), Vec::new());
        let engine = DownloadEngine::new(Arc::new(router), store.clone(), CoreConfig::default());
        (engine, store)
    }

    fn task(link: &str, priority: Option<i32>, created_at_ms: u64) -> Task {
        let mut task = Task::new(
            Link::new(link).unwrap(),
            PathBuf::from("."),
            TaskOptions {
                priority,
                ..TaskOptions::default()
            },
        );
        task.created_at_ms = created_at_ms;
        task
    }

    #[test]
    fn orders_pending_tasks_by_priority_then_age() {
        let low = task("low", Some(-1), 1);
        let high_old = task("high-old", Some(10), 2);
        let high_new = task("high-new", Some(10), 3);
        let normal = task("normal", None, 4);
        let mut paused = task("paused", Some(100), 0);
        paused.state = TaskState::Paused;

        let ordered = pending_task_ids(vec![
            normal.clone(),
            high_new.clone(),
            paused,
            low.clone(),
            high_old.clone(),
        ]);
        assert_eq!(ordered, vec![high_old.id, high_new.id, normal.id, low.id]);
    }

    #[tokio::test]
    async fn task_handle_reports_status_and_applies_controls() {
        let dir = tempfile::tempdir().unwrap();
        let (engine, store) = engine_with_store(dir.path());
        let task = task("handle", None, 1);
        store.save(&task).await.unwrap();

        let handle = engine.handle(task.id).await.unwrap();
        assert_eq!(handle.id(), task.id);
        assert_eq!(handle.status().await.unwrap().id, task.id);
        handle.set_connections(7);
        assert_eq!(handle.connections(), 7);
        handle.set_rate_limit(1234);
        assert_eq!(handle.rate_limit(), 1234);

        let paused = handle.pause().await.unwrap();
        assert_eq!(paused.state, TaskState::Paused);
        let resumed = handle.resume().await.unwrap();
        assert_eq!(resumed.state, TaskState::Pending);
        let cancelled = handle.cancel().await.unwrap();
        assert_eq!(cancelled.state, TaskState::Cancelled);
    }

    #[tokio::test]
    async fn refuses_to_run_a_task_that_is_already_running() {
        let dir = tempfile::tempdir().unwrap();
        let (engine, store) = engine_with_store(dir.path());
        let mut task = Task::new(
            Link::new("https://example.com/file").unwrap(),
            PathBuf::from("."),
            TaskOptions::default(),
        );
        task.state = TaskState::Running;
        store.save(&task).await.unwrap();

        let error = engine.run_task(task.id).await.unwrap_err();
        assert!(
            error.to_string().contains("already running"),
            "unexpected error: {error}"
        );
    }

    #[tokio::test]
    async fn refuses_to_run_a_task_locked_by_another_runner() {
        let dir = tempfile::tempdir().unwrap();
        let (engine, store) = engine_with_store(dir.path());
        let task = Task::new(
            Link::new("https://example.com/file").unwrap(),
            PathBuf::from("."),
            TaskOptions::default(),
        );
        store.save(&task).await.unwrap();
        let _lock = store.try_acquire_run_lock(task.id).await.unwrap().unwrap();

        let error = engine.run_task(task.id).await.unwrap_err();
        assert!(
            error.to_string().contains("already running"),
            "unexpected error: {error}"
        );
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn sqlite_store_run_locks_prevent_duplicate_runs() {
        use crate::store::sqlite::SqliteTaskStore;

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(SqliteTaskStore::open(dir.path()).unwrap());
        let router = Router::new(ParserRegistry::new(), Vec::new());
        let engine = DownloadEngine::new(Arc::new(router), store.clone(), CoreConfig::default());
        let task = Task::new(
            Link::new("https://example.com/file").unwrap(),
            PathBuf::from("."),
            TaskOptions::default(),
        );
        store.save(&task).await.unwrap();
        let _lock = store.try_acquire_run_lock(task.id).await.unwrap().unwrap();

        let error = engine.run_task(task.id).await.unwrap_err();
        assert!(
            error.to_string().contains("already running"),
            "unexpected error: {error}"
        );
    }

    #[tokio::test]
    async fn requeues_running_tasks_only_without_an_active_runner() {
        let dir = tempfile::tempdir().unwrap();
        let (engine, store) = engine_with_store(dir.path());

        let mut active = Task::new(
            Link::new("https://example.com/active").unwrap(),
            PathBuf::from("."),
            TaskOptions::default(),
        );
        active.state = TaskState::Running;
        store.save(&active).await.unwrap();
        let _lock = store
            .try_acquire_run_lock(active.id)
            .await
            .unwrap()
            .unwrap();

        let mut abandoned = Task::new(
            Link::new("https://example.com/abandoned").unwrap(),
            PathBuf::from("."),
            TaskOptions::default(),
        );
        abandoned.state = TaskState::Running;
        store.save(&abandoned).await.unwrap();

        let requeued = engine.requeue_stale().await.unwrap();
        assert_eq!(requeued, vec![abandoned.id]);
        assert_eq!(
            engine.status(active.id).await.unwrap().state,
            TaskState::Running
        );
        assert_eq!(
            engine.status(abandoned.id).await.unwrap().state,
            TaskState::Pending
        );
    }

    #[tokio::test]
    async fn resume_rejects_a_running_task() {
        let dir = tempfile::tempdir().unwrap();
        let (engine, store) = engine_with_store(dir.path());
        let mut task = Task::new(
            Link::new("https://example.com/file").unwrap(),
            PathBuf::from("."),
            TaskOptions::default(),
        );
        task.state = TaskState::Running;
        store.save(&task).await.unwrap();

        let error = engine.resume(task.id).await.unwrap_err();
        assert!(
            error.to_string().contains("running"),
            "unexpected error: {error}"
        );
        assert_eq!(
            engine.status(task.id).await.unwrap().state,
            TaskState::Running
        );
    }

    fn resume_with_bytes(url: &str, bytes: u64, total: u64) -> TaskResume {
        let mut resume = TaskResume::default();
        resume.upsert(
            url.to_string(),
            crate::task::FileResume {
                url: url.to_string(),
                final_path: "file.bin".to_string(),
                part_path: "file.bin.part".to_string(),
                validator: crate::task::Validator::default(),
                total_size: Some(total),
                segment_size: 8,
                completed: vec![crate::range::ByteRange::new(0, bytes).unwrap()],
                checksum: None,
                metadata: std::collections::BTreeMap::new(),
                updated_at_ms: 0,
            },
        );
        resume
    }

    async fn checkpoint_harness(
        dir: &std::path::Path,
    ) -> (Arc<FileTaskStore>, Task, StoreCheckpoint) {
        let (_engine, store) = engine_with_store(dir);
        let task = Task::new(
            Link::new("https://example.com/file").unwrap(),
            dir.to_path_buf(),
            TaskOptions::default(),
        );
        store.save(&task).await.unwrap();
        let checkpoint = StoreCheckpoint {
            store: store.clone(),
            task_id: task.id,
            state: Default::default(),
        };
        (store, task, checkpoint)
    }

    #[tokio::test]
    async fn checkpoints_are_throttled_and_flush_persists_the_latest() {
        let dir = tempfile::tempdir().unwrap();
        let (store, task, checkpoint) = checkpoint_harness(dir.path()).await;

        checkpoint
            .save(&resume_with_bytes("u", 10, 100))
            .await
            .unwrap();
        assert_eq!(
            store
                .load(task.id)
                .await
                .unwrap()
                .resume
                .unwrap()
                .downloaded(),
            10
        );

        checkpoint
            .save(&resume_with_bytes("u", 20, 100))
            .await
            .unwrap();
        assert_eq!(
            store
                .load(task.id)
                .await
                .unwrap()
                .resume
                .unwrap()
                .downloaded(),
            10,
            "a checkpoint inside the interval must not rewrite the sidecar"
        );

        checkpoint.flush().await.unwrap();
        assert_eq!(
            store
                .load(task.id)
                .await
                .unwrap()
                .resume
                .unwrap()
                .downloaded(),
            20,
            "flush must persist the latest manifest"
        );
    }

    #[tokio::test]
    async fn checkpoints_write_when_the_byte_threshold_is_reached() {
        let dir = tempfile::tempdir().unwrap();
        let (store, task, checkpoint) = checkpoint_harness(dir.path()).await;
        let total = 100 * 1024 * 1024;
        let threshold = 32 * 1024 * 1024;

        checkpoint
            .save(&resume_with_bytes("u", 1, total))
            .await
            .unwrap();
        checkpoint
            .save(&resume_with_bytes("u", threshold + 1, total))
            .await
            .unwrap();
        assert_eq!(
            store
                .load(task.id)
                .await
                .unwrap()
                .resume
                .unwrap()
                .downloaded(),
            threshold + 1,
            "a large byte delta must bypass the time throttle"
        );
    }

    struct NoLockStore {
        inner: FileTaskStore,
    }

    #[async_trait]
    impl TaskStore for NoLockStore {
        async fn save(&self, task: &Task) -> Result<()> {
            self.inner.save(task).await
        }

        async fn load(&self, id: TaskId) -> Result<Task> {
            self.inner.load(id).await
        }

        async fn list(&self) -> Result<Vec<Task>> {
            self.inner.list().await
        }

        async fn delete(&self, id: TaskId) -> Result<()> {
            self.inner.delete(id).await
        }

        async fn update(&self, id: TaskId, update: crate::store::TaskUpdate) -> Result<Task> {
            self.inner.update(id, update).await
        }
    }

    #[tokio::test]
    async fn requeue_stale_skips_stores_without_run_locks() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(NoLockStore {
            inner: FileTaskStore::new(dir.path()).unwrap(),
        });
        let mut task = Task::new(
            Link::new("https://example.com/file").unwrap(),
            dir.path().to_path_buf(),
            TaskOptions::default(),
        );
        task.state = TaskState::Running;
        store.save(&task).await.unwrap();

        let router = Router::new(ParserRegistry::new(), Vec::new());
        let engine = DownloadEngine::new(Arc::new(router), store.clone(), CoreConfig::default());
        let requeued = engine.requeue_stale().await.unwrap();
        assert!(requeued.is_empty());
        assert_eq!(store.load(task.id).await.unwrap().state, TaskState::Running);
    }

    struct SingleFileParser;

    #[async_trait]
    impl LinkParser for SingleFileParser {
        fn name(&self) -> &'static str {
            "single"
        }

        fn supports(&self, _link: &Link) -> bool {
            true
        }

        async fn parse(&self, link: &Link, options: &ParseOptions) -> Result<Resource> {
            Resource::http_file(
                url::Url::parse(link.as_str()).unwrap(),
                options.request.clone(),
                None,
            )
        }
    }

    struct RecordingBackend {
        store: Arc<FileTaskStore>,
        observed: Arc<std::sync::Mutex<Option<FileState>>>,
    }

    #[async_trait]
    impl DownloadBackend for RecordingBackend {
        fn name(&self) -> &'static str {
            "recording"
        }

        fn capabilities(&self) -> crate::backend::BackendCapabilities {
            crate::backend::BackendCapabilities::default()
        }

        fn supports(&self, _resource: &Resource) -> bool {
            true
        }

        async fn download(&self, request: DownloadRequest) -> Result<DownloadOutcome> {
            let task = self.store.load(request.task_id).await?;
            *self.observed.lock().unwrap() = task.files.first().map(|file| file.state.clone());
            Err(Error::Backend("boom".to_string()))
        }
    }

    struct OptionsBackend {
        observed: Arc<std::sync::Mutex<Option<usize>>>,
    }

    #[async_trait]
    impl DownloadBackend for OptionsBackend {
        fn name(&self) -> &'static str {
            "options"
        }

        fn capabilities(&self) -> crate::backend::BackendCapabilities {
            crate::backend::BackendCapabilities::default()
        }

        fn supports(&self, _resource: &Resource) -> bool {
            true
        }

        async fn download(&self, request: DownloadRequest) -> Result<DownloadOutcome> {
            *self.observed.lock().unwrap() = Some(request.options.connections);
            Ok(DownloadOutcome::Completed(Vec::new()))
        }
    }

    #[tokio::test]
    async fn live_config_defaults_leave_task_options_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(FileTaskStore::new(dir.path()).unwrap());
        let observed = Arc::new(std::sync::Mutex::new(None));
        let router = Router::new(
            ParserRegistry::new().with(parser_arc(SingleFileParser)),
            vec![backend_arc(OptionsBackend {
                observed: observed.clone(),
            })],
        );
        let mut initial = CoreConfig::default();
        initial.download.connections = 2;
        let cell = crate::config_cell::ConfigCell::new(initial);
        let engine = DownloadEngine::new(Arc::new(router), store, CoreConfig::default())
            .with_config_cell(cell.clone());

        let task = engine
            .add(
                Link::new("https://example.com/file").unwrap(),
                dir.path().to_path_buf(),
                TaskOptions {
                    connections: Some(1),
                    ..TaskOptions::default()
                },
            )
            .await
            .unwrap();

        let mut updated = CoreConfig::default();
        updated.download.connections = 16;
        cell.store(1, updated);

        engine.run_task(task.id).await.unwrap();
        assert_eq!(
            *observed.lock().unwrap(),
            Some(1),
            "task-level connections must win over the live default"
        );

        let task = engine
            .add(
                Link::new("https://example.com/other").unwrap(),
                dir.path().to_path_buf(),
                TaskOptions::default(),
            )
            .await
            .unwrap();
        engine.run_task(task.id).await.unwrap();
        assert_eq!(*observed.lock().unwrap(), Some(16));
    }

    #[tokio::test]
    async fn file_states_track_downloading_and_failed() {
        let dir = tempfile::tempdir().unwrap();
        let observed = Arc::new(std::sync::Mutex::new(None));
        let (engine, store) = {
            let store = Arc::new(FileTaskStore::new(dir.path()).unwrap());
            let backend = Arc::new(RecordingBackend {
                store: store.clone(),
                observed: observed.clone(),
            });
            let router = Router::new(
                ParserRegistry::new().with(Arc::new(SingleFileParser)),
                vec![backend],
            );
            let engine =
                DownloadEngine::new(Arc::new(router), store.clone(), CoreConfig::default());
            (engine, store)
        };
        let task = engine
            .add(
                Link::new("https://example.com/file.bin").unwrap(),
                dir.path().to_path_buf(),
                TaskOptions::default(),
            )
            .await
            .unwrap();

        engine.run_task(task.id).await.unwrap_err();

        assert_eq!(
            *observed.lock().unwrap(),
            Some(FileState::Downloading),
            "the backend must observe Downloading while the run is active"
        );
        let task = store.load(task.id).await.unwrap();
        assert_eq!(task.state, TaskState::Failed);
        assert_eq!(task.files[0].state, FileState::Failed);
    }

    #[tokio::test]
    async fn pause_and_cancel_reset_downloading_files_to_pending() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(FileTaskStore::new(dir.path()).unwrap());
        let backend = Arc::new(RecordingBackend {
            store: store.clone(),
            observed: Arc::new(std::sync::Mutex::new(None)),
        });
        let router = Router::new(
            ParserRegistry::new().with(Arc::new(SingleFileParser)),
            vec![backend],
        );
        let engine = DownloadEngine::new(Arc::new(router), store.clone(), CoreConfig::default());
        let task = engine
            .add(
                Link::new("https://example.com/file.bin").unwrap(),
                dir.path().to_path_buf(),
                TaskOptions::default(),
            )
            .await
            .unwrap();

        store
            .update(
                task.id,
                Box::new(|task| {
                    task.state = TaskState::Running;
                    task.files[0].state = FileState::Downloading;
                    Ok(())
                }),
            )
            .await
            .unwrap();
        let paused = engine.pause(task.id).await.unwrap();
        assert_eq!(paused.files[0].state, FileState::Pending);

        store
            .update(
                task.id,
                Box::new(|task| {
                    task.state = TaskState::Running;
                    task.files[0].state = FileState::Downloading;
                    Ok(())
                }),
            )
            .await
            .unwrap();
        let cancelled = engine.cancel(task.id).await.unwrap();
        assert_eq!(cancelled.files[0].state, FileState::Pending);
    }

    struct CancellationIsolationBackend {
        slow_started: Arc<tokio::sync::Notify>,
        fast_started: Arc<tokio::sync::Notify>,
        release_fast: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl DownloadBackend for CancellationIsolationBackend {
        fn name(&self) -> &'static str {
            "cancellation-isolation"
        }

        fn capabilities(&self) -> crate::backend::BackendCapabilities {
            crate::backend::BackendCapabilities::default()
        }

        fn supports(&self, _resource: &Resource) -> bool {
            true
        }

        async fn download(&self, request: DownloadRequest) -> Result<DownloadOutcome> {
            if request.resource.name.starts_with("slow") {
                self.slow_started.notify_one();
                request.cancel.cancelled().await;
                return Err(Error::Cancelled);
            }

            self.fast_started.notify_one();
            tokio::select! {
                _ = request.cancel.cancelled() => return Err(Error::Cancelled),
                _ = self.release_fast.notified() => {}
            }
            let path = request.destination.join("fast.bin");
            let body = b"fast";
            tokio::fs::write(&path, body).await?;
            Ok(DownloadOutcome::Completed(vec![FileOutcome::new(
                path,
                "fast.bin".to_string(),
                body.len() as u64,
                None,
                false,
            )]))
        }
    }

    #[tokio::test]
    async fn pausing_one_task_does_not_cancel_another_task_sharing_the_run_token() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(FileTaskStore::new(dir.path()).unwrap());
        let slow_started = Arc::new(tokio::sync::Notify::new());
        let fast_started = Arc::new(tokio::sync::Notify::new());
        let release_fast = Arc::new(tokio::sync::Notify::new());
        let backend = Arc::new(CancellationIsolationBackend {
            slow_started: slow_started.clone(),
            fast_started: fast_started.clone(),
            release_fast: release_fast.clone(),
        });
        let router = Router::new(
            ParserRegistry::new().with(Arc::new(SingleFileParser)),
            vec![backend],
        );
        let engine = Arc::new(DownloadEngine::new(
            Arc::new(router),
            store.clone(),
            CoreConfig::default(),
        ));
        let slow = engine
            .add(
                Link::new("https://example.com/slow.bin").unwrap(),
                dir.path().to_path_buf(),
                TaskOptions::default(),
            )
            .await
            .unwrap();
        let fast = engine
            .add(
                Link::new("https://example.com/fast.bin").unwrap(),
                dir.path().to_path_buf(),
                TaskOptions::default(),
            )
            .await
            .unwrap();

        let runner = {
            let engine = Arc::clone(&engine);
            let cancel = CancellationToken::new();
            tokio::spawn(async move { engine.run_pending(2, cancel).await })
        };
        slow_started.notified().await;
        fast_started.notified().await;

        engine.pause(slow.id).await.unwrap();
        // Give the shared-token regression time to propagate to the other
        // task before releasing it.
        tokio::time::sleep(Duration::from_millis(100)).await;
        release_fast.notify_one();

        let ran = tokio::time::timeout(Duration::from_secs(10), runner)
            .await
            .expect("run_pending did not finish")
            .unwrap()
            .unwrap();
        assert_eq!(ran.len(), 2, "both tasks should finish their run");

        let fast = store.load(fast.id).await.unwrap();
        assert_eq!(
            fast.state,
            TaskState::Completed,
            "pausing another task must not cancel this task"
        );
        let slow = store.load(slow.id).await.unwrap();
        assert_eq!(slow.state, TaskState::Paused);
    }

    #[tokio::test]
    async fn run_pending_picks_up_tasks_added_after_the_first_wave() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(FileTaskStore::new(dir.path()).unwrap());
        let slow_started = Arc::new(tokio::sync::Notify::new());
        let fast_started = Arc::new(tokio::sync::Notify::new());
        let release_fast = Arc::new(tokio::sync::Notify::new());
        let backend = Arc::new(CancellationIsolationBackend {
            slow_started: slow_started.clone(),
            fast_started: fast_started.clone(),
            release_fast: release_fast.clone(),
        });
        let router = Router::new(
            ParserRegistry::new().with(Arc::new(SingleFileParser)),
            vec![backend],
        );
        let engine = Arc::new(DownloadEngine::new(
            Arc::new(router),
            store.clone(),
            CoreConfig::default(),
        ));
        let slow = engine
            .add(
                Link::new("https://example.com/slow.bin").unwrap(),
                dir.path().to_path_buf(),
                TaskOptions::default(),
            )
            .await
            .unwrap();

        let runner = {
            let engine = Arc::clone(&engine);
            let cancel = CancellationToken::new();
            tokio::spawn(async move { engine.run_pending(2, cancel).await })
        };
        slow_started.notified().await;

        let fast = engine
            .add(
                Link::new("https://example.com/fast.bin").unwrap(),
                dir.path().to_path_buf(),
                TaskOptions::default(),
            )
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), fast_started.notified())
            .await
            .expect("a task added after the first wave never started");

        engine.pause(slow.id).await.unwrap();
        release_fast.notify_one();
        let ran = tokio::time::timeout(Duration::from_secs(10), runner)
            .await
            .expect("run_pending did not finish")
            .unwrap()
            .unwrap();
        assert_eq!(ran.len(), 2);
        assert_eq!(
            store.load(fast.id).await.unwrap().state,
            TaskState::Completed
        );
    }

    struct PausingBackend {
        first: TaskResume,
        second: TaskResume,
    }

    #[async_trait]
    impl DownloadBackend for PausingBackend {
        fn name(&self) -> &'static str {
            "pausing"
        }

        fn capabilities(&self) -> crate::backend::BackendCapabilities {
            crate::backend::BackendCapabilities::default()
        }

        fn supports(&self, _resource: &Resource) -> bool {
            true
        }

        async fn download(&self, request: DownloadRequest) -> Result<DownloadOutcome> {
            request.checkpoint.save(&self.first).await?;
            // Inside the throttle interval: only a flush will persist this.
            request.checkpoint.save(&self.second).await?;
            Ok(DownloadOutcome::Paused)
        }
    }

    #[tokio::test]
    async fn paused_tasks_flush_the_latest_checkpoint() {
        let dir = tempfile::tempdir().unwrap();
        let (engine, store) = engine_with_store(dir.path());
        let mut task = Task::new(
            Link::new("https://example.com/file").unwrap(),
            dir.path().to_path_buf(),
            TaskOptions::default(),
        );
        task.state = TaskState::Running;
        store.save(&task).await.unwrap();

        let options = CoreConfig::default()
            .resolve(&task.destination, &task.options)
            .unwrap();
        let resource = Resource::http_file(
            url::Url::parse("https://example.com/file").unwrap(),
            options.request.clone(),
            None,
        )
        .unwrap();
        let request = DownloadRequest {
            task_id: task.id,
            resource,
            destination: task.destination.clone(),
            options: options.clone(),
            resume: None,
            cancel: CancellationToken::new(),
            events: EventSink::default(),
            checkpoint: Arc::new(StoreCheckpoint {
                store: store.clone(),
                task_id: task.id,
                state: tokio::sync::Mutex::new(CheckpointState::default()),
            }),
        };
        let backend = Arc::new(PausingBackend {
            first: resume_with_bytes("u", 10, 100),
            second: resume_with_bytes("u", 20, 100),
        });

        let task = engine
            .run_attempts(&request, backend, &options)
            .await
            .unwrap();
        assert_eq!(task.state, TaskState::Paused);
        assert_eq!(task.resume.unwrap().downloaded(), 20);
    }

    struct CountingBackend {
        calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait]
    impl DownloadBackend for CountingBackend {
        fn name(&self) -> &'static str {
            "counting"
        }

        fn capabilities(&self) -> crate::backend::BackendCapabilities {
            crate::backend::BackendCapabilities::default()
        }

        fn supports(&self, _resource: &Resource) -> bool {
            true
        }

        async fn download(&self, request: DownloadRequest) -> Result<DownloadOutcome> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let path = request.destination.join("file.bin");
            let body = b"wrong contents";
            tokio::fs::write(&path, body).await?;
            Ok(DownloadOutcome::Completed(vec![FileOutcome::new(
                path,
                "file.bin".to_string(),
                body.len() as u64,
                None,
                false,
            )]))
        }
    }

    async fn verification_retry_result(method: Option<&str>) -> (usize, Error) {
        let dir = tempfile::tempdir().unwrap();
        let (engine, store) = engine_with_store(dir.path());
        let expected =
            crate::checksum::Checksum::parse(&format!("sha256:{}", "0".repeat(64))).unwrap();
        let mut task = Task::new(
            Link::new("https://example.com/file.bin").unwrap(),
            dir.path().to_path_buf(),
            TaskOptions {
                checksum: Some(expected.clone()),
                ..TaskOptions::default()
            },
        );
        task.state = TaskState::Running;
        store.save(&task).await.unwrap();

        let mut options = CoreConfig::default()
            .resolve(&task.destination, &task.options)
            .unwrap();
        options.verify = VerifyMode::Require;
        options.request.method = method.map(str::to_string);
        options.checksum = Some(expected.clone());

        let resource = Resource::http_file(
            url::Url::parse("https://example.com/file.bin").unwrap(),
            options.request.clone(),
            Some(expected),
        )
        .unwrap();

        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let backend = Arc::new(CountingBackend {
            calls: calls.clone(),
        });
        let request = DownloadRequest {
            task_id: task.id,
            resource,
            destination: task.destination.clone(),
            options: options.clone(),
            resume: None,
            cancel: CancellationToken::new(),
            events: EventSink::default(),
            checkpoint: Arc::new(StoreCheckpoint {
                store: store.clone(),
                task_id: task.id,
                state: tokio::sync::Mutex::new(CheckpointState::default()),
            }),
        };

        let error = engine
            .run_attempts(&request, backend, &options)
            .await
            .unwrap_err();
        (calls.load(std::sync::atomic::Ordering::SeqCst), error)
    }

    #[tokio::test]
    async fn retries_verification_failure_once_for_plain_get() {
        let (calls, error) = verification_retry_result(None).await;
        assert_eq!(calls, 2);
        assert!(
            matches!(error, Error::Verification { .. }),
            "unexpected error: {error}"
        );
    }

    #[tokio::test]
    async fn does_not_retry_verification_failure_for_non_idempotent_request() {
        let (calls, error) = verification_retry_result(Some("POST")).await;
        assert_eq!(calls, 1);
        assert!(
            matches!(error, Error::Verification { .. }),
            "unexpected error: {error}"
        );
    }

    struct VerifiedBackend {
        body: Vec<u8>,
        checksum: crate::checksum::Checksum,
    }

    #[async_trait]
    impl DownloadBackend for VerifiedBackend {
        fn name(&self) -> &'static str {
            "verified"
        }

        fn capabilities(&self) -> crate::backend::BackendCapabilities {
            crate::backend::BackendCapabilities::default()
        }

        fn supports(&self, _resource: &Resource) -> bool {
            true
        }

        async fn download(&self, request: DownloadRequest) -> Result<DownloadOutcome> {
            let path = request.destination.join("file.bin");
            tokio::fs::write(&path, &self.body).await?;
            Ok(DownloadOutcome::Completed(vec![FileOutcome::new(
                path,
                "file.bin".to_string(),
                self.body.len() as u64,
                Some(self.checksum.clone()),
                true,
            )]))
        }
    }

    #[tokio::test]
    async fn backend_verified_outputs_are_inserted_into_the_content_cache() {
        use sha2::Digest as _;

        let dir = tempfile::tempdir().unwrap();
        let cache_dir = dir.path().join("cache");
        let body = b"verified output".to_vec();
        let checksum = crate::checksum::Checksum::parse(&format!(
            "sha256:{}",
            hex::encode(sha2::Sha256::digest(&body))
        ))
        .unwrap();

        let store = Arc::new(FileTaskStore::new(dir.path()).unwrap());
        let router = Router::new(
            ParserRegistry::new().with(parser_arc(SingleFileParser)),
            vec![backend_arc(VerifiedBackend {
                body: body.clone(),
                checksum: checksum.clone(),
            })],
        );
        let mut config = CoreConfig::default();
        config.download.content_cache = true;
        config.download.content_cache_dir = Some(cache_dir.clone());
        let engine = DownloadEngine::new(Arc::new(router), store, config);
        let task = engine
            .add(
                Link::new("https://example.com/file.bin").unwrap(),
                dir.path().to_path_buf(),
                TaskOptions::default(),
            )
            .await
            .unwrap();

        engine.run_task(task.id).await.unwrap();

        let cache = ContentCache::new(&cache_dir).unwrap();
        let cached = cache
            .lookup_verified(&checksum, body.len() as u64)
            .await
            .unwrap()
            .expect("the backend-verified output must be cached");
        assert_eq!(tokio::fs::read(cached).await.unwrap(), body);
    }
}
