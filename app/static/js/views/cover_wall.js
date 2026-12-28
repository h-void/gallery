// Lazy-loaded Studio Folio Artist Cover Wall modal (P1-3).
// Fetches /api/artists/covers, supports name/pinyin filtering, multi-metric sorting,
// direct artist jump, and custom cover selection via PUT /api/artists/{id}/cover.

import { API, isEndpointUnavailableError } from '../api.js';
import { state, createLatestRequest } from '../store.js';
import {
  escHtml, buttonIcon, formatSize, joinUiMeta, compareNameParts,
  searchableTextMatches, debounce, isAbortError,
} from '../utils.js';
import { toast, logUiAction } from '../logging.js';
import { t } from '../i18n.js';
import {
  createDialogShell, openModalDialog, closeModalDialog, dialogCloseButtonHtml,
} from '../overlays.js';
import { ensureMaintenanceStyles } from './maintenance/lazy.js';

export const COVER_WALL_SORTS = ['count_desc', 'size_desc', 'date_desc', 'untagged_desc', 'name_asc'];

const coverReq = createLatestRequest();
let coverDialogEl = null;
let coverState = null;

// ---- Pure normalization, filtering & sorting helpers (exported for tests) ----

export function normalizeArtistCover(raw, artistsById = null) {
  if (!raw || typeof raw !== 'object') return null;
  const artistId = Number(raw.artist_id ?? raw.id);
  if (!Number.isFinite(artistId) || artistId <= 0) return null;
  const cached = artistsById instanceof Map ? artistsById.get(artistId) : null;
  const name = String(raw.name || cached?.name || `#${artistId}`).trim();
  const coverId = raw.cover_item_id != null && Number(raw.cover_item_id) > 0
    ? Number(raw.cover_item_id)
    : null;
  return {
    artist_id: artistId,
    id: artistId,
    name,
    path: String(raw.path || cached?.path || ''),
    search_text: String(raw.search_text || cached?.search_text || ''),
    cover_item_id: coverId,
    cover_file_path: String(raw.cover_file_path || raw.cover_path || ''),
    cover_url: String(raw.cover_url || ''),
    cover_version: String(raw.cover_version || raw.cover_mtime || ''),
    has_custom_cover: Boolean(raw.has_custom_cover ?? raw.custom_cover),
    item_count: Math.max(0, Number(raw.item_count ?? raw.count ?? cached?.item_count ?? 0) || 0),
    total_bytes: Math.max(0, Number(raw.total_bytes ?? raw.size_bytes ?? 0) || 0),
    latest_date: String(raw.latest_date || raw.latest_item_date || '').trim(),
    untagged_count: Math.max(0, Number(raw.untagged_count ?? 0) || 0),
  };
}

export function coverThumbUrl(cover, maxEdge = 480) {
  if (!cover || typeof cover !== 'object') return '';
  if (cover.cover_url) return cover.cover_url;
  if (cover.cover_file_path) return API.previewUrl(cover.cover_file_path, cover.cover_version, maxEdge);
  if (cover.cover_item_id) {
    return `/api/file/preview?item_id=${encodeURIComponent(cover.cover_item_id)}&max=${encodeURIComponent(String(maxEdge))}`;
  }
  return '';
}

export function filterAndSortArtistCovers(covers, { query = '', sort = 'count_desc' } = {}) {
  const list = Array.isArray(covers) ? covers : [];
  const cleanQuery = String(query || '').trim();
  const sortKey = COVER_WALL_SORTS.includes(sort) ? sort : 'count_desc';
  const filtered = cleanQuery
    ? list.filter(item => searchableTextMatches(cleanQuery, item.name, item.search_text, item.path))
    : [...list];

  const byCountAndName = (a, b) => (b.item_count || 0) - (a.item_count || 0) || compareNameParts(a.name, b.name);
  filtered.sort((a, b) => {
    if (sortKey === 'size_desc') {
      return ((b.total_bytes || 0) - (a.total_bytes || 0)) || byCountAndName(a, b);
    }
    if (sortKey === 'date_desc') {
      const da = String(a.latest_date || '');
      const db = String(b.latest_date || '');
      if (da !== db) return !da ? 1 : (!db ? -1 : db.localeCompare(da));
      return byCountAndName(a, b);
    }
    if (sortKey === 'untagged_desc') {
      return ((b.untagged_count || 0) - (a.untagged_count || 0)) || byCountAndName(a, b);
    }
    if (sortKey === 'name_asc') return compareNameParts(a.name, b.name);
    return byCountAndName(a, b);
  });
  return filtered;
}

// ---- Dialog rendering & lifecycle ----

function buildArtistLookupMap() {
  const map = new Map();
  for (const artist of (Array.isArray(state.artists) ? state.artists : [])) {
    const id = Number(artist?.id);
    if (Number.isFinite(id) && id > 0) map.set(id, artist);
  }
  return map;
}

function renderCoverPickerBanner() {
  if (!coverState?.pickerArtist) return '';
  const artist = coverState.pickerArtist;
  const items = coverState.pickerItems || [];
  let content = '';
  if (coverState.pickerLoading) {
    content = `<div class="cover-picker-status"><span class="spinner" aria-hidden="true"></span>`
      + `<span>${escHtml(t('正在读取画师候选封面'))}</span></div>`;
  } else if (!items.length) {
    content = `<div class="cover-picker-status">${escHtml(t('该画师暂无可选图片封面'))}</div>`;
  } else {
    content = `<div class="cover-picker-thumbs">${items.map(it => {
      const src = it.file_path
        ? API.previewUrl(it.file_path, '', 240)
        : `/api/file/preview?item_id=${encodeURIComponent(it.id)}&max=240`;
      const isSelected = Number(artist.cover_item_id) === Number(it.id);
      return `<button type="button" class="cover-picker-thumb${isSelected ? ' active' : ''}"`
        + ` data-cover-pick-item="${it.id}" title="${escHtml(it.file_name || '')}">`
        + `<img src="${escHtml(src)}" alt="" loading="lazy" decoding="async"></button>`;
    }).join('')}</div>`;
  }

  return `
    <div class="cover-picker-panel" id="coverPickerPanel">
      <div class="cover-picker-head">
        <span>${escHtml(t('为画师选择自定义封面'))}: <strong data-i18n-skip>${escHtml(artist.name)}</strong></span>
        <div class="cover-picker-actions">
          <button type="button" class="btn btn-ghost btn-sm" data-cover-reset-default="${artist.artist_id}">
            ${escHtml(t('恢复默认封面'))}
          </button>
          <button type="button" class="btn btn-ghost btn-sm" id="coverPickerCloseBtn">${escHtml(t('收起'))}</button>
        </div>
      </div>
      ${content}
    </div>`;
}

function renderCoverWallGrid() {
  if (!coverDialogEl || !coverState) return;
  const summaryEl = coverDialogEl.querySelector('#coverWallSummary');
  const hostEl = coverDialogEl.querySelector('#coverWallHost');
  if (!hostEl) return;

  if (coverState.loading) {
    hostEl.innerHTML = `<div class="p1-empty-state"><span class="spinner" aria-hidden="true"></span>`
      + `<span>${escHtml(t('正在加载画师封面墙'))}</span></div>`;
    return;
  }

  const visible = filterAndSortArtistCovers(coverState.covers, {
    query: coverState.query,
    sort: coverState.sort,
  });
  if (summaryEl) {
    summaryEl.textContent = t('共 {visible} / {total} 位画师', {
      visible: visible.length,
      total: coverState.covers.length,
    });
  }

  const noticeHtml = coverState.unavailable
    ? `<div class="cover-wall-notice">${escHtml(t('当前后端暂未启用封面墙接口，仅展示基础画师索引'))}</div>`
    : '';
  const pickerHtml = renderCoverPickerBanner();
  if (!visible.length) {
    hostEl.innerHTML = `${noticeHtml}${pickerHtml}<div class="p1-empty-state">${escHtml(t('没有匹配的画师'))}</div>`;
    return;
  }

  const readOnly = Boolean(state.readOnlyMode) || coverState.unavailable;
  const cardsHtml = visible.map(cover => {
    const thumbSrc = coverThumbUrl(cover, 480);
    const monogram = cover.name ? cover.name.slice(0, 1).toUpperCase() : '#';
    const metaLine = joinUiMeta([
      cover.total_bytes > 0 ? formatSize(cover.total_bytes) : '',
      cover.latest_date || '',
    ]);
    return `
      <article class="cover-wall-card" data-cover-artist-id="${cover.artist_id}">
        <button type="button" class="cover-wall-card-main" data-cover-select-artist="${cover.artist_id}">
          <div class="cover-wall-thumb">
            ${thumbSrc
              ? `<img src="${escHtml(thumbSrc)}" alt="" loading="lazy" decoding="async">`
              : `<span class="cover-wall-placeholder" data-i18n-skip>${escHtml(monogram)}</span>`}
            <span class="cover-wall-count-pill">${escHtml(t('{count} 项', { count: cover.item_count }))}</span>
            ${cover.untagged_count > 0
              ? `<span class="cover-wall-untagged-pill">${escHtml(t('未标 {count}', { count: cover.untagged_count }))}</span>`
              : ''}
          </div>
          <div class="cover-wall-info">
            <div class="cover-wall-name" data-i18n-skip>${escHtml(cover.name)}</div>
            <div class="cover-wall-meta">${escHtml(metaLine || t('暂无统计'))}</div>
          </div>
        </button>
        ${readOnly ? '' : `
          <div class="cover-wall-card-foot">
            <button type="button" class="btn btn-ghost btn-sm cover-wall-edit-btn" data-cover-edit-artist="${cover.artist_id}">
              ${escHtml(t('更换封面'))}
            </button>
          </div>`}
      </article>`;
  }).join('');

  hostEl.innerHTML = `${noticeHtml}${pickerHtml}<div class="cover-wall-grid">${cardsHtml}</div>`;
}

async function openCoverPickerForArtist(artistId) {
  if (!coverState || state.readOnlyMode || coverState.unavailable) return;
  const artist = coverState.covers.find(c => c.artist_id === Number(artistId));
  if (!artist) return;
  coverState.pickerArtist = artist;
  coverState.pickerItems = [];
  coverState.pickerLoading = true;
  renderCoverWallGrid();
  try {
    const res = await API.get(`/api/items?artist_id=${encodeURIComponent(artist.artist_id)}&media_type=image&limit=24`);
    if (!coverState || coverState.pickerArtist?.artist_id !== artist.artist_id) return;
    coverState.pickerItems = Array.isArray(res?.items) ? res.items : (Array.isArray(res) ? res : []);
    coverState.pickerLoading = false;
    renderCoverWallGrid();
  } catch (err) {
    if (!coverState) return;
    coverState.pickerLoading = false;
    toast(t('读取候选封面失败：{detail}', { detail: err?.message || String(err) }), 'error');
    renderCoverWallGrid();
  }
}

async function saveArtistCover(artistId, itemId) {
  if (!coverState || state.readOnlyMode) return;
  try {
    await API.putJson(`/api/artists/${encodeURIComponent(artistId)}/cover`, {
      item_id: itemId != null ? Number(itemId) : null,
    });
    toast(itemId != null ? t('已更新画师封面') : t('已恢复默认画师封面'), 'success');
    logUiAction('artist_cover_set', { artist_id: Number(artistId), item_id: itemId });
    coverState.pickerArtist = null;
    coverState.pickerItems = [];
    await loadArtistCovers();
  } catch (err) {
    if (isEndpointUnavailableError(err)) {
      toast(t('当前后端暂未启用设置画师封面接口'), 'info');
      return;
    }
    toast(t('设置画师封面失败：{detail}', { detail: err?.message || String(err) }), 'error');
  }
}

async function loadArtistCovers() {
  if (!coverState) return;
  const req = coverReq.next();
  coverState.loading = true;
  coverState.unavailable = false;
  renderCoverWallGrid();

  const artistsById = buildArtistLookupMap();
  try {
    const opts = req.signal ? { signal: req.signal } : {};
    const res = await API.get('/api/artists/covers', opts);
    if (!req.isCurrent() || !coverState) return;
    const rawList = Array.isArray(res)
      ? res
      : (Array.isArray(res?.covers) ? res.covers : (Array.isArray(res?.artists) ? res.artists : []));
    coverState.covers = rawList.map(row => normalizeArtistCover(row, artistsById)).filter(Boolean);
    coverState.loading = false;
    renderCoverWallGrid();
  } catch (err) {
    if (isAbortError(err) || !req.isCurrent() || !coverState) return;
    coverState.loading = false;
    if (isEndpointUnavailableError(err)) {
      coverState.unavailable = true;
      coverState.covers = (Array.isArray(state.artists) ? state.artists : [])
        .map(row => normalizeArtistCover(row, artistsById))
        .filter(Boolean);
    } else {
      toast(t('加载画师封面墙失败：{detail}', { detail: err?.message || String(err) }), 'error');
    }
    renderCoverWallGrid();
  } finally {
    req.release();
  }
}

function handleCoverWallClick(e) {
  const target = e.target instanceof Element ? e.target : null;
  if (!target || !coverState) return;
  if (target.closest('#coverWallCloseBtn')) {
    closeCoverWallModal();
    return;
  }
  if (target.closest('#coverWallRefreshBtn')) {
    loadArtistCovers();
    return;
  }
  if (target.closest('#coverPickerCloseBtn')) {
    coverState.pickerArtist = null;
    coverState.pickerItems = [];
    renderCoverWallGrid();
    return;
  }
  const resetBtn = target.closest('[data-cover-reset-default]');
  if (resetBtn) {
    saveArtistCover(Number(resetBtn.dataset.coverResetDefault), null);
    return;
  }
  const pickBtn = target.closest('[data-cover-pick-item]');
  if (pickBtn && coverState.pickerArtist) {
    saveArtistCover(coverState.pickerArtist.artist_id, Number(pickBtn.dataset.coverPickItem));
    return;
  }
  const editBtn = target.closest('[data-cover-edit-artist]');
  if (editBtn) {
    openCoverPickerForArtist(Number(editBtn.dataset.coverEditArtist));
    return;
  }
  const selectBtn = target.closest('[data-cover-select-artist]');
  if (selectBtn) {
    const artistId = Number(selectBtn.dataset.coverSelectArtist);
    const cover = coverState.covers.find(c => c.artist_id === artistId);
    const cb = coverState.onSelectArtist;
    closeCoverWallModal();
    if (cover && typeof cb === 'function') {
      cb({ id: cover.artist_id, artist_id: cover.artist_id, name: cover.name, path: cover.path });
    }
  }
}

function ensureCoverWallDialog() {
  if (coverDialogEl && coverDialogEl.isConnected) return coverDialogEl;
  coverDialogEl = createDialogShell({
    id: 'coverWallDialog',
    className: 'artist-links-dialog cover-wall-dialog',
    titleId: 'coverWallDialogTitle',
    onClose: closeCoverWallModal,
    onInit: dialog => {
      const debouncedSearch = debounce(val => {
        if (!coverState) return;
        coverState.query = String(val || '');
        renderCoverWallGrid();
      }, 120);
      dialog.addEventListener('input', e => {
        if (e.target?.id === 'coverWallSearchInput') debouncedSearch(e.target.value);
      });
      dialog.addEventListener('change', e => {
        if (e.target?.id === 'coverWallSortSelect' && coverState) {
          coverState.sort = COVER_WALL_SORTS.includes(e.target.value) ? e.target.value : 'count_desc';
          renderCoverWallGrid();
        }
      });
      dialog.addEventListener('click', handleCoverWallClick);
    },
  });
  return coverDialogEl;
}

export function closeCoverWallModal() {
  coverReq.cancel();
  coverState = null;
  closeModalDialog(coverDialogEl);
}

export function openCoverWallModal({ onSelectArtist = null } = {}) {
  if (typeof document === 'undefined' || !document.body) return null;
  void ensureMaintenanceStyles().catch(() => false);
  coverState = {
    onSelectArtist, covers: [], query: '', sort: 'count_desc', loading: true,
    unavailable: false, pickerArtist: null, pickerItems: [], pickerLoading: false,
  };
  const dialog = ensureCoverWallDialog();
  const refreshLabel = escHtml(t('刷新封面墙'));
  const sortOptions = [
    ['count_desc', t('作品数最多')], ['size_desc', t('占用体积最大')], ['date_desc', t('最近更新')],
    ['untagged_desc', t('未打标最多')], ['name_asc', t('名称排序')],
  ].map(([v, l]) => `<option value="${v}">${escHtml(l)}</option>`).join('');
  dialog.innerHTML = `
    <div class="artist-links-dialog-head cover-wall-head">
      <div class="cover-wall-title-group">
        <h2 id="coverWallDialogTitle">${escHtml(t('画师封面墙'))}</h2>
        <span class="cover-wall-summary" id="coverWallSummary"></span>
      </div>
      <div class="cover-wall-controls">
        <input type="search" id="coverWallSearchInput" class="cover-wall-search" placeholder="${escHtml(t('搜索画师或拼音'))}" autocomplete="off" maxlength="128">
        <select id="coverWallSortSelect" aria-label="${escHtml(t('封面墙排序'))}">${sortOptions}</select>
        <button type="button" class="btn btn-ghost btn-icon" id="coverWallRefreshBtn"
          aria-label="${refreshLabel}" title="${refreshLabel}">${buttonIcon('refresh')}</button>
        ${dialogCloseButtonHtml('coverWallCloseBtn', t('关闭封面墙'))}
      </div>
    </div>
    <div class="artist-links-dialog-body" id="coverWallHost"></div>`;
  openModalDialog(dialog);
  logUiAction('cover_wall_open', {});
  loadArtistCovers();
  return dialog;
}
