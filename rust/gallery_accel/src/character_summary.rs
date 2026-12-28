use anyhow::{Context, Result};
use rusqlite::{params, Connection};
use serde::Serialize;
use serde_json::{json, Value};

use crate::character_summary_tags::list_character_summary_tags;
use crate::model_config::{query_all, query_i64, table_has_column_or_false, trim_non_empty};
use crate::natural_sort::natural_compare;

#[derive(Clone, Serialize, Debug)]
pub(crate) struct CharacterSummaryCharacterRow {
    pub(crate) id: i64,
    pub(crate) name: String,
    pub(crate) series: Option<String>,
    pub(crate) created_at: f64,
    pub(crate) reference_count: i64,
    pub(crate) current_model_reference_count: i64,
    pub(crate) stale_reference_count: i64,
    pub(crate) unverified_reference_count: i64,
}

fn non_blank_or<'a>(v: &'a str, fallback: &'a str) -> &'a str {
    if v.trim().is_empty() {
        fallback
    } else {
        v
    }
}

pub fn character_summary_response(
    conn: &Connection,
    artist_id: Option<i64>,
    model_repo_id: &str,
    model_variant: &str,
    model_file: &str,
) -> Result<Value> {
    let (def_repo, def_variant, def_file) = crate::character_ccip::embedding_model_meta();
    let (repo, variant, file) = (
        non_blank_or(model_repo_id, &def_repo),
        non_blank_or(model_variant, &def_variant),
        non_blank_or(model_file, &def_file),
    );
    let has_verified = table_has_column_or_false(conn, "character_references", "verified");
    let series_expr = if crate::characters::has_characters_series_column(conn) {
        "c.series"
    } else {
        "NULL AS series"
    };
    let (unverified_char, unverified_tot) = if has_verified {
        (
            "COUNT(CASE WHEN cr.id IS NOT NULL AND COALESCE(cr.verified, 1) = 0 THEN 1 END)",
            "COUNT(CASE WHEN COALESCE(verified, 1) = 0 THEN 1 END)",
        )
    } else {
        ("0", "0")
    };
    let chars_sql = format!(
        "SELECT c.id, c.name, {series_expr}, c.created_at, COUNT(cr.id),
                COUNT(CASE WHEN cr.embedding IS NOT NULL AND cr.embedding_model_repo_id = ?1
                           AND cr.embedding_model_variant = ?2 AND cr.embedding_model_file = ?3 THEN 1 END),
                COUNT(CASE WHEN cr.embedding IS NOT NULL AND (cr.embedding_model_repo_id != ?1
                           OR cr.embedding_model_variant != ?2 OR cr.embedding_model_file != ?3) THEN 1 END),
                {unverified_char}
         FROM characters c LEFT JOIN character_references cr ON cr.character_id = c.id
         GROUP BY c.id"
    );
    let mut characters = query_all(conn, &chars_sql, params![repo, variant, file], |r| {
        Ok(CharacterSummaryCharacterRow {
            id: r.get(0)?,
            name: r.get(1)?,
            series: trim_non_empty(r.get::<_, Option<String>>(2)?.as_deref()),
            created_at: r.get(3)?,
            reference_count: r.get(4)?,
            current_model_reference_count: r.get(5)?,
            stale_reference_count: r.get(6)?,
            unverified_reference_count: r.get(7)?,
        })
    })
    .context("list character summary characters")?;
    characters.sort_by(|l, r| natural_compare(&l.name, &r.name));
    let tags = list_character_summary_tags(conn, artist_id, &characters)?;

    let totals_sql = format!(
        "SELECT COUNT(*),
                COUNT(CASE WHEN embedding_model_repo_id = ?1 AND embedding_model_variant = ?2 AND embedding_model_file = ?3 THEN 1 END),
                COUNT(CASE WHEN embedding_model_repo_id != ?1 OR embedding_model_variant != ?2 OR embedding_model_file != ?3 THEN 1 END),
                {unverified_tot}
         FROM character_references WHERE embedding IS NOT NULL"
    );
    let (refs, cur_refs, stale_refs, unverified_refs): (i64, i64, i64, i64) =
        conn.query_row(&totals_sql, params![repo, variant, file], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })?;
    let character_count = query_i64(conn, "SELECT COUNT(*) FROM characters", [])?;
    let candidate_items: i64 = tags.iter().map(|t| t.single_tag_image_count).sum();
    let importable_tags = tags.iter().filter(|t| t.single_tag_image_count > 0).count();

    Ok(json!({
        "tags": tags, "characters": characters,
        "totals": {
            "tags": importable_tags, "characters": character_count, "references": refs,
            "current_model_references": cur_refs, "stale_reference_embeddings": stale_refs,
            "unverified_references": unverified_refs, "candidate_items": candidate_items,
        },
    }))
}
