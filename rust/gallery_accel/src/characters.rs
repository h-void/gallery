use anyhow::Result;
use rusqlite::{Connection, Row};
use serde::Serialize;
use serde_json::{json, Value};

use crate::model_config::{query_all, query_opt, table_has_column_or_false, trim_non_empty};
use crate::natural_sort::natural_compare;

#[derive(Clone, Serialize, Debug)]
struct CharacterRow {
    id: i64,
    name: String,
    series: Option<String>,
    created_at: f64,
}

pub(crate) fn has_characters_series_column(conn: &Connection) -> bool {
    table_has_column_or_false(conn, "characters", "series")
}

fn series_select_expr(has_series: bool) -> &'static str {
    if has_series {
        "series"
    } else {
        "NULL AS series"
    }
}

pub fn characters_response(conn: &Connection, search: Option<&str>) -> Result<Value> {
    let has_series = has_characters_series_column(conn);
    let series_col = series_select_expr(has_series);
    let (where_sql, bind) = match search.filter(|v| !v.is_empty()) {
        Some(q) => (
            if has_series {
                "WHERE name LIKE ?1 ESCAPE '\\' OR COALESCE(series, '') LIKE ?1 ESCAPE '\\'"
            } else {
                "WHERE name LIKE ?1 ESCAPE '\\'"
            },
            vec![format!("%{}%", crate::product_ui::escape_like(q))],
        ),
        None => ("", Vec::new()),
    };
    let sql = format!("SELECT id, name, {series_col}, created_at FROM characters {where_sql}");
    let mut characters = query_all(
        conn,
        &sql,
        rusqlite::params_from_iter(&bind),
        character_from_row,
    )?;
    characters.sort_by(|l, r| natural_compare(&l.name, &r.name));
    Ok(json!({ "characters": characters }))
}

pub fn character_response(conn: &Connection, character_id: i64) -> Result<Value> {
    let series_col = series_select_expr(has_characters_series_column(conn));
    let sql = format!("SELECT id, name, {series_col}, created_at FROM characters WHERE id = ?");
    let character = query_opt(conn, &sql, [character_id], character_from_row)?;
    Ok(json!({ "character": character }))
}

fn character_from_row(row: &Row<'_>) -> rusqlite::Result<CharacterRow> {
    Ok(CharacterRow {
        id: row.get("id")?,
        name: row.get("name")?,
        series: trim_non_empty(row.get::<_, Option<String>>("series")?.as_deref()),
        created_at: row.get("created_at")?,
    })
}
