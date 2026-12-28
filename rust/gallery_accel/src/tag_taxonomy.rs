//! Tag taxonomy (aliases, DAG implications, `characters.series` IP expansion),
//! 0–5 star item ratings, advanced item SQL filter builder, and deterministic
//! seeded random ordering without `ORDER BY RANDOM()`.
//!
//! Design invariants:
//! - Preserves the existing per-artist case-sensitive (`BINARY`) `tags.name`
//!   contract: when no alias or implication exists for a tag, expansion returns
//!   the exact input string only, and SQL predicates keep `t.name = ?` /
//!   `t.name IN (...)` with `t.artist_id = {alias}.artist_id`.
//! - Preserves the 755k zero-filter fast path: when `AdvancedItemFilters::is_empty()`
//!   is true, `build_advanced_filter_sql` performs zero database queries and
//!   returns empty conditions.
//! - Read operations degrade cleanly on legacy/read-only databases where
//!   `ensure_taxonomy_pools_tables` has not yet run.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};

use anyhow::{anyhow, Context, Result};
use rusqlite::{
    params, params_from_iter, types::Value as SqlValue, Connection, OptionalExtension, Transaction,
    TransactionBehavior,
};
use serde::{Deserialize, Serialize};

use crate::db::{escape_like, query_vec, sql_placeholders, ClientError};

/// Maximum recursion depth for tag alias chains and implication/IP BFS.
pub const MAX_IMPLICATION_DEPTH: usize = 8;
/// Safety ceiling on total expanded tag names returned by one `expand_tag_query`.
pub const MAX_EXPANDED_TAGS: usize = 512;
/// Chunk size for SQL `IN (?, ...)` clauses safely below `SQLITE_MAX_VARIABLE_NUMBER`.
const SQL_IN_CHUNK_SIZE: usize = 200;
/// Maximum batch size for `set_items_stars_batch`.
const MAX_STARS_BATCH_ITEMS: usize = crate::MAX_BATCH_ITEM_LIMIT as usize;
/// Maximum length for tag/alias/namespace strings.
const MAX_TAG_TEXT_LEN: usize = 256;
const MAX_NAMESPACE_LEN: usize = 64;

/// Default namespace for tag aliases.
pub const DEFAULT_ALIAS_NAMESPACE: &str = "character";
/// Default namespace for tag implications.
pub const DEFAULT_IMPLICATION_NAMESPACE: &str = "series";

pub type TaxonomyError = ClientError;

fn bad_request(msg: impl Into<String>) -> anyhow::Error {
    anyhow!(TaxonomyError::bad_request(msg))
}
fn not_found(msg: impl Into<String>) -> anyhow::Error {
    anyhow!(TaxonomyError::not_found(msg))
}

pub(crate) fn now_utc_iso() -> String {
    crate::db::utc_now_iso()
}

pub(crate) fn table_exists(conn: &Connection, table: &str) -> Result<bool> {
    crate::db::table_exists(conn, table)
}

pub(crate) fn sanitize_sql_alias(alias: &str) -> String {
    let trimmed = alias.trim();
    if !trimmed.is_empty()
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        trimmed.to_string()
    } else {
        "i".to_string()
    }
}

/// Idempotently initialize all P1-1 taxonomy, star rating, and virtual pool tables.
///
/// Integrator hook: call in `db.rs::DbPool::with_config` under `if !config.read_only`.
pub fn ensure_taxonomy_pools_tables(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS tag_aliases (
            alias TEXT PRIMARY KEY,
            canonical_tag TEXT NOT NULL,
            namespace TEXT NOT NULL DEFAULT 'character',
            created_at TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_tag_aliases_alias_nocase
            ON tag_aliases(alias COLLATE NOCASE);
        CREATE INDEX IF NOT EXISTS idx_tag_aliases_canonical
            ON tag_aliases(canonical_tag COLLATE NOCASE);

        CREATE TABLE IF NOT EXISTS tag_implications (
            child_tag TEXT NOT NULL,
            parent_tag TEXT NOT NULL,
            namespace TEXT NOT NULL DEFAULT 'series',
            created_at TEXT NOT NULL,
            PRIMARY KEY(child_tag, parent_tag)
        );
        CREATE INDEX IF NOT EXISTS idx_tag_implications_parent
            ON tag_implications(parent_tag COLLATE NOCASE, child_tag);
        CREATE INDEX IF NOT EXISTS idx_tag_implications_child
            ON tag_implications(child_tag COLLATE NOCASE, parent_tag);

        CREATE TABLE IF NOT EXISTS item_ratings (
            item_id INTEGER PRIMARY KEY,
            stars INTEGER NOT NULL CHECK(stars BETWEEN 0 AND 5),
            updated_at TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_item_ratings_stars
            ON item_ratings(stars, item_id);

        CREATE TABLE IF NOT EXISTS pools (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            name TEXT NOT NULL,
            description TEXT NOT NULL DEFAULT '',
            cover_item_id INTEGER,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_pools_updated
            ON pools(updated_at DESC, id DESC);

        CREATE TABLE IF NOT EXISTS pool_items (
            pool_id INTEGER NOT NULL,
            item_id INTEGER NOT NULL,
            position INTEGER NOT NULL DEFAULT 0,
            added_at TEXT NOT NULL,
            PRIMARY KEY(pool_id, item_id)
        );
        CREATE INDEX IF NOT EXISTS idx_pool_items_item
            ON pool_items(item_id, pool_id);
        CREATE INDEX IF NOT EXISTS idx_pool_items_order
            ON pool_items(pool_id, position, item_id);
        "#,
    )
    .context("initialize taxonomy, item ratings, and virtual pools tables")?;
    Ok(())
}

fn validate_tag_text(raw: &str, field: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(bad_request(format!("{field} must not be empty")));
    }
    if trimmed.chars().count() > MAX_TAG_TEXT_LEN {
        return Err(bad_request(format!(
            "{field} exceeds maximum length of {MAX_TAG_TEXT_LEN} characters"
        )));
    }
    if trimmed.chars().any(|c| c.is_control()) {
        return Err(bad_request(format!(
            "{field} must not contain control characters"
        )));
    }
    Ok(trimmed.to_string())
}

fn validate_namespace(raw: Option<&str>, default_ns: &str) -> Result<String> {
    let Some(ns) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(default_ns.to_string());
    };
    if ns.chars().count() > MAX_NAMESPACE_LEN {
        return Err(bad_request(format!(
            "namespace exceeds maximum length of {MAX_NAMESPACE_LEN} characters"
        )));
    }
    if ns.chars().any(|c| c.is_control()) {
        return Err(bad_request("namespace must not contain control characters"));
    }
    Ok(ns.to_lowercase())
}

// ---------------------------------------------------------------------------
// Tag Aliases CRUD
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagAliasRecord {
    pub alias: String,
    pub canonical_tag: String,
    pub namespace: String,
    pub created_at: String,
}

/// List tag aliases with optional `namespace` and substring `search` filters.
/// Read-only safe (returns empty list if table does not exist yet).
pub fn list_tag_aliases(
    conn: &Connection,
    namespace: Option<&str>,
    search: Option<&str>,
) -> Result<Vec<TagAliasRecord>> {
    if !table_exists(conn, "tag_aliases")? {
        return Ok(Vec::new());
    }
    let mut clauses: Vec<&'static str> = Vec::new();
    let mut bind: Vec<SqlValue> = Vec::new();
    if let Some(ns) = namespace.map(str::trim).filter(|s| !s.is_empty()) {
        clauses.push("namespace = ? COLLATE NOCASE");
        bind.push(SqlValue::Text(ns.to_string()));
    }
    if let Some(q) = search.map(str::trim).filter(|s| !s.is_empty()) {
        let like = format!("%{}%", escape_like(q));
        clauses.push("(alias LIKE ? ESCAPE '\\' OR canonical_tag LIKE ? ESCAPE '\\')");
        bind.push(SqlValue::Text(like.clone()));
        bind.push(SqlValue::Text(like));
    }
    let where_sql = if clauses.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", clauses.join(" AND "))
    };
    query_vec(
        conn,
        &format!(
            "SELECT alias, canonical_tag, namespace, created_at
             FROM tag_aliases {where_sql}
             ORDER BY namespace ASC, canonical_tag COLLATE NOCASE ASC, alias COLLATE NOCASE ASC"
        ),
        params_from_iter(bind),
        |r| {
            Ok(TagAliasRecord {
                alias: r.get(0)?,
                canonical_tag: r.get(1)?,
                namespace: r.get(2)?,
                created_at: r.get(3)?,
            })
        },
    )
}

/// Lookup one alias target. Prefers exact `BINARY` match, falling back to
/// `COLLATE NOCASE` so users can query aliases regardless of casing.
fn lookup_alias_step(conn: &Connection, raw: &str) -> Result<Option<(String, String)>> {
    let row: Option<(String, String)> = conn
        .query_row(
            "SELECT alias, canonical_tag
             FROM tag_aliases
             WHERE alias = ?1 COLLATE NOCASE
             ORDER BY CASE WHEN alias = ?1 THEN 0 ELSE 1 END, alias ASC
             LIMIT 1",
            params![raw],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    Ok(row)
}

/// Resolve an alias chain (`a -> b -> c`) up to `MAX_IMPLICATION_DEPTH` hops.
/// Returns `(canonical_tag, alias_matched, matched_alias_keys)`.
fn resolve_alias_chain(conn: &Connection, raw: &str) -> Result<(String, bool, Vec<String>)> {
    let mut current = raw.to_string();
    let mut matched_any = false;
    let mut matched_aliases = Vec::new();
    let mut visited_exact = HashSet::new();
    visited_exact.insert(current.clone());

    for _ in 0..MAX_IMPLICATION_DEPTH {
        let Some((matched_alias, next)) = lookup_alias_step(conn, &current)? else {
            break;
        };
        if next == current {
            break;
        }
        matched_any = true;
        if !matched_aliases.contains(&matched_alias) {
            matched_aliases.push(matched_alias);
        }
        if !visited_exact.insert(next.clone()) {
            break;
        }
        current = next;
    }

    Ok((current, matched_any, matched_aliases))
}

/// Insert or update a tag alias (`alias -> canonical_tag`).
///
/// Allows case-fixing aliases like `"saber" -> "Saber"` for BINARY tag
/// normalization while rejecting exact self-aliases and alias cycles (`A -> B -> A`).
pub fn upsert_tag_alias(
    conn: &Connection,
    alias: &str,
    canonical_tag: &str,
    namespace: Option<&str>,
) -> Result<TagAliasRecord> {
    let alias = validate_tag_text(alias, "alias")?;
    let canonical_tag = validate_tag_text(canonical_tag, "canonical_tag")?;
    let namespace = validate_namespace(namespace, DEFAULT_ALIAS_NAMESPACE)?;
    if alias == canonical_tag {
        return Err(bad_request("alias and canonical_tag must not be identical"));
    }

    ensure_taxonomy_pools_tables(conn)?;

    let mut cursor = canonical_tag.clone();
    let mut seen = HashSet::new();
    seen.insert(cursor.clone());
    for _ in 0..=MAX_IMPLICATION_DEPTH {
        let next: Option<String> = conn
            .query_row(
                "SELECT canonical_tag
                 FROM tag_aliases
                 WHERE alias != ?1 AND alias = ?2 COLLATE NOCASE
                 ORDER BY CASE WHEN alias = ?2 THEN 0 ELSE 1 END, alias ASC
                 LIMIT 1",
                params![&alias, &cursor],
                |r| r.get(0),
            )
            .optional()?;
        let Some(next) = next else { break };
        if next == alias || next.to_lowercase() == alias.to_lowercase() {
            return Err(bad_request(format!(
                "alias cycle detected: '{alias}' -> '{canonical_tag}' leads back to '{alias}'"
            )));
        }
        if !seen.insert(next.clone()) {
            break;
        }
        cursor = next;
    }

    let now = now_utc_iso();
    conn.execute(
        "INSERT INTO tag_aliases (alias, canonical_tag, namespace, created_at)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(alias) DO UPDATE SET
             canonical_tag = excluded.canonical_tag,
             namespace = excluded.namespace",
        params![&alias, &canonical_tag, &namespace, &now],
    )
    .context("upsert tag alias")?;
    crate::db::bump_db_write_generation();

    let record = conn.query_row(
        "SELECT alias, canonical_tag, namespace, created_at FROM tag_aliases WHERE alias = ?1",
        params![&alias],
        |r| {
            Ok(TagAliasRecord {
                alias: r.get(0)?,
                canonical_tag: r.get(1)?,
                namespace: r.get(2)?,
                created_at: r.get(3)?,
            })
        },
    )?;
    Ok(record)
}

/// Delete a tag alias by name. Returns `true` if a row was deleted.
pub fn delete_tag_alias(conn: &Connection, alias: &str) -> Result<bool> {
    let alias = validate_tag_text(alias, "alias")?;
    if !table_exists(conn, "tag_aliases")? {
        return Ok(false);
    }
    let deleted = conn.execute("DELETE FROM tag_aliases WHERE alias = ?1", params![&alias])?;
    let total = if deleted > 0 {
        deleted
    } else {
        conn.execute(
            "DELETE FROM tag_aliases WHERE alias = ?1 COLLATE NOCASE",
            params![&alias],
        )?
    };
    if total > 0 {
        crate::db::bump_db_write_generation();
    }
    Ok(total > 0)
}

// ---------------------------------------------------------------------------
// Tag Implications CRUD (with DAG Cycle Prevention)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagImplicationRecord {
    pub child_tag: String,
    pub parent_tag: String,
    pub namespace: String,
    pub created_at: String,
}

/// List tag implications with optional `namespace`, `parent_tag`, or `child_tag` filters.
/// Read-only safe.
pub fn list_tag_implications(
    conn: &Connection,
    namespace: Option<&str>,
    parent_tag: Option<&str>,
    child_tag: Option<&str>,
) -> Result<Vec<TagImplicationRecord>> {
    if !table_exists(conn, "tag_implications")? {
        return Ok(Vec::new());
    }
    let mut clauses: Vec<&'static str> = Vec::new();
    let mut bind: Vec<SqlValue> = Vec::new();
    if let Some(ns) = namespace.map(str::trim).filter(|s| !s.is_empty()) {
        clauses.push("namespace = ? COLLATE NOCASE");
        bind.push(SqlValue::Text(ns.to_string()));
    }
    if let Some(parent) = parent_tag.map(str::trim).filter(|s| !s.is_empty()) {
        clauses.push("parent_tag = ? COLLATE NOCASE");
        bind.push(SqlValue::Text(parent.to_string()));
    }
    if let Some(child) = child_tag.map(str::trim).filter(|s| !s.is_empty()) {
        clauses.push("child_tag = ? COLLATE NOCASE");
        bind.push(SqlValue::Text(child.to_string()));
    }
    let where_sql = if clauses.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", clauses.join(" AND "))
    };
    let sql = format!(
        "SELECT child_tag, parent_tag, namespace, created_at
         FROM tag_implications
         {where_sql}
         ORDER BY namespace ASC, parent_tag COLLATE NOCASE ASC, child_tag COLLATE NOCASE ASC"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map(params_from_iter(bind), |r| {
            Ok(TagImplicationRecord {
                child_tag: r.get(0)?,
                parent_tag: r.get(1)?,
                namespace: r.get(2)?,
                created_at: r.get(3)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Check whether `start_node` can reach `target_node` by traversing upward
/// (`child_tag -> parent_tag`) along existing `tag_implications` edges.
fn implication_path_exists(conn: &Connection, start_node: &str, target_node: &str) -> Result<bool> {
    let target_lower = target_node.to_lowercase();
    let mut visited = HashSet::new();
    let mut queue = VecDeque::new();
    let start_lower = start_node.to_lowercase();
    if start_lower == target_lower {
        return Ok(true);
    }
    visited.insert(start_lower);
    queue.push_back(start_node.to_string());

    let mut stmt = conn.prepare_cached(
        "SELECT parent_tag FROM tag_implications WHERE child_tag = ?1 COLLATE NOCASE",
    )?;
    while let Some(node) = queue.pop_front() {
        let parents: Vec<String> = stmt
            .query_map(params![node], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for parent in parents {
            let parent_lower = parent.to_lowercase();
            if parent_lower == target_lower {
                return Ok(true);
            }
            if visited.insert(parent_lower) {
                queue.push_back(parent);
            }
        }
    }
    Ok(false)
}

/// Insert or update a tag implication (`child_tag` implies `parent_tag`;
/// querying `parent_tag` expands downward to include `child_tag`).
///
/// Enforces DAG acyclicity: rejects self-implications and any edge that would
/// create a cycle (`parent_tag -> ... -> child_tag`).
pub fn add_tag_implication(
    conn: &Connection,
    child_tag: &str,
    parent_tag: &str,
    namespace: Option<&str>,
) -> Result<TagImplicationRecord> {
    let child_tag = validate_tag_text(child_tag, "child_tag")?;
    let parent_tag = validate_tag_text(parent_tag, "parent_tag")?;
    let namespace = validate_namespace(namespace, DEFAULT_IMPLICATION_NAMESPACE)?;

    if child_tag.to_lowercase() == parent_tag.to_lowercase() {
        return Err(bad_request(
            "implication cycle detected: child_tag and parent_tag must not be the same",
        ));
    }

    ensure_taxonomy_pools_tables(conn)?;

    if implication_path_exists(conn, &parent_tag, &child_tag)? {
        return Err(bad_request(format!(
            "implication cycle detected: adding '{child_tag}' -> '{parent_tag}' would create a cycle"
        )));
    }

    if table_exists(conn, "tag_aliases")? {
        let (canon_child, _, _) = resolve_alias_chain(conn, &child_tag)?;
        let (canon_parent, _, _) = resolve_alias_chain(conn, &parent_tag)?;
        if canon_child.to_lowercase() == canon_parent.to_lowercase() {
            return Err(bad_request(format!(
                "implication cycle detected: '{child_tag}' and '{parent_tag}' resolve to the same canonical tag '{canon_child}'"
            )));
        }
        if (canon_child != child_tag || canon_parent != parent_tag)
            && implication_path_exists(conn, &canon_parent, &canon_child)?
        {
            return Err(bad_request(format!(
                "implication cycle detected via alias: '{canon_child}' -> '{canon_parent}' would create a cycle"
            )));
        }
    }

    let now = now_utc_iso();
    conn.execute(
        "INSERT INTO tag_implications (child_tag, parent_tag, namespace, created_at)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(child_tag, parent_tag) DO UPDATE SET
             namespace = excluded.namespace",
        params![&child_tag, &parent_tag, &namespace, &now],
    )
    .context("upsert tag implication")?;
    crate::db::bump_db_write_generation();

    let record = conn.query_row(
        "SELECT child_tag, parent_tag, namespace, created_at
         FROM tag_implications
         WHERE child_tag = ?1 AND parent_tag = ?2",
        params![&child_tag, &parent_tag],
        |r| {
            Ok(TagImplicationRecord {
                child_tag: r.get(0)?,
                parent_tag: r.get(1)?,
                namespace: r.get(2)?,
                created_at: r.get(3)?,
            })
        },
    )?;
    Ok(record)
}

/// Delete a tag implication edge `(child_tag, parent_tag)`. Returns `true` if deleted.
pub fn delete_tag_implication(
    conn: &Connection,
    child_tag: &str,
    parent_tag: &str,
) -> Result<bool> {
    let child_tag = validate_tag_text(child_tag, "child_tag")?;
    let parent_tag = validate_tag_text(parent_tag, "parent_tag")?;
    if !table_exists(conn, "tag_implications")? {
        return Ok(false);
    }
    let deleted = conn.execute(
        "DELETE FROM tag_implications WHERE child_tag = ?1 AND parent_tag = ?2",
        params![&child_tag, &parent_tag],
    )?;
    let total = if deleted > 0 {
        deleted
    } else {
        conn.execute(
            "DELETE FROM tag_implications
             WHERE child_tag = ?1 COLLATE NOCASE AND parent_tag = ?2 COLLATE NOCASE",
            params![&child_tag, &parent_tag],
        )?
    };
    if total > 0 {
        crate::db::bump_db_write_generation();
    }
    Ok(total > 0)
}

// ---------------------------------------------------------------------------
// Tag Expansion (Aliases + Implication DAG + `characters.series` IP Linkage)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TagExpansionDetail {
    pub raw_tag: String,
    pub canonical_tag: String,
    pub alias_matched: bool,
    pub aliases: Vec<String>,
    pub implied_children: Vec<String>,
    pub matched_series: Vec<String>,
    pub series_characters: Vec<String>,
    pub expanded_tags: Vec<String>,
}

/// Detailed tag expansion combining:
/// 1. `tag_aliases` normalization (case-insensitive alias lookup while retaining
///    the original input so existing `BINARY` tags are never missed), plus
///    reverse aliases pointing to any canonical tag in the expanded set.
/// 2. Recursive downward expansion of `tag_implications` (`parent_tag -> child_tag`)
///    with a visited cycle guard and depth ceiling of `MAX_IMPLICATION_DEPTH` (8).
/// 3. Automatic linkage to `characters.series`: if any expanded/canonical term
///    matches `characters.series` (e.g. an IP name such as `"明日方舟"`), every
///    character name in that series is automatically added and expanded.
pub fn expand_tag_query_detail(conn: &Connection, raw_tag: &str) -> Result<TagExpansionDetail> {
    let trimmed = raw_tag.trim();
    if trimmed.is_empty() {
        return Ok(TagExpansionDetail {
            raw_tag: String::new(),
            canonical_tag: String::new(),
            alias_matched: false,
            aliases: Vec::new(),
            implied_children: Vec::new(),
            matched_series: Vec::new(),
            series_characters: Vec::new(),
            expanded_tags: Vec::new(),
        });
    }

    let has_aliases = table_exists(conn, "tag_aliases")?;
    let has_implications = table_exists(conn, "tag_implications")?;
    let has_character_series =
        table_exists(conn, "characters")? && crate::characters::has_characters_series_column(conn);

    let mut expanded_tags: Vec<String> = Vec::new();
    let mut seen_exact: HashSet<String> = HashSet::new();
    let mut push_tag = |tag: &str, out: &mut Vec<String>| -> bool {
        if out.len() >= MAX_EXPANDED_TAGS {
            return false;
        }
        if seen_exact.insert(tag.to_string()) {
            out.push(tag.to_string());
            true
        } else {
            false
        }
    };

    // 1. Alias normalization (case-insensitive lookup; keep original input too).
    let (canonical_tag, alias_matched, matched_alias_keys) = if has_aliases {
        resolve_alias_chain(conn, trimmed)?
    } else {
        (trimmed.to_string(), false, Vec::new())
    };

    let mut aliases: Vec<String> = Vec::new();
    let mut aliases_seen: HashSet<String> = HashSet::new();
    let mut implied_children: Vec<String> = Vec::new();
    let mut implied_seen: HashSet<String> = HashSet::new();
    let mut matched_series: Vec<String> = Vec::new();
    let mut matched_series_seen: HashSet<String> = HashSet::new();
    let mut series_characters: Vec<String> = Vec::new();
    let mut series_chars_seen: HashSet<String> = HashSet::new();

    push_tag(&canonical_tag, &mut expanded_tags);
    // Always preserve raw input so existing per-artist BINARY tags still match.
    push_tag(trimmed, &mut expanded_tags);
    for matched_key in &matched_alias_keys {
        if aliases_seen.insert(matched_key.clone()) {
            aliases.push(matched_key.clone());
        }
        push_tag(matched_key, &mut expanded_tags);
    }

    // 2. Bounded BFS for implications, characters.series IP linkage, and reverse aliases.
    let mut queue: VecDeque<(String, usize)> = VecDeque::new();
    let mut visited_bfs: HashSet<String> = HashSet::new();
    if visited_bfs.insert(canonical_tag.to_lowercase()) {
        queue.push_back((canonical_tag.clone(), 0));
    }
    if visited_bfs.insert(trimmed.to_lowercase()) {
        queue.push_back((trimmed.to_string(), 0));
    }

    let mut reverse_alias_stmt = if has_aliases {
        Some(conn.prepare_cached(
            "SELECT alias FROM tag_aliases WHERE canonical_tag = ?1 COLLATE NOCASE ORDER BY alias ASC",
        )?)
    } else {
        None
    };
    let mut impl_children_stmt = if has_implications {
        Some(conn.prepare_cached(
            "SELECT child_tag FROM tag_implications WHERE parent_tag = ?1 COLLATE NOCASE ORDER BY child_tag ASC",
        )?)
    } else {
        None
    };
    let mut series_chars_stmt = if has_character_series {
        Some(conn.prepare_cached(
            "SELECT name, series
             FROM characters
             WHERE series IS NOT NULL AND trim(series) = ?1 COLLATE NOCASE
             ORDER BY name ASC",
        )?)
    } else {
        None
    };

    while let Some((node, depth)) = queue.pop_front() {
        if expanded_tags.len() >= MAX_EXPANDED_TAGS {
            break;
        }

        // Reverse aliases pointing to `node`: ensures searching canonical name
        // also matches items tagged with any registered alias.
        if let Some(stmt) = reverse_alias_stmt.as_mut() {
            let rev_aliases: Vec<String> = stmt
                .query_map(params![&node], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            for rev in rev_aliases {
                let rev_trimmed = rev.trim();
                if rev_trimmed.is_empty() {
                    continue;
                }
                if aliases_seen.insert(rev_trimmed.to_string()) {
                    aliases.push(rev_trimmed.to_string());
                }
                push_tag(rev_trimmed, &mut expanded_tags);
            }
        }

        if depth >= MAX_IMPLICATION_DEPTH {
            continue;
        }

        // Downward implication expansion (`parent_tag -> child_tag`).
        if let Some(stmt) = impl_children_stmt.as_mut() {
            let children: Vec<String> = stmt
                .query_map(params![&node], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            for child in children {
                let child_trimmed = child.trim();
                if child_trimmed.is_empty() {
                    continue;
                }
                if implied_seen.insert(child_trimmed.to_string()) {
                    implied_children.push(child_trimmed.to_string());
                }
                push_tag(child_trimmed, &mut expanded_tags);
                if visited_bfs.insert(child_trimmed.to_lowercase()) {
                    queue.push_back((child_trimmed.to_string(), depth + 1));
                }
                // If child itself is an alias, include its canonical target too.
                if has_aliases {
                    let (child_canon, child_aliased, _) = resolve_alias_chain(conn, child_trimmed)?;
                    if child_aliased {
                        push_tag(&child_canon, &mut expanded_tags);
                        if visited_bfs.insert(child_canon.to_lowercase()) {
                            queue.push_back((child_canon, depth + 1));
                        }
                    }
                }
            }
        }

        // Automatic `characters.series` IP linkage ("搜 IP 命中全角色").
        if let Some(stmt) = series_chars_stmt.as_mut() {
            let matches: Vec<(String, String)> = stmt
                .query_map(params![&node], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            for (char_name, series_name) in matches {
                let series_trimmed = series_name.trim();
                if !series_trimmed.is_empty()
                    && matched_series_seen.insert(series_trimmed.to_string())
                {
                    matched_series.push(series_trimmed.to_string());
                }
                let char_trimmed = char_name.trim();
                if char_trimmed.is_empty() {
                    continue;
                }
                if series_chars_seen.insert(char_trimmed.to_string()) {
                    series_characters.push(char_trimmed.to_string());
                }
                push_tag(char_trimmed, &mut expanded_tags);
                if visited_bfs.insert(char_trimmed.to_lowercase()) {
                    queue.push_back((char_trimmed.to_string(), depth + 1));
                }
            }
        }
    }

    Ok(TagExpansionDetail {
        raw_tag: trimmed.to_string(),
        canonical_tag,
        alias_matched,
        aliases,
        implied_children,
        matched_series,
        series_characters,
        expanded_tags,
    })
}

/// Expand a raw tag query through `tag_aliases`, `tag_implications` (depth <= 8
/// with cycle guard), and `characters.series` IP linkage.
///
/// When no alias, implication, or matching series exists, returns `[raw_tag.trim()]`
/// so callers preserve exact `BINARY` tag matching with zero false positives.
pub fn expand_tag_query(conn: &Connection, raw_tag: &str) -> Result<Vec<String>> {
    Ok(expand_tag_query_detail(conn, raw_tag)?.expanded_tags)
}

// ---------------------------------------------------------------------------
// Star Ratings (`item_ratings`, 0..=5)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ItemStarsResult {
    pub item_id: i64,
    pub stars: i64,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BatchStarsResult {
    pub stars: i64,
    pub requested_count: usize,
    pub updated_count: usize,
    pub updated_item_ids: Vec<i64>,
    pub missing_item_ids: Vec<i64>,
    pub updated_at: String,
}

fn validate_stars(stars: i64) -> Result<i64> {
    if !(0..=5).contains(&stars) {
        return Err(bad_request("stars must be between 0 and 5"));
    }
    Ok(stars)
}

/// Set star rating (`0..=5`, where `0` clears/unrates) for one gallery item.
pub fn set_item_stars(conn: &Connection, item_id: i64, stars: i64) -> Result<ItemStarsResult> {
    if item_id <= 0 {
        return Err(bad_request("item_id must be positive"));
    }
    let stars = validate_stars(stars)?;
    let exists: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM items WHERE id = ?1)",
            params![item_id],
            |r| r.get(0),
        )
        .context("check item existence for star rating")?;
    if !exists {
        return Err(not_found("item not found"));
    }

    ensure_taxonomy_pools_tables(conn)?;
    let now = now_utc_iso();
    conn.execute(
        "INSERT INTO item_ratings (item_id, stars, updated_at)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(item_id) DO UPDATE SET
             stars = excluded.stars,
             updated_at = excluded.updated_at",
        params![item_id, stars, &now],
    )
    .context("upsert item star rating")?;
    crate::db::bump_db_write_generation();

    Ok(ItemStarsResult {
        item_id,
        stars,
        updated_at: now,
    })
}

/// Set star rating (`0..=5`) for a batch of gallery items inside one transaction.
pub fn set_items_stars_batch(
    conn: &Connection,
    item_ids: &[i64],
    stars: i64,
) -> Result<BatchStarsResult> {
    let stars = validate_stars(stars)?;
    let mut deduped = Vec::with_capacity(item_ids.len());
    let mut seen = BTreeSet::new();
    for &id in item_ids {
        if id <= 0 {
            return Err(bad_request("all item_ids must be positive integers"));
        }
        if seen.insert(id) {
            deduped.push(id);
        }
    }
    if deduped.is_empty() {
        return Err(bad_request("item_ids must not be empty"));
    }
    if deduped.len() > MAX_STARS_BATCH_ITEMS {
        return Err(bad_request(format!(
            "too many item_ids (max {MAX_STARS_BATCH_ITEMS})"
        )));
    }

    ensure_taxonomy_pools_tables(conn)?;

    let mut existing = HashSet::with_capacity(deduped.len());
    for chunk in deduped.chunks(SQL_IN_CHUNK_SIZE) {
        let ph = sql_placeholders(chunk.len());
        existing.extend(query_vec(
            conn,
            &format!("SELECT id FROM items WHERE id IN ({ph})"),
            params_from_iter(chunk.iter()),
            |r| r.get::<_, i64>(0),
        )?);
    }

    let mut updated_item_ids = Vec::with_capacity(existing.len());
    let mut missing_item_ids = Vec::new();
    for &id in &deduped {
        if existing.contains(&id) {
            updated_item_ids.push(id);
        } else {
            missing_item_ids.push(id);
        }
    }

    let now = now_utc_iso();
    if !updated_item_ids.is_empty() {
        let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)
            .context("begin batch item star rating update")?;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO item_ratings (item_id, stars, updated_at)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(item_id) DO UPDATE SET
                     stars = excluded.stars,
                     updated_at = excluded.updated_at",
            )?;
            for &id in &updated_item_ids {
                stmt.execute(params![id, stars, &now])?;
            }
        }
        tx.commit()
            .context("commit batch item star rating update")?;
        crate::db::bump_db_write_generation();
    }

    Ok(BatchStarsResult {
        stars,
        requested_count: deduped.len(),
        updated_count: updated_item_ids.len(),
        updated_item_ids,
        missing_item_ids,
        updated_at: now,
    })
}

/// Batch-fetch positive star ratings (`1..=5`) for a page of item IDs.
/// Read-only safe: returns an empty map when `item_ratings` does not exist yet.
///
/// Integrator hook: call in `items.rs` (alongside `attach_page_tags` /
/// `attach_page_stacks`) and `item_detail.rs` to attach `stars` to responses.
pub fn get_item_stars_map(conn: &Connection, item_ids: &[i64]) -> Result<HashMap<i64, i64>> {
    if item_ids.is_empty() || !table_exists(conn, "item_ratings")? {
        return Ok(HashMap::new());
    }
    let mut deduped = Vec::with_capacity(item_ids.len());
    let mut seen = BTreeSet::new();
    for &id in item_ids {
        if id > 0 && seen.insert(id) {
            deduped.push(id);
        }
    }
    if deduped.is_empty() {
        return Ok(HashMap::new());
    }

    let mut out = HashMap::with_capacity(deduped.len());
    for chunk in deduped.chunks(SQL_IN_CHUNK_SIZE) {
        let ph = sql_placeholders(chunk.len());
        let sql = format!(
            "SELECT item_id, stars FROM item_ratings WHERE item_id IN ({ph}) AND stars > 0"
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut rows = stmt.query(params_from_iter(chunk.iter()))?;
        while let Some(row) = rows.next()? {
            let item_id: i64 = row.get(0)?;
            let stars: i64 = row.get(1)?;
            if stars > 0 {
                out.insert(item_id, stars);
            }
        }
    }
    Ok(out)
}

/// Fetch one item's star rating (`0..=5`, defaulting to `0` when unrated).
pub fn get_item_stars(conn: &Connection, item_id: i64) -> Result<i64> {
    if item_id <= 0 || !table_exists(conn, "item_ratings")? {
        return Ok(0);
    }
    let stars: Option<i64> = conn
        .query_row(
            "SELECT stars FROM item_ratings WHERE item_id = ?1",
            params![item_id],
            |r| r.get(0),
        )
        .optional()?;
    Ok(stars.unwrap_or(0).clamp(0, 5))
}

// ---------------------------------------------------------------------------
// Advanced Item Filters SQL Builder & Deterministic Seeded Random Sort
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TagsMatchMode {
    #[default]
    And,
    Or,
}

impl TagsMatchMode {
    pub fn parse(raw: Option<&str>) -> Result<Self> {
        let Some(v) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
            return Ok(Self::And);
        };
        match v.to_ascii_lowercase().as_str() {
            "and" | "all" => Ok(Self::And),
            "or" | "any" => Ok(Self::Or),
            other => Err(bad_request(format!(
                "invalid tags_mode '{other}'; expected 'and' or 'or'"
            ))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AspectFilter {
    Portrait,
    Landscape,
    Square,
}

impl AspectFilter {
    pub fn parse(raw: Option<&str>) -> Result<Option<Self>> {
        let Some(v) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
            return Ok(None);
        };
        match v.to_ascii_lowercase().as_str() {
            "portrait" | "vertical" => Ok(Some(Self::Portrait)),
            "landscape" | "horizontal" => Ok(Some(Self::Landscape)),
            "square" => Ok(Some(Self::Square)),
            other => Err(bad_request(format!(
                "invalid aspect '{other}'; expected 'portrait', 'landscape', or 'square'"
            ))),
        }
    }
}

/// Advanced item filter specification for `build_advanced_filter_sql`.
///
/// Designed for zero-overhead fast-path detection via `is_empty()` so 755k
/// unfiltered pages bypass all auxiliary checks.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdvancedItemFilters {
    /// Positive tag filter list (combined using `tags_mode`: `and` or `or`).
    /// Each tag undergoes alias normalization + implication/IP expansion while
    /// keeping exact `BINARY` matching against `tags.name`.
    #[serde(default)]
    pub include_tags: Vec<String>,
    /// Excluded tag list (`NOT EXISTS`), also expanded via aliases/implications/IP.
    #[serde(default)]
    pub exclude_tags: Vec<String>,
    #[serde(default)]
    pub tags_mode: TagsMatchMode,
    #[serde(default)]
    pub min_width: Option<i64>,
    #[serde(default)]
    pub max_width: Option<i64>,
    #[serde(default)]
    pub min_height: Option<i64>,
    #[serde(default)]
    pub max_height: Option<i64>,
    #[serde(default)]
    pub aspect: Option<AspectFilter>,
    /// Minimum star rating (`1..=5`; `0` or `None` means no star filter).
    #[serde(default)]
    pub min_stars: Option<i64>,
    /// Restrict items to a specific virtual pool (`pools.id`).
    #[serde(default)]
    pub pool_id: Option<i64>,
}

impl AdvancedItemFilters {
    /// Returns `true` when no advanced filter is active, allowing `items.rs`
    /// to stay on the 755k summary/date-bucket fast path untouched.
    pub fn is_empty(&self) -> bool {
        self.include_tags.iter().all(|s| s.trim().is_empty())
            && self.exclude_tags.iter().all(|s| s.trim().is_empty())
            && self.min_width.is_none()
            && self.max_width.is_none()
            && self.min_height.is_none()
            && self.max_height.is_none()
            && self.aspect.is_none()
            && self.min_stars.is_none()
            && self.pool_id.is_none()
    }

    /// Helper for `items.rs` / `route_params.rs` to parse comma-separated tags
    /// (while preserving exact case for `BINARY` matching).
    pub fn split_tag_csv(raw: Option<&str>) -> Vec<String> {
        let Some(raw) = raw else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for part in raw.split(',') {
            let trimmed = part.trim();
            if !trimmed.is_empty() && seen.insert(trimmed.to_string()) {
                out.push(trimmed.to_string());
            }
        }
        out
    }
}

fn append_tag_match_clause(
    tbl: &str,
    names: &[String],
    conditions: &mut Vec<String>,
    params: &mut Vec<SqlValue>,
) {
    if names.is_empty() {
        return;
    }
    if names.len() == 1 {
        let name = &names[0];
        // Identical shape to `items.rs` single-tag query: preserves the covering
        // index lookup on `idx_tags_name(name, artist_id)` and BINARY collation.
        conditions.push(format!(
            "({tbl}.id IN (SELECT it.item_id FROM item_tags it JOIN tags t ON t.id=it.tag_id WHERE t.name=?) \
             AND EXISTS (SELECT 1 FROM item_tags it JOIN tags t ON t.id=it.tag_id \
              WHERE it.item_id={tbl}.id AND t.artist_id={tbl}.artist_id AND t.name=?))"
        ));
        params.push(SqlValue::Text(name.clone()));
        params.push(SqlValue::Text(name.clone()));
        return;
    }

    let mut branches = Vec::new();
    for chunk in names.chunks(SQL_IN_CHUNK_SIZE) {
        let ph = sql_placeholders(chunk.len());
        branches.push(format!(
            "({tbl}.id IN (SELECT it.item_id FROM item_tags it JOIN tags t ON t.id=it.tag_id WHERE t.name IN ({ph})) \
             AND EXISTS (SELECT 1 FROM item_tags it JOIN tags t ON t.id=it.tag_id \
              WHERE it.item_id={tbl}.id AND t.artist_id={tbl}.artist_id AND t.name IN ({ph})))"
        ));
        for n in chunk {
            params.push(SqlValue::Text(n.clone()));
        }
        for n in chunk {
            params.push(SqlValue::Text(n.clone()));
        }
    }
    if branches.len() == 1 {
        conditions.push(branches.pop().unwrap());
    } else {
        conditions.push(format!("({})", branches.join(" OR ")));
    }
}

/// Build parameterized SQL `WHERE` conditions for `AdvancedItemFilters`
/// targeting an `items` table aliased as `alias` (e.g. `"i"` or `"d"`).
///
/// Returns `(conditions, params)` ready to append to `items.rs::item_base_conditions`.
/// Preserves exact `BINARY` collation on `tags.name` and per-artist tag ownership.
pub fn build_advanced_filter_sql(
    conn: &Connection,
    alias: &str,
    filters: &AdvancedItemFilters,
) -> Result<(Vec<String>, Vec<SqlValue>)> {
    if filters.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }

    let tbl = sanitize_sql_alias(alias);
    let mut conditions: Vec<String> = Vec::new();
    let mut params: Vec<SqlValue> = Vec::new();

    // 1. Included tags (`AND` or `OR` mode), with alias + implication + IP expansion.
    let include_raw: Vec<&str> = filters
        .include_tags
        .iter()
        .map(String::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if !include_raw.is_empty() {
        match filters.tags_mode {
            TagsMatchMode::And => {
                for raw in include_raw {
                    let expanded = expand_tag_query(conn, raw)?;
                    append_tag_match_clause(&tbl, &expanded, &mut conditions, &mut params);
                }
            }
            TagsMatchMode::Or => {
                let mut union_names = Vec::new();
                let mut seen = HashSet::new();
                for raw in include_raw {
                    for name in expand_tag_query(conn, raw)? {
                        if seen.insert(name.clone()) {
                            union_names.push(name);
                        }
                    }
                }
                append_tag_match_clause(&tbl, &union_names, &mut conditions, &mut params);
            }
        }
    }

    // 2. Excluded tags (`NOT EXISTS`), also expanded via aliases/implications/IP.
    let exclude_raw: Vec<&str> = filters
        .exclude_tags
        .iter()
        .map(String::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if !exclude_raw.is_empty() {
        let mut excluded_names = Vec::new();
        let mut seen = HashSet::new();
        for raw in exclude_raw {
            for name in expand_tag_query(conn, raw)? {
                if seen.insert(name.clone()) {
                    excluded_names.push(name);
                }
            }
        }
        for chunk in excluded_names.chunks(SQL_IN_CHUNK_SIZE) {
            let ph = sql_placeholders(chunk.len());
            conditions.push(format!(
                "NOT EXISTS (SELECT 1 FROM item_tags _ex_it \
                 JOIN tags _ex_t ON _ex_t.id = _ex_it.tag_id \
                 WHERE _ex_it.item_id = {tbl}.id \
                   AND _ex_t.artist_id = {tbl}.artist_id \
                   AND _ex_t.name IN ({ph}))"
            ));
            for n in chunk {
                params.push(SqlValue::Text(n.clone()));
            }
        }
    }

    for (val, field, col, is_max) in [
        (filters.min_width, "min_width", "width", false),
        (filters.max_width, "max_width", "width", true),
        (filters.min_height, "min_height", "height", false),
        (filters.max_height, "max_height", "height", true),
    ] {
        if let Some(v) = val {
            if v < 0 {
                return Err(bad_request(format!("{field} must be non-negative")));
            }
            if v > 0 {
                conditions.push(if is_max {
                    format!("({tbl}.{col} > 0 AND {tbl}.{col} <= ?)")
                } else {
                    format!("{tbl}.{col} >= ?")
                });
                params.push(SqlValue::Integer(v));
            }
        }
    }

    if let Some(aspect) = filters.aspect {
        match aspect {
            AspectFilter::Portrait => conditions.push(format!(
                "({tbl}.width > 0 AND {tbl}.height > 0 AND {tbl}.height * 95 > {tbl}.width * 100)"
            )),
            AspectFilter::Landscape => conditions.push(format!(
                "({tbl}.width > 0 AND {tbl}.height > 0 AND {tbl}.width * 95 > {tbl}.height * 100)"
            )),
            AspectFilter::Square => conditions.push(format!(
                "({tbl}.width > 0 AND {tbl}.height > 0 \
                  AND {tbl}.width * 100 >= {tbl}.height * 95 \
                  AND {tbl}.height * 100 >= {tbl}.width * 95)"
            )),
        }
    }

    if let Some(min_stars) = filters.min_stars {
        if !(0..=5).contains(&min_stars) {
            return Err(bad_request("min_stars must be between 1 and 5"));
        }
        if min_stars >= 1 {
            if !table_exists(conn, "item_ratings")? {
                conditions.push("1=0".to_string());
            } else {
                conditions.push(format!(
                    "{tbl}.id IN (SELECT _ir.item_id FROM item_ratings _ir WHERE _ir.stars >= ?)"
                ));
                params.push(SqlValue::Integer(min_stars));
            }
        }
    }

    if let Some(pool_id) = filters.pool_id {
        if pool_id <= 0 {
            return Err(bad_request("pool_id must be positive"));
        }
        if !table_exists(conn, "pool_items")? {
            conditions.push("1=0".to_string());
        } else {
            conditions.push(format!(
                "{tbl}.id IN (SELECT _pi.item_id FROM pool_items _pi WHERE _pi.pool_id = ?)"
            ));
            params.push(SqlValue::Integer(pool_id));
        }
    }

    Ok((conditions, params))
}

fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

/// Parse an optional URL query seed string into a deterministic `u64` seed.
/// Accepts unsigned integers directly and hashes arbitrary non-numeric strings
/// with BLAKE3 so callers can pass either numeric or symbolic seeds.
pub fn parse_random_seed(raw: Option<&str>) -> u64 {
    let Some(s) = raw.map(str::trim).filter(|v| !v.is_empty()) else {
        return 0x517C_C1B7_2722_0A95;
    };
    if let Ok(parsed) = s.parse::<u64>() {
        return parsed;
    }
    let digest = blake3::hash(s.as_bytes());
    let bytes = digest.as_bytes();
    u64::from_le_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ])
}

/// Generate a deterministic, pure-SQLite integer-hash `ORDER BY` expression for
/// seeded random browsing (`sort=random&seed=<u64>`).
///
/// Key properties:
/// - Never calls SQLite `RANDOM()`, so pagination across `OFFSET` pages with
///   the same `seed` is 100% stable with zero duplicates and zero skipped rows.
/// - Uses only SQLite-supported integer operators (`&`, `>>`, `*`, `+`, `%`)
///   and mathematically bounded 31-bit constants over Mersenne prime `2^31 - 1`
///   (`2147483647`), so intermediate products stay strictly below `i64::MAX`
///   (`<= 4.08e18 < 9.22e18`) and **never** silently promote to IEEE-754 `REAL`.
/// - Ends with `{alias}.id ASC` as a deterministic tie-breaker.
pub fn seeded_random_order_sql(alias: &str, seed: u64) -> String {
    const PRIME_MOD: u64 = 2_147_483_647; // 2^31 - 1 (Mersenne prime)
    let tbl = sanitize_sql_alias(alias);

    let s1 = splitmix64(seed ^ 0xA076_1D64_78BD_642F);
    let s2 = splitmix64(s1 ^ 0xE703_7ED1_A0B4_28DB);
    let s3 = splitmix64(s2 ^ 0x8EBC_6AF0_9C88_C6E3);
    let s4 = splitmix64(s3 ^ 0x5899_65CC_7537_4CC3);

    // Multipliers in [500_000_001, 1_899_999_999] (odd, strictly coprime to 2^31 - 1).
    // Max stage-1 product: 2_147_483_647 * 1_899_999_999 + 2_147_483_646 ≈ 4.08e18 < i64::MAX.
    let a1 = 500_000_001 + ((s1 % 1_399_999_998) | 1);
    let b1 = 1 + (s2 % (PRIME_MOD - 1));
    let a2 = 500_000_001 + ((s3 % 1_399_999_998) | 1);
    let b2 = 1 + (s4 % (PRIME_MOD - 1));

    let stage1 = format!("((({tbl}.id & 2147483647) * {a1} + {b1}) % 2147483647)");
    // Stage 2 swaps low 16 bits with high 15 bits and applies a second independent
    // affine prime mix to eliminate LCG lattice correlation across sequential IDs.
    // Max stage-2 value: 65535 * 1_899_999_999 + 32768 + 2_147_483_646 ≈ 1.25e14 << i64::MAX.
    format!(
        "(((({stage1} & 65535) * {a2} + ({stage1} >> 16) + {b2}) % 2147483647)) ASC, {tbl}.id ASC"
    )
}

/// Optional `ORDER BY` expression for preserving manual virtual pool ordering
/// when `pool_id` filter is active in `/api/items`.
pub fn pool_order_sql(alias: &str, pool_id: i64) -> String {
    let tbl = sanitize_sql_alias(alias);
    format!(
        "COALESCE((SELECT _pi.position FROM pool_items _pi WHERE _pi.pool_id = {pool_id} AND _pi.item_id = {tbl}.id), 2147483647) ASC, {tbl}.id ASC"
    )
}
