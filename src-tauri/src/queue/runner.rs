use std::collections::VecDeque;
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use tauri::{AppHandle, Manager};
use tokio::io::{AsyncBufReadExt, BufReader};

use crate::i18n;
use crate::process;
use crate::progress;
use crate::queue::events::{LogEvent, ProgressEvent, emit_log, emit_progress, emit_state};
use crate::queue::pump::task_finished;
use crate::queue::store::{TaskState, TaskStore};
use crate::queue::throttle::{PROGRESS_EMIT_INTERVAL, ProgressThrottle};

pub(crate) async fn run_task(app: AppHandle, id: String, exe: PathBuf, argv: Vec<OsString>) {
    let store = app.state::<Arc<TaskStore>>().inner().clone();
    let stderr_tail: Arc<Mutex<VecDeque<String>>> = Arc::new(Mutex::new(VecDeque::new()));

    let spawn_result = process::prepare(&exe, &argv).spawn();
    let mut child = match spawn_result {
        Ok(child) => child,
        Err(error) => {
            store.finish(
                &id,
                TaskState::Failed,
                Some(process::spawn_error("yt-dlp", &exe, &error)),
            );
            if let Some(snapshot) = store.snapshot(&id) {
                emit_state(&app, &snapshot);
            }
            task_finished(&app);
            return;
        }
    };

    if let Some(pid) = child.id() {
        {
            let mut inner = store.inner.lock().unwrap();
            if let Some(entry) = inner.tasks.get_mut(&id) {
                entry.pid = Some(pid);
            }
        }
        if store.is_canceled(&id) {
            process::kill_tree(pid).await;
        }
    }

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    let stdout_job = stdout.map(|stream| {
        let app = app.clone();
        let store = store.clone();
        let id = id.clone();
        tauri::async_runtime::spawn(async move {
            read_stdout(app, store, id, stream).await;
        })
    });

    let stderr_job = stderr.map(|stream| {
        let app = app.clone();
        let store = store.clone();
        let id = id.clone();
        let tail = stderr_tail.clone();
        tauri::async_runtime::spawn(async move {
            read_stderr(app, store, id, stream, tail).await;
        })
    });

    let status = child.wait().await;
    if let Some(job) = stdout_job {
        let _ = job.await;
    }
    if let Some(job) = stderr_job {
        let _ = job.await;
    }

    let canceled = store.is_canceled(&id);
    if canceled {
        store.finish(&id, TaskState::Canceled, None);
    } else if matches!(&status, Ok(s) if s.success()) {
        let hint = bot_check_hint(&stderr_tail.lock().unwrap());
        store.finish_completed(&id, hint);
    } else {
        let reason = failure_reason(&stderr_tail.lock().unwrap())
            .or_else(|| status.err().map(|error| error.to_string()))
            .unwrap_or_else(|| i18n::t("yt-dlp завершился с ошибкой", "yt-dlp failed"));
        store.finish(&id, TaskState::Failed, Some(reason));
    }

    if let Some(snapshot) = store.snapshot(&id) {
        emit_state(&app, &snapshot);
    }
    task_finished(&app);
}

/// Reads one line of child output, decoding it as UTF-8 with replacement.
///
/// `BufRead::lines()` stops with an error at the first byte that is not valid
/// UTF-8. yt-dlp is a console program, so on Windows it writes to the pipe in
/// the system codepage (cp1251 here): a title with `®` or Cyrillic produces
/// bytes like `0xAE`. That closed the stdout pipe mid-download and the running
/// yt-dlp died with `OSError: [Errno 22] Invalid argument`, which is what the
/// queue showed as the failure reason. Line reading must never abort on
/// encoding; `--encoding utf-8` in the arguments keeps the text readable.
async fn next_output_line<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
) -> std::io::Result<Option<String>> {
    let mut raw = Vec::new();
    if reader.read_until(b'\n', &mut raw).await? == 0 {
        return Ok(None);
    }
    Ok(Some(output_line(&raw)))
}

/// Decodes raw line bytes, without the trailing line ending.
pub(crate) fn output_line(raw: &[u8]) -> String {
    let end = raw
        .iter()
        .rposition(|byte| !matches!(byte, b'\n' | b'\r'))
        .map_or(0, |index| index + 1);
    String::from_utf8_lossy(&raw[..end]).into_owned()
}

async fn read_stdout(
    app: AppHandle,
    store: Arc<TaskStore>,
    id: String,
    stream: tokio::process::ChildStdout,
) {
    let mut lines = BufReader::new(stream);
    let mut throttle = ProgressThrottle::new(PROGRESS_EMIT_INTERVAL);
    while let Ok(Some(line)) = next_output_line(&mut lines).await {
        if let Some(parsed) = progress::parse_line(&line) {
            // Always update the snapshot; only the event is rate limited.
            let snapshot = store.apply_progress(
                &id,
                parsed.percent,
                parsed.speed_bps,
                parsed.eta_secs,
                parsed.playlist_index,
                parsed.playlist_count,
            );
            if !throttle.allow(Instant::now()) {
                continue;
            }
            emit_progress(
                &app,
                &ProgressEvent {
                    id: id.clone(),
                    percent: snapshot.as_ref().map_or(parsed.percent, |s| s.percent),
                    speed_bps: snapshot.as_ref().and_then(|s| s.speed_bps),
                    eta_secs: snapshot.as_ref().and_then(|s| s.eta_secs),
                    playlist_index: parsed.playlist_index,
                    playlist_count: parsed.playlist_count,
                },
            );
        } else {
            if let Some(path) = downloaded_path(&line) {
                store.note_destination(&id, &path);
            }
            if is_skip_line(&line) {
                store.mark_skipped(&id);
            }
            emit_log(
                &app,
                &LogEvent {
                    id: id.clone(),
                    line,
                },
            );
        }
    }
}

pub(crate) fn downloaded_path(line: &str) -> Option<PathBuf> {
    let line = line.trim();
    let rest = line.strip_prefix("[download] Destination: ").or_else(|| {
        line.strip_prefix("[download] ")?
            .strip_suffix(" has already been downloaded")
    })?;
    if rest.is_empty() {
        None
    } else {
        Some(PathBuf::from(rest))
    }
}

pub(crate) fn is_skip_line(line: &str) -> bool {
    let line = line.trim();
    line.ends_with("has already been downloaded")
        || line.contains("has already been recorded in the archive")
}

/// YouTube's bot wall: every player client answers `LOGIN_REQUIRED` and the run
/// ends with "Sign in to confirm you're not a bot". The raw line is English and
/// says nothing about what to do, so it is replaced with an actionable hint.
pub(crate) fn is_bot_check(tail: &VecDeque<String>) -> bool {
    tail.iter().any(|line| {
        let line = line.to_ascii_lowercase();
        (line.contains("sign in to confirm") && line.contains("not a bot"))
            || line.contains("login_required")
    })
}

/// The user-visible hint for YouTube's bot wall, if the run ran into it.
fn bot_check_hint(tail: &VecDeque<String>) -> Option<String> {
    is_bot_check(tail).then(|| {
        i18n::t(
            "YouTube требует подтвердить, что вы не робот. Повторите через несколько часов, обновите yt-dlp или смените IP (VPN)",
            "YouTube wants to confirm you're not a bot. Retry in a few hours, update yt-dlp or change your IP (VPN)",
        )
    })
}

/// The user-visible reason for a failed run: either the bot-check hint or the
/// last non-empty stderr line, which is what yt-dlp reports as the error.
pub(crate) fn failure_reason(tail: &VecDeque<String>) -> Option<String> {
    bot_check_hint(tail).or_else(|| {
        tail.iter()
            .rev()
            .find(|line| !line.trim().is_empty())
            .cloned()
    })
}

async fn read_stderr(
    app: AppHandle,
    store: Arc<TaskStore>,
    id: String,
    stream: tokio::process::ChildStderr,
    tail: Arc<Mutex<VecDeque<String>>>,
) {
    let mut lines = BufReader::new(stream);
    while let Ok(Some(line)) = next_output_line(&mut lines).await {
        {
            let mut buffer = tail.lock().unwrap();
            if buffer.len() == 200 {
                buffer.pop_front();
            }
            buffer.push_back(line.clone());
        }
        if line.contains("ERROR:") {
            store.note_error(&id);
        }
        emit_log(
            &app,
            &LogEvent {
                id: id.clone(),
                line,
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_valid_utf8_output_as_is() {
        assert_eq!(output_line("Привет®\n".as_bytes()), "Привет®");
        assert_eq!(
            output_line(b"[download] 100% of 2MiB\r\n"),
            "[download] 100% of 2MiB"
        );
        assert_eq!(output_line(b""), "");
    }

    #[test]
    fn substitutes_bytes_that_are_not_utf8() {
        // cp1251 `®` and `П` are single bytes, not valid UTF-8 on their own.
        assert_eq!(output_line(b"Strat\xae"), "Strat\u{fffd}");
        assert_eq!(output_line(b"\xcf\xf0\xe8"), "\u{fffd}\u{fffd}\u{fffd}");
    }

    /// Regression: the queue used `BufRead::lines()`, which returned an error on
    /// `\xae`, so the reader stopped, the pipe closed and the running yt-dlp
    /// died with `OSError: [Errno 22] Invalid argument`. Reading must continue
    /// through the whole stream.
    #[tokio::test]
    async fn keeps_reading_after_a_line_that_is_not_utf8() {
        let raw: &[u8] = b"[download] Destination: Strat\xae.webm\n[download] 100% of 2MiB\n";
        let mut reader = BufReader::new(raw);

        assert_eq!(
            next_output_line(&mut reader).await.unwrap().as_deref(),
            Some("[download] Destination: Strat\u{fffd}.webm")
        );
        assert_eq!(
            next_output_line(&mut reader).await.unwrap().as_deref(),
            Some("[download] 100% of 2MiB")
        );
        assert_eq!(next_output_line(&mut reader).await.unwrap(), None);
    }
}
