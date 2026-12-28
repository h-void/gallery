// Maintenance page shared infrastructure: the active-view request owner,
// per-view loaders, auto-refresh scheduling, and the view switcher.

import { API } from '../../api.js';
import { state, nextRequestSeq, isCurrentRequestSeq } from '../../store.js';
import { $, $$, isAbortError, setHtmlIfChanged } from '../../utils.js';
import { toast } from '../../logging.js';
import { t } from '../../i18n.js';
import { createLazyFacade, movePanelScrollTop, restoreMovePanelScroll } from './shared.js';
import {
  loadHealthSummary,
  loadHashStatus,
  deriveHashStatusFromHealth,
  loadFolderRenameAutoStatus,
  loadErrorArtistsSummary,
  loadMlRuntime,
  loadDimensionBackfillStatus,
  stopDimensionBackfillPolling,
  renderHealthSummary,
  renderHashStatus,
  renderFolderRenameAutoStatus,
  renderMlRuntime,
  renderOverviewActions,
  renderDimensionBackfillStatus,
} from './overview.js';
import {
  renderMovePathSummary, renderMoveCandidates, renderMoveCandidateGroups, renderMoveHistory,
} from './paths.js';
import {
  loadArtistFolderMove, loadArchiveWorkbench, triggerOrganizeSafetyPrimitivesRefresh,
  renderArtistFolderMove, renderArchiveWorkbench, renderOrganizeScopeArtist,
  renderOrganizeSafetyPrimitives, hasActiveColdStorageJobs, archiveCurrentArtistId,
} from './organize.js';
import {
  loadCharacterLibrary, characterImportJobBusy, renderCharacterLibrary,
  renderCharacterClusterPanel, stopCharacterImportPolling,
} from './characters.js';
import {
  loadDownloadsPanel, renderDownloadsPanel, stopDownloadSyncPolling, openDownloadAllWorks,
} from './downloads.js';
import { loadNetdiskPanel, renderNetdiskPanel, bindNetdiskDispatchArtistCombo } from './netdisk.js';
import { loadOperationLog, loadRecycleBin, renderOperationLog, renderRecycleBin } from './records.js';
import { syncBrowseUrl, startBootGateWatch, stopBootGateWatch } from '../../router.js';

export { movePanelScrollTop, restoreMovePanelScroll, setHtmlIfChanged };

export const MAINTENANCE_AUTO_REFRESH_MS = 10000;
export const MAINTENANCE_IDLE_REFRESH_MS = 60000;

let maintenanceAutoRefreshTimer = null;
let maintenanceAutoRefreshInFlight = false;
let activeMaintenanceController = null;
let activeMaintenanceRequest = null;
let maintenanceConsecutiveRefreshFailures = 0;
let pendingInnerScrollRestoreFrame = 0;
let insightsUnavailable = false;

const automationFacade = createLazyFacade(() => import('./automation.js'));
const insightsFacade = createLazyFacade(() => import('./insights.js'), {
  onLoad() { insightsUnavailable = false; },
});

export function invalidateRenderedHtml(el) {
  if (el) delete el.__lastRenderedHtml;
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
  for (const sel of ['#movePanel details', '.health-detail', '.error-lines']) {
    for (const el of $$(sel) || []) {
      if (!el || seen.has(el) || el.classList?.contains?.('download-subscription-calendar-details')) continue;
      seen.add(el);
      list.push(el);
    }
  }
  return list;
}

function maintenanceDetailsKey(el, index) {
  if (el.id) return `id:${el.id}`;
  const planHost = el.closest?.('[data-archive-plan-id]');
  if (planHost?.dataset?.archivePlanId) return `plan:${planHost.dataset.archivePlanId}:${el.className || ''}`;
  if (el.classList?.contains?.('health-detail')) {
    const heading = el.closest?.('.status-card')?.querySelector?.('b')?.textContent?.trim() || '';
    return heading ? `health-detail:${heading}` : `health-detail:#${index}`;
  }
  if (el.classList?.contains?.('error-lines')) return `error-lines:#${index}`;
  return `details:${el.className || ''}:#${index}`;
}

function focusSelectorForElement(el) {
  if (!el || el === document.body || el === document.documentElement) return null;
  if (el.id) return `#${String(el.id).replace(/([^A-Za-z0-9_-])/g, '\\$1')}`;
  for (const attr of MAINTENANCE_FOCUS_ATTRS) {
    const val = el.getAttribute?.(attr);
    if (val != null && val !== '') return `[${attr}="${String(val).replace(/["\\]/g, '\\$&')}"]`;
  }
  return null;
}

function snapshotMaintenanceUiState() {
  const scrollports = [];
  for (const selector of MAINTENANCE_INNER_SCROLLPORTS) {
    const nodes = selector.startsWith('#') ? ($(selector) ? [$(selector)] : []) : Array.from($$(selector) || []);
    nodes.forEach((node, index) => {
      if (node && typeof node.scrollTop === 'number' && node.scrollTop > 0) {
        scrollports.push({ selector, index, scrollTop: node.scrollTop });
      }
    });
  }
  const openDetails = new Set();
  collectMaintenanceDetails().forEach((el, index) => {
    if (el.open) openDetails.add(maintenanceDetailsKey(el, index));
  });
  let focus = null;
  const active = typeof document !== 'undefined' ? document.activeElement : null;
  const panel = $('#movePanel');
  if (active && active !== document.body && active !== document.documentElement
      && (!panel || typeof panel.contains !== 'function' || panel.contains(active))) {
    let selectionStart = null;
    let selectionEnd = null;
    try {
      if (typeof active.selectionStart === 'number') selectionStart = active.selectionStart;
      if (typeof active.selectionEnd === 'number') selectionEnd = active.selectionEnd;
    } catch {}
    focus = { el: active, selector: focusSelectorForElement(active), selectionStart, selectionEnd };
  }
  return { scrollports, openDetails, focus };
}

function applyScrollportsSnapshot(scrollports) {
  for (const entry of scrollports) {
    const node = entry.selector.startsWith('#')
      ? $(entry.selector)
      : (Array.from($$(entry.selector) || [])[entry.index] || null);
    if (node && typeof node.scrollTop === 'number') node.scrollTop = entry.scrollTop;
  }
}

function restoreMaintenanceUiState(snapshot) {
  if (!snapshot) return;
  if (snapshot.openDetails.size > 0) {
    collectMaintenanceDetails().forEach((el, index) => {
      if (snapshot.openDetails.has(maintenanceDetailsKey(el, index))) el.open = true;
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
    const { el, selector, selectionStart, selectionEnd } = snapshot.focus;
    const lostFocus = el.isConnected === false || (typeof document !== 'undefined' && document.activeElement !== el);
    const replacement = lostFocus && selector ? $(selector) : null;
    if (replacement && typeof replacement.focus === 'function') {
      try { replacement.focus({ preventScroll: true }); } catch { replacement.focus(); }
      if (typeof selectionStart === 'number' && typeof selectionEnd === 'number'
          && typeof replacement.setSelectionRange === 'function') {
        try { replacement.setSelectionRange(selectionStart, selectionEnd); } catch {}
      }
    }
  }
}

export async function loadMoveWorkbench(options = {}) {
  return refreshActiveMaintenanceView(options);
}

function abortActiveMaintenanceRequest() {
  if (!activeMaintenanceRequest && !activeMaintenanceController) return;
  (activeMaintenanceRequest ? activeMaintenanceRequest.controller : activeMaintenanceController)?.abort();
  activeMaintenanceRequest = null;
  activeMaintenanceController = null;
}

const maintenanceLoaders = {
  overview: async outerOptions => {
    const outerSignal = outerOptions.signal;
    const subController = typeof AbortController === 'function' ? new AbortController() : null;
    const onOuterAbort = () => subController?.abort();
    if (outerSignal && subController) {
      if (outerSignal.aborted) subController.abort();
      else outerSignal.addEventListener('abort', onOuterAbort, { once: true });
    }
    const subSignal = subController ? subController.signal : outerSignal;
    const loadOptions = subSignal ? { ...outerOptions, signal: subSignal } : outerOptions;
    const fetchOptions = subSignal ? { signal: subSignal } : {};
    const swallowSubAbort = promise => promise.catch(e => {
      if (isAbortError(e) && !outerSignal?.aborted) return null;
      throw e;
    });
    const pendingPromise = swallowSubAbort(
      API.get('/api/move-candidates?status=pending&hide_grouped=true&limit=1&offset=0', fetchOptions).then(
        pending => {
          state.movePendingTotal = pending.total ?? 0;
          state.moveWaitingHashCount = pending.waiting_hash_count || 0;
        },
        e => { if (isAbortError(e)) throw e; },
      ),
    );
    const subTasks = [
      swallowSubAbort(loadFolderRenameAutoStatus(loadOptions)),
      swallowSubAbort(loadErrorArtistsSummary(loadOptions)),
      swallowSubAbort(loadMlRuntime(loadOptions)),
      swallowSubAbort(loadDimensionBackfillStatus(loadOptions)),
      pendingPromise,
    ];
    try {
      const health = await loadHealthSummary(outerOptions);
      if (health && health.initializing === true) {
        subController?.abort();
        state.hashStatus = { initializing: true };
        state.mlRuntimeStatus = { initializing: true };
        state.dimensionBackfill = { running: false, complete: false, initializing: true };
        state.errorArtistsTotal = null;
        startBootGateWatch(health);
        await Promise.allSettled(subTasks);
        return;
      }
      if (state.bootInitializing) {
        stopBootGateWatch();
        state.bootInitializing = null;
      }
      await Promise.all(subTasks);
      const derivedHash = deriveHashStatusFromHealth(health);
      if (derivedHash) state.hashStatus = derivedHash;
      else await loadHashStatus(outerOptions);
    } finally {
      if (outerSignal && subController) outerSignal.removeEventListener('abort', onOuterAbort);
    }
  },
  paths: async loadOptions => {
    const fetchOptions = loadOptions.signal ? { signal: loadOptions.signal } : {};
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
  organize: loadOptions => Promise.all([loadArtistFolderMove(loadOptions), loadArchiveWorkbench(loadOptions)]),
  characters: loadOptions => loadCharacterLibrary(loadOptions),
  downloads: loadOptions => Promise.all([loadDownloadsPanel(loadOptions), loadNetdiskPanel(loadOptions)]),
  records: loadOptions => Promise.all([loadOperationLog(loadOptions), loadRecycleBin(loadOptions)]),
  automation: async loadOptions => (await automationFacade.load()).loadAutomationWorkbench(loadOptions),
  insights: async loadOptions => {
    try {
      const mod = await insightsFacade.load();
      if (mod && typeof mod.loadInsightsWorkbench === 'function') await mod.loadInsightsWorkbench(loadOptions);
    } catch {
      insightsUnavailable = true;
    }
  },
};

const VIEW_RENDERERS = {
  overview: () => {
    renderHealthSummary();
    renderHashStatus();
    renderFolderRenameAutoStatus();
    renderMlRuntime();
    renderDimensionBackfillStatus();
    renderOverviewActions();
  },
  paths: () => {
    renderMovePathSummary();
    renderHashStatus();
    renderMoveCandidateGroups();
    renderMoveCandidates();
    renderMoveHistory();
  },
  organize: () => {
    renderArtistFolderMove();
    renderArchiveWorkbench();
    renderOrganizeSafetyPrimitives();
    triggerOrganizeSafetyPrimitivesRefresh();
  },
  characters: () => renderCharacterLibrary(),
  downloads: () => { renderDownloadsPanel(); renderNetdiskPanel(); },
  records: () => { renderOperationLog(); renderRecycleBin(); },
  automation: () => automationFacade.get()?.renderAutomationWorkbench(),
  insights: () => {
    const container = $('#insightsWorkbenchRoot');
    if (!container) return;
    const mod = insightsFacade.get();
    if (mod && typeof mod.renderInsightsPanel === 'function') {
      mod.renderInsightsPanel(container);
    } else if (insightsUnavailable) {
      setHtmlIfChanged(
        container,
        `<div class="maintenance-card status-card status-muted move-empty small">${t('洞察与迁移模块暂不可用')}</div>`,
      );
    }
  },
};

function activeMaintenanceViewHasActiveWork() {
  if (state.healthSummary?.initializing) return true;
  const view = state.maintenanceView || 'overview';
  const hashWorker = state.hashStatus?.worker || {};
  const scan = state.lastScanState?.status === 'scanning'
    ? state.lastScanState
    : (state.healthSummary?.scan || state.lastScanState);
  const ml = state.mlRuntimeStatus;
  if (view === 'overview') {
    return Boolean(ml?.download_in_progress || ml?.model_status?.state === 'downloading'
      || ml?.cuda_status?.state === 'downloading');
  }
  if (view === 'paths') return Boolean(scan?.status === 'scanning' || hashWorker.thread_alive);
  if (view === 'organize') return hasActiveColdStorageJobs();
  if (view === 'characters') return characterImportJobBusy();
  if (view === 'downloads') {
    if (state.downloadSyncStatus?.running) return true;
    return (Array.isArray(state.netdiskJobs) ? state.netdiskJobs : [])
      .some(job => job.state === 'submitted' || job.state === 'issued');
  }
  return false;
}

export function maintenanceRefreshDelayMs() {
  return activeMaintenanceViewHasActiveWork() ? MAINTENANCE_AUTO_REFRESH_MS : MAINTENANCE_IDLE_REFRESH_MS;
}

export function syncMaintenanceTabBadges() {
  const counts = [
    ['paths', Number(state.movePendingTotal || 0)],
    ['organize', (Array.isArray(state.archivePlans) ? state.archivePlans : [])
      .filter(p => p && p.status !== 'executed' && p.status !== 'reverted').length],
    ['automation', (Array.isArray(state.mcpApprovals) ? state.mcpApprovals : [])
      .filter(a => a && a.status === 'pending').length],
  ];
  for (const [view, count] of counts) {
    const tab = $(`.maintenance-view-tabs [data-maintenance-view="${view}"]`);
    if (!tab) continue;
    if (count > 0) tab.dataset.badge = String(count);
    else delete tab.dataset.badge;
  }
}

function renderActiveMaintenanceView(view) {
  const uiSnapshot = snapshotMaintenanceUiState();
  try {
    syncMaintenanceTabBadges();
    VIEW_RENDERERS[view]?.();
  } finally {
    restoreMaintenanceUiState(uiSnapshot);
  }
}

function maintenanceRequestScope(view) {
  return view === 'organize' ? String(archiveCurrentArtistId()) : '';
}

export async function refreshActiveMaintenanceView(options = {}) {
  const view = options.view || state.maintenanceView || 'overview';
  const scope = maintenanceRequestScope(view);
  if (activeMaintenanceRequest && activeMaintenanceRequest.view === view && activeMaintenanceRequest.scope === scope) {
    const reused = activeMaintenanceRequest.promise;
    return options.preserveScroll ? reused.then(() => restoreMovePanelScroll(movePanelScrollTop())) : reused;
  }
  const preservedScrollTop = options.preserveScroll ? movePanelScrollTop() : null;
  const seq = nextRequestSeq('maintenanceLoadSeq');
  abortActiveMaintenanceRequest();
  const controller = new AbortController();
  activeMaintenanceController = controller;
  const request = { view, scope, controller, promise: null };
  const loadOptions = { ...options, signal: controller.signal, render: false, maintenanceSeq: seq };
  activeMaintenanceRequest = request;
  request.promise = (async () => {
    try {
      await (maintenanceLoaders[view] || maintenanceLoaders.overview)(loadOptions);
      if (!isCurrentRequestSeq('maintenanceLoadSeq', seq)) return;
      renderActiveMaintenanceView(view);
      maintenanceConsecutiveRefreshFailures = 0;
      restoreMovePanelScroll(preservedScrollTop);
    } catch (e) {
      if (isAbortError(e)) return;
      throw e;
    } finally {
      if (activeMaintenanceRequest === request) activeMaintenanceRequest = null;
      if (activeMaintenanceController === controller) activeMaintenanceController = null;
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
    await refreshActiveMaintenanceView({ preserveScroll: true, reason: 'auto' });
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

export function setMaintenanceView(view, options = {}) {
  const panels = [...$$('.maintenance-view-panel[data-maintenance-view-panel]')];
  const available = panels.map(panel => panel.dataset.maintenanceViewPanel).filter(Boolean);
  const selected = available.includes(view) ? view : 'overview';
  state.maintenanceView = selected;
  $$('.maintenance-view-tabs [data-maintenance-view]').forEach(btn => {
    const active = btn.dataset.maintenanceView === selected;
    btn.classList.toggle('active', active);
    btn.setAttribute('aria-selected', active ? 'true' : 'false');
    if (active) btn.scrollIntoView({ block: 'nearest', inline: 'center' });
  });
  panels.forEach(panel => {
    const active = panel.dataset.maintenanceViewPanel === selected;
    panel.hidden = !active;
    panel.classList.toggle('active', active);
  });
  if (selected !== 'downloads') stopDownloadSyncPolling();
  if (selected !== 'characters') stopCharacterImportPolling();
  if (selected !== 'overview') stopDimensionBackfillPolling();
  if (selected === 'downloads') {
    bindNetdiskDispatchArtistCombo();
    openDownloadAllWorks().catch(() => {});
  } else if (selected === 'organize') {
    renderOrganizeScopeArtist();
    const workbenchPanel = $('#archiveWorkbenchPanel');
    if (workbenchPanel && !workbenchPanel.open) workbenchPanel.open = true;
  } else if (selected === 'characters') {
    renderCharacterClusterPanel();
  } else if (selected === 'paths' && options.scrollToWorkbench) {
    const target = $('.maintenance-workbench');
    if (target) requestAnimationFrame(() => target.scrollIntoView({ block: 'start', behavior: 'smooth' }));
  }
  if (state.mode === 'moves' && options.syncUrl !== false) {
    syncBrowseUrl(options.history || 'replace');
  }
}

const JUMP_VIEWS = {
  paths: ['paths', { scrollToWorkbench: true }],
  organize: ['organize'],
  history: ['records'],
  characters: ['characters'],
  downloads: ['downloads'],
  automation: ['automation'],
  insights: ['insights'],
};

export function handleMaintenanceJump(jump) {
  const target = JUMP_VIEWS[jump];
  if (!target) return;
  setMaintenanceView(target[0], target[1]);
  loadMoveWorkbench({ view: target[0] }).catch(() => {});
}

export function syncMaintenanceTabsEdge() {
  const maintenanceTabs = $('.maintenance-view-tabs');
  if (!maintenanceTabs || maintenanceTabs.clientWidth === 0) return;
  const atEnd = maintenanceTabs.scrollLeft + maintenanceTabs.clientWidth >= maintenanceTabs.scrollWidth - 2;
  if (atEnd) maintenanceTabs.dataset.scrolledEnd = '';
  else delete maintenanceTabs.dataset.scrolledEnd;
}
