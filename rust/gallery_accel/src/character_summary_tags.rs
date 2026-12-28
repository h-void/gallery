use std::collections::HashMap;

use anyhow::Result;
use rusqlite::Connection;
use serde::Serialize;

use crate::character_summary::CharacterSummaryCharacterRow;
use crate::model_config::query_all_cached;
use crate::natural_sort::natural_compare;

#[derive(Clone, Serialize, Debug)]
pub(crate) struct CharacterSummaryTagRow {
    id: i64,
    name: String,
    tag_ids: Vec<i64>,
    artist_count: i64,
    pub(crate) single_tag_image_count: i64,
    character_id: Option<i64>,
    reference_count: i64,
}

pub(crate) fn list_character_summary_tags(
    conn: &Connection,
    artist_id: Option<i64>,
    characters: &[CharacterSummaryCharacterRow],
) -> Result<Vec<CharacterSummaryTagRow>> {
    let chars_by_name: HashMap<&str, (i64, i64)> = characters
        .iter()
        .map(|r| (r.name.as_str(), (r.id, r.reference_count)))
        .collect();
    let (cte_filter, outer_filter) = if artist_id.is_some() {
        (
            "AND i.id IN (SELECT it2.item_id FROM item_tags it2 JOIN tags t2 ON t2.id = it2.tag_id WHERE t2.artist_id = ?1)",
            "WHERE t.artist_id = ?1",
        )
    } else {
        ("", "")
    };
    let sql = format!(
        "WITH single_tag_items AS (
             SELECT it.item_id, MIN(it.tag_id) AS tag_id
             FROM item_tags it JOIN items i ON i.id = it.item_id
             WHERE i.missing = 0 AND i.media_type = 'image' AND i.is_archive = 0 {cte_filter}
             GROUP BY it.item_id HAVING COUNT(*) = 1
         )
         SELECT MIN(t.id), t.name, GROUP_CONCAT(DISTINCT t.id), COUNT(DISTINCT t.artist_id),
                COUNT(DISTINCT sti.item_id)
         FROM tags t JOIN artists a ON a.id = t.artist_id
         LEFT JOIN single_tag_items sti ON sti.tag_id = t.id
         {outer_filter} GROUP BY t.name"
    );
    let mut tags = query_all_cached(
        conn,
        &sql,
        rusqlite::params_from_iter(artist_id.iter()),
        |row| {
            let name: String = row.get(1)?;
            let tag_ids = row
                .get::<_, Option<String>>(2)?
                .unwrap_or_default()
                .split(',')
                .filter_map(|v| v.parse().ok())
                .collect();
            let (character_id, reference_count) = chars_by_name
                .get(name.as_str())
                .map_or((None, 0), |&(id, cnt)| (Some(id), cnt));
            Ok(CharacterSummaryTagRow {
                id: row.get(0)?,
                name,
                tag_ids,
                artist_count: row.get(3)?,
                single_tag_image_count: row.get(4)?,
                character_id,
                reference_count,
            })
        },
    )?;
    tags.sort_by(|l, r| {
        r.single_tag_image_count
            .cmp(&l.single_tag_image_count)
            .then_with(|| natural_compare(&l.name, &r.name))
    });
    Ok(tags)
}
