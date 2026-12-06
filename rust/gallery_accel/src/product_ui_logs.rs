//! Operation log, bounded log tail, and recent error log aggregation.

use super::*;

pub const LOG_TAIL_MAX_BYTES: u64 = 256 * 1024;

// ---------------------------------------------------------------------------
// Operation log (UI: GET /api/operation-log)
// ---------------------------------------------------------------------------

pub fn operation_log_response(
    conn: &Connection,
    roots: &MediaRoots,
    limit: Option<i64>,
    error_limit: Option<i64>,
) -> Result<Value> {
    let history_limit = match limit {
        Some(v) if v > 0 => v.min(crate::MAX_OPERATION_LOG_LIMIT),
        _ => crate::DEFAULT_PREVIEW_RECYCLE_LIMIT,
    };
    let err_limit = match error_limit {
        Some(v) if v > 0 => v.min(crate::MAX_RECENT_ERRORS_LIMIT),
        _ => 40,
    };
    let mut hist = operation_history_response(conn, roots, Some(history_limit))?;
    let data_dir = std::env::var("DATA_DIR").unwrap_or_else(|_| "data".into());
    let log_dir = Path::new(&data_dir).join("logs");
    let errors = recent_log_errors(&log_dir, err_limit as usize);
    if let Some(obj) = hist.as_object_mut() {
        obj.insert("errors".into(), json!(errors));
        obj.insert("error_limit".into(), json!(err_limit));
        obj.insert(
            "sources".into(),
            json!({
                "moves": "move_history",
                "folder_renames": "folder_rename_plans.execution_log",
                "errors": log_dir.display().to_string(),
            }),
        );
    }
    Ok(hist)
}

pub fn read_log_tail(
    path: &Path,
    line_limit: usize,
    max_bytes: u64,
) -> io::Result<(Vec<String>, bool)> {
    let max_bytes = max_bytes.clamp(1, LOG_TAIL_MAX_BYTES);
    let mut file = std::fs::File::open(path)?;
    let size = file.metadata()?.len();
    let start = size.saturating_sub(max_bytes);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.take(max_bytes).read_to_end(&mut bytes)?;
    let truncated = start > 0;
    if truncated {
        if let Some(newline) = bytes.iter().position(|byte| *byte == b'\n') {
            bytes.drain(..=newline);
        } else {
            bytes.clear();
        }
    }
    let lines = String::from_utf8_lossy(&bytes)
        .lines()
        .rev()
        .take(line_limit)
        .map(str::to_owned)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    Ok((lines, truncated))
}

pub(super) fn contains_ascii_ignore_case(haystack: &[u8], needle_lower: &[u8]) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    if haystack.len() < needle_lower.len() {
        return false;
    }
    haystack
        .windows(needle_lower.len())
        .any(|window| window.eq_ignore_ascii_case(needle_lower))
}

pub(super) fn is_error_log_line(line: &str) -> bool {
    let bytes = line.as_bytes();
    contains_ascii_ignore_case(bytes, b"[error]")
        || contains_ascii_ignore_case(bytes, b"traceback")
        || contains_ascii_ignore_case(bytes, b"frontend_error")
        || contains_ascii_ignore_case(bytes, b"frontend_rejection")
}

/// A line that belongs to the payload of the error line before it.
///
/// Log messages can be multi-line (a stack trace, a chained Caused by), and
/// only the first line carries the timestamp and the level marker. Treating
/// every continuation as an ordinary line dropped the whole payload from the
/// health endpoint; treating every undated line as a continuation would
/// swallow the legacy lines that follow an old error. Indentation and the
/// standard continuation prefixes distinguish the two shapes.
pub(super) fn is_error_log_continuation(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.len() != line.len()
        || trimmed.starts_with("Caused by:")
        || trimmed.starts_with("note:")
        || trimmed.starts_with("thread '")
}

pub(super) fn extract_log_timestamp_slice(line: &str) -> Option<&str> {
    let start = line.find("20")?;
    let ts = line.get(start..start + 23)?;
    let b = ts.as_bytes();
    if b[4] == b'-'
        && b[7] == b'-'
        && b[10] == b' '
        && b[13] == b':'
        && b[16] == b':'
        && (b[19] == b',' || b[19] == b'.')
        && b[..4].iter().all(u8::is_ascii_digit)
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[8..10].iter().all(u8::is_ascii_digit)
        && b[11..13].iter().all(u8::is_ascii_digit)
        && b[14..16].iter().all(u8::is_ascii_digit)
        && b[17..19].iter().all(u8::is_ascii_digit)
        && b[20..23].iter().all(u8::is_ascii_digit)
    {
        Some(ts)
    } else {
        None
    }
}

pub(super) fn parse_log_timestamp_slice_millis(timestamp: &str) -> Option<i64> {
    use chrono::TimeZone;
    ["%Y-%m-%d %H:%M:%S,%f", "%Y-%m-%d %H:%M:%S.%f"]
        .iter()
        .find_map(|format| chrono::NaiveDateTime::parse_from_str(timestamp, format).ok())
        .and_then(|value| {
            chrono::Local
                .from_local_datetime(&value)
                .earliest()
                .map(|local| local.timestamp_millis())
        })
}

/// Parse a persisted log stamp into epoch millis.
///
/// Every writer (`logging::log_timestamp`, the Python-era logger, the fnOS
/// launcher) serializes LOCAL wall-clock time without an offset, so the text
/// must be interpreted in the configured local timezone. Interpreting it as
/// UTC shifted every line by the host offset and mis-dated the
/// `/api/operation-log` and health recent-errors windows.
pub(super) fn log_line_timestamp_millis(line: &str) -> Option<i64> {
    parse_log_timestamp_slice_millis(extract_log_timestamp_slice(line)?)
}

/// Health-panel errors are only "recent" inside this window. Log files left
/// behind by the pre-Rust stack are never rewritten, so without a window their
/// historical errors resurface in `/api/health` forever.
/// **0 disables the window** and keeps every error.
pub(super) const LOG_ERROR_WINDOW_HOURS_DEFAULT: i64 = 168;

pub(super) fn log_error_window_millis() -> i64 {
    let hours = env_i64(
        "GALLERY_LOG_ERROR_WINDOW_HOURS",
        LOG_ERROR_WINDOW_HOURS_DEFAULT,
    );
    if hours <= 0 {
        return i64::MAX;
    }
    hours.saturating_mul(3_600_000)
}

pub(super) fn now_millis() -> i64 {
    (now() * 1000.0) as i64
}

pub(super) fn collect_file_log_errors(
    path: &Path,
    fallback_timestamp: i64,
) -> Option<Vec<(i64, String)>> {
    let (lines, _truncated) =
        read_log_tail(path, LOG_TAIL_MAX_BYTES as usize, LOG_TAIL_MAX_BYTES).ok()?;
    let mut entries = Vec::new();
    let mut timestamp = fallback_timestamp;
    let mut pending_stamp: Option<String> = None;
    let mut in_error_block = false;
    for line in lines {
        if !in_error_block {
            if let Some(ts_slice) = extract_log_timestamp_slice(&line) {
                pending_stamp = Some(ts_slice.to_string());
            }
            if !is_error_log_line(&line) {
                continue;
            }
            if let Some(raw) = pending_stamp.take() {
                if let Some(parsed) = parse_log_timestamp_slice_millis(&raw) {
                    timestamp = parsed;
                }
            }
            in_error_block = true;
        } else {
            if let Some(value) = log_line_timestamp_millis(&line) {
                timestamp = value;
                // A new timestamped record ends the previous payload block.
                in_error_block = false;
            }
            let continuation = in_error_block && is_error_log_continuation(&line);
            let is_error = is_error_log_line(&line) || continuation;
            if is_error {
                in_error_block = true;
            } else if !is_error_log_continuation(&line) {
                in_error_block = false;
            }
            if !is_error {
                continue;
            }
        }
        let truncated_line = if line.len() <= 500 {
            line
        } else {
            line.chars().take(500).collect::<String>()
        };
        entries.push((timestamp, truncated_line));
    }
    Some(entries)
}

type LogErrorFileCacheEntry = (PathBuf, u64, u128, Vec<(i64, String)>);

pub(super) static LOG_ERROR_FILE_CACHE: OnceLock<Mutex<Vec<LogErrorFileCacheEntry>>> =
    OnceLock::new();

pub fn recent_log_errors(log_dir: &Path, limit: usize) -> Vec<Value> {
    if limit == 0 {
        return Vec::new();
    }
    let cutoff = now_millis().saturating_sub(log_error_window_millis());
    let mut out = Vec::new();
    let mut sequence = 0usize;
    for name in ["gallery.log", "startup.log", "ui-actions.log"] {
        let path = log_dir.join(name);
        let Ok(metadata) = path.metadata() else {
            continue;
        };
        let modified_nanos = metadata
            .modified()
            .ok()
            .and_then(|value| value.duration_since(UNIX_EPOCH).ok())
            .map(|value| value.as_nanos())
            .unwrap_or(0);
        let fallback_timestamp = (modified_nanos / 1_000_000).min(i64::MAX as u128) as i64;

        let entries = {
            let file_len = metadata.len();
            let cache = LOG_ERROR_FILE_CACHE.get_or_init(|| Mutex::new(Vec::new()));
            let cached = cache.lock().ok().and_then(|guard| {
                guard
                    .iter()
                    .find(|(p, len, mtime, _)| {
                        p == &path && *len == file_len && *mtime == modified_nanos
                    })
                    .map(|(_, _, _, items)| items.clone())
            });
            match cached {
                Some(items) => items,
                None => {
                    let Some(parsed) = collect_file_log_errors(&path, fallback_timestamp) else {
                        continue;
                    };
                    if let Ok(mut guard) = cache.lock() {
                        if let Some(slot) = guard.iter_mut().find(|(p, _, _, _)| p == &path) {
                            *slot = (path.clone(), file_len, modified_nanos, parsed.clone());
                        } else {
                            if guard.len() >= 12 {
                                guard.remove(0);
                            }
                            guard.push((path.clone(), file_len, modified_nanos, parsed.clone()));
                        }
                    }
                    parsed
                }
            }
        };

        for (timestamp, line) in entries {
            if timestamp < cutoff {
                continue;
            }
            out.push((
                timestamp,
                sequence,
                json!({
                    "source": name,
                    "line": line,
                }),
            ));
            sequence += 1;
        }
    }
    out.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| right.1.cmp(&left.1)));
    out.truncate(limit);
    out.into_iter().map(|(_, _, value)| value).collect()
}
