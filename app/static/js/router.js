// Browse routing: artist path <-> selection, URL sync/restore, the artist
// picker dropdown, and the localStorage-backed browse preferences.

import { API } from './api.js';
import { state, nextRequestSeq, isCurrentRequestSeq } from './store.js';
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
import { resetArtistLinks, resetArtistProfileLinks, loadArtistLinks, loadArtistProfileLinks, setArtistLinksAbortSignal } from './views/links.js';
import { movePanelScrollTop, restoreMovePanelScroll } from './views/maintenance/shared.js';
import { loadMoveWorkbench, setMaintenanceView } from './views/maintenance/lazy.js';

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
const BROWSE_SORTS = ['date_desc', 'date_asc', 'name', 'name_desc', 'size', 'size_asc', 'scanned_desc'];
const BROWSE_VIEWS = ['grid', 'compact', 'list'];
const ARTIST_ROUTE_RESERVED_SEGMENTS = new Set(['.', '..', 'api', 'static', 'ws', 'favicon.ico']);

const ITEM_SORT_STORAGE_KEY = 'gallery.itemSort';
const ITEM_DATE_FROM_STORAGE_KEY = 'gallery.itemDateFrom';
const ITEM_DATE_TO_STORAGE_KEY = 'gallery.itemDateTo';
const TAG_SORT_STORAGE_KEY = 'gallery.tagSort';
const ARTIST_HISTORY_STORAGE_KEY = 'gallery.artist-history.v1';
const MAX_ARTIST_HISTORY = 6;
const MAX_ARTIST_DROPDOWN_RESULTS = 1000;

export { BROWSE_KINDS, MEDIA_BROWSE_KINDS, BROWSE_SORTS, BROWSE_VIEWS };

function getSavedItemSort() {
  try {
    const saved = localStorage.getItem(ITEM_SORT_STORAGE_KEY);
    if (saved && BROWSE_SORTS.includes(saved)) return saved;
  } catch (e) {}
  return null;
}

export function saveItemSort(sort) {
  try {
    if (sort && BROWSE_SORTS.includes(sort) && sort !== 'date_desc') {
      localStorage.setItem(ITEM_SORT_STORAGE_KEY, String(sort));
    } else {
      localStorage.removeItem(ITEM_SORT_STORAGE_KEY);
    }
  } catch (e) {}
}

export function getSavedItemDates() {
  try {
    const from = localStorage.getItem(ITEM_DATE_FROM_STORAGE_KEY) || '';
    const to = localStorage.getItem(ITEM_DATE_TO_STORAGE_KEY) || '';
    const dateFrom = validBrowseDate(from);
    const dateTo = validBrowseDate(to);
    if (!dateFrom || !dateTo || dateFrom <= dateTo) {
      return {from: dateFrom || '', to: dateTo || ''};
    }
  } catch (e) {}
  return {from: '', to: ''};
}

export function saveItemDates(from, to) {
  try {
    if (from) localStorage.setItem(ITEM_DATE_FROM_STORAGE_KEY, String(from));
    else localStorage.removeItem(ITEM_DATE_FROM_STORAGE_KEY);
    if (to) localStorage.setItem(ITEM_DATE_TO_STORAGE_KEY, String(to));
    else localStorage.removeItem(ITEM_DATE_TO_STORAGE_KEY);
  } catch (e) {}
}

export function getSavedTagSort() {
  try {
    const saved = localStorage.getItem(TAG_SORT_STORAGE_KEY);
    if (['default', 'name', 'count'].includes(saved)) return saved;
  } catch (e) {}
  return 'default';
}

export function saveTagSort(sort) {
  try {
    if (sort && sort !== 'default') {
      localStorage.setItem(TAG_SORT_STORAGE_KEY, String(sort));
    } else {
      localStorage.removeItem(TAG_SORT_STORAGE_KEY);
    }
  } catch (e) {}
}

function saveArtistHistory(history) {
  try {
    localStorage.setItem(ARTIST_HISTORY_STORAGE_KEY, JSON.stringify(history));
  } catch (e) {}
}

export function getArtistHistory(knownArtists = null) {
  let rawText = null;
  try {
    rawText = localStorage.getItem(ARTIST_HISTORY_STORAGE_KEY);
  } catch (e) {
    return [];
  }
  if (!rawText) return [];

  let parsed;
  try {
    parsed = JSON.parse(rawText);
  } catch (e) {
    saveArtistHistory([]);
    return [];
  }
  const source = Array.isArray(parsed) ? parsed : [];
  // A failed artist load is not evidence that an artist is gone: the catch path
  // leaves `state.artists` empty and `artistsLoaded` true, so filtering against
  // it dropped every row and wrote the empty list back over localStorage — one
  // transient /api/artists failure erased 最近访问 for good.
  const artists = knownArtists
    || (state.artistsLoaded && !state.artistsLoadError ? state.artists : null);
  const knownIds = artists
    ? new Set(artists.map(artist => artistIdNumber(artist.id)).filter(Boolean))
    : null;
  const seen = new Set();
  const cleaned = source.map(row => {
    if (!row || typeof row !== 'object') return null;
    const id = artistIdNumber(row.id);
    const lastVisitedAt = Number(row.lastVisitedAt);
    const visitCount = Number(row.visitCount);
    if (!id || !Number.isFinite(lastVisitedAt) || lastVisitedAt <= 0
      || !Number.isSafeInteger(visitCount) || visitCount <= 0
      || (knownIds && !knownIds.has(id)) || seen.has(id)) return null;
    seen.add(id);
    return {id, lastVisitedAt, visitCount};
  }).filter(Boolean)
    .sort((a, b) => b.lastVisitedAt - a.lastVisitedAt || b.visitCount - a.visitCount || a.id - b.id)
    .slice(0, MAX_ARTIST_HISTORY);
  if (JSON.stringify(cleaned) !== JSON.stringify(source)) saveArtistHistory(cleaned);
  return cleaned;
}

let artistsByIdMemo = {source: null, len: -1, map: null};

function artistsByIdMap() {
  const list = state.artists || [];
  if (artistsByIdMemo.source !== list || artistsByIdMemo.len !== list.length || !artistsByIdMemo.map) {
    const map = new Map();
    for (let i = 0; i < list.length; i += 1) {
      const artist = list[i];
      const id = artistIdNumber(artist?.id);
      if (id) map.set(id, artist);
    }
    artistsByIdMemo = {source: list, len: list.length, map};
  }
  return artistsByIdMemo.map;
}

export function recentArtistList() {
  const artists = artistsByIdMap();
  return getArtistHistory()
    .map(row => artists.get(row.id))
    .filter(Boolean);
}

export function naturalArtistList(artists = state.artists) {
  return artists.toSorted((a, b) =>
    compareNameParts(a.name, b.name) || (artistIdNumber(a.id) || 0) - (artistIdNumber(b.id) || 0)
  );
}

export function artistOptionButtonHtml(artist, className = 'artist-option', extraAttrs = '') {
  // The artist name and path are user data, so neither the label nor the title
  // may be rewritten by the i18n auto pass.
  return `<button class="${className}" type="button"${extraAttrs} data-i18n-skip data-i18n-skip-subtree data-artist-id="${artist.id}" title="${escHtml(artist.path || artist.name)}">
    <span>${escHtml(artist.name)}</span>
    <strong>${artist.item_count || 0}</strong>
  </button>`;
}

// Container-level click delegation for artist choice buttons; the container
// element outlives its innerHTML so one listener covers every render.
export function bindArtistChoiceContainer(container) {
  if (!container || container.dataset.artistChoiceBound === '1') return;
  container.dataset.artistChoiceBound = '1';
  container.addEventListener('click', e => {
    const target = e.target instanceof Element ? e.target : null;
    const favBtn = target ? target.closest('[data-global-favorites]') : null;
    if (favBtn && container.contains(favBtn)) {
      selectGlobalBrowse({role: BROWSE_KINDS.favorites});
      return;
    }
    const btn = target ? target.closest('[data-artist-id]') : null;
    if (!btn || !container.contains(btn)) return;
    selectArtist(btn.dataset.artistId);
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
  saveArtistHistory(next);
  renderLibraryEmptyState();
}

export function artistRouteName(artist) {
  const name = String(artist?.name || '').trim();
  return name || `artist-${artist?.id || 'unknown'}`;
}

export function artistRouteKey(segment) {
  try {
    return encodeURIComponent(decodeURIComponent(String(segment || ''))).toLowerCase();
  } catch (_) {
    return '';
  }
}

let cachedRouteArtistsRef = null;
let cachedRouteArtistsLen = -1;
let cachedRouteEntries = [];
let cachedRouteById = new Map();
let cachedRouteByKey = new Map();

function ensureArtistRouteCache(artists = state.artists) {
  if (artists === cachedRouteArtistsRef && Array.isArray(artists) && artists.length === cachedRouteArtistsLen) {
    return {entries: cachedRouteEntries, byId: cachedRouteById, byKey: cachedRouteByKey};
  }
  const rows = (artists || []).filter(artist => artist && artist.id != null);
  const nameCounts = new Map();
  const bases = new Map();
  rows.forEach(artist => {
    const id = String(artist.id);
    const nameKey = artistRouteName(artist).toLowerCase();
    nameCounts.set(nameKey, (nameCounts.get(nameKey) || 0) + 1);
    bases.set(id, encodeURIComponent(artistRouteName(artist)));
  });

  const suffixes = new Map();
  rows.forEach(artist => {
    const id = String(artist.id);
    const nameKey = artistRouteName(artist).toLowerCase();
    if ((nameCounts.get(nameKey) || 0) > 1 || ARTIST_ROUTE_RESERVED_SEGMENTS.has(artistRouteKey(bases.get(id)))) {
      suffixes.set(id, `--${id}`);
    }
  });

  let entries = [];
  for (let attempt = 0; attempt <= rows.length; attempt += 1) {
    const bySegment = new Map();
    entries = rows.map(artist => {
      const id = String(artist.id);
      const segment = `${bases.get(id)}${suffixes.get(id) || ''}`;
      const entry = {artist, id, segment};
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
  entries.forEach(entry => {
    byId.set(entry.id, entry);
    byKey.set(artistRouteKey(entry.segment), entry);
  });
  cachedRouteArtistsRef = artists;
  cachedRouteArtistsLen = Array.isArray(artists) ? artists.length : -1;
  cachedRouteEntries = entries;
  cachedRouteById = byId;
  cachedRouteByKey = byKey;
  return {entries, byId, byKey};
}

export function artistRouteEntries(artists = state.artists) {
  return ensureArtistRouteCache(artists).entries;
}

export function artistRoutePath(artist) {
  const id = String(artist?.id || '');
  const entry = ensureArtistRouteCache().byId.get(id);
  return entry ? `/${entry.segment}` : '/';
}

export function artistFromBrowsePath() {
  const raw = location.pathname.replace(/^\/+|\/+$/g, '');
  if (!raw || raw.includes('/')) return null;
  const key = artistRouteKey(raw);
  if (!key) return null;
  return ensureArtistRouteCache().byKey.get(key)?.artist || null;
}

// The archive triage filter ('all' | 'inbox' | 'archived') rides the browse URL
// like the other filters so a reload keeps the same scope.
export function validBrowseTriage(value) {
  return value === 'inbox' || value === 'archived' ? value : 'all';
}

export function browseUrlParams() {
  const params = new URLSearchParams();
  if (state.mode === 'moves') {
    params.set('tab', state.maintenanceView || 'overview');
    return params;
  }
  const activeRole = String(state.activeRole || '');
  if (activeRole === BROWSE_KINDS.untagged) {
    params.set('tag', 'untagged');
  } else if (activeRole && !activeRole.startsWith('__')) {
    params.set('tag', activeRole);
  }
  const activeMedia = String(state.activeMedia || '');
  const mediaVal = activeMedia || (Object.values(MEDIA_BROWSE_KINDS).includes(activeRole) ? activeRole : '');
  if (mediaVal) {
    const kind = Object.keys(MEDIA_BROWSE_KINDS).find(key => MEDIA_BROWSE_KINDS[key] === mediaVal);
    if (kind) params.set('kind', kind);
  }
  if (state.currentArtist && state.activeFolder) params.set('folder', state.activeFolder);
  if (!state.currentArtist && state.globalTagName) params.set('tags', state.globalTagName);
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
  if (state.returnToView) params.set('return_to', state.returnToView);
  return params;
}

export function syncBrowseUrl(method = 'replace') {
  const query = browseUrlParams().toString();
  const path = (state.mode !== 'moves' && state.currentArtist) ? artistRoutePath(state.currentArtist) : '/';
  const url = path + (query ? `?${query}` : '') + location.hash;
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
    setMaintenanceView(tab, {syncUrl: false});
    return;
  }

  if (state.mode === 'moves') {
    const { applyMode } = await import('./events.js');
    applyMode('browse', {skipLoad: true});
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
  state.searchTarget = params.get('target') === 'tags' ? 'tags' : 'all';
  const restoredSort = params.get('sort');
  const hasRestoredSort = BROWSE_SORTS.includes(restoredSort);
  const savedSort = getSavedItemSort();
  if (hasRestoredSort) {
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
  const hasParamFrom = params.has('from');
  const hasParamTo = params.has('to');
  const restoredUndated = params.get('undated') === '1' || params.get('undated') === 'true';
  state.itemUndatedOnly = restoredUndated;
  if (restoredUndated) {
    state.itemDateFrom = '';
    state.itemDateTo = '';
  } else if (hasParamFrom || hasParamTo) {
    state.itemDateFrom = validRange ? dateFrom : '';
    state.itemDateTo = validRange ? dateTo : '';
  } else {
    state.itemDateFrom = savedDates.from || '';
    state.itemDateTo = savedDates.to || '';
  }
  state.view = BROWSE_VIEWS.includes(params.get('view')) ? params.get('view') : 'grid';
  state.activeRole = null;
  state.activeMedia = null;
  state.globalTagName = '';
  state.activeFolder = null;
  state.duplicatesOnly = false;

  const rawTag = params.get('tag') || '';
  const rawKind = params.get('kind') || '';
  const rawFolder = params.get('folder') || '';
  const canOverlapItems = Boolean(
    artist && !rawFolder && (!rawTag || rawTag === 'untagged')
  );
  let overlappedItemsPromise = null;
  let artistLoaded = true;
  if (artist) {
    if (canOverlapItems) {
      state.activeRole = (rawTag === 'untagged' || rawKind === 'untagged') ? BROWSE_KINDS.untagged : null;
      state.activeMedia = MEDIA_BROWSE_KINDS[rawKind] || null;
      state.duplicatesOnly = params.get('duplicates') === '1';
      state.activeTriage = validBrowseTriage(params.get('triage'));
      const artistPromise = selectArtist(artist.id, {
        preserveBrowseState: true,
        loadItems: false,
        history: false,
        deferRender: true,
      });
      if (state.currentArtist) {
        overlappedItemsPromise = loadItems();
      }
      artistLoaded = await artistPromise;
    } else {
      artistLoaded = await selectArtist(artist.id, {
        preserveBrowseState: true,
        loadItems: false,
        history: false,
        deferRender: true,
      });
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
  state.globalTagName = !state.currentArtist ? (params.get('tags') || '').trim() : '';
  setArtistSearchLabel();
  const folder = params.get('folder') || '';
  state.activeFolder = state.currentArtist && folderTreeHasPath(state.folders, folder) ? folder : null;
  state.duplicatesOnly = params.get('duplicates') === '1';
  state.activeTriage = validBrowseTriage(params.get('triage'));

  $('#searchInput').value = state.search;
  syncSearchOptionsControl();
  syncItemFilterControls();
  $$('#desktopViewToggle [data-view]').forEach(btn => {
    const active = btn.dataset.view === state.view;
    btn.classList.toggle('active', active);
    btn.setAttribute('aria-pressed', String(active));
  });
  renderSidebar();
  renderFolderTree();
  renderEditTagPicker();
  renderToolbar();
  updateBrowseReturnButton();
  syncBrowseUrl('replace');
  state.browseUrlRestored = true;
  if (overlappedItemsPromise) {
    if (artistLoaded !== false) await overlappedItemsPromise;
    else overlappedItemsPromise.catch(() => {});
  } else if (state.currentArtist || isGlobalSearchActive()) {
    await loadItems();
  } else {
    clearUI();
  }
}

let duplicateFoldersSeq = 0;

export async function loadArtists() {
  try {
    const artists = await API.get('/api/artists');
    state.artistsLoadError = false;
    state.artists = Array.isArray(artists)
      ? artists.filter(row => row && typeof row === 'object')
      : [];
    // Duplicate-folder warnings are cosmetic; fetch them in the background so
    // cold boot and URL restoration do not wait on /api/artists/duplicates.
    const dupSeqExpected = duplicateFoldersSeq + 1;
    loadDuplicateFolders().catch(() => {
      if (dupSeqExpected !== duplicateFoldersSeq) return;
      state.duplicateFolders = [];
      renderDuplicateFolders();
    });
    if (state.currentArtist) {
      state.currentArtist = state.artists.find(a => a.id === state.currentArtist.id) || null;
    }
    if (state.artists.length === 0) {
      toast('画师列表为空', 'error');
    }
  } catch (e) {
    duplicateFoldersSeq += 1;
    state.artists = [];
    state.duplicateFolders = [];
    state.artistsLoadError = true;
    renderDuplicateFolders();
    toast('加载画师失败', 'error');
  }
  state.artistsLoaded = true;
  setArtistSearchLabel();
  renderLibraryEmptyState();
}

async function loadDuplicateFolders() {
  const reqSeq = ++duplicateFoldersSeq;
  const duplicates = await API.get('/api/artists/duplicates', {priority: 'low'});
  if (reqSeq !== duplicateFoldersSeq) return;
  state.duplicateFolders = Array.isArray(duplicates.groups)
    ? duplicates.groups.filter(row => row && typeof row === 'object')
    : [];
  renderDuplicateFolders();
}

let artistAbortController = null;

function resetArtistAbortController(createNext = false) {
  if (artistAbortController) {
    artistAbortController.abort();
    artistAbortController = null;
  }
  if (createNext && typeof AbortController === 'function') {
    artistAbortController = new AbortController();
  }
  const signal = artistAbortController ? artistAbortController.signal : undefined;
  setArtistLinksAbortSignal(signal);
  return signal;
}

export async function selectArtist(id, options = {}) {
  const seq = nextRequestSeq('artistLoadSeq');
  const preservedArtistChangeScrollTop = state.mode === 'moves' ? movePanelScrollTop() : null;
  resetArtistLinks();
  resetArtistProfileLinks();
  state.currentArtist = id ? state.artists.find(a => a.id === parseInt(id)) : null;
  setArtistSearchLabel();
  closeArtistDropdown();
  if (!options.preserveBrowseState) {
    state.activeRole = options.tagId ? String(options.tagId) : null;
    state.activeMedia = null;
    state.globalTagName = '';
    state.activeFolder = null;
    state.duplicatesOnly = false;
    state.tagSearchResults = [];
    state.search = '';
    $('#searchInput').value = '';
    resetSidebarFilters();
  }
  if (!options.preserveBrowseState) syncSearchOptionsControl();
  state.selectedIds.clear();
  state.editContextArtistId = state.currentArtist ? state.currentArtist.id : null;
  state.editContextKey = state.currentArtist ? String(state.currentArtist.id) : '';
  state.selectedEditTagIds.clear();
  state.selectedEditTagNames.clear();
  state.editTagQuery = '';
  resetCharacterTagSuggestions();
  const editTagSearch = $('#editTagSearch');
  if (editTagSearch) editTagSearch.value = '';
  if (!state.currentArtist) {
    resetArtistAbortController(false);
    clearUI();
    if (options.history !== false) syncBrowseUrl(options.history || 'push');
    return true;
  }
  const signal = resetArtistAbortController(true);
  const fetchOpts = signal ? {signal} : undefined;
  renderLibraryEmptyState();
  const artistId = state.currentArtist.id;
  // artistAbortController.signal is bound via setArtistLinksAbortSignal(signal)
  // so both initial artist link loads and in-dialog reloads abort on switch.
  loadArtistLinks(artistId, seq);
  loadArtistProfileLinks(artistId, seq);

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
    if (!isCurrentRequestSeq('artistLoadSeq', seq)) {
      if (itemsPromise) itemsPromise.catch(() => {});
      return false;
    }
    state.stats = (stats && typeof stats === 'object' && !Array.isArray(stats)) ? stats : null;
    state.tags = Array.isArray(tags)
      ? tags.filter(row => row && typeof row === 'object')
      : [];
    state.editContextKey = String(artistId);
    state.folders = (folders && typeof folders === 'object' && !Array.isArray(folders)) ? folders : null;
    if (!options.deferRender) {
      renderSidebar();
      renderFolderTree();
      renderEditTagPicker();
      renderToolbar();
    }
    if (state.mode === 'moves') {
      await loadMoveWorkbench({preserveScroll: true});
      restoreMovePanelScroll(preservedArtistChangeScrollTop);
      recordArtistVisit(artistId);
      return true;
    }
  } catch (e) {
    if (itemsPromise) itemsPromise.catch(() => {});
    if (isAbortError(e) || !isCurrentRequestSeq('artistLoadSeq', seq)) return false;
    clearUI();
    toast('加载画师数据失败', 'error');
    return false;
  }
  recordArtistVisit(artistId);
  if (options.loadItems === false) return true;
  if (itemsPromise) await itemsPromise;
  return true;
}

export async function selectGlobalBrowse({role = null, tagName = '', history = 'push'} = {}) {
  nextRequestSeq('artistLoadSeq');
  resetArtistAbortController(false);
  resetArtistLinks();
  resetArtistProfileLinks();
  state.currentArtist = null;
  state.stats = null;
  state.tags = [];
  state.folders = null;
  state.activeRole = role || null;
  state.activeMedia = null;
  state.globalTagName = tagName ? String(tagName).trim() : '';
  state.activeFolder = null;
  state.duplicatesOnly = false;
  state.tagSearchResults = [];
  state.search = '';
  const searchInput = $('#searchInput');
  if (searchInput) searchInput.value = '';
  syncSearchOptionsControl();
  state.selectedIds.clear();
  state.editContextArtistId = null;
  state.editContextKey = '';
  state.selectedEditTagIds.clear();
  state.selectedEditTagNames.clear();
  state.editTagQuery = '';
  resetCharacterTagSuggestions();
  closeArtistDropdown();
  setArtistSearchLabel();
  renderLibraryEmptyState();
  renderSidebar();
  renderFolderTree();
  renderToolbar();
  if (history !== false) syncBrowseUrl(history || 'push');
  scrollToItemsTop();
  await loadItems();
}

export function focusArtistPicker() {
  const input = $('#artistSearch');
  if (!input) return;
  // Open with an empty query so the full list appears even if the field still
  // shows a previous label; focus/select run after paint so the dropdown stays open.
  renderArtistDropdown('');
  requestAnimationFrame(() => {
    try {
      input.focus({preventScroll: true});
    } catch (e) {
      input.focus();
    }
    try { input.select(); } catch (e) {}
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
  } else if (state.globalTagName) {
    input.value = state.globalTagName;
  } else if (state.activeRole === BROWSE_KINDS.favorites) {
    input.value = t('★ 全库收藏');
  } else {
    input.value = '';
  }
}

export function artistMatchesQuery(artist, query) {
  if (!artist || typeof artist !== 'object') return false;
  return searchableTextMatches(query, artist.name, artist.search_text);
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
    for (let i = 0; i < state.artists.length; i += 1) {
      const artist = state.artists[i];
      if (artist && typeof artist === 'object' && preparedSearchMatches(prepared, artist.name, artist.search_text)) {
        results.push(artist);
        if (results.length >= MAX_ARTIST_DROPDOWN_RESULTS) break;
      }
    }
  }
  $('#artistPicker').classList.add('open');
  dropdown.classList.add('open');
  const input = $('#artistSearch');
  if (input) input.setAttribute('aria-expanded', 'true');
  let optionIndex = 0;
  const currentId = state.currentArtist ? Number(state.currentArtist.id) : null;
  const optionHtml = artist => artistOptionButtonHtml(
    artist,
    currentId !== null && Number(artist.id) === currentId ? 'artist-option is-current' : 'artist-option',
    ` role="option" aria-selected="false" id="artist-option-${optionIndex++}"`,
  );
  if (results.length === 0) {
    dropdown.innerHTML = '<div class="artist-empty">没有匹配的画师</div>';
    artistSearchCombobox.reset();
    return;
  }
  if (trimmedQuery) {
    dropdown.innerHTML = results.map(optionHtml).join('');
  } else {
    const favActive = !state.currentArtist && state.activeRole === BROWSE_KINDS.favorites ? ' is-current' : '';
    const globalShortcutHtml = `<button class="artist-global-shortcut${favActive}" type="button" role="option" aria-selected="false" id="artist-option-${optionIndex++}" data-global-favorites="1"><span>${t('★ 全库收藏')}</span></button>`;
    const recent = recentArtistList().slice(0, MAX_ARTIST_DROPDOWN_RESULTS);
    const recentHtml = recent.length
      ? `<div class="artist-section-label">最近访问</div>${recent.map(optionHtml).join('')}`
      : '';
    dropdown.innerHTML = `${globalShortcutHtml}${recentHtml}<div class="artist-section-label">全部画师</div>${results.map(optionHtml).join('')}`;
  }
  artistSearchCombobox.reset();
  bindArtistChoiceContainer(dropdown);
}

export function closeArtistDropdown() {
  const dropdown = $('#artistDropdown');
  if (dropdown) dropdown.classList.remove('open');
  $('#artistPicker').classList.remove('open');
  artistSearchCombobox.reset();
  const input = $('#artistSearch');
  if (input) input.setAttribute('aria-expanded', 'false');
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
  open: () => {
    const input = $('#artistSearch');
    renderArtistDropdown(input ? input.value : '');
  },
  close: closeArtistDropdown,
  onSelect: option => {
    if (option.dataset.globalFavorites === '1') {
      selectGlobalBrowse({role: BROWSE_KINDS.favorites});
      return;
    }
    selectArtist(option.dataset.artistId);
  },
  idPrefix: 'artist-option-',
});

export function syncArtistDropdownActive() {
  artistSearchCombobox.syncActive();
}

export function moveArtistDropdownActive(step) {
  return artistSearchCombobox.move(step);
}

export function moveArtistDropdownToEdge(toEnd) {
  return artistSearchCombobox.moveToEdge(toEnd);
}

export function selectFirstArtistResult() {
  return artistSearchCombobox.selectActive();
}
