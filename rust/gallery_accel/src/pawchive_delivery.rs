//! Pawchive HTTP streaming, staging, folder observation, scheduling, and delivery workers.

use super::*;

/// Deterministic dot-prefixed `.part` path in target's parent so resume reuses the same file
/// while scanners ignore it.
pub(super) fn staging_path_for(target: &Path) -> PathBuf {
    let name = target
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("file");
    let prefix = ".gallery_pawchive_";
    let suffix = ".part";
    let max_stem_bytes = MAX_RENDERED_NAME_BYTES.saturating_sub(prefix.len() + suffix.len());
    let clamped = if name.len() > max_stem_bytes {
        let hash = blake3::hash(name.as_bytes()).to_hex();
        format!(
            "{}_{}",
            clamp_name_bytes(name, max_stem_bytes - 17),
            &hash[..16]
        )
    } else {
        name.to_string()
    };
    target
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(format!("{prefix}{clamped}{suffix}"))
}

pub(super) fn load_resume_validator(
    conn: &Connection,
    file_id: i64,
) -> Result<Option<ResumeValidator>> {
    let raw: Option<String> = query_opt(
        conn,
        "SELECT resume_validator FROM kemono_files WHERE id = ?1",
        params![file_id],
        |row| row.get(0),
    )?;
    Ok(raw
        .as_deref()
        .and_then(ResumeValidator::decode)
        .filter(|known| ResumeValidator::is_usable_value(&known.value)))
}

pub(super) fn current_attempt(conn: &Connection, file_id: i64) -> Result<i64> {
    let attempt: Option<i64> = query_opt(
        conn,
        "SELECT attempt_count FROM kemono_files WHERE id = ?1",
        params![file_id],
        |row| row.get(0),
    )?;
    Ok(attempt.unwrap_or(1))
}

/// Strong validator (`ETag` or RFC-2822 `Last-Modified`) and declared total length gating HTTP 206 resume.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResumeValidator {
    pub value: String,
    pub total_length: u64,
}

impl ResumeValidator {
    pub(super) fn is_strong_etag(value: &str) -> bool {
        value
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .is_some_and(|opaque| {
                opaque
                    .bytes()
                    .all(|byte| byte == 0x21 || (0x23..=0x7e).contains(&byte))
            })
    }

    pub(super) fn is_usable_value(value: &str) -> bool {
        Self::is_strong_etag(value) || chrono::DateTime::parse_from_rfc2822(value).is_ok()
    }

    pub(super) fn from_headers(
        headers: &reqwest::header::HeaderMap,
        total_length: u64,
    ) -> Option<Self> {
        let pick = |name: reqwest::header::HeaderName| {
            headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string)
        };
        // Weak ETags are forbidden in If-Range; fall back to a valid Last-Modified.
        let value = pick(reqwest::header::ETAG)
            .filter(|v| Self::is_strong_etag(v))
            .or_else(|| {
                pick(reqwest::header::LAST_MODIFIED)
                    .filter(|v| chrono::DateTime::parse_from_rfc2822(v).is_ok())
            })?;
        Some(Self {
            value,
            total_length,
        })
    }

    pub(super) fn encode(&self) -> String {
        format!("{}\n{}", self.total_length, self.value)
    }

    pub(super) fn decode(raw: &str) -> Option<Self> {
        let (length, value) = raw.split_once('\n')?;
        Some(Self {
            value: value.to_string(),
            total_length: length.trim().parse().ok()?,
        })
    }
}

#[derive(Debug, Clone)]
pub struct DownloadResult {
    pub staged_path: PathBuf,
    pub bytes_written: u64,
    pub blake3_hash: String,
    pub resumed: bool,
    pub validator: Option<ResumeValidator>,
}

/// Parse `Content-Range: bytes <start>-<end>/<total>`.
pub(super) fn parse_content_range(raw: &str) -> Option<(u64, u64, Option<u64>)> {
    let spec = raw.trim().strip_prefix("bytes ")?;
    let (range_part, total_part) = spec.split_once('/')?;
    let (start, end) = range_part.split_once('-')?;
    let total = match total_part.trim() {
        "*" => None,
        value => Some(value.parse().ok()?),
    };
    Some((start.trim().parse().ok()?, end.trim().parse().ok()?, total))
}

pub(super) fn declared_length(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    headers
        .get(reqwest::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse().ok())
}

async fn discard_part_or_bail(
    part_path: &Path,
    attempt: usize,
    err: impl FnOnce() -> anyhow::Error,
) -> Result<()> {
    let _ = tokio::fs::remove_file(part_path).await;
    if attempt > 1 {
        return Err(err());
    }
    Ok(())
}

/// Download a remote file into a verified `.part` staging file with strong-validator resume,
/// incremental BLAKE3 hashing, and periodic lease renewal.
#[allow(clippy::too_many_arguments)]
pub async fn download_resumable_stream(
    client: &reqwest::Client,
    file_url: &str,
    part_path: &Path,
    roots: &MediaRoots,
    expected_blake3: Option<&str>,
    resume: Option<&ResumeValidator>,
    on_validator: &mut (dyn FnMut(&ResumeValidator) + Send),
    on_lease: &mut (dyn FnMut() + Send),
) -> Result<DownloadResult> {
    use tokio::io::{AsyncWriteExt, BufWriter};

    let resume = resume.filter(|known| ResumeValidator::is_usable_value(&known.value));
    if !path_under_authorized_roots(part_path, roots) {
        return Err(anyhow!(
            "staging path is outside authorized media roots: {:?}",
            part_path
        ));
    }
    let parent = part_path
        .parent()
        .ok_or_else(|| anyhow!("staging path has no parent: {:?}", part_path))?;
    tokio::fs::create_dir_all(parent)
        .await
        .with_context(|| format!("cannot create parent directory {:?}", parent))?;

    let mut attempt = 0;
    loop {
        attempt += 1;
        let existing_len = match tokio::fs::metadata(part_path).await {
            Ok(metadata) if metadata.is_file() => metadata.len(),
            _ => 0,
        };
        let resuming = existing_len > 0 && resume.is_some();
        let mut request = client
            .get(file_url)
            .header(reqwest::header::REFERER, "https://pawchive.pw/");
        if resuming {
            request = request
                .header(reqwest::header::RANGE, format!("bytes={existing_len}-"))
                .header(
                    reqwest::header::IF_RANGE,
                    resume.map(|known| known.value.clone()).unwrap_or_default(),
                );
        }

        crate::pawchive_throttle::pawchive_throttle().wait().await;
        let response = request
            .send()
            .await
            .context("send download request failed")?;
        let status = response.status();

        if status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE {
            discard_part_or_bail(part_path, attempt, || {
                anyhow!(
                    "download failed with HTTP status: {}",
                    reqwest::StatusCode::RANGE_NOT_SATISFIABLE
                )
            })
            .await?;
            continue;
        }
        if status != reqwest::StatusCode::PARTIAL_CONTENT && status != reqwest::StatusCode::OK {
            let retry_after = retry_after_seconds(response.headers());
            if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
                crate::pawchive_throttle::pawchive_throttle().note_rate_limit(retry_after);
            } else if matches!(
                status,
                reqwest::StatusCode::FORBIDDEN | reqwest::StatusCode::UNAUTHORIZED
            ) {
                crate::pawchive_throttle::pawchive_throttle().note_access_denied();
            }
            let suffix = retry_after
                .map(|seconds| format!(" (retry-after: {seconds})"))
                .unwrap_or_default();
            return Err(anyhow!(
                "download failed with HTTP status: {status}{suffix}"
            ));
        }

        crate::pawchive_throttle::pawchive_throttle().note_success();

        let resuming_response = status == reqwest::StatusCode::PARTIAL_CONTENT;
        if resuming_response && !resuming {
            return Err(anyhow!(
                "unsolicited 206 response without a validated resume request"
            ));
        }

        let (total_length, open_offset) = if resuming_response {
            let header = response
                .headers()
                .get(reqwest::header::CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| anyhow!("206 response carried no Content-Range header"))?;
            let (start, end, total) = parse_content_range(header)
                .ok_or_else(|| anyhow!("cannot parse Content-Range header: {header}"))?;
            if start != existing_len {
                discard_part_or_bail(part_path, attempt, || {
                    anyhow!(
                        "server range start {start} does not match staged length {existing_len}"
                    )
                })
                .await?;
                continue;
            }
            if end < start {
                return Err(anyhow!("Content-Range end {end} precedes start {start}"));
            }
            let total = total.ok_or_else(|| {
                anyhow!("server did not declare the artifact length in Content-Range")
            })?;
            if end >= total {
                return Err(anyhow!(
                    "Content-Range end {end} exceeds declared total length {total}"
                ));
            }
            if resume.is_some_and(|known| known.total_length != total) {
                discard_part_or_bail(part_path, attempt, || {
                    anyhow!(
                        "artifact length changed from {} to {total} while resuming",
                        resume.map(|k| k.total_length).unwrap_or(0)
                    )
                })
                .await?;
                continue;
            }
            // Reject proxies that honor Range while ignoring If-Range for a same-length replacement.
            if let Some(known) = resume {
                let validator_header = if ResumeValidator::is_strong_etag(&known.value) {
                    reqwest::header::ETAG
                } else {
                    reqwest::header::LAST_MODIFIED
                };
                if let Some(served) = response
                    .headers()
                    .get(validator_header)
                    .and_then(|v| v.to_str().ok())
                    .map(str::trim)
                    .filter(|v| !v.is_empty() && *v != known.value)
                {
                    discard_part_or_bail(part_path, attempt, || {
                        anyhow!(
                            "artifact version changed while resuming: staged {}, served {}",
                            known.value,
                            served
                        )
                    })
                    .await?;
                    continue;
                }
            }
            if let Some(declared) = declared_length(response.headers()) {
                if declared != end - start + 1 {
                    return Err(anyhow!(
                        "Content-Length {declared} does not match the range {start}-{end}"
                    ));
                }
            }
            (total, existing_len)
        } else {
            let declared = declared_length(response.headers()).ok_or_else(|| {
                anyhow!("server did not declare the artifact length (no Content-Length)")
            })?;
            (declared, 0)
        };

        // Hash verified on-disk prefix off the Tokio worker before appending.
        let (mut hasher, mut bytes_accounted) = if open_offset == 0 {
            let _ = tokio::fs::remove_file(part_path).await;
            (blake3::Hasher::new(), 0u64)
        } else {
            let prefix_path = part_path.to_path_buf();
            let (prefix_hasher, prefix_len) =
                tokio::task::spawn_blocking(move || -> Result<(blake3::Hasher, u64)> {
                    let mut staged = File::open(&prefix_path).with_context(|| {
                        format!(
                            "cannot open staging file for resume hashing: {:?}",
                            prefix_path
                        )
                    })?;
                    let mut hasher = blake3::Hasher::new();
                    hasher.update_reader(&mut staged)?;
                    let read_total = hasher.count();
                    Ok((hasher, read_total))
                })
                .await
                .map_err(|err| anyhow!("resume prefix hash task failed: {err}"))??;
            if prefix_len != open_offset {
                discard_part_or_bail(part_path, attempt, || {
                    anyhow!(
                        "staged prefix length changed from {open_offset} to {prefix_len} before resume"
                    )
                })
                .await?;
                continue;
            }
            (prefix_hasher, prefix_len)
        };

        let mut opts = tokio::fs::OpenOptions::new();
        opts.create(true);
        if open_offset == 0 {
            opts.write(true).truncate(true);
        } else {
            opts.append(true);
        }
        let file = opts
            .open(part_path)
            .await
            .with_context(|| format!("cannot open staging file: {:?}", part_path))?;
        let mut writer = BufWriter::with_capacity(256 * 1024, file);

        // Persist validator before consuming the body so mid-stream disconnects remain resumable.
        let mut validator = ResumeValidator::from_headers(response.headers(), total_length);
        if let Some(known) = validator.as_ref() {
            on_validator(known);
        }
        on_lease();
        let mut last_lease_renewal = std::time::Instant::now();
        let mut stream = response.bytes_stream();
        let mut stream_err: Option<anyhow::Error> = None;
        while let Some(chunk) = stream.next().await {
            match chunk {
                Ok(chunk) => {
                    let next_bytes = bytes_accounted.checked_add(chunk.len() as u64);
                    if next_bytes.is_none_or(|total| total > total_length) {
                        // Drop std handle before unlink so Windows releases the oversized .part.
                        let std_file = writer.into_inner().into_std().await;
                        drop(std_file);
                        let _ = tokio::fs::remove_file(part_path).await;
                        return Err(anyhow!(
                            "download stream exceeded declared length {total_length}"
                        ));
                    }
                    hasher.update(&chunk);
                    bytes_accounted = next_bytes.unwrap_or(total_length);
                    if let Err(err) = writer.write_all(&chunk).await {
                        let _ = writer.flush().await;
                        return Err(err).context("error writing to staging file");
                    }
                    if last_lease_renewal.elapsed() >= LEASE_RENEWAL_INTERVAL {
                        on_lease();
                        last_lease_renewal = std::time::Instant::now();
                    }
                }
                Err(err) => {
                    stream_err =
                        Some(anyhow::Error::new(err).context("error reading download stream"));
                    break;
                }
            }
        }
        if let Err(err) = writer.flush().await {
            if let Some(read_err) = stream_err {
                return Err(read_err);
            }
            return Err(err).context("error writing to staging file");
        }
        let file = writer.into_inner();
        if let Some(read_err) = stream_err {
            let _ = file.sync_all().await;
            return Err(read_err);
        }
        file.sync_all()
            .await
            .context("error syncing staging file")?;
        drop(file);

        let received = tokio::fs::metadata(part_path).await?.len();
        if received != total_length {
            if received > total_length {
                let _ = tokio::fs::remove_file(part_path).await;
            }
            return Err(anyhow!(
                "received {received} bytes but the server declared {total_length}"
            ));
        }
        if bytes_accounted != received {
            let _ = tokio::fs::remove_file(part_path).await;
            return Err(anyhow!(
                "staged byte count {bytes_accounted} does not match file length {received}"
            ));
        }

        let computed_blake3 = hasher.finalize().to_hex().to_string();
        if let Some(expected) = expected_blake3 {
            if !computed_blake3.eq_ignore_ascii_case(expected) {
                let _ = tokio::fs::remove_file(part_path).await;
                return Err(anyhow!(
                    "blake3 hash mismatch: computed {computed_blake3}, expected {expected}"
                ));
            }
        }
        if validator.is_none() && resuming_response {
            validator = resume.cloned();
        }
        return Ok(DownloadResult {
            staged_path: part_path.to_path_buf(),
            bytes_written: received,
            blake3_hash: computed_blake3,
            resumed: resuming_response,
            validator,
        });
    }
}

/// Parent directory of a post's first reserved media target when still inside `artist_dir`.
pub(super) fn reserved_media_dir(
    conn: &Connection,
    post_db_id: i64,
    artist_dir: &Path,
) -> Result<Option<PathBuf>> {
    let reserved: Option<String> = query_opt(
        conn,
        "SELECT target_path FROM kemono_files
             WHERE post_id = ?1 AND TRIM(COALESCE(target_path, '')) <> ''
             ORDER BY id ASC LIMIT 1",
        params![post_db_id],
        |row| row.get(0),
    )?;
    Ok(reserved
        .as_deref()
        .and_then(|p| Path::new(p).parent())
        .filter(|parent| *parent == artist_dir || parent.starts_with(artist_dir))
        .map(Path::to_path_buf))
}

pub(super) fn generated_file_matches(path: &Path, body: &[u8]) -> bool {
    fs::read(path)
        .map(|existing| existing == body)
        .unwrap_or(false)
}

fn write_generated_text_file(
    target_dir: &Path,
    target: &Path,
    body: &str,
    label: &str,
) -> Result<bool> {
    if generated_file_matches(target, body.as_bytes()) {
        return Ok(false);
    }
    let temp_path = target_dir.join(format!(
        ".gallery_publish_{}.part",
        uuid::Uuid::new_v4().simple()
    ));
    let write_res = fs::write(&temp_path, body.as_bytes())
        .with_context(|| format!("cannot write {label} part file: {:?}", temp_path))
        .and_then(|()| {
            crate::ingest_publish::publish_generated_file(&temp_path, target)
                .with_context(|| format!("cannot rename to {label} file: {:?}", target))
        });
    if let Err(err) = write_res {
        let _ = fs::remove_file(&temp_path);
        return Err(err);
    }
    Ok(true)
}

/// Write `content {id}.txt` and `links {title} {id}.txt` atomically into post target directory.
pub fn publish_post_text_files(
    target_dir: &Path,
    post: &PawchivePost,
    naming: &PostNamingContext,
    roots: &MediaRoots,
    download_content: bool,
    download_links: bool,
) -> Result<Vec<PathBuf>> {
    if !download_content && !download_links {
        return Ok(Vec::new());
    }
    if !path_under_authorized_roots(target_dir, roots) {
        return Err(anyhow!(
            "target directory is outside authorized media roots: {:?}",
            target_dir
        ));
    }
    fs::create_dir_all(target_dir)
        .with_context(|| format!("cannot create target directory: {:?}", target_dir))?;

    let mut published = Vec::new();
    let (local_pub, orig_pub) =
        format_post_datetime_display(post.published.as_deref(), Some(&post.service));
    let mut header = format!(
        "Title: {}\nPost ID: {}\n",
        post.title.as_deref().unwrap_or("Untitled"),
        post.id
    );
    if let Some(local) = &local_pub {
        header.push_str(&format!("Published (Local): {local}\n"));
    }
    if let Some(orig) = &orig_pub {
        header.push_str(&format!("Published (Original): {orig}\n"));
    }
    header.push_str(&format!(
        "User ID: {}\nService: {}\n",
        post.user, post.service
    ));

    if download_content {
        if let Some(trimmed) = post
            .content
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let target = target_dir.join(naming.format_content_filename());
            let body = format!("{header}\n=== Content ===\n{trimmed}\n");
            if write_generated_text_file(target_dir, &target, &body, "content")? {
                published.push(target);
            }
        }
    }

    if download_links {
        let ext_links = post
            .content
            .as_deref()
            .map(extract_external_links)
            .unwrap_or_default();
        if !ext_links.is_empty() {
            let target = target_dir.join(naming.format_links_filename());
            let mut body = format!("{header}\n=== External Links ({}) ===\n", ext_links.len());
            for (idx, link_url) in ext_links.iter().enumerate() {
                body.push_str(&format!("{}. {link_url}\n", idx + 1));
            }
            if write_generated_text_file(target_dir, &target, &body, "links")? {
                published.push(target);
            }
        }
    }
    Ok(published)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct FolderObservation {
    pub(super) state: &'static str,
    pub(super) files: usize,
}

pub(super) const OBSERVED_MISSING: &str = "missing";
pub(super) const OBSERVED_EMPTY: &str = "empty";
pub(super) const OBSERVED_CONTENT: &str = "content";
pub(super) const OBSERVED_UNREADABLE: &str = "unreadable";
pub(super) const OBSERVED_AMBIGUOUS: &str = "ambiguous";
pub(super) const FOLDER_SHARED_TEMPLATE: &str = "shared_template";
pub(super) const FOLDER_FROM_TEMPLATE: &str = "template_scoped";
pub(super) const FOLDER_FROM_NAME: &str = "named";
pub(super) const FOLDER_FROM_DAY: &str = "day";
pub(super) const FOLDER_FROM_SIBLING_DAY: &str = "sibling_day";
pub(super) const DAY_FOLDER_REASON: &str = "日期目录存在，按已下载计入";
pub(super) const SIBLING_FOLDER_REASON: &str = "当天目录属于同订阅的另一篇作品，需人工核对";
pub(super) const PAWCHIVE_OBSERVE_MAX_POSTS: usize = 2000;

pub(super) struct ContentScan {
    pub(super) files: usize,
    pub(super) unreadable: bool,
}

pub(super) fn is_archive_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "zip" | "7z" | "rar" | "tar" | "gz"
            )
        })
}

pub(super) fn observe_post_folder_with_mode(
    dir: &Path,
    derived_names: &[String],
    stop_on_first: bool,
) -> FolderObservation {
    match fs::metadata(dir) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => FolderObservation {
            state: OBSERVED_MISSING,
            files: 0,
        },
        Err(_) => FolderObservation {
            state: OBSERVED_UNREADABLE,
            files: 0,
        },
        Ok(metadata) if metadata.is_file() => {
            if is_archive_file(dir) && metadata.len() > 0 {
                FolderObservation {
                    state: OBSERVED_CONTENT,
                    files: 1,
                }
            } else {
                FolderObservation {
                    state: OBSERVED_UNREADABLE,
                    files: 0,
                }
            }
        }
        Ok(metadata) if !metadata.is_dir() => FolderObservation {
            state: OBSERVED_UNREADABLE,
            files: 0,
        },
        Ok(_) => {
            let scan = if stop_on_first {
                has_content_file(dir, derived_names)
            } else {
                count_content_files(dir, derived_names, 0)
            };
            let state = if scan.files > 0 {
                OBSERVED_CONTENT
            } else if scan.unreadable {
                OBSERVED_UNREADABLE
            } else {
                OBSERVED_EMPTY
            };
            FolderObservation {
                state,
                files: scan.files,
            }
        }
    }
}

/// Existence-only folder probe (L5-A4): stops at the first qualifying non-helper content file.
pub(super) fn observe_post_folder_existence(
    dir: &Path,
    derived_names: &[String],
) -> FolderObservation {
    observe_post_folder_with_mode(dir, derived_names, true)
}

/// Read a post's folder with bounded exact content-file counting for display (`observed_files`).
pub(super) fn observe_post_folder(dir: &Path, derived_names: &[String]) -> FolderObservation {
    observe_post_folder_with_mode(dir, derived_names, false)
}

pub(super) fn has_transient_suffix(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".part") || lower.ends_with(".crdownload") || lower.ends_with(".download")
}

pub(super) fn is_helper_file(path: &Path, name: &str, derived_names: &[String]) -> bool {
    let lower = name.to_ascii_lowercase();
    if name.starts_with('.') || has_transient_suffix(name) || lower.ends_with(".crawljob") {
        return true;
    }
    if !derived_names.iter().any(|derived| derived == name)
        && !(lower.ends_with(".txt")
            && (lower.starts_with("content ") || lower.starts_with("links ")))
    {
        return false;
    }
    // Verify generated metadata header (bounded read) so real attachments like "content draft.txt" count.
    if !fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && !m.file_type().is_symlink()) {
        return false;
    }
    let Ok(file) = fs::File::open(path) else {
        return false;
    };
    let mut bytes = Vec::new();
    if std::io::Read::read_to_end(&mut std::io::Read::take(file, 16384), &mut bytes).is_err() {
        return false;
    }
    let header = String::from_utf8_lossy(&bytes).replace("\r\n", "\n");
    let Some((metadata, body)) = header.split_once("\n\n") else {
        return false;
    };
    metadata.starts_with("Title: ")
        && ["Post ID: ", "User ID: ", "Service: "]
            .iter()
            .all(|prefix| {
                metadata.lines().any(|line| {
                    line.strip_prefix(prefix)
                        .is_some_and(|v| !v.trim().is_empty())
                })
            })
        && (body.starts_with("=== Content ===") || body.starts_with("=== External Links ("))
}

pub(super) const MAX_FOLDER_DEPTH: usize = 6;
pub(super) const MAX_FOLDER_ENTRIES: usize = 2000;

pub(super) fn scan_content_files_bounded(
    dir: &Path,
    derived_names: &[String],
    depth: usize,
    budget: &mut usize,
    stop_on_first: bool,
) -> ContentScan {
    if depth > MAX_FOLDER_DEPTH || *budget == 0 {
        return ContentScan {
            files: 0,
            unreadable: true,
        };
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return ContentScan {
            files: 0,
            unreadable: true,
        };
    };
    let mut scan = ContentScan {
        files: 0,
        unreadable: false,
    };
    for entry_res in entries {
        if *budget == 0 {
            scan.unreadable = true;
            break;
        }
        *budget = budget.saturating_sub(1);
        let Ok(entry) = entry_res else {
            scan.unreadable = true;
            continue;
        };
        let name = entry.file_name();
        if is_helper_file(&entry.path(), &name.to_string_lossy(), derived_names) {
            continue;
        }
        let Ok(kind) = entry.file_type() else {
            scan.unreadable = true;
            continue;
        };
        if kind.is_file() {
            match entry.metadata() {
                Ok(meta) if meta.len() > 0 => {
                    scan.files += 1;
                    if stop_on_first {
                        scan.unreadable = false;
                        break;
                    }
                }
                Ok(_) => {}
                Err(_) => scan.unreadable = true,
            }
        } else if kind.is_dir() {
            let child = scan_content_files_bounded(
                &entry.path(),
                derived_names,
                depth + 1,
                budget,
                stop_on_first,
            );
            scan.files += child.files;
            if stop_on_first && scan.files > 0 {
                scan.unreadable = false;
                break;
            }
            if child.unreadable {
                scan.unreadable = true;
            }
        }
    }
    scan
}

pub(super) fn has_content_file(dir: &Path, derived_names: &[String]) -> ContentScan {
    let mut budget = MAX_FOLDER_ENTRIES;
    scan_content_files_bounded(dir, derived_names, 0, &mut budget, true)
}

pub(super) fn count_content_files_bounded(
    dir: &Path,
    derived_names: &[String],
    depth: usize,
    budget: &mut usize,
) -> ContentScan {
    scan_content_files_bounded(dir, derived_names, depth, budget, false)
}

pub(super) fn count_content_files(
    dir: &Path,
    derived_names: &[String],
    depth: usize,
) -> ContentScan {
    let mut budget = MAX_FOLDER_ENTRIES;
    count_content_files_bounded(dir, derived_names, depth, &mut budget)
}

pub(super) fn derived_text_names(naming: &PostNamingContext<'_>) -> Vec<String> {
    vec![
        naming.format_content_filename(),
        naming.format_links_filename(),
    ]
}

pub(super) fn record_folder_observation(
    conn: &Connection,
    post_db_id: i64,
    observation: FolderObservation,
    folder_source: &str,
) -> Result<()> {
    conn.execute(
        "UPDATE kemono_posts
         SET observed_state = ?1, observed_files = ?2, observed_at = ?3, observed_source = ?4
         WHERE id = ?5",
        params![
            observation.state,
            observation.files as i64,
            Utc::now().to_rfc3339(),
            folder_source,
            post_db_id
        ],
    )?;
    Ok(())
}

pub(super) struct PostObserveRow {
    pub(super) post_db_id: i64,
    pub(super) subscription_id: i64,
    pub(super) post_id: String,
    pub(super) service: String,
    pub(super) user_id: String,
    pub(super) artist_name: Option<String>,
    pub(super) title: Option<String>,
    pub(super) published_at: Option<String>,
    pub(super) target_dir: String,
}

pub(super) struct ResolvedFolder {
    #[allow(dead_code)]
    pub(super) path: PathBuf,
    pub(super) source: &'static str,
    pub(super) incomplete: bool,
    pub(super) observation: FolderObservation,
}

impl ResolvedFolder {
    pub(super) fn new(
        path: PathBuf,
        source: &'static str,
        incomplete: bool,
        observation: FolderObservation,
    ) -> Self {
        Self {
            path,
            source,
            incomplete,
            observation,
        }
    }
}

pub(super) struct CandidateDir {
    pub(super) path: PathBuf,
    pub(super) name: String,
}

pub(super) fn list_subdirectories(dir: &Path) -> (Vec<CandidateDir>, bool) {
    match fs::metadata(dir) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return (Vec::new(), true),
        Err(_) => return (Vec::new(), false),
        Ok(metadata) if !metadata.is_dir() => return (Vec::new(), true),
        Ok(_) => {}
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return (Vec::new(), false);
    };
    let mut found = Vec::new();
    let mut complete = true;
    for entry in entries {
        let Ok(entry) = entry else {
            complete = false;
            continue;
        };
        let Ok(kind) = entry.file_type() else {
            complete = false;
            continue;
        };
        let path = entry.path();
        if kind.is_dir() || (kind.is_file() && is_archive_file(&path)) {
            found.push(CandidateDir {
                path,
                name: entry.file_name().to_string_lossy().into_owned(),
            });
        }
    }
    (found, complete)
}

pub(super) fn observation_after_search(
    observation: FolderObservation,
    resolved: &ResolvedFolder,
) -> FolderObservation {
    if resolved.incomplete && observation.state == OBSERVED_MISSING {
        return FolderObservation {
            state: OBSERVED_UNREADABLE,
            files: 0,
        };
    }
    observation
}

/// Whether `name` starts with a plausible calendar date (`YYYYMMDD`, `YYYY[-_.]MM[-_.]DD`, or CJK date).
pub(super) fn looks_like_post_dir(name: &str) -> bool {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.starts_with('.') {
        return false;
    }
    let test_str = if (trimmed.starts_with('[') || trimmed.starts_with('(')) && trimmed.len() > 1 {
        &trimmed[1..]
    } else {
        trimmed
    };
    let bytes = test_str.as_bytes();
    let plausible_date = |year: &[u8], month: &[u8], day: &[u8]| -> bool {
        let parse_num = |d: &[u8]| d.iter().fold(0u32, |acc, b| acc * 10 + (b - b'0') as u32);
        year.len() == 4
            && year.iter().all(u8::is_ascii_digit)
            && !month.is_empty()
            && month.len() <= 2
            && month.iter().all(u8::is_ascii_digit)
            && (1..=12).contains(&parse_num(month))
            && !day.is_empty()
            && day.iter().all(u8::is_ascii_digit)
            && (1..=31).contains(&parse_num(day))
    };
    if bytes.len() >= 8 {
        if bytes[..8].iter().all(u8::is_ascii_digit)
            && plausible_date(&bytes[0..4], &bytes[4..6], &bytes[6..8])
        {
            return true;
        }
        if bytes[0..4].iter().all(u8::is_ascii_digit) && matches!(bytes[4], b'-' | b'_' | b'.') {
            if let Some(rel) = bytes[5..].iter().position(|&b| b == bytes[4]) {
                let second_idx = 5 + rel;
                let day: Vec<u8> = bytes[second_idx + 1..]
                    .iter()
                    .copied()
                    .take_while(u8::is_ascii_digit)
                    .collect();
                if plausible_date(&bytes[0..4], &bytes[5..second_idx], &day) {
                    return true;
                }
            }
        }
    }
    test_str.contains('年')
        && test_str.contains('月')
        && (test_str.contains('日') || test_str.contains('号'))
}

/// Traverse container directories under `target_dir` up to depth 3, skipping post directories.
pub(super) fn collect_search_bases(
    target_dir: &Path,
    rendered_first: Option<&str>,
    year_hint: Option<&str>,
) -> (Vec<PathBuf>, bool) {
    const MAX_CONTAINER_DEPTH: usize = 3;
    const MAX_CONTAINER_BASES: usize = 64;

    let root = target_dir.to_path_buf();
    match fs::metadata(&root) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return (vec![root], true),
        Err(_) => return (vec![root], false),
        Ok(metadata) if !metadata.is_dir() => return (vec![root], true),
        Ok(_) => {}
    }

    let mut bases = vec![root.clone()];
    let mut complete = true;
    let mut visited = std::collections::HashSet::from([root.clone()]);
    let mut queue = std::collections::VecDeque::from([(root.clone(), 0usize)]);

    if let Some(first) = rendered_first.map(str::trim).filter(|s| !s.is_empty()) {
        let nested = root.join(first);
        if nested.is_dir() && visited.insert(nested.clone()) {
            bases.push(nested.clone());
            queue.push_back((nested, 1));
        }
    }

    while let Some((dir, depth)) = queue.pop_front() {
        if bases.len() >= MAX_CONTAINER_BASES {
            complete = false;
            break;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            complete = false;
            continue;
        };
        for entry in entries {
            let Ok(entry) = entry else {
                complete = false;
                continue;
            };
            let Ok(kind) = entry.file_type() else {
                complete = false;
                continue;
            };
            if !kind.is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') || looks_like_post_dir(&name) {
                continue;
            }
            if depth >= MAX_CONTAINER_DEPTH {
                complete = false;
                break;
            }
            let child_path = entry.path();
            if visited.insert(child_path.clone()) {
                if bases.len() >= MAX_CONTAINER_BASES {
                    complete = false;
                    break;
                }
                bases.push(child_path.clone());
                queue.push_back((child_path, depth + 1));
            }
        }
        if bases.len() >= MAX_CONTAINER_BASES {
            complete = false;
            break;
        }
    }

    if !queue.is_empty() {
        complete = false;
    }
    if let Some(year) = year_hint.filter(|y| !y.is_empty()) {
        bases.sort_by_key(|b| {
            if b.to_string_lossy().contains(year) {
                0
            } else if b == &root {
                1
            } else {
                2
            }
        });
    }
    (bases, complete)
}

pub(super) fn resolve_post_folder(
    target_dir: &str,
    naming: &PostNamingContext<'_>,
    template: &str,
    day: &str,
    derived: &[String],
) -> ResolvedFolder {
    resolve_post_folder_with_verified(target_dir, naming, template, day, derived, None)
}

/// Whether `template` distinguishes at least a full date or post identity.
pub(super) fn template_scopes_post(naming: &PostNamingContext<'_>, template: &str) -> bool {
    let rendered = naming.format_folder_path_with_template(template);
    let alternate_id = format!("{}_other", naming.post_id);
    if !naming.post_id.is_empty() {
        let mut other = naming.clone();
        other.post_id = &alternate_id;
        if other.format_folder_path_with_template(template) != rendered {
            return true;
        }
    }
    let parts: Vec<_> = naming.date.split('-').collect();
    if parts.len() != 3 || parts[0].len() != 4 || parts[1].len() != 2 || parts[2].len() != 2 {
        return false;
    }
    (0..3).all(|i| {
        let mut date = parts.clone();
        date[i] = match i {
            0 if parts[0] == "2000" => "2001",
            0 => "2000",
            _ if parts[i] == "01" => "02",
            _ => "01",
        };
        let mut other = naming.clone();
        other.date = date.join("-");
        other.format_folder_path_with_template(template) != rendered
    })
}

fn is_dir_or_archive(path: &Path) -> bool {
    path.is_dir() || (path.is_file() && is_archive_file(path))
}

pub(super) fn resolve_post_folder_with_verified(
    target_dir: &str,
    naming: &PostNamingContext<'_>,
    template: &str,
    day: &str,
    derived: &[String],
    verified_location: Option<&Path>,
) -> ResolvedFolder {
    if let Some(loc) = verified_location.filter(|p| is_dir_or_archive(p)) {
        let obs = observe_post_folder(loc, derived);
        if obs.state == OBSERVED_CONTENT || obs.state == OBSERVED_UNREADABLE {
            return ResolvedFolder::new(loc.to_path_buf(), FOLDER_FROM_NAME, false, obs);
        }
    }

    let base = PathBuf::from(target_dir);
    let rendered = naming.format_folder_path_with_template(template);
    let expected = base.join(&rendered);
    let scoped_template = template_scopes_post(naming, template);
    let mut expected_observation: Option<FolderObservation> = None;
    if is_dir_or_archive(&expected) {
        let obs = observe_post_folder(&expected, derived);
        if (scoped_template && obs.state == OBSERVED_CONTENT) || obs.state == OBSERVED_UNREADABLE {
            return ResolvedFolder::new(expected, FOLDER_FROM_TEMPLATE, false, obs);
        }
        expected_observation = Some(obs);
    }

    let rendered_first = rendered.split('/').find(|part| !part.is_empty());
    let year_hint = day.split('-').next().filter(|y| y.len() == 4);
    let (bases, bases_complete) = collect_search_bases(&base, rendered_first, year_hint);

    let mut incomplete = !bases_complete;
    let mut name_matched: Option<(PathBuf, FolderObservation)> = None;
    let mut day_content_folders: Vec<(PathBuf, FolderObservation)> = Vec::new();
    let mut day_unreadable_folders: Vec<(PathBuf, FolderObservation)> = Vec::new();
    let mut observed_cache: std::collections::HashMap<PathBuf, FolderObservation> =
        std::collections::HashMap::new();

    for candidate_base in &bases {
        let (candidates, complete) = list_subdirectories(candidate_base);
        if !complete {
            incomplete = true;
        }
        for candidate in &candidates {
            let matches_name = folder_entry_matches_post(
                &candidate.name,
                day,
                naming.title,
                Some(naming.post_id),
                derived,
            );
            let matches_day = folder_name_starts_with_day(&candidate.name, day);
            if !matches_name && !matches_day {
                continue;
            }
            let obs = *observed_cache
                .entry(candidate.path.clone())
                .or_insert_with(|| observe_post_folder_existence(&candidate.path, derived));
            if matches_name {
                if obs.state == OBSERVED_CONTENT {
                    let display_obs = observe_post_folder(&candidate.path, derived);
                    return ResolvedFolder::new(
                        candidate.path.clone(),
                        FOLDER_FROM_NAME,
                        incomplete,
                        display_obs,
                    );
                }
                if obs.state == OBSERVED_UNREADABLE {
                    return ResolvedFolder::new(
                        candidate.path.clone(),
                        FOLDER_FROM_NAME,
                        incomplete,
                        obs,
                    );
                }
                if name_matched.is_none() {
                    name_matched = Some((candidate.path.clone(), obs));
                }
            }
            if matches_day {
                if obs.state == OBSERVED_CONTENT {
                    day_content_folders.push((candidate.path.clone(), obs));
                } else if obs.state == OBSERVED_UNREADABLE {
                    day_unreadable_folders.push((candidate.path.clone(), obs));
                }
            }
        }
    }

    if !day_content_folders.is_empty() {
        day_content_folders.sort_by(|a, b| a.0.cmp(&b.0));
        let (path, _) = day_content_folders.remove(0);
        return ResolvedFolder::new(
            path.clone(),
            FOLDER_FROM_DAY,
            incomplete,
            observe_post_folder(&path, derived),
        );
    }
    if !day_unreadable_folders.is_empty() {
        day_unreadable_folders.sort_by(|a, b| a.0.cmp(&b.0));
        let (path, obs) = day_unreadable_folders.remove(0);
        return ResolvedFolder::new(path, FOLDER_FROM_DAY, incomplete, obs);
    }
    if let Some((folder, obs)) = name_matched {
        return ResolvedFolder::new(folder, FOLDER_FROM_NAME, incomplete, obs);
    }
    if !scoped_template && expected_observation.is_some_and(|o| o.state == OBSERVED_CONTENT) {
        return ResolvedFolder::new(
            expected,
            FOLDER_SHARED_TEMPLATE,
            incomplete,
            FolderObservation {
                state: OBSERVED_AMBIGUOUS,
                files: 0,
            },
        );
    }
    ResolvedFolder::new(
        expected,
        FOLDER_FROM_TEMPLATE,
        incomplete,
        expected_observation.unwrap_or(FolderObservation {
            state: OBSERVED_MISSING,
            files: 0,
        }),
    )
}

pub(super) fn folder_name_starts_with_day(folder_name: &str, day: &str) -> bool {
    strip_day_prefix(folder_name, day).is_some()
}

pub(super) fn posts_to_observe(
    conn: &Connection,
    limit: usize,
    only_subscription: Option<i64>,
) -> Result<Vec<PostObserveRow>> {
    // Keep legacy `template` (not `template_scoped`), `day`, `sibling_day`, `shared_template`,
    // and pre-column `DAY_FOLDER_REASON` rows reachable so rule fixes re-evaluate them.
    let sql = format!(
        "SELECT p.id, p.subscription_id, p.post_id, s.service, s.user_id, a.name, p.title,
                p.published_at, s.target_dir
         FROM kemono_posts p
         JOIN kemono_subscriptions s ON s.id = p.subscription_id
         LEFT JOIN artists a ON a.id = s.artist_id
         WHERE (?3 IS NULL OR p.subscription_id = ?3)
           AND (p.assessment_state IN ('pending', 'partial', 'unverified', 'unavailable', 'unassessed', 'external')
            OR p.observed_source IN ('{FOLDER_FROM_DAY}', '{FOLDER_FROM_SIBLING_DAY}', 'template', '{FOLDER_SHARED_TEMPLATE}')
            OR (p.observed_source = '' AND p.assessment_reason = ?2))
         ORDER BY COALESCE(NULLIF(p.observed_at, ''), '1970-01-01T00:00:00Z') ASC, p.id ASC
         LIMIT ?1"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map(
            params![limit as i64, DAY_FOLDER_REASON, only_subscription],
            |row| {
                Ok(PostObserveRow {
                    post_db_id: row.get(0)?,
                    subscription_id: row.get(1)?,
                    post_id: row.get(2)?,
                    service: row.get(3)?,
                    user_id: row.get(4)?,
                    artist_name: row.get(5)?,
                    title: row.get(6)?,
                    published_at: row.get(7)?,
                    target_dir: row.get(8)?,
                })
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

pub(super) enum ObserveRound {
    Completed { observed: usize, truncated: bool },
    Failed,
}

pub(super) fn observe_post_folders(
    pool: &Arc<DbPool>,
    only_subscription: Option<i64>,
) -> ObserveRound {
    let (rows, template) = {
        let conn = match pool.get() {
            Ok(c) => c,
            Err(err) => {
                eprintln!("warning: observe_post_folders: failed to acquire connection: {err}");
                return ObserveRound::Failed;
            }
        };
        let template = get_pawchive_settings(&conn)
            .map(|s| s.folder_template)
            .unwrap_or_default();
        let rows = match posts_to_observe(&conn, PAWCHIVE_OBSERVE_MAX_POSTS + 1, only_subscription)
        {
            Ok(r) => r,
            Err(err) => {
                eprintln!("warning: observe_post_folders: query failed: {err}");
                return ObserveRound::Failed;
            }
        };
        (rows, template)
    };

    let truncated = rows.len() > PAWCHIVE_OBSERVE_MAX_POSTS;
    let mut observed = 0;
    let mut failed = false;
    let mut touched_subscriptions: Vec<i64> = Vec::new();
    for row in rows.iter().take(PAWCHIVE_OBSERVE_MAX_POSTS) {
        let user = row
            .artist_name
            .as_deref()
            .filter(|name| !name.trim().is_empty())
            .unwrap_or(&row.user_id);
        let naming = PostNamingContext::new(
            user,
            row.published_at.as_deref(),
            row.title.as_deref(),
            &row.post_id,
            Some(&row.service),
        )
        .with_identity(&row.user_id, &row.service);
        let derived = derived_text_names(&naming);
        let resolved =
            resolve_post_folder(&row.target_dir, &naming, &template, &naming.date, &derived);
        let observation = observation_after_search(resolved.observation, &resolved);
        let Ok(conn) = pool.get() else {
            failed = true;
            break;
        };
        match record_folder_observation(&conn, row.post_db_id, observation, resolved.source) {
            Ok(()) => {
                observed += 1;
                if !touched_subscriptions.contains(&row.subscription_id) {
                    touched_subscriptions.push(row.subscription_id);
                }
            }
            Err(err) => {
                eprintln!("warning: observe_post_folders: could not record observation: {err}");
                failed = true;
                break;
            }
        }
    }

    if !touched_subscriptions.is_empty() {
        match pool.get() {
            Ok(conn) => {
                let settings = get_pawchive_settings(&conn).unwrap_or_default();
                for subscription_id in touched_subscriptions {
                    if let Err(err) = reassess_subscription(&conn, subscription_id, &settings) {
                        eprintln!(
                            "warning: observe_post_folders: reassess failed for subscription {subscription_id}: {err}"
                        );
                    }
                    if let Err(err) = refresh_subscription_coverage(&conn, subscription_id) {
                        eprintln!(
                            "warning: observe_post_folders: coverage refresh failed for subscription {subscription_id}: {err}"
                        );
                    }
                }
            }
            Err(err) => eprintln!("warning: observe_post_folders: reassess skipped: {err}"),
        }
    }
    if failed {
        return ObserveRound::Failed;
    }
    ObserveRound::Completed {
        observed,
        truncated,
    }
}

pub(super) struct PostFileRow {
    pub(super) id: i64,
    pub(super) remote_path: String,
    pub(super) file_name: String,
    pub(super) file_type: String,
    pub(super) expected_blake3: Option<String>,
    pub(super) status: String,
    pub(super) target_path: String,
    pub(super) next_attempt_at: Option<String>,
    pub(super) present_in_manifest: bool,
    pub(super) source_identity: String,
    pub(super) hash_source: String,
    pub(super) resume_validator: String,
    pub(super) expected_length: Option<i64>,
}

pub(super) fn list_post_files(conn: &Connection, post_db_id: i64) -> Result<Vec<PostFileRow>> {
    let mut stmt = conn.prepare(
        "SELECT id, remote_path, file_name, file_type, expected_blake3, status,
                target_path, next_attempt_at, present_in_manifest,
                COALESCE(source_identity, remote_path),
                COALESCE(hash_source, ''), COALESCE(resume_validator, ''),
                expected_length
         FROM kemono_files WHERE post_id = ?1 ORDER BY id ASC",
    )?;
    let rows = stmt
        .query_map(params![post_db_id], |row| {
            Ok(PostFileRow {
                id: row.get(0)?,
                remote_path: row.get(1)?,
                file_name: row.get(2)?,
                file_type: row.get(3)?,
                expected_blake3: row.get(4)?,
                status: row.get(5)?,
                target_path: row.get(6)?,
                next_attempt_at: row.get(7)?,
                present_in_manifest: row.get::<_, Option<i64>>(8)?.unwrap_or(1) != 0,
                source_identity: row.get(9)?,
                hash_source: row.get(10)?,
                resume_validator: row.get(11)?,
                expected_length: row.get(12)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryErrorClass {
    Network,
    RateLimited,
    AccessDenied,
    NotFound,
    PathConflict,
    Verification,
    Unknown,
}

impl DeliveryErrorClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Network => "network",
            Self::RateLimited => "rate_limited",
            Self::AccessDenied => "access_denied",
            Self::NotFound => "not_found",
            Self::PathConflict => "path_conflict",
            Self::Verification => "verification",
            Self::Unknown => "unknown",
        }
    }

    pub(super) fn backoff_minutes(self, attempt: i64) -> i64 {
        let exponential = 1i64 << (attempt.saturating_sub(1).clamp(0, 9));
        match self {
            Self::Network => (2 * exponential).min(1440),
            Self::RateLimited | Self::PathConflict => 60,
            Self::AccessDenied => 720,
            // Long-tail backoff (1d, 2d, 4d, 8d, 16d, 30d cap) — never retire permanently
            // so files that come back online later are eventually retried.
            Self::NotFound => 1440i64.saturating_mul(exponential).min(30 * 1440),
            Self::Verification => 1440,
            Self::Unknown => 30,
        }
    }
}

pub fn classify_download_error(message: &str) -> DeliveryErrorClass {
    let lower = message.to_lowercase();
    if let Some(code) = http_status_from_message(&lower) {
        return match code {
            401 | 403 => DeliveryErrorClass::AccessDenied,
            404 | 410 => DeliveryErrorClass::NotFound,
            408 | 429 => DeliveryErrorClass::RateLimited,
            500..=599 => DeliveryErrorClass::Network,
            _ => DeliveryErrorClass::Unknown,
        };
    }
    let has = |pats: &[&str]| pats.iter().any(|p| lower.contains(p));
    if has(&["blake3 hash mismatch", "does not match", "content-range"]) {
        DeliveryErrorClass::Verification
    } else if has(&[
        "already exists",
        "outside authorized media roots",
        "has no parent",
        "cannot create parent directory",
    ]) {
        DeliveryErrorClass::PathConflict
    } else if has(&[
        "send download request failed",
        "error reading download stream",
        "timed out",
        "failed to read metadata",
    ]) {
        DeliveryErrorClass::Network
    } else {
        DeliveryErrorClass::Unknown
    }
}

fn parse_marker_number<T: std::str::FromStr>(text: &str, marker: &str) -> Option<T> {
    let rest = text.split(marker).nth(1)?;
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}

pub(super) fn http_status_from_message(lower: &str) -> Option<u16> {
    parse_marker_number(lower, "http status: ")
}

pub(super) fn retry_after_seconds(headers: &reqwest::header::HeaderMap) -> Option<i64> {
    let seconds = headers
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim()
        .parse::<i64>()
        .ok()?;
    (seconds > 0).then(|| seconds.min(24 * 60 * 60))
}

pub(super) fn retry_after_from_message(message: &str) -> Option<i64> {
    parse_marker_number(message, "retry-after: ")
}

pub(super) fn backoff_minutes_for(message: &str, class: DeliveryErrorClass, attempt: i64) -> i64 {
    match retry_after_from_message(message) {
        Some(seconds) => (seconds.clamp(1, 24 * 60 * 60) + 59) / 60,
        None => class.backoff_minutes(attempt),
    }
}

/// Reserve `target_path` inside an IMMEDIATE transaction so concurrent passes cannot pin two rows to one file.
pub(super) fn reserve_target_path(
    conn: &Connection,
    file_id: i64,
    desired: &Path,
) -> Result<PathBuf> {
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let mut target = desired.to_path_buf();
    if target_reserved_by_another(&tx, file_id, &target)? {
        let (post_db_id, source_identity): (i64, String) = tx.query_row(
            "SELECT post_id, source_identity FROM kemono_files WHERE id = ?1",
            params![file_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        target = with_stable_suffix(&target, &target_suffix(post_db_id, &source_identity));
    }
    tx.execute(
        "UPDATE kemono_files SET target_path = ?1, updated_at = ?2 WHERE id = ?3",
        params![target.to_string_lossy(), Utc::now().to_rfc3339(), file_id],
    )?;
    tx.commit()?;
    Ok(target)
}

pub(super) fn target_suffix(post_db_id: i64, source_identity: &str) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(format!("{post_db_id}\n{source_identity}").as_bytes());
    hasher.finalize().to_hex().to_string()[..8].to_string()
}

pub(crate) fn with_stable_suffix(target: &Path, suffix: &str) -> PathBuf {
    let file_name = target
        .file_name()
        .and_then(|v| v.to_str())
        .unwrap_or("file");
    let (raw_stem, extension) =
        super::url_naming::split_bounded_ext(file_name, MAX_RENDERED_NAME_BYTES);
    let raw_stem = if raw_stem.is_empty() {
        "file"
    } else {
        raw_stem
    };
    let budget = MAX_RENDERED_NAME_BYTES.saturating_sub(suffix.len() + 1 + extension.len());
    let stem = super::url_naming::truncate_utf8_bytes(raw_stem, budget);
    target
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(format!("{stem}_{suffix}{extension}"))
}

pub(super) fn target_reserved_by_another(
    conn: &Connection,
    file_id: i64,
    target: &Path,
) -> Result<bool> {
    Ok(query_opt(
        conn,
        "SELECT 1 FROM kemono_files WHERE target_path = ?1 AND target_path != '' AND id != ?2",
        params![target.to_string_lossy().to_string(), file_id],
        |_| Ok(()),
    )?
    .is_some())
}

pub(super) struct ClaimScope {
    pub(super) enabled: bool,
    pub(super) in_range: bool,
    pub(super) settings: PawchiveSettings,
}

pub(super) fn claim_scope(conn: &Connection, post_db_id: i64) -> Result<Option<ClaimScope>> {
    let settings = get_pawchive_settings(conn)?;
    let day_sql = post_day_sql("p", post_source_date_column(conn));
    let query = format!(
        "SELECT s.enabled, s.mode, s.since_date, {day_sql}
         FROM kemono_posts p
         JOIN kemono_subscriptions s ON s.id = p.subscription_id
         WHERE p.id = ?1"
    );
    let Some((subscription_enabled, mode, since_date, day)): Option<(
        i64,
        String,
        Option<String>,
        String,
    )> = query_opt(conn, &query, params![post_db_id], |row| {
        Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
    })?
    else {
        return Ok(None);
    };
    let in_range = match since_date.as_deref().map(str::trim) {
        Some(since) if !since.is_empty() => day.as_str() >= since,
        _ => true,
    };
    Ok(Some(ClaimScope {
        enabled: settings.enabled
            && subscription_enabled != 0
            && SubscriptionMode::parse(&mode).is_auto(),
        in_range,
        settings,
    }))
}

pub(super) const POST_SORT_KEY_SQL: &str = "COALESCE(NULLIF(p.published_at, ''), p.created_at, '')";
pub(super) const ROUND_QUEUE_ORDER_SQL: &str =
    "CASE WHEN sort_key = '' THEN 1 ELSE 0 END, substr(sort_key, 1, 10) ASC, id ASC";
pub(super) const ROUND_ADMISSION_SQL: &str =
    "p.assessment_state IN ('pending', 'partial') AND s.enabled = 1
           AND (?1 = 0 OR s.mode = 'auto')";
pub(super) const PAWCHIVE_ROUND_MAX_POSTS_PER_SUBSCRIPTION: usize = 2000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduledPost {
    pub post_id: i64,
    pub subscription_id: i64,
    pub artist_id: Option<i64>,
    pub day: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoundQueue {
    pub posts: Vec<ScheduledPost>,
    pub outstanding: usize,
}

impl RoundQueue {
    pub fn truncated(&self) -> bool {
        self.posts.len() < self.outstanding
    }
}

/// Fair round-robin schedule across subscriptions, oldest gap first inside each subscription.
pub fn schedule_round_order(conn: &Connection, auto_only: bool) -> Result<RoundQueue> {
    let local_day = post_day_sql("p", post_source_date_column(conn));
    let queued = query_vec(
        conn,
        &format!(
            "SELECT id, subscription_id, artist_id, day
             FROM (
                 SELECT id, subscription_id, artist_id, day, sort_key,
                        ROW_NUMBER() OVER (PARTITION BY subscription_id
                                           ORDER BY {ROUND_QUEUE_ORDER_SQL}) AS rank
                 FROM (
                     SELECT p.id AS id, p.subscription_id AS subscription_id,
                            s.artist_id AS artist_id,
                            NULLIF({local_day}, '') AS day,
                            {POST_SORT_KEY_SQL} AS sort_key
                     FROM kemono_posts p
                     JOIN kemono_subscriptions s ON s.id = p.subscription_id
                     WHERE {ROUND_ADMISSION_SQL}
                 )
             )
             WHERE rank <= ?2
             ORDER BY {ROUND_QUEUE_ORDER_SQL}"
        ),
        params![
            auto_only as i64,
            PAWCHIVE_ROUND_MAX_POSTS_PER_SUBSCRIPTION as i64
        ],
        |row| {
            Ok(ScheduledPost {
                post_id: row.get(0)?,
                subscription_id: row.get(1)?,
                artist_id: row.get(2)?,
                day: row.get(3)?,
            })
        },
    )?;

    let mut groups: Vec<Vec<ScheduledPost>> = Vec::new();
    let mut slot: std::collections::HashMap<i64, usize> = std::collections::HashMap::new();
    for post in queued {
        let index = *slot.entry(post.subscription_id).or_insert_with(|| {
            groups.push(Vec::new());
            groups.len() - 1
        });
        groups[index].push(post);
    }

    let turns = groups.iter().map(Vec::len).max().unwrap_or(0);
    let mut posts = Vec::new();
    for turn in 0..turns {
        for group in &groups {
            if let Some(post) = group.get(turn) {
                posts.push(post.clone());
            }
        }
    }

    let outstanding: i64 = conn.query_row(
        &format!(
            "SELECT COUNT(*) FROM kemono_posts p
             JOIN kemono_subscriptions s ON s.id = p.subscription_id
             WHERE {ROUND_ADMISSION_SQL}"
        ),
        params![auto_only as i64],
        |row| row.get(0),
    )?;
    Ok(RoundQueue {
        posts,
        outstanding: outstanding.max(0) as usize,
    })
}

/// Restore ledger evidence for files already published on disk whose BLAKE3 matches `download_publish_jobs`.
pub(super) fn reconcile_published_files(conn: &Connection, roots: &MediaRoots) -> Result<usize> {
    let stale_cutoff =
        (Utc::now() - chrono::Duration::minutes(DOWNLOAD_CLAIM_LEASE_MINUTES)).to_rfc3339();
    let rows: Vec<(i64, String, i64, i64, String, String)> = query_vec(
        conn,
        "SELECT f.id, j.target_path, j.expected_length, j.id, j.expected_blake3,
                    f.source_identity
             FROM kemono_files f
             JOIN kemono_posts p ON p.id = f.post_id
             JOIN download_publish_jobs j
                  ON j.engine = 'pawchive'
                 AND j.source_job_id = p.post_id || ':' || f.id
                 AND j.source_identity = COALESCE(NULLIF(f.source_identity, ''), f.remote_path)
                 AND j.manifest_version = p.manifest_version
                 AND j.stage IN ('published', 'ingested')
             WHERE f.status != 'done'
               AND (f.claimed_by = '' OR f.claimed_by IS NULL
                    OR f.claimed_at IS NULL OR f.claimed_at < ?1)",
        params![stale_cutoff],
        |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
            ))
        },
    )?;

    let mut restored = 0;
    for (file_id, target_path, expected_length, job_id, expected_blake3, source_identity) in rows {
        let target = PathBuf::from(&target_path);
        // read_file_digest rejects symlinks and non-regular files.
        if !path_under_authorized_roots(&target, roots)
            || !read_file_digest(&target)
                .map(|digest| digest.eq_ignore_ascii_case(expected_blake3.trim()))
                .unwrap_or(false)
        {
            continue;
        }
        conn.execute(
            "UPDATE kemono_files
             SET status = 'done', delivery_source = 'download', publish_job_id = ?1,
                 target_path = ?2, expected_length = ?3, expected_blake3 = ?6, local_hash = ?6,
                 integrity = 'verified', hash_source = 'local', verified_at = ?4,
                 claimed_at = NULL, claimed_by = '', claim_token = claim_token + 1,
                 resume_validator = '', error_message = NULL, error_class = '',
                 next_attempt_at = NULL, updated_at = ?4
             WHERE id = ?5 AND source_identity = ?7
               AND (claimed_by = '' OR claimed_by IS NULL
                    OR claimed_at IS NULL OR claimed_at < ?8)",
            params![
                job_id,
                target_path,
                expected_length,
                Utc::now().to_rfc3339(),
                file_id,
                expected_blake3,
                source_identity,
                stale_cutoff,
            ],
        )?;
        restored += 1;
    }
    Ok(restored)
}

#[derive(Clone, Debug)]
pub(super) struct DownloadClaim {
    pub(super) owner: String,
    pub(super) attempt_scope: Option<String>,
}

impl DownloadClaim {
    pub(super) fn new(attempt_scope: Option<&str>) -> Self {
        Self {
            owner: match attempt_scope {
                Some(attempt_id) => format!("dl:{attempt_id}:{}", uuid::Uuid::new_v4().simple()),
                None => format!("dl_{}", uuid::Uuid::new_v4().simple()),
            },
            attempt_scope: attempt_scope.map(str::to_string),
        }
    }

    pub(super) fn owner(&self) -> &str {
        &self.owner
    }

    pub(super) fn claim(&self, conn: &Connection, file_id: i64) -> Result<Option<i64>> {
        let lease_cutoff =
            (Utc::now() - Duration::minutes(DOWNLOAD_CLAIM_LEASE_MINUTES)).to_rfc3339();
        let same_attempt_pattern = self
            .attempt_scope
            .as_deref()
            .map(|attempt_id| format!("dl:{attempt_id}:%"));
        Ok(query_opt(
            conn,
            "UPDATE kemono_files
                 SET status = CASE WHEN status = 'done' THEN 'done' ELSE 'downloading' END,
                     claimed_at = ?1, claimed_by = ?2,
                     claim_token = claim_token + 1, attempt_count = attempt_count + 1,
                     updated_at = ?1
                 WHERE id = ?3
                   AND (claimed_by IS NULL OR claimed_by = ''
                        OR claimed_at IS NULL OR claimed_at < ?4
                        OR claimed_by = ?2
                        OR (?5 IS NOT NULL AND claimed_by LIKE ?5))
                 RETURNING claim_token",
            params![
                Utc::now().to_rfc3339(),
                self.owner,
                file_id,
                lease_cutoff,
                same_attempt_pattern
            ],
            |row| row.get::<_, i64>(0),
        )?)
    }
}

pub(super) fn still_claimed(
    conn: &Connection,
    file_id: i64,
    claim: &DownloadClaim,
    token: i64,
) -> Result<bool> {
    let held: Option<i64> = query_opt(
        conn,
        "SELECT claim_token FROM kemono_files WHERE id = ?1 AND claimed_by = ?2",
        params![file_id, claim.owner()],
        |row| row.get(0),
    )?;
    Ok(held == Some(token))
}

pub(super) fn settle_claimed_file(
    conn: &Connection,
    file_id: i64,
    claim: &DownloadClaim,
    token: i64,
    assignments: &str,
    mut values: Vec<rusqlite::types::Value>,
) -> Result<bool> {
    let sql = format!(
        "UPDATE kemono_files
         SET {assignments}, claimed_at = NULL, claimed_by = ''
         WHERE id = ? AND claimed_by = ? AND claim_token = ?"
    );
    values.push(file_id.into());
    values.push(claim.owner().to_string().into());
    values.push(token.into());
    Ok(conn.execute(&sql, rusqlite::params_from_iter(values))? == 1)
}

pub(super) const LEASE_RENEWAL_INTERVAL: std::time::Duration =
    std::time::Duration::from_secs(5 * 60);
pub(super) const DOWNLOAD_CLAIM_LEASE_MINUTES: i64 = 60;

pub(super) fn reset_stale_download_claims(conn: &Connection, lease_minutes: i64) -> Result<usize> {
    let cutoff = (Utc::now() - Duration::minutes(lease_minutes.max(1))).to_rfc3339();
    Ok(conn.execute(
        "UPDATE kemono_files
         SET status = 'pending', claimed_at = NULL, claimed_by = '',
             claim_token = claim_token + 1, updated_at = ?1
         WHERE status = 'downloading' AND (claimed_at IS NULL OR claimed_at < ?2)",
        params![Utc::now().to_rfc3339(), cutoff],
    )?)
}

pub(super) fn attempt_state(conn: &Connection, attempt_id: &str) -> Result<Option<String>> {
    Ok(query_opt(
        conn,
        "SELECT state FROM pawchive_attempts WHERE attempt_id = ?1",
        params![attempt_id],
        |row| row.get::<_, String>(0),
    )?)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CancelOutcome {
    Cancelled { posts: i64 },
    AlreadyCancelled,
    AlreadyFinished,
    Unknown,
}

pub fn cancel_attempt(conn: &Connection, attempt_id: &str) -> Result<CancelOutcome> {
    let Some(state) = attempt_state(conn, attempt_id)? else {
        return Ok(CancelOutcome::Unknown);
    };
    match state.as_str() {
        "cancelled" => Ok(CancelOutcome::AlreadyCancelled),
        "done" => Ok(CancelOutcome::AlreadyFinished),
        _ => {
            let now = Utc::now().to_rfc3339();
            let tx = crate::db::begin_immediate_tx(conn)?;
            let changed = tx.execute(
                "UPDATE pawchive_attempts SET state = 'cancelled', updated_at = ?1
                 WHERE attempt_id = ?2 AND state NOT IN ('done', 'cancelled')",
                params![now, attempt_id],
            )?;
            if changed == 0 {
                drop(tx);
                return Ok(match attempt_state(conn, attempt_id)?.as_deref() {
                    Some("cancelled") => CancelOutcome::AlreadyCancelled,
                    Some("done") => CancelOutcome::AlreadyFinished,
                    _ => CancelOutcome::Unknown,
                });
            }
            let posts = tx.execute(
                "UPDATE pawchive_attempt_posts SET state = 'cancelled', updated_at = ?1
                 WHERE attempt_id = ?2 AND state IN ('queued', 'failed', 'conflict', 'running')",
                params![now, attempt_id],
            )? as i64;
            tx.commit()?;
            Ok(CancelOutcome::Cancelled { posts })
        }
    }
}

pub async fn download_post_files(
    pool: &Arc<DbPool>,
    client: &reqwest::Client,
    post_db_id: i64,
    artist_dir: &Path,
    roots: &MediaRoots,
) -> Result<usize> {
    let settings = {
        let conn = pool.get()?;
        get_pawchive_settings(&conn).unwrap_or_default()
    };
    download_post_files_with_settings(pool, client, post_db_id, artist_dir, roots, &settings).await
}

pub async fn download_post_files_with_settings(
    pool: &Arc<DbPool>,
    client: &reqwest::Client,
    post_db_id: i64,
    artist_dir: &Path,
    roots: &MediaRoots,
    settings: &PawchiveSettings,
) -> Result<usize> {
    download_post_files_scoped(
        pool,
        client,
        post_db_id,
        artist_dir,
        roots,
        settings,
        DownloadPostPolicy::Automatic,
    )
    .await
    .map(|report| report.fetched)
}
