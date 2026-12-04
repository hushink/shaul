//! SQLite-backed [`TaskStore`](crate::store::TaskStore).

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use uuid::Uuid;

use crate::error::{Error, Result};
use crate::store::{RunLockGuard, TaskStore, TaskUpdate};
use crate::task::{Task, TaskId, TaskResume, TaskState};
use crate::util::now_ms;

/// SQLite-backed task store.
///
/// Tasks and their resume manifests are kept in one database
/// (`<state_dir>/tasks.sqlite3`) with the resume manifest in a separate table,
/// mirroring [`SidecarStore`](crate::store::SidecarStore) so frequent
/// checkpoints do not rewrite task metadata. The connection runs in WAL mode
/// with a busy timeout so several processes can share the same state
/// directory; cross-process run locks use the same `locks/<id>.lock` files as
/// the file store.
#[derive(Clone)]
pub struct SqliteTaskStore {
    root: PathBuf,
    database: PathBuf,
    connection: Arc<Mutex<Connection>>,
}

impl std::fmt::Debug for SqliteTaskStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SqliteTaskStore")
            .field("root", &self.root)
            .field("database", &self.database)
            .finish_non_exhaustive()
    }
}

impl SqliteTaskStore {
    /// Opens (or creates) the database under `root`, creating the directory if
    /// needed. On Unix the state directory is restricted to mode 0700 because
    /// task metadata can contain credentials.
    pub fn open(root: impl Into<PathBuf>) -> Result<Self> {
        let root = root.into();
        std::fs::create_dir_all(&root)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700))?;
        }
        let database = root.join("tasks.sqlite3");
        // Create the database file first so its permissions are in place
        // before SQLite enables WAL; the -wal and -shm files inherit them.
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&database)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&database, std::fs::Permissions::from_mode(0o600))?;
        }
        let connection = Connection::open(&database).map_err(db_error)?;
        connection
            .busy_timeout(Duration::from_secs(5))
            .map_err(db_error)?;
        connection
            .query_row("PRAGMA journal_mode=WAL", [], |row| row.get::<_, String>(0))
            .map_err(db_error)?;
        connection
            .pragma_update(None, "synchronous", "NORMAL")
            .map_err(db_error)?;
        connection
            .pragma_update(None, "foreign_keys", "ON")
            .map_err(db_error)?;
        connection
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS tasks (
                    id TEXT PRIMARY KEY NOT NULL,
                    created_at_ms INTEGER NOT NULL,
                    updated_at_ms INTEGER NOT NULL,
                    state TEXT NOT NULL,
                    dedup_key TEXT NOT NULL,
                    data TEXT NOT NULL
                );
                CREATE INDEX IF NOT EXISTS tasks_dedup_key ON tasks(dedup_key);
                CREATE TABLE IF NOT EXISTS resumes (
                    task_id TEXT PRIMARY KEY NOT NULL
                        REFERENCES tasks(id) ON DELETE CASCADE,
                    data TEXT NOT NULL
                );
                PRAGMA user_version = 1;",
            )
            .map_err(db_error)?;
        Ok(Self {
            root,
            database,
            connection: Arc::new(Mutex::new(connection)),
        })
    }

    /// Path of the SQLite database file.
    pub fn database_path(&self) -> &Path {
        &self.database
    }

    /// Runs `f` on the blocking pool with the connection locked.
    async fn run<T, F>(&self, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    {
        let connection = Arc::clone(&self.connection);
        tokio::task::spawn_blocking(move || {
            let mut guard = connection
                .lock()
                .map_err(|_| Error::Other("sqlite store lock poisoned".to_string()))?;
            f(&mut guard)
        })
        .await
        .map_err(|error| Error::Other(format!("store task failed: {error}")))?
    }

    #[cfg(test)]
    fn raw_task_json(&self, id: TaskId) -> Option<serde_json::Value> {
        let guard = self.connection.lock().unwrap();
        let data: Option<String> = guard
            .query_row(
                "SELECT data FROM tasks WHERE id = ?1",
                [id.to_string()],
                |row| row.get(0),
            )
            .optional()
            .unwrap();
        data.map(|data| serde_json::from_str(&data).unwrap())
    }

    fn try_acquire_run_lock_sync(&self, id: TaskId) -> Result<Option<RunLockGuard>> {
        super::try_acquire_file_run_lock(&self.root, id)
    }
}

#[async_trait]
impl TaskStore for SqliteTaskStore {
    async fn save(&self, task: &Task) -> Result<()> {
        let task = task.clone();
        self.run(move |connection| {
            let transaction = connection.transaction().map_err(db_error)?;
            save_task(&transaction, &task)?;
            transaction.commit().map_err(db_error)?;
            Ok(())
        })
        .await
    }

    async fn load(&self, id: TaskId) -> Result<Task> {
        self.run(move |connection| load_task(connection, id)).await
    }

    async fn list(&self) -> Result<Vec<Task>> {
        self.run(|connection| {
            let mut statement = connection
                .prepare("SELECT id, data FROM tasks ORDER BY created_at_ms, id")
                .map_err(db_error)?;
            let rows = statement
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(db_error)?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(db_error)?;
            drop(statement);
            attach_resumes(connection, rows)
        })
        .await
    }

    async fn list_by_state(&self, states: &[TaskState]) -> Result<Vec<Task>> {
        let states: Vec<String> = states
            .iter()
            .map(|state| state_name(state).to_string())
            .collect();
        self.run(move |connection| {
            if states.is_empty() {
                return Ok(Vec::new());
            }
            let placeholders = std::iter::repeat_n("?", states.len())
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                "SELECT id, data FROM tasks WHERE state IN ({placeholders}) \
                 ORDER BY created_at_ms, id"
            );
            let mut statement = connection.prepare(&sql).map_err(db_error)?;
            let rows = statement
                .query_map(rusqlite::params_from_iter(states.iter()), |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(db_error)?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(db_error)?;
            drop(statement);
            attach_resumes(connection, rows)
        })
        .await
    }

    async fn delete(&self, id: TaskId) -> Result<()> {
        self.run(move |connection| {
            let transaction = connection.transaction().map_err(db_error)?;
            transaction
                .execute("DELETE FROM tasks WHERE id = ?1", params![id.to_string()])
                .map_err(db_error)?;
            transaction.commit().map_err(db_error)?;
            Ok(())
        })
        .await
    }

    async fn update(&self, id: TaskId, update: TaskUpdate) -> Result<Task> {
        self.run(move |connection| {
            let transaction = connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(db_error)?;
            let mut task = load_task(&transaction, id)?;
            update(&mut task)?;
            task.updated_at_ms = now_ms();
            save_task(&transaction, &task)?;
            transaction.commit().map_err(db_error)?;
            Ok(task)
        })
        .await
    }

    async fn load_resume(&self, id: TaskId) -> Result<Option<TaskResume>> {
        self.run(move |connection| load_resume_row(connection, &id.to_string()))
            .await
    }

    async fn save_resume(&self, id: TaskId, resume: Option<&TaskResume>) -> Result<()> {
        let resume = resume.cloned();
        self.run(move |connection| {
            let id = id.to_string();
            match resume {
                Some(resume) => {
                    let data = serde_json::to_string(&resume)?;
                    connection
                        .execute(
                            "INSERT INTO resumes (task_id, data) VALUES (?1, ?2)
                             ON CONFLICT(task_id) DO UPDATE SET data = excluded.data",
                            params![id, data],
                        )
                        .map_err(db_error)?;
                }
                None => {
                    connection
                        .execute("DELETE FROM resumes WHERE task_id = ?1", params![id])
                        .map_err(db_error)?;
                }
            }
            Ok(())
        })
        .await
    }

    async fn insert_unique(&self, task: Task) -> Result<(Task, bool)> {
        self.run(move |connection| {
            let transaction = connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(db_error)?;
            let existing: Option<String> = transaction
                .query_row(
                    "SELECT id FROM tasks
                     WHERE dedup_key = ?1
                       AND state IN ('pending', 'running', 'paused')
                     LIMIT 1",
                    params![task.key()],
                    |row| row.get(0),
                )
                .optional()
                .map_err(db_error)?;
            if let Some(existing) = existing {
                let id = Uuid::parse_str(&existing).map_err(|error| {
                    Error::Other(format!("invalid task id in sqlite store: {error}"))
                })?;
                let task = load_task(&transaction, id)?;
                return Ok((task, false));
            }
            save_task(&transaction, &task)?;
            transaction.commit().map_err(db_error)?;
            Ok((task, true))
        })
        .await
    }

    fn supports_run_locks(&self) -> bool {
        true
    }

    async fn try_acquire_run_lock(&self, id: TaskId) -> Result<Option<RunLockGuard>> {
        self.try_acquire_run_lock_sync(id)
    }
}

fn save_task(connection: &Connection, task: &Task) -> Result<()> {
    let mut stored = task.clone();
    stored.resume = None;
    let data = serde_json::to_string(&stored)?;
    let id = task.id.to_string();
    connection
        .execute(
            "INSERT INTO tasks (id, created_at_ms, updated_at_ms, state, dedup_key, data)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(id) DO UPDATE SET
                 created_at_ms = excluded.created_at_ms,
                 updated_at_ms = excluded.updated_at_ms,
                 state = excluded.state,
                 dedup_key = excluded.dedup_key,
                 data = excluded.data",
            params![
                id,
                task.created_at_ms as i64,
                task.updated_at_ms as i64,
                state_name(&task.state),
                task.key(),
                data
            ],
        )
        .map_err(db_error)?;
    match &task.resume {
        Some(resume) => {
            let data = serde_json::to_string(resume)?;
            connection
                .execute(
                    "INSERT INTO resumes (task_id, data) VALUES (?1, ?2)
                     ON CONFLICT(task_id) DO UPDATE SET data = excluded.data",
                    params![id, data],
                )
                .map_err(db_error)?;
        }
        None => {
            connection
                .execute("DELETE FROM resumes WHERE task_id = ?1", params![id])
                .map_err(db_error)?;
        }
    }
    Ok(())
}

fn attach_resumes(connection: &Connection, rows: Vec<(String, String)>) -> Result<Vec<Task>> {
    let mut tasks = Vec::with_capacity(rows.len());
    for (id, data) in rows {
        let mut task: Task = serde_json::from_str(&data)?;
        if let Some(resume) = load_resume_row(connection, &id)? {
            task.resume = Some(resume);
        }
        task.refresh_from_resume();
        tasks.push(task);
    }
    Ok(tasks)
}

fn load_task(connection: &Connection, id: TaskId) -> Result<Task> {
    let data: Option<String> = connection
        .query_row(
            "SELECT data FROM tasks WHERE id = ?1",
            params![id.to_string()],
            |row| row.get(0),
        )
        .optional()
        .map_err(db_error)?;
    let Some(data) = data else {
        return Err(Error::TaskNotFound(id.to_string()));
    };
    let mut task: Task = serde_json::from_str(&data)?;
    if let Some(resume) = load_resume_row(connection, &id.to_string())? {
        task.resume = Some(resume);
    }
    task.refresh_from_resume();
    Ok(task)
}

fn load_resume_row(connection: &Connection, id: &str) -> Result<Option<TaskResume>> {
    let data: Option<String> = connection
        .query_row(
            "SELECT data FROM resumes WHERE task_id = ?1",
            params![id],
            |row| row.get(0),
        )
        .optional()
        .map_err(db_error)?;
    Ok(data.map(|data| serde_json::from_str(&data)).transpose()?)
}

fn state_name(state: &TaskState) -> &'static str {
    match state {
        TaskState::Pending => "pending",
        TaskState::Running => "running",
        TaskState::Paused => "paused",
        TaskState::Completed => "completed",
        TaskState::Failed => "failed",
        TaskState::Cancelled => "cancelled",
    }
}

fn db_error(error: rusqlite::Error) -> Error {
    Error::Other(format!("sqlite error: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::link::Link;
    use crate::task::{Task, TaskOptions};
    use std::path::Path;

    fn task(dir: &Path, link: &str) -> Task {
        Task::new(
            Link::new(link).unwrap(),
            dir.to_path_buf(),
            TaskOptions::default(),
        )
    }

    #[tokio::test]
    async fn saves_loads_and_updates() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteTaskStore::open(dir.path()).unwrap();
        let task = task(dir.path(), "https://example.com/file");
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
    async fn loading_an_unknown_task_reports_task_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteTaskStore::open(dir.path()).unwrap();
        let error = store.load(Uuid::nil()).await.unwrap_err();
        assert!(matches!(error, Error::TaskNotFound(_)));
    }

    #[tokio::test]
    async fn persists_across_store_instances() {
        let dir = tempfile::tempdir().unwrap();
        let task = task(dir.path(), "https://example.com/file");
        SqliteTaskStore::open(dir.path())
            .unwrap()
            .save(&task)
            .await
            .unwrap();

        let reopened = SqliteTaskStore::open(dir.path()).unwrap();
        assert_eq!(reopened.load(task.id).await.unwrap().id, task.id);
    }

    #[tokio::test]
    async fn resume_is_stored_separately_from_task_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteTaskStore::open(dir.path()).unwrap();
        let mut task = task(dir.path(), "https://example.com/file");
        task.resume = Some(TaskResume::default());
        store.save(&task).await.unwrap();

        let raw = store
            .raw_task_json(task.id)
            .expect("stored task row must exist");
        assert!(
            raw.get("resume").is_none_or(serde_json::Value::is_null),
            "task metadata must not inline the resume manifest"
        );
        assert!(store.load(task.id).await.unwrap().resume.is_some());
    }

    #[tokio::test]
    async fn resume_checkpoints_do_not_rewrite_task_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteTaskStore::open(dir.path()).unwrap();
        let task = task(dir.path(), "https://example.com/file");
        store.save(&task).await.unwrap();

        store
            .save_resume(task.id, Some(&TaskResume::default()))
            .await
            .unwrap();

        let loaded = store.load(task.id).await.unwrap();
        assert_eq!(loaded.updated_at_ms, task.updated_at_ms);
        assert!(loaded.resume.is_some());
    }

    #[tokio::test]
    async fn clearing_a_resume_removes_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteTaskStore::open(dir.path()).unwrap();
        let task = task(dir.path(), "https://example.com/file");
        store.save(&task).await.unwrap();
        store
            .save_resume(task.id, Some(&TaskResume::default()))
            .await
            .unwrap();
        assert!(store.load_resume(task.id).await.unwrap().is_some());

        store.save_resume(task.id, None).await.unwrap();
        assert!(store.load_resume(task.id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn deleting_a_task_removes_its_resume() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteTaskStore::open(dir.path()).unwrap();
        let task = task(dir.path(), "https://example.com/file");
        store.save(&task).await.unwrap();
        store
            .save_resume(task.id, Some(&TaskResume::default()))
            .await
            .unwrap();

        store.delete(task.id).await.unwrap();
        assert!(store.list().await.unwrap().is_empty());
        assert!(store.load_resume(task.id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn unique_insert_returns_an_active_duplicate() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteTaskStore::open(dir.path()).unwrap();
        let first = task(dir.path(), "https://example.com/file");
        store.save(&first).await.unwrap();

        let second = task(dir.path(), "https://example.com/file");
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
    async fn listing_is_ordered_by_creation_time() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteTaskStore::open(dir.path()).unwrap();
        let mut newer = task(dir.path(), "https://example.com/newer");
        newer.created_at_ms = 2_000;
        let mut older = task(dir.path(), "https://example.com/older");
        older.created_at_ms = 1_000;
        store.save(&newer).await.unwrap();
        store.save(&older).await.unwrap();

        let ids: Vec<_> = store
            .list()
            .await
            .unwrap()
            .into_iter()
            .map(|task| task.id)
            .collect();
        assert_eq!(ids, vec![older.id, newer.id]);
    }

    #[tokio::test]
    async fn run_locks_are_exclusive_across_store_instances() {
        let dir = tempfile::tempdir().unwrap();
        let first = SqliteTaskStore::open(dir.path()).unwrap();
        let second = SqliteTaskStore::open(dir.path()).unwrap();
        let id = Uuid::now_v7();

        let guard = first.try_acquire_run_lock(id).await.unwrap();
        assert!(guard.is_some(), "the first store must take the lock");
        assert!(
            second.try_acquire_run_lock(id).await.unwrap().is_none(),
            "a second store must not take a held lock"
        );
        drop(guard);
        assert!(
            second.try_acquire_run_lock(id).await.unwrap().is_some(),
            "releasing the lock must let another store acquire it"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn database_and_wal_files_are_private() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let store = SqliteTaskStore::open(dir.path()).unwrap();
        store
            .save(&task(dir.path(), "https://example.com/file"))
            .await
            .unwrap();

        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(store.database_path()), 0o600);
        for suffix in ["-wal", "-shm"] {
            let path = PathBuf::from(format!("{}{suffix}", store.database_path().display()));
            if path.exists() {
                assert_eq!(mode(&path), 0o600, "{} is not private", path.display());
            }
        }
    }

    #[tokio::test]
    async fn lists_tasks_by_state() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteTaskStore::open(dir.path()).unwrap();
        let pending = task(dir.path(), "https://example.com/pending");
        store.save(&pending).await.unwrap();
        let mut completed = task(dir.path(), "https://example.com/completed");
        completed.state = TaskState::Completed;
        store.save(&completed).await.unwrap();

        let listed = store.list_by_state(&[TaskState::Completed]).await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, completed.id);
        assert!(store.list_by_state(&[]).await.unwrap().is_empty());
    }

    #[test]
    fn supports_run_locks() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteTaskStore::open(dir.path()).unwrap();
        assert!(store.supports_run_locks());
    }
}
