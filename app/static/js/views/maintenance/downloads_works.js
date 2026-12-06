// Maintenance downloads all-works cursor list, filters, artist combobox, and batch dispatch.

import { API } from '../../api.js';
import { state, isActionBusy, setActionBusy } from '../../store.js';
import {
  $, escHtml, isAbortError, prepareSearchQuery, preparedSearchMatches, setHtmlIfChanged,
} from '../../utils.js';
import { toast, logUiAction } from '../../logging.js';
import { t } from '../../i18n.js';
import { applyMode } from '../../events.js';
import { createComboboxController } from '../../combobox.js';
import { loadArtists, selectArtist } from '../../router.js';
import { selectFolder } from '../sidebar.js';
import { ensureNetdiskDispatchReady, confirmNetdiskForceRetry } from './netdisk.js';
import { downloadArtistRows } from './downloads.js';
import {
  downloadIdList, newDownloadRequestId, downloadPostCounts, downloadPostStateLabel,
} from './downloads_calendar.js';

// The 全部作品 view is one page at a time with a cursor, like the API's own
// contract: the cursor is the sort key, so a work discovered while the user reads
// cannot shift the pages already read.
export const DOWNLOAD_WORKS_PAGE_SIZE = 50;

// How long after the last keystroke the search filter re-reads. The list is a
// request per keystroke otherwise, and each one re-derives per-row evidence.
const DOWNLOAD_WORKS_SEARCH_DEBOUNCE_MS = 300;

// ---- 全部作品：跨订阅的稳定游标列表与跨页选择 ----
//
// The per-subscription day lists answer "what is this creator missing"; this view
// answers "what is in the library at all", which is the question a manual
// snapshot is made from. It is the same API the panel's other lists use
// (`/api/pawchive/posts` → `list_artist_posts_page`), so the total, the cursor and
// the state column are the backend's, not a second interpretation of them.
//
// Selection is two different things and the panel keeps them apart: a set of
// explicitly ticked works, and "all works of the current filter". The second is
// not a set of ids — it is the filter, which is why the request that freezes it
// sends the filter rather than the thousands of ids it stands for.

function selectedDownloadWorks() {
  return state.downloadAllSelection instanceof Set ? state.downloadAllSelection : new Set();
}

// Whether the 全部作品 view is narrowed at all. Selection lives under the filter,
// so what the view knows is a selection *of this filter* and nothing else.
export function downloadWorksFilterActive() {
  const filter = downloadWorksFilter();
  return Boolean(
    filter.day || filter.state || filter.search || filter.artist_id || downloadWorksSubscriptionId()
  );
}

export function downloadWorksSelected() {
  return state.downloadAllSelectAll ? null : [...selectedDownloadWorks()];
}

export function downloadWorksSelectAllActive() {
  return Boolean(state.downloadAllSelectAll);
}

// The filter the list is showing, in the shape the API takes. Kept as one
// function so the request that reads the list and the request that freezes it
// cannot describe two different filters.
export function downloadWorksFilter() {
  const filter = state.downloadAllFilter || {};
  const text = value => {
    const trimmed = String(value || '').trim();
    return trimmed ? trimmed : null;
  };
  return {
    day: text(filter.day),
    state: text(filter.state),
    search: text(filter.search),
    artist_id: Number.isFinite(Number(filter.artistId)) && filter.artistId ? Number(filter.artistId) : null,
  };
}

function downloadWorksSubscriptionId() {
  const value = Number(state.downloadAllFilter?.subscriptionId);
  return Number.isFinite(value) && value ? value : null;
}

export function downloadWorksQuery(cursor, limit = DOWNLOAD_WORKS_PAGE_SIZE) {
  const filter = downloadWorksFilter();
  const parts = [`limit=${encodeURIComponent(String(limit))}`];
  const subscriptionId = downloadWorksSubscriptionId();
  if (subscriptionId) parts.push(`subscription_id=${encodeURIComponent(String(subscriptionId))}`);
  if (filter.day) parts.push(`day=${encodeURIComponent(filter.day)}`);
  if (filter.state) parts.push(`state=${encodeURIComponent(filter.state)}`);
  if (filter.search) parts.push(`search=${encodeURIComponent(filter.search)}`);
  if (filter.artist_id) parts.push(`artist_id=${encodeURIComponent(String(filter.artist_id))}`);
  if (cursor) parts.push(`cursor=${encodeURIComponent(cursor)}`);
  return '/api/pawchive/posts?' + parts.join('&');
}

export function downloadWorksDayPosts(result) {
  return Array.isArray(result?.posts) ? result.posts : [];
}

function downloadWorksArtistQuery() {
  return String($('#downloadWorksArtistInput')?.value || '').trim().toLowerCase();
}

function matchingDownloadWorksArtists(limit = 500) {
  const query = downloadWorksArtistQuery();
  const artists = Array.isArray(state.downloadArtists) ? state.downloadArtists : [];
  const rows = artists.filter(artist => artist && (artist.id || artist.name));
  if (!query) return limit ? rows.slice(0, limit) : rows;
  const prepared = prepareSearchQuery(query);
  const cap = limit || rows.length;
  const out = [];
  for (let i = 0; i < rows.length; i += 1) {
    const artist = rows[i];
    if (preparedSearchMatches(prepared, artist.name, artist.path, artist.id, artist.search_text)) {
      out.push(artist);
      if (out.length >= cap) break;
    }
  }
  return out;
}

export function renderDownloadWorksArtistCombo() {
  const input = $('#downloadWorksArtistInput');
  const hidden = $('#downloadWorksArtist');
  const listbox = $('#downloadWorksArtistListbox');
  if (!input || !hidden || !listbox) return;
  const matches = matchingDownloadWorksArtists();
  const picked = String(hidden.value || '');
  if (picked && !matches.some(artist => String(artist.id) === picked)) {
    const artist = downloadArtistRows().find(row => String(row.id) === picked);
    if (artist) matches.unshift(artist);
  }
  const allSelected = !picked ? ' active' : '';
  listbox.innerHTML = `<li role="option" data-download-works-artist-value="" class="${allSelected}">全部画师</li>`
    + matches.map(artist => {
      const name = String(artist.name || artist.path || artist.id);
      const idStr = String(artist.id);
      const selected = picked === idStr ? ' active' : '';
      return `<li role="option" data-i18n-skip data-i18n-skip-subtree data-download-works-artist-value="${escHtml(idStr)}" class="${selected}" title="${escHtml(name)}">${escHtml(name)}</li>`;
    }).join('');
  downloadWorksArtistCombo.reset();
}

export function openDownloadWorksArtistCombo() {
  const input = $('#downloadWorksArtistInput');
  const listbox = $('#downloadWorksArtistListbox');
  if (!input || !listbox) return;
  renderDownloadWorksArtistCombo();
  listbox.hidden = false;
  input.setAttribute('aria-expanded', 'true');
}

export function closeDownloadWorksArtistCombo() {
  const input = $('#downloadWorksArtistInput');
  const listbox = $('#downloadWorksArtistListbox');
  if (!input || !listbox) return;
  downloadWorksArtistCombo.reset();
  listbox.hidden = true;
  input.setAttribute('aria-expanded', 'false');
}

const downloadWorksArtistCombo = createComboboxController({
  getInput: () => $('#downloadWorksArtistInput'),
  getListbox: () => $('#downloadWorksArtistListbox'),
  getOptions: () => {
    const listbox = $('#downloadWorksArtistListbox');
    return listbox ? Array.from(listbox.querySelectorAll('[data-download-works-artist-value]')) : [];
  },
  isOpen: () => {
    const listbox = $('#downloadWorksArtistListbox');
    return Boolean(listbox && !listbox.hidden);
  },
  open: openDownloadWorksArtistCombo,
  close: closeDownloadWorksArtistCombo,
  onSelect: option => {
    pickDownloadWorksArtist(option.dataset.downloadWorksArtistValue, option.textContent);
  },
  idPrefix: 'download-works-artist-option-',
});

export function moveDownloadWorksArtistComboActive(step) {
  return downloadWorksArtistCombo.move(step);
}

export function selectActiveDownloadWorksArtistCombo() {
  const listbox = $('#downloadWorksArtistListbox');
  if (!listbox || listbox.hidden) return false;
  return downloadWorksArtistCombo.selectActive();
}

export function pickDownloadWorksArtist(value, label) {
  const hidden = $('#downloadWorksArtist');
  const input = $('#downloadWorksArtistInput');
  if (!hidden || !input) return;
  const idStr = String(value || '');
  hidden.value = idStr;
  if (!idStr) {
    input.value = '';
  } else {
    const artist = downloadArtistRows().find(row => String(row.id) === idStr);
    input.value = String(label || artist?.name || artist?.path || idStr);
  }
  closeDownloadWorksArtistCombo();
  applyDownloadWorksFilter({artistId: idStr ? Number(idStr) : null});
}

// Keep the filter controls showing the filter that is actually in force: a
// debounced search or a programmatic change updates state, and a control that
// kept the old value would describe a different list than the one on screen.
// The search box is left alone while it has focus, so a re-render never moves the
// caret to the end of a field the user is typing in.
function syncDownloadWorksFilterControls(searchFocused = false) {
  const filter = state.downloadAllFilter || {};
  const search = $('#downloadWorksSearch');
  if (search && !searchFocused) search.value = String(filter.search || '');
  const day = $('#downloadWorksDay');
  if (day) day.value = String(filter.day || '');
  const stateSelect = $('#downloadWorksState');
  if (stateSelect) stateSelect.value = String(filter.state || '');
  const artist = $('#downloadWorksArtist');
  const artistInput = $('#downloadWorksArtistInput');
  if (artist) {
    const wanted = filter.artistId ? String(filter.artistId) : '';
    if (artist.tagName === 'SELECT') {
      const options = downloadArtistRows()
        .map(row => `<option value="${escHtml(String(row.id))}">${escHtml(String(row.name || row.path || row.id))}</option>`)
        .join('');
      setHtmlIfChanged(artist, `<option value="">全部画师</option>${options}`);
      artist.value = wanted;
      if (artist.value !== wanted) artist.value = '';
    } else {
      artist.value = wanted;
    }
    if (artistInput && document.activeElement !== artistInput) {
      if (wanted) {
        const artistRow = downloadArtistRows().find(row => String(row.id) === wanted);
        artistInput.value = artistRow ? String(artistRow.name || artistRow.path || artistRow.id) : wanted;
      } else {
        artistInput.value = '';
      }
    }
  }
}

// Re-read the first page, or append the next one.
//
// The read is a refresh, not a filter change: a selection already made is kept,
// and only a work the active filter no longer holds is dropped from it. Clearing
// the selection here instead would undo a cross-page choice every time a
// download finished and the list re-read itself.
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
  if (cursor && previous.length > 0) {
    renderDownloadAllWorksMeta();
  } else {
    renderDownloadAllWorks();
  }
  // Give each read its own identity, even when it repeats the same query or
  // returns to an earlier filter. Comparing URLs lets an older response win.
  const request = {query: downloadWorksQuery(cursor)};
  state.downloadAllWorksRequest = request;
  let appendedPosts = null;
  let failed = false;
  try {
    const fetchOptions = options.signal ? {signal: options.signal} : {};
    const result = await API.get(request.query, fetchOptions);
    if (state.downloadAllWorksRequest !== request) return;
    const posts = downloadWorksDayPosts(result);
    let merged = posts;
    if (cursor) {
      const seenIds = new Set(previous.map(row => Number(row.id)));
      const uniqueNext = posts.filter(post => !seenIds.has(Number(post.id)));
      merged = [...previous, ...uniqueNext];
      appendedPosts = uniqueNext;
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
    if (isAbortError(error)) return;
    if (state.downloadAllWorksRequest !== request) return;
    failed = true;
    state.downloadAllWorks = {
      ...(state.downloadAllWorks || {}),
      loading: false,
      error: '读取作品失败：' + (error.message || error),
    };
  } finally {
    if (state.downloadAllWorksRequest === request) {
      state.downloadAllWorks = {...state.downloadAllWorks, loading: false};
      const list = $('#downloadWorksList');
      const canAppend = !failed
        && Array.isArray(appendedPosts)
        && previous.length > 0
        && list
        && typeof list.insertAdjacentHTML === 'function'
        && (typeof list.querySelector !== 'function' || Boolean(list.querySelector('[data-download-works-row]')));
      if (canAppend) {
        if (appendedPosts.length > 0) {
          list.insertAdjacentHTML('beforeend', appendedPosts.map(downloadWorksRowHtml).join(''));
        }
        renderDownloadAllWorksMeta();
      } else {
        renderDownloadAllWorks();
      }
    }
  }
}

export function loadMoreDownloadWorks() {
  const cursor = state.downloadAllWorks?.next_cursor;
  if (!cursor) return undefined;
  return loadDownloadAllWorks({cursor});
}

// Selection lives under the filter, so a ticked work only survives while a
// narrower filter still contains it. When the filter is the whole list, a work
// that fell out of it is gone: applying it later would fetch something the user
// can no longer see in the list they selected from.
function pruneDownloadWorksSelection(rows) {
  const filterActive = downloadWorksFilterActive();
  if (!filterActive || !state.downloadAllSelection?.size) return;
  const visible = new Set((Array.isArray(rows) ? rows : []).map(row => Number(row.id)));
  const kept = new Set([...selectedDownloadWorks()].filter(id => visible.has(Number(id))));
  if (kept.size !== state.downloadAllSelection.size) state.downloadAllSelection = kept;
}

// Read the list because the panel was opened, not because a tick fired. The
// revision makes "opened" idempotent while a refresh is already in flight: two
// loaders racing on one view re-read once, not twice.
export function openDownloadAllWorks() {
  state.downloadAllWorksRevision = Number(state.downloadAllWorksRevision || 0) + 1;
  if (state.downloadAllWorksLoadedRevision === state.downloadAllWorksRevision) return undefined;
  state.downloadAllWorksLoadedRevision = state.downloadAllWorksRevision;
  return loadDownloadAllWorks();
}

function syncDownloadWorksSelectionDom(changedPostId = null) {
  const selectAll = $('#downloadWorksSelectAll');
  const selectionEl = $('#downloadWorksSelection');
  const list = $('#downloadWorksList');
  if (selectAll) selectAll.checked = Boolean(state.downloadAllSelectAll);
  if (selectionEl) selectionEl.textContent = downloadWorksSelectionText();
  if (!list || typeof list.querySelectorAll !== 'function') {
    renderDownloadAllWorks();
    return;
  }
  const selectedIds = selectedDownloadWorks();
  const allSelected = Boolean(state.downloadAllSelectAll);
  if (changedPostId != null && !allSelected && typeof list.querySelector === 'function') {
    const row = list.querySelector(`[data-download-works-row="${Number(changedPostId)}"]`);
    if (row) {
      const isSelected = selectedIds.has(Number(changedPostId));
      row.classList.toggle('is-selected', isSelected);
      const checkbox = typeof row.querySelector === 'function'
        ? row.querySelector('[data-download-works-pick]')
        : null;
      if (checkbox) checkbox.checked = isSelected;
      return;
    }
  }
  const rows = list.querySelectorAll('[data-download-works-row]');
  if (!rows || rows.length === 0) {
    renderDownloadAllWorks();
    return;
  }
  rows.forEach(row => {
    const id = Number(row.dataset?.downloadWorksRow);
    const isSelected = allSelected || selectedIds.has(id);
    row.classList.toggle('is-selected', isSelected);
    const checkbox = typeof row.querySelector === 'function'
      ? row.querySelector('[data-download-works-pick]')
      : null;
    if (checkbox) checkbox.checked = isSelected;
  });
}

export function toggleDownloadWorkSelection(postId, selected, options = {}) {
  const id = Number(postId);
  if (!Number.isFinite(id)) return;
  if (state.downloadAllSelectAll) {
    if (!selected) {
      toast('已全选当前筛选；如需排除个别作品，请先取消「全选当前筛选」再逐项勾选', 'info');
    }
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
      const start = Math.min(prevIdx, currIdx);
      const end = Math.max(prevIdx, currIdx);
      for (let i = start; i <= end; i += 1) {
        const rowId = Number(posts[i]?.id);
        if (Number.isFinite(rowId)) {
          if (selected) next.add(rowId);
          else next.delete(rowId);
        }
      }
    } else if (selected) {
      next.add(id);
    } else {
      next.delete(id);
    }
  } else if (selected) {
    next.add(id);
  } else {
    next.delete(id);
  }
  state.lastDownloadWorkSelectedId = id;
  state.downloadAllSelection = next;
  if (state.downloadAllSelectAll) state.downloadAllSelectAll = false;
  syncDownloadWorksSelectionDom(rangeToggled ? null : id);
}

// 全选当前筛选 is the filter, not a page: the checkbox says so in its own label,
// and the counter below it names the works it covers so a click that selected
// more than the user could see is never silent.
export function toggleDownloadWorksSelectAll(selected) {
  if (selected) {
    const loaded = state.downloadAllWorks?.posts?.length || 0;
    if (!loaded) {
      toast('当前筛选下没有可选择的作品', 'warn');
      return;
    }
    // Selecting "all of this filter" with no filter means "every work in the
    // library", which `downloadWorksSelection` refuses on purpose (an
    // accidental click must not queue the whole library). Offer the two real
    // ways to proceed instead of showing a selection the download button then
    // rejects.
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

// Clear both halves of the selection and redraw: the checkbox, the counter and
// the row highlights are the only places the state is visible, so a clear that
// left them showing the old selection would be a lie the next click acts on.
export function clearDownloadWorksSelection() {
  state.downloadAllSelection = new Set();
  state.downloadAllSelectAll = false;
  state.lastDownloadWorkSelectedId = null;
  syncDownloadWorksSelectionDom();
}

export function setDownloadWorksFilter(patch) {
  state.downloadAllFilter = {...(state.downloadAllFilter || {}), ...patch};
}

// A filter change re-reads from the first page with the cursor dropped, and drops
// the selection with it: the rows a user selected may not be in the new result at
// all, and a selection that silently keeps them is worse than one that clears.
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
    setDownloadWorksFilter({search});
    clearDownloadWorksSelection();
    // The typed value is already in state; only the read is deferred.
    loadDownloadAllWorks().catch(() => {});
  }, DOWNLOAD_WORKS_SEARCH_DEBOUNCE_MS);
}

function downloadWorksSelectionText() {
  const view = state.downloadAllWorks || {};
  const total = Number(view.total || 0);
  if (state.downloadAllSelectAll) {
    return total ? `${t('已全选当前筛选的 {total} 篇作品', {total: total})}` : '已全选当前筛选的作品';
  }
  const count = selectedDownloadWorks().size;
  if (!count) return '未选择作品';
  return total ? `${t('已选 {count} 篇（当前筛选共 {total} 篇）', {count: count, total: total})}` : `${t('已选 {count} 篇', {count: count})}`;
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
    const nameLower = name.toLowerCase();
    const pathLower = path.toLowerCase();
    if (path) {
      if (dayTrim) {
        if (name === dayTrim || path === dayTrim) {
          matches.push({path, priority: 1});
        } else if (name.startsWith(dayTrim)) {
          matches.push({path, priority: 2});
        } else if (path.split('/').some(p => p === dayTrim || p.startsWith(dayTrim))) {
          matches.push({path, priority: 3});
        } else if (dayCompact && (name === dayCompact || name.startsWith(dayCompact))) {
          matches.push({path, priority: 4});
        } else if (name.includes(dayTrim) || path.includes(dayTrim)) {
          matches.push({path, priority: 5});
        } else if (dayCompact && (name.includes(dayCompact) || path.includes(dayCompact))) {
          matches.push({path, priority: 6});
        }
      }
      if (titleTrim && titleTrim.length >= 2) {
        if (nameLower === titleTrim || pathLower === titleTrim) {
          matches.push({path, priority: 7});
        } else if (nameLower.startsWith(titleTrim)) {
          matches.push({path, priority: 8});
        } else if (nameLower.includes(titleTrim) || pathLower.includes(titleTrim)) {
          matches.push({path, priority: 9});
        }
      }
    }
    if (Array.isArray(curr.children)) {
      for (const child of curr.children) walk(child);
    }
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
  const artist = state.artists.find(item => Number(item.id) === aid);
  if (!artist) {
    toast('目标画师不存在', 'error');
    return;
  }

  let folders = (state.currentArtist && Number(state.currentArtist.id) === aid && state.folders)
    ? state.folders
    : null;
  if (!folders) {
    try {
      folders = await API.get(`/api/folders?artist_id=${aid}`);
    } catch {
      folders = null;
    }
  }

  const folderPath = findFolderMatchingDay(folders, day, title);
  if (!folderPath) {
    toast('未找到对应文件夹', 'info');
    return;
  }

  state.returnToView = 'downloads';
  applyMode('browse', {skipLoad: true});
  await selectArtist(aid, {loadItems: false});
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
    const payload = { post_id: id, ...options };
    const res = await API.postJson('/api/netdisk/jobs', payload);
    if (res.auto_start && res.submitted === false && res.submit_error) {
      toast('已登记网盘任务，但自动提交失败：' + res.submit_error, 'warn');
    } else if (res.auto_start) {
      toast('已投递到 JDownloader，任务将自动开始', 'info');
    } else {
      toast('已投递到 JDownloader 收集器，请在网盘面板或链接收集器中确认开始', 'info');
    }
    return res;
  } catch (err) {
    const retryResult = confirmNetdiskForceRetry(
      err,
      () => deliverPostToNetdisk(id, { ...options, force: true }),
      { alreadyForced: Boolean(options.force) },
    );
    if (retryResult !== undefined) {
      // Three-valued helper: undefined = not a 409, null = the operator
      // declined the retry, Promise = a retry is running. Only a running retry
      // keeps the busy key (the nested call owns and releases it); declining
      // must release it here, or the row's button stays dead until a reload.
      willRetry = Boolean(retryResult);
      return retryResult;
    }
    toast('投递网盘失败：' + (err.message || err), 'error');
    return null;
  } finally {
    if (!willRetry) {
      setActionBusy('netdisk-deliver', busyKey, false);
    }
  }
}

function downloadWorksRowHtml(post) {
  const id = Number(post?.id);
  const title = String(post?.title || post?.post_id || '');
  const stateLabel = downloadPostStateLabel(post?.state);
  const artist = String(post?.artist_name || '');
  const day = String(post?.day || '') || t('无日期');
  const missing = Number(post?.missing_assets || 0);
  const covered = Boolean(post?.date_skipped || post?.state === 'confirmed');
  const isMissing = !covered && (missing > 0 || post?.state === 'pending' || post?.state === 'partial');
  const isComplete = covered || post?.state === 'verified';
  const badgeLabel = post?.date_skipped ? t('已有') : isMissing
    ? (missing > 0 ? `${t('缺 {missing} 项', {missing: missing})}` : (post?.state === 'pending' ? t('未下载') : stateLabel))
    : (isComplete ? t('已齐') : stateLabel);
  const badgeClass = isMissing ? 'is-missing' : (isComplete ? 'is-complete' : '');
  const counts = downloadPostCounts(post);
  const selected = state.downloadAllSelectAll || selectedDownloadWorks().has(id);
  const current = String(post?.state || '');
  const target = post?.source_url ? ` href="${escHtml(post.source_url)}" target="_blank" rel="noopener noreferrer"` : '';
  const dayText = escHtml(day);
  const dayHtml = post?.artist_id && post?.day
    ? `<button class="download-works-day-jump" type="button" data-download-works-jump-artist="${escHtml(String(post.artist_id))}" data-download-works-jump-day="${escHtml(post.day)}" data-download-works-jump-title="${escHtml(post.title || '')}" title="${t('在画库中定位对应文件夹')}">${dayText}</button>`
    : dayText;

  const hasExt = Boolean(post?.has_external_links);
  const hasDirect = Boolean(post?.has_direct_files || (!post?.has_external_links && Number(post?.required_assets || 0) > 0));
  const extCount = Number(post?.external_link_count || 0);
  const extBadge = hasExt
    ? `<span class="download-works-badge is-external" title="${t('这篇作品的外部网盘链接数量')}">${extCount > 1 ? t('含网盘资源 {count} 个链接', {count: extCount}) : t('含网盘资源')}</span>`
    : '';
  let actionButtons = '';
  if (hasExt && !hasDirect) {
    actionButtons = `<button class="btn btn-ghost" type="button" data-download-works-netdisk="${id}" title="${t('投递至下载器/网盘任务')}">投递网盘</button>`;
  } else if (hasExt && hasDirect) {
    actionButtons = `<button class="btn btn-ghost" type="button" data-download-works-fetch="${id}" title="${t('按当前选择只下载这篇，不覆盖已有文件')}">下载</button>
      <button class="btn btn-ghost" type="button" data-download-works-netdisk="${id}" title="${t('投递至下载器/网盘任务')}">投递网盘</button>`;
  } else {
    actionButtons = `<button class="btn btn-ghost" type="button" data-download-works-fetch="${id}" title="${t('按当前选择只下载这篇，不覆盖已有文件')}">下载</button>`;
  }

  return `
      <div class="download-works-row${selected ? ' is-selected' : ''}" data-download-works-row="${id}">
        <span class="download-works-pick">
          <input type="checkbox" data-download-works-pick="${id}" aria-label="${t('选择这篇作品')}" ${selected ? 'checked' : ''}>
        </span>
        <div class="download-works-main">
          <div class="download-works-title">${target ? `<a${target}>${escHtml(title)}</a>` : escHtml(title)}</div>
          <div class="download-works-meta">${escHtml(artist)} &#183; ${dayHtml} &#183; <span class="download-works-counts">${escHtml(counts)}</span></div>
        </div>
        <div class="download-works-side">
          <span class="download-works-badge ${badgeClass}" data-download-post-state="${escHtml(current)}">${escHtml(badgeLabel)}</span>
          ${extBadge}
          ${actionButtons}
        </div>
      </div>`;
}

function renderDownloadAllWorksMeta() {
  const countEl = $('#downloadWorksCount');
  const selectionEl = $('#downloadWorksSelection');
  const selectAll = $('#downloadWorksSelectAll');
  const view = state.downloadAllWorks;
  if (selectAll) selectAll.checked = Boolean(state.downloadAllSelectAll);
  if (selectionEl) selectionEl.textContent = downloadWorksSelectionText();
  syncDownloadWorksFilterControls();
  if (countEl) {
    const total = Number(view?.total || 0);
    countEl.textContent = total ? `${t('共 {total} 篇作品', {total: total})}` : '';
  }
}

export function renderDownloadAllWorks() {
  renderDownloadAllWorksMeta();
  const list = $('#downloadWorksList');
  const view = state.downloadAllWorks;
  if (!list) return;
  if (!view) {
    list.innerHTML = '<div class="move-empty small">打开这一页即可列出全部作品</div>';
    return;
  }
  if (view.error) {
    list.innerHTML = `<div class="download-works-error">${escHtml(view.error)}</div>`;
    return;
  }
  if (view.loading && !view.posts.length) {
    list.innerHTML = '<div class="move-empty small">读取作品中</div>';
    return;
  }
  if (!view.posts.length) {
    list.innerHTML = '<div class="move-empty small">当前筛选下没有作品</div>';
    return;
  }
  list.innerHTML = view.posts.map(downloadWorksRowHtml).join('');
}

// Freeze what the 全部作品 view has selected and run it.
//
// The argument is the view's own answer to "what is selected now": an array of
// ids when works were ticked, and `null` when the selection is the filter itself
// (`downloadWorksSelected()` returns exactly that). `undefined` means nothing was
// selected at all, which is refused rather than read as "the whole library".
//
// `frozen` is either the explicit id list or the filter. The filter form is what
// makes "全选当前筛选" one request instead of a body holding every id behind it,
// and the backend's answer says when the filter held more than one request may
// freeze — that is reported rather than passed over, because a snapshot holding a
// silent prefix of the filter is a request the user cannot verify.
function resolveNetdiskBatchDeliveredCount(job, fallbackTotal = 0) {
  const submitted = Number(job?.submitted_count || 0);
  if (submitted > 0) return submitted;
  if (Array.isArray(job?.job_ids)) return job.job_ids.length;
  return Number(fallbackTotal || 0);
}

export async function downloadWorksSelection(frozen, options = {}) {
  if (isActionBusy('downloadSelection')) return null;
  if (frozen === undefined) {
    toast('先选中要下载的作品', 'warn');
    return null;
  }
  const explicit = Array.isArray(frozen) ? frozen : null;
  if (explicit && !explicit.length) {
    toast('先选中要下载的作品', 'warn');
    return null;
  }
  // An empty filter is the whole list, so the button cannot reach it by accident:
  // without this, "nothing selected, nothing filtered" would silently mean "every
  // work in the library".
  if (!explicit && !downloadWorksFilterActive()) {
    toast('先选中要下载的作品，或先按画师、日期、状态筛选', 'warn');
    return null;
  }
  setActionBusy('downloadSelection', '', true);
  const requestId = newDownloadRequestId();
  const works = explicit
    ? {post_ids: downloadIdList(explicit), file_ids: []}
    : {post_ids: [], file_ids: [], filter: downloadWorksFilter(), subscription_id: downloadWorksSubscriptionId()};
  try {
    const preview = await API.postJson('/api/pawchive/selections/preview', {
      request_id: '',
      ...works,
    });
    const direct = Number(preview?.resources || 0);
    const externalPosts = Array.isArray(preview?.external_posts) ? preview.external_posts : [];
    // A truncated filter is safe for the pure-direct path because its durable
    // selection reports the cap. Netdisk posts are sent as an explicit id list,
    // so a truncated preview would silently omit the rest of the filter.
    if (!explicit && preview?.truncated && (!direct || externalPosts.length > 0)) {
      toast('筛选结果超过单批上限，请缩小筛选范围后重试', 'warn');
      return null;
    }

    if (!direct && !externalPosts.length) {
      toast('所选作品没有可下载的文件或外链', 'warn');
      return null;
    }

    // Case 1: Pure external selection (no direct files)
    if (!direct && externalPosts.length > 0) {
      if (explicit && explicit.length === 1) {
        const singleRes = await deliverPostToNetdisk(explicit[0]);
        if (singleRes) {
          clearDownloadWorksSelection();
          await loadDownloadAllWorks();
        }
        return singleRes;
      }
      const ok = window.confirm(`${t('已选择 {externalPosts} 篇作品（均无直连文件），将投递至网盘下载器。是否继续？', {externalPosts: externalPosts.length})}`);
      if (!ok) return null;
      if (!(await ensureNetdiskDispatchReady())) return null;
      const job = await API.postJson('/api/netdisk/jobs', { post_ids: externalPosts });
      const delivered = resolveNetdiskBatchDeliveredCount(job, externalPosts.length);
      const skippedCount = Array.isArray(job?.skipped) ? job.skipped.length : 0;
      if (delivered === 0 && skippedCount > 0) {
        toast(`${t('所选 {skippedCount} 篇作品已有进行中网盘任务，已跳过', {skippedCount: skippedCount})}`, 'warn');
      } else {
        const skippedSuffix = skippedCount > 0 ? `${t('（跳过 {skippedCount} 篇）', {skippedCount: skippedCount})}` : '';
        toast(`${t('已投递网盘：{delivered} 篇作品{skippedSuffix}', {delivered: delivered, skippedSuffix: skippedSuffix})}`, 'info');
      }
      clearDownloadWorksSelection();
      await loadDownloadAllWorks();
      return job;
    }

    // Case 2: Mixed selection (has direct files AND external posts)
    if (!options.directOnly && direct > 0 && externalPosts.length > 0) {
      const total = explicit ? explicit.length : Number(preview?.posts || 0);
      const directPosts = preview?.plans ? preview.plans.filter(p => p.resources && p.resources.length > 0).length : (total - externalPosts.length);
      const confirmMsg = total
        ? (directPosts > 0
          ? t('已选择 {total} 篇作品：{directPosts} 篇将下载直连文件（共 {direct} 个），{external} 篇将投递至网盘下载器。是否继续？', {total, directPosts, direct, external: externalPosts.length})
          : t('已选择 {total} 篇作品：将下载直连文件（共 {direct} 个），{external} 篇将投递至网盘下载器。是否继续？', {total, direct, external: externalPosts.length}))
        : (directPosts > 0
          ? t('已选择作品：{directPosts} 篇将下载直连文件（共 {direct} 个），{external} 篇将投递至网盘下载器。是否继续？', {directPosts, direct, external: externalPosts.length})
          : t('已选择作品：将下载直连文件（共 {direct} 个），{external} 篇将投递至网盘下载器。是否继续？', {direct, external: externalPosts.length}));
      const ok = window.confirm(confirmMsg);
      if (!ok) return null;

      let attempt = null;
      try {
        const selection = await API.postJson('/api/pawchive/selections', {request_id: requestId, ...works});
        attempt = await API.postJson('/api/pawchive/attempts', {
          selection_id: selection.selection_id,
          request_id: requestId,
        });
      } catch (e) {
        toast('发起直连下载失败：' + (e.message || e), 'error');
      }

      let job = null;
      if (await ensureNetdiskDispatchReady()) {
        try {
          job = await API.postJson('/api/netdisk/jobs', { post_ids: externalPosts });
        } catch (e) {
          toast('投递网盘失败：' + (e.message || e), 'error');
        }
      }

      const parts = [];
      if (attempt) parts.push(`${t('直连下载 {Number} 篇（{Number2} 个文件）', {Number: Number(attempt.posts || 0), Number2: Number(attempt.resources || 0)})}`);
      if (job) parts.push(`${t('网盘投递 {resolveNetdiskBatchDeliveredCount} 篇', {resolveNetdiskBatchDeliveredCount: resolveNetdiskBatchDeliveredCount(job, externalPosts.length)})}`);
      if (parts.length) {
        toast(`${t('已发起：{parts}', {parts: parts.join('，')})}`, 'info');
      }
      clearDownloadWorksSelection();
      await loadDownloadAllWorks();
      return { attempt, job };
    }

    // Case 3: Pure direct files (or single-row direct download on a mixed post)
    const selection = await API.postJson('/api/pawchive/selections', {request_id: requestId, ...works});
    const attempt = await API.postJson('/api/pawchive/attempts', {
      selection_id: selection.selection_id,
      request_id: requestId,
    });
    logUiAction('download_selection_start', {
      posts: Number(attempt.posts || 0),
      resources: Number(attempt.resources || 0),
      filtered: !explicit,
    });
    if (selection.truncated) {
      toast(`${t('当前筛选的作品超过一次能冻结的数量，本次只创建了前 {Number} 篇的任务，其余请再点一次', {Number: Number(selection.matched || 0)})}`, 'warn');
    } else {
      toast(`${t('已发起下载：{Number} 篇，{Number2} 个文件', {Number: Number(attempt.posts || 0), Number2: Number(attempt.resources || 0)})}`, 'info');
    }
    clearDownloadWorksSelection();
    await loadDownloadAllWorks();
    return attempt;
  } catch (error) {
    toast('发起下载失败：' + (error.message || error), 'error');
    return null;
  } finally {
    setActionBusy('downloadSelection', '', false);
    // The request has already been accepted by this point, so a redraw failure
    // must not turn it into a thrown error the caller reads as "nothing started".
    try {
      renderDownloadAllWorks();
    } catch (e) {}
  }
}

// The row's own 下载 button uses the same two-step path as the batch: preview
// first, so a work whose resources are all external links is answered here rather
// than accepted and then fetching nothing.
export async function downloadWorksPost(postId) {
  const id = Number(postId);
  if (!Number.isFinite(id)) return null;
  return downloadWorksSelection([id], {directOnly: true});
}

export async function downloadWorksNetdiskSelection(frozen) {
  if (isActionBusy('downloadSelection') || isActionBusy('downloadNetdiskSelection')) return null;
  if (frozen === undefined) {
    toast('先选中要投递的作品', 'warn');
    return null;
  }
  const explicit = Array.isArray(frozen) ? frozen : null;
  if (explicit && !explicit.length) {
    toast('先选中要投递的作品', 'warn');
    return null;
  }
  if (!explicit && !downloadWorksFilterActive()) {
    toast('先选中要投递的作品，或先按画师、日期、状态筛选', 'warn');
    return null;
  }
  const netdiskBtn = $('#downloadWorksNetdiskBtn');
  const originalText = netdiskBtn ? netdiskBtn.textContent : '';
  setActionBusy('downloadNetdiskSelection', '', true);
  if (netdiskBtn) {
    netdiskBtn.disabled = true;
    netdiskBtn.textContent = '投递中';
  }
  const works = explicit
    ? {post_ids: downloadIdList(explicit), file_ids: []}
    : {post_ids: [], file_ids: [], filter: downloadWorksFilter(), subscription_id: downloadWorksSubscriptionId()};
  try {
    const preview = await API.postJson('/api/pawchive/selections/preview', {
      request_id: '',
      ...works,
    });
    const externalPosts = Array.isArray(preview?.external_posts) ? preview.external_posts : [];
    if (!explicit && preview?.truncated) {
      toast('筛选结果超过单批上限，请缩小筛选范围后重试', 'warn');
      return null;
    }
    if (!externalPosts.length) {
      toast('所选作品没有可投递的网盘链接', 'warn');
      return null;
    }

    if (explicit && explicit.length === 1 && externalPosts.length === 1) {
      const singleRes = await deliverPostToNetdisk(externalPosts[0]);
      if (singleRes) {
        clearDownloadWorksSelection();
        await loadDownloadAllWorks();
      }
      return singleRes;
    }

    const ok = window.confirm(`${t('已选择 {externalPosts} 篇含网盘链接的作品，将投递至网盘下载器。是否继续？', {externalPosts: externalPosts.length})}`);
    if (!ok) return null;
    if (!(await ensureNetdiskDispatchReady())) return null;

    const job = await API.postJson('/api/netdisk/jobs', { post_ids: externalPosts });
    const delivered = resolveNetdiskBatchDeliveredCount(job, externalPosts.length);
    const skippedCount = Array.isArray(job?.skipped) ? job.skipped.length : 0;
    if (delivered === 0 && skippedCount > 0) {
      toast(`${t('所选 {skippedCount} 篇作品已有进行中网盘任务，已跳过', {skippedCount: skippedCount})}`, 'warn');
    } else {
      const skippedSuffix = skippedCount > 0 ? `${t('（跳过 {skippedCount} 篇）', {skippedCount: skippedCount})}` : '';
      toast(`${t('已投递网盘：{delivered} 篇作品{skippedSuffix}', {delivered: delivered, skippedSuffix: skippedSuffix})}`, 'info');
    }
    clearDownloadWorksSelection();
    await loadDownloadAllWorks();
    return job;
  } catch (error) {
    toast('投递网盘失败：' + (error.message || error), 'error');
    return null;
  } finally {
    setActionBusy('downloadNetdiskSelection', '', false);
    if (netdiskBtn) {
      netdiskBtn.disabled = false;
      netdiskBtn.textContent = originalText;
    }
  }
}
