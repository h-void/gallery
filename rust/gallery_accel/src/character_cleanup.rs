//! Character library vector cleanup (tag_single auto refs only; keep floor protected).

use std::collections::{HashMap, HashSet};

use anyhow::Result;
use rusqlite::{params, Connection};
use serde_json::{json, Value};

use crate::character_ccip::{decode_f32_embedding, embedding_model_meta, CCIP_EMBEDDING_DIM};
use crate::character_clusters::dot;
use crate::model_config::{env_bool, env_f32, env_i64_nonneg, in_immediate_tx, query_all_cached};

fn min_similarity() -> f32 {
    env_f32("CHARACTER_IMPORT_MIN_SIMILARITY", 0.35)
}
fn duplicate_similarity() -> f32 {
    env_f32("CHARACTER_IMPORT_DUPLICATE_SIMILARITY", 0.95)
}
pub(crate) fn seed_core_size() -> usize {
    env_i64_nonneg("CHARACTER_IMPORT_SEED_REFERENCES_PER_CHARACTER", 3).max(1) as usize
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

fn folder_key(file_path: &str) -> String {
    file_path
        .replace('\\', "/")
        .rsplit_once('/')
        .map_or_else(String::new, |(d, _)| d.into())
}

fn distinct_artist_count<'a>(refs: impl IntoIterator<Item = &'a RefRec>) -> usize {
    refs.into_iter()
        .filter_map(|r| r.artist_id)
        .collect::<HashSet<_>>()
        .len()
}

fn load_refs_filtered(
    conn: &Connection,
    character_id: Option<i64>,
) -> Result<HashMap<i64, Vec<RefRec>>> {
    let (repo, variant, _) = embedding_model_meta();
    let (char_filter, order_by) = if character_id.is_some() {
        ("AND cr.character_id = ?4", "cr.id DESC")
    } else {
        ("", "cr.character_id ASC, cr.id DESC")
    };
    let sql = format!(
        "SELECT cr.character_id, cr.id, cr.source_type, cr.embedding, cr.embedding_dim,
                i.artist_id, i.file_path
         FROM character_references cr LEFT JOIN items i ON i.id = cr.item_id
         WHERE cr.embedding IS NOT NULL AND cr.embedding_dim = ?1
           AND COALESCE(cr.verified, 1) = 1 {char_filter}
           AND cr.embedding_model_variant = ?3
           AND (cr.embedding_model_repo_id = ?2 OR cr.embedding_model_file = '' OR cr.embedding_model_file IS NULL)
         ORDER BY {order_by}"
    );
    let mut bind: Vec<rusqlite::types::Value> = vec![
        (CCIP_EMBEDDING_DIM as i64).into(),
        repo.into(),
        variant.into(),
    ];
    if let Some(cid) = character_id {
        bind.push(cid.into());
    }
    let rows = query_all_cached(conn, &sql, rusqlite::params_from_iter(&bind), |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, Option<Vec<u8>>>(3)?,
            r.get::<_, i64>(4)?,
            r.get::<_, Option<i64>>(5)?,
            r.get::<_, Option<String>>(6)?,
        ))
    })?;
    let mut by_char: HashMap<i64, Vec<RefRec>> = HashMap::new();
    for (cid, id, source_type, emb, dim, artist_id, path) in rows {
        if let Some(vector) = emb.and_then(|b| decode_f32_embedding(&b, dim, true, false)) {
            by_char.entry(cid).or_default().push(RefRec {
                id,
                source_type,
                vector,
                artist_id,
                folder: path.as_deref().map(folder_key).unwrap_or_default(),
            });
        }
    }
    Ok(by_char)
}

pub(crate) fn load_character_refs(conn: &Connection, character_id: i64) -> Result<Vec<RefRec>> {
    Ok(load_refs_filtered(conn, Some(character_id))?
        .remove(&character_id)
        .unwrap_or_default())
}

fn density_order(refs: &[RefRec]) -> Vec<usize> {
    let dim = refs.first().map_or(0, |r| r.vector.len());
    if refs.len() <= 1 || dim == 0 || refs.iter().any(|r| r.vector.len() != dim) {
        return (0..refs.len()).collect();
    }
    let mut sum = vec![0.0f32; dim];
    for r in refs {
        for (s, &v) in sum.iter_mut().zip(&r.vector) {
            *s += v;
        }
    }
    let denom = (refs.len() - 1) as f32;
    let mut ranked: Vec<(f32, usize)> = refs
        .iter()
        .enumerate()
        .map(|(i, r)| {
            (
                (dot(&r.vector, &sum) - dot(&r.vector, &r.vector)) / denom,
                i,
            )
        })
        .collect();
    ranked.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    ranked.into_iter().map(|(_, i)| i).collect()
}

/// Prefer artist/folder spread then density.
pub(crate) fn select_diverse_indices(refs: &[RefRec], desired: usize) -> Vec<usize> {
    if desired == 0 || refs.is_empty() {
        return Vec::new();
    }
    let order = density_order(refs);
    let multi_artist = distinct_artist_count(refs) > 1;
    let multi_folder = refs
        .iter()
        .filter(|r| !r.folder.is_empty())
        .map(|r| r.folder.as_str())
        .collect::<HashSet<_>>()
        .len()
        > 1;
    let (dup_s, min_s) = (duplicate_similarity(), min_similarity());
    let (mut selected, mut used_artists, mut used_folders) =
        (vec![order[0]], HashSet::new(), HashSet::new());
    if let Some(a) = refs[order[0]].artist_id {
        used_artists.insert(a);
    }
    if !refs[order[0]].folder.is_empty() {
        used_folders.insert(refs[order[0]].folder.as_str());
    }

    // (require_supported, reject_dup, spread: 0=any, 1=artist, 2=folder)
    for (need_sup, no_dup, spread) in [
        (true, true, 1),
        (true, true, 2),
        (true, true, 0),
        (true, false, 0),
        (false, true, 1),
        (false, true, 2),
        (false, false, 0),
    ] {
        if (spread == 1 && !multi_artist) || (spread == 2 && !multi_folder) {
            continue;
        }
        for &idx in &order {
            if selected.len() >= desired {
                return selected;
            }
            if selected.contains(&idx) {
                continue;
            }
            let r = &refs[idx];
            let spread_ok = match spread {
                1 => r.artist_id.is_some_and(|a| !used_artists.contains(&a)),
                2 => !r.folder.is_empty() && !used_folders.contains(r.folder.as_str()),
                _ => true,
            };
            let any_sim = |thr| {
                selected
                    .iter()
                    .any(|&s| sim_at_least(dot(&r.vector, &refs[s].vector), thr))
            };
            if spread_ok && (!no_dup || !any_sim(dup_s)) && (!need_sup || any_sim(min_s)) {
                selected.push(idx);
                if let Some(a) = r.artist_id {
                    used_artists.insert(a);
                }
                if !r.folder.is_empty() {
                    used_folders.insert(r.folder.as_str());
                }
            }
        }
    }
    selected
}

fn select_subset_diverse(refs: &[RefRec], indices: &[usize], desired: usize) -> Vec<usize> {
    let sub: Vec<RefRec> = indices.iter().map(|&i| refs[i].clone()).collect();
    select_diverse_indices(&sub, desired)
        .into_iter()
        .map(|li| indices[li])
        .collect()
}

fn stable_core(refs: &[RefRec]) -> Vec<usize> {
    let desired = seed_core_size();
    let (auto, protected): (Vec<usize>, Vec<usize>) =
        (0..refs.len()).partition(|&i| refs[i].is_auto_tag_single());
    if protected.len() >= desired {
        return select_subset_diverse(refs, &protected, protected.len());
    }
    if protected.is_empty() {
        return select_subset_diverse(refs, &auto, desired);
    }
    let mut core = protected;
    let (min_s, dup_s) = (min_similarity(), duplicate_similarity());
    let mut mid_band: Vec<usize> = auto
        .iter()
        .copied()
        .filter(|&ai| {
            let max_sim = core
                .iter()
                .map(|&pi| dot(&refs[ai].vector, &refs[pi].vector))
                .fold(0.0f32, f32::max);
            sim_at_least(max_sim, min_s) && !sim_at_least(max_sim, dup_s)
        })
        .collect();
    if mid_band.is_empty() {
        mid_band = auto.clone();
    }
    core.extend(select_subset_diverse(refs, &mid_band, desired - core.len()));
    if core.len() < desired {
        let rest: Vec<usize> = auto.into_iter().filter(|i| !core.contains(i)).collect();
        core.extend(select_subset_diverse(refs, &rest, desired - core.len()));
    }
    core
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
    let (mut max_sim, mut support, mut first_artist, mut two_artists) =
        (0.0f32, 0usize, None, false);
    for r in core {
        let s = dot(vector, &r.vector);
        max_sim = max_sim.max(s);
        if sim_at_least(s, min_s) {
            support += 1;
            if let Some(aid) = r.artist_id.filter(|_| !two_artists) {
                match first_artist {
                    None => first_artist = Some(aid),
                    Some(first) if first != aid => two_artists = true,
                    _ => {}
                }
            }
        }
    }
    CoreVote {
        duplicate: !core.is_empty() && sim_at_least(max_sim, dup_s),
        supported: support >= 2 && (core_artist_count < 2 || two_artists),
    }
}

pub(crate) fn stable_core_records(refs: &[RefRec]) -> Vec<RefRec> {
    stable_core(refs)
        .into_iter()
        .map(|i| refs[i].clone())
        .collect()
}

pub(crate) fn core_vote_records(vector: &[f32], core: &[RefRec]) -> CoreVote {
    let refs: Vec<&RefRec> = core.iter().collect();
    core_vote_with_params(
        vector,
        &refs,
        min_similarity(),
        duplicate_similarity(),
        distinct_artist_count(core),
    )
}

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

fn execute_cleanup_deletions_in_tx(
    conn: &Connection,
    planned_by_char: &[(i64, Vec<(i64, CleanupDeleteKind)>)],
    min_keep: usize,
) -> Result<(Vec<i64>, usize, usize)> {
    if planned_by_char.is_empty() {
        return Ok((Vec::new(), 0, 0));
    }
    let (mut deleted_ids, mut deleted_low, mut deleted_dup) = (Vec::new(), 0usize, 0usize);
    in_immediate_tx(conn, |tx| {
        let mut stmt = tx.prepare_cached(
            "DELETE FROM character_references
             WHERE id = ?1 AND character_id = ?2
               AND source_type = 'tag_single' AND COALESCE(verified, 1) = 1",
        )?;
        for (cid, planned) in planned_by_char {
            if planned.is_empty() {
                continue;
            }
            let mut live = load_character_refs(tx, *cid)?.len();
            for &(ref_id, kind) in planned {
                if live <= min_keep {
                    break;
                }
                let changed = stmt.execute(params![ref_id, cid])?;
                if changed > 0 {
                    live = live.saturating_sub(changed);
                    deleted_ids.push(ref_id);
                    match kind {
                        CleanupDeleteKind::LowSimilarity => deleted_low += 1,
                        CleanupDeleteKind::Duplicate => deleted_dup += 1,
                    }
                }
            }
        }
        Ok(())
    })?;
    deleted_ids.sort_unstable();
    deleted_ids.dedup();
    Ok((deleted_ids, deleted_low, deleted_dup))
}

/// Vector quality cleanup for the whole library (or no-op when disabled / no vectors).
pub fn cleanup_character_references(conn: &Connection) -> Result<Value> {
    if !env_bool("CHARACTER_IMPORT_AUTO_CLEANUP_ENABLED", true) {
        return Ok(json!({
            "status": "skipped", "reason": "auto_cleanup_disabled",
            "auto_deleted_low_similarity": 0, "auto_deleted_duplicate": 0,
            "cleanup_deleted_reference_ids": [],
        }));
    }
    let min_keep =
        env_i64_nonneg("CHARACTER_IMPORT_CLEANUP_MIN_REFERENCES_PER_CHARACTER", 3).max(1) as usize;
    let (min_s, dup_s) = (min_similarity(), duplicate_similarity());
    let character_ids = query_all_cached(conn, "SELECT id FROM characters ORDER BY id", [], |r| {
        r.get::<_, i64>(0)
    })?;
    let mut refs_by_char = load_refs_filtered(conn, None)?;
    let mut planned_by_char = Vec::new();
    let (mut checked_auto, mut protected_count, mut chars_with_vecs, mut skipped_no_vecs) =
        (0i64, 0i64, 0i64, 0i64);

    for cid in character_ids {
        let Some(refs) = refs_by_char.remove(&cid).filter(|r| !r.is_empty()) else {
            skipped_no_vecs += 1;
            continue;
        };
        chars_with_vecs += 1;
        let (auto_refs, protected): (Vec<&RefRec>, Vec<&RefRec>) =
            refs.iter().partition(|r| r.is_auto_tag_single());
        checked_auto += auto_refs.len() as i64;
        protected_count += protected.len() as i64;
        if auto_refs.is_empty() || refs.len() <= min_keep {
            continue;
        }
        let core: Vec<&RefRec> = stable_core(&refs).into_iter().map(|i| &refs[i]).collect();
        let core_artists = distinct_artist_count(core.iter().copied());
        let keep_ids: HashSet<i64> = core.iter().map(|r| r.id).collect();
        let mut extra_kept: Vec<&[f32]> = protected
            .iter()
            .filter(|r| !keep_ids.contains(&r.id))
            .map(|r| r.vector.as_slice())
            .collect();

        let (mut remaining, mut deletions) = (refs.len(), Vec::new());
        for r in &auto_refs {
            if keep_ids.contains(&r.id) {
                continue;
            }
            if remaining <= min_keep {
                break;
            }
            let vote = core_vote_with_params(&r.vector, &core, min_s, dup_s, core_artists);
            if vote.duplicate
                || extra_kept
                    .iter()
                    .any(|k| sim_at_least(dot(&r.vector, k), dup_s))
            {
                deletions.push((r.id, CleanupDeleteKind::Duplicate));
                remaining -= 1;
            } else if !vote.supported {
                deletions.push((r.id, CleanupDeleteKind::LowSimilarity));
                remaining -= 1;
            } else {
                extra_kept.push(r.vector.as_slice());
            }
        }
        if !deletions.is_empty() {
            planned_by_char.push((cid, deletions));
        }
    }

    let (delete_ids, deleted_low, deleted_dup) =
        execute_cleanup_deletions_in_tx(conn, &planned_by_char, min_keep)?;
    Ok(json!({
        "status": if delete_ids.is_empty() { "ok" } else { "cleaned" },
        "auto_deleted_low_similarity": deleted_low, "auto_deleted_duplicate": deleted_dup,
        "cleanup_checked_references": checked_auto, "cleanup_protected_references": protected_count,
        "cleanup_deleted_reference_ids": delete_ids, "characters_with_vectors": chars_with_vecs,
        "characters_skipped_no_vectors": skipped_no_vecs, "min_references_floor": min_keep,
        "min_similarity": min_s, "duplicate_similarity": dup_s, "max_references_per_character": 0,
        "note": "min_references is a keep-floor; no default max library size",
    }))
}
