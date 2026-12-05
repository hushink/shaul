//! Destination filesystem checks and preallocation.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use tokio::fs::File;

use crate::error::{Error, Result};

/// Reserves `len` bytes for `file` where the filesystem supports allocation.
///
/// Uses `fallocate` / allocation information when available and falls back to
/// `set_len` for filesystems that do not support preallocation. Existing data
/// is preserved and the file grows to `len` bytes.
pub async fn preallocate(file: &File, len: u64) -> Result<()> {
    use fs4::tokio::AsyncFileExt;
    match file.allocate(len).await {
        Ok(()) => Ok(()),
        Err(error) if fallback_to_set_len(error.kind()) => {
            file.set_len(len).await?;
            Ok(())
        }
        Err(error) => Err(Error::Io(error)),
    }
}

fn fallback_to_set_len(kind: ErrorKind) -> bool {
    matches!(
        kind,
        ErrorKind::Unsupported | ErrorKind::InvalidInput | ErrorKind::PermissionDenied
    )
}

/// Checks that the filesystem containing `destination` has at least
/// `required` bytes available. Missing destination directories are handled by
/// walking to the nearest existing ancestor. Filesystems that cannot report
/// free space are treated as unknown and do not fail the caller.
pub fn ensure_free_space(destination: &Path, required: u64) -> Result<()> {
    if required == 0 {
        return Ok(());
    }
    let start = if destination.is_file() {
        destination.parent().unwrap_or(destination)
    } else {
        destination
    };
    let Some(probe) = nearest_existing_path(start) else {
        return Ok(());
    };
    let available = match fs4::available_space(&probe) {
        Ok(available) => available,
        Err(error) => {
            tracing::debug!(path = %probe.display(), %error, "could not determine free disk space");
            return Ok(());
        }
    };
    if available < required {
        return Err(Error::Backend(format!(
            "insufficient disk space at {}: need {required} bytes, {available} available",
            probe.display()
        )));
    }
    Ok(())
}

fn nearest_existing_path(path: &Path) -> Option<PathBuf> {
    let mut current = path.to_path_buf();
    loop {
        if current.as_os_str().is_empty() {
            return None;
        }
        if current.exists() {
            return Some(current);
        }
        if !current.pop() {
            return None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_insufficient_space() {
        let dir = tempfile::tempdir().unwrap();
        assert!(ensure_free_space(dir.path(), 1).is_ok());
        let error = ensure_free_space(dir.path(), u64::MAX).unwrap_err();
        assert!(
            error.to_string().contains("insufficient disk space"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn preallocation_keeps_existing_data() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file.bin");
        tokio::fs::write(&path, b"hello").await.unwrap();
        let file = tokio::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .await
            .unwrap();
        preallocate(&file, 64 * 1024).await.unwrap();
        file.sync_all().await.unwrap();
        drop(file);
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(bytes.len(), 64 * 1024);
        assert_eq!(&bytes[..5], b"hello");
    }

    #[tokio::test]
    async fn preallocation_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file.bin");
        let file = tokio::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .await
            .unwrap();
        preallocate(&file, 32 * 1024).await.unwrap();
        preallocate(&file, 32 * 1024).await.unwrap();
        file.sync_all().await.unwrap();
        drop(file);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 32 * 1024);
    }
}
