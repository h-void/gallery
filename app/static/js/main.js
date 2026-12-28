// Application entry: boot sequence, WebSocket scan channel, and progress UI.
// Everything else lives in its own module and is imported explicitly.

import { API } from './api.js';
import { withBasePath, wsUrlWithBasePath } from './base_path.js';
import {
  state, ingestScanState, isCurrentRequestSeq,
  onActivityStateChange, reportClientTask, applyServerTaskSummary, upsertServerTask, mergeActivityTasks,
} from './store.js';
import { $ } from './utils.js';
import { toast, logUiAction, collectUiLogContext, installFrontendErrorLogging } from './logging.js';
import { loadArtists, restoreBrowseUrl, installBootGateListener } from './router.js';
import { bindEvents, refreshCurrentView, scheduleDuplicatesViewRefresh, syncSfwToggleButton, loadSfwStatus } from './events.js';
import {
  loadSidebarWidth, loadSidebarTagRatio, loadSidebarCollapsed, loadSidebarRailCollapsed, loadMobileColumns,
  loadCardRatio, syncFilterDrawer, updateScanFolderButton, renderLibraryEmptyState,
} from './views/sidebar.js';
import { initTheme } from './views/theme.js';
import { initI18n, t } from './i18n.js';

let wsRetryDelay = 1000;
let activityEventSource = null;
let activitySseRetryDelay = 3000;
let activitySseFailures = 0;
let activityReconnectTimer = null;
let activityFallbackPollTimer = null;

export function syncActivityPill() {
  const btn = $('#activityCenterBtn');
  if (!btn) return;
  const { activeCount } = mergeActivityTasks(state.activityTasks, state.activityClientTasks);
  const effectiveActive = Math.max(activeCount, Number(state.activityActiveCount || 0));
  const paused = Boolean(state.activityPaused);
  btn.classList.toggle('is-active', effectiveActive > 0);
  btn.classList.toggle('is-paused', paused);
  const countEl = $('#activityPillCount');
  if (countEl) {
    countEl.hidden = effectiveActive <= 0;
    countEl.textContent = String(effectiveActive);
  }
  const titleText = effectiveActive > 0
    ? t('后台任务中心（{count} 个进行中）', {count: effectiveActive})
    : (paused ? t('后台任务中心（调度已暂停）') : t('后台任务中心'));
  btn.title = titleText;
  btn.setAttribute('aria-label', titleText);
}

async function pollActivitySummaryQuietly() {
  if (state.activityEndpointUnavailable) return;
  if (typeof document !== 'undefined' && document.hidden) return;
  try {
    const summary = await API.get(API.tasksSummaryUrl(), { priority: 'low', skipInitializingRetry: true });
    state.activityEndpointUnavailable = false;
    applyServerTaskSummary(summary);
  } catch (e) {
    if (e && (e.status === 404 || e.status === 405 || e.status === 501)) {
      state.activityEndpointUnavailable = true;
      closeActivityEventStream();
    }
  }
}

function closeActivityEventStream() {
  if (activityReconnectTimer) {
    clearTimeout(activityReconnectTimer);
    activityReconnectTimer = null;
  }
  if (activityFallbackPollTimer) {
    clearInterval(activityFallbackPollTimer);
    activityFallbackPollTimer = null;
  }
  if (activityEventSource) {
    try { activityEventSource.close(); } catch (_) {}
    activityEventSource = null;
  }
  state.activitySseConnected = false;
}

function startActivityFallbackPolling() {
  if (activityFallbackPollTimer || state.activityEndpointUnavailable) return;
  activityFallbackPollTimer = setInterval(() => {
    if (state.activityEndpointUnavailable) {
      clearInterval(activityFallbackPollTimer);
      activityFallbackPollTimer = null;
      return;
    }
    pollActivitySummaryQuietly();
  }, 30000);
  if (activityFallbackPollTimer && typeof activityFallbackPollTimer.unref === 'function') {
    activityFallbackPollTimer.unref();
  }
}

function connectActivityEventStream() {
  if (state.activityEndpointUnavailable) return;
  if (typeof EventSource !== 'function') {
    startActivityFallbackPolling();
    return;
  }
  if (activityEventSource) {
    try { activityEventSource.close(); } catch (_) {}
    activityEventSource = null;
  }
  let es;
  try {
    es = new EventSource(withBasePath(API.eventsStreamUrl()));
  } catch (_) {
    startActivityFallbackPolling();
    return;
  }
  activityEventSource = es;
  es.onopen = () => {
    activitySseRetryDelay = 3000;
    activitySseFailures = 0;
    state.activitySseConnected = true;
    if (activityFallbackPollTimer) {
      clearInterval(activityFallbackPollTimer);
      activityFallbackPollTimer = null;
    }
    syncActivityPill();
  };
  es.addEventListener('task', event => {
    let payload = null;
    try { payload = JSON.parse(event.data); } catch (_) { return; }
    if (!payload || typeof payload !== 'object') return;
    if (Array.isArray(payload.tasks)) {
      applyServerTaskSummary(payload);
    } else {
      upsertServerTask(payload);
    }
  });
  es.onerror = () => {
    if (activityEventSource !== es) return;
    try { es.close(); } catch (_) {}
    activityEventSource = null;
    state.activitySseConnected = false;
    syncActivityPill();
    if (state.activityEndpointUnavailable) return;
    activitySseFailures += 1;
    if (activitySseFailures >= 5) {
      startActivityFallbackPolling();
      return;
    }
    const delay = activitySseRetryDelay;
    activitySseRetryDelay = Math.min(activitySseRetryDelay * 2, 30000);
    if (activityReconnectTimer) clearTimeout(activityReconnectTimer);
    activityReconnectTimer = setTimeout(() => {
      activityReconnectTimer = null;
      connectActivityEventStream();
    }, delay);
    if (activityReconnectTimer && typeof activityReconnectTimer.unref === 'function') {
      activityReconnectTimer.unref();
    }
  };
}

function initActivityMonitor() {
  onActivityStateChange(syncActivityPill);
  syncActivityPill();
  pollActivitySummaryQuietly().finally(() => {
    if (!state.activityEndpointUnavailable) {
      connectActivityEventStream();
    }
  });
}

function scheduleWsReconnect() {
  setTimeout(connectWS, wsRetryDelay);
  wsRetryDelay = Math.min(wsRetryDelay * 2, 30000);
}

export function connectWS() {
  let ws;
  try {
    ws = new WebSocket(wsUrlWithBasePath('/ws/scan'));
  } catch (e) {
    scheduleWsReconnect();
    return;
  }
  ws.onopen = () => {
    wsRetryDelay = 1000;
  };
  let lastWsScanning = null;
  ws.onmessage = e => {
    let s = {};
    try {
      s = JSON.parse(e.data);
    } catch (err) {
      return;
    }
    if (!s || typeof s !== 'object') return;
    // ingestScanState owns the run-key gate: a terminal snapshot from before
    // page load stays silent, later live runs refresh once per run.
    const gate = ingestScanState(s);
    const scanningChanged = lastWsScanning !== gate.scanning;
    lastWsScanning = gate.scanning;
    const emptyLibraryVisible = !state.currentArtist && state.artists.length === 0;
    if (gate.scanning) {
      showProgress(s);
      const scanTitle = s.phase === 'discover' ? t('发现画师目录') :
        s.phase === 'scan' ? t('扫描画师文件') :
        s.phase === 'parse' ? t('整理文件记录') : t('扫描中');
      const totalEstimate = Number(s.total_estimate || 0);
      const scannedCount = Number(s.scanned_count || 0);
      reportClientTask('scan', {
        kind: 'scan',
        title: scanTitle,
        status: 'running',
        current: scannedCount,
        total: totalEstimate > 0 ? totalEstimate : null,
        progress: totalEstimate > 0 ? Math.min(100, Math.round((scannedCount / totalEstimate) * 100)) : null,
        detail: s.current_path || '',
        tab: 'overview',
      });
      if (scanningChanged) {
        $('#scanBtn').style.display = 'none';
        updateScanFolderButton();
        $('#stopScanBtn').style.display = '';
      }
      if (scanningChanged || emptyLibraryVisible) renderLibraryEmptyState();
    } else {
      hideProgress();
      if (scanningChanged || gate.refresh) {
        const terminalStatus = (gate.phase === 'error' || gate.phase === 'failed') ? 'error'
          : (gate.phase === 'stopped' || gate.phase === 'interrupted') ? 'stopped'
          : 'done';
        reportClientTask('scan', {
          kind: 'scan',
          title: t('扫描全库'),
          status: terminalStatus,
          current: Number(s.scanned_count || 0),
          total: Number(s.total_estimate || 0) || null,
          progress: terminalStatus === 'done' ? 100 : null,
          detail: gate.error || s.current_path || '',
          tab: 'overview',
        });
      }
      if (scanningChanged) {
        $('#scanBtn').style.display = '';
        updateScanFolderButton();
        $('#stopScanBtn').style.display = 'none';
      }
      if (scanningChanged || emptyLibraryVisible) renderLibraryEmptyState();
      if (gate.refresh) {
        refreshAfterScan({toast: gate.toast, phase: gate.phase, error: gate.error});
      }
    }
  };
  ws.onerror = () => {
    // onclose always follows onerror; the backoff loop lives there.
  };
  ws.onclose = () => scheduleWsReconnect();
}

function showProgress(s) {
  const panel = $('#progressPanel');
  // Cancel any pending fade-out timer: a new scan started before the previous
  // one finished hiding, so the bar must remain visible.
  if (panel._hideProgressTimer) {
    clearTimeout(panel._hideProgressTimer);
    panel._hideProgressTimer = null;
  }
  panel.classList.remove('hiding');
  panel.classList.add('visible');
  $('#progressTitle').textContent = s.phase === 'discover' ? '发现画师目录' :
    s.phase === 'scan' ? '扫描画师文件' :
    s.phase === 'parse' ? '整理文件记录' : '扫描中';
  const pct = s.total_estimate > 0 ? Math.round(s.scanned_count / s.total_estimate * 100) : 0;
  const clampedPct = Math.min(Math.max(pct, 0), 100);
  const fillEl = $('#progressFill');
  if (fillEl) {
    fillEl.style.transform = `scaleX(${(clampedPct / 100).toFixed(4)})`;
  }
  $('#progressCount').textContent = `${s.scanned_count} / ${s.total_estimate}`;
  const pathEl = $('#progressPath');
  if (pathEl) {
    pathEl.textContent = s.current_path || '';
    pathEl.title = s.current_path || '';
  }
}

function hideProgress() {
  const panel = $('#progressPanel');
  if (panel._hideProgressTimer) return;
  panel.classList.add('hiding');
  const reducedMotion = typeof window.matchMedia === 'function'
    && window.matchMedia('(prefers-reduced-motion: reduce)').matches;
  panel._hideProgressTimer = setTimeout(() => {
    panel._hideProgressTimer = null;
    panel.classList.remove('visible', 'hiding');
  }, reducedMotion ? 0 : 150);
}

async function refreshAfterScan(options = {}) {
  const toastOnFinish = options.toast !== false;
  const isError = options.phase === 'error' || options.phase === 'failed';
  const isPartial = options.phase === 'partial';
  try {
    const seq = await refreshCurrentView({reason: 'scan_complete'});
    if (toastOnFinish && isCurrentRequestSeq('scanRefreshSeq', seq)) {
      if (isError) {
        const detail = options.error ? String(options.error).replace(/^error:\s*/i, '').trim() : '';
        toast(detail ? t('扫描失败：{detail}', {detail}) : '扫描失败', 'error');
        logUiAction('scan_failed', collectUiLogContext({error: detail || 'scan_error'}));
      } else if (isPartial) {
        const detail = options.error ? String(options.error).replace(/^error:\s*/i, '').trim() : '';
        toast(detail ? t('扫描部分完成：{detail}', {detail}) : '扫描部分完成', 'warning');
        logUiAction('scan_partial', collectUiLogContext({error: detail || 'scan_partial'}));
      } else if (options.phase === 'stopped') {
        toast('扫描已停止', 'info');
      } else if (options.phase === 'interrupted') {
        toast('扫描已中断', 'info');
      } else {
        toast('扫描完成', 'success');
      }
    }
  } catch (e) {
    toast('扫描刷新失败', 'error');
    logUiAction('scan_refresh_failed', collectUiLogContext({error: e.message || String(e)}));
  }
}

// store.js owns the sequence helper; the import above keeps the comparison
// identical to the previous single-file implementation.

export function resolveStaticAssetVersion() {
  if (typeof document === 'undefined' || typeof document.querySelector !== 'function') return '';
  const candidates = [
    document.querySelector('link[rel="stylesheet"][href*="/static/styles/tokens.css"]')?.getAttribute?.('href'),
    document.querySelector('script[type="module"][src*="/static/js/main.js"]')?.getAttribute?.('src'),
  ];
  for (let i = 0; i < candidates.length; i += 1) {
    const href = candidates[i];
    if (!href) continue;
    const match = /[?&]v=([^&#]+)/.exec(String(href));
    if (match && match[1]) return decodeURIComponent(match[1]);
  }
  return '';
}

export function registerGalleryServiceWorker() {
  try {
    if (typeof navigator === 'undefined' || !('serviceWorker' in navigator)) return Promise.resolve(null);
    const sw = navigator.serviceWorker;
    if (!sw || typeof sw.register !== 'function') return Promise.resolve(null);
    const version = resolveStaticAssetVersion();
    const swPath = version ? `/static/sw.js?v=${encodeURIComponent(version)}` : '/static/sw.js';
    const swUrl = withBasePath(swPath);
    return Promise.resolve(sw.register(swUrl)).catch(() => null);
  } catch (_) {
    return Promise.resolve(null);
  }
}

async function init() {
  loadSidebarWidth();
  loadSidebarTagRatio();
  loadSidebarCollapsed();
  loadSidebarRailCollapsed();
  loadMobileColumns();
  initTheme();
  initI18n();
  loadCardRatio();
  bindEvents();
  document.body.classList.toggle('mode-moves', state.mode === 'moves');
  document.body.classList.toggle('mode-browse', state.mode !== 'moves');
  syncFilterDrawer();
  connectWS();
  initActivityMonitor();
  syncSfwToggleButton();
  loadSfwStatus();
  installBootGateListener();
  registerGalleryServiceWorker();
  scheduleDuplicatesViewRefresh();
  await loadArtists();
  await restoreBrowseUrl();
}

installFrontendErrorLogging();
init();
