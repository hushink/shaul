use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use serde_json::Error as JsonError;

#[cfg(feature = "sqlite")]
pub mod sqlite;

use crate::error::{Error, Result};
use crate::task::{Task, TaskId, TaskResume, TaskState};
use crate::util::now_ms;

/// In-place mutation applied by [`TaskStore::update`] while the task is
/// locked. Returning an error aborts the update without saving.
pub type TaskUpdate = Box<dyn for<'a> FnOnce(&'a mut Task) -> Result<()> + Send + 'static>;

/// Guard returned by [`TaskStore::try_acquire_run_lock`]. Dropping it releases
/// the cross-process lock.
pub type RunLockGuard = Box<dyn Send + Sync>;

/// Persistence interface for tasks.
///
/// Implementations must make [`TaskStore::update`] atomic with respect to
/// concurrent writers, including other processes sharing the same state
/// directory.
#[async_trait]
pub trait TaskStore: Send + Sync {
    /// Inserts or replaces the stored task.
    async fn save(&self, task: &Task) -> Result<()>;
    /// Loads a task by id, or fails with [`Error::TaskNotFound`] when absent.
    async fn load(&self, id: TaskId) -> Result<Task>;
    /// Returns all stored tasks ordered by creation time.
    async fn list(&self) -> Result<Vec<Task>>;
    /// Returns tasks in any of `states`, ordered by creation time.
    ///
    /// The default filters [`TaskStore::list`]; stores backed by a database may
    /// push the filter down.
    async fn list_by_state(&self, states: &[TaskState]) -> Result<Vec<Task>> {
        Ok(self
            .list()
            .await?
            .into_iter()
            .filter(|task| states.contains(&task.state))
            .collect())
    }
    /// Deletes a task. Deleting a task that does not exist is not an error.
    async fn delete(&self, id: TaskId) -> Result<()>;
    /// Applies `update` to the stored task under a lock and returns the saved
    /// result.
    async fn update(&self, id: TaskId, update: TaskUpdate) -> Result<Task>;

    /// Loads the resume manifest for `id`, if any. The default reads it from
    /// the task metadata; stores may keep it in a separate file.
    async fn load_resume(&self, id: TaskId) -> Result<Option<TaskResume>> {
        Ok(self.load(id).await?.resume)
    }

    /// Persists or clears the resume manifest for `id`. Stores may implement
    /// this separately so frequent checkpoints do not rewrite task metadata.
    async fn save_resume(&self, id: TaskId, resume: Option<&TaskResume>) -> Result<()> {
        let resume = resume.cloned();
        self.update(
            id,
            Box::new(move |task| {
                task.resume = resume.clone();
                Ok(())
            }),
        )
        .await?;
        Ok(())
    }

    /// Inserts `task` unless an active task with the same deduplication key
    /// already exists. Returns `(task, created)`; when `created` is false the
    /// returned task is the existing active task. Implementations should make
    /// the check-and-insert atomic with respect to concurrent writers.
    async fn insert_unique(&self, task: Task) -> Result<(Task, bool)> {
        for existing in self.list().await? {
            if existing.state.is_active() && existing.key() == task.key() {
                return Ok((existing, false));
            }
        }
        self.save(&task).await?;
        Ok((task, true))
    }

    /// Whether [`try_acquire_run_lock`](Self::try_acquire_run_lock) provides
    /// real cross-process exclusion. Stores that return `false` must not have
    /// stale `Running` tasks requeued based on the default no-op lock.
    fn supports_run_locks(&self) -> bool {
        false
    }

    /// Attempts to acquire the exclusive cross-process run lock for `id`.
    ///
    /// Returns `Ok(None)` when another live process holds the lock. The
    /// returned guard must stay alive for the duration of the run; dropping
    /// it, or process exit, releases the lock. The default implementation
    /// performs no locking, so stores that need cross-process protection
    /// should override it.
    async fn try_acquire_run_lock(&self, _id: TaskId) -> Result<Option<RunLockGuard>> {
        let guard: RunLockGuard = Box::new(());
        Ok(Some(guard))
    }
}

/// One JSON sidecar per task under a state directory. Writes are atomic
/// (temp file + rename) and serialized by a cross-process lock file.
#[derive(Clone, Debug)]
pub struct SidecarStore {
    root: PathBuf,
}

/// Preferred name for [`SidecarStore`], the JSON-file-backed [`TaskStore`].
///
/// The struct keeps its historical name until the next major release to avoid
/// a source-breaking rename; new code should use this alias.
pub type FileTaskStore = SidecarStore;

impl SidecarStore {
    /// Creates a store rooted at `root`, creating the directory if it does not
    /// exist yet. On Unix the directory is restricted to mode 0700 because
    /// sidecars can contain credentials and request bodies.
    pub fn new(root: impl Into<PathBuf>) -> Result<Self> {
        let root = root.into();
        std::fs::create_dir_all(&root)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700))?;
        }
        Ok(Self { root })
    }

    /// Returns the directory holding task sidecars and the store lock file.
    pub fn root(&self) -> &Path {
        &self.root
    }

    fn task_path(&self, id: TaskId) -> PathBuf {
        self.root.join(format!("{id}.json"))
    }

    fn lock_path(&self) -> PathBuf {
        self.root.join(".store.lock")
    }

    fn resume_path(&self, id: TaskId) -> PathBuf {
        self.root.join(format!("{id}.resume.json"))
    }

    fn resume_lock_path(&self, id: TaskId) -> PathBuf {
        self.root.join("locks").join(format!("{id}.resume.lock"))
    }

    /// Moves an unreadable sidecar (for example an old pre-2.x `kind`) into
    /// `legacy/` so it stops producing warnings on every command. The file is
    /// preserved for inspection; it is not migrated.
    fn quarantine_legacy_sidecar(&self, path: &Path) -> Result<PathBuf> {
        let legacy = self.root.join("legacy");
        std::fs::create_dir_all(&legacy)?;
        let name = path
            .file_name()
            .ok_or_else(|| Error::Other("task sidecar has no file name".to_string()))?;
        let mut target = legacy.join(name);
        if target.exists() {
            let stem = path
                .file_stem()
                .and_then(|value| value.to_str())
                .unwrap_or("task");
            target = legacy.join(format!("{stem}.{}.json", now_ms()));
        }
        std::fs::rename(path, &target)?;
        if let Some(stem) = path.file_stem().and_then(|value| value.to_str()) {
            let resume = self.root.join(format!("{stem}.resume.json"));
            if resume.exists()
                && let Some(name) = resume.file_name()
            {
                let _ = std::fs::rename(&resume, legacy.join(name));
            }
        }
        Ok(target)
    }

    fn with_lock<T>(&self, f: impl FnOnce() -> Result<T>) -> Result<T> {
        let lock = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(self.lock_path())?;
        lock.lock()?;
        let result = f();
        let _ = lock.unlock();
        result
    }

    fn save_sync(&self, task: &Task) -> Result<()> {
        self.save_resume_sync(task.id, task.resume.as_ref())?;
        let mut stored = task.clone();
        stored.resume = None;
        let path = self.task_path(task.id);
        let temp = self
            .root
            .join(format!("{}.json.{}.tmp", task.id, uuid::Uuid::new_v4()));
        let data = serde_json::to_vec_pretty(&stored)?;
        {
            let mut file = create_private_temp_file(&temp)?;
            use std::io::Write;
            file.write_all(&data)?;
            file.sync_all()?;
        }
        // `rename` replaces an existing file atomically on Unix and on Windows
        // (MoveFileEx with MOVEFILE_REPLACE_EXISTING). Deleting the destination
        // first would open a window where a crash loses the sidecar.
        if let Err(error) = std::fs::rename(&temp, &path) {
            let _ = std::fs::remove_file(&temp);
            return Err(error.into());
        }
        Ok(())
    }

    fn save_resume_sync(&self, id: TaskId, resume: Option<&TaskResume>) -> Result<()> {
        std::fs::create_dir_all(self.root.join("locks"))?;
        let lock = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(self.resume_lock_path(id))?;
        lock.lock()?;
        let result = self.write_resume_sync(id, resume);
        let _ = lock.unlock();
        result
    }

    fn write_resume_sync(&self, id: TaskId, resume: Option<&TaskResume>) -> Result<()> {
        let path = self.resume_path(id);
        let Some(resume) = resume else {
            return match std::fs::remove_file(&path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error.into()),
            };
        };
        let temp = self
            .root
            .join(format!("{}.resume.json.{}.tmp", id, uuid::Uuid::new_v4()));
        let data = serde_json::to_vec(resume)?;
        {
            let mut file = create_private_temp_file(&temp)?;
            use std::io::Write;
            file.write_all(&data)?;
            file.sync_all()?;
        }
        if let Err(error) = std::fs::rename(&temp, &path) {
            let _ = std::fs::remove_file(&temp);
            return Err(error.into());
        }
        Ok(())
    }

    fn load_resume_sync(&self, id: TaskId) -> Result<Option<TaskResume>> {
        let path = self.resume_path(id);
        match std::fs::read(&path) {
            Ok(data) => Ok(Some(serde_json::from_slice(&data)?)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    fn load_sync(&self, id: TaskId) -> Result<Task> {
        let path = self.task_path(id);
        let data = std::fs::read(&path).map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                Error::TaskNotFound(id.to_string())
            } else {
                Error::Io(error)
            }
        })?;
        let mut task: Task = serde_json::from_slice(&data)?;
        if let Some(resume) = self.load_resume_sync(id)? {
            task.resume = Some(resume);
        }
        task.refresh_from_resume();
        Ok(task)
    }

    fn list_sync(&self) -> Result<Vec<Task>> {
        let mut tasks = Vec::new();
        for entry in std::fs::read_dir(&self.root)? {
            let entry = entry?;
            let path = entry.path();
            if path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with(".resume.json"))
            {
                continue;
            }
            if path.extension().and_then(|value| value.to_str()) != Some("json") {
                continue;
            }
            match std::fs::read(&path)
                .map_err(Error::Io)
                .and_then(|data| serde_json::from_slice::<Task>(&data).map_err(Error::Json))
            {
                Ok(mut task) => {
                    if let Ok(Some(resume)) = self.load_resume_sync(task.id) {
                        task.resume = Some(resume);
                    }
                    task.refresh_from_resume();
                    tasks.push(task);
                }
                Err(Error::Json(_)) => match self.quarantine_legacy_sidecar(&path) {
                    Ok(target) => tracing::warn!(
                        path = %path.display(),
                        moved_to = %target.display(),
                        "moved unreadable legacy task sidecar; re-add the task if needed"
                    ),
                    Err(move_error) => tracing::warn!(
                        path = %path.display(),
                        error = %move_error,
                        "skipping unreadable task sidecar"
                    ),
                },
                Err(error) => {
                    tracing::warn!(path = %path.display(), %error, "skipping unreadable task sidecar");
                }
            }
        }
        tasks.sort_by_key(|task| task.created_at_ms);
        Ok(tasks)
    }

    fn update_sync(&self, id: TaskId, update: TaskUpdate) -> Result<Task> {
        self.with_lock(|| {
            let mut task = self.load_sync(id)?;
            update(&mut task)?;
            task.updated_at_ms = now_ms();
            self.save_sync(&task)?;
            Ok(task)
        })
    }

    fn delete_sync(&self, id: TaskId) -> Result<()> {
        self.with_lock(|| {
            self.save_resume_sync(id, None)?;
            let path = self.task_path(id);
            match std::fs::remove_file(&path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(Error::Io(error)),
            }
        })
    }

    fn insert_unique_sync(&self, task: Task) -> Result<(Task, bool)> {
        self.with_lock(|| {
            for existing in self.list_sync()? {
                if existing.state.is_active() && existing.key() == task.key() {
                    return Ok((existing, false));
                }
            }
            self.save_sync(&task)?;
            Ok((task, true))
        })
    }

    fn try_acquire_run_lock_sync(&self, id: TaskId) -> Result<Option<RunLockGuard>> {
        try_acquire_file_run_lock(&self.root, id)
    }
}

/// Cross-process run lock shared by every store that keeps its state under a
/// directory. The lock file lives in `<root>/locks/<id>.lock` so switching
/// between the file and SQLite stores preserves exclusion.
fn try_acquire_file_run_lock(root: &Path, id: TaskId) -> Result<Option<RunLockGuard>> {
    let dir = root.join("locks");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{id}.lock"));
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&path)?;
    match file.try_lock() {
        Ok(()) => {
            let guard: RunLockGuard = Box::new(RunLock { _file: file });
            Ok(Some(guard))
        }
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(error)) => Err(Error::Io(error)),
    }
}

struct RunLock {
    _file: File,
}

#[async_trait]
impl TaskStore for SidecarStore {
    async fn save(&self, task: &Task) -> Result<()> {
        let store = self.clone();
        let task = task.clone();
        tokio::task::spawn_blocking(move || store.with_lock(|| store.save_sync(&task)))
            .await
            .map_err(|error| Error::Other(format!("store task failed: {error}")))?
    }

    async fn load(&self, id: TaskId) -> Result<Task> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || store.load_sync(id))
            .await
            .map_err(|error| Error::Other(format!("store task failed: {error}")))?
    }

    async fn list(&self) -> Result<Vec<Task>> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || store.list_sync())
            .await
            .map_err(|error| Error::Other(format!("store task failed: {error}")))?
    }

    async fn delete(&self, id: TaskId) -> Result<()> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || store.delete_sync(id))
            .await
            .map_err(|error| Error::Other(format!("store task failed: {error}")))?
    }

    async fn update(&self, id: TaskId, update: TaskUpdate) -> Result<Task> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || store.update_sync(id, update))
            .await
            .map_err(|error| Error::Other(format!("store task failed: {error}")))?
    }

    async fn load_resume(&self, id: TaskId) -> Result<Option<TaskResume>> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || store.load_resume_sync(id))
            .await
            .map_err(|error| Error::Other(format!("store task failed: {error}")))?
    }

    async fn save_resume(&self, id: TaskId, resume: Option<&TaskResume>) -> Result<()> {
        let store = self.clone();
        let resume = resume.cloned();
        tokio::task::spawn_blocking(move || store.save_resume_sync(id, resume.as_ref()))
            .await
            .map_err(|error| Error::Other(format!("store task failed: {error}")))?
    }

    async fn insert_unique(&self, task: Task) -> Result<(Task, bool)> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || store.insert_unique_sync(task))
            .await
            .map_err(|error| Error::Other(format!("store task failed: {error}")))?
    }

    fn supports_run_locks(&self) -> bool {
        true
    }

    async fn try_acquire_run_lock(&self, id: TaskId) -> Result<Option<RunLockGuard>> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || store.try_acquire_run_lock_sync(id))
            .await
            .map_err(|error| Error::Other(format!("store task failed: {error}")))?
    }
}

/// Creates a new temporary sidecar file that only the current user can read on
/// Unix. `create_new` also prevents two writers from sharing a temp path.
fn create_private_temp_file(path: &Path) -> Result<File> {
    let mut options = OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    Ok(options.open(path)?)
}

#[allow(dead_code)]
fn _assert_json_error(_: JsonError) {}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::header::RequestOptions;
    use crate::link::Link;
    use crate::resource::{Resource, ResourceKind};
    use crate::task::{Task, TaskOptions, TaskState};

    #[test]
    fn temporary_sidecars_are_created_exclusively() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("task.json.tmp");
        let _file = create_private_temp_file(&path).unwrap();
        assert!(create_private_temp_file(&path).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn temporary_sidecars_are_created_private() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("task.json.tmp");
        let _file = create_private_temp_file(&path).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[tokio::test]
    async fn resume_is_stored_in_a_separate_file() {
        let dir = tempfile::tempdir().unwrap();
        let store = SidecarStore::new(dir.path()).unwrap();
        let mut task = Task::new(
            Link::new("https://example.com/file").unwrap(),
            dir.path().to_path_buf(),
            TaskOptions::default(),
        );
        task.resume = Some(crate::task::TaskResume::default());
        store.save(&task).await.unwrap();

        let resume_path = dir.path().join(format!("{}.resume.json", task.id));
        assert!(resume_path.exists(), "separate resume file was not written");
        let raw: serde_json::Value = serde_json::from_slice(
            &std::fs::read(dir.path().join(format!("{}.json", task.id))).unwrap(),
        )
        .unwrap();
        assert!(
            raw.get("resume").is_none_or(serde_json::Value::is_null),
            "task metadata must not inline the resume manifest"
        );
        assert!(store.load(task.id).await.unwrap().resume.is_some());
    }

    #[tokio::test]
    async fn quarantines_unreadable_legacy_task_sidecars() {
        let dir = tempfile::tempdir().unwrap();
        let store = SidecarStore::new(dir.path()).unwrap();
        let mut task = Task::new(
            Link::new("hf://org/repo").unwrap(),
            dir.path().to_path_buf(),
            TaskOptions::default(),
        );
        task.set_resource(Resource {
            kind: ResourceKind::Custom {
                protocol: "hub".to_string(),
            },
            name: "repo".to_string(),
            files: Vec::new(),
            request: RequestOptions::default(),
            checksum: None,
            revision: None,
            metadata: BTreeMap::new(),
        });
        store.save(&task).await.unwrap();

        // Simulate a sidecar written before ResourceKind was unified.
        let path = dir.path().join(format!("{}.json", task.id));
        let mut value: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        value["resource"]["kind"] = serde_json::json!({"type": "hub"});
        std::fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();

        let tasks = store.list().await.unwrap();
        assert!(tasks.is_empty());
        assert!(!path.exists());
        assert!(
            dir.path()
                .join("legacy")
                .join(format!("{}.json", task.id))
                .exists()
        );
    }

    #[tokio::test]
    async fn resume_checkpoints_do_not_rewrite_task_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let store = SidecarStore::new(dir.path()).unwrap();
        let task = Task::new(
            Link::new("https://example.com/file").unwrap(),
            dir.path().to_path_buf(),
            TaskOptions::default(),
        );
        store.save(&task).await.unwrap();
        let metadata_before = std::fs::read(dir.path().join(format!("{}.json", task.id))).unwrap();

        store
            .save_resume(task.id, Some(&crate::task::TaskResume::default()))
            .await
            .unwrap();

        let metadata_after = std::fs::read(dir.path().join(format!("{}.json", task.id))).unwrap();
        assert_eq!(metadata_before, metadata_after);
        assert!(store.load(task.id).await.unwrap().resume.is_some());
    }

    #[tokio::test]
    async fn clearing_a_resume_removes_the_separate_file() {
        let dir = tempfile::tempdir().unwrap();
        let store = SidecarStore::new(dir.path()).unwrap();
        let task = Task::new(
            Link::new("https://example.com/file").unwrap(),
            dir.path().to_path_buf(),
            TaskOptions::default(),
        );
        store.save(&task).await.unwrap();
        store
            .save_resume(task.id, Some(&crate::task::TaskResume::default()))
            .await
            .unwrap();
        let resume_path = dir.path().join(format!("{}.resume.json", task.id));
        assert!(resume_path.exists());

        store.save_resume(task.id, None).await.unwrap();
        assert!(!resume_path.exists());
        assert!(store.load(task.id).await.unwrap().resume.is_none());
    }

    #[tokio::test]
    async fn legacy_inline_resume_is_migrated_on_save() {
        let dir = tempfile::tempdir().unwrap();
        let store = SidecarStore::new(dir.path()).unwrap();
        let mut task = Task::new(
            Link::new("https://example.com/file").unwrap(),
            dir.path().to_path_buf(),
            TaskOptions::default(),
        );
        task.resume = Some(crate::task::TaskResume::default());
        std::fs::write(
            dir.path().join(format!("{}.json", task.id)),
            serde_json::to_vec(&task).unwrap(),
        )
        .unwrap();

        let loaded = store.load(task.id).await.unwrap();
        assert!(loaded.resume.is_some());
        store.save(&loaded).await.unwrap();

        assert!(dir.path().join(format!("{}.resume.json", task.id)).exists());
        let raw: serde_json::Value = serde_json::from_slice(
            &std::fs::read(dir.path().join(format!("{}.json", task.id))).unwrap(),
        )
        .unwrap();
        assert!(raw.get("resume").is_none_or(serde_json::Value::is_null));
    }

    #[test]
    fn sidecar_store_supports_run_locks() {
        let dir = tempfile::tempdir().unwrap();
        let store = SidecarStore::new(dir.path()).unwrap();
        assert!(store.supports_run_locks());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn state_directory_and_sidecars_are_private() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("state");
        let store = SidecarStore::new(&root).unwrap();
        let mode = std::fs::metadata(&root).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);

        let task = Task::new(
            Link::new("https://example.com/file").unwrap(),
            dir.path().to_path_buf(),
            TaskOptions::default(),
        );
        store.save(&task).await.unwrap();
        let path = root.join(format!("{}.json", task.id));
        let mode = std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[tokio::test]
    async fn saves_loads_and_updates() {
        let dir = tempfile::tempdir().unwrap();
        let store = SidecarStore::new(dir.path()).unwrap();
        let task = Task::new(
            Link::new("https://example.com/file").unwrap(),
            dir.path().to_path_buf(),
            TaskOptions::default(),
        );
        store.save(&task).await.unwrap();
        let loaded = store.load(task.id).await.unwrap();
        assert_eq!(loaded.link.as_str(), "https://example.com/file");

        let updated = store
            .update(
                task.id,
                Box::new(|task| {
                    task.state = TaskState::Paused;
                    Ok(())
                }),
            )
            .await
            .unwrap();
        assert_eq!(updated.state, TaskState::Paused);
        assert_eq!(store.list().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_stale_temp_file_does_not_block_saving() {
        let dir = tempfile::tempdir().unwrap();
        let store = SidecarStore::new(dir.path()).unwrap();
        let task = Task::new(
            Link::new("https://example.com/file").unwrap(),
            dir.path().to_path_buf(),
            TaskOptions::default(),
        );
        std::fs::write(dir.path().join(format!("{}.json.tmp", task.id)), b"stale").unwrap();

        store.save(&task).await.unwrap();
        assert_eq!(store.load(task.id).await.unwrap().id, task.id);
    }

    #[tokio::test]
    async fn overwriting_a_sidecar_leaves_no_temp_files() {
        let dir = tempfile::tempdir().unwrap();
        let store = SidecarStore::new(dir.path()).unwrap();
        let mut task = Task::new(
            Link::new("https://example.com/file").unwrap(),
            dir.path().to_path_buf(),
            TaskOptions::default(),
        );
        store.save(&task).await.unwrap();
        task.state = TaskState::Paused;
        store.save(&task).await.unwrap();

        let leftovers: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
            .filter(|name| name.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "leftover temp files: {leftovers:?}");
        assert_eq!(store.load(task.id).await.unwrap().state, TaskState::Paused);
    }

    #[tokio::test]
    async fn unique_insert_returns_an_active_duplicate() {
        let dir = tempfile::tempdir().unwrap();
        let store = SidecarStore::new(dir.path()).unwrap();
        let first = Task::new(
            Link::new("https://example.com/file").unwrap(),
            dir.path().to_path_buf(),
            TaskOptions::default(),
        );
        store.save(&first).await.unwrap();

        let second = Task::new(
            Link::new("https://example.com/file").unwrap(),
            dir.path().to_path_buf(),
            TaskOptions::default(),
        );
        let (returned, created) = store.insert_unique(second.clone()).await.unwrap();
        assert!(!created);
        assert_eq!(returned.id, first.id);
        assert_eq!(store.list().await.unwrap().len(), 1);

        let mut completed = first;
        completed.state = TaskState::Completed;
        store.save(&completed).await.unwrap();
        let (returned, created) = store.insert_unique(second.clone()).await.unwrap();
        assert!(created);
        assert_eq!(returned.id, second.id);
        assert_eq!(store.list().await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn listing_skips_corrupt_sidecars() {
        let dir = tempfile::tempdir().unwrap();
        let store = SidecarStore::new(dir.path()).unwrap();
        let task = Task::new(
            Link::new("https://example.com/file").unwrap(),
            dir.path().to_path_buf(),
            TaskOptions::default(),
        );
        store.save(&task).await.unwrap();
        std::fs::write(dir.path().join("corrupt.json"), b"{not valid json").unwrap();

        let tasks = store.list().await.unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].id, task.id);
    }
}
