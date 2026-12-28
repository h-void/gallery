//! Logical content groups, reconciliation ledger, and publish/organize fence.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::media_roots::MediaRoots;
use crate::media_type::media_type_for_file;
use crate::pawchive::{
    column_present, ensure_columns, query_opt, query_vec, query_vec_cached, table_exists,
};
use anyhow::{Context, Result};
use chrono::Utc;
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};

pub const GROUP_PARSER_VERSION: &str = "1";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DatePrecision {
    Unknown,
    Year,
    Month,
    Day,
}

impl DatePrecision {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Year => "year",
            Self::Month => "month",
            Self::Day => "day",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "year" => Self::Year,
            "month" => Self::Month,
            "day" => Self::Day,
            _ => Self::Unknown,
        }
    }

    /// Only day precision defines a group boundary; months/years provide context only.
    pub fn is_boundary(self) -> bool {
        self == Self::Day
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DateComponent {
    pub component_index: usize,
    pub component: String,
    pub canonical: String,
    pub precision: DatePrecision,
    pub basis: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CollectionLayer {
    pub component_index: usize,
    pub component: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupMember {
    pub relative_path: String,
    pub file_name: String,
    pub file_size: u64,
    pub media_type: String,
    pub derived: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContentGroup {
    pub root_relative: String,
    pub artist_root: String,
    pub date: String,
    pub precision: DatePrecision,
    pub date_component: Option<DateComponent>,
    pub context: Vec<DateComponent>,
    pub collection_layers: Vec<CollectionLayer>,
    pub boundary_conflict: Option<String>,
    pub members: Vec<GroupMember>,
    pub member_count: usize,
    pub total_bytes: u64,
    pub parser_version: String,
}

impl ContentGroup {
    pub fn has_content(&self) -> bool {
        self.members.iter().any(|m| !m.derived && m.file_size > 0)
    }
}

/// Build index entries for one artist and group them without persisting.
pub fn group_index_entries(conn: &Connection, artist_id: i64) -> Result<GroupingResult> {
    let artist_root: Option<String> = conn
        .query_row(
            "SELECT path FROM artists WHERE id = ?1",
            params![artist_id],
            |row| row.get(0),
        )
        .optional()
        .context("read the artist root")?;
    let Some(artist_root) = artist_root else {
        anyhow::bail!("unknown artist: {artist_id}");
    };

    let files: Vec<(String, String, i64, String)> = query_vec(
        conn,
        "SELECT i.file_path, i.file_name, i.file_size, COALESCE(i.media_type, '')
             FROM items i
             WHERE i.artist_id = ?1 AND i.missing = 0
             ORDER BY i.file_path ASC",
        params![artist_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )?;

    let mut entries: Vec<IndexEntry> = Vec::new();
    let mut seen_directories: BTreeSet<String> = BTreeSet::new();
    for (file_path, file_name, file_size, _media_type) in files {
        let Some(relative) = relative_under_root(&artist_root, &file_path) else {
            continue;
        };
        if relative.is_empty() || is_transient(&file_name) {
            continue;
        }
        let parts: Vec<&str> = relative.split('/').collect();
        for depth in 1..parts.len() {
            let directory = parts[..depth].join("/");
            if seen_directories.insert(directory.clone()) {
                entries.push(IndexEntry::Directory {
                    relative_path: directory,
                    artist_root: artist_root.clone(),
                });
            }
        }
        entries.push(IndexEntry::File {
            relative_path: relative,
            artist_root: artist_root.clone(),
            file_size: file_size.max(0) as u64,
            content_hash: String::new(),
        });
    }
    Ok(group_index(&entries))
}

/// Path of `file_path` relative to `artist_root` (forward-slash normalized), respecting component boundaries.
pub fn relative_under_root(artist_root: &str, file_path: &str) -> Option<String> {
    let norm = |v: &str| v.replace('\\', "/").trim_end_matches('/').to_string();
    let root = norm(artist_root);
    let file = norm(file_path);
    if root.is_empty() {
        return None;
    }
    if file == root {
        return Some(String::new());
    }
    if let Some(rest) = file.strip_prefix(&format!("{root}/")) {
        return Some(rest.to_string());
    }
    if cfg!(windows) {
        let root_lower = root.to_ascii_lowercase();
        let file_lower = file.to_ascii_lowercase();
        if let Some(rest) = file_lower.strip_prefix(&format!("{root_lower}/")) {
            return file
                .get(file.len().saturating_sub(rest.len())..)
                .map(str::to_string);
        }
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IndexEntry {
    File {
        relative_path: String,
        artist_root: String,
        file_size: u64,
        content_hash: String,
    },
    Directory {
        relative_path: String,
        artist_root: String,
    },
    Unreadable {
        relative_path: String,
        artist_root: String,
        reason: String,
    },
}

impl IndexEntry {
    fn relative_path(&self) -> &str {
        match self {
            Self::File { relative_path, .. }
            | Self::Directory { relative_path, .. }
            | Self::Unreadable { relative_path, .. } => relative_path,
        }
    }

    fn artist_root(&self) -> &str {
        match self {
            Self::File { artist_root, .. }
            | Self::Directory { artist_root, .. }
            | Self::Unreadable { artist_root, .. } => artist_root,
        }
    }

    pub fn as_file(
        relative_path: impl Into<String>,
        artist_root: impl Into<String>,
        file_size: u64,
    ) -> Self {
        Self::File {
            relative_path: relative_path.into(),
            artist_root: artist_root.into(),
            file_size,
            content_hash: String::new(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GroupingResult {
    pub groups: Vec<ContentGroup>,
    pub conflicts: Vec<BoundaryConflict>,
    pub empty_roots: Vec<String>,
    pub unreadable: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoundaryConflict {
    pub relative_path: String,
    pub kind: String,
    pub detail: String,
}

fn components(relative: &str) -> Vec<String> {
    relative
        .split(['/', '\\'])
        .map(str::trim)
        .filter(|part| !part.is_empty() && *part != ".")
        .map(str::to_string)
        .collect()
}

fn read_date_component(index: usize, component: &str) -> Option<DateComponent> {
    let trimmed = component.trim();
    if trimmed.len() == 4 && trimmed.chars().all(|ch| ch.is_ascii_digit()) {
        return Some(DateComponent {
            component_index: index,
            component: component.to_string(),
            canonical: trimmed.to_string(),
            precision: DatePrecision::Year,
            basis: "bare_year".to_string(),
        });
    }
    let value = crate::media_type::extract_date_value_from_folder(trimmed)?;
    let precision = match value.raw.len() {
        10 => DatePrecision::Day,
        7 => DatePrecision::Month,
        _ => return None,
    };
    Some(DateComponent {
        component_index: index,
        component: component.to_string(),
        canonical: if precision == DatePrecision::Month {
            value.raw.clone()
        } else {
            value.canonical.clone()
        },
        precision,
        basis: format!("shared_parser:{}", value.raw),
    })
}

fn collection_layer_reason(component: &str) -> Option<&'static str> {
    let trimmed = component.trim();
    if trimmed.len() == 4 && trimmed.chars().all(|ch| ch.is_ascii_digit()) {
        return Some("年份集合层");
    }
    let separators_ok = trimmed
        .chars()
        .all(|ch| ch.is_ascii_digit() || ch == '-' || ch == '.');
    if !separators_ok {
        return None;
    }
    match trimmed.chars().filter(|ch| ch.is_ascii_digit()).count() {
        6 => Some("年月集合层"),
        8 => Some("纯日期容器"),
        _ => None,
    }
}

fn is_derived_text(file_name: &str) -> bool {
    let lower = file_name.to_ascii_lowercase();
    lower.ends_with(".txt") && (lower.starts_with("content ") || lower.starts_with("links "))
}

fn is_transient(file_name: &str) -> bool {
    let lower = file_name.to_ascii_lowercase();
    lower.starts_with(".gallery_pawchive_")
        || lower.ends_with(".part")
        || lower.ends_with(".crawljob")
        || lower == ".ds_store"
        || lower.starts_with("thumbs.db")
}

/// Group one artist root's index entries into logical content groups.
pub fn group_index(entries: &[IndexEntry]) -> GroupingResult {
    struct Candidate {
        artist_root: String,
        root_relative: String,
        date_component: Option<DateComponent>,
        context: Vec<DateComponent>,
        collection_layers: Vec<CollectionLayer>,
        members: Vec<GroupMember>,
        boundary_conflict: Option<String>,
    }
    let mut result = GroupingResult::default();
    let mut candidates: BTreeMap<String, Candidate> = BTreeMap::new();
    let mut directories: BTreeSet<String> = BTreeSet::new();

    for entry in entries {
        let artist_root = entry.artist_root().to_string();
        let parts = components(entry.relative_path());
        match entry {
            IndexEntry::Directory { .. } => {
                directories.insert(entry.relative_path().to_string());
                if parts.is_empty() {
                    candidates
                        .entry(String::new())
                        .or_insert_with(|| Candidate {
                            artist_root: artist_root.clone(),
                            root_relative: String::new(),
                            date_component: None,
                            context: Vec::new(),
                            collection_layers: Vec::new(),
                            members: Vec::new(),
                            boundary_conflict: None,
                        });
                }
            }
            IndexEntry::Unreadable { reason, .. } => {
                result
                    .unreadable
                    .push(format!("{}（{reason}）", entry.relative_path()));
            }
            IndexEntry::File { file_size, .. } => {
                let file_name = parts.last().cloned().unwrap_or_default();
                if is_transient(&file_name) {
                    continue;
                }
                let mut boundary: Option<usize> = None;
                let mut context: Vec<DateComponent> = Vec::new();
                let mut skipped: Vec<CollectionLayer> = Vec::new();
                let mut nested_day: Option<(usize, DateComponent)> = None;
                for (index, component) in
                    parts.iter().enumerate().take(parts.len().saturating_sub(1))
                {
                    if let Some(read) = read_date_component(index, component) {
                        if read.precision.is_boundary() {
                            if boundary.is_none() {
                                boundary = Some(index);
                            } else {
                                nested_day = Some((index, read));
                            }
                            continue;
                        }
                        context.push(read);
                    }
                    if let Some(reason) = collection_layer_reason(component) {
                        skipped.push(CollectionLayer {
                            component_index: index,
                            component: component.clone(),
                            reason: reason.to_string(),
                        });
                    }
                }
                let root_relative = match boundary {
                    Some(index) => parts[..=index].join("/"),
                    None => String::new(),
                };
                let date_component =
                    boundary.and_then(|index| read_date_component(index, &parts[index]));
                if let Some(index) = boundary {
                    if let Some(reason) = collection_layer_reason(&parts[index]) {
                        if !skipped.iter().any(|l| l.component_index == index) {
                            skipped.push(CollectionLayer {
                                component_index: index,
                                component: parts[index].clone(),
                                reason: reason.to_string(),
                            });
                        }
                    }
                }
                skipped.sort_by_key(|layer| layer.component_index);
                let cand = candidates
                    .entry(root_relative.clone())
                    .or_insert_with(|| Candidate {
                        artist_root: artist_root.clone(),
                        root_relative: root_relative.clone(),
                        date_component: date_component.clone(),
                        context: context.clone(),
                        collection_layers: skipped.clone(),
                        members: Vec::new(),
                        boundary_conflict: None,
                    });
                for reading in &context {
                    if !cand.context.iter().any(|known| known == reading) {
                        cand.context.push(reading.clone());
                    }
                }
                for layer in &skipped {
                    if !cand.collection_layers.iter().any(|known| known == layer) {
                        cand.collection_layers.push(layer.clone());
                    }
                }
                cand.collection_layers
                    .sort_by_key(|layer| layer.component_index);
                if let Some((index, nested)) = nested_day {
                    cand.boundary_conflict = Some(format!(
                        "嵌套日期：{} 之后又出现 {}（第 {} 段）",
                        date_component
                            .as_ref()
                            .map(|d| d.component.as_str())
                            .unwrap_or("作品根"),
                        nested.component,
                        index + 1
                    ));
                }
                cand.members.push(GroupMember {
                    relative_path: entry.relative_path().to_string(),
                    file_name: file_name.clone(),
                    file_size: *file_size,
                    media_type: media_type_for_file(&file_name)
                        .unwrap_or("other")
                        .to_string(),
                    derived: is_derived_text(&file_name),
                });
            }
        }
    }

    let roots_with_content: BTreeSet<String> = candidates
        .iter()
        .filter(|(root, cand)| {
            cand.members.iter().any(|m| {
                !m.derived && m.file_size > 0 && m.relative_path.starts_with(root.as_str())
            })
        })
        .map(|(root, _)| root.clone())
        .collect();

    for (root_relative, candidate) in &candidates {
        let mut members = candidate.members.clone();
        members.sort_by(|l, r| l.relative_path.cmp(&r.relative_path));
        let total_bytes: u64 = members.iter().map(|m| m.file_size).sum();
        let group = ContentGroup {
            root_relative: candidate.root_relative.clone(),
            artist_root: candidate.artist_root.clone(),
            date: candidate
                .date_component
                .as_ref()
                .map(|d| d.canonical.clone())
                .unwrap_or_default(),
            precision: candidate
                .date_component
                .as_ref()
                .map(|d| d.precision)
                .unwrap_or_else(|| {
                    candidate
                        .context
                        .iter()
                        .map(|d| d.precision)
                        .max()
                        .unwrap_or(DatePrecision::Unknown)
                }),
            date_component: candidate.date_component.clone(),
            context: candidate.context.clone(),
            collection_layers: candidate.collection_layers.clone(),
            boundary_conflict: candidate.boundary_conflict.clone(),
            member_count: members.len(),
            total_bytes,
            members,
            parser_version: GROUP_PARSER_VERSION.to_string(),
        };
        if let Some(conflict) = &candidate.boundary_conflict {
            result.conflicts.push(BoundaryConflict {
                relative_path: root_relative.clone(),
                kind: "nested_date".to_string(),
                detail: conflict.clone(),
            });
        }
        if !roots_with_content.contains(root_relative) {
            result.empty_roots.push(root_relative.clone());
        } else {
            result.groups.push(group);
        }
    }

    let mut empty_set: HashSet<String> = result.empty_roots.iter().cloned().collect();
    for path in directories {
        if !roots_with_content.contains(&path) && empty_set.insert(path.clone()) {
            result.empty_roots.push(path);
        }
    }
    result
}

pub const GROUP_STATE_ACTIVE: &str = "active";
pub const GROUP_STATE_GONE: &str = "gone";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupingApplyReport {
    pub created: usize,
    pub updated: usize,
    pub unchanged: usize,
    pub gone: usize,
    pub conflicts: usize,
    pub empty_roots: usize,
    pub unreadable: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredContentGroup {
    pub id: i64,
    pub group_id: String,
    pub artist_scope_id: String,
    pub root_relative: String,
    pub artist_root: String,
    pub date: Option<String>,
    pub precision: DatePrecision,
    pub date_basis: String,
    pub date_component_index: Option<i64>,
    pub date_component: String,
    pub context_json: String,
    pub collection_layers_json: String,
    pub parser_version: String,
    pub boundary_conflict: Option<String>,
    pub generation: i64,
    pub state: String,
    pub tombstoned_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub member_count: i64,
    pub total_bytes: i64,
}

impl StoredContentGroup {
    pub fn is_active(&self) -> bool {
        self.state == GROUP_STATE_ACTIVE
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredGroupMember {
    pub group_id: String,
    pub relative_path: String,
    pub file_name: String,
    pub file_size: i64,
    pub media_type: String,
    pub derived: bool,
    pub content_hash: String,
    pub state: String,
    pub tombstoned_at: Option<String>,
}

impl StoredGroupMember {
    pub fn is_active(&self) -> bool {
        self.state == GROUP_STATE_ACTIVE
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredGroupLocation {
    pub group_id: String,
    pub relative_path: String,
    pub generation: i64,
    pub manual_override: bool,
    pub source_operation: String,
    pub created_at: String,
    pub updated_at: String,
}

pub fn ensure_content_group_schema(conn: &Connection) -> Result<()> {
    crate::pawchive::ensure_table_with_columns(
        conn,
        "content_groups",
        "id INTEGER PRIMARY KEY AUTOINCREMENT, group_id TEXT NOT NULL UNIQUE",
        &[
            ("artist_scope_id", "TEXT NOT NULL DEFAULT ''"),
            ("root_relative", "TEXT NOT NULL DEFAULT ''"),
            ("artist_root", "TEXT NOT NULL DEFAULT ''"),
            ("date", "TEXT"),
            ("precision", "TEXT NOT NULL DEFAULT 'unknown'"),
            ("date_basis", "TEXT NOT NULL DEFAULT ''"),
            ("date_component_index", "INTEGER"),
            ("date_component", "TEXT NOT NULL DEFAULT ''"),
            ("context_json", "TEXT NOT NULL DEFAULT '[]'"),
            ("collection_layers_json", "TEXT NOT NULL DEFAULT '[]'"),
            ("parser_version", "TEXT NOT NULL DEFAULT ''"),
            ("boundary_conflict", "TEXT"),
            ("generation", "INTEGER NOT NULL DEFAULT 0"),
            ("state", "TEXT NOT NULL DEFAULT 'active'"),
            ("tombstoned_at", "TEXT"),
            ("created_at", "TEXT NOT NULL DEFAULT ''"),
            ("updated_at", "TEXT NOT NULL DEFAULT ''"),
            ("baseline_state", "TEXT NOT NULL DEFAULT 'active'"),
            ("baseline_reason", "TEXT NOT NULL DEFAULT ''"),
            ("baseline_at", "TEXT"),
            ("baseline_generation", "INTEGER NOT NULL DEFAULT 0"),
        ],
        "UNIQUE(artist_root, root_relative)",
    )?;
    crate::pawchive::ensure_table_with_columns(
        conn,
        "content_group_members",
        "id INTEGER PRIMARY KEY AUTOINCREMENT, group_id TEXT NOT NULL, relative_path TEXT NOT NULL",
        &[
            ("file_name", "TEXT NOT NULL DEFAULT ''"),
            ("file_size", "INTEGER NOT NULL DEFAULT 0"),
            ("media_type", "TEXT NOT NULL DEFAULT 'other'"),
            ("derived", "INTEGER NOT NULL DEFAULT 0"),
            ("content_hash", "TEXT NOT NULL DEFAULT ''"),
            ("state", "TEXT NOT NULL DEFAULT 'active'"),
            ("tombstoned_at", "TEXT"),
        ],
        "UNIQUE(group_id, relative_path)",
    )?;
    crate::pawchive::ensure_table_with_columns(
        conn,
        "content_group_locations",
        "id INTEGER PRIMARY KEY AUTOINCREMENT, group_id TEXT NOT NULL, relative_path TEXT NOT NULL",
        &[
            ("generation", "INTEGER NOT NULL DEFAULT 0"),
            ("manual_override", "INTEGER NOT NULL DEFAULT 0"),
            ("source_operation", "TEXT NOT NULL DEFAULT ''"),
            ("created_at", "TEXT NOT NULL DEFAULT ''"),
            ("updated_at", "TEXT NOT NULL DEFAULT ''"),
        ],
        "UNIQUE(group_id, relative_path)",
    )?;
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_content_groups_scope_id
            ON content_groups(artist_scope_id, id);
        CREATE INDEX IF NOT EXISTS idx_content_groups_scope_day
            ON content_groups(artist_scope_id, precision, date, state);
        CREATE INDEX IF NOT EXISTS idx_content_group_members_group_id
            ON content_group_members(group_id, id);
        CREATE INDEX IF NOT EXISTS idx_content_group_locations_group_id
            ON content_group_locations(group_id, id);
        CREATE TABLE IF NOT EXISTS work_group_links (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            work_id TEXT NOT NULL,
            group_id TEXT NOT NULL,
            basis TEXT NOT NULL DEFAULT '',
            confidence REAL NOT NULL DEFAULT 0,
            shared INTEGER NOT NULL DEFAULT 0,
            manifest_version INTEGER NOT NULL DEFAULT 0,
            group_generation INTEGER NOT NULL DEFAULT 0,
            created_at TEXT NOT NULL DEFAULT '',
            revoked_at TEXT NOT NULL DEFAULT '',
            UNIQUE(work_id, group_id)
        );
        CREATE INDEX IF NOT EXISTS idx_work_group_links_work
            ON work_group_links(work_id, revoked_at);
        CREATE INDEX IF NOT EXISTS idx_work_group_links_group
            ON work_group_links(group_id, revoked_at);",
    )?;
    Ok(())
}

fn group_id_for(artist_root: &str, root_relative: &str) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"gallery_accel/content_group/v1\0");
    hasher.update(artist_root.as_bytes());
    hasher.update(&[0u8]);
    hasher.update(root_relative.as_bytes());
    format!("cg_{}", &hasher.finalize().to_hex()[..32])
}

type MemberObservation = (String, String, i64, String, bool);

fn collection_layers_json(group: &ContentGroup) -> String {
    let mut layers = group.collection_layers.clone();
    layers.sort_by(|l, r| {
        l.component_index
            .cmp(&r.component_index)
            .then_with(|| l.component.cmp(&r.component))
            .then_with(|| l.reason.cmp(&r.reason))
    });
    serde_json::to_string(&layers).unwrap_or_else(|_| "[]".to_string())
}

fn context_json(group: &ContentGroup) -> String {
    let mut context = group.context.clone();
    context.sort_by(|l, r| {
        l.component_index
            .cmp(&r.component_index)
            .then_with(|| l.canonical.cmp(&r.canonical))
            .then_with(|| l.basis.cmp(&r.basis))
    });
    serde_json::to_string(&context).unwrap_or_else(|_| "[]".to_string())
}

#[allow(clippy::too_many_arguments)]
fn observation_fingerprint(
    date: Option<&str>,
    precision: &str,
    date_basis: &str,
    date_component_index: Option<i64>,
    date_component: &str,
    context_json: &str,
    collection_layers_json: &str,
    parser_version: &str,
    boundary_conflict: Option<&str>,
    members: &[MemberObservation],
) -> String {
    use std::fmt::Write;
    let mut hasher = blake3::Hasher::new();
    let mut num_buf = String::with_capacity(24);
    hasher.update(b"content-group-observation/v1\n");
    for field in [
        date.unwrap_or(""),
        precision,
        date_basis,
        date_component,
        context_json,
        collection_layers_json,
        parser_version,
        boundary_conflict.unwrap_or(""),
    ] {
        hasher.update(field.as_bytes());
        hasher.update(b"\x1f");
    }
    if let Some(value) = date_component_index {
        let _ = write!(&mut num_buf, "{value}");
        hasher.update(num_buf.as_bytes());
    }
    hasher.update(b"\n");
    for (relative_path, file_name, file_size, media_type, derived) in members {
        hasher.update(relative_path.as_bytes());
        hasher.update(b"\x1f");
        hasher.update(file_name.as_bytes());
        hasher.update(b"\x1f");
        num_buf.clear();
        let _ = write!(&mut num_buf, "{file_size}");
        hasher.update(num_buf.as_bytes());
        hasher.update(b"\x1f");
        hasher.update(media_type.as_bytes());
        hasher.update(b"\x1f");
        hasher.update(if *derived { b"1\n" } else { b"0\n" });
    }
    hasher.finalize().to_hex().to_string()
}

struct StoredMemberRow {
    file_name: String,
    file_size: i64,
    media_type: String,
    derived: bool,
    state: String,
}

struct StoredGroupRow {
    group_id: String,
    artist_scope_id: String,
    root_relative: String,
    date: Option<String>,
    precision: String,
    date_basis: String,
    date_component_index: Option<i64>,
    date_component: String,
    context_json: String,
    collection_layers_json: String,
    parser_version: String,
    boundary_conflict: Option<String>,
    generation: i64,
    state: String,
}

impl StoredGroupRow {
    fn fingerprint(&self, members: &[(String, StoredMemberRow)]) -> String {
        let active: Vec<MemberObservation> = members
            .iter()
            .filter(|(_, m)| m.state == GROUP_STATE_ACTIVE)
            .map(|(rel, m)| {
                (
                    rel.clone(),
                    m.file_name.clone(),
                    m.file_size,
                    m.media_type.clone(),
                    m.derived,
                )
            })
            .collect();
        observation_fingerprint(
            self.date.as_deref(),
            &self.precision,
            &self.date_basis,
            self.date_component_index,
            &self.date_component,
            &self.context_json,
            &self.collection_layers_json,
            &self.parser_version,
            self.boundary_conflict.as_deref(),
            &active,
        )
    }
}

fn load_stored_groups(
    conn: &Connection,
    artist_root: &str,
) -> Result<BTreeMap<String, StoredGroupRow>> {
    let rows = query_vec(
        conn,
        "SELECT group_id, artist_scope_id, root_relative, date, precision, date_basis,
                date_component_index, date_component, context_json, collection_layers_json,
                parser_version, boundary_conflict, generation, state
           FROM content_groups WHERE artist_root = ?1",
        params![artist_root],
        |row| {
            Ok(StoredGroupRow {
                group_id: row.get(0)?,
                artist_scope_id: row.get(1)?,
                root_relative: row.get(2)?,
                date: row.get(3)?,
                precision: row.get(4)?,
                date_basis: row.get(5)?,
                date_component_index: row.get(6)?,
                date_component: row.get(7)?,
                context_json: row.get(8)?,
                collection_layers_json: row.get(9)?,
                parser_version: row.get(10)?,
                boundary_conflict: row.get(11)?,
                generation: row.get(12)?,
                state: row.get(13)?,
            })
        },
    )?;
    Ok(rows.into_iter().map(|r| (r.group_id.clone(), r)).collect())
}

fn load_stored_members_for_root(
    conn: &Connection,
    artist_root: &str,
) -> Result<HashMap<String, Vec<(String, StoredMemberRow)>>> {
    let rows = query_vec_cached(
        conn,
        "SELECT m.group_id, m.relative_path, m.file_name, m.file_size, m.media_type, m.derived, m.state
           FROM content_group_members m
           JOIN content_groups g ON g.group_id = m.group_id
          WHERE g.artist_root = ?1
          ORDER BY m.group_id, m.relative_path",
        params![artist_root],
        |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                StoredMemberRow {
                    file_name: row.get(2)?,
                    file_size: row.get(3)?,
                    media_type: row.get(4)?,
                    derived: row.get::<_, i64>(5)? != 0,
                    state: row.get(6)?,
                },
            ))
        },
    )?;
    let mut by_group: HashMap<String, Vec<(String, StoredMemberRow)>> = HashMap::new();
    for (group_id, rel, member) in rows {
        by_group.entry(group_id).or_default().push((rel, member));
    }
    Ok(by_group)
}

fn load_existing_locations_for_root(
    conn: &Connection,
    artist_root: &str,
) -> Result<HashSet<(String, String)>> {
    Ok(query_vec_cached(
        conn,
        "SELECT l.group_id, l.relative_path
           FROM content_group_locations l
           JOIN content_groups g ON g.group_id = l.group_id
          WHERE g.artist_root = ?1",
        params![artist_root],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
    )?
    .into_iter()
    .collect())
}

/// Persist one artist root's grouping in one IMMEDIATE transaction, tombstoning missing roots.
pub fn apply_grouping(
    conn: &Connection,
    artist_scope_id: &str,
    artist_root: &str,
    result: &GroupingResult,
) -> Result<GroupingApplyReport> {
    ensure_content_group_schema(conn)?;
    let now = Utc::now().to_rfc3339();
    let mut report = GroupingApplyReport {
        conflicts: result.conflicts.len(),
        empty_roots: result.empty_roots.len(),
        unreadable: result.unreadable.len(),
        ..Default::default()
    };
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)
        .context("begin content group apply")?;
    let existing = load_stored_groups(&tx, artist_root)?;
    let mut stored_members_by_group = load_stored_members_for_root(&tx, artist_root)?;
    let existing_locations = load_existing_locations_for_root(&tx, artist_root)?;
    let stored_ids_by_root: BTreeMap<&str, &str> = existing
        .values()
        .map(|g| (g.root_relative.as_str(), g.group_id.as_str()))
        .collect();
    let mut observed: BTreeSet<String> = BTreeSet::new();

    for group in &result.groups {
        let group_id = stored_ids_by_root
            .get(group.root_relative.as_str())
            .map(|id| (*id).to_string())
            .unwrap_or_else(|| group_id_for(artist_root, &group.root_relative));
        observed.insert(group_id.clone());

        let date = (!group.date.trim().is_empty()).then(|| group.date.clone());
        let date_basis = group
            .date_component
            .as_ref()
            .map(|c| c.basis.clone())
            .unwrap_or_default();
        let date_component_index = group
            .date_component
            .as_ref()
            .map(|c| c.component_index as i64);
        let date_component = group
            .date_component
            .as_ref()
            .map(|c| c.component.clone())
            .unwrap_or_default();
        let context = context_json(group);
        let layers = collection_layers_json(group);
        let conflict = group.boundary_conflict.clone();
        let mut observed_members: Vec<&GroupMember> = group.members.iter().collect();
        observed_members.sort_by(|l, r| l.relative_path.cmp(&r.relative_path));
        let members: Vec<MemberObservation> = observed_members
            .iter()
            .map(|m| {
                (
                    m.relative_path.clone(),
                    m.file_name.clone(),
                    m.file_size as i64,
                    m.media_type.clone(),
                    m.derived,
                )
            })
            .collect();
        let incoming = observation_fingerprint(
            date.as_deref(),
            group.precision.as_str(),
            &date_basis,
            date_component_index,
            &date_component,
            &context,
            &layers,
            &group.parser_version,
            conflict.as_deref(),
            &members,
        );

        let (write_generation, stored_members) = match existing.get(&group_id) {
            None => {
                report.created += 1;
                (Some(1_i64), Vec::new())
            }
            Some(current) => {
                let stored_members = stored_members_by_group
                    .remove(&group_id)
                    .unwrap_or_default();
                let observation_moved = current.fingerprint(&stored_members) != incoming;
                let resurrected = current.state != GROUP_STATE_ACTIVE;
                let scope_moved = current.artist_scope_id != artist_scope_id;
                let generation = current.generation + i64::from(observation_moved || resurrected);
                if observation_moved || resurrected || scope_moved {
                    report.updated += 1;
                    (Some(generation), stored_members)
                } else {
                    report.unchanged += 1;
                    if !existing_locations
                        .contains(&(group_id.clone(), group.root_relative.clone()))
                    {
                        register_location(&tx, &group_id, &group.root_relative, generation, &now)?;
                    }
                    (None, Vec::new())
                }
            }
        };
        if let Some(generation) = write_generation {
            tx.prepare_cached(
                "INSERT INTO content_groups (
                     group_id, artist_scope_id, root_relative, artist_root, date, precision,
                     date_basis, date_component_index, date_component, context_json,
                     collection_layers_json, parser_version, boundary_conflict, generation,
                     state, tombstoned_at, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14,
                         'active', NULL, ?15, ?15)
                 ON CONFLICT(group_id) DO UPDATE SET
                     artist_scope_id = excluded.artist_scope_id, date = excluded.date,
                     precision = excluded.precision, date_basis = excluded.date_basis,
                     date_component_index = excluded.date_component_index,
                     date_component = excluded.date_component,
                     context_json = excluded.context_json,
                     collection_layers_json = excluded.collection_layers_json,
                     parser_version = excluded.parser_version,
                     boundary_conflict = excluded.boundary_conflict,
                     generation = excluded.generation, state = 'active',
                     tombstoned_at = NULL, updated_at = excluded.updated_at",
            )?
            .execute(params![
                group_id,
                artist_scope_id,
                group.root_relative,
                artist_root,
                date,
                group.precision.as_str(),
                date_basis,
                date_component_index,
                date_component,
                context,
                layers,
                group.parser_version,
                conflict,
                generation,
                now,
            ])?;
            apply_members(&tx, &group_id, &members, &stored_members, &now)?;
            register_location(&tx, &group_id, &group.root_relative, generation, &now)?;
        }
    }

    let disappeared: Vec<(&String, i64)> = existing
        .values()
        .filter(|g| {
            !observed.contains(&g.group_id)
                && g.state == GROUP_STATE_ACTIVE
                && g.artist_scope_id == artist_scope_id
        })
        .map(|g| (&g.group_id, g.generation))
        .collect();
    for (group_id, generation) in disappeared {
        let stored_members = stored_members_by_group.remove(group_id).unwrap_or_default();
        let mut gone_member = tx.prepare_cached(
            "UPDATE content_group_members SET state = 'gone', tombstoned_at = ?3
               WHERE group_id = ?1 AND relative_path = ?2",
        )?;
        for (relative_path, member) in &stored_members {
            if member.state == GROUP_STATE_ACTIVE {
                gone_member.execute(params![group_id, relative_path, now])?;
            }
        }
        tx.prepare_cached(
            "UPDATE content_groups SET state = 'gone', tombstoned_at = ?2, generation = ?3,
                    updated_at = ?2
               WHERE group_id = ?1",
        )?
        .execute(params![group_id, now, generation + 1])?;
        report.gone += 1;
    }

    tx.commit().context("commit content group apply")?;
    Ok(report)
}

fn apply_members(
    conn: &Connection,
    group_id: &str,
    members: &[MemberObservation],
    stored: &[(String, StoredMemberRow)],
    now: &str,
) -> Result<()> {
    let stored_by_path: HashMap<&str, &StoredMemberRow> =
        stored.iter().map(|(p, m)| (p.as_str(), m)).collect();
    let mut update_stmt = conn.prepare_cached(
        "UPDATE content_group_members SET
             file_name = ?3, file_size = ?4, media_type = ?5, derived = ?6,
             state = 'active', tombstoned_at = NULL
         WHERE group_id = ?1 AND relative_path = ?2",
    )?;
    let mut insert_stmt = conn.prepare_cached(
        "INSERT INTO content_group_members (
             group_id, relative_path, file_name, file_size, media_type, derived,
             content_hash, state, tombstoned_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, '', 'active', NULL)",
    )?;
    let mut incoming_paths: HashSet<&str> = HashSet::with_capacity(members.len());
    for (relative_path, file_name, file_size, media_type, derived) in members {
        incoming_paths.insert(relative_path.as_str());
        let derived_i = i64::from(*derived);
        match stored_by_path.get(relative_path.as_str()) {
            Some(m)
                if m.state == GROUP_STATE_ACTIVE
                    && m.file_name == *file_name
                    && m.file_size == *file_size
                    && m.media_type == *media_type
                    && m.derived == *derived => {}
            Some(_) => {
                update_stmt.execute(params![
                    group_id,
                    relative_path,
                    file_name,
                    file_size,
                    media_type,
                    derived_i
                ])?;
            }
            None => {
                insert_stmt.execute(params![
                    group_id,
                    relative_path,
                    file_name,
                    file_size,
                    media_type,
                    derived_i
                ])?;
            }
        }
    }
    let mut gone_stmt = conn.prepare_cached(
        "UPDATE content_group_members SET state = 'gone', tombstoned_at = ?3
           WHERE group_id = ?1 AND relative_path = ?2",
    )?;
    for (relative_path, member) in stored {
        if member.state == GROUP_STATE_ACTIVE && !incoming_paths.contains(relative_path.as_str()) {
            gone_stmt.execute(params![group_id, relative_path, now])?;
        }
    }
    Ok(())
}

fn register_location(
    conn: &Connection,
    group_id: &str,
    relative_path: &str,
    generation: i64,
    now: &str,
) -> Result<()> {
    conn.execute(
        "INSERT INTO content_group_locations (
             group_id, relative_path, generation, manual_override, source_operation,
             created_at, updated_at)
         VALUES (?1, ?2, ?3, 0, 'grouping', ?4, ?4)
         ON CONFLICT(group_id, relative_path) DO UPDATE SET
             generation = excluded.generation,
             updated_at = excluded.updated_at
         WHERE content_group_locations.manual_override = 0
           AND content_group_locations.generation <> excluded.generation",
        params![group_id, relative_path, generation, now],
    )?;
    Ok(())
}

pub fn list_content_groups(
    conn: &Connection,
    artist_scope_id: Option<&str>,
    include_gone: bool,
) -> Result<Vec<StoredContentGroup>> {
    let mut sql = format!("{GROUP_SELECT} WHERE 1 = 1");
    let mut bindings: Vec<rusqlite::types::Value> = Vec::new();
    if let Some(scope) = artist_scope_id {
        sql.push_str(" AND g.artist_scope_id = ?");
        bindings.push(rusqlite::types::Value::Text(scope.to_string()));
    }
    if !include_gone {
        sql.push_str(" AND g.state = 'active'");
    }
    sql.push_str(GROUP_GROUP_BY);
    sql.push_str(GROUP_ORDER_BY);
    query_vec(
        conn,
        &sql,
        rusqlite::params_from_iter(bindings.iter()),
        map_group_row,
    )
}

pub fn content_groups_for_day(
    conn: &Connection,
    artist_scope_id: &str,
    day: &str,
) -> Result<Vec<StoredContentGroup>> {
    query_vec(
        conn,
        &format!(
            "{GROUP_SELECT} WHERE g.artist_scope_id = ?1 AND g.state = 'active' \
             AND g.precision = 'day' AND g.date = ?2{GROUP_GROUP_BY}{GROUP_ORDER_BY}"
        ),
        params![artist_scope_id, day],
        map_group_row,
    )
}

pub fn content_group_members(conn: &Connection, group_id: &str) -> Result<Vec<StoredGroupMember>> {
    query_vec(
        conn,
        "SELECT group_id, relative_path, file_name, file_size, media_type, derived,
                content_hash, state, tombstoned_at
           FROM content_group_members WHERE group_id = ?1 ORDER BY relative_path",
        params![group_id],
        |row| {
            Ok(StoredGroupMember {
                group_id: row.get(0)?,
                relative_path: row.get(1)?,
                file_name: row.get(2)?,
                file_size: row.get(3)?,
                media_type: row.get(4)?,
                derived: row.get::<_, i64>(5)? != 0,
                content_hash: row.get(6)?,
                state: row.get(7)?,
                tombstoned_at: row.get(8)?,
            })
        },
    )
}

pub fn content_group_locations(
    conn: &Connection,
    group_id: &str,
) -> Result<Vec<StoredGroupLocation>> {
    query_vec(
        conn,
        "SELECT group_id, relative_path, generation, manual_override, source_operation,
                created_at, updated_at
           FROM content_group_locations WHERE group_id = ?1
          ORDER BY manual_override DESC, relative_path",
        params![group_id],
        |row| {
            Ok(StoredGroupLocation {
                group_id: row.get(0)?,
                relative_path: row.get(1)?,
                generation: row.get(2)?,
                manual_override: row.get::<_, i64>(3)? != 0,
                source_operation: row.get(4)?,
                created_at: row.get(5)?,
                updated_at: row.get(6)?,
            })
        },
    )
}

/// First verified existing directory under authorized roots for `group_id` (manual overrides first).
pub fn verified_group_location(
    conn: &Connection,
    group_id: &str,
    roots: &MediaRoots,
) -> Result<Option<PathBuf>> {
    ensure_content_group_schema(conn)?;
    let Some((artist_root, generation)) = query_opt(
        conn,
        "SELECT artist_root, generation FROM content_groups WHERE group_id = ?1",
        params![group_id],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
    )?
    else {
        return Ok(None);
    };
    if artist_root.trim().is_empty() {
        return Ok(None);
    }
    let candidates = query_vec(
        conn,
        "SELECT relative_path FROM content_group_locations
          WHERE group_id = ?1 AND (manual_override = 1 OR generation = ?2)
          ORDER BY manual_override DESC, updated_at DESC, relative_path",
        params![group_id, generation],
        |row| row.get::<_, String>(0),
    )?;
    for relative in candidates {
        if relative.trim().is_empty() {
            continue;
        }
        let path = Path::new(&artist_root).join(&relative);
        if path.is_dir() && crate::media_roots::path_under_authorized_roots(&path, roots) {
            return Ok(Some(path));
        }
    }
    Ok(None)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerifiedLocation {
    Known(PathBuf),
    NoGroup,
    Ambiguous { groups: usize },
}

impl VerifiedLocation {
    pub fn path(self) -> Option<PathBuf> {
        match self {
            Self::Known(path) => Some(path),
            Self::NoGroup | Self::Ambiguous { .. } => None,
        }
    }

    pub fn ambiguous_reason(&self) -> Option<String> {
        match self {
            Self::Ambiguous { groups } => Some(format!(
                "location_ambiguous：该作品关联 {groups} 个内容组，没有唯一目的地，\
                 已停止发布。请先在复查中确认成员归属"
            )),
            Self::Known(_) | Self::NoGroup => None,
        }
    }
}

pub fn verified_location_for_post(
    conn: &Connection,
    post_db_id: i64,
    roots: &MediaRoots,
) -> Result<VerifiedLocation> {
    ensure_content_group_schema(conn)?;
    let Some((work_id, _)) = crate::pawchive_pairing_write::work_of_post(conn, post_db_id)? else {
        return Ok(VerifiedLocation::NoGroup);
    };
    let groups = query_vec(
        conn,
        "SELECT wgl.group_id FROM work_group_links wgl
          JOIN content_groups cg ON cg.group_id = wgl.group_id
          WHERE wgl.work_id = ?1 AND wgl.revoked_at = '' AND cg.state != 'gone'
          ORDER BY wgl.id",
        params![work_id],
        |row| row.get::<_, String>(0),
    )?;
    match groups.len() {
        0 => Ok(VerifiedLocation::NoGroup),
        1 => Ok(match verified_group_location(conn, &groups[0], roots)? {
            Some(path) => VerifiedLocation::Known(path),
            None => VerifiedLocation::NoGroup,
        }),
        groups => Ok(VerifiedLocation::Ambiguous { groups }),
    }
}

fn group_ledger_present(conn: &Connection) -> Result<bool> {
    table_exists(conn, "content_groups")
}

// ---------------------------------------------------------------------------
// Publish / organize fence
// ---------------------------------------------------------------------------

pub const GROUP_MOVE_INTENT_PENDING: &str = "pending";
pub const GROUP_MOVE_INTENT_APPLIED: &str = "applied";
pub const GROUP_MOVE_INTENT_FAILED: &str = "failed";
pub const PUBLISH_RESERVATION_TTL_SECS: i64 = 900;
pub const MOVE_INTENT_LEASE_SECS: i64 = 900;

/// In-process active intents so sibling threads cannot reclaim a live thread's intent under per-fd locks.
static LIVE_INTENTS: Mutex<Option<HashSet<(String, String)>>> = Mutex::new(None);

fn live_intents() -> std::sync::MutexGuard<'static, Option<HashSet<(String, String)>>> {
    LIVE_INTENTS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn intent_owner_key(conn: &Connection, group_id: &str) -> (String, String) {
    (
        conn.path().unwrap_or_default().to_string(),
        group_id.to_string(),
    )
}

fn remember_intent(conn: &Connection, group_id: &str) {
    live_intents()
        .get_or_insert_with(HashSet::new)
        .insert(intent_owner_key(conn, group_id));
}

pub(crate) fn forget_intent(conn: &Connection, group_id: &str) {
    if let Some(live) = live_intents().as_mut() {
        live.remove(&intent_owner_key(conn, group_id));
    }
}

/// Release a pending move intent whose owner died (must hold exclusive `lock_group_operations`).
pub fn reclaim_orphaned_move_intent(conn: &Connection, group_id: &str) -> Result<bool> {
    if !move_fence_present(conn) {
        return Ok(false);
    }
    let state: Option<String> = query_opt(
        conn,
        "SELECT state FROM group_move_intents WHERE group_id = ?1",
        params![group_id],
        |row| row.get(0),
    )?;
    if state.as_deref() != Some(GROUP_MOVE_INTENT_PENDING) {
        return Ok(false);
    }
    if live_intents()
        .as_ref()
        .is_some_and(|live| live.contains(&intent_owner_key(conn, group_id)))
    {
        return Ok(false);
    }
    conn.execute(
        "UPDATE group_move_intents SET state = ?1, reason = ?2, updated_at = ?3
          WHERE group_id = ?4 AND state = ?5",
        params![
            GROUP_MOVE_INTENT_FAILED,
            "整理进程在移动结束前中断（无人持有操作锁），意向已失效",
            stamp(),
            group_id,
            GROUP_MOVE_INTENT_PENDING,
        ],
    )?;
    forget_intent(conn, group_id);
    Ok(true)
}

/// Cross-process DB-sidecar lock (shared for publishers, exclusive for tidy moves). Never unlink sidecar.
pub fn lock_group_operations(conn: &Connection, moving: bool) -> Result<Option<std::fs::File>> {
    let Some(path) = conn.path().filter(|path| !path.is_empty()) else {
        return Ok(None);
    };
    let mut lock_path = crate::fs_util::safe_canonicalize(path)
        .context("cannot resolve group-operation database")?
        .into_os_string();
    lock_path.push(".group-operations.lock");
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(PathBuf::from(lock_path))
        .context("cannot open group-operation lock")?;
    let res = if moving {
        file.try_lock()
    } else {
        file.try_lock_shared()
    };
    res.map_err(|error| anyhow::anyhow!("整理或发布仍在进行，请稍后重试：{error}"))?;
    Ok(Some(file))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedGroup {
    pub group_id: String,
    pub generation: i64,
    pub artist_root: String,
    pub root_relative: String,
}

fn ensure_move_fence_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS group_move_intents (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            group_id TEXT NOT NULL UNIQUE,
            baseline_generation INTEGER NOT NULL DEFAULT 0,
            state TEXT NOT NULL DEFAULT 'pending',
            source_operation TEXT NOT NULL DEFAULT '',
            reason TEXT NOT NULL DEFAULT '',
            created_at TEXT NOT NULL DEFAULT '',
            updated_at TEXT NOT NULL DEFAULT ''
        );
        CREATE TABLE IF NOT EXISTS group_publish_reservations (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            group_id TEXT NOT NULL,
            owner TEXT NOT NULL,
            expires_at INTEGER NOT NULL,
            created_at TEXT NOT NULL DEFAULT '',
            UNIQUE(group_id, owner)
        );
        CREATE INDEX IF NOT EXISTS idx_group_publish_reservations_group
            ON group_publish_reservations(group_id);",
    )?;
    ensure_columns(
        conn,
        "group_move_intents",
        &[("lease_expires_at", "INTEGER NOT NULL DEFAULT 0")],
    )
}

fn move_fence_present(conn: &Connection) -> bool {
    table_exists(conn, "group_move_intents").unwrap_or(false)
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|v| v.as_secs() as i64)
        .unwrap_or(0)
}

fn stamp() -> String {
    Utc::now().to_rfc3339()
}

fn active_artist_roots(conn: &Connection) -> Result<Vec<String>> {
    query_vec(
        conn,
        "SELECT DISTINCT artist_root FROM content_groups WHERE state='active'",
        [],
        |row| row.get::<_, String>(0),
    )
}

pub fn owning_group_for_path(conn: &Connection, path: &str) -> Result<Option<OwnedGroup>> {
    if !group_ledger_present(conn)? {
        return Ok(None);
    }
    let normalized = path.replace('\\', "/");
    let mut best: Option<OwnedGroup> = None;
    for root in active_artist_roots(conn)? {
        let Some(relative) = relative_under_root(&root, &normalized) else {
            continue;
        };
        let mut candidates: Vec<String> = Vec::new();
        let mut current = relative;
        loop {
            candidates.push(current.clone());
            match current.rfind('/') {
                Some(index) => current.truncate(index),
                None => break,
            }
        }
        candidates.push(String::new());
        for candidate in candidates {
            let found: Option<(String, i64)> = query_opt(
                conn,
                "SELECT group_id, generation FROM content_groups
                     WHERE artist_root = ?1 AND root_relative = ?2 AND state = 'active'",
                params![root, candidate],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            if let Some((group_id, generation)) = found {
                let absolute_depth = root.len() + candidate.len();
                let deeper = best
                    .as_ref()
                    .is_none_or(|h| absolute_depth > h.artist_root.len() + h.root_relative.len());
                if deeper {
                    best = Some(OwnedGroup {
                        group_id,
                        generation,
                        artist_root: root.clone(),
                        root_relative: candidate,
                    });
                }
                break;
            }
        }
    }
    Ok(best)
}

pub fn groups_under_path(conn: &Connection, path: &str) -> Result<Vec<OwnedGroup>> {
    if !group_ledger_present(conn)? {
        return Ok(Vec::new());
    }
    let trimmed = path.replace('\\', "/").trim_end_matches('/').to_string();
    let prefix = format!("{trimmed}/");
    let mut out = Vec::new();
    for root in active_artist_roots(conn)? {
        let rows = query_vec_cached(
            conn,
            "SELECT group_id, generation, root_relative FROM content_groups
             WHERE artist_root = ?1 AND state = 'active'",
            params![root],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )?;
        for (group_id, generation, root_relative) in rows {
            let absolute = if root_relative.is_empty() {
                root.clone()
            } else {
                format!("{}/{}", root.trim_end_matches('/'), root_relative)
            };
            let normalized = absolute.replace('\\', "/");
            if normalized == trimmed || normalized.starts_with(&prefix) {
                out.push(OwnedGroup {
                    group_id,
                    generation,
                    artist_root: root.clone(),
                    root_relative,
                });
            }
        }
    }
    Ok(out)
}

pub fn begin_group_move_intent(
    conn: &Connection,
    group_id: &str,
    source_operation: &str,
) -> Result<()> {
    begin_group_move_intent_at(conn, group_id, source_operation, now_secs())
}

fn begin_group_move_intent_at(
    conn: &Connection,
    group_id: &str,
    source_operation: &str,
    now: i64,
) -> Result<()> {
    ensure_move_fence_schema(conn)?;
    // IMMEDIATE takes the write lock at BEGIN so concurrent publish reservations serialize cleanly.
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    tx.execute(
        "DELETE FROM group_publish_reservations WHERE expires_at <= ?1",
        params![now],
    )?;
    if let Some(owner) = query_opt(
        &tx,
        "SELECT owner FROM group_publish_reservations WHERE group_id = ?1 LIMIT 1",
        params![group_id],
        |row| row.get::<_, String>(0),
    )? {
        anyhow::bail!("该作品组正在发布文件（{owner}），整理已阻断；请等发布结束后重试");
    }
    if held_move_intent(&tx, group_id, now)?.is_some_and(|(s, _)| s == GROUP_MOVE_INTENT_PENDING) {
        anyhow::bail!("该作品组已有一个进行中的整理移动，不能重复登记");
    }
    let generation: i64 = query_opt(
        &tx,
        "SELECT generation FROM content_groups WHERE group_id = ?1",
        params![group_id],
        |row| row.get(0),
    )?
    .unwrap_or(0);
    tx.execute(
        "DELETE FROM group_move_intents WHERE group_id = ?1",
        params![group_id],
    )?;
    tx.execute(
        "INSERT INTO group_move_intents
             (group_id, baseline_generation, state, source_operation, reason,
              created_at, updated_at, lease_expires_at)
         VALUES (?1, ?2, ?3, ?4, '', ?5, ?5, ?6)",
        params![
            group_id,
            generation,
            GROUP_MOVE_INTENT_PENDING,
            source_operation,
            stamp(),
            now + MOVE_INTENT_LEASE_SECS
        ],
    )?;
    tx.commit()?;
    remember_intent(conn, group_id);
    Ok(())
}

fn held_move_intent(
    tx: &Transaction<'_>,
    group_id: &str,
    now: i64,
) -> Result<Option<(String, i64)>> {
    let Some((state, generation, lease_expires_at)): Option<(String, i64, i64)> = query_opt(
        tx,
        "SELECT state, baseline_generation, lease_expires_at
               FROM group_move_intents WHERE group_id = ?1",
        params![group_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?
    else {
        return Ok(None);
    };
    if state == GROUP_MOVE_INTENT_PENDING && lease_expires_at <= now {
        tx.execute(
            "UPDATE group_move_intents SET state = ?1, reason = ?2, updated_at = ?3
              WHERE group_id = ?4",
            params![
                GROUP_MOVE_INTENT_FAILED,
                "整理进程在移动结束前中断（租约到期），意向已失效",
                stamp(),
                group_id
            ],
        )?;
        forget_intent(tx, group_id);
        return Ok(None);
    }
    Ok(Some((state, generation)))
}

pub fn finish_group_move_intent(
    conn: &Connection,
    group_id: &str,
    state: &str,
    reason: &str,
) -> Result<()> {
    if !move_fence_present(conn) {
        return Ok(());
    }
    if state == GROUP_MOVE_INTENT_APPLIED {
        conn.execute(
            "DELETE FROM group_move_intents WHERE group_id = ?1",
            params![group_id],
        )?;
    } else {
        conn.execute(
            "UPDATE group_move_intents SET state = ?1, reason = ?2, updated_at = ?3
              WHERE group_id = ?4",
            params![state, reason, stamp(), group_id],
        )?;
    }
    forget_intent(conn, group_id);
    Ok(())
}

pub fn claim_publish_reservation(conn: &Connection, group_id: &str, owner: &str) -> Result<()> {
    claim_publish_reservation_at(conn, group_id, owner, now_secs())
}

fn claim_publish_reservation_at(
    conn: &Connection,
    group_id: &str,
    owner: &str,
    now: i64,
) -> Result<()> {
    if !move_fence_present(conn) {
        if !group_ledger_present(conn)? {
            return Ok(());
        }
        ensure_move_fence_schema(conn)?;
    } else {
        ensure_columns(
            conn,
            "group_move_intents",
            &[("lease_expires_at", "INTEGER NOT NULL DEFAULT 0")],
        )?;
    }
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    tx.execute(
        "DELETE FROM group_publish_reservations WHERE expires_at <= ?1",
        params![now],
    )?;
    if let Some((state, generation)) = held_move_intent(&tx, group_id, now)? {
        if state == GROUP_MOVE_INTENT_PENDING {
            anyhow::bail!(
                "该作品组正在整理移动中（generation {generation}），暂停发布；请等整理结束后重试"
            );
        }
    }
    tx.execute(
        "INSERT INTO group_publish_reservations (group_id, owner, expires_at, created_at)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(group_id, owner) DO UPDATE SET expires_at = excluded.expires_at",
        params![group_id, owner, now + PUBLISH_RESERVATION_TTL_SECS, stamp()],
    )?;
    tx.commit()?;
    Ok(())
}

pub fn release_publish_reservation(conn: &Connection, group_id: &str, owner: &str) {
    if !move_fence_present(conn) {
        return;
    }
    let _ = conn.execute(
        "DELETE FROM group_publish_reservations WHERE group_id = ?1 AND owner = ?2",
        params![group_id, owner],
    );
}

fn delete_group_rows(tx: &Transaction<'_>, group_id: &str) -> Result<()> {
    for table in [
        "content_group_members",
        "content_group_locations",
        "content_groups",
    ] {
        tx.prepare_cached(&format!("DELETE FROM {table} WHERE group_id = ?1"))?
            .execute(params![group_id])?;
    }
    Ok(())
}

/// Remap `old_abs` (and anything under it) to `new_abs`, keeping each row's separator style.
fn remap_abs_path_column(
    tx: &Transaction<'_>,
    table: &str,
    col: &str,
    old_abs: &str,
    new_abs: &str,
) -> Result<()> {
    // ASCII '/' + 1 = '0': sargable prefix range `[old/, old0)`.
    let sql = format!(
        "UPDATE {table}
         SET {col} = CASE
               WHEN replace({col}, char(92), '/') = ?1 THEN
                 CASE WHEN instr({col}, char(92)) > 0 THEN ?5 ELSE ?2 END
               ELSE
                 (CASE WHEN instr({col}, char(92)) > 0 THEN ?5 ELSE ?2 END)
                 || substr({col}, length(?1) + 1)
             END
         WHERE replace({col}, char(92), '/') = ?1
            OR (replace({col}, char(92), '/') >= ?3 AND replace({col}, char(92), '/') < ?4)"
    );
    tx.prepare_cached(&sql)?.execute(params![
        old_abs,
        new_abs,
        format!("{old_abs}/"),
        format!("{old_abs}0"),
        new_abs.replace('/', "\\")
    ])?;
    Ok(())
}

fn remap_rel_prefix(path: &str, old: &str, old_prefix: &str, new: &str) -> Option<(String, bool)> {
    if path == old {
        Some((new.to_string(), true))
    } else {
        path.strip_prefix(old_prefix)
            .map(|suffix| (format!("{new}/{suffix}"), false))
    }
}

/// Rewrite content groups, members, locations, and pending publish/file paths inside the move's transaction.
pub fn relocate_groups_in_tx(
    tx: &Transaction<'_>,
    artist_root: &str,
    moves: &[(String, String)],
    source_operation: &str,
) -> Result<usize> {
    if moves.is_empty() || !group_ledger_present(tx)? {
        return Ok(0);
    }
    let root_key = artist_root.replace('\\', "/");
    let now = Utc::now().to_rfc3339();
    let mut touched: Vec<(String, String)> = Vec::new();
    let has_kemono_files_target = column_present(tx, "kemono_files", "target_path");
    let has_publish_jobs_target = column_present(tx, "download_publish_jobs", "target_path");
    let has_publish_jobs_temp =
        has_publish_jobs_target && column_present(tx, "download_publish_jobs", "private_temp_path");

    for (old_raw, new_raw) in moves {
        let (Some(old), Some(new)) = (
            relative_under_root(artist_root, old_raw),
            relative_under_root(artist_root, new_raw),
        ) else {
            continue;
        };
        let old = old.trim_matches('/').to_string();
        let new = new.trim_matches('/').to_string();
        if old.is_empty() || new.is_empty() || old == new {
            continue;
        }
        let old_prefix = format!("{old}/");
        // ASCII '/' (0x2F) + 1 = '0' (0x30): sargable prefix range `[prefix, upper)`.
        let old_prefix_upper = format!("{old}0");
        let new_file_name = new.rsplit('/').next().unwrap_or("");

        let members = query_vec_cached(
            tx,
            "SELECT id, group_id, relative_path, state FROM content_group_members
              WHERE (relative_path = ?1 OR (relative_path >= ?2 AND relative_path < ?3))
                AND group_id IN (SELECT group_id FROM content_groups
                                  WHERE replace(artist_root, char(92), '/') = ?4)
              ORDER BY CASE WHEN state = 'active' THEN 0 ELSE 1 END, id ASC",
            params![old, old_prefix, old_prefix_upper, root_key],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            },
        )?;
        for (member_id, group_id, rel_path, member_state) in members {
            let Some((next_rel, is_exact)) = remap_rel_prefix(&rel_path, &old, &old_prefix, &new)
            else {
                continue;
            };
            let colliding: Option<(i64, String)> = tx
                .prepare_cached(
                    "SELECT id, state FROM content_group_members
                      WHERE group_id = ?1 AND relative_path = ?2 AND id != ?3",
                )?
                .query_row(params![group_id, next_rel, member_id], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })
                .optional()?;
            if let Some((colliding_id, colliding_state)) = colliding {
                if colliding_state != GROUP_STATE_GONE && member_state == GROUP_STATE_GONE {
                    tx.prepare_cached("DELETE FROM content_group_members WHERE id = ?1")?
                        .execute(params![member_id])?;
                    continue;
                }
                tx.prepare_cached("DELETE FROM content_group_members WHERE id = ?1")?
                    .execute(params![colliding_id])?;
            }
            if is_exact {
                tx.prepare_cached(
                    "UPDATE content_group_members SET relative_path = ?2, file_name = ?3
                      WHERE id = ?1",
                )?
                .execute(params![member_id, next_rel, new_file_name])?;
            } else {
                tx.prepare_cached(
                    "UPDATE content_group_members SET relative_path = ?2 WHERE id = ?1",
                )?
                .execute(params![member_id, next_rel])?;
            }
        }

        let groups = query_vec_cached(
            tx,
            "SELECT group_id, artist_root, root_relative, state FROM content_groups
              WHERE (root_relative = ?1 OR (root_relative >= ?2 AND root_relative < ?3))
                AND replace(artist_root, char(92), '/') = ?4
              ORDER BY CASE WHEN state = 'active' THEN 0 ELSE 1 END, id ASC",
            params![old, old_prefix, old_prefix_upper, root_key],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            },
        )?;
        for (group_id, group_artist_root, root_relative, group_state) in groups {
            let Some((next, _)) = remap_rel_prefix(&root_relative, &old, &old_prefix, &new) else {
                continue;
            };
            let colliding: Option<(String, String)> = tx
                .prepare_cached(
                    "SELECT group_id, state FROM content_groups
                      WHERE artist_root = ?1 AND root_relative = ?2 AND group_id != ?3",
                )?
                .query_row(params![group_artist_root, next, group_id], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })
                .optional()?;
            if let Some((colliding_id, colliding_state)) = colliding {
                if colliding_state == GROUP_STATE_GONE {
                    delete_group_rows(tx, &colliding_id)?;
                } else if group_state == GROUP_STATE_GONE {
                    delete_group_rows(tx, &group_id)?;
                    continue;
                }
            }
            tx.prepare_cached(
                "UPDATE content_groups SET root_relative = ?2, updated_at = ?3 WHERE group_id = ?1",
            )?
            .execute(params![group_id, next, now])?;
            touched.push((group_id, next));
        }

        let old_abs = old_raw.replace('\\', "/").trim_end_matches('/').to_string();
        let new_abs = new_raw.replace('\\', "/").trim_end_matches('/').to_string();
        if !old_abs.is_empty() && !new_abs.is_empty() {
            for (enabled, table, col) in [
                (has_kemono_files_target, "kemono_files", "target_path"),
                (
                    has_publish_jobs_target,
                    "download_publish_jobs",
                    "target_path",
                ),
                (
                    has_publish_jobs_temp,
                    "download_publish_jobs",
                    "private_temp_path",
                ),
            ] {
                if enabled {
                    remap_abs_path_column(tx, table, col, &old_abs, &new_abs)?;
                }
            }
        }
    }

    if touched.is_empty() {
        return Ok(0);
    }

    let mut seen = HashSet::new();
    let mut groups_touched = 0;
    for (group_id, relative_path) in touched.iter().rev() {
        if !seen.insert(group_id.as_str()) {
            continue;
        }
        let generation: i64 = tx
            .query_row(
                "SELECT generation FROM content_groups WHERE group_id = ?1",
                params![group_id],
                |row| row.get(0),
            )
            .unwrap_or(0);
        let override_at_target: i64 = tx.query_row(
            "SELECT COUNT(*) FROM content_group_locations
              WHERE group_id = ?1 AND relative_path = ?2 AND manual_override != 0",
            params![group_id, relative_path],
            |row| row.get(0),
        )?;
        if override_at_target > 0 {
            tx.execute(
                "DELETE FROM content_group_locations WHERE group_id = ?1 AND manual_override = 0",
                params![group_id],
            )?;
        } else {
            tx.execute(
                "DELETE FROM content_group_locations
                  WHERE group_id = ?1 AND relative_path = ?2 AND manual_override = 0",
                params![group_id, relative_path],
            )?;
        }
        // Collapse multiple historical automatic rows to the oldest one before rewriting to avoid UNIQUE collisions.
        tx.execute(
            "DELETE FROM content_group_locations
              WHERE group_id = ?1 AND manual_override = 0
                AND rowid NOT IN (
                    SELECT MIN(rowid) FROM content_group_locations
                     WHERE group_id = ?1 AND manual_override = 0)",
            params![group_id],
        )?;
        let changed = tx.execute(
            "UPDATE content_group_locations
                SET relative_path = ?2, generation = ?3, updated_at = ?4
              WHERE group_id = ?1 AND manual_override = 0",
            params![group_id, relative_path, generation, now],
        )?;
        if changed == 0 {
            tx.execute(
                "INSERT INTO content_group_locations
                     (group_id, relative_path, generation, manual_override, source_operation,
                      created_at, updated_at)
                 VALUES (?1, ?2, ?3, 0, ?4, ?5, ?5)
                 ON CONFLICT(group_id, relative_path) DO UPDATE SET
                     generation = excluded.generation,
                     source_operation = excluded.source_operation,
                     updated_at = excluded.updated_at",
                params![group_id, relative_path, generation, source_operation, now],
            )?;
        }
        groups_touched += 1;
    }
    Ok(groups_touched)
}

pub fn mark_group_location_manual(
    conn: &Connection,
    group_id: &str,
    relative_path: &str,
    manual: bool,
    source_operation: &str,
) -> Result<bool> {
    ensure_content_group_schema(conn)?;
    let now = Utc::now().to_rfc3339();
    let flag = i64::from(manual);
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)
        .context("begin group location override")?;
    let existing: Option<(i64, String)> = query_opt(
        &tx,
        "SELECT manual_override, source_operation FROM content_group_locations
              WHERE group_id = ?1 AND relative_path = ?2",
        params![group_id, relative_path],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let changed = match existing {
        Some((cur_manual, cur_source)) => {
            if cur_manual == flag && (source_operation.is_empty() || cur_source == source_operation)
            {
                false
            } else {
                let next_source = if source_operation.is_empty() {
                    cur_source
                } else {
                    source_operation.to_string()
                };
                tx.execute(
                    "UPDATE content_group_locations
                        SET manual_override = ?3, source_operation = ?4, updated_at = ?5
                      WHERE group_id = ?1 AND relative_path = ?2",
                    params![group_id, relative_path, flag, next_source, now],
                )?;
                true
            }
        }
        None if !manual && source_operation.is_empty() => false,
        None => {
            tx.execute(
                "INSERT INTO content_group_locations (
                     group_id, relative_path, generation, manual_override, source_operation,
                     created_at, updated_at)
                 VALUES (?1, ?2, 0, ?3, ?4, ?5, ?5)",
                params![group_id, relative_path, flag, source_operation, now],
            )?;
            true
        }
    };
    tx.commit().context("commit group location override")?;
    Ok(changed)
}

const GROUP_SELECT: &str = "SELECT g.id, g.group_id, g.artist_scope_id, g.root_relative, \
     g.artist_root, g.date, g.precision, g.date_basis, g.date_component_index, g.date_component, \
     g.context_json, g.collection_layers_json, g.parser_version, g.boundary_conflict, \
     g.generation, g.state, g.tombstoned_at, g.created_at, g.updated_at, \
     COALESCE(SUM(CASE WHEN m.state = 'active' THEN 1 ELSE 0 END), 0) AS member_count, \
     COALESCE(SUM(CASE WHEN m.state = 'active' THEN m.file_size ELSE 0 END), 0) AS total_bytes \
     FROM content_groups g LEFT JOIN content_group_members m ON m.group_id = g.group_id";
const GROUP_GROUP_BY: &str = " GROUP BY g.id";
const GROUP_ORDER_BY: &str = " ORDER BY (g.date IS NULL OR g.date = '') ASC, g.date ASC, \
     g.root_relative ASC, g.group_id ASC";

fn map_group_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<StoredContentGroup> {
    let precision: String = row.get(6)?;
    let date: Option<String> = row.get(5)?;
    let conflict: Option<String> = row.get(13)?;
    Ok(StoredContentGroup {
        id: row.get(0)?,
        group_id: row.get(1)?,
        artist_scope_id: row.get(2)?,
        root_relative: row.get(3)?,
        artist_root: row.get(4)?,
        date: date.filter(|v| !v.is_empty()),
        precision: DatePrecision::parse(&precision),
        date_basis: row.get(7)?,
        date_component_index: row.get(8)?,
        date_component: row.get(9)?,
        context_json: row.get(10)?,
        collection_layers_json: row.get(11)?,
        parser_version: row.get(12)?,
        boundary_conflict: conflict.filter(|v| !v.is_empty()),
        generation: row.get(14)?,
        state: row.get(15)?,
        tombstoned_at: row.get(16)?,
        created_at: row.get(17)?,
        updated_at: row.get(18)?,
        member_count: row.get(19)?,
        total_bytes: row.get(20)?,
    })
}
