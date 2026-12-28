// Lazy-loaded Unified Background Activity Drawer (P0-4).
// Aggregates backend tasks (/api/tasks/summary + SSE /api/events/stream) with
// frontend client tasks, exposes worker schedule pause/resume, and jumps to
// the owning maintenance tab in one click.

import { API, isEndpointUnavailableError } from '../api.js';
import {
  state,
  mergeActivityTasks,
  isActivityTaskActive,
  reportClientTask,
  applyServerTaskSummary,
  onActivityStateChange,
  notifyActivityStateChange,
} from '../store.js';
import { $, html, rawHtml } from '../utils.js';
import { toast, logUiAction } from '../logging.js';
import { t } from '../i18n.js';
import {
  createDialogShell, openModalDialog, closeModalDialog, dialogCloseButtonHtml,
} from '../overlays.js';
import { syncBrowseUrl } from '../router.js';
import { setMaintenanceView } from './maintenance/lazy.js';

export { reportClientTask, mergeActivityTasks, isActivityTaskActive };

let drawerListenerBound = false;
let scheduleToggleBusy = false;
let summaryRefreshBusy = false;

const ACTIVE_STATUSES = new Set([
  'running', 'active', 'scanning', 'processing', 'extracting', 'compressing',
]);
const DONE_STATUSES = new Set(['done', 'complete', 'completed']);
const ERR_STATUSES = new Set(['error', 'failed']);
const STOP_STATUSES = new Set(['stopped', 'interrupted']);

function taskStatusMeta(status) {
  const s = String(status || '').trim().toLowerCase();
  if (ACTIVE_STATUSES.has(s)) return { label: t('运行中'), tone: 'active' };
  if (s === 'queued' || s === 'pending') return { label: t('排队中'), tone: 'info' };
  if (s === 'paused') return { label: t('已暂停'), tone: 'warn' };
  if (DONE_STATUSES.has(s)) return { label: t('已完成'), tone: 'ok' };
  if (ERR_STATUSES.has(s)) return { label: t('失败'), tone: 'danger' };
  if (STOP_STATUSES.has(s)) return { label: t('已停止'), tone: 'muted' };
  return { label: t('空闲'), tone: 'muted' };
}

function formatTaskMetric(task) {
  if (task.current != null && task.total != null && task.total > 0) {
    return `${task.current} / ${task.total}`;
  }
  return task.progress != null ? `${task.progress}%` : '';
}

function syncActivityTriggerAria() {
  const btn = $('#activityCenterBtn');
  if (!btn) return;
  btn.setAttribute('aria-expanded', state.activityDrawerOpen ? 'true' : 'false');
  btn.classList.toggle('active', Boolean(state.activityDrawerOpen));
}

function handleDrawerClosed() {
  closeModalDialog($('#activityDrawerDialog'), { restoreOpener: false });
  if (state.activityDrawerOpen) {
    state.activityDrawerOpen = false;
    syncActivityTriggerAria();
    notifyActivityStateChange();
  }
}

function buildDrawerHtml() {
  return String(html`<div class="activity-drawer-shell"><div class="activity-drawer-head"><div class="activity-drawer-title-group"><h2 id="activityDrawerTitle">${t('后台任务中心')}</h2><span class="activity-stream-badge" id="activityStreamBadge"></span></div><div class="activity-drawer-head-actions"><button class="btn btn-ghost btn-sm" id="activityRefreshBtn" type="button">${t('刷新')}</button>${rawHtml(dialogCloseButtonHtml('activityDrawerCloseBtn', t('关闭任务中心')))}</div></div><div class="activity-schedule-bar" id="activityScheduleBar"><div class="activity-schedule-info"><span class="status-dot" id="activityScheduleDot" aria-hidden="true"></span><span id="activityScheduleLabel"></span></div><button class="btn btn-ghost btn-sm" id="activityScheduleToggleBtn" type="button"></button></div><div class="activity-drawer-body" id="activityDrawerList" role="list"></div></div>`);
}

function bindDrawerEvents(dialog) {
  if (dialog.dataset?.activityDrawerBound === '1') return;
  if (dialog.dataset) dialog.dataset.activityDrawerBound = '1';
  dialog.querySelector('#activityDrawerCloseBtn')?.addEventListener('click', closeActivityDrawer);
  dialog.querySelector('#activityRefreshBtn')
    ?.addEventListener('click', () => { refreshActivitySummary({ manual: true }); });
  dialog.querySelector('#activityScheduleToggleBtn')
    ?.addEventListener('click', toggleWorkerSchedulePause);
  const listEl = dialog.querySelector('#activityDrawerList');
  listEl?.addEventListener('click', e => {
    const jumpBtn = e.target instanceof Element ? e.target.closest('[data-activity-jump-tab]') : null;
    if (jumpBtn && listEl.contains(jumpBtn)) {
      jumpToTaskMaintenanceTab(jumpBtn.dataset.activityJumpTab || 'overview');
    }
  });
}

function ensureActivityDrawerDialog() {
  const dialog = createDialogShell({
    id: 'activityDrawerDialog',
    className: 'activity-drawer-dialog',
    titleId: 'activityDrawerTitle',
    html: buildDrawerHtml(),
    onClose: handleDrawerClosed,
    onInit: bindDrawerEvents,
    reuseExisting: true,
  });
  if (!dialog) return null;
  bindDrawerEvents(dialog);
  if (!drawerListenerBound) {
    drawerListenerBound = true;
    const onUpdate = () => { if (state.activityDrawerOpen) renderActivityDrawer(); };
    onActivityStateChange(onUpdate);
    if (typeof window !== 'undefined' && typeof window.addEventListener === 'function') {
      window.addEventListener('gallery:lang', onUpdate);
    }
  }
  return dialog;
}

export async function refreshActivitySummary({ manual = false } = {}) {
  if (summaryRefreshBusy) return null;
  summaryRefreshBusy = true;
  const refreshBtn = $('#activityRefreshBtn');
  if (refreshBtn) refreshBtn.disabled = true;
  try {
    const summary = await API.get(API.tasksSummaryUrl(), { skipInitializingRetry: true });
    state.activityEndpointUnavailable = false;
    applyServerTaskSummary(summary);
    if (state.activityDrawerOpen) renderActivityDrawer();
    return summary;
  } catch (e) {
    if (isEndpointUnavailableError(e)) {
      state.activityEndpointUnavailable = true;
      if (manual) toast(t('当前后端暂未提供任务聚合接口'), 'info');
    } else if (manual) {
      toast(t('刷新任务状态失败'), 'error');
    }
    if (state.activityDrawerOpen) renderActivityDrawer();
    return null;
  } finally {
    summaryRefreshBusy = false;
    if (refreshBtn) refreshBtn.disabled = false;
  }
}

export async function toggleWorkerSchedulePause() {
  if (scheduleToggleBusy) return false;
  if (state.readOnlyMode) {
    toast(t('只读模式下不可修改'), 'warn');
    return false;
  }
  const nextPaused = !state.activityPaused;
  scheduleToggleBusy = true;
  const btn = $('#activityScheduleToggleBtn');
  if (btn) btn.disabled = true;
  try {
    const res = await API.putJson(API.workersScheduleUrl(), { paused: nextPaused });
    const confirmedPaused = typeof res?.paused === 'boolean' ? res.paused : nextPaused;
    state.activityPaused = confirmedPaused;
    notifyActivityStateChange();
    if (state.activityDrawerOpen) renderActivityDrawer();
    logUiAction('worker_schedule_toggle', { paused: confirmedPaused });
    toast(confirmedPaused ? t('后台调度已暂停') : t('后台调度已恢复'), 'success');
    return true;
  } catch (e) {
    if (isEndpointUnavailableError(e)) {
      toast(t('后台调度接口暂不可用'), 'info');
    } else {
      toast(t('更新后台调度失败：{detail}', { detail: e?.message || String(e) }), 'error');
    }
    return false;
  } finally {
    scheduleToggleBusy = false;
    if (btn) btn.disabled = Boolean(state.readOnlyMode);
  }
}

export async function jumpToTaskMaintenanceTab(tab = 'overview') {
  const targetTab = String(tab || 'overview').trim() || 'overview';
  closeActivityDrawer();
  try {
    const { applyMode } = await import('../events.js');
    state.maintenanceView = targetTab;
    applyMode('moves');
    setMaintenanceView(targetTab, { syncUrl: false });
    syncBrowseUrl('push');
    logUiAction('activity_jump_tab', { tab: targetTab });
  } catch (_) {}
}

export function renderActivityDrawer() {
  const dialog = $('#activityDrawerDialog');
  if (!dialog) return;

  const titleEl = dialog.querySelector('#activityDrawerTitle');
  if (titleEl) titleEl.textContent = t('后台任务中心');
  const refreshBtn = dialog.querySelector('#activityRefreshBtn');
  if (refreshBtn) refreshBtn.textContent = t('刷新');

  const badgeEl = dialog.querySelector('#activityStreamBadge');
  if (badgeEl) {
    badgeEl.textContent = state.activityEndpointUnavailable
      ? t('仅前端任务')
      : (state.activitySseConnected ? t('实时推送') : t('已连接'));
    badgeEl.classList.toggle(
      'is-live',
      Boolean(state.activitySseConnected && !state.activityEndpointUnavailable),
    );
  }

  const paused = Boolean(state.activityPaused);
  const schedDot = dialog.querySelector('#activityScheduleDot');
  const schedLabel = dialog.querySelector('#activityScheduleLabel');
  const schedBtn = dialog.querySelector('#activityScheduleToggleBtn');
  if (schedDot) schedDot.className = `status-dot ${paused ? 'warn' : 'ok'}`;
  if (schedLabel) schedLabel.textContent = paused ? t('后台调度已暂停') : t('后台调度运行中');
  if (schedBtn) {
    schedBtn.textContent = paused ? t('恢复调度') : t('暂停调度');
    schedBtn.disabled = Boolean(scheduleToggleBusy || state.readOnlyMode);
  }

  const listEl = dialog.querySelector('#activityDrawerList');
  if (!listEl) return;
  const { tasks } = mergeActivityTasks(state.activityTasks, state.activityClientTasks);
  if (!tasks.length) {
    listEl.innerHTML = String(html`<div class="activity-drawer-empty">${t('当前没有进行中或近期的后台任务')}</div>`);
    return;
  }
  const jumpLabel = t('前往查看');
  listEl.innerHTML = String(html`${tasks.map(task => {
    const meta = taskStatusMeta(task.status);
    const active = isActivityTaskActive(task);
    const pct = task.progress != null ? Math.max(0, Math.min(100, task.progress)) : (active ? 100 : 0);
    const indeterminate = active && task.progress == null;
    const metric = formatTaskMetric(task);
    const tabAttr = task.tab
      ? html`<button class="btn btn-ghost btn-sm activity-task-jump" type="button" data-activity-jump-tab="${task.tab}">${jumpLabel}</button>`
      : null;
    const detailHtml = task.detail
      ? html`<div class="activity-task-detail" data-i18n-skip title="${task.detail}">${task.detail}</div>`
      : null;
    return html`<article class="activity-task-card is-${meta.tone}" role="listitem" data-task-id="${task.id}"><div class="activity-task-head"><span class="activity-task-title" data-i18n-skip>${task.title}</span><span class="activity-task-status is-${meta.tone}">${meta.label}</span></div><div class="activity-task-progress-row"><div class="activity-task-track${indeterminate ? ' is-indeterminate' : ''}"><div class="activity-task-fill" style="transform:scaleX(${(pct / 100).toFixed(4)})"></div></div>${metric ? html`<span class="activity-task-metric">${metric}</span>` : null}</div>${detailHtml}${tabAttr ? html`<div class="activity-task-actions">${tabAttr}</div>` : null}</article>`;
  })}`);
}

export async function openActivityDrawer() {
  const dialog = ensureActivityDrawerDialog();
  if (!dialog) return false;
  state.activityDrawerOpen = true;
  syncActivityTriggerAria();
  renderActivityDrawer();
  openModalDialog(dialog, { opener: null });
  refreshActivitySummary({ manual: false }).catch(() => {});
  return true;
}

export function closeActivityDrawer() {
  handleDrawerClosed();
}

export async function toggleActivityDrawer() {
  if (state.activityDrawerOpen) {
    closeActivityDrawer();
    return false;
  }
  return openActivityDrawer();
}
