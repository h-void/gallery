//! Independent ML embedding cache (`IMAGE_PREVIEW_CACHE_DIR/ml_embeddings.db`)
//! and single-slot ONNX model coordinator (`MlSlotCoordinator`).
//!
//! Hard invariants:
//! - Background pre-computed CCIP embeddings live strictly in `ml_embeddings.db`,
//!   never in `gallery.db`, keeping scheduled `db-backups/` snapshots compact.
//! - Legacy main-DB `ccip_item_embeddings` rows stay read-only readable and migrate on demand.
//! - `MlSlotCoordinator` guarantees at most ONE ONNX model (CCIP or WD14) resident in RAM.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Instant;

use anyhow::{Context, Result};
use rusqlite::{params, Connection};
use serde::Serialize;
use serde_json::{json, Value};

use crate::character_ccip::{
    embed_candidates_batch_with_roots, embedding_model_cache_key, lookup_legacy_ccip_embedding,
    pack_embedding_blob, parse_embedding_blob, query_hash_embeddings_chunked, CCIP_EMBEDDING_DIM,
};
use crate::media_roots::MediaRoots;
use crate::model_config::{
    items_mtime_size_exprs, lock_unpoison, non_empty_env, query_all, query_i64, query_opt,
    sql_placeholders, utc_now_iso,
};
use crate::sfw_filter::table_exists;

pub const DEFAULT_PREEMBED_BATCH_SIZE: usize = 32;
pub const MAX_PREEMBED_BATCH_SIZE: usize = 500;

const UPSERT_ITEM_SQL: &str = "INSERT INTO ccip_cached_embeddings
     (item_id, model_id, dim, embedding, file_mtime, file_size, updated_at)
     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
     ON CONFLICT(item_id) DO UPDATE SET
       model_id = excluded.model_id, dim = excluded.dim, embedding = excluded.embedding,
       file_mtime = excluded.file_mtime, file_size = excluded.file_size,
       updated_at = excluded.updated_at";
const CACHE_TABLES: [&str; 2] = ["ccip_cached_embeddings", "ccip_cached_hash_embeddings"];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MlModelSlot {
    #[default]
    Idle,
    Ccip,
    Wd14,
}

impl MlModelSlot {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Ccip => "ccip",
            Self::Wd14 => "wd14",
        }
    }
}

type UnloadHook = Arc<dyn Fn() + Send + Sync>;

#[derive(Default)]
struct CoordinatorState {
    active: MlModelSlot,
    switches: u64,
    last_switch_at: Option<Instant>,
    ccip_unloader: Option<UnloadHook>,
    wd14_unloader: Option<UnloadHook>,
}

/// Process-wide single-slot mutual exclusion coordinator shared by CCIP and WD14.
#[derive(Default)]
pub struct MlSlotCoordinator {
    execution_lock: Mutex<()>,
    state: Mutex<CoordinatorState>,
}

pub struct MlSlotLease<'a> {
    _guard: MutexGuard<'a, ()>,
    slot: MlModelSlot,
}

impl MlSlotLease<'_> {
    pub fn slot(&self) -> MlModelSlot {
        self.slot
    }
}

impl MlSlotCoordinator {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register_unloader<F: Fn() + Send + Sync + 'static>(&self, slot: MlModelSlot, hook: F) {
        let mut s = lock_unpoison(&self.state);
        match slot {
            MlModelSlot::Ccip => s.ccip_unloader = Some(Arc::new(hook)),
            MlModelSlot::Wd14 => s.wd14_unloader = Some(Arc::new(hook)),
            MlModelSlot::Idle => {}
        }
    }

    pub fn acquire(&self, target: MlModelSlot) -> MlSlotLease<'_> {
        let guard = lock_unpoison(&self.execution_lock);
        let outgoing = {
            let s = lock_unpoison(&self.state);
            (s.active != MlModelSlot::Idle && s.active != target).then(|| {
                let hook = match s.active {
                    MlModelSlot::Ccip => s.ccip_unloader.clone(),
                    MlModelSlot::Wd14 => s.wd14_unloader.clone(),
                    MlModelSlot::Idle => None,
                };
                (s.active, hook)
            })
        };
        let switched = outgoing.is_some();
        if let Some((prev, hook)) = outgoing {
            if let Some(unload) = hook {
                unload();
            }
            log_info!(
                "gallery-accel: ml-slot switched {} -> {}",
                prev.as_str(),
                target.as_str()
            );
        }
        let mut s = lock_unpoison(&self.state);
        if switched || s.active != target {
            s.active = target;
            s.last_switch_at = Some(Instant::now());
        }
        if switched {
            s.switches = s.switches.saturating_add(1);
        }
        drop(s);
        MlSlotLease {
            _guard: guard,
            slot: target,
        }
    }

    pub fn mark_idle_if(&self, slot: MlModelSlot) {
        let mut s = lock_unpoison(&self.state);
        if s.active == slot {
            s.active = MlModelSlot::Idle;
        }
    }

    pub fn force_unload_all(&self) {
        let _guard = lock_unpoison(&self.execution_lock);
        let hooks = {
            let s = lock_unpoison(&self.state);
            [s.ccip_unloader.clone(), s.wd14_unloader.clone()]
        };
        for unload in hooks.into_iter().flatten() {
            unload();
        }
        lock_unpoison(&self.state).active = MlModelSlot::Idle;
    }

    pub fn active_slot(&self) -> MlModelSlot {
        lock_unpoison(&self.state).active
    }
    pub fn switches(&self) -> u64 {
        lock_unpoison(&self.state).switches
    }
    pub fn status_json(&self) -> Value {
        let s = lock_unpoison(&self.state);
        json!({
            "active_slot": s.active.as_str(), "switches": s.switches,
            "single_slot_enforced": true,
            "seconds_since_last_switch": s.last_switch_at.map(|t| t.elapsed().as_secs()),
        })
    }
}

pub fn global_ml_slot_coordinator() -> &'static MlSlotCoordinator {
    static COORDINATOR: OnceLock<MlSlotCoordinator> = OnceLock::new();
    COORDINATOR.get_or_init(MlSlotCoordinator::new)
}

pub fn ml_embeddings_db_path() -> PathBuf {
    let data_dir = non_empty_env("DATA_DIR").unwrap_or_else(|| "data".into());
    crate::media_serve::resolve_cache_dir(
        "ML_EMBEDDINGS_DB_PATH",
        Some("ml_embeddings.db"),
        Some(
            PathBuf::from(data_dir)
                .join("cache")
                .join("ml_embeddings.db"),
        ),
    )
    .unwrap()
}

#[derive(Clone, Debug)]
pub struct CachedItemEmbedding {
    pub vector: Vec<f32>,
    pub file_mtime: i64,
    pub file_size: i64,
    pub dim: usize,
}

pub(crate) type PendingItemEmbedding = (i64, Vec<f32>, i64, i64, Option<String>);

#[derive(Clone, Copy)]
pub struct ItemEmbeddingRecord<'a> {
    pub item_id: i64,
    pub model_id: &'a str,
    pub embedding: &'a [f32],
    pub file_mtime: i64,
    pub file_size: i64,
}

pub struct MlEmbeddingsStore {
    path: PathBuf,
    conn: Connection,
}

impl MlEmbeddingsStore {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create ml_embeddings cache dir {}", parent.display()))?;
        }
        let conn = Connection::open(&path)
            .with_context(|| format!("open ml_embeddings cache db {}", path.display()))?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;
             PRAGMA busy_timeout = 5000; PRAGMA temp_store = MEMORY;
             CREATE TABLE IF NOT EXISTS ccip_cached_embeddings (
                 item_id INTEGER PRIMARY KEY, model_id TEXT NOT NULL, dim INTEGER NOT NULL,
                 embedding BLOB NOT NULL, file_mtime INTEGER NOT NULL DEFAULT 0,
                 file_size INTEGER NOT NULL DEFAULT 0, updated_at TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_ccip_cached_embeddings_model
                 ON ccip_cached_embeddings(model_id);
             CREATE TABLE IF NOT EXISTS ccip_cached_hash_embeddings (
                 content_hash TEXT NOT NULL, model_id TEXT NOT NULL, dim INTEGER NOT NULL,
                 embedding BLOB NOT NULL, updated_at TEXT NOT NULL,
                 PRIMARY KEY (content_hash, model_id)
             ) WITHOUT ROWID;",
        )
        .context("initialize ml_embeddings.db schema")?;
        Ok(Self { path, conn })
    }

    pub fn open_default() -> Result<Self> {
        Self::open(ml_embeddings_db_path())
    }
    pub fn path(&self) -> &Path {
        &self.path
    }
    pub fn db_size_bytes(&self) -> u64 {
        std::fs::metadata(&self.path).map_or(0, |m| m.len())
    }

    pub fn get_item_embedding(
        &self,
        item_id: i64,
        model_id: &str,
        expected_mtime: Option<i64>,
        expected_size: Option<i64>,
    ) -> Result<Option<Vec<f32>>> {
        let row = query_opt(
            &self.conn,
            "SELECT model_id, dim, embedding, file_mtime, file_size FROM ccip_cached_embeddings WHERE item_id = ?1",
            params![item_id],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, Vec<u8>>(2)?, r.get::<_, i64>(3)?, r.get::<_, i64>(4)?)),
        )?;
        Ok(row.and_then(|(m, dim, blob, mtime, size)| {
            (m == model_id
                && expected_mtime.is_none_or(|e| mtime == e)
                && expected_size.is_none_or(|e| size == e))
            .then(|| parse_embedding_blob(&blob, dim))
            .flatten()
        }))
    }

    pub fn get_item_embeddings_batch(
        &self,
        item_ids: &[i64],
        model_id: &str,
    ) -> Result<HashMap<i64, CachedItemEmbedding>> {
        let mut out = HashMap::new();
        let mut unique = item_ids.to_vec();
        unique.sort_unstable();
        unique.dedup();
        for chunk in unique.chunks(250) {
            let sql = format!(
                "SELECT item_id, dim, embedding, file_mtime, file_size FROM ccip_cached_embeddings
                 WHERE model_id = ? AND item_id IN ({})",
                sql_placeholders(chunk.len())
            );
            let mut bind: Vec<rusqlite::types::Value> = Vec::with_capacity(chunk.len() + 1);
            bind.push(model_id.to_string().into());
            bind.extend(chunk.iter().copied().map(Into::into));
            for rec in query_all(&self.conn, &sql, rusqlite::params_from_iter(&bind), |r| {
                let (id, dim, blob, file_mtime, file_size): (i64, i64, Vec<u8>, i64, i64) =
                    (r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?);
                Ok(parse_embedding_blob(&blob, dim).map(|vector| {
                    (
                        id,
                        CachedItemEmbedding {
                            dim: vector.len(),
                            vector,
                            file_mtime,
                            file_size,
                        },
                    )
                }))
            })?
            .into_iter()
            .flatten()
            {
                out.insert(rec.0, rec.1);
            }
        }
        Ok(out)
    }

    pub fn cached_item_fingerprints(&self, model_id: &str) -> Result<HashMap<i64, (i64, i64)>> {
        Ok(query_all(
            &self.conn,
            "SELECT item_id, file_mtime, file_size FROM ccip_cached_embeddings WHERE model_id = ?1",
            params![model_id],
            |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?))),
        )?
        .into_iter()
        .collect())
    }

    pub fn upsert_item_embedding(
        &self,
        id: i64,
        model_id: &str,
        emb: &[f32],
        mtime: i64,
        size: i64,
    ) -> Result<()> {
        let blob = pack_embedding_blob(emb)?;
        self.conn.execute(
            UPSERT_ITEM_SQL,
            params![
                id,
                model_id,
                emb.len() as i64,
                blob,
                mtime,
                size,
                utc_now_iso()
            ],
        )?;
        Ok(())
    }

    pub fn upsert_item_embeddings_batch(
        &mut self,
        records: &[ItemEmbeddingRecord<'_>],
    ) -> Result<usize> {
        if records.is_empty() {
            return Ok(0);
        }
        let now = utc_now_iso();
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        {
            let mut stmt = tx.prepare(UPSERT_ITEM_SQL)?;
            for r in records {
                let blob = pack_embedding_blob(r.embedding)?;
                stmt.execute(params![
                    r.item_id,
                    r.model_id,
                    r.embedding.len() as i64,
                    blob,
                    r.file_mtime,
                    r.file_size,
                    now
                ])?;
            }
        }
        tx.commit()?;
        Ok(records.len())
    }

    pub(crate) fn upsert_batch_with_hashes(
        &mut self,
        model_id: &str,
        entries: &[PendingItemEmbedding],
    ) -> Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        let records: Vec<ItemEmbeddingRecord<'_>> = entries
            .iter()
            .map(
                |(item_id, v, file_mtime, file_size, _)| ItemEmbeddingRecord {
                    item_id: *item_id,
                    model_id,
                    embedding: v.as_slice(),
                    file_mtime: *file_mtime,
                    file_size: *file_size,
                },
            )
            .collect();
        self.upsert_item_embeddings_batch(&records)?;
        let pairs: Vec<(&str, &[f32])> = entries
            .iter()
            .filter_map(|(_, v, _, _, h)| h.as_deref().map(|s| (s, v.as_slice())))
            .collect();
        self.upsert_hash_embeddings_batch(model_id, &pairs)?;
        Ok(())
    }

    pub fn get_hash_embedding(
        &self,
        content_hash: &str,
        model_id: &str,
    ) -> Result<Option<Vec<f32>>> {
        if content_hash.is_empty() {
            return Ok(None);
        }
        let row = query_opt(
            &self.conn,
            "SELECT dim, embedding FROM ccip_cached_hash_embeddings WHERE content_hash = ?1 AND model_id = ?2",
            params![content_hash, model_id],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?)),
        )?;
        Ok(row.and_then(|(dim, blob)| parse_embedding_blob(&blob, dim)))
    }

    pub fn get_hash_embeddings_batch(
        &self,
        hashes: &[&str],
        model_id: &str,
    ) -> Result<HashMap<String, Vec<f32>>> {
        query_hash_embeddings_chunked(
            &self.conn,
            "ccip_cached_hash_embeddings",
            "model_id",
            "dim",
            hashes,
            model_id,
        )
    }

    pub fn upsert_hash_embeddings_batch(
        &mut self,
        model_id: &str,
        pairs: &[(&str, &[f32])],
    ) -> Result<usize> {
        if pairs.is_empty() {
            return Ok(0);
        }
        let (now, mut written) = (utc_now_iso(), 0usize);
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO ccip_cached_hash_embeddings (content_hash, model_id, dim, embedding, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(content_hash, model_id) DO UPDATE SET
                   dim = excluded.dim, embedding = excluded.embedding, updated_at = excluded.updated_at",
            )?;
            for &(hash, vec) in pairs {
                if !hash.is_empty() {
                    if let Ok(blob) = pack_embedding_blob(vec) {
                        stmt.execute(params![hash, model_id, vec.len() as i64, blob, now])?;
                        written += 1;
                    }
                }
            }
        }
        tx.commit()?;
        Ok(written)
    }

    pub fn count_item_embeddings(&self, model_id: &str) -> Result<i64> {
        Ok(query_i64(
            &self.conn,
            "SELECT COUNT(*) FROM ccip_cached_embeddings WHERE model_id = ?1",
            params![model_id],
        )?)
    }

    pub fn delete_items(&self, item_ids: &[i64]) -> Result<usize> {
        let mut deleted = 0usize;
        for chunk in item_ids.chunks(250) {
            let sql = format!(
                "DELETE FROM ccip_cached_embeddings WHERE item_id IN ({})",
                sql_placeholders(chunk.len())
            );
            deleted += self.conn.execute(&sql, rusqlite::params_from_iter(chunk))?;
        }
        Ok(deleted)
    }

    fn delete_both(&self, suffix: &str, p: impl rusqlite::Params + Copy) -> Result<usize> {
        let mut n = 0;
        for tbl in CACHE_TABLES {
            n += self
                .conn
                .execute(&format!("DELETE FROM {tbl}{suffix}"), p)?;
        }
        Ok(n)
    }

    pub fn prune_stale_models(&self, current_model_id: &str) -> Result<usize> {
        self.delete_both(" WHERE model_id != ?1", params![current_model_id])
    }

    pub fn prune_missing_items(&self, active_item_ids: &HashSet<i64>) -> Result<usize> {
        let stale: Vec<i64> = query_all(
            &self.conn,
            "SELECT item_id FROM ccip_cached_embeddings",
            [],
            |r| r.get(0),
        )?
        .into_iter()
        .filter(|id| !active_item_ids.contains(id))
        .collect();
        self.delete_items(&stale)
    }

    pub fn clear(&self) -> Result<usize> {
        self.delete_both("", [])
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct CcipEmbeddingsStatus {
    pub ok: bool,
    pub model_id: String,
    pub cache_db_path: String,
    pub cache_db_size_bytes: u64,
    pub total_items: i64,
    pub embedded_items: i64,
    pub pending_items: i64,
    pub legacy_main_db_count: i64,
    pub model_present: bool,
    pub active_ml_slot: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct CcipPreembedBatchReport {
    pub ok: bool,
    pub status: String,
    pub model_id: String,
    pub cache_db_path: String,
    pub processed: usize,
    pub embedded: usize,
    pub migrated_from_cache: usize,
    pub failed: usize,
    pub total_items: i64,
    pub embedded_items: i64,
    pub pending_items: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

struct ActiveImageRow {
    id: i64,
    file_path: String,
    file_mtime: i64,
    file_size: i64,
    content_hash: String,
}

fn load_preembed_plan(
    main_conn: &Connection,
    store: &MlEmbeddingsStore,
    model_id: &str,
    batch_limit: usize,
) -> Result<(i64, i64, Vec<ActiveImageRow>)> {
    let (mtime_expr, size_expr) = items_mtime_size_exprs(main_conn, "");
    let sql = format!(
        "SELECT id, file_path, {mtime_expr}, {size_expr},
                CASE WHEN hash_status = 'done' THEN COALESCE(content_hash, '') ELSE '' END
         FROM items
         WHERE missing = 0 AND COALESCE(is_archive, 0) = 0
           AND (media_type = 'image' OR media_type = '')
         ORDER BY id ASC"
    );
    let active_rows = query_all(main_conn, &sql, [], |r| {
        Ok(ActiveImageRow {
            id: r.get(0)?,
            file_path: r.get(1)?,
            file_mtime: r.get(2)?,
            file_size: r.get(3)?,
            content_hash: r.get(4)?,
        })
    })?;
    let fingerprints = store.cached_item_fingerprints(model_id)?;
    let total = active_rows.len() as i64;
    let (mut embedded, mut pending) = (0i64, Vec::new());
    for row in active_rows {
        if fingerprints.get(&row.id) == Some(&(row.file_mtime, row.file_size)) {
            embedded += 1;
        } else if pending.len() < batch_limit {
            pending.push(row);
        }
    }
    Ok((total, embedded, pending))
}

pub fn ccip_embeddings_status(main_conn: &Connection) -> Result<CcipEmbeddingsStatus> {
    ccip_embeddings_status_with_store(main_conn, &MlEmbeddingsStore::open_default()?)
}

pub fn ccip_embeddings_status_with_store(
    main_conn: &Connection,
    store: &MlEmbeddingsStore,
) -> Result<CcipEmbeddingsStatus> {
    let model_id = embedding_model_cache_key();
    let (total_items, embedded_items, _) = load_preembed_plan(main_conn, store, &model_id, 0)?;
    let legacy_main_db_count = table_exists(main_conn, "ccip_item_embeddings")
        .then(|| {
            query_i64(
                main_conn,
                "SELECT COUNT(*) FROM ccip_item_embeddings WHERE model_key = ?1",
                params![model_id],
            )
            .ok()
        })
        .flatten()
        .unwrap_or(0);
    Ok(CcipEmbeddingsStatus {
        ok: true,
        model_id,
        cache_db_path: store.path().display().to_string(),
        cache_db_size_bytes: store.db_size_bytes(),
        total_items,
        embedded_items,
        pending_items: (total_items - embedded_items).max(0),
        legacy_main_db_count,
        model_present: crate::model_config::character_model_path().is_file(),
        active_ml_slot: global_ml_slot_coordinator().active_slot().as_str().into(),
    })
}

/// Bounded background pre-embedding batch writing strictly to `ml_embeddings.db`.
pub fn run_ccip_preembed_batch(
    main_conn: &Connection,
    roots: &MediaRoots,
    batch_size: usize,
) -> Result<CcipPreembedBatchReport> {
    let mut store = MlEmbeddingsStore::open_default()?;
    run_ccip_preembed_batch_with_batch_embedder(
        main_conn,
        &mut store,
        batch_size,
        crate::model_config::character_model_path().is_file(),
        |items| embed_candidates_batch_with_roots(roots, items),
    )
}

pub fn run_ccip_preembed_batch_with_store_and_embedder<F>(
    main_conn: &Connection,
    store: &mut MlEmbeddingsStore,
    batch_size: usize,
    model_present: bool,
    mut embed_fn: F,
) -> Result<CcipPreembedBatchReport>
where
    F: FnMut(i64, &str) -> Result<Vec<f32>>,
{
    run_ccip_preembed_batch_with_batch_embedder(
        main_conn,
        store,
        batch_size,
        model_present,
        |items| {
            items
                .iter()
                .map(|&(item_id, file_path, _)| embed_fn(item_id, file_path))
                .collect()
        },
    )
}

pub(crate) fn run_ccip_preembed_batch_with_batch_embedder<F>(
    main_conn: &Connection,
    store: &mut MlEmbeddingsStore,
    batch_size: usize,
    model_present: bool,
    mut embed_batch_fn: F,
) -> Result<CcipPreembedBatchReport>
where
    F: FnMut(&[(i64, &str, &str)]) -> Vec<Result<Vec<f32>>>,
{
    let model_id = embedding_model_cache_key();
    let (total_items, embedded_count, pending) = load_preembed_plan(
        main_conn,
        store,
        &model_id,
        batch_size.clamp(1, MAX_PREEMBED_BATCH_SIZE),
    )?;
    let mut to_store = Vec::new();
    let (mut processed, mut embedded, mut migrated_from_cache, mut failed) = (0, 0, 0, 0);
    let mut blocked_model_missing = false;
    let mut to_embed: Vec<ActiveImageRow> = Vec::new();
    let mut seen_uncached_hashes: HashMap<String, usize> = HashMap::new();
    let mut dup_followers: HashMap<usize, Vec<ActiveImageRow>> = HashMap::new();

    for row in pending {
        if !row.content_hash.is_empty() {
            let cached = store
                .get_hash_embedding(&row.content_hash, &model_id)?
                .or_else(|| lookup_legacy_ccip_embedding(main_conn, &row.content_hash, &model_id));
            if let Some(vec) = cached {
                processed += 1;
                migrated_from_cache += 1;
                embedded += 1;
                to_store.push((
                    row.id,
                    vec,
                    row.file_mtime,
                    row.file_size,
                    Some(row.content_hash),
                ));
                continue;
            }
        }
        if !model_present {
            blocked_model_missing = true;
            break;
        }
        if !row.content_hash.is_empty() {
            if let Some(&leader_idx) = seen_uncached_hashes.get(&row.content_hash) {
                dup_followers.entry(leader_idx).or_default().push(row);
                continue;
            }
            seen_uncached_hashes.insert(row.content_hash.clone(), to_embed.len());
        }
        to_embed.push(row);
    }

    if !to_embed.is_empty() {
        let inputs: Vec<(i64, &str, &str)> = to_embed
            .iter()
            .map(|r| (r.id, r.file_path.as_str(), "image"))
            .collect();
        let mut results_iter = embed_batch_fn(&inputs).into_iter();
        for (leader_idx, row) in to_embed.into_iter().enumerate() {
            let followers = dup_followers.remove(&leader_idx).unwrap_or_default();
            processed += 1 + followers.len();
            match results_iter.next() {
                Some(Ok(vec)) if vec.len() == CCIP_EMBEDDING_DIM => {
                    embedded += 1 + followers.len();
                    for follower in followers {
                        to_store.push((
                            follower.id,
                            vec.clone(),
                            follower.file_mtime,
                            follower.file_size,
                            None,
                        ));
                    }
                    let h = (!row.content_hash.is_empty()).then_some(row.content_hash);
                    to_store.push((row.id, vec, row.file_mtime, row.file_size, h));
                }
                _ => {
                    failed += 1 + followers.len();
                }
            }
        }
    }
    store.upsert_batch_with_hashes(&model_id, &to_store)?;

    let next_embedded = embedded_count + embedded as i64;
    let (ok, status, message) = match (processed == 0, blocked_model_missing, embedded == 0) {
        (true, false, _) => (true, "idle", None),
        (_, true, true) => (
            false,
            "model_missing",
            Some(format!(
                "CCIP model missing at {}",
                crate::model_config::character_model_path().display()
            )),
        ),
        (_, true, false) => (
            true,
            "partial_model_missing",
            Some("Migrated cached vectors; CCIP model missing for remaining items".into()),
        ),
        _ => (true, "ok", None),
    };
    Ok(CcipPreembedBatchReport {
        ok,
        status: status.into(),
        model_id,
        cache_db_path: store.path().display().to_string(),
        processed,
        embedded,
        migrated_from_cache,
        failed,
        total_items,
        embedded_items: next_embedded,
        pending_items: (total_items - next_embedded).max(0),
        message,
    })
}
