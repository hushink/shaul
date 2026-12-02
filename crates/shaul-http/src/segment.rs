//! Helpers shared by segment-based streaming backends such as HLS and DASH.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::de::DeserializeOwned;
use shaul_core::{
    ByteRange, DownloadRequest, Error, EventKind, FileResume, RequestOptions, ResolvedOptions,
    ResourceFile, Result, TaskResume, part_path,
};
use tokio::io::AsyncWriteExt;
use url::Url;

/// Accumulates segment progress and writes it through the task checkpoint.
pub struct CheckpointWriter {
    task_resume: TaskResume,
    file_resume: FileResume,
    key: String,
}

impl CheckpointWriter {
    /// Creates a writer from the task manifest, the per-file resume entry and
    /// the manifest key.
    pub fn new(task_resume: TaskResume, file_resume: FileResume, key: String) -> Self {
        Self {
            task_resume,
            file_resume,
            key,
        }
    }

    /// Persists the current byte progress. Segment-based backends drive resume
    /// from the segment files; `completed` is kept in sync only so status
    /// output shows a useful byte count.
    pub async fn save_progress(&mut self, request: &DownloadRequest, progress: u64) -> Result<()> {
        self.file_resume.completed = if progress > 0 {
            vec![ByteRange::new(0, progress)?]
        } else {
            Vec::new()
        };
        self.file_resume.normalize();
        self.task_resume
            .files
            .insert(self.key.clone(), self.file_resume.clone());
        request.checkpoint.save(&self.task_resume).await
    }

    /// Records the final concatenated size and persists the manifest.
    pub async fn save_total(&mut self, request: &DownloadRequest, total: u64) -> Result<()> {
        self.file_resume.total_size = Some(total);
        self.save_progress(request, total).await
    }
}

/// Decodes a backend-specific resume state from a file checkpoint.
pub fn stored_state<T: DeserializeOwned>(stored: Option<&FileResume>, key: &str) -> Option<T> {
    stored
        .and_then(|stored| stored.metadata.get(key))
        .and_then(|value| serde_json::from_str(value).ok())
}

/// Returns the indexes of finite segment files under `temp_dir`.
pub async fn scan_completed(temp_dir: &Path, count: usize) -> Vec<usize> {
    let mut completed = Vec::new();
    let Ok(mut entries) = tokio::fs::read_dir(temp_dir).await else {
        return completed;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        if !entry
            .file_type()
            .await
            .map(|file_type| file_type.is_file())
            .unwrap_or(false)
        {
            continue;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Some(index) = name
            .strip_prefix("segment-")
            .and_then(|name| name.strip_suffix(".bin"))
            .and_then(|name| name.parse::<usize>().ok())
        else {
            continue;
        };
        if index < count {
            completed.push(index);
        }
    }
    completed.sort_unstable();
    completed.dedup();
    completed
}

/// Sums the bytes of completed segment files plus an optional init segment.
pub async fn resumed_bytes(
    temp_dir: &Path,
    completed: &[usize],
    init: Option<&Path>,
) -> Result<u64> {
    let mut total = 0;
    if let Some(init) = init
        && let Ok(metadata) = tokio::fs::metadata(init).await
    {
        total += metadata.len();
    }
    for index in completed {
        if let Ok(metadata) = tokio::fs::metadata(segment_path(temp_dir, *index)).await {
            total += metadata.len();
        }
    }
    Ok(total)
}

/// Sums the bytes of every expected segment file plus an optional init segment.
pub async fn total_bytes(temp_dir: &Path, count: usize, init: Option<&Path>) -> Result<u64> {
    let mut total = 0;
    if let Some(init) = init
        && let Ok(metadata) = tokio::fs::metadata(init).await
    {
        total += metadata.len();
    }
    for index in 0..count {
        if let Ok(metadata) = tokio::fs::metadata(segment_path(temp_dir, index)).await {
            total += metadata.len();
        }
    }
    Ok(total)
}

/// Concatenates an optional init segment and the numbered segment files into
/// `final_path` through a synced `.part` file and an atomic rename.
pub async fn concat(
    final_path: &Path,
    temp_dir: &Path,
    init: Option<&Path>,
    count: usize,
) -> Result<u64> {
    let part = part_path(final_path);
    ensure_parent(&part).await?;
    remove_if_exists(&part).await?;
    let mut output = tokio::fs::File::create(&part).await?;
    let mut written = 0u64;
    if let Some(init) = init {
        written += copy_file(init, &mut output).await?;
    }
    for index in 0..count {
        written += copy_file(&segment_path(temp_dir, index), &mut output).await?;
    }
    output.flush().await?;
    output.sync_all().await?;
    drop(output);
    remove_if_exists(final_path).await?;
    tokio::fs::rename(&part, final_path).await?;
    Ok(written)
}

/// Copies one file into an open output file and returns the byte count.
pub async fn copy_file(path: &Path, output: &mut tokio::fs::File) -> Result<u64> {
    let mut input = tokio::fs::File::open(path).await?;
    Ok(tokio::io::copy(&mut input, output).await?)
}

/// File name of segment `index`.
pub fn segment_name(index: usize) -> String {
    format!("segment-{index:05}.bin")
}

/// Path of segment `index` under `temp_dir`.
pub fn segment_path(temp_dir: &Path, index: usize) -> PathBuf {
    temp_dir.join(segment_name(index))
}

/// Emits an aggregate progress event for the task.
pub fn emit_progress(request: &DownloadRequest, relative: &str, progress: &AtomicU64) {
    request.events.emit(EventKind::Progress {
        task_id: request.task_id,
        file: relative.to_string(),
        downloaded_bytes: progress.load(Ordering::Relaxed),
        total_bytes: None,
    });
}

/// Derives the output path for a media resource from its file path and
/// extension.
pub fn default_output_path(file: &ResourceFile, extension: &str) -> PathBuf {
    let path = Path::new(&file.path);
    let stem = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .filter(|stem| !stem.is_empty())
        .unwrap_or("stream");
    path.with_file_name(format!("{stem}.{extension}"))
}

/// Resolves the final output path and its destination-relative form.
pub fn resolve_final_path(
    request: &DownloadRequest,
    file: &ResourceFile,
    extension: &str,
) -> Result<(PathBuf, String)> {
    let relative = default_output_path(file, extension);
    let final_path = if let Some(output) = &request.options.output {
        if output.is_dir() {
            output.join(&relative)
        } else {
            output.clone()
        }
    } else {
        request.destination.join(&relative)
    };
    Ok((
        final_path.clone(),
        relative_path(&request.destination, &final_path),
    ))
}

/// Applies overwrite or rename-on-conflict policy to an existing destination.
pub async fn apply_conflict_policy(path: PathBuf, options: &ResolvedOptions) -> Result<PathBuf> {
    if !tokio::fs::try_exists(&path).await? {
        return Ok(path);
    }
    if options.overwrite {
        remove_if_exists(&path).await?;
        return Ok(path);
    }
    if options.rename_on_conflict {
        return unique_path(&path).await;
    }
    Err(Error::Backend(format!(
        "destination already exists: {} (use --force or --rename)",
        path.display()
    )))
}

/// Finds the first free `<stem>-N<extension>` path.
pub async fn unique_path(path: &Path) -> Result<PathBuf> {
    let stem = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().to_string())
        .unwrap_or_else(|| "download".to_string());
    let extension = path
        .extension()
        .map(|extension| format!(".{}", extension.to_string_lossy()))
        .unwrap_or_default();
    for index in 1..10_000 {
        let candidate = path.with_file_name(format!("{stem}-{index}{extension}"));
        if !tokio::fs::try_exists(&candidate).await? {
            return Ok(candidate);
        }
    }
    Err(Error::Backend(
        "could not find a free destination name".to_string(),
    ))
}

/// Formats `path` relative to `destination` with forward slashes.
pub fn relative_path(destination: &Path, path: &Path) -> String {
    path.strip_prefix(destination)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

/// Alias used when storing paths in resume manifests.
pub fn path_for_manifest(destination: &Path, path: &Path) -> String {
    relative_path(destination, path)
}

/// Creates the parent directory of `path` when it has one.
pub async fn ensure_parent(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        tokio::fs::create_dir_all(parent).await?;
    }
    Ok(())
}

/// Removes a file, treating a missing file as success.
pub async fn remove_if_exists(path: &Path) -> Result<()> {
    match tokio::fs::remove_file(path).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(Error::Io(error)),
    }
}

/// Removes a directory tree, treating a missing directory as success.
pub async fn remove_dir_all_if_exists(path: &Path) -> Result<()> {
    match tokio::fs::remove_dir_all(path).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(Error::Io(error)),
    }
}

/// Creates a directory tree.
pub async fn create_dir_all(path: &Path) -> Result<()> {
    tokio::fs::create_dir_all(path).await?;
    Ok(())
}

/// Returns request options safe to use for `target`: credentials and
/// credential-bearing headers are removed on cross-origin hops unless the
/// policy allows them.
pub fn request_for_origin(request: &RequestOptions, trust: &Url, target: &Url) -> RequestOptions {
    request.for_origin(trust, target)
}

/// Adapts resolved options for a cross-origin target.
pub fn options_for_origin(options: &ResolvedOptions, trust: &Url, target: &Url) -> ResolvedOptions {
    let mut options = options.clone();
    options.request = request_for_origin(&options.request, trust, target);
    options
}

/// Returns `url`'s origin as a URL.
pub fn origin_url(url: &Url) -> Url {
    Url::parse(&url.origin().ascii_serialization()).unwrap_or_else(|_| url.clone())
}
