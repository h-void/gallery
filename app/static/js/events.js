// Global event wiring and mode switching. Dynamic-list interactions go
// through container-level delegation; domain bindings live in
// events_editbar.js and events_maintenance.js.

import { API, isEndpointUnavailableError } from './api.js';
import { state, nextRequestSeq, isCurrentRequestSeq, notifyActivityStateChange } from './store.js';
import { $, $$, debounce, isAbortError } from './utils.js';
import { toast, logUiAction, collectUiLogContext } from './logging.js';
import { t } from './i18n.js';
import { undoLastAction, getUndoStack } from './undo.js';
import {
  closeTopmostOverlay, globalDeleteShortcutBlocked, hasOpenModalDialog, registerOverlayActions,
} from './overlays.js';
import { handleComboboxKeydown } from './combobox.js';
import {
  restoreBrowseUrl, syncBrowseUrl, saveItemSort, saveItemDates, getSavedTagSort, saveTagSort,
  loadArtists, closeArtistDropdown, setArtistSearchLabel, updateBrowseReturnButton,
  selectGlobalBrowse, selectPool, applyAdvancedFilters, getCurrentAdvancedFilters,
  generateRandomSeed, BROWSE_KINDS, selectArtist, focusArtistPicker, renderArtistDropdown,
  moveArtistDropdownActive, moveArtistDropdownToEdge, selectFirstArtistResult,
} from './router.js';
import {
  openFilterDrawer, closeFilterDrawer, closeMobileHeaderTools, closeMobileHeaderToolsIfMobile,
  toggleMobileHeaderTools, syncMobileHeaderTools, syncSearchOptionsControl, closeSearchOptions,
  toggleSearchOptions, setSearchScope, setSearchTarget, bindSidebarResize, bindSidebarTagResize,
  bindSidebarSectionToggles, bindMobileColumnToggle, setSidebarWidth, setCardRatio,
  syncItemFilterControls, selectBrowseRole, selectMediaFilter, toggleUndatedFilter, renderSidebar,
  renderFolderTree, bindSidebarSearchInputs, renderToolbar, loadItems, loadItemsPreservingDepth,
  abortItemsLoad, updateDuplicateFilesButton, isDuplicateFilesScopeActive, scrollToItemsTop,
  onViewportLayoutChange, renderLibraryEmptyState, syncClearSearch, syncArchiveTriageToggle,
  isGlobalSearchActive, toggleSidebarRailCollapsed, syncSidebarRailCollapsed, clearUI,
  maybeLoadMoreOnScroll as runMaybeLoadMoreOnScroll, isCurrentScanScopeActive,
} from './views/sidebar.js';
import {
  renderGrid, captureGridScrollAnchor, restoreGridScrollAnchor, scheduleJustifiedRelayout,
  itemsByIdMap, toggleItemFavorite,
} from './views/grid.js';
import {
  closeLightbox, closeLightboxInlineEditors, moveLightbox, onLightboxWheel, startLightboxPan,
  moveLightboxPan, consumeLightboxJustPanned, stopLightboxPan, onLightboxDelete,
  bindLightboxVideoDiagnostics, setLightboxZoom, toggleLightboxCaption, handleLightboxEscape,
  LIGHTBOX_DOUBLE_CLICK_ZOOM,
} from './views/lightbox_lazy.js';
import {
  updateEditBar, deleteSelectedMediaItems, closeEditTagPicker, renderEditTagPicker, setEditMode,
  syncEditModeButton, openItemMoveFolderDialog, closeItemMoveFolderDialog,
  repeatLastBundleSelectedItems, openCompareForSelectedItems, openPoolsForSelectedItems,
  openReaderForEditContext,
} from './views/editbar.js';
import {
  bindArtistLinks, bindArtistProfileLinks, renderArtistLinks, renderArtistProfileLinks,
  closeArtistLinksDialog,
} from './views/links_lazy.js';
import {
  bindArchiveModal, closeArchiveModal, bindBatchArchiveModal, closeBatchArchiveModal,
  isBatchArchiveExtracting, stopBatchArchiveExtraction,
} from './views/archive_modal_lazy.js';
import {
  ensureMaintenanceStyles, ensureMaintenanceMarkup, openMaintenanceGuideDialog,
  bindMaintenanceGuideDialogIfPresent, loadMoveWorkbench, refreshActiveMaintenanceView,
  startMaintenanceAutoRefresh, stopMaintenanceAutoRefresh, setMaintenanceView,
  syncMaintenanceTabsEdge, startFullScan, closeErrorArtistsDialog, closeNamingMigration,
  closeDirectoryPicker,
} from './views/maintenance/lazy.js';
import {
  bindOn, bindClicks, bindDelegated, runBusyAction, setPressed, errMsg,
} from './views/maintenance/shared.js';
import { toggleTheme, setThemeMode } from './views/theme.js';
import { bindEditbarEvents } from './events_editbar.js';

export { closeTopmostOverlay, globalDeleteShortcutBlocked } from './overlays.js';

const DUPLICATES_VIEW_ACTIVE_REFRESH_MS = 10000;
const DUPLICATES_VIEW_IDLE_REFRESH_MS = 60000;
const FOCUSABLE_SEL = 'a[href],button:not([disabled]),input:not([disabled]),select:not([disabled]),'
  + 'textarea:not([disabled]),video[controls],[tabindex]:not([tabindex="-1"])';

let maintenanceEventsLoad = null;
let maintenanceEventsBoundDoc = null;
let cancelPendingBrowseSearch = null;
let scrollLoadMoreRaf = 0;
let duplicatesViewRefreshTimer = null;

function ensureMaintenanceEventsBound() {
  const doc = typeof document !== 'undefined' ? document : null;
  if (!maintenanceEventsLoad || maintenanceEventsBoundDoc !== doc) {
    maintenanceEventsBoundDoc = doc;
    maintenanceEventsLoad = Promise.all([
      ensureMaintenanceMarkup(),
      import('./events_maintenance.js'),
    ]).then(([, mod]) => {
      mod.bindMaintenanceEvents();
      return mod;
    }).catch(err => {
      if (maintenanceEventsBoundDoc === doc) {
        maintenanceEventsLoad = null;
        maintenanceEventsBoundDoc = null;
      }
      throw err;
    });
  }
  return maintenanceEventsLoad;
}

const maybeLoadMoreOnScroll = () => {
  if (scrollLoadMoreRaf) return;
  scrollLoadMoreRaf = requestAnimationFrame(() => {
    scrollLoadMoreRaf = 0;
    runMaybeLoadMoreOnScroll();
  });
};

function reloadBrowseItems() {
  state.selectedIds.clear();
  updateEditBar();
  scrollToItemsTop();
  syncBrowseUrl('push');
  loadItems();
}

function isTextInputFocused() {
  const el = document.activeElement;
  const tag = el ? el.tagName : '';
  return tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT' || Boolean(el?.isContentEditable);
}

function isLightboxOpen() {
  const el = $('#lightbox');
  return Boolean(el && el.style?.display === 'flex' && !el.classList?.contains('is-closing'));
}

function toastMaintenanceRefreshError(err) {
  if (!isAbortError(err)) toast('维护页面刷新失败：' + errMsg(err), 'error');
}

export function syncSfwToggleButton() {
  const btn = $('#sfwToggleBtn');
  const enabled = Boolean(state.sfwEnabled);
  document.body?.classList?.toggle('sfw-mode-on', enabled);
  if (!btn) return;
  setPressed(btn, enabled);
  btn.classList.toggle('is-sfw-on', enabled);
  btn.classList.toggle('is-unavailable', Boolean(state.sfwUnavailable));
  const titleText = enabled ? t('安全模式已开启（点击关闭）') : t('安全模式（SFW）');
  btn.title = titleText;
  btn.setAttribute('aria-label', titleText);
  const labelEl = $('#sfwPillLabel') || btn.querySelector?.('.sfw-pill-label');
  if (labelEl) labelEl.textContent = enabled ? t('SFW 开') : 'SFW';
}

export async function loadSfwStatus() {
  try {
    const data = await API.get(API.sfwSettingsUrl(), { priority: 'low', skipInitializingRetry: true });
    state.sfwUnavailable = false;
    state.sfwSettings = data && typeof data === 'object' ? data : { enabled: false };
    state.sfwEnabled = Boolean(data?.enabled);
    syncSfwToggleButton();
    return state.sfwSettings;
  } catch (err) {
    if (isEndpointUnavailableError(err)) {
      state.sfwUnavailable = true;
      state.sfwEnabled = false;
      syncSfwToggleButton();
    }
    return null;
  }
}

export async function toggleSfwMode() {
  return runBusyAction('sfw-toggle', async () => {
    const nextEnabled = !Boolean(state.sfwEnabled);
    const base = state.sfwSettings && typeof state.sfwSettings === 'object' ? state.sfwSettings : {};
    const payload = { ...base, enabled: nextEnabled };
    const res = await API.putJson(API.sfwSettingsUrl(), payload);
    state.sfwUnavailable = false;
    state.sfwSettings = res && typeof res === 'object' ? res : payload;
    state.sfwEnabled = typeof res?.enabled === 'boolean' ? res.enabled : nextEnabled;
    syncSfwToggleButton();
    logUiAction('sfw_toggle', { enabled: state.sfwEnabled });
    toast(state.sfwEnabled ? t('安全模式已开启') : t('安全模式已关闭'), 'success');
    await refreshCurrentView({ reason: 'sfw_toggle' }).catch(() => {});
    return true;
  }, {
    readOnly: true,
    button: '#sfwToggleBtn',
    silentAbort: false,
    fallback: false,
    unavailable: {
      onHit: () => { state.sfwUnavailable = true; syncSfwToggleButton(); },
      msg: t('当前后端暂未启用安全模式'),
    },
    errorToast: err => t('切换安全模式失败：{detail}', { detail: errMsg(err) }),
  });
}

export function applyMode(mode, options = {}) {
  const fromMode = state.mode;
  const isMoves = mode === 'moves';
  const maintBtn = $('#maintenanceBtn');
  if (maintBtn) {
    setPressed(maintBtn, isMoves);
    maintBtn.textContent = isMoves ? '浏览' : '维护';
    maintBtn.title = isMoves ? '浏览' : '维护';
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
    const scroller = isMoves ? $('#movePanel') : $('#gridContainer');
    const show = Boolean(scroller && scroller.scrollTop > 360);
    scrollTopBtn.hidden = !show;
    scrollTopBtn.classList.toggle('visible', show);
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
    ensureMaintenanceStyles()
      .then(loaded => { if (loaded && state.mode === 'moves') requestAnimationFrame(syncMaintenanceTabsEdge); })
      .catch(toastMaintenanceRefreshError);
    ensureMaintenanceEventsBound().catch(toastMaintenanceRefreshError);
    abortItemsLoad();
    setMaintenanceView(state.maintenanceView || 'overview');
    if (!options?.skipLoad) loadMoveWorkbench().catch(toastMaintenanceRefreshError);
    startMaintenanceAutoRefresh();
    return;
  }
  stopMaintenanceAutoRefresh();
  renderSidebar();
  if (!options?.skipLoad) {
    loadItemsPreservingDepth()
      .then(() => logModeChangeLayout({ from_mode: fromMode, to_mode: mode }))
      .catch(err => {
        toast('加载媒体失败', 'error');
        logUiAction('mode_change', collectUiLogContext({
          from_mode: fromMode, to_mode: mode, error: errMsg(err),
        }));
      });
  }
}

function clearBrowseSearch(input) {
  cancelPendingBrowseSearch?.();
  if (input) input.value = '';
  state.search = '';
  logUiAction('search_change', { search: '', scope: state.searchScope, target: state.searchTarget });
  reloadBrowseItems();
}

function applyItemFilterControls() {
  const dateFrom = $('#itemDateFrom');
  const dateTo = $('#itemDateTo');
  const invalid = Boolean(dateFrom?.value && dateTo?.value && dateFrom.value > dateTo.value);
  dateFrom?.setCustomValidity(invalid ? t('开始日期不能晚于结束日期') : '');
  dateTo?.setCustomValidity(invalid ? t('结束日期不能早于开始日期') : '');
  if (invalid) { dateFrom?.reportValidity(); return; }
  const sortEl = $('#itemSort');
  if (sortEl) state.itemSort = sortEl.value;
  state.randomSeed = state.itemSort === 'random' ? generateRandomSeed() : '';
  state.itemDateFrom = dateFrom ? dateFrom.value : '';
  state.itemDateTo = dateTo ? dateTo.value : '';
  if (state.itemDateFrom || state.itemDateTo) state.itemUndatedOnly = false;
  saveItemSort(state.itemSort);
  saveItemDates(state.itemDateFrom, state.itemDateTo);
  syncItemFilterControls();
  renderFolderTree();
  reloadBrowseItems();
}

function logModeChangeLayout(data = {}) {
  const r = data.restore || {};
  const round = v => (v == null ? null : Math.round(v));
  logUiAction('mode_change', collectUiLogContext({
    from_mode: data.from_mode || '',
    to_mode: data.to_mode || state.mode,
    seq: data.seq ?? null,
    first_visible_id: r.first_visible_id ?? null,
    before_top: round(r.before_top),
    after_top: round(r.after_top),
    top_delta: round(r.top_delta),
    grid_scroll_top: r.grid_scroll_top
      ?? ($('#gridContainer') ? Math.round($('#gridContainer').scrollTop) : 0),
    edit_bar_height: r.edit_bar_height
      ?? ($('#editBar') ? Math.round($('#editBar').getBoundingClientRect().height) : 0),
    restored: Boolean(r.restored),
    stale: Boolean(r.stale),
    scroll_source: r.scroll_source || '',
  }));
}

export async function refreshCurrentView({ reason = 'manual' } = {}) {
  const currentArtistId = state.currentArtist ? state.currentArtist.id : null;
  const artistSeqStart = Number(state.artistLoadSeq || 0);
  const artistChanged = () => Number(state.artistLoadSeq || 0) !== artistSeqStart;
  const hadNoArtists = state.artists.length === 0;
  const activeFolder = state.activeFolder;
  const maintenanceView = state.maintenanceView;
  const gridAnchor = captureGridScrollAnchor();
  const seq = nextRequestSeq('scanRefreshSeq');
  await loadArtists();
  if (!isCurrentRequestSeq('scanRefreshSeq', seq) || artistChanged()) return seq;
  if (state.mode === 'moves') {
    setMaintenanceView(state.maintenanceView || maintenanceView || 'overview');
    await loadMoveWorkbench({ preserveScroll: true });
    logUiAction('refresh_current_view', { reason, mode: 'moves' });
    return seq;
  }
  if (reason === 'scan_complete' && state.browseUrlRestored && !currentArtistId
      && hadNoArtists && state.artists.length > 0) {
    await selectArtist(state.artists[0].id, { history: 'replace' });
    logUiAction('refresh_current_view', { reason, auto_selected_artist: true });
    return seq;
  }
  if (currentArtistId) {
    state.currentArtist = state.artists.find(a => a.id === currentArtistId) || null;
    if (!state.currentArtist) {
      clearUI();
      syncBrowseUrl('replace');
      logUiAction('refresh_current_view', { reason, artist_missing: true });
      return seq;
    }
    state.activeFolder = activeFolder;
    const [stats, tags, folders] = await Promise.all([
      API.get(`/api/artists/${currentArtistId}/stats`),
      API.get(`/api/tags?artist_id=${currentArtistId}`),
      API.get(`/api/folders?artist_id=${currentArtistId}`),
    ]);
    if (!isCurrentRequestSeq('scanRefreshSeq', seq) || artistChanged() || state.mode === 'moves') return seq;
    Object.assign(state, { stats, tags, folders });
    renderSidebar();
    renderFolderTree();
    renderEditTagPicker();
    renderToolbar();
    if (reason === 'scan_complete' && !state.itemSortExplicit && state.itemSort === 'date_desc'
        && !state.itemDateFrom && !state.itemDateTo && !state.itemUndatedOnly && !state.activeFolder
        && !state.activeRole && !(state.selectedTags?.length) && !state.activeMedia
        && !state.search && !state.duplicatesOnly) {
      state.itemSort = 'scanned_desc';
      state.itemSortExplicit = true;
      syncItemFilterControls();
    }
    await loadItemsPreservingDepth();
    if (artistChanged()) return seq;
    restoreGridScrollAnchor(gridAnchor);
  } else if (isGlobalSearchActive()) {
    await loadItemsPreservingDepth();
    if (artistChanged()) return seq;
    restoreGridScrollAnchor(gridAnchor);
  }
  if (artistChanged()) return seq;
  syncBrowseUrl('replace');
  logUiAction('refresh_current_view', { reason });
  return seq;
}

export function duplicatesViewRefreshEligible() {
  if (state.mode !== 'browse' || document.hidden) return false;
  const lightbox = $('#lightbox');
  if (lightbox?.style?.display && lightbox.style.display !== 'none') return false;
  return isDuplicateFilesScopeActive();
}

export function hashProgressFingerprint(status) {
  const i = status.items || {};
  const c = status.scan_candidates || {};
  return [i.pending, i.processing, i.done, i.error, c.pending, c.processing, c.done, c.error].join('/');
}

const hashCheckHasWork = status => Boolean(
  Number(status.items?.remaining || 0) + Number(status.scan_candidates?.remaining || 0) > 0
  || status.worker?.thread_alive,
);

export function scheduleDuplicatesViewRefresh(delay) {
  if (duplicatesViewRefreshTimer) clearTimeout(duplicatesViewRefreshTimer);
  const fallback = duplicatesViewRefreshEligible()
    ? DUPLICATES_VIEW_ACTIVE_REFRESH_MS : DUPLICATES_VIEW_IDLE_REFRESH_MS;
  duplicatesViewRefreshTimer = setTimeout(refreshDuplicatesViewAutomatically, delay ?? fallback);
  if (duplicatesViewRefreshTimer && typeof duplicatesViewRefreshTimer.unref === 'function') {
    duplicatesViewRefreshTimer.unref();
  }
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
    const status = await API.get('/api/hash/status', { priority: 'low' });
    if (!duplicatesViewRefreshEligible()) return;
    delay = hashCheckHasWork(status) ? DUPLICATES_VIEW_ACTIVE_REFRESH_MS : DUPLICATES_VIEW_IDLE_REFRESH_MS;
    const fp = hashProgressFingerprint(status);
    if (state.duplicatesRefreshFingerprint !== null && fp !== state.duplicatesRefreshFingerprint) {
      await refreshCurrentView({ reason: 'duplicates_hash_progress' });
    }
    state.duplicatesRefreshFingerprint = fp;
    state.duplicatesRefreshFailures = 0;
  } catch (err) {
    state.duplicatesRefreshFailures += 1;
    if (state.duplicatesRefreshFailures === 3) toast('重复文件自动刷新失败，稍后会继续尝试', 'error');
    logUiAction('duplicates_refresh_failed', collectUiLogContext({ error: errMsg(err) }));
  } finally {
    state.duplicatesRefreshInFlight = false;
    scheduleDuplicatesViewRefresh(delay);
  }
}

function bindLazyModalBtn(sel, loader, fnName, { getArgs, unavailableMsg, errorMsg }) {
  bindOn(sel, 'click', async () => {
    try {
      const mod = await loader();
      if (typeof mod?.[fnName] === 'function') await mod[fnName](getArgs ? getArgs() : undefined);
      else if (unavailableMsg) toast(unavailableMsg, 'info');
    } catch {
      toast(errorMsg, 'error');
    }
  });
}

function bindSearchTargetToggle(sel, targetMode) {
  bindOn(sel, 'change', e => {
    const prev = state.searchTarget;
    setSearchTarget(e.target.checked ? targetMode : 'all');
    if (state.searchTarget === prev) return;
    logUiAction('search_change', { search: state.search, scope: state.searchScope, target: state.searchTarget });
    if (!state.search.trim()) { syncBrowseUrl('replace'); return; }
    reloadBrowseItems();
  });
}

function bindOnceChange(sel, handler) {
  const el = $(sel);
  if (!el || el.dataset?.bound === '1') return;
  if (el.dataset) el.dataset.bound = '1';
  el.addEventListener('change', () => handler(el));
}

async function openHelpOrGuide() {
  try {
    const mod = await import('./views/shortcuts.js');
    if (typeof mod?.openShortcutsDialog === 'function') { await mod.openShortcutsDialog(); return; }
  } catch {}
  const dlg = $('#maintenanceGuideDialog');
  if (typeof dlg?.showModal === 'function') { if (!dlg.open) dlg.showModal(); }
  else openMaintenanceGuideDialog().catch(() => {});
}

function trapModalTab(e) {
  const root = state.filterDrawerOpen ? $('#filterSidebar') : (isLightboxOpen() ? $('#lightbox') : null);
  if (!root) return;
  const focusables = [...root.querySelectorAll(FOCUSABLE_SEL)]
    .filter(el => !el.hasAttribute('inert') && el.offsetParent !== null);
  if (!focusables.length) return;
  const first = focusables[0];
  const last = focusables[focusables.length - 1];
  if (e.shiftKey && document.activeElement === first) { e.preventDefault(); last.focus(); }
  else if ((!e.shiftKey && document.activeElement === last) || !root.contains(document.activeElement)) {
    e.preventDefault();
    first.focus();
  }
}

function bindGlobalShortcuts() {
  document.addEventListener('keydown', e => {
    if (e.key === 'Control' || e.key === 'Meta') state.selectionModifierDown = true;
    if (e.key === 'Escape' && closeTopmostOverlay()) {
      e.preventDefault();
      e.stopImmediatePropagation?.();
    }
    const noMod = !e.ctrlKey && !e.metaKey && !e.altKey;
    const ctrlOrMeta = (e.ctrlKey || e.metaKey) && !e.altKey;
    const canGlobal = !isTextInputFocused() && !globalDeleteShortcutBlocked();
    const canBrowse = state.mode !== 'moves' && canGlobal;
    const hasSelected = state.selectedIds.size > 0;
    const focusSearch = () => {
      const input = $('#searchInput');
      if (input && !input.disabled) { e.preventDefault(); input.focus(); input.select?.(); }
    };

    if ((e.key === 't' || e.key === 'T') && noMod && canGlobal) { e.preventDefault(); toggleTheme(); }
    if ((e.key === 'k' || e.key === 'K') && ctrlOrMeta && !isLightboxOpen() && canGlobal) focusSearch();
    if (e.key === '/' && noMod && !e.shiftKey && canBrowse) focusSearch();
    if ((e.key === 'e' || e.key === 'E') && noMod && !e.shiftKey && canBrowse) {
      e.preventDefault();
      setEditMode(!(state.editMode || hasSelected));
    }
    if ((e.key === 'a' || e.key === 'A') && ctrlOrMeta && canBrowse) {
      const btn = $('#editSelectAllBtn');
      if (typeof btn?.click === 'function' && (state.editMode || hasSelected || state.allItems?.length > 0)) {
        e.preventDefault();
        btn.click();
      }
    }
    if ((e.key === 'Delete' || e.key === 'Backspace') && noMod && canBrowse && hasSelected && !state.readOnlyMode) {
      e.preventDefault();
      deleteSelectedMediaItems();
    }
    if ((e.key === 'f' || e.key === 'F') && noMod && !e.shiftKey && canBrowse
        && hasSelected && state.currentArtist && !state.readOnlyMode) {
      e.preventDefault();
      openItemMoveFolderDialog();
    }
    if ((e.key === 'd' || e.key === 'D') && e.shiftKey && noMod && canBrowse
        && hasSelected && state.currentArtist && !state.readOnlyMode) {
      e.preventDefault();
      repeatLastBundleSelectedItems();
    }
    if ((e.key === 'z' || e.key === 'Z') && ctrlOrMeta && !e.shiftKey && canGlobal && getUndoStack().length > 0) {
      e.preventDefault();
      undoLastAction();
    }
    if (e.key === '?' && noMod && canGlobal) { e.preventDefault(); openHelpOrGuide(); }
    if (e.key === 'Tab' && !hasOpenModalDialog()) trapModalTab(e);
  });
  document.addEventListener('keyup', e => {
    if (e.key === 'Control' || e.key === 'Meta') state.selectionModifierDown = e.ctrlKey || e.metaKey;
  });
  window.addEventListener('blur', () => { state.selectionModifierDown = false; });
}

function bindLightboxControls() {
  bindOn('#lightbox', 'click', e => {
    if (consumeLightboxJustPanned()) return;
    const closeBtn = e.target instanceof Element ? e.target.closest('.close') : null;
    if (e.target === $('#lightbox') || e.target === $('#lightboxStage')
        || (closeBtn && $('#lightbox').contains(closeBtn))) {
      if (!closeBtn && closeLightboxInlineEditors()) return;
      closeLightbox();
    }
  });
  bindOn('#lightbox', 'wheel', onLightboxWheel, { passive: false });
  const lightboxImg = $('#lightboxImg');
  lightboxImg.addEventListener('dragstart', e => e.preventDefault());
  for (const target of [lightboxImg, $('#lightboxStage')]) {
    if (!target) continue;
    target.addEventListener('pointerdown', startLightboxPan);
    target.addEventListener('pointermove', moveLightboxPan);
    target.addEventListener('pointerup', stopLightboxPan);
    target.addEventListener('pointercancel', stopLightboxPan);
  }
  lightboxImg.addEventListener('dblclick', e => {
    e.stopPropagation();
    setLightboxZoom(state.lightboxZoom > 1 ? 1 : LIGHTBOX_DOUBLE_CLICK_ZOOM);
  });
  bindClicks({
    '#lightboxDownloadBtn': e => e.stopPropagation(),
    '#lightboxFavoriteBtn': e => {
      e.stopPropagation();
      const favId = parseInt(e.currentTarget.dataset.favorite, 10);
      toggleItemFavorite(itemsByIdMap().get(favId) || (state.allItems || []).find(r => r.id === favId));
    },
    '#lightboxDeleteBtn': e => { e.stopPropagation(); onLightboxDelete($('#lightboxDeleteBtn')); },
    '#lightboxInfoToggleBtn': e => { e.stopPropagation(); toggleLightboxCaption(); },
    '#lightbox .prev': e => { e.stopPropagation(); moveLightbox(-1); },
    '#lightbox .next': e => { e.stopPropagation(); moveLightbox(1); },
  });
}

function bindBrowseSearchAndPicker() {
  let artistComposing = false;
  bindOn('#artistSearch', 'focus', e => { e.target.select(); renderArtistDropdown(''); });
  bindOn('#artistSearch', 'compositionstart', () => { artistComposing = true; });
  bindOn('#artistSearch', 'compositionend', e => {
    artistComposing = false;
    renderArtistDropdown(e.target.value);
  });
  bindOn('#artistSearch', 'input', e => {
    if (!artistComposing && !e.isComposing) renderArtistDropdown(e.target.value);
  });
  bindOn('#artistSearch', 'keydown', e => handleComboboxKeydown(e, {
    isOpen: () => $('#artistDropdown')?.classList.contains('open'),
    onMove: step => moveArtistDropdownActive(step),
    onMoveEdge: toEnd => moveArtistDropdownToEdge(toEnd),
    onSelect: () => { selectFirstArtistResult(); return true; },
    onClose: closeArtistDropdown,
  }, { selectOnlyWhenOpen: true }));
  const artistPicker = $('#artistPicker');
  if (artistPicker) {
    let pointerIn = false;
    artistPicker.addEventListener('pointerdown', () => { pointerIn = true; });
    window.addEventListener('pointerup', () => { if (pointerIn) setTimeout(() => { pointerIn = false; }, 0); });
    window.addEventListener('pointercancel', () => { pointerIn = false; });
    artistPicker.addEventListener('focusout', e => {
      const next = e.relatedTarget;
      if ((next instanceof Element && artistPicker.contains(next)) || (next == null && pointerIn)) return;
      closeArtistDropdown();
    });
  }

  let searchComposing = false;
  const applySearch = debounce(e => {
    if (e?.isComposing || searchComposing) return;
    const input = e?.target || $('#searchInput');
    if (!input || input.value === state.search) return;
    state.search = input.value;
    logUiAction('search_change', { search: state.search, scope: state.searchScope, target: state.searchTarget });
    reloadBrowseItems();
  }, 300);
  cancelPendingBrowseSearch = () => applySearch.cancel();
  $('#searchInput').addEventListener('input', syncClearSearch);
  $('#searchInput').addEventListener('compositionstart', () => { searchComposing = true; applySearch.cancel(); });
  $('#searchInput').addEventListener('input', e => { if (!e.isComposing && !searchComposing) applySearch(e); });
  $('#searchInput').addEventListener('compositionend', e => {
    searchComposing = false;
    syncClearSearch();
    applySearch(e);
  });
  $('#searchInput').addEventListener('keydown', e => {
    if (e.isComposing || e.keyCode === 229 || e.key !== 'Escape') return;
    e.stopPropagation();
    if (e.target.value) { e.preventDefault(); clearBrowseSearch(e.target); }
    else e.target.blur();
  });
}

export function bindEvents() {
  syncMobileHeaderTools();
  if ($('#sidebarRailToggleBtn')) syncSidebarRailCollapsed();
  syncSearchOptionsControl();
  syncEditModeButton();
  bindSidebarResize();
  bindSidebarTagResize();
  bindSidebarSectionToggles();
  bindMobileColumnToggle();
  bindOnceChange('#cardRatioSelect', el => setCardRatio(el.value, true));
  bindOnceChange('#themeModeSelect', el => setThemeMode(el.value, true));
  syncItemFilterControls();

  const tagSortEl = $('#tagSort');
  if (tagSortEl) {
    tagSortEl.value = getSavedTagSort();
    tagSortEl.addEventListener('change', () => { saveTagSort(tagSortEl.value); renderSidebar(); });
  }
  bindOn('#mediaFilter', 'change', e => selectMediaFilter(e.target.value));
  bindOn('#itemSort', 'change', () => { state.itemSortExplicit = true; applyItemFilterControls(); });
  bindOn('#itemDateFrom', 'change', applyItemFilterControls);
  bindOn('#itemDateTo', 'change', applyItemFilterControls);
  bindSidebarSearchInputs();

  bindClicks({
    '#mobileHeaderToggle': toggleMobileHeaderTools,
    '#sidebarRailToggleBtn': toggleSidebarRailCollapsed,
    '#editModeBtn': () => setEditMode(!(state.editMode || state.selectedIds.size > 0)),
    '#mobileFilterBtn': openFilterDrawer,
    '#filterBackdrop': closeFilterDrawer,
    '#filterDrawerClose': closeFilterDrawer,
    '#themeToggleBtn': () => toggleTheme(),
    '#tagFilterReset': () => selectBrowseRole(null),
    '#tagCrossArtistBtn': () => {
      const tagName = $('#tagCrossArtistBtn')?.dataset?.tagName;
      if (tagName) selectGlobalBrowse({ tagName });
    },
    '#emptyGlobalFavoritesBtn': () => selectGlobalBrowse({ role: BROWSE_KINDS.favorites }),
    '#itemUndatedBtn': toggleUndatedFilter,
    '#itemDateReset': () => {
      Object.assign(state, { itemDateFrom: '', itemDateTo: '', itemUndatedOnly: false });
      saveItemDates('', '');
      for (const id of ['#itemDateFrom', '#itemDateTo']) $(id)?.setCustomValidity('');
      syncItemFilterControls();
      reloadBrowseItems();
    },
    '#clearSearchBtn': () => { const input = $('#searchInput'); clearBrowseSearch(input); input?.focus?.(); },
    '#searchOptionsBtn': e => { e.stopPropagation(); toggleSearchOptions(); },
    '#sfwToggleBtn': () => toggleSfwMode(),
    '#editCompareBtn': () => openCompareForSelectedItems(),
    '#editAddToPoolBtn': () => openPoolsForSelectedItems(),
    '#editOpenReaderBtn': () => openReaderForEditContext(),
    '#maintenanceBtn': () => {
      const next = state.mode === 'moves' ? 'browse' : 'moves';
      if (next === 'moves') setEditMode(false);
      applyMode(next);
      syncBrowseUrl('push');
    },
    '#browseReturnBtn': () => {
      const target = state.returnToView || 'downloads';
      state.returnToView = null;
      state.maintenanceView = target;
      updateBrowseReturnButton();
      applyMode('moves');
      setMaintenanceView(target);
      syncBrowseUrl('push');
    },
    '#emptySelectArtistBtn': e => { e.preventDefault(); e.stopPropagation(); focusArtistPicker(); },
    '#scanBtn': startFullScan,
    '#emptyScanBtn': startFullScan,
  });

  const loadPoolsMod = () => import('./views/pools.js');
  bindLazyModalBtn('#activityCenterBtn', () => import('./views/activity_drawer.js'), 'toggleActivityDrawer', {
    errorMsg: t('打开后台任务中心失败'),
  });
  bindLazyModalBtn('#coverWallBtn', () => import('./views/cover_wall.js'), 'openCoverWallModal', {
    getArgs: () => ({
      onSelectArtist: a => {
        const id = a && typeof a === 'object' ? (a.id ?? a.artist_id) : a;
        if (id != null) selectArtist(id);
      },
    }),
    unavailableMsg: t('画师封面墙模块暂不可用'),
    errorMsg: t('画师封面墙加载失败'),
  });
  bindLazyModalBtn('#poolsModalBtn', loadPoolsMod, 'openPoolsModal', {
    getArgs: () => ({
      onSelectPool: selectPool,
      selectedItemIds: Array.from(state.selectedIds || []).map(Number).filter(Number.isFinite),
    }),
    unavailableMsg: t('虚拟画集模块暂不可用'),
    errorMsg: t('虚拟画集模块加载失败'),
  });
  bindLazyModalBtn('#advancedFilterBtn', loadPoolsMod, 'openAdvancedFilterModal', {
    getArgs: () => ({ currentFilters: getCurrentAdvancedFilters(), onApply: f => applyAdvancedFilters(f || {}) }),
    unavailableMsg: t('高级筛选模块暂不可用'),
    errorMsg: t('高级筛选加载失败'),
  });
  bindLazyModalBtn('#tagTaxonomyBtn', loadPoolsMod, 'openTagTaxonomyModal', {
    getArgs: () => ({ onChanged: () => { refreshCurrentView({ reason: 'taxonomy_changed' }).catch(() => {}); } }),
    unavailableMsg: t('标签本体管理模块暂不可用'),
    errorMsg: t('标签本体管理加载失败'),
  });

  window.addEventListener('popstate', restoreBrowseUrl);
  bindLightboxVideoDiagnostics();
  onViewportLayoutChange();
  let resizeRaf = 0;
  window.addEventListener('resize', () => {
    if (resizeRaf) return;
    resizeRaf = requestAnimationFrame(() => {
      resizeRaf = 0;
      setSidebarWidth(state.sidebarWidth, false);
      scheduleJustifiedRelayout();
      onViewportLayoutChange();
    });
  });
  window.addEventListener('gallery:lang', () => {
    updateEditBar();
    renderSidebar();
    renderFolderTree();
    renderToolbar();
    renderArtistLinks();
    renderArtistProfileLinks();
    renderLibraryEmptyState();
    syncSfwToggleButton();
    syncSidebarRailCollapsed();
    notifyActivityStateChange();
    if (!$('#artistDropdown')?.classList.contains('open') && document.activeElement !== $('#artistSearch')) {
      setArtistSearchLabel();
    }
    if (state.mode === 'moves') {
      refreshActiveMaintenanceView({ preserveScroll: true, reason: 'lang' }).catch(() => {});
    }
  });

  bindBrowseSearchAndPicker();

  bindDelegated('#searchOptionsMenu', 'click', [['[data-search-scope]', (btn, e) => {
    e.stopPropagation();
    const prev = state.searchScope;
    setSearchScope(btn.dataset.searchScope);
    if (state.searchScope === prev) return;
    logUiAction('search_change', { search: state.search, scope: state.searchScope, target: state.searchTarget });
    if (!state.search.trim()) { syncBrowseUrl('replace'); return; }
    reloadBrowseItems();
  }]]);
  bindSearchTargetToggle('#tagsOnlyToggle', 'tags');
  bindSearchTargetToggle('#metadataSearchToggle', 'metadata');
  bindDelegated('#duplicateFilesToggle', 'click', [['[data-duplicates]', btn => {
    const dup = btn.dataset.duplicates === 'duplicates';
    if (state.duplicatesOnly === dup) return;
    state.duplicatesOnly = dup;
    updateDuplicateFilesButton();
    reloadBrowseItems();
  }]]);
  bindDelegated('#archiveTriageToggle', 'click', [['[data-triage]', btn => {
    const triage = btn.dataset.triage || 'all';
    if (state.activeTriage === triage) return;
    state.activeTriage = triage;
    syncArchiveTriageToggle();
    reloadBrowseItems();
  }]]);
  bindDelegated('#desktopViewToggle', 'click', [['button[data-view]', btn => {
    $$('#desktopViewToggle button').forEach(b => setPressed(b, b === btn));
    state.view = btn.dataset.view;
    syncBrowseUrl('push');
    renderGrid();
  }]]);
  bindDelegated('#desktopRatioToggle', 'click', [
    ['button[data-card-ratio]', btn => setCardRatio(btn.dataset.cardRatio, true)],
  ]);

  const gridContainer = $('#gridContainer');
  const scrollTopBtn = $('#scrollTopBtn');
  if (gridContainer) {
    gridContainer.addEventListener('scroll', maybeLoadMoreOnScroll, { passive: true });
    if (scrollTopBtn) {
      const activeScrollTarget = () => state.mode === 'moves' ? $('#movePanel') : gridContainer;
      let lastShow = null;
      const syncScrollTop = () => {
        const scroller = activeScrollTarget();
        const show = Boolean(scroller && scroller.scrollTop > 360);
        if (lastShow === show && scrollTopBtn.hidden === !show
            && scrollTopBtn.classList.contains('visible') === show) return;
        lastShow = show;
        scrollTopBtn.hidden = !show;
        scrollTopBtn.classList.toggle('visible', show);
      };
      gridContainer.addEventListener('scroll', syncScrollTop, { passive: true });
      bindOn('#movePanel', 'scroll', syncScrollTop, { passive: true });
      scrollTopBtn.addEventListener('click', () => activeScrollTarget()?.scrollTo({ top: 0, behavior: 'smooth' }));
    }
  }
  window.addEventListener('scroll', maybeLoadMoreOnScroll, { passive: true });

  $('#scanFolderBtn').addEventListener('click', async () => {
    if (!state.currentArtist || !isCurrentScanScopeActive()) return;
    const isFolder = Boolean(state.activeFolder);
    const params = new URLSearchParams({ artist_id: state.currentArtist.id });
    if (state.activeFolder) params.set('folder', state.activeFolder);
    await runBusyAction('scan-context', async () => {
      const r = await API.post('/api/scan/folder?' + params.toString());
      if (r.ok) toast(isFolder ? '文件夹扫描已启动' : '画师扫描已启动', 'success');
      else toast(r.message || '扫描已在运行', 'error');
    }, {
      silentAbort: false,
      onError: e => toast(
        e?.status === 409 ? '扫描已在运行' : (isFolder ? '启动文件夹扫描失败' : '启动画师扫描失败'),
        'error',
      ),
    });
  });

  $('#stopScanBtn').addEventListener('click', async () => {
    if (isBatchArchiveExtracting()) {
      stopBatchArchiveExtraction();
      toast(t('正在停止批量解压，当前压缩包完成后将中断队列'), 'info');
      return;
    }
    await runBusyAction('scan-stop', async () => {
      const r = await API.post('/api/scan/stop');
      toast(r.ok ? '正在停止扫描' : (r.message || '停止失败'), r.ok ? 'success' : 'error');
    }, { silentAbort: false, errorToast: '停止失败' });
  });

  bindEditbarEvents();
  bindMaintenanceGuideDialogIfPresent(document);
  if (state.mode === 'moves') ensureMaintenanceEventsBound().catch(toastMaintenanceRefreshError);

  let inEditTagPicker = false;
  const within = (el, target) => Boolean(el && target && el.contains?.(target));
  document.addEventListener('click', e => {
    inEditTagPicker = within($('#editTagPicker'), e.target) || within($('#editTagPickerSummary'), e.target);
  }, true);
  document.addEventListener('click', e => {
    if (!inEditTagPicker && !within($('#editTagPicker'), e.target)
        && !within($('#editTagPickerSummary'), e.target)) closeEditTagPicker();
    if (!within($('#artistPicker'), e.target) && !within($('#emptySelectArtistBtn'), e.target)) {
      closeArtistDropdown();
    }
    if (!$('#searchControl').contains(e.target)) closeSearchOptions();
  });

  bindGlobalShortcuts();
  bindLightboxControls();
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
    handleLightboxEscape: () => handleLightboxEscape(),
    closeFilterDrawer,
    closeEditTagPicker,
    closeArtistDropdown,
    closeSearchOptions,
    closeMobileHeaderTools,
    exitEditMode: () => setEditMode(false),
  });
}
