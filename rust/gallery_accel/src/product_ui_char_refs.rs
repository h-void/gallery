//! Character reference image management, verification, and index refresh.

use super::*;

// ---------------------------------------------------------------------------
// Character reference delete + rebuild index + import jobs
// ---------------------------------------------------------------------------

/// Where manually uploaded reference photos live. Kept under `DATA_DIR`, which
/// `media_roots` deliberately excludes from the authorized roots, so the scanner
/// and the folder organizer never see these files and `/api/file/preview`
/// policy is unchanged (uploads are served by their own id-based route).
pub fn character_references_dir() -> PathBuf {
    let data_dir = std::env::var("DATA_DIR").unwrap_or_else(|_| "data".into());
    Path::new(&data_dir).join("character-references")
}

/// Upload cap for one reference photo.
pub const REFERENCE_IMAGE_MAX_BYTES: usize = 10 * 1024 * 1024;

/// Sniff the image type from the leading bytes. Neither the client's file name
/// nor its `Content-Type` is trusted: a `.jpg` label on arbitrary bytes must not
/// be accepted, and the stored extension has to describe what we actually got.
/// Returns the canonical extension, or `None` for anything that is not one of
/// the supported photo formats.
pub fn reference_image_extension_for_bytes(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some("jpg");
    }
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        return Some("png");
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some("gif");
    }
    if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        return Some("webp");
    }
    if bytes.starts_with(b"BM") {
        return Some("bmp");
    }
    None
}

/// Store an uploaded photo under `DATA_DIR/character-references/<id>/`.
/// The name is generated here and the extension is the sniffed one, so nothing
/// the client sends can reach the stored path.
pub fn store_manual_reference_image(
    character_id: i64,
    extension: &str,
    bytes: &[u8],
) -> Result<PathBuf> {
    let dir = character_references_dir().join(character_id.to_string());
    std::fs::create_dir_all(&dir)?;
    let target = dir.join(format!("{}.{extension}", uuid::Uuid::new_v4().simple()));
    // Write beside the target then rename, so a failed write never leaves a
    // half-file that a preview request could serve.
    let staging = dir.join(format!(".{}.upload", uuid::Uuid::new_v4().simple()));
    std::fs::write(&staging, bytes)?;
    std::fs::rename(&staging, &target)?;
    Ok(target)
}

/// Validate that an uploaded character reference image path sits safely inside
/// `character_references_dir()` without escaping or traversal.
pub fn is_safe_character_reference_path(image_path: &Path) -> bool {
    if image_path.as_os_str().is_empty() {
        return false;
    }
    if image_path
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return false;
    }
    let base = character_references_dir();
    let Ok(path_canon) = crate::fs_util::safe_canonicalize(image_path) else {
        return image_path.starts_with(&base);
    };
    let Ok(base_canon) = crate::fs_util::safe_canonicalize(&base) else {
        return image_path.starts_with(&base);
    };
    path_canon.starts_with(&base_canon)
}

/// Best-effort removal of an uploaded reference file. A missing file is fine;
/// a path outside our own upload directory is refused, so a tampered or stale
/// `image_path` value cannot turn a reference delete into an arbitrary unlink.
pub fn remove_reference_image_file(image_path: &str) {
    if image_path.trim().is_empty() {
        return;
    }
    let path = Path::new(image_path);
    if !is_safe_character_reference_path(path) {
        log_warn!("character reference: refusing to delete outside upload dir: {image_path}");
        return;
    }
    let _ = std::fs::remove_file(path);
}

/// Drop every uploaded file owned by a character's manual references, then the
/// per-character directory itself when it is empty.
pub fn remove_character_reference_images(conn: &Connection, character_id: i64) -> Result<()> {
    let mut stmt = conn.prepare(
        "SELECT image_path FROM character_references
         WHERE character_id=? AND image_path IS NOT NULL",
    )?;
    let paths = stmt
        .query_map(params![character_id], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for path in paths {
        remove_reference_image_file(&path);
    }
    let _ = std::fs::remove_dir(character_references_dir().join(character_id.to_string()));
    Ok(())
}

/// Insert a manually added reference. Mirrors `insert_tag_single_reference`
/// (same model metadata) but stores the uploaded file instead of an item id.
pub fn insert_manual_reference(
    conn: &Connection,
    character_id: i64,
    image_path: &Path,
    embedding: &[f32],
) -> Result<i64> {
    let blob = crate::character_ccip::pack_embedding_blob(embedding)?;
    let (repo, variant, file) = crate::character_ccip::embedding_model_meta();
    let dim = crate::character_ccip::CCIP_EMBEDDING_DIM as i64;
    conn.execute(
        "INSERT INTO character_references
         (character_id, embedding, embedding_dim, source_type, item_id, created_at,
          embedding_model_repo_id, embedding_model_variant, embedding_model_file,
          embedding_updated_at, image_path)
         VALUES (?, ?, ?, 'manual', NULL, ?, ?, ?, ?, ?, ?)",
        params![
            character_id,
            blob,
            dim,
            now(),
            repo,
            variant,
            file,
            now(),
            image_path.to_string_lossy()
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

/// Embed a stored reference photo. Tests bypass the ONNX model the same way the
/// tag import does, so the upload path stays testable without OpenVINO.
pub fn embed_manual_reference_image(image_path: &Path) -> Result<Vec<f32>> {
    if fake_import_embedding_enabled() {
        return Ok(fake_embedding_for_item(1));
    }
    crate::character_ccip::embed_image_path(image_path)
}

/// Cheap pre-check before accepting an upload. A *cold* session is deliberately
/// not a refusal: the session loads on demand and is idle-unloaded after 10
/// minutes, so demanding `session_loaded` would reject the first upload after
/// every idle period. Only a structural problem — recognizer disabled, model
/// file missing, or a cached load failure — is worth refusing up front.
pub fn manual_reference_embedding_blocker() -> Option<&'static str> {
    if fake_import_embedding_enabled() {
        return None;
    }
    match crate::character_ccip::session_status()
        .get("reason")
        .and_then(|value| value.as_str())
    {
        Some("disabled") => Some("识别功能已关闭"),
        Some("ccip_model_not_found") => Some("识别模型未就绪，请先在「模型与推理」中准备"),
        Some("session_load_failed") => Some("识别模型加载失败，请先在「模型与推理」中重试准备"),
        _ => None,
    }
}

pub fn delete_character_reference(
    conn: &Connection,
    character_id: i64,
    reference_id: i64,
) -> Result<Value> {
    // `RETURNING` keeps "which file belongs to this row" and "the row is gone"
    // in one statement, so two concurrent deletes of the same reference cannot
    // both decide they own the file. A NULL image_path is a tag_single row: the
    // row is still deleted, it just owns no uploaded file.
    let deleted_row: Option<(i64, Option<String>)> = conn
        .query_row(
            "DELETE FROM character_references WHERE id=? AND character_id=?
             RETURNING id, image_path",
            params![reference_id, character_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    if let Some((_, Some(path))) = deleted_row.as_ref() {
        remove_reference_image_file(path);
    }
    let deleted = deleted_row.is_some() as i64;
    Ok(json!({
        "ok": deleted > 0,
        "character_id": character_id,
        "reference_id": reference_id,
        "deleted": deleted,
    }))
}

pub fn verify_character_reference(
    conn: &Connection,
    character_id: i64,
    reference_id: i64,
) -> Result<Value> {
    let exists: Option<i64> = conn
        .query_row(
            "SELECT COALESCE(verified, 1) FROM character_references WHERE id=? AND character_id=?",
            params![reference_id, character_id],
            |row| row.get(0),
        )
        .optional()?;
    let Some(_prev) = exists else {
        return Ok(json!({
            "ok": false,
            "character_id": character_id,
            "reference_id": reference_id,
            "verified": 0,
        }));
    };
    let updated = conn.execute(
        "UPDATE character_references SET verified = 1 WHERE id=? AND character_id=? AND COALESCE(verified, 1) = 0",
        params![reference_id, character_id],
    )? as i64;
    Ok(json!({
        "ok": true,
        "character_id": character_id,
        "reference_id": reference_id,
        "verified": updated,
    }))
}

pub fn verify_all_character_references(conn: &Connection, character_id: i64) -> Result<Value> {
    let char_exists: Option<i64> = conn
        .query_row(
            "SELECT id FROM characters WHERE id=?",
            params![character_id],
            |row| row.get(0),
        )
        .optional()?;
    if char_exists.is_none() {
        return Ok(json!({
            "ok": false,
            "character_id": character_id,
            "verified": 0,
        }));
    }
    let updated = conn.execute(
        "UPDATE character_references SET verified = 1 WHERE character_id=? AND COALESCE(verified, 1) = 0",
        params![character_id],
    )? as i64;
    Ok(json!({
        "ok": true,
        "character_id": character_id,
        "verified": updated,
    }))
}

pub fn discover_character_reference_candidates(
    conn: &Connection,
    roots: &crate::media_roots::MediaRoots,
    character_id: i64,
    limit: i64,
) -> Result<Value> {
    let char_name: Option<String> = conn
        .query_row(
            "SELECT name FROM characters WHERE id=?",
            params![character_id],
            |row| row.get(0),
        )
        .optional()?;
    let Some(char_name) = char_name else {
        return Ok(json!({
            "ok": false,
            "character_id": character_id,
            "added": 0,
            "error": "character not found",
        }));
    };
    let limit = limit.clamp(1, 24) as usize;

    // 1. Gather unreferenced image items tagged with `char_name` (preferring single-tag items first, then multi-tag items).
    let mut stmt = conn.prepare(
        "SELECT i.id, i.file_path, COALESCE(i.media_type, 'image') AS media_type,
                (SELECT COUNT(*) FROM item_tags it2 WHERE it2.item_id = i.id) AS tag_count
         FROM items i
         JOIN item_tags it ON it.item_id = i.id
         JOIN tags t ON t.id = it.tag_id
         WHERE i.missing = 0
           AND COALESCE(i.is_archive, 0) = 0
           AND (i.media_type = 'image' OR i.media_type IS NULL OR i.media_type = '')
           AND t.name = ?
           AND NOT EXISTS (
               SELECT 1 FROM character_references cr WHERE cr.item_id = i.id
           )
         ORDER BY tag_count ASC, i.id DESC
         LIMIT ?",
    )?;
    let tagged_candidates: Vec<(i64, String, String)> = stmt
        .query_map(params![char_name, (limit * 2) as i64], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?
        .collect::<rusqlite::Result<_>>()?;

    let (repo, variant, file) = crate::character_ccip::embedding_model_meta();
    let dim = crate::character_ccip::CCIP_EMBEDDING_DIM as i64;
    let mut added = 0i64;
    let mut scanned = 0i64;

    for (item_id, file_path, media_type) in tagged_candidates {
        if added as usize >= limit {
            break;
        }
        scanned += 1;
        let Ok(embedding) = embed_for_import_with_roots(roots, item_id, &file_path, &media_type)
        else {
            continue;
        };
        let Ok(blob) = crate::character_ccip::pack_embedding_blob(&embedding) else {
            continue;
        };
        let inserted = conn.execute(
            "INSERT INTO character_references
             (character_id, embedding, embedding_dim, source_type, item_id, created_at,
              embedding_model_repo_id, embedding_model_variant, embedding_model_file,
              embedding_updated_at, verified, prototype_role)
             VALUES (?, ?, ?, 'cluster_verified', ?, ?, ?, ?, ?, ?, 0, 'candidate')",
            params![
                character_id,
                blob,
                dim,
                item_id,
                now(),
                repo,
                variant,
                file,
                now(),
            ],
        )?;
        added += inserted as i64;
    }

    // 2. If we still have room and the character has verified reference embeddings,
    // scan recent untagged images from artists who have works of this character
    // and stage high-similarity matches (cosine >= 0.68) as verified=0 candidates.
    if (added as usize) < limit {
        let existing_refs =
            crate::character_cleanup::load_character_refs(conn, character_id).unwrap_or_default();
        let verified_vecs: Vec<(&[f32], f32)> = existing_refs
            .iter()
            .map(|r| r.vector.as_slice())
            .filter(|v| v.len() == crate::character_ccip::CCIP_EMBEDDING_DIM)
            .filter_map(|v| {
                let norm = crate::character_clusters::dot(v, v).sqrt();
                (norm > 1e-8).then_some((v, norm))
            })
            .collect();
        if !verified_vecs.is_empty() {
            let mut untagged_stmt = conn.prepare_cached(
                "SELECT i.id, i.file_path, COALESCE(i.media_type, 'image') AS media_type,
                        COALESCE(i.content_hash, '') AS content_hash
                 FROM items i
                 WHERE i.missing = 0
                   AND i.is_archive = 0
                   AND (i.media_type = 'image' OR i.media_type IS NULL OR i.media_type = '')
                   AND NOT EXISTS (SELECT 1 FROM item_tags it WHERE it.item_id = i.id)
                   AND NOT EXISTS (SELECT 1 FROM character_references cr WHERE cr.item_id = i.id)
                   AND (
                       i.artist_id IN (
                           SELECT DISTINCT t.artist_id FROM tags t WHERE t.name = ?
                       )
                       OR NOT EXISTS (SELECT 1 FROM tags t WHERE t.name = ?)
                   )
                 ORDER BY i.id DESC
                 LIMIT 40",
            )?;
            let untagged_rows: Vec<(i64, String, String, String)> = untagged_stmt
                .query_map(params![char_name, char_name], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                })?
                .collect::<rusqlite::Result<_>>()?;
            let use_db_cache = !fake_import_embedding_enabled();
            let mut db_cached = if use_db_cache {
                let hashes: Vec<&str> = untagged_rows
                    .iter()
                    .map(|(_, _, _, h)| h.as_str())
                    .filter(|h| !h.is_empty())
                    .collect();
                crate::character_ccip::load_cached_item_embeddings_batch(conn, &hashes)
            } else {
                std::collections::HashMap::new()
            };
            let mut newly_embedded: Vec<(String, Vec<f32>)> = Vec::new();
            for (item_id, file_path, media_type, content_hash) in untagged_rows {
                if added as usize >= limit {
                    break;
                }
                scanned += 1;
                let embedding = if use_db_cache && !content_hash.is_empty() {
                    if let Some(cached) = db_cached.get(&content_hash) {
                        cached.clone()
                    } else {
                        let Ok(vec) =
                            embed_for_import_with_roots(roots, item_id, &file_path, &media_type)
                        else {
                            continue;
                        };
                        db_cached.insert(content_hash.clone(), vec.clone());
                        newly_embedded.push((content_hash, vec.clone()));
                        vec
                    }
                } else {
                    let Ok(vec) =
                        embed_for_import_with_roots(roots, item_id, &file_path, &media_type)
                    else {
                        continue;
                    };
                    vec
                };
                let norm_a = crate::character_clusters::dot(&embedding, &embedding).sqrt();
                if norm_a <= 1e-8 {
                    continue;
                }
                let best_sim = verified_vecs
                    .iter()
                    .map(|&(v, norm_b)| {
                        crate::character_clusters::dot(&embedding, v) / (norm_a * norm_b)
                    })
                    .fold(f32::NEG_INFINITY, f32::max);
                if best_sim < 0.68 {
                    continue;
                }
                let Ok(blob) = crate::character_ccip::pack_embedding_blob(&embedding) else {
                    continue;
                };
                let inserted = conn.execute(
                    "INSERT INTO character_references
                     (character_id, embedding, embedding_dim, source_type, item_id, created_at,
                      embedding_model_repo_id, embedding_model_variant, embedding_model_file,
                      embedding_updated_at, verified, prototype_role)
                     VALUES (?, ?, ?, 'cluster_verified', ?, ?, ?, ?, ?, ?, 0, 'candidate')",
                    params![
                        character_id,
                        blob,
                        dim,
                        item_id,
                        now(),
                        repo,
                        variant,
                        file,
                        now(),
                    ],
                )?;
                added += inserted as i64;
            }
            if !newly_embedded.is_empty() {
                let pairs: Vec<(&str, &[f32])> = newly_embedded
                    .iter()
                    .map(|(h, v)| (h.as_str(), v.as_slice()))
                    .collect();
                crate::character_ccip::store_cached_item_embeddings_batch(conn, &pairs);
            }
        }
    }

    Ok(json!({
        "ok": true,
        "character_id": character_id,
        "character_name": char_name,
        "scanned": scanned,
        "added": added,
    }))
}

pub fn rebuild_character_index(conn: &Connection) -> Result<Value> {
    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM character_references", [], |r| {
            r.get(0)
        })
        .unwrap_or(0);
    // This endpoint refreshes and reports the reference inventory only; the
    // pure-Rust runtime has no embedding rebuild. Report that as the status
    // instead of claiming a successful rebuild that changed zero rows.
    Ok(json!({
        "ok": true,
        "status": "metadata_only",
        "reference_count": count,
        "rebuilt": 0,
        "message": "reference_inventory_refreshed_no_embedding_rebuild",
    }))
}
