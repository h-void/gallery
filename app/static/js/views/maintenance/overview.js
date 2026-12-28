// Maintenance overview: health cards, ML runtime, hash status,
// auto-archive toggle, error-artists dialog, and the full-scan entry.

import { API } from '../../api.js';
import { state, isActionBusy } from '../../store.js';
import {
  $, escHtml, joinUiMeta, formatSize, formatBytes, formatHealthTime, isAbortError,
} from '../../utils.js';
import { toast, logUiAction } from '../../logging.js';
import { t } from '../../i18n.js';
import { setMaintenanceView, loadMoveWorkbench, setHtmlIfChanged } from './index.js';
import { loadArchiveWorkbench, renderArchiveWorkbench } from './organize.js';
import { applyMode } from '../../events.js';
import { loadArtists, selectArtist } from '../../router.js';
import { runBusyAction, loadEndpoint, errMsg, fetchOpts, setElDisabled } from './shared.js';

const DIMENSION_BACKFILL_POLL_MS = 1500;
let dimensionBackfillPollTimer = null;

const PROVIDER_LABELS = { auto: '自动', cuda: 'CUDA', openvino: 'OpenVINO', cpu: 'CPU' };
const ACTUAL_PROVIDER_LABELS = {
  CUDAExecutionProvider: 'CUDA', OpenVINOExecutionProvider: 'OpenVINO', CPUExecutionProvider: 'CPU',
  not_initialized: '未初始化', none: '无可用会话',
};
const DEGRADED_REASON_LABELS = {
  folder_archive_failed_plans: '文件夹整理',
  database_missing: '数据库文件不存在',
  database_metadata_unavailable: '数据库状态未上报',
  database_error: '数据库读取失败',
  schema_error: '数据库结构检查失败',
  database_connection_unavailable: '数据库异常',
  backup_error: '数据库备份失败',
  health_worker_failed: '状态检查失败',
  worker_status_mutex_poisoned: '检查异常',
  worker_scan: '扫描出错',
  worker_hash: '检查异常',
  worker_backup: '数据库备份失败',
};
const SCAN_STATUS_LABELS = { idle: '空闲', scanning: '正在扫描', error: '出错', stopping: '正在停止' };
const SCAN_PHASE_LABELS = {
  complete: '已完成', discover: '发现目录', scan: '扫描文件', parse: '整理记录',
  stopped: '已停止', interrupted: '已中断', partial: '部分完成', failed: '失败',
};
const ML_ARTIFACT_LABELS = { not_started: '未开始', downloading: '下载中', ready: '就绪', error: '失败' };
const GPU_LABELS = { cuda: 'NVIDIA (CUDA)', openvino: 'Intel (OpenVINO)' };

const isInitErr = err => err?.message === 'initializing' || state.healthSummary?.initializing;
const degradedReasonLabel = r => {
  const key = String(r || '').trim();
  return DEGRADED_REASON_LABELS[key] ? t(DEGRADED_REASON_LABELS[key]) : key;
};
const providerLabel = (val, map, fallback) => map[val] || val || fallback;

export function deriveHashStatusFromHealth(health) {
  if (!health || typeof health !== 'object') return null;
  if (health.initializing === true) return { initializing: true };
  if (health.database_error) return { database_error: true, error: health.database_error };
  const h = health.hash;
  if (!h || typeof h !== 'object') return null;
  const hasCounts = Boolean((h.items && typeof h.items === 'object')
    || (h.scan_candidates && typeof h.scan_candidates === 'object'));
  if (!hasCounts && h.blake3_available == null) return null;

  let worker = null;
  if (h.worker && typeof h.worker === 'object') worker = h.worker;
  else if (health.workers && typeof health.workers === 'object') {
    const hw = health.workers.hash;
    worker = hw && typeof hw === 'object'
      ? {
        running: Boolean(hw.running),
        thread_alive: Boolean(hw.running || hw.next_at != null),
        last_error: hw.last?.error || '',
      }
      : { running: false, thread_alive: false };
  } else if (Number(h.items?.remaining || 0) <= 0
      || Number(h.scan_candidates?.remaining || 0) > 0 || h.blake3_available === false) {
    worker = {};
  } else return null;
  return {
    blake3_available: h.blake3_available !== false,
    items: h.items || {},
    scan_candidates: h.scan_candidates || {},
    worker,
  };
}

export async function loadHealthSummary(options = {}) {
  const updateState = options.updateState !== false;
  return loadEndpoint(async () => {
    const health = await API.get('/api/health', fetchOpts(options));
    if (updateState) {
      state.healthSummary = health;
      const derived = deriveHashStatusFromHealth(health);
      if (derived) state.hashStatus = derived;
    }
    return health;
  }, {
    shouldRender: options.render !== false,
    render: renderHealthSummary,
    onError: err => {
      const health = { ok: false, error: err.message };
      if (updateState) state.healthSummary = health;
      return health;
    },
  });
}

export async function loadDimensionBackfillStatus(options = {}) {
  return loadEndpoint(async () => {
    state.dimensionBackfill = await API.get('/api/items/dimensions/backfill/status', fetchOpts(options));
    scheduleDimensionBackfillPoll();
    return state.dimensionBackfill;
  }, {
    render: renderDimensionBackfillStatus,
    onError: err => (state.dimensionBackfill = isInitErr(err)
      ? { running: false, complete: false, initializing: true }
      : { running: false, complete: false, error: errMsg(err) }),
  });
}

export function stopDimensionBackfillPolling() {
  if (!dimensionBackfillPollTimer) return;
  clearTimeout(dimensionBackfillPollTimer);
  dimensionBackfillPollTimer = null;
}

const isOverviewActive = () => state.mode === 'moves' && state.maintenanceView === 'overview' && !document.hidden;

function scheduleDimensionBackfillPoll() {
  stopDimensionBackfillPolling();
  if (!isOverviewActive() || !state.dimensionBackfill?.running) return;
  dimensionBackfillPollTimer = setTimeout(pollDimensionBackfillStatus, DIMENSION_BACKFILL_POLL_MS);
}

async function pollDimensionBackfillStatus() {
  dimensionBackfillPollTimer = null;
  if (!isOverviewActive()) return;
  const previous = state.dimensionBackfill || {};
  try {
    const status = await API.get('/api/items/dimensions/backfill/status');
    if (!isOverviewActive()) return;
    state.dimensionBackfill = status;
    renderDimensionBackfillStatus();
    if (previous.running && !status.running) {
      logUiAction('item_dimensions_backfill_result', {
        status: status.error ? 'error' : 'complete',
        updated: Number(status.updated || 0),
        failed: Number(status.failed || 0),
        remaining: Number(status.remaining || 0),
        complete: Boolean(status.complete),
        first_error: status.first_error || status.error || '',
      });
      if (status.error) toast('媒体尺寸补全失败', 'error');
      else if (status.complete) {
        const updated = Number(status.updated || 0);
        toast(updated ? t('已补全 {Number} 项', { Number: updated }) : '媒体尺寸已完整', 'success');
        if (state.mode !== 'moves') {
          try { await loadItemsPreservingDepth(); }
          catch (err) { logUiAction('item_dimensions_backfill_reload_failed', { error: errMsg(err) }); }
        }
      }
    }
  } catch (err) {
    if (!isAbortError(err)) logUiAction('item_dimensions_backfill_status_error', { error: errMsg(err) });
  } finally {
    scheduleDimensionBackfillPoll();
  }
}

export async function loadHashStatus(options = {}) {
  const updateState = options.updateState !== false;
  return loadEndpoint(async () => {
    const status = await API.get('/api/hash/status', fetchOpts(options));
    if (updateState) state.hashStatus = status;
    return status;
  }, {
    shouldRender: options.render !== false,
    render: renderHashStatus,
    onError: err => {
      const status = isInitErr(err) ? { initializing: true } : { database_error: true, error: errMsg(err) };
      if (updateState) state.hashStatus = status;
      return status;
    },
  });
}

export async function loadMlRuntime(options = {}) {
  const updateState = options.updateState !== false;
  const opts = fetchOpts(options);
  return loadEndpoint(async () => {
    const [status, settings] = await Promise.all([
      API.get('/api/ml-runtime/status', opts),
      API.get('/api/ml-runtime/settings', opts),
    ]);
    if (updateState) { state.mlRuntimeStatus = status; state.mlRuntimeSettings = settings; }
    return { status, settings };
  }, {
    shouldRender: options.render !== false,
    render: renderMlRuntime,
    onError: err => {
      const errorStatus = isInitErr(err) ? { initializing: true } : { error: errMsg(err) };
      if (updateState) state.mlRuntimeStatus = errorStatus;
      return { status: errorStatus, settings: null };
    },
  });
}

function mlArtifactStateLabel(s) {
  const label = ML_ARTIFACT_LABELS[s?.state] || s?.state || '未知';
  if (s?.state !== 'downloading') return label;
  const total = Number(s.total_bytes || 0);
  const done = Number(s.downloaded_bytes || 0);
  return `${label}（${total > 0 ? `${formatSize(done)} / ${formatSize(total)}` : formatSize(done)}）`;
}

export function renderMlRuntime() {
  const panel = $('#mlRuntimePanel');
  const statusEl = $('#mlRuntimeStatus');
  const summaryEl = $('#mlRuntimeSummaryStatus');
  const retryBtn = $('#mlRuntimeRetryBtn');
  const sourceSelect = $('#mlDownloadSourceSelect');
  if (!panel || !statusEl) return;
  const status = state.mlRuntimeStatus || {};
  const settings = state.mlRuntimeSettings || {};
  const model = status.model_status || {};
  const cuda = status.cuda_status || {};
  const busy = Boolean(state.mlRuntimeSaving);
  const inlineStatus = $('#mlRuntimeInlineStatus');

  panel.classList.toggle('is-error', Boolean(status.error));
  if (status.initializing || status.error) {
    const text = status.initializing ? t('初始化中') : String(status.error || '');
    summaryEl.textContent = status.initializing ? t('初始化中') : '读取失败';
    setHtmlIfChanged(statusEl, `<div class="status-muted small">${escHtml(text)}</div>`);
    if (inlineStatus) {
      inlineStatus.textContent = status.error ? text : '';
      inlineStatus.classList.toggle('is-error', Boolean(status.error));
    }
    if (retryBtn) retryBtn.disabled = true;
    if (sourceSelect) sourceSelect.disabled = busy;
    return;
  }
  if (inlineStatus) { inlineStatus.textContent = ''; inlineStatus.classList.remove('is-error'); }

  const gpus = Array.isArray(status.gpus_detected) && status.gpus_detected.length
    ? status.gpus_detected.map(g => GPU_LABELS[g] || g).join('、') : '未检测到可用 GPU';
  const modelState = mlArtifactStateLabel(model);
  const session = status.character_recognition || {};
  const sessionText = session.session_loaded
    ? `${session.provider || ''} ${session.active_device || ''}`.trim() || '就绪'
    : (session.reason === 'ccip_model_not_found' ? '模型未就绪' : '');
  const gpuActive = ['CUDAExecutionProvider', 'OpenVINOExecutionProvider'].includes(status.actual_provider);
  const gpuPlanned = ['cuda', 'openvino'].includes(status.planned_provider);
  const modelText = status.download_in_progress ? 'AI 模型准备中' : (model.state === 'ready' ? 'AI 模型已就绪' : 'AI 模型未就绪');
  const gpuText = gpuActive ? 'GPU 加速已启用'
    : (gpuPlanned && ['idle_unloaded', 'preparing'].includes(session.reason) ? 'GPU 加速待加载' : 'GPU 加速未启用');
  summaryEl.textContent = (status.restart_required ? '需重启后生效，' : '') + `${modelText}，${gpuText}`;

  const rows = [
    ['检测到的 GPU', gpus],
    ['请求 Provider', providerLabel(status.requested_provider, PROVIDER_LABELS, '未知')],
    ['计划 Provider', providerLabel(status.planned_provider, PROVIDER_LABELS, '未知')],
    ['实际 Provider', providerLabel(status.actual_provider, ACTUAL_PROVIDER_LABELS, '未初始化')],
    ['ORT core', status.ort_core || '未初始化'],
    ['CPU 回退', status.allow_cpu_fallback ? '允许' : '禁止'],
    ['CCIP 模型', status.custom_model_unmanaged ? t('{state}（自定义模型，不自动下载）', { state: modelState }) : modelState],
    ['CUDA 运行时', mlArtifactStateLabel(cuda)],
  ];
  if (sessionText) rows.push(['推理会话', sessionText]);
  const extras = [model.last_error, cuda.last_error, status.provider_error || session.fallback_reason]
    .filter(Boolean).map(msg => `<div class="ml-runtime-error">${escHtml(String(msg))}</div>`).join('');
  const restartNote = status.restart_required
    ? '<div class="ml-runtime-restart">需要重启应用后使用 CUDA（本进程 ONNX Runtime core 已锁定，无法热切换）</div>' : '';
  setHtmlIfChanged(statusEl, rows.map(([k, v]) => (
    `<div class="ml-runtime-row"><span>${escHtml(k)}</span><b>${escHtml(v)}</b></div>`
  )).join('') + extras + restartNote);

  if (sourceSelect) {
    sourceSelect.value = ['official', 'china'].includes(settings.download_source) ? settings.download_source : 'official';
    sourceSelect.disabled = busy;
  }
  if (retryBtn) {
    const canRetry = !status.download_in_progress
      && ['error', 'not_started'].some(s => model.state === s || cuda.state === s);
    retryBtn.disabled = busy || !canRetry;
  }
}

export async function saveMlDownloadSource() {
  const select = $('#mlDownloadSourceSelect');
  if (!select || state.mlRuntimeSaving) return;
  state.mlRuntimeSaving = true;
  select.disabled = true;
  setElDisabled('#mlRuntimeRetryBtn', true);
  try {
    const saved = await API.putJson('/api/ml-runtime/settings', { download_source: select.value });
    if (state.mlRuntimeSettings) state.mlRuntimeSettings = { ...state.mlRuntimeSettings, ...saved };
    toast('下载源已保存', 'success');
    await loadMlRuntime();
  } catch (err) {
    toast(t('保存下载源失败：{error}', { error: errMsg(err) }), 'error');
    renderMlRuntime();
  } finally {
    state.mlRuntimeSaving = false;
    select.disabled = false;
    renderMlRuntime();
  }
}

export async function retryMlRuntime() {
  const btn = $('#mlRuntimeRetryBtn');
  if (!btn || btn.disabled || state.mlRuntimeSaving) return;
  btn.disabled = true;
  try {
    const res = await API.post('/api/ml-runtime/retry');
    toast(res?.busy ? '已有准备任务在运行' : '已开始重新准备', res?.busy ? undefined : 'success');
    await loadMlRuntime();
  } catch (err) {
    toast(t('重试失败：{error}', { error: errMsg(err) }), 'error');
    renderMlRuntime();
  }
}

export function renderFolderRenameAutoStatus() {
  const toggle = $('#folderRenameAutoExecuteToggle');
  if (!toggle) return;
  const status = state.folderRenameAuto;
  const runningAll = isActionBusy('archive-run-all');
  toggle.checked = Boolean(status?.enabled);
  toggle.disabled = !status || Boolean(status.error) || Boolean(status.saving) || runningAll;
  const btn = $('#folderRenameRunAllBtn');
  if (btn) {
    btn.disabled = runningAll;
    btn.textContent = runningAll ? '整理中' : '立即整理全部';
  }
}

export async function loadErrorArtistsSummary(options = {}) {
  try {
    const res = await API.get('/api/folder-renames/error-artists?limit=1&offset=0', fetchOpts(options));
    state.errorArtistsTotal = Number.isFinite(Number(res?.total)) ? Number(res.total) : null;
  } catch (err) {
    if (isAbortError(err)) throw err;
    state.errorArtistsTotal = null;
  }
  return state.errorArtistsTotal;
}

const errorArtistsScrollHost = () => $('#errorArtistsDialog .artist-links-dialog-body');

export function renderErrorArtistsDialog() {
  const list = $('#errorArtistsList');
  const more = $('#errorArtistsMore');
  const empty = $('#errorArtistsEmpty');
  if (!list || !more || !empty) return;
  setHtmlIfChanged(list, state.errorArtists.map(row => {
    const reason = row.message || row.reason || '需人工处理';
    return `<button class="error-artist-row" type="button" data-error-artist-id="${Number(row.artist_id)}"`
      + ` data-error-latest-plan-id="${Number(row.latest_plan_id)}" title="${escHtml(row.reason || row.message || '需人工处理')}">`
      + `<span class="error-artist-name" data-i18n-skip>${escHtml(row.artist_name || row.artist_id)}</span>`
      + `<strong>${Number(row.error_count || 0)}</strong>`
      + `<span class="error-artist-reason">${escHtml(reason)}</span></button>`;
  }).join(''));
  empty.hidden = state.errorArtistsLoading || state.errorArtists.length > 0;
  more.hidden = !state.errorArtistsHasMore || state.errorArtistsLoading;
  more.textContent = state.errorArtistsLoading ? '读取中' : '加载更多';
}

export async function loadErrorArtistsPage({ reset = false } = {}) {
  if (state.errorArtistsLoading && !reset) return;
  if (reset) {
    Object.assign(state, {
      errorArtists: [],
      errorArtistsOffset: 0,
      errorArtistsHasMore: false,
      errorArtistsScrollTop: 0,
    });
    const host = errorArtistsScrollHost();
    if (host) host.scrollTop = 0;
  }
  if (!reset && !state.errorArtistsHasMore && state.errorArtists.length) return;
  const seq = ++state.errorArtistsRequestSeq;
  const host = errorArtistsScrollHost();
  const beforeTop = host?.scrollTop || 0;
  const beforeHeight = host?.scrollHeight || 0;
  state.errorArtistsLoading = true;
  renderErrorArtistsDialog();
  try {
    const params = new URLSearchParams({
      q: state.errorArtistsQuery, sort: state.errorArtistsSort,
      offset: String(state.errorArtistsOffset), limit: '50',
    });
    const res = await API.get('/api/folder-renames/error-artists?' + params);
    if (seq !== state.errorArtistsRequestSeq) return;
    const rows = Array.isArray(res?.artists) ? res.artists : [];
    const seen = new Set(state.errorArtists.map(r => Number(r.artist_id)));
    const next = rows.filter(r => !seen.has(Number(r.artist_id)));
    const removeCount = Math.max(0, state.errorArtists.length + next.length - 500);
    const removedH = removeCount
      ? Array.from($('#errorArtistsList')?.children || []).slice(0, removeCount)
          .reduce((sum, row) => sum + row.getBoundingClientRect().height + 8, 0) : 0;
    state.errorArtists = [...state.errorArtists, ...next].slice(-500);
    state.errorArtistsOffset = Number(res?.offset || 0) + rows.length;
    state.errorArtistsTotal = Number(res?.total ?? state.errorArtistsTotal);
    state.errorArtistsHasMore = Boolean(res?.has_more);
    if (host && beforeHeight && removedH) {
      requestAnimationFrame(() => { host.scrollTop = Math.max(0, beforeTop - removedH); });
    }
  } catch (err) {
    if (!isAbortError(err)) toast('读取出错画师失败', 'error');
  } finally {
    if (seq === state.errorArtistsRequestSeq) { state.errorArtistsLoading = false; renderErrorArtistsDialog(); }
  }
}

export function openErrorArtistsDialog() {
  const dialog = $('#errorArtistsDialog');
  if (!dialog || typeof dialog.showModal !== 'function') return;
  dialog.showModal();
  const host = errorArtistsScrollHost();
  if (host) requestAnimationFrame(() => { host.scrollTop = state.errorArtistsScrollTop || 0; });
  const search = $('#errorArtistsSearch');
  if (search) { search.value = state.errorArtistsQuery; search.focus(); }
  if (!state.errorArtists.length) loadErrorArtistsPage({ reset: true });
  else renderErrorArtistsDialog();
}

export function closeErrorArtistsDialog() {
  const host = errorArtistsScrollHost();
  if (host) state.errorArtistsScrollTop = host.scrollTop;
  const dialog = $('#errorArtistsDialog');
  if (dialog?.open) dialog.close();
}

export async function jumpToErrorArtist(row) {
  const artistId = Number(row?.artist_id);
  const planId = Number(row?.latest_plan_id);
  logUiAction('error_artist_jump', { artist_id: artistId, plan_id: planId, at: Date.now() / 1000 });
  closeErrorArtistsDialog();
  if (!state.artists.length) await loadArtists();
  if (!state.artists.find(item => Number(item.id) === artistId)) { toast('目标画师已不存在', 'error'); return; }
  try {
    const wasMoves = state.mode === 'moves';
    state.maintenanceView = 'organize';
    if (wasMoves) setMaintenanceView('organize');
    const beforeSeq = state.maintenanceLoadSeq || 0;
    await selectArtist(artistId, { history: false, loadItems: false });
    if (!wasMoves) { applyMode('moves'); await loadMoveWorkbench({ view: 'organize' }); }
    else if ((state.maintenanceLoadSeq || 0) === beforeSeq) await loadArchiveWorkbench({ view: 'organize' });
    const panel = $('#archiveWorkbenchPanel');
    if (panel) panel.open = true;
    let target = $(`[data-archive-plan-id="${String(planId)}"]`);
    if (!target && !state.archivePlansExpanded
        && (state.archivePlans || []).some(plan => Number(plan?.id) === planId)) {
      state.archivePlansExpanded = true;
      renderArchiveWorkbench();
      target = $(`[data-archive-plan-id="${String(planId)}"]`);
    }
    if (target) {
      target.classList.add('error-plan-highlight');
      target.scrollIntoView({ block: 'center', behavior: 'smooth' });
      setTimeout(() => target.classList.remove('error-plan-highlight'), 3500);
    } else toast('整理计划不在当前列表中', 'error');
  } catch { toast('打开文件整理失败', 'error'); }
}

export async function loadFolderRenameAutoStatus(options = {}) {
  const updateState = options.updateState !== false;
  return loadEndpoint(async () => {
    const status = await API.get('/api/folder-renames/auto', fetchOpts(options));
    if (updateState) state.folderRenameAuto = status;
    return status;
  }, {
    shouldRender: options.render !== false,
    render: renderFolderRenameAutoStatus,
    onError: err => {
      const status = { enabled: false, error: errMsg(err) };
      if (updateState) state.folderRenameAuto = status;
      return status;
    },
  });
}

export async function setFolderRenameAutoEnabled(enabled) {
  const previous = state.folderRenameAuto;
  state.folderRenameAuto = { ...(previous || {}), enabled, saving: true };
  renderFolderRenameAutoStatus();
  try {
    state.folderRenameAuto = await API.putJson('/api/folder-renames/auto', { enabled });
    renderFolderRenameAutoStatus();
    toast(enabled ? '自动整理已开启' : '自动整理已关闭', 'success');
  } catch (err) {
    state.folderRenameAuto = previous || { enabled: !enabled };
    renderFolderRenameAutoStatus();
    toast('自动整理设置失败：' + errMsg(err), 'error');
  }
}

export async function runFolderRenameAllNow() {
  if (isActionBusy('archive-run-all')) return;
  const confirmed = window.confirm(
    t('确定立即整理所有画师吗？\n系统会先备份数据库，并重新检查所有待整理项及之前的失败项。'),
  );
  logUiAction('archive_run_all_confirm', { confirmed });
  if (!confirmed) return;
  await runBusyAction('archive-run-all', async () => {
    const res = await API.post('/api/folder-renames/execute-all', undefined, { timeoutMs: 10 * 60 * 1000 });
    await loadMoveWorkbench({ preserveScroll: true });
    const executed = Number(res.executed_count || 0);
    const failed = Number(res.failed_count || 0);
    logUiAction('archive_run_all_result', {
      status: String(res.status || ''), executed_count: executed, failed_count: failed,
      skipped_count: Number(res.skipped_count || 0), retried_count: Number(res.retried_count || 0),
    });
    if (failed) toast(t('全库整理完成：成功 {executed} 项，失败 {failed} 项', { executed, failed }), 'error');
    else toast(executed ? t('全库整理完成：{executed} 项', { executed }) : '当前没有可执行的整理项', executed ? 'success' : 'info');
  }, {
    silentAbort: false,
    renderBefore: renderFolderRenameAutoStatus,
    onError: err => {
      const msg = err?.name === 'TimeoutError' ? '请求超时' : errMsg(err);
      logUiAction('archive_run_all_result', { status: 'error', error: msg });
      toast('全库整理失败：' + msg, 'error');
    },
    onFinally: renderFolderRenameAutoStatus,
  });
}

export function renderDimensionBackfillStatus() {
  const btn = $('#dimensionBackfillBtn');
  const result = $('#dimensionBackfillResult');
  if (!btn || !result) return;
  const s = state.dimensionBackfill || {};
  const busy = isActionBusy('item-dimensions-backfill');
  const running = Boolean(s.running);
  btn.disabled = busy || running;
  btn.textContent = running || busy ? '补全中' : '补全媒体尺寸';

  let text = '';
  let color = '';
  if (s.error) { text = t('补全失败：{status}', { status: s.error }); color = 'var(--status-danger)'; }
  else if (running) {
    const processed = Number(s.processed || 0);
    const updated = Number(s.updated || 0);
    const remaining = Number(s.remaining || 0);
    text = remaining
      ? t('已处理 {processed} 项，已补全 {updated} 项，剩余 {remaining} 项', { processed, updated, remaining })
      : t('已处理 {processed} 项，已补全 {updated} 项', { processed, updated });
  } else if (s.complete) {
    text = Number(s.updated || 0) ? t('已补全 {Number} 项', { Number: Number(s.updated) }) : '媒体尺寸已完整';
    color = 'var(--status-ok)';
  } else if (s.cursor_done && Number(s.remaining || 0) > 0) {
    text = t('已补全 {Number} 项，{Number2} 项无法读取', { Number: Number(s.updated || 0), Number2: Number(s.remaining) });
    color = 'var(--status-danger)';
  }
  result.textContent = s.initializing ? '' : text;
  result.style.color = s.initializing ? '' : color;
}

export async function backfillItemDimensions() {
  if (state.dimensionBackfill?.running) return;
  await runBusyAction('item-dimensions-backfill', async () => {
    logUiAction('item_dimensions_backfill_start', {});
    const s = await API.post('/api/items/dimensions/backfill');
    state.dimensionBackfill = s;
    renderDimensionBackfillStatus();
    scheduleDimensionBackfillPoll();
    const incomplete = s.cursor_done && !s.complete && Number(s.remaining || 0) > 0;
    const msg = s.error ? '媒体尺寸补全失败'
      : s.running ? '已开始后台补全' : s.complete ? '媒体尺寸已完整' : incomplete ? '媒体尺寸补全未完成' : '补全已结束';
    toast(msg, s.error || incomplete ? 'error' : 'success');
  }, {
    silentAbort: false,
    onError: err => {
      state.dimensionBackfill = { running: false, complete: false, error: errMsg(err) };
      renderDimensionBackfillStatus();
      logUiAction('item_dimensions_backfill_result', { status: 'error', error: errMsg(err) });
      toast('媒体尺寸补全失败', 'error');
    },
    onFinally: renderDimensionBackfillStatus,
  });
}

export function renderOverviewActions() {
  const hint = $('#overviewPathsHint');
  if (!hint) return;
  const pending = Number(state.movePendingTotal || 0);
  const waiting = Number(state.moveWaitingHashCount || 0) + Number(state.hashStatus?.scan_candidates?.remaining || 0);
  const parts = [
    pending > 0 ? t('{pending} 项待确认', { pending }) : '',
    waiting > 0 ? t('{waiting} 项正在自动入库', { waiting }) : '',
  ].filter(Boolean);
  hint.textContent = parts.length ? parts.join('，') : '当前没有待确认的路径';
  hint.classList.toggle('is-attention', pending > 0);
}

const isObj = v => Boolean(v && typeof v === 'object' && !Array.isArray(v));
const numOrNull = v => (typeof v === 'number' && Number.isFinite(v) ? v : null);

function formatHealthScanStatus(scan) {
  if (!isObj(scan) || (!scan.status && !scan.phase)) return t('扫描状态就绪');
  const errDetail = scan.current_path ? String(scan.current_path).replace(/^error:\s*/i, '').trim() : '';
  if (scan.status === 'error' || scan.phase === 'error' || scan.phase === 'failed') {
    return errDetail ? t('扫描失败 \u00b7 {errorMsg}', { errorMsg: errDetail }) : t('扫描失败');
  }
  if (scan.phase === 'partial') {
    return errDetail ? t('扫描部分完成 \u00b7 {errorMsg}', { errorMsg: errDetail }) : t('扫描部分完成');
  }
  const scanned = numOrNull(scan.scanned_count);
  const total = numOrNull(scan.total_estimate);
  const showCount = total != null && total > 0 && scanned != null
    && (scan.status === 'scanning' || scan.phase === 'complete');
  return joinUiMeta([
    SCAN_STATUS_LABELS[scan.status] ? t(SCAN_STATUS_LABELS[scan.status]) : t('未知状态'),
    SCAN_PHASE_LABELS[scan.phase] ? t(SCAN_PHASE_LABELS[scan.phase]) : '',
    showCount ? `${scanned}/${total}` : '',
    scan.phase === 'complete' && showCount && scanned < total ? t('未扫描 {total}', { total: total - scanned }) : '',
  ]);
}

function formatHealthHashStatus(hash) {
  if (!isObj(hash) || !isObj(hash.items) || !isObj(hash.scan_candidates)) return t('查重状态就绪');
  const nums = [
    numOrNull(hash.items.remaining), numOrNull(hash.scan_candidates.remaining),
    numOrNull(hash.items.error), numOrNull(hash.scan_candidates.error),
  ];
  if (nums.some(v => v == null)) return t('查重就绪');
  const remaining = nums[0] + nums[1];
  const errors = nums[2] + nums[3];
  if (remaining === 0 && errors === 0) return t('已完成查重 \u00b7 无重复错误');
  return joinUiMeta([
    remaining ? t('剩余 {remaining} 项待比对', { remaining }) : t('查重完成'),
    errors ? t('{errors} 项异常', { errors }) : t('无错误'),
  ]);
}

function formatHealthSchedule(schedule, nextKey) {
  if (!isObj(schedule)) return t('等待排期');
  if (schedule.error || schedule.last_error) return t('排期读取失败');
  if (schedule.enabled === false) return t('自动排期未开启');
  if (schedule.enabled !== true) return t('等待排期');
  const interval = numOrNull(schedule.interval);
  const hours = interval ? Math.round((interval / 3600) * 10) / 10 : 0;
  const everyText = hours ? t('每 {intervalHours} 小时', { intervalHours: hours }) : '';
  const nextAt = schedule[nextKey];
  if (!nextAt) return everyText ? joinUiMeta([everyText, t('等待排期')]) : t('等待排期');
  const prefix = schedule.overdue
    ? t('已到执行时间') : t('下次预计 {formatHealthTime}', { formatHealthTime: formatHealthTime(nextAt) });
  return joinUiMeta([prefix, everyText, schedule.deferred_by_manual ? t('手动后顺延') : '']);
}

const detailKey = (el, idx) => {
  const h = el.closest?.('.status-card')?.querySelector?.('b')?.textContent?.trim() || '';
  return h ? `health-detail:${h}` : `health-detail:#${idx}`;
};

function snapshotHealthDetails(grid) {
  const open = new Set();
  if (typeof grid?.querySelectorAll !== 'function') return open;
  grid.querySelectorAll('details.health-detail').forEach((el, i) => { if (el.open) open.add(detailKey(el, i)); });
  grid.querySelectorAll('details.error-lines').forEach((el, i) => { if (el.open) open.add(`error-lines:#${i}`); });
  return open;
}

function restoreHealthDetails(grid, open) {
  if (!open?.size || typeof grid?.querySelectorAll !== 'function') return;
  grid.querySelectorAll('details.health-detail').forEach((el, i) => {
    if (open.has(detailKey(el, i))) el.open = true;
  });
  grid.querySelectorAll('details.error-lines').forEach((el, i) => {
    if (open.has(`error-lines:#${i}`)) el.open = true;
  });
}

function healthSummaryDetail(lines, primaryCount) {
  const visible = (lines || []).filter(Boolean);
  const primary = visible.slice(0, primaryCount).join(' \u00b7 ');
  const rest = visible.slice(primaryCount);
  const title = ` title="${escHtml(visible.join(' \u00b7 '))}"`;
  if (!rest.length) return `<span${title}>${escHtml(primary)}</span>`;
  return `<span${title}>${escHtml(primary)}</span><details class="health-detail"><summary>详情</summary>`
    + rest.map(line => `<span>${escHtml(line)}</span>`).join('') + `</details>`;
}

const healthCard = (status, title, body, extra = '') => (
  `<div class="maintenance-card status-card ${status}"${extra}><b>${title}</b>${body}</div>`
);
const spanTip = text => `<span title="${escHtml(text)}">${escHtml(text)}</span>`;

export function renderHealthSummary() {
  const grid = $('#healthGrid');
  if (!grid) return;
  const h = state.healthSummary;
  if (!h) {
    setHtmlIfChanged(grid, `<div class="maintenance-card status-card status-muted move-empty small">${t('系统健康状态读取中')}</div>`);
    return;
  }
  if (h.error) {
    setHtmlIfChanged(grid, healthCard('status-danger', t('状态检查失败'), `<span>${escHtml(h.error)}</span>`));
    return;
  }

  const { database: db, backups, logs, scan, scan_schedule: scanSched,
    backup_schedule: backupSched, folder_archive: fa, hash, recent_errors: errors } = h;
  const latestBk = isObj(backups) && isObj(backups.latest) ? backups.latest : null;
  const gLog = isObj(logs) ? logs.gallery_log : null;
  const uiLog = isObj(logs) ? logs.ui_actions_log : null;
  const degradedReasons = Array.isArray(h.degraded_reasons) ? h.degraded_reasons : [];
  const dbKnown = isObj(db);
  const bkKnown = isObj(backups);
  const faKnown = isObj(fa);
  const logsKnown = isObj(logs) && isObj(gLog) && isObj(uiLog);
  const scanKnown = isObj(scan) && Boolean(scan.status || scan.phase);
  const hashKnown = isObj(hash) && isObj(hash.items) && isObj(hash.scan_candidates);
  const hRem = hashKnown && numOrNull(hash.items.remaining) != null && numOrNull(hash.scan_candidates.remaining) != null
    ? hash.items.remaining + hash.scan_candidates.remaining : null;
  const hErr = hashKnown && numOrNull(hash.items.error) != null && numOrNull(hash.scan_candidates.error) != null
    ? hash.items.error + hash.scan_candidates.error : null;

  const dbStatus = !dbKnown ? 'status-muted'
    : (h.database_error || h.schema_error || db.exists !== true ? 'status-danger' : 'status-ok');
  const bkCount = bkKnown ? numOrNull(backups.count) : null;
  const bkRetained = bkKnown ? numOrNull(backups.retained_count ?? backups.count) : null;
  const bkBytes = bkKnown ? numOrNull(backups.total_size_bytes) : null;
  const bkStatus = !bkKnown ? 'status-muted'
    : (backups.error || backupSched?.last_error ? 'status-danger'
        : (bkCount == null ? 'status-muted' : (bkCount > 0 && latestBk ? 'status-ok' : 'status-warn')));
  const scanInc = scanKnown && scan.phase === 'complete'
    && numOrNull(scan.scanned_count) != null && numOrNull(scan.total_estimate) != null
    && scan.scanned_count < scan.total_estimate;
  const scanStatus = !scanKnown ? 'status-muted'
    : ((scan.status === 'error' || scan.phase === 'error' || scan.phase === 'failed') ? 'status-danger'
        : ((scanInc || scan.phase === 'interrupted' || scan.phase === 'partial') ? 'status-warn'
            : (scan.status === 'scanning' ? 'status-info' : 'status-ok')));
  const hashStatus = hRem == null || hErr == null || hash.blake3_available == null ? 'status-muted'
    : (h.database_error || hash.blake3_available === false ? 'status-danger'
        : (hRem > 0 ? 'status-info' : (hErr > 0 ? 'status-warn' : 'status-ok')));
  const logStatus = !logsKnown ? 'status-muted'
    : (gLog.error || uiLog.error ? 'status-danger'
        : (gLog.exists === false && uiLog.exists === false ? 'status-warn' : 'status-ok'));
  const errorsKnown = Array.isArray(errors);
  const errStatus = !errorsKnown ? 'status-muted' : (errors.length ? 'status-warn' : 'status-ok');
  const faFailed = faKnown ? numOrNull(fa.failed_plans) : null;
  const faStatus = !faKnown || faFailed == null ? 'status-muted' : (faFailed > 0 ? 'status-danger' : 'status-ok');
  const errArtists = state.errorArtistsTotal;

  const init = h.initializing === true;
  const overallStatus = init ? 'status-info' : (h.degraded === true ? 'status-danger' : 'status-ok');
  const elapsed = init && h.elapsed_seconds != null && Number.isFinite(Number(h.elapsed_seconds))
    ? Math.max(0, Math.floor(Number(h.elapsed_seconds))) : null;
  const overallText = init
    ? joinUiMeta([
        h.phase ? t('初始化中 \u00b7 {phase}', { phase: String(h.phase) }) : t('初始化中'),
        elapsed != null ? t('已耗时 {seconds} 秒', { seconds: elapsed }) : '',
      ])
    : (h.degraded === true
        ? (degradedReasons.length
            ? t('需要处理 \u00b7 {reasons}', { reasons: degradedReasons.map(degradedReasonLabel).join('、') })
            : t('需要处理'))
        : t('系统运行正常'));

  const dbText = !dbKnown ? [t('数据库状态未上报')] : [
    h.database_error ? t('数据库读取失败')
      : (h.schema_error ? t('数据库结构检查失败') : (db.exists === true ? t('数据库正常') : t('数据库文件不存在'))),
    db.size_bytes != null ? formatBytes(db.size_bytes) : '',
    db.page_size_bytes != null ? t('页大小 {formatBytes}', { formatBytes: formatBytes(db.page_size_bytes) }) : t('页大小未上报'),
    db.page_count != null ? t('共 {database} 页', { database: db.page_count }) : t('页数未上报'),
    db.free_pages != null ? t('空闲页 {database}', { database: db.free_pages }) : t('空闲页未上报'),
    db.reclaimable_bytes != null ? t('数据库内空闲 {formatBytes}', { formatBytes: formatBytes(db.reclaimable_bytes) }) : t('空闲容量未上报'),
    db.reclaimable_bytes != null ? t('后续写入会复用；空闲达 100 MB 且占比达 20% 时后台自动清理并压缩（每 24 小时最多一次）。') : '',
    db.wal_size_bytes != null ? `WAL ${formatBytes(db.wal_size_bytes)}` : t('WAL 大小未上报'),
    db.storage_error ? t('存储诊断不完整') : '',
  ];
  const bkText = !bkKnown ? [t('备份状态未上报')]
    : backups.error ? [t('备份读取失败')]
    : bkCount == null ? [t('备份数量未上报')]
    : bkCount === 0 ? [t('暂无备份'), t('当前保留 {backupRetainedCount} 份', { backupRetainedCount: bkRetained ?? 0 })]
    : latestBk ? [
        latestBk.name || t('最近备份'),
        latestBk.updated_at ? t('备份于 {formatHealthTime}', { formatHealthTime: formatHealthTime(latestBk.updated_at) }) : '',
        t('自动保留 {backupRetainedCount} 份', { backupRetainedCount: bkRetained ?? bkCount }),
        bkBytes != null ? t('占用 {formatBytes}', { formatBytes: formatBytes(bkBytes) }) : t('备份占用未上报'),
      ].filter(Boolean)
    : [t('最近备份未上报'), t('当前保留 {backupRetainedCount} 份', { backupRetainedCount: bkRetained ?? bkCount })];
  const logText = !logsKnown ? [t('日志状态未上报')]
    : (gLog.error || uiLog.error) ? [t('日志读取失败')]
    : (gLog.exists === false && uiLog.exists === false) ? [t('日志文件未创建')]
    : [
        gLog.size_bytes != null && uiLog.size_bytes != null
          ? t('共 {formatBytes}', { formatBytes: formatBytes(gLog.size_bytes + uiLog.size_bytes) }) : t('日志大小未上报'),
        gLog.exists === true ? t('应用 {formatBytes}', { formatBytes: formatBytes(gLog.size_bytes) }) : t('应用日志文件未创建'),
        uiLog.exists === true ? t('浏览器 {formatBytes}', { formatBytes: formatBytes(uiLog.size_bytes) }) : t('浏览器日志文件未创建'),
      ];
  const errorHtml = !errorsKnown ? `<span>${t('错误状态未上报')}</span>`
    : errors.length
      ? `<details class="error-lines"><summary>${t('最近 {errors} 条错误', { errors: errors.length })}</summary>`
        + errors.map(r => `<code>${escHtml(r.source || '')}: ${escHtml(r.line || '')}</code>`).join('') + `</details>`
      : `<span>${t('最近没有错误记录')}</span>`;

  const faText = faFailed == null ? t('状态未上报') : (faFailed ? `执行失败 ${faFailed}` : t('无执行失败'));
  const eaStatus = errArtists == null ? 'status-muted' : (errArtists ? 'status-danger' : 'status-ok');
  const eaText = errArtists == null ? t('状态未上报')
    : (errArtists ? t('{count} 位画师', { count: errArtists }) : t('暂无出错画师'));
  const openDetails = snapshotHealthDetails(grid);

  const nextHtml = healthCard(overallStatus, t('整体状态'), spanTip(overallText))
    + healthCard(dbStatus, t('数据库'), healthSummaryDetail(dbText, 2))
    + healthCard(bkStatus, t('最近备份'),
      `${healthSummaryDetail(bkText, 1)}<span class="health-schedule">${escHtml(formatHealthSchedule(backupSched, 'next_run_at'))}</span>`)
    + healthCard(scanStatus, t('扫描'),
      `${spanTip(formatHealthScanStatus(scan))}<span class="health-schedule">${escHtml(formatHealthSchedule(scanSched, 'next_auto_scan_at'))}</span>`)
    + healthCard(hashStatus, t('相同文件检查'), spanTip(formatHealthHashStatus(hash)))
    + healthCard(faStatus, t('文件夹整理'), spanTip(faText))
    + `<button class="maintenance-card status-card ${eaStatus} error-artists-card" type="button"`
    + ` data-error-artists-open aria-haspopup="dialog" title="${t('点击查看出错画师列表及处理指引')}">`
    + `<b>${t('出错画师（按画师）')}</b>${spanTip(eaText)}</button>`
    + healthCard(logStatus, t('日志'), healthSummaryDetail(logText, 1))
    + healthCard(
      `${errStatus}${errorsKnown && errors.length ? ' is-clickable-error' : ''}`,
      t('最近错误'),
      `<span>${errorHtml}</span>`,
      errorsKnown && errors.length ? ' data-recent-errors-jump="1" role="button" tabindex="0"' : '',
    );
  if (setHtmlIfChanged(grid, nextHtml)) restoreHealthDetails(grid, openDetails);
  renderHashStatus();
  renderDimensionBackfillStatus();
  renderOverviewActions();
}

export function renderHashStatus() {
  const s = state.hashStatus;
  const el = $('#hashStatusText');
  if (!s || s.initializing) { el.textContent = t('等待检查'); return; }
  if (s.database_error) { el.textContent = t('数据库异常'); return; }
  if (!s.blake3_available) { el.textContent = t('暂时不能检查'); return; }
  const importRem = Number(s.scan_candidates?.remaining || 0);
  const rem = Number(s.items?.remaining || 0) + importRem;
  const worker = s.worker || {};
  el.textContent = importRem > 0
    ? joinUiMeta([t('正在自动入库'), t('还剩 {importRemaining}', { importRemaining: importRem })])
    : worker.last_error ? t('检查异常')
    : rem <= 0 ? t('检查完成')
    : joinUiMeta([worker.thread_alive ? t('正在检查') : t('等待检查'), t('还剩 {remaining}', { remaining: rem })]);
}

export async function startFullScan(event) {
  const source = event?.currentTarget?.id === 'emptyScanBtn' ? 'empty' : 'header';
  await runBusyAction('scan-full', async () => {
    logUiAction('scan_start_click', { source });
    const r = await API.post('/api/scan');
    if (r.ok) {
      state.scanRunning = true;
      state.lastScanState = { status: 'scanning', phase: 'discover', scanned_count: 0, total_estimate: 0, current_path: '' };
      renderLibraryEmptyState();
      toast('扫描已启动', 'success');
    } else toast(r.message || '扫描已在运行', 'error');
  }, {
    silentAbort: false,
    onError: err => toast(err?.status === 409 ? '扫描已在运行' : '启动扫描失败', 'error'),
  });
}

// Late import closing the overview -> sidebar cycle.
import { loadItemsPreservingDepth, renderLibraryEmptyState } from '../sidebar.js';
