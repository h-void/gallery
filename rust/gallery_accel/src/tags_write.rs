use std::collections::{BTreeMap, BTreeSet};

use anyhow::{anyhow, Context, Result};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde_json::{json, Value};

/// Bound SQLite `IN (?, ...)` parameter lists well below `SQLITE_MAX_VARIABLE_NUMBER`.
const SQL_IN_CHUNK_SIZE: usize = 500;
/// When one extra scalar parameter (e.g. `artist_id`) is bound alongside `IN (...)`.
const SQL_IN_WITH_SCALAR_CHUNK_SIZE: usize = SQL_IN_CHUNK_SIZE - 1;
/// When two `IN (...)` clauses appear in the same query (`item_id IN (...) AND tag_id IN (...)`).
const SQL_IN_PAIR_CHUNK_SIZE: usize = SQL_IN_CHUNK_SIZE / 2;

/// Create a new tag. Returns the tag dict (`id`, `name`, `sort_order`) on
/// success. If the tag already exists (duplicate artist_id + name), returns
/// the existing row instead.
pub fn create_tag(conn: &Connection, artist_id: i64, name: &str) -> Result<Value> {
    let name = name.trim();
    if name.is_empty() {
        return Err(anyhow!("tag name must not be empty"));
    }
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)
        .context("begin tag creation")?;
    let row = create_tag_in_tx(&tx, artist_id, name)?;
    tx.commit().context("commit tag creation")?;
    Ok(row)
}

/// Tag creation core without its own BEGIN/COMMIT so the multi-artist batch
/// can call it inside one shared transaction. Safe standalone too: with no
/// open transaction each statement autocommits.
fn create_tag_in_tx(conn: &Connection, artist_id: i64, name: &str) -> Result<Value> {
    let name = name.trim();
    if name.is_empty() {
        return Err(anyhow!("tag name must not be empty"));
    }
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM artists WHERE id = ?1)",
        [artist_id],
        |row| row.get::<_, bool>(0),
    )
    .context("check tag artist")?
    .then_some(())
    .ok_or_else(|| anyhow!("artist not found"))?;
    let max_order: i64 = conn
        .query_row(
            "SELECT COALESCE(MAX(sort_order), 0) FROM tags WHERE artist_id = ?1",
            rusqlite::params![artist_id],
            |row| row.get(0),
        )
        .context("find next tag sort order")?;
    let new_order = max_order + 1;

    conn.execute(
        "INSERT OR IGNORE INTO tags (artist_id, name, sort_order) VALUES (?1, ?2, ?3)",
        rusqlite::params![artist_id, name, new_order],
    )
    .context("insert tag")?;

    // Fetch the inserted or existing row.
    conn.query_row(
        "SELECT id, name, sort_order FROM tags WHERE artist_id = ?1 AND name = ?2",
        rusqlite::params![artist_id, name],
        |row| {
            let id: i64 = row.get(0)?;
            let n: String = row.get(1)?;
            let sort_order: i64 = row.get(2)?;
            Ok(json!({"id": id, "name": n, "sort_order": sort_order}))
        },
    )
    .context("fetch tag after insert")
}

/// Update a tag's name and/or sort_order.  Returns `None` when the tag does
/// not exist for this artist; database failures remain errors.
pub fn update_tag(
    conn: &Connection,
    artist_id: i64,
    tag_id: i64,
    name: Option<&str>,
    sort_order: Option<i64>,
) -> Result<Option<Value>> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)
        .context("begin tag update")?;
    // Verify tag exists and belongs to artist.
    let exists: bool = tx
        .query_row(
            "SELECT 1 FROM tags WHERE id = ?1 AND artist_id = ?2",
            rusqlite::params![tag_id, artist_id],
            |_| Ok(true),
        )
        .optional()
        .context("check tag before update")?
        .unwrap_or(false);
    if !exists {
        return Ok(None);
    }

    let new_name = name.map(|s| s.trim());
    if let Some(n) = new_name {
        if n.is_empty() {
            return Err(anyhow!("tag name must not be empty"));
        }
        // A folder-rename target is rendered from item tag names, so renaming a
        // tag stales every confirmed plan over its items — exactly what item-tag
        // writes do through `invalidate_plans_for_changed_items`.
        let affected_items = tag_item_ids(&tx, tag_id)?;
        tx.execute(
            "UPDATE tags SET name = ?1 WHERE id = ?2",
            rusqlite::params![n, tag_id],
        )
        .context("update tag name")?;
        if !affected_items.is_empty() {
            invalidate_plans_for_changed_items(&tx, &affected_items)?;
        }
    }
    if let Some(o) = sort_order {
        tx.execute(
            "UPDATE tags SET sort_order = ?1 WHERE id = ?2",
            rusqlite::params![o, tag_id],
        )
        .context("update tag sort_order")?;
    }

    // Read back the current name (may have been updated).
    let final_name: String = tx
        .query_row(
            "SELECT name FROM tags WHERE id = ?1",
            rusqlite::params![tag_id],
            |row| row.get(0),
        )
        .context("fetch tag name after update")?;
    tx.commit().context("commit tag update")?;
    Ok(Some(json!({"id": tag_id, "name": final_name})))
}

/// Delete a tag and its item–tag associations.  Returns the deleted tag data
/// (with `affected_item_count`), or `None` when the tag does not exist.
pub fn delete_tag(conn: &Connection, artist_id: i64, tag_id: i64) -> Result<Option<Value>> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)
        .context("begin tag deletion")?;
    let tag_row: Option<Value> = tx
        .query_row(
            "SELECT id, name, sort_order FROM tags WHERE id = ?1 AND artist_id = ?2",
            rusqlite::params![tag_id, artist_id],
            |row| {
                let id: i64 = row.get(0)?;
                let n: String = row.get(1)?;
                let s: i64 = row.get(2)?;
                Ok(json!({"id": id, "name": n, "sort_order": s}))
            },
        )
        .optional()
        .context("read tag before deletion")?;
    let tag_row = match tag_row {
        Some(v) => v,
        None => return Ok(None),
    };

    let affected: i64 = tx
        .query_row(
            r#"
            SELECT COUNT(DISTINCT it.item_id)
            FROM item_tags it
            JOIN items i ON i.id = it.item_id
            WHERE it.tag_id = ?1
              AND i.missing = 0
              AND (i.media_type IN ('image', 'video', 'source', 'archive', 'text') OR i.is_archive = 1)
            "#,
            rusqlite::params![tag_id],
            |row| row.get(0),
        )
        .context("count items affected by tag deletion")?;

    // Dropping the tag changes the names its items' folder-rename targets were
    // rendered from: demote those plans in this transaction too, or auto-run
    // renames a folder to a target built from a tag that no longer exists.
    let affected_items = tag_item_ids(&tx, tag_id)?;
    tx.execute(
        "DELETE FROM item_tags WHERE tag_id = ?1",
        rusqlite::params![tag_id],
    )
    .context("delete item_tags for tag")?;
    tx.execute("DELETE FROM tags WHERE id = ?1", rusqlite::params![tag_id])
        .context("delete tag")?;
    if !affected_items.is_empty() {
        invalidate_plans_for_changed_items(&tx, &affected_items)?;
    }

    let mut result = tag_row;
    if let Some(obj) = result.as_object_mut() {
        obj.insert("affected_item_count".into(), json!(affected));
    }
    tx.commit().context("commit tag deletion")?;
    Ok(Some(result))
}

/// Apply tags by name across items that may belong to multiple artists.
/// Mirrors Python `update_item_tags_by_name_detailed`: groups by artist_id,
/// creates missing tags for set/add, resolves existing tags for remove, then
/// applies the tag change per artist.
///
/// The whole batch runs in ONE transaction: a failure part-way rolls back
/// every artist instead of leaving a half-applied batch.
pub fn update_item_tags_by_name_response(
    conn: &Connection,
    item_ids: &[i64],
    tag_names: &[String],
    mode: &str,
) -> Result<Value> {
    if !matches!(mode, "set" | "add" | "remove") {
        return Err(anyhow!("Bad mode"));
    }

    let requested_items = sorted_unique(item_ids);
    if requested_items.is_empty() {
        return Ok(json!({
            "updated": 0,
            "artists": 0,
            "tags": 0,
            "propagated": 0,
            "changed_item_ids": [],
        }));
    }

    let names = normalize_tag_names(tag_names);
    let mut updated = 0i64;
    let mut propagated = 0i64;
    let mut changed_item_ids = BTreeSet::new();

    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)
        .context("begin batch tag update")?;
    // Pin ownership while resolving names: a scan/move can reassign an item
    // between an unlocked grouping query and BEGIN, creating cross-artist tags.
    let by_artist = items_grouped_by_artist(&tx, &requested_items)?;
    for (artist_id, ids) in by_artist.iter() {
        let tag_ids = if names.is_empty() {
            Vec::new()
        } else if matches!(mode, "set" | "add") {
            let mut ids_for_artist = Vec::with_capacity(names.len());
            for name in &names {
                let created = create_tag_in_tx(&tx, *artist_id, name)?;
                let tag_id = created
                    .get("id")
                    .and_then(|v| v.as_i64())
                    .ok_or_else(|| anyhow!("create_tag missing id"))?;
                ids_for_artist.push(tag_id);
            }
            ids_for_artist
        } else {
            tag_ids_for_names(&tx, *artist_id, &names)?
        };

        let result = update_item_tags_in_tx(&tx, ids, &tag_ids, mode)?;
        updated += result.get("updated").and_then(|v| v.as_i64()).unwrap_or(0);
        propagated += result
            .get("propagated")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        if let Some(arr) = result.get("changed_item_ids").and_then(|v| v.as_array()) {
            for value in arr {
                if let Some(item_id) = value.as_i64() {
                    changed_item_ids.insert(item_id);
                }
            }
        }
    }
    tx.commit().context("commit batch tag update")?;

    Ok(json!({
        "updated": updated,
        "artists": by_artist.len(),
        "tags": names.len(),
        "propagated": propagated,
        "changed_item_ids": changed_item_ids.into_iter().collect::<Vec<_>>(),
    }))
}

pub fn update_item_tags_response(
    conn: &Connection,
    artist_id: i64,
    item_ids: &[i64],
    tag_ids: &[i64],
    mode: &str,
) -> Result<Value> {
    if !matches!(mode, "set" | "add" | "remove") {
        return Err(anyhow!("Bad mode"));
    }

    let requested_items = sorted_unique(item_ids);
    if requested_items.is_empty() {
        return Ok(json!({"updated": 0, "changed_item_ids": []}));
    }

    // Validate eligibility under the same write lock as the mutation so a
    // concurrent move, missing-file mark, or tag change cannot stale these IDs.
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)
        .context("begin item tag update")?;
    let ids = valid_item_ids(&tx, artist_id, &requested_items)?;
    if ids.is_empty() {
        return Ok(json!({"updated": 0, "changed_item_ids": []}));
    }
    let valid_tags = valid_tag_ids(&tx, artist_id, &sorted_unique(tag_ids))?;
    let result = update_item_tags_in_tx(&tx, &ids, &valid_tags, mode)?;
    tx.commit().context("commit item tag update")?;
    Ok(result)
}

/// Tag-change core shared by the single-artist and batch-by-name paths.
///
/// Runs inside the caller's transaction (no BEGIN/COMMIT here) so a
/// multi-artist batch can stay atomic.
pub(crate) fn update_item_tags_in_tx(
    tx: &Transaction,
    ids: &[i64],
    valid_tags: &[i64],
    mode: &str,
) -> Result<Value> {
    let before_by_item = item_tag_sets(tx, ids)?;
    // Discover duplicate same-hash groups once for the whole transaction;
    // singleton items (no active twin) are filtered out in SQL so folder
    // tagging never runs N+1 hash-group queries per unique file.
    let twin_groups = active_hash_groups_for_items(tx, ids)?;

    // A `set` replaces the tag set, so the tags it drops have to leave the
    // same-hash group as well. The union propagation below rebuilds the group
    // from every member's tags, and the twins still carried the dropped ones —
    // the replacement was silently undone on the next propagation.
    let set_removed: Vec<i64> = if mode == "set" {
        let mut removed = BTreeSet::new();
        for tags in before_by_item.values() {
            removed.extend(tags.iter().copied());
        }
        // A newly discovered twin may still have a different tag set. Include
        // tags held only by unselected members, or a set/clear on an untagged
        // item preserves those tags and the union below resurrects them.
        for (artist_id, content_hash) in &twin_groups {
            let group_ids = group_item_ids(tx, *artist_id, content_hash)?;
            removed.extend(tag_ids_for_items(tx, &group_ids)?);
        }
        removed
            .into_iter()
            .filter(|tag| !valid_tags.contains(tag))
            .collect()
    } else {
        Vec::new()
    };

    if mode == "set" {
        for chunk in ids.chunks(SQL_IN_CHUNK_SIZE) {
            let placeholders = placeholders(chunk.len());
            tx.execute(
                &format!("DELETE FROM item_tags WHERE item_id IN ({placeholders})"),
                rusqlite::params_from_iter(chunk.iter()),
            )
            .context("clear item tags")?;
        }
    }

    if matches!(mode, "set" | "add") {
        let mut insert = tx
            .prepare_cached("INSERT OR IGNORE INTO item_tags (item_id, tag_id) VALUES (?1, ?2)")
            .context("prepare item tag insert")?;
        for item_id in ids {
            for tag_id in valid_tags {
                insert
                    .execute(rusqlite::params![item_id, tag_id])
                    .context("insert item tag")?;
            }
        }
    } else if mode == "remove" && !valid_tags.is_empty() {
        for item_chunk in ids.chunks(SQL_IN_PAIR_CHUNK_SIZE) {
            let item_placeholders = placeholders(item_chunk.len());
            for tag_chunk in valid_tags.chunks(SQL_IN_PAIR_CHUNK_SIZE) {
                let tag_placeholders = placeholders(tag_chunk.len());
                let mut params = Vec::with_capacity(item_chunk.len() + tag_chunk.len());
                params.extend_from_slice(item_chunk);
                params.extend_from_slice(tag_chunk);
                tx.execute(
                    &format!(
                        "DELETE FROM item_tags WHERE item_id IN ({item_placeholders}) AND tag_id IN ({tag_placeholders})"
                    ),
                    rusqlite::params_from_iter(params.iter()),
                )
                .context("remove item tags")?;
            }
        }
    }

    let after_by_item = item_tag_sets(tx, ids)?;
    let mut changed_item_ids: BTreeSet<i64> = ids
        .iter()
        .copied()
        .filter(|item_id| before_by_item.get(item_id) != after_by_item.get(item_id))
        .collect();

    let mut propagated = 0usize;
    if !twin_groups.is_empty() {
        if mode == "set" && !set_removed.is_empty() {
            let removal = propagate_hash_tag_removals_for_groups(tx, &twin_groups, &set_removed)?;
            propagated += removal.0;
            changed_item_ids.extend(removal.1);
        }
        if matches!(mode, "set" | "add") && !valid_tags.is_empty() {
            let propagation = propagate_hash_tags_for_groups(tx, &twin_groups)?;
            propagated += propagation.0;
            changed_item_ids.extend(propagation.1);
        } else if mode == "remove" && !valid_tags.is_empty() {
            // Same-hash items carry one shared tag set, so a removal has to reach the
            // whole group exactly like an add does. Removing only from the requested
            // items left the twins tagged, and the next add/set on any member rebuilt
            // the group union — silently resurrecting the tag the user just removed.
            let removal = propagate_hash_tag_removals_for_groups(tx, &twin_groups, valid_tags)?;
            propagated = removal.0;
            changed_item_ids.extend(removal.1);
        }
    }

    if !changed_item_ids.is_empty() {
        invalidate_plans_for_changed_items(tx, &changed_item_ids)?;
    }

    Ok(json!({
        "updated": ids.len(),
        "propagated": propagated,
        "changed_item_ids": changed_item_ids.into_iter().collect::<Vec<_>>(),
    }))
}

pub fn propagate_hash_tags_response(conn: &Connection, item_ids: &[i64]) -> Result<Value> {
    let requested_items = sorted_unique(item_ids);
    if requested_items.is_empty() {
        return Ok(json!({"inserted": 0, "item_ids": []}));
    }
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)
        .context("begin hash tag propagation")?;
    let (inserted, changed_item_ids) = propagate_hash_tags_for_items(&tx, &requested_items)?;
    if !changed_item_ids.is_empty() {
        invalidate_plans_for_changed_items(&tx, &changed_item_ids)?;
    }
    tx.commit().context("commit hash tag propagation")?;
    Ok(json!({
        "inserted": inserted,
        "item_ids": changed_item_ids.into_iter().collect::<Vec<_>>(),
    }))
}

fn sorted_unique(values: &[i64]) -> Vec<i64> {
    values
        .iter()
        .copied()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn normalize_tag_names(tag_names: &[String]) -> Vec<String> {
    let mut names = Vec::new();
    let mut seen = BTreeSet::new();
    for name in tag_names {
        let clean = name.trim();
        if clean.is_empty() {
            continue;
        }
        // Tag names are case-sensitive identities: `tags.name` is compared with
        // the BINARY collation in both `create_tag_in_tx` and `tag_ids_for_names`.
        // Dedupe on the exact spelling, so `Swim` and `swim` stay two names — a
        // lowered key here merged them while the lookups kept them apart, and a
        // `remove` of the second spelling then silently matched nothing.
        let key = clean.to_string();
        if seen.insert(key.clone()) {
            names.push(key);
        }
    }
    names
}

fn items_grouped_by_artist(conn: &Connection, item_ids: &[i64]) -> Result<BTreeMap<i64, Vec<i64>>> {
    let mut by_artist: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
    if item_ids.is_empty() {
        return Ok(by_artist);
    }
    for chunk in item_ids.chunks(SQL_IN_CHUNK_SIZE) {
        let item_placeholders = placeholders(chunk.len());
        let mut stmt = conn
            .prepare(&format!(
                r#"
                SELECT id, artist_id FROM items
                WHERE missing=0
                  AND (media_type IN ('image', 'video', 'source', 'archive', 'text') OR is_archive=1)
                  AND id IN ({item_placeholders})
                ORDER BY artist_id, id
                "#
            ))
            .context("prepare items grouped by artist")?;
        let rows = stmt.query_map(rusqlite::params_from_iter(chunk.iter()), |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
        })?;
        for row in rows {
            let (item_id, artist_id) = row?;
            by_artist.entry(artist_id).or_default().push(item_id);
        }
    }
    for ids in by_artist.values_mut() {
        ids.sort_unstable();
        ids.dedup();
    }
    Ok(by_artist)
}

fn tag_ids_for_names(conn: &Connection, artist_id: i64, names: &[String]) -> Result<Vec<i64>> {
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let mut ids = BTreeSet::new();
    for chunk in names.chunks(SQL_IN_WITH_SCALAR_CHUNK_SIZE) {
        let name_placeholders = placeholders(chunk.len());
        let mut params: Vec<rusqlite::types::Value> = Vec::with_capacity(chunk.len() + 1);
        params.push(rusqlite::types::Value::Integer(artist_id));
        for name in chunk {
            params.push(rusqlite::types::Value::Text(name.clone()));
        }
        let mut stmt = conn
            .prepare(&format!(
                "SELECT id FROM tags WHERE artist_id=? AND name IN ({name_placeholders}) ORDER BY id"
            ))
            .context("prepare tag ids for names")?;
        let rows = stmt.query_map(rusqlite::params_from_iter(params.iter()), |row| row.get(0))?;
        for id in collect_i64(rows)? {
            ids.insert(id);
        }
    }
    Ok(ids.into_iter().collect())
}

fn placeholders(len: usize) -> String {
    std::iter::repeat_n("?", len).collect::<Vec<_>>().join(",")
}

fn valid_item_ids(conn: &Connection, artist_id: i64, item_ids: &[i64]) -> Result<Vec<i64>> {
    if item_ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut ids = BTreeSet::new();
    for chunk in item_ids.chunks(SQL_IN_WITH_SCALAR_CHUNK_SIZE) {
        let item_placeholders = placeholders(chunk.len());
        let mut params = Vec::with_capacity(chunk.len() + 1);
        params.push(artist_id);
        params.extend_from_slice(chunk);
        let mut stmt = conn
            .prepare(&format!(
                r#"
                SELECT id FROM items
                WHERE artist_id=? AND missing=0
                  AND (media_type IN ('image', 'video', 'source', 'archive', 'text') OR is_archive=1)
                  AND id IN ({item_placeholders})
                ORDER BY id
                "#
            ))
            .context("prepare valid item ids")?;
        let rows = stmt.query_map(rusqlite::params_from_iter(params.iter()), |row| row.get(0))?;
        for id in collect_i64(rows)? {
            ids.insert(id);
        }
    }
    Ok(ids.into_iter().collect())
}

fn valid_tag_ids(conn: &Connection, artist_id: i64, tag_ids: &[i64]) -> Result<Vec<i64>> {
    if tag_ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut ids = BTreeSet::new();
    for chunk in tag_ids.chunks(SQL_IN_WITH_SCALAR_CHUNK_SIZE) {
        let tag_placeholders = placeholders(chunk.len());
        let mut params = Vec::with_capacity(chunk.len() + 1);
        params.push(artist_id);
        params.extend_from_slice(chunk);
        let mut stmt = conn
            .prepare(&format!(
                "SELECT id FROM tags WHERE artist_id=? AND id IN ({tag_placeholders}) ORDER BY id"
            ))
            .context("prepare valid tag ids")?;
        let rows = stmt.query_map(rusqlite::params_from_iter(params.iter()), |row| row.get(0))?;
        for id in collect_i64(rows)? {
            ids.insert(id);
        }
    }
    Ok(ids.into_iter().collect())
}

fn item_tag_sets(conn: &Connection, item_ids: &[i64]) -> Result<BTreeMap<i64, BTreeSet<i64>>> {
    let mut by_item: BTreeMap<i64, BTreeSet<i64>> = item_ids
        .iter()
        .copied()
        .map(|item_id| (item_id, BTreeSet::new()))
        .collect();
    if item_ids.is_empty() {
        return Ok(by_item);
    }
    for chunk in item_ids.chunks(SQL_IN_CHUNK_SIZE) {
        let item_placeholders = placeholders(chunk.len());
        let mut stmt = conn
            .prepare(&format!(
                "SELECT item_id, tag_id FROM item_tags WHERE item_id IN ({item_placeholders})"
            ))
            .context("prepare item tag sets")?;
        let rows = stmt.query_map(rusqlite::params_from_iter(chunk.iter()), |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
        })?;
        for row in rows {
            let (item_id, tag_id) = row?;
            by_item.entry(item_id).or_default().insert(tag_id);
        }
    }
    Ok(by_item)
}

fn propagate_hash_tags_for_items(
    conn: &Connection,
    item_ids: &[i64],
) -> Result<(usize, BTreeSet<i64>)> {
    let groups = active_hash_groups_for_items(conn, item_ids)?;
    propagate_hash_tags_for_groups(conn, &groups)
}

fn propagate_hash_tags_for_groups(
    conn: &Connection,
    groups: &[(i64, String)],
) -> Result<(usize, BTreeSet<i64>)> {
    let mut inserted = 0usize;
    let mut changed_item_ids = BTreeSet::new();
    for (artist_id, content_hash) in groups {
        let group_item_ids = group_item_ids(conn, *artist_id, content_hash)?;
        let tag_ids = tag_ids_for_items(conn, &group_item_ids)?;
        let existing = existing_pairs(conn, &group_item_ids, &tag_ids)?;
        let mut insert = conn
            .prepare_cached("INSERT OR IGNORE INTO item_tags (item_id, tag_id) VALUES (?1, ?2)")
            .context("prepare propagated item tag insert")?;
        for item_id in &group_item_ids {
            for tag_id in &tag_ids {
                if existing.contains(&(*item_id, *tag_id)) {
                    continue;
                }
                insert
                    .execute(rusqlite::params![item_id, tag_id])
                    .context("insert propagated item tag")?;
                inserted += 1;
                changed_item_ids.insert(*item_id);
            }
        }
    }
    Ok((inserted, changed_item_ids))
}

/// Mirror of [`propagate_hash_tags_for_groups`] for removals: the same-hash
/// group shares one tag set, so the tags dropped from `item_ids` are dropped
/// from every group member. Returns the number of removed pairs and the items
/// whose tag set actually changed.
fn propagate_hash_tag_removals_for_groups(
    conn: &Connection,
    groups: &[(i64, String)],
    tag_ids: &[i64],
) -> Result<(usize, BTreeSet<i64>)> {
    let mut removed = 0usize;
    let mut changed_item_ids = BTreeSet::new();
    if groups.is_empty() || tag_ids.is_empty() {
        return Ok((removed, changed_item_ids));
    }
    for (artist_id, content_hash) in groups {
        let group_item_ids = group_item_ids(conn, *artist_id, content_hash)?;
        let existing = existing_pairs(conn, &group_item_ids, tag_ids)?;
        if existing.is_empty() {
            continue;
        }
        for item_chunk in group_item_ids.chunks(SQL_IN_PAIR_CHUNK_SIZE) {
            let item_placeholders = placeholders(item_chunk.len());
            for tag_chunk in tag_ids.chunks(SQL_IN_PAIR_CHUNK_SIZE) {
                let tag_placeholders = placeholders(tag_chunk.len());
                let mut params = Vec::with_capacity(item_chunk.len() + tag_chunk.len());
                params.extend_from_slice(item_chunk);
                params.extend_from_slice(tag_chunk);
                removed += conn
                    .execute(
                        &format!(
                            "DELETE FROM item_tags WHERE item_id IN ({item_placeholders}) AND tag_id IN ({tag_placeholders})"
                        ),
                        rusqlite::params_from_iter(params.iter()),
                    )
                    .context("remove propagated item tags")?;
            }
        }
        for (item_id, _) in existing {
            changed_item_ids.insert(item_id);
        }
    }
    Ok((removed, changed_item_ids))
}

/// Return distinct `(artist_id, content_hash)` groups for `item_ids` that have
/// at least one other active twin in the same artist, skipping singleton items
/// that have nothing to propagate to.
fn active_hash_groups_for_items(conn: &Connection, item_ids: &[i64]) -> Result<Vec<(i64, String)>> {
    if item_ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut groups = BTreeSet::new();
    for chunk in item_ids.chunks(SQL_IN_CHUNK_SIZE) {
        let item_placeholders = placeholders(chunk.len());
        let mut stmt = conn
            .prepare(&format!(
                r#"
                SELECT DISTINCT i.artist_id, i.content_hash
                FROM items i
                WHERE i.id IN ({item_placeholders})
                  AND i.missing=0
                  AND i.is_archive=0
                  AND i.media_type IN ('image', 'video', 'source')
                  AND i.hash_status='done'
                  AND i.content_hash != ''
                  AND EXISTS (
                      SELECT 1
                      FROM items d
                      WHERE d.artist_id = i.artist_id
                        AND d.content_hash = i.content_hash
                        AND d.missing = 0
                        AND d.is_archive = 0
                        AND d.hash_status = 'done'
                        AND d.media_type IN ('image', 'video', 'source')
                        AND d.id != i.id
                  )
                "#
            ))
            .context("prepare active hash groups")?;
        let rows = stmt.query_map(rusqlite::params_from_iter(chunk.iter()), |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            groups.insert(row?);
        }
    }
    Ok(groups.into_iter().collect())
}

fn group_item_ids(conn: &Connection, artist_id: i64, content_hash: &str) -> Result<Vec<i64>> {
    let mut stmt = conn
        .prepare_cached(
            r#"
            SELECT id
            FROM items
            WHERE artist_id=?1
              AND content_hash=?2
              AND hash_status='done'
              AND missing=0
              AND is_archive=0
              AND media_type IN ('image', 'video', 'source')
            ORDER BY id
            "#,
        )
        .context("prepare hash group item ids")?;
    let rows = stmt.query_map(rusqlite::params![artist_id, content_hash], |row| row.get(0))?;
    collect_i64(rows)
}

fn tag_ids_for_items(conn: &Connection, item_ids: &[i64]) -> Result<Vec<i64>> {
    if item_ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut tags = BTreeSet::new();
    for chunk in item_ids.chunks(SQL_IN_CHUNK_SIZE) {
        let item_placeholders = placeholders(chunk.len());
        let mut stmt = conn
            .prepare(&format!(
                r#"
                SELECT DISTINCT tag_id
                FROM item_tags
                WHERE item_id IN ({item_placeholders})
                ORDER BY tag_id
                "#
            ))
            .context("prepare hash group tag ids")?;
        let rows = stmt.query_map(rusqlite::params_from_iter(chunk.iter()), |row| row.get(0))?;
        for tag_id in collect_i64(rows)? {
            tags.insert(tag_id);
        }
    }
    Ok(tags.into_iter().collect())
}

fn existing_pairs(
    conn: &Connection,
    item_ids: &[i64],
    tag_ids: &[i64],
) -> Result<BTreeSet<(i64, i64)>> {
    if item_ids.is_empty() || tag_ids.is_empty() {
        return Ok(BTreeSet::new());
    }
    let mut pairs = BTreeSet::new();
    for item_chunk in item_ids.chunks(SQL_IN_PAIR_CHUNK_SIZE) {
        let item_placeholders = placeholders(item_chunk.len());
        for tag_chunk in tag_ids.chunks(SQL_IN_PAIR_CHUNK_SIZE) {
            let tag_placeholders = placeholders(tag_chunk.len());
            let mut params = Vec::with_capacity(item_chunk.len() + tag_chunk.len());
            params.extend_from_slice(item_chunk);
            params.extend_from_slice(tag_chunk);
            let mut stmt = conn
                .prepare(&format!(
                    r#"
                    SELECT item_id, tag_id
                    FROM item_tags
                    WHERE item_id IN ({item_placeholders})
                      AND tag_id IN ({tag_placeholders})
                    "#
                ))
                .context("prepare existing item tag pairs")?;
            let rows = stmt.query_map(rusqlite::params_from_iter(params.iter()), |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
            })?;
            for row in rows {
                pairs.insert(row?);
            }
        }
    }
    Ok(pairs)
}

/// Items currently carrying `tag_id`, collected before the association rows
/// change so a rename/delete can demote their folder plans.
fn tag_item_ids(conn: &Connection, tag_id: i64) -> Result<BTreeSet<i64>> {
    let mut stmt = conn.prepare("SELECT item_id FROM item_tags WHERE tag_id=?")?;
    let rows = stmt.query_map(rusqlite::params![tag_id], |row| row.get(0))?;
    let mut ids = BTreeSet::new();
    for row in rows {
        ids.insert(row?);
    }
    Ok(ids)
}

fn invalidate_plans_for_changed_items(
    tx: &Transaction,
    changed_item_ids: &BTreeSet<i64>,
) -> Result<()> {
    let has_plans: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='folder_rename_plans')",
            [],
            |row| row.get(0),
        )
        .context("check folder rename plan schema")?;
    if !has_plans || changed_item_ids.is_empty() {
        return Ok(());
    }
    let ids: Vec<i64> = changed_item_ids.iter().copied().collect();
    let mut by_artist: BTreeMap<i64, BTreeSet<String>> = BTreeMap::new();
    for chunk in ids.chunks(SQL_IN_CHUNK_SIZE) {
        let item_placeholders = placeholders(chunk.len());
        let mut stmt = tx.prepare(&format!(
            "SELECT i.artist_id, a.path, i.file_path, i.folder_name
             FROM items i
             JOIN artists a ON a.id = i.artist_id
             WHERE i.id IN ({item_placeholders})"
        ))?;
        let rows = stmt.query_map(rusqlite::params_from_iter(chunk.iter()), |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?;
        for row in rows {
            let (artist_id, artist_path, file_path, folder_name) = row?;
            // Same key plan discovery stores in `folder_rename_plans.source_folder`,
            // fallback included, so every plan this change can stale is matched.
            let folder = crate::folder_archive::source_folder_for_item(
                &artist_path,
                &file_path,
                &folder_name,
            )
            .unwrap_or_default();
            if !folder.is_empty() {
                by_artist.entry(artist_id).or_default().insert(folder);
            }
        }
    }
    for (artist_id, folders) in by_artist {
        let folder_list: Vec<String> = folders.into_iter().collect();
        let _ = crate::folder_archive::invalidate_plans_after_item_date_change(
            tx,
            artist_id,
            &folder_list,
        )?;
    }
    Ok(())
}

fn collect_i64(
    rows: rusqlite::MappedRows<'_, impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<i64>>,
) -> Result<Vec<i64>> {
    let mut values = Vec::new();
    for row in rows {
        values.push(row?);
    }
    Ok(values)
}
