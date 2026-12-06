//! Character library vector cleanup — port of Python `cleanup_character_references`.
//!
//! Policy (aligned with docs/OPERATIONS.md):
//! - Only delete `source_type=tag_single` (auto imports). Never delete protected/manual.
//! - `CLEANUP_MIN_REFERENCES` is a **floor** (keep at least N), not a max library size.
//! - Near-duplicate auto refs: cosine ≥ DUPLICATE (0.95) vs core → delete.
//! - Outlier auto refs: support_count < 2 (or max sim < MIN 0.35) → delete.
//! - Skip refs without valid non-degenerate embeddings (no mis-delete on placeholders).

use anyhow::Result;
use rusqlite::{params, Connection};
use serde_json::{json, Value};

fn env_bool(key: &str, default: bool) -> bool {
    std::env::var(key)
        .map(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(default)
}

fn env_f32(key: &str, default: f32) -> f32 {
    std::env::var(key)
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(default)
}

fn env_i64(key: &str, default: i64) -> i64 {
    std::env::var(key)
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .filter(|v| *v >= 0)
        .unwrap_or(default)
}

fn auto_cleanup_enabled() -> bool {
    env_bool("CHARACTER_IMPORT_AUTO_CLEANUP_ENABLED", true)
}

fn min_similarity() -> f32 {
    env_f32("CHARACTER_IMPORT_MIN_SIMILARITY", 0.35)
}

fn duplicate_similarity() -> f32 {
    env_f32("CHARACTER_IMPORT_DUPLICATE_SIMILARITY", 0.95)
}

/// Floor: do not clean characters with this many or fewer total refs.
fn cleanup_min_references() -> usize {
    env_i64("CHARACTER_IMPORT_CLEANUP_MIN_REFERENCES_PER_CHARACTER", 3).max(1) as usize
}

/// Core size target when building stable core (not a library size cap).
pub(crate) fn seed_core_size() -> usize {
    env_i64("CHARACTER_IMPORT_SEED_REFERENCES_PER_CHARACTER", 3).max(1) as usize
}

fn sim_at_least(score: f32, threshold: f32) -> bool {
    score + 1e-6 >= threshold
}

#[derive(Clone, Debug)]
pub(crate) struct RefRec {
    id: i64,
    source_type: String,
    pub(crate) vector: Vec<f32>,
    artist_id: Option<i64>,
    folder: String,
}

impl RefRec {
    pub(crate) fn is_auto_tag_single(&self) -> bool {
        self.source_type == "tag_single"
    }

    pub(crate) fn candidate(
        item_id: i64,
        vector: Vec<f32>,
        artist_id: Option<i64>,
        file_path: &str,
    ) -> Self {
        Self {
            id: -item_id,
            source_type: "tag_single".into(),
            vector,
            artist_id,
            folder: folder_key(file_path),
        }
    }
}

fn parse_embedding(blob: &[u8], dim: i64) -> Option<Vec<f32>> {
    if dim <= 0 {
        return None;
    }
    let dim = dim as usize;
    let need = dim.checked_mul(4)?;
    if blob.len() != need {
        return None;
    }
    let mut out = Vec::with_capacity(dim);
    let mut sum_sq = 0.0f32;
    for i in 0..dim {
        let start = i * 4;
        let bytes: [u8; 4] = blob[start..start + 4].try_into().ok()?;
        let v = f32::from_le_bytes(bytes);
        if !v.is_finite() {
            return None;
        }
        sum_sq += v * v;
        out.push(v);
    }
    // Placeholder / degenerate (all zeros or near-zero) — skip for cleanup votes.
    if sum_sq < 1e-12 {
        return None;
    }
    Some(out)
}

fn folder_key(file_path: &str) -> String {
    let p = file_path.replace('\\', "/");
    match p.rsplit_once('/') {
        Some((dir, _)) => dir.to_string(),
        None => String::new(),
    }
}

pub(crate) fn load_character_refs(conn: &Connection, character_id: i64) -> Result<Vec<RefRec>> {
    let (repo, variant, file) = crate::character_ccip::embedding_model_meta();
    let mut stmt = conn.prepare(
        "SELECT cr.id, cr.source_type, cr.embedding, cr.embedding_dim,
                i.artist_id, i.file_path
         FROM character_references cr
         LEFT JOIN items i ON i.id = cr.item_id
         WHERE cr.character_id = ?
           AND cr.embedding IS NOT NULL
           AND cr.embedding_dim = ?
           AND COALESCE(cr.verified, 1) = 1
           AND (
             (cr.embedding_model_repo_id = ? AND cr.embedding_model_variant = ? AND cr.embedding_model_file = ?)
             OR (cr.embedding_model_variant = ? AND (cr.embedding_model_file = '' OR cr.embedding_model_file IS NULL))
             OR (cr.embedding_model_repo_id = ? AND cr.embedding_model_variant = ?)
           )
         ORDER BY cr.id DESC",
    )?;
    let rows = stmt.query_map(
        params![
            character_id,
            crate::character_ccip::CCIP_EMBEDDING_DIM as i64,
            repo,
            variant,
            file,
            variant,
            repo,
            variant
        ],
        |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<Vec<u8>>>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, Option<i64>>(4)?,
                r.get::<_, Option<String>>(5)?,
            ))
        },
    )?;
    let mut out = Vec::new();
    for row in rows {
        let (id, source_type, emb, dim, artist_id, path) = row?;
        let Some(emb) = emb else {
            continue;
        };
        let Some(vector) = parse_embedding(&emb, dim) else {
            continue;
        };
        let folder = path.as_deref().map(folder_key).unwrap_or_default();
        out.push(RefRec {
            id,
            source_type,
            vector,
            artist_id,
            folder,
        });
    }
    Ok(out)
}

fn load_all_character_refs(
    conn: &Connection,
) -> Result<std::collections::HashMap<i64, Vec<RefRec>>> {
    let (repo, variant, file) = crate::character_ccip::embedding_model_meta();
    let mut stmt = conn.prepare_cached(
        "SELECT cr.character_id, cr.id, cr.source_type, cr.embedding, cr.embedding_dim,
                i.artist_id, i.file_path
         FROM character_references cr
         LEFT JOIN items i ON i.id = cr.item_id
         WHERE cr.embedding IS NOT NULL
           AND cr.embedding_dim = ?
           AND COALESCE(cr.verified, 1) = 1
           AND (
             (cr.embedding_model_repo_id = ? AND cr.embedding_model_variant = ? AND cr.embedding_model_file = ?)
             OR (cr.embedding_model_variant = ? AND (cr.embedding_model_file = '' OR cr.embedding_model_file IS NULL))
             OR (cr.embedding_model_repo_id = ? AND cr.embedding_model_variant = ?)
           )
         ORDER BY cr.character_id ASC, cr.id DESC",
    )?;
    let rows = stmt.query_map(
        params![
            crate::character_ccip::CCIP_EMBEDDING_DIM as i64,
            repo,
            variant,
            file,
            variant,
            repo,
            variant
        ],
        |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<Vec<u8>>>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, Option<i64>>(5)?,
                r.get::<_, Option<String>>(6)?,
            ))
        },
    )?;
    let mut by_char: std::collections::HashMap<i64, Vec<RefRec>> = std::collections::HashMap::new();
    for row in rows {
        let (character_id, id, source_type, emb, dim, artist_id, path) = row?;
        let Some(emb) = emb else {
            continue;
        };
        let Some(vector) = parse_embedding(&emb, dim) else {
            continue;
        };
        let folder = path.as_deref().map(folder_key).unwrap_or_default();
        by_char.entry(character_id).or_default().push(RefRec {
            id,
            source_type,
            vector,
            artist_id,
            folder,
        });
    }
    Ok(by_char)
}

fn density_order(refs: &[RefRec]) -> Vec<usize> {
    if refs.is_empty() {
        return Vec::new();
    }
    if refs.len() == 1 {
        return vec![0];
    }
    let dim = refs[0].vector.len();
    if dim == 0 || refs.iter().any(|reference| reference.vector.len() != dim) {
        return (0..refs.len()).collect();
    }
    let mut vector_sum = vec![0.0f32; dim];
    for reference in refs {
        for (sum, value) in vector_sum.iter_mut().zip(&reference.vector) {
            *sum += value;
        }
    }
    let mut ranked: Vec<(f32, usize)> = (0..refs.len())
        .map(|i| {
            let vector = &refs[i].vector;
            let density =
                (dot(vector, &vector_sum) - dot(vector, vector)) / (refs.len() - 1) as f32;
            (density, i)
        })
        .collect();
    ranked.sort_by(|a, b| {
        b.0.partial_cmp(&a.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.1.cmp(&b.1))
    });
    ranked.into_iter().map(|(_, i)| i).collect()
}

/// Prefer artist/folder spread then density (Python `_select_diverse_references` simplified).
pub(crate) fn select_diverse_indices(refs: &[RefRec], desired: usize) -> Vec<usize> {
    if desired == 0 || refs.is_empty() {
        return Vec::new();
    }
    let order = density_order(refs);
    let mut selected: Vec<usize> = Vec::new();
    let mut used_artists = std::collections::HashSet::new();
    let mut used_folders = std::collections::HashSet::new();
    let multi_artist = refs
        .iter()
        .filter_map(|r| r.artist_id)
        .collect::<std::collections::HashSet<_>>()
        .len()
        > 1;
    let multi_folder = refs
        .iter()
        .map(|r| r.folder.as_str())
        .filter(|f| !f.is_empty())
        .collect::<std::collections::HashSet<_>>()
        .len()
        > 1;

    let push = |selected: &mut Vec<usize>,
                used_artists: &mut std::collections::HashSet<i64>,
                used_folders: &mut std::collections::HashSet<String>,
                refs: &[RefRec],
                idx: usize| {
        if selected.contains(&idx) {
            return;
        }
        selected.push(idx);
        if let Some(a) = refs[idx].artist_id {
            used_artists.insert(a);
        }
        if !refs[idx].folder.is_empty() {
            used_folders.insert(refs[idx].folder.clone());
        }
    };

    let dup_s = duplicate_similarity();
    let min_s = min_similarity();
    let is_dup_of_selected = |selected: &[usize], idx: usize| -> bool {
        selected
            .iter()
            .any(|&s| sim_at_least(dot(&refs[idx].vector, &refs[s].vector), dup_s))
    };
    let is_supported_by_selected = |selected: &[usize], idx: usize| -> bool {
        selected.is_empty()
            || selected
                .iter()
                .any(|&s| sim_at_least(dot(&refs[idx].vector, &refs[s].vector), min_s))
    };

    // Anchor the densest prototype first so cross-artist and cross-folder passes
    // always evaluate `is_supported_by_selected` against the core medoid even
    // when the densest reference has no `artist_id` or `folder`.
    if let Some(&first_idx) = order.first() {
        push(
            &mut selected,
            &mut used_artists,
            &mut used_folders,
            refs,
            first_idx,
        );
    }
    // Tier 1: non-duplicate candidates supported (>= min_similarity) by the
    // already-chosen core, preferring artist/folder spread before same-source.
    if multi_artist {
        for &idx in &order {
            if selected.len() >= desired {
                break;
            }
            if let Some(a) = refs[idx].artist_id {
                if !used_artists.contains(&a)
                    && !is_dup_of_selected(&selected, idx)
                    && is_supported_by_selected(&selected, idx)
                {
                    push(
                        &mut selected,
                        &mut used_artists,
                        &mut used_folders,
                        refs,
                        idx,
                    );
                }
            }
        }
    }
    if multi_folder {
        for &idx in &order {
            if selected.len() >= desired {
                break;
            }
            let f = refs[idx].folder.clone();
            if !f.is_empty()
                && !used_folders.contains(&f)
                && !is_dup_of_selected(&selected, idx)
                && is_supported_by_selected(&selected, idx)
            {
                push(
                    &mut selected,
                    &mut used_artists,
                    &mut used_folders,
                    refs,
                    idx,
                );
            }
        }
    }
    for &idx in &order {
        if selected.len() >= desired {
            break;
        }
        if !is_dup_of_selected(&selected, idx) && is_supported_by_selected(&selected, idx) {
            push(
                &mut selected,
                &mut used_artists,
                &mut used_folders,
                refs,
                idx,
            );
        }
    }
    // Tier 2: supported near-duplicates still belong to the same cluster and
    // must outrank unsupported cross-artist/folder outliers.
    for &idx in &order {
        if selected.len() >= desired {
            break;
        }
        if is_supported_by_selected(&selected, idx) {
            push(
                &mut selected,
                &mut used_artists,
                &mut used_folders,
                refs,
                idx,
            );
        }
    }
    // Tier 3: unsupported fallback (only when the pool has fewer than `desired`
    // mutually supported items); preserve artist/folder diversity here too.
    if multi_artist {
        for &idx in &order {
            if selected.len() >= desired {
                break;
            }
            if let Some(a) = refs[idx].artist_id {
                if !used_artists.contains(&a) && !is_dup_of_selected(&selected, idx) {
                    push(
                        &mut selected,
                        &mut used_artists,
                        &mut used_folders,
                        refs,
                        idx,
                    );
                }
            }
        }
    }
    if multi_folder {
        for &idx in &order {
            if selected.len() >= desired {
                break;
            }
            let f = refs[idx].folder.clone();
            if !f.is_empty() && !used_folders.contains(&f) && !is_dup_of_selected(&selected, idx) {
                push(
                    &mut selected,
                    &mut used_artists,
                    &mut used_folders,
                    refs,
                    idx,
                );
            }
        }
    }
    for &idx in &order {
        if selected.len() >= desired {
            break;
        }
        push(
            &mut selected,
            &mut used_artists,
            &mut used_folders,
            refs,
            idx,
        );
    }
    selected
}

fn stable_core(refs: &[RefRec]) -> Vec<usize> {
    let desired = seed_core_size();
    // All verified non-`tag_single` references (`manual`, `cluster_verified`)
    // are trusted ground-truth prototypes: keep all of them in the voting core
    // (ordered by artist/folder diversity and density) rather than truncating
    // at `desired` in insertion order.
    let protected_indices: Vec<usize> = refs
        .iter()
        .enumerate()
        .filter(|(_, r)| r.source_type != "tag_single")
        .map(|(i, _)| i)
        .collect();
    if protected_indices.len() >= desired {
        let protected_refs: Vec<RefRec> =
            protected_indices.iter().map(|&i| refs[i].clone()).collect();
        let ordered = select_diverse_indices(&protected_refs, protected_refs.len());
        return ordered
            .into_iter()
            .map(|li| protected_indices[li])
            .collect();
    }
    let mut core_indices = protected_indices;
    let auto_indices: Vec<usize> = refs
        .iter()
        .enumerate()
        .filter(|(_, r)| r.source_type == "tag_single")
        .map(|(i, _)| i)
        .collect();
    if core_indices.is_empty() {
        // Pure auto: diversify among auto only
        let auto_refs: Vec<RefRec> = auto_indices.iter().map(|&i| refs[i].clone()).collect();
        let local = select_diverse_indices(&auto_refs, desired);
        return local.into_iter().map(|li| auto_indices[li]).collect();
    }
    // Fill from auto that sit in mid-band vs protected (not dup, not outlier)
    let protected_vecs: Vec<&[f32]> = core_indices
        .iter()
        .map(|&i| refs[i].vector.as_slice())
        .collect();
    let min_s = min_similarity();
    let dup_s = duplicate_similarity();
    let mut candidates = Vec::new();
    for &ai in &auto_indices {
        let v = &refs[ai].vector;
        let max_sim = protected_vecs
            .iter()
            .map(|p| dot(v, p))
            .fold(0.0f32, f32::max);
        if sim_at_least(max_sim, min_s) && !sim_at_least(max_sim, dup_s) {
            candidates.push(ai);
        }
    }
    if candidates.is_empty() {
        candidates = auto_indices.clone();
    }
    let cand_refs: Vec<RefRec> = candidates.iter().map(|&i| refs[i].clone()).collect();
    let need = desired.saturating_sub(core_indices.len());
    let local = select_diverse_indices(&cand_refs, need);
    for li in local {
        core_indices.push(candidates[li]);
    }
    if core_indices.len() < desired {
        let fallback: Vec<usize> = auto_indices
            .into_iter()
            .filter(|index| !core_indices.contains(index))
            .collect();
        let fallback_refs: Vec<RefRec> = fallback.iter().map(|&i| refs[i].clone()).collect();
        let need = desired.saturating_sub(core_indices.len());
        for local_index in select_diverse_indices(&fallback_refs, need) {
            core_indices.push(fallback[local_index]);
        }
    }
    core_indices
}

#[inline]
fn dot(a: &[f32], b: &[f32]) -> f32 {
    crate::character_clusters::dot(a, b)
}

pub(crate) struct CoreVote {
    pub(crate) duplicate: bool,
    pub(crate) supported: bool,
}

fn core_vote_with_params(
    vector: &[f32],
    core: &[&RefRec],
    min_s: f32,
    dup_s: f32,
    core_artist_count: usize,
) -> CoreVote {
    if core.is_empty() {
        return CoreVote {
            duplicate: false,
            supported: false,
        };
    }
    let mut max_similarity = 0.0f32;
    let mut support_count = 0usize;
    let mut first_support_artist: Option<i64> = None;
    let mut has_two_support_artists = false;
    for r in core {
        let s = dot(vector, &r.vector);
        if s > max_similarity {
            max_similarity = s;
        }
        if sim_at_least(s, min_s) {
            support_count += 1;
            if !has_two_support_artists {
                if let Some(aid) = r.artist_id {
                    match first_support_artist {
                        None => first_support_artist = Some(aid),
                        Some(first) if first != aid => has_two_support_artists = true,
                        _ => {}
                    }
                }
            }
        }
    }
    let artist_supported = core_artist_count < 2 || has_two_support_artists;
    CoreVote {
        duplicate: sim_at_least(max_similarity, dup_s),
        supported: support_count >= 2 && artist_supported,
    }
}

fn core_vote(vector: &[f32], core: &[&RefRec]) -> CoreVote {
    let core_artist_count = core
        .iter()
        .filter_map(|r| r.artist_id)
        .collect::<std::collections::HashSet<i64>>()
        .len();
    core_vote_with_params(
        vector,
        core,
        min_similarity(),
        duplicate_similarity(),
        core_artist_count,
    )
}

pub(crate) fn stable_core_records(refs: &[RefRec]) -> Vec<RefRec> {
    let core_indices = stable_core(refs);
    core_indices
        .into_iter()
        .map(|index| refs[index].clone())
        .collect()
}

pub(crate) fn core_vote_records(vector: &[f32], core: &[RefRec]) -> CoreVote {
    let core: Vec<&RefRec> = core.iter().collect();
    core_vote(vector, &core)
}

/// True when `vector` is within the near-duplicate threshold (`>= 0.95` by
/// default) of any reference in `existing`, including non-core kept references.
pub(crate) fn is_near_duplicate_of_any(vector: &[f32], existing: &[RefRec]) -> bool {
    let dup_s = duplicate_similarity();
    existing
        .iter()
        .any(|r| sim_at_least(dot(vector, &r.vector), dup_s))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CleanupDeleteKind {
    LowSimilarity,
    Duplicate,
}

fn count_verified_character_refs(conn: &Connection, character_id: i64) -> Result<usize> {
    Ok(load_character_refs(conn, character_id)?.len())
}

fn execute_cleanup_deletions_in_tx(
    conn: &Connection,
    planned_by_char: &[(i64, Vec<(i64, CleanupDeleteKind)>)],
    min_keep: usize,
) -> Result<(Vec<i64>, usize, usize)> {
    let mut deleted_ids = Vec::new();
    let mut deleted_low_similarity = 0usize;
    let mut deleted_duplicate = 0usize;
    if planned_by_char.is_empty() {
        return Ok((deleted_ids, deleted_low_similarity, deleted_duplicate));
    }

    conn.execute_batch("BEGIN IMMEDIATE")?;
    let result = (|| -> Result<()> {
        let mut stmt = conn.prepare_cached(
            "DELETE FROM character_references
             WHERE id = ?1
               AND character_id = ?2
               AND source_type = 'tag_single'
               AND COALESCE(verified, 1) = 1",
        )?;
        for (cid, planned) in planned_by_char {
            if planned.is_empty() {
                continue;
            }
            // Re-check each character's remaining verified active-model count
            // inside BEGIN IMMEDIATE so concurrent deletions never violate
            // `min_references_floor`.
            let mut live_remaining = count_verified_character_refs(conn, *cid)?;
            for &(ref_id, kind) in planned {
                if live_remaining <= min_keep {
                    break;
                }
                let changed = stmt.execute(params![ref_id, cid])?;
                if changed > 0 {
                    live_remaining = live_remaining.saturating_sub(changed);
                    deleted_ids.push(ref_id);
                    match kind {
                        CleanupDeleteKind::LowSimilarity => deleted_low_similarity += 1,
                        CleanupDeleteKind::Duplicate => deleted_duplicate += 1,
                    }
                }
            }
        }
        Ok(())
    })();
    match result {
        Ok(()) => conn.execute_batch("COMMIT")?,
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK");
            return Err(e);
        }
    }
    deleted_ids.sort_unstable();
    deleted_ids.dedup();
    Ok((deleted_ids, deleted_low_similarity, deleted_duplicate))
}

/// Vector quality cleanup for the whole library (or no-op when disabled / no vectors).
pub fn cleanup_character_references(conn: &Connection) -> Result<Value> {
    if !auto_cleanup_enabled() {
        return Ok(json!({
            "status": "skipped",
            "reason": "auto_cleanup_disabled",
            "auto_deleted_low_similarity": 0,
            "auto_deleted_duplicate": 0,
            "cleanup_deleted_reference_ids": [],
        }));
    }

    let min_keep = cleanup_min_references();
    let min_s = min_similarity();
    let dup_s = duplicate_similarity();
    let character_ids: Vec<i64> = conn
        .prepare_cached("SELECT id FROM characters ORDER BY id")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut refs_by_char = load_all_character_refs(conn)?;

    let mut planned_by_char: Vec<(i64, Vec<(i64, CleanupDeleteKind)>)> = Vec::new();
    let mut checked_auto = 0i64;
    let mut protected_count = 0i64;
    let mut characters_with_vectors = 0i64;
    let mut skipped_no_vectors = 0i64;

    for cid in character_ids {
        let Some(refs) = refs_by_char.remove(&cid) else {
            skipped_no_vectors += 1;
            continue;
        };
        if refs.is_empty() {
            skipped_no_vectors += 1;
            continue;
        }
        characters_with_vectors += 1;
        let auto_refs: Vec<&RefRec> = refs
            .iter()
            .filter(|r| r.source_type == "tag_single")
            .collect();
        let protected: Vec<&RefRec> = refs
            .iter()
            .filter(|r| r.source_type != "tag_single")
            .collect();
        checked_auto += auto_refs.len() as i64;
        protected_count += protected.len() as i64;
        if auto_refs.is_empty() {
            continue;
        }
        // Floor: total refs ≤ min keep → skip whole character
        if refs.len() <= min_keep {
            continue;
        }

        let core_idx = stable_core(&refs);
        let core: Vec<&RefRec> = core_idx.iter().map(|&i| &refs[i]).collect();
        let core_artist_count = core
            .iter()
            .filter_map(|r| r.artist_id)
            .collect::<std::collections::HashSet<i64>>()
            .len();
        let keep_ids: std::collections::HashSet<i64> = core.iter().map(|r| r.id).collect();
        let mut extra_kept_vectors: Vec<&[f32]> = Vec::new();
        for r in &protected {
            if !keep_ids.contains(&r.id) {
                extra_kept_vectors.push(r.vector.as_slice());
            }
        }

        let mut remaining = refs.len();
        let mut char_deletions: Vec<(i64, CleanupDeleteKind)> = Vec::new();
        for r in &auto_refs {
            if keep_ids.contains(&r.id) {
                continue;
            }
            if remaining <= min_keep {
                break;
            }
            let vote = core_vote_with_params(&r.vector, &core, min_s, dup_s, core_artist_count);
            if vote.duplicate
                || extra_kept_vectors
                    .iter()
                    .any(|k| sim_at_least(dot(&r.vector, k), dup_s))
            {
                char_deletions.push((r.id, CleanupDeleteKind::Duplicate));
                remaining -= 1;
                continue;
            }
            if !vote.supported {
                char_deletions.push((r.id, CleanupDeleteKind::LowSimilarity));
                remaining -= 1;
                continue;
            }
            extra_kept_vectors.push(r.vector.as_slice());
        }
        if !char_deletions.is_empty() {
            planned_by_char.push((cid, char_deletions));
        }
    }

    let (delete_ids, deleted_low_similarity, deleted_duplicate) =
        execute_cleanup_deletions_in_tx(conn, &planned_by_char, min_keep)?;

    Ok(json!({
        "status": if delete_ids.is_empty() { "ok" } else { "cleaned" },
        "auto_deleted_low_similarity": deleted_low_similarity,
        "auto_deleted_duplicate": deleted_duplicate,
        "cleanup_checked_references": checked_auto,
        "cleanup_protected_references": protected_count,
        "cleanup_deleted_reference_ids": delete_ids,
        "characters_with_vectors": characters_with_vectors,
        "characters_skipped_no_vectors": skipped_no_vectors,
        "min_references_floor": min_keep,
        "min_similarity": min_similarity(),
        "duplicate_similarity": duplicate_similarity(),
        "max_references_per_character": 0,
        "note": "min_references is a keep-floor; no default max library size",
    }))
}
