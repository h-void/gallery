// Maintenance 网盘下载 panel: JDownloader local-bridge settings, pairing script,
// directory checks, manual dispatch, and task list.

import { API } from '../../api.js';
import { state, isActionBusy, setActionBusy } from '../../store.js';
import {
  $, $$, escHtml, isAbortError, copyText, prepareSearchQuery, preparedSearchMatches, setHtmlIfChanged,
} from '../../utils.js';
import { toast, logUiAction } from '../../logging.js';
import { t } from '../../i18n.js';
import { createArtistSelectCombobox } from '../../combobox.js';
import {
  createFoldableList, createSettingsForm, runBusyAction,
  elVal, elChecked, setElVal, setElChecked, setElDisabled, setElHidden, setElText,
} from './shared.js';

let netdiskPanelRequest = null;
let netdiskSettingsSaveRevision = 0;
let netdiskDispatchResolveSeq = 0;

export const NETDISK_INTERVAL_MIN = 5;
export const NETDISK_INTERVAL_MAX = 300;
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

export const NETDISK_STATES = ['未配置', '连接中', '已连接', '已断开', '设备离线', '凭据失效', '路径不可用', '待核对'];
export const NETDISK_JOB_STATES = [
  '待解析', '解析中', '待开始', '下载中', '已暂停', '需处理', '下载完成', '待入库', '已入库', '失败', '待核对',
];
export const NETDISK_JOB_ACTIONS = [
  { action: 'start', label: '开始' },
  { action: 'pause', label: '暂停' },
  { action: 'resume', label: '继续' },
  { action: 'retry', label: '重试' },
  { action: 'import', label: '入库' },
  { action: 'remove', label: '移除任务', confirm: '移除任务记录？已下载文件不会删除。' },
];
const NETDISK_ACTION_STATES = {
  start: ['issued'],
  pause: ['submitted'],
  resume: ['submitted'],
  retry: ['issued', 'submitted', 'confirmed'],
  import: ['confirmed'],
  remove: ['issued', 'submitted', 'confirmed'],
};
const NETDISK_STATE_CODES = {
  已连接: 'ok',
  设备离线: 'offline',
  凭据失效: 'warn',
  路径不可用: 'warn',
  未配置: 'unconfigured',
  连接中: 'connecting',
  已断开: 'disconnected',
};
const NETDISK_FORM_SELECTORS = [
  '#netdiskEnabledToggle', '#netdiskAutoStartToggle', '#netdiskAutoImportToggle', '#netdiskCleanupAfterImportToggle',
  '#netdiskStagingDirInput', '#netdiskImportDirInput', '#netdiskIntervalInput', '#netdiskReserveInput',
];
export const NETDISK_JOBS_FOLD_THRESHOLD = 5;

const netdiskForm = createSettingsForm({
  dirtyKey: 'netdiskSettingsDirty',
  badgeSel: '#netdiskDirtyBadge',
});
const netdiskJobsFold = createFoldableList({
  stateKey: 'netdiskJobsExpanded',
  threshold: NETDISK_JOBS_FOLD_THRESHOLD,
  wrapSel: '#netdiskJobsFoldWrap',
  btnSel: '#netdiskJobsFoldBtn',
  render: renderNetdiskJobs,
});

export function clampNetdiskInterval(value) {
  const n = Math.round(Number(value));
  if (!Number.isFinite(n)) return NETDISK_DEFAULTS.check_interval_secs;
  return Math.min(NETDISK_INTERVAL_MAX, Math.max(NETDISK_INTERVAL_MIN, n));
}

export function clampNetdiskReserve(value) {
  const n = Math.round(Number(value));
  return Number.isFinite(n) ? Math.max(NETDISK_RESERVE_MIN, n) : NETDISK_DEFAULTS.reserve_space_gib;
}

export async function loadNetdiskPanel(options = {}) {
  const request = {};
  netdiskPanelRequest = request;
  const saveRevision = netdiskSettingsSaveRevision;
  const editRevision = netdiskForm.revision();
  const fetchOptions = options.signal ? { signal: options.signal } : {};
  state.netdiskLoading = true;
  try {
    const [settings, connection, jobs] = await Promise.allSettled([
      API.get('/api/netdisk/settings', fetchOptions),
      API.get('/api/netdisk/connection', fetchOptions),
      API.get('/api/netdisk/jobs', fetchOptions).then(body => (Array.isArray(body?.jobs) ? body.jobs : [])),
    ]);
    if (netdiskPanelRequest !== request) return;
    if (settings.status === 'fulfilled' && settings.value && typeof settings.value === 'object'
        && Object.keys(settings.value).length > 0 && !netdiskForm.isDirty() && !isActionBusy('netdiskSave')
        && saveRevision === netdiskSettingsSaveRevision && editRevision === netdiskForm.revision()) {
      state.netdiskSettings = { ...NETDISK_DEFAULTS, ...settings.value };
    }
    if (connection.status === 'fulfilled') state.netdiskConnection = connection.value || null;
    else if (!isAbortError(connection.reason)) {
      logUiAction('netdisk connection read failed', { error: String(connection.reason?.message || connection.reason) });
    }
    if (jobs.status === 'fulfilled') state.netdiskJobs = jobs.value;
    if (settings.status === 'rejected' && !isAbortError(settings.reason)) {
      logUiAction('netdisk settings read failed', { error: String(settings.reason?.message || settings.reason) });
    }
  } finally {
    if (netdiskPanelRequest === request) state.netdiskLoading = false;
  }
}

function setButtonBusy(selector, disabled, key) {
  setElDisabled(selector, disabled || isActionBusy(key));
}

export function renderNetdiskPanel() {
  const settings = state.netdiskSettings;
  const disabled = !settings;
  if (!netdiskForm.isDirty()) {
    setElChecked('#netdiskEnabledToggle', settings?.enabled);
    setElChecked('#netdiskAutoStartToggle', settings?.auto_start);
    setElChecked('#netdiskAutoImportToggle', settings?.auto_import);
    setElChecked('#netdiskCleanupAfterImportToggle', settings?.cleanup_after_import);
    if (settings) {
      setElVal('#netdiskStagingDirInput', String(settings.staging_dir || ''));
      setElVal('#netdiskImportDirInput', String(settings.import_dir || ''));
      setElVal('#netdiskIntervalInput', String(settings.check_interval_secs ?? NETDISK_DEFAULTS.check_interval_secs));
      setElVal('#netdiskReserveInput', String(settings.reserve_space_gib ?? NETDISK_DEFAULTS.reserve_space_gib));
    }
  }
  for (const sel of NETDISK_FORM_SELECTORS) setElDisabled(sel, disabled);
  const handshakeOk = Boolean(state.netdiskConnection?.handshaked);
  for (const [sel, okTitle, blockedTitle] of [
    ['#netdiskAutoImportToggle', '能力检查通过后允许开启；仅导入已验证清单', '需要先完成脚本能力握手才能开启下载后入库'],
    ['#netdiskCleanupAfterImportToggle', '能力检查通过后允许开启；入库成功后删除暂存文件并从下载器移除已完成任务', '需要先完成脚本能力握手才能开启入库后清理'],
  ]) {
    const el = $(sel);
    if (el) {
      el.disabled = disabled || !handshakeOk;
      el.title = handshakeOk ? okTitle : blockedTitle;
    }
  }
  const bridgeReady = Boolean(state.netdiskSettings?.bridge_configured);
  const reconnect = Boolean(state.netdiskConnection?.disconnected);
  setButtonBusy('#netdiskSaveBtn', disabled, 'netdiskSave');
  setButtonBusy('#netdiskTestBtn', disabled, 'netdiskTest');
  setButtonBusy('#netdiskPathCheckBtn', disabled, 'netdiskPathCheck');
  setElHidden('#netdiskConnectBtn', !reconnect);
  setButtonBusy('#netdiskConnectBtn', disabled || !bridgeReady, 'netdiskConnect');
  setElHidden('#netdiskDisconnectBtn', reconnect);
  setButtonBusy('#netdiskDisconnectBtn', disabled || !bridgeReady, 'netdiskDisconnect');
  setButtonBusy('#netdiskScriptBtn', disabled || isActionBusy('netdiskResetPairing'), 'netdiskScript');
  setButtonBusy('#netdiskResetPairingBtn', disabled || isActionBusy('netdiskScript'), 'netdiskResetPairing');
  renderNetdiskStatus();
  renderNetdiskJobs();
  renderNetdiskScript();
}

export function netdiskStateCode(label) {
  return NETDISK_STATE_CODES[label] || 'unknown';
}

export function renderNetdiskStatus() {
  const el = $('#netdiskStatusText');
  if (!el) return;
  const conn = state.netdiskConnection;
  const raw = String(conn?.state || (state.netdiskSettings?.bridge_configured ? '连接中' : '未配置'));
  const label = NETDISK_STATES.includes(raw) ? raw : '待核对';
  const parts = [label];
  if (conn?.connected && conn.handshaked && conn.move_isolated === false) {
    parts.push(conn.auto_start_enabled === true
      ? 'JDownloader 全局自动开始未关闭，已停止移入'
      : '无法读取 JDownloader 自动开始设置，已停止移入');
  }
  el.textContent = parts.join(' \u00b7 ');
  el.dataset.netdiskState = netdiskStateCode(label);
}

export function isNetdiskJobCompleted(job) {
  if (!job) return false;
  const total = Number(job.total ?? 0);
  if (total > 0 && Number(job.linked ?? 0) >= total) return true;
  return String(job.state_label || '') === '已入库';
}

export function setNetdiskJobFilter(filter) {
  state.netdiskJobFilter = ['pending', 'completed'].includes(filter) ? filter : 'all';
  state.netdiskJobsExpanded = false;
  renderNetdiskJobs();
}

export function toggleNetdiskJobsFold() {
  netdiskJobsFold.toggle();
}

export function renderNetdiskJobs() {
  const list = $('#netdiskJobList');
  const count = $('#netdiskJobCount');
  const allJobs = Array.isArray(state.netdiskJobs) ? state.netdiskJobs : [];
  const jobSearch = String($('#netdiskJobSearch')?.value ?? state.netdiskJobSearch ?? '').trim();
  const prepared = jobSearch ? prepareSearchQuery(jobSearch) : null;
  const searched = prepared
    ? allJobs.filter(j => preparedSearchMatches(prepared, j?.package_name, j?.task_id, j?.state_label, j?.attention))
    : allJobs;
  const completed = searched.filter(isNetdiskJobCompleted);
  const pending = searched.filter(j => !isNetdiskJobCompleted(j));
  setElText('#netdiskJobCountAll', searched.length ? `（${searched.length}）` : '');
  setElText('#netdiskJobCountPending', pending.length ? `（${pending.length}）` : '');
  setElText('#netdiskJobCountCompleted', completed.length ? `（${completed.length}）` : '');

  const currentFilter = state.netdiskJobFilter || 'all';
  $$('#netdiskJobTags [data-netdisk-filter]')?.forEach(btn => {
    const active = btn.dataset.netdiskFilter === currentFilter;
    btn.classList.toggle('active', active);
    btn.setAttribute?.('aria-pressed', active ? 'true' : 'false');
  });

  const filtered = currentFilter === 'pending' ? pending : (currentFilter === 'completed' ? completed : searched);
  if (count) {
    if (!allJobs.length) count.textContent = '';
    else if (jobSearch) count.textContent = t('找到 {filtered} / 共 {allJobs} 个任务', { filtered: filtered.length, allJobs: allJobs.length });
    else if (currentFilter === 'all') count.textContent = t('共 {allJobs} 个任务', { allJobs: allJobs.length });
    else if (currentFilter === 'pending') count.textContent = t('未完成 {pendingJobs} 个', { pendingJobs: pending.length });
    else count.textContent = t('已完成 {completedJobs} 个', { completedJobs: completed.length });
  }
  if (!list) return;
  if (!allJobs.length) {
    setHtmlIfChanged(list, '<div class="move-empty small">还没有网盘任务</div>');
    netdiskJobsFold.hide();
    return;
  }
  if (!filtered.length) {
    const emptyText = jobSearch ? '未找到匹配的网盘任务' : (currentFilter === 'pending' ? '没有未完成的任务' : '没有已完成的任务');
    setHtmlIfChanged(list, `<div class="move-empty small">${emptyText}</div>`);
    netdiskJobsFold.hide();
    return;
  }

  let visible = filtered;
  if (jobSearch) {
    netdiskJobsFold.hide();
  } else {
    ({ visible } = netdiskJobsFold.apply(filtered, {
      expandText: n => t('展开剩余 {hiddenCount} 项', { hiddenCount: n }),
      collapseText: '收起',
    }));
  }

  setHtmlIfChanged(list, visible.map(job => {
    const id = escHtml(String(job.task_id ?? ''));
    const name = escHtml(String(job.package_name || job.task_id || '未命名任务'));
    const rawLabel = String(job.state_label || '');
    const label = escHtml(NETDISK_JOB_STATES.includes(rawLabel) ? rawLabel : '待核对');
    const links = Number(job.link_count ?? 0);
    const total = Number(job.total ?? 0);
    const linked = Number(job.linked ?? 0);
    const meta = [t('状态 {label}', { label })];
    if (links > 0) meta.push(t('{links} 条链接', { links }));
    if (total > 0) meta.push(t('已入库 {linked}/{total}', { linked, total }));
    if (job.attention) meta.push(escHtml(String(job.attention)));
    const actions = NETDISK_JOB_ACTIONS.map(item => {
      const enabled = (NETDISK_ACTION_STATES[item.action] || []).includes(String(job.state || ''))
        && !isActionBusy(`netdiskJob:${job.task_id}:${item.action}`);
      return `<button class="btn" type="button" data-netdisk-job-action="${item.action}"`
        + ` data-netdisk-job="${id}"${enabled ? '' : ' disabled'}>${escHtml(item.label)}</button>`;
    }).join('');
    return `<div class="netdisk-job-item" data-netdisk-job-row="${id}"><div class="netdisk-job-main">`
      + `<div class="netdisk-job-title">${name}</div><div class="netdisk-job-meta">${meta.join(' &#183; ')}</div>`
      + `</div><div class="netdisk-job-actions">${actions}</div></div>`;
  }).join(''));
}

export function renderNetdiskScript() {
  const box = $('#netdiskScriptBox');
  const pre = $('#netdiskScriptText');
  if (!box || !pre) return;
  const script = state.netdiskScript;
  box.hidden = !script;
  pre.textContent = script ? String(script.script || '') : '';
  if (script) {
    setElText('#netdiskScriptHint',
      '在 JDownloader 的 Event Scripter 中替换原脚本，设为每 10 秒运行并批准权限。'
      + '查看和复制不会更换密钥；重置配对后须替换 JD 脚本。脚本包含配对密钥，请勿分享。');
  }
}

export function markNetdiskSettingsDirty() {
  netdiskForm.markDirty();
}

function readNetdiskForm() {
  const settings = state.netdiskSettings || NETDISK_DEFAULTS;
  return {
    enabled: elChecked('#netdiskEnabledToggle'),
    auto_start: elChecked('#netdiskAutoStartToggle'),
    auto_import: elChecked('#netdiskAutoImportToggle'),
    cleanup_after_import: elChecked('#netdiskCleanupAfterImportToggle'),
    staging_dir: elVal('#netdiskStagingDirInput').trim(),
    import_dir: elVal('#netdiskImportDirInput').trim(),
    check_interval_secs: clampNetdiskInterval(elVal('#netdiskIntervalInput')),
    reserve_space_gib: clampNetdiskReserve(elVal('#netdiskReserveInput')),
    bridge_configured: Boolean(settings.bridge_configured),
  };
}

export async function saveNetdiskSettings() {
  if (isActionBusy('netdiskSave')) return;
  const payload = readNetdiskForm();
  if (!payload.staging_dir) { toast('请先填写暂存目录', 'warn'); return; }
  netdiskSettingsSaveRevision += 1;
  const save = netdiskForm.beginSave();
  let saved = false;
  await runBusyAction('netdiskSave', async () => {
    await API.putJson('/api/netdisk/settings', payload);
    if (save.commit()) state.netdiskSettings = payload;
    saved = true;
    toast('网盘设置已保存');
  }, {
    button: '#netdiskSaveBtn',
    silentAbort: false,
    errorToast: e => String(e?.message || e),
    onFinally: () => {
      netdiskSettingsSaveRevision += 1;
      renderNetdiskPanel();
    },
  });
  if (saved) {
    await loadNetdiskPanel();
    renderNetdiskPanel();
  }
}

export async function testNetdiskConnection() {
  await runBusyAction('netdiskTest', async () => {
    const body = await API.post('/api/netdisk/test');
    const parts = [];
    if (body?.disconnected || body?.state === '已断开') parts.push('已断开连接，请重新连接');
    else if (body?.connected && body?.handshaked) parts.push('已连接');
    else if (body?.state === '设备离线') parts.push('设备离线，请检查 JDownloader 和连接脚本');
    else if (body?.bridge_configured) parts.push('配对密钥已生成 \u00b7 等待下载器连接');
    else parts.push('尚未生成配对密钥');
    if (body?.enabled === false) parts.push('网盘下载已关闭');
    toast(parts.join(' \u00b7 ') || '待核对', body?.connected ? 'success' : 'warn');
    try { state.netdiskConnection = await API.get('/api/netdisk/connection'); }
    catch (e) { if (!isAbortError(e)) logUiAction('netdisk connection read failed', { error: String(e?.message || e) }); }
  }, {
    button: '#netdiskTestBtn',
    silentAbort: false,
    errorToast: e => String(e?.message || e),
    onFinally: renderNetdiskPanel,
  });
}

export async function checkNetdiskPaths() {
  const staging = elVal('#netdiskStagingDirInput').trim();
  if (!staging) { toast('请先填写暂存目录', 'warn'); return; }
  await runBusyAction('netdiskPathCheck', async () => {
    const body = await API.postJson('/api/netdisk/path-check', {
      staging_dir: staging,
      import_dir: elVal('#netdiskImportDirInput').trim(),
    });
    const reasons = [];
    if (body?.staging?.ok === false) reasons.push(t('暂存目录：{reason}', { reason: body.staging.reason || '不可用' }));
    if (body?.import?.ok === false) reasons.push(t('入库目录：{reason}', { reason: body.import.reason || '不可用' }));
    const ok = body?.ok !== false && reasons.length === 0;
    toast(ok ? '目录检查通过' : reasons.join(' \u00b7 '), ok ? 'info' : 'error');
  }, {
    button: '#netdiskPathCheckBtn',
    silentAbort: false,
    errorToast: e => String(e?.message || e),
    onFinally: () => setButtonBusy('#netdiskPathCheckBtn', !state.netdiskSettings, 'netdiskPathCheck'),
  });
}

export async function connectNetdisk() {
  await runBusyAction('netdiskConnect', async () => {
    state.netdiskConnection = await API.post('/api/netdisk/connect');
    toast(state.netdiskConnection?.connected ? '已连接' : '等待下载器连接');
  }, {
    button: '#netdiskConnectBtn',
    silentAbort: false,
    errorToast: e => String(e?.message || e),
    onFinally: renderNetdiskPanel,
  });
}

export async function disconnectNetdisk() {
  await runBusyAction('netdiskDisconnect', async () => {
    await API.post('/api/netdisk/disconnect');
    if (state.netdiskConnection) {
      state.netdiskConnection = {
        ...state.netdiskConnection,
        connected: false,
        handshaked: false,
        disconnected: true,
        state: '已断开',
      };
    }
    toast('已断开连接。已投递的任务会继续下载。');
  }, {
    button: '#netdiskDisconnectBtn',
    silentAbort: false,
    errorToast: e => String(e?.message || e),
    onFinally: renderNetdiskPanel,
  });
}

export async function generateNetdiskScript() {
  if (isActionBusy('netdiskResetPairing')) return;
  await runBusyAction('netdiskScript', async () => {
    state.netdiskScript = (await API.postJson('/api/netdisk/script', {})) || null;
    await loadNetdiskPanel({ render: false });
  }, {
    button: '#netdiskScriptBtn',
    silentAbort: false,
    errorToast: e => String(e?.message || e),
    onFinally: renderNetdiskPanel,
  });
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
    await loadNetdiskPanel({ render: false });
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

export async function runNetdiskJobAction(taskId, action) {
  const key = `netdiskJob:${taskId}:${action}`;
  if (isActionBusy(key)) return;
  const item = NETDISK_JOB_ACTIONS.find(entry => entry.action === action);
  if (item?.confirm && typeof window !== 'undefined' && typeof window.confirm === 'function'
      && !window.confirm(t(item.confirm))) {
    return;
  }
  await runBusyAction(key, async () => {
    renderNetdiskJobs();
    await API.postJson(`/api/netdisk/jobs/${encodeURIComponent(taskId)}/${action}`, { link_ids: [] });
    await loadNetdiskPanel();
    renderNetdiskPanel();
  }, {
    silentAbort: false,
    errorToast: e => String(e?.message || e),
    onFinally: renderNetdiskJobs,
  });
}

export async function ensureNetdiskDispatchReady() {
  if (!state.netdiskConnection) {
    try { state.netdiskConnection = await API.get('/api/netdisk/connection'); }
    catch (e) { if (!isAbortError(e)) state.netdiskConnection = null; }
  }
  if (!state.netdiskConnection?.connected) {
    toast('下载器未连接，请先在网盘面板完成配对', 'warn');
    return false;
  }
  if (!state.netdiskSettings) {
    try {
      const res = await API.get('/api/netdisk/settings');
      if (res && typeof res === 'object' && typeof res.enabled === 'boolean') {
        state.netdiskSettings = { ...NETDISK_DEFAULTS, ...res };
      }
    } catch {}
  }
  if (state.netdiskSettings && state.netdiskSettings.enabled === false) {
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
    } catch { artists = []; }
  }
  const previous = String(select.value || '');
  const fallback = !previous && state.currentArtist?.id ? String(state.currentArtist.id) : previous;
  select.innerHTML = [
    `<option value="">${escHtml(t('自动匹配作品'))}</option>`,
    ...artists.map(a => {
      const id = String(a.id);
      return `<option value="${escHtml(id)}" data-i18n-skip${id === fallback ? ' selected' : ''}>`
        + `${escHtml(a.name || `画师 #${id}`)}</option>`;
    }),
  ].join('');
  select.value = fallback && artists.some(a => String(a.id) === fallback) ? fallback : '';
  netdiskDispatchArtistCombobox.bind();
  netdiskDispatchArtistCombobox.sync();
}

function setNetdiskDispatchAdhocVisible(visible) {
  const adhoc = $('#netdiskDispatchAdhocFields');
  if (!adhoc) return;
  adhoc.hidden = !visible;
  if (visible) syncNetdiskDispatchArtistOptions();
}

export async function resolveNetdiskDispatchPost() {
  const input = $('#netdiskDispatchInput');
  const preview = $('#netdiskDispatchPreview');
  const submitBtn = $('#netdiskDispatchSubmitBtn');
  if (!input || !preview) return;
  const resolveSeq = ++netdiskDispatchResolveSeq;
  const raw = input.value.trim();
  if (!raw) { toast('请输入作品 ID 或链接', 'warn'); return; }
  const candidateUrl = raw.match(/https?:\/\/[^\s"'<>，。；！）)]+/i)?.[0] || '';
  const inlineCode = raw.match(/(?:提取码|解压密码|密码|passcode|pwd|pw)\s*[:：=\-]?\s*([A-Za-z0-9._-]{3,64})/i)?.[1] || '';
  const idMatch = raw.match(/\/post\/(\d+)/) || raw.match(/^(\d+)$/);
  const postId = idMatch ? Number(idMatch[1]) : null;
  const isLink = Boolean(candidateUrl) || /^https?:\/\//i.test(raw);
  const schemeMatch = raw.match(/^([a-z][a-z0-9+.-]*):\/\//i);
  if (schemeMatch && !isLink) {
    preview.hidden = true;
    setNetdiskDispatchAdhocVisible(false);
    toast(t('仅支持 http 或 https 链接，不支持 {schemeMatch}://', { schemeMatch: schemeMatch[1] }), 'warn');
    return;
  }

  state.netdiskResolvedPost = null;
  state.netdiskResolvedLink = null;
  if (submitBtn) submitBtn.disabled = true;
  const isStale = () => resolveSeq !== netdiskDispatchResolveSeq || input.value.trim() !== raw;

  if (postId) {
    try {
      const res = await API.get(`/api/pawchive/posts?search=${encodeURIComponent(String(postId))}&limit=20`);
      if (isStale()) return;
      const matched = (Array.isArray(res?.posts) ? res.posts : [])
        .find(p => Number(p.id) === postId || String(p.post_id) === String(postId));
      if (matched) {
        state.netdiskResolvedPost = matched;
        setNetdiskDispatchAdhocVisible(false);
        preview.hidden = false;
        const extCount = matched.external_link_count || (matched.has_external_links ? 1 : 0);
        preview.innerHTML = `<strong>${escHtml(matched.title || matched.post_id || '作品')}</strong>`
          + `<div>${t('画师：{artist} \u00b7 日期：{day} \u00b7 外部网盘链接：{count} 个', {
            artist: escHtml(matched.artist_name || '未知'),
            day: escHtml(matched.day || '无日期'),
            count: extCount,
          })}</div>`;
        if (submitBtn) submitBtn.disabled = false;
        toast('已解析作品', 'info');
        return;
      }
    } catch { if (isStale()) return; }
  }
  if (isStale()) return;

  const effectiveLink = candidateUrl || (/^https?:\/\//i.test(raw) ? raw : '');
  if (effectiveLink) {
    state.netdiskResolvedLink = effectiveLink;
    if (inlineCode && !elVal('#netdiskDispatchPasswordInput').trim()) setElVal('#netdiskDispatchPasswordInput', inlineCode);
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

  function buildPayload() {
    if (state.netdiskResolvedPost) return { post_id: Number(state.netdiskResolvedPost.id) };
    const currentLink = state.netdiskResolvedLink
      || (input?.value.trim() || '').match(/https?:\/\/[^\s"'<>，。；！）)]+/i)?.[0];
    if (!currentLink) return null;
    const payload = { link: currentLink };
    const artistVal = Number(elVal('#netdiskDispatchArtistSelect') || 0);
    if (Number.isFinite(artistVal) && artistVal > 0) payload.artist_id = artistVal;
    const pwdVal = elVal('#netdiskDispatchPasswordInput').trim();
    if (pwdVal) payload.password = pwdVal;
    const titleVal = elVal('#netdiskDispatchTitleInput').trim();
    if (titleVal) payload.title = titleVal;
    return payload;
  }

  if (!buildPayload()) { toast('请先输入并解析作品或链接', 'warn'); return; }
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
    let retried = false;
    try {
      const res = await API.postJson('/api/netdisk/jobs', { ...payload, ...extra });
      toast(res.auto_start
        ? '已投递到 JDownloader，任务将自动开始'
        : '已投递到 JDownloader 收集器，请在网盘面板或链接收集器中确认开始', 'info');
      netdiskDispatchResolveSeq += 1;
      state.netdiskResolvedPost = null;
      state.netdiskResolvedLink = null;
      setElVal('#netdiskDispatchInput', '');
      setElVal('#netdiskDispatchPasswordInput', '');
      setElVal('#netdiskDispatchTitleInput', '');
      setNetdiskDispatchAdhocVisible(false);
      if (preview) { preview.hidden = true; preview.replaceChildren(); }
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
  if (options?.alreadyForced) return undefined;
  if (err && err.status === 409 && err?.body?.existing_task_id) {
    const retry = window.confirm(t('该作品已有投递任务正在进行中，是否重新投递？'));
    return retry && typeof onRetry === 'function' ? onRetry() : null;
  }
  return undefined;
}
