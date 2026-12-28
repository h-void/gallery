use anyhow::{Context, Result};
use rusqlite::{params, Connection};
use serde::Serialize;
use serde_json::{json, Value};

use crate::model_config::{query_all, table_has_column as has_column};

#[derive(Clone, Serialize, Debug)]
struct CharacterReferenceRow {
    id: i64,
    character_id: i64,
    character_name: String,
    source_type: String,
    embedding_dim: i64,
    embedding_model_repo_id: Option<String>,
    embedding_model_variant: Option<String>,
    embedding_model_file: Option<String>,
    embedding_updated_at: Option<f64>,
    item_id: Option<i64>,
    created_at: f64,
    file_path: Option<String>,
    file_name: Option<String>,
    file_size: Option<i64>,
    file_mtime: Option<f64>,
    media_type: Option<String>,
    is_archive: Option<i64>,
    has_image: bool,
    verified: bool,
    prototype_role: String,
}

pub fn character_references_response(
    conn: &Connection,
    character_id: i64,
    limit: Option<i64>,
) -> Result<Value> {
    let limit = limit.unwrap_or(200).clamp(1, 500);
    let (verified_expr, order_expr) = if has_column(conn, "character_references", "verified")? {
        (
            "COALESCE(cr.verified, 1) != 0",
            "COALESCE(cr.verified, 1) ASC, cr.id DESC",
        )
    } else {
        ("1", "cr.id DESC")
    };
    let role_expr = if has_column(conn, "character_references", "prototype_role")? {
        "COALESCE(cr.prototype_role, 'manual')"
    } else {
        "'manual'"
    };
    let sql = format!(
        "SELECT cr.id, cr.character_id, c.name, cr.source_type, cr.embedding_dim,
                cr.embedding_model_repo_id, cr.embedding_model_variant, cr.embedding_model_file,
                cr.embedding_updated_at, cr.item_id, cr.created_at,
                i.file_path, i.file_name, i.file_size, i.file_mtime, i.media_type, i.is_archive,
                (cr.image_path IS NOT NULL), ({verified_expr}), {role_expr}
         FROM character_references cr
         JOIN characters c ON c.id = cr.character_id
         LEFT JOIN items i ON i.id = cr.item_id
         WHERE cr.character_id = ?1 ORDER BY {order_expr} LIMIT ?2"
    );
    let references = query_all(conn, &sql, params![character_id, limit], |r| {
        Ok(CharacterReferenceRow {
            id: r.get(0)?,
            character_id: r.get(1)?,
            character_name: r.get(2)?,
            source_type: r.get(3)?,
            embedding_dim: r.get(4)?,
            embedding_model_repo_id: r.get(5)?,
            embedding_model_variant: r.get(6)?,
            embedding_model_file: r.get(7)?,
            embedding_updated_at: r.get(8)?,
            item_id: r.get(9)?,
            created_at: r.get(10)?,
            file_path: r.get(11)?,
            file_name: r.get(12)?,
            file_size: r.get(13)?,
            file_mtime: r.get(14)?,
            media_type: r.get(15)?,
            is_archive: r.get(16)?,
            has_image: r.get(17)?,
            verified: r.get(18)?,
            prototype_role: r.get(19)?,
        })
    })
    .context("list character references")?;
    Ok(json!({ "references": references }))
}
