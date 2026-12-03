//! External remuxing for streams whose audio is delivered as a separate
//! rendition. shaul does not link or bundle ffmpeg; it invokes a user-provided
//! binary.

use std::path::{Path, PathBuf};
use std::process::Command;

use shaul_core::{Error, Result};

/// Copies the first video stream and first audio stream into one output file.
pub(crate) trait Remuxer: Send + Sync {
    fn remux(&self, video: &Path, audio: &Path, output: &Path) -> Result<()>;
}

/// Remuxer backed by an external `ffmpeg` executable.
pub(crate) struct FfmpegRemuxer {
    binary: PathBuf,
}

impl FfmpegRemuxer {
    pub(crate) fn new(binary: impl Into<PathBuf>) -> Self {
        Self {
            binary: binary.into(),
        }
    }

    pub(crate) fn from_environment() -> Self {
        Self::new(std::env::var_os("SHAUL_FFMPEG").unwrap_or_else(|| "ffmpeg".into()))
    }
}

impl Remuxer for FfmpegRemuxer {
    fn remux(&self, video: &Path, audio: &Path, output: &Path) -> Result<()> {
        let status = Command::new(&self.binary)
            .args(["-hide_banner", "-loglevel", "error", "-y"])
            .arg("-i")
            .arg(video)
            .arg("-i")
            .arg(audio)
            .args(["-c", "copy", "-map", "0:v:0", "-map", "1:a:0"])
            .arg(output)
            .status()
            .map_err(|error| {
                Error::Backend(format!(
                    "could not run ffmpeg ({}): {error}; set SHAUL_FFMPEG or install ffmpeg",
                    self.binary.display()
                ))
            })?;
        if !status.success() {
            return Err(Error::Backend(format!(
                "ffmpeg exited with {status} while remuxing HLS audio and video"
            )));
        }
        Ok(())
    }
}
