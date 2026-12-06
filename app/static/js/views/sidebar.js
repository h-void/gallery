// Sidebar and browse-page data flow: filters (sort/date), tag list, folder
// tree, duplicate-folder warnings, display preferences, item loading with
// infinite scroll, and the empty-state renderer.

import { API, scheduleFolderRenamesRefresh } from '../api.js';
import { state, nextRequestSeq, isCurrentRequestSeq, isActionBusy, setActionBusy } from '../store.js';
import {
  $, $$, escHtml, mergeTagsByNameCollator, buttonIcon, searchableTextMatches,
  prepareSearchQuery, preparedSearchMatches, setHtmlIfChanged, isAbortError,
} from '../utils.js';
import { toast, logUiAction, collectUiLogContext } from '../logging.js';
import { t } from '../i18n.js';
import {
  BROWSE_KINDS, MEDIA_BROWSE_KINDS, syncBrowseUrl, getSavedTagSort, saveItemDates,
} from '../router.js';
import { renderGrid, appendItemsToGrid, releaseAllImageLoads, releaseAllVideoPreviewLoads } from './grid.js';
import { updateEditBar, resetCharacterTagSuggestions, scheduleCharacterTagSuggestions, applySelectionChange, executeBundleSelectedItems } from './editbar.js';

// Three-state lifecycle of the duplicate-folder section across hydration and
// runtime updates: 'unknown' before the first completed render, 'empty' after
// a completed render observed zero groups, 'present' after a completed render
// observed one or more groups. Initial hydration must never overwrite the
// restored collapse state; only the runtime empty -> present transition
// auto-reveals the section once.
let duplicateSectionLifecycle = 'unknown';

// Display names for the accessible expand/collapse labels of the independent
// chevron toggles. Both toggle types share one section key.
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

// An anchored reload (auto refresh, mode switch, edit apply) used to collapse
// the grid back to the first page; an anchor item beyond that page was gone
// from the DOM and the viewport jumped. Refill pages until the previously
// loaded count is reached so restoreGridScrollAnchor can find its item under
// any sort order. The anchor itself tracks stable item ids, not pixels.
const MAX_DEPTH_REFILL_PAGES = 200;

export function isMobileViewport() {
  return window.matchMedia('(max-width:768px)').matches;
}

export function renderLibraryEmptyState() {
  const panel = $('#libraryEmptyState');
  if (!panel) return;
  const noArtists = !state.currentArtist && state.artists.length === 0;
  const needsArtistPick = !state.currentArtist && state.artists.length > 0;
  const hideForGlobalSearch = isGlobalSearchActive();
  const showEmpty = (noArtists || needsArtistPick) && !hideForGlobalSearch && state.mode !== 'moves';

  panel.style.display = showEmpty ? '' : 'none';
  panel.classList.toggle('needs-artist', needsArtistPick && showEmpty);
  document.body.classList.toggle('library-needs-artist', needsArtistPick && showEmpty);
  document.body.classList.toggle('library-empty-artists', noArtists && showEmpty);

  // The main empty panel already carries the artist-pick entry and guidance;
  // a second hint in the sidebar repeated the same instructions. Keep the
  // main entry, keep the hint element for recovery, and stop showing it.
  const sidebarHint = $('#sidebarEmptyHint');
  if (sidebarHint) {
    sidebarHint.hidden = true;
  }

  if (!showEmpty) return;

  const artistChoices = $('#libraryEmptyArtists');
  if (artistChoices) {
    const recent = recentArtistList();
    const choices = recent.length ? recent : naturalArtistList().slice(0, 6);
    artistChoices.hidden = choices.length === 0;
    const html = choices.length
      ? `<div class="library-empty-artists-title">${recent.length ? '最近访问' : '可选画师'}</div>
         <div class="library-empty-artists-list">${choices.map(artist => artistOptionButtonHtml(artist, 'btn btn-ghost btn-sm artist-quick-option')).join('')}</div>`
      : '';
    setHtmlIfChanged(artistChoices, html);
    bindArtistChoiceContainer(artistChoices);
  }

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
    if (selectButton) {
      selectButton.style.display = '';
      selectButton.disabled = false;
    }
    if (globalFavButton) {
      globalFavButton.style.display = '';
      globalFavButton.disabled = false;
    }
    // The page header already reads 「画廊」; drop the duplicate eyebrow here.
    $('#libraryEmptyKicker').hidden = true;
    $('#libraryEmptyTitle').textContent = '选择一位画师开始浏览';
    $('#libraryEmptyText').textContent = t('已有 {count} 位画师。从顶部搜索并选择画师，即可查看其角色、文件夹与媒体作品。', {count: state.artists.length});
    $('#libraryEmptyMeta').textContent = '支持全名、拼音与部分名搜索，也可全局查找角色或文件名。';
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
    $('#libraryEmptyKicker').hidden = false;
    $('#libraryEmptyKicker').textContent = '正在扫描';
    $('#libraryEmptyTitle').textContent = '正在整理画廊';
    $('#libraryEmptyText').textContent = scanState.current_path || '正在扫描媒体目录，已发现的画师将陆续呈现。';
    $('#libraryEmptyMeta').textContent = scanState.total_estimate > 0
      ? `${scanState.scanned_count || 0} / ${scanState.total_estimate}`
      : '顶部导航栏会实时显示当前扫描进度。';
    return;
  }

  // A failed artist load must not read as an empty gallery that invites a
  // full scan; say the load failed instead.
  if (state.artistsLoadError) {
    $('#libraryEmptyKicker').hidden = true;
    $('#libraryEmptyTitle').textContent = '画师列表加载失败';
    $('#libraryEmptyText').textContent = '请刷新页面重试。';
    $('#libraryEmptyMeta').textContent = '';
    return;
  }

  if (scanState.status === 'idle' && scanState.phase === 'complete') {
    $('#libraryEmptyKicker').hidden = false;
    $('#libraryEmptyKicker').textContent = '扫描完成';
    $('#libraryEmptyTitle').textContent = '没有发现媒体文件';
    $('#libraryEmptyText').textContent = '未在当前媒体目录中检测到受支持的图片、视频或压缩包。';
    $('#libraryEmptyMeta').textContent = '可重新发起扫描，或前往系统设置检查媒体目录授权。';
    return;
  }

  $('#libraryEmptyKicker').hidden = true;
  $('#libraryEmptyTitle').textContent = '画廊还是空的';
  $('#libraryEmptyText').textContent = '点击下方按钮扫描全库，媒体文件整理进画廊后即可在此处浏览。';
  $('#libraryEmptyMeta').textContent = '扫描将在后台自动运行，顶部会实时显示扫描进度。';
}

export function syncFilterDrawer() {
  document.body.classList.toggle('filter-drawer-open', state.filterDrawerOpen);
  const backdrop = $('#filterBackdrop');
  if (backdrop) backdrop.hidden = !state.filterDrawerOpen;
  const btn = $('#mobileFilterBtn');
  if (btn) btn.setAttribute('aria-expanded', state.filterDrawerOpen ? 'true' : 'false');
  const sidebar = $('#filterSidebar');
  if (sidebar) {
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
}

export function openFilterDrawer() {
  state.filterDrawerOpen = true;
  state._filterFocusReturn = document.activeElement;
  syncFilterDrawer();
  const closeBtn = $('#filterDrawerClose');
  if (closeBtn) closeBtn.focus();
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
    const btn = $('#mobileFilterBtn');
    if (btn) btn.focus();
  }
}

export function closeFilterDrawerIfMobile() {
  if (isMobileViewport()) closeFilterDrawer();
}

// Seeded on first use so the first resize that crosses the breakpoint already
// compares against the viewport the page was rendered in. Lazy (not at module
// load) because non-browser importers evaluate this module without a window.
let lastMobileViewport = null;

export function onViewportLayoutChange() {
  const mobile = isMobileViewport();
  // Leaving mobile must clear inert left by a closed drawer.
  if (!mobile && state.filterDrawerOpen) {
    state.filterDrawerOpen = false;
    state._filterFocusReturn = null;
  }
  syncFilterDrawer();
  syncSidebarCollapse();
  if (!mobile) {
    closeMobileHeaderTools();
  }
  // Crossing the mobile breakpoint swaps the browse layout engine (justified
  // rows vs the fixed mobile CSS grid), which a resize relayout alone cannot
  // do — it only re-partitions an already-justified grid. Re-render once per
  // crossing so the grid never keeps the wrong engine.
  if (lastMobileViewport !== null && lastMobileViewport !== mobile) {
    renderGrid();
  }
  lastMobileViewport = mobile;
}

export function validSearchScope(scope) {
  return ['auto', 'artist', 'folder', 'global'].includes(scope) ? scope : 'auto';
}

export function effectiveSearchScope() {
  const scope = validSearchScope(state.searchScope);
  if (scope !== 'auto') return scope;
  if (state.activeFolder) return 'folder';
  if (state.currentArtist) return 'artist';
  return 'global';
}

function normalizeSearchScope() {
  state.searchScope = validSearchScope(state.searchScope);
  if (state.searchScope === 'artist' && !state.currentArtist) state.searchScope = 'auto';
  if (state.searchScope === 'folder' && !state.activeFolder) state.searchScope = 'auto';
}

function searchOptionsLabel() {
  const scope = validSearchScope(state.searchScope);
  const tagsOnly = state.searchTarget === 'tags';
  if (scope === 'auto') return tagsOnly ? t('仅角色') : t('范围');
  if (scope === 'artist') return tagsOnly ? `${t('画师')}/${t('角色')}` : t('画师');
  if (scope === 'folder') return tagsOnly ? `${t('文件夹')}/${t('角色')}` : t('文件夹');
  if (scope === 'global') return tagsOnly ? `${t('全局')}/${t('角色')}` : t('全局');
  return t('范围');
}

// S6: the clear affordance exists only while a query is present. Typed input
// calls this directly; every programmatic search reset funnels through
// syncSearchOptionsControl, so one hook here keeps the button in sync.
export function syncClearSearch() {
  const btn = $('#clearSearchBtn');
  if (!btn) return;
  const input = $('#searchInput');
  const hasQuery = Boolean((input && input.value) || state.search);
  btn.hidden = !hasQuery;
  const control = $('#searchControl');
  if (control) {
    control.classList.toggle('has-value', hasQuery);
  }
}

export function syncSearchOptionsControl() {
  normalizeSearchScope();
  syncClearSearch();
  const input = $('#searchInput');
  if (input) input.placeholder = state.searchTarget === 'tags' ? '搜索角色' : '搜索角色或文件名';

  const btn = $('#searchOptionsBtn');
  if (btn) {
    const labelText = searchOptionsLabel();
    const labelSpan = typeof btn.querySelector === 'function'
      ? btn.querySelector('span:not(.btn-glyph)')
      : null;
    if (labelSpan) labelSpan.textContent = labelText;
    else btn.textContent = labelText;
    btn.classList.toggle('active', state.searchScope !== 'auto' || state.searchTarget === 'tags');
    btn.setAttribute('aria-expanded', state.searchOptionsOpen ? 'true' : 'false');
  }

  const menu = $('#searchOptionsMenu');
  if (menu) menu.hidden = !state.searchOptionsOpen;

  $$('#searchOptionsMenu [data-search-scope]').forEach(scopeBtn => {
    const scope = scopeBtn.dataset.searchScope;
    const unavailable = (scope === 'artist' && !state.currentArtist) || (scope === 'folder' && !state.activeFolder);
    const active = state.searchScope === scope;
    scopeBtn.classList.toggle('active', active);
    scopeBtn.setAttribute('aria-pressed', active ? 'true' : 'false');
    scopeBtn.disabled = unavailable;
  });

  const tagsOnly = $('#tagsOnlyToggle');
  if (tagsOnly) tagsOnly.checked = state.searchTarget === 'tags';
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
  state.searchOptionsOpen ? closeSearchOptions() : openSearchOptions();
}

export function setSearchScope(scope) {
  state.searchScope = validSearchScope(scope);
  syncSearchOptionsControl();
}

export function setSearchTarget(target) {
  state.searchTarget = target === 'tags' ? 'tags' : 'all';
  syncSearchOptionsControl();
}

export function syncMobileHeaderTools() {
  const header = $('#appHeader');
  if (!header) return;
  header.classList.toggle('mobile-tools-open', state.mobileHeaderToolsOpen);
  header.classList.toggle('mobile-tools-collapsed', !state.mobileHeaderToolsOpen);
  const btn = $('#mobileHeaderToggle');
  if (btn) {
    btn.setAttribute('aria-expanded', state.mobileHeaderToolsOpen ? 'true' : 'false');
    btn.setAttribute('aria-label', state.mobileHeaderToolsOpen ? '收起搜索和扫描' : '展开搜索和扫描');
    btn.setAttribute('title', state.mobileHeaderToolsOpen ? '收起搜索和扫描' : '展开搜索和扫描');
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
  requestAnimationFrame(() => {
    restoreGridScrollAnchor(gridScrollAnchor);
  });
}

export function toggleMobileHeaderTools() {
  setMobileHeaderToolsOpen(!state.mobileHeaderToolsOpen);
}

export function closeMobileHeaderTools() {
  setMobileHeaderToolsOpen(false);
}

export function closeMobileHeaderToolsIfMobile() {
  if (!isMobileViewport()) return;
  closeMobileHeaderTools();
}

function sidebarViewportMaxWidth() {
  return Math.max(SIDEBAR_WIDTH_MIN, Math.min(SIDEBAR_WIDTH_MAX, Math.floor(window.innerWidth * 0.45)));
}

function normalizeSidebarWidth(width) {
  const parsed = Number(width);
  if (!Number.isFinite(parsed)) return SIDEBAR_WIDTH_DEFAULT;
  return Math.max(SIDEBAR_WIDTH_MIN, Math.min(SIDEBAR_WIDTH_MAX, Math.round(parsed)));
}

export function setSidebarWidth(width, persist = false) {
  const desired = normalizeSidebarWidth(width);
  state.sidebarWidth = desired;
  const applied = Math.min(desired, sidebarViewportMaxWidth());
  document.documentElement.style.setProperty('--sidebar-width', `${applied}px`);
  if (persist) {
    try { localStorage.setItem(SIDEBAR_WIDTH_STORAGE_KEY, String(desired)); } catch (e) {}
  }
}

export function loadSidebarWidth() {
  let saved = null;
  try { saved = localStorage.getItem(SIDEBAR_WIDTH_STORAGE_KEY); } catch (e) {}
  setSidebarWidth(saved || SIDEBAR_WIDTH_DEFAULT, false);
}

function normalizeSidebarTagRatio(ratio) {
  const parsed = Number(ratio);
  if (!Number.isFinite(parsed)) return SIDEBAR_TAG_RATIO_DEFAULT;
  return Math.max(SIDEBAR_TAG_RATIO_MIN, Math.min(SIDEBAR_TAG_RATIO_MAX, Math.round(parsed)));
}

export function setSidebarTagRatio(ratio, persist = false) {
  const desired = normalizeSidebarTagRatio(ratio);
  state.sidebarTagRatio = desired;
  document.documentElement.style.setProperty('--sidebar-tag-ratio', String(desired));
  const divider = $('#sidebarTagDivider');
  if (divider) {
    divider.setAttribute('aria-valuenow', String(desired));
    divider.setAttribute('aria-valuetext', `${t('角色')} ${desired}%`);
  }
  if (persist) {
    try { localStorage.setItem(SIDEBAR_TAG_RATIO_STORAGE_KEY, String(desired)); } catch (e) {}
  }
}

export function loadSidebarTagRatio() {
  let saved = null;
  try { saved = localStorage.getItem(SIDEBAR_TAG_RATIO_STORAGE_KEY); } catch (e) {}
  setSidebarTagRatio(saved || SIDEBAR_TAG_RATIO_DEFAULT, false);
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
    // The duplicate block used to live outside the shared storage key; its
    // historical UI default is closed, so a missing key must stay collapsed.
    duplicates: parsed.duplicates === undefined ? true : Boolean(parsed.duplicates),
  };
}

export function setSidebarCollapsed(section, collapsed, persist = false) {
  if (!Object.prototype.hasOwnProperty.call(state.sidebarCollapsed, section)) return;
  state.sidebarCollapsed = {...state.sidebarCollapsed, [section]: Boolean(collapsed)};
  syncSidebarCollapse();
  if (persist) {
    try { localStorage.setItem(SIDEBAR_COLLAPSED_STORAGE_KEY, JSON.stringify(state.sidebarCollapsed)); } catch (e) {}
  }
}

export function loadSidebarCollapsed() {
  let saved = null;
  try { saved = localStorage.getItem(SIDEBAR_COLLAPSED_STORAGE_KEY); } catch (e) {}
  state.sidebarCollapsed = normalizeSidebarCollapsed(saved);
  syncSidebarCollapse();
}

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
      // Synchronize every toggle for the section: the title toggle and the
      // independent chevron toggle share one stored value, one aria-controls
      // target, and one aria-expanded state. The chevron label flips between
      // expand and collapse for assistive technology.
      section.querySelectorAll('[data-sidebar-section-toggle], [data-sidebar-chevron-toggle]').forEach(toggle => {
        toggle.setAttribute('aria-expanded', isCollapsed ? 'false' : 'true');
        if (toggle.dataset.sidebarChevronToggle !== undefined) {
          const labelKey = isCollapsed
            ? (key === 'duplicates' ? '展开重复文件夹' : key === 'filters' ? '展开排序与日期' : key === 'tags' ? '展开角色' : '展开文件夹')
            : (key === 'duplicates' ? '折叠重复文件夹' : key === 'filters' ? '折叠排序与日期' : key === 'tags' ? '折叠角色' : '折叠文件夹');
          toggle.setAttribute('aria-label', t(labelKey));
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
  $$('[data-sidebar-section-toggle]').forEach(toggle => {
    toggle.addEventListener('click', () => {
      const section = toggle.dataset.sidebarSectionToggle;
      setSidebarCollapsed(section, !state.sidebarCollapsed[section], true);
    });
  });
  $$('[data-sidebar-chevron-toggle]').forEach(toggle => {
    toggle.addEventListener('click', () => {
      const section = toggle.dataset.sidebarChevronToggle;
      setSidebarCollapsed(section, !state.sidebarCollapsed[section], true);
    });
  });
}

export function bindSidebarTagResize() {
  const handle = $('#sidebarTagDivider');
  if (!handle) return;

  let ratioRaf = 0;
  let pendingClientY = 0;
  const stopResize = e => {
    if (ratioRaf) {
      cancelAnimationFrame(ratioRaf);
      ratioRaf = 0;
    }
    document.body.classList.remove('sidebar-tag-resizing');
    window.removeEventListener('pointermove', resizeSidebarTagRatio);
    window.removeEventListener('pointerup', stopResize);
    window.removeEventListener('pointercancel', stopResize);
    if (e && e.pointerId != null && handle.releasePointerCapture) {
      try { handle.releasePointerCapture(e.pointerId); } catch (err) {}
    }
    setSidebarTagRatio(state.sidebarTagRatio, true);
  };

  const applyPendingTagRatio = () => {
    ratioRaf = 0;
    const tag = $('#tagSection');
    const folder = $('#folderSection');
    if (!tag || !folder) return;
    const tagRect = tag.getBoundingClientRect();
    const folderRect = folder.getBoundingClientRect();
    const dividerHeight = handle.getBoundingClientRect().height;
    const usableHeight = Math.max(1, folderRect.bottom - tagRect.top - dividerHeight);
    const ratio = (pendingClientY - tagRect.top - dividerHeight / 2) / usableHeight * 100;
    setSidebarTagRatio(ratio, false);
  };

  const resizeSidebarTagRatio = e => {
    pendingClientY = e.clientY;
    if (!ratioRaf) {
      ratioRaf = requestAnimationFrame(applyPendingTagRatio);
    }
  };

  handle.addEventListener('pointerdown', e => {
    if (isMobileViewport() || state.sidebarCollapsed.tags || state.sidebarCollapsed.folders) return;
    e.preventDefault();
    document.body.classList.add('sidebar-tag-resizing');
    if (handle.setPointerCapture) handle.setPointerCapture(e.pointerId);
    window.addEventListener('pointermove', resizeSidebarTagRatio);
    window.addEventListener('pointerup', stopResize);
    window.addEventListener('pointercancel', stopResize);
  });

  handle.addEventListener('keydown', e => {
    if (isMobileViewport() || state.sidebarCollapsed.tags || state.sidebarCollapsed.folders) return;
    let next = state.sidebarTagRatio || SIDEBAR_TAG_RATIO_DEFAULT;
    if (e.key === 'ArrowUp') next -= SIDEBAR_TAG_RATIO_STEP;
    else if (e.key === 'ArrowDown') next += SIDEBAR_TAG_RATIO_STEP;
    else if (e.key === 'Home') next = SIDEBAR_TAG_RATIO_MIN;
    else if (e.key === 'End') next = SIDEBAR_TAG_RATIO_MAX;
    else return;
    e.preventDefault();
    setSidebarTagRatio(next, true);
  });
}

export function bindSidebarResize() {
  const handle = $('#sidebarResizer');
  if (!handle) return;
  let startX = 0;
  let startWidth = SIDEBAR_WIDTH_DEFAULT;
  let widthRaf = 0;
  let pendingWidth = SIDEBAR_WIDTH_DEFAULT;

  const stopResize = e => {
    if (widthRaf) {
      cancelAnimationFrame(widthRaf);
      widthRaf = 0;
    }
    document.body.classList.remove('sidebar-resizing');
    window.removeEventListener('pointermove', resizeSidebar);
    window.removeEventListener('pointerup', stopResize);
    window.removeEventListener('pointercancel', stopResize);
    if (e && e.pointerId != null && handle.releasePointerCapture) {
      try { handle.releasePointerCapture(e.pointerId); } catch (err) {}
    }
    setSidebarWidth(state.sidebarWidth, true);
  };

  const applyPendingSidebarWidth = () => {
    widthRaf = 0;
    setSidebarWidth(pendingWidth, false);
  };

  const resizeSidebar = e => {
    pendingWidth = startWidth + e.clientX - startX;
    if (!widthRaf) {
      widthRaf = requestAnimationFrame(applyPendingSidebarWidth);
    }
  };

  handle.addEventListener('pointerdown', e => {
    if (isMobileViewport()) return;
    e.preventDefault();
    startX = e.clientX;
    startWidth = state.sidebarWidth || SIDEBAR_WIDTH_DEFAULT;
    document.body.classList.add('sidebar-resizing');
    if (handle.setPointerCapture) handle.setPointerCapture(e.pointerId);
    window.addEventListener('pointermove', resizeSidebar);
    window.addEventListener('pointerup', stopResize);
    window.addEventListener('pointercancel', stopResize);
  });

  handle.addEventListener('keydown', e => {
    if (isMobileViewport()) return;
    let next = state.sidebarWidth || SIDEBAR_WIDTH_DEFAULT;
    if (e.key === 'ArrowLeft') next -= 20;
    else if (e.key === 'ArrowRight') next += 20;
    else if (e.key === 'Home') next = SIDEBAR_WIDTH_DEFAULT;
    else if (e.key === 'End') next = SIDEBAR_WIDTH_MAX;
    else return;
    e.preventDefault();
    setSidebarWidth(next, true);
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
    const active = Number(btn.dataset.mobileColumns) === state.mobileColumns;
    btn.classList.toggle('active', active);
    btn.setAttribute('aria-pressed', active ? 'true' : 'false');
  });
  if (persist) {
    try { localStorage.setItem(MOBILE_COLUMNS_STORAGE_KEY, String(state.mobileColumns)); } catch (e) {}
  }
}

export function loadMobileColumns() {
  let saved = null;
  try { saved = localStorage.getItem(MOBILE_COLUMNS_STORAGE_KEY); } catch (e) {}
  setMobileColumns(saved || MOBILE_COLUMNS_DEFAULT, false);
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
    const active = btn.dataset.cardRatio === state.cardRatio;
    btn.classList.toggle('active', active);
    btn.setAttribute('aria-pressed', active ? 'true' : 'false');
  });
  if (persist) {
    try { localStorage.setItem(CARD_RATIO_STORAGE_KEY, String(state.cardRatio)); } catch (e) {}
  }
}

export function loadCardRatio() {
  let saved = null;
  try { saved = localStorage.getItem(CARD_RATIO_STORAGE_KEY); } catch (e) {}
  setCardRatio(saved || CARD_RATIO_DEFAULT, false);
}

export function bindMobileColumnToggle() {
  $$('#mobileColumnToggle [data-mobile-columns]').forEach(btn => {
    btn.addEventListener('click', () => {
      setMobileColumns(btn.dataset.mobileColumns, true);
      // The toggle must take effect immediately: renderGrid re-partitions the
      // browse grid through the normal reconcile path, reusing loaded
      // thumbnails and never re-requesting the item list.
      renderGrid();
      logUiAction('mobile_column_change', collectUiLogContext({
        columns: state.mobileColumns,
      }));
    });
  });
}

function renderDuplicatePathHtml(rawPath) {
  const norm = String(rawPath || '').replace(/\\/g, '/');
  const lastSlash = norm.lastIndexOf('/');
  if (lastSlash === -1) {
    return `<span class="duplicate-path-leaf">${escHtml(norm)}</span>`;
  }
  const dir = norm.slice(0, lastSlash + 1);
  const name = norm.slice(lastSlash + 1);
  return `<span class="duplicate-path-dir">${escHtml(dir)}</span><span class="duplicate-path-leaf">${escHtml(name)}</span>`;
}

export function syncActiveDuplicatePath() {
  const currentId = state.currentArtist ? String(state.currentArtist.id) : null;
  const list = $('#duplicateList');
  if (!list) return;
  const buttons = typeof list.querySelectorAll === 'function' ? list.querySelectorAll('.duplicate-path') : [];
  for (const btn of buttons) {
    const active = currentId && btn.dataset && btn.dataset.artistId === currentId;
    if (btn.classList && typeof btn.classList.toggle === 'function') {
      btn.classList.toggle('active', Boolean(active));
    }
    if (typeof btn.setAttribute === 'function') {
      btn.setAttribute('aria-current', active ? 'true' : 'false');
    }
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

  // A fresh page load restores the stored collapse preference: hydration with
  // existing groups shows the section but leaves `sidebarCollapsed`,
  // `aria-expanded`, `hidden`, and local storage exactly as restored. Only a
  // runtime transition from zero groups to the first groups reveals the
  // section once, and that is the only render that may write persisted state.
  const appeared = duplicateSectionLifecycle === 'empty' && section.style.display === 'none';
  duplicateSectionLifecycle = 'present';
  section.style.display = '';
  if (appeared) setSidebarCollapsed('duplicates', false, true);
  $('#duplicateCount').textContent = t('{count}组', {count: groups.length});
  const currentArtistId = state.currentArtist ? String(state.currentArtist.id) : null;
  $('#duplicateList').innerHTML = groups.map(group => `
    <div class="duplicate-group">
      <div class="duplicate-name">
        <div class="duplicate-name-label">
          <svg class="duplicate-name-icon" viewBox="0 0 16 16" width="13" height="13" fill="currentColor" aria-hidden="true">
            <path d="M2 3a1 1 0 0 1 1-1h3.586a1 1 0 0 1 .707.293l1.414A1 1 0 0 0 9.414 4H13a1 1 0 0 1 1 1v7a1 1 0 0 1-1 1H3a1 1 0 0 1-1-1V3z"/>
          </svg>
          <span class="duplicate-name-text" data-i18n-skip title="${escHtml(group.name)}">${escHtml(group.name)}</span>
        </div>
        <span class="duplicate-badge" title="${escHtml(t('{count}处', {count: group.count}))}">${escHtml(t('{count}处', {count: group.count}))}</span>
      </div>
      <div class="duplicate-paths">
        ${group.paths.map(path => {
          const displayPath = path.display_path || path.path;
          const isActive = currentArtistId && String(path.id) === currentArtistId;
          const activeClass = isActive ? ' active' : '';
          return `
            <button class="duplicate-path${activeClass}" type="button" data-artist-id="${path.id}" title="${escHtml(path.path)}" aria-current="${isActive ? 'true' : 'false'}">
              <span class="duplicate-path-icon" aria-hidden="true">
                <svg viewBox="0 0 16 16" width="12" height="12" fill="currentColor">
                  <path d="M.54 3.87.5 3a2 2 0 0 1 2-2h3.672a2 2 0 0 1 1.414.586l.828.828A2 2 0 0 0 9.828 3h3.982a2 2 0 0 1 1.992 2.181l-.637 7A2 2 0 0 1 13.174 14H2.826a2 2 0 0 1-1.991-1.819l-.637-7a1.99 1.99 0 0 1 .342-1.31z"/>
                </svg>
              </span>
              <span class="duplicate-path-route" title="${escHtml(displayPath)}">${renderDuplicatePathHtml(displayPath)}</span>
              <strong>${path.item_count || 0}</strong>
            </button>
          `;
        }).join('')}
      </div>
    </div>
  `).join('');

  bindDuplicateListActions($('#duplicateList'));
  syncActiveDuplicatePath();
}

// Duplicate paths jump to the artist and close the mobile drawer; one
// delegated listener on the list covers every render.
function bindDuplicateListActions(container) {
  if (!container || container.dataset.duplicateBound === '1') return;
  container.dataset.duplicateBound = '1';
  container.addEventListener('click', e => {
    const btn = e.target instanceof Element ? e.target.closest('.duplicate-path') : null;
    if (!btn || !container.contains(btn)) return;
    selectArtist(btn.dataset.artistId);
    closeFilterDrawerIfMobile();
  });
}

let tagFilterQuery = '';

function bindTagSearchInput() {
  const tagSearchInput = $('#tagSearchInput');
  if (!tagSearchInput || tagSearchInput.dataset.bound) return;
  tagSearchInput.dataset.bound = '1';
  tagFilterQuery = (tagSearchInput.value || '').trim();
  let composing = false;
  const syncTagFilter = () => {
    const next = (tagSearchInput.value || '').trim();
    if (next === tagFilterQuery) return;
    tagFilterQuery = next;
    renderSidebar();
    const listEl = $('#sidebarList');
    if (listEl) listEl.scrollTop = 0;
  };
  tagSearchInput.addEventListener('compositionstart', () => {
    composing = true;
  });
  tagSearchInput.addEventListener('compositionend', () => {
    composing = false;
    syncTagFilter();
  });
  tagSearchInput.addEventListener('input', syncTagFilter);
  tagSearchInput.addEventListener('search', syncTagFilter);
  tagSearchInput.addEventListener('change', syncTagFilter);
  tagSearchInput.addEventListener('keydown', e => {
    if (e.key === 'Escape' && (tagSearchInput.value || tagFilterQuery)) {
      e.preventDefault();
      e.stopPropagation();
      tagSearchInput.value = '';
      tagFilterQuery = '';
      renderSidebar();
      const listEl = $('#sidebarList');
      if (listEl) listEl.scrollTop = 0;
      return;
    }
    if (e.key === 'Enter' && !e.isComposing && e.keyCode !== 229 && !composing) {
      syncTagFilter();
      if (!tagFilterQuery) return;
      const listEl = $('#sidebarList');
      const firstMatch = listEl && typeof listEl.querySelector === 'function'
        ? listEl.querySelector('.sidebar-item:not(.sidebar-item-untagged)')
        : null;
      if (firstMatch && firstMatch.dataset?.role) {
        e.preventDefault();
        selectBrowseRole(firstMatch.dataset.role);
      }
    }
  });
}

function syncTagFilterResetControl() {
  if (!$('#tagFilterReset')) return;
  $('#tagFilterReset').disabled = !state.globalTagName && (!state.activeRole || (String(state.activeRole).startsWith('__') && state.activeRole !== BROWSE_KINDS.untagged));
}

export function renderSidebar() {
  syncActiveDuplicatePath();
  syncUndatedFilterControl();
  syncTagFilterResetControl();
  const tagCrossArtistBtn = $('#tagCrossArtistBtn');
  const tagSearchBar = $('#tagSearchBar');
  bindTagSearchInput();
  const s = state.stats;
  if (!s) {
    if (tagCrossArtistBtn) {
      tagCrossArtistBtn.hidden = true;
      tagCrossArtistBtn.dataset.tagName = '';
    }
    if (state.globalTagName) {
      $('#sidebarList').innerHTML = `<div class="sidebar-item active" data-role="" role="button" tabindex="0"><span data-i18n-skip>${escHtml(state.globalTagName)}</span><span class="count">${escHtml(t('跨画师'))}</span></div>`;
      bindSidebarEvents();
    } else {
      $('#sidebarList').replaceChildren();
    }
    if (tagSearchBar) tagSearchBar.hidden = true;
    return;
  }
  const tags = Array.isArray(s.tags) ? s.tags : [];
  if (tagCrossArtistBtn) {
    const activeTag = state.activeRole && !String(state.activeRole).startsWith('__')
      ? tags.find(row => String(row.id) === String(state.activeRole))
      : null;
    if (activeTag && activeTag.name) {
      tagCrossArtistBtn.hidden = false;
      tagCrossArtistBtn.dataset.tagName = activeTag.name;
    } else {
      tagCrossArtistBtn.hidden = true;
      tagCrossArtistBtn.dataset.tagName = '';
    }
  }
  if (tagSearchBar) {
    tagSearchBar.hidden = tags.length <= 6 && !tagFilterQuery;
  }
  const parts = [];
  const untaggedCount = Number(s.untagged || 0);
  const isUntaggedActive = state.activeRole === BROWSE_KINDS.untagged;
  const untaggedClass = isUntaggedActive ? ' active' : '';
  const untaggedEmptyClass = untaggedCount === 0 ? ' sidebar-item-empty' : '';
  parts.push(`<div class="sidebar-item sidebar-item-untagged${untaggedClass}${untaggedEmptyClass}" data-role="${BROWSE_KINDS.untagged}" role="button" tabindex="0">
    <span>未加角色</span><span class="count">${untaggedCount}</span></div>`);

  const preparedTagQuery = tagFilterQuery ? prepareSearchQuery(tagFilterQuery) : null;
  let matchedTags = 0;
  const sortedTags = sortSidebarTags(tags);
  for (let i = 0; i < sortedTags.length; i += 1) {
    const r = sortedTags[i];
    if (preparedTagQuery && !preparedSearchMatches(preparedTagQuery, r.name, r.search_text)) continue;
    matchedTags += 1;
    const active = state.activeRole === String(r.id) ? ' active' : '';
    parts.push(`<div class="sidebar-item${active}" data-role="${r.id}" data-i18n-skip-subtree role="button" tabindex="0">
      <span data-i18n-skip>${escHtml(r.name)}</span><span class="count">${r.count}</span></div>`);
  }
  if (tagFilterQuery && matchedTags === 0) {
    parts.push('<div class="sidebar-list-empty sidebar-empty-state">没有角色</div>');
  }
  $('#sidebarList').innerHTML = parts.length ? parts.join('') : '<div class="sidebar-list-empty sidebar-empty-state">没有角色</div>';

  bindSidebarEvents();
}

let sortedTagsMemo = {source: null, mode: '', len: -1, result: null};

export function sortSidebarTags(tags) {
  const tagSortEl = $('#tagSort');
  const mode = tagSortEl ? tagSortEl.value : getSavedTagSort();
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
    sorted.sort((a, b) => (b.count || 0) - (a.count || 0) || mergeTagsByNameCollator.compare(a.name || '', b.name || ''));
  }
  sortedTagsMemo = {source: tags, mode, len: tags.length, result: sorted};
  return sorted;
}

export function renderMediaFilter() {
  const select = $('#mediaFilter');
  const extractArtistArchivesBtn = $('#extractArtistArchivesBtn');
  const s = state.currentArtist ? state.stats : null;
  if (!s) {
    select.innerHTML = '<option value="">全部媒体</option>';
    select.disabled = true;
    if (extractArtistArchivesBtn) extractArtistArchivesBtn.style.display = 'none';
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
  select.innerHTML = filters.map(([value, template, count]) =>
    `<option value="${value}">${t(template, {count})}</option>`
  ).join('');
  select.value = active;
  select.disabled = false;

  if (extractArtistArchivesBtn) {
    const archiveCount = Number(s.extractable_archives ?? s.archives ?? 0);
    if (archiveCount > 0) {
      extractArtistArchivesBtn.style.display = '';
      extractArtistArchivesBtn.textContent = t('解压全部压缩包 ({count})', {count: archiveCount});
      extractArtistArchivesBtn.title = t('批量解压当前画师名下的全部压缩包 ({count})', {count: archiveCount});
    } else {
      extractArtistArchivesBtn.style.display = 'none';
    }
  }
}

const collapsedFolderPaths = new Set();
let folderFilterQuery = '';

const folderTreeCountCache = new WeakMap();

function countFolderNodes(node) {
  if (!node || typeof node !== 'object' || Array.isArray(node)) return 0;
  if (folderTreeCountCache.has(node)) return folderTreeCountCache.get(node);
  const children = Array.isArray(node.children) ? node.children : [];
  let total = node.path ? 1 : 0;
  for (let i = 0; i < children.length; i += 1) {
    total += countFolderNodes(children[i]);
  }
  folderTreeCountCache.set(node, total);
  return total;
}

let folderFilterMatchCacheQuery = '';
let folderFilterMatchCachePrepared = null;
let folderFilterMatchCache = new WeakMap();

function folderNodeMatchInfo(node, query) {
  if (!query) return {selfMatched: false, matched: true};
  if (!node || typeof node !== 'object' || Array.isArray(node)) {
    return {selfMatched: false, matched: false};
  }
  if (query !== folderFilterMatchCacheQuery) {
    folderFilterMatchCacheQuery = query;
    folderFilterMatchCachePrepared = prepareSearchQuery(query);
    folderFilterMatchCache = new WeakMap();
  }
  const cached = folderFilterMatchCache.get(node);
  if (cached) return cached;
  const prepared = folderFilterMatchCachePrepared;
  const selfMatched = node.search_text
    ? preparedSearchMatches(prepared, node.name, node.path, node.search_text)
    : preparedSearchMatches(prepared, node.name, node.path);
  let matched = selfMatched;
  if (!matched && Array.isArray(node.children)) {
    for (let i = 0; i < node.children.length; i += 1) {
      if (folderNodeMatchInfo(node.children[i], query).matched) {
        matched = true;
        break;
      }
    }
  }
  const info = {selfMatched, matched};
  folderFilterMatchCache.set(node, info);
  return info;
}

function folderNodeMatchesFilter(node, query) {
  if (!query) return true;
  const selfMatched = node.search_text
    ? searchableTextMatches(query, node.name, node.path, node.search_text)
    : searchableTextMatches(query, node.name, node.path);
  if (selfMatched) return true;
  return (node.children || []).some(child => folderNodeMatchesFilter(child, query));
}

function bindFolderSearchInput() {
  const searchInput = $('#folderSearchInput');
  if (!searchInput || searchInput.dataset.bound) return;
  searchInput.dataset.bound = '1';
  folderFilterQuery = (searchInput.value || '').trim();
  let composing = false;
  const syncFolderFilter = e => {
    if (composing || e?.isComposing) return;
    const next = (searchInput.value || '').trim();
    if (next === folderFilterQuery) return;
    folderFilterQuery = next;
    renderFolderTree();
    const treeEl = $('#folderTree');
    if (treeEl) treeEl.scrollTop = 0;
  };
  searchInput.addEventListener('compositionstart', () => {
    composing = true;
  });
  searchInput.addEventListener('compositionend', () => {
    composing = false;
    syncFolderFilter();
  });
  searchInput.addEventListener('input', syncFolderFilter);
  searchInput.addEventListener('search', syncFolderFilter);
  searchInput.addEventListener('change', syncFolderFilter);
  searchInput.addEventListener('keydown', e => {
    if (e.key === 'Escape' && (searchInput.value || folderFilterQuery)) {
      e.preventDefault();
      e.stopPropagation();
      searchInput.value = '';
      folderFilterQuery = '';
      renderFolderTree();
      const treeEl = $('#folderTree');
      if (treeEl) treeEl.scrollTop = 0;
      return;
    }
    if (e.key === 'Enter' && !e.isComposing && e.keyCode !== 229 && !composing) {
      syncFolderFilter();
      if (!folderFilterQuery) return;
      const treeEl = $('#folderTree');
      const firstMatch = treeEl && typeof treeEl.querySelector === 'function'
        ? treeEl.querySelector('.folder-item:not(.folder-all)')
        : null;
      if (firstMatch && firstMatch.dataset?.folder) {
        e.preventDefault();
        selectFolder(firstMatch.dataset.folder);
      }
    }
  });
}

export function bindSidebarSearchInputs() {
  bindTagSearchInput();
  bindFolderSearchInput();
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
  if (collapsedFolderPaths.has(path)) {
    collapsedFolderPaths.delete(path);
  } else {
    collapsedFolderPaths.add(path);
  }
  renderFolderTree();
}

export function renderFolderTree() {
  const tree = state.folders;
  const searchBar = $('#folderSearchBar');
  bindFolderSearchInput();
  if (!tree || typeof tree !== 'object' || Array.isArray(tree)) {
    $('#folderTree').replaceChildren();
    if (searchBar) searchBar.hidden = true;
    return;
  }

  const totalFolders = countFolderNodes(tree);
  if (searchBar) {
    searchBar.hidden = totalFolders <= 5 && !folderFilterQuery;
  }

  const ctx = {
    toggleLabel: t('折叠或展开子目录'),
    annotateTitle: t('设置角色'),
    deleteTitle: t('移入回收站'),
    fileIcon: buttonIcon('file'),
    trashIcon: buttonIcon('trash'),
    activeFolder: state.activeFolder || '',
    query: folderFilterQuery,
  };
  const out = [];
  renderFolderNode(tree, 0, false, ctx, out);
  const rootChildren = Array.isArray(tree.children) ? tree.children : [];
  if (folderFilterQuery && rootChildren.length > 0 && !rootChildren.some(child => folderNodeMatchInfo(child, folderFilterQuery).matched)) {
    out.push(`<div class="sidebar-list-empty sidebar-empty-state">${t('未找到匹配的文件夹')}</div>`);
  }
  $('#folderTree').innerHTML = out.join('');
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
  const escapedPath = escHtml(path);
  const escapedName = escHtml(name);
  const collapseToggle = hasChildren
    ? `<button class="folder-collapse-toggle${isCollapsed ? ' is-collapsed' : ''}" type="button" data-folder-toggle="${escapedPath}" aria-expanded="${!isCollapsed}" title="${ctx.toggleLabel}" aria-label="${ctx.toggleLabel}">\u25be</button>`
    : '';
  const folderActions = path
    ? `<button class="btn btn-ghost btn-icon folder-annotate" type="button" data-folder-annotate="${escapedPath}" title="${ctx.annotateTitle}" aria-label="${t('为文件夹「{name}」设置角色', {name: escapedName})}">${ctx.fileIcon}</button>`
      + `<button class="btn btn-ghost btn-icon folder-delete" type="button" data-folder-delete="${escapedPath}" title="${ctx.deleteTitle}" aria-label="${t('将文件夹「{name}」移入回收站', {name: escapedName})}">${ctx.trashIcon}</button>`
    : '';
  const userDataAttr = path ? ' data-i18n-skip data-i18n-skip-subtree' : '';
  out.push(`<div class="folder-item${path ? '' : ' folder-all'}${active ? ' active' : ''}"${userDataAttr} data-folder="${escapedPath}" role="button" tabindex="0" title="${escHtml(path || name)}" style="--level:${level}">
    ${collapseToggle}<span class="folder-name"${path ? ' data-i18n-skip' : ''}>${escapedName}</span><span class="count">${node.item_count || 0}</span>${folderActions}
  </div>`);
  if (!isCollapsed) {
    for (let i = 0; i < children.length; i += 1) {
      renderFolderNode(children[i], level + 1, selfMatched, ctx, out);
    }
  }
}

export function selectFolder(folder) {
  state.activeFolder = folder || null;
  let expandedAncestor = false;
  if (folder) {
    const parts = String(folder).split('/').filter(Boolean);
    let prefix = '';
    for (let i = 0; i < parts.length - 1; i++) {
      prefix = prefix ? `${prefix}/${parts[i]}` : parts[i];
      if (collapsedFolderPaths.delete(prefix)) expandedAncestor = true;
    }
  }
  state.search = '';
  $('#searchInput').value = '';
  state.tagSearchResults = [];
  applySelectionChange([], {reason: 'select_folder', schedule: false});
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
      const renderedItems = folderTreeEl.querySelectorAll('.folder-item');
      if (renderedItems && renderedItems.length > 0) {
        renderedItems.forEach(item => {
          const isMatch = (item.dataset?.folder || '') === wanted;
          item.classList.toggle('active', isMatch);
          if (isMatch) activeEl = item;
        });
        patched = true;
      }
    }
    if (!patched) renderFolderTree();
  } else {
    renderFolderTree();
  }
  if (!activeEl) activeEl = $('#folderTree .folder-item.active');
  if (activeEl && typeof activeEl.scrollIntoView === 'function') {
    activeEl.scrollIntoView({block: 'nearest'});
  }
  updateDuplicateFilesButton();
  scrollToItemsTop();
  syncBrowseUrl('push');
  loadItems();
  closeFilterDrawerIfMobile();
}

function findFolderNode(node, path) {
  if (!node || typeof node !== 'object') return null;
  if (node.path === path) return node;
  const children = Array.isArray(node.children) ? node.children : [];
  for (const child of children) {
    const found = findFolderNode(child, path);
    if (found) return found;
  }
  return null;
}

// 删除文件夹：works and loose files move to the recycle bin together, so the
// confirm copy states that plainly; nothing here deletes bytes outright.
export async function deleteArtistFolder(folder) {
  const artist = state.currentArtist;
  if (!artist || !folder) return;
  const artistId = artist.id;
  const busyKey = `${artistId}:${folder}`;
  if (isActionBusy('folder-delete', busyKey)) return;
  // 删除可以跑几分钟（请求超时上限 300s）。响应落地前用户可能已切到别的
  // 画师，与 classifyFolder / archiveCurrentFolder 一样，await 之后的每个
  // 状态写入都要确认仍在同一画师上下文，否则旧画师的 stats/folders 会盖掉
  // 新画师的侧栏与文件夹树。
  const artistLoadSeqAtStart = Number(state.artistLoadSeq || 0);
  const sameArtist = () => isCurrentRequestSeq('artistLoadSeq', artistLoadSeqAtStart)
    && state.currentArtist && Number(state.currentArtist.id) === Number(artistId);
  const node = findFolderNode(state.folders, folder);
  const name = node && node.name ? node.name : folder;
  if (!confirm(t('确定将文件夹「{name}」移入回收站吗？文件夹内全部文件会一并移入回收站，可在回收站恢复。', {name}))) return;
  setActionBusy('folder-delete', busyKey, true);
  try {
    const result = await API.postJson('/api/folders/delete', {artist_id: artistId, folder}, {timeoutMs: 300000});
    const recycled = Number(result.recycled_items || 0) + Number(result.recycled_loose_files || 0);
    const failed = Number(result.failed || 0);
    if (failed > 0) {
      // Name the files that stayed: the backend leaves a file it could not delete
      // as an item in place (deleting it would take the bytes with the row still
      // active and no recycle record), so this list is what the operator has to
      // act on.
      const failedPaths = (Array.isArray(result.failed_paths) ? result.failed_paths : []).filter(Boolean);
      const shown = failedPaths.slice(0, 3).join('、');
      const more = failedPaths.length > 3 ? t('等 {count} 个', {count: failedPaths.length}) : '';
      const detail = shown ? `（${shown}${more}）` : '';
      toast(t('部分文件未能移入回收站：成功 {recycled}，失败 {failed}{detail}', {recycled, failed, detail}), 'error');
    } else {
      toast(t('文件夹已移入回收站：{count} 个文件', {count: recycled}), 'success');
    }
    if (sameArtist() && state.activeFolder && (state.activeFolder === folder || state.activeFolder.startsWith(`${folder}/`))) {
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
    toast(t('删除文件夹失败：{detail}', {detail: e.message || e}), 'error');
  } finally {
    setActionBusy('folder-delete', busyKey, false);
  }
}

export async function annotateArtistFolder(folder) {
  const artist = state.currentArtist;
  if (!artist || !folder) return;
  const tagName = prompt(t('为文件夹「{folder}」批量添加角色：', {folder}));
  if (!tagName || !tagName.trim()) return;
  const { classifyFolder } = await import('./editbar.js');
  await classifyFolder(folder, [], 'add', [tagName.trim()]);
}

function bindFolderEvents() {
  const tree = $('#folderTree');
  if (!tree || tree.dataset.folderBound === '1') return;
  tree.dataset.folderBound = '1';
  tree.addEventListener('click', e => {
    const target = e.target instanceof Element ? e.target : null;
    const toggleBtn = target ? target.closest('[data-folder-toggle]') : null;
    if (toggleBtn && tree.contains(toggleBtn)) {
      e.stopPropagation();
      toggleFolderCollapse(toggleBtn.dataset.folderToggle || '');
      return;
    }
    const annotateBtn = target ? target.closest('[data-folder-annotate]') : null;
    if (annotateBtn && tree.contains(annotateBtn)) {
      e.stopPropagation();
      annotateArtistFolder(annotateBtn.dataset.folderAnnotate || '');
      return;
    }
    const deleteBtn = target ? target.closest('[data-folder-delete]') : null;
    if (deleteBtn && tree.contains(deleteBtn)) {
      e.stopPropagation();
      deleteArtistFolder(deleteBtn.dataset.folderDelete || '');
      return;
    }
    const el = target ? target.closest('.folder-item') : null;
    if (el && tree.contains(el)) selectFolder(el.dataset.folder || '');
  });
  tree.addEventListener('keydown', e => {
    if (e.key !== 'Enter' && e.key !== ' ') return;
    const target = e.target instanceof Element ? e.target : null;
    if (!target) return;
    // A focused action button keeps its native Enter/Space click; the row's
    // scope-selection handler must not also fire on those keys.
    if (target.closest('[data-folder-delete]') || target.closest('[data-folder-annotate]') || target.closest('[data-folder-toggle]')) return;
    const el = target.closest('.folder-item');
    if (!el || !tree.contains(el)) return;
    e.preventDefault();
    selectFolder(el.dataset.folder || '');
  });
  tree.addEventListener('dragover', e => {
    if (state.selectedIds.size === 0) return;
    const el = e.target instanceof Element ? e.target.closest('.folder-item') : null;
    if (!el || !el.dataset.folder) return;
    e.preventDefault();
    el.classList.add('drag-over');
  });
  tree.addEventListener('dragleave', e => {
    const el = e.target instanceof Element ? e.target.closest('.folder-item') : null;
    if (el) el.classList.remove('drag-over');
  });
  tree.addEventListener('drop', e => {
    if (state.selectedIds.size === 0) return;
    const el = e.target instanceof Element ? e.target.closest('.folder-item') : null;
    if (!el) return;
    e.preventDefault();
    el.classList.remove('drag-over');
    const folder = el.dataset.folder || '';
    if (folder && folder !== state.activeFolder) {
      executeBundleSelectedItems(folder);
    }
  });
}

function bindSidebarEvents() {
  const list = $('#sidebarList');
  if (!list || list.dataset.sidebarBound === '1') return;
  list.dataset.sidebarBound = '1';
  list.addEventListener('click', e => {
    const el = e.target instanceof Element ? e.target.closest('.sidebar-item') : null;
    if (el && list.contains(el)) selectBrowseRole(el.dataset.role);
  });
  list.addEventListener('keydown', e => {
    if (e.key !== 'Enter' && e.key !== ' ') return;
    const el = e.target instanceof Element ? e.target.closest('.sidebar-item') : null;
    if (!el || !list.contains(el)) return;
    e.preventDefault();
    selectBrowseRole(el.dataset.role);
  });
  list.addEventListener('dragover', e => {
    if (state.selectedIds.size === 0) return;
    const el = e.target instanceof Element ? e.target.closest('.sidebar-item') : null;
    if (!el) return;
    e.preventDefault();
    el.classList.add('drag-over');
  });
  list.addEventListener('dragleave', e => {
    const el = e.target instanceof Element ? e.target.closest('.sidebar-item') : null;
    if (el) el.classList.remove('drag-over');
  });
  list.addEventListener('drop', e => {
    if (state.selectedIds.size === 0) return;
    const el = e.target instanceof Element ? e.target.closest('.sidebar-item') : null;
    if (!el) return;
    e.preventDefault();
    el.classList.remove('drag-over');
    const role = el.dataset.role || null;
    if (state.selectedIds.size > 0 && role && !role.startsWith('__')) {
      classifyItems([...state.selectedIds], [parseInt(role)], 'add');
    }
  });
}

export function selectBrowseRole(role) {
  state.activeRole = role || null;
  let clearedGlobalTag = false;
  if (!role && state.globalTagName) {
    state.globalTagName = '';
    setArtistSearchLabel();
    clearedGlobalTag = true;
  }
  applySelectionChange([], {reason: 'select_browse_role', schedule: false});
  const listEl = $('#sidebarList');
  let patchedSidebar = false;
  if (!clearedGlobalTag && state.stats && listEl) {
    const wanted = state.activeRole ? String(state.activeRole) : '';
    if (typeof listEl.querySelector === 'function' && typeof CSS !== 'undefined' && typeof CSS.escape === 'function') {
      const target = wanted ? listEl.querySelector(`.sidebar-item[data-role="${CSS.escape(wanted)}"]`) : null;
      if (!wanted || target) {
        const prev = listEl.querySelector('.sidebar-item.active');
        if (prev && prev !== target) prev.classList.remove('active');
        if (target) target.classList.add('active');
        patchedSidebar = Boolean(prev || target || listEl.childElementCount > 0);
      }
    }
    if (!patchedSidebar && typeof listEl.querySelectorAll === 'function') {
      const renderedItems = listEl.querySelectorAll('.sidebar-item');
      if (renderedItems && renderedItems.length > 0) {
        renderedItems.forEach(item => {
          item.classList.toggle('active', Boolean(wanted) && String(item.dataset?.role || '') === wanted);
        });
        patchedSidebar = true;
      }
    }
    if (patchedSidebar) {
      syncTagFilterResetControl();
      const tagCrossArtistBtn = $('#tagCrossArtistBtn');
      if (tagCrossArtistBtn) {
        const tags = Array.isArray(state.stats?.tags) ? state.stats.tags : [];
        const activeTag = wanted && !wanted.startsWith('__')
          ? tags.find(row => String(row.id) === wanted)
          : null;
        if (activeTag && activeTag.name) {
          tagCrossArtistBtn.hidden = false;
          tagCrossArtistBtn.dataset.tagName = activeTag.name;
        } else {
          tagCrossArtistBtn.hidden = true;
          tagCrossArtistBtn.dataset.tagName = '';
        }
      }
    }
  }
  if (!patchedSidebar) {
    renderSidebar();
  }
  renderToolbar();
  scrollToItemsTop();
  syncBrowseUrl('push');
  loadItems();
  closeFilterDrawerIfMobile();
}

export function selectMediaFilter(kind) {
  const prevRole = state.activeRole;
  state.activeMedia = Object.values(MEDIA_BROWSE_KINDS).includes(kind) ? kind : null;
  if (Object.values(MEDIA_BROWSE_KINDS).includes(state.activeRole)) {
    state.activeRole = null;
  }
  applySelectionChange([], {reason: 'select_media_filter', schedule: false});
  if (state.activeRole !== prevRole) {
    renderSidebar();
  }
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
    for (const id of ['#itemDateFrom', '#itemDateTo']) {
      const el = $(id);
      if (el) el.setCustomValidity('');
    }
  }
  syncItemFilterControls();
  applySelectionChange([], {reason: 'toggle_undated', schedule: false});
  scrollToItemsTop();
  syncBrowseUrl('push');
  loadItems();
  closeFilterDrawerIfMobile();
}

export function renderToolbar() {
  renderMediaFilter();
  syncArchiveTriageToggle();
  updateDuplicateFilesButton();
}

let itemsAbortController = null;

export function abortItemsLoad() {
  if (itemsAbortController) {
    itemsAbortController.abort();
    itemsAbortController = null;
  }
  state.loadingItems = false;
  state.loadingMoreItems = false;
}

export async function loadItems(options = {}) {
  const append = Boolean(options.append);
  if (append && !state.hasMoreItems) return;
  if (append && (state.loadingItems || state.loadingMoreItems)) return;
  const seq = append ? Number(state.itemLoadSeq || 0) : nextRequestSeq('itemLoadSeq');
  const artistIdAtStart = state.currentArtist ? Number(state.currentArtist.id) : null;
  const searchScope = effectiveSearchScope();
  const globalSearch = isGlobalSearchActive();
  const folderScoped = state.activeFolder && (!state.search || searchScope === 'folder');
  const duplicateScopeActive = isDuplicateFilesScopeActive();
  if (state.duplicatesOnly && !duplicateScopeActive) {
    state.duplicatesOnly = false;
  }
  updateDuplicateFilesButton();
  syncArchiveTriageToggle();
  if (!state.currentArtist && !globalSearch) {
    state.allItems = [];
    state.itemsTotal = 0;
    state.itemsOffset = 0;
    state.hasMoreItems = false;
    if (!append) {
      if (itemsAbortController) {
        itemsAbortController.abort();
        itemsAbortController = null;
      }
      // This call claimed the load sequence number; an in-flight older load is
      // now stale and would skip its own flag reset, so release the flags here.
      state.loadingItems = false;
      state.loadingMoreItems = false;
      releaseAllImageLoads();
      releaseAllVideoPreviewLoads();
      const grid = $('#grid');
      if (grid) grid.replaceChildren();
      renderLibraryEmptyState();
    }
    return;
  }
  state.loadingItems = true;
  state.loadingMoreItems = append;
  state.itemsLoadError = false;
  if (!append) {
    if (itemsAbortController) {
      itemsAbortController.abort();
    }
    itemsAbortController = new AbortController();
    state.itemsCursor = null;
    releaseAllImageLoads();
    releaseAllVideoPreviewLoads();
    resetCharacterTagSuggestions();
  }

  const abortSignal = itemsAbortController ? itemsAbortController.signal : undefined;
  const cursorSearch = globalSearch;
  const offset = append ? state.itemsOffset : 0;
  const previousCount = append ? state.allItems.length : 0;
  const params = new URLSearchParams({limit: ITEM_PAGE_LIMIT, sort: state.itemSort});
  if (!cursorSearch) params.set('offset', offset);
  if (cursorSearch && append && state.itemsCursor) params.set('cursor', state.itemsCursor);

  if (!globalSearch) {
    const aid = state.currentArtist.id;
    params.set('artist_id', aid);

    if (state.activeRole === '__untagged__') {
      params.set('untagged', 'true');
    } else if (state.activeRole && !String(state.activeRole).startsWith('__')) {
      params.set('tag_id', state.activeRole);
    }
  } else if (state.globalTagName) {
    params.set('tags', state.globalTagName);
  }

  const activeMedia = state.activeMedia
    || (Object.values(MEDIA_BROWSE_KINDS).includes(state.activeRole) ? state.activeRole : null);
  if (activeMedia === '__archives__') {
    params.set('archive_only', 'true');
  } else if (activeMedia === '__videos__') {
    params.set('media_type', 'video');
  } else if (activeMedia === '__sources__') {
    params.set('media_type', 'source');
  } else if (activeMedia === '__favorites__') {
    params.set('favorite_only', 'true');
  }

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

  // Tag results depend on the search context, not on which page of media is
  // being shown, and an append is the same context. Re-requesting them put a
  // second, unused request into the same Promise.all as the media page, so a
  // slow or failing tag service could delay or fail an already-successful
  // "load more". Only the first page of a search (append === false) refreshes
  // the tag results.
  let tagSearchPromise = Promise.resolve({tags: []});
  if (!append && state.search && state.searchTarget === 'tags') {
    const tagParams = new URLSearchParams({search: state.search, limit: 100});
    if (!globalSearch && state.currentArtist) tagParams.set('artist_id', state.currentArtist.id);
    tagSearchPromise = API.get('/api/tags/search?' + tagParams.toString(), {signal: abortSignal});
  }

  let loadSucceeded = false;
  try {
    const [data, tagData] = await Promise.all([
      API.get('/api/items?' + params.toString(), {signal: abortSignal}),
      tagSearchPromise,
    ]);
    if (!isCurrentRequestSeq('itemLoadSeq', seq)
      || (state.currentArtist ? Number(state.currentArtist.id) : null) !== artistIdAtStart) return;
    const nextItems = Array.isArray(data.items)
      ? data.items.filter(row => row && typeof row === 'object')
      : [];
    state.allItems = append ? state.allItems.concat(nextItems) : nextItems;
    state.itemsOffset = state.allItems.length;
    state.itemsTotal = data.total != null ? Number(data.total) : state.allItems.length;
    state.itemsCursor = cursorSearch ? (data.next_cursor || null) : null;
    state.hasMoreItems = cursorSearch
      ? (data.has_more != null ? Boolean(data.has_more) : nextItems.length === ITEM_PAGE_LIMIT)
      : (data.total != null ? state.itemsOffset < Number(data.total) : nextItems.length === ITEM_PAGE_LIMIT);
    if (!append) {
      state.tagSearchResults = Array.isArray(tagData.tags)
        ? tagData.tags.filter(row => row && typeof row === 'object')
        : [];
    }
    if (append) {
      appendItemsToGrid(nextItems, previousCount);
    } else {
      renderGrid();
    }
    if (state.selectedIds.size > 0) {
      scheduleCharacterTagSuggestions({reason: 'items', append});
    }
    updateDuplicateFilesButton();
    if (isDuplicateFilesScopeActive()) {
      // Keep the previous hash baseline. A scan refresh can finish while its
      // candidates are still hashing; clearing it here would make the first
      // poll observe only the completed state and miss the new items.
      scheduleDuplicatesViewRefresh();
    }
    logUiAction('items_loaded', collectUiLogContext({
      append,
      returned_count: nextItems.length,
      offset: state.itemsOffset,
      has_more: state.hasMoreItems,
      mobile: isMobileViewport(),
    }));
    loadSucceeded = true;
  } catch (e) {
    if (isAbortError(e)) {
      return;
    }
    if (isCurrentRequestSeq('itemLoadSeq', seq) && append) {
      toast('加载更多媒体失败', 'error');
    } else if (isCurrentRequestSeq('itemLoadSeq', seq)) {
      state.allItems = [];
      state.itemsTotal = 0;
      state.itemsOffset = 0;
      state.hasMoreItems = false;
      state.tagSearchResults = [];
      // A failed load must not render as "this scope has no files"; the grid
      // empty-state branches on this flag to say the load failed instead.
      state.itemsLoadError = true;
      renderGrid();
      toast('加载媒体失败', 'error');
    }
  } finally {
    if (isCurrentRequestSeq('itemLoadSeq', seq)) {
      state.loadingItems = false;
      state.loadingMoreItems = false;
    }
  }
  if (!isCurrentRequestSeq('itemLoadSeq', seq)) return;
  if (!loadSucceeded) return;
  // An empty page can race a stale total count. Do not repeatedly request the
  // same offset via animation frames; a later scroll can still retry it.
  if (state.itemsOffset > previousCount) requestAnimationFrame(maybeLoadMoreOnScroll);
  return true;
}

export async function loadItemsPreservingDepth() {
  const expectedCount = state.allItems.length;
  const firstPage = loadItems();
  const seq = Number(state.itemLoadSeq || 0);
  // A superseded/failed first page does not own the current view's depth.
  if (!await firstPage || !isCurrentRequestSeq('itemLoadSeq', seq)) return;
  if (expectedCount <= 0 || !state.hasMoreItems) return;
  let pages = 0;
  while (
    state.hasMoreItems
    && !state.loadingItems && !state.loadingMoreItems
    && state.allItems.length < expectedCount
    && pages < MAX_DEPTH_REFILL_PAGES
  ) {
    const previousCount = state.allItems.length;
    const loaded = await loadItems({append: true});
    pages += 1;
    // A user-initiated reload owns newer state now; stop refilling.
    if (!isCurrentRequestSeq('itemLoadSeq', seq)) return;
    // Preserve retryability without turning one failure/empty page into a
    // burst of up to MAX_DEPTH_REFILL_PAGES identical requests and toasts.
    if (!loaded || state.allItems.length <= previousCount) return;
  }
}

export function scrollToItemsTop() {
  const container = $('#gridContainer');
  if (container) container.scrollTo({top: 0, behavior: 'auto'});
  window.scrollTo({top: 0, behavior: 'auto'});
}

export function remainingScrollDistance() {
  const container = $('#gridContainer');
  if (container && container.clientHeight) {
    return container.scrollHeight - container.scrollTop - container.clientHeight;
  }
  return document.documentElement.scrollHeight - (window.scrollY + window.innerHeight);
}

export function maybeLoadMoreOnScroll() {
  if (state.mode === 'moves') return;
  if (!state.hasMoreItems || state.loadingItems || state.loadingMoreItems) return;
  if (remainingScrollDistance() <= INFINITE_SCROLL_THRESHOLD) {
    loadItems({append: true});
  }
}

export function isCurrentFolderScopeActive() {
  return Boolean(state.currentArtist && state.activeFolder && state.mode !== 'moves' && !isGlobalSearchActive() && (!state.search || effectiveSearchScope() === 'folder'));
}

export function isDuplicateFilesScopeActive() {
  return Boolean(state.currentArtist && state.mode !== 'moves' && !isGlobalSearchActive());
}

export function isCurrentArtistScanScopeActive() {
  return Boolean(state.currentArtist && !state.activeFolder && state.mode !== 'moves' && !isGlobalSearchActive() && (!state.search || effectiveSearchScope() === 'artist'));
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
    const active = (btn.dataset.duplicates === 'duplicates') === state.duplicatesOnly;
    btn.classList.toggle('active', active);
    btn.setAttribute('aria-pressed', active ? 'true' : 'false');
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
  const fullScanBtn = $('#scanBtn');
  if (fullScanBtn && fullScanBtn.classList && typeof fullScanBtn.classList.toggle === 'function') {
    fullScanBtn.classList.toggle('is-secondary-scan', contextActive);
  }
}

export function isGlobalSearchActive() {
  return Boolean(
    (state.search && effectiveSearchScope() === 'global')
    || (!state.currentArtist && (state.activeRole === BROWSE_KINDS.favorites || Boolean(state.globalTagName)))
  );
}

// Tag-only search results render into their own #tagResults container above
// #grid, not into the grid HTML. The rebuild is signature-gated: unrelated
// grid re-renders (loads, refreshes) reuse the same chip nodes, so the chip
// under the pointer stays put and stays clickable mid-interaction.
let tagResultsSignature = null;

export function hasTagSearchResults() {
  return Boolean(
    state.search
    && state.searchTarget === 'tags'
    && state.tagSearchResults.length
    && (state.currentArtist || isGlobalSearchActive()),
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
        ? `<div class="tag-result-title">${t('角色结果')}</div>
        <div class="tag-result-list">
          ${state.tagSearchResults.map(tag => `
            <button class="tag-result-card" type="button" data-tag-jump="${tag.id}" data-artist-id="${tag.artist_id}" title="${t('转到 {name}', {name: escHtml(tag.artist_name || '')})}">
              <span data-i18n-skip>${escHtml(tag.name)}</span>
              <em${tag.artist_name ? ' data-i18n-skip' : ''}>${escHtml(tag.artist_name || '未知画师')}</em>
              <strong>${t('{count} 项', {count: tag.item_count || 0})}</strong>
            </button>
          `).join('')}
        </div>`
        : '';
    }
    container.hidden = !visible;
  }
  return visible;
}

export function clearUI() {
  abortItemsLoad();
  state.allItems = [];
  state.itemsTotal = 0;
  state.itemsOffset = 0;
  state.itemsCursor = null;
  state.hasMoreItems = false;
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
  const grid = $('#grid');
  if (grid) grid.replaceChildren();
  $('#folderTree').replaceChildren();
  const tagResults = $('#tagResults');
  if (tagResults) {
    tagResults.replaceChildren();
    tagResults.hidden = true;
  }
  tagResultsSignature = null;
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
    const active = Boolean(state.itemUndatedOnly);
    undatedBtn.classList.toggle('active', active);
    undatedBtn.setAttribute('aria-pressed', active ? 'true' : 'false');
    undatedBtn.classList.toggle('sidebar-item-empty', undatedCount === 0);
  }
  if (undatedCountEl) {
    if (undatedCount !== null) {
      undatedCountEl.textContent = String(undatedCount);
      undatedCountEl.hidden = false;
    } else {
      undatedCountEl.textContent = '0';
      undatedCountEl.hidden = true;
    }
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
  const dateReset = $('#itemDateReset');
  if (dateReset) {
    dateReset.disabled = !hasDateFilter;
  }
  syncUndatedFilterControl();
  const dateBadge = $('#itemDateFilterBadge');
  if (dateBadge) dateBadge.hidden = !hasDateFilter;
  const mobileBadge = $('#mobileFilterBadge');
  if (mobileBadge) mobileBadge.hidden = !hasDateFilter;
  const filterSection = $('#itemFilterSection');
  if (filterSection) filterSection.classList.toggle('has-date-filter', hasDateFilter);
  const filtersToggle = $('#itemFiltersToggle');
  if (filtersToggle) {
    filtersToggle.classList.toggle('has-date-filter', hasDateFilter);
    filtersToggle.title = hasDateFilter ? t('日期筛选生效中') : '';
  }
  const mobileFilterBtn = $('#mobileFilterBtn');
  if (mobileFilterBtn) {
    mobileFilterBtn.classList.toggle('has-date-filter', hasDateFilter);
    mobileFilterBtn.classList.toggle('active', hasDateFilter);
    mobileFilterBtn.title = hasDateFilter ? t('日期筛选生效中') : '';
  }
}

// Cross-module imports that close the sidebar <-> router/grid cycles. All of
// these are only ever invoked from function bodies, never at module scope.
import { recentArtistList, naturalArtistList, artistOptionButtonHtml, bindArtistChoiceContainer, selectArtist, setArtistSearchLabel } from '../router.js';
import { captureGridScrollAnchor, restoreGridScrollAnchor } from './grid.js';
import { releaseAllVideoPreviews } from './grid.js';
import { classifyItems } from './editbar.js';
import { scheduleDuplicatesViewRefresh } from '../events.js';


export function syncArchiveTriageToggle() {
  const container = $('#archiveTriageToggle');
  if (!container) return;
  const current = state.activeTriage || 'all';
  // The triage filter only shapes artist-scoped listings; a global search
  // outscopes it, so the switch is disabled and de-highlighted there instead of
  // claiming a filter the query does not apply.
  const disabled = isGlobalSearchActive();
  container.classList.toggle('disabled', disabled);
  container.querySelectorAll('button[data-triage]').forEach(btn => {
    const active = !disabled && btn.dataset.triage === current;
    btn.classList.toggle('active', active);
    btn.setAttribute('aria-pressed', active ? 'true' : 'false');
    btn.disabled = disabled;
    if (btn.dataset.triage === 'inbox' && state.stats && typeof state.stats.inbox === 'number') {
      btn.textContent = state.stats.inbox > 0 ? t('待整理 ({count})', {count: state.stats.inbox}) : '待整理';
    } else if (btn.dataset.triage === 'inbox') {
      btn.textContent = '待整理';
    }
  });
}
