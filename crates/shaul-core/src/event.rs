use std::collections::HashMap;
use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use tokio::sync::{Notify, broadcast};

use crate::checksum::Checksum;
use crate::task::{TaskId, TaskState};
use crate::telemetry::{NoopTelemetry, Telemetry, metrics};
use crate::util::now_ms;

/// A structured progress event. The CLI consumes the same stream for both
/// human-readable progress bars and `--json` output.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DownloadEvent {
    /// Creation time in milliseconds since the UNIX epoch.
    pub timestamp_ms: u64,
    /// What happened; flattened into the serialized object under the `event`
    /// tag.
    #[serde(flatten)]
    pub kind: EventKind,
}

impl DownloadEvent {
    /// Create an event of `kind` stamped with the current time.
    pub fn new(kind: EventKind) -> Self {
        Self {
            timestamp_ms: now_ms(),
            kind,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
#[non_exhaustive]
/// Everything that can happen to a task between creation and completion.
///
/// Serialized with an `event` tag in `snake_case`; consumers should tolerate
/// unknown variants because the enum is non-exhaustive.
pub enum EventKind {
    /// A task was registered and persisted, before any transfer starts.
    TaskAdded {
        /// Task that was added.
        task_id: TaskId,
        /// Task's link, rendered as a string.
        link: String,
    },
    /// A task began running in a worker.
    TaskStarted {
        /// Task that started.
        task_id: TaskId,
        /// Task's link, rendered as a string.
        link: String,
    },
    /// A task was explicitly moved to another state, such as being requeued.
    TaskStateChanged {
        /// Task whose state changed.
        task_id: TaskId,
        /// New state of the task.
        state: TaskState,
    },
    /// A file started transferring, or was found already complete.
    FileStarted {
        /// Task the file belongs to.
        task_id: TaskId,
        /// Destination-relative path of the file, using `/` separators.
        file: String,
        /// Expected size in bytes, when known.
        total_bytes: Option<u64>,
    },
    /// Byte-level progress for one file.
    Progress {
        /// Task the file belongs to.
        task_id: TaskId,
        /// Destination-relative path of the file, using `/` separators.
        file: String,
        /// Bytes transferred so far, including resumed data.
        downloaded_bytes: u64,
        /// Expected size in bytes, when known.
        total_bytes: Option<u64>,
    },
    /// A file finished downloading and passed the engine's finalizers.
    FileCompleted {
        /// Task the file belongs to.
        task_id: TaskId,
        /// Destination-relative path of the file, using `/` separators.
        file: String,
        /// Final location of the file on disk.
        path: PathBuf,
        /// Final size in bytes.
        size: u64,
        /// Whether the content was verified, including BitTorrent piece
        /// verification.
        checksum_verified: bool,
    },
    /// Checksum verification began for one file.
    VerificationStarted {
        /// Task the file belongs to.
        task_id: TaskId,
        /// Destination-relative path of the file, using `/` separators.
        file: String,
        /// Checksum algorithm name, such as `sha256`.
        algorithm: String,
        /// Expected digest as lowercase hex.
        expected: String,
    },
    /// Checksum verification finished for one file.
    VerificationCompleted {
        /// Task the file belongs to.
        task_id: TaskId,
        /// Destination-relative path of the file, using `/` separators.
        file: String,
        /// Whether the computed digest matched the expected one.
        ok: bool,
        /// Computed digest as lowercase hex.
        actual: String,
    },
    /// Extraction of an archive began.
    ExtractionStarted {
        /// Task the archive belongs to.
        task_id: TaskId,
        /// Destination-relative path of the archive, using `/` separators.
        file: String,
        /// Directory the archive is extracted into.
        target: PathBuf,
    },
    /// Extraction of an archive finished.
    ExtractionCompleted {
        /// Task the archive belongs to.
        task_id: TaskId,
        /// Destination-relative path of the archive, using `/` separators.
        file: String,
        /// Directory the archive was extracted into.
        target: PathBuf,
        /// Number of files written by the extraction.
        files_extracted: u64,
    },
    /// A non-fatal problem that did not abort the download.
    Warning {
        /// Task the warning relates to, when it is tied to one.
        task_id: Option<TaskId>,
        /// Human-readable warning text.
        message: String,
    },
    /// The task completed successfully after all finalizers ran.
    TaskCompleted {
        /// Task that completed.
        task_id: TaskId,
        /// Number of files in the task.
        files: usize,
        /// Total size of those files in bytes.
        bytes: u64,
    },
    /// The task failed and will not continue on its own.
    TaskFailed {
        /// Task that failed.
        task_id: TaskId,
        /// Final error message.
        error: String,
    },
    /// The task was paused and can be resumed later.
    TaskPaused {
        /// Task that was paused.
        task_id: TaskId,
    },
    /// The task was cancelled and will not be resumed.
    TaskCancelled {
        /// Task that was cancelled.
        task_id: TaskId,
    },
    // New variants must be appended so existing enum discriminants stay
    // stable for callers that cast `EventKind` values.
    /// A transfer attempt failed and the backend will retry it.
    Retry {
        /// Task being retried.
        task_id: TaskId,
        /// Destination-relative path of the file, using `/` separators.
        file: String,
        /// One-based retry attempt number.
        attempt: u32,
        /// Why the previous attempt failed.
        error: String,
    },
    /// The runtime rebuilt its backends with a new configuration.
    ConfigReloaded {
        /// Monotonic generation of the applied configuration.
        generation: u64,
    },
}

/// Live per-task controls shared by the engine, its handles and backends.
///
/// The engine registers one control per running task. A
/// [`TaskHandle`](crate::TaskHandle) updates it while the task runs; backends
/// read it when scheduling requests or throttling bytes.
pub struct TaskControl {
    connections: AtomicUsize,
    rate_limit: Arc<AtomicU64>,
    changed: Notify,
}

impl TaskControl {
    /// Creates a control with the resolved task values.
    pub fn new(connections: usize, rate_limit: u64) -> Self {
        Self {
            connections: AtomicUsize::new(connections.max(1)),
            rate_limit: Arc::new(AtomicU64::new(rate_limit)),
            changed: Notify::new(),
        }
    }

    /// Current connection limit (at least one).
    pub fn connections(&self) -> usize {
        self.connections.load(Ordering::SeqCst).max(1)
    }

    /// Updates the connection limit. HTTP workers apply it between claims;
    /// raising it above the worker pool size created at start takes effect on
    /// the next run.
    pub fn set_connections(&self, connections: usize) {
        self.connections.store(connections.max(1), Ordering::SeqCst);
        self.changed.notify_waiters();
    }

    /// Current per-task rate limit in bytes per second; `0` means unlimited.
    pub fn rate_limit(&self) -> u64 {
        self.rate_limit.load(Ordering::SeqCst)
    }

    /// Updates the per-task rate limit; `0` removes it.
    pub fn set_rate_limit(&self, bytes_per_second: u64) {
        self.rate_limit.store(bytes_per_second, Ordering::SeqCst);
        self.changed.notify_waiters();
    }

    /// Shared atomic for a dynamic [`RateLimiter`](crate::rate::RateLimiter).
    pub fn rate_limit_shared(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.rate_limit)
    }

    /// Waits until a connection or rate-limit change is published.
    pub async fn wait_for_change(&self) {
        self.changed.notified().await;
    }
}

/// Cloneable handle used to broadcast [`DownloadEvent`]s to subscribers.
///
/// Clones share the same broadcast channel. Delivery is best effort: emitting
/// with no subscribers is a no-op, and a receiver that falls behind may miss
/// some events.
pub struct EventSink {
    sender: broadcast::Sender<DownloadEvent>,
    // `Arc<dyn Telemetry>` is not `UnwindSafe` because the trait has no
    // unwind-safety bound. The sink never observes telemetry while unwinding;
    // asserting that here keeps `EventSink` and `FinalizeContext` unwind-safe
    // for existing callers without narrowing `Telemetry`.
    telemetry: AssertUnwindSafe<Arc<dyn Telemetry>>,
    controls: Arc<Mutex<HashMap<TaskId, Arc<TaskControl>>>>,
}

impl Clone for EventSink {
    fn clone(&self) -> Self {
        Self {
            sender: self.sender.clone(),
            telemetry: AssertUnwindSafe(Arc::clone(&self.telemetry.0)),
            controls: Arc::clone(&self.controls),
        }
    }
}

impl EventSink {
    /// Create a sink and its first receiver. The broadcast buffer holds at
    /// least 16 events even when `capacity` is smaller.
    pub fn channel(capacity: usize) -> (Self, broadcast::Receiver<DownloadEvent>) {
        let (sender, receiver) = broadcast::channel(capacity.max(16));
        (
            Self {
                sender,
                telemetry: AssertUnwindSafe(Arc::new(NoopTelemetry)),
                controls: Arc::new(Mutex::new(HashMap::new())),
            },
            receiver,
        )
    }

    /// Registers the live control for a task. Registering again replaces it.
    pub fn register_control(&self, task_id: TaskId, control: Arc<TaskControl>) {
        self.controls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(task_id, control);
    }

    /// Removes the live control for a task, if any.
    pub fn unregister_control(&self, task_id: TaskId) {
        self.controls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&task_id);
    }

    /// Returns the live control registered for a task.
    pub fn control(&self, task_id: TaskId) -> Option<Arc<TaskControl>> {
        self.controls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&task_id)
            .cloned()
    }

    /// Attach a telemetry sink used for events that also carry a count, such
    /// as [`EventKind::Retry`].
    pub fn with_telemetry(mut self, telemetry: Arc<dyn Telemetry>) -> Self {
        self.telemetry = AssertUnwindSafe(telemetry);
        self
    }

    /// Replace the telemetry sink on an existing handle.
    pub fn set_telemetry(&mut self, telemetry: Arc<dyn Telemetry>) {
        self.telemetry = AssertUnwindSafe(telemetry);
    }

    /// Broadcast a new event stamped with the current time.
    pub fn emit(&self, kind: EventKind) {
        if matches!(&kind, EventKind::Retry { .. }) {
            self.telemetry.0.counter(metrics::RETRIES, 1, &[]);
        }
        let _ = self.sender.send(DownloadEvent::new(kind));
    }

    /// Returns the telemetry sink attached to this event stream.
    pub fn telemetry(&self) -> &Arc<dyn Telemetry> {
        &self.telemetry.0
    }

    /// Open another receiver; only events emitted after this call are seen.
    pub fn subscribe(&self) -> broadcast::Receiver<DownloadEvent> {
        self.sender.subscribe()
    }
}

impl Default for EventSink {
    fn default() -> Self {
        Self::channel(1024).0
    }
}

#[allow(dead_code)]
fn _assert_checksum_serializable(_: &Checksum) {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct RetryCounter(Arc<AtomicUsize>);

    impl Telemetry for RetryCounter {
        fn counter(&self, name: &str, value: u64, _labels: &[(&str, &str)]) {
            if name == metrics::RETRIES {
                self.0.fetch_add(value as usize, Ordering::SeqCst);
            }
        }
    }

    #[test]
    fn event_sink_remains_unwind_safe() {
        fn assert_unwind_safe<T: std::panic::UnwindSafe + std::panic::RefUnwindSafe>() {}
        assert_unwind_safe::<EventSink>();
        assert_unwind_safe::<crate::finalizer::FinalizeContext<'static>>();
    }

    #[test]
    fn task_control_updates_values() {
        let control = TaskControl::new(2, 0);
        assert_eq!(control.connections(), 2);
        control.set_connections(5);
        assert_eq!(control.connections(), 5);
        control.set_connections(0);
        assert_eq!(control.connections(), 1);
        assert_eq!(control.rate_limit(), 0);
        control.set_rate_limit(1024);
        assert_eq!(control.rate_limit(), 1024);
    }

    #[test]
    fn event_sink_registers_controls_per_task() {
        let (sink, _receiver) = EventSink::channel(16);
        let id = TaskId::nil();
        let control = Arc::new(TaskControl::new(3, 0));
        assert!(sink.control(id).is_none());
        sink.register_control(id, control.clone());
        assert!(Arc::ptr_eq(&sink.control(id).unwrap(), &control));
        sink.unregister_control(id);
        assert!(sink.control(id).is_none());
    }

    #[test]
    fn retry_events_increment_the_retry_metric() {
        let (mut sink, _receiver) = EventSink::channel(16);
        let count = Arc::new(AtomicUsize::new(0));
        sink.set_telemetry(Arc::new(RetryCounter(count.clone())));
        sink.emit(EventKind::Retry {
            task_id: uuid::Uuid::new_v4(),
            file: "file.bin".to_string(),
            attempt: 1,
            error: "temporary".to_string(),
        });
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }
}
