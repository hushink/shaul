use std::collections::HashMap;
use std::io::{IsTerminal, Write};
use std::time::{Duration, Instant};

use indicatif::{MultiProgress, ProgressBar, ProgressDrawTarget, ProgressStyle};
use shaul::{DownloadEvent, EventKind};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

use crate::support::{human_bytes, redact_link_text, redact_message, short_id};

/// Replaces control characters so remote filenames cannot inject terminal
/// escape sequences into human-readable output.
pub(crate) fn printable(value: &str) -> String {
    value
        .chars()
        .map(|character| {
            if character.is_control() {
                '\u{FFFD}'
            } else {
                character
            }
        })
        .collect()
}

pub fn spawn(
    json: bool,
    quiet: bool,
    receiver: broadcast::Receiver<DownloadEvent>,
) -> (tokio::task::JoinHandle<()>, CancellationToken) {
    let stop = CancellationToken::new();
    let stop_for_task = stop.clone();
    let handle = tokio::spawn(async move {
        if json {
            render_json(receiver, stop_for_task).await;
        } else if quiet || !std::io::stderr().is_terminal() {
            render_plain(receiver, quiet, stop_for_task).await;
        } else {
            render_progress(receiver, stop_for_task).await;
        }
    });
    (handle, stop)
}

async fn render_json(mut receiver: broadcast::Receiver<DownloadEvent>, stop: CancellationToken) {
    let mut stdout = std::io::stdout();
    loop {
        tokio::select! {
            _ = stop.cancelled() => break,
            received = receiver.recv() => match received {
                Ok(mut event) => {
                    match &mut event.kind {
                        EventKind::TaskAdded { link, .. }
                        | EventKind::TaskStarted { link, .. } => {
                            *link = redact_link_text(link);
                        }
                        EventKind::Warning { message, .. } => {
                            *message = redact_message(message);
                        }
                        EventKind::TaskFailed { error, .. }
                        | EventKind::Retry { error, .. } => {
                            *error = redact_message(error);
                        }
                        _ => {}
                    }
                    if let Ok(line) = serde_json::to_string(&event) {
                        let _ = writeln!(stdout, "{line}");
                        let _ = stdout.flush();
                    }
                }
                Err(broadcast::error::RecvError::Lagged(count)) => {
                    eprintln!("warning: event stream lagged by {count} events");
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    }
}

async fn render_plain(
    mut receiver: broadcast::Receiver<DownloadEvent>,
    quiet: bool,
    stop: CancellationToken,
) {
    let mut progress: HashMap<String, PlainProgress> = HashMap::new();
    loop {
        let received = tokio::select! {
            _ = stop.cancelled() => break,
            received = receiver.recv() => received,
        };
        match received {
            Ok(event) => match event.kind {
                EventKind::TaskStarted { task_id, link } => {
                    if !quiet {
                        eprintln!(
                            "[{}] starting {}",
                            short_id(&task_id),
                            redact_link_text(&link)
                        );
                    }
                }
                EventKind::FileStarted {
                    task_id,
                    file,
                    total_bytes,
                } => {
                    progress.insert(
                        format!("{task_id}:{file}"),
                        PlainProgress {
                            file,
                            task_id,
                            total_bytes,
                            last_bytes: 0,
                            last_print: Instant::now(),
                        },
                    );
                }
                EventKind::Progress {
                    task_id,
                    file,
                    downloaded_bytes,
                    total_bytes,
                } => {
                    if quiet {
                        continue;
                    }
                    let key = format!("{task_id}:{file}");
                    let entry = progress.entry(key).or_insert_with(|| PlainProgress {
                        file,
                        task_id,
                        total_bytes,
                        last_bytes: 0,
                        last_print: Instant::now(),
                    });
                    if let Some(total) = total_bytes {
                        entry.total_bytes = Some(total);
                    }
                    if entry.last_print.elapsed() < Duration::from_secs(1)
                        && downloaded_bytes < entry.total_bytes.unwrap_or(u64::MAX)
                    {
                        continue;
                    }
                    let elapsed = entry.last_print.elapsed().as_secs_f64().max(0.001);
                    let delta = downloaded_bytes.saturating_sub(entry.last_bytes);
                    let speed = (delta as f64 / elapsed) as u64;
                    let total = entry
                        .total_bytes
                        .map(|total| format!(" / {}", human_bytes(total)))
                        .unwrap_or_default();
                    let percent = entry
                        .total_bytes
                        .filter(|total| *total > 0)
                        .map(|total| {
                            format!(" ({:.0}%)", downloaded_bytes as f64 * 100.0 / total as f64)
                        })
                        .unwrap_or_default();
                    eprintln!(
                        "[{}] {}{}{}  {}/s",
                        short_id(&entry.task_id),
                        printable(&entry.file),
                        total,
                        percent,
                        human_bytes(speed)
                    );
                    entry.last_bytes = downloaded_bytes;
                    entry.last_print = Instant::now();
                }
                EventKind::FileCompleted {
                    task_id,
                    file,
                    path,
                    ..
                } => {
                    progress.remove(&format!("{task_id}:{file}"));
                    if !quiet {
                        println!(
                            "[{}] saved {}",
                            short_id(&task_id),
                            printable(&path.to_string_lossy())
                        );
                    }
                }
                EventKind::TaskCompleted {
                    task_id,
                    files,
                    bytes,
                } => {
                    if !quiet {
                        println!(
                            "[{}] completed: {files} file(s), {}",
                            short_id(&task_id),
                            human_bytes(bytes)
                        );
                    }
                }
                EventKind::TaskFailed { task_id, error } => {
                    eprintln!(
                        "[{}] failed: {}",
                        short_id(&task_id),
                        redact_message(&error)
                    );
                }
                EventKind::TaskPaused { task_id } => {
                    if !quiet {
                        println!("[{}] paused", short_id(&task_id));
                    }
                }
                EventKind::TaskCancelled { task_id } => {
                    if !quiet {
                        println!("[{}] cancelled", short_id(&task_id));
                    }
                }
                EventKind::Warning { message, .. } => {
                    eprintln!("warning: {}", redact_message(&message))
                }
                EventKind::ConfigReloaded { generation } if !quiet => {
                    println!("configuration reloaded (generation {generation})");
                }
                _ => {}
            },
            Err(broadcast::error::RecvError::Lagged(count)) => {
                eprintln!("warning: event stream lagged by {count} events");
            }
            Err(broadcast::error::RecvError::Closed) => break,
        }
    }
}

struct PlainProgress {
    task_id: shaul::TaskId,
    file: String,
    total_bytes: Option<u64>,
    last_bytes: u64,
    last_print: Instant,
}

async fn render_progress(
    mut receiver: broadcast::Receiver<DownloadEvent>,
    stop: CancellationToken,
) {
    // Coalesce updates from many concurrent files. Redrawing on every event
    // makes the whole block flicker, especially in Windows terminals.
    let multi = MultiProgress::with_draw_target(ProgressDrawTarget::stderr_with_hz(10));
    let mut bars: HashMap<String, ProgressBar> = HashMap::new();

    loop {
        tokio::select! {
            _ = stop.cancelled() => break,
            received = receiver.recv() => match received {
                Ok(event) => match event.kind {
                    EventKind::TaskStarted { task_id, link } => {
                        let _ = multi.println(format!(
                            "[{}] starting {}",
                            short_id(&task_id),
                            redact_link_text(&link)
                        ));
                    }
                    EventKind::FileStarted {
                        task_id,
                        file,
                        total_bytes,
                    } => {
                        let key = format!("{task_id}:{file}");
                        let pb = bars
                            .entry(key)
                            .or_insert_with(|| new_bar(&multi, &file, total_bytes));
                        if let Some(total) = total_bytes
                            && pb.length() != Some(total)
                        {
                            pb.set_length(total);
                        }
                    }
                    EventKind::Progress {
                        task_id,
                        file,
                        downloaded_bytes,
                        total_bytes,
                    } => {
                        let key = format!("{task_id}:{file}");
                        let pb = bars
                            .entry(key)
                            .or_insert_with(|| new_bar(&multi, &file, total_bytes));
                        if let Some(total) = total_bytes
                            && pb.length() != Some(total)
                        {
                            pb.set_length(total);
                        }
                        if pb.position() != downloaded_bytes {
                            pb.set_position(downloaded_bytes);
                        }
                    }
                    EventKind::FileCompleted {
                        task_id,
                        file,
                        path,
                        ..
                    } => {
                        let key = format!("{task_id}:{file}");
                        if let Some(pb) = bars.remove(&key) {
                            pb.finish_and_clear();
                            multi.remove(&pb);
                        }
                        let _ = multi.println(format!(
                            "[{}] saved {}",
                            short_id(&task_id),
                            printable(&path.to_string_lossy())
                        ));
                    }
                    EventKind::ExtractionStarted {
                        task_id,
                        file,
                        target,
                    } => {
                        let _ = multi.println(format!(
                            "[{}] extracting {} -> {}",
                            short_id(&task_id),
                            printable(&file),
                            printable(&target.to_string_lossy())
                        ));
                    }
                    EventKind::ExtractionCompleted {
                        task_id,
                        target,
                        files_extracted,
                        ..
                    } => {
                        let _ = multi.println(format!(
                            "[{}] extracted {files_extracted} file(s) to {}",
                            short_id(&task_id),
                            printable(&target.to_string_lossy())
                        ));
                    }
                    EventKind::VerificationCompleted {
                        task_id,
                        file,
                        ok: false,
                        actual,
                    } => {
                        let _ = multi.println(format!(
                            "[{}] checksum mismatch for {}: {actual}",
                            short_id(&task_id),
                            printable(&file)
                        ));
                    }
                    EventKind::TaskCompleted {
                        task_id,
                        files,
                        bytes,
                    } => {
                        let _ = multi.println(format!(
                            "[{}] completed: {files} file(s), {}",
                            short_id(&task_id),
                            human_bytes(bytes)
                        ));
                    }
                    EventKind::TaskFailed { task_id, error } => {
                        let _ = multi.println(format!(
                            "[{}] failed: {}",
                            short_id(&task_id),
                            redact_message(&error)
                        ));
                    }
                    EventKind::TaskPaused { task_id } => {
                        let _ = multi.println(format!("[{}] paused", short_id(&task_id)));
                    }
                    EventKind::TaskCancelled { task_id } => {
                        let _ = multi.println(format!("[{}] cancelled", short_id(&task_id)));
                    }
                    EventKind::Warning { message, .. } => {
                        let _ = multi.println(format!("warning: {}", redact_message(&message)));
                    }
                    EventKind::ConfigReloaded { generation } => {
                        let _ =
                            multi.println(format!("configuration reloaded (generation {generation})"));
                    }
                    _ => {}
                },
                Err(broadcast::error::RecvError::Lagged(count)) => {
                    let _ = multi.println(format!("warning: event stream lagged by {count} events"));
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    }

    for (_, pb) in bars {
        pb.finish_and_clear();
    }
}

fn new_bar(multi: &MultiProgress, file: &str, total: Option<u64>) -> ProgressBar {
    // Add the bar to the MultiProgress before configuring it. A standalone
    // ProgressBar draws to stderr as soon as it is ticked or given a message,
    // which would leave a stale 0-byte line next to the managed bar.
    let pb = multi.add(match total {
        Some(total) => ProgressBar::new(total),
        None => ProgressBar::no_length(),
    });
    let template = if total.is_some() {
        "{msg} [{bar:40.cyan/blue}] {bytes}/{total_bytes} {binary_bytes_per_sec} {eta}"
    } else {
        "{msg} {bytes} {binary_bytes_per_sec}"
    };
    let style = ProgressStyle::with_template(template)
        .unwrap_or_else(|_| ProgressStyle::default_bar())
        .progress_chars("=>-");
    pb.set_style(style);
    pb.set_message(printable(file));
    pb
}

#[cfg(test)]
mod tests {
    use super::printable;

    #[test]
    fn replaces_control_characters_for_terminal_output() {
        let rendered = printable("safe\u{1b}[31mtext\nline");
        assert!(!rendered.contains('\u{1b}'));
        assert!(!rendered.contains('\n'));
        assert!(rendered.contains('\u{FFFD}'));
    }
}
