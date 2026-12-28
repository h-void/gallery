// Maintenance downloads naming templates and migration switch modal.

import { API } from '../../api.js';
import { state, isActionBusy } from '../../store.js';
import { $, escHtml } from '../../utils.js';
import { toast, logUiAction } from '../../logging.js';
import { t } from '../../i18n.js';
import { bindModalDialog } from '../../overlays.js';
import {
  downloadTemplateInputSelector, bindDelegated, runBusyAction, setElVal,
} from './shared.js';
import { markDownloadSettingsDirty, renderDownloadsPanel } from './downloads.js';

function downloadTemplateInput(inputId) {
  const selector = downloadTemplateInputSelector(inputId);
  return selector ? $(selector) : null;
}

export function resetDownloadTemplates() {
  const defaults = state.downloadDefaults;
  if (!defaults) return;
  setElVal('#downloadFolderTemplateInput', String(defaults.folder_template || ''));
  setElVal('#downloadImageTemplateInput', String(defaults.image_template || ''));
  setElVal('#downloadAttachmentTemplateInput', String(defaults.attachment_template || ''));
  markDownloadSettingsDirty();
  logUiAction('download_templates_reset', {});
}

export function rememberDownloadTemplateInput(inputId) {
  if (downloadTemplateInputSelector(inputId)) state.downloadActiveTemplateInput = inputId;
}

export function insertDownloadTemplateToken(value) {
  if (!value) return;
  const inputId = state.downloadActiveTemplateInput || 'folder';
  const input = downloadTemplateInput(inputId) || downloadTemplateInput('folder');
  if (!input || input.disabled) return;
  const start = input.selectionStart ?? input.value.length;
  const end = input.selectionEnd ?? input.value.length;
  input.value = input.value.slice(0, start) + value + input.value.slice(end);
  markDownloadSettingsDirty();
  input.focus();
  input.setSelectionRange(start + value.length, start + value.length);
  rememberDownloadTemplateInput(inputId);
}

let namingMigration = { workKey: null, preview: null, selected: -1 };
let namingMigrationRequestSeq = 0;

export function namingMigrationPreviewHtml(preview, selected) {
  const rows = (preview?.previews || []).map((row, i) => {
    const rendered = row.rendered || {};
    const warnings = Array.isArray(rendered.warnings) ? rendered.warnings : [];
    return `<label class="naming-migration-row">`
      + `<input type="radio" name="namingMigrationRule" value="${i}" ${i === selected ? 'checked' : ''}>`
      + `<span class="naming-migration-row-head">${escHtml(String(row.label || ''))}`
      + ` &#183; ${escHtml(String(row.semantics || ''))}</span>`
      + `<span class="naming-migration-row-path">${escHtml(String(rendered.folder_relative || ''))}</span>`
      + `<span class="naming-migration-row-file">${escHtml(String(rendered.image_filename || ''))}</span>`
      + `<span class="naming-migration-row-file">${escHtml(String(rendered.attachment_filename || ''))}</span>`
      + (rendered.lossy ? `<span class="naming-migration-row-lossy">${t('有损输出')}</span>` : '')
      + warnings.map(w => `<span class="naming-migration-row-warning">${escHtml(String(w))}</span>`).join('')
      + `</label>`;
  }).join('');
  const conflicts = (preview?.conflicts || []).map(c => (
    `<div class="naming-migration-conflict">${escHtml(String(c.left_label || ''))}`
    + ` / ${escHtml(String(c.right_label || ''))}：${escHtml(String(c.detail || ''))}</div>`
  )).join('');
  const notes = (preview?.notes || []).map(n => `<div class="naming-migration-note">${escHtml(String(n))}</div>`).join('');
  return `<div class="naming-migration-body">`
    + `<div class="naming-migration-title">${t('命名迁移预览')}</div>`
    + rows
    + (conflicts ? `<div class="naming-migration-section">${t('冲突')}</div>${conflicts}` : '')
    + (notes ? `<div class="naming-migration-section">${t('说明')}</div>${notes}` : '')
    + `<div class="naming-migration-hint">${t('应用后下载与整理共用所选规则')}</div>`
    + `<div class="naming-migration-actions">`
    + `<button class="btn btn-primary" type="button" data-naming-migration-apply`
    + ` ${selected >= 0 ? '' : 'disabled'}>${t('应用共享规则')}</button>`
    + `<button class="btn btn-ghost" type="button" data-naming-migration-close>${t('关闭')}</button>`
    + `</div></div>`;
}

function namingMigrationDialog() {
  let dialog = $('#namingMigrationDialog');
  if (!dialog) {
    dialog = document.createElement('dialog');
    dialog.id = 'namingMigrationDialog';
    dialog.className = 'artist-links-dialog';
    document.body.appendChild(dialog);
  }
  return dialog;
}

function bindNamingMigrationDialog(dialog) {
  if (!dialog || dialog.dataset.namingMigrationBound) return;
  dialog.dataset.namingMigrationBound = '1';
  bindModalDialog(dialog, { onClose: closeNamingMigration });
  bindDelegated(dialog, 'click', [
    ['[data-naming-migration-close]', () => closeNamingMigration()],
    ['[data-naming-migration-apply]', () => applyNamingMigrationSwitch()],
  ]);
  bindDelegated(dialog, 'change', [
    ['input[name="namingMigrationRule"]', radio => selectNamingMigrationRule(Number(radio.value))],
  ]);
}

export function closeNamingMigration() {
  const dialog = $('#namingMigrationDialog');
  if (dialog && typeof dialog.close === 'function' && dialog.open) dialog.close();
  namingMigration = { workKey: null, preview: null, selected: -1 };
  namingMigrationRequestSeq += 1;
}

export async function openNamingMigrationPreview(postId) {
  const workKey = Number(postId);
  if (!Number.isFinite(workKey)) return null;
  const dialog = namingMigrationDialog();
  const requestSeq = ++namingMigrationRequestSeq;
  namingMigration = { workKey, preview: null, selected: -1 };
  dialog.innerHTML = `<div class="naming-migration-body">${t('读取中')}</div>`;
  bindNamingMigrationDialog(dialog);
  if (typeof dialog.showModal === 'function' && !dialog.open) dialog.showModal();
  try {
    const result = await API.get(`/api/pawchive/naming/preview?work_key=${workKey}`);
    if (requestSeq !== namingMigrationRequestSeq) return null;
    const preview = result?.preview || {};
    namingMigration.preview = preview;
    dialog.innerHTML = namingMigrationPreviewHtml(preview, -1);
    bindNamingMigrationDialog(dialog);
    return preview;
  } catch (error) {
    if (requestSeq !== namingMigrationRequestSeq) return null;
    toast(t('命名预览失败：{detail}', { detail: String(error.message || error) }), 'error');
    closeNamingMigration();
    return null;
  }
}

export function selectNamingMigrationRule(index) {
  const picked = Number(index);
  if (!Number.isInteger(picked) || picked < 0) return;
  namingMigration.selected = picked;
  const dialog = $('#namingMigrationDialog');
  if (!dialog) return;
  const applyBtn = dialog.querySelector?.('[data-naming-migration-apply]');
  if (applyBtn) {
    applyBtn.disabled = false;
    dialog.querySelectorAll?.('input[name="namingMigrationRule"]').forEach(input => {
      input.checked = Number(input.value) === picked;
    });
    return;
  }
  dialog.innerHTML = namingMigrationPreviewHtml(namingMigration.preview, picked);
  bindNamingMigrationDialog(dialog);
}

async function refreshNamingSettingsAfterApply() {
  const [dlRes, orgRes] = await Promise.allSettled([
    API.get('/api/pawchive/settings'),
    API.get('/api/folder-renames/settings'),
  ]);
  if (dlRes.status === 'fulfilled' && dlRes.value?.settings) {
    if (!isActionBusy('downloadSettingsSave')) {
      state.downloadSettings = dlRes.value.settings;
      state.downloadSettingsDirty = false;
    }
    if (dlRes.value.defaults) state.downloadDefaults = dlRes.value.defaults;
    renderDownloadsPanel();
  }
  if (orgRes.status === 'fulfilled' && orgRes.value
      && (orgRes.value.settings || Array.isArray(orgRes.value.profiles))) {
    state.archiveSettings = orgRes.value.settings && typeof orgRes.value.settings === 'object'
      ? orgRes.value.settings
      : orgRes.value;
    if (state.maintenanceView === 'organize') {
      try {
        (await import('./organize.js')).renderArchiveWorkbench();
      } catch {}
    }
  }
}

export async function applyNamingMigrationSwitch() {
  const { preview, selected } = namingMigration;
  const row = Array.isArray(preview?.previews) ? preview.previews[selected] : null;
  if (!row) return null;
  const templates = row.templates || {};
  const body = {
    expected_revision: Number(preview.revision) || 0,
    semantic_version: String(row.semantics || ''),
    folder_template: String(templates.folder || ''),
    ...(templates.image ? { image_template: String(templates.image) } : {}),
    ...(templates.attachment ? { attachment_template: String(templates.attachment) } : {}),
  };
  const applyBtn = $('#namingMigrationDialog')?.querySelector?.('[data-naming-migration-apply]');
  let out = null;
  await runBusyAction('naming-migration-apply', async () => {
    const result = await API.postJson('/api/pawchive/naming/apply', body);
    toast(t('共享命名规则已更新'), 'success');
    closeNamingMigration();
    await refreshNamingSettingsAfterApply().catch(() => {});
    out = result;
  }, {
    button: applyBtn,
    silentAbort: false,
    onError: error => {
      const kind = error?.body?.error || String(error.message || '');
      if (kind === 'naming revision conflict') toast(t('命名版本已变化，请重新预览'), 'warn');
      else if (kind === 'archive operation in progress') toast(t('整理进行中，请稍后重试'), 'warn');
      else toast(t('应用失败：{detail}', { detail: String(error.message || error) }), 'error');
    },
    onFinally: () => {
      if (applyBtn) applyBtn.disabled = !(applyBtn.isConnected !== false && namingMigration.selected >= 0);
    },
  });
  return out;
}
