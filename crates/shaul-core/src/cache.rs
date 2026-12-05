//! Content-addressed cache for verified downloads.
//!
//! The cache is opt-in. Checksum entries live under `<algorithm>/<hex>` and
//! source-keyed assembled outputs live under `index/`; both can be hardlinked
//! or copied into a task destination. A cache hit is verified again before it
//! is used, so a corrupted entry cannot silently satisfy a download.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::Serialize;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::checksum::{Checksum, ChecksumAlgorithm, compute_file_checksum};
use crate::error::{Error, Result};

/// A content-addressed cache rooted at a directory.
#[derive(Clone, Debug)]
pub struct ContentCache {
    root: PathBuf,
}

/// Aggregate size information for a content cache.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct CacheStats {
    /// Number of regular cache entries.
    pub entries: u64,
    /// Total size of those entries in bytes.
    pub bytes: u64,
    /// Number of incomplete temporary files left behind by an interrupted
    /// insertion.
    pub temp_files: u64,
}

/// A source-keyed cache entry.
///
/// The key is an opaque fingerprint of the source (for example a manifest or
/// playlist digest), while `checksum` and `size` describe the cached output.
/// `lookup_keyed` re-hashes the file before returning it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyedEntry {
    /// Path of the cached output file.
    pub path: PathBuf,
    /// SHA-256 of the cached output.
    pub checksum: Checksum,
    /// Size of the cached output in bytes.
    pub size: u64,
}

/// Result of pruning a content cache by age and/or total size.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct CachePruneReport {
    /// Number of entries removed.
    pub entries_removed: u64,
    /// Bytes removed.
    pub bytes_removed: u64,
    /// Entries left after pruning.
    pub entries_remaining: u64,
    /// Bytes left after pruning.
    pub bytes_remaining: u64,
}

impl ContentCache {
    /// Creates a cache rooted at `root`, creating the directory if needed.
    pub fn new(root: impl Into<PathBuf>) -> Result<Self> {
        let root = root.into();
        std::fs::create_dir_all(&root)?;
        Ok(Self { root })
    }

    /// Returns the cache root.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Returns the path an entry with `checksum` would use.
    pub fn entry_path(&self, checksum: &Checksum) -> Result<PathBuf> {
        validate_checksum(checksum)?;
        let prefix = &checksum.hex[..2];
        Ok(self
            .root
            .join(checksum.algorithm.as_str())
            .join(prefix)
            .join(&checksum.hex))
    }

    /// Looks up an entry and verifies its digest and size. A mismatching entry
    /// is removed and reported as a miss.
    pub async fn lookup_verified(&self, checksum: &Checksum, size: u64) -> Result<Option<PathBuf>> {
        let path = self.entry_path(checksum)?;
        let metadata = match tokio::fs::metadata(&path).await {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(Error::Io(error)),
        };
        if !metadata.is_file() || metadata.len() != size {
            let _ = tokio::fs::remove_file(&path).await;
            return Ok(None);
        }
        let actual = compute_file_checksum(path.clone(), checksum.algorithm).await?;
        if checksum.matches(&actual) {
            Ok(Some(path))
        } else {
            let _ = tokio::fs::remove_file(&path).await;
            Ok(None)
        }
    }

    /// Inserts a verified file into the cache. If an entry already exists with
    /// the expected size it is reused.
    pub async fn insert(&self, checksum: &Checksum, source: &Path, size: u64) -> Result<PathBuf> {
        let target = self.entry_path(checksum)?;
        if source == target {
            return Ok(target);
        }
        let source_metadata = tokio::fs::metadata(source).await?;
        if !source_metadata.is_file() || source_metadata.len() != size {
            return Err(Error::Config(format!(
                "cache source {} has the wrong size",
                source.display()
            )));
        }
        match tokio::fs::metadata(&target).await {
            Ok(metadata) if metadata.is_file() && metadata.len() == size => {
                return Ok(target);
            }
            Ok(_) => {
                let _ = tokio::fs::remove_file(&target).await;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(Error::Io(error)),
        }

        if let Some(parent) = target.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let temp = self.root.join(format!(".tmp-{}", Uuid::new_v4()));
        if tokio::fs::hard_link(source, &temp).await.is_err() {
            tokio::fs::copy(source, &temp).await?;
        }
        match tokio::fs::rename(&temp, &target).await {
            Ok(()) => Ok(target),
            Err(_) => {
                let _ = tokio::fs::remove_file(&temp).await;
                if let Ok(metadata) = tokio::fs::metadata(&target).await
                    && metadata.is_file()
                    && metadata.len() == size
                {
                    return Ok(target);
                }
                Err(Error::Io(std::io::Error::other(format!(
                    "could not publish cache entry {}",
                    target.display()
                ))))
            }
        }
    }

    /// Inserts an assembled output under an opaque source key.
    ///
    /// Entries live under `<root>/index/<key-prefix>/<key-hash>.<sha256>` so
    /// maintenance commands see them as normal entries; the output checksum in
    /// the file name lets [`ContentCache::lookup_keyed`] verify the bytes.
    pub async fn insert_keyed(&self, key: &str, source: &Path) -> Result<KeyedEntry> {
        let source_metadata = tokio::fs::metadata(source).await?;
        if !source_metadata.is_file() {
            return Err(Error::Config(format!(
                "keyed cache source {} is not a file",
                source.display()
            )));
        }
        let size = source_metadata.len();
        let checksum =
            compute_file_checksum(source.to_path_buf(), ChecksumAlgorithm::Sha256).await?;
        let key_hash = key_hash(key);
        let target = self.keyed_path(&key_hash, &checksum);
        match tokio::fs::metadata(&target).await {
            Ok(metadata) if metadata.is_file() && metadata.len() == size => {
                return Ok(KeyedEntry {
                    path: target,
                    checksum,
                    size,
                });
            }
            Ok(_) => {
                let _ = tokio::fs::remove_file(&target).await;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(Error::Io(error)),
        }
        if let Some(parent) = target.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let temp = self.root.join(format!(".tmp-{}", Uuid::new_v4()));
        if tokio::fs::hard_link(source, &temp).await.is_err() {
            tokio::fs::copy(source, &temp).await?;
        }
        match tokio::fs::rename(&temp, &target).await {
            Ok(()) => {}
            Err(_) => {
                let _ = tokio::fs::remove_file(&temp).await;
                if let Ok(metadata) = tokio::fs::metadata(&target).await
                    && metadata.is_file()
                    && metadata.len() == size
                {
                    return Ok(KeyedEntry {
                        path: target,
                        checksum,
                        size,
                    });
                }
                return Err(Error::Io(std::io::Error::other(format!(
                    "could not publish keyed cache entry {}",
                    target.display()
                ))));
            }
        }
        Ok(KeyedEntry {
            path: target,
            checksum,
            size,
        })
    }

    /// Looks up a source keyed entry and verifies the cached bytes.
    ///
    /// Corrupt entries are removed and reported as a miss.
    pub async fn lookup_keyed(&self, key: &str) -> Result<Option<KeyedEntry>> {
        let key_hash = key_hash(key);
        let dir = self.root.join("index").join(&key_hash[..2]);
        let mut entries = match tokio::fs::read_dir(&dir).await {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(Error::Io(error)),
        };
        let prefix = format!("{key_hash}.");
        while let Some(entry) = entries.next_entry().await? {
            if !entry.file_type().await?.is_file() {
                continue;
            }
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            let Some(hex) = name.strip_prefix(&prefix) else {
                continue;
            };
            let Ok(checksum) = Checksum::new(ChecksumAlgorithm::Sha256, hex) else {
                continue;
            };
            let path = entry.path();
            let metadata = tokio::fs::metadata(&path).await?;
            let actual = compute_file_checksum(path.clone(), ChecksumAlgorithm::Sha256).await?;
            if checksum.matches(&actual) {
                return Ok(Some(KeyedEntry {
                    path,
                    checksum,
                    size: metadata.len(),
                }));
            }
            let _ = tokio::fs::remove_file(&path).await;
        }
        Ok(None)
    }

    fn keyed_path(&self, key_hash: &str, checksum: &Checksum) -> PathBuf {
        self.root
            .join("index")
            .join(&key_hash[..2])
            .join(format!("{key_hash}.{}", checksum.hex))
    }

    /// Hardlinks or copies a cached file to `destination`. The caller is
    /// responsible for applying overwrite/rename conflict policy first.
    pub async fn materialize(&self, cached: &Path, destination: &Path, size: u64) -> Result<()> {
        if cached == destination {
            return Ok(());
        }
        if let Some(parent) = destination.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let _ = tokio::fs::remove_file(destination).await;
        match tokio::fs::hard_link(cached, destination).await {
            Ok(()) => Ok(()),
            Err(_) => {
                let temp = destination.with_file_name(format!(
                    ".{}.tmp-{}",
                    destination
                        .file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or("download"),
                    Uuid::new_v4()
                ));
                tokio::fs::copy(cached, &temp).await?;
                match tokio::fs::rename(&temp, destination).await {
                    Ok(()) => Ok(()),
                    Err(error) => {
                        let _ = tokio::fs::remove_file(&temp).await;
                        Err(Error::Io(error))
                    }
                }
            }
        }
        .and_then(|()| {
            let metadata = std::fs::metadata(destination)?;
            if metadata.len() == size {
                Ok(())
            } else {
                Err(Error::Config(format!(
                    "cached file {} has the wrong size",
                    destination.display()
                )))
            }
        })
    }

    /// Returns aggregate entry and byte counts.
    pub async fn stats(&self) -> Result<CacheStats> {
        let root = self.root.clone();
        tokio::task::spawn_blocking(move || stats_blocking(&root))
            .await
            .map_err(|error| Error::Other(format!("cache stats task failed: {error}")))?
    }

    /// Removes all cache entries and temporary files, returning the number of
    /// bytes removed.
    pub async fn clear(&self) -> Result<u64> {
        let root = self.root.clone();
        tokio::task::spawn_blocking(move || clear_blocking(&root))
            .await
            .map_err(|error| Error::Other(format!("cache clean task failed: {error}")))?
    }

    /// Removes incomplete temporary files, returning the number removed.
    pub async fn prune_temp(&self) -> Result<u64> {
        let root = self.root.clone();
        tokio::task::spawn_blocking(move || prune_temp_blocking(&root))
            .await
            .map_err(|error| Error::Other(format!("cache prune task failed: {error}")))?
    }

    /// Removes entries older than `older_than` and, when `max_bytes` is set,
    /// the oldest remaining entries until the cache fits the limit. Passing
    /// both as `None` only reports current totals.
    pub async fn prune(
        &self,
        older_than: Option<Duration>,
        max_bytes: Option<u64>,
    ) -> Result<CachePruneReport> {
        let root = self.root.clone();
        tokio::task::spawn_blocking(move || prune_blocking(&root, older_than, max_bytes, true))
            .await
            .map_err(|error| Error::Other(format!("cache prune task failed: {error}")))?
    }

    /// Reports what [`ContentCache::prune`] would remove without deleting
    /// anything.
    pub async fn prune_preview(
        &self,
        older_than: Option<Duration>,
        max_bytes: Option<u64>,
    ) -> Result<CachePruneReport> {
        let root = self.root.clone();
        tokio::task::spawn_blocking(move || prune_blocking(&root, older_than, max_bytes, false))
            .await
            .map_err(|error| Error::Other(format!("cache prune preview task failed: {error}")))?
    }
}

const CACHE_ALGORITHM_DIRS: &[&str] = &["sha256", "sha512", "sha1", "md5"];

fn key_hash(key: &str) -> String {
    hex::encode(Sha256::digest(key.as_bytes()))
}

/// Refuse destructive maintenance on a directory that does not look like a
/// content cache. The root must be empty or contain only algorithm
/// directories and temporary files written by [`ContentCache::insert`].
fn ensure_cache_layout(root: &Path) -> Result<()> {
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(Error::Io(error)),
    };
    for entry in entries {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let known_dir = file_type.is_dir()
            && (CACHE_ALGORITHM_DIRS.contains(&name.as_ref()) || name == "index");
        let temp_file = file_type.is_file() && name.starts_with(".tmp-");
        if !known_dir && !temp_file {
            return Err(Error::Config(format!(
                "refusing to clean {}: unexpected entry {:?}; set download.content_cache_dir to a dedicated cache directory",
                root.display(),
                name
            )));
        }
    }
    Ok(())
}

fn validate_checksum(checksum: &Checksum) -> Result<()> {
    if checksum.hex.len() != checksum.algorithm.hex_len() || hex::decode(&checksum.hex).is_err() {
        return Err(Error::Config(format!(
            "invalid {} checksum: {}",
            checksum.algorithm, checksum.hex
        )));
    }
    Ok(())
}

fn stats_blocking(root: &Path) -> Result<CacheStats> {
    let mut stats = CacheStats::default();
    walk(root, &mut stats)?;
    Ok(stats)
}

fn walk(path: &Path, stats: &mut CacheStats) -> Result<()> {
    let entries = match std::fs::read_dir(path) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(Error::Io(error)),
    };
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let metadata = std::fs::symlink_metadata(&path)?;
        if metadata.file_type().is_symlink() {
            continue;
        }
        if metadata.is_dir() {
            walk(&path, stats)?;
        } else if metadata.is_file() {
            let temp = path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(".tmp-"));
            if temp {
                stats.temp_files += 1;
            } else {
                stats.entries += 1;
                stats.bytes += metadata.len();
            }
        }
    }
    Ok(())
}

fn clear_blocking(root: &Path) -> Result<u64> {
    ensure_cache_layout(root)?;
    let stats = stats_blocking(root)?;
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(Error::Io(error)),
    };
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let metadata = std::fs::symlink_metadata(&path)?;
        if metadata.is_dir() && !metadata.file_type().is_symlink() {
            std::fs::remove_dir_all(&path)?;
        } else {
            std::fs::remove_file(&path)?;
        }
    }
    Ok(stats.bytes)
}

fn prune_blocking(
    root: &Path,
    older_than: Option<Duration>,
    max_bytes: Option<u64>,
    apply: bool,
) -> Result<CachePruneReport> {
    ensure_cache_layout(root)?;
    let mut entries = Vec::new();
    collect_entries(root, &mut entries)?;
    let now = SystemTime::now();
    let mut remove = vec![false; entries.len()];

    if let Some(age) = older_than {
        for (index, entry) in entries.iter().enumerate() {
            if entry
                .modified
                .and_then(|modified| now.duration_since(modified).ok())
                .is_some_and(|elapsed| elapsed >= age)
            {
                remove[index] = true;
            }
        }
    }

    let mut remaining: u64 = entries
        .iter()
        .enumerate()
        .filter(|(index, _)| !remove[*index])
        .map(|(_, entry)| entry.size)
        .sum();
    if let Some(max_bytes) = max_bytes {
        let mut candidates: Vec<usize> = entries
            .iter()
            .enumerate()
            .filter(|(index, _)| !remove[*index])
            .map(|(index, _)| index)
            .collect();
        candidates.sort_by_key(|index| entries[*index].modified.unwrap_or(SystemTime::UNIX_EPOCH));
        for index in candidates {
            if remaining <= max_bytes {
                break;
            }
            remove[index] = true;
            remaining = remaining.saturating_sub(entries[index].size);
        }
    }

    let mut report = CachePruneReport::default();
    for (index, entry) in entries.iter().enumerate() {
        if !remove[index] {
            continue;
        }
        if apply
            && let Err(error) = std::fs::remove_file(&entry.path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            return Err(Error::Io(error));
        }
        report.entries_removed += 1;
        report.bytes_removed += entry.size;
    }

    let total_entries = entries.len() as u64;
    let total_bytes: u64 = entries.iter().map(|entry| entry.size).sum();
    report.entries_remaining = total_entries.saturating_sub(report.entries_removed);
    report.bytes_remaining = total_bytes.saturating_sub(report.bytes_removed);
    Ok(report)
}

struct CacheEntryMeta {
    path: PathBuf,
    size: u64,
    modified: Option<SystemTime>,
}

fn collect_entries(root: &Path, entries: &mut Vec<CacheEntryMeta>) -> Result<()> {
    let read_dir = match std::fs::read_dir(root) {
        Ok(read_dir) => read_dir,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(Error::Io(error)),
    };
    for entry in read_dir {
        let entry = entry?;
        let path = entry.path();
        let metadata = std::fs::symlink_metadata(&path)?;
        if metadata.file_type().is_symlink() {
            continue;
        }
        if metadata.is_dir() {
            collect_entries(&path, entries)?;
        } else if metadata.is_file()
            && !path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(".tmp-"))
        {
            entries.push(CacheEntryMeta {
                modified: metadata.modified().ok(),
                path,
                size: metadata.len(),
            });
        }
    }
    Ok(())
}

fn prune_temp_blocking(root: &Path) -> Result<u64> {
    ensure_cache_layout(root)?;
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(Error::Io(error)),
    };
    let mut removed = 0;
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let metadata = std::fs::symlink_metadata(&path)?;
        if metadata.is_file()
            && path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(".tmp-"))
        {
            std::fs::remove_file(&path)?;
            removed += 1;
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checksum::ChecksumAlgorithm;

    fn checksum(data: &[u8]) -> Checksum {
        Checksum {
            algorithm: ChecksumAlgorithm::Sha256,
            hex: {
                use sha2::{Digest, Sha256};
                hex::encode(Sha256::digest(data))
            },
        }
    }

    #[tokio::test]
    async fn inserts_and_looks_up_verified_content() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.bin");
        let data = b"cached content";
        tokio::fs::write(&source, data).await.unwrap();
        let checksum = checksum(data);
        let cache = ContentCache::new(dir.path().join("cache")).unwrap();

        let inserted = cache
            .insert(&checksum, &source, data.len() as u64)
            .await
            .unwrap();
        assert!(inserted.is_file());
        assert_eq!(
            cache
                .lookup_verified(&checksum, data.len() as u64)
                .await
                .unwrap(),
            Some(inserted)
        );
        assert!(
            cache
                .lookup_verified(&checksum, data.len() as u64 + 1)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn rejected_entries_are_removed_and_stats_are_reported() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ContentCache::new(dir.path()).unwrap();
        let data = b"good";
        let checksum = checksum(data);
        let entry = cache.entry_path(&checksum).unwrap();
        tokio::fs::create_dir_all(entry.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(&entry, b"bad!").await.unwrap();
        assert!(cache.lookup_verified(&checksum, 4).await.unwrap().is_none());
        assert!(!entry.exists());
    }

    #[tokio::test]
    async fn prunes_oldest_entries_to_a_size_limit() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ContentCache::new(dir.path()).unwrap();
        let entry_dir = dir.path().join("sha256").join("aa");
        std::fs::create_dir_all(&entry_dir).unwrap();
        let old_path = entry_dir.join("old");
        let new_path = entry_dir.join("new");
        std::fs::write(&old_path, b"0123456789").unwrap();
        std::fs::write(&new_path, b"12345").unwrap();
        let old_time = SystemTime::now() - Duration::from_secs(3600);
        std::fs::File::options()
            .write(true)
            .open(&old_path)
            .unwrap()
            .set_modified(old_time)
            .unwrap();

        let preview = cache.prune_preview(None, Some(10)).await.unwrap();
        assert_eq!(preview.entries_removed, 1);
        assert!(old_path.exists(), "preview must not delete entries");
        let report = cache.prune(None, Some(10)).await.unwrap();
        assert_eq!(report.entries_removed, 1);
        assert_eq!(report.bytes_removed, 10);
        assert_eq!(report.entries_remaining, 1);
        assert_eq!(report.bytes_remaining, 5);
        assert!(!old_path.exists());
        assert!(new_path.exists());
    }

    #[tokio::test]
    async fn refuses_destructive_maintenance_outside_a_cache_layout() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ContentCache::new(dir.path()).unwrap();
        let keep = dir.path().join("notes.txt");
        tokio::fs::write(&keep, b"keep").await.unwrap();

        assert!(cache.clear().await.is_err());
        assert!(cache.prune(None, None).await.is_err());
        assert!(cache.prune_preview(None, None).await.is_err());
        assert!(cache.prune_temp().await.is_err());
        assert_eq!(tokio::fs::read(&keep).await.unwrap(), b"keep");

        let empty = tempfile::tempdir().unwrap();
        let empty_cache = ContentCache::new(empty.path()).unwrap();
        assert_eq!(empty_cache.clear().await.unwrap(), 0);
    }

    #[tokio::test]
    async fn keyed_entries_are_stored_and_verified() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("assembled.mp4");
        let data = b"assembled dash output";
        tokio::fs::write(&source, data).await.unwrap();
        let cache = ContentCache::new(dir.path().join("cache")).unwrap();

        let inserted = cache
            .insert_keyed("dash:v1:manifest-sha", &source)
            .await
            .unwrap();
        assert_eq!(inserted.size, data.len() as u64);
        assert!(inserted.path.is_file());

        let found = cache
            .lookup_keyed("dash:v1:manifest-sha")
            .await
            .unwrap()
            .expect("keyed entry must be found");
        assert_eq!(found.checksum, inserted.checksum);
        assert_eq!(found.path, inserted.path);
        assert!(
            cache
                .lookup_keyed("dash:v1:other-manifest")
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn corrupted_keyed_entries_are_removed_on_lookup() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("assembled.mp4");
        let data = b"good output";
        tokio::fs::write(&source, data).await.unwrap();
        let cache = ContentCache::new(dir.path().join("cache")).unwrap();
        let inserted = cache
            .insert_keyed("hls:v1:playlist", &source)
            .await
            .unwrap();
        tokio::fs::write(&inserted.path, b"bad output")
            .await
            .unwrap();

        assert!(
            cache
                .lookup_keyed("hls:v1:playlist")
                .await
                .unwrap()
                .is_none()
        );
        assert!(!inserted.path.exists());
    }

    #[tokio::test]
    async fn keyed_entries_count_toward_stats_and_clear() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("assembled.mp4");
        tokio::fs::write(&source, b"output").await.unwrap();
        let cache = ContentCache::new(dir.path().join("cache")).unwrap();
        cache.insert_keyed("key", &source).await.unwrap();

        let stats = cache.stats().await.unwrap();
        assert_eq!(stats.entries, 1);
        assert_eq!(stats.bytes, 6);
        assert_eq!(cache.clear().await.unwrap(), 6);
        assert!(cache.lookup_keyed("key").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn clear_removes_entries_and_temp_files() {
        let dir = tempfile::tempdir().unwrap();
        let cache_root = dir.path().join("cache");
        let cache = ContentCache::new(&cache_root).unwrap();
        let source = dir.path().join("source.bin");
        let data = b"clear me";
        tokio::fs::write(&source, data).await.unwrap();
        cache
            .insert(&checksum(data), &source, data.len() as u64)
            .await
            .unwrap();
        tokio::fs::write(cache_root.join(".tmp-leftover"), b"junk")
            .await
            .unwrap();
        let stats = cache.stats().await.unwrap();
        assert_eq!(stats.entries, 1);
        assert_eq!(stats.temp_files, 1);
        assert_eq!(cache.clear().await.unwrap(), data.len() as u64);
        assert_eq!(cache.stats().await.unwrap(), CacheStats::default());
    }
}
