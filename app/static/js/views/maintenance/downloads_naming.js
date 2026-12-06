// Maintenance downloads naming templates and migration switch modal.

import { API } from '../../api.js';
import { state, isActionBusy, setActionBusy } from '../../store.js';
import { $, escHtml } from '../../utils.js';
import { toast, logUiAction } from '../../logging.js';
import { t } from '../../i18n.js';
import { bindModalDialog } from '../../overlays.js';
import { downloadTemplateInputSelector } from './shared.js';
import { markDownloadSettingsDirty, renderDownloadsPanel } from './downloads.js';

function downloadTemplateInput(inputId) {
  const selector = downloadTemplateInputSelector(inputId);
  return selector ? $(selector) : null;
}

export function resetDownloadTemplates() {
  const defaults = state.downloadDefaults;
  if (!defaults) return;
  const folderInput = $('#downloadFolderTemplateInput');
  if (folderInput) folderInput.value = String(defaults.folder_template || '');
  const imageInput = $('#downloadImageTemplateInput');
  if (imageInput) imageInput.value = String(defaults.image_template || '');
  const attachmentInput = $('#downloadAttachmentTemplateInput');
  if (attachmentInput) attachmentInput.value = String(defaults.attachment_template || '');
  // The form no longer matches the server, so the panel must not repopulate
  // it until the user saves.
  markDownloadSettingsDirty();
  logUiAction('download_templates_reset', {});
}

export function rememberDownloadTemplateInput(inputId) {
  if (downloadTemplateInputSelector(inputId)) state.downloadActiveTemplateInput = inputId;
}

// Insert a variable into whichever template input the user last touched, at the
// caret. Falls back to the folder template so a chip click is never a no-op.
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

// ---------------------------------------------------------------------------
// 命名迁移预览与显式切换
// ---------------------------------------------------------------------------
//
// The migration switch is this dialog: the operator reviews what each stored
// rule source renders for one work, then explicitly picks the one that becomes
// the shared download/organize authority. Nothing is written without that
// choice; the backend CAS-guards the apply with naming_revision and refuses it
// while a folder archive operation is in progress.

let namingMigration = {workKey: null, preview: null, selected: -1};
// The preview read is per work and can be slow. Without a generation counter a
// late response for work A rewrote the dialog the user had already reopened for
// work B, and "应用共享规则" then applied A's templates.
let namingMigrationRequestSeq = 0;

export function namingMigrationPreviewHtml(preview, selected) {
  const rows = (preview?.previews || []).map((row, i) => {
    const rendered = row.rendered || {};
    const warnings = Array.isArray(rendered.warnings) ? rendered.warnings : [];
    return `
      <label class="naming-migration-row">
        <input type="radio" name="namingMigrationRule" value="${i}" ${i === selected ? 'checked' : ''}>
        <span class="naming-migration-row-head">${escHtml(String(row.label || ''))} &#183; ${escHtml(String(row.semantics || ''))}</span>
        <span class="naming-migration-row-path">${escHtml(String(rendered.folder_relative || ''))}</span>
        <span class="naming-migration-row-file">${escHtml(String(rendered.image_filename || ''))}</span>
        <span class="naming-migration-row-file">${escHtml(String(rendered.attachment_filename || ''))}</span>
        ${rendered.lossy ? `<span class="naming-migration-row-lossy">${t('有损输出')}</span>` : ''}
        ${warnings.map(warning => `<span class="naming-migration-row-warning">${escHtml(String(warning))}</span>`).join('')}
      </label>`;
  }).join('');
  const conflicts = (preview?.conflicts || []).map(conflict => `
    <div class="naming-migration-conflict">${escHtml(String(conflict.left_label || ''))} / ${escHtml(String(conflict.right_label || ''))}：${escHtml(String(conflict.detail || ''))}</div>`).join('');
  const notes = (preview?.notes || []).map(note => `<div class="naming-migration-note">${escHtml(String(note))}</div>`).join('');
  return `
    <div class="naming-migration-body">
      <div class="naming-migration-title">${t('命名迁移预览')}</div>
      ${rows}
      ${conflicts ? `<div class="naming-migration-section">${t('冲突')}</div>${conflicts}` : ''}
      ${notes ? `<div class="naming-migration-section">${t('说明')}</div>${notes}` : ''}
      <div class="naming-migration-hint">${t('应用后下载与整理共用所选规则')}</div>
      <div class="naming-migration-actions">
        <button class="btn btn-primary" type="button" data-naming-migration-apply ${selected >= 0 ? '' : 'disabled'}>${t('应用共享规则')}</button>
        <button class="btn btn-ghost" type="button" data-naming-migration-close>${t('关闭')}</button>
      </div>
    </div>`;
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
  dialog.addEventListener('click', event => {
    const target = event.target instanceof Element ? event.target : null;
    if (!target) return;
    if (target.closest('[data-naming-migration-close]')) {
      closeNamingMigration();
      return;
    }
    if (target.closest('[data-naming-migration-apply]')) {
      applyNamingMigrationSwitch();
    }
  });
  dialog.addEventListener('change', event => {
    const target = event.target instanceof Element ? event.target : null;
    const radio = target && target.closest('input[name="namingMigrationRule"]');
    if (radio) selectNamingMigrationRule(Number(radio.value));
  });
}

export function closeNamingMigration() {
  const dialog = $('#namingMigrationDialog');
  if (dialog && typeof dialog.close === 'function' && dialog.open) dialog.close();
  namingMigration = {workKey: null, preview: null, selected: -1};
  namingMigrationRequestSeq += 1;
}

export async function openNamingMigrationPreview(postId) {
  const workKey = Number(postId);
  if (!Number.isFinite(workKey)) return null;
  const dialog = namingMigrationDialog();
  const requestSeq = ++namingMigrationRequestSeq;
  namingMigration = {workKey, preview: null, selected: -1};
  dialog.innerHTML = `<div class="naming-migration-body">${t('读取中')}</div>`;
  bindNamingMigrationDialog(dialog);
  if (typeof dialog.showModal === 'function' && !dialog.open) dialog.showModal();
  try {
    const result = await API.get(`/api/pawchive/naming/preview?work_key=${workKey}`);
    // Closed, or reopened for another work, while this read was in flight.
    if (requestSeq !== namingMigrationRequestSeq) return null;
    const preview = result?.preview || {};
    namingMigration.preview = preview;
    // No preselection: picking the rule source is the decision this dialog
    // exists for, so the apply button stays disabled until the operator chooses.
    dialog.innerHTML = namingMigrationPreviewHtml(preview, -1);
    bindNamingMigrationDialog(dialog);
    return preview;
  } catch (error) {
    if (requestSeq !== namingMigrationRequestSeq) return null;
    toast(t('命名预览失败：{detail}', {detail: String(error.message || error)}), 'error');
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
  const applyBtn = typeof dialog.querySelector === 'function'
    ? dialog.querySelector('[data-naming-migration-apply]')
    : null;
  if (applyBtn) {
    applyBtn.disabled = false;
    if (typeof dialog.querySelectorAll === 'function') {
      dialog.querySelectorAll('input[name="namingMigrationRule"]').forEach(input => {
        input.checked = Number(input.value) === picked;
      });
    }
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
  if (dlRes.status === 'fulfilled' && dlRes.value && typeof dlRes.value === 'object' && dlRes.value.settings) {
    if (!isActionBusy('downloadSettingsSave')) {
      state.downloadSettings = dlRes.value.settings;
      state.downloadSettingsDirty = false;
    }
    if (dlRes.value.defaults) state.downloadDefaults = dlRes.value.defaults;
    renderDownloadsPanel();
  }
  if (orgRes.status === 'fulfilled' && orgRes.value && typeof orgRes.value === 'object'
      && (orgRes.value.settings || Array.isArray(orgRes.value.profiles))) {
    state.archiveSettings = orgRes.value.settings && typeof orgRes.value.settings === 'object'
      ? orgRes.value.settings
      : orgRes.value;
    if (state.maintenanceView === 'organize') {
      try {
        const { renderArchiveWorkbench } = await import('./organize.js');
        renderArchiveWorkbench();
      } catch (_) {}
    }
  }
}

export async function applyNamingMigrationSwitch() {
  if (isActionBusy('naming-migration-apply')) return null;
  const {preview, selected} = namingMigration;
  const row = preview && Array.isArray(preview.previews) ? preview.previews[selected] : null;
  if (!row) return null;
  const templates = row.templates || {};
  const body = {
    expected_revision: Number(preview.revision) || 0,
    semantic_version: String(row.semantics || ''),
    folder_template: String(templates.folder || ''),
  };
  if (templates.image) body.image_template = String(templates.image);
  if (templates.attachment) body.attachment_template = String(templates.attachment);
  setActionBusy('naming-migration-apply', '', true);
  const dialog = $('#namingMigrationDialog');
  const applyBtn = dialog && typeof dialog.querySelector === 'function'
    ? dialog.querySelector('[data-naming-migration-apply]')
    : null;
  if (applyBtn) applyBtn.disabled = true;
  try {
    const result = await API.postJson('/api/pawchive/naming/apply', body);
    toast(t('共享命名规则已更新'), 'success');
    closeNamingMigration();
    await refreshNamingSettingsAfterApply().catch(() => {});
    return result;
  } catch (error) {
    const kind = error?.body?.error || String(error.message || '');
    if (kind === 'naming revision conflict') {
      toast(t('命名版本已变化，请重新预览'), 'warn');
    } else if (kind === 'archive operation in progress') {
      toast(t('整理进行中，请稍后重试'), 'warn');
    } else {
      toast(t('应用失败：{detail}', {detail: String(error.message || error)}), 'error');
    }
    return null;
  } finally {
    setActionBusy('naming-migration-apply', '', false);
    if (applyBtn && applyBtn.isConnected !== false && namingMigration.selected >= 0) {
      applyBtn.disabled = false;
    }
  }
}
