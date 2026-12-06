// Maintenance 网盘下载 panel: the JDownloader local-bridge settings, the pairing
// script, the directory checks and the task list.
//
// Everything here is the local mode described by the netdisk plan §6.9. The
// optional MyJDownloader mode (§6.5) is deliberately absent: the plan says an
// unimplemented mode must not be shown as a clickable empty option, so there is
// no mode selector and no account fields anywhere in this file.
//
// The wording is the plan's approved 终稿 (§6.2), not something invented here.
// Statuses and task states are the exact strings the backend returns, and the
// panel never substitutes a percentage for "下载完成".

import { API } from '../../api.js';
import { state, isActionBusy, setActionBusy } from '../../store.js';
import {
  $, $$, escHtml, isAbortError, copyText, prepareSearchQuery, preparedSearchMatches, setHtmlIfChanged,
} from '../../utils.js';
import { toast, logUiAction } from '../../logging.js';
import { t } from '../../i18n.js';
import { createArtistSelectCombobox } from '../../combobox.js';

let netdiskPanelRequest = null;
let netdiskSettingsEditRevision = 0;
let netdiskSettingsSaveRevision = 0;

// 检查间隔: the plan allows 5–300 seconds; below that the local bridge would
// spend its whole time in its own request.
export const NETDISK_INTERVAL_MIN = 5;
export const NETDISK_INTERVAL_MAX = 300;

// 保留空间: minimum 1 GiB. A smaller reserve cannot absorb a file that is
// already being written.
export const NETDISK_RESERVE_MIN = 1;

export const NETDISK_DEFAULTS = {
  enabled: false,
  auto_start: true,
  auto_import: false,
  cleanup_after_import: false,
  staging_dir: '',
  import_dir: '',
  check_interval_secs: 10,
  reserve_space_gib: 10,
};

// Connection statuses, in the order the backend can produce them. `move_isolated`
// is not one of them: it is a separate fact about whether a move is authorised,
// and mixing it in would let "connected" imply "safe to start".
export const NETDISK_STATES = ['未配置', '连接中', '已连接', '已断开', '设备离线', '凭据失效', '路径不可用', '待核对'];

// Task states §6.2. A task the bridge has not confirmed is 待核对, never a
// success and never a failure.
export const NETDISK_JOB_STATES = [
  '待解析', '解析中', '待开始', '下载中', '已暂停', '需处理', '下载完成', '待入库', '已入库', '失败', '待核对',
];

// Per-task commands §6.2. 停止 and 删除 are intentionally separate entries; the
// plan forbids collapsing them into one button.
export const NETDISK_JOB_ACTIONS = [
  {action: 'start', label: '开始'},
  {action: 'pause', label: '暂停'},
  {action: 'resume', label: '继续'},
  {action: 'retry', label: '重试'},
  {action: 'import', label: '入库'},
  {action: 'remove', label: '移除任务', confirm: '移除任务记录？已下载文件不会删除。'},
];

// Clamp and floor, so a partly typed number never reaches the API as 0 or as a
// value that would peg the bridge at its own timeout.
export function clampNetdiskInterval(value) {
  const n = Math.round(Number(value));
  if (!Number.isFinite(n)) return NETDISK_DEFAULTS.check_interval_secs;
  return Math.min(NETDISK_INTERVAL_MAX, Math.max(NETDISK_INTERVAL_MIN, n));
}

export function clampNetdiskReserve(value) {
  const n = Math.round(Number(value));
  if (!Number.isFinite(n)) return NETDISK_DEFAULTS.reserve_space_gib;
  return Math.max(NETDISK_RESERVE_MIN, n);
}

export async function loadNetdiskPanel(options = {}) {
  const request = {};
  netdiskPanelRequest = request;
  const saveRevision = netdiskSettingsSaveRevision;
  const editRevision = netdiskSettingsEditRevision;
  const fetchOptions = options.signal ? {signal: options.signal} : {};
  state.netdiskLoading = true;
  try {
    // Settled individually: one unreadable section must not blank the others.
    // The panel re-reads on a timer, and a bridge that was never configured is
    // the normal starting state, not an error worth losing the form over.
    const [settings, connection, jobs] = await Promise.allSettled([
      API.get('/api/netdisk/settings', fetchOptions),
      API.get('/api/netdisk/connection', fetchOptions),
      listNetdiskJobs(fetchOptions),
    ]);
    if (netdiskPanelRequest !== request) return;
    if (settings.status === 'fulfilled'
      && settings.value && typeof settings.value === 'object'
      && Object.keys(settings.value).length > 0
      && !state.netdiskSettingsDirty
      && !isActionBusy('netdiskSave')
      && saveRevision === netdiskSettingsSaveRevision
      && editRevision === netdiskSettingsEditRevision) {
      state.netdiskSettings = {...NETDISK_DEFAULTS, ...settings.value};
    }
    if (connection.status === 'fulfilled') {
      state.netdiskConnection = connection.value || null;
    } else if (!isAbortError(connection.reason)) {
      logUiAction('netdisk connection read failed', {error: String(connection.reason && connection.reason.message ? connection.reason.message : connection.reason)});
    }
    if (jobs.status === 'fulfilled') {
      state.netdiskJobs = jobs.value;
    }
    if (settings.status === 'rejected' && !isAbortError(settings.reason)) {
      logUiAction('netdisk settings read failed', {error: String(settings.reason && settings.reason.message ? settings.reason.message : settings.reason)});
    }
  } finally {
    if (netdiskPanelRequest === request) state.netdiskLoading = false;
  }
}

async function listNetdiskJobs(fetchOptions) {
  // Let the panel's allSettled distinguish a failed read from an empty list,
  // so a transient error does not erase the last known jobs.
  const body = await API.get('/api/netdisk/jobs', fetchOptions);
  return Array.isArray(body?.jobs) ? body.jobs : [];
}

export function renderNetdiskPanel() {
  const settings = state.netdiskSettings;
  const disabled = !settings;
  if (!state.netdiskSettingsDirty) {
    setToggle('#netdiskEnabledToggle', settings?.enabled);
    setToggle('#netdiskAutoStartToggle', settings?.auto_start);
    setToggle('#netdiskAutoImportToggle', settings?.auto_import);
    setToggle('#netdiskCleanupAfterImportToggle', settings?.cleanup_after_import);
    const staging = $('#netdiskStagingDirInput');
    if (staging && settings) staging.value = String(settings.staging_dir || '');
    const importDir = $('#netdiskImportDirInput');
    if (importDir && settings) importDir.value = String(settings.import_dir || '');
    const interval = $('#netdiskIntervalInput');
    if (interval && settings) interval.value = String(settings.check_interval_secs ?? NETDISK_DEFAULTS.check_interval_secs);
    const reserve = $('#netdiskReserveInput');
    if (reserve && settings) reserve.value = String(settings.reserve_space_gib ?? NETDISK_DEFAULTS.reserve_space_gib);
  }
  for (const selector of ['#netdiskEnabledToggle', '#netdiskAutoStartToggle', '#netdiskAutoImportToggle', '#netdiskCleanupAfterImportToggle',
    '#netdiskStagingDirInput', '#netdiskImportDirInput', '#netdiskIntervalInput', '#netdiskReserveInput']) {
    const el = $(selector);
    if (el) el.disabled = disabled;
  }
  // 下载后入库 and 入库后清理 are only meaningful once the script has passed its capability
  // handshake. The backend still refuses the save; the panel says so up front
  // rather than letting the user flip a switch that cannot take effect.
  const importToggle = $('#netdiskAutoImportToggle');
  if (importToggle) {
    const handshakeOk = Boolean(state.netdiskConnection?.handshaked);
    importToggle.disabled = disabled || !handshakeOk;
    importToggle.title = handshakeOk
      ? '能力检查通过后允许开启；仅导入已验证清单'
      : '需要先完成脚本能力握手才能开启下载后入库';
  }
  const cleanupToggle = $('#netdiskCleanupAfterImportToggle');
  if (cleanupToggle) {
    const handshakeOk = Boolean(state.netdiskConnection?.handshaked);
    cleanupToggle.disabled = disabled || !handshakeOk;
    cleanupToggle.title = handshakeOk
      ? '能力检查通过后允许开启；入库成功后删除暂存文件并从下载器移除已完成任务'
      : '需要先完成脚本能力握手才能开启入库后清理';
  }
  setButtonBusy('#netdiskSaveBtn', disabled, 'netdiskSave');
  setButtonBusy('#netdiskTestBtn', disabled, 'netdiskTest');
  setButtonBusy('#netdiskPathCheckBtn', disabled, 'netdiskPathCheck');
  const reconnect = Boolean(state.netdiskConnection?.disconnected);
  const connectBtn = $('#netdiskConnectBtn');
  if (connectBtn) connectBtn.hidden = !reconnect;
  setButtonBusy('#netdiskConnectBtn', disabled || !state.netdiskSettings?.bridge_configured, 'netdiskConnect');
  const disconnectBtn = $('#netdiskDisconnectBtn');
  if (disconnectBtn) disconnectBtn.hidden = reconnect;
  setButtonBusy('#netdiskDisconnectBtn', disabled || !state.netdiskSettings?.bridge_configured, 'netdiskDisconnect');
  setButtonBusy('#netdiskScriptBtn', disabled || isActionBusy('netdiskResetPairing'), 'netdiskScript');
  setButtonBusy('#netdiskResetPairingBtn', disabled || isActionBusy('netdiskScript'), 'netdiskResetPairing');
  renderNetdiskStatus();
  renderNetdiskJobs();
  renderNetdiskScript();
}

function setToggle(selector, value) {
  const el = $(selector);
  if (el) el.checked = Boolean(value);
}

function setButtonBusy(selector, disabled, key) {
  const el = $(selector);
  if (el) el.disabled = disabled || isActionBusy(key);
}

export function netdiskStateCode(label) {
  switch (label) {
    case '已连接': return 'ok';
    case '设备离线': return 'offline';
    case '凭据失效':
    case '路径不可用': return 'warn';
    case '未配置': return 'unconfigured';
    case '连接中': return 'connecting';
    case '已断开': return 'disconnected';
    default: return 'unknown';
  }
}

export function renderNetdiskStatus() {
  const el = $('#netdiskStatusText');
  if (!el) return;
  const connection = state.netdiskConnection;
  const raw = String(connection?.state || (state.netdiskSettings?.bridge_configured ? '连接中' : '未配置'));
  const label = NETDISK_STATES.includes(raw) ? raw : '待核对';
  const parts = [label];
  // The §6.6 pre-check is reported next to the badge, not hidden in a tooltip:
  // when it is false every 开始 is refused, and the user has to be able to see
  // why without clicking anything.
  if (connection?.connected && connection.handshaked && connection.move_isolated === false) {
    parts.push(connection.auto_start_enabled === true
      ? 'JDownloader 全局自动开始未关闭，已停止移入'
      : '无法读取 JDownloader 自动开始设置，已停止移入');
  }
  el.textContent = parts.join(' \u00b7 ');
  el.dataset.netdiskState = netdiskStateCode(label);
}

// Which commands make sense for a stored state. The backend refuses the rest
// with a reason anyway, but a button that can only fail is not an option the
// panel should offer.
const NETDISK_ACTION_STATES = {
  start: ['issued'],
  pause: ['submitted'],
  resume: ['submitted'],
  retry: ['issued', 'submitted', 'confirmed'],
  import: ['confirmed'],
  remove: ['issued', 'submitted', 'confirmed'],
};

export const NETDISK_JOBS_FOLD_THRESHOLD = 5;

export function isNetdiskJobCompleted(job) {
  if (!job) return false;
  const linked = Number(job.linked ?? 0);
  const total = Number(job.total ?? 0);
  if (total > 0 && linked >= total) return true;
  return String(job.state_label || '') === '已入库';
}

export function setNetdiskJobFilter(filter) {
  state.netdiskJobFilter = ['pending', 'completed'].includes(filter) ? filter : 'all';
  state.netdiskJobsExpanded = false;
  renderNetdiskJobs();
}

export function toggleNetdiskJobsFold() {
  state.netdiskJobsExpanded = !state.netdiskJobsExpanded;
  renderNetdiskJobs();
}

export function renderNetdiskJobs() {
  const list = $('#netdiskJobList');
  const count = $('#netdiskJobCount');
  const allJobs = Array.isArray(state.netdiskJobs) ? state.netdiskJobs : [];
  const searchInput = $('#netdiskJobSearch');
  const jobSearch = String(searchInput?.value ?? state.netdiskJobSearch ?? '').trim();
  const preparedJobSearch = jobSearch ? prepareSearchQuery(jobSearch) : null;
  const searchedJobs = preparedJobSearch
    ? allJobs.filter(job => preparedSearchMatches(
        preparedJobSearch,
        job?.package_name,
        job?.task_id,
        job?.state_label,
        job?.attention,
      ))
    : allJobs;

  const completedJobs = searchedJobs.filter(isNetdiskJobCompleted);
  const pendingJobs = searchedJobs.filter(j => !isNetdiskJobCompleted(j));
  const counts = {
    all: searchedJobs.length,
    pending: pendingJobs.length,
    completed: completedJobs.length,
  };

  const countAll = $('#netdiskJobCountAll');
  if (countAll) countAll.textContent = counts.all ? `（${counts.all}）` : '';
  const countPending = $('#netdiskJobCountPending');
  if (countPending) countPending.textContent = counts.pending ? `（${counts.pending}）` : '';
  const countCompleted = $('#netdiskJobCountCompleted');
  if (countCompleted) countCompleted.textContent = counts.completed ? `（${counts.completed}）` : '';

  const currentFilter = state.netdiskJobFilter || 'all';
  if (typeof $$ === 'function') {
    const tagButtons = $$('#netdiskJobTags [data-netdisk-filter]');
    if (tagButtons) {
      tagButtons.forEach(btn => {
        const active = btn.dataset.netdiskFilter === currentFilter;
        btn.classList.toggle('active', active);
        btn.setAttribute?.('aria-pressed', active ? 'true' : 'false');
      });
    }
  }

  let filteredJobs = searchedJobs;
  if (currentFilter === 'pending') filteredJobs = pendingJobs;
  else if (currentFilter === 'completed') filteredJobs = completedJobs;

  if (count) {
    if (!allJobs.length) {
      count.textContent = '';
    } else if (jobSearch) {
      count.textContent = `${t('找到 {filtered} / 共 {allJobs} 个任务', {filtered: filteredJobs.length, allJobs: allJobs.length})}`;
    } else if (currentFilter === 'all') {
      count.textContent = `${t('共 {allJobs} 个任务', {allJobs: allJobs.length})}`;
    } else if (currentFilter === 'pending') {
      count.textContent = `${t('未完成 {pendingJobs} 个', {pendingJobs: pendingJobs.length})}`;
    } else if (currentFilter === 'completed') {
      count.textContent = `${t('已完成 {completedJobs} 个', {completedJobs: completedJobs.length})}`;
    }
  }

  const foldWrap = $('#netdiskJobsFoldWrap');
  const foldBtn = $('#netdiskJobsFoldBtn');

  if (!list) return;

  if (!allJobs.length) {
    setHtmlIfChanged(list, '<div class="move-empty small">还没有网盘任务</div>');
    if (foldWrap) foldWrap.hidden = true;
    return;
  }

  if (!filteredJobs.length) {
    const emptyText = jobSearch
      ? '未找到匹配的网盘任务'
      : (currentFilter === 'pending' ? '没有未完成的任务' : '没有已完成的任务');
    setHtmlIfChanged(list, `<div class="move-empty small">${emptyText}</div>`);
    if (foldWrap) foldWrap.hidden = true;
    return;
  }

  const shouldFold = !jobSearch && filteredJobs.length > NETDISK_JOBS_FOLD_THRESHOLD;
  const isExpanded = Boolean(state.netdiskJobsExpanded);
  const visibleJobs = (shouldFold && !isExpanded)
    ? filteredJobs.slice(0, NETDISK_JOBS_FOLD_THRESHOLD)
    : filteredJobs;

  if (foldWrap && foldBtn) {
    if (shouldFold) {
      foldWrap.hidden = false;
      const hiddenCount = filteredJobs.length - NETDISK_JOBS_FOLD_THRESHOLD;
      foldBtn.setAttribute?.('aria-expanded', isExpanded ? 'true' : 'false');
      foldBtn.textContent = isExpanded ? '收起' : `${t('展开剩余 {hiddenCount} 项', {hiddenCount: hiddenCount})}`;
    } else {
      foldWrap.hidden = true;
    }
  }

  const html = visibleJobs.map(job => {
    const id = escHtml(String(job.task_id ?? ''));
    const name = escHtml(String(job.package_name || job.task_id || '未命名任务'));
    const rawLabel = String(job.state_label || '');
    const label = escHtml(NETDISK_JOB_STATES.includes(rawLabel) ? rawLabel : '待核对');
    const links = Number(job.link_count ?? 0);
    const total = Number(job.total ?? 0);
    const linked = Number(job.linked ?? 0);
    const meta = [`${t('状态 {label}', {label: label})}`];
    if (links > 0) meta.push(`${t('{links} 条链接', {links: links})}`);
    if (total > 0) meta.push(`${t('已入库 {linked}/{total}', {linked: linked, total: total})}`);
    if (job.attention) meta.push(escHtml(String(job.attention)));
    const actions = NETDISK_JOB_ACTIONS.map(item => {
      const allowed = NETDISK_ACTION_STATES[item.action] || [];
      const enabled = allowed.includes(String(job.state || ''))
        && !isActionBusy(`netdiskJob:${job.task_id}:${item.action}`);
      return `<button class="btn" type="button" data-netdisk-job-action="${item.action}" data-netdisk-job="${id}"${enabled ? '' : ' disabled'}>${escHtml(item.label)}</button>`;
    }).join('');
    return `
      <div class="netdisk-job-item" data-netdisk-job-row="${id}">
        <div class="netdisk-job-main">
          <div class="netdisk-job-title">${name}</div>
          <div class="netdisk-job-meta">${meta.join(' &#183; ')}</div>
        </div>
        <div class="netdisk-job-actions">${actions}</div>
      </div>`;
  }).join('');
  setHtmlIfChanged(list, html);
}

export function renderNetdiskScript() {
  const box = $('#netdiskScriptBox');
  const pre = $('#netdiskScriptText');
  if (!box || !pre) return;
  const script = state.netdiskScript;
  if (!script) {
    box.hidden = true;
    pre.textContent = '';
    return;
  }
  box.hidden = false;
  pre.textContent = String(script.script || '');
  const hint = $('#netdiskScriptHint');
  if (hint) {
    hint.textContent = '在 JDownloader 的 Event Scripter 中替换原脚本，设为每 10 秒运行并批准权限。查看和复制不会更换密钥；重置配对后须替换 JD 脚本。脚本包含配对密钥，请勿分享。';
  }
}

export function markNetdiskSettingsDirty() {
  netdiskSettingsEditRevision += 1;
  state.netdiskSettingsDirty = true;
  const badge = $('#netdiskDirtyBadge');
  if (badge) badge.hidden = false;
}

function readNetdiskForm() {
  const settings = state.netdiskSettings || NETDISK_DEFAULTS;
  const value = selector => {
    const el = $(selector);
    return el ? String(el.value ?? '') : '';
  };
  const checked = selector => {
    const el = $(selector);
    return el ? Boolean(el.checked) : false;
  };
  return {
    enabled: checked('#netdiskEnabledToggle'),
    auto_start: checked('#netdiskAutoStartToggle'),
    auto_import: checked('#netdiskAutoImportToggle'),
    cleanup_after_import: checked('#netdiskCleanupAfterImportToggle'),
    staging_dir: value('#netdiskStagingDirInput').trim(),
    import_dir: value('#netdiskImportDirInput').trim(),
    check_interval_secs: clampNetdiskInterval(value('#netdiskIntervalInput')),
    reserve_space_gib: clampNetdiskReserve(value('#netdiskReserveInput')),
    bridge_configured: Boolean(settings.bridge_configured),
  };
}

export async function saveNetdiskSettings() {
  if (isActionBusy('netdiskSave')) return;
  const payload = readNetdiskForm();
  if (!payload.staging_dir) {
    toast('请先填写暂存目录', 'warn');
    return;
  }
  setActionBusy('netdiskSave', '', true);
  netdiskSettingsSaveRevision += 1;
  const editRevision = netdiskSettingsEditRevision;
  let saved = false;
  setButtonBusy('#netdiskSaveBtn', false, 'netdiskSave');
  try {
    await API.putJson('/api/netdisk/settings', payload);
    if (editRevision === netdiskSettingsEditRevision) {
      state.netdiskSettings = payload;
      state.netdiskSettingsDirty = false;
      const badge = $('#netdiskDirtyBadge');
      if (badge) badge.hidden = true;
    }
    saved = true;
    toast('网盘设置已保存');
  } catch (e) {
    // A 409 here is the backend refusing 下载后入库 before the capability
    // handshake; its message is the approved wording, so it is shown as-is.
    toast(String(e?.message || e), 'error');
  } finally {
    netdiskSettingsSaveRevision += 1;
    setActionBusy('netdiskSave', '', false);
    renderNetdiskPanel();
  }
  // Read back only after closing the save revision, so this fresh read can
  // hydrate server-normalized settings while older reads stay invalidated.
  if (saved) {
    await loadNetdiskPanel();
    renderNetdiskPanel();
  }
}

// The inbound bridge is online only while its authenticated heartbeat is fresh.
export async function testNetdiskConnection() {
  if (isActionBusy('netdiskTest')) return;
  setActionBusy('netdiskTest', '', true);
  setButtonBusy('#netdiskTestBtn', false, 'netdiskTest');
  try {
    const body = await API.post('/api/netdisk/test');
    const parts = [];
    if (body?.disconnected || body?.state === '已断开') {
      parts.push('已断开连接，请重新连接');
    } else if (body?.connected && body?.handshaked) {
      parts.push('已连接');
    } else if (body?.state === '设备离线') {
      parts.push('设备离线，请检查 JDownloader 和连接脚本');
    } else if (body?.bridge_configured) {
      parts.push('配对密钥已生成 \u00b7 等待下载器连接');
    } else {
      parts.push('尚未生成配对密钥');
    }
    if (body?.enabled === false) parts.push('网盘下载已关闭');
    toast(parts.join(' \u00b7 ') || '待核对', body?.connected ? 'success' : 'warn');
    // The badge comes from the real read, not from this probe: the probe is a
    // different question and must not overwrite the connection state.
    await refreshNetdiskConnection();
  } catch (e) {
    toast(String(e?.message || e), 'error');
  } finally {
    setActionBusy('netdiskTest', '', false);
    renderNetdiskPanel();
  }
}

async function refreshNetdiskConnection() {
  try {
    state.netdiskConnection = await API.get('/api/netdisk/connection');
  } catch (e) {
    if (!isAbortError(e)) logUiAction('netdisk connection read failed', {error: String(e && e.message ? e.message : e)});
  }
}

export async function checkNetdiskPaths() {
  if (isActionBusy('netdiskPathCheck')) return;
  const staging = $('#netdiskStagingDirInput');
  const importDir = $('#netdiskImportDirInput');
  if (!staging || !staging.value.trim()) {
    toast('请先填写暂存目录', 'warn');
    return;
  }
  setActionBusy('netdiskPathCheck', '', true);
  setButtonBusy('#netdiskPathCheckBtn', false, 'netdiskPathCheck');
  try {
    const body = await API.postJson('/api/netdisk/path-check', {
      staging_dir: staging.value.trim(),
      import_dir: importDir ? importDir.value.trim() : '',
    });
    // The route answers one fact per directory. Collapsing them into a single
    // boolean would hide which of the two is unusable.
    const reasons = [];
    if (body?.staging && body.staging.ok === false) reasons.push(t('暂存目录：{reason}', {reason: body.staging.reason || '不可用'}));
    if (body?.import && body.import.ok === false) reasons.push(t('入库目录：{reason}', {reason: body.import.reason || '不可用'}));
    const ok = body?.ok !== false && reasons.length === 0;
    toast(ok ? '目录检查通过' : reasons.join(' \u00b7 '), ok ? 'info' : 'error');
  } catch (e) {
    toast(String(e?.message || e), 'error');
  } finally {
    setActionBusy('netdiskPathCheck', '', false);
    setButtonBusy('#netdiskPathCheckBtn', !state.netdiskSettings, 'netdiskPathCheck');
  }
}

export async function connectNetdisk() {
  if (isActionBusy('netdiskConnect')) return;
  setActionBusy('netdiskConnect', '', true);
  setButtonBusy('#netdiskConnectBtn', false, 'netdiskConnect');
  try {
    state.netdiskConnection = await API.post('/api/netdisk/connect');
    toast(state.netdiskConnection?.connected ? '已连接' : '等待下载器连接');
  } catch (e) {
    toast(String(e?.message || e), 'error');
  } finally {
    setActionBusy('netdiskConnect', '', false);
    renderNetdiskPanel();
  }
}

export async function disconnectNetdisk() {
  if (isActionBusy('netdiskDisconnect')) return;
  setActionBusy('netdiskDisconnect', '', true);
  setButtonBusy('#netdiskDisconnectBtn', false, 'netdiskDisconnect');
  try {
    await API.post('/api/netdisk/disconnect');
    // After an explicit disconnect the panel must not keep implying it tracks
    // progress: the status badge goes straight to 已断开.
    if (state.netdiskConnection) {
      state.netdiskConnection = {...state.netdiskConnection, connected: false, handshaked: false, disconnected: true, state: '已断开'};
    }
    toast('已断开连接。已投递的任务会继续下载。');
  } catch (e) {
    toast(String(e?.message || e), 'error');
  } finally {
    setActionBusy('netdiskDisconnect', '', false);
    renderNetdiskPanel();
  }
}

export async function generateNetdiskScript() {
  if (isActionBusy('netdiskScript') || isActionBusy('netdiskResetPairing')) return;
  setActionBusy('netdiskScript', '', true);
  setButtonBusy('#netdiskScriptBtn', false, 'netdiskScript');
  try {
    // Retrieve the existing pairing; only the first setup creates a key.
    const body = await API.postJson('/api/netdisk/script', {});
    state.netdiskScript = body || null;
    await loadNetdiskPanel({render: false});
  } catch (e) {
    toast(String(e?.message || e), 'error');
  } finally {
    setActionBusy('netdiskScript', '', false);
    renderNetdiskPanel();
  }
}

export async function resetNetdiskPairing() {
  if (isActionBusy('netdiskResetPairing') || isActionBusy('netdiskScript')) return;
  if (!window.confirm(t('重置配对？旧脚本将失效，需要在 JD 中替换连接脚本。'))) return;
  setActionBusy('netdiskResetPairing', '', true);
  renderNetdiskPanel();
  try {
    await API.post('/api/netdisk/token/rotate');
    state.netdiskScript = null;
    state.netdiskScript = await API.postJson('/api/netdisk/script', {});
    toast('配对已重置，请替换 JD 连接脚本');
  } catch (e) {
    toast(String(e?.message || e), 'error');
  } finally {
    await loadNetdiskPanel({render: false});
    setActionBusy('netdiskResetPairing', '', false);
    renderNetdiskPanel();
  }
}

export async function copyNetdiskScript() {
  const script = String(state.netdiskScript?.script || $('#netdiskScriptText')?.textContent || '').trim();
  if (!script) return;
  const ok = await copyText(script);
  toast(ok ? '脚本已复制' : '复制失败', ok ? 'info' : 'error');
}

// One task command. Every action goes through the same route so a state the
// backend refuses comes back as its own message rather than as a generic error.
export async function runNetdiskJobAction(taskId, action) {
  if (isActionBusy(`netdiskJob:${taskId}:${action}`)) return;
  const item = NETDISK_JOB_ACTIONS.find(entry => entry.action === action);
  if (item?.confirm && typeof window !== 'undefined' && typeof window.confirm === 'function') {
    if (!window.confirm(t(item.confirm))) return;
  }
  setActionBusy(`netdiskJob:${taskId}:${action}`, '', true);
  renderNetdiskJobs();
  try {
    // Every control action queues a command rather than acting on the engine
    // directly, so the route takes no link selection from the panel: the task
    // already froze the links it was registered with.
    await API.postJson(`/api/netdisk/jobs/${encodeURIComponent(taskId)}/${action}`, {link_ids: []});
    await loadNetdiskPanel();
    renderNetdiskPanel();
  } catch (e) {
    // 409 from the start pre-check carries the reason the move is refused.
    toast(String(e?.message || e), 'error');
  } finally {
    setActionBusy(`netdiskJob:${taskId}:${action}`, '', false);
    renderNetdiskJobs();
  }
}

// The dispatch entries outside this panel (download works rows, artist link
// dialogs) run before the netdisk panel was ever opened, so the connection
// state may not be loaded yet. Read it once on demand; the panel's own timer
// refresh keeps it current afterwards.
async function netdiskDispatchConnection() {
  if (!state.netdiskConnection) {
    try {
      state.netdiskConnection = await API.get('/api/netdisk/connection');
    } catch (e) {
      if (!isAbortError(e)) state.netdiskConnection = null;
      return null;
    }
  }
  return state.netdiskConnection;
}

async function netdiskDispatchSettings() {
  if (!state.netdiskSettings) {
    try {
      const res = await API.get('/api/netdisk/settings');
      if (res && typeof res === 'object' && typeof res.enabled === 'boolean') {
        state.netdiskSettings = {...NETDISK_DEFAULTS, ...res};
      }
    } catch (e) {
      if (!isAbortError(e)) return null;
      return null;
    }
  }
  return state.netdiskSettings;
}

// Shared pre-check for every netdisk dispatch entry: the backend refuses an
// unpaired bridge or a disabled netdisk download anyway, but the user should
// hear it before submitting rather than through a rejected request.
// Returns true when dispatch may proceed.
export async function ensureNetdiskDispatchReady() {
  const connection = await netdiskDispatchConnection();
  if (!connection?.connected) {
    toast('下载器未连接，请先在网盘面板完成配对', 'warn');
    return false;
  }
  const settings = await netdiskDispatchSettings();
  if (settings && settings.enabled === false) {
    toast('网盘下载未开启', 'warn');
    return false;
  }
  return true;
}

export const netdiskDispatchArtistCombobox = createArtistSelectCombobox({
  inputSelector: '#netdiskDispatchArtistInput',
  selectSelector: '#netdiskDispatchArtistSelect',
  listboxSelector: '#netdiskDispatchArtistListbox',
  comboSelector: '#netdiskDispatchArtistCombo',
  emptyLabel: '自动匹配作品',
  getArtists: () => state.artists,
  idPrefix: 'netdisk-dispatch-artist-option-',
});

export function bindNetdiskDispatchArtistCombo() {
  netdiskDispatchArtistCombobox.bind();
}

export function closeNetdiskDispatchArtistComboIfOutside(target) {
  netdiskDispatchArtistCombobox.closeIfOutside(target);
}

async function syncNetdiskDispatchArtistOptions() {
  const select = $('#netdiskDispatchArtistSelect');
  if (!select) return;
  let artists = Array.isArray(state.artists) && state.artists.length ? state.artists : [];
  if (!artists.length) {
    try {
      const res = await API.get('/api/artists');
      artists = Array.isArray(res) ? res : (Array.isArray(res?.artists) ? res.artists : []);
      if (artists.length) state.artists = artists;
    } catch (_) {
      artists = [];
    }
  }
  const previous = String(select.value || '');
  const fallback = !previous && state.currentArtist?.id ? String(state.currentArtist.id) : previous;
  const optionsHtml = [
    `<option value="">${escHtml(t('自动匹配作品'))}</option>`,
    ...artists.map(artist => {
      const id = String(artist.id);
      const selected = id === fallback ? ' selected' : '';
      return `<option value="${escHtml(id)}" data-i18n-skip${selected}>${escHtml(artist.name || `画师 #${id}`)}</option>`;
    }),
  ].join('');
  select.innerHTML = optionsHtml;
  if (fallback && artists.some(a => String(a.id) === fallback)) {
    select.value = fallback;
  } else {
    select.value = '';
  }
  netdiskDispatchArtistCombobox.bind();
  netdiskDispatchArtistCombobox.sync();
}

function setNetdiskDispatchAdhocVisible(visible) {
  const adhoc = $('#netdiskDispatchAdhocFields');
  if (!adhoc) return;
  adhoc.hidden = !visible;
  if (visible) {
    syncNetdiskDispatchArtistOptions();
  }
}

let netdiskDispatchResolveSeq = 0;

export async function resolveNetdiskDispatchPost() {
  const input = $('#netdiskDispatchInput');
  const preview = $('#netdiskDispatchPreview');
  const submitBtn = $('#netdiskDispatchSubmitBtn');
  if (!input || !preview) return;
  const resolveSeq = ++netdiskDispatchResolveSeq;
  const raw = input.value.trim();
  if (!raw) {
    toast('请输入作品 ID 或链接', 'warn');
    return;
  }
  const extractedUrlMatch = raw.match(/https?:\/\/[^\s"'<>，。；！）)]+/i);
  const inlineCodeMatch = raw.match(/(?:提取码|解压密码|密码|passcode|pwd|pw)\s*[:：=\-]?\s*([A-Za-z0-9._-]{3,64})/i);
  const candidateUrl = extractedUrlMatch ? extractedUrlMatch[0] : '';
  const idMatch = raw.match(/\/post\/(\d+)/) || raw.match(/^(\d+)$/);
  const postId = idMatch ? Number(idMatch[1]) : null;
  const isLink = Boolean(candidateUrl) || /^https?:\/\//i.test(raw);
  // A scheme-prefixed non-http input (file://, ftp://, ...) is neither a post
  // id nor a deliverable link; naming the protocol beats the generic
  // "未在画库中找到该作品" answer the fall-through would give.
  const schemeMatch = raw.match(/^([a-z][a-z0-9+.-]*):\/\//i);
  if (schemeMatch && !isLink) {
    preview.hidden = true;
    setNetdiskDispatchAdhocVisible(false);
    toast(`${t('仅支持 http 或 https 链接，不支持 {schemeMatch}://', {schemeMatch: schemeMatch[1]})}`, 'warn');
    return;
  }

  state.netdiskResolvedPost = null;
  state.netdiskResolvedLink = null;
  if (submitBtn) submitBtn.disabled = true;

  const isStaleResolve = () => resolveSeq !== netdiskDispatchResolveSeq || input.value.trim() !== raw;

  if (postId) {
    // The list search matches title, source-site post_id, and the internal
    // numeric id (pawchive.rs matches id exactly for a numeric query), so one
    // pass covers every id shape a user can paste.
    try {
      const res = await API.get(`/api/pawchive/posts?search=${encodeURIComponent(String(postId))}&limit=20`);
      if (isStaleResolve()) return;
      const posts = Array.isArray(res?.posts) ? res.posts : [];
      const matched = posts.find(p => Number(p.id) === postId || String(p.post_id) === String(postId));
      if (matched) {
        state.netdiskResolvedPost = matched;
        setNetdiskDispatchAdhocVisible(false);
        preview.hidden = false;
        const extCount = matched.external_link_count || (matched.has_external_links ? 1 : 0);
        preview.innerHTML = `<strong>${escHtml(matched.title || matched.post_id || '作品')}</strong>
          <div>${t('画师：{artist} \u00b7 日期：{day} \u00b7 外部网盘链接：{count} 个', {artist: escHtml(matched.artist_name || '未知'), day: escHtml(matched.day || '无日期'), count: extCount})}</div>`;
        if (submitBtn) submitBtn.disabled = false;
        toast('已解析作品', 'info');
        return;
      }
    } catch (e) {
      if (isStaleResolve()) return;
      // Fall through
    }
  }

  if (isStaleResolve()) return;

  const effectiveLink = candidateUrl || (/^https?:\/\//i.test(raw) ? raw : '');
  if (effectiveLink) {
    state.netdiskResolvedLink = effectiveLink;
    if (inlineCodeMatch && inlineCodeMatch[1]) {
      const pwdInput = $('#netdiskDispatchPasswordInput');
      if (pwdInput && !pwdInput.value.trim()) {
        pwdInput.value = inlineCodeMatch[1];
      }
    }
    setNetdiskDispatchAdhocVisible(true);
    preview.hidden = false;
    preview.innerHTML = `<strong>直接投递链接</strong><div>${escHtml(effectiveLink)}</div>`;
    if (submitBtn) submitBtn.disabled = false;
    toast('链接已就绪', 'info');
    return;
  }

  setNetdiskDispatchAdhocVisible(false);
  preview.hidden = true;
  toast('未在画库中找到该作品，且不是有效链接', 'warn');
}

export async function submitNetdiskDispatch() {
  const input = $('#netdiskDispatchInput');
  const preview = $('#netdiskDispatchPreview');
  const submitBtn = $('#netdiskDispatchSubmitBtn');

  // The 409 retry re-enters doSubmit, so the target is recomputed at the point
  // of use instead of being closed over: the operator can resolve one work,
  // edit the field to another, confirm the retry, and the old work must not be
  // submitted. A resolution that no longer validates refuses the submit.
  function buildPayload() {
    const resolvedPost = state.netdiskResolvedPost;
    if (resolvedPost) {
      return { post_id: Number(resolvedPost.id) };
    }
    const rawTrimmed = input?.value.trim() || '';
    const extracted = rawTrimmed.match(/https?:\/\/[^\s"'<>，。；！）)]+/i);
    const currentLink = state.netdiskResolvedLink || (extracted ? extracted[0] : null);
    if (!currentLink) return null;
    const payload = { link: currentLink };
    const artistVal = Number($('#netdiskDispatchArtistSelect')?.value || 0);
    if (Number.isFinite(artistVal) && artistVal > 0) payload.artist_id = artistVal;
    const pwdVal = ($('#netdiskDispatchPasswordInput')?.value || '').trim();
    if (pwdVal) payload.password = pwdVal;
    const titleVal = ($('#netdiskDispatchTitleInput')?.value || '').trim();
    if (titleVal) payload.title = titleVal;
    return payload;
  }

  if (!buildPayload()) {
    toast('请先输入并解析作品或链接', 'warn');
    return;
  }

  if (isActionBusy('netdiskDispatchSubmit')) return;
  setActionBusy('netdiskDispatchSubmit', '', true);
  if (submitBtn) submitBtn.disabled = true;

  try {
    if (!(await ensureNetdiskDispatchReady())) {
      setActionBusy('netdiskDispatchSubmit', '', false);
      if (submitBtn) submitBtn.disabled = !buildPayload();
      return;
    }
  } catch (err) {
    setActionBusy('netdiskDispatchSubmit', '', false);
    if (submitBtn) submitBtn.disabled = !buildPayload();
    throw err;
  }

  async function doSubmit(extra = {}) {
    const payload = buildPayload();
    if (!payload) {
      toast('投递目标已改变，请重新解析后再提交', 'warn');
      setActionBusy('netdiskDispatchSubmit', '', false);
      if (submitBtn) submitBtn.disabled = true;
      return null;
    }
    // Set when a 409 confirmation started a forced retry: that nested call owns
    // the busy key and the button, so this frame must not release them.
    let retried = false;
    try {
      const res = await API.postJson('/api/netdisk/jobs', { ...payload, ...extra });
      if (res.auto_start) {
        toast('已投递到 JDownloader，任务将自动开始', 'info');
      } else {
        toast('已投递到 JDownloader 收集器，请在网盘面板或链接收集器中确认开始', 'info');
      }
      netdiskDispatchResolveSeq += 1;
      state.netdiskResolvedPost = null;
      state.netdiskResolvedLink = null;
      if (input) input.value = '';
      const pwdInput = $('#netdiskDispatchPasswordInput');
      if (pwdInput) pwdInput.value = '';
      const titleInput = $('#netdiskDispatchTitleInput');
      if (titleInput) titleInput.value = '';
      setNetdiskDispatchAdhocVisible(false);
      if (preview) {
        preview.hidden = true;
        preview.replaceChildren();
      }
      await loadNetdiskPanel();
      renderNetdiskPanel();
      return res;
    } catch (err) {
      const retryResult = confirmNetdiskForceRetry(
        err,
        () => doSubmit({ force: true }),
        { alreadyForced: Boolean(extra.force) },
      );
      if (retryResult !== undefined) {
        // null means the operator declined the retry: release normally. A
        // Promise means the forced submit is still in flight, so the outer
        // finally must leave the busy key and the disabled button to it.
        retried = Boolean(retryResult);
        return retryResult;
      }
      toast('投递失败：' + (err.message || err), 'error');
      return null;
    } finally {
      if (!retried) {
        setActionBusy('netdiskDispatchSubmit', '', false);
        if (submitBtn) submitBtn.disabled = !buildPayload();
      }
    }
  }

  return doSubmit();
}

export function confirmNetdiskForceRetry(err, onRetry, options = {}) {
  const alreadyForced = Boolean(options && options.alreadyForced);
  if (alreadyForced) return undefined;
  const existingTaskId = err?.body?.existing_task_id;
  if (err && err.status === 409 && existingTaskId) {
    const retry = window.confirm(t('该作品已有投递任务正在进行中，是否重新投递？'));
    if (retry && typeof onRetry === 'function') {
      return onRetry();
    }
    return null;
  }
  return undefined;
}
