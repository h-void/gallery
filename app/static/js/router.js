// Browse routing: artist path <-> selection, URL sync/restore, the artist
// picker dropdown, and localStorage-backed browse preferences.

import { API, bootGatePoll, isInitializingError, setInitializingListener } from './api.js';
import { withBasePath, stripBasePath } from './base_path.js';
import {
  state, nextRequestSeq, isCurrentRequestSeq, storage, createLatestRequest,
} from './store.js';
import {
  $, $$, escHtml, artistIdNumber, compareNameParts, searchableTextMatches,
  prepareSearchQuery, preparedSearchMatches,
  folderTreeHasPath, validBrowseDate, isAbortError,
} from './utils.js';
import { toast } from './logging.js';
import { t } from './i18n.js';
import { createComboboxController } from './combobox.js';
import {
  renderSidebar, renderFolderTree, renderToolbar, clearUI, loadItems, scrollToItemsTop,
  syncSearchOptionsControl, syncItemFilterControls, validSearchScope, isGlobalSearchActive,
  renderLibraryEmptyState, renderDuplicateFolders, isDuplicateFilesScopeActive, resetSidebarFilters,
} from './views/sidebar.js';
import { updateEditBar, resetCharacterTagSuggestions, renderEditTagPicker } from './views/editbar.js';
import {
  resetArtistLinks, resetArtistProfileLinks, loadArtistLinks, loadArtistProfileLinks,
  setArtistLinksAbortSignal,
} from './views/links_lazy.js';
import { movePanelScrollTop, restoreMovePanelScroll } from './views/maintenance/shared.js';
import { loadMoveWorkbench, setMaintenanceView, renderHealthSummary } from './views/maintenance/lazy.js';

const BROWSE_KINDS = {
  untagged: '__untagged__',
  archives: '__archives__',
  videos: '__videos__',
  sources: '__sources__',
  favorites: '__favorites__',
};
const MEDIA_BROWSE_KINDS = {
  favorites: BROWSE_KINDS.favorites,
  archives: BROWSE_KINDS.archives,
  videos: BROWSE_KINDS.videos,
  sources: BROWSE_KINDS.sources,
};
const BROWSE_SORTS = ['date_desc', 'date_asc', 'name', 'name_desc', 'size', 'size_asc', 'scanned_desc', 'random'];
const BROWSE_VIEWS = ['grid', 'compact', 'list'];
const VALID_ASPECT_FILTERS = ['portrait', 'landscape', 'square'];
const ARTIST_ROUTE_RESERVED_SEGMENTS = new Set(['.', '..', 'api', 'static', 'ws', 'favicon.ico']);

const ITEM_SORT_STORAGE_KEY = 'gallery.itemSort';
const ITEM_DATE_FROM_STORAGE_KEY = 'gallery.itemDateFrom';
const ITEM_DATE_TO_STORAGE_KEY = 'gallery.itemDateTo';
const TAG_SORT_STORAGE_KEY = 'gallery.tagSort';
const ARTIST_HISTORY_STORAGE_KEY = 'gallery.artist-history.v1';
const SMART_VIEWS_STORAGE_KEY = 'gallery.smart-views.v1';
const MAX_ARTIST_HISTORY = 6;
const MAX_SMART_VIEWS = 30;
const MAX_ARTIST_DROPDOWN_RESULTS = 1000;

export {
  BROWSE_KINDS, MEDIA_BROWSE_KINDS, BROWSE_SORTS, BROWSE_VIEWS,
  VALID_ASPECT_FILTERS, SMART_VIEWS_STORAGE_KEY,
};

export function normalizePositiveInt(value) {
  if (value === null || value === undefined || value === '') return null;
  const n = Number(value);
  return Number.isFinite(n) && n > 0 ? Math.floor(n) : null;
}

export function normalizeMinStars(value) {
  const n = Math.floor(Number(value));
  return Number.isFinite(n) && n > 0 ? Math.min(5, n) : 0;
}

export function normalizeRandomSeed(value) {
  if (value === null || value === undefined) return '';
  const text = String(value).trim();
  return /^\d{1,18}$/.test(text) && text !== '0' ? text : '';
}

export function generateRandomSeed() {
  if (typeof crypto !== 'undefined' && typeof crypto.getRandomValues === 'function') {
    const buf = new Uint32Array(1);
    crypto.getRandomValues(buf);
    return String(Math.max(1, buf[0]));
  }
  return String(Math.floor(Math.random() * 2147483646) + 1);
}

export function normalizeAdvancedFilters(raw = {}) {
  const src = raw && typeof raw === 'object' ? raw : {};
  const rawMode = String(src.tagsMode ?? src.tags_mode ?? 'and').trim().toLowerCase();
  const rawAspect = String(src.aspect ?? '').trim().toLowerCase();
  return {
    excludeTags: normalizeSelectedTags(src.excludeTags ?? src.exclude_tags),
    tagsMode: rawMode === 'or' ? 'or' : 'and',
    minWidth: normalizePositiveInt(src.minWidth ?? src.min_width),
    maxWidth: normalizePositiveInt(src.maxWidth ?? src.max_width),
    minHeight: normalizePositiveInt(src.minHeight ?? src.min_height),
    maxHeight: normalizePositiveInt(src.maxHeight ?? src.max_height),
    aspect: VALID_ASPECT_FILTERS.includes(rawAspect) ? rawAspect : '',
    minStars: normalizeMinStars(src.minStars ?? src.min_stars),
    poolId: normalizePositiveInt(src.poolId ?? src.pool_id),
    randomSeed: normalizeRandomSeed(src.randomSeed ?? src.seed),
  };
}

function assignAdvancedFiltersToState(norm) {
  Object.assign(state, {
    excludeTags: norm.excludeTags,
    tagsMode: norm.tagsMode,
    minWidth: norm.minWidth,
    maxWidth: norm.maxWidth,
    minHeight: norm.minHeight,
    maxHeight: norm.maxHeight,
    aspect: norm.aspect,
    minStars: norm.minStars,
  });
}

export function hasActiveAdvancedFilters(source = state) {
  const n = normalizeAdvancedFilters(source);
  return Boolean(
    n.excludeTags.length > 0 || n.tagsMode === 'or' || n.aspect !== '' || n.minStars > 0 || n.poolId != null
    || n.minWidth != null || n.maxWidth != null || n.minHeight != null || n.maxHeight != null,
  );
}

export function applyAdvancedFilterParams(params, source = state, { includeSortSeed = true } = {}) {
  if (!(params instanceof URLSearchParams)) return params;
  const n = normalizeAdvancedFilters(source);
  const pairs = [
    ['exclude_tags', n.excludeTags.length ? n.excludeTags.join(',') : null],
    ['tags_mode', n.tagsMode === 'or' ? 'or' : null],
    ['min_width', n.minWidth],
    ['max_width', n.maxWidth],
    ['min_height', n.minHeight],
    ['max_height', n.maxHeight],
    ['aspect', n.aspect || null],
    ['min_stars', n.minStars > 0 ? n.minStars : null],
    ['pool_id', n.poolId],
  ];
  for (const [k, v] of pairs) {
    if (v != null && v !== '') params.set(k, String(v));
  }
  const sort = source?.itemSort ?? source?.sort ?? '';
  if (includeSortSeed && sort === 'random' && n.randomSeed) params.set('seed', n.randomSeed);
  return params;
}

export function parseAdvancedFilterParams(params) {
  if (!(params instanceof URLSearchParams)) return normalizeAdvancedFilters({});
  return normalizeAdvancedFilters({
    exclude_tags: params.get('exclude_tags') || '',
    tags_mode: params.get('tags_mode') || 'and',
    min_width: params.get('min_width'),
    max_width: params.get('max_width'),
    min_height: params.get('min_height'),
    max_height: params.get('max_height'),
    aspect: params.get('aspect') || '',
    min_stars: params.get('min_stars'),
    pool_id: params.get('pool_id'),
    seed: params.get('seed') || '',
  });
}

export function getCurrentAdvancedFilters() {
  const n = normalizeAdvancedFilters(state);
  return {
    ...n,
    exclude_tags: n.excludeTags,
    tags_mode: n.tagsMode,
    min_width: n.minWidth,
    max_width: n.maxWidth,
    min_height: n.minHeight,
    max_height: n.maxHeight,
    min_stars: n.minStars,
    pool_id: n.poolId,
    sort: state.itemSort,
    seed: n.randomSeed,
  };
}

// Tag names are case-sensitive in SQLite BINARY collation: trim & dedupe without lowercasing.
export function normalizeSelectedTags(value) {
  const rawList = Array.isArray(value)
    ? value
    : (typeof value === 'string' ? value.split(',') : []);
  const out = [];
  const seen = new Set();
  for (const item of rawList) {
    const name = String(item ?? '').trim();
    if (!name || seen.has(name)) continue;
    seen.add(name);
    out.push(name);
  }
  return out;
}

export function parseBrowseTagsParam(raw) {
  return normalizeSelectedTags(raw);
}

export function serializeBrowseTagsParam(tags) {
  return normalizeSelectedTags(tags).join(',');
}

function getSavedItemSort() {
  const saved = storage.get(ITEM_SORT_STORAGE_KEY, null);
  return saved && BROWSE_SORTS.includes(saved) ? saved : null;
}

export function saveItemSort(sort) {
  if (sort && BROWSE_SORTS.includes(sort) && sort !== 'date_desc') {
    storage.set(ITEM_SORT_STORAGE_KEY, sort);
  } else {
    storage.remove(ITEM_SORT_STORAGE_KEY);
  }
}

export function getSavedItemDates() {
  const dateFrom = validBrowseDate(storage.get(ITEM_DATE_FROM_STORAGE_KEY, '') || '');
  const dateTo = validBrowseDate(storage.get(ITEM_DATE_TO_STORAGE_KEY, '') || '');
  if (!dateFrom || !dateTo || dateFrom <= dateTo) {
    return { from: dateFrom || '', to: dateTo || '' };
  }
  return { from: '', to: '' };
}

export function saveItemDates(from, to) {
  storage.set(ITEM_DATE_FROM_STORAGE_KEY, from || null);
  storage.set(ITEM_DATE_TO_STORAGE_KEY, to || null);
}

export function getSavedTagSort() {
  const saved = storage.get(TAG_SORT_STORAGE_KEY, null);
  return ['default', 'name', 'count'].includes(saved) ? saved : 'default';
}

export function saveTagSort(sort) {
  if (sort && sort !== 'default') {
    storage.set(TAG_SORT_STORAGE_KEY, sort);
  } else {
    storage.remove(TAG_SORT_STORAGE_KEY);
  }
}

function validSearchTarget(value) {
  return (value === 'tags' || value === 'metadata') ? value : 'all';
}

// ---- Local Smart Views ----

function sanitizeSmartView(row) {
  if (!row || typeof row !== 'object') return null;
  const id = String(row.id || '').trim();
  const name = String(row.name || '').trim();
  if (!id || !name) return null;
  const artistIdNum = row.artistId != null && row.artistId !== '' ? artistIdNumber(row.artistId) : null;
  const rawRole = row.activeRole != null ? String(row.activeRole).trim() : '';
  const rawMedia = row.activeMedia != null ? String(row.activeMedia).trim() : '';
  const itemDateFrom = validBrowseDate(row.itemDateFrom) || '';
  const itemDateTo = validBrowseDate(row.itemDateTo) || '';
  const validRange = !itemDateFrom || !itemDateTo || itemDateFrom <= itemDateTo;
  const itemUndatedOnly = Boolean(row.itemUndatedOnly);
  return {
    id,
    name: name.slice(0, 80),
    artistId: artistIdNum || null,
    artistName: String(row.artistName || '').trim(),
    activeRole: rawRole || null,
    selectedTags: normalizeSelectedTags(row.selectedTags),
    activeMedia: Object.values(MEDIA_BROWSE_KINDS).includes(rawMedia) ? rawMedia : null,
    activeFolder: row.activeFolder ? String(row.activeFolder).trim() : null,
    activeTriage: validBrowseTriage(row.activeTriage),
    duplicatesOnly: Boolean(row.duplicatesOnly),
    itemSort: BROWSE_SORTS.includes(row.itemSort) ? row.itemSort : 'date_desc',
    itemDateFrom: (!itemUndatedOnly && validRange) ? itemDateFrom : '',
    itemDateTo: (!itemUndatedOnly && validRange) ? itemDateTo : '',
    itemUndatedOnly,
    search: String(row.search || ''),
    searchScope: validSearchScope(row.searchScope),
    searchTarget: validSearchTarget(row.searchTarget),
    createdAt: Number.isFinite(Number(row.createdAt)) ? Number(row.createdAt) : 0,
    updatedAt: Number.isFinite(Number(row.updatedAt)) ? Number(row.updatedAt) : 0,
  };
}

export function getSmartViews() {
  const parsed = storage.getJson(SMART_VIEWS_STORAGE_KEY, null);
  if (!Array.isArray(parsed)) return [];
  const seen = new Set();
  const out = [];
  for (const row of parsed) {
    const clean = sanitizeSmartView(row);
    if (!clean || seen.has(clean.id)) continue;
    seen.add(clean.id);
    out.push(clean);
    if (out.length >= MAX_SMART_VIEWS) break;
  }
  return out;
}

function currentArtistTagsPool() {
  return (state.stats && Array.isArray(state.stats.tags) && state.stats.tags.length)
    ? state.stats.tags
    : (state.tags || []);
}

export function captureCurrentSmartViewDraft(customName = '') {
  let resolvedTags = normalizeSelectedTags(
    state.selectedTags?.length ? state.selectedTags : (state.globalTagName || ''),
  );
  if (!resolvedTags.length && state.currentArtist && state.activeRole && !String(state.activeRole).startsWith('__')) {
    const matched = currentArtistTagsPool().find(row => String(row.id) === String(state.activeRole));
    if (matched?.name) resolvedTags = [matched.name];
  }
  const activeMedia = state.activeMedia
    || (Object.values(MEDIA_BROWSE_KINDS).includes(state.activeRole) ? state.activeRole : null);
  const nameParts = [state.currentArtist?.name || t('全库')];
  if (resolvedTags.length) {
    nameParts.push(resolvedTags.slice(0, 2).join('+'));
  } else if (state.activeRole === BROWSE_KINDS.untagged) {
    nameParts.push(t('未加角色'));
  } else if (activeMedia === BROWSE_KINDS.favorites || state.activeRole === BROWSE_KINDS.favorites) {
    nameParts.push(t('收藏'));
  } else if (activeMedia === BROWSE_KINDS.videos) {
    nameParts.push(t('视频'));
  } else if (activeMedia === BROWSE_KINDS.archives) {
    nameParts.push(t('压缩包'));
  } else if (activeMedia === BROWSE_KINDS.sources) {
    nameParts.push(t('源文件'));
  }
  if (state.activeTriage === 'inbox') {
    nameParts.push(t('待整理'));
  } else if (state.activeTriage === 'archived') {
    nameParts.push(t('已归档'));
  }
  if (state.itemUndatedOnly) {
    nameParts.push(t('未识别日期'));
  } else if (state.itemDateFrom || state.itemDateTo) {
    nameParts.push(`${state.itemDateFrom || '..'}~${state.itemDateTo || '..'}`);
  }
  if (state.search?.trim()) {
    nameParts.push(state.search.trim().slice(0, 16));
  }
  const now = Date.now();
  return {
    name: String(customName || '').trim() || nameParts.join(' \u00b7 ').slice(0, 80),
    artistId: state.currentArtist ? artistIdNumber(state.currentArtist.id) : null,
    artistName: state.currentArtist ? String(state.currentArtist.name || '') : '',
    activeRole: state.activeRole || null,
    selectedTags: resolvedTags,
    activeMedia: activeMedia || null,
    activeFolder: state.currentArtist && state.activeFolder ? state.activeFolder : null,
    activeTriage: validBrowseTriage(state.activeTriage),
    duplicatesOnly: Boolean(state.currentArtist && state.duplicatesOnly),
    itemSort: BROWSE_SORTS.includes(state.itemSort) ? state.itemSort : 'date_desc',
    itemDateFrom: state.itemUndatedOnly ? '' : (state.itemDateFrom || ''),
    itemDateTo: state.itemUndatedOnly ? '' : (state.itemDateTo || ''),
    itemUndatedOnly: Boolean(state.itemUndatedOnly),
    search: state.search || '',
    searchScope: validSearchScope(state.searchScope),
    searchTarget: validSearchTarget(state.searchTarget),
    createdAt: now,
    updatedAt: now,
  };
}

export function saveSmartView(name, snapshot = null) {
  const base = snapshot && typeof snapshot === 'object'
    ? { ...captureCurrentSmartViewDraft(''), ...snapshot }
    : captureCurrentSmartViewDraft('');
  const cleanName = String(name ?? base.name ?? '').trim().slice(0, 80);
  if (!cleanName) return null;
  const now = Date.now();
  const entry = sanitizeSmartView({
    ...base,
    id: `sv_${now}_${Math.random().toString(36).slice(2, 7)}`,
    name: cleanName,
    createdAt: now,
    updatedAt: now,
  });
  if (!entry) return null;
  if (!storage.setJson(SMART_VIEWS_STORAGE_KEY, [entry, ...getSmartViews()].slice(0, MAX_SMART_VIEWS))) {
    return null;
  }
  return entry;
}

export function renameSmartView(id, nextName) {
  const targetId = String(id || '').trim();
  const cleanName = String(nextName || '').trim().slice(0, 80);
  if (!targetId || !cleanName) return null;
  let updated = null;
  const next = getSmartViews().map(row => {
    if (row.id !== targetId) return row;
    updated = { ...row, name: cleanName, updatedAt: Date.now() };
    return updated;
  });
  if (!updated) return null;
  if (!storage.setJson(SMART_VIEWS_STORAGE_KEY, next)) return null;
  return updated;
}

export function deleteSmartView(id) {
  const targetId = String(id || '').trim();
  if (!targetId) return false;
  const existing = getSmartViews();
  const next = existing.filter(row => row.id !== targetId);
  if (next.length === existing.length) return false;
  return storage.setJson(SMART_VIEWS_STORAGE_KEY, next);
}

async function ensureBrowseModeActive() {
  if (state.mode !== 'moves') return;
  const { applyMode } = await import('./events.js');
  applyMode('browse', { skipLoad: true });
}

function resetEditSelectionContext(artist = null) {
  state.selectedIds.clear();
  state.editContextArtistId = artist ? artist.id : null;
  state.editContextKey = artist ? String(artist.id) : '';
  state.selectedEditTagIds.clear();
  state.selectedEditTagNames.clear();
  state.editTagQuery = '';
  resetCharacterTagSuggestions();
  const editTagSearch = $('#editTagSearch');
  if (editTagSearch) editTagSearch.value = '';
}

function clearCurrentArtistScope() {
  artistReq.cancel();
  setArtistLinksAbortSignal(undefined);
  resetArtistLinks();
  resetArtistProfileLinks();
  state.currentArtist = null;
  state.stats = null;
  state.tags = [];
  state.folders = null;
  state.activeFolder = null;
  state.duplicatesOnly = false;
}

function renderBrowseChrome({ syncControls = false, includeEditTagPicker = false, includeEditBar = false } = {}) {
  setArtistSearchLabel();
  if (syncControls) {
    syncSearchOptionsControl();
    syncItemFilterControls();
  }
  renderLibraryEmptyState();
  renderSidebar();
  renderFolderTree();
  if (includeEditTagPicker) renderEditTagPicker();
  renderToolbar();
  if (includeEditBar) updateEditBar();
}

async function loadOrClearBrowseItems(hasExtraScope = false) {
  if (hasExtraScope || state.currentArtist || isGlobalSearchActive()) {
    await loadItems();
  } else {
    clearUI();
  }
}

function resetBrowseFacetState(activeRole = null) {
  Object.assign(state, {
    activeRole,
    activeMedia: null,
    globalTagName: '',
    selectedTags: [],
    activeFolder: null,
    duplicatesOnly: false,
  });
}

export async function applySmartView(viewOrId) {
  const view = typeof viewOrId === 'string'
    ? getSmartViews().find(row => row.id === viewOrId)
    : sanitizeSmartView(viewOrId);
  if (!view) return false;
  if (state.mode === 'moves') {
    await ensureBrowseModeActive();
  }

  state.search = view.search || '';
  state.searchScope = validSearchScope(view.searchScope);
  state.searchTarget = validSearchTarget(view.searchTarget);
  state.itemSort = BROWSE_SORTS.includes(view.itemSort) ? view.itemSort : 'date_desc';
  state.itemSortExplicit = true;
  state.itemUndatedOnly = Boolean(view.itemUndatedOnly);
  state.itemDateFrom = state.itemUndatedOnly ? '' : (view.itemDateFrom || '');
  state.itemDateTo = state.itemUndatedOnly ? '' : (view.itemDateTo || '');
  state.activeTriage = validBrowseTriage(view.activeTriage);
  state.duplicatesOnly = Boolean(view.duplicatesOnly);
  state.selectedIds.clear();

  const searchInput = $('#searchInput');
  if (searchInput) searchInput.value = state.search;

  if (view.artistId) {
    const artist = state.artists.find(row => artistIdNumber(row.id) === artistIdNumber(view.artistId)) || null;
    if (!artist) {
      toast(t('视图关联的画师不存在'), 'error');
      return false;
    }
    const alreadyCurrent = state.currentArtist && artistIdNumber(state.currentArtist.id) === artistIdNumber(artist.id);
    if (!alreadyCurrent) {
      const loaded = await selectArtist(artist.id, {
        preserveBrowseState: true,
        loadItems: false,
        history: false,
        deferRender: true,
      });
      if (loaded === false) return false;
    }
    const artistTags = currentArtistTagsPool();
    const matchedTags = view.selectedTags.length
      ? (artistTags.length ? view.selectedTags.filter(name => artistTags.some(row => row.name === name)) : view.selectedTags)
      : [];
    state.selectedTags = matchedTags;
    state.globalTagName = '';
    if (view.activeRole === BROWSE_KINDS.untagged) {
      state.activeRole = BROWSE_KINDS.untagged;
      state.selectedTags = [];
    } else if (matchedTags.length > 0) {
      const first = artistTags.find(row => row.name === matchedTags[0]);
      state.activeRole = first ? String(first.id) : null;
    } else if (
      view.activeRole && !String(view.activeRole).startsWith('__')
      && artistTags.some(row => String(row.id) === String(view.activeRole))
    ) {
      state.activeRole = String(view.activeRole);
      const matched = artistTags.find(row => String(row.id) === String(view.activeRole));
      state.selectedTags = matched?.name ? [matched.name] : [];
    } else {
      state.activeRole = null;
    }
    state.activeMedia = view.activeMedia && Object.values(MEDIA_BROWSE_KINDS).includes(view.activeMedia)
      ? view.activeMedia
      : null;
    state.activeFolder = view.activeFolder && folderTreeHasPath(state.folders, view.activeFolder)
      ? view.activeFolder
      : null;
  } else {
    clearCurrentArtistScope();
    state.selectedTags = normalizeSelectedTags(view.selectedTags);
    state.globalTagName = serializeBrowseTagsParam(state.selectedTags);
    state.activeRole = (view.activeRole === BROWSE_KINDS.favorites || view.activeMedia === BROWSE_KINDS.favorites)
      ? BROWSE_KINDS.favorites
      : null;
    state.activeMedia = null;
  }

  renderBrowseChrome({ syncControls: true, includeEditTagPicker: true, includeEditBar: true });
  scrollToItemsTop();
  syncBrowseUrl('push');
  await loadOrClearBrowseItems();
  return true;
}

export function getArtistHistory(knownArtists = null) {
  const rawText = storage.get(ARTIST_HISTORY_STORAGE_KEY, null);
  if (!rawText) return [];
  let parsed;
  try {
    parsed = JSON.parse(rawText);
  } catch (_) {
    storage.setJson(ARTIST_HISTORY_STORAGE_KEY, []);
    return [];
  }
  const source = Array.isArray(parsed) ? parsed : [];
  const artists = knownArtists || (
    state.artistsLoaded && !state.artistsLoadError && !state.bootInitializing
      ? state.artists
      : null
  );
  const knownIds = artists ? new Set(artists.map(artist => artistIdNumber(artist.id)).filter(Boolean)) : null;
  const seen = new Set();
  const cleaned = source.map(row => {
    if (!row || typeof row !== 'object') return null;
    const id = artistIdNumber(row.id);
    const lastVisitedAt = Number(row.lastVisitedAt);
    const visitCount = Number(row.visitCount);
    if (
      !id || !Number.isFinite(lastVisitedAt) || lastVisitedAt <= 0
      || !Number.isSafeInteger(visitCount) || visitCount <= 0
      || (knownIds && !knownIds.has(id)) || seen.has(id)
    ) {
      return null;
    }
    seen.add(id);
    return { id, lastVisitedAt, visitCount };
  }).filter(Boolean)
    .sort((a, b) => b.lastVisitedAt - a.lastVisitedAt || b.visitCount - a.visitCount || a.id - b.id)
    .slice(0, MAX_ARTIST_HISTORY);
  if (JSON.stringify(cleaned) !== JSON.stringify(source)) storage.setJson(ARTIST_HISTORY_STORAGE_KEY, cleaned);
  return cleaned;
}

let artistsByIdMemo = { source: null, len: -1, map: null };

function artistsByIdMap() {
  const list = state.artists || [];
  if (artistsByIdMemo.source !== list || artistsByIdMemo.len !== list.length || !artistsByIdMemo.map) {
    const map = new Map();
    for (const artist of list) {
      const id = artistIdNumber(artist?.id);
      if (id) map.set(id, artist);
    }
    artistsByIdMemo = { source: list, len: list.length, map };
  }
  return artistsByIdMemo.map;
}

export function recentArtistList() {
  const artists = artistsByIdMap();
  return getArtistHistory().map(row => artists.get(row.id)).filter(Boolean);
}

export function naturalArtistList(artists = state.artists) {
  return artists.toSorted((a, b) => (
    compareNameParts(a.name, b.name) || (artistIdNumber(a.id) || 0) - (artistIdNumber(b.id) || 0)
  ));
}

export function artistOptionButtonHtml(artist, className = 'artist-option', extraAttrs = '') {
  return `<button class="${className}" type="button"${extraAttrs} data-i18n-skip data-i18n-skip-subtree data-artist-id="${artist.id}" title="${escHtml(artist.path || artist.name)}">
    <span>${escHtml(artist.name)}</span>
    <strong>${artist.item_count || 0}</strong>
  </button>`;
}

export function bindArtistChoiceContainer(container) {
  if (!container || container.dataset.artistChoiceBound === '1') return;
  container.dataset.artistChoiceBound = '1';
  container.addEventListener('click', e => {
    const target = e.target instanceof Element ? e.target : null;
    const favBtn = target?.closest('[data-global-favorites]');
    if (favBtn && container.contains(favBtn)) {
      selectGlobalBrowse({ role: BROWSE_KINDS.favorites });
      return;
    }
  const btn = target?.closest('[data-artist-id]');
  if (btn && container.contains(btn)) {
    selectArtist(btn.dataset.artistId);
  }
  });
}

export function recordArtistVisit(id) {
  const artistId = artistIdNumber(id);
  if (!artistId || !state.artists.some(artist => artistIdNumber(artist.id) === artistId)) return;
  const history = getArtistHistory();
  const previous = history.find(row => row.id === artistId);
  const next = [{
    id: artistId,
    lastVisitedAt: Date.now(),
    visitCount: (previous?.visitCount || 0) + 1,
  }, ...history.filter(row => row.id !== artistId)].slice(0, MAX_ARTIST_HISTORY);
  storage.setJson(ARTIST_HISTORY_STORAGE_KEY, next);
  renderLibraryEmptyState();
}

export function artistRouteName(artist) {
  return String(artist?.name || '').trim() || `artist-${artist?.id || 'unknown'}`;
}

export function artistRouteKey(segment) {
  try {
    return encodeURIComponent(decodeURIComponent(String(segment || ''))).toLowerCase();
  } catch (_) {
    return '';
  }
}

let routeCache = { ref: null, len: -1, entries: [], byId: new Map(), byKey: new Map() };

function ensureArtistRouteCache(artists = state.artists) {
  if (artists === routeCache.ref && Array.isArray(artists) && artists.length === routeCache.len) {
    return routeCache;
  }
  const rows = (artists || []).filter(artist => artist && artist.id != null);
  const nameCounts = new Map();
  const bases = new Map();
  for (const artist of rows) {
    const id = String(artist.id);
    const nameKey = artistRouteName(artist).toLowerCase();
    nameCounts.set(nameKey, (nameCounts.get(nameKey) || 0) + 1);
    bases.set(id, encodeURIComponent(artistRouteName(artist)));
  }

  const suffixes = new Map();
  for (const artist of rows) {
    const id = String(artist.id);
    const nameKey = artistRouteName(artist).toLowerCase();
    if ((nameCounts.get(nameKey) || 0) > 1 || ARTIST_ROUTE_RESERVED_SEGMENTS.has(artistRouteKey(bases.get(id)))) {
      suffixes.set(id, `--${id}`);
    }
  }

  let entries = [];
  for (let attempt = 0; attempt <= rows.length; attempt += 1) {
    const bySegment = new Map();
    entries = rows.map(artist => {
      const id = String(artist.id);
      const segment = `${bases.get(id)}${suffixes.get(id) || ''}`;
      const entry = { artist, id, segment };
      const key = artistRouteKey(segment);
      if (!bySegment.has(key)) bySegment.set(key, []);
      bySegment.get(key).push(entry);
      return entry;
    });
    const collisions = [...bySegment.values()].filter(group => group.length > 1);
    if (!collisions.length) break;
    collisions.flat().forEach(entry => {
      suffixes.set(entry.id, `${suffixes.get(entry.id) || ''}--${entry.id}`);
    });
  }
  const byId = new Map();
  const byKey = new Map();
  for (const entry of entries) {
    byId.set(entry.id, entry);
    byKey.set(artistRouteKey(entry.segment), entry);
  }
  routeCache = { ref: artists, len: Array.isArray(artists) ? artists.length : -1, entries, byId, byKey };
  return routeCache;
}

export function artistRouteEntries(artists = state.artists) {
  return ensureArtistRouteCache(artists).entries;
}

export function artistRoutePath(artist) {
  const entry = ensureArtistRouteCache().byId.get(String(artist?.id || ''));
  return entry ? `/${entry.segment}` : '/';
}

export function artistFromBrowsePath() {
  const raw = stripBasePath(location.pathname).replace(/^\/+|\/+$/g, '');
  if (!raw || raw.includes('/')) return null;
  const key = artistRouteKey(raw);
  return key ? (ensureArtistRouteCache().byKey.get(key)?.artist || null) : null;
}

export function validBrowseTriage(value) {
  return value === 'inbox' || value === 'archived' ? value : 'all';
}

export function browseUrlParams() {
  const params = new URLSearchParams();
  if (state.mode === 'moves') {
    params.set('tab', state.maintenanceView || 'overview');
    return params;
  }
  const selectedTags = normalizeSelectedTags(state.selectedTags);
  const activeRole = String(state.activeRole || '');
  if (activeRole === BROWSE_KINDS.untagged) {
    params.set('tag', 'untagged');
  } else if (state.currentArtist && selectedTags.length > 1) {
    params.set('tags', serializeBrowseTagsParam(selectedTags));
  } else if (activeRole && !activeRole.startsWith('__')) {
    params.set('tag', activeRole);
  } else if (state.currentArtist && selectedTags.length === 1) {
    params.set('tags', selectedTags[0]);
  }

  const mediaVal = String(state.activeMedia || '')
    || (Object.values(MEDIA_BROWSE_KINDS).includes(activeRole) ? activeRole : '');
  if (mediaVal) {
    const kind = Object.keys(MEDIA_BROWSE_KINDS).find(key => MEDIA_BROWSE_KINDS[key] === mediaVal);
    if (kind) params.set('kind', kind);
  }
  if (state.currentArtist && state.activeFolder) params.set('folder', state.activeFolder);
  if (!state.currentArtist) {
    const globalTags = selectedTags.length ? serializeBrowseTagsParam(selectedTags) : String(state.globalTagName || '').trim();
    if (globalTags) params.set('tags', globalTags);
  }
  if (state.search) params.set('q', state.search);
  if (state.searchScope !== 'auto') params.set('scope', state.searchScope);
  if (state.searchTarget !== 'all') params.set('target', state.searchTarget);
  if (state.itemSort !== 'date_desc' || state.itemSortExplicit) params.set('sort', state.itemSort);
  if (state.itemUndatedOnly) {
    params.set('undated', '1');
  } else {
    if (state.itemDateFrom) params.set('from', state.itemDateFrom);
    if (state.itemDateTo) params.set('to', state.itemDateTo);
  }
  if (state.view !== 'grid') params.set('view', state.view);
  if (state.duplicatesOnly && isDuplicateFilesScopeActive()) params.set('duplicates', '1');
  if (state.activeTriage && state.activeTriage !== 'all') params.set('triage', state.activeTriage);
  applyAdvancedFilterParams(params, state, { includeSortSeed: true });
  if (state.returnToView) params.set('return_to', state.returnToView);
  return params;
}

export function syncBrowseUrl(method = 'replace') {
  const query = browseUrlParams().toString();
  const path = (state.mode !== 'moves' && state.currentArtist) ? artistRoutePath(state.currentArtist) : '/';
  const url = withBasePath(path) + (query ? `?${query}` : '') + location.hash;
  if (method === 'push') {
    if (url !== location.pathname + location.search + location.hash) history.pushState(null, '', url);
  } else {
    history.replaceState(null, '', url);
  }
}

export function updateBrowseReturnButton() {
  const btn = $('#browseReturnBtn');
  if (!btn) return;
  const from = state.returnToView;
  if (from && state.mode !== 'moves') {
    btn.hidden = false;
    btn.textContent = from === 'downloads' ? '← 返回下载' : '← 返回维护';
    btn.title = from === 'downloads' ? '返回下载' : '返回维护';
  } else {
    btn.hidden = true;
  }
}

export async function restoreBrowseUrl() {
  const seq = nextRequestSeq('urlRestoreSeq');
  const params = new URLSearchParams(location.search);
  const tab = params.get('tab');
  if (tab) {
    state.maintenanceView = tab;
    state.returnToView = null;
    updateBrowseReturnButton();
    const { applyMode } = await import('./events.js');
    applyMode('moves');
    setMaintenanceView(tab, { syncUrl: false });
    return;
  }

  // Never resolve or rewrite browse deep links against a temporary empty artist
  // list while the backend is initializing or artist loading failed; BootGate
  // will rerun restoreBrowseUrl() once artists load.
  if (state.bootInitializing || state.artistsLoadError) {
    return;
  }

  if (state.mode === 'moves') {
    await ensureBrowseModeActive();
  }
  state.returnToView = params.get('return_to') || null;
  updateBrowseReturnButton();

  const legacyArtist = state.artists.find(row => String(row.id) === (params.get('artist') || '')) || null;
  const artist = artistFromBrowsePath() || legacyArtist;
  const dateFrom = validBrowseDate(params.get('from'));
  const dateTo = validBrowseDate(params.get('to'));
  const validRange = !dateFrom || !dateTo || dateFrom <= dateTo;

  state.search = params.get('q') || '';
  state.searchScope = validSearchScope(params.get('scope'));
  state.searchTarget = validSearchTarget(params.get('target'));
  const restoredSort = params.get('sort');
  const savedSort = getSavedItemSort();
  if (BROWSE_SORTS.includes(restoredSort)) {
    state.itemSort = restoredSort;
    state.itemSortExplicit = true;
  } else if (savedSort) {
    state.itemSort = savedSort;
    state.itemSortExplicit = true;
  } else {
    state.itemSort = 'date_desc';
    state.itemSortExplicit = false;
  }

  const savedDates = getSavedItemDates();
  const restoredUndated = params.get('undated') === '1' || params.get('undated') === 'true';
  state.itemUndatedOnly = restoredUndated;
  if (restoredUndated) {
    state.itemDateFrom = '';
    state.itemDateTo = '';
  } else if (params.has('from') || params.has('to')) {
    state.itemDateFrom = validRange ? dateFrom : '';
    state.itemDateTo = validRange ? dateTo : '';
  } else {
    state.itemDateFrom = savedDates.from || '';
    state.itemDateTo = savedDates.to || '';
  }

  const adv = parseAdvancedFilterParams(params);
  assignAdvancedFiltersToState(adv);
  state.poolId = adv.poolId;
  state.poolName = adv.poolId ? (state.poolName || '') : '';
  state.randomSeed = state.itemSort === 'random'
    ? (adv.randomSeed || state.randomSeed || generateRandomSeed())
    : '';
  state.view = BROWSE_VIEWS.includes(params.get('view')) ? params.get('view') : 'grid';
  resetBrowseFacetState();

  const rawTag = params.get('tag') || '';
  const rawTags = parseBrowseTagsParam(params.get('tags') || '');
  const rawKind = params.get('kind') || '';
  const rawFolder = params.get('folder') || '';
  const canOverlapItems = Boolean(artist && !rawFolder && !rawTags.length && (!rawTag || rawTag === 'untagged'));
  let overlappedItemsPromise = null;
  let artistLoaded = true;
  if (artist) {
    const selectOpts = { preserveBrowseState: true, loadItems: false, history: false, deferRender: true };
    if (canOverlapItems) {
      state.activeRole = (rawTag === 'untagged' || rawKind === 'untagged') ? BROWSE_KINDS.untagged : null;
      state.activeMedia = MEDIA_BROWSE_KINDS[rawKind] || null;
      state.duplicatesOnly = params.get('duplicates') === '1';
      state.activeTriage = validBrowseTriage(params.get('triage'));
      const artistPromise = selectArtist(artist.id, selectOpts);
      if (state.currentArtist) overlappedItemsPromise = loadItems();
      artistLoaded = await artistPromise;
    } else {
      artistLoaded = await selectArtist(artist.id, selectOpts);
    }
  } else {
    state.currentArtist = null;
    state.stats = null;
    state.tags = [];
    state.folders = null;
    clearUI();
  }
  if (!isCurrentRequestSeq('urlRestoreSeq', seq)) return;

  const tag = params.get('tag') || '';
  const tagId = state.currentArtist && state.tags.some(row => String(row.id) === tag) ? tag : '';
  const kind = params.get('kind') || '';
  const untaggedRole = state.currentArtist && (tag === 'untagged' || kind === 'untagged') ? BROWSE_KINDS.untagged : null;
  const globalFavRole = !state.currentArtist && kind === 'favorites' ? BROWSE_KINDS.favorites : null;
  state.activeRole = tagId || untaggedRole || globalFavRole || null;
  state.activeMedia = state.currentArtist && MEDIA_BROWSE_KINDS[kind] ? MEDIA_BROWSE_KINDS[kind] : null;
  if (state.currentArtist) {
    if (rawTags.length > 0 && !untaggedRole) {
      const matchedTags = state.tags.length
        ? rawTags.filter(name => state.tags.some(row => row.name === name))
        : rawTags;
      state.selectedTags = matchedTags;
      const firstMatched = matchedTags.length ? state.tags.find(row => row.name === matchedTags[0]) : null;
      if (firstMatched) state.activeRole = String(firstMatched.id);
    } else if (tagId) {
      const matched = state.tags.find(row => String(row.id) === tagId);
      state.selectedTags = matched?.name ? [matched.name] : [];
    } else if (tag && tag !== 'untagged') {
      const matchedByName = state.tags.find(row => row.name === tag);
      state.activeRole = matchedByName ? String(matchedByName.id) : state.activeRole;
      state.selectedTags = matchedByName ? [matchedByName.name] : [];
    } else {
      state.selectedTags = [];
    }
    state.globalTagName = '';
  } else {
    const globalTags = rawTags.length ? rawTags : (tag && tag !== 'untagged' ? parseBrowseTagsParam(tag) : []);
    state.selectedTags = globalTags;
    state.globalTagName = serializeBrowseTagsParam(globalTags);
  }
  const folder = params.get('folder') || '';
  state.activeFolder = state.currentArtist && folderTreeHasPath(state.folders, folder) ? folder : null;
  state.duplicatesOnly = params.get('duplicates') === '1';
  state.activeTriage = validBrowseTriage(params.get('triage'));

  $('#searchInput').value = state.search;
  $$('#desktopViewToggle [data-view]').forEach(btn => {
    const active = btn.dataset.view === state.view;
    btn.classList.toggle('active', active);
    btn.setAttribute('aria-pressed', String(active));
  });
  renderBrowseChrome({ syncControls: true, includeEditTagPicker: true });
  updateBrowseReturnButton();
  syncBrowseUrl('replace');
  state.browseUrlRestored = true;
  if (overlappedItemsPromise) {
    if (artistLoaded !== false) await overlappedItemsPromise;
    else overlappedItemsPromise.catch(() => {});
  } else {
    await loadOrClearBrowseItems();
  }
}

let duplicateFoldersSeq = 0;
let bootGateTimer = null;
let bootGatePolling = false;
let bootGateConsecutiveErrors = 0;

function normalizeBootInitializing(payload = null) {
  const prev = state.bootInitializing || {};
  const rawPhase = payload && typeof payload.phase === 'string' ? payload.phase.trim() : '';
  const rawElapsed = payload && payload.elapsed_seconds != null ? Number(payload.elapsed_seconds) : NaN;
  return {
    phase: rawPhase || prev.phase || '',
    elapsedSeconds: Number.isFinite(rawElapsed) ? Math.max(0, Math.floor(rawElapsed)) : (prev.elapsedSeconds ?? null),
  };
}

export function stopBootGateWatch() {
  if (bootGateTimer) {
    clearTimeout(bootGateTimer);
    bootGateTimer = null;
  }
  bootGatePolling = false;
  bootGateConsecutiveErrors = 0;
}

function scheduleBootGatePoll() {
  if (bootGateTimer) clearTimeout(bootGateTimer);
  bootGateTimer = state.bootInitializing ? setTimeout(pollBootGateHealth, bootGatePoll.intervalMs) : null;
}

async function pollBootGateHealth() {
  bootGateTimer = null;
  if (!state.bootInitializing || bootGatePolling) return;
  if (typeof document !== 'undefined' && document.hidden) {
    scheduleBootGatePoll();
    return;
  }
  bootGatePolling = true;
  try {
    const health = await API.get('/api/health', { skipInitializingRetry: true });
    bootGateConsecutiveErrors = 0;
    if (health && health.initializing === true) {
      state.bootInitializing = normalizeBootInitializing(health);
      state.healthSummary = health;
      renderLibraryEmptyState();
      if (state.mode === 'moves' && (state.maintenanceView || 'overview') === 'overview') {
        renderHealthSummary().catch(() => {});
      }
      return;
    }
    stopBootGateWatch();
    state.bootInitializing = null;
    state.healthSummary = health;
    if (state.mode === 'moves') {
      loadMoveWorkbench({ preserveScroll: true, reason: 'boot_ready' }).catch(() => {});
      if (!state.artists.length) loadArtists().catch(() => {});
    } else {
      await loadArtists();
      if (!state.bootInitializing && !state.artistsLoadError) await restoreBrowseUrl();
    }
  } catch (e) {
    if (isAbortError(e)) return;
    bootGateConsecutiveErrors += 1;
    if (bootGateConsecutiveErrors >= bootGatePoll.maxConsecutiveErrors) {
      stopBootGateWatch();
      state.bootInitializing = null;
      if (!state.artists.length && state.mode !== 'moves') {
        state.artistsLoadError = true;
        renderLibraryEmptyState();
        toast('加载画师失败', 'error');
      }
    }
  } finally {
    bootGatePolling = false;
    if (state.bootInitializing) scheduleBootGatePoll();
  }
}

export function startBootGateWatch(payload = null) {
  state.bootInitializing = normalizeBootInitializing(payload);
  state.artistsLoadError = false;
  renderLibraryEmptyState();
  if (!bootGateTimer && !bootGatePolling) scheduleBootGatePoll();
}

export function installBootGateListener() {
  setInitializingListener(body => startBootGateWatch(body));
}

export async function loadArtists() {
  try {
    const isColdMaintenanceTab = !state.artistsLoaded
      && typeof location !== 'undefined'
      && Boolean(new URLSearchParams(location.search || '').get('tab'));
    const artists = await API.get('/api/artists', isColdMaintenanceTab ? { skipInitializingRetry: true } : {});
    stopBootGateWatch();
    state.bootInitializing = null;
    state.artistsLoadError = false;
    state.artists = Array.isArray(artists) ? artists.filter(row => row && typeof row === 'object') : [];
    state.artistsLoaded = true;
    const dupSeqExpected = duplicateFoldersSeq + 1;
    loadDuplicateFolders().catch(() => {
      if (dupSeqExpected !== duplicateFoldersSeq) return;
      state.duplicateFolders = [];
      renderDuplicateFolders();
    });
    if (state.currentArtist) {
      state.currentArtist = state.artists.find(a => a.id === state.currentArtist.id) || null;
    }
    if (!state.artists.length) toast('画师列表为空', 'error');
  } catch (e) {
    duplicateFoldersSeq += 1;
    state.artistsLoaded = false;
    state.artists = [];
    state.duplicateFolders = [];
    renderDuplicateFolders();
    if (isInitializingError(e)) {
      state.artistsLoadError = false;
      startBootGateWatch(e.body || {});
    } else {
      state.artistsLoadError = true;
      toast('加载画师失败', 'error');
    }
  }
  setArtistSearchLabel();
  renderLibraryEmptyState();
}

async function loadDuplicateFolders() {
  const reqSeq = ++duplicateFoldersSeq;
  const duplicates = await API.get('/api/artists/duplicates', { priority: 'low' });
  if (reqSeq !== duplicateFoldersSeq) return;
  state.duplicateFolders = Array.isArray(duplicates.groups)
    ? duplicates.groups.filter(row => row && typeof row === 'object')
    : [];
  renderDuplicateFolders();
}

const artistReq = createLatestRequest('artistLoadSeq');

export async function selectArtist(id, options = {}) {
  const preservedScrollTop = state.mode === 'moves' ? movePanelScrollTop() : null;
  const req = artistReq.next();
  setArtistLinksAbortSignal(undefined);
  resetArtistLinks();
  resetArtistProfileLinks();
  state.currentArtist = id ? state.artists.find(a => a.id === parseInt(id)) : null;
  setArtistSearchLabel();
  closeArtistDropdown();
  if (!options.preserveBrowseState) {
    resetBrowseFacetState(options.tagId ? String(options.tagId) : null);
    assignAdvancedFiltersToState(normalizeAdvancedFilters({}));
    Object.assign(state, { poolId: null, poolName: '', tagSearchResults: [], search: '' });
    $('#searchInput').value = '';
    resetSidebarFilters();
    syncSearchOptionsControl();
  }
  resetEditSelectionContext(state.currentArtist);
  if (!state.currentArtist) {
    artistReq.abort();
    clearUI();
    if (options.history !== false) syncBrowseUrl(options.history || 'push');
    return true;
  }

  setArtistLinksAbortSignal(req.signal);
  const fetchOpts = req.signal ? { signal: req.signal } : undefined;
  renderLibraryEmptyState();
  const artistId = state.currentArtist.id;
  loadArtistLinks(artistId, req.seq);
  loadArtistProfileLinks(artistId, req.seq);

  const metaPromise = Promise.all([
    API.get(`/api/artists/${artistId}/stats`, fetchOpts),
    API.get(`/api/tags?artist_id=${artistId}`, fetchOpts),
    API.get(`/api/folders?artist_id=${artistId}`, fetchOpts),
  ]);
  let itemsPromise = null;
  if (options.loadItems !== false && state.mode !== 'moves') {
    if (options.history !== false) syncBrowseUrl(options.history || 'push');
    scrollToItemsTop();
    itemsPromise = loadItems();
  }

  try {
    const [stats, tags, folders] = await metaPromise;
    if (!req.isCurrent()) {
      itemsPromise?.catch(() => {});
      return false;
    }
    state.stats = (stats && typeof stats === 'object' && !Array.isArray(stats)) ? stats : null;
    state.tags = Array.isArray(tags) ? tags.filter(row => row && typeof row === 'object') : [];
    if (options.tagId && !state.selectedTags?.length) {
      const matched = state.tags.find(row => String(row.id) === String(options.tagId));
      if (matched?.name) state.selectedTags = [matched.name];
    }
    state.editContextKey = String(artistId);
    state.folders = (folders && typeof folders === 'object' && !Array.isArray(folders)) ? folders : null;
    if (!options.deferRender) {
      renderSidebar();
      renderFolderTree();
      renderEditTagPicker();
      renderToolbar();
    }
    if (state.mode === 'moves') {
      await loadMoveWorkbench({ preserveScroll: true });
      restoreMovePanelScroll(preservedScrollTop);
      recordArtistVisit(artistId);
      return true;
    }
  } catch (e) {
    itemsPromise?.catch(() => {});
    if (isAbortError(e) || !req.isCurrent()) return false;
    clearUI();
    toast('加载画师数据失败', 'error');
    return false;
  }
  recordArtistVisit(artistId);
  if (options.loadItems === false) return true;
  if (itemsPromise) await itemsPromise;
  return true;
}

export async function selectPool(poolOrId, options = {}) {
  const poolObj = poolOrId && typeof poolOrId === 'object' ? poolOrId : null;
  const poolId = normalizePositiveInt(poolObj ? poolObj.id : poolOrId);
  const poolName = poolObj ? String(poolObj.name || '').trim() : String(options.name || '').trim();
  if (state.mode === 'moves') {
    await ensureBrowseModeActive();
  }
  clearCurrentArtistScope();
  resetBrowseFacetState();
  Object.assign(state, { poolId, poolName: poolId ? poolName : '', tagSearchResults: [] });
  resetEditSelectionContext(null);
  closeArtistDropdown();
  renderBrowseChrome({ syncControls: true, includeEditBar: true });
  if (options.history !== false) syncBrowseUrl(options.history || 'push');
  scrollToItemsTop();
  await loadOrClearBrowseItems(Boolean(poolId));
}

export async function applyAdvancedFilters(rawFilters = {}, options = {}) {
  const norm = normalizeAdvancedFilters(rawFilters);
  assignAdvancedFiltersToState(norm);
  if ('poolId' in rawFilters || 'pool_id' in rawFilters) {
    state.poolId = norm.poolId;
    if (!norm.poolId) state.poolName = '';
  }
  const requestedSort = rawFilters.sort ?? rawFilters.itemSort;
  if (requestedSort && BROWSE_SORTS.includes(requestedSort)) {
    state.itemSort = requestedSort;
    state.itemSortExplicit = true;
    saveItemSort(requestedSort);
  } else if (rawFilters.randomSort === false && state.itemSort === 'random') {
    state.itemSort = 'date_desc';
    state.itemSortExplicit = true;
    saveItemSort('date_desc');
  }
  state.randomSeed = state.itemSort === 'random'
    ? (norm.randomSeed || state.randomSeed || generateRandomSeed())
    : '';
  state.selectedIds.clear();
  setArtistSearchLabel();
  syncItemFilterControls();
  renderSidebar();
  renderToolbar();
  updateEditBar();
  scrollToItemsTop();
  if (options.history !== false) syncBrowseUrl(options.history || 'push');
  await loadOrClearBrowseItems();
}

export async function selectGlobalBrowse({
  role = null, tagName = '', tags = null, poolId = null, poolName = '', history = 'push',
} = {}) {
  clearCurrentArtistScope();
  state.activeRole = role || null;
  state.activeMedia = null;
  const nextGlobalTags = Array.isArray(tags) ? normalizeSelectedTags(tags) : parseBrowseTagsParam(tagName);
  state.selectedTags = nextGlobalTags;
  state.globalTagName = serializeBrowseTagsParam(nextGlobalTags);
  state.poolId = normalizePositiveInt(poolId);
  state.poolName = state.poolId ? String(poolName || '').trim() : '';
  state.tagSearchResults = [];
  state.search = '';
  const searchInput = $('#searchInput');
  if (searchInput) searchInput.value = '';
  syncSearchOptionsControl();
  resetEditSelectionContext(null);
  closeArtistDropdown();
  renderBrowseChrome();
  if (history !== false) syncBrowseUrl(history || 'push');
  scrollToItemsTop();
  await loadItems();
}

export function focusArtistPicker() {
  const input = $('#artistSearch');
  if (!input) return;
  renderArtistDropdown('');
  requestAnimationFrame(() => {
    try { input.focus({ preventScroll: true }); } catch (_) { input.focus(); }
    try { input.select(); } catch (_) {}
  });
}

export function artistOptionLabel(artist) {
  return `${artist.name} (${artist.item_count})`;
}

export function setArtistSearchLabel(value = null) {
  const input = $('#artistSearch');
  if (!input) return;
  if (value !== null) {
    input.value = value;
  } else if (state.currentArtist) {
    input.value = artistOptionLabel(state.currentArtist);
  } else if (state.poolId) {
    input.value = state.poolName
      ? t('画集：{name}', { name: state.poolName })
      : t('画集 #{id}', { id: state.poolId });
  } else if (state.globalTagName || (Array.isArray(state.selectedTags) && state.selectedTags.length > 0)) {
    const tags = normalizeSelectedTags(state.selectedTags?.length ? state.selectedTags : state.globalTagName);
    input.value = tags.length > 1 ? tags.join(' + ') : (tags[0] || state.globalTagName);
  } else if (state.activeRole === BROWSE_KINDS.favorites) {
    input.value = t('★ 全库收藏');
  } else {
    input.value = '';
  }
}

export function artistMatchesQuery(artist, query) {
  return Boolean(artist && typeof artist === 'object' && searchableTextMatches(query, artist.name, artist.search_text));
}

export function renderArtistDropdown(query = '') {
  const dropdown = $('#artistDropdown');
  if (!dropdown) return;
  const trimmedQuery = query.trim();
  let results;
  if (!trimmedQuery) {
    results = state.artists.slice(0, MAX_ARTIST_DROPDOWN_RESULTS);
  } else {
    const prepared = prepareSearchQuery(trimmedQuery);
    results = [];
    for (const artist of state.artists) {
      if (artist && typeof artist === 'object' && preparedSearchMatches(prepared, artist.name, artist.search_text)) {
        results.push(artist);
        if (results.length >= MAX_ARTIST_DROPDOWN_RESULTS) break;
      }
    }
  }
  $('#artistPicker').classList.add('open');
  dropdown.classList.add('open');
  $('#artistSearch')?.setAttribute('aria-expanded', 'true');
  let optionIndex = 0;
  const currentId = state.currentArtist ? Number(state.currentArtist.id) : null;
  const optionHtml = artist => artistOptionButtonHtml(
    artist,
    currentId !== null && Number(artist.id) === currentId ? 'artist-option is-current' : 'artist-option',
    ` role="option" aria-selected="false" id="artist-option-${optionIndex++}"`,
  );
  if (!results.length) {
    dropdown.innerHTML = '<div class="artist-empty">没有匹配的画师</div>';
    artistSearchCombobox.reset();
    return;
  }
  if (trimmedQuery) {
    dropdown.innerHTML = results.map(optionHtml).join('');
  } else {
    const favActive = !state.currentArtist && state.activeRole === BROWSE_KINDS.favorites ? ' is-current' : '';
    const globalShortcutHtml = `<button class="artist-global-shortcut${favActive}" type="button" role="option"`
      + ` aria-selected="false" id="artist-option-${optionIndex++}" data-global-favorites="1">`
      + `<span>${t('★ 全库收藏')}</span></button>`;
    const recent = recentArtistList().slice(0, MAX_ARTIST_DROPDOWN_RESULTS);
    const recentHtml = recent.length
      ? `<div class="artist-section-label">最近访问</div>${recent.map(optionHtml).join('')}`
      : '';
    dropdown.innerHTML = `${globalShortcutHtml}${recentHtml}`
      + `<div class="artist-section-label">全部画师</div>${results.map(optionHtml).join('')}`;
  }
  artistSearchCombobox.reset();
  bindArtistChoiceContainer(dropdown);
}

export function closeArtistDropdown() {
  $('#artistDropdown')?.classList.remove('open');
  $('#artistPicker').classList.remove('open');
  artistSearchCombobox.reset();
  $('#artistSearch')?.setAttribute('aria-expanded', 'false');
  setArtistSearchLabel();
}

export function artistDropdownOptions() {
  const dropdown = $('#artistDropdown');
  return dropdown ? Array.from(dropdown.querySelectorAll('.artist-global-shortcut, .artist-option')) : [];
}

const artistSearchCombobox = createComboboxController({
  getInput: () => $('#artistSearch'),
  getOptions: artistDropdownOptions,
  isOpen: () => Boolean($('#artistDropdown')?.classList.contains('open')),
  open: () => renderArtistDropdown($('#artistSearch')?.value || ''),
  close: closeArtistDropdown,
  onSelect: option => {
    if (option.dataset.globalFavorites === '1') {
      selectGlobalBrowse({ role: BROWSE_KINDS.favorites });
      return;
    }
    selectArtist(option.dataset.artistId);
  },
  idPrefix: 'artist-option-',
});

export function moveArtistDropdownActive(step) {
  return artistSearchCombobox.move(step);
}

export function moveArtistDropdownToEdge(toEnd) {
  return artistSearchCombobox.moveToEdge(toEnd);
}

export function selectFirstArtistResult() {
  return artistSearchCombobox.selectActive();
}
