use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, Row};
use serde::Serialize;
use serde_json::{json, Value};

use crate::natural_sort::natural_compare;

#[derive(Clone, Serialize, Debug)]
struct CharacterRow {
    id: i64,
    name: String,
    series: Option<String>,
    created_at: f64,
}

pub(crate) fn has_characters_series_column(conn: &Connection) -> bool {
    conn.prepare("PRAGMA table_info(characters)")
        .and_then(|mut s| {
            let cols = s
                .query_map([], |r| r.get::<_, String>(1))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(cols.iter().any(|c| c == "series"))
        })
        .unwrap_or(false)
}

pub fn characters_response(conn: &Connection, search: Option<&str>) -> Result<Value> {
    Ok(json!({ "characters": list_characters(conn, search)? }))
}

pub fn character_response(conn: &Connection, character_id: i64) -> Result<Value> {
    Ok(json!({ "character": get_character(conn, character_id)? }))
}

fn list_characters(conn: &Connection, search: Option<&str>) -> Result<Vec<CharacterRow>> {
    let has_series = has_characters_series_column(conn);
    let mut characters = if let Some(search) = search.filter(|value| !value.is_empty()) {
        let sql = if has_series {
            "
            SELECT id, name, series, created_at
            FROM characters
            WHERE name LIKE ?1 ESCAPE '\\'
               OR COALESCE(series, '') LIKE ?1 ESCAPE '\\'
            "
        } else {
            "
            SELECT id, name, NULL AS series, created_at
            FROM characters
            WHERE name LIKE ?1 ESCAPE '\\'
            "
        };
        let mut stmt = conn.prepare(sql)?;
        let pattern = format!("%{}%", crate::product_ui::escape_like(search));
        let rows = stmt
            .query_map([pattern], character_from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    } else {
        let sql = if has_series {
            "SELECT id, name, series, created_at FROM characters"
        } else {
            "SELECT id, name, NULL AS series, created_at FROM characters"
        };
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt
            .query_map([], character_from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };
    characters.sort_by(|left, right| natural_compare(&left.name, &right.name));
    Ok(characters)
}

fn get_character(conn: &Connection, character_id: i64) -> Result<Option<CharacterRow>> {
    let sql = if has_characters_series_column(conn) {
        "SELECT id, name, series, created_at FROM characters WHERE id = ?"
    } else {
        "SELECT id, name, NULL AS series, created_at FROM characters WHERE id = ?"
    };
    conn.query_row(sql, [character_id], character_from_row)
        .optional()
        .map_err(Into::into)
}

fn character_from_row(row: &Row<'_>) -> rusqlite::Result<CharacterRow> {
    let series = row
        .get::<_, Option<String>>("series")?
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    Ok(CharacterRow {
        id: row.get("id")?,
        name: row.get("name")?,
        series,
        created_at: row.get("created_at")?,
    })
}
