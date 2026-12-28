// Lazy-loaded Maintenance Automation Workbench & AI Pipeline Controls.
// Covers MCP Server & Agent Approval Queue, System Notification Center,
// Background Worker Schedule, and CCIP / UNKNOWN Cooldown / WD14 controls.

import { API, isEndpointUnavailableError } from '../../api.js';
import { state, notifyActivityStateChange } from '../../store.js';
import { $, escHtml, joinUiMeta } from '../../utils.js';
import { toast, logUiAction } from '../../logging.js';
import { t } from '../../i18n.js';
import {
  createLazyFacade, runBusyAction, loadEndpoint, createSettingsForm, isValidHttpUrl,
  errMsg, fetchOpts, elVal, elChecked, setElText, setElDisabled, setPressed, setFields,
  htmlEmpty, htmlBtn,
} from './shared.js';

const MAX_COOLDOWN_SECONDS = 86400;
const MAX_HASH_MBPS = 10000;
const QUIET_HOURS_RE = /^([01]\d|2[0-3]):([0-5]\d)-([01]\d|2[0-3]):([0-5]\d)$/;
const SKIP_RETRY = { skipInitializingRetry: true };

const MCP_ACTION_LABELS = {
  tag_items: '批量标签',
  set_item_date: '修改日期',
  recycle_items: '移入回收站',
  cluster_commit: '聚类确认',
  archive_execute: '目录整理',
};
const MCP_STATUS_LABELS = {
  pending: '待审批',
  approved: '已批准',
  executed: '已执行',
  rejected: '已驳回',
  failed: '执行失败',
};
const MCP_TOGGLES = [
  ['#mcpEnabledToggle', 'enabled'],
  ['#mcpApproveTagsToggle', 'require_approval_for_tags'],
  ['#mcpApproveMovesToggle', 'require_approval_for_moves'],
  ['#mcpApproveRecycleToggle', 'require_approval_for_recycle'],
  ['#mcpApproveArchiveToggle', 'require_approval_for_archive'],
];
const NOTIF_EVENT_TOGGLES = [
  ['#notifEventScanDone', 'scan_done'],
  ['#notifEventBackupFailed', 'backup_failed'],
  ['#notifEventSubscriptionNew', 'subscription_new'],
  ['#notifEventManualReview', 'manual_review'],
  ['#notifEventHealthDegraded', 'health_degraded'],
];

// ---- Pure validators & formatters ----

export function mcpActionTypeLabel(actionType) {
  const key = String(actionType || '').trim().toLowerCase();
  return MCP_ACTION_LABELS[key] ? t(MCP_ACTION_LABELS[key]) : (actionType || t('未知动作'));
}

export function mcpApprovalStatusLabel(status) {
  const key = String(status || '').trim().toLowerCase();
  return MCP_STATUS_LABELS[key] ? t(MCP_STATUS_LABELS[key]) : (status || '--');
}

export function parseApprovalPreview(raw) {
  if (!raw) return {};
  if (typeof raw === 'object') return raw;
  if (typeof raw === 'string') {
    try {
      const parsed = JSON.parse(raw);
      return parsed && typeof parsed === 'object' ? parsed : {};
    } catch { return {}; }
  }
  return {};
}

export function formatApprovalPreviewSummary(previewRaw) {
  const p = parseApprovalPreview(previewRaw);
  const count = p.item_count ?? p.affected_count ?? p.count
    ?? (Array.isArray(p.item_ids) ? p.item_ids.length : null);
  return joinUiMeta([
    count != null && Number.isFinite(Number(count)) ? t('影响 {count} 项', { count: Number(count) }) : '',
    p.artist_name ? String(p.artist_name) : '',
    Array.isArray(p.tags) && p.tags.length ? p.tags.slice(0, 5).map(String).join(', ') : '',
    p.manual_date ? String(p.manual_date) : '',
    p.note || p.detail ? String(p.note || p.detail) : '',
  ]);
}

export function validateNotificationDraft(draft = {}) {
  const errors = [];
  const cooldown = Number(draft.cooldown_seconds ?? 300);
  if (!Number.isInteger(cooldown) || cooldown < 0 || cooldown > MAX_COOLDOWN_SECONDS) {
    errors.push(t('通知冷却时间须为 0 至 86400 之间的整数'));
  }
  const webhook = {
    enabled: Boolean(draft.webhook?.enabled),
    url: String(draft.webhook?.url || '').trim(),
    secret: String(draft.webhook?.secret || '').trim(),
  };
  if (webhook.enabled && !isValidHttpUrl(webhook.url)) {
    errors.push(t('请填写有效的 Webhook 地址（仅支持 http/https）'));
  }
  const bark = {
    enabled: Boolean(draft.bark?.enabled),
    url: String(draft.bark?.url || '').trim(),
  };
  if (bark.enabled && !isValidHttpUrl(bark.url)) {
    errors.push(t('请填写有效的 Bark 推送地址（仅支持 http/https）'));
  }
  const telegram = {
    enabled: Boolean(draft.telegram?.enabled),
    bot_token: String(draft.telegram?.bot_token || '').trim(),
    chat_id: String(draft.telegram?.chat_id || '').trim(),
  };
  if (telegram.enabled) {
    if (!telegram.bot_token && !draft.telegram?.bot_token_configured) {
      errors.push(t('启用 Telegram 通知前请填写 Bot Token'));
    }
    if (!telegram.chat_id) errors.push(t('启用 Telegram 通知前请填写 Chat ID'));
  }
  const events = {};
  for (const [, key] of NOTIF_EVENT_TOGGLES) events[key] = draft.events?.[key] !== false;
  return {
    valid: errors.length === 0,
    errors,
    payload: {
      enabled: Boolean(draft.enabled),
      cooldown_seconds: Number.isFinite(cooldown)
        ? Math.max(0, Math.min(MAX_COOLDOWN_SECONDS, Math.round(cooldown))) : 300,
      webhook,
      bark,
      telegram,
      events,
    },
  };
}

export function validateQuietHoursString(raw) {
  const trimmed = String(raw ?? '').trim();
  if (!trimmed) return { valid: true, normalized: null, error: '' };
  const m = QUIET_HOURS_RE.exec(trimmed);
  if (!m) {
    return { valid: false, normalized: null, error: t('维护时间窗格式须为 HH:MM-HH:MM（如 02:00-06:00）') };
  }
  if (Number(m[1]) * 60 + Number(m[2]) === Number(m[3]) * 60 + Number(m[4])) {
    return { valid: false, normalized: null, error: t('维护时间窗的起止时间不能相同') };
  }
  return { valid: true, normalized: `${m[1]}:${m[2]}-${m[3]}:${m[4]}`, error: '' };
}

export function validateWorkerScheduleDraft(draft = {}) {
  const errors = [];
  const qh = validateQuietHoursString(draft.quiet_hours);
  if (!qh.valid) errors.push(qh.error);
  const mbps = Number(draft.hash_max_mbps ?? 0);
  if (!Number.isInteger(mbps) || mbps < 0 || mbps > MAX_HASH_MBPS) {
    errors.push(t('哈希 IO 限速须为 0 至 10000 之间的整数'));
  }
  return {
    valid: errors.length === 0,
    errors,
    payload: {
      paused: Boolean(draft.paused),
      quiet_hours: qh.normalized,
      quiet_hours_mode: draft.quiet_hours_mode === 'pause_in_window' ? 'pause_in_window' : 'only_in_window',
      hash_max_mbps: Number.isFinite(mbps) ? Math.max(0, Math.min(MAX_HASH_MBPS, Math.round(mbps))) : 0,
    },
  };
}

// ---- 1. MCP Server & Agent Approval Queue ----

function syncAutomationTabBadge() {
  const tab = document.querySelector?.('.maintenance-view-tabs [data-maintenance-view="automation"]');
  if (!tab) return;
  const pending = (Array.isArray(state.mcpApprovals) ? state.mcpApprovals : [])
    .filter(row => row?.status === 'pending').length;
  if (pending > 0) tab.dataset.badge = String(pending);
  else delete tab.dataset.badge;
}

export function renderMcpPanel() {
  const listEl = $('#mcpApprovalsList');
  const readOnly = Boolean(state.readOnlyMode);
  if (state.mcpUnavailable) {
    const msg = t('当前后端暂未启用 MCP Server 与审批队列');
    setElText('#mcpStatusSummary', msg);
    if (listEl) listEl.innerHTML = htmlEmpty(msg);
    setElDisabled('#mcpSettingsSaveBtn', true);
    syncAutomationTabBadge();
    return;
  }
  const s = state.mcpSettings || {};
  setFields(MCP_TOGGLES.map(([sel, key]) => [sel, s[key], 'check', true]), readOnly);
  setElDisabled('#mcpSettingsSaveBtn', readOnly);

  const approvals = Array.isArray(state.mcpApprovals) ? state.mcpApprovals : [];
  const pendingCount = approvals.filter(a => a?.status === 'pending').length;
  setElText('#mcpStatusSummary', joinUiMeta([
    s.enabled === false ? t('MCP 服务已停用') : t('MCP 服务已开启'),
    t('待审批 {count} 项', { count: pendingCount }),
  ]));
  syncAutomationTabBadge();
  if (!listEl) return;
  if (!approvals.length) {
    listEl.innerHTML = htmlEmpty(t('当前没有待审批的 Agent 动作'));
    return;
  }
  const dis = readOnly ? ' disabled' : '';
  listEl.innerHTML = approvals.map(item => {
    const status = item.status || 'pending';
    const preview = formatApprovalPreviewSummary(item.preview_json ?? item.preview);
    const meta = joinUiMeta([
      item.requested_by ? String(item.requested_by) : '',
      item.created_at ? String(item.created_at) : '',
    ]);
    const actions = status === 'pending'
      ? `<div class="mcp-approval-actions">`
        + htmlBtn('btn-primary btn-sm', escHtml(t('批准执行')), `data-mcp-approve="${item.id}"${dis}`)
        + htmlBtn('btn-danger btn-sm', escHtml(t('驳回')), `data-mcp-reject="${item.id}"${dis}`)
        + `</div>`
      : '';
    const digest = typeof item.precondition_digest === 'string' ? item.precondition_digest.trim() : '';
    const digestBadge = digest
      ? `<span class="mcp-status-badge" title="${escHtml(t('已锁定前置状态摘要：{digest}', { digest: digest.slice(0, 12) }))}">${escHtml(t('已校验快照'))}</span>`
      : '';
    return `<article class="maintenance-card mcp-approval-card is-${escHtml(status)}" data-mcp-approval-id="${item.id}">
      <div class="mcp-approval-head"><div class="mcp-approval-badges">
        <span class="mcp-action-badge">${escHtml(mcpActionTypeLabel(item.action_type))}</span>
        <span class="mcp-status-badge is-${escHtml(status)}">${escHtml(mcpApprovalStatusLabel(item.status))}</span>
        ${digestBadge}
      </div>${actions}</div>
      <div class="mcp-approval-summary" data-i18n-skip>${escHtml(item.summary || '')}</div>
      ${preview ? `<div class="mcp-approval-preview" data-i18n-skip>${escHtml(preview)}</div>` : ''}
      ${meta ? `<div class="mcp-approval-meta" data-i18n-skip>${escHtml(meta)}</div>` : ''}
      ${item.error_message ? `<div class="mcp-approval-error" data-i18n-skip>${escHtml(item.error_message)}</div>` : ''}
    </article>`;
  }).join('');
}

export async function loadMcpPanel(options = {}) {
  const opts = fetchOpts(options, SKIP_RETRY);
  return loadEndpoint(async () => {
    const [settingsRes, approvalsRes] = await Promise.all([
      API.get(API.mcpSettingsUrl(), opts),
      API.get(API.mcpApprovalsUrl(state.mcpApprovalsFilter || 'pending', 50), opts),
    ]);
    state.mcpUnavailable = false;
    state.mcpSettings = settingsRes?.settings || settingsRes || {};
    state.mcpApprovals = Array.isArray(approvalsRes?.approvals)
      ? approvalsRes.approvals
      : (Array.isArray(approvalsRes?.items)
          ? approvalsRes.items : (Array.isArray(approvalsRes) ? approvalsRes : []));
    return { settings: state.mcpSettings, approvals: state.mcpApprovals };
  }, {
    shouldRender: options.render !== false,
    render: renderMcpPanel,
    onUnavailable: () => { state.mcpUnavailable = true; state.mcpApprovals = []; },
  });
}

export async function saveMcpSettings() {
  return runBusyAction('mcp-settings', async () => {
    const payload = {};
    for (const [sel, key] of MCP_TOGGLES) payload[key] = elChecked(sel, true);
    const res = await API.putJson(API.mcpSettingsUrl(), payload);
    state.mcpUnavailable = false;
    state.mcpSettings = res?.settings || res || payload;
    renderMcpPanel();
    logUiAction('mcp_settings_save', payload);
    toast(t('MCP 策略已保存'), 'success');
    return true;
  }, {
    readOnly: true,
    fallback: false,
    unavailable: {
      onHit: () => { state.mcpUnavailable = true; renderMcpPanel(); },
      msg: t('当前后端暂未启用 MCP Server 与审批队列'),
    },
    errorToast: err => t('保存 MCP 策略失败：{detail}', { detail: errMsg(err) }),
  });
}

function updateApprovalRow(id, patch) {
  state.mcpApprovals = (state.mcpApprovals || [])
    .map(row => (Number(row.id) === id ? { ...row, ...patch } : row))
    .filter(row => (state.mcpApprovalsFilter === 'pending' ? row.status === 'pending' : true));
  renderMcpPanel();
}

function getPreconditionDriftPayload(err) {
  if (!err || Number(err.status) !== 409) return null;
  const payload = err.body && typeof err.body === 'object'
    ? err.body
    : (err.data && typeof err.data === 'object' ? err.data : null);
  if (!payload || payload.conflict_type !== 'precondition_drift') return null;
  return payload;
}

export function isPreconditionDriftError(err) {
  return Boolean(getPreconditionDriftPayload(err));
}

export function summarizePreconditionDrift(drift) {
  if (!drift || typeof drift !== 'object') return { summary: '', counts: {} };
  const changedItems = Array.isArray(drift.changed_items) ? drift.changed_items.length : 0;
  const changedPaths = Array.isArray(drift.changed_paths) ? drift.changed_paths.length : 0;
  const changedPlans = Array.isArray(drift.changed_plans) ? drift.changed_plans.length : 0;
  const artistChanged = Boolean(drift.artist_changed);
  const summary = joinUiMeta([
    changedItems > 0 ? t('变动作品 {count} 项', { count: changedItems }) : '',
    changedPaths > 0 ? t('变动路径 {count} 条', { count: changedPaths }) : '',
    changedPlans > 0 ? t('变动计划 {count} 项', { count: changedPlans }) : '',
    artistChanged ? t('画师信息已变更') : '',
  ]);
  return {
    summary,
    counts: {
      changed_items: changedItems,
      changed_paths: changedPaths,
      changed_plans: changedPlans,
      artist_changed: artistChanged,
    },
  };
}

export function formatPreconditionDriftMessage(err) {
  const payload = getPreconditionDriftPayload(err);
  const { summary } = summarizePreconditionDrift(payload?.drift);
  if (summary) {
    return t('提案创建后目标状态已发生变化（{detail}），已安全中止且未应用任何改动，请驳回并让 Agent 重新提议', { detail: summary });
  }
  return t('提案创建后目标状态已发生变化，已安全中止且未应用任何改动，请驳回并让 Agent 重新提议');
}

export async function approveMcpAction(approvalId) {
  const id = Number(approvalId);
  if (!Number.isFinite(id) || id <= 0) return null;
  return runBusyAction('mcp-approve', async () => {
    const res = await API.postJson(API.mcpApprovalApproveUrl(id), {});
    const status = res?.status || res?.approval?.status || 'executed';
    updateApprovalRow(id, { ...(res?.approval || {}), status });
    logUiAction('mcp_approval_approve', { approval_id: id, status });
    toast(
      status === 'failed' ? t('动作执行失败，请查看详情') : t('已批准并执行该动作'),
      status === 'failed' ? 'error' : 'success',
    );
    return res;
  }, {
    id,
    readOnly: true,
    fallback: null,
    unavailable: { msg: t('当前后端暂未启用 MCP Server 与审批队列') },
    onError: async err => {
      const driftPayload = getPreconditionDriftPayload(err);
      if (driftPayload) {
        const { counts } = summarizePreconditionDrift(driftPayload.drift);
        const msg = formatPreconditionDriftMessage(err);
        logUiAction('mcp_approval_precondition_drift', {
          approval_id: id,
          conflict_type: 'precondition_drift',
          ...counts,
        });
        toast(msg, 'warn');
        await loadMcpPanel().catch(() => {});
        return;
      }
      toast(t('批准执行失败：{detail}', { detail: errMsg(err) }), 'error');
    },
  });
}

export async function rejectMcpAction(approvalId, reason = '') {
  const id = Number(approvalId);
  if (!Number.isFinite(id) || id <= 0) return null;
  return runBusyAction('mcp-reject', async () => {
    const res = await API.postJson(API.mcpApprovalRejectUrl(id), { reason: String(reason || '').trim() });
    updateApprovalRow(id, { status: 'rejected' });
    logUiAction('mcp_approval_reject', { approval_id: id });
    toast(t('已驳回该动作'), 'info');
    return res;
  }, {
    id,
    readOnly: true,
    fallback: null,
    unavailable: { msg: t('当前后端暂未启用 MCP Server 与审批队列') },
    errorToast: err => t('驳回动作失败：{detail}', { detail: errMsg(err) }),
  });
}

// ---- 2. Notification Center ----

const notificationForm = createSettingsForm({
  dirtyKey: 'notificationSettingsDirty',
  badgeSel: '#notifDirtyBadge',
});

export const markNotificationSettingsDirty = () => notificationForm.markDirty();

export function renderNotificationsPanel() {
  const readOnly = Boolean(state.readOnlyMode);
  notificationForm.syncBadge();
  if (state.notificationUnavailable) {
    setElText('#notifStatusSummary', t('当前后端暂未启用系统通知中心'));
    setElDisabled('#notifSaveBtn', true);
    setElDisabled('#notifTestBtn', true);
    return;
  }
  const s = state.notificationSettings || {};
  const stats = s.stats || {};
  setElText('#notifStatusSummary', joinUiMeta([
    s.enabled ? t('通知已开启') : t('通知已关闭'),
    t('已发送 {sent} / 失败 {failed}', {
      sent: Number(stats.sent_total || 0), failed: Number(stats.failed_total || 0),
    }),
  ]));
  setElDisabled('#notifSaveBtn', readOnly);
  setElDisabled('#notifTestBtn', readOnly);
  if (state.notificationSettingsDirty) return;

  const ev = s.events || {};
  setFields([
    ['#notifEnabledToggle', s.enabled, 'check'],
    ['#notifCooldownInput', s.cooldown_seconds ?? 300],
    ['#notifWebhookEnabled', s.webhook?.enabled, 'check'],
    ['#notifWebhookUrl', s.webhook?.url || ''],
    ['#notifWebhookSecret', s.webhook?.secret || ''],
    ['#notifBarkEnabled', s.bark?.enabled, 'check'],
    ['#notifBarkUrl', s.bark?.url || ''],
    ['#notifTelegramEnabled', s.telegram?.enabled, 'check'],
    ['#notifTelegramToken', s.telegram?.bot_token || ''],
    ['#notifTelegramChatId', s.telegram?.chat_id || ''],
    ...NOTIF_EVENT_TOGGLES.map(([sel, key]) => [sel, ev[key], 'check', true]),
  ], readOnly);
}

export async function loadNotificationsPanel(options = {}) {
  return loadEndpoint(async () => {
    state.notificationSettings = (await API.get(API.notificationsSettingsUrl(), fetchOpts(options, SKIP_RETRY))) || {};
    state.notificationUnavailable = false;
    return state.notificationSettings;
  }, {
    shouldRender: options.render !== false,
    render: renderNotificationsPanel,
    onUnavailable: () => { state.notificationUnavailable = true; },
  });
}

export function collectNotificationFormDraft() {
  const events = {};
  for (const [sel, key] of NOTIF_EVENT_TOGGLES) events[key] = elChecked(sel);
  return {
    enabled: elChecked('#notifEnabledToggle'),
    cooldown_seconds: Number($('#notifCooldownInput')?.value ?? 300),
    webhook: {
      enabled: elChecked('#notifWebhookEnabled'),
      url: elVal('#notifWebhookUrl'),
      secret: elVal('#notifWebhookSecret'),
    },
    bark: { enabled: elChecked('#notifBarkEnabled'), url: elVal('#notifBarkUrl') },
    telegram: {
      enabled: elChecked('#notifTelegramEnabled'),
      bot_token: elVal('#notifTelegramToken'),
      bot_token_configured: Boolean(state.notificationSettings?.telegram?.bot_token_configured),
      chat_id: elVal('#notifTelegramChatId'),
    },
    events,
  };
}

export async function saveNotificationsSettings() {
  return runBusyAction('notif-save', async () => {
    const check = validateNotificationDraft(collectNotificationFormDraft());
    if (!check.valid) { toast(check.errors[0], 'error'); return false; }
    const save = notificationForm.beginSave();
    const res = await API.putJson(API.notificationsSettingsUrl(), check.payload);
    state.notificationUnavailable = false;
    state.notificationSettings = res || check.payload;
    save.commit();
    renderNotificationsPanel();
    logUiAction('notifications_settings_save', { enabled: check.payload.enabled });
    toast(t('通知设置已保存'), 'success');
    return true;
  }, {
    readOnly: true,
    fallback: false,
    unavailable: {
      onHit: () => { state.notificationUnavailable = true; renderNotificationsPanel(); },
      msg: t('当前后端暂未启用系统通知中心'),
    },
    errorToast: err => t('保存通知设置失败：{detail}', { detail: errMsg(err) }),
  });
}

export async function sendTestNotification() {
  return runBusyAction('notif-test', async () => {
    setElDisabled('#notifTestBtn', true);
    const res = await API.postJson(API.notificationsTestUrl(), {});
    const sent = Number(res?.sent ?? res?.delivered ?? 0);
    const failed = Number(res?.failed ?? 0);
    if (failed > 0 && sent === 0) toast(t('测试通知发送失败（{count} 个通道失败）', { count: failed }), 'error');
    else if (sent > 0) toast(t('测试通知已发送至 {count} 个通道', { count: sent }), 'success');
    else toast(t('已触发测试通知，请确认至少启用了一个推送通道'), 'info');
    logUiAction('notifications_test', { sent, failed });
    return res;
  }, {
    readOnly: true,
    fallback: null,
    unavailable: { msg: t('当前后端暂未启用系统通知中心') },
    errorToast: err => t('发送测试通知失败：{detail}', { detail: errMsg(err) }),
    onFinally: () => setElDisabled('#notifTestBtn', state.readOnlyMode),
  });
}

// ---- 3. Worker Schedule & NAS IO Throttling ----

const workerScheduleForm = createSettingsForm({
  dirtyKey: 'workerScheduleDirty',
  badgeSel: '#workerScheduleDirtyBadge',
});

export const markWorkerScheduleDirty = () => workerScheduleForm.markDirty();

export function renderWorkerSchedulePanel() {
  const pauseBtn = $('#workerSchedulePauseBtn');
  const readOnly = Boolean(state.readOnlyMode);
  workerScheduleForm.syncBadge();
  if (state.workerScheduleUnavailable) {
    setElText('#workerScheduleSummary', t('当前后端暂未启用后台调度控制'));
    setElDisabled('#workerSchedulePauseBtn', true);
    setElDisabled('#workerScheduleSaveBtn', true);
    return;
  }
  const s = state.workerSchedule || {};
  const paused = Boolean(s.paused);
  setElText('#workerScheduleSummary', joinUiMeta([
    paused ? t('后台调度已暂停') : t('后台调度运行中'),
    s.quiet_hours ? t('时间窗 {window}', { window: s.quiet_hours }) : t('未设置维护时间窗'),
    Number(s.hash_max_mbps || 0) > 0
      ? t('哈希限速 {mbps} MB/s', { mbps: Number(s.hash_max_mbps) }) : t('哈希不限速'),
  ]));
  if (pauseBtn) {
    pauseBtn.disabled = readOnly;
    pauseBtn.textContent = paused ? t('恢复后台任务') : t('暂停后台任务');
    setPressed(pauseBtn, paused);
  }
  setElDisabled('#workerScheduleSaveBtn', readOnly);
  if (state.workerScheduleDirty) return;
  setFields([
    ['#workerQuietHoursInput', s.quiet_hours || ''],
    ['#workerQuietHoursMode', s.quiet_hours_mode === 'pause_in_window' ? 'pause_in_window' : 'only_in_window'],
    ['#workerHashMaxMbpsInput', String(Number(s.hash_max_mbps || 0))],
  ], readOnly);
}

export async function loadWorkerSchedulePanel(options = {}) {
  return loadEndpoint(async () => {
    const res = await API.get(API.workersScheduleUrl(), fetchOpts(options, SKIP_RETRY));
    state.workerScheduleUnavailable = false;
    state.workerSchedule = res || {};
    if (typeof res?.paused === 'boolean') {
      state.activityPaused = res.paused;
      notifyActivityStateChange();
    }
    return state.workerSchedule;
  }, {
    shouldRender: options.render !== false,
    render: renderWorkerSchedulePanel,
    onUnavailable: () => { state.workerScheduleUnavailable = true; },
  });
}

export async function saveWorkerScheduleSettings() {
  return runBusyAction('worker-schedule-save', async () => {
    const check = validateWorkerScheduleDraft({
      paused: Boolean(state.workerSchedule?.paused),
      quiet_hours: elVal('#workerQuietHoursInput'),
      quiet_hours_mode: elVal('#workerQuietHoursMode', 'only_in_window') || 'only_in_window',
      hash_max_mbps: Number($('#workerHashMaxMbpsInput')?.value ?? 0),
    });
    if (!check.valid) { toast(check.errors[0], 'error'); return false; }
    const save = workerScheduleForm.beginSave();
    const res = await API.putJson(API.workersScheduleUrl(), check.payload);
    state.workerScheduleUnavailable = false;
    state.workerSchedule = res || check.payload;
    save.commit();
    if (typeof state.workerSchedule?.paused === 'boolean') {
      state.activityPaused = state.workerSchedule.paused;
      notifyActivityStateChange();
    }
    renderWorkerSchedulePanel();
    logUiAction('worker_schedule_save', check.payload);
    toast(t('后台调度策略已保存'), 'success');
    return true;
  }, {
    readOnly: true,
    fallback: false,
    unavailable: {
      onHit: () => { state.workerScheduleUnavailable = true; renderWorkerSchedulePanel(); },
      msg: t('后台调度接口暂不可用'),
    },
    errorToast: err => t('保存后台调度失败：{detail}', { detail: errMsg(err) }),
  });
}

export async function toggleWorkerSchedulePausedFromMaintenance() {
  return runBusyAction('worker-schedule-toggle', async () => {
    const nextPaused = !Boolean(state.workerSchedule?.paused);
    const res = await API.putJson(API.workersScheduleUrl(), { paused: nextPaused });
    state.workerScheduleUnavailable = false;
    state.workerSchedule = res || { ...(state.workerSchedule || {}), paused: nextPaused };
    state.activityPaused = Boolean(state.workerSchedule.paused);
    notifyActivityStateChange();
    renderWorkerSchedulePanel();
    logUiAction('worker_schedule_toggle', { paused: state.activityPaused });
    toast(state.activityPaused ? t('后台调度已暂停') : t('后台调度已恢复'), 'success');
    return true;
  }, {
    readOnly: true,
    fallback: false,
    unavailable: {
      onHit: () => { state.workerScheduleUnavailable = true; renderWorkerSchedulePanel(); },
      msg: t('后台调度接口暂不可用'),
    },
    errorToast: err => t('更新后台调度失败：{detail}', { detail: errMsg(err) }),
  });
}

// ---- 4. AI Pre-embed, UNKNOWN Cooldowns & WD14 Single-Slot Controls ----

export function renderAiPipelinePanel() {
  const readOnly = Boolean(state.readOnlyMode);
  const emb = state.ccipEmbeddingsStatus;
  if (!emb || emb.unavailable) {
    setElText('#ccipEmbeddingsSummary', t('当前后端暂未启用 CCIP 向量预嵌入缓存'));
  } else {
    const done = Number(emb.embedded_count ?? emb.cached_count ?? 0);
    const total = Number(emb.total_images ?? emb.total_count ?? 0);
    const pending = Number(emb.pending_count ?? Math.max(0, total - done));
    const pct = total > 0 ? Math.min(100, Math.round((done / total) * 100)) : 0;
    setElText('#ccipEmbeddingsSummary', joinUiMeta([
      t('已预嵌入 {done} / {total}（{pct}%）', { done, total, pct }),
      pending > 0 ? t('待处理 {count} 张', { count: pending }) : t('已全部完成'),
    ]));
    const fill = $('#ccipEmbeddingsFill');
    if (fill) fill.style.transform = `scaleX(${(pct / 100).toFixed(4)})`;
  }
  setElDisabled('#ccipPreembedBtn', readOnly || Boolean(emb?.unavailable));

  const cool = state.clusterCooldowns;
  if (!cool || cool.unavailable) {
    setElText('#clusterCooldownsSummary', t('当前后端暂未启用聚类冷却记忆'));
  } else {
    const count = Number(
      cool.active_count ?? cool.total ?? (Array.isArray(cool.cooldowns) ? cool.cooldowns.length : 0),
    );
    setElText('#clusterCooldownsSummary', count > 0
      ? t('当前有 {count} 项处于 UNKNOWN 冷却期内（自动跳过重复分析）', { count })
      : t('当前无处于冷却期内的未识别作品'));
  }
  setElDisabled('#clusterCooldownClearBtn', readOnly || Boolean(cool?.unavailable));

  const wd = state.wd14Status;
  if (!wd || wd.unavailable) setElText('#wd14StatusSummary', t('当前后端暂未启用 WD14 单槽标注器'));
  else if (wd.model_missing || wd.status === 'model_missing') {
    setElText('#wd14StatusSummary', t('未检测到 WD14 ONNX 模型文件（请放入 models/wd14/ 目录）'));
  } else {
    setElText('#wd14StatusSummary', joinUiMeta([
      wd.enabled ? t('WD14 已开启') : t('WD14 默认关闭'),
      t('单槽状态：{slot}', { slot: String(wd.active_slot || wd.slot_state || 'idle') }),
      t('已自动标注 {count} 项', { count: Number(wd.tagged_count ?? wd.items_tagged ?? 0) }),
    ]));
  }
  const wdDis = readOnly || Boolean(wd?.unavailable);
  setFields([['#wd14EnabledToggle', wd?.enabled, 'check']], wdDis);
  for (const [sel, val] of [
    ['#wd14GeneralThreshold', wd?.general_threshold],
    ['#wd14CharacterThreshold', wd?.character_threshold],
  ]) {
    const el = $(sel);
    if (!el) continue;
    if (val != null) el.value = String(val);
    el.disabled = wdDis;
  }
  setElDisabled('#wd14SaveSettingsBtn', wdDis);
  setElDisabled('#wd14TagBatchBtn', wdDis || Boolean(wd?.model_missing));
}

export async function loadAiPipelinePanel(options = {}) {
  const opts = fetchOpts(options, SKIP_RETRY);
  const settled = await Promise.allSettled([
    API.get(API.ccipEmbeddingsStatusUrl(), opts),
    API.get(API.clusterCooldownsUrl(), opts),
    API.get(API.wd14StatusUrl(), opts),
  ]);
  const keys = ['ccipEmbeddingsStatus', 'clusterCooldowns', 'wd14Status'];
  settled.forEach((res, i) => {
    if (res.status === 'fulfilled') state[keys[i]] = res.value || {};
    else if (isEndpointUnavailableError(res.reason)) state[keys[i]] = { unavailable: true };
  });
  if (options.render !== false) renderAiPipelinePanel();
  return { embeddings: state.ccipEmbeddingsStatus, cooldowns: state.clusterCooldowns, wd14: state.wd14Status };
}

export async function triggerCcipPreembed(limit = 200) {
  return runBusyAction('ccip-preembed', async () => {
    const res = await API.postJson(API.ccipPreembedUrl(), { limit });
    const processed = Number(res?.processed ?? res?.embedded ?? 0);
    toast(t('CCIP 预嵌入完成，已处理 {count} 项', { count: processed }), 'success');
    logUiAction('ccip_preembed', { processed });
    await loadAiPipelinePanel();
    return res;
  }, {
    readOnly: true,
    fallback: null,
    unavailable: {
      onHit: () => { state.ccipEmbeddingsStatus = { unavailable: true }; renderAiPipelinePanel(); },
      msg: t('当前后端暂未启用 CCIP 向量预嵌入缓存'),
    },
    errorToast: err => t('触发 CCIP 预嵌入失败：{detail}', { detail: errMsg(err) }),
  });
}

export async function clearClusterCooldowns({ skipConfirm = false } = {}) {
  return runBusyAction('cluster-cooldown-clear', async () => {
    const res = await API.del(API.clusterCooldownsUrl());
    const cleared = Number(res?.cleared ?? res?.deleted ?? 0);
    toast(t('已清空 {count} 条聚类冷却记录', { count: cleared }), 'success');
    logUiAction('cluster_cooldowns_clear', { cleared });
    await loadAiPipelinePanel();
    return res;
  }, {
    readOnly: true,
    fallback: null,
    confirm: skipConfirm ? null : t('清空所有 UNKNOWN 冷却记录后，这些作品将重新参与聚类发现，是否继续？'),
    unavailable: {
      onHit: () => { state.clusterCooldowns = { unavailable: true }; renderAiPipelinePanel(); },
      msg: t('当前后端暂未启用聚类冷却记忆'),
    },
    errorToast: err => t('清空冷却记录失败：{detail}', { detail: errMsg(err) }),
  });
}

export async function saveWd14Settings() {
  return runBusyAction('wd14-settings', async () => {
    const enabled = elChecked('#wd14EnabledToggle');
    const general = Number($('#wd14GeneralThreshold')?.value ?? 0.35);
    const character = Number($('#wd14CharacterThreshold')?.value ?? 0.85);
    if (!Number.isFinite(general) || general < 0.05 || general > 0.99
        || !Number.isFinite(character) || character < 0.05 || character > 0.99) {
      toast(t('WD14 置信度阈值须在 0.05 至 0.99 之间'), 'error');
      return false;
    }
    const res = await API.putJson(API.wd14SettingsUrl(), {
      enabled,
      general_threshold: Number(general.toFixed(2)),
      character_threshold: Number(character.toFixed(2)),
    });
    state.wd14Status = {
      ...(state.wd14Status || {}), ...(res || {}),
      enabled, general_threshold: general, character_threshold: character,
    };
    renderAiPipelinePanel();
    logUiAction('wd14_settings_save', { enabled, general, character });
    toast(t('WD14 设置已保存'), 'success');
    return true;
  }, {
    readOnly: true,
    fallback: false,
    unavailable: {
      onHit: () => { state.wd14Status = { unavailable: true }; renderAiPipelinePanel(); },
      msg: t('当前后端暂未启用 WD14 单槽标注器'),
    },
    errorToast: err => t('保存 WD14 设置失败：{detail}', { detail: errMsg(err) }),
  });
}

export async function triggerWd14TagBatch(limit = 100) {
  return runBusyAction('wd14-tag-batch', async () => {
    const res = await API.postJson(API.wd14TagBatchUrl(), { limit });
    const tagged = Number(res?.tagged ?? res?.processed ?? 0);
    toast(t('WD14 批量标注完成，已处理 {count} 项', { count: tagged }), 'success');
    logUiAction('wd14_tag_batch', { tagged });
    await loadAiPipelinePanel();
    return res;
  }, {
    readOnly: true,
    fallback: null,
    unavailable: {
      onHit: () => { state.wd14Status = { unavailable: true }; renderAiPipelinePanel(); },
      msg: t('当前后端暂未启用 WD14 单槽标注器'),
    },
    errorToast: err => t('触发 WD14 批量标注失败：{detail}', { detail: errMsg(err) }),
  });
}

// ---- Top-level Automation Tab Load & Render ----

const bridgesFacade = createLazyFacade(() => import('./bridges.js'));

export async function loadAutomationWorkbench(options = {}) {
  const subOpts = { ...options, render: false };
  const bridgesMod = await bridgesFacade.load().catch(() => null);
  await Promise.all([
    loadMcpPanel(subOpts),
    loadNotificationsPanel(subOpts),
    loadWorkerSchedulePanel(subOpts),
    bridgesMod?.loadBridgesWorkbench ? bridgesMod.loadBridgesWorkbench(subOpts) : Promise.resolve(),
  ]);
  if (options.render !== false) renderAutomationWorkbench();
}

export function renderAutomationWorkbench() {
  renderMcpPanel();
  renderNotificationsPanel();
  renderWorkerSchedulePanel();
  bridgesFacade.get()?.renderBridgesWorkbench?.();
}
