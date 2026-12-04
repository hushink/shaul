//! Task store migration coverage.

#![cfg(feature = "sqlite")]

use std::collections::BTreeMap;

use shaul::{
    ByteRange, FileResume, FileTaskStore, Link, SqliteTaskStore, Task, TaskOptions, TaskResume,
    TaskStore, Validator, migrate_tasks,
};

#[tokio::test]
async fn migrates_tasks_and_resume_manifests_between_stores() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let sidecars = FileTaskStore::new(&state).unwrap();
    let sqlite = SqliteTaskStore::open(&state).unwrap();

    let mut task = Task::new(
        Link::new("https://example.com/file").unwrap(),
        dir.path().join("output"),
        TaskOptions::default(),
    );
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
    task.resume = Some(resume);
    sidecars.save(&task).await.unwrap();

    let migrated = migrate_tasks(&sidecars, &sqlite).await.unwrap();
    assert_eq!(migrated, 1);

    let loaded = sqlite.load(task.id).await.unwrap();
    assert_eq!(
        loaded
            .resume
            .as_ref()
            .expect("resume was not migrated")
            .downloaded(),
        40
    );
    assert!(
        sidecars.load(task.id).await.unwrap().resume.is_some(),
        "migration must not clear the source"
    );
}
