// Maintenance downloads coverage calendar, day-post inspection, candidates, and post actions.

import { API } from '../../api.js';
import { state, isActionBusy, setActionBusy } from '../../store.js';
import { escHtml, isAbortError } from '../../utils.js';
import { toast, logUiAction } from '../../logging.js';
import { t } from '../../i18n.js';
import { saveDownloadCalendarOpen } from './shared.js';
import { loadDownloadsPanel, renderDownloadsPanel } from './downloads.js';

// One-line per-day coverage digest. Shows the newest days with a gap first so
// a missing day reads as "2026-09-11 缺 3 篇", and collapses fully covered days
// into "近 N 天已齐" instead of a wall of dates.
export function downloadCoverageText(coverage) {
  if (!Array.isArray(coverage) || !coverage.length) return '';
  const days = coverage.filter(day => day && day.day);
  const gaps = days.filter(day => !dayComplete(day));
  const covered = days.length - gaps.length;
  // Lead with how many days are short, not with the samples. Listing three days
  // next to "36 天已齐" read as if only three were short while the window held
  // fifty-odd gaps, and the counts have to add up to the window before the
  // examples mean anything.
  const head = gaps.length ? `${t('{gaps} 天缺', {gaps: gaps.length})}` : t('全部已齐');
  const parts = [head];
  if (covered && gaps.length) parts.push(`${t('{covered} 天已齐', {covered: covered})}`);
  if (gaps.length) parts.push(`${t('共 {days} 天', {days: days.length})}`);
  // A confirmation is a user decision, not a verification, so it is named
  // rather than folded into the covered count.
  const confirmed = days.reduce((sum, day) => sum + Number(day.confirmed_posts || 0), 0);
  if (confirmed) parts.push(`${t('{confirmed} 篇人工确认', {confirmed: confirmed})}`);
  const idle = days.reduce((sum, day) => sum + Number(day.not_required_posts || 0), 0);
  if (idle) parts.push(`${t('{idle} 篇无需下载', {idle: idle})}`);
  const samples = gaps.slice(0, 3).map(day => `${t('{day} 缺 {downloadDayMissing} 篇', {day: day.day, downloadDayMissing: downloadDayMissing(day)})}`);
  return samples.length ? `${t('{parts}（最近 {samples}）', {parts: parts.join('，'), samples: samples.join('、')})}` : parts.join('，');
}

// Posts on a day that are neither proven nor outside the current range. A day
// the user needs nothing from is not a gap. Unverified content still is — but
// only the residue the evaluator could not settle on its own: a folder that is
// missing, unreadable, or shared with a work whose files cannot be told apart.
export function downloadDayMissing(day) {
  const total = Number(day?.total_posts || 0);
  const settled = Number(day?.downloaded_posts || 0) + Number(day?.not_required_posts || 0);
  return Math.max(0, total - settled);
}

export function dayComplete(day) {
  return Number(day?.total_posts || 0) > 0 && downloadDayMissing(day) === 0;
}

// Contribution-graph grid for one subscription, in the panel's own vermilion
// family rather than the usual green ramp. Colour carries the work left to do:
// an untinted cell is a day with nothing discovered, the lightest wash is a day
// that is fully downloaded, and the fill deepens with the number of files still
// missing, so the eye lands on the days that actually need attention.
const DOWNLOAD_CALENDAR_WEEKS = 53;
// Row order matches the Sunday-start columns. Only Monday/Wednesday/Friday are
// labelled, like the original: a seven-row caption column is visual noise next
// to a grid whose rows are 10px tall, and the unlabelled rows stay readable by
// counting from the labelled ones.
const DOWNLOAD_CALENDAR_WEEKDAYS = ['', '一', '', '三', '', '五', ''];
const DOWNLOAD_CALENDAR_LEVELS = [
  {level: 1, label: '已下齐'},
  {level: 2, label: '缺 1-2'},
  {level: 3, label: '缺 3-5'},
  {level: 4, label: '缺 6+'},
];

function calendarLevel(entry) {
  const total = Number(entry?.total_posts || 0);
  if (total <= 0) return 0;
  const missing = downloadDayMissing(entry);
  if (missing === 0) return 1;
  if (missing <= 2) return 2;
  if (missing <= 5) return 3;
  return 4;
}

function localDayKey(value) {
  const pad = part => String(part).padStart(2, '0');
  return `${value.getFullYear()}-${pad(value.getMonth() + 1)}-${pad(value.getDate())}`;
}

function localDayShift(value, days) {
  return new Date(value.getFullYear(), value.getMonth(), value.getDate() + days);
}

const DOWNLOAD_CALENDAR_CACHE_LIMIT = 256;
let cachedCalendarSkeleton = null;
const downloadCalendarCache = new Map();

function monthLabelsSignature() {
  return `${t('{Number}月', {Number: 1})}|${t('{Number}月', {Number: 12})}`;
}

function calendarSkeletonFor(today) {
  const lastDay = new Date(today.getFullYear(), today.getMonth(), today.getDate());
  const todayKey = localDayKey(lastDay);
  const langSig = monthLabelsSignature();
  if (
    cachedCalendarSkeleton
    && cachedCalendarSkeleton.todayKey === todayKey
    && cachedCalendarSkeleton.langSig === langSig
  ) {
    return cachedCalendarSkeleton;
  }
  // Weeks run Sunday..Saturday, so the grid ends on the coming Saturday.
  const gridEnd = localDayShift(lastDay, 6 - lastDay.getDay());
  const gridStart = localDayShift(gridEnd, -(DOWNLOAD_CALENDAR_WEEKS * 7 - 1));
  const gridStartKey = localDayKey(gridStart);
  const weekDays = [];
  for (let week = 0; week < DOWNLOAD_CALENDAR_WEEKS; week += 1) {
    const days = [];
    for (let weekday = 0; weekday < 7; weekday += 1) {
      const date = localDayShift(gridStart, week * 7 + weekday);
      days.push(date > lastDay ? null : localDayKey(date));
    }
    weekDays.push(days);
  }
  // Month captions are runs of whole columns; the renderer gives each run a
  // flex weight equal to its column count so the labels line up with the grid.
  const months = [];
  let currentKey = '';
  for (const days of weekDays) {
    const first = days.find(day => day);
    const key = first ? first.slice(0, 7) : currentKey;
    if (key && key === currentKey) {
      months[months.length - 1].columns += 1;
      continue;
    }
    if (!key) continue;
    currentKey = key;
    months.push({label: `${t('{Number}月', {Number: Number(key.slice(5, 7))})}`, columns: 1});
  }
  // If the first month run is narrower than 2 columns (under ~23px), its label
  // would overflow and collide directly with the next month caption (e.g. "10月"
  // colliding with "11月" to look like "10月月"). Suppress the label while
  // keeping its column span so the grid stays aligned.
  if (months.length > 1 && months[0].columns < 2) {
    months[0].label = '';
  }
  cachedCalendarSkeleton = {todayKey, langSig, gridStartKey, weekDays, months};
  return cachedCalendarSkeleton;
}

function coverageSignature(coverage) {
  if (!Array.isArray(coverage) || !coverage.length) return '';
  const parts = [];
  for (const entry of coverage) {
    if (!entry || typeof entry.day !== 'string' || !entry.day) continue;
    parts.push(`${entry.day}:${Number(entry.total_posts || 0)}:${Number(entry.downloaded_posts || 0)}:${Number(entry.not_required_posts || 0)}`);
  }
  return parts.join(';');
}

// Pure grid builder: 53 week columns, weekday rows, right edge on today. Days
// after today are null so the last column can render ragged like the original.
// Coverage older than the grid is counted rather than dropped silently.
// Memoized by day + locale + coverage signature so 371 Date allocations are not
// repeated per subscription per render or search keystroke.
export function downloadCalendar(coverage, today = new Date()) {
  const skeleton = calendarSkeletonFor(today);
  const sig = coverageSignature(coverage);
  const cacheKey = `${skeleton.todayKey}|${skeleton.langSig}|${sig}`;
  const cached = downloadCalendarCache.get(cacheKey);
  if (cached) return cached;

  const byDay = new Map();
  for (const entry of Array.isArray(coverage) ? coverage : []) {
    if (entry && typeof entry.day === 'string' && entry.day) byDay.set(entry.day, entry);
  }

  const weeks = [];
  let activeDays = 0;
  let missingDays = 0;
  for (const days of skeleton.weekDays) {
    const cells = [];
    for (const day of days) {
      if (!day) {
        cells.push(null);
        continue;
      }
      const entry = byDay.get(day);
      const total = Number(entry?.total_posts || 0);
      const level = calendarLevel(entry);
      if (level > 0) activeDays += 1;
      if (level > 1) missingDays += 1;
      cells.push({
        day,
        level,
        total_posts: total,
        missing: downloadDayMissing(entry),
      });
    }
    weeks.push(cells);
  }

  let olderDays = 0;
  for (const day of byDay.keys()) {
    if (day < skeleton.gridStartKey) olderDays += 1;
  }

  const result = {weeks, months: skeleton.months, activeDays, missingDays, olderDays};
  if (downloadCalendarCache.size >= DOWNLOAD_CALENDAR_CACHE_LIMIT) {
    const oldestKey = downloadCalendarCache.keys().next().value;
    if (oldestKey !== undefined) downloadCalendarCache.delete(oldestKey);
  }
  downloadCalendarCache.set(cacheKey, result);
  return result;
}

export function downloadCalendarHtml(coverage, subscriptionId) {
  const calendar = downloadCalendar(coverage);
  if (!calendar.activeDays) return '';
  const openDay = downloadOpenDayKey(subscriptionId);
  const months = calendar.months
    .map(month => `<span class="download-calendar-month" style="grid-column:span ${month.columns}">${escHtml(month.label)}</span>`)
    .join('');
  const weeks = calendar.weeks.map(cells => `<div class="download-calendar-week">${cells.map(cell => {
    if (!cell) return '<span class="download-calendar-cell is-future"></span>';
    const title = cell.total_posts
      ? t('{day}：共 {total} 篇，缺 {missing} 篇', {day: cell.day, total: cell.total_posts, missing: cell.missing})
      : t('{day}：无作品', {day: cell.day});
    // A day with works opens its post list. Without one the cell stays inert,
    // so the grid is not 300-odd dead buttons.
    const attributes = cell.total_posts
      ? ` role="button" tabindex="0" data-download-day="${escHtml(cell.day)}" aria-expanded="${openDay === cell.day ? 'true' : 'false'}"`
      : '';
    const current = openDay === cell.day ? ' is-open' : '';
    return `<span class="download-calendar-cell${current}" data-download-calendar-level="${cell.level}" title="${escHtml(title)}"${attributes}></span>`;
  }).join('')}</div>`).join('');
  const keys = DOWNLOAD_CALENDAR_LEVELS
    .map(item => `<span class="download-calendar-key"><i data-download-calendar-level="${item.level}"></i>${escHtml(t(item.label))}</span>`)
    .join('');
  const summary = [`${t('近 {DOWNLOAD_CALENDAR_WEEKS} 周', {DOWNLOAD_CALENDAR_WEEKS: DOWNLOAD_CALENDAR_WEEKS})}`, `${t('{calendar} 天有作品', {calendar: calendar.activeDays})}`];
  if (calendar.missingDays) summary.push(`${t('{calendar} 天缺作品', {calendar: calendar.missingDays})}`);
  if (calendar.olderDays) summary.push(`${t('另有 {calendar} 天更早', {calendar: calendar.olderDays})}`);
  const weekdays = DOWNLOAD_CALENDAR_WEEKDAYS
    .map(day => `<span class="download-calendar-weekday">${escHtml(day ? t(day) : '')}</span>`)
    .join('');
  return `
    <div class="download-calendar">
      <div class="download-calendar-grid-wrap">
        <div class="download-calendar-months">${months}</div>
        <div class="download-calendar-weekdays">${weekdays}</div>
        <div class="download-calendar-grid">${weeks}</div>
      </div>
      <div class="download-calendar-legend">
        <span class="download-calendar-summary">${escHtml(summary.join('，'))}</span>
        ${keys}
      </div>
    </div>`;
}

// The evaluator's verdicts, in the panel's wording. Exhaustive on purpose: a
// state the backend adds later shows as its own token rather than as a blank.
export const DOWNLOAD_POST_STATES = {
  verified: '已核验',
  confirmed: '已确认',
  ignored: '已忽略',
  partial: '部分完成',
  pending: '待下载',
  unverified: '待核验',
  unavailable: '源站不可用',
  external: '待外部交付',
  not_required: '无需下载',
};

export function downloadPostStateLabel(state) {
  const key = String(state || '');
  return t(DOWNLOAD_POST_STATES[key] || key);
}

export function downloadPostCounts(post) {
  const missing = Number(post?.missing_assets || 0);
  const gapLabel = missing > 0 && (post?.date_skipped || post?.state === 'confirmed')
    ? t('未逐项核验') : t('缺');
  return `${t('需要 {Number}，已核验 {Number2}，{gapLabel} {missing}', {Number: Number(post?.required_assets || 0), Number2: Number(post?.proven_assets || 0), gapLabel: gapLabel, missing: missing})}`;
}

// The state of one explicit request. Kept separate from the work's own state:
// "这次要求下载的结果" and "这篇作品现在算不算已下过" are different questions.
const DOWNLOAD_ATTEMPT_STATES = {
  queued: '已排队',
  running: '进行中',
  done: '已完成',
  failed: '未完成',
  conflict: '清单已变更',
  cancelled: '已取消',
};

export function downloadAttemptStateLabel(state) {
  const key = String(state || '');
  return t(DOWNLOAD_ATTEMPT_STATES[key] || key);
}

// Ask the backend to fetch this one work explicitly. The work's existing
// records are not rewritten: a new task is created, and the delivered files are
// preserved because the publisher never overwrites.
//
// The preview runs first so the user learns the cost before the task exists: a
// work whose resources are all external links is reported here as
// `no_direct_resources`, and committing it would otherwise look accepted and
// then fetch nothing.
export async function downloadPostByHand(postId) {
  const id = Number(postId);
  if (!Number.isFinite(id)) return null;
  if (isActionBusy('downloadSelection')) return null;
  let preview = null;
  try {
    preview = await previewDownloadSelection([id], []);
  } catch (error) {
    toast('无法预览这次下载：' + (error.message || error), 'error');
    return null;
  }
  if (preview && !preview.resources) {
    const external = Array.isArray(preview.no_direct_resources) && preview.no_direct_resources.includes(id);
    toast(external ? '这篇只有外部链接，没有可直连的文件' : '这篇没有可下载的文件', 'warn');
    return null;
  }
  const attempt = await startDownloadSelection([id], []);
  if (attempt) {
    toast(`${t('已发起下载：{Number} 篇，{Number2} 个文件', {Number: Number(attempt.posts || 0), Number2: Number(attempt.resources || 0)})}`, 'info');
    await loadDownloadDayPosts();
  }
  return attempt;
}

// Only these two can be withdrawn or replaced; the rest are still being
// resolved by the reader and have nothing to undo.
function downloadPostCanDecide(state) {
  return state === 'confirmed' || state === 'ignored';
}

function downloadOpenDayKey(subscriptionId) {
  const open = state.downloadOpenDay;
  if (!open || Number(open.subscriptionId) !== Number(subscriptionId)) return '';
  return String(open.day || '');
}

export function downloadOpenDay() {
  return state.downloadOpenDay || null;
}

// Drill-down under one subscription: the posts of the clicked day and what the
// evaluator concluded about each of them, with the reversible decisions.
export function downloadDayPostsHtml(subscriptionId) {
  const day = downloadOpenDayKey(subscriptionId);
  if (!day) return '';
  const view = state.downloadDayPosts;
  if (!view || view.loading) {
    return `<div class="download-day-posts"><div class="move-empty small">${t('读取 {escHtml} 的作品中', {escHtml: escHtml(day)})}</div></div>`;
  }
  if (view.error) {
    return `<div class="download-day-posts"><div class="download-subscription-error">${escHtml(view.error)}</div></div>`;
  }
  if (!view.posts.length) {
    return `<div class="download-day-posts"><div class="move-empty small">${t('{escHtml} 没有已发现的作品', {escHtml: escHtml(day)})}</div></div>`;
  }
  const rows = view.posts.map(post => {
    const id = Number(post.id);
    const title = String(post.title || post.post_id || '');
    const stateLabel = post.date_skipped ? t('已有') : downloadPostStateLabel(post.state);
    const counts = downloadPostCounts(post);
    const target = post.source_url ? ` href="${escHtml(post.source_url)}" target="_blank" rel="noopener noreferrer"` : '';
    const attempt = String(post.last_attempt_state || '');
    const attemptLine = attempt
      ? `<div class="download-day-post-attempt" data-download-post-attempt="${id}">${t('手动请求：{escHtml}', {escHtml: escHtml(downloadAttemptStateLabel(attempt))})}</div>`
      : '';
    return `
      <div class="download-day-post" data-download-post="${id}">
        <div class="download-day-post-main">
          <div class="download-day-post-title">${target ? `<a${target}>${escHtml(title)}</a>` : escHtml(title)}</div>
          <div class="download-day-post-meta">${escHtml(counts)} &#183; ${escHtml(t(post.reason || ''))}</div>
          ${attemptLine}
          ${downloadPostFilesHtml(id)}
          ${downloadCandidatesHtml(id)}
        </div>
        <div class="download-day-post-actions">
          <span class="download-day-post-state" data-download-post-state="${escHtml(String(post.state || ''))}">${escHtml(stateLabel)}</span>
          <button class="btn btn-ghost" type="button" data-download-post-fetch="${id}" title="${t('按当前选择重新获取这篇的作品文件，不覆盖已有文件')}">下载所选</button>
          <button class="btn btn-ghost" type="button" data-download-post-files="${id}" title="${t('列出这篇的文件，逐个重试')}">文件</button>
          <button class="btn btn-ghost" type="button" data-download-post-import="${id}" title="${t('把这篇已核验的文件绑入库内条目')}">入库</button>
          <button class="btn btn-ghost" type="button" data-download-post-stop="${id}" title="${t('停止这篇正在进行的手动请求')}">停止</button>
          <button class="btn btn-ghost" type="button" data-download-post-verify="${id}" title="${t('按来源哈希校验本地文件')}">校验</button>
          <button class="btn btn-ghost" type="button" data-download-post-candidates="${id}" title="${t('列出本画师目录里可能已有的文件')}">候选</button>
          <button class="btn btn-ghost" type="button" data-download-post-naming="${id}" title="${t('预览命名规则迁移')}">${t('命名预览')}</button>
          ${downloadPostCanDecide(post.state)
            ? `<button class="btn btn-ghost" type="button" data-download-post-decision="revoke" data-download-post-id="${id}">撤销</button>`
            : `<button class="btn btn-ghost" type="button" data-download-post-decision="confirm" data-download-post-id="${id}">已有</button>
               <button class="btn btn-ghost" type="button" data-download-post-decision="ignore" data-download-post-id="${id}">忽略</button>`}
        </div>
      </div>`;
  }).join('');
  const more = view.next_cursor
    ? `<button class="btn btn-ghost" type="button" data-download-day-more>加载更多</button>`
    : '';
  return `
    <div class="download-day-posts">
      <div class="download-day-posts-head">${t('{escHtml} \u00b7 共 {Number} 篇', {escHtml: escHtml(day), Number: Number(view.total || 0)})}</div>
      ${rows}
      ${more}
    </div>`;
}

// Open (or close) one day's post list.
export async function openDownloadDay(subscriptionId, day) {
  const id = Number(subscriptionId);
  const key = String(day || '');
  if (!Number.isFinite(id) || !key) return;
  const open = state.downloadOpenDay;
  if (open && Number(open.subscriptionId) === id && String(open.day) === key) {
    state.downloadDayPostsRequest = null;
    state.downloadOpenDay = null;
    state.downloadDayPosts = null;
    renderDownloadsPanel();
    return;
  }
  state.downloadOpenDay = {subscriptionId: id, day: key};
  saveDownloadCalendarOpen(id, true);
  state.downloadDayPosts = {loading: true, posts: [], total: 0, next_cursor: null, error: ''};
  renderDownloadsPanel();
  await loadDownloadDayPosts();
}

// Re-read the open day. Called after a decision so the list shows the state
// the backend just derived, rather than an optimistic guess of it.
export async function loadDownloadDayPosts(options = {}) {
  const open = state.downloadOpenDay;
  if (!open) return;
  const cursor = options.cursor ?? null;
  // One in-flight read per open day: a slow response for a previous day must
  // not overwrite the list of the day now on screen.
  const request = {subscriptionId: open.subscriptionId, day: open.day};
  state.downloadDayPostsRequest = request;
  try {
    const query = `/api/pawchive/subscriptions/${open.subscriptionId}/posts?day=${encodeURIComponent(open.day)}&limit=50`
      + (cursor ? `&cursor=${encodeURIComponent(cursor)}` : '');
    const result = await API.get(query);
    if (state.downloadDayPostsRequest !== request) return;
    const posts = Array.isArray(result?.posts) ? result.posts : [];
    const previous = cursor ? (state.downloadDayPosts?.posts || []) : [];
    state.downloadDayPosts = {
      loading: false,
      posts: [...previous, ...posts],
      total: Number(result?.total || 0),
      next_cursor: result?.next_cursor ?? null,
      error: '',
    };
  } catch (error) {
    if (isAbortError(error)) return;
    if (state.downloadDayPostsRequest !== request) return;
    state.downloadDayPosts = {
      ...(state.downloadDayPosts || {}),
      loading: false,
      error: '读取作品失败：' + (error.message || error),
    };
  } finally {
    if (state.downloadDayPostsRequest === request) {
      state.downloadDayPosts = {...state.downloadDayPosts, loading: false};
      renderDownloadsPanel();
    }
  }
}

export function loadMoreDownloadDayPosts() {
  const cursor = state.downloadDayPosts?.next_cursor;
  if (!cursor) return;
  return loadDownloadDayPosts({cursor});
}

// Record a reversible decision. The expected manifest version goes with the
// request so a list that changed since it was displayed is refused instead of
// being answered for a post the user never saw.
export async function decideDownloadPost(postId, action) {
  const id = Number(postId);
  if (!Number.isFinite(id) || !action) return;
  const post = (state.downloadDayPosts?.posts || []).find(row => Number(row.id) === id);
  if (!post) return;
  try {
    await API.postJson(`/api/pawchive/posts/${id}/decisions`, {
      action,
      expected_manifest_version: Number(post.manifest_version || 0),
    });
    logUiAction('download_post_decision', {id, action});
  } catch (error) {
    toast('更新作品状态失败：' + (error.message || error), 'error');
  }
  // Re-read either way: a conflict changed the list under the click, and the
  // server's version is the one worth showing.
  await loadDownloadDayPosts();
  await loadDownloadsPanel();
}

// The works part of a selection body. A selection names its works one of two
// ways and never both: an explicit id list, or the 全部作品 filter that stands for
// them. The filter form is what lets "全选当前筛选" be one request — posting the
// tens of thousands of ids behind the filter would be the very body the filter
// exists to avoid — so both the preview and the freeze take this shape.
export function downloadSelectionWorks(postIds, options = {}) {
  const body = {post_ids: downloadIdList(postIds), file_ids: downloadIdList(options.fileIds)};
  if (options.filter) {
    body.filter = options.filter;
    body.subscription_id = options.subscriptionId ?? null;
  }
  return body;
}

// Ask what the selected works would fetch, without recording anything. The
// preview is what the panel shows before the user commits, and it is also how a
// work whose resources are all external links is answered: the backend reports
// those in `no_direct_resources` instead of accepting a request that fetches 0.
export async function previewDownloadSelection(postIds, fileIds = []) {
  if (isActionBusy('downloadSelection')) return null;
  return API.postJson(
    '/api/pawchive/selections/preview',
    {request_id: '', ...downloadSelectionWorks(postIds, {fileIds})}
  );
}

// A caller that passes a bare id or `undefined` must not turn into a TypeError
// at `.map`: every entry point in this panel is a click handler or a DOM data
// attribute, so the input is only ever "whatever the markup carried".
export function downloadIdList(value) {
  const list = Array.isArray(value) ? value : [value];
  return list.map(Number).filter(Number.isFinite);
}

// Freeze the selection, then create and run the task it was made for.
//
// The request id is generated once per press: re-sending the same id is the
// same task, while pressing again later makes a new one, which is what "下载所
// 选" has to mean for a work that is already recorded as fetched. `crypto`
// randomUUID is used when the page has it, with a timestamp fallback so the
// button still works in a plain non-secure context.
export function newDownloadRequestId() {
  if (globalThis.crypto && typeof globalThis.crypto.randomUUID === 'function') {
    return globalThis.crypto.randomUUID();
  }
  return `req-${Date.now()}-${Math.floor(Math.random() * 1e9)}`;
}

export async function startDownloadSelection(postIds, fileIds = []) {
  const posts = downloadIdList(postIds);
  if (!posts.length) {
    toast('先选中要下载的作品', 'warn');
    return null;
  }
  // One press, one task. Without this guard a double click (or a retry while the
  // first request is still in flight) mints a second request id, so the
  // backend's idempotency key sees two different tasks and fetches the same
  // resources twice.
  if (isActionBusy('downloadSelection')) return null;
  setActionBusy('downloadSelection', '', true);
  const requestId = newDownloadRequestId();
  try {
    const selection = await API.postJson(
      '/api/pawchive/selections',
      {request_id: requestId, ...downloadSelectionWorks(posts, {fileIds})}
    );
    const attempt = await API.postJson('/api/pawchive/attempts', {
      selection_id: selection.selection_id,
      request_id: requestId,
    });
    logUiAction('download_selection_start', {
      posts: posts.length,
      resources: attempt.resources,
    });
    return attempt;
  } catch (error) {
    toast('发起下载失败：' + (error.message || error), 'error');
    return null;
  } finally {
    setActionBusy('downloadSelection', '', false);
    renderDownloadsPanel();
  }
}

// The attempts a post has, newest first, so the panel can say which work was
// asked for by hand and how each request ended.
//
// A read failure is reported as one. Answering `[]` turned "the read failed" into
// "this work was never requested by hand", which is the opposite conclusion and
// the one the panel then showed.
export async function loadDownloadPostAttempts(postId) {
  const id = Number(postId);
  if (!Number.isFinite(id)) return {attempts: [], error: ''};
  try {
    const result = await API.get(`/api/pawchive/posts/${id}/attempts`);
    return {
      attempts: Array.isArray(result?.attempts) ? result.attempts : [],
      error: '',
    };
  } catch (error) {
    if (isAbortError(error)) return {attempts: [], error: ''};
    return {attempts: [], error: '读取手动请求记录失败：' + (error.message || error)};
  }
}

// One attempt's line under its work, in this work's own numbers: how many files
// this request delivered for it, and the failure it recorded when it delivered
// none. The attempt's total is not shown here — on a row for a work the request
// could not touch, that total reads as a delivery that never happened.
export function downloadAttemptText(attempt) {
  const state = String(attempt?.state || '');
  const label = downloadAttemptStateLabel(state);
  const fetched = Number(attempt?.fetched || 0);
  const error = t(String(attempt?.error || '').trim());
  if (error) return t('{label}，{error}', {label, error});
  if (state === 'done') return fetched ? `${t('{label}，{fetched} 个文件', {label: label, fetched: fetched})}` : label;
  return label;
}

// The candidate list for one post, once its row has been asked for it.
//
// Candidates are files the library already indexes: the post's own rendered
// folder first, then the same artist's files from the same days. Choosing one
// records a normal confirmation bound to it — the list itself never settles the
// post.
function downloadCandidatesHtml(postId) {
  const view = state.downloadCandidates?.[postId];
  if (!view) return '';
  if (view.loading) return '<div class="download-candidates"><span class="small">读取候选中</span></div>';
  if (view.error) return `<div class="download-candidates"><span class="download-subscription-error">${escHtml(view.error)}</span></div>`;
  if (!view.items.length) return '<div class="download-candidates"><span class="small">没有找到候选文件</span></div>';
  const rows = view.items.map(item => `
      <div class="download-candidate" data-download-candidate="${item.item_id}">
        <span class="download-candidate-path" title="${escHtml(item.file_path)}">${escHtml(item.file_path)}</span>
        <span class="download-candidate-size">${escHtml(downloadCandidateReason(item.reason))}</span>
        <button class="btn btn-ghost" type="button" data-download-post-candidate-bind="${postId}" data-download-candidate-path="${escHtml(item.file_path)}">绑定</button>
      </div>`).join('');
  return `<div class="download-candidates">${rows}</div>`;
}

export function downloadCandidateReason(reason) {
  return String(reason || '') === 'folder' ? t('本作品目录') : t('同画师近日');
}

// Ask for the candidates of one post.
export async function loadDownloadCandidates(postId) {
  const id = Number(postId);
  if (!Number.isFinite(id)) return;
  state.downloadCandidates = {...(state.downloadCandidates || {}), [id]: {loading: true, items: [], error: ''}};
  renderDownloadsPanel();
  try {
    const result = await API.get(`/api/pawchive/posts/${id}/candidates?limit=20`);
    const items = Array.isArray(result?.candidates) ? result.candidates : [];
    state.downloadCandidates = {...(state.downloadCandidates || {}), [id]: {loading: false, items, error: ''}};
  } catch (error) {
    if (isAbortError(error)) return;
    state.downloadCandidates = {
      ...(state.downloadCandidates || {}),
      [id]: {loading: false, items: [], error: '读取候选失败：' + (error.message || error)},
    };
  }
  renderDownloadsPanel();
}

// Confirm one post, binding the chosen file so the record says where the
// content was seen.
export async function bindDownloadCandidate(postId, path) {
  const id = Number(postId);
  const bound = String(path || '');
  if (!Number.isFinite(id) || !bound) return;
  const post = (state.downloadDayPosts?.posts || []).find(row => Number(row.id) === id);
  try {
    await API.postJson(`/api/pawchive/posts/${id}/decisions`, {
      action: 'confirm',
      bound_path: bound,
      expected_manifest_version: Number(post?.manifest_version || 0),
    });
    logUiAction('download_post_candidate_bind', {id});
  } catch (error) {
    toast('绑定候选失败：' + (error.message || error), 'error');
  }
  if (state.downloadCandidates) delete state.downloadCandidates[id];
  await loadDownloadDayPosts();
  await loadDownloadsPanel();
}

// Hash a post's delivered files against the source's own hashes.
// ---------------------------------------------------------------------------
// 停止 / 单文件重试 / 手动导入.
//
// The routes have existed since 1.0.374; these three are the entries the plan
// keeps asking for. Each one is an explicit instruction about one work or one
// resource, so none of them is gated on the subscription switch — and none of
// them claims more than the server answered.
// ---------------------------------------------------------------------------

// Attempt states the user can still stop. Anything else has already finished,
// and the route answers 409 rather than pretending to cancel it.
const CANCELLABLE_ATTEMPT_STATES = ['queued', 'running'];

export async function stopDownloadPost(postId) {
  const id = Number(postId);
  if (!Number.isFinite(id)) return;
  try {
    const body = await API.get(`/api/pawchive/posts/${id}/attempts`);
    const attempts = Array.isArray(body?.attempts) ? body.attempts : [];
    const live = attempts.find(item => CANCELLABLE_ATTEMPT_STATES.includes(String(item.state || '')));
    if (!live) {
      // Saying "stopped" here would be the panel inventing an outcome.
      toast('这篇作品没有正在进行的手动请求', 'info');
      return;
    }
    await API.post(`/api/v1/attempts/${encodeURIComponent(String(live.attempt_id))}/cancel`);
    toast('已请求停止，正在下载的文件会写完当前这一个', 'info');
    logUiAction('download_post_stop', {id, attemptId: live.attempt_id});
  } catch (error) {
    toast('停止失败：' + (error.message || error), 'error');
  }
  await loadDownloadDayPosts();
  await loadDownloadsPanel();
}

// Read one work's resources. `has_evidence` is what decides whether 重试 is
// offered at all: a file already bound to a library item has nothing to retry.
export async function openDownloadPostFiles(postId) {
  const id = Number(postId);
  if (!Number.isFinite(id)) return;
  const current = state.downloadPostFiles[id];
  if (current && !current.error) {
    delete state.downloadPostFiles[id];
    renderDownloadsPanel();
    return;
  }
  const request = {loading: true, files: []};
  state.downloadPostFiles[id] = request;
  renderDownloadsPanel();
  try {
    const [filesResult, factsResult] = await Promise.allSettled([
      API.get(`/api/pawchive/posts/${id}/files`),
      API.get(`/api/pawchive/posts/${id}/acquisition`),
    ]);
    // Closing and reopening the list must not let an older response replace it.
    if (state.downloadPostFiles[id] !== request) return;
    if (filesResult.status === 'rejected') throw filesResult.reason;
    const body = filesResult.value;
    state.downloadPostFiles[id] = {
      loading: false,
      files: Array.isArray(body?.files) ? body.files : [],
      facts: factsResult.status === 'fulfilled' ? factsResult.value : null,
      factsError: factsResult.status === 'rejected'
        ? String(factsResult.reason?.message || factsResult.reason) : '',
    };
  } catch (error) {
    if (state.downloadPostFiles[id] !== request) return;
    state.downloadPostFiles[id] = {loading: false, error: String(error.message || error), files: []};
  }
  renderDownloadsPanel();
}

export function downloadPostFiles(postId) {
  return state.downloadPostFiles[Number(postId)] || null;
}

export async function retryDownloadFile(postId, fileId) {
  const id = Number(postId);
  const file = Number(fileId);
  if (!Number.isFinite(id) || !Number.isFinite(file)) return;
  try {
    await API.post(`/api/pawchive/posts/${id}/files/${file}/retry`);
    toast('已重新获取这一个文件', 'info');
    logUiAction('download_file_retry', {id, fileId: file});
  } catch (error) {
    // 404 here is "this file is not this work's", 409 is "a live pass holds
    // it" — both are the server's own words and are shown as they come back.
    toast('重试失败：' + (error.message || error), 'error');
  }
  await loadDownloadDayPosts();
  await loadDownloadsPanel();
}

export async function importDownloadPost(postId) {
  const id = Number(postId);
  if (!Number.isFinite(id)) return;
  try {
    const body = await API.post(`/api/pawchive/posts/${id}/import`);
    const linked = Number(body?.linked || 0);
    const total = Number(body?.total || 0);
    // Reported as "linked / total" rather than as success: a work whose files
    // are not all on disk yet is not imported, and saying "入库完成" would be
    // the panel's own conclusion rather than the server's answer.
    toast(total ? `${t('已绑入库内 {linked}/{total} 个文件', {linked: linked, total: total})}` : '这篇作品还没有可入库的文件', 'info');
    logUiAction('download_post_import', {id, linked, total});
  } catch (error) {
    toast('入库失败：' + (error.message || error), 'error');
  }
  await loadDownloadDayPosts();
  await loadDownloadsPanel();
}

function downloadPostFilesHtml(postId) {
  const view = state.downloadPostFiles[postId];
  if (!view) return '';
  if (view.loading) {
    return '<div class="download-post-files"><div class="move-empty small">读取文件中</div></div>';
  }
  if (view.error) {
    return `<div class="download-post-files"><div class="download-subscription-error">${escHtml(view.error)}</div></div>`;
  }
  const facts = downloadPostFactsHtml(view);
  if (!view.files.length) {
    return `<div class="download-post-files">${facts}<div class="move-empty small">这篇作品还没有已知文件</div></div>`;
  }
  const rows = view.files.map(file => {
    const fileId = Number(file.file_id);
    const name = escHtml(String(file.file_name || file.file_id));
    const meta = [escHtml(String(file.status || ''))];
    if (Number(file.expected_length || 0) > 0) meta.push(`${t('{Number} 字节', {Number: Number(file.expected_length)})}`);
    if (file.error) meta.push(escHtml(String(file.error)));
    // A file already bound to a library item is not a retry candidate: the
    // route refuses it, so the button is not offered.
    const retry = file.has_evidence
      ? ''
      : `<button class="btn btn-ghost" type="button" data-download-file-retry="${fileId}" data-download-file-post="${postId}">重试</button>`;
    const mark = file.has_evidence ? '<span class="download-file-linked">已入库</span>' : '';
    return `
      <div class="download-file-row" data-download-file="${fileId}">
        <div class="download-file-main">
          <div class="download-file-name">${name}</div>
          <div class="download-file-meta">${meta.filter(Boolean).join(' &#183; ')}</div>
        </div>
        <div class="download-file-actions">${mark}${retry}</div>
      </div>`;
  }).join('');
  return `<div class="download-post-files">${facts}${rows}</div>`;
}

function downloadPostFactsHtml(view) {
  if (view.factsError) {
    return `<div class="download-subscription-error">${t('状态读取失败：{escHtml}', {escHtml: escHtml(view.factsError)})}</div>`;
  }
  const facts = view.facts;
  if (!facts || !Array.isArray(facts.requested_resources)) return '';
  const count = value => Array.isArray(value) ? value.length : 0;
  const amount = value => Number.isFinite(Number(value)) ? Math.max(0, Number(value)) : 0;
  const integrity = facts.integrity || {};
  const demand = facts.needs_confirmation || facts.blocked_by_ambiguity
    ? t('待确认') : `${t('待获取 {count} 项', {count: count(facts.requires_fetch)})}`;
  const lines = [
    `${t('获取记录：已获取 {count} / 需要 {count2}', {count: count(facts.acquired_resources), count2: count(facts.requested_resources)})}`,
    `${t('目录关联：{count} 组', {count: count(facts.association)})}`,
    (facts.manifest_complete ? t('资源需求：{demand}', {demand}) : t('资源需求：{demand}，清单未完整', {demand})),
    `${t('完整性：未核验 {amount}，缺失 {amount2}，异常 {amount3}', {amount: amount(integrity.unverified_assets), amount2: amount(integrity.missing_assets), amount3: amount(integrity.integrity_failed_assets)})}`,
  ];
  const reason = facts.blocked_reason || integrity.reason;
  return `<div data-download-post-facts>${lines.map(line => `<div class="download-file-meta">${escHtml(line)}</div>`).join('')}${reason ? `<div class="download-file-meta">${escHtml(String(reason))}</div>` : ''}</div>`;
}

export async function verifyDownloadPost(postId) {
  const id = Number(postId);
  if (!Number.isFinite(id)) return;
  try {
    const result = await API.postJson(`/api/pawchive/posts/${id}/verify`, {});
    const report = result?.report || {};
    const checked = Number(report.checked || 0);
    const matched = Number(report.matched || 0);
    const mismatched = Number(report.mismatched || 0);
    const skipped = Number(report.skipped || 0);
    // "Checked 0" is a real answer: the source published no hash to compare
    // with, so nothing was verified and the message must not imply otherwise.
    toast(
      checked
        ? (skipped ? t('校验完成：{matched} 个一致，{mismatched} 个不一致，{skipped} 个无来源哈希', {matched, mismatched, skipped}) : t('校验完成：{matched} 个一致，{mismatched} 个不一致', {matched, mismatched}))
        : '没有可比对的来源哈希，未做校验',
      mismatched ? 'error' : 'info'
    );
    logUiAction('download_post_verify', {id, matched, mismatched, skipped});
  } catch (error) {
    toast('校验失败：' + (error.message || error), 'error');
  }
  await loadDownloadDayPosts();
  await loadDownloadsPanel();
}
