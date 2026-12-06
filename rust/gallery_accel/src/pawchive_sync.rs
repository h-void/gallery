//! Subscription post listing, cursor pagination, discovery paging, and sync round orchestration.

use super::*;

/// One post as the panel's drill-down shows it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PawchivePostRow {
    pub id: i64,
    pub post_id: String,
    pub title: Option<String>,
    pub published_at: Option<String>,
    pub day: String,
    pub source_url: String,
    pub state: String,
    pub reason: String,
    pub manifest_version: i64,
    pub required_assets: usize,
    pub proven_assets: usize,
    pub unverified_assets: usize,
    pub missing_assets: usize,
    pub deferred_assets: usize,
    pub observed_state: String,
    pub observed_files: i64,
    /// The status this post carried before completion was derived from evidence.
    pub legacy_status: Option<String>,
    /// Whether this post was settled by the date-based folder coverage rule.
    #[serde(default)]
    pub date_skipped: bool,
    /// The state of the most recent explicit request for this work, if any.
    /// Empty means the user has never asked for it by hand. It is reported
    /// separately from `state`, because "this request finished" and "this work
    /// is downloaded" are different answers.
    #[serde(default)]
    pub last_attempt_state: String,
    #[serde(default)]
    pub has_external_links: bool,
    #[serde(default)]
    pub has_direct_files: bool,
    #[serde(default)]
    pub external_link_count: usize,
    #[serde(default)]
    pub direct_file_count: usize,
}

/// Page of one subscription's posts, with the total the filter matches so a
/// page never changes the denominator the counts are read against.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PawchivePostPage {
    pub posts: Vec<PawchivePostRow>,
    pub total: usize,
    pub next_cursor: Option<i64>,
}

/// Posts of a subscription in ledger order (oldest discovery first), optionally
/// limited to one day.
pub fn list_subscription_posts(
    conn: &Connection,
    subscription_id: i64,
    day: Option<&str>,
    cursor: Option<i64>,
    limit: Option<i64>,
) -> Result<PawchivePostPage> {
    let settings = get_pawchive_settings(conn)?;
    let limit = limit
        .unwrap_or(crate::DEFAULT_ITEM_PAGE_LIMIT)
        .clamp(1, crate::MAX_ITEM_PAGE_LIMIT);
    let day_filter = day.filter(|value| !value.trim().is_empty());

    struct PostPageQueryRow {
        id: i64,
        post_id: String,
        title: Option<String>,
        published_at: Option<String>,
        day: String,
        state: String,
        reason: String,
        manifest_version: i64,
        observed_state: String,
        observed_files: i64,
        legacy_status: Option<String>,
        service: String,
        user_id: String,
        last_attempt_state: String,
        external_links: Option<String>,
    }

    let mut rows: Vec<PostPageQueryRow> = Vec::new();
    {
        let post_day = post_day_sql("p", post_source_date_column(conn));
        let mut stmt = conn.prepare(&format!(
            "SELECT p.id, p.post_id, p.title, p.published_at,
                    {post_day} AS day,
                    p.assessment_state, p.assessment_reason, p.manifest_version,
                    p.observed_state, p.observed_files, p.legacy_status,
                    s.service, s.user_id,
                    COALESCE((SELECT ap.state FROM pawchive_attempt_posts ap
                               JOIN pawchive_attempts a ON a.attempt_id = ap.attempt_id
                               WHERE ap.post_id = p.id
                               ORDER BY a.created_at DESC, a.attempt_id DESC
                               LIMIT 1), '') AS last_attempt_state,
                    p.external_links
             FROM kemono_posts p
             JOIN kemono_subscriptions s ON s.id = p.subscription_id
             WHERE p.subscription_id = ?1
               AND (?2 IS NULL OR {post_day} = ?2)
               AND (?3 IS NULL OR p.id > ?3)
             ORDER BY p.id ASC
             LIMIT ?4"
        ))?;
        let collected = stmt
            .query_map(
                params![subscription_id, day_filter, cursor, limit + 1],
                |row| {
                    Ok(PostPageQueryRow {
                        id: row.get(0)?,
                        post_id: row.get(1)?,
                        title: row.get(2)?,
                        published_at: row.get(3)?,
                        day: row.get(4)?,
                        state: row.get(5)?,
                        reason: row.get(6)?,
                        manifest_version: row.get(7)?,
                        observed_state: row.get(8)?,
                        observed_files: row.get(9)?,
                        legacy_status: row.get(10)?,
                        service: row.get(11)?,
                        user_id: row.get(12)?,
                        last_attempt_state: row.get(13)?,
                        external_links: row.get(14)?,
                    })
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.extend(collected);
    }

    let next_cursor = if rows.len() as i64 > limit {
        rows.pop();
        rows.last().map(|row| row.id)
    } else {
        None
    };

    let page_ids: Vec<i64> = rows.iter().map(|row| row.id).collect();
    let evidence = load_post_evidence_for_ids(conn, &page_ids, &settings)?;
    let by_post: std::collections::HashMap<i64, PostAssessment> = evidence
        .iter()
        .map(|row| (row.post_db_id, derive_assessment(row)))
        .collect();

    let posts = rows
        .into_iter()
        .map(|row| {
            let PostPageQueryRow {
                id,
                post_id,
                title,
                published_at,
                day,
                state,
                reason,
                manifest_version,
                observed_state,
                observed_files,
                legacy_status,
                service,
                user_id,
                last_attempt_state,
                external_links,
            } = row;
            let assessment = by_post.get(&id).cloned().unwrap_or(PostAssessment {
                state: PostState::parse(&state).unwrap_or(PostState::Pending),
                reason: reason.clone(),
                date_skipped: reason == DAY_FOLDER_REASON,
                required_assets: 0,
                proven_assets: 0,
                unverified_assets: 0,
                missing_assets: 0,
                deferred_assets: 0,
                integrity_failed_assets: 0,
                external_pending: false,
            });
            let ext_links: Vec<String> = external_links
                .as_deref()
                .and_then(|json| serde_json::from_str(json).ok())
                .unwrap_or_default();
            let external_link_count = ext_links.len();
            let has_external_links = external_link_count > 0;
            let direct_file_count = assessment.required_assets;
            let has_direct_files = direct_file_count > 0;
            PawchivePostRow {
                id,
                source_url: build_post_url(&service, &user_id, &post_id),
                post_id,
                title,
                published_at,
                day,
                state: assessment.state.as_str().to_string(),
                reason: assessment.reason,
                manifest_version,
                required_assets: assessment.required_assets,
                proven_assets: assessment.proven_assets,
                unverified_assets: assessment.unverified_assets,
                missing_assets: assessment.missing_assets,
                deferred_assets: assessment.deferred_assets,
                observed_state,
                observed_files,
                legacy_status,
                date_skipped: assessment.date_skipped,
                last_attempt_state,
                has_external_links,
                has_direct_files,
                external_link_count,
                direct_file_count,
            }
        })
        .collect();

    let total: i64 = conn.query_row(
        &format!(
            "SELECT COUNT(*) FROM kemono_posts p
             WHERE p.subscription_id = ?1
               AND (?2 IS NULL OR {post_day} = ?2)",
            post_day = post_day_sql("p", post_source_date_column(conn))
        ),
        params![subscription_id, day_filter],
        |row| row.get(0),
    )?;

    Ok(PawchivePostPage {
        posts,
        total: total.max(0) as usize,
        next_cursor,
    })
}

/// What the manual list is narrowed to. The fields intersect: an unset field is
/// not a filter, and an empty one is treated as unset rather than as "matches
/// the empty string".
///
/// This is the whole-review list of §6.11, so the filter is deliberately not the
/// automatic round's policy: no `auto_since`, no completion, no ignore and no
/// confirmation gate is folded in here. A post that was downloaded, ignored and
/// confirmed still has to be listed, because the user is choosing what to fetch
/// explicitly and those states only inform the choice.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PostListFilter {
    /// Exact normalized publication day, `YYYY-MM-DD`.
    #[serde(default)]
    pub day: Option<String>,
    /// Exact assessment state as the evaluator last persisted it (`pending`,
    /// `verified`, …). See [`StablePostRow::state`] for why the filter and the
    /// row read the same column.
    #[serde(default)]
    pub state: Option<String>,
    /// Case-insensitive substring of the title or of the source post id.
    #[serde(default)]
    pub search: Option<String>,
    /// The artist the subscription is bound to.
    #[serde(default)]
    pub artist_id: Option<i64>,
}

/// One row of the complete manual list.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StablePostRow {
    /// `kemono_posts.id`, the stable local key.
    pub id: i64,
    /// The source's post id as text. It is opaque and can exceed the range a
    /// JSON number or a 32-bit key holds, so it never becomes an integer here.
    pub post_id: String,
    pub subscription_id: i64,
    pub artist_id: Option<i64>,
    pub artist_name: Option<String>,
    pub title: Option<String>,
    /// Normalized day, `''` when the source gave no readable date. A row with no
    /// day sorts after every dated row rather than reading as the year zero.
    pub day: String,
    /// Public URL to the post on the source service.
    pub source_url: String,
    /// The state the evaluator last persisted. The list reads the column and the
    /// `state` filter matches the same column, so a row that is shown as
    /// `pending` is exactly the set `state=pending` returns; the alternative —
    /// filtering one value and displaying a freshly derived one — can show a row
    /// the filter did not ask for.
    ///
    /// The asset counts below *are* re-derived from the live evidence through the
    /// evaluator's own predicates, because they need the file joins and the
    /// current type selection; they can therefore be newer than the state.
    pub state: String,
    pub manifest_version: i64,
    pub required_assets: usize,
    pub proven_assets: usize,
    pub missing_assets: usize,
    /// Whether this post was settled by the date-based folder coverage rule.
    #[serde(default)]
    pub date_skipped: bool,
    /// Whether an explicit manual attempt has ever named this work. Recorded
    /// because the panel has to be able to say so; it never removes the row and
    /// never disables fetching it again.
    pub manual_attempt: bool,
    #[serde(default)]
    pub has_external_links: bool,
    #[serde(default)]
    pub has_direct_files: bool,
    #[serde(default)]
    pub external_link_count: usize,
    #[serde(default)]
    pub direct_file_count: usize,
}

/// A page of the complete manual list, with the exact total and the identity of
/// the view it was read from.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StablePostPage {
    pub posts: Vec<StablePostRow>,
    /// The whole filtered set, not the page. Plan §7.1: 总数来自同一快照.
    pub total: usize,
    /// Opaque continuation token, `None` on the last page.
    pub next_cursor: Option<String>,
    /// Digest of the filtered set's identity, computed in the same read as
    /// `total` and the page, so the three describe one consistent view. A caller
    /// refetching without a write sees the same revision; the revision changes
    /// when the set actually changes.
    pub snapshot_revision: String,
    /// The page is not the last one — the filter matched more rows than this
    /// page holds. `total` still counts all of them.
    pub truncated: bool,
}

/// Cursor encoding for [`list_artist_posts_page`].
///
/// `v1` <US> day <US> row id, where `<US>` is the ASCII unit separator
/// (`\u{1f}`), which a `YYYY-MM-DD` day cannot contain. It encodes the *sort
/// key* of the last row of the page — the day, then the id — and not the row id
/// alone, because the walk is ordered by (undated-last, day, id): a bare id
/// cursor would skip or repeat rows as soon as a post is discovered with a date
/// that inserts in the middle of the order.
///
/// The `v1` prefix is what makes the string opaque: callers must not parse it,
/// and a later encoding can be introduced without the old one being mistaken for
/// it. A cursor that does not decode is an error rather than an empty result — a
/// silently ignored cursor would restart the walk forever.
const STABLE_CURSOR_VERSION: &str = "v1";
const STABLE_CURSOR_SEP: char = '\u{1f}';

fn encode_stable_cursor(day: &str, id: i64) -> String {
    format!("{STABLE_CURSOR_VERSION}{STABLE_CURSOR_SEP}{day}{STABLE_CURSOR_SEP}{id}")
}

fn decode_stable_cursor(raw: &str) -> Result<(String, i64)> {
    let body = raw
        .strip_prefix(STABLE_CURSOR_VERSION)
        .and_then(|rest| rest.strip_prefix(STABLE_CURSOR_SEP))
        .ok_or_else(|| anyhow!("unrecognised list cursor"))?;
    let (day, id) = body
        .rsplit_once(STABLE_CURSOR_SEP)
        .ok_or_else(|| anyhow!("unrecognised list cursor"))?;
    let id = id
        .parse::<i64>()
        .map_err(|_| anyhow!("unrecognised list cursor"))?;
    Ok((day.to_string(), id))
}

/// One row of the paginated page, read with SQL `LIMIT`.
struct StablePageRow {
    id: i64,
    subscription_id: i64,
    post_id: String,
    title: Option<String>,
    day: String,
    state: String,
    manifest_version: i64,
    artist_id: Option<i64>,
    artist_name: Option<String>,
    service: String,
    user_id: String,
    external_links: Option<String>,
}

/// Sargable SQL `WHERE` clause builder shared by [`list_filtered_post_ids`] and
/// [`list_artist_posts_page`].
///
/// Emitting clauses only for active filters lets SQLite use indexes on
/// `kemono_posts(subscription_id)`, `kemono_posts(assessment_state, id)`, and
/// `kemono_subscriptions(artist_id)` instead of falling back to full-table
/// scans caused by `(?N IS NULL OR col = ?N)`.
struct PostListWhere {
    clauses: Vec<String>,
    params: Vec<rusqlite::types::Value>,
}

impl PostListWhere {
    fn build(
        subscription_id: Option<i64>,
        filter: &PostListFilter,
        post_day: &str,
        has_external_links: &str,
    ) -> Self {
        let non_empty = |value: Option<&str>| {
            value
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        };
        let day_filter = non_empty(filter.day.as_deref());
        let state_filter = non_empty(filter.state.as_deref());
        let search_filter = non_empty(filter.search.as_deref());

        let mut clauses: Vec<String> = Vec::new();
        let mut params: Vec<rusqlite::types::Value> = Vec::new();

        if let Some(sub_id) = subscription_id {
            params.push(rusqlite::types::Value::Integer(sub_id));
            clauses.push(format!("p.subscription_id = ?{}", params.len()));
        }
        if let Some(day) = day_filter {
            params.push(rusqlite::types::Value::Text(day));
            clauses.push(format!("{post_day} = ?{}", params.len()));
        }
        if let Some(state) = state_filter {
            match state.as_str() {
                "missing" => clauses.push(
                    "p.assessment_state IN ('pending', 'partial', 'unverified', 'unavailable', 'unassessed', 'external')"
                        .to_string(),
                ),
                "completed" => {
                    clauses.push("p.assessment_state IN ('verified', 'confirmed')".to_string())
                }
                "external" => clauses.push(format!(
                    "(p.assessment_state = 'external' OR {has_external_links} = 1)"
                )),
                _ => {
                    params.push(rusqlite::types::Value::Text(state));
                    clauses.push(format!("p.assessment_state = ?{}", params.len()));
                }
            }
        }
        if let Some(search) = search_filter {
            params.push(rusqlite::types::Value::Text(search));
            let idx = params.len();
            clauses.push(format!(
                "(instr(lower(COALESCE(p.title, '')), lower(?{idx})) > 0 \
                  OR instr(lower(p.post_id), lower(?{idx})) > 0 \
                  OR p.id = CAST(?{idx} AS INTEGER))"
            ));
        }
        if let Some(artist_id) = filter.artist_id {
            params.push(rusqlite::types::Value::Integer(artist_id));
            clauses.push(format!("s.artist_id = ?{}", params.len()));
        }

        Self { clauses, params }
    }

    fn where_sql(&self) -> String {
        if self.clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", self.clauses.join(" AND "))
        }
    }
}

/// RAII read savepoint so the aggregate (`total` + `snapshot_revision`) and
/// paginated `SELECT` observe one consistent SQLite WAL snapshot even if a
/// concurrent discovery round commits between them.
struct ReadSavepoint<'a> {
    conn: &'a Connection,
    name: &'static str,
    active: bool,
}

impl<'a> ReadSavepoint<'a> {
    fn begin(conn: &'a Connection, name: &'static str) -> Result<Self> {
        conn.execute_batch(&format!("SAVEPOINT {name}"))?;
        Ok(Self {
            conn,
            name,
            active: true,
        })
    }

    fn finish(mut self) -> Result<()> {
        self.active = false;
        self.conn
            .execute_batch(&format!("RELEASE SAVEPOINT {}", self.name))?;
        Ok(())
    }
}

impl Drop for ReadSavepoint<'_> {
    fn drop(&mut self) {
        if self.active {
            let _ = self
                .conn
                .execute_batch(&format!("RELEASE SAVEPOINT {}", self.name));
        }
    }
}

/// Compute `total` and `snapshot_revision` in a single SQLite aggregate query
/// without sorting or deserializing all matching rows into Rust.
fn query_filtered_set_snapshot(
    conn: &Connection,
    where_clause: &PostListWhere,
    post_day: &str,
) -> Result<(usize, String)> {
    let day_num =
        format!("(ABS(COALESCE(CAST(replace({post_day}, '-', '') AS INTEGER), 0)) % 100000000)");
    let where_sql = where_clause.where_sql();
    let sql = format!(
        "SELECT COUNT(*),
                COALESCE(MIN(p.id), 0),
                COALESCE(MAX(p.id), 0),
                COALESCE(SUM(p.id & 1073741823), 0),
                COALESCE(SUM((p.id >> 30) & 1073741823), 0),
                COALESCE(SUM(p.manifest_version & 65535), 0),
                COALESCE(SUM((p.manifest_version >> 16) & 65535), 0),
                COALESCE(SUM((((p.id & 1048575) * 2654435761) & 1048575) * (p.manifest_version & 65535)), 0),
                COALESCE(SUM({day_num}), 0),
                COALESCE(SUM((((p.id & 1048575) * 2246822519) & 1048575) * ({day_num} & 65535)), 0),
                COALESCE(SUM((((p.id & 1048575) * 3266489917) & 1048575) * (({day_num} >> 16) & 65535)), 0),
                COALESCE(SUM(CASE WHEN {post_day} = '' THEN 1 ELSE 0 END), 0),
                COALESCE(MIN({post_day}), ''),
                COALESCE(MAX({post_day}), ''),
                COALESCE(SUM(length({post_day})), 0)
         FROM kemono_posts p
         JOIN kemono_subscriptions s ON s.id = p.subscription_id
         {where_sql}"
    );
    let mut stmt = conn.prepare(&sql)?;
    type SnapshotDigestRow = (
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        String,
        String,
        i64,
    );
    let (
        count,
        min_id,
        max_id,
        sum_id_lo,
        sum_id_hi,
        sum_mv_lo,
        sum_mv_hi,
        mix_id_mv,
        sum_day,
        mix_id_day_lo,
        mix_id_day_hi,
        undated_count,
        min_day,
        max_day,
        sum_day_len,
    ): SnapshotDigestRow = stmt.query_row(
        rusqlite::params_from_iter(where_clause.params.iter()),
        |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
                row.get(7)?,
                row.get(8)?,
                row.get(9)?,
                row.get(10)?,
                row.get(11)?,
                row.get(12)?,
                row.get(13)?,
                row.get(14)?,
            ))
        },
    )?;

    let mut hasher = blake3::Hasher::new();
    for num in [
        count,
        min_id,
        max_id,
        sum_id_lo,
        sum_id_hi,
        sum_mv_lo,
        sum_mv_hi,
        mix_id_mv,
        sum_day,
        mix_id_day_lo,
        mix_id_day_hi,
        undated_count,
        sum_day_len,
    ] {
        hasher.update(&num.to_le_bytes());
    }
    hasher.update(&(min_day.len() as u64).to_le_bytes());
    hasher.update(min_day.as_bytes());
    hasher.update(&(max_day.len() as u64).to_le_bytes());
    hasher.update(max_day.as_bytes());
    Ok((
        count.max(0) as usize,
        format!("snap_{}", hasher.finalize().to_hex()),
    ))
}

/// The complete manual list: every discovered work in scope, newest order not
/// required, pageable to the end with a stable cursor and an exact total.
///
/// Plan §6.11 / §7.1: 新增跨日期的稳定游标列表和精确总数，分页/虚拟列表可到尾，
/// 无前 N 条永久截断；游标包含排序键和固定 upper bound/snapshot revision，总数来自
/// 同一快照. The list must not be an automatic-policy filter wearing a list's
/// shape — see [`PostListFilter`].
///
/// The ids of every work the filter matches, in the list's own order.
///
/// This is what lets "全选当前筛选" be one request: the panel sends the filter it
/// is displaying instead of the tens of thousands of ids the filter stands for,
/// and the server resolves them while it holds the same view the list did. The
/// ids never travel back to the browser — they go straight into
/// [`record_selection`] — because the point of the filter form is that the
/// selection *is* the filter, not a list of ids the caller could have sent.
///
/// The order is the manual list's (`undated last, day, id`), so a selection taken
/// from a filtered view shares the order of the view it came from.
///
/// `limit` bounds what a single request can freeze. `truncated` says the filter
/// matched more than that, which the caller has to report: a selection that
/// silently holds a prefix of the filter is a request the user cannot verify.
pub fn list_filtered_post_ids(
    conn: &Connection,
    subscription_id: Option<i64>,
    filter: &PostListFilter,
    limit: usize,
) -> Result<(Vec<i64>, bool)> {
    // The day is `post_day_sql`, the same expression the calendar groups by, so
    // a day the panel offers is a day this filter can find. Reading the raw
    // `substr(published_at, 1, 10)` here would disagree on a work whose local
    // day differs from its source stamp's day, and the day would look empty.
    let post_day = post_day_sql("p", post_source_date_column(conn));
    // `有网盘` shows what the row badge shows: see `has_external_links_sql`.
    let has_external_links = has_external_links_sql("p");
    let mut filter_where =
        PostListWhere::build(subscription_id, filter, &post_day, &has_external_links);
    let where_sql = filter_where.where_sql();
    // One past the cap, so the read itself answers whether the filter holds
    // more than the request may freeze.
    filter_where.params.push(rusqlite::types::Value::Integer(
        (limit as i64).saturating_add(1),
    ));
    let limit_idx = filter_where.params.len();
    let mut stmt = conn.prepare(&format!(
        "SELECT p.id
         FROM kemono_posts p
         JOIN kemono_subscriptions s ON s.id = p.subscription_id
         {where_sql}
         ORDER BY CASE WHEN {post_day} = '' THEN 1 ELSE 0 END,
                  {post_day} ASC,
                  p.id ASC
         LIMIT ?{limit_idx}"
    ))?;
    let rows = stmt
        .query_map(
            rusqlite::params_from_iter(filter_where.params.iter()),
            |row| row.get::<_, i64>(0),
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let truncated = rows.len() > limit;
    let mut ids = rows;
    ids.truncate(limit);
    Ok((ids, truncated))
}

/// Read under one SQLite read snapshot (`SAVEPOINT`). `total` and
/// `snapshot_revision` come from a single SQL aggregate query with no full-set
/// sort or Rust row deserialization, and the page itself is fetched with a SQL
/// cursor predicate and `LIMIT (limit + 1)`. Only the page's rows get the
/// heavier per-row evidence read.
///
/// The cursor is a sort key, not an offset and not a bare row id, so a post
/// discovered mid-walk neither repeats a row that was already shown nor skips
/// one that follows: it either sorts before the cursor (behind the walk) or
/// after it (ahead of the walk, where it belongs).
///
/// Sorting is oldest day first, matching [`claimable_posts`] and the id-ordered
/// pagination of [`list_subscription_posts`]; a post with no readable date goes
/// last.
///
/// `limit` is clamped to `1..=200` with a default of 50, as elsewhere.
pub fn list_artist_posts_page(
    conn: &Connection,
    subscription_id: Option<i64>,
    cursor: Option<&str>,
    limit: Option<i64>,
    filter: PostListFilter,
) -> Result<StablePostPage> {
    let settings = get_pawchive_settings(conn)?;
    let limit = limit
        .unwrap_or(crate::DEFAULT_ITEM_PAGE_LIMIT)
        .clamp(1, crate::MAX_ITEM_PAGE_LIMIT);
    let cursor_key = cursor.map(decode_stable_cursor).transpose()?;
    // The row's own day is `post_day_sql`, the same expression the calendar
    // groups by: the day a work is listed under and the day a filter matches
    // have to be one fact, or the list shows a day its own filter cannot find.
    let post_day = post_day_sql("p", post_source_date_column(conn));
    // `有网盘` shows what the row badge shows: see `has_external_links_sql`.
    let has_external_links = has_external_links_sql("p");
    let mut filter_where =
        PostListWhere::build(subscription_id, &filter, &post_day, &has_external_links);

    let savepoint = ReadSavepoint::begin(conn, "pawchive_artist_posts_page")?;
    let (total, snapshot_revision) = query_filtered_set_snapshot(conn, &filter_where, &post_day)?;

    let mut page_rows: Vec<StablePageRow> = Vec::new();
    if total > 0 {
        if let Some((cursor_day, cursor_id)) = cursor_key.as_ref() {
            if cursor_day.is_empty() {
                filter_where
                    .params
                    .push(rusqlite::types::Value::Integer(*cursor_id));
                let id_idx = filter_where.params.len();
                filter_where
                    .clauses
                    .push(format!("({post_day} = '' AND p.id > ?{id_idx})"));
            } else {
                filter_where
                    .params
                    .push(rusqlite::types::Value::Text(cursor_day.clone()));
                let day_idx = filter_where.params.len();
                filter_where
                    .params
                    .push(rusqlite::types::Value::Integer(*cursor_id));
                let id_idx = filter_where.params.len();
                filter_where.clauses.push(format!(
                    "({post_day} = '' OR {post_day} > ?{day_idx} OR ({post_day} = ?{day_idx} AND p.id > ?{id_idx}))"
                ));
            }
        }
        let where_sql = filter_where.where_sql();
        filter_where
            .params
            .push(rusqlite::types::Value::Integer(limit + 1));
        let limit_idx = filter_where.params.len();
        let mut stmt = conn.prepare(&format!(
            "SELECT p.id, p.subscription_id, p.post_id, p.title,
                    {post_day},
                    p.assessment_state, p.manifest_version,
                    s.artist_id, a.name, s.service, s.user_id,
                    p.external_links
             FROM kemono_posts p
             JOIN kemono_subscriptions s ON s.id = p.subscription_id
             LEFT JOIN artists a ON a.id = s.artist_id
             {where_sql}
             ORDER BY CASE WHEN {post_day} = '' THEN 1 ELSE 0 END,
                      {post_day} ASC,
                      p.id ASC
             LIMIT ?{limit_idx}"
        ))?;
        let collected = stmt
            .query_map(
                rusqlite::params_from_iter(filter_where.params.iter()),
                |row| {
                    Ok(StablePageRow {
                        id: row.get(0)?,
                        subscription_id: row.get(1)?,
                        post_id: row.get(2)?,
                        title: row.get(3)?,
                        day: row.get::<_, Option<String>>(4)?.unwrap_or_default(),
                        state: row.get(5)?,
                        manifest_version: row.get(6)?,
                        artist_id: row.get(7)?,
                        artist_name: row.get(8)?,
                        service: row.get(9)?,
                        user_id: row.get(10)?,
                        external_links: row.get(11)?,
                    })
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        page_rows = collected;
    }

    let truncated = page_rows.len() > limit as usize;
    if truncated {
        page_rows.truncate(limit as usize);
    }
    let next_cursor = if truncated {
        page_rows
            .last()
            .map(|row| encode_stable_cursor(&row.day, row.id))
    } else {
        None
    };

    let page_ids: Vec<i64> = page_rows.iter().map(|row| row.id).collect();
    let assessment_by_post: std::collections::HashMap<i64, PostAssessment> =
        load_post_evidence_for_ids(conn, &page_ids, &settings)?
            .iter()
            .map(|row| (row.post_db_id, derive_assessment(row)))
            .collect();
    let mut manual_attempt_posts: std::collections::HashSet<i64> =
        std::collections::HashSet::with_capacity(page_ids.len());
    for chunk in page_ids.chunks(200) {
        let placeholders = vec!["?"; chunk.len()].join(", ");
        let sql = format!(
            "SELECT DISTINCT ap.post_id
             FROM pawchive_attempt_posts ap
             JOIN pawchive_attempts a ON a.attempt_id = ap.attempt_id
             WHERE a.intent = 'manual' AND ap.post_id IN ({placeholders})"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(chunk.iter()), |row| {
            row.get::<_, i64>(0)
        })?;
        for id in rows {
            manual_attempt_posts.insert(id?);
        }
    }

    let mut posts = Vec::with_capacity(page_rows.len());
    for row in &page_rows {
        let assessment = assessment_by_post.get(&row.id);
        let manual_attempt = manual_attempt_posts.contains(&row.id);
        let ext_links: Vec<String> = row
            .external_links
            .as_deref()
            .and_then(|json| serde_json::from_str(json).ok())
            .unwrap_or_default();
        let external_link_count = ext_links.len();
        let has_external_links = external_link_count > 0;
        let direct_file_count = assessment.map_or(0, |value| value.required_assets);
        let has_direct_files = direct_file_count > 0;
        posts.push(StablePostRow {
            id: row.id,
            post_id: row.post_id.clone(),
            subscription_id: row.subscription_id,
            artist_id: row.artist_id,
            artist_name: row.artist_name.clone(),
            title: row.title.clone(),
            day: row.day.clone(),
            source_url: build_post_url(&row.service, &row.user_id, &row.post_id),
            state: row.state.clone(),
            manifest_version: row.manifest_version,
            required_assets: assessment.map_or(0, |value| value.required_assets),
            proven_assets: assessment.map_or(0, |value| value.proven_assets),
            missing_assets: assessment.map_or(0, |value| value.missing_assets),
            date_skipped: assessment.is_some_and(|value| value.date_skipped),
            manual_attempt,
            has_external_links,
            has_direct_files,
            external_link_count,
            direct_file_count,
        });
    }
    savepoint.finish()?;

    Ok(StablePostPage {
        posts,
        total,
        next_cursor,
        snapshot_revision,
        truncated,
    })
}

/// Per-subscription view of the evaluator's results.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SubscriptionSummary {
    pub subscription_id: i64,
    pub enabled: bool,
    pub discovery_complete: bool,
    pub gap_days: usize,
    pub posts: usize,
    pub verified: usize,
    /// Posts settled by a user decision (confirmed or ignored), never an
    /// automatic verification.
    pub confirmed: usize,
    pub ignored: usize,
    pub partial: usize,
    pub pending: usize,
    pub unverified: usize,
    pub unavailable: usize,
    pub external: usize,
    pub not_required: usize,
    pub unresolved: usize,
}

/// Summarise one subscription from the derived state.
pub fn subscription_summary(
    conn: &Connection,
    subscription_id: i64,
) -> Result<SubscriptionSummary> {
    let (enabled, discovery_complete): (i64, i64) = conn.query_row(
        "SELECT enabled, discovery_complete FROM kemono_subscriptions WHERE id = ?1",
        params![subscription_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let mut summary = SubscriptionSummary {
        subscription_id,
        enabled: enabled != 0,
        discovery_complete: discovery_complete != 0,
        gap_days: pending_coverage_day_count(conn, subscription_id)?,
        ..SubscriptionSummary::default()
    };
    let mut stmt = conn.prepare(
        "SELECT assessment_state, COUNT(*) FROM kemono_posts
         WHERE subscription_id = ?1
         GROUP BY assessment_state",
    )?;
    let counts = stmt
        .query_map(params![subscription_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (state, count) in counts {
        let count = count.max(0) as usize;
        summary.posts += count;
        match PostState::parse(&state) {
            Some(PostState::Verified) => summary.verified += count,
            Some(PostState::Confirmed) => summary.confirmed += count,
            Some(PostState::Ignored) => summary.ignored += count,
            Some(PostState::Partial) => summary.partial += count,
            Some(PostState::Pending) => summary.pending += count,
            Some(PostState::Unverified) => summary.unverified += count,
            Some(PostState::Unavailable) => summary.unavailable += count,
            Some(PostState::External) => summary.external += count,
            Some(PostState::NotRequired) => summary.not_required += count,
            // `unassessed` has no decision behind it and no proof ahead of it,
            // so it is counted unresolved until a re-evaluation places it.
            None => summary.unresolved += count,
        }
    }
    summary.unresolved += summary.partial
        + summary.pending
        + summary.unverified
        + summary.unavailable
        + summary.external;
    Ok(summary)
}

/// One observation-only reconciliation pass.
///
/// Reads the library, re-derives every post and saves the results. It claims no
/// post, downloads nothing and never rewrites delivery evidence, so it is safe
/// to run on a live library to answer "what do we actually have?" before any
/// download is authorised.
pub fn run_pawchive_reconcile(
    pool: &Arc<DbPool>,
    trigger: &str,
    only_subscription: Option<i64>,
) -> Result<serde_json::Value> {
    let sync_guard = PawchiveSyncGuard::attach_if_running();
    let result = run_pawchive_reconcile_inner(pool, trigger, only_subscription);
    sync_guard.disarm();
    result
}

fn run_pawchive_reconcile_inner(
    pool: &Arc<DbPool>,
    trigger: &str,
    only_subscription: Option<i64>,
) -> Result<serde_json::Value> {
    let run_id: i64 = {
        let conn = pool.get()?;
        conn.execute(
            "INSERT INTO pawchive_reconcile_runs (trigger, started_at, status)
             VALUES (?1, ?2, 'running')",
            params![trigger, Utc::now().to_rfc3339()],
        )?;
        conn.last_insert_rowid()
    };

    let run_result: Result<serde_json::Value> = (|| {
        // A failed observation round reports itself rather than reading as "the
        // library was checked and nothing was there".
        let (observed, truncated, observation_failed) =
            match observe_post_folders(pool, only_subscription) {
                ObserveRound::Completed {
                    observed,
                    truncated,
                } => (observed, truncated, false),
                ObserveRound::Failed => (0, false, true),
            };

        let (digest, recovered) = {
            let conn = pool.get()?;
            let recovered = reset_stale_download_claims(&conn, 60)?;
            // A delivery that the library has since indexed is linked here, and a
            // file the user moved keeps its identity instead of reading as lost.
            let _ = link_evidence_to_items(&conn);
            let digest = match only_subscription {
                Some(subscription_id) => reassess_subscription_posts(&conn, subscription_id)?,
                None => reassess_all_posts(&conn)?,
            };
            (digest, recovered)
        };

        let summary = serde_json::json!({
            "run_id": run_id,
            "trigger": trigger,
            "observed_folders": observed,
            "observation_truncated": truncated,
            "observation_failed": observation_failed,
            "recovered_claims": recovered,
            "posts": digest.posts,
            "verified": digest.verified,
            "confirmed": digest.confirmed,
            "partial": digest.partial,
            "pending": digest.pending,
            "unverified": digest.unverified,
            "unavailable": digest.unavailable,
            "external": digest.external,
            "not_required": digest.not_required,
            "claimable": digest.claimable(),
        });

        {
            let conn = pool.get()?;
            conn.execute(
                "UPDATE pawchive_reconcile_runs
                 SET finished_at = ?1, status = 'finished', summary = ?2
                 WHERE id = ?3",
                params![Utc::now().to_rfc3339(), summary.to_string(), run_id],
            )?;
            record_pawchive_event(
                &conn,
                "info",
                "reconcile",
                None,
                "",
                &format!(
                    "对账完成：{} 篇作品，{} 篇已核验、{} 篇已确认、{} 篇待核验、{} 篇可下载",
                    digest.posts,
                    digest.verified,
                    digest.confirmed,
                    digest.unverified,
                    digest.claimable()
                ),
                trigger,
            );
        }

        Ok(summary)
    })();
    if let Err(ref err) = run_result {
        if let Ok(conn) = pool.get() {
            let _ = conn.execute(
                "UPDATE pawchive_reconcile_runs
                 SET finished_at = ?1, status = 'failed', summary = ?2
                 WHERE id = ?3 AND status = 'running'",
                params![
                    Utc::now().to_rfc3339(),
                    serde_json::json!({ "error": err.to_string() }).to_string(),
                    run_id
                ],
            );
        }
    }
    run_result
}

/// One paced read from the Pawchive API.
///
/// Every page and detail read goes through here so the spacing and the
/// rate-limit stand-down are applied in one place. A `429` stops the whole
/// round rather than only this request: the next read would be refused for the
/// same reason.
async fn paced_api_get(client: &reqwest::Client, url: &str) -> Result<reqwest::Response> {
    crate::pawchive_throttle::pawchive_throttle().wait().await;
    let resp = client
        .get(url)
        .header(reqwest::header::USER_AGENT, PAWCHIVE_USER_AGENT)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await
        .context("failed to send request to pawchive api")?;
    if resp.status().is_success() {
        crate::pawchive_throttle::pawchive_throttle().note_success();
    } else if resp.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
        let retry_after = resp
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse::<i64>().ok());
        crate::pawchive_throttle::pawchive_throttle().note_rate_limit(retry_after);
    } else if resp.status() == reqwest::StatusCode::FORBIDDEN
        || resp.status() == reqwest::StatusCode::UNAUTHORIZED
    {
        crate::pawchive_throttle::pawchive_throttle().note_access_denied();
    }
    Ok(resp)
}

/// Fetch posts directly from the Pawchive API.
pub async fn fetch_creator_posts_api(
    client: &reqwest::Client,
    service: &str,
    user_id: &str,
    offset: u64,
) -> Result<Vec<PawchivePost>> {
    fetch_creator_posts_api_at(client, PAWCHIVE_API_BASE, service, user_id, offset).await
}

async fn fetch_creator_posts_api_at(
    client: &reqwest::Client,
    base: &str,
    service: &str,
    user_id: &str,
    offset: u64,
) -> Result<Vec<PawchivePost>> {
    let url = format!("{base}/{service}/user/{user_id}?o={offset}");
    let resp = paced_api_get(client, &url).await?;

    if !resp.status().is_success() {
        return Err(anyhow!(
            "pawchive api returned HTTP status {}",
            resp.status()
        ));
    }

    // `reqwest` is built without its `json` feature (see Cargo.toml), so the
    // body is read as text and parsed here instead of via `Response::json`.
    let body = resp
        .text()
        .await
        .context("failed to read posts response body")?;
    let posts: Vec<PawchivePost> =
        serde_json::from_str(&body).context("failed to parse posts json")?;
    Ok(posts)
}

/// Fetch one post's full record.
///
/// The list endpoint is a summary, and the fields it may leave out are the
/// resource fields: a summary that omits `attachments` has not said the post
/// has none. This is the request that answers the question, and its response is
/// read through the same presence-aware `PawchivePost`, so a detail that itself
/// omits a resource field is still recorded as an incomplete observation rather
/// than as an empty work.
pub async fn fetch_post_detail(
    client: &reqwest::Client,
    service: &str,
    user_id: &str,
    post_id: &str,
) -> Result<PawchivePost> {
    fetch_post_detail_at(client, PAWCHIVE_API_BASE, service, user_id, post_id).await
}

pub(super) async fn fetch_post_detail_at(
    client: &reqwest::Client,
    base: &str,
    service: &str,
    user_id: &str,
    post_id: &str,
) -> Result<PawchivePost> {
    let url = format!("{base}/{service}/user/{user_id}/post/{post_id}");
    let resp = paced_api_get(client, &url).await?;
    if !resp.status().is_success() {
        return Err(anyhow!(
            "pawchive api returned HTTP status {}",
            resp.status()
        ));
    }
    let body = resp
        .text()
        .await
        .context("failed to read post detail body")?;
    // The endpoint answers with the post object itself. A one-element array is
    // accepted too, because the summary shape is the same record and a source
    // that wraps it that way is not saying anything different.
    if let Ok(post) = serde_json::from_str::<PawchivePost>(&body) {
        return Ok(post);
    }
    let mut posts: Vec<PawchivePost> =
        serde_json::from_str(&body).context("failed to parse post detail json")?;
    posts
        .pop()
        .ok_or_else(|| anyhow!("pawchive post detail response was an empty list"))
}

/// The works whose detail this round should read, oldest gap first.
///
/// Only a work whose current observation is incomplete is queued: a summary
/// that already listed the whole resource set has been answered, and re-reading
/// it every round would make the detail cost grow with the library instead of
/// with what is still unproven. The order follows the same oldest-first rule as
/// the download queue, so a bounded round makes progress on the oldest works.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostAwaitingDetail {
    pub post_db_id: i64,
    pub subscription_id: i64,
    pub service: String,
    pub user_id: String,
    pub post_id: String,
}

pub(super) fn posts_awaiting_detail(
    conn: &Connection,
    limit: usize,
    only_subscription: Option<i64>,
) -> Result<Vec<PostAwaitingDetail>> {
    let mut stmt = conn.prepare(
        "SELECT p.id, p.subscription_id, s.service, s.user_id, p.post_id
         FROM kemono_posts p
         JOIN kemono_subscriptions s ON s.id = p.subscription_id
         LEFT JOIN pawchive_remote_works w
                ON w.site_id = s.site_id AND w.service = s.service
               AND w.creator_id = s.user_id AND w.post_id = p.post_id
         LEFT JOIN pawchive_work_manifests m
                ON m.work_id = w.work_id AND m.is_current = 1
         WHERE COALESCE(m.completeness, '') IN ('unknown', 'legacy_unknown', '')
           AND (?2 IS NULL OR p.subscription_id = ?2)
         ORDER BY CASE WHEN COALESCE(NULLIF(p.published_at, ''), p.created_at, '') = ''
                       THEN 1 ELSE 0 END,
                  substr(COALESCE(NULLIF(p.published_at, ''), p.created_at, ''), 1, 10) ASC,
                  p.id ASC
         LIMIT ?1",
    )?;
    let rows = stmt
        .query_map(params![limit as i64, only_subscription], |row| {
            Ok(PostAwaitingDetail {
                post_db_id: row.get(0)?,
                subscription_id: row.get(1)?,
                service: row.get(2)?,
                user_id: row.get(3)?,
                post_id: row.get(4)?,
            })
        })?
        // Propagated, not filtered: a dropped row meant that work was never
        // asked about again, so its manifest stayed unproven forever with no
        // failure recorded anywhere.
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Read the detail of the works whose summary left the resource set open.
///
/// Runs after the page walk and before anything is claimed: a work whose
/// manifest is still unproven must not be judged complete on the strength of a
/// summary, and must not be claimed either. A detail that fails is left for the
/// next round — the failed read is an error, not evidence that the work is
/// empty — and the work keeps whatever manifest it already had.
///
/// `only_subscription` narrows the pass to one artist, so a per-artist
/// 检查缺失 round spends its detail budget — and its effect on the ledger —
/// on the artist the user asked about, exactly like the discovery and
/// observation phases around it.
///
/// Offload blocking SQLite work off Tokio's async worker threads so pool waits
/// and `busy_timeout` contention never stall HTTP request handling.
async fn with_pool_blocking<T, F>(pool: &Arc<DbPool>, f: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce(&Connection) -> Result<T> + Send + 'static,
{
    let pool = Arc::clone(pool);
    tokio::task::spawn_blocking(move || {
        let conn = pool.get()?;
        f(&conn)
    })
    .await
    .map_err(|err| anyhow!("pawchive blocking task failed: {err}"))?
}

/// Returns `(read, failed)`.
async fn fetch_pending_post_details(
    pool: &Arc<DbPool>,
    client: &reqwest::Client,
    only_subscription: Option<i64>,
) -> Result<(usize, usize)> {
    let pending = with_pool_blocking(pool, move |conn| {
        posts_awaiting_detail(conn, PAWCHIVE_DETAIL_MAX_POSTS, only_subscription)
    })
    .await?;
    if pending.is_empty() {
        return Ok((0, 0));
    }
    let mut read = 0usize;
    let mut failed = 0usize;
    for PostAwaitingDetail {
        post_db_id,
        subscription_id,
        service,
        user_id,
        post_id,
    } in pending
    {
        // The source is standing this process down: every remaining read would
        // be refused for the same reason, so the queue waits for the next round.
        if crate::pawchive_throttle::pawchive_throttle().rate_limited() {
            break;
        }
        // No database connection is held across the network await: the batch was
        // read above, and the write below checks one out for its own scope.
        match fetch_post_detail(client, &service, &user_id, &post_id).await {
            Ok(post) => {
                // The detail is recorded through the same discovery write as a
                // summary page: it carries the resource fields (or honestly
                // reports that it omitted them), so the observation either
                // becomes the work's complete manifest or is stored beside the
                // current one.
                let recorded = with_pool_blocking(pool, move |conn| {
                    Ok(record_discovered_posts(conn, subscription_id, &[post], None).is_ok())
                })
                .await?;
                if !recorded {
                    failed += 1;
                    continue;
                }
                read += 1;
                let _ = post_db_id;
            }
            Err(err) => {
                let msg = err.to_string();
                // Matched against the exact status line this module builds
                // ("pawchive api returned HTTP status 404 Not Found"), so a
                // network error whose text happens to contain the digits 404
                // cannot be misread as the source's own "not found".
                if msg.contains("HTTP status 404") {
                    let dummy_post = PawchivePost {
                        id: post_id.clone(),
                        user: user_id.clone(),
                        service: service.clone(),
                        title: None,
                        content: None,
                        published: None,
                        added: None,
                        edited: None,
                        file: None,
                        attachments: Vec::new(),
                        attachments_present: false,
                        file_present: false,
                        content_present: false,
                        has_full: Some(false),
                    };
                    // The post left the list: record the observation that
                    // answers the resource question without answering it,
                    // so the queue is freed for the works that still have
                    // a detail to read.
                    //
                    // The dummy reports every resource field as *absent*
                    // (`*_present = false`): a 404 has not said the post
                    // has no attachments, no file and no links, so the
                    // discovery write must keep what the ledger already
                    // holds — files stay required, extracted external
                    // links stay frozen, the manifest fingerprint stays.
                    // With the presence flags true this write used to
                    // retire every known file of the post, wipe its
                    // external links and bump its manifest version — a
                    // transient 404 (this source serves them inside its
                    // 429/403 windows) permanently poisoned the work.
                    // `has_full: Some(false)` still lands the observation
                    // as `partial`, which the detail queue's filter
                    // excludes, so the post does not come back either way.
                    let _ = with_pool_blocking(pool, move |conn| {
                        let _ = record_discovered_posts(conn, subscription_id, &[dummy_post], None);
                        Ok(())
                    })
                    .await;
                }
                failed += 1;
            }
        }
    }
    if read > 0 || failed > 0 {
        with_pool_blocking(pool, move |conn| {
            record_pawchive_event(
                conn,
                "info",
                "detail",
                None,
                "",
                &format!("核对 {read} 篇作品详情"),
                &if failed > 0 {
                    format!("{failed} 篇详情未取到，留待下一轮")
                } else {
                    String::new()
                },
            );
            Ok(())
        })
        .await?;
    }
    Ok((read, failed))
}

/// Outcome of one paged discovery walk.
/// `next_offset` resumes where this walk stopped: the value is only as large
/// as the pages actually read, so a round interrupted by the page budget (a
/// huge backlog) does not restart from offset 0 on the next round. A walk
/// that reached the list tail reports `complete` so the cursor resets.
pub struct DiscoveryOutcome {
    pub posts: Vec<PawchivePost>,
    pub next_offset: u64,
    pub complete: bool,
}

/// One successfully read page, handed to the caller as soon as it arrives.
///
/// Discovery is persisted per page rather than at the end of the walk: a
/// failure on the twentieth page used to discard the nineteen that had already
/// been fetched, and the next round re-read them from the old cursor. The
/// newest page is swept every round and must not move the history cursor, so
/// `cursor_after` is `None` for it.
pub struct DiscoveryPage {
    pub offset: u64,
    pub posts: Vec<PawchivePost>,
    /// The cursor to store once this page is persisted, or `None` when the page
    /// must leave it alone.
    pub cursor_after: Option<u64>,
    /// This page ended the creator's list.
    pub reached_tail: bool,
}

/// Walk the creator's post list from the head, up to the page budget.
///
/// Kept for the manual full sweep and the unit tests: the scheduled round uses
/// `fetch_creator_posts_resumed` so a huge backlog continues where the last
/// round stopped instead of re-walking the head every time.
pub async fn fetch_creator_posts_paged(
    client: &reqwest::Client,
    service: &str,
    user_id: &str,
    max_pages: usize,
) -> Result<Vec<PawchivePost>> {
    Ok(
        fetch_creator_posts_resumed(client, service, user_id, 0, max_pages, &mut |_| Ok(0))
            .await?
            .posts,
    )
}

/// Resume a paged discovery walk from a stored offset cursor.
///
/// `start_offset` is the offset the previous round persisted. Each page is
/// handed to `on_page` the moment it arrives, so the caller persists it and
/// moves the cursor before the next request goes out; a later failure then
/// costs only the pages that were never read. The newest page is always read,
/// so a creator whose history is longer than the budget still reports new work
/// every round, and the pages just before the cursor are re-read as an overlap
/// check because the list shifts between rounds.
///
/// `on_page` returns how many posts of the page were new to the ledger. The
/// head and overlap sweeps use that answer to decide whether the list shifted
/// by more than one page since the last round and keep reading: a page where
/// everything was already known says the sweep has reached posts a previous
/// round saw, while a page that is entirely new says there is more shifting
/// above it.
pub async fn fetch_creator_posts_resumed(
    client: &reqwest::Client,
    service: &str,
    user_id: &str,
    start_offset: u64,
    max_pages: usize,
    on_page: &mut (dyn FnMut(DiscoveryPage) -> Result<usize> + Send),
) -> Result<DiscoveryOutcome> {
    fetch_creator_posts_resumed_at(
        client,
        PAWCHIVE_API_BASE,
        service,
        user_id,
        start_offset,
        max_pages,
        on_page,
    )
    .await
}

/// Non-fatally query `{base}/{service}/user/{user_id}/announcements` and extract
/// any candidate archive passwords posted by the creator.
pub async fn fetch_creator_announcement_passwords_at(
    client: &reqwest::Client,
    base: &str,
    service: &str,
    user_id: &str,
) -> Vec<String> {
    fetch_creator_announcement_passwords_with_throttle(
        client,
        base,
        service,
        user_id,
        crate::pawchive_throttle::pawchive_throttle(),
    )
    .await
}

async fn fetch_creator_announcement_passwords_with_throttle(
    client: &reqwest::Client,
    base: &str,
    service: &str,
    user_id: &str,
    throttle: &crate::pawchive_throttle::PawchiveThrottle,
) -> Vec<String> {
    if throttle.rate_limited() {
        return Vec::new();
    }
    throttle.wait().await;
    if throttle.rate_limited() {
        return Vec::new();
    }
    let url = format!(
        "{}/{}/user/{}/announcements",
        base.trim_end_matches('/'),
        service.trim(),
        user_id.trim()
    );
    let resp = match client
        .get(&url)
        .header(reqwest::header::USER_AGENT, PAWCHIVE_USER_AGENT)
        .header("Accept", "text/css")
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await
    {
        Ok(r) => r,
        Err(_) => return Vec::new(),
    };
    if resp.status().is_success() {
        throttle.note_success();
    } else if resp.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
        let retry_after = resp
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse::<i64>().ok());
        throttle.note_rate_limit(retry_after);
        return Vec::new();
    } else if resp.status() == reqwest::StatusCode::FORBIDDEN
        || resp.status() == reqwest::StatusCode::UNAUTHORIZED
    {
        throttle.note_access_denied();
        return Vec::new();
    } else {
        return Vec::new();
    }
    let text = match resp.text().await {
        Ok(t) => t,
        Err(_) => return Vec::new(),
    };
    let Ok(items) = serde_json::from_str::<Vec<serde_json::Value>>(&text) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    let mut seen = HashSet::new();
    for item in items {
        if let Some(content) = item.get("content").and_then(|v| v.as_str()) {
            for pwd in extract_archive_passwords(content) {
                if seen.insert(pwd.clone()) {
                    found.push(pwd);
                }
            }
        }
    }
    found
}

pub async fn fetch_creator_announcement_passwords(
    client: &reqwest::Client,
    service: &str,
    user_id: &str,
) -> Vec<String> {
    fetch_creator_announcement_passwords_at(client, PAWCHIVE_API_BASE, service, user_id).await
}

pub(super) async fn fetch_creator_posts_resumed_at(
    client: &reqwest::Client,
    base: &str,
    service: &str,
    user_id: &str,
    start_offset: u64,
    max_pages: usize,
    on_page: &mut (dyn FnMut(DiscoveryPage) -> Result<usize> + Send),
) -> Result<DiscoveryOutcome> {
    fetch_creator_posts_resumed_core(
        client,
        base,
        service,
        user_id,
        start_offset,
        max_pages,
        |page| {
            let res = on_page(page);
            async move { res }
        },
    )
    .await
}

async fn fetch_creator_posts_resumed_core<F, Fut>(
    client: &reqwest::Client,
    base: &str,
    service: &str,
    user_id: &str,
    start_offset: u64,
    max_pages: usize,
    mut on_page: F,
) -> Result<DiscoveryOutcome>
where
    F: FnMut(DiscoveryPage) -> Fut,
    Fut: std::future::Future<Output = Result<usize>>,
{
    let start_page = (start_offset / PAWCHIVE_POSTS_PAGE_SIZE) as usize;
    let mut collected: Vec<PawchivePost> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut complete = false;
    let mut pages_read = 0usize;
    let budget = max_pages.max(1);

    let mut absorb = |posts: Vec<PawchivePost>, into: &mut Vec<PawchivePost>| {
        let mut fresh = Vec::new();
        for post in posts {
            if seen.insert(post.id.clone()) {
                fresh.push(post);
            }
        }
        into.extend(fresh.iter().cloned());
        fresh
    };

    // A resumed walk is somewhere in the middle of a long history, and the list
    // is paged by offset rather than by a snapshot, so new posts land at the
    // head while the walk is away. Read the head first, or a creator with more
    // history than the budget would never report anything new until the walk
    // finally reaches the end. These pages never move the cursor: the history
    // walk below owns it.
    if start_page > 0 {
        // Head sweep: read forward from the head while whole pages are new to
        // the ledger. New posts land at the head, so a page that holds even one
        // known post says everything below it was already seen by an earlier
        // round; a page that is entirely new says the list shifted by more
        // than one page, and the posts between this page and the cursor would
        // have been skipped by a single head page. The sweep is bounded so a
        // bulk re-import cannot consume the round, and resumes next round
        // where it stopped being all-new.
        let mut offset = 0u64;
        let mut swept = 0usize;
        loop {
            if crate::pawchive_throttle::pawchive_throttle().rate_limited() {
                break;
            }
            let posts = fetch_creator_posts_api_at(client, base, service, user_id, offset).await?;
            let received = posts.len();
            let fresh = absorb(posts, &mut collected);
            swept += 1;
            let new_to_ledger = on_page(DiscoveryPage {
                offset,
                posts: fresh,
                cursor_after: None,
                reached_tail: false,
            })
            .await?;
            let all_new =
                received == PAWCHIVE_POSTS_PAGE_SIZE as usize && new_to_ledger >= received;
            if !all_new || swept >= PAWCHIVE_DISCOVERY_SWEEP_MAX_PAGES {
                break;
            }
            offset += PAWCHIVE_POSTS_PAGE_SIZE;
        }
    }

    // The pages before the cursor are re-read as an overlap: posts can be
    // removed from the middle of the list between rounds, which pulls the
    // region the cursor points at upwards, so the boundary is not guaranteed
    // to be where the last round left it. The sweep walks backwards only while
    // pages are entirely new to the ledger — the signature of a removal drift
    // — and stops at the first page an earlier round already saw.
    // `start_page == 1` needs no overlap: the head sweep above already read
    // offset 0, and re-requesting it would burn a paced request on a page
    // whose answer is already in.
    if start_page > 1 {
        let mut page = start_page - 1;
        let mut swept = 0usize;
        loop {
            if crate::pawchive_throttle::pawchive_throttle().rate_limited() {
                break;
            }
            let offset = page as u64 * PAWCHIVE_POSTS_PAGE_SIZE;
            let posts = fetch_creator_posts_api_at(client, base, service, user_id, offset).await?;
            let received = posts.len();
            let fresh = absorb(posts, &mut collected);
            swept += 1;
            let new_to_ledger = on_page(DiscoveryPage {
                offset,
                posts: fresh,
                cursor_after: None,
                reached_tail: false,
            })
            .await?;
            let all_new =
                received == PAWCHIVE_POSTS_PAGE_SIZE as usize && new_to_ledger >= received;
            if !all_new || swept >= PAWCHIVE_DISCOVERY_SWEEP_MAX_PAGES || page == 0 {
                break;
            }
            page -= 1;
        }
    }

    for page in start_page..start_page + budget {
        // Stop the walk at a rate-limit answer instead of spending the budget on
        // pages that will all be refused; the cursor stays where the last saved
        // page left it.
        if crate::pawchive_throttle::pawchive_throttle().rate_limited() {
            break;
        }
        let offset = page as u64 * PAWCHIVE_POSTS_PAGE_SIZE;
        let posts = fetch_creator_posts_api_at(client, base, service, user_id, offset).await?;
        let received = posts.len();
        pages_read += 1;
        let fresh = absorb(posts, &mut collected);
        // A short page is the end of the list; anything else means the walk
        // continues from the next offset.
        let reached_tail = received < PAWCHIVE_POSTS_PAGE_SIZE as usize;
        let cursor_after = if reached_tail {
            0
        } else {
            offset + PAWCHIVE_POSTS_PAGE_SIZE
        };
        on_page(DiscoveryPage {
            offset,
            posts: fresh,
            cursor_after: Some(cursor_after),
            reached_tail,
        })
        .await?;
        if reached_tail {
            complete = true;
            break;
        }
    }
    let next_offset = if complete {
        0
    } else {
        (start_page + pages_read) as u64 * PAWCHIVE_POSTS_PAGE_SIZE
    };
    Ok(DiscoveryOutcome {
        posts: collected,
        next_offset,
        complete,
    })
}

/// Run a complete Pawchive discovery and download sync cycle.
///
/// Takes the pool rather than a connection: every database phase checks out a
/// connection for its own scope so none is held across the network awaits.
///
/// `only_subscription` narrows the round to one subscription, for the per-artist
/// 检查缺失 button. The unbound case (`None`) is the whole-library round every
/// other caller runs.
const AUTO_NETDISK_BASELINE_KEY: &str = "pawchive_auto_netdisk_baseline_v1";

pub(super) fn auto_netdisk_baseline(conn: &Connection) -> Result<i64> {
    conn.execute(
        "INSERT OR IGNORE INTO app_settings(key, value, updated_at)
         VALUES (?1, (SELECT COALESCE(MAX(id), 0) FROM kemono_posts), strftime('%s','now'))",
        [AUTO_NETDISK_BASELINE_KEY],
    )?;
    Ok(conn.query_row(
        "SELECT CAST(value AS INTEGER) FROM app_settings WHERE key = ?1",
        [AUTO_NETDISK_BASELINE_KEY],
        |row| row.get(0),
    )?)
}

pub(super) fn dispatch_subscription_netdisk(
    conn: &Connection,
    roots: &MediaRoots,
    baseline: i64,
) -> Result<usize> {
    use crate::netdisk::{
        bridge_move_is_isolated, create_bridge_task, default_bridge_identity,
        latest_bridge_session, load_bridge_task, load_netdisk_settings, netdisk_is_disconnected,
        resolve_netdisk_staging_directory, submit_bridge_task,
    };

    let settings = load_netdisk_settings(conn)?;
    if !settings.enabled || !settings.bridge_configured || netdisk_is_disconnected(conn)? {
        return Ok(0);
    }
    let bridge_id = default_bridge_identity();
    let Some(session_id) = latest_bridge_session(conn, bridge_id)? else {
        return Ok(0);
    };
    if settings.auto_start && !bridge_move_is_isolated(conn, bridge_id)? {
        return Ok(0);
    }
    let staging_dir = if settings.staging_dir.trim().is_empty() {
        resolve_netdisk_staging_directory(roots)
            .map(|path| path.to_string_lossy().to_string())
            .unwrap_or_default()
    } else {
        settings.staging_dir.clone()
    };
    let has_external_links = has_external_links_sql("p");
    // The day the `since_date` gate compares is the service-aware local day —
    // the same `post_day_sql` expression discovery, coverage and the claim
    // gate use. The raw `substr(published_at,1,10)` stamp left here admitted a
    // post to discovery (local day) while dispatch rejected it (raw day), so a
    // boundary-hour post was downloaded on every round and its netdisk task
    // was never created.
    let post_day = post_day_sql("p", post_source_date_column(conn));
    // `None` when auto-start may submit: a registered task at the current
    // version stays a candidate so a failed submit is retried. With auto-start
    // off, a registered current-version task is waiting for the user and must
    // stop occupying the window — otherwise the first 32 registrations starve
    // every post behind them.
    let registered_current_filter = if settings.auto_start {
        None
    } else {
        Some(1_i64)
    };
    let posts: Vec<(i64, i64, Option<String>, String)> = {
        let mut stmt = conn.prepare(&format!(
            "SELECT p.id, p.manifest_version,
                    (SELECT t.task_id FROM netdisk_bridge_tasks t WHERE t.post_id=p.id
                     ORDER BY t.created_at DESC, t.rowid DESC LIMIT 1),
                    p.post_id
             FROM kemono_posts p JOIN kemono_subscriptions s ON s.id = p.subscription_id
             WHERE p.id > ?1 AND s.enabled=1 AND s.mode='auto'
               AND (s.since_date IS NULL OR s.since_date=''
                    OR {post_day}>=s.since_date)
               AND {has_external_links} = 1
               AND NOT EXISTS (
                   SELECT 1 FROM netdisk_bridge_tasks t WHERE t.post_id=p.id
                     AND t.state != 'issued'
               )
               AND (?2 IS NULL OR NOT EXISTS (
                   SELECT 1 FROM netdisk_bridge_tasks t2 WHERE t2.post_id=p.id
                     AND t2.state = 'issued' AND t2.manifest_version = p.manifest_version
               ))
             ORDER BY p.id LIMIT 32",
        ))?;
        let rows = stmt
            .query_map(params![baseline, registered_current_filter], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get::<_, String>(3)?,
                ))
            })?
            .collect::<rusqlite::Result<_>>()?;
        rows
    };
    let mut created = 0;
    for (post_id, manifest_version, existing_task, source_post_id) in posts {
        let task = if let Some(task_id) = existing_task {
            let Some(task) = load_bridge_task(conn, &task_id)? else {
                continue;
            };
            if task.state != crate::netdisk::BRIDGE_TASK_REGISTERED {
                continue;
            }
            if task.manifest_version != manifest_version {
                // The work's manifest moved on while the task sat registered.
                // Nothing has been delivered under the old freeze — the task
                // never left `issued` — so it is re-frozen to the current
                // version and links instead of being left behind: the old
                // predicate excluded the post entirely here, and the updated
                // netdisk links were never dispatched.
                let raw_links: Option<String> = conn
                    .query_row(
                        "SELECT external_links FROM kemono_posts WHERE id = ?1",
                        [post_id],
                        |row| row.get(0),
                    )
                    .optional()?
                    .flatten();
                let current_links: Vec<String> = raw_links
                    .as_deref()
                    .and_then(|json| serde_json::from_str(json).ok())
                    .unwrap_or_default();
                if current_links.is_empty() {
                    continue;
                }
                // The freeze is only correct while the task is still `issued`:
                // a submit that commits between the read above and this write
                // has already handed the old link set to the bridge, and
                // rewriting links or the version under the queued command
                // would desync the version-bound receipts. Losing the race
                // skips the post this round; the task's own lifecycle owns
                // the delivery.
                //
                // The archive password is re-derived from the current content
                // the way creation derives it — the manifest moved because the
                // post changed, and a password that only exists in the old
                // body would fail the new archive. When the new content no
                // longer names one, the old password is kept (the link may be
                // unchanged).
                let derived_password: Option<String> = conn
                    .query_row(
                        "SELECT content FROM kemono_posts WHERE id = ?1",
                        [post_id],
                        |row| row.get::<_, Option<String>>(0),
                    )
                    .optional()?
                    .flatten()
                    .and_then(|content| {
                        crate::pawchive::extract_archive_passwords(&content)
                            .into_iter()
                            .next()
                    });
                let refrozen = conn.execute(
                    "UPDATE netdisk_bridge_tasks
                     SET manifest_version = ?1, links = ?2,
                         password = COALESCE(?3, password), updated_at = ?4
                     WHERE task_id = ?5 AND state = ?6",
                    params![
                        manifest_version,
                        serde_json::to_string(&current_links)?,
                        derived_password,
                        Utc::now().timestamp(),
                        task.task_id,
                        crate::netdisk::BRIDGE_TASK_REGISTERED
                    ],
                )?;
                if refrozen == 0 {
                    continue;
                }
                let Some(refrozen) = load_bridge_task(conn, &task_id)? else {
                    continue;
                };
                refrozen
            } else {
                task
            }
        } else {
            match create_bridge_task(conn, bridge_id, &session_id, post_id, &[], None) {
                Ok(task) => {
                    created += 1;
                    task
                }
                Err(_) => {
                    record_pawchive_event(
                        conn,
                        "warn",
                        "netdisk",
                        None,
                        "",
                        "网盘任务登记失败",
                        &source_post_id,
                    );
                    continue;
                }
            }
        };
        if settings.auto_start && submit_bridge_task(conn, &task, &staging_dir).is_err() {
            record_pawchive_event(
                conn,
                "warn",
                "netdisk",
                None,
                "",
                "网盘任务待开始",
                &source_post_id,
            );
        }
    }
    if created > 0 {
        record_pawchive_event(
            conn,
            "info",
            "netdisk",
            None,
            "",
            &format!("新建 {created} 个网盘任务"),
            "scheduled",
        );
    }
    Ok(created)
}

pub async fn run_pawchive_sync(
    pool: Arc<DbPool>,
    roots: MediaRoots,
    trigger: SyncTrigger,
    only_subscription: Option<i64>,
) -> Result<serde_json::Value> {
    let sync_guard = PawchiveSyncGuard::attach_if_running();
    let result = run_pawchive_sync_inner(pool, roots, trigger, only_subscription).await;
    sync_guard.disarm();
    result
}

async fn run_pawchive_sync_inner(
    pool: Arc<DbPool>,
    roots: MediaRoots,
    trigger: SyncTrigger,
    only_subscription: Option<i64>,
) -> Result<serde_json::Value> {
    let (settings, subscriptions) = with_pool_blocking(&pool, |conn| {
        Ok((get_pawchive_settings(conn)?, list_subscriptions(conn)?))
    })
    .await?;
    // The master switch stops new claims: with it off a sync creates no
    // discovery request, no download task and no ingest. Already-downloading
    // files are left to finish on their own.
    if !settings.enabled {
        with_pool_blocking(&pool, move |conn| {
            record_pawchive_event(
                conn,
                "warn",
                "round",
                None,
                "",
                "未执行：订阅下载总开关未开启",
                trigger.as_str(),
            );
            Ok(())
        })
        .await?;
        return Ok(serde_json::json!({
            "enabled": false,
            "trigger": trigger.as_str(),
            "synced_subscriptions": 0,
            "discovered_posts": 0,
            "downloaded_files": 0,
            "missing_days": 0,
        }));
    }
    let netdisk_baseline =
        if settings.auto_netdisk && trigger.downloads() && only_subscription.is_none() {
            Some(with_pool_blocking(&pool, auto_netdisk_baseline).await?)
        } else {
            None
        };
    let client = pawchive_http_client()?;

    let mut synced_subs = 0;
    let mut discovered_posts = 0;
    let mut downloaded_files = 0;
    // The gap as the round found it, before anything was fetched. The figure the
    // round reports at the end is recomputed from the final state.
    let mut missing_days_before = 0;
    // A discovery failure is not a zero gap: the panel has to be able to tell
    // "nothing is missing" from "nothing was checked".
    let mut discovery_failures = 0;
    let mut discovery_incomplete = false;

    // A manual round and a check both cover every subscription: `enabled` gates
    // the automatic rounds, and a check is diagnostics the user asked for, so
    // silently skipping a disabled subscription would look like a dead button.
    // A scheduled round also honours the subscription's mode: a manual
    // subscription is still walkable by the operator, but the interval must not
    // treat it as one of its own.
    let covers_all = matches!(trigger, SyncTrigger::Manual | SyncTrigger::Check);
    let in_round = |sub: &&SubscriptionRecord| {
        only_subscription.is_none_or(|id| sub.id == id)
            && (covers_all || (sub.enabled && sub.mode.is_auto()))
    };
    for sub in subscriptions.iter().filter(in_round) {
        // A rate-limit answer covers every subscription, not just the one that
        // provoked it: walking the rest would only extend the stand-down.
        if crate::pawchive_throttle::pawchive_throttle().rate_limited() {
            break;
        }
        // Every round resumes the history walk from the stored cursor and reads
        // the newest page on top of it. A manual round used to restart from
        // offset 0, so a creator whose history exceeds the page budget could
        // never finish a sweep by pressing the button: it re-read the same head
        // pages and the cursor never moved. Reading the head first is what keeps
        // new posts visible while the walk is still in the back catalogue.
        let start_offset = sub.discovery_offset.max(0) as u64;
        let artist_name = sub.artist_name.clone().unwrap_or_default();
        let since_date = sub.since_date.clone();
        let sub_id = sub.id;
        let page_posts_ctr = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let pages_saved_ctr = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        // Each page is recorded, and the cursor moved, as soon as it arrives.
        // Collecting the whole walk first meant a failure on the last page
        // discarded every page already fetched and the next round started from
        // the old cursor again. The closure answers how many posts of the page
        // were new to the ledger, which is what the head and overlap sweeps
        // read to tell "the list shifted" from "a page a earlier round saw".
        let page_pool = Arc::clone(&pool);
        let page_posts_ref = Arc::clone(&page_posts_ctr);
        let pages_saved_ref = Arc::clone(&pages_saved_ctr);
        let posts_res = fetch_creator_posts_resumed_core(
            &client,
            PAWCHIVE_API_BASE,
            &sub.service,
            &sub.user_id,
            start_offset,
            PAWCHIVE_DISCOVERY_MAX_PAGES,
            move |page: DiscoveryPage| {
                let page_pool = Arc::clone(&page_pool);
                let since_date = since_date.clone();
                let page_posts_ref = Arc::clone(&page_posts_ref);
                let pages_saved_ref = Arc::clone(&pages_saved_ref);
                async move {
                    let new_posts = with_pool_blocking(&page_pool, move |conn| {
                        let new_posts = record_discovered_posts(
                            conn,
                            sub_id,
                            &page.posts,
                            since_date.as_deref(),
                        )?;
                        if let Some(next) = page.cursor_after {
                            conn.execute(
                                "UPDATE kemono_subscriptions
                                 SET discovery_offset = ?1, discovery_complete = ?2, updated_at = ?3
                                 WHERE id = ?4",
                                params![
                                    next as i64,
                                    page.reached_tail as i64,
                                    Utc::now().to_rfc3339(),
                                    sub_id
                                ],
                            )?;
                        }
                        Ok(new_posts)
                    })
                    .await?;
                    page_posts_ref.fetch_add(new_posts, std::sync::atomic::Ordering::Relaxed);
                    pages_saved_ref.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    Ok(new_posts)
                }
            },
        )
        .await;
        let page_posts = page_posts_ctr.load(std::sync::atomic::Ordering::Relaxed);
        let pages_saved = pages_saved_ctr.load(std::sync::atomic::Ordering::Relaxed);
        let announcement_pwds = if posts_res.is_ok()
            && !crate::pawchive_throttle::pawchive_throttle().rate_limited()
            && sub.artist_id.unwrap_or(0) > 0
        {
            fetch_creator_announcement_passwords(&client, &sub.service, &sub.user_id).await
        } else {
            Vec::new()
        };
        let sub_artist_id = sub.artist_id;
        let sub_discovery_complete = sub.discovery_complete;
        let settings_for_sub = settings.clone();
        let posts_summary = posts_res.map(|outcome| (outcome.next_offset, outcome.complete));
        let rate_limited_now = crate::pawchive_throttle::pawchive_throttle().rate_limited();
        let (
            sub_synced,
            sub_discovered,
            sub_missing_before,
            sub_failed,
            sub_incomplete,
        ) = with_pool_blocking(&pool, move |conn| {
            if let Some(aid) = sub_artist_id.filter(|&id| id > 0) {
                for pwd in &announcement_pwds {
                    crate::archive_ops::seed_artist_archive_password(conn, aid, pwd);
                }
            }
            match posts_summary {
                Ok((next_offset, complete)) => {
                    // The throttle stood the process down before this walk read a
                    // single page (a manual attempt shares it and can trip it
                    // between rounds of this loop). The subscription is exactly as
                    // the last round left it, so the terminal write below — which
                    // would flip `discovery_complete` back off and clear
                    // `last_error` on a walk that read nothing — must not run, and
                    // this is not one of the round's synced subscriptions either.
                    if pages_saved == 0 && next_offset == start_offset && rate_limited_now {
                        return Ok((0, 0, 0, 0, !sub_discovery_complete));
                    }
                    let count = page_posts;
                    // Re-derive every post of the subscription: a round can add an
                    // attachment to a post that was already settled, and only the
                    // evaluator may decide what that means for its state.
                    let _ = reassess_subscription(conn, sub_id, &settings_for_sub);
                    // Coverage is recomputed from the ledger (not incremented): the
                    // same call also persists the durable per-day rows, so the next
                    // `list_subscriptions` already carries fresh diagnostics.
                    let _ = refresh_subscription_coverage(conn, sub_id);
                    let now = Utc::now().to_rfc3339();
                    let _ = conn.execute(
                        "UPDATE kemono_subscriptions
                         SET discovery_offset = ?1, last_discovery_at = ?2,
                             discovery_complete = ?3, last_error = NULL, updated_at = ?2
                         WHERE id = ?4",
                        params![next_offset as i64, now, complete as i64, sub_id],
                    );
                    // The count comes from its own aggregate: `pending_coverage_days`
                    // is windowed at 90 days and would report exactly 90 for any
                    // larger backlog. The list is still used for which days to
                    // quote, where only the newest few matter.
                    let pending_count = pending_coverage_day_count(conn, sub_id).unwrap_or(0);
                    let pending = pending_coverage_days(conn, sub_id).unwrap_or_default();
                    record_pawchive_event(
                        conn,
                        "info",
                        "discover",
                        Some(sub_id),
                        &artist_name,
                        &format!("发现 {} 个帖子，{} 天待补", count, pending_count),
                        &coverage_gap_summary(&pending),
                    );
                    Ok((1, page_posts, pending_count, 0, !complete))
                }
                Err(e) => {
                    let err_str = e.to_string();
                    // The gap as this round found it counts for a failed
                    // subscription too: without it the round-end comparison reads
                    // days that were never measured as days the round "closed".
                    let pending_count = pending_coverage_day_count(conn, sub_id).unwrap_or(0);
                    let now = Utc::now().to_rfc3339();
                    let _ = conn.execute(
                        "UPDATE kemono_subscriptions SET last_error = ?1, updated_at = ?2 WHERE id = ?3",
                        params![err_str, now, sub_id],
                    );
                    record_pawchive_event(
                        conn,
                        "error",
                        "discover",
                        Some(sub_id),
                        &artist_name,
                        "检查失败",
                        &format!("{err_str}（已保存 {pages_saved} 页，{page_posts} 个帖子）"),
                    );
                    Ok((0, page_posts, pending_count, 1, false))
                }
            }
        })
        .await?;
        synced_subs += sub_synced;
        discovered_posts += sub_discovered;
        missing_days_before += sub_missing_before;
        discovery_failures += sub_failed;
        discovery_incomplete |= sub_incomplete;
    }

    // A round killed mid-file leaves rows written as `downloading` that no
    // later round would ever pick up again, because the queue only claims
    // `pending` and `failed`. Recover them before claiming anything.
    {
        let roots_for_reconcile = roots.clone();
        with_pool_blocking(&pool, move |conn| {
            let recovered = reset_stale_download_claims(conn, 60)?;
            // A publish whose ledger write never landed is restored from the publish
            // ledger instead of being fetched again.
            let restored = reconcile_published_files(conn, &roots_for_reconcile).unwrap_or(0);
            if recovered > 0 || restored > 0 {
                let _ = reassess_all_posts(conn);
                record_pawchive_event(
                    conn,
                    "warn",
                    "round",
                    None,
                    "",
                    &format!(
                        "{recovered} 个中断的下载已重新排队，{restored} 个已发布文件已按账本恢复"
                    ),
                    trigger.as_str(),
                );
            }
            Ok(())
        })
        .await?;
    }

    // The summary pages answered "which posts exist"; they are allowed to omit
    // the resource fields, which is exactly what a manifest needs. Read the
    // details of the works whose summary left that open before anything is
    // judged: a work is not empty because a summary did not mention its files,
    // and it must not be claimed on the strength of a summary either. The pass
    // records its own event; a failure here is not fatal to the round, and the
    // works it could not read stay unproven instead of being read as empty.
    if let Err(error) = fetch_pending_post_details(&pool, &client, only_subscription).await {
        let error_msg = error.to_string();
        with_pool_blocking(&pool, move |conn| {
            record_pawchive_event(
                conn,
                "warn",
                "detail",
                None,
                "",
                "作品详情核对未完成",
                &error_msg,
            );
            Ok(())
        })
        .await?;
    }

    // Before any fetching: read the folders of the posts that still need
    // something. Runs for every trigger, so a check reports reality instead of
    // the queue. The finding is a candidate, not a verdict — the evaluator
    // turns it into 待核验 rather than into a download.
    let observe_outcome = {
        let observe_pool = Arc::clone(&pool);
        tokio::task::spawn_blocking(move || observe_post_folders(&observe_pool, only_subscription))
            .await
            .map_err(|err| anyhow!("pawchive folder observation task failed: {err}"))?
    };
    let (observed, observation_truncated) = match observe_outcome {
        ObserveRound::Completed {
            observed,
            truncated,
        } => (observed, truncated),
        ObserveRound::Failed => {
            with_pool_blocking(&pool, |conn| {
                record_pawchive_event(
                    conn,
                    "warn",
                    "round",
                    None,
                    "",
                    "作品目录核对未完成",
                    "本轮未能读取本地目录，不据此判定缺失",
                );
                Ok(())
            })
            .await?;
            // Reporting zero here would say the folders were checked and empty.
            // They were not checked, and the queue must not read that as a gap.
            (0, false)
        }
    };
    if observed > 0 || observation_truncated {
        with_pool_blocking(&pool, move |conn| {
            record_pawchive_event(
                conn,
                "info",
                "round",
                None,
                "",
                &format!("已核对 {observed} 篇作品的本地目录"),
                trigger.as_str(),
            );
            if observation_truncated {
                record_pawchive_event(
                    conn,
                    "warn",
                    "round",
                    None,
                    "",
                    &format!("本轮只核对了前 {PAWCHIVE_OBSERVE_MAX_POSTS} 篇，其余留待下一轮"),
                    trigger.as_str(),
                );
            }
            Ok(())
        })
        .await?;
    }

    // Drain every post the evaluator still considers claimable. This used to
    // stop at 10 per round, which for a few hundred posts meant the backlog
    // needed dozens of rounds (at the six hour interval, about a week) and every
    // day still queued read as missing in the meantime — the panel was
    // reporting the queue, not the library.
    //
    // `assessment_state` replaces `status = 'done'` as the queue's filter: a
    // post is claimed because the evaluator found something missing that it may
    // fetch, not because a column says it is unfinished.
    //
    // The order is the gap's own date, oldest first, so a round that cannot
    // finish the backlog still closes the days the panel has been reporting as
    // missing the longest instead of whichever post happens to have the lowest
    // row id. A post whose date could not be read sorts after every dated one
    // rather than ahead of them, and the id keeps the order total so two rounds
    // walk the queue the same way.
    //
    // Across subscriptions the order is a rotation rather than one global date
    // line: a creator with a large backlog used to own every slot until it was
    // chewed through, so the other creators' gaps never closed. One post per
    // subscription per turn keeps the global oldest-first rule *inside* each
    // subscription and gives the others their slot.
    // Read by the truncation warning below; stays zero for a check-only round,
    // which claims nothing and so cannot leave anything behind.
    let (rows, outstanding_posts): (Vec<(i64, String)>, usize) = if trigger.downloads() {
        with_pool_blocking(&pool, move |conn| {
            // A scheduled round only claims subscriptions in `auto` mode: `manual`
            // means the user takes works from the list themselves, and the round
            // must not decide for them. The two operator triggers still cover
            // everything, because pressing 同步 or 检查 is the user asking for every
            // subscription once — per plan section 6.11 the mode constrains
            // automatic claiming, not the button the operator just pressed.
            let auto_only = matches!(trigger, SyncTrigger::Scheduled);
            // A per-artist round is a 检查缺失: it walks one subscription's history
            // and recomputes coverage, and it must not start downloading on a
            // button that says otherwise. Scoping the claim phase separately would
            // also need a scoped admission count, which is the shape a check does
            // not have.
            let queue = if only_subscription.is_some() {
                RoundQueue {
                    posts: Vec::new(),
                    outstanding: 0,
                }
            } else {
                schedule_round_order(conn, auto_only)?
            };
            let outstanding = queue.outstanding;
            // The target directory is the subscription's own column; taking it from
            // the same rows the scheduler returned would mean a second copy of the
            // admission predicate that could drift from the first.
            let mut directories: std::collections::HashMap<i64, String> =
                std::collections::HashMap::new();
            let mut stmt = conn.prepare("SELECT id, target_dir FROM kemono_subscriptions")?;
            let pairs = stmt
                .query_map([], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                })?
                .collect::<rusqlite::Result<Vec<(i64, String)>>>()?;
            for (id, target) in pairs {
                directories.insert(id, target);
            }
            let rows = queue
                .posts
                .into_iter()
                .map(|scheduled| {
                    let target = directories
                        .get(&scheduled.subscription_id)
                        .cloned()
                        .unwrap_or_default();
                    (scheduled.post_id, target)
                })
                .collect();
            Ok((rows, outstanding))
        })
        .await?
    } else {
        (Vec::new(), 0)
    };

    // A queue that was cut is reported, not silently short. Without this the
    // operator sees a round that processed two thousand posts and has no way to
    // learn that two hundred thousand are still waiting behind the
    // per-subscription cap — the backlog would look like it had been cleared.
    if outstanding_posts > rows.len() {
        let rows_len = rows.len();
        with_pool_blocking(&pool, move |conn| {
            record_pawchive_event(
                conn,
                "warn",
                "round",
                None,
                "",
                &format!(
                    "本轮队列取了 {rows_len} / {outstanding_posts} 篇待办（每位画师每轮上限 {PAWCHIVE_ROUND_MAX_POSTS_PER_SUBSCRIPTION} 篇），其余留待下一轮"
                ),
                trigger.as_str(),
            );
            Ok(())
        })
        .await?;
    }

    for (post_id, target_dir) in rows {
        // Downloads are the traffic the source rate-limits hardest; once it has
        // asked for a wait, the rest of the queue is left for the next round.
        if crate::pawchive_throttle::pawchive_throttle().rate_limited() {
            break;
        }
        let artist_dir = PathBuf::from(&target_dir);
        // A failure before the first file (the post row vanished, a database
        // read failed) used to disappear entirely: no event, no count, and the
        // post re-queued every round with nothing to show why.
        match download_post_files_with_settings(
            &pool,
            &client,
            post_id,
            &artist_dir,
            &roots,
            &settings,
        )
        .await
        {
            Ok(cnt) => downloaded_files += cnt,
            Err(error) => {
                let err_detail = format!("{post_id}: {error}");
                let _ = with_pool_blocking(&pool, move |conn| {
                    record_pawchive_event(
                        conn,
                        "warn",
                        "download",
                        None,
                        "",
                        "作品下载未开始",
                        &err_detail,
                    );
                    Ok(())
                })
                .await;
            }
        }
    }
    // A round that stopped at a rate-limit answer says so, and for how long:
    // the panel has to be able to tell "nothing left to do" from "the source
    // told us to wait". The queue is untouched and resumes next round.
    if let Some(wait) = crate::pawchive_throttle::pawchive_throttle().seconds_until_allowed() {
        let _ = with_pool_blocking(&pool, move |conn| {
            record_pawchive_event(
                conn,
                "warn",
                "round",
                None,
                "",
                &format!("源站限流，本轮提前结束（等待 {wait} 秒）"),
                trigger.as_str(),
            );
            Ok(())
        })
        .await;
    }
    let netdisk_jobs = if let Some(baseline) = netdisk_baseline {
        let roots_for_netdisk = roots.clone();
        with_pool_blocking(&pool, move |conn| {
            dispatch_subscription_netdisk(conn, &roots_for_netdisk, baseline)
        })
        .await?
    } else {
        0
    };

    // The gap is recomputed here, from the final state, and never reused from
    // the discovery loop: that figure was taken before the downloads ran, so the
    // panel reported a backlog the round had already cleared.
    let in_round_sub_ids: Vec<i64> = subscriptions
        .iter()
        .filter(in_round)
        .map(|sub| sub.id)
        .collect();
    let total_subscriptions = subscriptions.len();
    let (final_missing_days, covered_subscriptions) = with_pool_blocking(&pool, move |conn| {
        // Link what the library has indexed since, so a delivered file resolves
        // to its media item before the day counts are read.
        let _ = link_evidence_to_items(conn);
        let mut total = 0usize;
        let mut covered = 0usize;
        for sub_id in in_round_sub_ids {
            total += pending_coverage_day_count(conn, sub_id).unwrap_or(0);
            covered += 1;
        }
        let discovery_note = if discovery_failures > 0 {
            format!("，{discovery_failures} 个订阅发现失败")
        } else if discovery_incomplete {
            "，历史尚未遍历完".to_string()
        } else {
            String::new()
        };
        record_pawchive_event(
            conn,
            "info",
            "round",
            None,
            "",
            &if trigger.downloads() {
                format!(
                    "同步完成：{synced_subs}/{covered} 个订阅，新增 {discovered_posts} 个帖子，下载 {downloaded_files} 个文件，{total} 天待补{discovery_note}"
                )
            } else {
                format!(
                    "检查完成：{synced_subs}/{covered} 个订阅，新增 {discovered_posts} 个帖子，{total} 天待补{discovery_note}"
                )
            },
            trigger.as_str(),
        );
        Ok((total, covered))
    })
    .await?;

    Ok(serde_json::json!({
        "enabled": true,
        "trigger": trigger.as_str(),
        "synced_subscriptions": synced_subs,
        "covered_subscriptions": covered_subscriptions,
        "total_subscriptions": total_subscriptions,
        "discovery_failures": discovery_failures,
        "discovery_incomplete": discovery_incomplete,
        "discovered_posts": discovered_posts,
        "downloaded_files": downloaded_files,
        "netdisk_jobs": netdisk_jobs,
        // The figure the round started from, kept only for comparison.
        "missing_days_before": missing_days_before,
        // What is still missing once the round has finished.
        "missing_days": final_missing_days,
    }))
}

/// Last observed state of the manual/background sync, reported by
/// `GET /api/pawchive/status`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PawchiveSyncStatus {
    pub running: bool,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    /// What the running (or last) round was: a check and a sync share this slot
    /// and this status, so the panel needs the token to label it correctly.
    pub trigger: Option<String>,
    pub last_error: Option<String>,
    /// The summary the last finished round returned. Named `last_summary`
    /// rather than `last_result` because the static-UI contract test forbids
    /// the `last_result` token in the frontend bundle (it is the legacy hash
    /// worker's raw payload key); the frontend reads this field directly.
    pub last_summary: Option<serde_json::Value>,
}

static PAWCHIVE_SYNC_STATUS: OnceLock<Mutex<PawchiveSyncStatus>> = OnceLock::new();
/// When the last round started, for the scheduled-loop interval check. Kept as
/// an in-process `Instant` so a restart runs at most one catch-up round.
static PAWCHIVE_LAST_ROUND: OnceLock<Mutex<Option<std::time::Instant>>> = OnceLock::new();

fn pawchive_sync_state() -> &'static Mutex<PawchiveSyncStatus> {
    PAWCHIVE_SYNC_STATUS.get_or_init(|| Mutex::new(PawchiveSyncStatus::default()))
}

fn pawchive_last_round() -> &'static Mutex<Option<std::time::Instant>> {
    PAWCHIVE_LAST_ROUND.get_or_init(|| Mutex::new(None))
}

/// True when a scheduled round is due: nothing has run in this process yet, or
/// the configured interval has elapsed since the last round started.
pub fn pawchive_round_due(interval_hours: u32) -> bool {
    let interval = std::time::Duration::from_secs(u64::from(interval_hours.max(1)) * 3600);
    let guard = match pawchive_last_round().lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    match *guard {
        None => true,
        Some(last) => last.elapsed() >= interval,
    }
}

/// Current sync status. A poisoned mutex means a previous sync panicked; the
/// status is reported as not-running so the next sync can start again.
pub fn pawchive_sync_status() -> PawchiveSyncStatus {
    match pawchive_sync_state().lock() {
        Ok(guard) => guard.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    }
}

/// Claim the single sync slot. Returns false when a sync is already running,
/// so a repeated button press cannot start a second overlapping round.
pub fn try_begin_pawchive_sync(trigger: SyncTrigger) -> bool {
    let mut guard = match pawchive_sync_state().lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    if guard.running {
        return false;
    }
    guard.running = true;
    guard.started_at = Some(Utc::now().to_rfc3339());
    guard.finished_at = None;
    guard.trigger = Some(trigger.as_str().to_string());
    guard.last_error = None;
    // The interval is measured from the start of a round, so a round that runs
    // long does not immediately queue another one behind it.
    match pawchive_last_round().lock() {
        Ok(mut last) => *last = Some(std::time::Instant::now()),
        Err(poisoned) => *poisoned.into_inner() = Some(std::time::Instant::now()),
    }
    true
}

/// RAII guard that releases `PAWCHIVE_SYNC_STATUS.running` if a sync or
/// reconcile task panics or is cancelled before calling `finish_pawchive_sync`.
pub(super) struct PawchiveSyncGuard {
    active: bool,
}

impl PawchiveSyncGuard {

    fn attach_if_running() -> Self {
        let active = match pawchive_sync_state().lock() {
            Ok(guard) => guard.running,
            Err(poisoned) => poisoned.into_inner().running,
        };
        Self { active }
    }

    fn disarm(mut self) {
        self.active = false;
    }
}

impl Drop for PawchiveSyncGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let mut guard = match pawchive_sync_state().lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if guard.running {
            guard.running = false;
            guard.finished_at = Some(Utc::now().to_rfc3339());
            guard.last_error = Some("sync task aborted or panicked".to_string());
        }
    }
}

/// Record the outcome of a finished sync and release the slot.
pub fn finish_pawchive_sync(result: Result<serde_json::Value>) {
    let mut guard = match pawchive_sync_state().lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    guard.running = false;
    guard.finished_at = Some(Utc::now().to_rfc3339());
    match result {
        Ok(value) => {
            guard.last_error = None;
            guard.last_summary = Some(value);
        }
        Err(error) => {
            // Keep the previous result: a failed round does not erase the last
            // successful counts the user is looking at.
            guard.last_error = Some(error.to_string());
        }
    }
}
