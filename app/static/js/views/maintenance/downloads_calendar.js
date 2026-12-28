// Maintenance downloads coverage calendar, day-post inspection, candidates, and post actions.

import { API } from '../../api.js';
import { state, isActionBusy } from '../../store.js';
import { escHtml, isAbortError } from '../../utils.js';
import { toast, logUiAction } from '../../logging.js';
import { t } from '../../i18n.js';
import { saveDownloadCalendarOpen, runBusyAction } from './shared.js';
import { loadDownloadsPanel, renderDownloadsPanel } from './downloads.js';

const DOWNLOAD_CALENDAR_WEEKS = 53;
const DOWNLOAD_CALENDAR_WEEKDAYS = ['', '一', '', '三', '', '五', ''];
const DOWNLOAD_CALENDAR_LEVELS = [
  { level: 1, label: '已下齐' },
  { level: 2, label: '缺 1-2' },
  { level: 3, label: '缺 3-5' },
  { level: 4, label: '缺 6+' },
];
const DOWNLOAD_CALENDAR_CACHE_LIMIT = 256;
let cachedCalendarSkeleton = null;
const downloadCalendarCache = new Map();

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

const DOWNLOAD_ATTEMPT_STATES = {
  queued: '已排队',
  running: '进行中',
  done: '已完成',
  failed: '未完成',
  conflict: '清单已变更',
  cancelled: '已取消',
};

const CANCELLABLE_ATTEMPT_STATES = ['queued', 'running'];

export function downloadDayMissing(day) {
  const total = Number(day?.total_posts || 0);
  const settled = Number(day?.downloaded_posts || 0) + Number(day?.not_required_posts || 0);
  return Math.max(0, total - settled);
}

export function dayComplete(day) {
  return Number(day?.total_posts || 0) > 0 && downloadDayMissing(day) === 0;
}

export function downloadCoverageText(coverage) {
  if (!Array.isArray(coverage) || !coverage.length) return '';
  const days = coverage.filter(day => day && day.day);
  const gaps = days.filter(day => !dayComplete(day));
  const covered = days.length - gaps.length;
  const parts = [gaps.length ? t('{gaps} 天缺', { gaps: gaps.length }) : t('全部已齐')];
  if (covered && gaps.length) parts.push(t('{covered} 天已齐', { covered }));
  if (gaps.length) parts.push(t('共 {days} 天', { days: days.length }));
  const confirmed = days.reduce((sum, d) => sum + Number(d.confirmed_posts || 0), 0);
  if (confirmed) parts.push(t('{confirmed} 篇人工确认', { confirmed }));
  const idle = days.reduce((sum, d) => sum + Number(d.not_required_posts || 0), 0);
  if (idle) parts.push(t('{idle} 篇无需下载', { idle }));
  const samples = gaps.slice(0, 3).map(d => t('{day} 缺 {downloadDayMissing} 篇', {
    day: d.day, downloadDayMissing: downloadDayMissing(d),
  }));
  return samples.length
    ? t('{parts}（最近 {samples}）', { parts: parts.join('，'), samples: samples.join('、') })
    : parts.join('，');
}

function calendarLevel(entry) {
  if (Number(entry?.total_posts || 0) <= 0) return 0;
  const missing = downloadDayMissing(entry);
  return missing === 0 ? 1 : missing <= 2 ? 2 : missing <= 5 ? 3 : 4;
}

function localDayKey(v) {
  const pad = p => String(p).padStart(2, '0');
  return `${v.getFullYear()}-${pad(v.getMonth() + 1)}-${pad(v.getDate())}`;
}

function localDayShift(v, days) {
  return new Date(v.getFullYear(), v.getMonth(), v.getDate() + days);
}

function calendarSkeletonFor(today) {
  const lastDay = new Date(today.getFullYear(), today.getMonth(), today.getDate());
  const todayKey = localDayKey(lastDay);
  const langSig = `${t('{Number}月', { Number: 1 })}|${t('{Number}月', { Number: 12 })}`;
  if (cachedCalendarSkeleton?.todayKey === todayKey && cachedCalendarSkeleton.langSig === langSig) {
    return cachedCalendarSkeleton;
  }
  const gridEnd = localDayShift(lastDay, 6 - lastDay.getDay());
  const gridStart = localDayShift(gridEnd, -(DOWNLOAD_CALENDAR_WEEKS * 7 - 1));
  const weekDays = [];
  for (let week = 0; week < DOWNLOAD_CALENDAR_WEEKS; week += 1) {
    const days = [];
    for (let weekday = 0; weekday < 7; weekday += 1) {
      const date = localDayShift(gridStart, week * 7 + weekday);
      days.push(date > lastDay ? null : localDayKey(date));
    }
    weekDays.push(days);
  }
  const months = [];
  let currentKey = '';
  for (const days of weekDays) {
    const first = days.find(Boolean);
    const key = first ? first.slice(0, 7) : currentKey;
    if (key && key === currentKey) { months[months.length - 1].columns += 1; continue; }
    if (!key) continue;
    currentKey = key;
    months.push({ label: t('{Number}月', { Number: Number(key.slice(5, 7)) }), columns: 1 });
  }
  if (months.length > 1 && months[0].columns < 2) months[0].label = '';
  cachedCalendarSkeleton = { todayKey, langSig, gridStartKey: localDayKey(gridStart), weekDays, months };
  return cachedCalendarSkeleton;
}

export function downloadCalendar(coverage, today = new Date()) {
  const skeleton = calendarSkeletonFor(today);
  const sig = (Array.isArray(coverage) ? coverage : [])
    .filter(e => e && typeof e.day === 'string' && e.day)
    .map(e => `${e.day}:${Number(e.total_posts || 0)}:${Number(e.downloaded_posts || 0)}:${Number(e.not_required_posts || 0)}`)
    .join(';');
  const cacheKey = `${skeleton.todayKey}|${skeleton.langSig}|${sig}`;
  if (downloadCalendarCache.has(cacheKey)) return downloadCalendarCache.get(cacheKey);

  const byDay = new Map();
  for (const entry of Array.isArray(coverage) ? coverage : []) {
    if (entry && typeof entry.day === 'string' && entry.day) byDay.set(entry.day, entry);
  }
  let activeDays = 0;
  let missingDays = 0;
  const weeks = skeleton.weekDays.map(days => days.map(day => {
    if (!day) return null;
    const entry = byDay.get(day);
    const level = calendarLevel(entry);
    if (level > 0) activeDays += 1;
    if (level > 1) missingDays += 1;
    return { day, level, total_posts: Number(entry?.total_posts || 0), missing: downloadDayMissing(entry) };
  }));
  let olderDays = 0;
  for (const day of byDay.keys()) if (day < skeleton.gridStartKey) olderDays += 1;
  const result = { weeks, months: skeleton.months, activeDays, missingDays, olderDays };
  if (downloadCalendarCache.size >= DOWNLOAD_CALENDAR_CACHE_LIMIT) {
    const oldest = downloadCalendarCache.keys().next().value;
    if (oldest !== undefined) downloadCalendarCache.delete(oldest);
  }
  downloadCalendarCache.set(cacheKey, result);
  return result;
}

function downloadOpenDayKey(subscriptionId) {
  const open = state.downloadOpenDay;
  return open && Number(open.subscriptionId) === Number(subscriptionId) ? String(open.day || '') : '';
}

export function downloadOpenDay() {
  return state.downloadOpenDay || null;
}

export function downloadCalendarHtml(coverage, subscriptionId) {
  const calendar = downloadCalendar(coverage);
  if (!calendar.activeDays) return '';
  const openDay = downloadOpenDayKey(subscriptionId);
  const months = calendar.months
    .map(m => `<span class="download-calendar-month" style="grid-column:span ${m.columns}">${escHtml(m.label)}</span>`)
    .join('');
  const weeks = calendar.weeks.map(cells => `<div class="download-calendar-week">${cells.map(cell => {
    if (!cell) return '<span class="download-calendar-cell is-future"></span>';
    const title = cell.total_posts
      ? t('{day}：共 {total} 篇，缺 {missing} 篇', { day: cell.day, total: cell.total_posts, missing: cell.missing })
      : t('{day}：无作品', { day: cell.day });
    const attrs = cell.total_posts
      ? ` role="button" tabindex="0" data-download-day="${escHtml(cell.day)}" aria-expanded="${openDay === cell.day ? 'true' : 'false'}"`
      : '';
    return `<span class="download-calendar-cell${openDay === cell.day ? ' is-open' : ''}"`
      + ` data-download-calendar-level="${cell.level}" title="${escHtml(title)}"${attrs}></span>`;
  }).join('')}</div>`).join('');
  const keys = DOWNLOAD_CALENDAR_LEVELS
    .map(item => `<span class="download-calendar-key"><i data-download-calendar-level="${item.level}"></i>${escHtml(t(item.label))}</span>`)
    .join('');
  const summary = [
    t('近 {DOWNLOAD_CALENDAR_WEEKS} 周', { DOWNLOAD_CALENDAR_WEEKS }),
    t('{calendar} 天有作品', { calendar: calendar.activeDays }),
    ...(calendar.missingDays ? [t('{calendar} 天缺作品', { calendar: calendar.missingDays })] : []),
    ...(calendar.olderDays ? [t('另有 {calendar} 天更早', { calendar: calendar.olderDays })] : []),
  ];
  const weekdays = DOWNLOAD_CALENDAR_WEEKDAYS
    .map(day => `<span class="download-calendar-weekday">${escHtml(day ? t(day) : '')}</span>`)
    .join('');
  return `<div class="download-calendar"><div class="download-calendar-grid-wrap">`
    + `<div class="download-calendar-months">${months}</div>`
    + `<div class="download-calendar-weekdays">${weekdays}</div>`
    + `<div class="download-calendar-grid">${weeks}</div></div>`
    + `<div class="download-calendar-legend"><span class="download-calendar-summary">${escHtml(summary.join('，'))}</span>${keys}</div></div>`;
}

export function downloadPostStateLabel(val) {
  const key = String(val || '');
  return t(DOWNLOAD_POST_STATES[key] || key);
}

export function downloadAttemptStateLabel(val) {
  const key = String(val || '');
  return t(DOWNLOAD_ATTEMPT_STATES[key] || key);
}

export function downloadPostCounts(post) {
  const missing = Number(post?.missing_assets || 0);
  const gapLabel = missing > 0 && (post?.date_skipped || post?.state === 'confirmed') ? t('未逐项核验') : t('缺');
  return t('需要 {Number}，已核验 {Number2}，{gapLabel} {missing}', {
    Number: Number(post?.required_assets || 0),
    Number2: Number(post?.proven_assets || 0),
    gapLabel,
    missing,
  });
}

export async function downloadPostByHand(postId) {
  const id = Number(postId);
  if (!Number.isFinite(id) || isActionBusy('downloadSelection')) return null;
  let preview = null;
  try { preview = await previewDownloadSelection([id], []); }
  catch (error) { toast('无法预览这次下载：' + (error.message || error), 'error'); return null; }
  if (preview && !preview.resources) {
    const external = Array.isArray(preview.no_direct_resources) && preview.no_direct_resources.includes(id);
    toast(external ? '这篇只有外部链接，没有可直连的文件' : '这篇没有可下载的文件', 'warn');
    return null;
  }
  const attempt = await startDownloadSelection([id], []);
  if (attempt) {
    toast(t('已发起下载：{Number} 篇，{Number2} 个文件', {
      Number: Number(attempt.posts || 0), Number2: Number(attempt.resources || 0),
    }), 'info');
    await loadDownloadDayPosts();
  }
  return attempt;
}

export function downloadDayPostsHtml(subscriptionId) {
  const day = downloadOpenDayKey(subscriptionId);
  if (!day) return '';
  const view = state.downloadDayPosts;
  if (!view || view.loading) {
    return `<div class="download-day-posts"><div class="move-empty small">${t('读取 {escHtml} 的作品中', { escHtml: escHtml(day) })}</div></div>`;
  }
  if (view.error) {
    return `<div class="download-day-posts"><div class="download-subscription-error">${escHtml(view.error)}</div></div>`;
  }
  if (!view.posts.length) {
    return `<div class="download-day-posts"><div class="move-empty small">${t('{escHtml} 没有已发现的作品', { escHtml: escHtml(day) })}</div></div>`;
  }
  const rows = view.posts.map(post => {
    const id = Number(post.id);
    const title = String(post.title || post.post_id || '');
    const stateLabel = post.date_skipped ? t('已有') : downloadPostStateLabel(post.state);
    const target = post.source_url ? ` href="${escHtml(post.source_url)}" target="_blank" rel="noopener noreferrer"` : '';
    const attempt = String(post.last_attempt_state || '');
    const attemptLine = attempt
      ? `<div class="download-day-post-attempt" data-download-post-attempt="${id}">${t('手动请求：{escHtml}', { escHtml: escHtml(downloadAttemptStateLabel(attempt)) })}</div>`
      : '';
    const canRevoke = post.state === 'confirmed' || post.state === 'ignored';
    const postBtn = (attr, tip, label) => `<button class="btn btn-ghost" type="button" ${attr}="${id}" title="${tip}">${label}</button>`;
    return `<div class="download-day-post" data-download-post="${id}"><div class="download-day-post-main">`
      + `<div class="download-day-post-title">${target ? `<a${target}>${escHtml(title)}</a>` : escHtml(title)}</div>`
      + `<div class="download-day-post-meta">${escHtml(downloadPostCounts(post))} &#183; ${escHtml(t(post.reason || ''))}</div>`
      + attemptLine + downloadPostFilesHtml(id) + downloadCandidatesHtml(id)
      + `</div><div class="download-day-post-actions">`
      + `<span class="download-day-post-state" data-download-post-state="${escHtml(String(post.state || ''))}">${escHtml(stateLabel)}</span>`
      + postBtn('data-download-post-fetch', t('按当前选择重新获取这篇的作品文件，不覆盖已有文件'), '下载所选')
      + postBtn('data-download-post-files', t('列出这篇的文件，逐个重试'), '文件')
      + postBtn('data-download-post-import', t('把这篇已核验的文件绑入库内条目'), '入库')
      + postBtn('data-download-post-stop', t('停止这篇正在进行的手动请求'), '停止')
      + postBtn('data-download-post-verify', t('按来源哈希校验本地文件'), '校验')
      + postBtn('data-download-post-candidates', t('列出本画师目录里可能已有的文件'), '候选')
      + postBtn('data-download-post-naming', t('预览命名规则迁移'), t('命名预览'))
      + (canRevoke
        ? `<button class="btn btn-ghost" type="button" data-download-post-decision="revoke" data-download-post-id="${id}">撤销</button>`
        : `<button class="btn btn-ghost" type="button" data-download-post-decision="confirm" data-download-post-id="${id}">已有</button>`
          + `<button class="btn btn-ghost" type="button" data-download-post-decision="ignore" data-download-post-id="${id}">忽略</button>`)
      + `</div></div>`;
  }).join('');
  const more = view.next_cursor ? '<button class="btn btn-ghost" type="button" data-download-day-more>加载更多</button>' : '';
  return `<div class="download-day-posts">`
    + `<div class="download-day-posts-head">${t('{escHtml} \u00b7 共 {Number} 篇', { escHtml: escHtml(day), Number: Number(view.total || 0) })}</div>`
    + `${rows}${more}</div>`;
}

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
  state.downloadOpenDay = { subscriptionId: id, day: key };
  saveDownloadCalendarOpen(id, true);
  state.downloadDayPosts = { loading: true, posts: [], total: 0, next_cursor: null, error: '' };
  renderDownloadsPanel();
  await loadDownloadDayPosts();
}

export async function loadDownloadDayPosts(options = {}) {
  const open = state.downloadOpenDay;
  if (!open) return;
  const cursor = options.cursor ?? null;
  const request = { subscriptionId: open.subscriptionId, day: open.day };
  state.downloadDayPostsRequest = request;
  try {
    const query = `/api/pawchive/subscriptions/${open.subscriptionId}/posts?day=${encodeURIComponent(open.day)}&limit=50`
      + (cursor ? `&cursor=${encodeURIComponent(cursor)}` : '');
    const result = await API.get(query);
    if (state.downloadDayPostsRequest !== request) return;
    const posts = Array.isArray(result?.posts) ? result.posts : [];
    const previous = cursor ? (state.downloadDayPosts?.posts || []) : [];
    state.downloadDayPosts = {
      loading: false, posts: [...previous, ...posts],
      total: Number(result?.total || 0), next_cursor: result?.next_cursor ?? null, error: '',
    };
  } catch (error) {
    if (isAbortError(error) || state.downloadDayPostsRequest !== request) return;
    state.downloadDayPosts = {
      ...(state.downloadDayPosts || {}),
      loading: false,
      error: '读取作品失败：' + (error.message || error),
    };
  } finally {
    if (state.downloadDayPostsRequest === request) {
      state.downloadDayPosts = { ...state.downloadDayPosts, loading: false };
      renderDownloadsPanel();
    }
  }
}

export function loadMoreDownloadDayPosts() {
  const cursor = state.downloadDayPosts?.next_cursor;
  if (cursor) return loadDownloadDayPosts({ cursor });
}

export function downloadIdList(value) {
  return (Array.isArray(value) ? value : [value]).map(Number).filter(Number.isFinite);
}

export function downloadSelectionWorks(postIds, options = {}) {
  const body = { post_ids: downloadIdList(postIds), file_ids: downloadIdList(options.fileIds) };
  if (options.filter) {
    body.filter = options.filter;
    body.subscription_id = options.subscriptionId ?? null;
  }
  return body;
}

export async function previewDownloadSelection(postIds, fileIds = []) {
  if (isActionBusy('downloadSelection')) return null;
  return API.postJson('/api/pawchive/selections/preview', { request_id: '', ...downloadSelectionWorks(postIds, { fileIds }) });
}

export function newDownloadRequestId() {
  return globalThis.crypto?.randomUUID?.() || `req-${Date.now()}-${Math.floor(Math.random() * 1e9)}`;
}

export async function startDownloadSelection(postIds, fileIds = []) {
  const posts = downloadIdList(postIds);
  if (!posts.length) { toast('先选中要下载的作品', 'warn'); return null; }
  const requestId = newDownloadRequestId();
  let out = null;
  await runBusyAction('downloadSelection', async () => {
    const selection = await API.postJson('/api/pawchive/selections', {
      request_id: requestId,
      ...downloadSelectionWorks(posts, { fileIds }),
    });
    const attempt = await API.postJson('/api/pawchive/attempts', { selection_id: selection.selection_id, request_id: requestId });
    logUiAction('download_selection_start', { posts: posts.length, resources: attempt.resources });
    out = attempt;
  }, { silentAbort: false, errorToast: e => '发起下载失败：' + (e.message || e), onFinally: renderDownloadsPanel });
  return out;
}

export async function loadDownloadPostAttempts(postId) {
  const id = Number(postId);
  if (!Number.isFinite(id)) return { attempts: [], error: '' };
  try {
    const result = await API.get(`/api/pawchive/posts/${id}/attempts`);
    return { attempts: Array.isArray(result?.attempts) ? result.attempts : [], error: '' };
  } catch (error) {
    if (isAbortError(error)) return { attempts: [], error: '' };
    return { attempts: [], error: '读取手动请求记录失败：' + (error.message || error) };
  }
}

export function downloadAttemptText(attempt) {
  const st = String(attempt?.state || '');
  const label = downloadAttemptStateLabel(st);
  const fetched = Number(attempt?.fetched || 0);
  const error = t(String(attempt?.error || '').trim());
  if (error) return t('{label}，{error}', { label, error });
  return st === 'done' && fetched ? t('{label}，{fetched} 个文件', { label, fetched }) : label;
}

export function downloadCandidateReason(reason) {
  return String(reason || '') === 'folder' ? t('本作品目录') : t('同画师近日');
}

function downloadCandidatesHtml(postId) {
  const view = state.downloadCandidates?.[postId];
  if (!view) return '';
  if (view.loading) return '<div class="download-candidates"><span class="small">读取候选中</span></div>';
  if (view.error) return `<div class="download-candidates"><span class="download-subscription-error">${escHtml(view.error)}</span></div>`;
  if (!view.items.length) return '<div class="download-candidates"><span class="small">没有找到候选文件</span></div>';
  return `<div class="download-candidates">${view.items.map(item => (
    `<div class="download-candidate" data-download-candidate="${item.item_id}">`
    + `<span class="download-candidate-path" title="${escHtml(item.file_path)}">${escHtml(item.file_path)}</span>`
    + `<span class="download-candidate-size">${escHtml(downloadCandidateReason(item.reason))}</span>`
    + `<button class="btn btn-ghost" type="button" data-download-post-candidate-bind="${postId}"`
    + ` data-download-candidate-path="${escHtml(item.file_path)}">绑定</button></div>`
  )).join('')}</div>`;
}

export async function loadDownloadCandidates(postId) {
  const id = Number(postId);
  if (!Number.isFinite(id)) return;
  state.downloadCandidates = { ...(state.downloadCandidates || {}), [id]: { loading: true, items: [], error: '' } };
  renderDownloadsPanel();
  try {
    const result = await API.get(`/api/pawchive/posts/${id}/candidates?limit=20`);
    state.downloadCandidates = {
      ...(state.downloadCandidates || {}),
      [id]: { loading: false, items: Array.isArray(result?.candidates) ? result.candidates : [], error: '' },
    };
  } catch (error) {
    if (isAbortError(error)) return;
    state.downloadCandidates = {
      ...(state.downloadCandidates || {}),
      [id]: { loading: false, items: [], error: '读取候选失败：' + (error.message || error) },
    };
  }
  renderDownloadsPanel();
}

async function runPostMutation(fn, errPrefix) {
  try {
    if (await fn() === false) return;
  } catch (error) {
    toast(errPrefix + (error.message || error), 'error');
  }
  await loadDownloadDayPosts();
  await loadDownloadsPanel();
}

export async function decideDownloadPost(postId, action) {
  const id = Number(postId);
  const post = (state.downloadDayPosts?.posts || []).find(row => Number(row.id) === id);
  if (!Number.isFinite(id) || !action || !post) return;
  await runPostMutation(async () => {
    await API.postJson(`/api/pawchive/posts/${id}/decisions`, {
      action, expected_manifest_version: Number(post.manifest_version || 0),
    });
    logUiAction('download_post_decision', { id, action });
  }, '更新作品状态失败：');
}

export async function bindDownloadCandidate(postId, path) {
  const id = Number(postId);
  const bound = String(path || '');
  if (!Number.isFinite(id) || !bound) return;
  const post = (state.downloadDayPosts?.posts || []).find(row => Number(row.id) === id);
  await runPostMutation(async () => {
    try {
      await API.postJson(`/api/pawchive/posts/${id}/decisions`, {
        action: 'confirm', bound_path: bound, expected_manifest_version: Number(post?.manifest_version || 0),
      });
      logUiAction('download_post_candidate_bind', { id });
    } finally {
      if (state.downloadCandidates) delete state.downloadCandidates[id];
    }
  }, '绑定候选失败：');
}

export async function stopDownloadPost(postId) {
  const id = Number(postId);
  if (!Number.isFinite(id)) return;
  await runPostMutation(async () => {
    const body = await API.get(`/api/pawchive/posts/${id}/attempts`);
    const live = (Array.isArray(body?.attempts) ? body.attempts : [])
      .find(item => CANCELLABLE_ATTEMPT_STATES.includes(String(item.state || '')));
    if (!live) { toast('这篇作品没有正在进行的手动请求', 'info'); return false; }
    await API.post(`/api/v1/attempts/${encodeURIComponent(String(live.attempt_id))}/cancel`);
    toast('已请求停止，正在下载的文件会写完当前这一个', 'info');
    logUiAction('download_post_stop', { id, attemptId: live.attempt_id });
  }, '停止失败：');
}

export async function openDownloadPostFiles(postId) {
  const id = Number(postId);
  if (!Number.isFinite(id)) return;
  if (state.downloadPostFiles[id] && !state.downloadPostFiles[id].error) {
    delete state.downloadPostFiles[id];
    renderDownloadsPanel();
    return;
  }
  const request = { loading: true, files: [] };
  state.downloadPostFiles[id] = request;
  renderDownloadsPanel();
  try {
    const [filesRes, factsRes] = await Promise.allSettled([
      API.get(`/api/pawchive/posts/${id}/files`),
      API.get(`/api/pawchive/posts/${id}/acquisition`),
    ]);
    if (state.downloadPostFiles[id] !== request) return;
    if (filesRes.status === 'rejected') throw filesRes.reason;
    state.downloadPostFiles[id] = {
      loading: false,
      files: Array.isArray(filesRes.value?.files) ? filesRes.value.files : [],
      facts: factsRes.status === 'fulfilled' ? factsRes.value : null,
      factsError: factsRes.status === 'rejected' ? String(factsRes.reason?.message || factsRes.reason) : '',
    };
  } catch (error) {
    if (state.downloadPostFiles[id] !== request) return;
    state.downloadPostFiles[id] = { loading: false, error: String(error.message || error), files: [] };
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
  await runPostMutation(async () => {
    await API.post(`/api/pawchive/posts/${id}/files/${file}/retry`);
    toast('已重新获取这一个文件', 'info');
    logUiAction('download_file_retry', { id, fileId: file });
  }, '重试失败：');
}

export async function importDownloadPost(postId) {
  const id = Number(postId);
  if (!Number.isFinite(id)) return;
  await runPostMutation(async () => {
    const body = await API.post(`/api/pawchive/posts/${id}/import`);
    const linked = Number(body?.linked || 0);
    const total = Number(body?.total || 0);
    toast(total ? t('已绑入库内 {linked}/{total} 个文件', { linked, total }) : '这篇作品还没有可入库的文件', 'info');
    logUiAction('download_post_import', { id, linked, total });
  }, '入库失败：');
}

export async function verifyDownloadPost(postId) {
  const id = Number(postId);
  if (!Number.isFinite(id)) return;
  await runPostMutation(async () => {
    const report = (await API.postJson(`/api/pawchive/posts/${id}/verify`, {}))?.report || {};
    const checked = Number(report.checked || 0);
    const matched = Number(report.matched || 0);
    const mismatched = Number(report.mismatched || 0);
    const skipped = Number(report.skipped || 0);
    toast(
      checked
        ? (skipped ? t('校验完成：{matched} 个一致，{mismatched} 个不一致，{skipped} 个无来源哈希', { matched, mismatched, skipped })
          : t('校验完成：{matched} 个一致，{mismatched} 个不一致', { matched, mismatched }))
        : '没有可比对的来源哈希，未做校验',
      mismatched ? 'error' : 'info',
    );
    logUiAction('download_post_verify', { id, matched, mismatched, skipped });
  }, '校验失败：');
}

function downloadPostFilesHtml(postId) {
  const view = state.downloadPostFiles[postId];
  if (!view) return '';
  if (view.loading) return '<div class="download-post-files"><div class="move-empty small">读取文件中</div></div>';
  if (view.error) return `<div class="download-post-files"><div class="download-subscription-error">${escHtml(view.error)}</div></div>`;
  const facts = downloadPostFactsHtml(view);
  if (!view.files.length) return `<div class="download-post-files">${facts}<div class="move-empty small">这篇作品还没有已知文件</div></div>`;
  return `<div class="download-post-files">${facts}${view.files.map(file => {
    const fileId = Number(file.file_id);
    const meta = [escHtml(String(file.status || ''))];
    if (Number(file.expected_length || 0) > 0) meta.push(t('{Number} 字节', { Number: Number(file.expected_length) }));
    if (file.error) meta.push(escHtml(String(file.error)));
    const action = file.has_evidence
      ? '<span class="download-file-linked">已入库</span>'
      : `<button class="btn btn-ghost" type="button" data-download-file-retry="${fileId}" data-download-file-post="${postId}">重试</button>`;
    return `<div class="download-file-row" data-download-file="${fileId}"><div class="download-file-main">`
      + `<div class="download-file-name">${escHtml(String(file.file_name || file.file_id))}</div>`
      + `<div class="download-file-meta">${meta.filter(Boolean).join(' &#183; ')}</div>`
      + `</div><div class="download-file-actions">${action}</div></div>`;
  }).join('')}</div>`;
}

function downloadPostFactsHtml(view) {
  if (view.factsError) {
    return `<div class="download-subscription-error">${t('状态读取失败：{escHtml}', { escHtml: escHtml(view.factsError) })}</div>`;
  }
  const facts = view.facts;
  if (!facts || !Array.isArray(facts.requested_resources)) return '';
  const count = v => (Array.isArray(v) ? v.length : 0);
  const amt = v => (Number.isFinite(Number(v)) ? Math.max(0, Number(v)) : 0);
  const integrity = facts.integrity || {};
  const demand = facts.needs_confirmation || facts.blocked_by_ambiguity
    ? t('待确认') : t('待获取 {count} 项', { count: count(facts.requires_fetch) });
  const lines = [
    t('获取记录：已获取 {count} / 需要 {count2}', { count: count(facts.acquired_resources), count2: count(facts.requested_resources) }),
    t('目录关联：{count} 组', { count: count(facts.association) }),
    facts.manifest_complete ? t('资源需求：{demand}', { demand }) : t('资源需求：{demand}，清单未完整', { demand }),
    t('完整性：未核验 {amount}，缺失 {amount2}，异常 {amount3}', {
      amount: amt(integrity.unverified_assets),
      amount2: amt(integrity.missing_assets),
      amount3: amt(integrity.integrity_failed_assets),
    }),
    ...(facts.blocked_reason || integrity.reason ? [String(facts.blocked_reason || integrity.reason)] : []),
  ];
  return `<div data-download-post-facts>${lines.map(l => `<div class="download-file-meta">${escHtml(l)}</div>`).join('')}</div>`;
}
