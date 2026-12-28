//! Media-path migration and artist/item identity merging.

use std::collections::HashMap;

use anyhow::{anyhow, Context, Result};
use rusqlite::{params, Connection};
use serde_json::{json, Value};

use crate::db::{
    get_app_setting, query_opt, query_scalar, query_scalar_opt, query_vec, set_app_setting,
    sql_ident, sql_placeholders, table_columns, table_exists, table_has_column,
};
use crate::media_roots::MediaRoots;

const MIGRATION_SIG_KEY: &str = "media_path_real_migration_signature";

fn norm_root(s: &str) -> String {
    s.replace('\\', "/").trim_end_matches('/').to_string()
}

fn media_path_migration_signature(roots: &MediaRoots) -> String {
    let roots_n: Vec<String> = roots.roots.iter().map(|r| norm_root(r)).collect();
    let reals_n: Vec<String> = roots.real_paths.iter().map(|r| norm_root(r)).collect();
    json!({"roots": roots_n, "real_paths": reals_n}).to_string()
}

fn has_virtual_paths(conn: &Connection, roots: &MediaRoots) -> Result<bool> {
    const COLUMNS: &[(&str, &str)] = &[
        ("artists", "path"),
        ("items", "file_path"),
        ("artist_link_documents", "file_path"),
        ("scan_seen", "file_path"),
        ("scan_candidates", "file_path"),
        ("move_candidates", "old_path"),
        ("move_candidates", "new_path"),
        ("move_history", "old_path"),
        ("move_history", "new_path"),
    ];
    for &(table, column) in COLUMNS {
        if !table_exists(conn, table)? {
            continue;
        }
        for (idx, root) in roots.roots.iter().enumerate() {
            let root_n = norm_root(root);
            if root_n.is_empty()
                || roots.real_root_at(idx).map(norm_root).as_deref() == Some(root_n.as_str())
            {
                continue;
            }
            let hit: i64 = query_scalar(
                conn,
                &format!(
                    "SELECT COUNT(1) FROM {table}
                     WHERE {column}=? OR substr({column}, 1, length(?) + 1) = ? || '/' LIMIT 1"
                ),
                params![&root_n, &root_n, &root_n],
            )
            .with_context(|| format!("count virtual paths in {table}.{column}"))?;
            if hit > 0 {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

#[derive(Clone, Debug)]
struct ArtistReferenceMergeRow {
    id: i64,
    artist_id: i64,
    item_id: Option<i64>,
    style_group: String,
    dino_embedding: Option<Vec<u8>>,
    dino_embedding_dim: Option<i64>,
    wd14_embedding: Option<Vec<u8>>,
    wd14_embedding_dim: Option<i64>,
    embedding_model_variant: String,
    embedding_updated_at: Option<f64>,
    created_at: f64,
}

const ARTIST_REFERENCE_COLUMNS: &str = "id, artist_id, item_id, style_group, dino_embedding, \
     dino_embedding_dim, wd14_embedding, wd14_embedding_dim, embedding_model_variant, \
     embedding_updated_at, created_at";

fn repoint_artist_references(
    conn: &Connection,
    move_by_item: Option<(i64, i64)>,
    move_by_artist: Option<(i64, i64)>,
) -> Result<()> {
    let (source_id, target_id, by_item) = match (move_by_item, move_by_artist) {
        (Some((s, t)), None) => (s, t, true),
        (None, Some((s, t))) => (s, t, false),
        _ => unreachable!("repoint_artist_references takes exactly one coordinate"),
    };
    let column = if by_item { "item_id" } else { "artist_id" };
    let rows = query_vec(
        conn,
        &format!("SELECT {ARTIST_REFERENCE_COLUMNS} FROM artist_references WHERE {column}=?"),
        params![source_id],
        |row| {
            Ok(ArtistReferenceMergeRow {
                id: row.get(0)?,
                artist_id: row.get(1)?,
                item_id: row.get(2)?,
                style_group: row.get(3)?,
                dino_embedding: row.get(4)?,
                dino_embedding_dim: row.get(5)?,
                wd14_embedding: row.get(6)?,
                wd14_embedding_dim: row.get(7)?,
                embedding_model_variant: row.get(8)?,
                embedding_updated_at: row.get(9)?,
                created_at: row.get(10)?,
            })
        },
    )?;
    for row in rows {
        if !by_item && row.item_id.is_none() {
            conn.execute(
                "UPDATE artist_references SET artist_id=? WHERE id=?",
                params![target_id, row.id],
            )?;
            continue;
        }
        let (q_artist, q_item) = if by_item {
            (row.artist_id, target_id)
        } else {
            let Some(item_id) = row.item_id else { continue };
            (target_id, item_id)
        };
        let collision: Option<(i64, f64)> = query_opt(
            conn,
            "SELECT id, created_at FROM artist_references WHERE artist_id=? AND item_id=? AND id<>?",
            params![q_artist, q_item, row.id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if let Some((target_row_id, target_created)) = collision {
            if (row.created_at, row.id) > (target_created, target_row_id) {
                conn.execute(
                    "UPDATE artist_references SET style_group=?, dino_embedding=?, dino_embedding_dim=?,
                     wd14_embedding=?, wd14_embedding_dim=?, embedding_model_variant=?,
                     embedding_updated_at=?, created_at=? WHERE id=?",
                    params![
                        row.style_group,
                        row.dino_embedding,
                        row.dino_embedding_dim,
                        row.wd14_embedding,
                        row.wd14_embedding_dim,
                        row.embedding_model_variant,
                        row.embedding_updated_at,
                        row.created_at,
                        target_row_id
                    ],
                )?;
            }
            if table_exists(conn, "artist_suggestions")?
                && table_has_column(conn, "artist_suggestions", "matched_ref_id")?
            {
                conn.execute(
                    "UPDATE artist_suggestions SET matched_ref_id=? WHERE matched_ref_id=?",
                    params![target_row_id, row.id],
                )?;
            }
            conn.execute("DELETE FROM artist_references WHERE id=?", params![row.id])?;
        } else {
            conn.execute(
                &format!("UPDATE artist_references SET {column}=? WHERE id=?"),
                params![target_id, row.id],
            )?;
        }
    }
    Ok(())
}

#[derive(Clone, Debug)]
struct ArtistSuggestionMergeRow {
    artist_id: Option<i64>,
    item_id: Option<i64>,
    status: String,
    dino_score: Option<f64>,
    wd14_score: Option<f64>,
    fused_score: Option<f64>,
    matched_ref_id: Option<i64>,
    reason: String,
    confirmed_at: Option<f64>,
}

fn suggestion_status_priority(status: &str) -> i64 {
    match status {
        "confirmed" => 3,
        "rejected" => 2,
        "pending" | "suggested" => 1,
        _ => 0,
    }
}

fn artist_suggestion_optional_columns(conn: &Connection) -> Result<Vec<String>> {
    let columns = table_columns(conn, "artist_suggestions")?;
    Ok(
        ["dino_score", "wd14_score", "fused_score", "matched_ref_id"]
            .iter()
            .filter(|name| columns.iter().any(|c| c.as_str() == **name))
            .map(|name| name.to_string())
            .collect(),
    )
}

fn read_artist_suggestion_merge_rows(
    conn: &Connection,
    column: &str,
    source_id: i64,
) -> Result<Vec<ArtistSuggestionMergeRow>> {
    let optional = artist_suggestion_optional_columns(conn)?;
    let optional_sql = if optional.is_empty() {
        String::new()
    } else {
        format!(", {}", optional.join(", "))
    };
    query_vec(
        conn,
        &format!(
            "SELECT item_id, artist_id, status, reason, confirmed_at{optional_sql}
             FROM artist_suggestions WHERE {column}=?"
        ),
        params![source_id],
        |row| {
            let (mut dino_score, mut wd14_score, mut fused_score, mut matched_ref_id) =
                (None, None, None, None);
            for (offset, name) in optional.iter().enumerate() {
                match name.as_str() {
                    "dino_score" => dino_score = row.get(5 + offset)?,
                    "wd14_score" => wd14_score = row.get(5 + offset)?,
                    "fused_score" => fused_score = row.get(5 + offset)?,
                    "matched_ref_id" => matched_ref_id = row.get(5 + offset)?,
                    _ => {}
                }
            }
            Ok(ArtistSuggestionMergeRow {
                item_id: row.get(0)?,
                artist_id: row.get(1)?,
                status: row.get(2)?,
                reason: row.get(3)?,
                confirmed_at: row.get(4)?,
                dino_score,
                wd14_score,
                fused_score,
                matched_ref_id,
            })
        },
    )
}

fn write_artist_suggestion_row(
    conn: &Connection,
    row: &ArtistSuggestionMergeRow,
    target_item: i64,
    target_artist: i64,
) -> Result<()> {
    use rusqlite::types::Value as SqlVal;
    let opt_real = |v: Option<f64>| v.map_or(SqlVal::Null, SqlVal::Real);
    let optional = artist_suggestion_optional_columns(conn)?;
    let mut set = vec![
        "status=?".to_string(),
        "reason=?".to_string(),
        "confirmed_at=?".to_string(),
    ];
    set.extend(optional.iter().map(|name| format!("{name}=?")));
    let mut values: Vec<SqlVal> = vec![
        SqlVal::Text(row.status.clone()),
        SqlVal::Text(row.reason.clone()),
        opt_real(row.confirmed_at),
    ];
    for name in &optional {
        values.push(match name.as_str() {
            "dino_score" => opt_real(row.dino_score),
            "wd14_score" => opt_real(row.wd14_score),
            "fused_score" => opt_real(row.fused_score),
            "matched_ref_id" => row.matched_ref_id.map_or(SqlVal::Null, SqlVal::Integer),
            _ => SqlVal::Null,
        });
    }
    values.push(SqlVal::Integer(target_item));
    values.push(SqlVal::Integer(target_artist));
    conn.execute(
        &format!(
            "UPDATE artist_suggestions SET {} WHERE item_id=? AND artist_id=?",
            set.join(", ")
        ),
        rusqlite::params_from_iter(values.iter()),
    )?;
    Ok(())
}

fn repoint_artist_suggestions(
    conn: &Connection,
    move_by_item: Option<(i64, i64)>,
    move_by_artist: Option<(i64, i64)>,
) -> Result<()> {
    let (source_id, target_id, by_item) = match (move_by_item, move_by_artist) {
        (Some((s, t)), None) => (s, t, true),
        (None, Some((s, t))) => (s, t, false),
        _ => unreachable!("repoint_artist_suggestions takes exactly one coordinate"),
    };
    let rows = read_artist_suggestion_merge_rows(
        conn,
        if by_item { "item_id" } else { "artist_id" },
        source_id,
    )?;
    for row in rows {
        let (source_item, source_artist) = (row.item_id, row.artist_id);
        if (by_item && source_artist.is_none()) || (!by_item && source_item.is_none()) {
            let sql = if by_item {
                "UPDATE artist_suggestions SET item_id=? WHERE item_id=? AND artist_id IS NULL"
            } else {
                "UPDATE artist_suggestions SET artist_id=? WHERE item_id IS NULL AND artist_id=?"
            };
            conn.execute(sql, params![target_id, source_id])?;
            continue;
        }
        let collision: Option<(i64, i64)> = if by_item {
            query_opt(
                conn,
                "SELECT item_id, artist_id FROM artist_suggestions WHERE item_id=? AND artist_id IS ?",
                params![target_id, row.artist_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?
        } else {
            query_opt(
                conn,
                "SELECT item_id, artist_id FROM artist_suggestions WHERE item_id IS ? AND artist_id=?",
                params![row.item_id, target_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?
        };
        if let Some((target_item, target_artist)) = collision {
            let target_status: String = query_scalar(
                conn,
                "SELECT status FROM artist_suggestions WHERE item_id=? AND artist_id=?",
                params![target_item, target_artist],
            )?;
            if suggestion_status_priority(&row.status) > suggestion_status_priority(&target_status)
            {
                write_artist_suggestion_row(conn, &row, target_item, target_artist)?;
            }
            conn.execute(
                "DELETE FROM artist_suggestions WHERE item_id IS ? AND artist_id IS ?",
                params![source_item, source_artist],
            )?;
        } else if by_item {
            conn.execute(
                "UPDATE artist_suggestions SET item_id=? WHERE item_id=? AND artist_id IS ?",
                params![target_id, source_item, source_artist],
            )?;
        } else {
            conn.execute(
                "UPDATE artist_suggestions SET artist_id=? WHERE item_id IS ? AND artist_id=?",
                params![target_id, source_item, source_artist],
            )?;
        }
    }
    Ok(())
}

fn remap_json_tag_id_column(
    conn: &Connection,
    table: &str,
    col: &str,
    where_sql: &str,
    where_params: &[i64],
    tag_map: &HashMap<i64, i64>,
) -> Result<()> {
    if tag_map.is_empty()
        || where_params.is_empty()
        || !table_exists(conn, table)?
        || !table_has_column(conn, table, col)?
    {
        return Ok(());
    }
    let (table, col) = (sql_ident(table), sql_ident(col));
    let rows = query_vec(
        conn,
        &format!("SELECT id, {col} FROM {table} WHERE {where_sql}"),
        rusqlite::params_from_iter(where_params.iter()),
        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
    )?;
    let label = if table == "folder_rename_plans" {
        "folder plan"
    } else {
        table
    };
    for (row_id, raw) in rows {
        let ids = serde_json::from_str::<Vec<i64>>(&raw)
            .with_context(|| format!("parse {col} of {label} {row_id}"))?;
        let mut mapped: Vec<i64> = Vec::with_capacity(ids.len());
        for id in ids {
            let remapped = tag_map.get(&id).copied().unwrap_or(id);
            if !mapped.contains(&remapped) {
                mapped.push(remapped);
            }
        }
        let encoded = serde_json::to_string(&mapped)
            .with_context(|| format!("encode {col} of {label} {row_id}"))?;
        if encoded != raw {
            conn.execute(
                &format!("UPDATE {table} SET {col}=? WHERE id=?"),
                params![encoded, row_id],
            )?;
        }
    }
    Ok(())
}

const FOLDER_PLAN_SEMANTIC_COLUMNS: &[&str] = &[
    "original_folder_name",
    "original_title",
    "parsed_date",
    "selected_tag_ids",
    "status",
    "file_count",
    "total_size",
    "max_mtime",
    "created_at",
    "updated_at",
    "confirmed_at",
    "confirmation_source",
    "target_folder",
    "executed_at",
    "execution_log",
    "format_snapshot",
    "plan_kind",
    "split_actions",
];

fn column_value_json(row: &rusqlite::Row, index: usize) -> rusqlite::Result<Value> {
    use rusqlite::types::ValueRef;
    Ok(match row.get_ref(index)? {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(v) => json!(v),
        ValueRef::Real(v) => json!(v),
        ValueRef::Text(v) => json!(String::from_utf8_lossy(v)),
        ValueRef::Blob(v) => json!(v.to_vec()),
    })
}

fn merge_artist_folder_plans(
    conn: &Connection,
    source_artist: i64,
    target_artist: i64,
) -> Result<()> {
    if !table_exists(conn, "folder_rename_plans")? {
        return Ok(());
    }
    let existing = table_columns(conn, "folder_rename_plans")?;
    let semantic: Vec<&str> = FOLDER_PLAN_SEMANTIC_COLUMNS
        .iter()
        .copied()
        .filter(|name| existing.iter().any(|c| c == name))
        .collect();
    if semantic.is_empty() {
        conn.execute(
            "UPDATE folder_rename_plans SET artist_id=? WHERE artist_id=?",
            params![target_artist, source_artist],
        )?;
        return Ok(());
    }
    let select = format!("id, source_folder, {}", semantic.join(", "));
    let read_plan = |row: &rusqlite::Row<'_>| -> rusqlite::Result<(i64, String, Vec<Value>)> {
        let mut vals = Vec::with_capacity(semantic.len());
        for i in 0..semantic.len() {
            vals.push(column_value_json(row, 2 + i)?);
        }
        Ok((row.get(0)?, row.get(1)?, vals))
    };
    let rows = query_vec(
        conn,
        &format!("SELECT {select} FROM folder_rename_plans WHERE artist_id=?"),
        params![source_artist],
        read_plan,
    )?;
    for (src_id, src_folder, src_vals) in rows {
        let target = query_opt(
            conn,
            &format!(
                "SELECT {select} FROM folder_rename_plans WHERE artist_id=? AND source_folder=?"
            ),
            params![target_artist, &src_folder],
            read_plan,
        )?;
        if let Some((tgt_id, _, tgt_vals)) = target {
            if src_vals == tgt_vals {
                conn.execute(
                    "DELETE FROM folder_rename_plans WHERE id=?",
                    params![src_id],
                )?;
            } else {
                return Err(anyhow!(
                    "folder plan conflict: plan {src_id} of artist {source_artist} and \
                     plan {tgt_id} of artist {target_artist} share source folder \
                     {src_folder} but differ in semantic fields; refusing to merge"
                ));
            }
        } else {
            conn.execute(
                "UPDATE folder_rename_plans SET artist_id=? WHERE id=?",
                params![target_artist, src_id],
            )?;
        }
    }
    Ok(())
}

fn keep_merged_row_active(
    conn: &Connection,
    table: &str,
    source_id: i64,
    keep_id: i64,
) -> Result<()> {
    let table = sql_ident(table);
    if !table_has_column(conn, table, "missing")? {
        return Ok(());
    }
    let (src_m, keep_m): (i64, i64) = conn.query_row(
        &format!(
            "SELECT (SELECT missing FROM {table} WHERE id=?), (SELECT missing FROM {table} WHERE id=?)"
        ),
        params![source_id, keep_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if src_m == 0 || keep_m == 0 {
        let sql = if table_has_column(conn, table, "missing_at")? {
            format!("UPDATE {table} SET missing=0, missing_at=NULL WHERE id=?")
        } else {
            format!("UPDATE {table} SET missing=0 WHERE id=?")
        };
        conn.execute(&sql, params![keep_id])?;
    }
    Ok(())
}

fn merge_item_into(
    conn: &Connection,
    source_id: i64,
    keep_id: i64,
    target_artist: Option<i64>,
) -> Result<()> {
    if let Some(target_artist) = target_artist {
        conn.execute(
            "UPDATE items SET artist_id=? WHERE id=?",
            params![target_artist, keep_id],
        )?;
    }
    keep_merged_row_active(conn, "items", source_id, keep_id)?;
    conn.execute(
        "INSERT OR IGNORE INTO item_tags (item_id, tag_id) SELECT ?, tag_id FROM item_tags WHERE item_id=?",
        params![keep_id, source_id],
    )?;
    conn.execute("DELETE FROM item_tags WHERE item_id=?", params![source_id])?;
    if table_exists(conn, "item_favorites")? {
        conn.execute(
            "INSERT OR IGNORE INTO item_favorites (item_id, created_at)
             SELECT ?, created_at FROM item_favorites WHERE item_id=?",
            params![keep_id, source_id],
        )?;
        conn.execute(
            "DELETE FROM item_favorites WHERE item_id=?",
            params![source_id],
        )?;
    }
    if table_exists(conn, "character_references")?
        && table_has_column(conn, "character_references", "item_id")?
    {
        conn.execute(
            "UPDATE character_references SET item_id=? WHERE item_id=?",
            params![keep_id, source_id],
        )?;
    }
    if table_exists(conn, "character_recognition_results")? {
        let src_has: bool = query_scalar(
            conn,
            "SELECT EXISTS(SELECT 1 FROM character_recognition_results WHERE item_id=?)",
            params![source_id],
        )?;
        if src_has {
            let tgt_has: bool = query_scalar(
                conn,
                "SELECT EXISTS(SELECT 1 FROM character_recognition_results WHERE item_id=?)",
                params![keep_id],
            )?;
            if tgt_has {
                conn.execute(
                    "DELETE FROM character_recognition_results WHERE item_id=?",
                    params![source_id],
                )?;
            } else {
                conn.execute(
                    "UPDATE character_recognition_results SET item_id=? WHERE item_id=?",
                    params![keep_id, source_id],
                )?;
            }
        }
    }
    for table in ["move_candidates", "move_history"] {
        if table_exists(conn, table)? && table_has_column(conn, table, "item_id")? {
            let table = sql_ident(table);
            conn.execute(
                &format!("UPDATE {table} SET item_id=? WHERE item_id=?"),
                params![keep_id, source_id],
            )?;
        }
    }
    if table_exists(conn, "artist_references")? {
        repoint_artist_references(conn, Some((source_id, keep_id)), None)?;
    }
    if table_exists(conn, "artist_suggestions")? {
        repoint_artist_suggestions(conn, Some((source_id, keep_id)), None)?;
    }
    if table_exists(conn, "artist_link_documents")?
        && table_has_column(conn, "artist_link_documents", "item_id")?
    {
        if let Some(src_doc_id) = query_scalar_opt::<i64, _>(
            conn,
            "SELECT id FROM artist_link_documents WHERE item_id=?",
            params![source_id],
        )? {
            let tgt_doc: Option<i64> = query_scalar_opt(
                conn,
                "SELECT id FROM artist_link_documents WHERE item_id=?",
                params![keep_id],
            )?;
            if tgt_doc.is_some() {
                conn.execute(
                    "DELETE FROM artist_link_documents WHERE id=?",
                    params![src_doc_id],
                )?;
            } else {
                let (keep_artist, keep_path): (i64, String) = conn.query_row(
                    "SELECT artist_id, file_path FROM items WHERE id=?",
                    params![keep_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?;
                conn.execute(
                    "UPDATE artist_link_documents SET item_id=?, artist_id=?, file_path=? WHERE id=?",
                    params![keep_id, keep_artist, keep_path, src_doc_id],
                )?;
            }
        }
    }
    Ok(())
}

fn merge_artist_relationships(
    conn: &Connection,
    source_artist: i64,
    target_artist: i64,
) -> Result<()> {
    if table_exists(conn, "artist_profile_links")? {
        for link_id in query_vec(
            conn,
            "SELECT id FROM artist_profile_links WHERE artist_id=?",
            params![source_artist],
            |r| r.get::<_, i64>(0),
        )? {
            let dup: Option<i64> = query_scalar_opt(
                conn,
                "SELECT l2.id FROM artist_profile_links l1
                 JOIN artist_profile_links l2 ON l2.artist_id=? AND l2.kind=l1.kind AND l2.url=l1.url
                 WHERE l1.id=?",
                params![target_artist, link_id],
            )?;
            if dup.is_some() {
                conn.execute(
                    "DELETE FROM artist_profile_links WHERE id=?",
                    params![link_id],
                )?;
            } else {
                conn.execute(
                    "UPDATE artist_profile_links SET artist_id=? WHERE id=?",
                    params![target_artist, link_id],
                )?;
            }
        }
    }
    if table_exists(conn, "artist_references")? {
        repoint_artist_references(conn, None, Some((source_artist, target_artist)))?;
    }
    if table_exists(conn, "artist_suggestions")? {
        repoint_artist_suggestions(conn, None, Some((source_artist, target_artist)))?;
    }
    if table_exists(conn, "artist_link_documents")? {
        for (doc_id, file_path) in query_vec(
            conn,
            "SELECT id, file_path FROM artist_link_documents WHERE artist_id=?",
            params![source_artist],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
        )? {
            let dup: Option<i64> = query_scalar_opt(
                conn,
                "SELECT id FROM artist_link_documents WHERE artist_id=? AND file_path=? AND id<>?",
                params![target_artist, file_path, doc_id],
            )?;
            if dup.is_some() {
                conn.execute(
                    "DELETE FROM artist_link_documents WHERE id=?",
                    params![doc_id],
                )?;
            } else {
                conn.execute(
                    "UPDATE artist_link_documents SET artist_id=? WHERE id=?",
                    params![target_artist, doc_id],
                )?;
            }
        }
    }
    if table_exists(conn, "scan_state")? && table_has_column(conn, "scan_state", "artist_id")? {
        conn.execute(
            "UPDATE scan_state SET artist_id=? WHERE artist_id=?",
            params![target_artist, source_artist],
        )?;
    }
    if table_exists(conn, "recycle_entries")? {
        for (entry_id, raw) in query_vec(
            conn,
            "SELECT id, item_snapshot FROM recycle_entries WHERE artist_id=? AND status='recycled'",
            params![source_artist],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
        )? {
            let mut snapshot: Value = serde_json::from_str(&raw)
                .with_context(|| format!("parse item_snapshot of recycle entry {entry_id}"))?;
            if snapshot.get("artist_id").and_then(Value::as_i64) != Some(source_artist) {
                return Err(anyhow!(
                    "recycle entry {entry_id} item_snapshot artist does not match its record"
                ));
            }
            snapshot["artist_id"] = json!(target_artist);
            let encoded = serde_json::to_string(&snapshot)?;
            conn.execute(
                "UPDATE recycle_entries SET artist_id=?, item_snapshot=? WHERE id=?",
                params![target_artist, encoded, entry_id],
            )?;
        }
    }
    Ok(())
}

fn migration_tx<T>(conn: &Connection, phase: &str, work: impl FnOnce() -> Result<T>) -> Result<T> {
    conn.execute_batch("BEGIN IMMEDIATE")
        .with_context(|| format!("begin media path migration: {phase}"))?;
    match work() {
        Ok(value) => {
            if let Err(error) = conn.execute_batch("COMMIT") {
                let _ = conn.execute_batch("ROLLBACK");
                return Err(error).with_context(|| format!("commit media path migration: {phase}"));
            }
            Ok(value)
        }
        Err(error) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(error)
        }
    }
}

pub fn normalize_configured_media_paths(conn: &Connection, roots: &MediaRoots) -> Result<Value> {
    let signature = media_path_migration_signature(roots);
    if get_app_setting(conn, MIGRATION_SIG_KEY)
        .context("read media_path_real_migration_signature marker")?
        .as_deref()
        == Some(signature.as_str())
    {
        return Ok(json!({"updated": 0, "skipped": "already_applied"}));
    }
    if !has_virtual_paths(conn, roots)? {
        set_app_setting(conn, MIGRATION_SIG_KEY, &signature)?;
        return Ok(json!({"updated": 0, "skipped": "no_virtual_paths"}));
    }

    let pairs: Vec<(String, String)> = roots
        .roots
        .iter()
        .enumerate()
        .filter_map(|(i, root)| {
            let root_n = norm_root(root);
            let real_n = norm_root(roots.real_root_at(i)?);
            (!root_n.is_empty() && !real_n.is_empty() && root_n != real_n)
                .then_some((root_n, real_n))
        })
        .collect();
    if pairs.is_empty() {
        set_app_setting(conn, MIGRATION_SIG_KEY, &signature)?;
        return Ok(json!({"updated": 0, "skipped": "no_pairs"}));
    }

    let (mut updated, mut merged_artists, mut merged_items, mut merged_link_documents) =
        (0i64, 0i64, 0i64, 0i64);

    migration_tx(conn, "artists", || {
        for (root_n, real_n) in &pairs {
            let rows = query_vec(
                conn,
                "SELECT id, path FROM artists
                 WHERE path=? OR substr(path, 1, length(?) + 1) = ? || '/' ORDER BY id",
                params![root_n, root_n, root_n],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
            )?;
            for (artist_id, old_path) in rows {
                let Some(suffix) = old_path.strip_prefix(root_n.as_str()) else {
                    continue;
                };
                let new_path = format!("{real_n}{suffix}");
                if new_path == old_path {
                    continue;
                }
                let existing_id: Option<i64> = query_scalar_opt(
                    conn,
                    "SELECT id FROM artists WHERE path=? AND id<>?",
                    params![&new_path, artist_id],
                )?;
                if let Some(target_id) = existing_id {
                    let mut tag_map = HashMap::new();
                    for (tag_id, tag_name) in query_vec(
                        conn,
                        "SELECT id, name FROM tags WHERE artist_id=? ORDER BY id",
                        params![artist_id],
                        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
                    )? {
                        if let Some(target_tag_id) = query_scalar_opt::<i64, _>(
                            conn,
                            "SELECT id FROM tags WHERE artist_id=? AND name=?",
                            params![target_id, tag_name],
                        )? {
                            conn.execute(
                                "INSERT OR IGNORE INTO item_tags (item_id, tag_id)
                                 SELECT item_id, ? FROM item_tags WHERE tag_id=?",
                                params![target_tag_id, tag_id],
                            )?;
                            conn.execute("DELETE FROM tags WHERE id=?", params![tag_id])?;
                            tag_map.insert(tag_id, target_tag_id);
                        } else {
                            conn.execute(
                                "UPDATE tags SET artist_id=? WHERE id=?",
                                params![target_id, tag_id],
                            )?;
                            tag_map.insert(tag_id, tag_id);
                        }
                    }
                    let ph = sql_placeholders(1);
                    remap_json_tag_id_column(
                        conn,
                        "folder_rename_plans",
                        "selected_tag_ids",
                        &format!("artist_id IN ({ph})"),
                        &[artist_id],
                        &tag_map,
                    )?;
                    remap_json_tag_id_column(
                        conn,
                        "recycle_entries",
                        "tag_ids_snapshot",
                        "artist_id=? AND status='recycled'",
                        &[artist_id],
                        &tag_map,
                    )?;
                    for (item_id, file_path) in query_vec(
                        conn,
                        "SELECT id, file_path FROM items WHERE artist_id=?",
                        params![artist_id],
                        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
                    )? {
                        let mapped = file_path
                            .strip_prefix(root_n.as_str())
                            .filter(|s| s.is_empty() || s.starts_with('/'))
                            .map(|s| format!("{real_n}{s}"))
                            .unwrap_or_else(|| roots.normalize_db_path(&file_path));
                        if let Some(keep_id) = query_scalar_opt::<i64, _>(
                            conn,
                            "SELECT id FROM items WHERE file_path=? AND id<>?",
                            params![&mapped, item_id],
                        )? {
                            merge_item_into(conn, item_id, keep_id, Some(target_id))?;
                            conn.execute("DELETE FROM items WHERE id=?", params![item_id])?;
                            merged_items += 1;
                        } else {
                            conn.execute(
                                "UPDATE items SET artist_id=?, file_path=? WHERE id=?",
                                params![target_id, mapped, item_id],
                            )?;
                            updated += 1;
                        }
                    }
                    for table in [
                        "scan_seen",
                        "scan_candidates",
                        "move_candidates",
                        "move_history",
                    ] {
                        if table_exists(conn, table)? {
                            let table = sql_ident(table);
                            conn.execute(
                                &format!("UPDATE {table} SET artist_id=? WHERE artist_id=?"),
                                params![target_id, artist_id],
                            )?;
                        }
                    }
                    merge_artist_folder_plans(conn, artist_id, target_id)?;
                    merge_artist_relationships(conn, artist_id, target_id)?;
                    keep_merged_row_active(conn, "artists", artist_id, target_id)?;
                    conn.execute("DELETE FROM artists WHERE id=?", params![artist_id])?;
                    merged_artists += 1;
                } else {
                    conn.execute(
                        "UPDATE artists SET path=? WHERE id=?",
                        params![&new_path, artist_id],
                    )?;
                    updated += 1;
                }
            }
        }
        Ok(())
    })?;

    const PATH_COLUMNS: &[(&str, &str, bool)] = &[
        ("items", "file_path", true),
        ("artist_link_documents", "file_path", true),
        ("scan_seen", "file_path", false),
        ("scan_candidates", "file_path", false),
        ("move_candidates", "old_path", false),
        ("move_candidates", "new_path", false),
        ("move_history", "old_path", false),
        ("move_history", "new_path", false),
    ];
    for &(table, column, unique) in PATH_COLUMNS {
        if !table_exists(conn, table)? {
            continue;
        }
        let (table, column) = (sql_ident(table), sql_ident(column));
        migration_tx(conn, &format!("rewrite {table}.{column}"), || {
            for (root_n, real_n) in &pairs {
                let n = if unique {
                    conn.execute(
                        &format!(
                            "UPDATE {table} SET {column} = ? || substr({column}, length(?) + 1)
                             WHERE ({column}=? OR substr({column}, 1, length(?) + 1) = ? || '/')
                               AND {column} NOT LIKE '%/../%' AND {column} NOT LIKE '%/..'
                               AND NOT EXISTS (
                                   SELECT 1 FROM {table} AS existing
                                   WHERE existing.{column} = ? || substr({table}.{column}, length(?) + 1)
                                     AND existing.rowid <> {table}.rowid
                               )"
                        ),
                        params![real_n, root_n, root_n, root_n, root_n, real_n, root_n],
                    )?
                } else {
                    conn.execute(
                        &format!(
                            "UPDATE {table} SET {column} = ? || substr({column}, length(?) + 1)
                             WHERE ({column}=? OR substr({column}, 1, length(?) + 1) = ? || '/')
                               AND {column} NOT LIKE '%/../%' AND {column} NOT LIKE '%/..'"
                        ),
                        params![real_n, root_n, root_n, root_n, root_n],
                    )?
                };
                updated += n as i64;
            }
            if unique && matches!(table, "items" | "artist_link_documents") {
                for (root_n, real_n) in &pairs {
                    for (row_id, old_path) in query_vec(
                        conn,
                        &format!(
                            "SELECT id, file_path FROM {table}
                             WHERE {column}=? OR substr({column}, 1, length(?) + 1) = ? || '/'"
                        ),
                        params![root_n, root_n, root_n],
                        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
                    )? {
                        let Some(suffix) = old_path.strip_prefix(root_n.as_str()) else {
                            continue;
                        };
                        let new_path = format!("{real_n}{suffix}");
                        if table == "items" {
                            if let Some(keep_id) = query_scalar_opt::<i64, _>(
                                conn,
                                "SELECT id FROM items WHERE file_path=? AND id<>?",
                                params![&new_path, row_id],
                            )? {
                                merge_item_into(conn, row_id, keep_id, None)?;
                                conn.execute("DELETE FROM items WHERE id=?", params![row_id])?;
                                merged_items += 1;
                            } else {
                                conn.execute(
                                    "UPDATE items SET file_path=? WHERE id=?",
                                    params![&new_path, row_id],
                                )?;
                                updated += 1;
                            }
                        } else if query_scalar_opt::<i64, _>(
                            conn,
                            "SELECT id FROM artist_link_documents
                             WHERE artist_id=(SELECT artist_id FROM artist_link_documents WHERE id=?)
                               AND file_path=? AND id<>?",
                            params![row_id, &new_path, row_id],
                        )?
                        .is_some()
                        {
                            conn.execute(
                                "DELETE FROM artist_link_documents WHERE id=?",
                                params![row_id],
                            )?;
                            merged_link_documents += 1;
                        } else {
                            updated += conn.execute(
                                "UPDATE artist_link_documents SET file_path=? WHERE id=?",
                                params![&new_path, row_id],
                            )? as i64;
                        }
                    }
                }
            }
            Ok(())
        })?;
        log_info!("media path migration: {table}.{column} phase committed");
    }

    set_app_setting(conn, MIGRATION_SIG_KEY, &signature)?;
    if updated > 0 || merged_artists > 0 || merged_items > 0 {
        crate::artists::invalidate_artists_cache();
    }
    if merged_link_documents > 0 {
        log_info!(
            "media path migration: dropped {merged_link_documents} stale virtual-path link document(s)"
        );
    }
    Ok(json!({
        "updated": updated,
        "merged_artists": merged_artists,
        "merged_items": merged_items,
        "merged_link_documents": merged_link_documents,
    }))
}
