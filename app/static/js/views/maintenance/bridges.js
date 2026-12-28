// Lazy-loaded External Bridges & Reverse Lookup Settings Workbench.
// Mounted on demand under Maintenance -> Automation (`#bridgesWorkbenchRoot`):
// Browser Web Clipper, Multi-source Subscriptions, aria2 RPC, SauceNAO settings.

import { API, isEndpointUnavailableError } from '../../api.js';
import { state, isActionBusy } from '../../store.js';
import {
  $, escHtml, formatSize, formatServerTime, joinUiMeta, copyText, isAbortError,
} from '../../utils.js';
import { toast, logUiAction } from '../../logging.js';
import { t } from '../../i18n.js';
import {
  runBusyAction, loadEndpoint, bindDelegated, isValidHttpUrl, errMsg, fetchOpts,
  elVal, elChecked, setElVal, htmlSection, htmlEmpty, htmlBtn, htmlArtistOpts,
} from './shared.js';

export const EXTERNAL_SOURCE_KINDS = ['kemono_mirror', 'rss', 'atom'];
const SECRET_MASK_SENTINEL = '********';
const MASK_DOTS = '\u2022\u2022\u2022\u2022\u2022\u2022\u2022\u2022';
const SKIP_RETRY = { skipInitializingRetry: true };

const ARIA2_STATUS_LABELS = {
  active: '活跃',
  waiting: '等待',
  queued: '等待',
  paused: '已暂停',
  complete: '已完成',
  completed: '已完成',
  stopped: '已完成',
  error: '失败',
  failed: '失败',
};

const initialBridgesState = () => ({
  clipperSettings: null,
  clipperUnavailable: false,
  clipperDirty: false,
  clipperRotatedToken: '',
  clipperShowPlainToken: false,
  sources: [],
  sourcesUnavailable: false,
  editingSourceId: null,
  pollResultsById: {},
  aria2Settings: null,
  aria2Status: null,
  aria2Unavailable: false,
  aria2Dirty: false,
  reverseSettings: null,
  reverseUnavailable: false,
  reverseDirty: false,
});

const bridgesState = initialBridgesState();

export const resetBridgesState = () => { Object.assign(bridgesState, initialBridgesState()); };

export function getBridgesStateSnapshot() {
  return {
    clipperSettings: bridgesState.clipperSettings,
    clipperUnavailable: bridgesState.clipperUnavailable,
    clipperRotatedToken: bridgesState.clipperRotatedToken,
    sources: bridgesState.sources,
    sourcesUnavailable: bridgesState.sourcesUnavailable,
    aria2Settings: bridgesState.aria2Settings,
    aria2Status: bridgesState.aria2Status,
    aria2Unavailable: bridgesState.aria2Unavailable,
    reverseSettings: bridgesState.reverseSettings,
    reverseUnavailable: bridgesState.reverseUnavailable,
  };
}

// ---- Pure validators & formatters ----

export function maskSecretToken(raw) {
  const text = String(raw ?? '').trim();
  if (!text) return '';
  if (/^[*•]+$/.test(text) || text.length <= 8) return MASK_DOTS;
  return `${text.slice(0, 4)}\u2022\u2022\u2022\u2022${text.slice(-4)}`;
}

export function externalSourceKindLabel(kind) {
  const key = String(kind || '').trim().toLowerCase();
  if (key === 'kemono_mirror') return t('Kemono 镜像');
  if (key === 'rss') return 'RSS 2.0';
  if (key === 'atom') return 'Atom 1.0';
  return kind || '--';
}

function resolveSecretValue(raw, configured) {
  const text = String(raw || '').trim();
  if (text && text !== SECRET_MASK_SENTINEL) return text;
  return configured ? SECRET_MASK_SENTINEL : '';
}

export function validateExternalSourceDraft(draft = {}) {
  const errors = [];
  const kind = String(draft.kind || '').trim().toLowerCase();
  if (!EXTERNAL_SOURCE_KINDS.includes(kind)) errors.push(t('请选择有效的外部订阅源类型'));
  const name = String(draft.name || '').trim().slice(0, 120);
  if (!name) errors.push(t('请填写订阅源名称'));
  const feedUrl = String(draft.feed_url || '').trim();
  if (!isValidHttpUrl(feedUrl)) errors.push(t('请填写有效的订阅地址（仅支持 http/https）'));
  const baseUrl = String(draft.base_url || '').trim();
  if (kind === 'kemono_mirror') {
    if (!isValidHttpUrl(baseUrl)) errors.push(t('自定义 Kemono 镜像须填写有效的镜像根地址（http/https）'));
  } else if (baseUrl && !isValidHttpUrl(baseUrl)) {
    errors.push(t('镜像或站点根地址须为有效的 http/https 地址'));
  }
  let artistId = null;
  if (draft.artist_id != null && String(draft.artist_id).trim() !== '') {
    const parsedId = Number(draft.artist_id);
    if (!Number.isInteger(parsedId) || parsedId <= 0) errors.push(t('关联画师 ID 无效'));
    else artistId = parsedId;
  }
  return {
    valid: errors.length === 0,
    errors,
    payload: {
      kind: EXTERNAL_SOURCE_KINDS.includes(kind) ? kind : 'rss',
      name,
      base_url: baseUrl,
      feed_url: feedUrl,
      artist_id: artistId,
      enabled: draft.enabled !== false,
      auto_dispatch_aria2: Boolean(draft.auto_dispatch_aria2),
    },
  };
}

export function validateAria2SettingsDraft(draft = {}) {
  const errors = [];
  const enabled = Boolean(draft.enabled);
  const rpcUrl = String(draft.rpc_url || '').trim();
  if ((enabled || rpcUrl) && !isValidHttpUrl(rpcUrl)) {
    errors.push(t('请填写有效的 aria2 RPC 地址（仅支持 http/https）'));
  }
  return {
    valid: errors.length === 0,
    errors,
    payload: {
      enabled,
      rpc_url: rpcUrl,
      default_dir: String(draft.default_dir || '').trim(),
      allow_private_endpoint: draft.allow_private_endpoint !== false,
      rpc_secret: resolveSecretValue(draft.rpc_secret, draft.rpc_secret_configured),
    },
  };
}

export function validateAria2DispatchDraft(draft = {}) {
  const errors = [];
  const url = String(draft.url || '').trim();
  if (!isValidHttpUrl(url)) errors.push(t('请填写有效的下载直链（仅支持 http/https）'));
  const filename = String(draft.filename || '').trim().slice(0, 240);
  if (/[\\/\0]|\.\./.test(filename)) errors.push(t('保存文件名不能包含路径分隔符或上级目录'));
  const artistId = draft.artist_id != null && String(draft.artist_id).trim() !== ''
    ? Number(draft.artist_id) : null;
  return {
    valid: errors.length === 0,
    errors,
    payload: {
      url,
      filename,
      artist_id: Number.isInteger(artistId) && artistId > 0 ? artistId : null,
    },
  };
}

export function validateReverseLookupSettingsDraft(draft = {}) {
  const errors = [];
  const sim = Number(draft.min_similarity ?? 65);
  if (!Number.isFinite(sim) || sim < 1 || sim > 100) {
    errors.push(t('最低相似度阈值须为 1 至 100 之间的数值'));
  }
  return {
    valid: errors.length === 0,
    errors,
    payload: {
      min_similarity: Number.isFinite(sim) ? Math.max(1, Math.min(100, Number(sim.toFixed(1)))) : 65,
      saucenao_api_key: resolveSecretValue(draft.saucenao_api_key, draft.saucenao_api_key_configured),
    },
  };
}

const normalizeAllowedOrigins = raw => (Array.isArray(raw) ? raw : String(raw || '').split(/[\n,]/))
  .map(v => String(v || '').trim()).filter(Boolean);

const artistNameById = id => (
  id == null ? '' : ((state.artists || []).find(a => Number(a.id) === Number(id))?.name || `#${id}`)
);

function aria2TaskProgress(task) {
  const total = Number(task?.totalLength ?? task?.total_length ?? 0);
  const done = Number(task?.completedLength ?? task?.completed_length ?? 0);
  if (total > 0) return `${Math.min(100, Math.round((done / total) * 100))}% (${formatSize(done)} / ${formatSize(total)})`;
  return done > 0 ? formatSize(done) : '';
}

function aria2TaskTitle(task) {
  if (!task || typeof task !== 'object') return '--';
  if (task.filename) return String(task.filename);
  const f = Array.isArray(task.files) && task.files[0] ? task.files[0] : null;
  if (f?.path) return String(f.path).replace(/\\/g, '/').split('/').pop() || String(f.path);
  return String(f?.uris?.[0]?.uri || task.url || task.gid || '--');
}

function aria2StatusLabel(status) {
  const key = String(status || '').trim().toLowerCase();
  return ARIA2_STATUS_LABELS[key] ? t(ARIA2_STATUS_LABELS[key]) : (status || '--');
}

// ---- Loaders ----

const loadBridgeSection = (url, options, unavailKey, applyRes, onUnavail = null) => loadEndpoint(
  async () => {
    const res = await API.get(url, fetchOpts(options, SKIP_RETRY));
    bridgesState[unavailKey] = false;
    return applyRes(res);
  },
  {
    shouldRender: options.render !== false,
    render: renderBridgesWorkbench,
    onUnavailable: () => { bridgesState[unavailKey] = true; onUnavail?.(); },
  },
);

export const loadClipperPanel = (options = {}) => loadBridgeSection(
  API.ingestSettingsUrl(), options, 'clipperUnavailable',
  res => (bridgesState.clipperSettings = res?.settings || res || {}),
);

export const loadExternalSourcesPanel = (options = {}) => loadBridgeSection(
  API.bridgeSourcesUrl(), options, 'sourcesUnavailable',
  res => (bridgesState.sources = Array.isArray(res?.sources)
    ? res.sources : (Array.isArray(res?.items) ? res.items : (Array.isArray(res) ? res : []))),
  () => { bridgesState.sources = []; },
);

export async function loadAria2Panel(options = {}) {
  const opts = fetchOpts(options, SKIP_RETRY);
  const [settingsRes, statusRes] = await Promise.allSettled([
    API.get(API.aria2SettingsUrl(), opts),
    API.get(API.aria2StatusUrl(), opts),
  ]);
  if (settingsRes.status === 'fulfilled') {
    bridgesState.aria2Unavailable = false;
    bridgesState.aria2Settings = settingsRes.value?.settings || settingsRes.value || {};
  } else if (isAbortError(settingsRes.reason)) throw settingsRes.reason;
  else if (isEndpointUnavailableError(settingsRes.reason)) bridgesState.aria2Unavailable = true;

  if (statusRes.status === 'fulfilled') bridgesState.aria2Status = statusRes.value || {};
  else if (isAbortError(statusRes.reason)) throw statusRes.reason;
  else if (!isEndpointUnavailableError(statusRes.reason)) {
    bridgesState.aria2Status = { connected: false, error: errMsg(statusRes.reason) };
  }
  if (options.render !== false) renderBridgesWorkbench();
  return { settings: bridgesState.aria2Settings, status: bridgesState.aria2Status };
}

export const loadReverseLookupSettingsPanel = (options = {}) => loadBridgeSection(
  API.reverseLookupSettingsUrl(), options, 'reverseUnavailable',
  res => (bridgesState.reverseSettings = res?.settings || res || {}),
);

export async function loadBridgesWorkbench(options = {}) {
  const subOpts = { ...options, render: false };
  await Promise.all([
    loadClipperPanel(subOpts),
    loadExternalSourcesPanel(subOpts),
    loadAria2Panel(subOpts),
    loadReverseLookupSettingsPanel(subOpts),
  ]);
  if (options.render !== false) renderBridgesWorkbench();
}

const unavailHit = (key, msg) => ({
  onHit: () => { bridgesState[key] = true; renderBridgesWorkbench(); },
  msg,
});

// ---- Mutations ----

export async function saveClipperSettings() {
  return runBusyAction('bridge-clipper-save', async () => {
    const payload = {
      enabled: elChecked('#bridgeClipperEnabled'),
      default_inbox_artist: elVal('#bridgeClipperInboxInput').trim() || '_Inbox',
      allowed_origins: normalizeAllowedOrigins(elVal('#bridgeClipperOriginsInput')),
    };
    const res = await API.putJson(API.ingestSettingsUrl(), payload);
    bridgesState.clipperUnavailable = false;
    bridgesState.clipperSettings = res?.settings || res || { ...(bridgesState.clipperSettings || {}), ...payload };
    bridgesState.clipperDirty = false;
    renderBridgesWorkbench();
    logUiAction('bridge_clipper_save', {
      enabled: payload.enabled,
      default_inbox_artist: payload.default_inbox_artist,
    });
    toast(t('浏览器剪藏配置已保存'), 'success');
    return true;
  }, {
    readOnly: true,
    fallback: false,
    unavailable: unavailHit('clipperUnavailable', t('当前后端暂未启用浏览器剪藏接口')),
    errorToast: err => t('保存剪藏配置失败：{detail}', { detail: errMsg(err) }),
  });
}

export async function rotateClipperToken() {
  return runBusyAction('bridge-clipper-rotate', async () => {
    const res = await API.postJson(API.ingestTokenRotateUrl(), {});
    const token = String(res?.token || res?.clipper_token || '').trim();
    bridgesState.clipperRotatedToken = token;
    bridgesState.clipperShowPlainToken = false;
    bridgesState.clipperSettings = {
      ...(bridgesState.clipperSettings || {}),
      token_configured: true,
      token_preview: token ? maskSecretToken(token) : (res?.token_preview || ''),
    };
    const copied = token ? await copyText(token) : false;
    renderBridgesWorkbench();
    logUiAction('bridge_clipper_token_rotate', { copied });
    toast(copied
      ? t('已轮换并复制新的 Clipper Token（仅本次展示）')
      : t('已生成新的 Clipper Token，请立即复制保存'), 'success');
    return token || res;
  }, {
    readOnly: true,
    fallback: null,
    unavailable: unavailHit('clipperUnavailable', t('当前后端暂未启用浏览器剪藏接口')),
    errorToast: err => t('轮换 Clipper Token 失败：{detail}', { detail: errMsg(err) }),
  });
}

export async function saveExternalSource(draftOverride = null) {
  return runBusyAction('bridge-source-save', async () => {
    const check = validateExternalSourceDraft(draftOverride || {
      kind: elVal('#bridgeSourceKind', 'rss') || 'rss',
      name: elVal('#bridgeSourceName'),
      base_url: elVal('#bridgeSourceBaseUrl'),
      feed_url: elVal('#bridgeSourceFeedUrl'),
      artist_id: elVal('#bridgeSourceArtistSelect'),
      enabled: elChecked('#bridgeSourceEnabled', true),
      auto_dispatch_aria2: elChecked('#bridgeSourceAutoAria2'),
    });
    if (!check.valid) { toast(check.errors[0], 'error'); return null; }
    const editingId = draftOverride?.id ?? bridgesState.editingSourceId;
    const res = editingId
      ? await API.putJson(API.bridgeSourceUrl(editingId), check.payload)
      : await API.postJson(API.bridgeSourcesUrl(), check.payload);
    bridgesState.editingSourceId = null;
    await loadExternalSourcesPanel({ render: false });
    renderBridgesWorkbench();
    logUiAction(editingId ? 'bridge_source_update' : 'bridge_source_create', {
      kind: check.payload.kind, source_id: editingId || res?.id || res?.source?.id || null,
    });
    toast(editingId ? t('订阅源已更新') : t('已添加外部订阅源'), 'success');
    return res;
  }, {
    readOnly: true,
    fallback: null,
    unavailable: unavailHit('sourcesUnavailable', t('当前后端暂未启用多源订阅桥接接口')),
    errorToast: err => t('保存外部订阅源失败：{detail}', { detail: errMsg(err) }),
  });
}

export async function toggleExternalSourceEnabled(sourceId, nextEnabled) {
  const id = Number(sourceId);
  const existing = Number.isFinite(id) && id > 0
    ? (bridgesState.sources || []).find(s => Number(s.id) === id) : null;
  if (!existing) return false;
  return runBusyAction('bridge-source-toggle', async () => {
    await API.putJson(API.bridgeSourceUrl(id), {
      kind: existing.kind,
      name: existing.name,
      base_url: existing.base_url || '',
      feed_url: existing.feed_url,
      artist_id: existing.artist_id ?? null,
      enabled: Boolean(nextEnabled),
      auto_dispatch_aria2: Boolean(existing.auto_dispatch_aria2),
    });
    existing.enabled = Boolean(nextEnabled);
    renderBridgesWorkbench();
    toast(nextEnabled ? t('已启用该订阅源') : t('已停用该订阅源'), 'success');
    return true;
  }, {
    id,
    readOnly: true,
    fallback: false,
    errorToast: err => t('更新订阅源状态失败：{detail}', { detail: errMsg(err) }),
  });
}

export async function deleteExternalSource(sourceId, { skipConfirm = false } = {}) {
  const id = Number(sourceId);
  if (!Number.isFinite(id) || id <= 0) return false;
  return runBusyAction('bridge-source-delete', async () => {
    await API.del(API.bridgeSourceUrl(id));
    bridgesState.sources = (bridgesState.sources || []).filter(s => Number(s.id) !== id);
    if (Number(bridgesState.editingSourceId) === id) bridgesState.editingSourceId = null;
    delete bridgesState.pollResultsById[id];
    renderBridgesWorkbench();
    logUiAction('bridge_source_delete', { source_id: id });
    toast(t('已删除外部订阅源'), 'success');
    return true;
  }, {
    id,
    readOnly: true,
    fallback: false,
    confirm: skipConfirm ? null : t('确定要删除该外部订阅源吗？'),
    errorToast: err => t('删除外部订阅源失败：{detail}', { detail: errMsg(err) }),
  });
}

export async function pollExternalSource(sourceId) {
  const id = Number(sourceId);
  if (!Number.isFinite(id) || id <= 0) return null;
  return runBusyAction('bridge-source-poll', async () => {
    const res = await API.postJson(API.bridgeSourcePollUrl(id), {}, { timeoutMs: 60000 });
    const newCount = Number(
      res?.new_count ?? res?.fetched_count ?? (Array.isArray(res?.items) ? res.items.length : 0),
    );
    const dispatched = Number(res?.dispatched_count ?? 0);
    bridgesState.pollResultsById[id] = {
      newCount,
      dispatched,
      items: Array.isArray(res?.items) ? res.items.slice(0, 5) : [],
      checkedAt: res?.checked_at || new Date().toISOString(),
    };
    await loadExternalSourcesPanel({ render: false });
    renderBridgesWorkbench();
    logUiAction('bridge_source_poll', { source_id: id, new_count: newCount, dispatched });
    toast(dispatched > 0
      ? t('拉取检查完成：发现 {count} 条更新，已派发 {dispatched} 个下载', { count: newCount, dispatched })
      : t('拉取检查完成：发现 {count} 条内容', { count: newCount }), 'success');
    return res;
  }, {
    id,
    fallback: null,
    renderBefore: renderBridgesWorkbench,
    errorToast: err => t('拉取检查失败：{detail}', { detail: errMsg(err) }),
    onFinally: renderBridgesWorkbench,
  });
}

export async function saveAria2Settings(draftOverride = null) {
  return runBusyAction('bridge-aria2-save', async () => {
    const cur = bridgesState.aria2Settings || {};
    const check = validateAria2SettingsDraft(draftOverride || {
      enabled: elChecked('#bridgeAria2Enabled'),
      rpc_url: elVal('#bridgeAria2RpcUrl'),
      rpc_secret: elVal('#bridgeAria2RpcSecret'),
      rpc_secret_configured: Boolean(cur.rpc_secret_configured || cur.secret_configured),
      default_dir: elVal('#bridgeAria2DefaultDir'),
      allow_private_endpoint: elChecked('#bridgeAria2AllowPrivate', true),
    });
    if (!check.valid) { toast(check.errors[0], 'error'); return false; }
    const res = await API.putJson(API.aria2SettingsUrl(), check.payload);
    bridgesState.aria2Unavailable = false;
    bridgesState.aria2Settings = res?.settings || res || { ...cur, ...check.payload };
    bridgesState.aria2Dirty = false;
    await loadAria2Panel({ render: false });
    renderBridgesWorkbench();
    logUiAction('bridge_aria2_save', { enabled: check.payload.enabled });
    toast(t('aria2 桥接配置已保存'), 'success');
    return true;
  }, {
    readOnly: true,
    fallback: false,
    unavailable: unavailHit('aria2Unavailable', t('当前后端暂未启用 aria2 桥接接口')),
    errorToast: err => t('保存 aria2 配置失败：{detail}', { detail: errMsg(err) }),
  });
}

export async function dispatchAria2Download(draftOverride = null) {
  return runBusyAction('bridge-aria2-dispatch', async () => {
    const check = validateAria2DispatchDraft(draftOverride || {
      url: elVal('#bridgeAria2DispatchUrl'),
      filename: elVal('#bridgeAria2DispatchFilename'),
      artist_id: elVal('#bridgeAria2DispatchArtist'),
    });
    if (!check.valid) { toast(check.errors[0], 'error'); return null; }
    const res = await API.postJson(API.aria2DispatchUrl(), check.payload, { timeoutMs: 30000 });
    setElVal('#bridgeAria2DispatchUrl', '');
    setElVal('#bridgeAria2DispatchFilename', '');
    await loadAria2Panel({ render: false });
    renderBridgesWorkbench();
    logUiAction('bridge_aria2_dispatch', { gid: res?.gid || res?.task?.gid || '' });
    toast(t('已派发下载任务到 aria2'), 'success');
    return res;
  }, {
    readOnly: true,
    fallback: null,
    unavailable: unavailHit('aria2Unavailable', t('当前后端暂未启用 aria2 桥接接口')),
    errorToast: err => t('派发 aria2 任务失败：{detail}', { detail: errMsg(err) }),
  });
}

export async function saveReverseLookupSettings(draftOverride = null) {
  return runBusyAction('bridge-reverse-save', async () => {
    const cur = bridgesState.reverseSettings || {};
    const check = validateReverseLookupSettingsDraft(draftOverride || {
      saucenao_api_key: elVal('#bridgeReverseApiKey'),
      saucenao_api_key_configured: Boolean(cur.saucenao_api_key_configured || cur.api_key_configured),
      min_similarity: $('#bridgeReverseMinSim')?.value ?? 65,
    });
    if (!check.valid) { toast(check.errors[0], 'error'); return false; }
    const res = await API.putJson(API.reverseLookupSettingsUrl(), check.payload);
    bridgesState.reverseUnavailable = false;
    bridgesState.reverseSettings = res?.settings || res || { ...cur, ...check.payload };
    bridgesState.reverseDirty = false;
    renderBridgesWorkbench();
    logUiAction('bridge_reverse_settings_save', { min_similarity: check.payload.min_similarity });
    toast(t('反向搜图配置已保存'), 'success');
    return true;
  }, {
    readOnly: true,
    fallback: false,
    unavailable: unavailHit('reverseUnavailable', t('当前后端暂未启用反向搜图配置接口')),
    errorToast: err => t('保存反向搜图配置失败：{detail}', { detail: errMsg(err) }),
  });
}

// ---- Renderers ----

const bToggle = (id, label, checked, dis) => `<label class="maintenance-auto-toggle">`
  + `<input id="${id}" type="checkbox"${checked ? ' checked' : ''}${dis}><span>${escHtml(label)}</span></label>`;

const bField = (label, ctrl, cls = '') => (
  `<label class="archive-field${cls ? ` ${cls}` : ''}"><span>${escHtml(label)}</span>${ctrl}</label>`
);

const bInput = (id, type, val, placeholder, dis, extra = '') => (
  `<input id="${id}" type="${type}" autocomplete="off"`
  + `${val != null ? ` value="${escHtml(String(val))}"` : ''}`
  + `${placeholder ? ` placeholder="${escHtml(placeholder)}"` : ''}${extra}${dis}>`
);

function renderClipperSectionHtml(readOnly) {
  const title = t('浏览器剪藏（Web Clipper）');
  if (bridgesState.clipperUnavailable) {
    return htmlSection('bridge-section', 'bridgeClipperPanel', title, t('当前后端暂未启用浏览器剪藏接口'));
  }
  const s = bridgesState.clipperSettings || {};
  const dis = readOnly ? ' disabled' : '';
  const rotated = bridgesState.clipperRotatedToken;
  const configured = Boolean(s.token_configured || s.has_token || rotated);
  const displayToken = rotated
    ? (bridgesState.clipperShowPlainToken ? rotated : maskSecretToken(rotated))
    : (configured ? maskSecretToken(s.token_preview || SECRET_MASK_SENTINEL) : t('未生成'));

  const tokenBanner = rotated
    ? `<div class="bridge-token-box"><span class="bridge-token-label">${escHtml(t('新 Clipper Token（仅本次展示）'))}</span>`
      + `<code class="bridge-token-code" data-i18n-skip>${escHtml(displayToken)}</code><div class="bridge-token-actions">`
      + htmlBtn('btn-ghost btn-sm', escHtml(bridgesState.clipperShowPlainToken ? t('隐藏明文') : t('显示明文')), 'data-bridge-clipper-toggle-token')
      + htmlBtn('btn-soft-primary btn-sm', escHtml(t('复制 Token')), 'data-bridge-clipper-copy-token')
      + `</div></div>`
    : `<div class="bridge-token-status">${escHtml(t('Token 状态'))}: <code data-i18n-skip>${escHtml(displayToken)}</code></div>`;

  const actions = htmlBtn('btn-ghost', escHtml(t('轮换并复制 Token')), `id="bridgeClipperRotateBtn" data-bridge-clipper-rotate${dis}`)
    + htmlBtn('btn-primary', escHtml(t('保存剪藏配置')), `id="bridgeClipperSaveBtn" data-bridge-clipper-save${dis}`);
  const body = `<div class="automation-form-body" id="bridgeClipperForm"><div class="bridge-form-grid">`
    + bToggle('bridgeClipperEnabled', t('启用浏览器剪藏'), Boolean(s.enabled), dis)
    + bField(
      t('默认收件画师'),
      bInput('bridgeClipperInboxInput', 'text', s.default_inbox_artist || '_Inbox', '_Inbox', dis, ' maxlength="120"'),
    )
    + bField(
      t('额外允许来源（可选，每行一个）'),
      bInput(
        'bridgeClipperOriginsInput', 'text', normalizeAllowedOrigins(s.allowed_origins).join('\n'),
        'chrome-extension://...', dis, ' maxlength="1000"',
      ),
      'bridge-field-wide',
    )
    + `</div>${tokenBanner}`
    + `<div class="bridge-extension-hint">${escHtml(t('本地安装提示：在 Chrome / Edge 打开扩展管理页并开启「开发者模式」，点击「加载已解压的扩展程序」选择仓库中的 extensions/web-clipper/ 目录，填入本机 Gallery 地址与 Clipper Token 即可使用。'))}</div></div>`;
  return htmlSection(
    'bridge-section', 'bridgeClipperPanel', title,
    t('使用独立可轮换 Token 接收浏览器扩展右键剪藏，自动查重并归入对应画师'), actions, body,
  );
}

function renderExternalSourcesSectionHtml(readOnly) {
  const title = t('多源订阅（Kemono 镜像 / RSS & Atom）');
  if (bridgesState.sourcesUnavailable) {
    return htmlSection('bridge-section', 'bridgeSourcesPanel', title, t('当前后端暂未启用多源订阅桥接接口'));
  }
  const dis = readOnly ? ' disabled' : '';
  const editing = bridgesState.editingSourceId
    ? (bridgesState.sources || []).find(s => Number(s.id) === Number(bridgesState.editingSourceId)) || null : null;
  const kind = editing?.kind || 'rss';
  const listHtml = bridgesState.sources.length
    ? bridgesState.sources.map(src => {
      const id = Number(src.id);
      const pollBusy = isActionBusy('bridge-source-poll', id);
      const pollInfo = bridgesState.pollResultsById[id];
      const meta = joinUiMeta([
        src.artist_id ? artistNameById(src.artist_id) : '',
        src.last_checked_at ? t('上次检查：{time}', { time: formatServerTime(src.last_checked_at) }) : t('尚未拉取检查'),
        src.auto_dispatch_aria2 ? t('自动派发 aria2') : '',
      ]);
      const cardBtns = htmlBtn('btn-soft-primary btn-sm', escHtml(pollBusy ? t('检查中') : t('立即拉取检查')), `data-bridge-source-poll="${id}"${pollBusy ? ' disabled' : ''}`)
        + htmlBtn('btn-ghost btn-sm', escHtml(src.enabled ? t('停用') : t('启用')), `data-bridge-source-toggle="${id}" data-bridge-next-enabled="${src.enabled ? '0' : '1'}"${dis}`)
        + htmlBtn('btn-ghost btn-sm', escHtml(t('编辑')), `data-bridge-source-edit="${id}"${dis}`)
        + htmlBtn('btn-danger btn-sm', escHtml(t('删除')), `data-bridge-source-delete="${id}"${dis}`);
      return `<article class="maintenance-card bridge-source-card" data-bridge-source-id="${id}">
        <div class="bridge-card-head"><div class="bridge-card-title-row">
          <span class="mcp-action-badge">${escHtml(externalSourceKindLabel(src.kind))}</span>
          <strong data-i18n-skip>${escHtml(src.name || '')}</strong>
          <span class="mcp-status-badge ${src.enabled ? 'is-executed' : 'is-rejected'}">${escHtml(src.enabled ? t('已启用') : t('已停用'))}</span>
        </div><div class="bridge-card-actions">${cardBtns}</div></div>
        <div class="bridge-url-line" data-i18n-skip>${escHtml(src.feed_url || '')}</div>
        ${src.base_url ? `<div class="bridge-meta-line" data-i18n-skip>${escHtml(src.base_url)}</div>` : ''}
        <div class="bridge-meta-line" data-i18n-skip>${escHtml(meta)}</div>
        ${pollInfo ? `<div class="bridge-poll-summary">${escHtml(t('最近检查发现 {count} 条内容', { count: pollInfo.newCount }))}</div>` : ''}
        ${src.last_error ? `<div class="mcp-approval-error" data-i18n-skip>${escHtml(src.last_error)}</div>` : ''}
      </article>`;
    }).join('')
    : htmlEmpty(t('尚未添加任何外部订阅源'));

  const kindSel = `<select id="bridgeSourceKind"${dis}>`
    + `<option value="rss"${kind === 'rss' ? ' selected' : ''}>RSS 2.0</option>`
    + `<option value="atom"${kind === 'atom' ? ' selected' : ''}>Atom 1.0</option>`
    + `<option value="kemono_mirror"${kind === 'kemono_mirror' ? ' selected' : ''}>${escHtml(t('Kemono 镜像'))}</option></select>`;
  const artistSel = `<select id="bridgeSourceArtistSelect"${dis}>${htmlArtistOpts(editing?.artist_id ?? '', t('不绑定画师'))}</select>`;
  const actions = htmlBtn('btn-ghost', escHtml(t('刷新列表')), 'id="bridgeSourcesRefreshBtn" data-bridge-sources-refresh');
  const body = `<div class="automation-form-body" id="bridgeSourceForm"><div class="bridge-form-grid">`
    + bField(t('订阅类型'), kindSel)
    + bField(
      t('源名称'),
      bInput('bridgeSourceName', 'text', editing?.name || '', t('例如：某画师 RSS 或自建镜像'), dis, ' maxlength="120"'),
    )
    + bField(t('关联画师'), artistSel)
    + bField(
      t('订阅 Feed 地址'),
      bInput('bridgeSourceFeedUrl', 'url', editing?.feed_url || '', 'https://example.com/feed.xml', dis, ' maxlength="2048"'),
      'bridge-field-wide',
    )
    + bField(
      t('镜像根地址（Kemono 镜像必填）'),
      bInput('bridgeSourceBaseUrl', 'url', editing?.base_url || '', 'https://kemono.example.org', dis, ' maxlength="2048"'),
      'bridge-field-wide',
    )
    + `</div><div class="bridge-form-footer">`
    + bToggle('bridgeSourceEnabled', t('启用'), editing ? Boolean(editing.enabled) : true, dis)
    + bToggle('bridgeSourceAutoAria2', t('发现媒体时自动派发 aria2'), Boolean(editing?.auto_dispatch_aria2), dis)
    + `<div class="bridge-card-actions">`
    + (editing ? htmlBtn('btn-ghost', escHtml(t('取消编辑')), 'data-bridge-source-cancel-edit') : '')
    + htmlBtn('btn-primary', escHtml(editing ? t('保存订阅源修改') : t('添加订阅源')), `id="bridgeSourceSaveBtn" data-bridge-source-save${dis}`)
    + `</div></div></div><div class="bridge-list" id="bridgeSourcesList">${listHtml}</div>`;
  return htmlSection(
    'bridge-section', 'bridgeSourcesPanel', title,
    t('管理自定义 Kemono 兼容镜像及通用 RSS / Atom 订阅源，支持手动拉取增量检查'), actions, body,
  );
}

function renderAria2SectionHtml(readOnly) {
  const title = t('aria2 JSON-RPC 桥接');
  if (bridgesState.aria2Unavailable) {
    return htmlSection('bridge-section', 'bridgeAria2Panel', title, t('当前后端暂未启用 aria2 桥接接口'));
  }
  const dis = readOnly ? ' disabled' : '';
  const s = bridgesState.aria2Settings || {};
  const st = bridgesState.aria2Status || {};
  const enabled = Boolean(s.enabled);
  const secretSet = Boolean(s.rpc_secret_configured || s.secret_configured || s.rpc_secret === SECRET_MASK_SENTINEL);
  const active = Array.isArray(st.active) ? st.active : [];
  const waiting = Array.isArray(st.waiting) ? st.waiting : [];
  const stopped = Array.isArray(st.stopped) ? st.stopped : [];
  const merged = [
    ...active.map(item => ({ ...item, _group: 'active' })),
    ...waiting.map(item => ({ ...item, _group: 'waiting' })),
    ...stopped.slice(0, 15).map(item => ({ ...item, _group: 'stopped' })),
  ];
  const statusText = st.connected
    ? joinUiMeta([
        st.version ? `aria2 ${st.version}` : t('已连接'),
        t('活跃 {count}', { count: active.length }),
        t('等待 {count}', { count: waiting.length }),
        t('已完成 {count}', { count: stopped.length }),
      ])
    : (st.error ? t('连接异常：{detail}', { detail: st.error })
        : (enabled ? t('等待检测 aria2 连接状态') : t('aria2 桥接未启用')));
  const tasksHtml = merged.length
    ? merged.map(task => {
      const taskTitle = aria2TaskTitle(task);
      const meta = joinUiMeta([task.gid ? `GID ${task.gid}` : '', aria2TaskProgress(task)]);
      return `<div class="bridge-task-row"><div class="bridge-task-main">`
        + `<span class="mcp-status-badge">${escHtml(aria2StatusLabel(task.status || task._group))}</span>`
        + `<strong class="bridge-task-title" data-i18n-skip title="${escHtml(taskTitle)}">${escHtml(taskTitle)}</strong>`
        + `</div>${meta ? `<span class="bridge-meta-line" data-i18n-skip>${escHtml(meta)}</span>` : ''}</div>`;
    }).join('')
    : htmlEmpty(t('当前没有 aria2 活跃、等待或近期已完成任务'));

  const actions = htmlBtn('btn-ghost', escHtml(t('刷新队列')), 'id="bridgeAria2RefreshBtn" data-bridge-aria2-refresh')
    + htmlBtn('btn-primary', escHtml(t('保存 aria2 配置')), `id="bridgeAria2SaveBtn" data-bridge-aria2-save${dis}`);
  const body = `<div class="automation-form-body" id="bridgeAria2Form"><div class="bridge-form-grid">`
    + bToggle('bridgeAria2Enabled', t('启用 aria2 桥接'), enabled, dis)
    + bToggle('bridgeAria2AllowPrivate', t('允许局域网/回环 RPC 地址'), s.allow_private_endpoint !== false, dis)
    + bField(
      t('RPC 地址'),
      bInput('bridgeAria2RpcUrl', 'url', s.rpc_url || '', 'http://127.0.0.1:6800/jsonrpc', dis, ' maxlength="2048"'),
      'bridge-field-wide',
    )
    + bField(
      t('RPC 密钥（可选）'),
      bInput(
        'bridgeAria2RpcSecret', 'password', null,
        secretSet ? t('已配置密钥，留空保持不变') : t('留空表示无密钥'), dis, ' maxlength="256"',
      ),
    )
    + bField(
      t('默认保存目录'),
      bInput('bridgeAria2DefaultDir', 'text', s.default_dir || '', '/downloads', dis, ' maxlength="512"'),
    )
    + `</div><div class="bridge-dispatch-bar">`
    + bInput('bridgeAria2DispatchUrl', 'url', null, t('输入 http/https 下载链接手动派发给 aria2'), dis, ' maxlength="2048"')
    + bInput('bridgeAria2DispatchFilename', 'text', null, t('保存文件名（可选）'), dis, ' maxlength="240"')
    + `<select id="bridgeAria2DispatchArtist" aria-label="${escHtml(t('目标画师'))}"${dis}>${htmlArtistOpts('', t('不绑定画师'))}</select>`
    + htmlBtn('btn-soft-primary', escHtml(t('派发下载')), `id="bridgeAria2DispatchBtn" data-bridge-aria2-dispatch${dis}`)
    + `</div></div><div class="bridge-task-list" id="bridgeAria2TaskList">${tasksHtml}</div>`;
  return htmlSection(
    'bridge-section', 'bridgeAria2Panel', title, statusText, actions, body,
    { subAttrs: ' id="bridgeAria2StatusText" data-i18n-skip' },
  );
}

function renderReverseSettingsSectionHtml(readOnly) {
  const title = t('SauceNAO 反向搜图配置');
  if (bridgesState.reverseUnavailable) {
    return htmlSection('bridge-section', 'bridgeReversePanel', title, t('当前后端暂未启用反向搜图配置接口'));
  }
  const dis = readOnly ? ' disabled' : '';
  const s = bridgesState.reverseSettings || {};
  const keySet = Boolean(
    s.saucenao_api_key_configured || s.api_key_configured || s.saucenao_api_key === SECRET_MASK_SENTINEL,
  );
  const minSim = s.min_similarity != null && Number.isFinite(Number(s.min_similarity))
    ? Number(s.min_similarity) : 65;
  const actions = htmlBtn('btn-primary', escHtml(t('保存反查配置')), `id="bridgeReverseSaveBtn" data-bridge-reverse-save${dis}`);
  const body = `<div class="automation-form-body" id="bridgeReverseForm"><div class="bridge-form-grid">`
    + bField(
      t('SauceNAO API 密钥'),
      bInput(
        'bridgeReverseApiKey', 'password', null,
        keySet ? t('已配置密钥，留空保持不变') : t('粘贴 SauceNAO API Key'), dis, ' maxlength="256"',
      ),
    )
    + bField(
      t('最低相似度阈值（%）'),
      bInput('bridgeReverseMinSim', 'number', minSim, '', dis, ' min="1" max="100" step="0.5"'),
      'automation-num-field',
    )
    + `</div></div>`;
  return htmlSection(
    'bridge-section', 'bridgeReversePanel', title,
    keySet ? t('已配置 SauceNAO API Key（在灯箱元数据抽屉按需反查原图来源）')
      : t('未配置 API Key 时仍可在灯箱使用免 Key 快捷外链'),
    actions, body,
  );
}

function bindBridgesRootOnce(root) {
  if (!root || root.dataset?.bridgesBound === '1') return;
  if (root.dataset) root.dataset.bridgesBound = '1';
  bindDelegated(root, 'input', [
    ['#bridgeClipperForm', () => { bridgesState.clipperDirty = true; }],
    ['#bridgeAria2Form', () => { bridgesState.aria2Dirty = true; }],
    ['#bridgeReverseForm', () => { bridgesState.reverseDirty = true; }],
  ]);
  bindDelegated(root, 'click', [
    ['[data-bridge-clipper-save]', () => saveClipperSettings()],
    ['[data-bridge-clipper-rotate]', () => rotateClipperToken()],
    ['[data-bridge-clipper-toggle-token]', () => {
      bridgesState.clipperShowPlainToken = !bridgesState.clipperShowPlainToken;
      renderBridgesWorkbench();
    }],
    ['[data-bridge-clipper-copy-token]', () => {
      if (bridgesState.clipperRotatedToken) {
        copyText(bridgesState.clipperRotatedToken).then(ok => {
          toast(ok ? t('已复制 Clipper Token') : t('复制失败'), ok ? 'success' : 'error');
        });
      }
    }],
    ['[data-bridge-sources-refresh]', () => loadExternalSourcesPanel()],
    ['[data-bridge-source-save]', () => saveExternalSource()],
    ['[data-bridge-source-cancel-edit]', () => { bridgesState.editingSourceId = null; renderBridgesWorkbench(); }],
    ['[data-bridge-source-poll]', el => pollExternalSource(el.dataset.bridgeSourcePoll)],
    ['[data-bridge-source-toggle]', el => toggleExternalSourceEnabled(
      el.dataset.bridgeSourceToggle, el.dataset.bridgeNextEnabled === '1',
    )],
    ['[data-bridge-source-edit]', el => {
      bridgesState.editingSourceId = Number(el.dataset.bridgeSourceEdit);
      renderBridgesWorkbench();
    }],
    ['[data-bridge-source-delete]', el => deleteExternalSource(el.dataset.bridgeSourceDelete)],
    ['[data-bridge-aria2-refresh]', () => loadAria2Panel()],
    ['[data-bridge-aria2-save]', () => saveAria2Settings()],
    ['[data-bridge-aria2-dispatch]', () => dispatchAria2Download()],
    ['[data-bridge-reverse-save]', () => saveReverseLookupSettings()],
  ]);
}

const BRIDGE_MOUNTS = [
  ['#bridgeClipperMount', 'clipperDirty', renderClipperSectionHtml],
  ['#bridgeSourcesMount', null, renderExternalSourcesSectionHtml],
  ['#bridgeAria2Mount', 'aria2Dirty', renderAria2SectionHtml],
  ['#bridgeReverseMount', 'reverseDirty', renderReverseSettingsSectionHtml],
];

export function renderBridgesWorkbench() {
  const root = $('#bridgesWorkbenchRoot');
  if (!root) return;
  bindBridgesRootOnce(root);
  const readOnly = Boolean(state.readOnlyMode);
  const hasMounts = typeof root.querySelector === 'function' && Boolean(root.querySelector('#bridgeClipperMount'));
  if (!hasMounts && typeof document?.createElement === 'function'
      && typeof root.appendChild === 'function' && root.innerHTML === '') {
    root.innerHTML = BRIDGE_MOUNTS.map(([sel]) => `<div id="${sel.slice(1)}"></div>`).join('');
  }
  const nodes = typeof root.querySelector === 'function' ? BRIDGE_MOUNTS.map(([sel]) => root.querySelector(sel)) : [];
  if (nodes.length === BRIDGE_MOUNTS.length && nodes.every(Boolean)) {
    BRIDGE_MOUNTS.forEach(([, dirtyKey, renderer], idx) => {
      if (!dirtyKey || !bridgesState[dirtyKey] || !nodes[idx].innerHTML) nodes[idx].innerHTML = renderer(readOnly);
    });
    return;
  }
  root.innerHTML = BRIDGE_MOUNTS.map(([, , renderer]) => renderer(readOnly)).join('');
}
