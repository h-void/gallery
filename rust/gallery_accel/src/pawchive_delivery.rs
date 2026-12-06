//! Pawchive HTTP streaming, staging, folder observation, scheduling, and delivery workers.

use super::*;

/// The private part file a resource is received into.
/// Deterministic per target so an interrupted receive resumes into the same
/// file, and dot-prefixed so the scanner and the media index ignore it. The
/// final name is only ever created by the publish step.
pub(super) fn staging_path_for(target: &Path) -> PathBuf {
    let name = target
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("file");
    let prefix = ".gallery_pawchive_";
    let suffix = ".part";
    let max_stem_bytes = MAX_RENDERED_NAME_BYTES.saturating_sub(prefix.len() + suffix.len());
    // Truncating alone makes different long targets share a resumable part.
    // Keep short names compatible; bind a shortened name to its full target.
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
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    parent.join(format!("{prefix}{clamped}{suffix}"))
}

/// The validator recorded for a resource's partial receive, if any.
pub(super) fn load_resume_validator(
    conn: &Connection,
    file_id: i64,
) -> Result<Option<ResumeValidator>> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT resume_validator FROM kemono_files WHERE id = ?1",
            params![file_id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(raw
        .as_deref()
        .and_then(ResumeValidator::decode)
        .filter(|known| ResumeValidator::is_usable_value(&known.value)))
}

/// How many times this resource has been attempted, for the backoff curve.
pub(super) fn current_attempt(conn: &Connection, file_id: i64) -> Result<i64> {
    // A missing row and a failed read are different facts: the first retry is
    // attempt 1 for a row that is gone, but a database error used to collapse
    // into the same answer and silently reset the backoff curve of a resource
    // that had been failing for days.
    let attempt: Option<i64> = conn
        .query_row(
            "SELECT attempt_count FROM kemono_files WHERE id = ?1",
            params![file_id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(attempt.unwrap_or(1))
}

/// Which version of a remote artifact a partial file belongs to.
///
/// A `206` can only be appended to a partial file when the server proves it is
/// still serving the same version. Without that proof two different versions get
/// concatenated and the result is a file that never existed upstream, so a
/// resume without one of these is refused and the receive starts over.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResumeValidator {
    /// `ETag` (preferred) or `Last-Modified`, exactly as the server sent it.
    pub value: String,
    /// Full artifact length the server declared.
    pub total_length: u64,
}

impl ResumeValidator {
    pub(super) fn is_strong_etag(value: &str) -> bool {
        value
            .strip_prefix('"')
            .and_then(|value| value.strip_suffix('"'))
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
                .and_then(|value| value.to_str().ok())
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        };
        // A weak ETag can describe different bytes and is forbidden in
        // If-Range. Fall back to a valid modification date, or start over.
        let value = pick(reqwest::header::ETAG)
            .filter(|value| Self::is_strong_etag(value))
            .or_else(|| {
                pick(reqwest::header::LAST_MODIFIED)
                    .filter(|value| chrono::DateTime::parse_from_rfc2822(value).is_ok())
            })?;
        Some(Self {
            value,
            total_length,
        })
    }

    /// Ledger form: the declared length and the validator on two lines, so the
    /// stored value can be compared without a second column.
    pub(super) fn encode(&self) -> String {
        format!("{}\n{}", self.total_length, self.value)
    }

    pub(super) fn decode(raw: &str) -> Option<Self> {
        let (length, value) = raw.split_once('\n')?;
        // Keep historical weak/empty values readable for evidence reporting;
        // the resume boundary separately rejects them as request validators.
        Some(Self {
            value: value.to_string(),
            total_length: length.trim().parse().ok()?,
        })
    }
}

/// Outcome of a resumable receive. The bytes are staged, not published: the
/// share is only touched by the shared publish protocol.
#[derive(Debug, Clone)]
pub struct DownloadResult {
    pub staged_path: PathBuf,
    pub bytes_written: u64,
    pub blake3_hash: String,
    pub resumed: bool,
    /// What to resume with next time, when the server offers a validator.
    pub validator: Option<ResumeValidator>,
}

/// `Content-Range: bytes <start>-<end>/<total>`.
pub(super) fn parse_content_range(raw: &str) -> Option<(u64, u64, Option<u64>)> {
    let spec = raw.trim().strip_prefix("bytes ")?;
    let (range_part, total_part) = spec.split_once('/')?;
    let (start, end) = range_part.split_once('-')?;
    let start: u64 = start.trim().parse().ok()?;
    let end: u64 = end.trim().parse().ok()?;
    let total = match total_part.trim() {
        "*" => None,
        value => Some(value.parse().ok()?),
    };
    Some((start, end, total))
}

pub(super) fn declared_length(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    headers
        .get(reqwest::header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse().ok())
}

/// Download a remote file into a private part file, verified.
///
/// One attempt at resuming is made, and only with a validator from the earlier
/// response. A `206` whose declared start, length or total does not line up with
/// what is already on disk is not appended to: the partial file is discarded and
/// the artifact is received again from zero. The result is staged; publishing it
/// is the caller's job.
///
/// `on_validator` is called with the version tags and declared length as soon as
/// they are known and *before* the body is read. That is the only moment at
/// which they can still be recorded: a first response that disconnects halfway
/// through used to leave a part file with no validator, so the next round could
/// not resume and fetched the whole artifact again.
///
/// `on_lease` renews the caller's claim while the body streams: it is invoked
/// once before the body and then roughly every `LEASE_RENEWAL_INTERVAL`, so a
/// receive that outlives the reclaim window does not have its row — and its
/// part file — handed to a second pass mid-write.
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

    // Validate direct callers as well as decoded ledger values from older
    // versions, which could have persisted a weak or malformed validator.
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
        // Resume only when a validator pins the version already on disk.
        let resuming = existing_len > 0 && resume.is_some();
        let mut request = client
            .get(file_url)
            .header(reqwest::header::REFERER, "https://pawchive.pw/");
        if resuming {
            request = request.header(reqwest::header::RANGE, format!("bytes={existing_len}-"));
            request = request.header(
                reqwest::header::IF_RANGE,
                resume.map(|known| known.value.clone()).unwrap_or_default(),
            );
        }

        // Every request to the source is paced here, where the manual task and
        // the automatic round both come through: the source answers a burst
        // with 429 and then refuses the round for hours, so the spacing belongs
        // at the request, not at the loop above it.
        crate::pawchive_throttle::pawchive_throttle().wait().await;
        let response = request
            .send()
            .await
            .context("send download request failed")?;
        let status = response.status();

        if status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE {
            // The part is at or past the artifact's length: whatever it is, it
            // cannot be appended to.
            let _ = tokio::fs::remove_file(part_path).await;
            if attempt > 1 {
                return Err(anyhow!(
                    "download failed with HTTP status: {}",
                    reqwest::StatusCode::RANGE_NOT_SATISFIABLE
                ));
            }
            continue;
        }
        if status != reqwest::StatusCode::PARTIAL_CONTENT && status != reqwest::StatusCode::OK {
            // A source that states how long to wait is obeyed. Dropping the
            // header made the caller fall back to a fixed delay, which is
            // exactly the hammering a rate limiter is asking to stop.
            let retry_after = retry_after_seconds(response.headers());
            if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
                // The whole round stands down, not just this resource. The next
                // file in the queue would be refused for the same reason, and
                // asking for it anyway is what turned a wait into a ban.
                crate::pawchive_throttle::pawchive_throttle().note_rate_limit(retry_after);
            } else if status == reqwest::StatusCode::FORBIDDEN
                || status == reqwest::StatusCode::UNAUTHORIZED
            {
                crate::pawchive_throttle::pawchive_throttle().note_access_denied();
            }
            let suffix = match retry_after {
                Some(seconds) => format!(" (retry-after: {seconds})"),
                None => String::new(),
            };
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

        // Work out the artifact's true length before writing anything.
        let (total_length, open_offset) = if resuming_response {
            let header = response
                .headers()
                .get(reqwest::header::CONTENT_RANGE)
                .and_then(|value| value.to_str().ok())
                .ok_or_else(|| anyhow!("206 response carried no Content-Range header"))?;
            let (start, end, total) = parse_content_range(header)
                .ok_or_else(|| anyhow!("cannot parse Content-Range header: {header}"))?;
            if start != existing_len {
                let _ = tokio::fs::remove_file(part_path).await;
                if attempt > 1 {
                    return Err(anyhow!(
                        "server range start {start} does not match staged length {existing_len}"
                    ));
                }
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
            // The resource changed under us: the staged bytes belong to another
            // version and must never be joined to this one.
            if resume.is_some_and(|known| known.total_length != total) {
                let _ = tokio::fs::remove_file(part_path).await;
                if attempt > 1 {
                    return Err(anyhow!(
                        "artifact length changed from {} to {total} while resuming",
                        resume.map(|known| known.total_length).unwrap_or(0)
                    ));
                }
                continue;
            }
            // A same-length replacement is the sneaky case: every range number
            // lines up while the bytes belong to another version. If-Range
            // asked for exactly this proof, but a proxy that honors Range
            // while ignoring If-Range would otherwise have its replacement
            // appended to the staged bytes and published as verified.
            if let Some(known) = resume {
                // A changed validator of the requested kind invalidates the prefix,
                // even if the served ETag is weak and cannot be saved for a
                // later resume. Do not mistake an unusable value for absence.
                let validator_header = if ResumeValidator::is_strong_etag(&known.value) {
                    reqwest::header::ETAG
                } else {
                    reqwest::header::LAST_MODIFIED
                };
                if let Some(served) = response
                    .headers()
                    .get(validator_header)
                    .and_then(|value| value.to_str().ok())
                    .map(str::trim)
                    .filter(|value| !value.is_empty() && *value != known.value)
                {
                    let _ = tokio::fs::remove_file(part_path).await;
                    if attempt > 1 {
                        return Err(anyhow!(
                            "artifact version changed while resuming: staged {}, served {}",
                            known.value,
                            served
                        ));
                    }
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

        // Compute BLAKE3 incrementally while streaming: for a resumed file,
        // hash only the verified on-disk prefix once off the Tokio worker
        // before appending, avoiding a full post-sync re-read of the file.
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
                    let mut buffer = [0u8; 64 * 1024];
                    let mut read_total = 0u64;
                    loop {
                        let read = staged.read(&mut buffer)?;
                        if read == 0 {
                            break;
                        }
                        hasher.update(&buffer[..read]);
                        read_total = read_total.saturating_add(read as u64);
                    }
                    Ok((hasher, read_total))
                })
                .await
                .map_err(|err| anyhow!("resume prefix hash task failed: {err}"))??;
            if prefix_len != open_offset {
                let _ = tokio::fs::remove_file(part_path).await;
                if attempt > 1 {
                    return Err(anyhow!(
                        "staged prefix length changed from {open_offset} to {prefix_len} before resume"
                    ));
                }
                continue;
            }
            (prefix_hasher, prefix_len)
        };

        let file = if open_offset == 0 {
            tokio::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(part_path)
                .await
        } else {
            tokio::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(part_path)
                .await
        }
        .with_context(|| format!("cannot open staging file: {:?}", part_path))?;
        let mut writer = BufWriter::with_capacity(256 * 1024, file);

        // Read the version tags before the body is consumed by the stream, and
        // record them there and then: everything below this line can fail with
        // the part file already on disk.
        let mut validator = ResumeValidator::from_headers(response.headers(), total_length);
        if let Some(known) = validator.as_ref() {
            on_validator(known);
        }
        // Renewed here and periodically below: the reclaim window is minutes,
        // and a slow link on a large file runs for hours.
        on_lease();
        let mut last_lease_renewal = std::time::Instant::now();
        let mut stream = response.bytes_stream();
        let mut stream_err: Option<anyhow::Error> = None;
        while let Some(chunk) = stream.next().await {
            match chunk {
                Ok(chunk) => {
                    let next_bytes = bytes_accounted.checked_add(chunk.len() as u64);
                    if next_bytes.is_none_or(|total| total > total_length) {
                        // Close the file handle synchronously before unlinking so
                        // Windows does not reject deletion of the oversized .part.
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
        // Always flush any buffered bytes so a mid-stream disconnect leaves
        // every received byte durably on disk for the next resume attempt.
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
        // The declared length is the only proof the artifact is whole; a
        // truncated transfer that stops early must not be published.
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

        // A resumed response can omit the validator; keep the one that proved
        // the version instead of losing it.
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

/// The directory a post's media already occupies, from its first reserved path.
///
/// A resource's target is reserved once and reused on every retry, so it also
/// records where the work was being published when the artist was moved or when
/// the folder template changed. The generated documents belong beside the media,
/// and writing them to the freshly rendered folder instead is what split one
/// work across two directories.
///
/// Only a reservation inside the artist's own tree is followed: a path outside
/// it is a stale reservation the artist move has not reached, and putting the
/// documents there would file them outside the artist.
pub(super) fn reserved_media_dir(
    conn: &Connection,
    post_db_id: i64,
    artist_dir: &Path,
) -> Result<Option<PathBuf>> {
    let reserved: Option<String> = conn
        .query_row(
            "SELECT target_path FROM kemono_files
             WHERE post_id = ?1 AND TRIM(COALESCE(target_path, '')) <> ''
             ORDER BY id ASC
             LIMIT 1",
            params![post_db_id],
            |row| row.get(0),
        )
        .optional()?;
    let Some(reserved) = reserved else {
        return Ok(None);
    };
    let Some(parent) = Path::new(&reserved).parent() else {
        return Ok(None);
    };
    if parent != artist_dir && !parent.starts_with(artist_dir) {
        return Ok(None);
    }
    Ok(Some(parent.to_path_buf()))
}

/// Whether `path` already holds exactly `body`.
///
/// Used by the generated text files to decide whether there is anything to
/// write: a read error answers `false`, and the caller then rewrites the file,
/// which is the safe direction for a document derived from the post body.
pub(super) fn generated_file_matches(path: &Path, body: &[u8]) -> bool {
    fs::read(path)
        .map(|existing| existing == body)
        .unwrap_or(false)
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

    let append_metadata_header = |formatted: &mut String| {
        formatted.push_str(&format!(
            "Title: {}\n",
            post.title.as_deref().unwrap_or("Untitled")
        ));
        formatted.push_str(&format!("Post ID: {}\n", post.id));
        if let Some(local) = &local_pub {
            formatted.push_str(&format!("Published (Local): {}\n", local));
        }
        if let Some(orig) = &orig_pub {
            formatted.push_str(&format!("Published (Original): {}\n", orig));
        }
        formatted.push_str(&format!("User ID: {}\n", post.user));
        formatted.push_str(&format!("Service: {}\n", post.service));
    };

    // 1. Content file
    if download_content {
        if let Some(content) = post.content.as_deref() {
            let trimmed = content.trim();
            if !trimmed.is_empty() {
                let content_filename = naming.format_content_filename();
                let content_target = target_dir.join(&content_filename);
                // Rendered again rather than skipped when the file exists: this
                // file is derived from the body, so a corrected body or a fixed
                // renderer has to be able to supersede what is already there.
                // `generated_file_matches` keeps a matching file untouched, which
                // is what makes an unchanged re-run write nothing.
                let mut formatted = String::new();
                append_metadata_header(&mut formatted);
                formatted.push_str("\n=== Content ===\n");
                formatted.push_str(trimmed);
                formatted.push('\n');
                if !generated_file_matches(&content_target, formatted.as_bytes()) {
                    let temp_name =
                        format!(".gallery_publish_{}.part", uuid::Uuid::new_v4().simple());
                    let temp_path = target_dir.join(&temp_name);
                    if let Err(err) = fs::write(&temp_path, formatted.as_bytes())
                        .with_context(|| format!("cannot write content part file: {:?}", temp_path))
                    {
                        let _ = fs::remove_file(&temp_path);
                        return Err(err);
                    }
                    if let Err(err) =
                        crate::ingest_publish::publish_generated_file(&temp_path, &content_target)
                            .with_context(|| {
                                format!("cannot rename to content file: {:?}", content_target)
                            })
                    {
                        let _ = fs::remove_file(&temp_path);
                        return Err(err);
                    }
                    published.push(content_target);
                }
            }
        }
    }

    // 2. Links file
    if download_links {
        let ext_links = post
            .content
            .as_deref()
            .map(extract_external_links)
            .unwrap_or_default();
        if !ext_links.is_empty() {
            let links_filename = naming.format_links_filename();
            let links_target = target_dir.join(&links_filename);
            // Same as the content file: regenerated from the body, so a fixed
            // extractor reaches a work whose links file already exists — an
            // earlier build wrote the keyless form of a MEGA link, and a file
            // that is merely present would keep it forever.
            let mut formatted = String::new();
            append_metadata_header(&mut formatted);
            formatted.push_str(&format!("\n=== External Links ({}) ===\n", ext_links.len()));
            for (idx, link_url) in ext_links.iter().enumerate() {
                formatted.push_str(&format!("{}. {}\n", idx + 1, link_url));
            }
            if !generated_file_matches(&links_target, formatted.as_bytes()) {
                let temp_name = format!(".gallery_publish_{}.part", uuid::Uuid::new_v4().simple());
                let temp_path = target_dir.join(&temp_name);
                if let Err(err) = fs::write(&temp_path, formatted.as_bytes())
                    .with_context(|| format!("cannot write links part file: {:?}", temp_path))
                {
                    let _ = fs::remove_file(&temp_path);
                    return Err(err);
                }
                if let Err(err) =
                    crate::ingest_publish::publish_generated_file(&temp_path, &links_target)
                        .with_context(|| format!("cannot rename to links file: {:?}", links_target))
                {
                    let _ = fs::remove_file(&temp_path);
                    return Err(err);
                }
                published.push(links_target);
            }
        }
    }

    Ok(published)
}

/// Result of reading a post's folder once.
///
/// An observation is a *candidate*, never a verdict: it can say "something is
/// here that might be this post", not "this post is downloaded". Every
/// conclusion drawn from it still has to pass the evaluator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct FolderObservation {
    pub(super) state: &'static str,
    pub(super) files: usize,
}

/// The folder does not exist yet. Nothing to observe, and the post is free to
/// be claimed.
pub(super) const OBSERVED_MISSING: &str = "missing";
/// The folder exists and holds no content that could be this post's media.
pub(super) const OBSERVED_EMPTY: &str = "empty";
/// The folder holds files that could be this post's media.
pub(super) const OBSERVED_CONTENT: &str = "content";
/// The folder could not be read (permissions, an unmounted share, ...). Not the
/// same as "the content is absent", so it must not read as a missing post.
pub(super) const OBSERVED_UNREADABLE: &str = "unreadable";
pub(super) const OBSERVED_AMBIGUOUS: &str = "ambiguous";
pub(super) const FOLDER_SHARED_TEMPLATE: &str = "shared_template";

/// The folder that was read is the name the saved template renders.
pub(super) const FOLDER_FROM_TEMPLATE: &str = "template_scoped";
/// The folder was found as a sibling directory matching the post by day and
/// title — a name the historical rule wrote.
pub(super) const FOLDER_FROM_NAME: &str = "named";
/// The folder was found by the day-only fallback: the post is alone on its day
/// and the day holds exactly one directory with content.
pub(super) const FOLDER_FROM_DAY: &str = "day";
/// The day-only fallback was refused because the day's only directory with
/// content is named after a different post of the same subscription, so the
/// rendered path was read instead. This post's own folder is not on disk.
///
/// Recorded separately from `day` because it is the opposite finding about the
/// same day, and the evaluator has to report it: a post whose day holds only a
/// neighbour's work is neither "had" nor "missing".
pub(super) const FOLDER_FROM_SIBLING_DAY: &str = "sibling_day";

/// The reason the evaluator records when the day-folder rule settles a post.
///
/// Named rather than spelled out at each site because the observation sweep has
/// to recognise the rows this rule decided: a database written before
/// `observed_source` existed carries no other trace of how a folder was found.
/// Changing the wording therefore moves both the message and the reach of the
/// sweep, which is what keeps the two from drifting apart.
pub(super) const DAY_FOLDER_REASON: &str = "日期目录存在，按已下载计入";

/// The reason recorded when the day's only folder belongs to another post.
///
/// The post is not "had" — the folder on its day is somebody else's — and it is
/// not "missing" either: the work is usually on disk, filed under a name this
/// side cannot predict, and fetching it again would leave a second copy. Only a
/// human can say which it is, so the day is handed over instead of answered.
pub(super) const SIBLING_FOLDER_REASON: &str = "当天目录属于同订阅的另一篇作品，需人工核对";

/// Bounded number of posts whose folder one round will read.
///
/// A check must terminate, and an observation is a hint rather than a
/// correctness requirement: the download path re-observes the post it is about
/// to claim. A round that stops here says so instead of reporting the rest as
/// empty.
pub(super) const PAWCHIVE_OBSERVE_MAX_POSTS: usize = 2000;

pub(super) struct ContentScan {
    pub(super) files: usize,
    pub(super) unreadable: bool,
}

pub(super) fn is_archive_file(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    let lower = ext.to_ascii_lowercase();
    matches!(lower.as_str(), "zip" | "7z" | "rar" | "tar" | "gz")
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
        // A share that is not mounted or permission denied:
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

/// Existence-only folder probe (L5-A4): stops at the first qualifying non-helper
/// content file (`files = 1` when present, not an exact count).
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

/// A file name that is a download in progress, not a delivered file.
pub(super) fn has_transient_suffix(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".part") || lower.ends_with(".crdownload") || lower.ends_with(".download")
}

/// Whether `name` is a helper or temporary file that cannot count as delivered media.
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
    // Names alone are not provenance: real attachments can be called
    // "content draft.txt". Recognize the legacy generated metadata header.
    // Bounded reads also keep unrelated large text attachments cheap.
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
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => {
            return ContentScan {
                files: 0,
                unreadable: true,
            };
        }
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
        let entry = match entry_res {
            Ok(e) => e,
            Err(_) => {
                scan.unreadable = true;
                continue;
            }
        };
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if is_helper_file(&entry.path(), &name_str, derived_names) {
            continue;
        }
        let Ok(kind) = entry.file_type() else {
            scan.unreadable = true;
            continue;
        };
        if kind.is_file() {
            match entry.metadata() {
                Ok(meta) => {
                    if meta.len() > 0 {
                        scan.files += 1;
                        if stop_on_first {
                            scan.unreadable = false;
                            break;
                        }
                    }
                }
                Err(_) => {
                    scan.unreadable = true;
                }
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

/// Short-circuit existence scan: stops as soon as the first qualifying content file is found.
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

/// Bounded exact count of qualifying files under `dir` for display statistics.
pub(super) fn count_content_files(
    dir: &Path,
    derived_names: &[String],
    depth: usize,
) -> ContentScan {
    let mut budget = MAX_FOLDER_ENTRIES;
    count_content_files_bounded(dir, derived_names, depth, &mut budget)
}

/// The generated text files of one post, by name.
pub(super) fn derived_text_names(naming: &PostNamingContext<'_>) -> Vec<String> {
    vec![
        naming.format_content_filename(),
        naming.format_links_filename(),
    ]
}

/// Persist what one read of a post's folder found.
pub(super) fn record_folder_observation(
    conn: &Connection,
    post_db_id: i64,
    observation: FolderObservation,
    folder_source: &str,
) -> Result<()> {
    let now = Utc::now().to_rfc3339();
    conn.execute(
        "UPDATE kemono_posts
         SET observed_state = ?1, observed_files = ?2, observed_at = ?3, observed_source = ?4
         WHERE id = ?5",
        params![
            observation.state,
            observation.files as i64,
            now,
            folder_source,
            post_db_id
        ],
    )?;
    Ok(())
}

/// One post row joined with the fields its folder path depends on.
pub(super) struct PostObserveRow {
    pub(super) post_db_id: i64,
    /// Which subscription the post belongs to: the rows a round touched are
    /// the subscriptions whose aggregates have to be recomputed afterwards.
    pub(super) subscription_id: i64,
    pub(super) post_id: String,
    pub(super) service: String,
    pub(super) user_id: String,
    pub(super) artist_name: Option<String>,
    pub(super) title: Option<String>,
    pub(super) published_at: Option<String>,
    pub(super) target_dir: String,
}

/// What one folder search concluded.
///
/// `incomplete` is the member that changes decisions. A search that could not
/// enumerate a directory it needed has not shown that the post's folder is
/// absent — it has shown nothing. Answering "missing" from an unfinished search
/// is what lets an automatic pass re-download a library that is mounted but
/// unreadable, so the hole has to travel with the path and the caller decides
/// what it means: `observation_after_search` turns a `missing` reading taken
/// that way into `unreadable`.
pub(super) struct ResolvedFolder {
    /// Where the post's folder is. Production reads `observation` and `source`;
    /// the resolver regressions assert which candidate won, so the path stays
    /// available to tests without being read dead weight in the product binary.
    #[allow(dead_code)]
    pub(super) path: PathBuf,
    pub(super) source: &'static str,
    pub(super) incomplete: bool,
    /// What the search already read at `path`.
    ///
    /// The search has to open each candidate to classify it, so the reading
    /// exists by the time a path is chosen. Returning it is the difference
    /// between one traversal and two: callers used to re-`observe_post_folder`
    /// the path they were just handed, which is the same directory read twice
    /// per post per round. The reading is the raw one — the caller still runs it
    /// through `observation_after_search`, because whether an unfinished search
    /// may report absence is a decision about the search, not about the folder.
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

/// One directory a folder search is looking at.
pub(super) struct CandidateDir {
    pub(super) path: PathBuf,
    pub(super) name: String,
}

/// The directories directly under `dir`.
///
/// Returns `(directories, complete)`. A directory that could not be enumerated,
/// or an entry that could not be inspected, leaves the listing *incomplete*
/// rather than shorter: an entry this side could not see is not an entry that
/// is not there, and collapsing the two is what made an unreadable share read
/// as a work that had never been delivered.
pub(super) fn list_subdirectories(dir: &Path) -> (Vec<CandidateDir>, bool) {
    // Three different answers and only one of them is a hole:
    //
    //   - the path is absent, so there is genuinely nothing in it;
    //   - the path is not a directory, so it holds no subdirectories;
    //   - the path is a directory this process cannot read.
    //
    // Calling the first two holes would stop the first download of every artist
    // whose directory has not been created yet, which is the common case, not
    // the exceptional one.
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
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => {
                complete = false;
                continue;
            }
        };
        let Ok(kind) = entry.file_type() else {
            complete = false;
            continue;
        };
        if kind.is_dir() {
            found.push(CandidateDir {
                path: entry.path(),
                name: entry.file_name().to_string_lossy().into_owned(),
            });
        } else if kind.is_file() {
            let path = entry.path();
            if is_archive_file(&path) {
                found.push(CandidateDir {
                    path,
                    name: entry.file_name().to_string_lossy().into_owned(),
                });
            }
        }
    }
    (found, complete)
}

/// A `missing` reading taken from a search that could not finish is not a
/// finding, it is an unknown.
///
/// Unknown has to stay distinct from absent all the way to the decision: an
/// unknown folder may hold the work, so an automatic pass must pause rather
/// than fetch, where an absent one is exactly what a pass is for.
/// `derive_assessment` already turns an unknown folder into `Unverified` instead
/// of a gap; this is what makes the reading that feeds it honest.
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

/// Whether `name` has the shape of a post directory (starts with full date YYYY-MM-DD/YYYY_MM_DD/etc.,
/// or compact 8-digit date, or post ID in brackets).
/// Used to avoid traversing into individual post folders when discovering container search bases.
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
    // A directory is only "post-shaped" when its date is a real calendar date:
    // an 8-digit run or a `YYYY?MM?DD` prefix with month 1-12 and day 1-31.
    // The shape test alone accepted `20261399` and `2026-99-99`, which skipped
    // real delivery directories (anything numeric of the right length, a
    // numeric user id included) during the folder search.
    let plausible_date = |year: &[u8], month: &[u8], day_prefix: &[u8]| -> bool {
        let as_number = |digits: &[u8]| {
            digits
                .iter()
                .fold(0u32, |acc, b| acc * 10 + (b - b'0') as u32)
        };
        if year.len() != 4 || !year.iter().all(|b| b.is_ascii_digit()) {
            return false;
        }
        if month.is_empty()
            || month.len() > 2
            || !month.iter().all(|b| b.is_ascii_digit())
            || !(1..=12).contains(&as_number(month))
        {
            return false;
        }
        !day_prefix.is_empty() && day_prefix.iter().all(|b| b.is_ascii_digit()) && {
            let day = as_number(day_prefix);
            (1..=31).contains(&day)
        }
    };
    if bytes.len() >= 8 {
        // YYYYMMDD (8 consecutive digits)
        if bytes[0..8].iter().all(|b| b.is_ascii_digit())
            && plausible_date(&bytes[0..4], &bytes[4..6], &bytes[6..8])
        {
            return true;
        }
        // YYYY-MM-DD, YYYY_MM_DD, or YYYY.MM.DD
        if bytes[0..4].iter().all(|b| b.is_ascii_digit()) {
            let sep = bytes[4];
            if sep == b'-' || sep == b'_' || sep == b'.' {
                if let Some(second_sep_pos) = bytes[5..].iter().position(|&b| b == sep) {
                    let second_idx = 5 + second_sep_pos;
                    let month = &bytes[5..second_idx];
                    let day: Vec<u8> = bytes[second_idx + 1..]
                        .iter()
                        .copied()
                        .take_while(|b| b.is_ascii_digit())
                        .collect();
                    if !day.is_empty() && plausible_date(&bytes[0..4], month, &day) {
                        return true;
                    }
                }
            }
        }
    }
    // Chinese dates: e.g. "2026年4月21日" or "2026年04月21日"
    if test_str.contains('年')
        && test_str.contains('月')
        && (test_str.contains('日') || test_str.contains('号'))
    {
        return true;
    }

    false
}

/// Traverses container directories under `target_dir` (e.g. year folders, categories, archives, artist subfolders)
/// up to depth 3, skipping post directories so search bases are container roots.
pub(super) fn collect_search_bases(
    target_dir: &Path,
    rendered_first: Option<&str>,
    year_hint: Option<&str>,
) -> (Vec<PathBuf>, bool) {
    let mut bases = Vec::new();
    let mut complete = true;
    let mut visited = std::collections::HashSet::new();

    let root = target_dir.to_path_buf();
    match fs::metadata(&root) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return (vec![root], true);
        }
        Err(_) => return (vec![root], false),
        Ok(metadata) if !metadata.is_dir() => return (vec![root], true),
        Ok(_) => {}
    }

    let mut queue = std::collections::VecDeque::new();
    queue.push_back((root.clone(), 0usize));
    visited.insert(root.clone());
    bases.push(root.clone());

    if let Some(first) = rendered_first {
        if !first.trim().is_empty() {
            let nested = root.join(first.trim());
            if nested.is_dir() && visited.insert(nested.clone()) {
                bases.push(nested.clone());
                queue.push_back((nested, 1usize));
            }
        }
    }

    const MAX_CONTAINER_DEPTH: usize = 3;
    const MAX_CONTAINER_BASES: usize = 64;

    while let Some((dir, depth)) = queue.pop_front() {
        if bases.len() >= MAX_CONTAINER_BASES {
            complete = false;
            break;
        }
        if depth >= MAX_CONTAINER_DEPTH {
            match fs::read_dir(&dir) {
                Ok(entries) => {
                    for entry in entries {
                        let entry = match entry {
                            Ok(entry) => entry,
                            Err(_) => {
                                complete = false;
                                continue;
                            }
                        };
                        let is_dir = match entry.file_type() {
                            Ok(kind) => kind.is_dir(),
                            Err(_) => {
                                complete = false;
                                continue;
                            }
                        };
                        if is_dir {
                            let name = entry.file_name().to_string_lossy().into_owned();
                            if !name.starts_with('.') && !looks_like_post_dir(&name) {
                                complete = false;
                                break;
                            }
                        }
                    }
                }
                Err(_) => complete = false,
            }
            continue;
        }
        let entries = match fs::read_dir(&dir) {
            Ok(e) => e,
            Err(_) => {
                complete = false;
                continue;
            }
        };
        for entry in entries {
            let entry = match entry {
                Ok(e) => e,
                Err(_) => {
                    complete = false;
                    continue;
                }
            };
            let Ok(kind) = entry.file_type() else {
                complete = false;
                continue;
            };
            if !kind.is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            if looks_like_post_dir(&name) {
                continue;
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

    if let Some(year) = year_hint {
        if !year.is_empty() {
            bases.sort_by_key(|b| {
                let s = b.to_string_lossy();
                if s.contains(year) {
                    0
                } else if b == &root {
                    1
                } else {
                    2
                }
            });
        }
    }

    (bases, complete)
}

/// The directory a post's files live in, found rather than assumed.
pub(super) fn resolve_post_folder(
    target_dir: &str,
    naming: &PostNamingContext<'_>,
    template: &str,
    day: &str,
    derived: &[String],
) -> ResolvedFolder {
    resolve_post_folder_with_verified(target_dir, naming, template, day, derived, None)
}

/// A rendered path must distinguish a whole date or a post identity before
/// arbitrary existing content at that path can establish this work's coverage.
pub(super) fn template_scopes_post(naming: &PostNamingContext<'_>, template: &str) -> bool {
    let rendered = naming.format_folder_path_with_template(template);
    let mut other = naming.clone();
    let alternate_id = format!("{}_other", naming.post_id);
    other.post_id = &alternate_id;
    if !naming.post_id.is_empty() && other.format_folder_path_with_template(template) != rendered {
        return true;
    }
    let parts: Vec<_> = naming.date.split('-').collect();
    if parts.len() != 3 || parts[0].len() != 4 || parts[1].len() != 2 || parts[2].len() != 2 {
        return false;
    }
    (0..3).all(|i| {
        let mut date = parts.clone();
        date[i] = match i {
            0 => {
                if parts[0] == "2000" {
                    "2001"
                } else {
                    "2000"
                }
            }
            _ => {
                if parts[i] == "01" {
                    "02"
                } else {
                    "01"
                }
            }
        };
        let mut other = naming.clone();
        other.date = date.join("-");
        other.format_folder_path_with_template(template) != rendered
    })
}

pub(super) fn resolve_post_folder_with_verified(
    target_dir: &str,
    naming: &PostNamingContext<'_>,
    template: &str,
    day: &str,
    derived: &[String],
    verified_location: Option<&Path>,
) -> ResolvedFolder {
    if let Some(loc) = verified_location {
        let loc_exists = loc.is_dir() || (loc.is_file() && is_archive_file(loc));
        if loc_exists {
            let obs = observe_post_folder(loc, derived);
            if obs.state == OBSERVED_CONTENT || obs.state == OBSERVED_UNREADABLE {
                return ResolvedFolder::new(loc.to_path_buf(), FOLDER_FROM_NAME, false, obs);
            }
        }
    }

    let base = PathBuf::from(target_dir);
    let rendered = naming.format_folder_path_with_template(template);
    let expected = base.join(&rendered);
    let scoped_template = template_scopes_post(naming, template);
    let expected_exists = expected.is_dir() || (expected.is_file() && is_archive_file(&expected));
    // A rendered path that exists but holds nothing is still the answer this
    // search reaches when no candidate wins, and "empty" is a different reading
    // from "missing": an empty folder is a real directory that was read. Keep
    // what was measured here instead of re-deriving it at the fallback, and
    // instead of the caller re-reading the same directory to find out.
    let mut expected_observation: Option<FolderObservation> = None;
    if expected_exists {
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

    // One listing per base carrying both rules with cached observation to
    // eliminate redundant I/O on identical candidates.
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
            let obs = if let Some(cached) = observed_cache.get(&candidate.path) {
                *cached
            } else {
                let fresh = observe_post_folder_existence(&candidate.path, derived);
                observed_cache.insert(candidate.path.clone(), fresh);
                fresh
            };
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
        let display_obs = observe_post_folder(&path, derived);
        return ResolvedFolder::new(path, FOLDER_FROM_DAY, incomplete, display_obs);
    }

    if !day_unreadable_folders.is_empty() {
        day_unreadable_folders.sort_by(|a, b| a.0.cmp(&b.0));
        let (path, observation) = day_unreadable_folders.remove(0);
        return ResolvedFolder::new(path, FOLDER_FROM_DAY, incomplete, observation);
    }

    if let Some((folder, observation)) = name_matched {
        return ResolvedFolder::new(folder, FOLDER_FROM_NAME, incomplete, observation);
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

    // Nothing matched. The rendered path is where a future download would land;
    // either it was already read above, or it does not exist. Report what was
    // actually measured rather than making the caller stat it again.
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

/// Whether `folder_name` is `day`, or `day` followed by a separator.
pub(super) fn folder_name_starts_with_day(folder_name: &str, day: &str) -> bool {
    strip_day_prefix(folder_name, day).is_some()
}

/// The posts whose folder one round reads.
///
/// Two kinds. The first is the download queue's own scope: a post that is still
/// waiting on something. The second is what keeps a folder search honest — a
/// post whose verdict rests on the day-only fallback.
///
/// That fallback answers "does my day hold a folder that could be mine", and
/// the answer depends on a rule this side can change and on a day the source
/// can move under it. A verdict produced that way must stay reachable, or a fix
/// to the rule can never reach the rows it was written for. That is exactly
/// what happened to the 1.0.362 sibling guard: it was correct, and it settled
/// nothing, because every post it was written for had already been marked had
/// and was therefore no longer read.
///
/// The last arm reads a row's `assessment_reason`, which is the only trace a
/// verdict left before `observed_source` was recorded: `''` means the row was
/// observed before that column existed, so how its folder was found is unknown
/// and the reason is what says whether the day rule decided it. Both arms empty
/// out by themselves — a row read once records its source, and a row the day
/// rule stops settling stops carrying that reason — so this costs one extra
/// read per day-found post and nothing at all for the rest.
///
/// The day arm is deliberately *not* gated on a rule version that the next fix
/// has to remember to bump. That gate would make the re-read self-emptying too,
/// but it would fail in exactly the way this release is fixing: a corrected
/// search that forgets to bump the version would leave the rows it was written
/// for unread, silently. It is bounded instead — the arm can hold no more rows
/// than the library has, and the whole measured library (599 posts) sits well
/// under `PAWCHIVE_OBSERVE_MAX_POSTS` — so the extra reads are a handful of
/// directory stats per round, not a starved queue.
pub(super) fn posts_to_observe(
    conn: &Connection,
    limit: usize,
    only_subscription: Option<i64>,
) -> Result<Vec<PostObserveRow>> {
    let sql = format!(
        "SELECT p.id, p.subscription_id, p.post_id, s.service, s.user_id, a.name, p.title,
                p.published_at, s.target_dir
         FROM kemono_posts p
         JOIN kemono_subscriptions s ON s.id = p.subscription_id
         LEFT JOIN artists a ON a.id = s.artist_id
         WHERE (?3 IS NULL OR p.subscription_id = ?3)
           AND (p.assessment_state IN ('pending', 'partial', 'unverified', 'unavailable', 'unassessed', 'external')
            -- `template` is the marker older ledgers carry; the sweep keeps
            -- re-reading it so a pre-conversion row is not stranded. The
            -- current value `template_scoped` is deliberately absent: a
            -- converted row's reading no longer depends on the day search,
            -- so it leaves the queue (pinned by the sibling-marker and
            -- reason-arm tests).
            OR p.observed_source IN ('{FOLDER_FROM_DAY}', '{FOLDER_FROM_SIBLING_DAY}', 'template', '{FOLDER_SHARED_TEMPLATE}')
            OR (p.observed_source = '' AND p.assessment_reason = ?2))
         ORDER BY COALESCE(NULLIF(p.observed_at, ''), '1970-01-01T00:00:00Z') ASC, p.id ASC
         LIMIT ?1"
    );
    let mut stmt = conn.prepare(&sql)?;
    // A row-level read error is a failed observation, not a shorter list of
    // posts: reporting the rows that happened to parse would mark the rest as
    // unobserved while looking like a complete pass. The caller reports a
    // failed connection or query as `ObserveRound::Failed`, so a failed read
    // answers the same way.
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

/// Read every post whose verdict still depends on a folder search, and persist
/// what was found.
///
/// Offline: it touches the filesystem and the ledger, never the network. This
/// replaces the retired rule that marked a post downloaded as soon as its
/// folder held any file: the observation records *what the folder holds* (empty,
/// content, or unreadable) and *how the folder was found*, and the evaluator
/// decides from that. Today a folder that holds content is `Verified`, which
/// makes an automatic pass skip the post — see `resolve_post_folder` for what
/// that day-level rule can and cannot distinguish.
///
/// How one round ended.
///
/// `Failed` is deliberately not `Completed { observed: 0 }`. A round whose query
/// never ran, or which could not persist what it read, has not shown that the
/// library's folders are empty — it has shown nothing. A caller that reassesses
/// subscriptions off `Completed { 0 }` would be reassessing off a silence, and
/// would report the library as checked when a directory was never opened.
pub(super) enum ObserveRound {
    Completed { observed: usize, truncated: bool },
    Failed,
}

/// Returns how the round ended. A round whose query or connection failed, or
/// which could not persist a reading it took, reports `Failed`: the pass did
/// not complete, so its outcome must not be read as a check that happened.
/// Observations persisted before the failure stay in the ledger — they are
/// facts about the folders they describe — but the caller gets no count for
/// them and must not treat the round as evidence about anything it did not
/// reach.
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
            .map(|settings| settings.folder_template)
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
        // The search already read the chosen path, so the reading travels with
        // it: re-observing here would traverse the same directory a second time
        // for every post in the round.
        let observation = observation_after_search(resolved.observation, &resolved);
        let Ok(conn) = pool.get() else {
            failed = true;
            break;
        };
        // A row whose reading could not be written keeps its previous one, so
        // treating this as a shorter list would leave a stale verdict presented
        // as a fresh check.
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

    // Recomputing the aggregates is the other half of the round: a subscription
    // whose post was read but whose summary was not recomputed keeps reporting
    // the old answer. It is logged and not fatal, because the reading itself is
    // already persisted and `reassess_all_posts` recomputes the whole library
    // in the reconcile path — but it is not silently swallowed either.
    if !touched_subscriptions.is_empty() {
        match pool.get() {
            Ok(conn) => {
                let settings = get_pawchive_settings(&conn).unwrap_or_default();
                for subscription_id in touched_subscriptions {
                    if let Err(err) = reassess_subscription(&conn, subscription_id, &settings) {
                        eprintln!(
                            "warning: observe_post_folders: reassess failed for \
                             subscription {subscription_id}: {err}"
                        );
                    }
                    if let Err(err) = refresh_subscription_coverage(&conn, subscription_id) {
                        eprintln!(
                            "warning: observe_post_folders: coverage refresh failed for \
                             subscription {subscription_id}: {err}"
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

/// One `kemono_files` row read for a download pass.
pub(super) struct PostFileRow {
    pub(super) id: i64,
    pub(super) remote_path: String,
    pub(super) file_name: String,
    pub(super) file_type: String,
    pub(super) expected_blake3: Option<String>,
    pub(super) status: String,
    /// Reserved when the task was first claimed and reused on every retry, so
    /// a later run cannot renumber a resource onto a name a sibling occupies.
    pub(super) target_path: String,
    /// Set while the retry rules hold this resource back.
    pub(super) next_attempt_at: Option<String>,
    /// Whether the source still lists this resource. A withdrawn attachment
    /// keeps its row and its delivered file but is no longer fetched.
    pub(super) present_in_manifest: bool,
    /// The source's own identity for the resource. Not always the path: an
    /// attachment the source names by id is keyed by that id, and a reader
    /// that answers "is this covered" under the path key misses every event
    /// the ledger recorded under the id key.
    pub(super) source_identity: String,
    /// Whether `expected_blake3` is the source's own digest (`source`) or this
    /// install's checksum of received bytes (`local`). See `HASH_SOURCE_SITE`.
    pub(super) hash_source: String,
    /// The last validator (ETag/Last-Modified) a response offered, encoded.
    pub(super) resume_validator: String,
    pub(super) expected_length: Option<i64>,
}

/// Stable creation order of a post's file rows.
///
/// The order is what the default `{date} {index}.{ext}` image template renders,
/// so it must not be derived from a status-filtered subset: renumbering a
/// retried file would land it on a name an already downloaded sibling occupies
/// and it could never succeed on a later round.
pub(super) fn list_post_files(conn: &Connection, post_db_id: i64) -> Result<Vec<PostFileRow>> {
    let mut stmt = conn.prepare(
        "SELECT id, remote_path, file_name, file_type, expected_blake3, status,
                target_path, next_attempt_at, present_in_manifest,
                COALESCE(source_identity, remote_path),
                COALESCE(hash_source, ''), COALESCE(resume_validator, ''),
                expected_length
         FROM kemono_files
         WHERE post_id = ?1
         ORDER BY id ASC",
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

/// Why a delivery attempt failed.
///
/// Kept separate from the message so the retry policy can act on the cause:
/// a 404 is a resource to re-probe later, a 403 is a permission or access
/// problem, and neither may be recorded the same way as a broken stream.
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

    /// How long to hold this resource back, given how many times it failed.
    ///
    /// Every class defers rather than retiring the resource: a resource that is
    /// gone today can come back, and silently dropping it would turn an outage
    /// into a permanent gap. Repeated failures grow the wait so a round does not
    /// spend itself on the same broken resource.
    pub(super) fn backoff_minutes(self, attempt: i64) -> i64 {
        let attempt = attempt.clamp(1, 10);
        let exponential = 1i64 << (attempt - 1);
        match self {
            Self::Network => (2 * exponential).min(1440),
            Self::RateLimited => 60,
            Self::AccessDenied => 720,
            // A resource the source no longer lists backs off exponentially
            // from 1 day up to 7 days (10080 min), still re-probing
            // periodically rather than permanently retiring.
            Self::NotFound => 1440i64.saturating_mul(exponential).min(7 * 1440),
            Self::PathConflict => 60,
            Self::Verification => 1440,
            Self::Unknown => 30,
        }
    }
}

/// Classify a download failure from its message.
///
/// The transport reports over HTTP, so the status code is the strongest signal
/// available; the remaining cases are the protocol failures this side raises
/// itself (a bad `Content-Range`, a hash mismatch, a refused target).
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
    if lower.contains("blake3 hash mismatch")
        || lower.contains("does not match")
        || lower.contains("content-range")
    {
        return DeliveryErrorClass::Verification;
    }
    if lower.contains("already exists")
        || lower.contains("outside authorized media roots")
        || lower.contains("has no parent")
        || lower.contains("cannot create parent directory")
    {
        return DeliveryErrorClass::PathConflict;
    }
    if lower.contains("send download request failed")
        || lower.contains("error reading download stream")
        || lower.contains("timed out")
        || lower.contains("failed to read metadata")
    {
        return DeliveryErrorClass::Network;
    }
    DeliveryErrorClass::Unknown
}

pub(super) fn http_status_from_message(lower: &str) -> Option<u16> {
    let rest = lower.split("http status: ").nth(1)?;
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}

/// The wait a rate-limiting response asked for, in seconds.
///
/// `Retry-After` is either a delay in seconds or an HTTP date. Only the delay
/// form is honoured: converting a date would make the wait depend on how far
/// this host's clock is from the source's, and a skew must not be able to turn
/// a short wait into a long one or the reverse. The value is clamped to a day,
/// so a source cannot hold a resource back indefinitely.
pub(super) fn retry_after_seconds(headers: &reqwest::header::HeaderMap) -> Option<i64> {
    let raw = headers.get(reqwest::header::RETRY_AFTER)?.to_str().ok()?;
    let seconds = raw.trim().parse::<i64>().ok()?;
    if seconds <= 0 {
        return None;
    }
    Some(seconds.min(24 * 60 * 60))
}

/// The wait a failure message carried, if the transport recorded one.
pub(super) fn retry_after_from_message(message: &str) -> Option<i64> {
    let rest = message.split("retry-after: ").nth(1)?;
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}

/// How long to hold a failed resource back.
///
/// A wait the source stated itself wins over the class default: the retry rules
/// exist so this side does not hammer a source, and ignoring a declared
/// `Retry-After` is exactly that. Everything else keeps the per-class curve.
pub(super) fn backoff_minutes_for(message: &str, class: DeliveryErrorClass, attempt: i64) -> i64 {
    match retry_after_from_message(message) {
        // Rounded up: a 90 second wait must not be retried after 60. Capped at
        // a day here as well as at the header, so no message can park a
        // resource for longer than the class curve itself allows.
        Some(seconds) => (seconds.clamp(1, 24 * 60 * 60) + 59) / 60,
        None => class.backoff_minutes(attempt),
    }
}

/// Reserve the path one resource will be published to, once.
///
/// The template can map two works onto one directory or one file name; taking
/// the name anyway would either overwrite the other work or make one work look
/// like another's. A target another resource already holds gets a suffix, and
/// the result is persisted so every later retry reuses it rather than
/// re-rendering whatever the template says today.
pub(super) fn reserve_target_path(
    conn: &Connection,
    file_id: i64,
    desired: &Path,
) -> Result<PathBuf> {
    // The check and the write share one IMMEDIATE transaction: two passes run
    // concurrently by design (the scheduled round and a manual attempt are
    // deliberately independent of the round slot), and with the check outside
    // the write both could observe the target free and pin both rows to it —
    // the loser's publish then fails `already exists` on every later round,
    // and the following automatic pass settles its row from the winner's file
    // being present. `kemono_files.target_path` carries no UNIQUE constraint
    // that would catch the race, so the transaction is the only fence.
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

/// A stable suffix for a target that another resource already holds.
///
/// Derived from the work and the resource, so the retry of this resource
/// renders the same name again instead of walking to a new one.
pub(super) fn target_suffix(post_db_id: i64, source_identity: &str) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(format!("{post_db_id}\n{source_identity}").as_bytes());
    hasher.finalize().to_hex().to_string()[..8].to_string()
}

pub(crate) fn with_stable_suffix(target: &Path, suffix: &str) -> PathBuf {
    let file_name = target
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("file");
    let (raw_stem, extension) = crate::media_type::split_filename_stem_and_ext(file_name);
    let (raw_stem, extension) =
        if !extension.is_empty() && extension.len() <= MAX_RENDERED_NAME_BYTES / 4 {
            (raw_stem, extension)
        } else {
            (file_name, "")
        };
    let raw_stem = if raw_stem.is_empty() {
        "file"
    } else {
        raw_stem
    };
    let budget = MAX_RENDERED_NAME_BYTES.saturating_sub(suffix.len() + 1 + extension.len());
    let mut end = budget.min(raw_stem.len());
    while end > 0 && !raw_stem.is_char_boundary(end) {
        end -= 1;
    }
    let stem = &raw_stem[..end];
    let name = format!("{stem}_{suffix}{extension}");
    target.parent().unwrap_or_else(|| Path::new(".")).join(name)
}

/// Whether another resource of the ledger already reserved this target.
///
/// A file on disk that no resource reserved is deliberately *not* a conflict:
/// the per-resource check records it as content found in place rather than
/// fetching it again.
pub(super) fn target_reserved_by_another(
    conn: &Connection,
    file_id: i64,
    target: &Path,
) -> Result<bool> {
    let path = target.to_string_lossy().to_string();
    let found = conn
        .query_row(
            "SELECT 1 FROM kemono_files
             WHERE target_path = ?1 AND target_path != '' AND id != ?2",
            params![path, file_id],
            |_| Ok(()),
        )
        .optional()?;
    Ok(found.is_some())
}

/// Whether a file claim may still start for this post.
///
/// Re-read on every claim rather than once per round: a round can run for a long
/// time, and the settings it started with are not the settings the user has now.
/// Stopping new work has to reach each claim, not just the head of the round.
/// What a claim may still do, read at the moment of the claim.
///
/// The round's settings snapshot and the stored assessment were both written
/// before the first file was fetched, and adding a subscription with a start
/// date does not re-derive the posts already in the ledger. Re-reading the
/// admission facts here is what stops a round that sat queued behind a long
/// backlog from downloading a post the current selection no longer asks for.
pub(super) struct ClaimScope {
    /// The master switch is on, this subscription is still enabled, and it is
    /// in a mode that allows an automatic round to take work from it.
    pub(super) enabled: bool,
    /// The post's publication day is not before the subscription's start date.
    pub(super) in_range: bool,
    /// The selection as it stands now, for the type check that follows.
    pub(super) settings: PawchiveSettings,
}

/// The admission facts for one post, or `None` when the post is gone.
pub(super) fn claim_scope(conn: &Connection, post_db_id: i64) -> Result<Option<ClaimScope>> {
    let settings = get_pawchive_settings(conn)?;
    let source_date = post_source_date_column(conn);
    let day_sql = post_day_sql("p", source_date);
    let query = format!(
        "SELECT s.enabled, s.mode, s.since_date, {day_sql}
         FROM kemono_posts p
         JOIN kemono_subscriptions s ON s.id = p.subscription_id
         WHERE p.id = ?1"
    );
    let row: Option<(i64, String, Option<String>, String)> = conn
        .query_row(&query, params![post_db_id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .optional()?;
    let Some((subscription_enabled, mode, since_date, day)) = row else {
        return Ok(None);
    };
    // A post whose date could not be read is not silently in scope: an empty
    // day compares below any start date, which is what the coverage query does
    // with the same expression.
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

/// The date a post is sorted by: its own publication date when the source gave
/// one, else the time this side first saw the row, and the empty string when
/// neither is readable.
///
/// Every queue query projects this as `sort_key`, so the three of them sort by
/// the same expression instead of three hand-copied ones.
pub(super) const POST_SORT_KEY_SQL: &str = "COALESCE(NULLIF(p.published_at, ''), p.created_at, '')";

/// The queue order, written against a scope that has `sort_key` and `id`.
///
/// The oldest gap first; a post whose date could not be read sorts after every
/// dated one rather than ahead of them; the row id keeps the order total, so two
/// rounds walk the queue the same way.
pub(super) const ROUND_QUEUE_ORDER_SQL: &str =
    "CASE WHEN sort_key = '' THEN 1 ELSE 0 END, substr(sort_key, 1, 10) ASC, id ASC";

/// The admission predicate, written against a scope that has the `kemono_posts`
/// row as `p` and the `kemono_subscriptions` row as `s`, with `?1` set to 1 for
/// an `auto`-only round.
///
/// A post is claimable when the evaluator found something missing that it may
/// fetch, and its subscription is on: discovery already honoured the
/// per-subscription switch but this query once did not, so a round downloaded
/// the pending posts of a subscription the user had switched off. A scheduled
/// round additionally requires `auto` mode, because `manual` means the user
/// takes works from the list themselves and the round must not decide for them.
///
/// It is one piece of text on purpose. Three queries use it — the flat
/// reference queue, the bounded round queue, and the count that says how much
/// the round left behind — and the count has to describe the same set the round
/// walked. When each query carried its own copy, a change to admission could
/// land in one of them and not the others.
pub(super) const ROUND_ADMISSION_SQL: &str =
    "p.assessment_state IN ('pending', 'partial') AND s.enabled = 1
           AND (?1 = 0 OR s.mode = 'auto')";

/// How much of one subscription's backlog a single round takes.
///
/// The round used to build its queue from every outstanding post in the
/// database, so a creator with a 200k backlog was materialized in full before
/// the first file was fetched. The cut is per subscription and deliberately not
/// a global `LIMIT`: a global one takes the globally oldest posts, so a creator
/// whose backlog is all recent would drop out of the round entirely, which is
/// the unfairness the rotation exists to remove. What a subscription leaves
/// behind is reported, not silently skipped.
pub(super) const PAWCHIVE_ROUND_MAX_POSTS_PER_SUBSCRIPTION: usize = 2000;

/// Where a piece of the automatic round's work came from.
///
/// The round is interleaved by subscription, so the entry has to carry the
/// subscription it was taken from and, when the subscription is bound to one,
/// the artist. `post_id` is the local row id — the source's own id is opaque
/// text and lives on the post row, not in the queue's key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduledPost {
    /// `kemono_posts.id`.
    pub post_id: i64,
    pub subscription_id: i64,
    /// The artist the subscription is bound to, when one is bound.
    pub artist_id: Option<i64>,
    /// The normalized publication day, `None` when the source gave no date.
    pub day: Option<String>,
}

/// The automatic round's queue, and how much of the backlog it does not cover.
///
/// `posts.len()` against `outstanding` is the round's own answer to "processed N
/// of M"; the difference is what the per-subscription cap left for the next
/// round. The cut is derived rather than carried as a `truncated` flag because a
/// flag can say `true` over a difference of zero, and then two numbers that are
/// supposed to describe the same thing disagree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoundQueue {
    /// The posts this round will walk, in the order it walks them.
    pub posts: Vec<ScheduledPost>,
    /// How many posts the admission predicate matched, before the cap.
    pub outstanding: usize,
}

impl RoundQueue {
    /// Whether the cap left work behind for the next round.
    pub fn truncated(&self) -> bool {
        self.posts.len() < self.outstanding
    }
}

/// The automatic round's queue, interleaved across subscriptions.
///
/// Plan §7.2: 自动公平调度按画师轮转，再按规范化日期/稳定 work ID，每轮有资源/
/// 字节预算和退避，不让一个大作者或失败文件占满队列。 The complaint that
/// motivated it is a round that spends every claim on the one creator who happens
/// to sit at the head of a global date order, so the other creators' gaps never
/// close while that backlog is chewed through.
///
/// One post is taken from each subscription per turn, round-robin, and the
/// rotation only contains subscriptions that actually have outstanding work: a
/// subscription whose queue is empty is not a turn, so it cannot shift where the
/// other subscriptions' posts land. (A turn that yields nothing would be a
/// silent extra round for every remaining post.)
///
/// Order inside one subscription is left alone: the same rule as
/// [`claimable_posts`] — the oldest gap first, a post with no readable date
/// after every dated one, and the row id to make the order total. Both queues
/// share one admission predicate and one order expression, so a change to either
/// cannot land in only one of them.
///
/// Determinism: the queue query is totally ordered, groups are collected in
/// first-appearance order (that is, the subscription owning the globally oldest
/// outstanding gap goes first), and a `HashMap` is used only to find a group's
/// slot. No iteration order of a hash container reaches the result, so the same
/// database state always produces the same round.
///
/// The queue is bounded ([`PAWCHIVE_ROUND_MAX_POSTS_PER_SUBSCRIPTION`]) and the
/// result says how much it left behind. The cut is applied inside the query, per
/// subscription, and what comes back is exactly the first turns of the order an
/// unbounded round would have walked — the same posts in the same sequence, just
/// stopping earlier — so bounding the queue can never reorder or skip work.
pub fn schedule_round_order(conn: &Connection, auto_only: bool) -> Result<RoundQueue> {
    let queued = {
        // The day a scheduled row reports is the same local day the coverage
        // calendar and the claim gate read. Projecting it from the raw source
        // timestamp instead let a post published near UTC midnight carry a
        // different day in the queue than in every other view of it.
        let local_day = post_day_sql("p", post_source_date_column(conn));
        let mut stmt = conn.prepare(&format!(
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
        ))?;
        let collected = stmt
            .query_map(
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
            )?
            .collect::<rusqlite::Result<Vec<ScheduledPost>>>()?;
        collected
    };

    // Groups keyed by subscription, in first-appearance order. The map is a
    // lookup for that order, never the order itself.
    let mut groups: Vec<Vec<ScheduledPost>> = Vec::new();
    let mut slot: std::collections::HashMap<i64, usize> = std::collections::HashMap::new();
    for post in queued {
        let index = match slot.get(&post.subscription_id) {
            Some(index) => *index,
            None => {
                groups.push(Vec::new());
                slot.insert(post.subscription_id, groups.len() - 1);
                groups.len() - 1
            }
        };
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

    // Counted over the same predicate the queue was built from, so the two can
    // differ only by what the cap removed. A failed count fails the queue rather
    // than returning a queue that claims to be complete: `outstanding` would
    // come back as a number this side made up, and the round would report that
    // it left nothing behind.
    let outstanding: i64 = conn.query_row(
        &format!(
            "SELECT COUNT(*)
             FROM kemono_posts p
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

/// Restore evidence for resources that were published but not recorded.
///
/// A crash between the publish and its ledger write would otherwise leave a
/// resource whose file is on the share and whose row still says `downloading`.
/// The publish ledger is the authority for that pairing, so the row is completed
/// from it rather than the file being fetched a second time.
///
/// The pairing is only accepted when it is the same delivery: the ledger row has
/// to name this resource and the manifest it was published for, the target has
/// to be a regular file under the authorized roots, and its bytes have to still
/// hash to what the publish recorded. Length alone used to be the whole test,
/// which restored a file somebody had replaced with a same-size one as a
/// completed download.
pub(super) fn reconcile_published_files(conn: &Connection, roots: &MediaRoots) -> Result<usize> {
    // Mirrors `reset_stale_download_claims`'s window: anything older than
    // this is a dead pass's leftover, anything younger may still be writing.
    let stale_cutoff =
        (Utc::now() - chrono::Duration::minutes(DOWNLOAD_CLAIM_LEASE_MINUTES)).to_rfc3339();
    let rows: Vec<(i64, String, i64, i64, String, String)> = {
        let mut stmt = conn.prepare(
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
               -- A row a live pass holds is not this function's to settle:
               -- writing it done behind the pass's back let the pass's own
               -- settle then fail on the occupied target and mark a verified
               -- delivery as failed. Stale claims (older than the reclaim
               -- window) are fair game: their pass is gone.
               AND (f.claimed_by = '' OR f.claimed_by IS NULL
                    OR f.claimed_at IS NULL
                    OR f.claimed_at < ?1)",
        )?;
        let collected = stmt
            .query_map(params![stale_cutoff], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        collected
    };
    let mut restored = 0;
    for (file_id, target_path, expected_length, job_id, expected_blake3, source_identity) in rows {
        let target = PathBuf::from(&target_path);
        if !path_under_authorized_roots(&target, roots) {
            continue;
        }
        // `metadata` follows a symlink, so a link pointing at any same-size file
        // used to satisfy this. The publish only ever creates a regular file.
        let regular = fs::symlink_metadata(&target)
            .map(|metadata| !metadata.file_type().is_symlink() && metadata.is_file())
            .unwrap_or(false);
        if !regular {
            continue;
        }
        let matches = read_file_digest(&target)
            .map(|digest| digest.eq_ignore_ascii_case(expected_blake3.trim()))
            .unwrap_or(false);
        if !matches {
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
               -- The candidate list was taken before the digest pass below,
               -- which for large media takes seconds to minutes. A row that
               -- was freshly re-claimed in that window is a live pass's
               -- again; repeating the SELECT's freshness guard here keeps
               -- this restore from clearing a claim it does not own.
               AND (claimed_by = '' OR claimed_by IS NULL
                    OR claimed_at IS NULL
                    OR claimed_at < ?8)",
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

/// The claim one download pass holds on a `kemono_files` row.
///
/// One owner per pass rather than per row: the lease is per row, but the worker
/// that loses it is the whole pass, so a single owner token revokes all of it at
/// once.
#[derive(Clone, Debug)]
pub(super) struct DownloadClaim {
    pub(super) owner: String,
    /// The attempt this pass belongs to, when it has one. A previous pass of
    /// the same attempt is dead by construction — `claim_attempt_for_run`
    /// refuses a second live pass — so its fresh-looking lease is reclaimable
    /// without waiting out the window. That is the resume path.
    pub(super) attempt_scope: Option<String>,
}

impl DownloadClaim {
    pub(super) fn new(attempt_scope: Option<&str>) -> Self {
        Self {
            owner: match attempt_scope {
                Some(attempt_id) => {
                    format!("dl:{attempt_id}:{}", uuid::Uuid::new_v4().simple())
                }
                None => format!("dl_{}", uuid::Uuid::new_v4().simple()),
            },
            attempt_scope: attempt_scope.map(str::to_string),
        }
    }

    pub(super) fn owner(&self) -> &str {
        &self.owner
    }

    /// Take the row for this pass and return the fencing token it now carries.
    ///
    /// The claim increments the token itself, so the value returned here is the
    /// only one this pass can ever write with: a reclaim moves the row past it,
    /// and every guarded write then matches nothing.
    ///
    /// A row a *different* scope is actively receiving — a lease younger than
    /// the reclaim window — is refused: two writers would append to the same
    /// part file, and when the source published no digest nothing would stop
    /// the interleaved bytes from being published as verified. A stale lease,
    /// an unowned row, or a previous pass of this attempt is reclaimable.
    pub(super) fn claim(&self, conn: &Connection, file_id: i64) -> Result<Option<i64>> {
        let lease_cutoff =
            (Utc::now() - Duration::minutes(DOWNLOAD_CLAIM_LEASE_MINUTES)).to_rfc3339();
        let same_attempt_pattern = self
            .attempt_scope
            .as_deref()
            .map(|attempt_id| format!("dl:{attempt_id}:%"));
        let token = conn
            .query_row(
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
            )
            .optional()?;
        Ok(token)
    }
}

/// Whether this pass still holds `file_id` with the token it was granted.
///
/// Asked immediately before publishing, which is the step the plan names. A
/// reclaim returns the row to the queue and bumps its token, so the answer turns
/// false the moment the pass loses its lease. Publishing is create-if-absent and
/// what was already published stays, so the check's job is to stop this worker
/// from naming a file the row no longer points at, and from recording a result
/// against the row its successor now holds.
pub(super) fn still_claimed(
    conn: &Connection,
    file_id: i64,
    claim: &DownloadClaim,
    token: i64,
) -> Result<bool> {
    let held: Option<i64> = conn
        .query_row(
            "SELECT claim_token FROM kemono_files WHERE id = ?1 AND claimed_by = ?2",
            params![file_id, claim.owner()],
            |row| row.get(0),
        )
        .optional()?;
    Ok(held == Some(token))
}

/// Settle one file row, but only while this pass still holds the claim it was
/// granted, and release the claim in the same statement.
///
/// Both halves are one statement on purpose. A settle that released a claim it no
/// longer held would clear the new owner's, and a settle that kept the claim
/// would leave a finished row looking like somebody is still working on it. The
/// `claimed_by`/`claim_token` predicate is the same one the pre-publish check
/// reads, so a pass that lost its lease is refused by the write itself rather
/// than by the check having been recent enough.
///
/// `assignments` is the caller's own `SET` fragment, using unnumbered `?`
/// placeholders that bind before the guard's.
pub(super) fn settle_claimed_file(
    conn: &Connection,
    file_id: i64,
    claim: &DownloadClaim,
    token: i64,
    assignments: &str,
    values: Vec<rusqlite::types::Value>,
) -> Result<bool> {
    let sql = format!(
        "UPDATE kemono_files
         SET {assignments}, claimed_at = NULL, claimed_by = ''
         WHERE id = ? AND claimed_by = ? AND claim_token = ?"
    );
    let mut bound = values;
    bound.push(file_id.into());
    bound.push(claim.owner().to_string().into());
    bound.push(token.into());
    Ok(conn.execute(&sql, rusqlite::params_from_iter(bound))? == 1)
}

/// Release download claims a crashed or killed round left behind.
///
/// A row written as `downloading` and then abandoned would never be picked up
/// again: the queue only claims `pending` and `failed`, so the resource would
/// stay invisible forever.
///
/// The reclaim also clears the owner and bumps the fencing token. It cannot know
/// whether the worker it is superseding is still writing, so it does not try to
/// stop it: it takes the row past the token that worker holds, and every write
/// that worker makes is conditional on that token. That is what makes "the lease
/// expired" mean "the old worker can no longer commit" instead of "the old
/// worker is assumed to have stopped".
/// How often a streaming receive renews its row lease. The reclaim window is
/// sixty minutes; renewing well inside it keeps a live receive from having its
/// row — and with it the part file it is appending to — handed to a second
/// pass while the first is still writing.
pub(super) const LEASE_RENEWAL_INTERVAL: std::time::Duration =
    std::time::Duration::from_secs(5 * 60);

/// How long a `downloading` row's lease is trusted before another pass may
/// take it. `reset_stale_download_claims`, `DownloadClaim::claim`, the manual
/// attempt's row reset, and `reconcile_published_files` all share the window:
/// a live receive renews roughly every `LEASE_RENEWAL_INTERVAL`, so the window
/// only has to outlast one renewal gap with margin.
pub(super) const DOWNLOAD_CLAIM_LEASE_MINUTES: i64 = 60;

pub(super) fn reset_stale_download_claims(conn: &Connection, lease_minutes: i64) -> Result<usize> {
    let cutoff = (Utc::now() - Duration::minutes(lease_minutes.max(1))).to_rfc3339();
    let recovered = conn.execute(
        "UPDATE kemono_files
         SET status = 'pending', claimed_at = NULL, claimed_by = '',
             claim_token = claim_token + 1, updated_at = ?1
         WHERE status = 'downloading'
           AND (claimed_at IS NULL OR claimed_at < ?2)",
        params![Utc::now().to_rfc3339(), cutoff],
    )?;
    Ok(recovered)
}

/// The state of one explicit request, or `None` when no such attempt exists.
pub(super) fn attempt_state(conn: &Connection, attempt_id: &str) -> Result<Option<String>> {
    let state = conn
        .query_row(
            "SELECT state FROM pawchive_attempts WHERE attempt_id = ?1",
            params![attempt_id],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    Ok(state)
}

/// What a cancel request found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CancelOutcome {
    /// The request was open and is now cancelled; `posts` of its works were
    /// still outstanding.
    Cancelled {
        posts: i64,
    },
    /// Already cancelled; repeating a cancel is not an error.
    AlreadyCancelled,
    /// Finished before the cancel arrived. Reporting it as cancelled would
    /// misdescribe a completed task, and there is nothing left to stop.
    AlreadyFinished,
    Unknown,
}

/// Cancel one explicit request.
///
/// Cancelling stops *subsequent* claims: the resource already receiving is
/// allowed to reach its own safe point — it writes to its own part file and only
/// names the final file after verifying it — and anything already published
/// stays where it is. The works it never reached are recorded as cancelled
/// rather than left queued, so the panel does not report outstanding work for a
/// task the user stopped.
pub fn cancel_attempt(conn: &Connection, attempt_id: &str) -> Result<CancelOutcome> {
    let Some(state) = attempt_state(conn, attempt_id)? else {
        return Ok(CancelOutcome::Unknown);
    };
    match state.as_str() {
        "cancelled" => Ok(CancelOutcome::AlreadyCancelled),
        "done" => Ok(CancelOutcome::AlreadyFinished),
        _ => {
            let now = Utc::now().to_rfc3339();
            // One transaction for both writes: the attempt flag and its posts'
            // cancelled rows are one decision, and a crash between two bare
            // statements left the attempt cancelled with posts still reading
            // as outstanding.
            let tx = conn.unchecked_transaction()?;
            let changed = tx.execute(
                "UPDATE pawchive_attempts SET state = 'cancelled', updated_at = ?1
                 WHERE attempt_id = ?2 AND state NOT IN ('done', 'cancelled')",
                params![now, attempt_id],
            )?;
            if changed == 0 {
                // The state moved between the read and the write; report what it
                // is now rather than claiming a cancel that did not happen.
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

/// Download a post's missing files, publish them, and record what was proven.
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

/// Download the files this post still needs, with specific settings.
///
/// Every resource is judged on its own: it is downloaded, or it is already at
/// its own reserved target, or it failed — and only the first two produce
/// evidence. Per-resource judgement decides what this pass fetches; it does not
/// decide whether the pass runs at all.
///
/// An automatic pass stops before the network when the work's folder already
/// holds content, because the date-level admission treats that as had. What that
/// costs is deliberate and documented on `resolve_post_folder`: a second work on
/// the same day, or an attachment added after the day's folder was filled, is
/// settled by that folder too. A manual attempt is not filtered by admission
/// (`pass_admission_settings`), so the same partial delivery can still be
/// supplemented by hand, under the authorized-root and no-overwrite rules.
///
/// The pooled connection is checked out per database phase and released before
/// each network await. Borrowing a checked-out guard across an await would make
/// this future `!Send` (a `rusqlite::Connection` is `Send` but not `Sync`), and
/// holding it for a whole download would occupy a pool slot for minutes.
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
    // The automatic path derives completion from evidence (the evaluator is
    // its only writer), so the interruption facts the report carries matter
    // only to the manual attempt's per-post states.
    .map(|report| report.fetched)
}
