use anyhow::{anyhow, ensure, Result};
use rusqlite::{params, Connection, Transaction, TransactionBehavior};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::archive_format::{self, suffixed_target, RenderContext};
use crate::db::{get_app_setting, query_scalar, query_vec, set_app_setting};
use crate::folder_archive::{
    path_within_artist_canon, recompute_artist_plan_targets, validate_relative_folder,
    FolderTagsByArtist, ItemDatesByFolder,
};
use crate::fs_util::safe_canonicalize;
use crate::media_roots::{path_under_authorized_roots, MediaRoots};

#[derive(Serialize)]
struct PreviewPlanRow {
    id: i64,
    source_folder: String,
    target_folder: String,
    tokens: Value,
    format_source: String,
    status: String,
    will_apply: bool,
    conflicts: Vec<Value>,
    can_apply: bool,
}

#[derive(Serialize)]
struct TemplatePreview {
    ok: bool,
    artist_id: i64,
    profile: Value,
    format_source: String,
    plans: Vec<PreviewPlanRow>,
    conflicts: Vec<Value>,
    can_apply: bool,
}

fn artist_relative_path(artist_root: &Path, value: &str) -> Result<PathBuf> {
    let path = artist_root
        .join(validate_relative_folder(value)?.replace('/', std::path::MAIN_SEPARATOR_STR));
    ensure!(
        path_within_artist_canon(&path, artist_root, false),
        "folder path escapes artist root"
    );
    Ok(path)
}

pub(crate) fn load(conn: &Connection) -> Result<Value> {
    match get_app_setting(conn, archive_format::ARCHIVE_FORMAT_SETTINGS_KEY)? {
        Some(raw) => archive_format::normalize_settings(&serde_json::from_str::<Value>(&raw)?),
        None => Ok(archive_format::default_settings()),
    }
}

pub fn folder_rename_format_settings(conn: &Connection, artist_id: Option<i64>) -> Result<Value> {
    archive_format::settings_response(&load(conn)?, artist_id)
}

pub fn set_folder_rename_format_settings(
    conn: &Connection,
    value: &Value,
    artist_id: Option<i64>,
) -> Result<Value> {
    let normalized = archive_format::normalize_settings(value)?;
    archive_format::validate_profiles_render(&normalized)?;
    set_app_setting(
        conn,
        archive_format::ARCHIVE_FORMAT_SETTINGS_KEY,
        &normalized.to_string(),
    )?;
    archive_format::settings_response(&normalized, artist_id)
}

fn build_preview(
    conn: &Connection,
    roots: &MediaRoots,
    artist_id: i64,
    plan_ids: Option<&[i64]>,
    profile_id: Option<&str>,
    template: Option<&str>,
) -> Result<TemplatePreview> {
    let settings = load(conn)?;
    let artist_path: String =
        query_scalar(conn, "SELECT path FROM artists WHERE id=?", [artist_id])?;
    let artist_root = safe_canonicalize(roots.map_to_real(&artist_path)?)
        .map_err(|e| anyhow!("artist path is unavailable: {e}"))?;
    ensure!(
        artist_root.is_dir() && path_under_authorized_roots(&artist_root, roots),
        "artist path is outside configured media roots"
    );
    let (profile, source) = if let Some(template) = template {
        let mut p = settings["profiles"][0].clone();
        p["template"] = Value::String(template.into());
        (archive_format::normalize_profile(&p)?, "inline".into())
    } else if let Some(pid) = profile_id {
        (
            archive_format::profile_by_id(&settings, pid)?,
            format!("profile:{pid}"),
        )
    } else {
        archive_format::profile_for_artist(&settings, artist_id)?
    };
    let selected_json = plan_ids
        .filter(|ids| !ids.is_empty())
        .map(serde_json::to_string)
        .transpose()?;
    let tag_names: HashMap<i64, String> = query_vec(conn, "SELECT id, name FROM tags", [], |r| {
        Ok((r.get(0)?, r.get(1)?))
    })?
    .into_iter()
    .collect();
    type Row = (i64, String, String, String, String, String, String);
    let plan_rows: Vec<Row> = query_vec(
        conn,
        "SELECT p.id,p.source_folder,p.original_title,p.parsed_date,a.name,p.selected_tag_ids,p.status
         FROM folder_rename_plans p JOIN artists a ON a.id=p.artist_id
         WHERE p.artist_id=?1 AND (?2 IS NULL OR p.id IN (SELECT value FROM json_each(?2)))
         ORDER BY p.id",
        params![artist_id, selected_json],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5).unwrap_or_default(), r.get(6)?)),
    )?;

    let (mut previews, mut seen_targets, mut conflicts) = (
        Vec::with_capacity(plan_rows.len()),
        HashSet::new(),
        Vec::new(),
    );
    let (mut cached_dates, mut cached_tags): (
        Option<ItemDatesByFolder>,
        Option<FolderTagsByArtist>,
    ) = (None, None);
    let strat = profile["collision_strategy"].as_str();
    let (suffix_col, merge) = (strat == Some("suffix"), strat == Some("merge"));

    for (id, folder, title, mut date, artist, selected_raw, plan_status) in plan_rows {
        let mut tags: Vec<String> = serde_json::from_str::<Vec<i64>>(&selected_raw)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|tid| tag_names.get(&tid).cloned())
            .filter(|n| !n.is_empty())
            .collect();
        if date.is_empty() {
            let item_dates = cached_dates
                .get_or_insert_with(|| {
                    ItemDatesByFolder::build(conn, artist_id)
                        .unwrap_or_else(|_| ItemDatesByFolder::empty())
                })
                .get(&folder);
            if item_dates.len() == 1 {
                date = item_dates[0].clone();
            }
        }
        if tags.is_empty() {
            tags = cached_tags
                .get_or_insert_with(|| {
                    FolderTagsByArtist::build(conn, artist_id)
                        .unwrap_or_else(|_| FolderTagsByArtist::empty())
                })
                .plan_tags(artist_id, &folder, &selected_raw);
        }
        if date.is_empty() {
            date = crate::media_type::extract_date_from_folder(&folder);
        }
        let ctx = RenderContext::for_archive(&artist, &date, tags, &title, &folder, id as usize)
            .with_ids(artist_id, id);
        let make_row = |target: String,
                        tokens: Value,
                        will_apply: bool,
                        row_conflicts: Vec<Value>| PreviewPlanRow {
            id,
            source_folder: folder.clone(),
            target_folder: target,
            tokens,
            format_source: source.clone(),
            status: plan_status.clone(),
            will_apply,
            conflicts: row_conflicts,
            can_apply: false,
        };
        let rendered = match archive_format::render_profile(&profile, &ctx) {
            Ok(r) => r,
            Err(err) => {
                let detail = json!({"code": "render_failed", "source_folder": folder, "error": err.to_string()});
                conflicts.push(json!({"plan_id": id, "code": "render_failed", "detail": detail}));
                previews.push(make_row(
                    String::new(),
                    json!({}),
                    false,
                    vec![json!({"code": "render_failed"})],
                ));
                continue;
            }
        };
        let source_key = folder.to_ascii_lowercase();
        let mut target = rendered.target_folder.clone();
        if suffix_col && target.to_ascii_lowercase() != source_key {
            let mut n = 2;
            while {
                let k = target.to_ascii_lowercase();
                k == source_key
                    || seen_targets.contains(&k)
                    || artist_relative_path(&artist_root, &target)?.exists()
            } {
                target = suffixed_target(&rendered.target_folder, n);
                n += 1;
            }
        }
        let target_key = target.to_ascii_lowercase();
        let src_path = artist_relative_path(&artist_root, &folder)?;
        let dst_path = artist_relative_path(&artist_root, &target)?;
        let same = target_key == source_key && !merge;
        let mut row_conflicts = Vec::new();
        let mut add = |hit: bool, code: &str, k: &str, v: &str| {
            if hit {
                row_conflicts.push(json!({"code": code, k: v}));
            }
        };
        add(
            plan_status == "inconsistent_tags",
            "inconsistent_tags",
            "source_folder",
            &folder,
        );
        add(
            !src_path.is_dir(),
            "source_missing",
            "source_folder",
            &folder,
        );
        add(same, "same_as_source", "target_folder", &target);
        add(
            !same && dst_path.exists() && !(merge && dst_path.is_dir()),
            "target_exists",
            "target_folder",
            &target,
        );
        add(
            seen_targets.contains(&target_key) && !merge,
            "duplicate_target",
            "target_folder",
            &target,
        );
        add(
            target_key.starts_with(&format!("{source_key}/")),
            "target_inside_source",
            "target_folder",
            &target,
        );
        seen_targets.insert(target_key);
        for c in &row_conflicts {
            conflicts.push(json!({"plan_id": id, "code": c["code"], "detail": c}));
        }
        let will_apply = !matches!(
            plan_status.as_str(),
            "confirmed" | "executed" | "inconsistent_tags"
        );
        previews.push(make_row(target, rendered.tokens, will_apply, row_conflicts));
    }
    let can_apply = conflicts.is_empty();
    for row in &mut previews {
        row.can_apply = can_apply && row.conflicts.is_empty();
    }
    Ok(TemplatePreview {
        ok: can_apply,
        artist_id,
        profile,
        format_source: source,
        plans: previews,
        conflicts,
        can_apply,
    })
}

pub fn preview_folder_rename_template(
    conn: &Connection,
    roots: &MediaRoots,
    artist_id: i64,
    plan_ids: Option<&[i64]>,
    profile_id: Option<&str>,
    template: Option<&str>,
    _index_start: Option<usize>,
) -> Result<Value> {
    Ok(json!(build_preview(
        conn, roots, artist_id, plan_ids, profile_id, template
    )?))
}

pub fn apply_folder_rename_template(
    conn: &Connection,
    roots: &MediaRoots,
    artist_id: i64,
    plan_ids: Option<&[i64]>,
    profile_id: Option<&str>,
    template: Option<&str>,
    _index_start: Option<usize>,
) -> Result<Value> {
    let preview = build_preview(conn, roots, artist_id, plan_ids, profile_id, template)?;
    if !preview.can_apply {
        return Ok(
            json!({"ok": false, "applied": 0, "conflicts": preview.conflicts, "preview": preview}),
        );
    }
    let snapshot =
        archive_format::rule_snapshot(&preview.profile, &preview.format_source).to_string();
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let mut updated = 0i64;
    for plan in &preview.plans {
        let status = if plan.target_folder.is_empty() {
            "draft"
        } else {
            "ready"
        };
        updated += tx.execute(
            "UPDATE folder_rename_plans
             SET target_folder=?, format_snapshot=?, status=?, confirmed_at=NULL,
                 confirmation_source='', updated_at=strftime('%s','now')
             WHERE id=? AND artist_id=? AND status NOT IN ('confirmed','executed','inconsistent_tags')",
            params![plan.target_folder, &snapshot, status, plan.id, artist_id],
        )? as i64;
    }
    tx.commit()?;
    if preview.profile["collision_strategy"].as_str() == Some("merge") {
        recompute_artist_plan_targets(conn, Some(roots), artist_id)?;
    }
    let skipped = preview.plans.len() as i64 - updated;
    Ok(json!({"ok": true, "updated": updated, "skipped": skipped, "preview": preview}))
}
