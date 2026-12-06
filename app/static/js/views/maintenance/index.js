// Maintenance page shared infrastructure: the active-view request owner, the
// per-view loaders, auto-refresh scheduling, and the view switcher.

import { API } from '../../api.js';
import { state, nextRequestSeq, isCurrentRequestSeq } from '../../store.js';
import { $, $$ } from '../../utils.js';
import { toast, logUiAction } from '../../logging.js';
import { loadHealthSummary, loadHashStatus, deriveHashStatusFromHealth, loadFolderRenameAutoStatus, loadErrorArtistsSummary, loadMlRuntime, loadDimensionBackfillStatus, stopDimensionBackfillPolling, renderHealthSummary, renderHashStatus, renderFolderRenameAutoStatus, renderMlRuntime, renderOverviewActions, renderDimensionBackfillStatus } from './overview.js';
import { renderMovePathSummary, renderMoveCandidates, renderMoveCandidateGroups, renderMoveHistory } from './paths.js';
import { loadArtistFolderMove, loadArchiveWorkbench, renderArtistFolderMove, renderArchiveWorkbench, renderOrganizeScopeArtist, archiveCurrentArtistId } from './organize.js';
import { loadCharacterLibrary, characterImportJobBusy, renderCharacterLibrary, renderCharacterClusterPanel, stopCharacterImportPolling } from './characters.js';
import { loadDownloadsPanel, renderDownloadsPanel, stopDownloadSyncPolling, openDownloadAllWorks } from './downloads.js';
import { loadNetdiskPanel, renderNetdiskPanel, bindNetdiskDispatchArtistCombo } from './netdisk.js';
import { loadOperationLog, loadRecycleBin, renderOperationLog, renderRecycleBin } from './records.js';
import { syncBrowseUrl } from '../../router.js';

export const MAINTENANCE_AUTO_REFRESH_MS = 10000;
export const MAINTENANCE_IDLE_REFRESH_MS = 60000;

let maintenanceAutoRefreshTimer = null;
let maintenanceAutoRefreshInFlight = false;
let activeMaintenanceController = null;
let activeMaintenanceRequest = null;
let maintenanceConsecutiveRefreshFailures = 0;
let pendingInnerScrollRestoreFrame = 0;

// Fast HTML equality cache for maintenance renderers so 10s/60s auto-refresh
// skips no-op `innerHTML` teardown when rendered markup has not changed.
const lastRenderedHtml = new WeakMap();

export function invalidateRenderedHtml(el) {
  if (el) lastRenderedHtml.delete(el);
}

export function setHtmlIfChanged(el, html) {
  if (!el) return false;
  const next = String(html ?? '');
  if (lastRenderedHtml.has(el) && lastRenderedHtml.get(el) === next) {
    // Detect external DOM clearing (`el.innerHTML = ''` or `replaceChildren()`)
    // without serializing DOM in browsers (`firstChild` is O(1)).
    const externallyCleared = next !== '' && (
      'firstChild' in el ? !el.firstChild : !el.innerHTML
    );
    if (!externallyCleared) return false;
  }
  el.innerHTML = next;
  lastRenderedHtml.set(el, next);
  return true;
}

const MAINTENANCE_INNER_SCROLLPORTS = [
  '.download-subscription-list',
  '.download-works-list',
  '.archive-plan-list',
  '.netdisk-job-list',
  '.character-cluster-list',
  '.move-group-list',
  '.move-list',
  '.operation-history-list',
  '.operation-error-list',
  '#characterList',
  '#characterReferenceList',
  '.recycle-bin-list',
];

const MAINTENANCE_FOCUS_ATTRS = [
  'data-character-select',
  'data-download-subscription-mode',
  'data-download-subscription-toggle',
  'data-download-day',
  'data-cluster-name',
  'data-cluster-series',
  'data-cluster-verdict',
  'data-cluster-multi',
  'data-archive-plan-id',
  'data-recycle-id',
  'data-recent-errors-jump',
  'data-maintenance-view',
];

function cancelPendingInnerScrollRestore() {
  if (pendingInnerScrollRestoreFrame && typeof cancelAnimationFrame === 'function') {
    cancelAnimationFrame(pendingInnerScrollRestoreFrame);
  }
  pendingInnerScrollRestoreFrame = 0;
}

function collectMaintenanceDetails() {
  const seen = new Set();
  const list = [];
  const pushAll = nodes => {
    for (const el of nodes || []) {
      if (!el || seen.has(el)) continue;
      // Subscription calendars manage their own persisted open state.
      if (el.classList?.contains?.('download-subscription-calendar-details')) continue;
      seen.add(el);
      list.push(el);
    }
  };
  pushAll($$('#movePanel details'));
  pushAll($$('.health-detail'));
  pushAll($$('.error-lines'));
  return list;
}

function maintenanceDetailsKey(el, index) {
  if (el.id) return `id:${el.id}`;
  const planHost = el.closest?.('[data-archive-plan-id]');
  if (planHost?.dataset?.archivePlanId) {
    return `plan:${planHost.dataset.archivePlanId}:${el.className || ''}`;
  }
  if (el.classList?.contains?.('health-detail')) {
    const card = el.closest?.('.status-card');
    const heading = card?.querySelector?.('b')?.textContent?.trim() || '';
    return heading ? `health-detail:${heading}` : `health-detail:#${index}`;
  }
  if (el.classList?.contains?.('error-lines')) {
    return `error-lines:#${index}`;
  }
  return `details:${el.className || ''}:#${index}`;
}

function focusSelectorForElement(el) {
  if (!el || el === document.body || el === document.documentElement) return null;
  if (el.id) return `#${String(el.id).replace(/([^A-Za-z0-9_-])/g, '\\$1')}`;
  for (const attr of MAINTENANCE_FOCUS_ATTRS) {
    const val = el.getAttribute?.(attr);
    if (val != null && val !== '') {
      return `[${attr}="${String(val).replace(/["\\]/g, '\\$&')}"]`;
    }
  }
  return null;
}

function snapshotMaintenanceUiState() {
  const scrollports = [];
  for (const selector of MAINTENANCE_INNER_SCROLLPORTS) {
    const nodes = selector.startsWith('#')
      ? (($(selector) ? [$(selector)] : []))
      : Array.from($$(selector) || []);
    nodes.forEach((node, index) => {
      if (node && typeof node.scrollTop === 'number' && node.scrollTop > 0) {
        scrollports.push({selector, index, scrollTop: node.scrollTop});
      }
    });
  }

  const openDetails = new Set();
  const detailsList = collectMaintenanceDetails();
  detailsList.forEach((el, index) => {
    if (el.open) openDetails.add(maintenanceDetailsKey(el, index));
  });

  let focus = null;
  const active = typeof document !== 'undefined' ? document.activeElement : null;
  const panel = $('#movePanel');
  if (active && active !== document.body && active !== document.documentElement) {
    const inPanel = !panel || typeof panel.contains !== 'function' || panel.contains(active);
    if (inPanel) {
      const selector = focusSelectorForElement(active);
      let selectionStart = null;
      let selectionEnd = null;
      try {
        if (typeof active.selectionStart === 'number') selectionStart = active.selectionStart;
        if (typeof active.selectionEnd === 'number') selectionEnd = active.selectionEnd;
      } catch (_) {}
      focus = {el: active, selector, selectionStart, selectionEnd};
    }
  }
  return {scrollports, openDetails, focus};
}

function applyScrollportsSnapshot(scrollports) {
  for (const entry of scrollports) {
    const node = entry.selector.startsWith('#')
      ? $(entry.selector)
      : (Array.from($$(entry.selector) || [])[entry.index] || null);
    if (node && typeof node.scrollTop === 'number') {
      node.scrollTop = entry.scrollTop;
    }
  }
}

function restoreMaintenanceUiState(snapshot) {
  if (!snapshot) return;
  if (snapshot.openDetails.size > 0) {
    const detailsList = collectMaintenanceDetails();
    detailsList.forEach((el, index) => {
      if (snapshot.openDetails.has(maintenanceDetailsKey(el, index))) {
        el.open = true;
      }
    });
  }
  if (snapshot.scrollports.length > 0) {
    applyScrollportsSnapshot(snapshot.scrollports);
    cancelPendingInnerScrollRestore();
    if (typeof requestAnimationFrame === 'function') {
      pendingInnerScrollRestoreFrame = requestAnimationFrame(() => {
        pendingInnerScrollRestoreFrame = 0;
        applyScrollportsSnapshot(snapshot.scrollports);
      });
    }
  }
  if (snapshot.focus) {
    const {el, selector, selectionStart, selectionEnd} = snapshot.focus;
    const lostFocus = el.isConnected === false
      || (typeof document !== 'undefined' && document.activeElement !== el);
    if (lostFocus && selector) {
      const replacement = $(selector);
      if (replacement && typeof replacement.focus === 'function') {
        try {
          replacement.focus({preventScroll: true});
        } catch (_) {
          replacement.focus();
        }
        if (
          typeof selectionStart === 'number'
          && typeof selectionEnd === 'number'
          && typeof replacement.setSelectionRange === 'function'
        ) {
          try {
            replacement.setSelectionRange(selectionStart, selectionEnd);
          } catch (_) {}
        }
      }
    }
  }
}

// Scroll capture/restore stays eagerly loaded (shared.js) so artist switches
// can read the panel offset before this lazy workbench module has loaded; the
// functions are re-exported here for existing importers.
import { movePanelScrollTop, restoreMovePanelScroll } from './shared.js';

export { movePanelScrollTop, restoreMovePanelScroll };

export async function loadMoveWorkbench(options = {}) {
  return refreshActiveMaintenanceView(options);
}

function abortActiveMaintenanceRequest() {
  if (!activeMaintenanceRequest && !activeMaintenanceController) return;
  const controller = activeMaintenanceRequest ? activeMaintenanceRequest.controller : activeMaintenanceController;
  if (controller) controller.abort();
  activeMaintenanceRequest = null;
  activeMaintenanceController = null;
}

const maintenanceLoaders = {
  overview: async loadOptions => {
    const fetchOptions = loadOptions.signal ? {signal: loadOptions.signal} : {};
    // Fold the lightweight pending-move count into Overview's parallel wave.
    const pendingPromise = API.get(
      '/api/move-candidates?status=pending&hide_grouped=true&limit=1&offset=0',
      fetchOptions
    ).then(
      pending => {
        state.movePendingTotal = pending.total ?? 0;
        state.moveWaitingHashCount = pending.waiting_hash_count || 0;
      },
      e => {
        if (isAbortError(e)) throw e;
        // Keep last known counts if the overview card request fails.
      }
    );
    const [health] = await Promise.all([
      loadHealthSummary(loadOptions),
      loadFolderRenameAutoStatus(loadOptions),
      loadErrorArtistsSummary(loadOptions),
      loadMlRuntime(loadOptions),
      loadDimensionBackfillStatus(loadOptions),
      pendingPromise,
    ]);
    // Reuse `/api/health`'s embedded hash status when equivalent instead of
    // firing a redundant full-table `/api/hash/status` count on every tick.
    const derivedHash = deriveHashStatusFromHealth(health);
    if (derivedHash) {
      state.hashStatus = derivedHash;
    } else {
      await loadHashStatus(loadOptions);
    }
  },
  paths: async loadOptions => {
    // P3 修改方向 7: loading/refreshing the 待判断 list is strictly read-only;
    // auto-resolve stays behind its explicit button and the background
    // scan/hash workers keep their own responsibilities.
    const fetchOptions = loadOptions.signal ? {signal: loadOptions.signal} : {};
    const [pending, groups, applied, hashStatus] = await Promise.all([
      API.get('/api/move-candidates?status=pending&hide_grouped=true&limit=500&offset=0', fetchOptions),
      API.get('/api/move-candidates/groups?status=pending', fetchOptions),
      API.get('/api/move-history?status=applied&limit=80&offset=0', fetchOptions),
      API.get('/api/hash/status', fetchOptions),
    ]);
    state.moveCandidates = pending.candidates || [];
    state.movePendingTotal = pending.total ?? state.moveCandidates.length;
    state.moveCandidateGroups = groups.groups || [];
    state.moveWaitingHashCount = pending.waiting_hash_count || 0;
    state.moveHistory = applied.history || [];
    state.moveHistoryTotal = Number(applied.total ?? state.moveHistory.length);
    state.moveHistoryHasMore = applied.has_more === true;
    state.moveHistoryLimit = Number(applied.limit ?? state.moveHistory.length);
    state.hashStatus = hashStatus;
  },
  organize: async loadOptions => {
    await Promise.all([
      loadArtistFolderMove(loadOptions),
      loadArchiveWorkbench(loadOptions),
    ]);
  },
  characters: async loadOptions => {
    await Promise.all([
      loadCharacterLibrary(loadOptions),
    ]);
  },
  downloads: async loadOptions => {
    // The netdisk panel is a sibling of the subscription panel under 下载, so
    // it rides the same refresh. Its own loader swallows failures: a bridge that
    // was never configured must not blank the settings the user is editing.
    await Promise.all([loadDownloadsPanel(loadOptions), loadNetdiskPanel(loadOptions)]);
  },
  records: async loadOptions => {
    await Promise.all([
      loadOperationLog(loadOptions),
      loadRecycleBin(loadOptions),
    ]);
  },
};

function activeMaintenanceViewHasActiveWork() {
  if (state.healthSummary && state.healthSummary.initializing) {
    return true;
  }
  const view = state.maintenanceView || 'overview';
  const hashWorker = state.hashStatus && state.hashStatus.worker ? state.hashStatus.worker : {};
  const scan = (state.lastScanState && state.lastScanState.status === 'scanning')
    ? state.lastScanState
    : (state.healthSummary && state.healthSummary.scan ? state.healthSummary.scan : state.lastScanState);
  if (view === 'overview') {
    // Model/CUDA runtime background download counts as active work so the
    // maintenance page keeps its short polling interval while preparing.
    return Boolean(
      (state.mlRuntimeStatus && state.mlRuntimeStatus.download_in_progress)
      || (state.mlRuntimeStatus?.model_status?.state === 'downloading')
      || (state.mlRuntimeStatus?.cuda_status?.state === 'downloading')
    );
  }
  if (view === 'paths') {
    return Boolean((scan && scan.status === 'scanning') || hashWorker.thread_alive);
  }
  if (view === 'characters') {
    return characterImportJobBusy();
  }
  if (view === 'downloads') {
    // A running sync round is active work; keep the panel on the short tick so
    // the result shows up as soon as the round finishes.
    if (state.downloadSyncStatus && state.downloadSyncStatus.running) return true;
    // A task the bridge is still working on is the same: the plan's 10s tick is
    // for installs with active tasks, and the idle 60s is for ones without.
    return (Array.isArray(state.netdiskJobs) ? state.netdiskJobs : []).some(job =>
      job.state === 'submitted' || job.state === 'issued');
  }
  return false;
}

export function maintenanceRefreshDelayMs() {
  return activeMaintenanceViewHasActiveWork() ? MAINTENANCE_AUTO_REFRESH_MS : MAINTENANCE_IDLE_REFRESH_MS;
}

export function syncMaintenanceTabBadges() {
  const pathsTab = $('.maintenance-view-tabs [data-maintenance-view="paths"]');
  if (pathsTab) {
    const pendingPaths = Number(state.movePendingTotal || 0);
    if (pendingPaths > 0) pathsTab.dataset.badge = String(pendingPaths);
    else delete pathsTab.dataset.badge;
  }
  const organizeTab = $('.maintenance-view-tabs [data-maintenance-view="organize"]');
  if (organizeTab) {
    const plans = Array.isArray(state.archivePlans) ? state.archivePlans : [];
    const pendingPlans = plans.filter(p => p && p.status !== 'executed' && p.status !== 'reverted').length;
    if (pendingPlans > 0) organizeTab.dataset.badge = String(pendingPlans);
    else delete organizeTab.dataset.badge;
  }
}

function renderActiveMaintenanceView(view) {
  const uiSnapshot = snapshotMaintenanceUiState();
  try {
    syncMaintenanceTabBadges();
    if (view === 'overview') {
      renderHealthSummary();
      renderHashStatus();
      renderFolderRenameAutoStatus();
      renderMlRuntime();
      renderDimensionBackfillStatus();
      renderOverviewActions();
      return;
    }
    if (view === 'paths') {
      renderMovePathSummary();
      renderHashStatus();
      renderMoveCandidateGroups();
      renderMoveCandidates();
      renderMoveHistory();
      return;
    }
    if (view === 'organize') {
      renderArtistFolderMove();
      renderArchiveWorkbench();
      return;
    }
    if (view === 'characters') {
      renderCharacterLibrary();
      return;
    }
    if (view === 'downloads') {
      renderDownloadsPanel();
      renderNetdiskPanel();
      return;
    }
    if (view === 'records') {
      renderOperationLog();
      renderRecycleBin();
    }
  } finally {
    restoreMaintenanceUiState(uiSnapshot);
  }
}

// The organize view is artist-scoped: its loaders read the current artist's
// archive rules and plans. Reusing a request across an artist switch would keep
// the previous artist's workbench on screen and never load the new artist, so
// the request reuse key carries the artist scope for that view. The other views
// load global data and keep a view-only key.
function maintenanceRequestScope(view) {
  return view === 'organize' ? String(archiveCurrentArtistId()) : '';
}

export async function refreshActiveMaintenanceView(options = {}) {
  const view = options.view || state.maintenanceView || 'overview';
  const scope = maintenanceRequestScope(view);
  if (activeMaintenanceRequest && activeMaintenanceRequest.view === view && activeMaintenanceRequest.scope === scope) {
    // Reusing the in-flight request must still serve this caller's scroll
    // intent. The capture happens here, not before this branch: a value taken
    // earlier belonged to the older request, which restores its own position,
    // so this caller's restore never ran and the panel kept a stale scroll.
    const reused = activeMaintenanceRequest.promise;
    if (!options.preserveScroll) return activeMaintenanceRequest.promise;
    return reused.then(() => restoreMovePanelScroll(movePanelScrollTop()));
  }
  const preservedScrollTop = options.preserveScroll ? movePanelScrollTop() : null;
  const seq = nextRequestSeq('maintenanceLoadSeq');
  abortActiveMaintenanceRequest();
  const controller = new AbortController();
  activeMaintenanceController = controller;
  const signal = controller.signal;
  const request = {view, scope, controller, promise: null};
  const loadOptions = {...options, signal, render: false, maintenanceSeq: seq};
  activeMaintenanceRequest = request;
  request.promise = (async () => {
    try {
      const loader = maintenanceLoaders[view] || maintenanceLoaders.overview;
      await loader(loadOptions);
      if (!isCurrentRequestSeq('maintenanceLoadSeq', seq)) return;
      renderActiveMaintenanceView(view);
      maintenanceConsecutiveRefreshFailures = 0;
      restoreMovePanelScroll(preservedScrollTop);
    } catch (e) {
      if (isAbortError(e)) return;
      throw e;
    } finally {
      if (activeMaintenanceRequest === request) {
        activeMaintenanceRequest = null;
      }
      if (activeMaintenanceController === controller) {
        activeMaintenanceController = null;
      }
    }
  })();
  return request.promise;
}

async function refreshMoveWorkbenchAutomatically() {
  if (state.mode !== 'moves' || document.hidden || maintenanceAutoRefreshInFlight) {
    scheduleMaintenanceAutoRefresh();
    return;
  }
  maintenanceAutoRefreshInFlight = true;
  try {
    await refreshActiveMaintenanceView({preserveScroll: true, reason: 'auto'});
  } catch (e) {
    if (!isAbortError(e)) {
      maintenanceConsecutiveRefreshFailures += 1;
      if (maintenanceConsecutiveRefreshFailures === 3) {
        toast('维护页面自动刷新失败，稍后会继续尝试', 'error');
      }
    }
  } finally {
    maintenanceAutoRefreshInFlight = false;
    scheduleMaintenanceAutoRefresh();
  }
}

export function scheduleMaintenanceAutoRefresh() {
  if (maintenanceAutoRefreshTimer) clearTimeout(maintenanceAutoRefreshTimer);
  maintenanceAutoRefreshTimer = null;
  if (state.mode !== 'moves' || document.hidden) return;
  maintenanceAutoRefreshTimer = setTimeout(refreshMoveWorkbenchAutomatically, maintenanceRefreshDelayMs());
}

export function startMaintenanceAutoRefresh() {
  if (maintenanceAutoRefreshTimer) {
    clearTimeout(maintenanceAutoRefreshTimer);
    maintenanceAutoRefreshTimer = null;
  }
  scheduleMaintenanceAutoRefresh();
}

export function stopMaintenanceAutoRefresh() {
  abortActiveMaintenanceRequest();
  cancelPendingInnerScrollRestore();
  stopDownloadSyncPolling();
  stopCharacterImportPolling();
  stopDimensionBackfillPolling();
  if (!maintenanceAutoRefreshTimer) return;
  clearTimeout(maintenanceAutoRefreshTimer);
  maintenanceAutoRefreshTimer = null;
}

function maintenanceAvailableViews() {
  return [...$$('.maintenance-view-panel[data-maintenance-view-panel]')]
    .map(panel => panel.dataset.maintenanceViewPanel)
    .filter(Boolean);
}

export function setMaintenanceView(view, options = {}) {
  const maintenanceViews = maintenanceAvailableViews();
  const selected = maintenanceViews.includes(view) ? view : 'overview';
  state.maintenanceView = selected;
  $$('.maintenance-view-tabs [data-maintenance-view]').forEach(btn => {
    const active = btn.dataset.maintenanceView === selected;
    btn.classList.toggle('active', active);
    btn.setAttribute('aria-selected', active ? 'true' : 'false');
    if (active) {
      const activeTab = btn;
      activeTab.scrollIntoView({block: 'nearest', inline: 'center'});
    }
  });
  $$('.maintenance-view-panel[data-maintenance-view-panel]').forEach(panel => {
    const active = panel.dataset.maintenanceViewPanel === selected;
    panel.hidden = !active;
    panel.classList.toggle('active', active);
  });
  // Leaving the downloads tab must stop its sync poll: the panel is hidden, so
  // nobody can see the updates, and `activeMaintenanceViewHasActiveWork` has
  // already stopped treating the running round as active work for this view.
  // Without this the poll keeps hitting /api/pawchive/status every 2s for up to
  // SYNC_POLL_MAX ticks after the user has navigated away.
  if (selected !== 'downloads') stopDownloadSyncPolling();
  // Same reason for the character import poll (1s): the 角色 panel is hidden, so
  // the progress it reports is invisible, and its own stop paths only run when
  // the job ends or five polls fail in a row.
  if (selected !== 'characters') stopCharacterImportPolling();
  if (selected !== 'overview') stopDimensionBackfillPolling();
  // 全部作品 is read when the panel is shown, not on every auto-refresh tick:
  // it is a paged list the user is building a selection in. The call is
  // fire-and-forget because the view renders from store state, and its own error
  // state is where a failure shows.
  if (selected === 'downloads') {
    bindNetdiskDispatchArtistCombo();
    openDownloadAllWorks().catch(() => {});
  }
  if (selected === 'organize') {
    renderOrganizeScopeArtist();
    const workbenchPanel = $('#archiveWorkbenchPanel');
    if (workbenchPanel && !workbenchPanel.open) {
      workbenchPanel.open = true;
    }
  }
  if (selected === 'characters') {
    renderCharacterClusterPanel();
  }
  if (selected === 'paths') {
    const target = $('.maintenance-workbench');
    if (target && options.scrollToWorkbench) {
      requestAnimationFrame(() => {
        target.scrollIntoView({block: 'start', behavior: 'smooth'});
      });
    }
  }
  if (state.mode === 'moves' && options.syncUrl !== false) {
    syncBrowseUrl(options.history || 'replace');
  }
}

export function handleMaintenanceJump(jump) {
  if (jump === 'paths') {
    setMaintenanceView('paths', {scrollToWorkbench: true});
    loadMoveWorkbench({view: 'paths'}).catch(() => {});
    return;
  }
  if (jump === 'organize') {
    setMaintenanceView('organize');
    loadMoveWorkbench({view: 'organize'}).catch(() => {});
    return;
  }
  if (jump === 'history') {
    setMaintenanceView('records');
    loadMoveWorkbench({view: 'records'}).catch(() => {});
    return;
  }
  if (jump === 'characters') {
    setMaintenanceView('characters');
    loadMoveWorkbench({view: 'characters'}).catch(() => {});
    return;
  }
  if (jump === 'downloads') {
    setMaintenanceView('downloads');
    loadMoveWorkbench({view: 'downloads'}).catch(() => {});
    return;
  }
}

function isAbortError(error) {
  return Boolean(error && (error.name === 'AbortError' || error.code === 20));
}

// The maintenance tab edge fade lives with the tab strip's scroll handling.
export function syncMaintenanceTabsEdge() {
  const maintenanceTabs = $('.maintenance-view-tabs');
  if (!maintenanceTabs || maintenanceTabs.clientWidth === 0) return;
  const atEnd = maintenanceTabs.scrollLeft + maintenanceTabs.clientWidth
    >= maintenanceTabs.scrollWidth - 2;
  if (atEnd) maintenanceTabs.dataset.scrolledEnd = '';
  else delete maintenanceTabs.dataset.scrolledEnd;
}
