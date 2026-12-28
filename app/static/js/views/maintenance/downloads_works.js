// Maintenance downloads all-works cursor list, filters, artist combobox, and batch dispatch.

import { API } from '../../api.js';
import { state, isActionBusy, setActionBusy } from '../../store.js';
import { $, escHtml, isAbortError, setHtmlIfChanged } from '../../utils.js';
import { toast, logUiAction } from '../../logging.js';
import { t } from '../../i18n.js';
import { applyMode } from '../../events.js';
import { createArtistSelectCombobox } from '../../combobox.js';
import { loadArtists, selectArtist } from '../../router.js';
import { selectFolder } from '../sidebar.js';
import { ensureNetdiskDispatchReady, confirmNetdiskForceRetry } from './netdisk.js';
import { downloadArtistRows } from './downloads.js';
import {
  downloadIdList, newDownloadRequestId, downloadPostCounts, downloadPostStateLabel,
} from './downloads_calendar.js';
import {
  runBusyAction, errMsg, fetchOpts, htmlEmpty, htmlBtn,
  setElChecked, setElText, setElVal,
} from './shared.js';

export const DOWNLOAD_WORKS_PAGE_SIZE = 50;
const DOWNLOAD_WORKS_SEARCH_DEBOUNCE_MS = 300;

function selectedDownloadWorks() {
  return state.downloadAllSelection instanceof Set ? state.downloadAllSelection : new Set();
}

function downloadWorksSubscriptionId() {
  const value = Number(state.downloadAllFilter?.subscriptionId);
  return Number.isFinite(value) && value ? value : null;
}

export function downloadWorksFilter() {
  const filter = state.downloadAllFilter || {};
  const text = v => String(v || '').trim() || null;
  return {
    day: text(filter.day),
    state: text(filter.state),
    search: text(filter.search),
    artist_id: Number.isFinite(Number(filter.artistId)) && filter.artistId ? Number(filter.artistId) : null,
  };
}

export function downloadWorksFilterActive() {
  const filter = downloadWorksFilter();
  return Boolean(filter.day || filter.state || filter.search || filter.artist_id || downloadWorksSubscriptionId());
}

export function downloadWorksSelected() {
  return state.downloadAllSelectAll ? null : [...selectedDownloadWorks()];
}

export function downloadWorksSelectAllActive() {
  return Boolean(state.downloadAllSelectAll);
}

export function downloadWorksQuery(cursor, limit = DOWNLOAD_WORKS_PAGE_SIZE) {
  const filter = downloadWorksFilter();
  const pairs = [
    ['limit', limit],
    ['subscription_id', downloadWorksSubscriptionId()],
    ['day', filter.day],
    ['state', filter.state],
    ['search', filter.search],
    ['artist_id', filter.artist_id],
    ['cursor', cursor],
  ].filter(([, v]) => Boolean(v));
  return '/api/pawchive/posts?' + pairs.map(([k, v]) => `${k}=${encodeURIComponent(String(v))}`).join('&');
}

export function downloadWorksDayPosts(result) {
  return Array.isArray(result?.posts) ? result.posts : [];
}

const downloadWorksArtistCombobox = createArtistSelectCombobox({
  inputSelector: '#downloadWorksArtistInput',
  selectSelector: '#downloadWorksArtist',
  listboxSelector: '#downloadWorksArtistListbox',
  comboSelector: '#downloadWorksArtistCombo',
  emptyLabel: '全部画师',
  getArtists: () => (Array.isArray(state.downloadArtists) ? state.downloadArtists : []),
  onPick: val => applyDownloadWorksFilter({ artistId: val ? Number(val) : null }),
  idPrefix: 'download-works-artist-option-',
});

export function bindDownloadWorksArtistCombo() {
  downloadWorksArtistCombobox.bind();
}

export function renderDownloadWorksArtistCombo() {
  const listbox = $('#downloadWorksArtistListbox');
  if (!listbox) return;
  const wasHidden = listbox.hidden;
  downloadWorksArtistCombobox.open(true);
  listbox.hidden = wasHidden;
  if (wasHidden) $('#downloadWorksArtistInput')?.setAttribute('aria-expanded', 'false');
}

export const openDownloadWorksArtistCombo = () => downloadWorksArtistCombobox.open(true);
export const closeDownloadWorksArtistCombo = () => downloadWorksArtistCombobox.close();
export const moveDownloadWorksArtistComboActive = step => downloadWorksArtistCombobox.move(step);
export function selectActiveDownloadWorksArtistCombo() {
  return downloadWorksArtistCombobox.isOpen() ? downloadWorksArtistCombobox.selectActive() : false;
}
export function pickDownloadWorksArtist(value, label) {
  const idStr = String(value || '');
  downloadWorksArtistCombobox.pick(idStr);
  if (idStr && label) setElVal('#downloadWorksArtistInput', String(label));
}

function syncDownloadWorksFilterControls(searchFocused = false) {
  const filter = state.downloadAllFilter || {};
  if (!searchFocused) setElVal('#downloadWorksSearch', String(filter.search || ''));
  setElVal('#downloadWorksDay', String(filter.day || ''));
  setElVal('#downloadWorksState', String(filter.state || ''));
  const artist = $('#downloadWorksArtist');
  const artistInput = $('#downloadWorksArtistInput');
  if (!artist) return;
  const wanted = filter.artistId ? String(filter.artistId) : '';
  if (artist.tagName === 'SELECT') {
    const options = downloadArtistRows()
      .map(r => `<option value="${escHtml(String(r.id))}">${escHtml(String(r.name || r.path || r.id))}</option>`)
      .join('');
    setHtmlIfChanged(artist, `<option value="">全部画师</option>${options}`);
    artist.value = wanted;
    if (artist.value !== wanted) artist.value = '';
  } else {
    artist.value = wanted;
  }
  if (artistInput && document.activeElement !== artistInput) {
    if (wanted) {
      const row = downloadArtistRows().find(r => String(r.id) === wanted);
      artistInput.value = row ? String(row.name || row.path || row.id) : wanted;
    } else {
      artistInput.value = '';
    }
  }
}

export async function loadDownloadAllWorks(options = {}) {
  const cursor = options.cursor ? String(options.cursor) : '';
  const previous = cursor ? (state.downloadAllWorks?.posts || []) : [];
  state.downloadAllWorks = {
    loading: true,
    posts: previous,
    total: cursor ? Number(state.downloadAllWorks?.total || 0) : 0,
    next_cursor: cursor || null,
    truncated: Boolean(state.downloadAllWorks?.truncated),
    snapshot_revision: cursor ? String(state.downloadAllWorks?.snapshot_revision || '') : '',
    error: '',
  };
  if (cursor && previous.length > 0) renderDownloadAllWorksMeta();
  else renderDownloadAllWorks();

  const request = { query: downloadWorksQuery(cursor) };
  state.downloadAllWorksRequest = request;
  let appendedPosts = null;
  let failed = false;
  try {
    const result = await API.get(request.query, fetchOpts(options));
    if (state.downloadAllWorksRequest !== request) return;
    const posts = downloadWorksDayPosts(result);
    let merged = posts;
    if (cursor) {
      const seenIds = new Set(previous.map(row => Number(row.id)));
      appendedPosts = posts.filter(post => !seenIds.has(Number(post.id)));
      merged = [...previous, ...appendedPosts];
    }
    state.downloadAllWorks = {
      loading: false,
      posts: merged,
      total: Number(result?.total || 0),
      next_cursor: result?.next_cursor ?? null,
      truncated: result?.truncated === true,
      snapshot_revision: String(result?.snapshot_revision || ''),
      error: '',
    };
    pruneDownloadWorksSelection(merged);
  } catch (error) {
    if (isAbortError(error) || state.downloadAllWorksRequest !== request) return;
    failed = true;
    state.downloadAllWorks = {
      ...(state.downloadAllWorks || {}),
      loading: false,
      error: '读取作品失败：' + errMsg(error),
    };
  } finally {
    if (state.downloadAllWorksRequest === request) {
      state.downloadAllWorks = { ...state.downloadAllWorks, loading: false };
      const list = $('#downloadWorksList');
      const canAppend = !failed && Array.isArray(appendedPosts) && previous.length > 0 && list
        && typeof list.insertAdjacentHTML === 'function'
        && (typeof list.querySelector !== 'function' || Boolean(list.querySelector('[data-download-works-row]')));
      if (canAppend) {
        if (appendedPosts.length > 0) list.insertAdjacentHTML('beforeend', appendedPosts.map(downloadWorksRowHtml).join(''));
        renderDownloadAllWorksMeta();
      } else {
        renderDownloadAllWorks();
      }
    }
  }
}

export function loadMoreDownloadWorks() {
  const cursor = state.downloadAllWorks?.next_cursor;
  return cursor ? loadDownloadAllWorks({ cursor }) : undefined;
}

function pruneDownloadWorksSelection(rows) {
  if (!downloadWorksFilterActive() || !state.downloadAllSelection?.size) return;
  const visible = new Set((Array.isArray(rows) ? rows : []).map(row => Number(row.id)));
  const kept = new Set([...selectedDownloadWorks()].filter(id => visible.has(Number(id))));
  if (kept.size !== state.downloadAllSelection.size) state.downloadAllSelection = kept;
}

export function openDownloadAllWorks() {
  state.downloadAllWorksRevision = Number(state.downloadAllWorksRevision || 0) + 1;
  if (state.downloadAllWorksLoadedRevision === state.downloadAllWorksRevision) return undefined;
  state.downloadAllWorksLoadedRevision = state.downloadAllWorksRevision;
  return loadDownloadAllWorks();
}

function syncDownloadWorksSelectionDom(changedPostId = null) {
  setElChecked('#downloadWorksSelectAll', state.downloadAllSelectAll);
  setElText('#downloadWorksSelection', downloadWorksSelectionText());
  const list = $('#downloadWorksList');
  if (!list || typeof list.querySelectorAll !== 'function') {
    renderDownloadAllWorks();
    return;
  }
  const selectedIds = selectedDownloadWorks();
  const allSelected = Boolean(state.downloadAllSelectAll);
  const updateRow = (row, isSelected) => {
    row.classList.toggle('is-selected', isSelected);
    const cb = row.querySelector?.('[data-download-works-pick]');
    if (cb) cb.checked = isSelected;
  };
  if (changedPostId != null && !allSelected && typeof list.querySelector === 'function') {
    const row = list.querySelector(`[data-download-works-row="${Number(changedPostId)}"]`);
    if (row) {
      updateRow(row, selectedIds.has(Number(changedPostId)));
      return;
    }
  }
  const rows = list.querySelectorAll('[data-download-works-row]');
  if (!rows?.length) {
    renderDownloadAllWorks();
    return;
  }
  rows.forEach(row => {
    updateRow(row, allSelected || selectedIds.has(Number(row.dataset?.downloadWorksRow)));
  });
}

export function toggleDownloadWorkSelection(postId, selected, options = {}) {
  const id = Number(postId);
  if (!Number.isFinite(id)) return;
  if (state.downloadAllSelectAll) {
    if (!selected) toast('已全选当前筛选；如需排除个别作品，请先取消「全选当前筛选」再逐项勾选', 'info');
    syncDownloadWorksSelectionDom();
    return;
  }
  const next = new Set(selectedDownloadWorks());
  const posts = state.downloadAllWorks?.posts || [];
  let rangeToggled = false;
  if (options.shift && state.lastDownloadWorkSelectedId != null && posts.length > 0) {
    const prevIdx = posts.findIndex(p => Number(p?.id) === Number(state.lastDownloadWorkSelectedId));
    const currIdx = posts.findIndex(p => Number(p?.id) === id);
    if (prevIdx !== -1 && currIdx !== -1) {
      rangeToggled = true;
      for (let i = Math.min(prevIdx, currIdx); i <= Math.max(prevIdx, currIdx); i += 1) {
        const rowId = Number(posts[i]?.id);
        if (Number.isFinite(rowId)) selected ? next.add(rowId) : next.delete(rowId);
      }
    } else {
      selected ? next.add(id) : next.delete(id);
    }
  } else {
    selected ? next.add(id) : next.delete(id);
  }
  state.lastDownloadWorkSelectedId = id;
  state.downloadAllSelection = next;
  syncDownloadWorksSelectionDom(rangeToggled ? null : id);
}

export function toggleDownloadWorksSelectAll(selected) {
  if (selected) {
    if (!(state.downloadAllWorks?.posts?.length || 0)) {
      toast('当前筛选下没有可选择的作品', 'warn');
      return;
    }
    if (!downloadWorksFilterActive()) {
      toast('先按画师、日期、状态筛选，或逐项勾选作品', 'warn');
      return;
    }
    state.downloadAllSelectAll = true;
    state.downloadAllSelection = new Set();
  } else {
    state.downloadAllSelectAll = false;
  }
  syncDownloadWorksSelectionDom();
}

export function clearDownloadWorksSelection() {
  state.downloadAllSelection = new Set();
  state.downloadAllSelectAll = false;
  state.lastDownloadWorkSelectedId = null;
  syncDownloadWorksSelectionDom();
}

export function setDownloadWorksFilter(patch) {
  state.downloadAllFilter = { ...(state.downloadAllFilter || {}), ...patch };
}

export async function applyDownloadWorksFilter(patch) {
  setDownloadWorksFilter(patch);
  clearDownloadWorksSelection();
  await loadDownloadAllWorks();
}

export function scheduleDownloadWorksSearch(value) {
  const search = String(value || '');
  if (state.downloadAllSearchTimer) clearTimeout(state.downloadAllSearchTimer);
  state.downloadAllSearchTimer = setTimeout(() => {
    state.downloadAllSearchTimer = null;
    setDownloadWorksFilter({ search });
    clearDownloadWorksSelection();
    loadDownloadAllWorks().catch(() => {});
  }, DOWNLOAD_WORKS_SEARCH_DEBOUNCE_MS);
}

function downloadWorksSelectionText() {
  const total = Number(state.downloadAllWorks?.total || 0);
  if (state.downloadAllSelectAll) {
    return total ? t('已全选当前筛选的 {total} 篇作品', { total }) : '已全选当前筛选的作品';
  }
  const count = selectedDownloadWorks().size;
  if (!count) return '未选择作品';
  return total ? t('已选 {count} 篇（当前筛选共 {total} 篇）', { count, total }) : t('已选 {count} 篇', { count });
}

export function findFolderMatchingDay(node, day, title = '') {
  if (!node || typeof node !== 'object') return null;
  const dayTrim = typeof day === 'string' ? day.trim() : '';
  const dayCompact = dayTrim ? dayTrim.replace(/-/g, '') : '';
  const titleTrim = typeof title === 'string' ? title.trim().toLowerCase() : '';
  if (!dayTrim && !titleTrim) return null;
  const matches = [];
  function walk(curr) {
    if (!curr || typeof curr !== 'object') return;
    const path = String(curr.path || '');
    const name = String(curr.name || '');
    if (path) {
      let priority = 0;
      if (dayTrim) {
        if (name === dayTrim || path === dayTrim) priority = 1;
        else if (name.startsWith(dayTrim)) priority = 2;
        else if (path.split('/').some(p => p === dayTrim || p.startsWith(dayTrim))) priority = 3;
        else if (dayCompact && (name === dayCompact || name.startsWith(dayCompact))) priority = 4;
        else if (name.includes(dayTrim) || path.includes(dayTrim)) priority = 5;
        else if (dayCompact && (name.includes(dayCompact) || path.includes(dayCompact))) priority = 6;
      }
      if (priority) matches.push({ path, priority });
      if (titleTrim.length >= 2) {
        const nl = name.toLowerCase();
        const pl = path.toLowerCase();
        const tp = nl === titleTrim || pl === titleTrim ? 7
          : nl.startsWith(titleTrim) ? 8
          : (nl.includes(titleTrim) || pl.includes(titleTrim) ? 9 : 0);
        if (tp) matches.push({ path, priority: tp });
      }
    }
    if (Array.isArray(curr.children)) for (const child of curr.children) walk(child);
  }
  walk(node);
  if (!matches.length) return null;
  matches.sort((a, b) => a.priority - b.priority || a.path.length - b.path.length);
  return matches[0].path;
}

export async function jumpToDownloadWorkFolder(artistId, day, title = '') {
  const aid = Number(artistId);
  if (!Number.isFinite(aid) || aid <= 0) {
    toast('作品未关联画师', 'warn');
    return;
  }
  if (!day || !String(day).trim()) {
    toast('未找到对应文件夹', 'info');
    return;
  }
  if (!state.artists.length) await loadArtists();
  if (!state.artists.find(item => Number(item.id) === aid)) {
    toast('目标画师不存在', 'error');
    return;
  }
  let folders = state.currentArtist && Number(state.currentArtist.id) === aid && state.folders
    ? state.folders
    : null;
  if (!folders) {
    try { folders = await API.get(`/api/folders?artist_id=${aid}`); } catch { folders = null; }
  }
  const folderPath = findFolderMatchingDay(folders, day, title);
  if (!folderPath) {
    toast('未找到对应文件夹', 'info');
    return;
  }
  state.returnToView = 'downloads';
  applyMode('browse', { skipLoad: true });
  await selectArtist(aid, { loadItems: false });
  selectFolder(folderPath);
}

export async function deliverPostToNetdisk(postId, options = {}) {
  const id = Number(postId);
  if (!Number.isFinite(id)) return null;
  const busyKey = String(id);
  if (!options.force && isActionBusy('netdisk-deliver', busyKey)) return null;
  setActionBusy('netdisk-deliver', busyKey, true);
  let willRetry = false;
  try {
    if (!(await ensureNetdiskDispatchReady())) return null;
    const res = await API.postJson('/api/netdisk/jobs', { post_id: id, ...options });
    if (res.auto_start && res.submitted === false && res.submit_error) {
      toast('已登记网盘任务，但自动提交失败：' + res.submit_error, 'warn');
    } else {
      toast(res.auto_start
        ? '已投递到 JDownloader，任务将自动开始'
        : '已投递到 JDownloader 收集器，请在网盘面板或链接收集器中确认开始', 'info');
    }
    return res;
  } catch (err) {
    const retryResult = confirmNetdiskForceRetry(
      err, () => deliverPostToNetdisk(id, { ...options, force: true }), { alreadyForced: Boolean(options.force) },
    );
    if (retryResult !== undefined) { willRetry = Boolean(retryResult); return retryResult; }
    toast('投递网盘失败：' + (err.message || err), 'error');
    return null;
  } finally {
    if (!willRetry) setActionBusy('netdisk-deliver', busyKey, false);
  }
}

function downloadWorksRowHtml(post) {
  const id = Number(post?.id);
  const title = String(post?.title || post?.post_id || '');
  const stateLabel = downloadPostStateLabel(post?.state);
  const day = String(post?.day || '') || t('无日期');
  const missing = Number(post?.missing_assets || 0);
  const covered = Boolean(post?.date_skipped || post?.state === 'confirmed');
  const isMissing = !covered && (missing > 0 || post?.state === 'pending' || post?.state === 'partial');
  const isComplete = covered || post?.state === 'verified';
  const badgeLabel = post?.date_skipped ? t('已有')
    : isMissing ? (missing > 0 ? t('缺 {missing} 项', { missing }) : (post?.state === 'pending' ? t('未下载') : stateLabel))
    : (isComplete ? t('已齐') : stateLabel);
  const badgeClass = isMissing ? 'is-missing' : (isComplete ? 'is-complete' : '');
  const selected = state.downloadAllSelectAll || selectedDownloadWorks().has(id);
  const target = post?.source_url ? ` href="${escHtml(post.source_url)}" target="_blank" rel="noopener noreferrer"` : '';
  const dayHtml = post?.artist_id && post?.day
    ? `<button class="download-works-day-jump" type="button" data-download-works-jump-artist="${escHtml(String(post.artist_id))}"`
      + ` data-download-works-jump-day="${escHtml(post.day)}" data-download-works-jump-title="${escHtml(post.title || '')}"`
      + ` title="${t('在画库中定位对应文件夹')}">${escHtml(day)}</button>`
    : escHtml(day);
  const hasExt = Boolean(post?.has_external_links);
  const hasDirect = Boolean(post?.has_direct_files || (!hasExt && Number(post?.required_assets || 0) > 0));
  const extCount = Number(post?.external_link_count || 0);
  const extBadge = hasExt
    ? `<span class="download-works-badge is-external" title="${t('这篇作品的外部网盘链接数量')}">`
      + `${extCount > 1 ? t('含网盘资源 {count} 个链接', { count: extCount }) : t('含网盘资源')}</span>` : '';
  const fetchBtn = htmlBtn(
    'btn-ghost', '下载',
    `data-download-works-fetch="${id}" title="${t('按当前选择只下载这篇，不覆盖已有文件')}"`,
  );
  const ndBtn = htmlBtn(
    'btn-ghost', '投递网盘',
    `data-download-works-netdisk="${id}" title="${t('投递至下载器/网盘任务')}"`,
  );
  const actions = hasExt && !hasDirect ? ndBtn : (hasExt ? fetchBtn + ndBtn : fetchBtn);
  return `<div class="download-works-row${selected ? ' is-selected' : ''}" data-download-works-row="${id}">`
    + `<span class="download-works-pick"><input type="checkbox" data-download-works-pick="${id}"`
    + ` aria-label="${t('选择这篇作品')}"${selected ? ' checked' : ''}></span>`
    + `<div class="download-works-main"><div class="download-works-title">`
    + `${target ? `<a${target}>${escHtml(title)}</a>` : escHtml(title)}</div>`
    + `<div class="download-works-meta">${escHtml(String(post?.artist_name || ''))} &#183; ${dayHtml} &#183; `
    + `<span class="download-works-counts">${escHtml(downloadPostCounts(post))}</span></div></div>`
    + `<div class="download-works-side"><span class="download-works-badge ${badgeClass}"`
    + ` data-download-post-state="${escHtml(String(post?.state || ''))}">${escHtml(badgeLabel)}</span>`
    + `${extBadge}${actions}</div></div>`;
}

function renderDownloadAllWorksMeta() {
  setElChecked('#downloadWorksSelectAll', state.downloadAllSelectAll);
  setElText('#downloadWorksSelection', downloadWorksSelectionText());
  syncDownloadWorksFilterControls();
  const total = Number(state.downloadAllWorks?.total || 0);
  setElText('#downloadWorksCount', total ? t('共 {total} 篇作品', { total }) : '');
}

export function renderDownloadAllWorks() {
  renderDownloadAllWorksMeta();
  const list = $('#downloadWorksList');
  if (!list) return;
  const view = state.downloadAllWorks;
  if (!view) {
    list.innerHTML = htmlEmpty('打开这一页即可列出全部作品');
    return;
  }
  if (view.error) {
    list.innerHTML = `<div class="download-works-error">${escHtml(view.error)}</div>`;
    return;
  }
  if (view.loading && !view.posts.length) {
    list.innerHTML = htmlEmpty('读取作品中');
    return;
  }
  if (!view.posts.length) {
    list.innerHTML = htmlEmpty('当前筛选下没有作品');
    return;
  }
  list.innerHTML = view.posts.map(downloadWorksRowHtml).join('');
}

function resolveNetdiskBatchDeliveredCount(job, fallbackTotal = 0) {
  const submitted = Number(job?.submitted_count || 0);
  if (submitted > 0) return submitted;
  return Array.isArray(job?.job_ids) ? job.job_ids.length : Number(fallbackTotal || 0);
}

function buildWorksSelectionPayload(frozen, verb) {
  const emptyMsg = verb === 'deliver' ? '先选中要投递的作品' : '先选中要下载的作品';
  const explicit = Array.isArray(frozen) ? frozen : null;
  if (frozen === undefined || (explicit && !explicit.length)) {
    toast(emptyMsg, 'warn');
    return null;
  }
  if (!explicit && !downloadWorksFilterActive()) {
    toast(
      verb === 'deliver'
        ? '先选中要投递的作品，或先按画师、日期、状态筛选'
        : '先选中要下载的作品，或先按画师、日期、状态筛选',
      'warn',
    );
    return null;
  }
  return {
    explicit,
    works: explicit
      ? { post_ids: downloadIdList(explicit), file_ids: [] }
      : {
        post_ids: [],
        file_ids: [],
        filter: downloadWorksFilter(),
        subscription_id: downloadWorksSubscriptionId(),
      },
  };
}

async function deliverSingleExternalPost(postId) {
  const singleRes = await deliverPostToNetdisk(postId);
  if (singleRes) {
    clearDownloadWorksSelection();
    await loadDownloadAllWorks();
  }
  return singleRes;
}

async function startDirectSelection(requestId, works) {
  const selection = await API.postJson('/api/pawchive/selections', {
    request_id: requestId, ...works,
  });
  const attempt = await API.postJson('/api/pawchive/attempts', {
    selection_id: selection.selection_id, request_id: requestId,
  });
  return { selection, attempt };
}

async function deliverExternalBatch(externalPosts, confirmMessage) {
  if (!window.confirm(confirmMessage) || !(await ensureNetdiskDispatchReady())) return null;
  const job = await API.postJson('/api/netdisk/jobs', { post_ids: externalPosts });
  const delivered = resolveNetdiskBatchDeliveredCount(job, externalPosts.length);
  const skippedCount = Array.isArray(job?.skipped) ? job.skipped.length : 0;
  if (delivered === 0 && skippedCount > 0) {
    toast(t('所选 {skippedCount} 篇作品已有进行中网盘任务，已跳过', { skippedCount }), 'warn');
  } else {
    const skippedSuffix = skippedCount > 0 ? t('（跳过 {skippedCount} 篇）', { skippedCount }) : '';
    toast(t('已投递网盘：{delivered} 篇作品{skippedSuffix}', { delivered, skippedSuffix }), 'info');
  }
  clearDownloadWorksSelection();
  await loadDownloadAllWorks();
  return job;
}

export async function downloadWorksSelection(frozen, options = {}) {
  if (isActionBusy('downloadSelection')) return null;
  const built = buildWorksSelectionPayload(frozen, 'download');
  if (!built) return null;
  const { explicit, works } = built;
  const requestId = newDownloadRequestId();
  let result = null;
  await runBusyAction('downloadSelection', async () => {
    const preview = await API.postJson('/api/pawchive/selections/preview', { request_id: '', ...works });
    const direct = Number(preview?.resources || 0);
    const externalPosts = Array.isArray(preview?.external_posts) ? preview.external_posts : [];
    if (!explicit && preview?.truncated && (!direct || externalPosts.length > 0)) {
      toast('筛选结果超过单批上限，请缩小筛选范围后重试', 'warn');
      return;
    }
    if (!direct && !externalPosts.length) {
      toast('所选作品没有可下载的文件或外链', 'warn');
      return;
    }

    if (!direct && externalPosts.length > 0) {
      result = explicit && explicit.length === 1
        ? await deliverSingleExternalPost(explicit[0])
        : await deliverExternalBatch(
          externalPosts,
          t('已选择 {externalPosts} 篇作品（均无直连文件），将投递至网盘下载器。是否继续？', {
            externalPosts: externalPosts.length,
          }),
        );
      return;
    }

    if (!options.directOnly && direct > 0 && externalPosts.length > 0) {
      const total = explicit ? explicit.length : Number(preview?.posts || 0);
      const directPosts = preview?.plans
        ? preview.plans.filter(p => p.resources?.length > 0).length
        : (total - externalPosts.length);
      const extLen = externalPosts.length;
      const confirmMsg = total
        ? (directPosts > 0
          ? t('已选择 {total} 篇作品：{directPosts} 篇将下载直连文件（共 {direct} 个），{external} 篇将投递至网盘下载器。是否继续？', {
            total, directPosts, direct, external: extLen,
          })
          : t('已选择 {total} 篇作品：将下载直连文件（共 {direct} 个），{external} 篇将投递至网盘下载器。是否继续？', {
            total, direct, external: extLen,
          }))
        : (directPosts > 0
          ? t('已选择作品：{directPosts} 篇将下载直连文件（共 {direct} 个），{external} 篇将投递至网盘下载器。是否继续？', {
            directPosts, direct, external: extLen,
          })
          : t('已选择作品：将下载直连文件（共 {direct} 个），{external} 篇将投递至网盘下载器。是否继续？', {
            direct, external: extLen,
          }));
      if (!window.confirm(confirmMsg)) return;
      let attempt = null;
      try {
        ({ attempt } = await startDirectSelection(requestId, works));
      } catch (e) {
        toast('发起直连下载失败：' + errMsg(e), 'error');
      }
      let job = null;
      if (await ensureNetdiskDispatchReady()) {
        try {
          job = await API.postJson('/api/netdisk/jobs', { post_ids: externalPosts });
        } catch (e) {
          toast('投递网盘失败：' + errMsg(e), 'error');
        }
      }
      const parts = [];
      if (attempt) {
        parts.push(t('直连下载 {Number} 篇（{Number2} 个文件）', {
          Number: Number(attempt.posts || 0),
          Number2: Number(attempt.resources || 0),
        }));
      }
      if (job) {
        const delivered = resolveNetdiskBatchDeliveredCount(job, extLen);
        parts.push(t('网盘投递 {resolveNetdiskBatchDeliveredCount} 篇', {
          resolveNetdiskBatchDeliveredCount: delivered,
        }));
      }
      if (parts.length) toast(t('已发起：{parts}', { parts: parts.join('，') }), 'info');
      clearDownloadWorksSelection();
      await loadDownloadAllWorks();
      result = { attempt, job };
      return;
    }

    const { selection, attempt } = await startDirectSelection(requestId, works);
    logUiAction('download_selection_start', {
      posts: Number(attempt.posts || 0),
      resources: Number(attempt.resources || 0),
      filtered: !explicit,
    });
    toast(
      selection.truncated
        ? t('当前筛选的作品超过一次能冻结的数量，本次只创建了前 {Number} 篇的任务，其余请再点一次', {
          Number: Number(selection.matched || 0),
        })
        : t('已发起下载：{Number} 篇，{Number2} 个文件', {
          Number: Number(attempt.posts || 0),
          Number2: Number(attempt.resources || 0),
        }),
      selection.truncated ? 'warn' : 'info',
    );
    clearDownloadWorksSelection();
    await loadDownloadAllWorks();
    result = attempt;
  }, {
    silentAbort: false,
    errorToast: e => '发起下载失败：' + errMsg(e),
    onFinally: () => { try { renderDownloadAllWorks(); } catch {} },
  });
  return result;
}

export async function downloadWorksPost(postId) {
  const id = Number(postId);
  return Number.isFinite(id) ? downloadWorksSelection([id], { directOnly: true }) : null;
}

export async function downloadWorksNetdiskSelection(frozen) {
  if (isActionBusy('downloadSelection') || isActionBusy('downloadNetdiskSelection')) return null;
  const built = buildWorksSelectionPayload(frozen, 'deliver');
  if (!built) return null;
  const { explicit, works } = built;
  let result = null;
  await runBusyAction('downloadNetdiskSelection', async () => {
    const preview = await API.postJson('/api/pawchive/selections/preview', {
      request_id: '', ...works,
    });
    const externalPosts = Array.isArray(preview?.external_posts) ? preview.external_posts : [];
    if (!explicit && preview?.truncated) {
      toast('筛选结果超过单批上限，请缩小筛选范围后重试', 'warn');
      return;
    }
    if (!externalPosts.length) {
      toast('所选作品没有可投递的网盘链接', 'warn');
      return;
    }
    result = explicit && explicit.length === 1 && externalPosts.length === 1
      ? await deliverSingleExternalPost(externalPosts[0])
      : await deliverExternalBatch(
        externalPosts,
        t('已选择 {externalPosts} 篇含网盘链接的作品，将投递至网盘下载器。是否继续？', {
          externalPosts: externalPosts.length,
        }),
      );
  }, {
    button: '#downloadWorksNetdiskBtn',
    busyText: '投递中',
    silentAbort: false,
    errorToast: e => '投递网盘失败：' + errMsg(e),
  });
  return result;
}
