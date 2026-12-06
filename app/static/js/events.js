// Global event wiring and mode switching. All dynamic-list interactions go
// through container-level delegation (grid cards, tag picker, move lists);
// static controls keep direct listeners. Domain bindings live in
// events_editbar.js and events_maintenance.js.

import { API } from './api.js';
import { state, nextRequestSeq, isCurrentRequestSeq } from './store.js';
import { $, $$, debounce } from './utils.js';
import { toast, logUiAction, collectUiLogContext } from './logging.js';
import { t } from './i18n.js';
import { bindModalDialog, closeTopmostOverlay, globalDeleteShortcutBlocked, hasOpenModalDialog, registerOverlayActions } from './overlays.js';
import { handleComboboxKeydown } from './combobox.js';
import {
  restoreBrowseUrl, syncBrowseUrl, saveItemSort, saveItemDates, getSavedTagSort, saveTagSort,
  loadArtists, closeArtistDropdown, setArtistSearchLabel, updateBrowseReturnButton, selectGlobalBrowse, BROWSE_KINDS,
} from './router.js';
import {
  openFilterDrawer, closeFilterDrawer, closeMobileHeaderTools, closeMobileHeaderToolsIfMobile, toggleMobileHeaderTools, syncMobileHeaderTools,
  syncSearchOptionsControl, closeSearchOptions, toggleSearchOptions, setSearchScope, setSearchTarget, bindSidebarResize,
  bindSidebarTagResize, bindSidebarSectionToggles, bindMobileColumnToggle, setSidebarWidth, setCardRatio, syncItemFilterControls,
  selectBrowseRole, selectMediaFilter, toggleUndatedFilter, renderSidebar, renderFolderTree, bindSidebarSearchInputs,
  renderToolbar, loadItems, loadItemsPreservingDepth, abortItemsLoad, updateDuplicateFilesButton, isDuplicateFilesScopeActive,
  scrollToItemsTop, onViewportLayoutChange, renderLibraryEmptyState, syncClearSearch, syncArchiveTriageToggle, isGlobalSearchActive,
} from './views/sidebar.js';
import { renderGrid, captureGridScrollAnchor, restoreGridScrollAnchor, scheduleJustifiedRelayout, itemsByIdMap } from './views/grid.js';
import {
  closeLightbox, closeLightboxInlineEditors, moveLightbox, onLightboxWheel, startLightboxPan, moveLightboxPan,
  consumeLightboxJustPanned, stopLightboxPan, onLightboxDelete, bindLightboxVideoDiagnostics, setLightboxZoom, toggleLightboxCaption,
  handleLightboxEscape, LIGHTBOX_DOUBLE_CLICK_ZOOM,
} from './views/lightbox.js';
import {
  updateEditBar, deleteSelectedMediaItems, closeEditTagPicker, renderEditTagPicker, setEditMode, syncEditModeButton,
  openItemMoveFolderDialog, closeItemMoveFolderDialog, repeatLastBundleSelectedItems,
} from './views/editbar.js';
import { bindArtistLinks, bindArtistProfileLinks, renderArtistLinks, renderArtistProfileLinks, closeArtistLinksDialog } from './views/links.js';
import {
  bindArchiveModal, closeArchiveModal, bindBatchArchiveModal, closeBatchArchiveModal, isBatchArchiveExtracting, stopBatchArchiveExtraction,
} from './views/archive_modal.js';
import {
  loadMoveWorkbench, refreshActiveMaintenanceView, startMaintenanceAutoRefresh, stopMaintenanceAutoRefresh, setMaintenanceView, syncMaintenanceTabsEdge,
  startFullScan, closeErrorArtistsDialog, closeNamingMigration, closeDirectoryPicker,
} from './views/maintenance/lazy.js';
import { toggleTheme, setThemeMode } from './views/theme.js';
import { bindEditbarEvents } from './events_editbar.js';
export { closeTopmostOverlay, globalDeleteShortcutBlocked } from './overlays.js';

let maintenanceEventsLoad = null;
let maintenanceEventsBoundDoc = null;

function ensureMaintenanceEventsBound() {
  const currentDoc = typeof document !== 'undefined' ? document : null;
  if (!maintenanceEventsLoad || maintenanceEventsBoundDoc !== currentDoc) {
    maintenanceEventsBoundDoc = currentDoc;
    maintenanceEventsLoad = import('./events_maintenance.js')
      .then(mod => {
        mod.bindMaintenanceEvents();
        return mod;
      })
      .catch(err => {
        if (maintenanceEventsBoundDoc === currentDoc) {
          maintenanceEventsLoad = null;
          maintenanceEventsBoundDoc = null;
        }
        throw err;
      });
  }
  return maintenanceEventsLoad;
}

const DUPLICATES_VIEW_ACTIVE_REFRESH_MS = 10000;
const DUPLICATES_VIEW_IDLE_REFRESH_MS = 60000;

let cancelPendingBrowseSearch = null;
let scrollLoadMoreRaf = 0;

// Coalesce high-frequency scroll events to at most one check per animation frame.
const maybeLoadMoreOnScroll = () => {
  if (scrollLoadMoreRaf) return;
  scrollLoadMoreRaf = requestAnimationFrame(() => {
    scrollLoadMoreRaf = 0;
    runMaybeLoadMoreOnScroll();
  });
};

export function applyMode(mode, options = {}) {
  const fromMode = state.mode;
  const isMoves = mode === 'moves';
  const maintenanceBtn = $('#maintenanceBtn');
  if (maintenanceBtn) {
    maintenanceBtn.classList.toggle('active', isMoves);
    maintenanceBtn.setAttribute('aria-pressed', String(isMoves));
    maintenanceBtn.textContent = isMoves ? '浏览' : '维护';
    maintenanceBtn.title = isMoves ? '浏览' : '维护';
  }
  state.mode = mode;
  state.selectedIds.clear();
  closeFilterDrawer();
  closeMobileHeaderToolsIfMobile();
  updateEditBar();
  document.body.classList.toggle('mode-moves', isMoves);
  document.body.classList.toggle('mode-browse', mode === 'browse' || !mode);
  $('#movePanel').classList.toggle('visible', isMoves);
  if (isMoves) requestAnimationFrame(syncMaintenanceTabsEdge);
  $('#gridContainer').style.display = isMoves ? 'none' : '';
  $('.toolbar').style.display = isMoves ? 'none' : '';
  const scrollTopBtn = $('#scrollTopBtn');
  if (scrollTopBtn) {
    const activeScroller = isMoves ? $('#movePanel') : $('#gridContainer');
    const showScrollTop = Boolean(activeScroller && activeScroller.scrollTop > 360);
    scrollTopBtn.hidden = !showScrollTop;
    scrollTopBtn.classList.toggle('visible', showScrollTop);
  }
  $('#searchInput').disabled = isMoves;
  $('#searchOptionsBtn').disabled = isMoves;
  if (isMoves) closeSearchOptions();
  updateDuplicateFilesButton();
  updateBrowseReturnButton();
  renderArtistLinks();
  renderArtistProfileLinks();
  renderLibraryEmptyState();
  if (isMoves) {
    ensureMaintenanceEventsBound().catch(e => {
      if (!isAbortError(e)) toast('维护页面刷新失败：' + (e.message || e), 'error');
    });
    abortItemsLoad();
    setMaintenanceView(state.maintenanceView || 'overview');
    if (!options?.skipLoad) {
      loadMoveWorkbench().catch(e => {
        if (!isAbortError(e)) toast('维护页面刷新失败：' + (e.message || e), 'error');
      });
    }
    startMaintenanceAutoRefresh();
  } else {
    stopMaintenanceAutoRefresh();
    renderSidebar();
    if (!options?.skipLoad) {
      loadItemsPreservingDepth().then(() => {
        logModeChangeLayout({from_mode: fromMode, to_mode: mode});
      }).catch(e => {
        toast('加载媒体失败', 'error');
        logUiAction('mode_change', collectUiLogContext({
          from_mode: fromMode,
          to_mode: mode,
          error: e.message || String(e),
        }));
      });
    }
  }
}

// One clear path for the typed query: Escape, the clear button, and any
// future caller share the same reset so scope, selection and URL state stay
// consistent. It only clears the search — filters, dates, tags and sort stay.
function clearBrowseSearch(input) {
  if (cancelPendingBrowseSearch) cancelPendingBrowseSearch();
  if (input) input.value = '';
  state.search = '';
  logUiAction('search_change', {search: '', scope: state.searchScope, target: state.searchTarget});
  state.selectedIds.clear();
  updateEditBar();
  scrollToItemsTop();
  syncBrowseUrl('push');
  loadItems();
}

function isAbortError(error) {
  return Boolean(error && (error.name === 'AbortError' || error.code === 20));
}

function applyItemFilterControls() {
  const dateFrom = $('#itemDateFrom');
  const dateTo = $('#itemDateTo');
  const invalid = dateFrom && dateTo && dateFrom.value && dateTo.value && dateFrom.value > dateTo.value;
  if (dateFrom) dateFrom.setCustomValidity(invalid ? t('开始日期不能晚于结束日期') : '');
  if (dateTo) dateTo.setCustomValidity(invalid ? t('结束日期不能早于开始日期') : '');
  if (invalid) {
    if (dateFrom) dateFrom.reportValidity();
    return;
  }
  const sortEl = $('#itemSort');
  if (sortEl) state.itemSort = sortEl.value;
  state.itemDateFrom = dateFrom ? dateFrom.value : '';
  state.itemDateTo = dateTo ? dateTo.value : '';
  if (state.itemDateFrom || state.itemDateTo) {
    state.itemUndatedOnly = false;
  }
  saveItemSort(state.itemSort);
  saveItemDates(state.itemDateFrom, state.itemDateTo);
  syncItemFilterControls();
  renderFolderTree();
  state.selectedIds.clear();
  updateEditBar();
  scrollToItemsTop();
  syncBrowseUrl('push');
  loadItems();
}

function logModeChangeLayout(data = {}) {
  const restore = data.restore || {};
  logUiAction('mode_change', collectUiLogContext({
    from_mode: data.from_mode || '',
    to_mode: data.to_mode || state.mode,
    seq: data.seq ?? null,
    first_visible_id: restore.first_visible_id ?? null,
    before_top: restore.before_top == null ? null : Math.round(restore.before_top),
    after_top: restore.after_top == null ? null : Math.round(restore.after_top),
    top_delta: restore.top_delta == null ? null : Math.round(restore.top_delta),
    grid_scroll_top: restore.grid_scroll_top ?? ($('#gridContainer') ? Math.round($('#gridContainer').scrollTop) : 0),
    edit_bar_height: restore.edit_bar_height ?? ($('#editBar') ? Math.round($('#editBar').getBoundingClientRect().height) : 0),
    restored: Boolean(restore.restored),
    stale: Boolean(restore.stale),
    scroll_source: restore.scroll_source || '',
  }));
}

export async function refreshCurrentView({reason = 'manual'} = {}) {
  const currentArtistId = state.currentArtist ? state.currentArtist.id : null;
  // selectArtist bumps artistLoadSeq but not scanRefreshSeq: watch both so a
  // user switching artists mid-refresh can never be overwritten back to the
  // previous artist's state or URL.
  const artistLoadSeqAtStart = Number(state.artistLoadSeq || 0);
  const artistChanged = () => Number(state.artistLoadSeq || 0) !== artistLoadSeqAtStart;
  const hadNoArtistsBeforeRefresh = state.artists.length === 0;
  const activeFolder = state.activeFolder;
  const currentMode = state.mode;
  const maintenanceView = state.maintenanceView;
  const gridScrollAnchor = captureGridScrollAnchor();
  const seq = nextRequestSeq('scanRefreshSeq');
  await loadArtists();
  if (!isCurrentRequestSeq('scanRefreshSeq', seq) || artistChanged()) return seq;
  if (state.mode === 'moves') {
    setMaintenanceView(state.maintenanceView || maintenanceView || 'overview');
    await loadMoveWorkbench({preserveScroll: true});
    logUiAction('refresh_current_view', {reason, mode: 'moves'});
    return seq;
  }
  const shouldAutoSelectFirstScannedArtist =
    reason === 'scan_complete' &&
    state.browseUrlRestored &&
    !currentArtistId &&
    hadNoArtistsBeforeRefresh &&
    state.artists.length > 0;
  if (shouldAutoSelectFirstScannedArtist) {
    await selectArtist(state.artists[0].id, {history: 'replace'});
    logUiAction('refresh_current_view', {reason, auto_selected_artist: true});
    return seq;
  }
  if (currentArtistId) {
    state.currentArtist = state.artists.find(a => a.id === currentArtistId) || null;
    if (!state.currentArtist) {
      clearUI();
      syncBrowseUrl('replace');
      logUiAction('refresh_current_view', {reason, artist_missing: true});
      return seq;
    }
    state.activeFolder = activeFolder;
    const [stats, tags, folders] = await Promise.all([
      API.get(`/api/artists/${currentArtistId}/stats`),
      API.get(`/api/tags?artist_id=${currentArtistId}`),
      API.get(`/api/folders?artist_id=${currentArtistId}`),
    ]);
    if (!isCurrentRequestSeq('scanRefreshSeq', seq) || artistChanged() || state.mode === 'moves') return seq;
    state.stats = stats;
    state.tags = tags;
    state.folders = folders;
    renderSidebar();
    renderFolderTree();
    renderEditTagPicker();
    renderToolbar();
    // After a finished scan, make newly scanned files visible on the first
    // implicit browse page: without an explicit sort or date range, switch the
    // implicit date_desc order to scanned_desc and mark it explicit so the
    // 全部 badge reflects the actual order. Explicit sorts and any scoped
    // browse state (folder, tag/role, search, duplicates) remain untouched.
    if (reason === 'scan_complete' && !state.itemSortExplicit && state.itemSort === 'date_desc' &&
        !state.itemDateFrom && !state.itemDateTo && !state.itemUndatedOnly &&
        !state.activeFolder && !state.activeRole && !state.activeMedia && !state.search && !state.duplicatesOnly) {
      state.itemSort = 'scanned_desc';
      state.itemSortExplicit = true;
      syncItemFilterControls();
    }
    await loadItemsPreservingDepth();
    if (artistChanged()) return seq;
    restoreGridScrollAnchor(gridScrollAnchor);
  } else if (isGlobalSearchActive()) {
    // A global search renders a grid with no artist selected, so a finished
    // scan has to reload it too. Without this the 扫描完成 toast fired and the
    // new or renamed files never appeared until the search changed or the page
    // was reloaded.
    await loadItemsPreservingDepth();
    if (artistChanged()) return seq;
    restoreGridScrollAnchor(gridScrollAnchor);
  }
  if (artistChanged()) return seq;
  syncBrowseUrl('replace');
  logUiAction('refresh_current_view', {reason});
  return seq;
}

// Late imports closing the events <-> router cycle.
import { selectArtist } from './router.js';
import { clearUI } from './views/sidebar.js';

// The all/duplicates views change as scan candidates finish hashing. Poll
// /api/hash/status while the user is looking at either view and silently
// reload it when progress moves; refreshCurrentView keeps scroll anchored.
let duplicatesViewRefreshTimer = null;

export function duplicatesViewRefreshEligible() {
  if (state.mode !== 'browse') return false;
  if (document.hidden) return false;
  const lightbox = $('#lightbox');
  if (lightbox && lightbox.style && lightbox.style.display && lightbox.style.display !== 'none') return false;
  return isDuplicateFilesScopeActive();
}

export function hashProgressFingerprint(status) {
  const items = status.items || {};
  const candidates = status.scan_candidates || {};
  return [
    items.pending, items.processing, items.done, items.error,
    candidates.pending, candidates.processing, candidates.done, candidates.error,
  ].join('/');
}

function hashCheckHasWork(status) {
  const items = status.items || {};
  const candidates = status.scan_candidates || {};
  return Boolean(
    Number(items.remaining || 0) + Number(candidates.remaining || 0) > 0
    || (status.worker && status.worker.thread_alive)
  );
}

export function scheduleDuplicatesViewRefresh(delay) {
  if (duplicatesViewRefreshTimer) clearTimeout(duplicatesViewRefreshTimer);
  const fallback = duplicatesViewRefreshEligible()
    ? DUPLICATES_VIEW_ACTIVE_REFRESH_MS
    : DUPLICATES_VIEW_IDLE_REFRESH_MS;
  duplicatesViewRefreshTimer = setTimeout(refreshDuplicatesViewAutomatically, delay != null ? delay : fallback);
}

export async function refreshDuplicatesViewAutomatically() {
  if (!duplicatesViewRefreshEligible() || state.duplicatesRefreshInFlight
      || state.loadingItems || state.loadingMoreItems) {
    scheduleDuplicatesViewRefresh();
    return;
  }
  state.duplicatesRefreshInFlight = true;
  let delay = DUPLICATES_VIEW_IDLE_REFRESH_MS;
  try {
    const status = await API.get('/api/hash/status', {priority: 'low'});
    if (!duplicatesViewRefreshEligible()) return;
    delay = hashCheckHasWork(status) ? DUPLICATES_VIEW_ACTIVE_REFRESH_MS : DUPLICATES_VIEW_IDLE_REFRESH_MS;
    const fingerprint = hashProgressFingerprint(status);
    if (state.duplicatesRefreshFingerprint !== null && fingerprint !== state.duplicatesRefreshFingerprint) {
      await refreshCurrentView({reason: 'duplicates_hash_progress'});
    }
    state.duplicatesRefreshFingerprint = fingerprint;
    state.duplicatesRefreshFailures = 0;
  } catch (e) {
    state.duplicatesRefreshFailures += 1;
    if (state.duplicatesRefreshFailures === 3) {
      toast('重复文件自动刷新失败，稍后会继续尝试', 'error');
    }
    logUiAction('duplicates_refresh_failed', collectUiLogContext({error: e.message || String(e)}));
  } finally {
    state.duplicatesRefreshInFlight = false;
    scheduleDuplicatesViewRefresh(delay);
  }
}



export function bindEvents() {
  $('#mobileHeaderToggle').addEventListener('click', toggleMobileHeaderTools);
  syncMobileHeaderTools();
  syncSearchOptionsControl();
  $('#editModeBtn').addEventListener('click', () => {
    if (state.editMode || state.selectedIds.size > 0) {
      setEditMode(false);
    } else {
      setEditMode(true);
    }
  });
  syncEditModeButton();
  $('#mobileFilterBtn').addEventListener('click', openFilterDrawer);
  $('#filterBackdrop').addEventListener('click', closeFilterDrawer);
  $('#filterDrawerClose').addEventListener('click', closeFilterDrawer);
  bindSidebarResize();
  bindSidebarTagResize();
  bindSidebarSectionToggles();
  bindMobileColumnToggle();
  const cardRatioEl = $('#cardRatioSelect');
  if (cardRatioEl) {
    cardRatioEl.addEventListener('change', () => {
      setCardRatio(cardRatioEl.value, true);
    });
  }
  const themeToggleEl = $('#themeToggleBtn');
  if (themeToggleEl) {
    themeToggleEl.addEventListener('click', () => {
      toggleTheme();
    });
  }
  const themeModeEl = $('#themeModeSelect');
  if (themeModeEl) {
    themeModeEl.addEventListener('change', () => {
      setThemeMode(themeModeEl.value, true);
    });
  }
  syncItemFilterControls();
  $('#mediaFilter').addEventListener('change', e => selectMediaFilter(e.target.value));
  const tagSortEl = $('#tagSort');
  if (tagSortEl) {
    tagSortEl.value = getSavedTagSort();
    tagSortEl.addEventListener('change', () => {
      saveTagSort(tagSortEl.value);
      renderSidebar();
    });
  }
  $('#tagFilterReset').addEventListener('click', () => selectBrowseRole(null));
  bindSidebarSearchInputs();
  const tagCrossArtistBtn = $('#tagCrossArtistBtn');
  if (tagCrossArtistBtn) {
    tagCrossArtistBtn.addEventListener('click', () => {
      if (tagCrossArtistBtn.dataset.tagName) {
        selectGlobalBrowse({tagName: tagCrossArtistBtn.dataset.tagName});
      }
    });
  }
  const emptyGlobalFavoritesBtn = $('#emptyGlobalFavoritesBtn');
  if (emptyGlobalFavoritesBtn) {
    emptyGlobalFavoritesBtn.addEventListener('click', () => {
      selectGlobalBrowse({role: BROWSE_KINDS.favorites});
    });
  }
  const itemSortEl = $('#itemSort');
  if (itemSortEl) {
    itemSortEl.addEventListener('change', () => {
      state.itemSortExplicit = true;
      applyItemFilterControls();
    });
  }
  const itemDateFromEl = $('#itemDateFrom');
  if (itemDateFromEl) itemDateFromEl.addEventListener('change', applyItemFilterControls);
  const itemDateToEl = $('#itemDateTo');
  if (itemDateToEl) itemDateToEl.addEventListener('change', applyItemFilterControls);
  const itemUndatedBtn = $('#itemUndatedBtn');
  if (itemUndatedBtn) itemUndatedBtn.addEventListener('click', toggleUndatedFilter);
  const itemDateResetEl = $('#itemDateReset');
  if (itemDateResetEl) {
    itemDateResetEl.addEventListener('click', () => {
      state.itemDateFrom = '';
      state.itemDateTo = '';
      state.itemUndatedOnly = false;
      saveItemDates('', '');
      // A range error reported earlier otherwise stays on the inputs: the
      // fields are cleared here rather than through `applyItemFilterControls`,
      // so its `setCustomValidity('')` never runs and both stay `:invalid`.
      for (const id of ['#itemDateFrom', '#itemDateTo']) {
        const el = $(id);
        if (el) el.setCustomValidity('');
      }
      syncItemFilterControls();
      state.selectedIds.clear();
      updateEditBar();
      scrollToItemsTop();
      syncBrowseUrl('push');
      loadItems();
    });
  }
  window.addEventListener('popstate', restoreBrowseUrl);
  bindLightboxVideoDiagnostics();
  // Seed the viewport layout tracker once at boot: a resize that crosses the
  // 768px breakpoint must re-render the browse grid into the other engine,
  // which requires knowing the viewport the page was rendered in.
  onViewportLayoutChange();
  let windowResizeRaf = 0;
  window.addEventListener('resize', () => {
    if (windowResizeRaf) return;
    windowResizeRaf = requestAnimationFrame(() => {
      windowResizeRaf = 0;
      setSidebarWidth(state.sidebarWidth, false);
      scheduleJustifiedRelayout();
      onViewportLayoutChange();
    });
  });
  // Language switches re-render only the stateful widgets whose text is
  // generated from state (counts, empty states, filter labels). Card tooltips
  // and static shell text are patched in place by i18n itself, so the grid is
  // deliberately not rebuilt — loaded thumbnails must survive a switch.
  window.addEventListener('gallery:lang', () => {
    updateEditBar();
    renderSidebar();
    renderFolderTree();
    renderToolbar();
    renderArtistLinks();
    renderArtistProfileLinks();
    renderLibraryEmptyState();
    if (!$('#artistDropdown')?.classList.contains('open') && document.activeElement !== $('#artistSearch')) {
      setArtistSearchLabel();
    }
    if (state.mode === 'moves') {
      refreshActiveMaintenanceView({preserveScroll: true, reason: 'lang'}).catch(() => {});
    }
  });
  let artistSearchComposing = false;
  $('#artistSearch').addEventListener('focus', e => {
    e.target.select();
    renderArtistDropdown('');
  });
  $('#artistSearch').addEventListener('compositionstart', () => {
    artistSearchComposing = true;
  });
  $('#artistSearch').addEventListener('compositionend', e => {
    artistSearchComposing = false;
    renderArtistDropdown(e.target.value);
  });
  $('#artistSearch').addEventListener('input', e => {
    if (artistSearchComposing || e.isComposing) return;
    renderArtistDropdown(e.target.value);
  });
  $('#artistSearch').addEventListener('keydown', e => {
    handleComboboxKeydown(e, {
      isOpen: () => $('#artistDropdown')?.classList.contains('open'),
      onMove: step => moveArtistDropdownActive(step),
      onMoveEdge: toEnd => moveArtistDropdownToEdge(toEnd),
      onSelect: () => {
        selectFirstArtistResult();
        return true;
      },
      onClose: closeArtistDropdown,
    }, { selectOnlyWhenOpen: true });
  });
  const artistPicker = $('#artistPicker');
  if (artistPicker) {
    let pointerInsideArtistPicker = false;
    artistPicker.addEventListener('pointerdown', () => {
      pointerInsideArtistPicker = true;
    });
    window.addEventListener('pointerup', () => {
      if (!pointerInsideArtistPicker) return;
      setTimeout(() => { pointerInsideArtistPicker = false; }, 0);
    });
    window.addEventListener('pointercancel', () => {
      pointerInsideArtistPicker = false;
    });
    artistPicker.addEventListener('focusout', e => {
      const next = e.relatedTarget;
      if (next instanceof Element && artistPicker.contains(next)) return;
      if (next == null && pointerInsideArtistPicker) return;
      closeArtistDropdown();
    });
  }
  $('#searchInput').addEventListener('input', syncClearSearch);
  let searchComposing = false;
  const applyDebouncedBrowseSearch = debounce(e => {
    if ((e && e.isComposing) || searchComposing) return;
    const input = (e && e.target) || $('#searchInput');
    if (!input) return;
    // A clear that landed while this debounce was pending (Escape, the clear
    // button) already loaded the empty query; a same-value run is a duplicate.
    if (input.value === state.search) return;
    state.search = input.value;
    logUiAction('search_change', {search: state.search, scope: state.searchScope, target: state.searchTarget});
    state.selectedIds.clear();
    updateEditBar();
    scrollToItemsTop();
    syncBrowseUrl('push');
    loadItems();
  }, 300);
  cancelPendingBrowseSearch = () => applyDebouncedBrowseSearch.cancel();
  $('#searchInput').addEventListener('compositionstart', () => {
    searchComposing = true;
    applyDebouncedBrowseSearch.cancel();
  });
  $('#searchInput').addEventListener('input', e => {
    if (e.isComposing || searchComposing) return;
    applyDebouncedBrowseSearch(e);
  });
  $('#searchInput').addEventListener('compositionend', e => {
    searchComposing = false;
    syncClearSearch();
    applyDebouncedBrowseSearch(e);
  });
  $('#searchInput').addEventListener('keydown', e => {
    if (e.isComposing || e.keyCode === 229) return;
    if (e.key === 'Escape') {
      // The input owns this Escape; bubbling would reach the document-level
      // overlay handler and silently clear the current selection.
      e.stopPropagation();
      if (e.target.value) {
        e.preventDefault();
        clearBrowseSearch(e.target);
      } else {
        e.target.blur();
      }
    }
  });
  const clearSearchBtn = $('#clearSearchBtn');
  if (clearSearchBtn) {
    clearSearchBtn.addEventListener('click', () => {
      const input = $('#searchInput');
      clearBrowseSearch(input);
      if (input && typeof input.focus === 'function') input.focus();
    });
  }
  $('#searchOptionsBtn').addEventListener('click', e => {
    e.stopPropagation();
    toggleSearchOptions();
  });
  const searchOptionsMenu = $('#searchOptionsMenu');
  if (searchOptionsMenu) {
    searchOptionsMenu.addEventListener('click', e => {
      const btn = e.target instanceof Element ? e.target.closest('[data-search-scope]') : null;
      if (!btn || !searchOptionsMenu.contains(btn)) return;
      e.stopPropagation();
      const prevScope = state.searchScope;
      setSearchScope(btn.dataset.searchScope);
      if (state.searchScope === prevScope) return;
      logUiAction('search_change', {search: state.search, scope: state.searchScope, target: state.searchTarget});
      if (!state.search.trim()) {
        syncBrowseUrl('replace');
        return;
      }
      state.selectedIds.clear();
      updateEditBar();
      scrollToItemsTop();
      syncBrowseUrl('push');
      loadItems();
    });
  }
  $('#tagsOnlyToggle').addEventListener('change', e => {
    const prevTarget = state.searchTarget;
    setSearchTarget(e.target.checked ? 'tags' : 'all');
    if (state.searchTarget === prevTarget) return;
    logUiAction('search_change', {search: state.search, scope: state.searchScope, target: state.searchTarget});
    if (!state.search.trim()) {
      syncBrowseUrl('replace');
      return;
    }
    state.selectedIds.clear();
    updateEditBar();
    scrollToItemsTop();
    syncBrowseUrl('push');
    loadItems();
  });
  const duplicateFilesToggle = $('#duplicateFilesToggle');
  if (duplicateFilesToggle) {
    duplicateFilesToggle.addEventListener('click', e => {
      const btn = e.target instanceof Element ? e.target.closest('[data-duplicates]') : null;
      if (!btn || !duplicateFilesToggle.contains(btn)) return;
      const duplicatesOnly = btn.dataset.duplicates === 'duplicates';
      if (state.duplicatesOnly === duplicatesOnly) return;
      state.duplicatesOnly = duplicatesOnly;
      updateDuplicateFilesButton();
      state.selectedIds.clear();
      updateEditBar();
      scrollToItemsTop();
      syncBrowseUrl('push');
      loadItems();
    });
  }
  const archiveTriageToggle = $('#archiveTriageToggle');
  if (archiveTriageToggle) {
    archiveTriageToggle.addEventListener('click', e => {
      const btn = e.target instanceof Element ? e.target.closest('[data-triage]') : null;
      if (!btn || !archiveTriageToggle.contains(btn)) return;
      const triage = btn.dataset.triage || 'all';
      if (state.activeTriage === triage) return;
      state.activeTriage = triage;
      syncArchiveTriageToggle();
      state.selectedIds.clear();
      updateEditBar();
      scrollToItemsTop();
      syncBrowseUrl('push');
      loadItems();
    });
  }
  const gridContainer = $('#gridContainer');
  const scrollTopBtn = $('#scrollTopBtn');
  if (gridContainer) {
    gridContainer.addEventListener('scroll', maybeLoadMoreOnScroll, {passive: true});
    if (scrollTopBtn) {
      const activeScrollTarget = () => state.mode === 'moves' ? $('#movePanel') : gridContainer;
      let lastScrollTopShow = null;
      const syncScrollTopVisibility = () => {
        const scroller = activeScrollTarget();
        const show = Boolean(scroller && scroller.scrollTop > 360);
        if (lastScrollTopShow === show && scrollTopBtn.hidden === !show && scrollTopBtn.classList.contains('visible') === show) return;
        lastScrollTopShow = show;
        scrollTopBtn.hidden = !show;
        scrollTopBtn.classList.toggle('visible', show);
      };
      gridContainer.addEventListener('scroll', syncScrollTopVisibility, {passive: true});
      const movePanel = $('#movePanel');
      if (movePanel) {
        movePanel.addEventListener('scroll', syncScrollTopVisibility, {passive: true});
      }
      scrollTopBtn.addEventListener('click', () => {
        const scroller = activeScrollTarget();
        if (scroller) scroller.scrollTo({top: 0, behavior: 'smooth'});
      });
    }
  }
  window.addEventListener('scroll', maybeLoadMoreOnScroll, {passive: true});
  $('#scanFolderBtn').addEventListener('click', async () => {
    if (!state.currentArtist || !isCurrentScanScopeActive() || isActionBusy('scan-context')) return;
    setActionBusy('scan-context', '', true);
    const isFolderScan = Boolean(state.activeFolder);
    const params = new URLSearchParams();
    params.set('artist_id', state.currentArtist.id);
    if (state.activeFolder) params.set('folder', state.activeFolder);
    try {
      const r = await API.post('/api/scan/folder?' + params.toString());
      if (r.ok) toast(isFolderScan ? '文件夹扫描已启动' : '画师扫描已启动', 'success');
      else toast(r.message || '扫描已在运行', 'error');
    } catch (e) {
      // 409: another scan or file operation owns the slot.
      if (e && e.status === 409) {
        toast('扫描已在运行', 'error');
      } else {
        toast(isFolderScan ? '启动文件夹扫描失败' : '启动画师扫描失败', 'error');
      }
    } finally {
      setActionBusy('scan-context', '', false);
    }
  });

  const maintenanceBtn = $('#maintenanceBtn');
  if (maintenanceBtn) {
    maintenanceBtn.addEventListener('click', () => {
      const nextMode = state.mode === 'moves' ? 'browse' : 'moves';
      // Edit mode belongs to the browse grid; the maintenance panel has
      // nothing to select, so leaving for it ends the session instead of
      // stranding the check marks behind it.
      if (nextMode === 'moves') setEditMode(false);
      applyMode(nextMode);
      syncBrowseUrl('push');
    });
  }

  const browseReturnBtn = $('#browseReturnBtn');
  if (browseReturnBtn) {
    browseReturnBtn.addEventListener('click', () => {
      const returnTarget = state.returnToView || 'downloads';
      state.returnToView = null;
      state.maintenanceView = returnTarget;
      updateBrowseReturnButton();
      applyMode('moves');
      setMaintenanceView(returnTarget);
      syncBrowseUrl('push');
    });
  }

  const desktopViewToggle = $('#desktopViewToggle');
  if (desktopViewToggle) {
    desktopViewToggle.addEventListener('click', e => {
      const btn = e.target instanceof Element ? e.target.closest('button[data-view]') : null;
      if (!btn || !desktopViewToggle.contains(btn)) return;
      $$('#desktopViewToggle button').forEach(b => b.classList.remove('active'));
      btn.classList.add('active');
      $$('#desktopViewToggle button').forEach(b => b.setAttribute('aria-pressed', b === btn ? 'true' : 'false'));
      state.view = btn.dataset.view;
      syncBrowseUrl('push');
      renderGrid();
    });
  }

  const desktopRatioToggle = $('#desktopRatioToggle');
  if (desktopRatioToggle) {
    desktopRatioToggle.addEventListener('click', e => {
      const btn = e.target instanceof Element ? e.target.closest('button[data-card-ratio]') : null;
      if (!btn || !desktopRatioToggle.contains(btn)) return;
      setCardRatio(btn.dataset.cardRatio, true);
    });
  }

  $('#scanBtn').addEventListener('click', startFullScan);
  $('#emptyScanBtn').addEventListener('click', startFullScan);
  const emptySelectArtistBtn = $('#emptySelectArtistBtn');
  if (emptySelectArtistBtn) {
    emptySelectArtistBtn.addEventListener('click', e => {
      // Keep the open dropdown from the same click; document click would
      // otherwise see a target outside #artistPicker and close it immediately.
      e.preventDefault();
      e.stopPropagation();
      focusArtistPicker();
    });
  }

  $('#stopScanBtn').addEventListener('click', async () => {
    if (isBatchArchiveExtracting()) {
      stopBatchArchiveExtraction();
      toast(t('正在停止批量解压，当前压缩包完成后将中断队列'), 'info');
      return;
    }
    if (isActionBusy('scan-stop')) return;
    setActionBusy('scan-stop', '', true);
    try {
      const r = await API.post('/api/scan/stop');
      if (r.ok) toast('正在停止扫描', 'success');
      else toast(r.message || '停止失败', 'error');
    } catch (e) {
      toast('停止失败', 'error');
    } finally {
      setActionBusy('scan-stop', '', false);
    }
  });


  bindEditbarEvents();
  const maintenanceGuideDialogEl = $('#maintenanceGuideDialog');
  if (maintenanceGuideDialogEl) {
    $('#maintenanceGuideOpenBtn')?.addEventListener('click', () => {
      if (typeof maintenanceGuideDialogEl.showModal === 'function') maintenanceGuideDialogEl.showModal();
    });
    $('#maintenanceGuideCloseBtn')?.addEventListener('click', () => {
      if (maintenanceGuideDialogEl.open) maintenanceGuideDialogEl.close();
    });
    bindModalDialog(maintenanceGuideDialogEl);
  }
  if (state.mode === 'moves') {
    ensureMaintenanceEventsBound().catch(e => {
      if (!isAbortError(e)) toast('维护页面刷新失败：' + (e.message || e), 'error');
    });
  }

  // The tag picker's panel handler rewrites its innerHTML while handling a
  // selection, which detaches the clicked option before this bubble-phase
  // check runs — contains(detachedNode) is false, so every selection used to
  // read as an outside click and slammed the picker shut. Capture the
  // containment verdict first: capture runs before the panel handler.
  let clickInsideEditTagPicker = false;
  // `Node.contains` throws for a non-node target (a synthetic event, or a
  // detached text node), and this runs in a capture listener ahead of every
  // other handler. Compare defensively so one odd event cannot break the whole
  // click pipeline.
  const clickWithin = (el, target) => Boolean(el && target && typeof el.contains === 'function' && el.contains(target));
  document.addEventListener('click', e => {
    clickInsideEditTagPicker = clickWithin($('#editTagPicker'), e.target) || clickWithin($('#editTagPickerSummary'), e.target);
  }, true);
  document.addEventListener('click', e => {
    if (!clickInsideEditTagPicker && !clickWithin($('#editTagPicker'), e.target) && !clickWithin($('#editTagPickerSummary'), e.target)) {
      closeEditTagPicker();
    }
    const artistPicker = $('#artistPicker');
    const emptySelectArtist = $('#emptySelectArtistBtn');
    const clickedArtistChrome = Boolean(
      (artistPicker && artistPicker.contains(e.target))
      || (emptySelectArtist && emptySelectArtist.contains(e.target))
    );
    if (!clickedArtistChrome) {
      closeArtistDropdown();
    }
    if (!$('#searchControl').contains(e.target)) {
      closeSearchOptions();
    }
  });
  document.addEventListener('keydown', e => {
    if (e.key === 'Control' || e.key === 'Meta') state.selectionModifierDown = true;
    if (e.key === 'Escape' && closeTopmostOverlay()) {
      e.preventDefault();
      if (typeof e.stopImmediatePropagation === 'function') e.stopImmediatePropagation();
    }
    if ((e.key === 't' || e.key === 'T') && !e.ctrlKey && !e.metaKey && !e.altKey) {
      const activeEl = document.activeElement;
      const tag = activeEl ? activeEl.tagName : '';
      if (tag !== 'INPUT' && tag !== 'TEXTAREA' && tag !== 'SELECT' && !activeEl?.isContentEditable && !globalDeleteShortcutBlocked()) {
        e.preventDefault();
        toggleTheme();
      }
    }
    if ((e.key === 'k' || e.key === 'K') && (e.ctrlKey || e.metaKey) && !e.altKey) {
      const activeEl = document.activeElement;
      const tag = activeEl ? activeEl.tagName : '';
      const lightboxEl = $('#lightbox');
      const lightboxOpen = Boolean(lightboxEl && lightboxEl.style?.display === 'flex' && !lightboxEl.classList?.contains('is-closing'));
      if (tag !== 'INPUT' && tag !== 'TEXTAREA' && tag !== 'SELECT' && !activeEl?.isContentEditable && !lightboxOpen && !globalDeleteShortcutBlocked()) {
        const searchInput = $('#searchInput');
        if (searchInput && !searchInput.disabled) {
          e.preventDefault();
          searchInput.focus();
          searchInput.select?.();
        }
      }
    }
    if (e.key === '/' && !e.ctrlKey && !e.metaKey && !e.altKey && !e.shiftKey) {
      const activeEl = document.activeElement;
      const tag = activeEl ? activeEl.tagName : '';
      if (tag !== 'INPUT' && tag !== 'TEXTAREA' && tag !== 'SELECT' && !activeEl?.isContentEditable && !globalDeleteShortcutBlocked() && state.mode !== 'moves') {
        const searchInput = $('#searchInput');
        if (searchInput && !searchInput.disabled) {
          e.preventDefault();
          searchInput.focus();
          searchInput.select?.();
        }
      }
    }
    if ((e.key === 'e' || e.key === 'E') && !e.ctrlKey && !e.metaKey && !e.altKey && !e.shiftKey) {
      const activeEl = document.activeElement;
      const tag = activeEl ? activeEl.tagName : '';
      if (tag !== 'INPUT' && tag !== 'TEXTAREA' && tag !== 'SELECT' && !activeEl?.isContentEditable && !globalDeleteShortcutBlocked() && state.mode !== 'moves') {
        e.preventDefault();
        setEditMode(!(state.editMode || state.selectedIds.size > 0));
      }
    }
    if ((e.key === 'a' || e.key === 'A') && (e.ctrlKey || e.metaKey) && !e.altKey) {
      const activeEl = document.activeElement;
      const tag = activeEl ? activeEl.tagName : '';
      if (tag !== 'INPUT' && tag !== 'TEXTAREA' && tag !== 'SELECT' && !activeEl?.isContentEditable && state.mode !== 'moves' && !globalDeleteShortcutBlocked()) {
        const selectAllBtn = $('#editSelectAllBtn');
        if (selectAllBtn && typeof selectAllBtn.click === 'function' && (state.editMode || state.selectedIds.size > 0 || (state.allItems && state.allItems.length > 0))) {
          e.preventDefault();
          selectAllBtn.click();
        }
      }
    }
    if ((e.key === 'Delete' || e.key === 'Backspace') && !e.ctrlKey && !e.metaKey && !e.altKey) {
      const activeEl = document.activeElement;
      const tag = activeEl ? activeEl.tagName : '';
      if (tag !== 'INPUT' && tag !== 'TEXTAREA' && tag !== 'SELECT' && !activeEl?.isContentEditable && state.mode !== 'moves' && !globalDeleteShortcutBlocked()) {
        if (state.selectedIds.size > 0 && !state.readOnlyMode) {
          e.preventDefault();
          deleteSelectedMediaItems();
        }
      }
    }
    if ((e.key === 'f' || e.key === 'F') && !e.ctrlKey && !e.metaKey && !e.altKey && !e.shiftKey) {
      const activeEl = document.activeElement;
      const tag = activeEl ? activeEl.tagName : '';
      if (tag !== 'INPUT' && tag !== 'TEXTAREA' && tag !== 'SELECT' && !activeEl?.isContentEditable && state.mode !== 'moves' && !globalDeleteShortcutBlocked()) {
        if (state.selectedIds.size > 0 && state.currentArtist && !state.readOnlyMode) {
          e.preventDefault();
          openItemMoveFolderDialog();
        }
      }
    }
    if ((e.key === 'd' || e.key === 'D') && e.shiftKey && !e.ctrlKey && !e.metaKey && !e.altKey) {
      const activeEl = document.activeElement;
      const tag = activeEl ? activeEl.tagName : '';
      if (tag !== 'INPUT' && tag !== 'TEXTAREA' && tag !== 'SELECT' && !activeEl?.isContentEditable && state.mode !== 'moves' && !globalDeleteShortcutBlocked()) {
        if (state.selectedIds.size > 0 && state.currentArtist && !state.readOnlyMode) {
          e.preventDefault();
          repeatLastBundleSelectedItems();
        }
      }
    }
    if (e.key === '?' && !e.ctrlKey && !e.metaKey && !e.altKey) {
      const activeEl = document.activeElement;
      const tag = activeEl ? activeEl.tagName : '';
      if (tag !== 'INPUT' && tag !== 'TEXTAREA' && tag !== 'SELECT' && !activeEl?.isContentEditable && !globalDeleteShortcutBlocked()) {
        const guideDialog = $('#maintenanceGuideDialog');
        if (guideDialog && typeof guideDialog.showModal === 'function' && !guideDialog.open) {
          e.preventDefault();
          guideDialog.showModal();
        }
      }
    }
    // Focus trap for open filter drawer / lightbox dialogs.
    if (e.key === 'Tab' && !hasOpenModalDialog()) {
      const lightboxEl = $('#lightbox');
      const lightboxOpen = Boolean(lightboxEl && lightboxEl.style?.display === 'flex' && !lightboxEl.classList?.contains('is-closing'));
      const trapRoot = state.filterDrawerOpen
        ? $('#filterSidebar')
        : (lightboxOpen ? lightboxEl : null);
      if (trapRoot) {
        const focusables = [...trapRoot.querySelectorAll(
          'a[href],button:not([disabled]),input:not([disabled]),select:not([disabled]),textarea:not([disabled]),video[controls],[tabindex]:not([tabindex="-1"])'
        )].filter(el => !el.hasAttribute('inert') && el.offsetParent !== null);
        if (focusables.length) {
          const first = focusables[0];
          const last = focusables[focusables.length - 1];
          if (e.shiftKey && document.activeElement === first) {
            e.preventDefault();
            last.focus();
          } else if (!e.shiftKey && document.activeElement === last) {
            e.preventDefault();
            first.focus();
          } else if (!trapRoot.contains(document.activeElement)) {
            e.preventDefault();
            first.focus();
          }
        }
      }
    }
  });
  document.addEventListener('keyup', e => {
    if (e.key === 'Control' || e.key === 'Meta') state.selectionModifierDown = e.ctrlKey || e.metaKey;
  });
  window.addEventListener('blur', () => {
    state.selectionModifierDown = false;
  });

  $('#lightbox').addEventListener('click', e => {
    if (consumeLightboxJustPanned()) return;
    const eventTarget = e.target;
    const closeButton = eventTarget instanceof Element ? eventTarget.closest('.close') : null;
    if (eventTarget === $('#lightbox') || eventTarget === $('#lightboxStage') || (closeButton && $('#lightbox').contains(closeButton))) {
      if (!closeButton && closeLightboxInlineEditors()) return;
      closeLightbox();
    }
  });
  $('#lightbox').addEventListener('wheel', onLightboxWheel, {passive: false});
  const lightboxImg = $('#lightboxImg');
  lightboxImg.addEventListener('dragstart', e => e.preventDefault());
  lightboxImg.addEventListener('pointerdown', startLightboxPan);
  lightboxImg.addEventListener('pointermove', moveLightboxPan);
  lightboxImg.addEventListener('pointerup', stopLightboxPan);
  lightboxImg.addEventListener('pointercancel', stopLightboxPan);
  lightboxImg.addEventListener('dblclick', e => {
    e.stopPropagation();
    setLightboxZoom(state.lightboxZoom > 1 ? 1 : LIGHTBOX_DOUBLE_CLICK_ZOOM);
  });
  $('#lightboxDownloadBtn').addEventListener('click', e => {
    e.stopPropagation();
  });
  $('#lightboxFavoriteBtn').addEventListener('click', e => {
    e.stopPropagation();
    const favId = parseInt(e.currentTarget.dataset.favorite);
    const item = itemsByIdMap().get(favId) || (state.allItems || []).find(row => row.id === favId);
    toggleItemFavorite(item);
  });
  const deleteBtn = $('#lightboxDeleteBtn');
  if (deleteBtn) {
    deleteBtn.addEventListener('click', e => {
      e.stopPropagation();
      onLightboxDelete(deleteBtn);
    });
  }
  const infoToggleBtn = $('#lightboxInfoToggleBtn');
  if (infoToggleBtn) {
    infoToggleBtn.addEventListener('click', e => {
      e.stopPropagation();
      toggleLightboxCaption();
    });
  }
  $('#lightbox .prev').addEventListener('click', e => {
    e.stopPropagation();
    moveLightbox(-1);
  });
  $('#lightbox .next').addEventListener('click', e => {
    e.stopPropagation();
    moveLightbox(1);
  });
  bindArtistLinks();
  bindArtistProfileLinks();
  bindArchiveModal();
  bindBatchArchiveModal();
  registerOverlayActions({
    closeItemMoveFolderDialog,
    closeDirectoryPicker,
    closeArchiveModal,
    closeBatchArchiveModal,
    closeNamingMigration: () => { closeNamingMigration(); },
    closeErrorArtistsDialog,
    closeArtistLinksDialog,
    handleLightboxEscape: () => { return handleLightboxEscape(); },
    closeFilterDrawer,
    closeEditTagPicker,
    closeArtistDropdown,
    closeSearchOptions,
    closeMobileHeaderTools,
    exitEditMode: () => setEditMode(false),
  });
}

// Late imports closing remaining cycles; every use is inside a function body.
import { maybeLoadMoreOnScroll as runMaybeLoadMoreOnScroll, isCurrentScanScopeActive } from './views/sidebar.js';
import { toggleItemFavorite } from './views/grid.js';
import { focusArtistPicker, renderArtistDropdown, moveArtistDropdownActive, moveArtistDropdownToEdge, selectFirstArtistResult } from './router.js';
import { isActionBusy, setActionBusy } from './store.js';
