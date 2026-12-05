//! External remuxing for manifests whose audio is a separate AdaptationSet.
//! shaul does not link or bundle ffmpeg; it invokes a user-provided binary.

use std::path::{Path, PathBuf};
use std::process::Command;

use shaul_core::{Error, Result};

/// Copies the first video stream and first audio stream into one output file.
pub(crate) trait Remuxer: Send + Sync {
    fn remux(&self, video: &Path, audio: &Path, output: &Path) -> Result<()>;

    /// Concatenates separately materialized Period files into `output` using
    /// the container selected by `format` (`mp4` or `webm`).
    fn concat_periods(&self, inputs: &[PathBuf], output: &Path, format: &str) -> Result<()>;

    /// Concatenates Period files while re-encoding them to one common codec
    /// pair. The default keeps the stream-copy behavior.
    fn transcode_periods(&self, inputs: &[PathBuf], output: &Path, format: &str) -> Result<()> {
        self.concat_periods(inputs, output, format)
    }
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
                "ffmpeg exited with {status} while remuxing DASH audio and video"
            )));
        }
        Ok(())
    }

    fn concat_periods(&self, inputs: &[PathBuf], output: &Path, format: &str) -> Result<()> {
        self.run_concat(inputs, output, format, &["-c", "copy"])
    }

    fn transcode_periods(&self, inputs: &[PathBuf], output: &Path, format: &str) -> Result<()> {
        self.run_concat(inputs, output, format, transcode_codec_args(format))
    }
}

impl FfmpegRemuxer {
    fn run_concat(
        &self,
        inputs: &[PathBuf],
        output: &Path,
        format: &str,
        codec_args: &[&str],
    ) -> Result<()> {
        let list = output.with_extension("concat.txt");
        let mut entries = String::new();
        for input in inputs {
            let path = input.to_string_lossy().replace('\\', "/");
            entries.push_str(&format!("file '{}'\n", path.replace('\'', "'\\''")));
        }
        std::fs::write(&list, entries).map_err(Error::Io)?;
        let status = Command::new(&self.binary)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "concat",
                "-safe",
                "0",
                "-i",
            ])
            .arg(&list)
            .args(codec_args)
            .args(["-f", format])
            .arg(output)
            .status();
        let _ = std::fs::remove_file(&list);
        let status = status.map_err(|error| {
            Error::Backend(format!(
                "could not run ffmpeg ({}): {error}; set SHAUL_FFMPEG or install ffmpeg",
                self.binary.display()
            ))
        })?;
        if !status.success() {
            return Err(Error::Backend(format!(
                "ffmpeg exited with {status} while concatenating DASH Periods"
            )));
        }
        Ok(())
    }
}

/// Encoder arguments for a common re-encoded output per container.
fn transcode_codec_args(format: &str) -> &'static [&'static str] {
    if format == "webm" {
        &[
            "-c:v",
            "libvpx-vp9",
            "-crf",
            "30",
            "-b:v",
            "0",
            "-c:a",
            "libopus",
            "-b:a",
            "160k",
        ]
    } else {
        &[
            "-c:v", "libx264", "-preset", "veryfast", "-crf", "20", "-c:a", "aac", "-b:a", "192k",
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transcoding_picks_common_codecs_per_container() {
        let mp4 = transcode_codec_args("mp4");
        assert!(mp4.windows(2).any(|pair| pair == ["-c:v", "libx264"]));
        assert!(mp4.windows(2).any(|pair| pair == ["-c:a", "aac"]));

        let webm = transcode_codec_args("webm");
        assert!(webm.windows(2).any(|pair| pair == ["-c:v", "libvpx-vp9"]));
        assert!(webm.windows(2).any(|pair| pair == ["-c:a", "libopus"]));
    }
}
