//! Same-day work <-> content-group pairing (candidate graph & read-only preview).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::pawchive::column_present;
use crate::pawchive_groups::{ContentGroup, DatePrecision};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchBasis {
    Identity,
    StructuredIdentity,
    UniqueTitle,
    AmbiguousTitle,
    SameDayDate,
}

impl MatchBasis {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Identity => "identity",
            Self::StructuredIdentity => "structured_identity",
            Self::UniqueTitle => "unique_title",
            Self::AmbiguousTitle => "ambiguous_title",
            Self::SameDayDate => "same_day_date",
        }
    }

    pub fn is_automatic(self) -> bool {
        matches!(self, Self::Identity | Self::StructuredIdentity)
    }

    pub fn is_content_evidence(self) -> bool {
        matches!(self, Self::Identity | Self::StructuredIdentity)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EdgeState {
    Linked,
    Suggested,
    Conflicted,
    Frozen,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkCandidate {
    pub post_db_id: i64,
    pub post_id: String,
    pub service: String,
    pub creator_id: String,
    pub day: String,
    pub title: Option<String>,
    pub normalized_title: String,
    pub identity_hints: Vec<String>,
    pub has_known_gap: bool,
    pub legacy_scope_accepted: bool,
    pub fully_acquired: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupEvidence {
    pub root_relative: String,
    pub artist_root: String,
    pub date: String,
    pub precision: DatePrecision,
    pub identity_hints: Vec<String>,
    pub normalized_titles: Vec<String>,
    pub boundary_unclear: bool,
    pub unreadable: bool,
}

impl GroupEvidence {
    pub fn from_group(group: &ContentGroup) -> Self {
        Self {
            root_relative: group.root_relative.clone(),
            artist_root: group.artist_root.clone(),
            date: group.date.clone(),
            precision: group.precision,
            identity_hints: Vec::new(),
            normalized_titles: Vec::new(),
            boundary_unclear: group.boundary_conflict.is_some(),
            unreadable: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateEdge {
    pub post_db_id: i64,
    pub root_relative: String,
    pub basis: MatchBasis,
    pub state: EdgeState,
    pub reason: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PairingResult {
    pub edges: Vec<CandidateEdge>,
    pub unpaired_works: Vec<i64>,
    pub unpaired_groups: Vec<String>,
    pub frozen_works: Vec<i64>,
    pub questions: Vec<String>,
    pub verdict_withheld: bool,
}

/// Build and resolve the same-day candidate graph for one artist's full work & group sets.
/// Never pairs by count, order, or elimination; only structured identities auto-link.
pub fn pair_day(
    works: &[WorkCandidate],
    groups: &[GroupEvidence],
    range_incomplete: bool,
) -> PairingResult {
    let mut result = PairingResult::default();
    if works.is_empty() && groups.is_empty() {
        return result;
    }
    if range_incomplete {
        result.verdict_withheld = true;
        result.frozen_works = works.iter().map(|w| w.post_db_id).collect();
        result.unpaired_groups = groups.iter().map(|g| g.root_relative.clone()).collect();
        result.questions = groups
            .iter()
            .map(|g| format!("{}：本地范围尚未完成，暂时无法配对", g.root_relative))
            .collect();
        return result;
    }

    let mut taken: BTreeSet<(i64, String)> = BTreeSet::new();
    let accepted_scope: BTreeSet<i64> = works
        .iter()
        .filter(|w| w.legacy_scope_accepted)
        .map(|w| w.post_db_id)
        .collect();

    let mut support: BTreeMap<(i64, String), BTreeSet<MatchBasis>> = BTreeMap::new();
    for work in works {
        for group in groups {
            let mut bases = BTreeSet::new();
            if has_structured_identity(work, group) {
                bases.insert(MatchBasis::StructuredIdentity);
            }
            if has_matching_title(work, group) {
                bases.insert(MatchBasis::UniqueTitle);
            }
            if same_day(work, group) {
                bases.insert(MatchBasis::SameDayDate);
            }
            if !bases.is_empty() {
                support.insert((work.post_db_id, group.root_relative.clone()), bases);
            }
        }
    }

    let works_by_id: HashMap<i64, &WorkCandidate> =
        works.iter().map(|w| (w.post_db_id, w)).collect();
    let groups_by_root: HashMap<&str, &GroupEvidence> = groups
        .iter()
        .map(|g| (g.root_relative.as_str(), g))
        .collect();
    let mut work_title_counts: HashMap<&str, usize> = HashMap::with_capacity(works.len());
    for work in works {
        if !work.normalized_title.is_empty() {
            *work_title_counts
                .entry(work.normalized_title.as_str())
                .or_insert(0) += 1;
        }
    }
    let mut group_title_counts: HashMap<&str, usize> = HashMap::with_capacity(groups.len());
    for group in groups {
        let mut seen = HashSet::with_capacity(group.normalized_titles.len());
        for title in &group.normalized_titles {
            if !title.is_empty() && seen.insert(title.as_str()) {
                *group_title_counts.entry(title.as_str()).or_insert(0) += 1;
            }
        }
    }
    let ambiguous_keys: Vec<(i64, String)> = support
        .iter()
        .filter(|(_, bases)| bases.contains(&MatchBasis::UniqueTitle))
        .filter(|((post_db_id, root), _)| {
            let work_rivals = works_by_id
                .get(post_db_id)
                .filter(|w| !w.normalized_title.is_empty())
                .and_then(|w| work_title_counts.get(w.normalized_title.as_str()).copied())
                .unwrap_or(0);
            let group_ambiguous = groups_by_root.get(root.as_str()).is_some_and(|g| {
                g.normalized_titles.iter().any(|t| {
                    !t.is_empty() && group_title_counts.get(t.as_str()).copied().unwrap_or(0) > 1
                })
            });
            work_rivals > 1 || group_ambiguous
        })
        .map(|((id, root), _)| (*id, root.clone()))
        .collect();
    for key in ambiguous_keys {
        support
            .entry(key)
            .or_default()
            .insert(MatchBasis::AmbiguousTitle);
    }

    for basis in [
        MatchBasis::Identity,
        MatchBasis::StructuredIdentity,
        MatchBasis::UniqueTitle,
    ] {
        let mut work_degree: HashMap<i64, usize> = HashMap::new();
        let mut group_degree: HashMap<&str, usize> = HashMap::new();
        for ((post_db_id, root), bases) in &support {
            if bases.contains(&basis) {
                *work_degree.entry(*post_db_id).or_insert(0) += 1;
                *group_degree.entry(root.as_str()).or_insert(0) += 1;
            }
        }
        for ((post_db_id, root), bases) in &support {
            if !bases.contains(&basis) || taken.contains(&(*post_db_id, root.clone())) {
                continue;
            }
            if !works_by_id.contains_key(post_db_id) {
                continue;
            }
            let unique = work_degree.get(post_db_id).copied() == Some(1)
                && group_degree.get(root.as_str()).copied() == Some(1);
            let clear = groups_by_root
                .get(root.as_str())
                .is_some_and(|g| !g.boundary_unclear);
            if unique && clear {
                taken.insert((*post_db_id, root.clone()));
                result.edges.push(CandidateEdge {
                    post_db_id: *post_db_id,
                    root_relative: root.clone(),
                    basis,
                    state: if basis.is_automatic() {
                        EdgeState::Linked
                    } else {
                        EdgeState::Suggested
                    },
                    reason: match basis {
                        MatchBasis::Identity => "已有绑定",
                        MatchBasis::StructuredIdentity => "内容里带有来源身份",
                        MatchBasis::UniqueTitle => "同日唯一标题吻合，需确认后才抑制下载",
                        MatchBasis::AmbiguousTitle => "标题重复，无法自动配对",
                        MatchBasis::SameDayDate => "仅同日",
                    }
                    .to_string(),
                });
            } else {
                result.edges.push(CandidateEdge {
                    post_db_id: *post_db_id,
                    root_relative: root.clone(),
                    basis,
                    state: EdgeState::Conflicted,
                    reason: "同一层有多条候选，不做剩余项或数量硬配".to_string(),
                });
            }
        }
    }

    // Weakest level: same artist and same day (never auto-links or overrides known gaps).
    let mut date_work_degree: HashMap<i64, usize> = HashMap::new();
    let mut date_group_degree: HashMap<&str, usize> = HashMap::new();
    let mut stronger_works: HashSet<i64> = HashSet::new();
    let mut stronger_groups: HashSet<&str> = HashSet::new();
    for ((post_db_id, root), bases) in &support {
        if bases.contains(&MatchBasis::SameDayDate) {
            *date_work_degree.entry(*post_db_id).or_insert(0) += 1;
            *date_group_degree.entry(root.as_str()).or_insert(0) += 1;
        }
        if bases.iter().any(|b| *b < MatchBasis::SameDayDate) {
            stronger_works.insert(*post_db_id);
            stronger_groups.insert(root.as_str());
        }
    }
    for ((post_db_id, root), bases) in &support {
        if !bases.contains(&MatchBasis::SameDayDate) {
            continue;
        }
        let (Some(work), Some(group)) = (
            works_by_id.get(post_db_id),
            groups_by_root.get(root.as_str()),
        ) else {
            continue;
        };
        let stronger =
            stronger_works.contains(post_db_id) || stronger_groups.contains(root.as_str());
        if taken.contains(&(*post_db_id, root.clone()))
            || work.has_known_gap
            || stronger
            || group.boundary_unclear
        {
            result.frozen_works.push(*post_db_id);
            result.questions.push(format!(
                "{}：同日有本地内容但缺少身份依据，需用户确认",
                group.root_relative
            ));
            continue;
        }
        let unique = date_work_degree.get(post_db_id).copied() == Some(1)
            && date_group_degree.get(root.as_str()).copied() == Some(1);
        let (state, reason, question) = if unique {
            (
                EdgeState::Suggested,
                "仅同日候选：接受旧库范围后才抑制自动获取",
                format!("{}：同日唯一，仍需确认后才算已有", group.root_relative),
            )
        } else {
            (
                EdgeState::Conflicted,
                "同日多篇或多个内容组，不做顺序/数量分配",
                format!("{}：同日存在多个候选，需用户逐一配对", group.root_relative),
            )
        };
        result.edges.push(CandidateEdge {
            post_db_id: *post_db_id,
            root_relative: root.clone(),
            basis: MatchBasis::SameDayDate,
            state,
            reason: reason.to_string(),
        });
        result.questions.push(question);
    }

    let paired_works: BTreeSet<i64> = result
        .edges
        .iter()
        .filter(|e| e.state != EdgeState::Conflicted)
        .map(|e| e.post_db_id)
        .collect();
    let paired_groups: BTreeSet<&str> = result
        .edges
        .iter()
        .filter(|e| e.state != EdgeState::Conflicted)
        .map(|e| e.root_relative.as_str())
        .collect();
    result.unpaired_works = works
        .iter()
        .map(|w| w.post_db_id)
        .filter(|id| !paired_works.contains(id))
        .collect();
    result.unpaired_groups = groups
        .iter()
        .filter(|g| !paired_groups.contains(g.root_relative.as_str()))
        .map(|g| g.root_relative.clone())
        .collect();
    result.frozen_works.sort_unstable();
    result.frozen_works.dedup();
    result.questions.sort();
    result.questions.dedup();
    result.verdict_withheld = result.edges.iter().any(|e| {
        matches!(
            e.state,
            EdgeState::Conflicted | EdgeState::Suggested | EdgeState::Frozen
        )
    }) || works
        .iter()
        .any(|w| w.has_known_gap && !accepted_scope.contains(&w.post_db_id));
    result
}

fn same_day(work: &WorkCandidate, group: &GroupEvidence) -> bool {
    group.precision == DatePrecision::Day && !work.day.is_empty() && work.day == group.date
}

fn has_structured_identity(work: &WorkCandidate, group: &GroupEvidence) -> bool {
    if work.post_id.is_empty() || work.service.is_empty() {
        return false;
    }
    let post_id = work.post_id.to_ascii_lowercase();
    let service = work.service.to_ascii_lowercase();
    let creator_id = work.creator_id.to_ascii_lowercase();
    group.identity_hints.iter().any(|hint| {
        let lower = hint.to_ascii_lowercase();
        lower.contains(&post_id)
            && lower.contains(&service)
            && (creator_id.is_empty() || lower.contains(&creator_id))
    })
}

fn has_matching_title(work: &WorkCandidate, group: &GroupEvidence) -> bool {
    !work.normalized_title.trim().is_empty()
        && group
            .normalized_titles
            .iter()
            .any(|title| title == &work.normalized_title)
}

/// Build the read-only same-day pairing preview from the ledgers.
pub fn preview_day_pairing(
    conn: &rusqlite::Connection,
    artist_scope_id: Option<&str>,
    day: &str,
    range_incomplete: bool,
) -> anyhow::Result<PairingResult> {
    use anyhow::Context;
    use rusqlite::params;

    let day = day.trim();
    if day.is_empty() {
        anyhow::bail!("a pairing preview needs a day");
    }

    let has_local_date = column_present(conn, "kemono_posts", "published_local_date");
    let raw_stamp_sql = if column_present(conn, "kemono_posts", "published_at") {
        "COALESCE(NULLIF(p.published_at, ''), p.created_at, '')"
    } else {
        "COALESCE(p.created_at, '')"
    };
    let local_date_select = if has_local_date {
        "COALESCE(p.published_local_date, '')"
    } else {
        "''"
    };
    let post_day_expr = if has_local_date {
        format!(
            "COALESCE(NULLIF(substr(p.published_local_date, 1, 10), ''), \
                      NULLIF(substr({raw_stamp_sql}, 1, 10), ''), '')"
        )
    } else {
        format!("COALESCE(NULLIF(substr({raw_stamp_sql}, 1, 10), ''), '')")
    };
    let unbackfilled_day_clause = if has_local_date {
        format!(
            "(COALESCE(p.published_local_date, '') = '' \
              AND abs(julianday(substr({raw_stamp_sql}, 1, 10)) - julianday(?1)) <= 1)"
        )
    } else {
        format!("abs(julianday(substr({raw_stamp_sql}, 1, 10)) - julianday(?1)) <= 1")
    };

    let sql = format!(
        "SELECT p.id, p.post_id, s.service, s.user_id, {raw_stamp_sql}, {local_date_select},
                p.title, p.assessment_state,
                (SELECT d.action FROM pawchive_remote_works w
                  JOIN pawchive_user_decisions d ON d.work_id = w.work_id AND d.revoked_by = ''
                 WHERE w.site_id = s.site_id AND w.service = s.service
                   AND w.creator_id = s.user_id AND w.post_id = p.post_id
                 ORDER BY d.created_at DESC, d.decision_id DESC LIMIT 1)
         FROM kemono_posts p
         JOIN kemono_subscriptions s ON s.id = p.subscription_id
         WHERE ({post_day_expr} = ?1 OR {unbackfilled_day_clause})
           AND (?2 IS NULL OR s.target_dir = ?2
                OR (s.artist_id IS NOT NULL AND printf('artist:%d', s.artist_id) = ?2))
         ORDER BY p.id ASC"
    );
    let works: Vec<WorkCandidate> =
        crate::pawchive::query_vec(conn, &sql, params![day, artist_scope_id], |row| {
            let (service, published, published_local_date): (String, String, String) =
                (row.get(2)?, row.get(4)?, row.get(5)?);
            let effective_day = if !published_local_date.trim().is_empty() {
                published_local_date
                    .trim()
                    .get(..10)
                    .unwrap_or_default()
                    .to_string()
            } else {
                let shifted = crate::pawchive::normalize_post_date(
                    (!published.trim().is_empty()).then_some(published.as_str()),
                    Some(service.as_str()),
                );
                if !shifted.is_empty() {
                    shifted
                } else {
                    published.get(..10).unwrap_or_default().to_string()
                }
            };
            if effective_day != day {
                return Ok(None);
            }
            let title: Option<String> = row.get(6)?;
            let state: String = row.get(7)?;
            let decision_action: Option<String> = row.get(8)?;
            Ok(Some(WorkCandidate {
                post_db_id: row.get(0)?,
                post_id: row.get(1)?,
                service,
                creator_id: row.get(3)?,
                day: effective_day,
                normalized_title: title
                    .as_deref()
                    .map(normalize_title_for_pairing)
                    .unwrap_or_default(),
                title,
                identity_hints: Vec::new(),
                has_known_gap: matches!(
                    state.as_str(),
                    "pending" | "partial" | "unverified" | "external"
                ),
                legacy_scope_accepted: matches!(
                    decision_action.as_deref(),
                    Some("confirm" | "ignore")
                ),
                fully_acquired: matches!(state.as_str(), "verified" | "not_required"),
            }))
        })?
        .into_iter()
        .flatten()
        .collect();

    let groups: Vec<GroupEvidence> =
        crate::pawchive_groups::content_groups_for_day(conn, artist_scope_id.unwrap_or(""), day)
            .context("read content groups for the day")?
            .into_iter()
            .map(|group| GroupEvidence {
                root_relative: group.root_relative,
                artist_root: group.artist_root,
                date: group.date.unwrap_or_default(),
                precision: group.precision,
                identity_hints: Vec::new(),
                normalized_titles: Vec::new(),
                boundary_unclear: group.boundary_conflict.is_some(),
                unreadable: false,
            })
            .collect();

    Ok(pair_day(&works, &groups, range_incomplete))
}

/// Shared title normalization: lowercase, collapse whitespace, strip leading date prefix.
pub fn normalize_title_for_pairing(title: &str) -> String {
    let mut out = String::with_capacity(title.len());
    let mut last_space = true;
    for ch in title.chars() {
        if ch.is_whitespace() {
            if !last_space {
                out.push(' ');
            }
            last_space = true;
            continue;
        }
        last_space = false;
        for lower in ch.to_lowercase() {
            out.push(lower);
        }
    }
    strip_leading_date(out.trim()).trim().to_string()
}

fn strip_leading_date(value: &str) -> String {
    let bytes = value.as_bytes();
    let is_sep = |b: u8| matches!(b, b'-' | b'.' | b'_' | b'/' | b' ');
    let digits_at = |pos: usize, count: usize| {
        bytes.len() >= pos + count && bytes[pos..pos + count].iter().all(u8::is_ascii_digit)
    };
    if !digits_at(0, 4) {
        return value.to_string();
    }
    let mut cursor = 4;
    if !bytes.get(cursor).is_some_and(|&b| is_sep(b)) {
        if digits_at(cursor, 2) {
            cursor += 2;
        }
        if digits_at(cursor, 2) {
            return value[cursor + 2..]
                .trim_start_matches(['-', '.', '_', '/', ' '])
                .to_string();
        }
        return value.to_string();
    }
    let read_part = |pos: usize| -> Option<usize> {
        if digits_at(pos, 2) && bytes.get(pos + 2).is_none_or(|&b| is_sep(b)) {
            Some(2)
        } else if digits_at(pos, 1) {
            Some(1)
        } else {
            None
        }
    };
    while bytes.get(cursor).is_some_and(|&b| is_sep(b)) {
        cursor += 1;
    }
    let Some(month_digits) = read_part(cursor) else {
        return value.to_string();
    };
    cursor += month_digits;
    while bytes.get(cursor).is_some_and(|&b| is_sep(b)) {
        cursor += 1;
    }
    let Some(day_digits) = read_part(cursor) else {
        return value[cursor..].to_string();
    };
    value[cursor + day_digits..]
        .trim_start_matches(['-', '.', '_', '/', ' '])
        .to_string()
}
