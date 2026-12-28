// Sidebar and browse-page data flow: filters, tag list, folder tree,
// duplicate-folder warnings, display preferences, item loading, and empty state.

import { API, scheduleFolderRenamesRefresh, isEndpointUnavailableError } from '../api.js';
import { state, storage, nextRequestSeq, isCurrentRequestSeq, isActionBusy, setActionBusy } from '../store.js';
import {
  $, $$, escHtml, mergeTagsByNameCollator, buttonIcon, searchableTextMatches,
  prepareSearchQuery, preparedSearchMatches, setHtmlIfChanged, isAbortError,
} from '../utils.js';
import { toast, logUiAction, collectUiLogContext } from '../logging.js';
import { t } from '../i18n.js';
import {
  BROWSE_KINDS, MEDIA_BROWSE_KINDS, syncBrowseUrl, getSavedTagSort, saveItemDates,
  normalizeSelectedTags, parseBrowseTagsParam, serializeBrowseTagsParam,
  applyAdvancedFilterParams, hasActiveAdvancedFilters, generateRandomSeed,
  getSmartViews, captureCurrentSmartViewDraft, saveSmartView, renameSmartView, deleteSmartView, applySmartView,
  recentArtistList, naturalArtistList, artistOptionButtonHtml,
  bindArtistChoiceContainer, selectArtist, setArtistSearchLabel,
} from '../router.js';
import {
  renderGrid, appendItemsToGrid, releaseAllImageLoads, releaseAllVideoPreviewLoads,
  releaseAllVideoPreviews, scheduleJustifiedRelayout, captureGridScrollAnchor, restoreGridScrollAnchor,
} from './grid.js';
import {
  updateEditBar, resetCharacterTagSuggestions, scheduleCharacterTagSuggestions,
  applySelectionChange, executeBundleSelectedItems, classifyItems,
} from './editbar.js';
import { scheduleDuplicatesViewRefresh } from '../events.js';

export const SIDEBAR_SECTION_NAMES = {
  duplicates: '重复文件夹',
  filters: '排序与日期',
  tags: '角色',
  folders: '文件夹',
};

const SIDEBAR_WIDTH_STORAGE_KEY = 'gallery.sidebarWidthPx';
const SIDEBAR_WIDTH_DEFAULT = 260;
const SIDEBAR_WIDTH_MIN = 180;
const SIDEBAR_WIDTH_MAX = 520;
const SIDEBAR_TAG_RATIO_STORAGE_KEY = 'gallery.sidebarTagRatio';
const SIDEBAR_COLLAPSED_STORAGE_KEY = 'gallery.sidebarCollapsed';
export const SIDEBAR_RAIL_COLLAPSED_STORAGE_KEY = 'gallery.sidebarRailCollapsed';
const FOLDER_READER_ICON_HTML =
  '<span class="btn-glyph" aria-hidden="true"><svg viewBox="0 0 24 24" width="14" height="14"'
  + ' fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">'
  + '<path d="M2 5.5A2.5 2.5 0 0 1 4.5 3H12v18H4.5A2.5 2.5 0 0 1 2 18.5v-13Z"></path>'
  + '<path d="M22 5.5A2.5 2.5 0 0 0 19.5 3H12v18h7.5a2.5 2.5 0 0 0 2.5-2.5v-13Z"></path></svg></span>';
const SIDEBAR_TAG_RATIO_DEFAULT = 46;
const SIDEBAR_TAG_RATIO_MIN = 20;
const SIDEBAR_TAG_RATIO_MAX = 80;
const SIDEBAR_TAG_RATIO_STEP = 5;
const MOBILE_COLUMNS_STORAGE_KEY = 'gallery.mobileColumns';
const MOBILE_COLUMNS_DEFAULT = 2;
const CARD_RATIOS = ['4x3', '3x4'];
const CARD_RATIO_STORAGE_KEY = 'gallery.cardRatio';
const CARD_RATIO_DEFAULT = '4x3';
const ITEM_PAGE_LIMIT = 120;
const INFINITE_SCROLL_THRESHOLD = 700;
const MAX_DEPTH_REFILL_PAGES = 200;

let duplicateSectionLifecycle = 'unknown';
let lastMobileViewport = null;
let tagFilterQuery = '';
let folderFilterQuery = '';
let itemsAbortController = null;
let tagResultsSignature = null;
let sortedTagsMemo = { source: null, mode: '', len: -1, result: null };
let folderFilterMatchCacheQuery = '';
let folderFilterMatchCachePrepared = null;
let folderFilterMatchCache = new WeakMap();

const lastSidebarHtmlByEl = new WeakMap();
const collapsedFolderPaths = new Set();
const folderTreeCountCache = new WeakMap();

function setPressedState(btn, active) {
  btn.classList.toggle('active', Boolean(active));
  btn.setAttribute('aria-pressed', active ? 'true' : 'false');
}

export function isMobileViewport() {
  return typeof window !== 'undefined'
    && typeof window.matchMedia === 'function'
    && window.matchMedia('(max-width:768px)').matches;
}

export function renderLibraryEmptyState() {
  const panel = $('#libraryEmptyState');
  if (!panel) return;
  const noArtists = !state.currentArtist && state.artists.length === 0;
  const needsArtistPick = !state.currentArtist && state.artists.length > 0;
  const showEmpty = (noArtists || needsArtistPick) && !isGlobalSearchActive() && state.mode !== 'moves';

  panel.style.display = showEmpty ? '' : 'none';
  panel.classList.toggle('needs-artist', needsArtistPick && showEmpty);
  document.body.classList.toggle('library-needs-artist', needsArtistPick && showEmpty);
  document.body.classList.toggle('library-empty-artists', noArtists && showEmpty);
  const sidebarHint = $('#sidebarEmptyHint');
  if (sidebarHint) sidebarHint.hidden = true;
  if (!showEmpty) return;

  const artistChoices = $('#libraryEmptyArtists');
  if (artistChoices) {
    const recent = recentArtistList();
    const choices = recent.length ? recent : naturalArtistList().slice(0, 6);
    artistChoices.hidden = choices.length === 0;
    const html = choices.length
      ? `<div class="library-empty-artists-title">${recent.length ? '最近访问' : '可选画师'}</div>`
        + `<div class="library-empty-artists-list">`
        + `${choices.map(a => artistOptionButtonHtml(a, 'btn btn-ghost btn-sm artist-quick-option')).join('')}</div>`
      : '';
    setHtmlIfChanged(artistChoices, html);
    bindArtistChoiceContainer(artistChoices);
  }

  const setCopy = (kicker, title, text, meta) => {
    const kickerEl = $('#libraryEmptyKicker');
    if (kickerEl) {
      kickerEl.hidden = !kicker;
      if (kicker) kickerEl.textContent = kicker;
    }
    $('#libraryEmptyTitle').textContent = title;
    $('#libraryEmptyText').textContent = text;
    $('#libraryEmptyMeta').textContent = meta;
  };
  const scanState = state.lastScanState || {};
  const scanButton = $('#emptyScanBtn');
  const selectButton = $('#emptySelectArtistBtn');
  const globalFavButton = $('#emptyGlobalFavoritesBtn');
  const isScanning = state.scanRunning || scanState.status === 'scanning';

  if (needsArtistPick) {
    panel.classList.remove('scanning');
    if (scanButton) {
      scanButton.style.display = 'none';
      scanButton.disabled = false;
      scanButton.textContent = '扫描全库';
    }
    [selectButton, globalFavButton].forEach(btn => {
      if (btn) {
        btn.style.display = '';
        btn.disabled = false;
      }
    });
    setCopy(
      '',
      '选择一位画师开始浏览',
      t('已有 {count} 位画师。从顶部搜索并选择画师，即可查看其角色、文件夹与媒体作品。', { count: state.artists.length }),
      '支持全名、拼音与部分名搜索，也可全局查找角色或文件名。'
    );
    return;
  }

  if (scanButton) {
    scanButton.style.display = '';
    scanButton.disabled = isScanning;
    scanButton.textContent = isScanning ? '扫描中' : '扫描全库';
  }
  if (selectButton) selectButton.style.display = 'none';
  if (globalFavButton) globalFavButton.style.display = 'none';
  panel.classList.toggle('scanning', isScanning);

  if (isScanning) {
    setCopy(
      '正在扫描',
      '正在整理画廊',
      scanState.current_path || '正在扫描媒体目录，已发现的画师将陆续呈现。',
      scanState.total_estimate > 0
        ? `${scanState.scanned_count || 0} / ${scanState.total_estimate}`
        : '顶部导航栏会实时显示当前扫描进度。'
    );
    return;
  }
  if (state.bootInitializing) {
    if (scanButton) scanButton.style.display = 'none';
    const phase = state.bootInitializing.phase || '';
    const elapsed = state.bootInitializing.elapsedSeconds;
    setCopy(
      t('初始化中'),
      t('服务正在初始化'),
      phase
        ? t('正在执行启动初始化（{phase}），完成后将自动加载画廊。', { phase })
        : t('服务正在初始化数据库与索引，完成后将自动加载画廊。'),
      elapsed != null
        ? t('已耗时 {seconds} 秒 \u00b7 就绪后自动进入，无需手动刷新', { seconds: elapsed })
        : t('就绪后自动进入，无需手动刷新。')
    );
    return;
  }
  if (state.artistsLoadError) {
    setCopy('', '画师列表加载失败', '请刷新页面重试。', '');
    return;
  }
  if (scanState.status === 'idle' && scanState.phase === 'complete') {
    setCopy(
      '扫描完成',
      '没有发现媒体文件',
      '未在当前媒体目录中检测到受支持的图片、视频或压缩包。',
      '可重新发起扫描，或前往系统设置检查媒体目录授权。'
    );
    return;
  }
  setCopy(
    '',
    '画廊还是空的',
    '点击下方按钮扫描全库，媒体文件整理进画廊后即可在此处浏览。',
    '扫描将在后台自动运行，顶部会实时显示扫描进度。'
  );
}

export function syncFilterDrawer() {
  document.body.classList.toggle('filter-drawer-open', state.filterDrawerOpen);
  const backdrop = $('#filterBackdrop');
  if (backdrop) backdrop.hidden = !state.filterDrawerOpen;
  const btn = $('#mobileFilterBtn');
  if (btn) btn.setAttribute('aria-expanded', state.filterDrawerOpen ? 'true' : 'false');
  const sidebar = $('#filterSidebar');
  if (!sidebar) return;
  if (state.filterDrawerOpen) {
    sidebar.removeAttribute('inert');
    sidebar.setAttribute('aria-hidden', 'false');
  } else if (isMobileViewport()) {
    sidebar.setAttribute('inert', '');
    sidebar.setAttribute('aria-hidden', 'true');
  } else {
    sidebar.removeAttribute('inert');
    sidebar.removeAttribute('aria-hidden');
  }
}

export function openFilterDrawer() {
  state.filterDrawerOpen = true;
  state._filterFocusReturn = document.activeElement;
  syncFilterDrawer();
  $('#filterDrawerClose')?.focus();
}

export function closeFilterDrawer() {
  if (!state.filterDrawerOpen) {
    state._filterFocusReturn = null;
    syncFilterDrawer();
    return;
  }
  state.filterDrawerOpen = false;
  syncFilterDrawer();
  const returnEl = state._filterFocusReturn;
  state._filterFocusReturn = null;
  if (returnEl && typeof returnEl.focus === 'function') {
    try { returnEl.focus(); } catch (e) {}
  } else {
    $('#mobileFilterBtn')?.focus();
  }
}

export function closeFilterDrawerIfMobile() {
  if (isMobileViewport()) closeFilterDrawer();
}

export function onViewportLayoutChange() {
  const mobile = isMobileViewport();
  if (!mobile && state.filterDrawerOpen) {
    state.filterDrawerOpen = false;
    state._filterFocusReturn = null;
  }
  syncFilterDrawer();
  syncSidebarCollapse();
  if (!mobile) closeMobileHeaderTools();
  if (lastMobileViewport !== null && lastMobileViewport !== mobile) renderGrid();
  lastMobileViewport = mobile;
}

export function validSearchScope(scope) {
  return ['auto', 'artist', 'folder', 'global'].includes(scope) ? scope : 'auto';
}

export function effectiveSearchScope() {
  const scope = validSearchScope(state.searchScope);
  if (scope !== 'auto') return scope;
  if (state.activeFolder) return 'folder';
  return state.currentArtist ? 'artist' : 'global';
}

function normalizeSearchScope() {
  state.searchScope = validSearchScope(state.searchScope);
  if (state.searchScope === 'artist' && !state.currentArtist) state.searchScope = 'auto';
  if (state.searchScope === 'folder' && !state.activeFolder) state.searchScope = 'auto';
}

function searchOptionsLabel() {
  const scope = validSearchScope(state.searchScope);
  const tagsOnly = state.searchTarget === 'tags';
  if (state.searchTarget === 'metadata') {
    const map = { artist: '画师 / 元数据', folder: '文件夹 / 元数据', global: '全局 / 元数据' };
    return t(map[scope] || '仅元数据');
  }
  if (scope === 'auto') return tagsOnly ? t('仅角色') : t('范围');
  const scopeLabel = t(scope === 'artist' ? '画师' : (scope === 'folder' ? '文件夹' : '全局'));
  return tagsOnly ? `${scopeLabel}/${t('角色')}` : scopeLabel;
}

export function syncClearSearch() {
  const btn = $('#clearSearchBtn');
  if (!btn) return;
  const hasQuery = Boolean($('#searchInput')?.value || state.search);
  btn.hidden = !hasQuery;
  $('#searchControl')?.classList.toggle('has-value', hasQuery);
}

export function syncSearchOptionsControl() {
  normalizeSearchScope();
  syncClearSearch();
  const input = $('#searchInput');
  if (input) {
    input.placeholder = state.searchTarget === 'tags'
      ? '搜索角色'
      : (state.searchTarget === 'metadata' ? t('搜索 Prompt 或元数据') : '搜索角色或文件名');
  }
  const btn = $('#searchOptionsBtn');
  if (btn) {
    const labelText = searchOptionsLabel();
    const labelSpan = typeof btn.querySelector === 'function'
      ? btn.querySelector('span:not(.btn-glyph)')
      : null;
    if (labelSpan) labelSpan.textContent = labelText;
    else btn.textContent = labelText;
    btn.classList.toggle(
      'active',
      state.searchScope !== 'auto' || state.searchTarget === 'tags' || state.searchTarget === 'metadata'
    );
    btn.setAttribute('aria-expanded', state.searchOptionsOpen ? 'true' : 'false');
  }
  const menu = $('#searchOptionsMenu');
  if (menu) menu.hidden = !state.searchOptionsOpen;
  $$('#searchOptionsMenu [data-search-scope]').forEach(scopeBtn => {
    const scope = scopeBtn.dataset.searchScope;
    setPressedState(scopeBtn, state.searchScope === scope);
    scopeBtn.disabled = (scope === 'artist' && !state.currentArtist)
      || (scope === 'folder' && !state.activeFolder);
  });
  const tagsOnly = $('#tagsOnlyToggle');
  if (tagsOnly) tagsOnly.checked = state.searchTarget === 'tags';
  const metaOnly = $('#metadataSearchToggle');
  if (metaOnly) metaOnly.checked = state.searchTarget === 'metadata';
}

export function openSearchOptions() {
  state.searchOptionsOpen = true;
  syncSearchOptionsControl();
}

export function closeSearchOptions() {
  state.searchOptionsOpen = false;
  syncSearchOptionsControl();
}

export function toggleSearchOptions() {
  if (state.searchOptionsOpen) closeSearchOptions();
  else openSearchOptions();
}

export function setSearchScope(scope) {
  state.searchScope = validSearchScope(scope);
  syncSearchOptionsControl();
}

export function setSearchTarget(target) {
  state.searchTarget = (target === 'tags' || target === 'metadata') ? target : 'all';
  syncSearchOptionsControl();
}

export function syncMobileHeaderTools() {
  const header = $('#appHeader');
  if (!header) return;
  header.classList.toggle('mobile-tools-open', state.mobileHeaderToolsOpen);
  header.classList.toggle('mobile-tools-collapsed', !state.mobileHeaderToolsOpen);
  const btn = $('#mobileHeaderToggle');
  if (btn) {
    const label = state.mobileHeaderToolsOpen ? '收起搜索和扫描' : '展开搜索和扫描';
    btn.setAttribute('aria-expanded', state.mobileHeaderToolsOpen ? 'true' : 'false');
    btn.setAttribute('aria-label', label);
    btn.setAttribute('title', label);
    btn.textContent = state.mobileHeaderToolsOpen ? '收起' : '搜索';
  }
}

export function setMobileHeaderToolsOpen(open) {
  const nextOpen = Boolean(open);
  const preserveGrid = isMobileViewport() && state.mode !== 'moves' && state.mobileHeaderToolsOpen !== nextOpen;
  const gridScrollAnchor = preserveGrid ? captureGridScrollAnchor() : null;
  state.mobileHeaderToolsOpen = nextOpen;
  syncMobileHeaderTools();
  if (!gridScrollAnchor) return;
  restoreGridScrollAnchor(gridScrollAnchor);
  requestAnimationFrame(() => restoreGridScrollAnchor(gridScrollAnchor));
}

export function toggleMobileHeaderTools() {
  setMobileHeaderToolsOpen(!state.mobileHeaderToolsOpen);
}

export function closeMobileHeaderTools() {
  setMobileHeaderToolsOpen(false);
}

export function closeMobileHeaderToolsIfMobile() {
  if (isMobileViewport()) closeMobileHeaderTools();
}

function clampInt(value, min, max, fallback) {
  const parsed = Number(value);
  return Number.isFinite(parsed) ? Math.max(min, Math.min(max, Math.round(parsed))) : fallback;
}

export function setSidebarWidth(width, persist = false) {
  const desired = clampInt(width, SIDEBAR_WIDTH_MIN, SIDEBAR_WIDTH_MAX, SIDEBAR_WIDTH_DEFAULT);
  state.sidebarWidth = desired;
  const maxW = Math.max(SIDEBAR_WIDTH_MIN, Math.min(SIDEBAR_WIDTH_MAX, Math.floor(window.innerWidth * 0.45)));
  document.documentElement.style.setProperty('--sidebar-width', `${Math.min(desired, maxW)}px`);
  if (persist) storage.set(SIDEBAR_WIDTH_STORAGE_KEY, String(desired));
}

export function loadSidebarWidth() {
  setSidebarWidth(storage.get(SIDEBAR_WIDTH_STORAGE_KEY) || SIDEBAR_WIDTH_DEFAULT, false);
}

export function setSidebarTagRatio(ratio, persist = false) {
  const desired = clampInt(ratio, SIDEBAR_TAG_RATIO_MIN, SIDEBAR_TAG_RATIO_MAX, SIDEBAR_TAG_RATIO_DEFAULT);
  state.sidebarTagRatio = desired;
  document.documentElement.style.setProperty('--sidebar-tag-ratio', String(desired));
  const divider = $('#sidebarTagDivider');
  if (divider) {
    divider.setAttribute('aria-valuenow', String(desired));
    divider.setAttribute('aria-valuetext', `${t('角色')} ${desired}%`);
  }
  if (persist) storage.set(SIDEBAR_TAG_RATIO_STORAGE_KEY, String(desired));
}

export function loadSidebarTagRatio() {
  setSidebarTagRatio(storage.get(SIDEBAR_TAG_RATIO_STORAGE_KEY) || SIDEBAR_TAG_RATIO_DEFAULT, false);
}

function normalizeSidebarCollapsed(value) {
  let parsed = value;
  if (typeof parsed === 'string') {
    try { parsed = JSON.parse(parsed); } catch (e) { parsed = {}; }
  }
  if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) parsed = {};
  return {
    filters: Boolean(parsed.filters),
    tags: Boolean(parsed.tags),
    folders: Boolean(parsed.folders),
    duplicates: parsed.duplicates === undefined ? true : Boolean(parsed.duplicates),
  };
}

export function setSidebarCollapsed(section, collapsed, persist = false) {
  if (!Object.prototype.hasOwnProperty.call(state.sidebarCollapsed, section)) return;
  state.sidebarCollapsed = { ...state.sidebarCollapsed, [section]: Boolean(collapsed) };
  syncSidebarCollapse();
  if (persist) storage.setJson(SIDEBAR_COLLAPSED_STORAGE_KEY, state.sidebarCollapsed);
}

export function loadSidebarCollapsed() {
  state.sidebarCollapsed = normalizeSidebarCollapsed(storage.get(SIDEBAR_COLLAPSED_STORAGE_KEY));
  syncSidebarCollapse();
}

export function syncSidebarRailCollapsed() {
  const collapsed = Boolean(state.sidebarRailCollapsed);
  document.body?.classList?.toggle('sidebar-rail-collapsed', collapsed);
  const btn = $('#sidebarRailToggleBtn');
  if (btn) {
    btn.classList.toggle('active', collapsed);
    btn.setAttribute('aria-expanded', collapsed ? 'false' : 'true');
    const label = collapsed ? t('展开侧边栏') : t('收起侧边栏');
    btn.title = label;
    btn.setAttribute('aria-label', label);
  }
}

export function setSidebarRailCollapsed(collapsed, persist = false) {
  const next = Boolean(collapsed);
  const changed = Boolean(state.sidebarRailCollapsed) !== next;
  state.sidebarRailCollapsed = next;
  syncSidebarRailCollapsed();
  if (persist) storage.set(SIDEBAR_RAIL_COLLAPSED_STORAGE_KEY, next ? '1' : '0');
  if (changed && typeof scheduleJustifiedRelayout === 'function') scheduleJustifiedRelayout();
}

export function toggleSidebarRailCollapsed() {
  setSidebarRailCollapsed(!state.sidebarRailCollapsed, true);
}

export function loadSidebarRailCollapsed() {
  const saved = storage.get(SIDEBAR_RAIL_COLLAPSED_STORAGE_KEY);
  state.sidebarRailCollapsed = saved === '1' || saved === 'true';
  syncSidebarRailCollapsed();
}

const SECTION_EXPAND_KEYS = {
  duplicates: ['展开重复文件夹', '折叠重复文件夹'],
  filters: ['展开排序与日期', '折叠排序与日期'],
  tags: ['展开角色', '折叠角色'],
  folders: ['展开文件夹', '折叠文件夹'],
};

export function syncSidebarCollapse() {
  const sidebar = $('#filterSidebar');
  const collapsed = state.sidebarCollapsed || normalizeSidebarCollapsed(null);
  if (sidebar) {
    sidebar.classList.toggle('sidebar-tags-collapsed', collapsed.tags);
    sidebar.classList.toggle('sidebar-folders-collapsed', collapsed.folders);
    $$('[data-sidebar-section]').forEach(section => {
      const key = section.dataset.sidebarSection;
      const isCollapsed = Boolean(collapsed[key]);
      section.classList.toggle('is-collapsed', isCollapsed);
      const body = section.querySelector('.sidebar-section-body');
      if (body) body.hidden = isCollapsed;
      section.querySelectorAll('[data-sidebar-section-toggle], [data-sidebar-chevron-toggle]').forEach(toggle => {
        toggle.setAttribute('aria-expanded', isCollapsed ? 'false' : 'true');
        if (toggle.dataset.sidebarChevronToggle !== undefined) {
          const pair = SECTION_EXPAND_KEYS[key] || SECTION_EXPAND_KEYS.folders;
          toggle.setAttribute('aria-label', t(isCollapsed ? pair[0] : pair[1]));
        }
      });
    });
  }
  const divider = $('#sidebarTagDivider');
  if (divider) {
    divider.hidden = isMobileViewport() || collapsed.tags || collapsed.folders;
    divider.setAttribute('aria-valuenow', String(state.sidebarTagRatio || SIDEBAR_TAG_RATIO_DEFAULT));
  }
}

export function bindSidebarSectionToggles() {
  const bind = (selector, prop) => $$(selector).forEach(toggle => {
    toggle.addEventListener('click', () => {
      const section = toggle.dataset[prop];
      setSidebarCollapsed(section, !state.sidebarCollapsed[section], true);
    });
  });
  bind('[data-sidebar-section-toggle]', 'sidebarSectionToggle');
  bind('[data-sidebar-chevron-toggle]', 'sidebarChevronToggle');
}

function bindPointerResizer(handle, {
  bodyClass, canStart, onStart, onMove, onApply, onPersist, onKey,
}) {
  if (!handle) return;
  let raf = 0;
  const move = e => {
    onMove(e);
    if (!raf) raf = requestAnimationFrame(() => { raf = 0; onApply(); });
  };
  const stop = e => {
    if (raf) { cancelAnimationFrame(raf); raf = 0; }
    document.body.classList.remove(bodyClass);
    window.removeEventListener('pointermove', move);
    window.removeEventListener('pointerup', stop);
    window.removeEventListener('pointercancel', stop);
    if (e?.pointerId != null && handle.releasePointerCapture) {
      try { handle.releasePointerCapture(e.pointerId); } catch (err) {}
    }
    onPersist();
  };
  handle.addEventListener('pointerdown', e => {
    if (!canStart()) return;
    e.preventDefault();
    onStart?.(e);
    document.body.classList.add(bodyClass);
    if (handle.setPointerCapture) handle.setPointerCapture(e.pointerId);
    window.addEventListener('pointermove', move);
    window.addEventListener('pointerup', stop);
    window.addEventListener('pointercancel', stop);
  });
  handle.addEventListener('keydown', e => {
    if (!canStart()) return;
    if (onKey(e)) e.preventDefault();
  });
}

export function bindSidebarTagResize() {
  const handle = $('#sidebarTagDivider');
  let pendingClientY = 0;
  bindPointerResizer(handle, {
    bodyClass: 'sidebar-tag-resizing',
    canStart: () => !isMobileViewport() && !state.sidebarCollapsed.tags && !state.sidebarCollapsed.folders,
    onMove: e => { pendingClientY = e.clientY; },
    onApply: () => {
      const tag = $('#tagSection');
      const folder = $('#folderSection');
      if (!tag || !folder) return;
      const tagRect = tag.getBoundingClientRect();
      const folderRect = folder.getBoundingClientRect();
      const dividerHeight = handle.getBoundingClientRect().height;
      const usableHeight = Math.max(1, folderRect.bottom - tagRect.top - dividerHeight);
      setSidebarTagRatio((pendingClientY - tagRect.top - dividerHeight / 2) / usableHeight * 100, false);
    },
    onPersist: () => setSidebarTagRatio(state.sidebarTagRatio, true),
    onKey: e => {
      let next = state.sidebarTagRatio || SIDEBAR_TAG_RATIO_DEFAULT;
      if (e.key === 'ArrowUp') next -= SIDEBAR_TAG_RATIO_STEP;
      else if (e.key === 'ArrowDown') next += SIDEBAR_TAG_RATIO_STEP;
      else if (e.key === 'Home') next = SIDEBAR_TAG_RATIO_MIN;
      else if (e.key === 'End') next = SIDEBAR_TAG_RATIO_MAX;
      else return false;
      setSidebarTagRatio(next, true);
      return true;
    },
  });
}

export function bindSidebarResize() {
  let startX = 0;
  let startWidth = SIDEBAR_WIDTH_DEFAULT;
  let pendingWidth = SIDEBAR_WIDTH_DEFAULT;
  bindPointerResizer($('#sidebarResizer'), {
    bodyClass: 'sidebar-resizing',
    canStart: () => !isMobileViewport(),
    onStart: e => {
      startX = e.clientX;
      startWidth = state.sidebarWidth || SIDEBAR_WIDTH_DEFAULT;
    },
    onMove: e => { pendingWidth = startWidth + e.clientX - startX; },
    onApply: () => setSidebarWidth(pendingWidth, false),
    onPersist: () => setSidebarWidth(state.sidebarWidth, true),
    onKey: e => {
      let next = state.sidebarWidth || SIDEBAR_WIDTH_DEFAULT;
      if (e.key === 'ArrowLeft') next -= 20;
      else if (e.key === 'ArrowRight') next += 20;
      else if (e.key === 'Home') next = SIDEBAR_WIDTH_DEFAULT;
      else if (e.key === 'End') next = SIDEBAR_WIDTH_MAX;
      else return false;
      setSidebarWidth(next, true);
      return true;
    },
  });
}

function normalizeMobileColumns(value) {
  const parsed = parseInt(value, 10);
  return [1, 2, 3].includes(parsed) ? parsed : MOBILE_COLUMNS_DEFAULT;
}

export function setMobileColumns(columns, persist = false) {
  state.mobileColumns = normalizeMobileColumns(columns);
  document.documentElement.style.setProperty('--mobile-grid-columns', String(state.mobileColumns));
  $$('#mobileColumnToggle [data-mobile-columns]').forEach(btn => {
    setPressedState(btn, Number(btn.dataset.mobileColumns) === state.mobileColumns);
  });
  if (persist) storage.set(MOBILE_COLUMNS_STORAGE_KEY, String(state.mobileColumns));
}

export function loadMobileColumns() {
  setMobileColumns(storage.get(MOBILE_COLUMNS_STORAGE_KEY) || MOBILE_COLUMNS_DEFAULT, false);
}

export function normalizeCardRatio(value) {
  return CARD_RATIOS.includes(value) ? value : CARD_RATIO_DEFAULT;
}

export function setCardRatio(ratio, persist = false) {
  state.cardRatio = normalizeCardRatio(ratio);
  document.body.classList.toggle('card-ratio-3x4', state.cardRatio === '3x4');
  const select = $('#cardRatioSelect');
  if (select) select.value = state.cardRatio;
  $$('#desktopRatioToggle [data-card-ratio]').forEach(btn => {
    setPressedState(btn, btn.dataset.cardRatio === state.cardRatio);
  });
  if (persist) storage.set(CARD_RATIO_STORAGE_KEY, String(state.cardRatio));
}

export function loadCardRatio() {
  setCardRatio(storage.get(CARD_RATIO_STORAGE_KEY) || CARD_RATIO_DEFAULT, false);
}

export function bindMobileColumnToggle() {
  $$('#mobileColumnToggle [data-mobile-columns]').forEach(btn => {
    btn.addEventListener('click', () => {
      setMobileColumns(btn.dataset.mobileColumns, true);
      renderGrid();
      logUiAction('mobile_column_change', collectUiLogContext({ columns: state.mobileColumns }));
    });
  });
}

function renderDuplicatePathHtml(rawPath) {
  const norm = String(rawPath || '').replace(/\\/g, '/');
  const lastSlash = norm.lastIndexOf('/');
  if (lastSlash === -1) return `<span class="duplicate-path-leaf">${escHtml(norm)}</span>`;
  return `<span class="duplicate-path-dir">${escHtml(norm.slice(0, lastSlash + 1))}</span>`
    + `<span class="duplicate-path-leaf">${escHtml(norm.slice(lastSlash + 1))}</span>`;
}

export function syncActiveDuplicatePath() {
  const currentId = state.currentArtist ? String(state.currentArtist.id) : null;
  const list = $('#duplicateList');
  if (!list || typeof list.querySelectorAll !== 'function') return;
  for (const btn of list.querySelectorAll('.duplicate-path')) {
    const active = Boolean(currentId && btn.dataset?.artistId === currentId);
    btn.classList?.toggle('active', active);
    btn.setAttribute?.('aria-current', active ? 'true' : 'false');
  }
}

export function renderDuplicateFolders() {
  const section = $('#duplicateSection');
  const groups = state.duplicateFolders;
  if (!groups.length) {
    section.style.display = 'none';
    $('#duplicateList').replaceChildren();
    $('#duplicateCount').textContent = '0';
    duplicateSectionLifecycle = 'empty';
    return;
  }
  const appeared = duplicateSectionLifecycle === 'empty' && section.style.display === 'none';
  duplicateSectionLifecycle = 'present';
  section.style.display = '';
  if (appeared) setSidebarCollapsed('duplicates', false, true);
  $('#duplicateCount').textContent = t('{count}组', { count: groups.length });
  const currentArtistId = state.currentArtist ? String(state.currentArtist.id) : null;
  const folderSvg =
    '<svg class="duplicate-name-icon" viewBox="0 0 16 16" width="13" height="13" fill="currentColor" aria-hidden="true">'
    + '<path d="M2 3a1 1 0 0 1 1-1h3.586a1 1 0 0 1 .707.293l1.414A1 1 0 0 0 9.414 4H13a1 1 0 0 1 1 1v7a1 1 0 0 1-1 1H3a1 1 0 0 1-1-1V3z"/></svg>';
  const pathSvg =
    '<svg viewBox="0 0 16 16" width="12" height="12" fill="currentColor">'
    + '<path d="M.54 3.87.5 3a2 2 0 0 1 2-2h3.672a2 2 0 0 1 1.414.586l.828.828A2 2 0 0 0 9.828 3h3.982a2 2 0 0 1 1.992 2.181l-.637 7A2 2 0 0 1 13.174 14H2.826a2 2 0 0 1-1.991-1.819l-.637-7a1.99 1.99 0 0 1 .342-1.31z"/></svg>';
  $('#duplicateList').innerHTML = groups.map(group => {
    const badgeText = escHtml(t('{count}处', { count: group.count }));
    const pathsHtml = group.paths.map(path => {
      const displayPath = path.display_path || path.path;
      const isActive = Boolean(currentArtistId && String(path.id) === currentArtistId);
      return `<button class="duplicate-path${isActive ? ' active' : ''}" type="button"`
        + ` data-artist-id="${path.id}" title="${escHtml(path.path)}" aria-current="${isActive ? 'true' : 'false'}">`
        + `<span class="duplicate-path-icon" aria-hidden="true">${pathSvg}</span>`
        + `<span class="duplicate-path-route" title="${escHtml(displayPath)}">${renderDuplicatePathHtml(displayPath)}</span>`
        + `<strong>${path.item_count || 0}</strong></button>`;
    }).join('');
    return `<div class="duplicate-group"><div class="duplicate-name"><div class="duplicate-name-label">`
      + `${folderSvg}<span class="duplicate-name-text" data-i18n-skip title="${escHtml(group.name)}">${escHtml(group.name)}</span>`
      + `</div><span class="duplicate-badge" title="${badgeText}">${badgeText}</span></div>`
      + `<div class="duplicate-paths">${pathsHtml}</div></div>`;
  }).join('');

  const list = $('#duplicateList');
  if (list && list.dataset.duplicateBound !== '1') {
    list.dataset.duplicateBound = '1';
    list.addEventListener('click', e => {
      const btn = e.target instanceof Element ? e.target.closest('.duplicate-path') : null;
      if (!btn || !list.contains(btn)) return;
      selectArtist(btn.dataset.artistId);
      closeFilterDrawerIfMobile();
    });
  }
  syncActiveDuplicatePath();
}

function setSidebarHtmlIfChanged(el, html) {
  if (!el) return false;
  const next = String(html ?? '');
  if (lastSidebarHtmlByEl.has(el) && lastSidebarHtmlByEl.get(el) === next) {
    const externallyCleared = next !== '' && ('firstChild' in el ? !el.firstChild : !el.innerHTML);
    if (!externallyCleared) return false;
  }
  el.innerHTML = next;
  lastSidebarHtmlByEl.set(el, next);
  return true;
}

function bindSidebarFilterInput({
  inputSelector, listSelector, getQuery, setQuery, render,
  firstMatchSelector, onSelectMatch, skipDuringComposition = false,
}) {
  const input = $(inputSelector);
  if (!input || input.dataset.bound) return;
  input.dataset.bound = '1';
  setQuery((input.value || '').trim());
  let composing = false;
  const sync = e => {
    if (skipDuringComposition && (composing || e?.isComposing)) return;
    const next = (input.value || '').trim();
    if (next === getQuery()) return;
    setQuery(next);
    render();
    const listEl = $(listSelector);
    if (listEl) listEl.scrollTop = 0;
  };
  input.addEventListener('compositionstart', () => { composing = true; });
  input.addEventListener('compositionend', () => { composing = false; sync(); });
  input.addEventListener('input', sync);
  input.addEventListener('search', sync);
  input.addEventListener('change', sync);
  input.addEventListener('keydown', e => {
    if (e.key === 'Escape' && (input.value || getQuery())) {
      e.preventDefault();
      e.stopPropagation();
      input.value = '';
      setQuery('');
      render();
      const listEl = $(listSelector);
      if (listEl) listEl.scrollTop = 0;
      return;
    }
    if (e.key === 'Enter' && !e.isComposing && e.keyCode !== 229 && !composing) {
      sync();
      if (!getQuery()) return;
      const firstMatch = $(listSelector)?.querySelector?.(firstMatchSelector);
      if (firstMatch && onSelectMatch(firstMatch)) e.preventDefault();
    }
  });
}

function bindTagSearchInput() {
  bindSidebarFilterInput({
    inputSelector: '#tagSearchInput',
    listSelector: '#sidebarList',
    getQuery: () => tagFilterQuery,
    setQuery: v => { tagFilterQuery = v; },
    render: renderSidebar,
    firstMatchSelector: '.sidebar-item:not(.sidebar-item-untagged)',
    onSelectMatch: el => {
      if (!el.dataset?.role) return false;
      selectBrowseRole(el.dataset.role);
      return true;
    },
  });
}

function artistTagsList() {
  if (state.stats && Array.isArray(state.stats.tags) && state.stats.tags.length) return state.stats.tags;
  return Array.isArray(state.tags) ? state.tags : [];
}

export function activeSelectedTagNames() {
  const explicit = normalizeSelectedTags(state.selectedTags);
  if (explicit.length > 0) return explicit;
  if (state.currentArtist && state.activeRole && !String(state.activeRole).startsWith('__')) {
    const matched = artistTagsList().find(row => String(row.id) === String(state.activeRole));
    if (matched?.name) return [matched.name];
  }
  if (!state.currentArtist && state.globalTagName) return parseBrowseTagsParam(state.globalTagName);
  return [];
}

function syncTagFilterResetControl() {
  const btn = $('#tagFilterReset');
  if (!btn) return;
  const noRole = !state.activeRole
    || (String(state.activeRole).startsWith('__') && state.activeRole !== BROWSE_KINDS.untagged);
  const hasTags = Array.isArray(state.selectedTags) && state.selectedTags.length > 0;
  btn.disabled = !state.globalTagName && noRole && !hasTags;
}

function syncTagCrossArtistButton(tags = null) {
  const btn = $('#tagCrossArtistBtn');
  if (!btn) return;
  const selectedNames = activeSelectedTagNames();
  if (selectedNames.length > 0 && state.stats) {
    btn.hidden = false;
    btn.dataset.tagName = serializeBrowseTagsParam(selectedNames);
    return;
  }
  const tagList = tags || (Array.isArray(state.stats?.tags) ? state.stats.tags : []);
  const wanted = state.activeRole ? String(state.activeRole) : '';
  const activeTag = state.stats && wanted && !wanted.startsWith('__')
    ? tagList.find(row => String(row.id) === wanted)
    : null;
  btn.hidden = !activeTag?.name;
  btn.dataset.tagName = activeTag?.name || '';
}

function bindSelectedTagsBarEvents() {
  const bar = $('#selectedTagsBar');
  if (!bar || bar.dataset.selectedTagsBound === '1') return;
  bar.dataset.selectedTagsBound = '1';
  bar.addEventListener('click', e => {
    const target = e.target instanceof Element ? e.target : null;
    if (!target) return;
    const clearBtn = target.closest('[data-clear-selected-tags]');
    if (clearBtn && bar.contains(clearBtn)) {
      selectBrowseRole(null);
      return;
    }
    const removeBtn = target.closest('[data-remove-selected-tag]');
    if (removeBtn && bar.contains(removeBtn)) {
      removeBrowseTag(removeBtn.dataset.removeSelectedTag || '');
    }
  });
}

export function renderSelectedTagsBar() {
  const bar = $('#selectedTagsBar');
  if (!bar) return;
  bindSelectedTagsBarEvents();
  const selected = activeSelectedTagNames();
  if (!selected.length) {
    bar.hidden = true;
    setSidebarHtmlIfChanged(bar, '');
    return;
  }
  bar.hidden = false;
  const parts = [];
  if (selected.length >= 2) {
    parts.push(`<span class="selected-tags-mode" title="${escHtml(t('同时满足所有已选角色'))}">${escHtml(t('全部满足'))}</span>`);
  }
  for (const name of selected) {
    const esc = escHtml(name);
    parts.push(
      `<span class="selected-tag-chip" data-i18n-skip-subtree>`
      + `<span class="selected-tag-chip-name" data-i18n-skip>${esc}</span>`
      + `<button class="selected-tag-chip-remove" type="button" data-remove-selected-tag="${esc}"`
      + ` aria-label="${escHtml(t('移除角色筛选 {name}', { name }))}" title="${escHtml(t('移除'))}">\u00d7</button></span>`
    );
  }
  if (selected.length >= 2) {
    parts.push(`<button class="selected-tags-clear-btn" type="button" data-clear-selected-tags="1">${escHtml(t('清空'))}</button>`);
  }
  setSidebarHtmlIfChanged(bar, parts.join(''));
}

function smartViewSummaryText(view) {
  const parts = [];
  if (view.artistName) parts.push(view.artistName);
  else if (!view.artistId) parts.push(t('全库'));
  if (Array.isArray(view.selectedTags) && view.selectedTags.length) parts.push(view.selectedTags.join(' + '));
  if (view.activeTriage === 'inbox') parts.push(t('待整理'));
  else if (view.activeTriage === 'archived') parts.push(t('已归档'));
  if (view.itemUndatedOnly) parts.push(t('未识别日期'));
  else if (view.itemDateFrom || view.itemDateTo) parts.push(`${view.itemDateFrom || '..'}~${view.itemDateTo || '..'}`);
  if (view.search) parts.push(view.search);
  return parts.join(' \u00b7 ');
}

export function bindSmartViewsEvents() {
  const saveBtn = $('#saveSmartViewBtn');
  if (saveBtn && saveBtn.dataset.smartViewBound !== '1') {
    saveBtn.dataset.smartViewBound = '1';
    saveBtn.addEventListener('click', () => {
      const draft = captureCurrentSmartViewDraft('');
      const entered = typeof window?.prompt === 'function'
        ? window.prompt(t('输入常用视图名称：'), draft.name)
        : draft.name;
      const trimmed = entered == null ? '' : String(entered).trim();
      if (trimmed) {
        if (saveSmartView(trimmed, draft)) {
          renderSmartViews();
          toast(t('已保存常用视图'), 'success');
        } else {
          toast(t('浏览器存储不可用，操作未保存'), 'error');
        }
      }
    });
  }
  const list = $('#smartViewsList');
  if (list && list.dataset.smartViewBound !== '1') {
    list.dataset.smartViewBound = '1';
    list.addEventListener('click', e => {
      const target = e.target instanceof Element ? e.target : null;
      if (!target) return;
      const renameBtn = target.closest('[data-smart-view-rename]');
      if (renameBtn && list.contains(renameBtn)) {
        e.stopPropagation();
        const id = renameBtn.dataset.smartViewRename || '';
        const current = getSmartViews().find(row => row.id === id);
        if (!current) return;
        const nextName = typeof window?.prompt === 'function' ? window.prompt(t('重命名常用视图：'), current.name) : '';
        if (nextName != null && String(nextName).trim()) {
          if (renameSmartView(id, nextName)) {
            renderSmartViews();
            toast(t('视图已重命名'), 'success');
          } else {
            toast(t('浏览器存储不可用，操作未保存'), 'error');
          }
        }
        return;
      }
      const deleteBtn = target.closest('[data-smart-view-delete]');
      if (deleteBtn && list.contains(deleteBtn)) {
        e.stopPropagation();
        if (deleteSmartView(deleteBtn.dataset.smartViewDelete || '')) {
          renderSmartViews();
          toast(t('视图已删除'), 'info');
        } else {
          toast(t('浏览器存储不可用，操作未保存'), 'error');
        }
        return;
      }
      const applyBtn = target.closest('[data-smart-view-apply]');
      if (applyBtn && list.contains(applyBtn)) {
        applySmartView(applyBtn.dataset.smartViewApply || '').then(ok => {
          if (ok) closeFilterDrawerIfMobile();
        }).catch(() => {});
      }
    });
  }
}

export function renderSmartViews() {
  const list = $('#smartViewsList');
  if (!list) return;
  bindSmartViewsEvents();
  const views = getSmartViews();
  if (!views.length) {
    setSidebarHtmlIfChanged(list, `<div class="smart-views-empty">${escHtml(t('暂无保存的视图'))}</div>`);
    return;
  }
  const renameTitle = escHtml(t('重命名'));
  const deleteTitle = escHtml(t('删除'));
  const html = views.map(view => {
    const summary = smartViewSummaryText(view);
    const title = escHtml(summary ? `${view.name} (${summary})` : view.name);
    const id = escHtml(view.id);
    return `<div class="smart-view-row" data-smart-view-id="${id}">`
      + `<button class="smart-view-apply" type="button" data-smart-view-apply="${id}" data-i18n-skip title="${title}">${escHtml(view.name)}</button>`
      + `<button class="smart-view-action" type="button" data-smart-view-rename="${id}" title="${renameTitle}" aria-label="${escHtml(t('重命名视图 {name}', { name: view.name }))}">\u270e</button>`
      + `<button class="smart-view-action smart-view-delete" type="button" data-smart-view-delete="${id}" title="${deleteTitle}" aria-label="${escHtml(t('删除视图 {name}', { name: view.name }))}">\u00d7</button>`
      + `</div>`;
  }).join('');
  setSidebarHtmlIfChanged(list, html);
}

export function renderSidebar() {
  syncActiveDuplicatePath();
  syncUndatedFilterControl();
  syncTagFilterResetControl();
  renderSelectedTagsBar();
  renderSmartViews();
  const tagSearchBar = $('#tagSearchBar');
  bindTagSearchInput();
  const s = state.stats;
  if (!s) {
    syncTagCrossArtistButton();
    const globalTags = activeSelectedTagNames();
    const listEl = $('#sidebarList');
    if (state.globalTagName || globalTags.length > 0) {
      const label = globalTags.length > 1 ? globalTags.join(' + ') : (globalTags[0] || state.globalTagName);
      setSidebarHtmlIfChanged(
        listEl,
        `<div class="sidebar-item active" data-role="" role="button" tabindex="0">`
        + `<span data-i18n-skip>${escHtml(label)}</span><span class="count">${escHtml(t('跨画师'))}</span></div>`
      );
      bindSidebarEvents();
    } else if (listEl) {
      lastSidebarHtmlByEl.delete(listEl);
      listEl.replaceChildren();
    }
    if (tagSearchBar) tagSearchBar.hidden = true;
    return;
  }
  const tags = Array.isArray(s.tags) ? s.tags : [];
  const selectedSet = new Set(activeSelectedTagNames());
  syncTagCrossArtistButton(tags);
  if (tagSearchBar) tagSearchBar.hidden = tags.length <= 6 && !tagFilterQuery;
  const untaggedCount = Number(s.untagged || 0);
  const parts = [
    `<div class="sidebar-item sidebar-item-untagged${state.activeRole === BROWSE_KINDS.untagged ? ' active' : ''}`
    + `${untaggedCount === 0 ? ' sidebar-item-empty' : ''}" data-role="${BROWSE_KINDS.untagged}" role="button" tabindex="0">`
    + `<span>未加角色</span><span class="count">${untaggedCount}</span></div>`,
  ];
  const preparedTagQuery = tagFilterQuery ? prepareSearchQuery(tagFilterQuery) : null;
  let matchedTags = 0;
  for (const r of sortSidebarTags(tags)) {
    if (preparedTagQuery && !preparedSearchMatches(preparedTagQuery, r.name, r.search_text)) continue;
    matchedTags += 1;
    const isSelected = selectedSet.has(r.name) || (selectedSet.size === 0 && state.activeRole === String(r.id));
    const toggleTitle = isSelected ? t('移出多选筛选') : t('追加到多标签筛选');
    const toggleAria = isSelected
      ? t('移出多选筛选 {name}', { name: r.name })
      : t('追加到多标签筛选 {name}', { name: r.name });
    const escName = escHtml(r.name);
    parts.push(
      `<div class="sidebar-item${isSelected ? ' active' : ''}" data-role="${r.id}" data-tag-name="${escName}"`
      + ` data-i18n-skip-subtree role="button" tabindex="0"><span data-i18n-skip>${escName}</span>`
      + `<span class="count">${r.count}</span><button class="sidebar-tag-add-btn${isSelected ? ' is-selected' : ''}"`
      + ` type="button" data-tag-toggle-name="${escName}" data-tag-toggle-id="${r.id}"`
      + ` title="${escHtml(toggleTitle)}" aria-label="${escHtml(toggleAria)}"`
      + ` aria-pressed="${isSelected ? 'true' : 'false'}">${isSelected ? '\u2713' : '+'}</button></div>`
    );
  }
  if (tagFilterQuery && matchedTags === 0) {
    parts.push('<div class="sidebar-list-empty sidebar-empty-state">没有角色</div>');
  }
  setSidebarHtmlIfChanged($('#sidebarList'), parts.join(''));
  bindSidebarEvents();
}

export function sortSidebarTags(tags) {
  const mode = $('#tagSort') ? $('#tagSort').value : getSavedTagSort();
  if (
    sortedTagsMemo.source === tags
    && sortedTagsMemo.mode === mode
    && sortedTagsMemo.len === tags.length
    && sortedTagsMemo.result
  ) {
    return sortedTagsMemo.result;
  }
  const sorted = [...tags];
  if (mode === 'name') {
    sorted.sort((a, b) => mergeTagsByNameCollator.compare(a.name || '', b.name || ''));
  } else if (mode === 'count') {
    sorted.sort((a, b) => (
      (b.count || 0) - (a.count || 0) || mergeTagsByNameCollator.compare(a.name || '', b.name || '')
    ));
  }
  sortedTagsMemo = { source: tags, mode, len: tags.length, result: sorted };
  return sorted;
}

export function renderMediaFilter() {
  const select = $('#mediaFilter');
  const extractBtn = $('#extractArtistArchivesBtn');
  const s = state.currentArtist ? state.stats : null;
  if (!s) {
    select.innerHTML = '<option value="">全部媒体</option>';
    select.disabled = true;
    if (extractBtn) extractBtn.style.display = 'none';
    return;
  }
  const active = state.activeMedia
    || (Object.values(MEDIA_BROWSE_KINDS).includes(state.activeRole) ? state.activeRole : '');
  const filters = [
    ['', '全部媒体 {count}', s.total],
    [BROWSE_KINDS.favorites, '收藏 {count}', s.favorites || 0],
    [BROWSE_KINDS.archives, '压缩包 {count}', s.archives || 0],
    [BROWSE_KINDS.videos, '视频 {count}', s.videos || 0],
    [BROWSE_KINDS.sources, '源文件 {count}', s.sources || 0],
  ].filter(([value, , count]) => !value || count > 0 || value === active || value === BROWSE_KINDS.favorites);
  select.innerHTML = filters.map(([value, template, count]) => `<option value="${value}">${t(template, { count })}</option>`).join('');
  select.value = active;
  select.disabled = false;
  if (extractBtn) {
    const archiveCount = Number(s.extractable_archives ?? s.archives ?? 0);
    extractBtn.style.display = archiveCount > 0 ? '' : 'none';
    if (archiveCount > 0) {
      extractBtn.textContent = t('解压全部压缩包 ({count})', { count: archiveCount });
      extractBtn.title = t('批量解压当前画师名下的全部压缩包 ({count})', { count: archiveCount });
    }
  }
}

function countFolderNodes(node) {
  if (!node || typeof node !== 'object' || Array.isArray(node)) return 0;
  if (folderTreeCountCache.has(node)) return folderTreeCountCache.get(node);
  let total = node.path ? 1 : 0;
  for (const child of Array.isArray(node.children) ? node.children : []) {
    total += countFolderNodes(child);
  }
  folderTreeCountCache.set(node, total);
  return total;
}

function folderNodeMatchInfo(node, query) {
  if (!query) return { selfMatched: false, matched: true };
  if (!node || typeof node !== 'object' || Array.isArray(node)) return { selfMatched: false, matched: false };
  if (query !== folderFilterMatchCacheQuery) {
    folderFilterMatchCacheQuery = query;
    folderFilterMatchCachePrepared = prepareSearchQuery(query);
    folderFilterMatchCache = new WeakMap();
  }
  const cached = folderFilterMatchCache.get(node);
  if (cached) return cached;
  const selfMatched = node.search_text
    ? preparedSearchMatches(folderFilterMatchCachePrepared, node.name, node.path, node.search_text)
    : preparedSearchMatches(folderFilterMatchCachePrepared, node.name, node.path);
  let matched = selfMatched;
  if (!matched && Array.isArray(node.children)) {
    matched = node.children.some(child => folderNodeMatchInfo(child, query).matched);
  }
  const info = { selfMatched, matched };
  folderFilterMatchCache.set(node, info);
  return info;
}

function folderNodeMatchesFilter(node, query) {
  if (!query) return true;
  const selfMatched = node.search_text
    ? searchableTextMatches(query, node.name, node.path, node.search_text)
    : searchableTextMatches(query, node.name, node.path);
  return selfMatched || (node.children || []).some(child => folderNodeMatchesFilter(child, query));
}

function bindFolderSearchInput() {
  bindSidebarFilterInput({
    inputSelector: '#folderSearchInput',
    listSelector: '#folderTree',
    getQuery: () => folderFilterQuery,
    setQuery: v => { folderFilterQuery = v; },
    render: renderFolderTree,
    firstMatchSelector: '.folder-item:not(.folder-all)',
    skipDuringComposition: true,
    onSelectMatch: el => {
      if (!el.dataset?.folder) return false;
      selectFolder(el.dataset.folder);
      return true;
    },
  });
}

export function bindSidebarSearchInputs() {
  bindTagSearchInput();
  bindFolderSearchInput();
  bindSelectedTagsBarEvents();
  bindSmartViewsEvents();
  renderSmartViews();
}

export function resetSidebarFilters() {
  tagFilterQuery = '';
  const tagSearchInput = $('#tagSearchInput');
  if (tagSearchInput) tagSearchInput.value = '';
  folderFilterQuery = '';
  const folderSearchInput = $('#folderSearchInput');
  if (folderSearchInput) folderSearchInput.value = '';
  collapsedFolderPaths.clear();
}

export function toggleFolderCollapse(path) {
  if (!path) return;
  if (collapsedFolderPaths.has(path)) collapsedFolderPaths.delete(path);
  else collapsedFolderPaths.add(path);
  renderFolderTree();
}

export function renderFolderTree() {
  const tree = state.folders;
  const searchBar = $('#folderSearchBar');
  bindFolderSearchInput();
  if (!tree || typeof tree !== 'object' || Array.isArray(tree)) {
    const treeEl = $('#folderTree');
    if (treeEl) {
      lastSidebarHtmlByEl.delete(treeEl);
      treeEl.replaceChildren();
    }
    if (searchBar) searchBar.hidden = true;
    return;
  }
  if (searchBar) searchBar.hidden = countFolderNodes(tree) <= 5 && !folderFilterQuery;
  const ctx = {
    toggleLabel: t('折叠或展开子目录'),
    readerTitle: t('沉浸阅读'),
    annotateTitle: t('设置角色'),
    deleteTitle: t('移入回收站'),
    readerIcon: FOLDER_READER_ICON_HTML,
    fileIcon: buttonIcon('file'),
    trashIcon: buttonIcon('trash'),
    activeFolder: state.activeFolder || '',
    query: folderFilterQuery,
  };
  const out = [];
  renderFolderNode(tree, 0, false, ctx, out);
  const rootChildren = Array.isArray(tree.children) ? tree.children : [];
  if (
    folderFilterQuery
    && rootChildren.length > 0
    && !rootChildren.some(c => folderNodeMatchInfo(c, folderFilterQuery).matched)
  ) {
    out.push(`<div class="sidebar-list-empty sidebar-empty-state">${t('未找到匹配的文件夹')}</div>`);
  }
  setSidebarHtmlIfChanged($('#folderTree'), out.join(''));
  bindFolderEvents();
}

function renderFolderNode(node, level, ancestorMatched, ctx, out) {
  if (!node || typeof node !== 'object' || Array.isArray(node)) return;
  const path = node.path || '';
  const name = path ? node.name : '全部';
  const children = Array.isArray(node.children) ? node.children : [];
  let selfMatched = false;
  if (path && ctx.query) {
    if (ancestorMatched) {
      selfMatched = true;
    } else {
      const info = folderNodeMatchInfo(node, ctx.query);
      if (!info.matched) return;
      selfMatched = info.selfMatched;
    }
  }
  const active = ctx.activeFolder === path;
  const hasChildren = Boolean(path && children.length > 0);
  const isCollapsed = hasChildren && collapsedFolderPaths.has(path) && !ctx.query;
  const escPath = escHtml(path);
  const escName = escHtml(name);
  const collapseToggle = hasChildren
    ? `<button class="folder-collapse-toggle${isCollapsed ? ' is-collapsed' : ''}" type="button"`
      + ` data-folder-toggle="${escPath}" aria-expanded="${!isCollapsed}"`
      + ` title="${ctx.toggleLabel}" aria-label="${ctx.toggleLabel}">\u25be</button>`
    : '';
  const folderActions = path
    ? `<button class="btn btn-ghost btn-icon folder-reader" type="button" data-folder-reader="${escPath}"`
      + ` title="${ctx.readerTitle}" aria-label="${t('沉浸阅读文件夹「{name}」', { name: escName })}">${ctx.readerIcon}</button>`
      + `<button class="btn btn-ghost btn-icon folder-annotate" type="button" data-folder-annotate="${escPath}"`
      + ` title="${ctx.annotateTitle}" aria-label="${t('为文件夹「{name}」设置角色', { name: escName })}">${ctx.fileIcon}</button>`
      + `<button class="btn btn-ghost btn-icon folder-delete" type="button" data-folder-delete="${escPath}"`
      + ` title="${ctx.deleteTitle}" aria-label="${t('将文件夹「{name}」移入回收站', { name: escName })}">${ctx.trashIcon}</button>`
    : '';
  const userDataAttr = path ? ' data-i18n-skip data-i18n-skip-subtree' : '';
  out.push(
    `<div class="folder-item${path ? '' : ' folder-all'}${active ? ' active' : ''}"${userDataAttr}`
    + ` data-folder="${escPath}" role="button" tabindex="0" title="${escHtml(path || name)}" style="--level:${level}">`
    + `${collapseToggle}<span class="folder-name"${path ? ' data-i18n-skip' : ''}>${escName}</span>`
    + `<span class="count">${node.item_count || 0}</span>${folderActions}</div>`
  );
  if (!isCollapsed) {
    for (const child of children) renderFolderNode(child, level + 1, selfMatched, ctx, out);
  }
}

export function selectFolder(folder) {
  state.activeFolder = folder || null;
  let expandedAncestor = false;
  if (folder) {
    const parts = String(folder).split('/').filter(Boolean);
    let prefix = '';
    for (let i = 0; i < parts.length - 1; i += 1) {
      prefix = prefix ? `${prefix}/${parts[i]}` : parts[i];
      if (collapsedFolderPaths.delete(prefix)) expandedAncestor = true;
    }
  }
  state.search = '';
  $('#searchInput').value = '';
  state.tagSearchResults = [];
  applySelectionChange([], { reason: 'select_folder', schedule: false });
  syncSearchOptionsControl();
  const folderTreeEl = $('#folderTree');
  let activeEl = null;
  if (!expandedAncestor && folderTreeEl) {
    const wanted = folder || '';
    let patched = false;
    if (typeof folderTreeEl.querySelector === 'function' && typeof CSS !== 'undefined' && typeof CSS.escape === 'function') {
      const target = folderTreeEl.querySelector(`.folder-item[data-folder="${CSS.escape(wanted)}"]`);
      if (target) {
        const prev = folderTreeEl.querySelector('.folder-item.active');
        if (prev && prev !== target) prev.classList.remove('active');
        target.classList.add('active');
        activeEl = target;
        patched = true;
      }
    }
    if (!patched && typeof folderTreeEl.querySelectorAll === 'function') {
      const rendered = folderTreeEl.querySelectorAll('.folder-item');
      if (rendered?.length > 0) {
        rendered.forEach(item => {
          const isMatch = (item.dataset?.folder || '') === wanted;
          item.classList.toggle('active', isMatch);
          if (isMatch) activeEl = item;
        });
        patched = true;
      }
    }
    if (patched) lastSidebarHtmlByEl.delete(folderTreeEl);
    else renderFolderTree();
  } else {
    renderFolderTree();
  }
  (activeEl || $('#folderTree .folder-item.active'))?.scrollIntoView?.({ block: 'nearest' });
  updateDuplicateFilesButton();
  scrollToItemsTop();
  syncBrowseUrl('push');
  loadItems();
  closeFilterDrawerIfMobile();
}

function findFolderNode(node, path) {
  if (!node || typeof node !== 'object') return null;
  if (node.path === path) return node;
  for (const child of Array.isArray(node.children) ? node.children : []) {
    const found = findFolderNode(child, path);
    if (found) return found;
  }
  return null;
}

export async function deleteArtistFolder(folder) {
  const artist = state.currentArtist;
  if (!artist || !folder) return;
  const artistId = artist.id;
  const busyKey = `${artistId}:${folder}`;
  if (isActionBusy('folder-delete', busyKey)) return;
  const artistLoadSeqAtStart = Number(state.artistLoadSeq || 0);
  const sameArtist = () => isCurrentRequestSeq('artistLoadSeq', artistLoadSeqAtStart)
    && state.currentArtist && Number(state.currentArtist.id) === Number(artistId);
  const name = findFolderNode(state.folders, folder)?.name || folder;
  if (!confirm(t('确定将文件夹「{name}」移入回收站吗？文件夹内全部文件会一并移入回收站，可在回收站恢复。', { name }))) {
    return;
  }
  setActionBusy('folder-delete', busyKey, true);
  try {
    const result = await API.postJson('/api/folders/delete', { artist_id: artistId, folder }, { timeoutMs: 300000 });
    const recycled = Number(result.recycled_items || 0) + Number(result.recycled_loose_files || 0);
    const failed = Number(result.failed || 0);
    if (failed > 0) {
      const failedPaths = (Array.isArray(result.failed_paths) ? result.failed_paths : []).filter(Boolean);
      const shown = failedPaths.slice(0, 3).join('、');
      const more = failedPaths.length > 3 ? t('等 {count} 个', { count: failedPaths.length }) : '';
      const detail = shown ? `（${shown}${more}）` : '';
      toast(t('部分文件未能移入回收站：成功 {recycled}，失败 {failed}{detail}', { recycled, failed, detail }), 'error');
    } else {
      toast(t('文件夹已移入回收站：{count} 个文件', { count: recycled }), 'success');
    }
    if (
      sameArtist()
      && state.activeFolder
      && (state.activeFolder === folder || state.activeFolder.startsWith(`${folder}/`))
    ) {
      state.activeFolder = null;
    }
    scheduleFolderRenamesRefresh(artistId);
    const [stats, folders] = await Promise.all([
      API.get(`/api/artists/${artistId}/stats`),
      API.get(`/api/folders?artist_id=${artistId}`),
    ]);
    if (!sameArtist()) return;
    state.stats = stats;
    state.folders = folders;
    renderSidebar();
    renderToolbar();
    renderFolderTree();
    if (state.mode !== 'moves') {
      syncBrowseUrl('replace');
      loadItems();
    }
  } catch (e) {
    toast(t('删除文件夹失败：{detail}', { detail: e.message || e }), 'error');
  } finally {
    setActionBusy('folder-delete', busyKey, false);
  }
}

export async function annotateArtistFolder(folder) {
  if (!state.currentArtist || !folder) return;
  const tagName = prompt(t('为文件夹「{folder}」批量添加角色：', { folder }));
  if (!tagName || !tagName.trim()) return;
  const { classifyFolder } = await import('./editbar.js');
  await classifyFolder(folder, [], 'add', [tagName.trim()]);
}

export async function openFolderReader(folder) {
  const artist = state.currentArtist;
  if (!artist || !folder) return;
  try {
    const mod = await import('./reader.js');
    if (typeof mod?.openReaderModal !== 'function') {
      toast(t('阅读器模块暂不可用'), 'info');
      return;
    }
    await mod.openReaderModal({ artistId: artist.id, folder, title: folder });
  } catch (_) {
    toast(t('阅读器模块加载失败'), 'error');
  }
}

function bindSidebarDropZone(container, itemSelector, canHover, onDrop) {
  container.addEventListener('dragover', e => {
    if (state.selectedIds.size === 0) return;
    const el = e.target instanceof Element ? e.target.closest(itemSelector) : null;
    if (!el || !canHover(el)) return;
    e.preventDefault();
    el.classList.add('drag-over');
  });
  container.addEventListener('dragleave', e => {
    const el = e.target instanceof Element ? e.target.closest(itemSelector) : null;
    if (el) el.classList.remove('drag-over');
  });
  container.addEventListener('drop', e => {
    if (state.selectedIds.size === 0) return;
    const el = e.target instanceof Element ? e.target.closest(itemSelector) : null;
    if (!el) return;
    e.preventDefault();
    el.classList.remove('drag-over');
    onDrop(el);
  });
}

function bindFolderEvents() {
  const tree = $('#folderTree');
  if (!tree || tree.dataset.folderBound === '1') return;
  tree.dataset.folderBound = '1';
  tree.addEventListener('click', e => {
    const target = e.target instanceof Element ? e.target : null;
    if (!target) return;
    const actionMap = [
      ['[data-folder-toggle]', 'folderToggle', toggleFolderCollapse],
      ['[data-folder-reader]', 'folderReader', openFolderReader],
      ['[data-folder-annotate]', 'folderAnnotate', annotateArtistFolder],
      ['[data-folder-delete]', 'folderDelete', deleteArtistFolder],
    ];
    for (const [sel, key, fn] of actionMap) {
      const btn = target.closest(sel);
      if (btn && tree.contains(btn)) {
        e.stopPropagation();
        fn(btn.dataset[key] || '');
        return;
      }
    }
    const el = target.closest('.folder-item');
    if (el && tree.contains(el)) selectFolder(el.dataset.folder || '');
  });
  tree.addEventListener('keydown', e => {
    if (e.key !== 'Enter' && e.key !== ' ') return;
    const target = e.target instanceof Element ? e.target : null;
    if (!target || target.closest('[data-folder-delete], [data-folder-annotate], [data-folder-reader], [data-folder-toggle]')) {
      return;
    }
    const el = target.closest('.folder-item');
    if (el && tree.contains(el)) {
      e.preventDefault();
      selectFolder(el.dataset.folder || '');
    }
  });
  bindSidebarDropZone(
    tree,
    '.folder-item',
    el => Boolean(el.dataset.folder),
    el => {
      const folder = el.dataset.folder || '';
      if (folder && folder !== state.activeFolder) executeBundleSelectedItems(folder);
    }
  );
}

function bindSidebarEvents() {
  const list = $('#sidebarList');
  if (!list || list.dataset.sidebarBound === '1') return;
  list.dataset.sidebarBound = '1';
  list.addEventListener('click', e => {
    const target = e.target instanceof Element ? e.target : null;
    if (!target) return;
    const toggleBtn = target.closest('.sidebar-tag-add-btn');
    if (toggleBtn && list.contains(toggleBtn)) {
      e.stopPropagation();
      toggleBrowseTag(toggleBtn.dataset.tagToggleName || '', toggleBtn.dataset.tagToggleId || null);
      return;
    }
    const el = target.closest('.sidebar-item');
    if (!el || !list.contains(el)) return;
    const role = el.dataset.role;
    if ((e.ctrlKey || e.metaKey) && role && !String(role).startsWith('__')) {
      const tagName = el.dataset.tagName
        || artistTagsList().find(row => String(row.id) === String(role))?.name
        || '';
      if (tagName) {
        toggleBrowseTag(tagName, role);
        return;
      }
    }
    selectBrowseRole(role);
  });
  list.addEventListener('keydown', e => {
    if (e.key !== 'Enter' && e.key !== ' ') return;
    const target = e.target instanceof Element ? e.target : null;
    if (!target || target.closest('.sidebar-tag-add-btn')) return;
    const el = target.closest('.sidebar-item');
    if (el && list.contains(el)) {
      e.preventDefault();
      selectBrowseRole(el.dataset.role);
    }
  });
  bindSidebarDropZone(
    list,
    '.sidebar-item',
    () => true,
    el => {
      const role = el.dataset.role || null;
      if (state.selectedIds.size > 0 && role && !role.startsWith('__')) {
        classifyItems([...state.selectedIds], [parseInt(role, 10)], 'add');
      }
    }
  );
}

function commitBrowseFilterChange({ reason, closeDrawer = true } = {}) {
  applySelectionChange([], { reason, schedule: false });
  scrollToItemsTop();
  syncBrowseUrl('push');
  loadItems();
  if (closeDrawer) closeFilterDrawerIfMobile();
}

export function setSelectedBrowseTags(tagNames) {
  const next = normalizeSelectedTags(tagNames);
  state.selectedTags = next;
  if (state.currentArtist) {
    const firstTag = next.length ? artistTagsList().find(row => row.name === next[0]) : null;
    state.activeRole = firstTag ? String(firstTag.id) : null;
    state.globalTagName = '';
  } else {
    state.globalTagName = serializeBrowseTagsParam(next);
    if (next.length === 0 && state.activeRole !== BROWSE_KINDS.favorites) state.activeRole = null;
    setArtistSearchLabel();
  }
  applySelectionChange([], { reason: 'select_browse_role', schedule: false });
  renderSidebar();
  renderToolbar();
  scrollToItemsTop();
  syncBrowseUrl('push');
  loadItems();
  closeFilterDrawerIfMobile();
}

export function toggleBrowseTag(tagName, tagId = null) {
  let name = String(tagName || '').trim();
  if (!name && tagId != null) {
    name = artistTagsList().find(row => String(row.id) === String(tagId))?.name || '';
  }
  if (!name) return;
  const current = activeSelectedTagNames();
  setSelectedBrowseTags(current.includes(name) ? current.filter(item => item !== name) : [...current, name]);
}

export function removeBrowseTag(tagName) {
  const name = String(tagName || '').trim();
  if (name) setSelectedBrowseTags(activeSelectedTagNames().filter(item => item !== name));
}

function setTagItemActiveState(itemEl, active) {
  itemEl.classList.toggle('active', active);
  const addBtn = itemEl.querySelector?.('.sidebar-tag-add-btn');
  if (addBtn) {
    addBtn.classList.toggle('is-selected', active);
    addBtn.textContent = active ? '\u2713' : '+';
    addBtn.setAttribute('aria-pressed', active ? 'true' : 'false');
  }
}

export function selectBrowseRole(role) {
  const prevMultiCount = Array.isArray(state.selectedTags) ? state.selectedTags.length : 0;
  state.activeRole = role || null;
  if (!role || role === BROWSE_KINDS.untagged || String(role).startsWith('__')) {
    state.selectedTags = [];
  } else {
    const matched = artistTagsList().find(row => String(row.id) === String(role));
    state.selectedTags = matched?.name ? [matched.name] : [];
  }
  let clearedGlobalTag = false;
  if (!role && state.globalTagName) {
    state.globalTagName = '';
    setArtistSearchLabel();
    clearedGlobalTag = true;
  }
  applySelectionChange([], { reason: 'select_browse_role', schedule: false });
  const listEl = $('#sidebarList');
  let patchedSidebar = false;
  if (!clearedGlobalTag && prevMultiCount <= 1 && state.stats && listEl) {
    const wanted = state.activeRole ? String(state.activeRole) : '';
    if (typeof listEl.querySelector === 'function' && typeof CSS !== 'undefined' && typeof CSS.escape === 'function') {
      const target = wanted ? listEl.querySelector(`.sidebar-item[data-role="${CSS.escape(wanted)}"]`) : null;
      if (!wanted || target) {
        const prev = listEl.querySelector('.sidebar-item.active');
        if (prev && prev !== target) setTagItemActiveState(prev, false);
        if (target) setTagItemActiveState(target, true);
        patchedSidebar = Boolean(prev || target || listEl.childElementCount > 0);
      }
    }
    if (!patchedSidebar && typeof listEl.querySelectorAll === 'function') {
      const rendered = listEl.querySelectorAll('.sidebar-item');
      if (rendered?.length > 0) {
        rendered.forEach(item => {
          setTagItemActiveState(item, Boolean(wanted) && String(item.dataset?.role || '') === wanted);
        });
        patchedSidebar = true;
      }
    }
    if (patchedSidebar) {
      lastSidebarHtmlByEl.delete(listEl);
      syncTagFilterResetControl();
      renderSelectedTagsBar();
      syncTagCrossArtistButton();
    }
  }
  if (!patchedSidebar) renderSidebar();
  renderToolbar();
  scrollToItemsTop();
  syncBrowseUrl('push');
  loadItems();
  closeFilterDrawerIfMobile();
}

export function selectMediaFilter(kind) {
  const prevRole = state.activeRole;
  const mediaValues = Object.values(MEDIA_BROWSE_KINDS);
  state.activeMedia = mediaValues.includes(kind) ? kind : null;
  if (mediaValues.includes(state.activeRole)) state.activeRole = null;
  applySelectionChange([], { reason: 'select_media_filter', schedule: false });
  if (state.activeRole !== prevRole) renderSidebar();
  renderToolbar();
  scrollToItemsTop();
  syncBrowseUrl('push');
  loadItems();
}

export function toggleUndatedFilter() {
  state.itemUndatedOnly = !state.itemUndatedOnly;
  if (state.itemUndatedOnly) {
    state.itemDateFrom = '';
    state.itemDateTo = '';
    saveItemDates('', '');
    for (const id of ['#itemDateFrom', '#itemDateTo']) $(id)?.setCustomValidity('');
  }
  syncItemFilterControls();
  commitBrowseFilterChange({ reason: 'toggle_undated' });
}

export function renderToolbar() {
  renderMediaFilter();
  syncArchiveTriageToggle();
  updateDuplicateFilesButton();
}

export function abortItemsLoad() {
  if (itemsAbortController) {
    itemsAbortController.abort();
    itemsAbortController = null;
  }
  state.loadingItems = false;
  state.loadingMoreItems = false;
}

export function normalizeMetadataSearchResponse(data) {
  const rawList = Array.isArray(data?.items)
    ? data.items
    : (Array.isArray(data?.results) ? data.results : []);
  const items = rawList
    .filter(row => row && typeof row === 'object')
    .map(row => {
      const merged = { ...(row.item && typeof row.item === 'object' ? row.item : {}), ...row };
      const id = Number(merged.id ?? merged.item_id);
      const filePath = String(merged.file_path || merged.path || '');
      const fallbackName = filePath ? filePath.split(/[\\/]/).pop() : (Number.isFinite(id) ? `#${id}` : '');
      return {
        ...merged,
        id: Number.isFinite(id) ? id : merged.id,
        file_path: filePath,
        file_name: String(merged.file_name || fallbackName || ''),
        media_type: merged.media_type || 'image',
        tags: Array.isArray(merged.tags) ? merged.tags : [],
      };
    });
  return {
    items,
    total: data?.total != null ? Number(data.total) : items.length,
    hasMore: data?.has_more != null ? Boolean(data.has_more) : null,
  };
}

function resetItemsListState({ clearTagResults = false, loadError = false } = {}) {
  state.allItems = [];
  state.itemsTotal = 0;
  state.itemsOffset = 0;
  state.hasMoreItems = false;
  if (clearTagResults) state.tagSearchResults = [];
  state.itemsLoadError = loadError;
}

export async function loadItems(options = {}) {
  const append = Boolean(options.append);
  if (append && (!state.hasMoreItems || state.loadingItems || state.loadingMoreItems)) return;
  const seq = append ? Number(state.itemLoadSeq || 0) : nextRequestSeq('itemLoadSeq');
  const artistIdAtStart = state.currentArtist ? Number(state.currentArtist.id) : null;
  const searchScope = effectiveSearchScope();
  const globalSearch = isGlobalSearchActive();
  const folderScoped = state.activeFolder && (!state.search || searchScope === 'folder');
  if (state.duplicatesOnly && !isDuplicateFilesScopeActive()) state.duplicatesOnly = false;
  updateDuplicateFilesButton();
  syncArchiveTriageToggle();
  if (!state.currentArtist && !globalSearch) {
    resetItemsListState();
    if (!append) {
      abortItemsLoad();
      releaseAllImageLoads();
      releaseAllVideoPreviewLoads();
      $('#grid')?.replaceChildren();
      renderLibraryEmptyState();
    }
    return;
  }
  state.loadingItems = true;
  state.loadingMoreItems = append;
  state.itemsLoadError = false;
  if (!append) {
    if (itemsAbortController) itemsAbortController.abort();
    itemsAbortController = new AbortController();
    state.itemsCursor = null;
    releaseAllImageLoads();
    releaseAllVideoPreviewLoads();
    resetCharacterTagSuggestions();
  }

  const abortSignal = itemsAbortController ? itemsAbortController.signal : undefined;
  const cursorSearch = globalSearch
    && !state.poolId
    && !hasActiveAdvancedFilters(state)
    && state.itemSort !== 'random'
    && state.itemSort !== 'pool_order';
  const offset = append ? state.itemsOffset : 0;
  const previousCount = append ? state.allItems.length : 0;
  const params = new URLSearchParams({ limit: ITEM_PAGE_LIMIT, sort: state.itemSort });
  if (!cursorSearch) params.set('offset', offset);
  if (cursorSearch && append && state.itemsCursor) params.set('cursor', state.itemsCursor);

  const selectedTags = normalizeSelectedTags(state.selectedTags);
  if (!globalSearch) {
    params.set('artist_id', state.currentArtist.id);
    if (state.activeRole === '__untagged__') params.set('untagged', 'true');
    else if (selectedTags.length > 1) params.set('tags', serializeBrowseTagsParam(selectedTags));
    else if (state.activeRole && !String(state.activeRole).startsWith('__')) params.set('tag_id', state.activeRole);
    else if (selectedTags.length === 1) params.set('tags', selectedTags[0]);
  } else {
    const globalTags = selectedTags.length
      ? serializeBrowseTagsParam(selectedTags)
      : String(state.globalTagName || '').trim();
    if (globalTags) params.set('tags', globalTags);
  }

  const activeMedia = state.activeMedia
    || (Object.values(MEDIA_BROWSE_KINDS).includes(state.activeRole) ? state.activeRole : null);
  const mediaParam = {
    __archives__: ['archive_only', 'true'],
    __videos__: ['media_type', 'video'],
    __sources__: ['media_type', 'source'],
    __favorites__: ['favorite_only', 'true'],
  }[activeMedia];
  if (mediaParam) params.set(mediaParam[0], mediaParam[1]);

  if (state.search) params.set('search', state.search);
  if (state.itemUndatedOnly) {
    params.set('undated', 'true');
  } else {
    if (state.itemDateFrom) params.set('date_from', state.itemDateFrom);
    if (state.itemDateTo) params.set('date_to', state.itemDateTo);
  }
  if (state.search && state.searchTarget === 'tags') params.set('search_tags_only', 'true');
  if (!globalSearch && folderScoped) params.set('folder', state.activeFolder);
  if (!globalSearch && state.duplicatesOnly) params.set('duplicates_only', 'true');
  if (!globalSearch && state.activeTriage === 'inbox') params.set('inbox', 'true');
  if (!globalSearch && state.activeTriage === 'archived') params.set('inbox', 'false');
  if (state.itemSort === 'random' && !state.randomSeed) state.randomSeed = generateRandomSeed();
  applyAdvancedFilterParams(params, state, { includeSortSeed: true });

  let tagSearchPromise = Promise.resolve({ tags: [] });
  if (!append && state.search && state.searchTarget === 'tags') {
    const tagParams = new URLSearchParams({ search: state.search, limit: 100 });
    if (!globalSearch && state.currentArtist) tagParams.set('artist_id', state.currentArtist.id);
    tagSearchPromise = API.get('/api/tags/search?' + tagParams.toString(), { signal: abortSignal });
  }

  const isSameRequest = () => isCurrentRequestSeq('itemLoadSeq', seq)
    && (state.currentArtist ? Number(state.currentArtist.id) : null) === artistIdAtStart;
  let loadSucceeded = false;
  const metadataSearchActive = Boolean(state.search && state.searchTarget === 'metadata');
  try {
    let data = { items: [], total: 0 };
    let tagData = { tags: [] };
    if (metadataSearchActive) {
      const metaParams = new URLSearchParams({
        q: state.search, limit: String(ITEM_PAGE_LIMIT), offset: String(offset),
      });
      if (!globalSearch && state.currentArtist) metaParams.set('artist_id', String(state.currentArtist.id));
      const metaData = await API.get(API.metadataSearchUrl(metaParams), { signal: abortSignal });
      if (!isSameRequest()) return;
      const norm = normalizeMetadataSearchResponse(metaData);
      data = { items: norm.items, total: norm.total, has_more: norm.hasMore };
    } else {
      const [fetchedData, fetchedTags] = await Promise.all([
        API.get('/api/items?' + params.toString(), { signal: abortSignal }),
        tagSearchPromise,
      ]);
      if (!isSameRequest()) return;
      data = fetchedData || { items: [] };
      tagData = fetchedTags || { tags: [] };
    }
    const nextItems = Array.isArray(data.items) ? data.items.filter(r => r && typeof r === 'object') : [];
    state.allItems = append ? state.allItems.concat(nextItems) : nextItems;
    state.itemsOffset = state.allItems.length;
    state.itemsTotal = data.total != null ? Number(data.total) : state.allItems.length;
    state.itemsCursor = (!metadataSearchActive && cursorSearch) ? (data.next_cursor || null) : null;
    const metaHasMore = data.has_more != null
      ? Boolean(data.has_more)
      : (state.itemsOffset < state.itemsTotal && nextItems.length > 0);
    state.hasMoreItems = (!metadataSearchActive && cursorSearch)
      ? (data.has_more != null ? Boolean(data.has_more) : nextItems.length === ITEM_PAGE_LIMIT)
      : metadataSearchActive
        ? metaHasMore
        : (data.total != null ? state.itemsOffset < Number(data.total) : nextItems.length === ITEM_PAGE_LIMIT);
    if (!append) {
      state.tagSearchResults = Array.isArray(tagData.tags) ? tagData.tags.filter(r => r && typeof r === 'object') : [];
    }
    if (append) appendItemsToGrid(nextItems, previousCount);
    else renderGrid();
    if (state.selectedIds.size > 0) scheduleCharacterTagSuggestions({ reason: 'items', append });
    updateDuplicateFilesButton();
    if (isDuplicateFilesScopeActive()) scheduleDuplicatesViewRefresh();
    logUiAction('items_loaded', collectUiLogContext({
      append,
      returned_count: nextItems.length,
      offset: state.itemsOffset,
      has_more: state.hasMoreItems,
      mobile: isMobileViewport(),
    }));
    loadSucceeded = true;
  } catch (e) {
    if (isAbortError(e)) return;
    if (isCurrentRequestSeq('itemLoadSeq', seq)) {
      if (metadataSearchActive && isEndpointUnavailableError(e)) {
        if (!append) {
          resetItemsListState({ clearTagResults: true, loadError: false });
          renderGrid();
        }
        toast(t('当前后端暂未启用 Prompt 与元数据检索'), 'info');
        return;
      }
      if (append) {
        toast('加载更多媒体失败', 'error');
      } else {
        resetItemsListState({ clearTagResults: true, loadError: true });
        renderGrid();
        toast('加载媒体失败', 'error');
      }
    }
  } finally {
    if (isCurrentRequestSeq('itemLoadSeq', seq)) {
      state.loadingItems = false;
      state.loadingMoreItems = false;
    }
  }
  if (!isCurrentRequestSeq('itemLoadSeq', seq) || !loadSucceeded) return;
  if (state.itemsOffset > previousCount) requestAnimationFrame(maybeLoadMoreOnScroll);
  return true;
}

export async function loadItemsPreservingDepth() {
  const expectedCount = state.allItems.length;
  const firstPage = loadItems();
  const seq = Number(state.itemLoadSeq || 0);
  if (!await firstPage || !isCurrentRequestSeq('itemLoadSeq', seq) || expectedCount <= 0 || !state.hasMoreItems) {
    return;
  }
  for (let pages = 0; pages < MAX_DEPTH_REFILL_PAGES; pages += 1) {
    if (!state.hasMoreItems || state.loadingItems || state.loadingMoreItems || state.allItems.length >= expectedCount) {
      break;
    }
    const previousCount = state.allItems.length;
    const loaded = await loadItems({ append: true });
    if (!isCurrentRequestSeq('itemLoadSeq', seq) || !loaded || state.allItems.length <= previousCount) return;
  }
}

export function scrollToItemsTop() {
  $('#gridContainer')?.scrollTo({ top: 0, behavior: 'auto' });
  window.scrollTo({ top: 0, behavior: 'auto' });
}

export function remainingScrollDistance() {
  const container = $('#gridContainer');
  if (container && container.clientHeight) {
    return container.scrollHeight - container.scrollTop - container.clientHeight;
  }
  return document.documentElement.scrollHeight - (window.scrollY + window.innerHeight);
}

export function maybeLoadMoreOnScroll() {
  if (state.mode === 'moves' || !state.hasMoreItems || state.loadingItems || state.loadingMoreItems) return;
  if (remainingScrollDistance() <= INFINITE_SCROLL_THRESHOLD) loadItems({ append: true });
}

export function isCurrentFolderScopeActive() {
  return Boolean(
    state.currentArtist && state.activeFolder && state.mode !== 'moves'
    && !isGlobalSearchActive() && (!state.search || effectiveSearchScope() === 'folder')
  );
}

export function isDuplicateFilesScopeActive() {
  return Boolean(state.currentArtist && state.mode !== 'moves' && !isGlobalSearchActive());
}

export function isCurrentArtistScanScopeActive() {
  return Boolean(
    state.currentArtist && !state.activeFolder && state.mode !== 'moves'
    && !isGlobalSearchActive() && (!state.search || effectiveSearchScope() === 'artist')
  );
}

export function isCurrentScanScopeActive() {
  return isCurrentFolderScopeActive() || isCurrentArtistScanScopeActive();
}

export function updateDuplicateFilesButton() {
  const toggle = $('#duplicateFilesToggle');
  if (!toggle) return;
  const visible = isDuplicateFilesScopeActive();
  if (!visible) state.duplicatesOnly = false;
  toggle.style.display = visible ? '' : 'none';
  $$('#duplicateFilesToggle [data-duplicates]').forEach(btn => {
    setPressedState(btn, (btn.dataset.duplicates === 'duplicates') === state.duplicatesOnly);
  });
  updateScanFolderButton();
}

export function updateScanFolderButton() {
  const btn = $('#scanFolderBtn');
  if (!btn) return;
  const label = state.activeFolder ? '扫描文件夹' : '扫描画师';
  btn.textContent = label;
  btn.title = label;
  const contextActive = !state.scanRunning && isCurrentScanScopeActive();
  btn.style.display = contextActive ? '' : 'none';
  $('#scanBtn')?.classList?.toggle('is-secondary-scan', contextActive);
}

export function isGlobalSearchActive() {
  return Boolean(
    (state.search && effectiveSearchScope() === 'global')
    || (!state.currentArtist && (
      state.activeRole === BROWSE_KINDS.favorites
      || Boolean(state.globalTagName)
      || (Array.isArray(state.selectedTags) && state.selectedTags.length > 0)
      || Boolean(state.poolId)
      || hasActiveAdvancedFilters(state)
    ))
  );
}

export function hasTagSearchResults() {
  return Boolean(
    state.search && state.searchTarget === 'tags' && state.tagSearchResults.length
    && (state.currentArtist || isGlobalSearchActive())
  );
}

export function renderTagSearchResults() {
  const container = $('#tagResults');
  const visible = hasTagSearchResults();
  const signature = visible
    ? `${state.search}|${state.tagSearchResults.map(tag => `${tag.id}:${tag.item_count || 0}`).join(',')}`
    : '';
  if (container) {
    if (signature !== tagResultsSignature || (visible && !container.firstElementChild)) {
      tagResultsSignature = signature;
      container.innerHTML = visible
        ? `<div class="tag-result-title">${t('角色结果')}</div><div class="tag-result-list">`
          + state.tagSearchResults.map(tag => (
            `<button class="tag-result-card" type="button" data-tag-jump="${tag.id}" data-artist-id="${tag.artist_id}"`
            + ` title="${t('转到 {name}', { name: escHtml(tag.artist_name || '') })}">`
            + `<span data-i18n-skip>${escHtml(tag.name)}</span>`
            + `<em${tag.artist_name ? ' data-i18n-skip' : ''}>${escHtml(tag.artist_name || '未知画师')}</em>`
            + `<strong>${t('{count} 项', { count: tag.item_count || 0 })}</strong></button>`
          )).join('')
          + `</div>`
        : '';
    }
    container.hidden = !visible;
  }
  return visible;
}

export function clearUI() {
  abortItemsLoad();
  resetItemsListState();
  state.itemsCursor = null;
  state.stats = null;
  state.tags = [];
  state.folders = null;
  tagFilterQuery = '';
  const tagSearchInput = $('#tagSearchInput');
  if (tagSearchInput) tagSearchInput.value = '';
  const tagSearchBar = $('#tagSearchBar');
  if (tagSearchBar) tagSearchBar.hidden = true;
  folderFilterQuery = '';
  const folderSearchInput = $('#folderSearchInput');
  if (folderSearchInput) folderSearchInput.value = '';
  const folderSearchBar = $('#folderSearchBar');
  if (folderSearchBar) folderSearchBar.hidden = true;
  resetCharacterTagSuggestions();
  releaseAllImageLoads();
  releaseAllVideoPreviews();
  $('#sidebarList').replaceChildren();
  $('#grid')?.replaceChildren();
  $('#folderTree').replaceChildren();
  const tagResults = $('#tagResults');
  if (tagResults) {
    tagResults.replaceChildren();
    tagResults.hidden = true;
  }
  tagResultsSignature = null;
  renderSelectedTagsBar();
  renderSmartViews();
  renderLibraryEmptyState();
  renderToolbar();
  syncItemFilterControls();
  syncActiveDuplicatePath();
}

export function syncUndatedFilterControl() {
  const undatedBtn = $('#itemUndatedBtn');
  const undatedCountEl = $('#itemUndatedCount');
  const undatedCount = state.currentArtist && state.stats && typeof state.stats.undated === 'number'
    ? Number(state.stats.undated || 0)
    : null;
  if (undatedBtn) {
    setPressedState(undatedBtn, state.itemUndatedOnly);
    undatedBtn.classList.toggle('sidebar-item-empty', undatedCount === 0);
  }
  if (undatedCountEl) {
    undatedCountEl.textContent = undatedCount !== null ? String(undatedCount) : '0';
    undatedCountEl.hidden = undatedCount === null;
  }
}

export function syncItemFilterControls() {
  const sortEl = $('#itemSort');
  if (sortEl) sortEl.value = state.itemSort;
  const dateFrom = $('#itemDateFrom');
  if (dateFrom) {
    dateFrom.value = state.itemDateFrom;
    dateFrom.max = state.itemDateTo;
  }
  const dateTo = $('#itemDateTo');
  if (dateTo) {
    dateTo.value = state.itemDateTo;
    dateTo.min = state.itemDateFrom;
  }
  const hasDateFilter = Boolean(state.itemDateFrom || state.itemDateTo || state.itemUndatedOnly);
  const hasAdvFilter = hasActiveAdvancedFilters(state);
  const dateReset = $('#itemDateReset');
  if (dateReset) dateReset.disabled = !hasDateFilter;
  syncUndatedFilterControl();
  const dateBadge = $('#itemDateFilterBadge');
  if (dateBadge) dateBadge.hidden = !hasDateFilter;
  const advBadge = $('#advancedFilterBadge');
  if (advBadge) advBadge.hidden = !hasAdvFilter;
  const advBtn = $('#advancedFilterBtn');
  if (advBtn) {
    advBtn.classList.toggle('active', hasAdvFilter);
    advBtn.title = hasAdvFilter ? t('高级筛选生效中') : t('高级筛选');
  }
  const mobileBadge = $('#mobileFilterBadge');
  if (mobileBadge) mobileBadge.hidden = !(hasDateFilter || hasAdvFilter);
  $('#itemFilterSection')?.classList.toggle('has-date-filter', hasDateFilter);
  const dateTitle = hasDateFilter ? t('日期筛选生效中') : '';
  const filtersToggle = $('#itemFiltersToggle');
  if (filtersToggle) {
    filtersToggle.classList.toggle('has-date-filter', hasDateFilter);
    filtersToggle.title = dateTitle;
  }
  const mobileFilterBtn = $('#mobileFilterBtn');
  if (mobileFilterBtn) {
    mobileFilterBtn.classList.toggle('has-date-filter', hasDateFilter);
    mobileFilterBtn.classList.toggle('active', hasDateFilter);
    mobileFilterBtn.title = dateTitle;
  }
}

export function syncArchiveTriageToggle() {
  const container = $('#archiveTriageToggle');
  if (!container) return;
  const current = state.activeTriage || 'all';
  const disabled = isGlobalSearchActive();
  container.classList.toggle('disabled', disabled);
  container.querySelectorAll('button[data-triage]').forEach(btn => {
    setPressedState(btn, !disabled && btn.dataset.triage === current);
    btn.disabled = disabled;
    if (btn.dataset.triage === 'inbox') {
      const inboxCount = typeof state.stats?.inbox === 'number' ? state.stats.inbox : 0;
      btn.textContent = inboxCount > 0 ? t('待整理 ({count})', { count: inboxCount }) : '待整理';
    }
  });
}
