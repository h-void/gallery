// Archive inspection and extraction modal (single + batch).

import { $, $$, escHtml, formatSize } from '../utils.js';
import { state, isActionBusy, reportClientTask, storage } from '../store.js';
import { API, scheduleFolderRenamesRefresh } from '../api.js';
import { toast } from '../logging.js';
import { t } from '../i18n.js';
import { bindModalDialog, openModalDialog, closeModalDialog } from '../overlays.js';
import { refreshCurrentView } from '../events.js';
import {
  stripArchiveVolumeSuffix,
  isSecondaryArchiveVolume,
  isBatchExtractableArchiveItem,
  registerArchiveModalImpl,
} from './archive_modal_lazy.js';

export { stripArchiveVolumeSuffix, isSecondaryArchiveVolume, isBatchExtractableArchiveItem };

const ARCHIVE_TARGET_MODE_KEY = 'gallery_archive_target_mode';
const BATCH_ARCHIVE_TARGET_MODE_KEY = 'gallery_batch_archive_target_mode';
const ENTRY_ICONS = {
  image: '🖼️',
  video: '🎬',
  source: '🎨',
  text: '📄',
};

let currentItemId = null;
let currentArchiveData = null;
let currentArchivePassword = '';
let inspectionToken = 0;
let activeExtractionSeq = 0;
let batchModalToken = 0;
let batchArchiveOptions = null;
let isBatchExtracting = false;
let batchExtractCancelled = false;
let lastBatchArchivePassword = '';

function readStoredArchiveTargetMode(key, fallback) {
  const val = storage.get(key, null);
  return val === 'current_folder' || val === 'new_folder' ? val : fallback;
}

function writeStoredArchiveTargetMode(key, mode) {
  if (mode === 'current_folder' || mode === 'new_folder') {
    storage.set(key, mode);
  }
}

function setArchiveStatus(el, text, isError = false) {
  if (!el) return;
  el.textContent = text;
  el.className = isError ? 'archive-status-msg error' : 'archive-status-msg';
}

function clearSavedPasswordsBox(el) {
  if (!el) return;
  el.hidden = true;
  el.replaceChildren();
}

function reportExtractTask(title, status, detail, current, total, progress = undefined) {
  const payload = {
    kind: 'extract',
    title,
    status,
    current,
    total,
    detail,
    tab: 'organize',
  };
  if (progress !== undefined) payload.progress = progress;
  reportClientTask('archive-extract', payload);
}

function resolveArchiveArtistId(itemId) {
  if (itemId != null && Array.isArray(state.allItems)) {
    const found = state.allItems.find(it => Number(it?.id) === Number(itemId));
    if (found && Number(found.artist_id) > 0) return Number(found.artist_id);
  }
  return state.currentArtist?.id ? Number(state.currentArtist.id) : null;
}

function bindArchiveDialogCommon({ dialogSel, closeSel, cancelSel, extractSel, onClose, onExtract }) {
  const dialog = $(dialogSel);
  if (!dialog || dialog.dataset.bound) return null;
  dialog.dataset.bound = '1';
  $(closeSel)?.addEventListener('click', onClose);
  $(cancelSel)?.addEventListener('click', onClose);
  $(extractSel)?.addEventListener('click', onExtract);
  bindModalDialog(dialog, { onClose });
  return dialog;
}

function resetArchiveCommonControls({
  scopeRoot, radioName, storageKey, defaultMode, recycleSel, autoArchiveSel, statusSel,
}) {
  const preferredMode = readStoredArchiveTargetMode(storageKey, defaultMode);
  const query = sel => (
    scopeRoot && typeof scopeRoot.querySelector === 'function' ? scopeRoot.querySelector(sel) : $(sel)
  );
  const targetRadio = query(`input[name="${radioName}"][value="${preferredMode}"]`)
    || query(`input[name="${radioName}"][value="${defaultMode}"]`);
  if (targetRadio) targetRadio.checked = true;
  const recycle = $(recycleSel);
  if (recycle) recycle.checked = true;
  const autoArchive = $(autoArchiveSel);
  if (autoArchive) autoArchive.checked = false;
  setArchiveStatus($(statusSel), '');
  return preferredMode;
}

async function renderArchivePasswordSuggestions(artistId, containerEl, onPick, extraCandidates = [], isCurrent = null) {
  if (!containerEl) return;
  const merged = [];
  const push = pwd => {
    const clean = String(pwd || '').trim();
    if (clean && !merged.includes(clean)) merged.push(clean);
  };
  (Array.isArray(extraCandidates) ? extraCandidates : []).forEach(push);
  if (artistId) {
    try {
      const res = await API.get(API.artistArchivePasswordsUrl(artistId));
      if (typeof isCurrent === 'function' && !isCurrent()) return;
      (Array.isArray(res?.passwords) ? res.passwords : []).forEach(r => push(r?.password));
    } catch (_) {
      if (typeof isCurrent === 'function' && !isCurrent()) return;
    }
  }
  if (typeof isCurrent === 'function' && !isCurrent()) return;
  if (!merged.length) return clearSavedPasswordsBox(containerEl);
  containerEl.hidden = false;
  containerEl.innerHTML = `<span class="archive-saved-pwd-label">${escHtml(t('常用密码'))}</span>`
    + merged.slice(0, 12).map(pwd => (
      `<button type="button" class="btn btn-ghost btn-sm archive-pwd-chip"`
      + ` data-pick-archive-pwd="${escHtml(pwd)}" data-i18n-skip>${escHtml(pwd)}</button>`
    )).join('');
  containerEl.querySelectorAll('[data-pick-archive-pwd]')?.forEach?.(btn => {
    btn.addEventListener('click', () => {
      const picked = btn.dataset.pickArchivePwd || '';
      if (picked && typeof onPick === 'function') onPick(picked);
    });
  });
}

function pickSingleArchivePassword(picked) {
  const inp = $('#archivePasswordInput');
  if (inp) inp.value = picked;
  if (currentItemId) loadArchiveInspection(currentItemId, picked);
}

export function bindArchiveModal() {
  bindBatchArchiveModal();
  const dialog = bindArchiveDialogCommon({
    dialogSel: '#archiveDialog',
    closeSel: '#archiveDialogCloseBtn',
    cancelSel: '#archiveCancelBtn',
    extractSel: '#archiveExtractBtn',
    onClose: closeArchiveModal,
    onExtract: executeArchiveExtraction,
  });
  if (!dialog) return;

  $('#archivePasswordRetryBtn')?.addEventListener('click', () => {
    if (currentItemId) loadArchiveInspection(currentItemId, $('#archivePasswordInput')?.value || '');
  });

  $('#archivePasswordSaveBtn')?.addEventListener('click', async () => {
    const pwd = String($('#archivePasswordInput')?.value || '').trim();
    const activeItemId = currentItemId;
    const activeToken = inspectionToken;
    const artistId = resolveArchiveArtistId(activeItemId);
    if (!pwd) return toast(t('请先输入解压密码'), 'warn');
    if (!artistId) return toast(t('未关联画师，无法保存密码'), 'warn');
    try {
      await API.postJson(API.artistArchivePasswordsUrl(artistId), { password: pwd });
      toast(t('已存入画师密码库'), 'success');
      const isCurrent = () => activeToken === inspectionToken && currentItemId === activeItemId;
      if (!isCurrent()) return;
      await renderArchivePasswordSuggestions(
        artistId, $('#archiveSavedPasswords'), pickSingleArchivePassword,
        currentArchiveData?.candidate_passwords || [], isCurrent,
      );
    } catch (err) {
      toast(err?.message || String(err), 'error');
    }
  });

  const pwdInput = $('#archivePasswordInput');
  pwdInput?.addEventListener('keydown', e => {
    if (e.key === 'Enter') {
      e.preventDefault();
      if (e.isComposing || e.keyCode === 229) return;
      if (currentItemId) loadArchiveInspection(currentItemId, pwdInput.value || '');
    }
  });

  $$('input[name="archiveTargetMode"]').forEach(radio => {
    radio.addEventListener('change', () => {
      writeStoredArchiveTargetMode(ARCHIVE_TARGET_MODE_KEY, radio.value);
      const customInput = $('#archiveCustomFolderName');
      if (!customInput) return;
      customInput.style.display = radio.value === 'new_folder' ? 'block' : 'none';
      if (radio.value === 'new_folder') {
        customInput.focus?.();
        customInput.select?.();
      }
    });
  });

  bindArchiveEntriesTree($('#archiveEntriesTree'));

  dialog.addEventListener('keydown', e => {
    const inlinePreview = $('#archiveInlinePreview');
    if (!inlinePreview || inlinePreview.style.display === 'none') return;
    if (e.target && (e.target.tagName === 'INPUT' || e.target.tagName === 'TEXTAREA')) return;
    const navSel = e.key === 'ArrowLeft'
      ? '#archivePrevPreviewBtn'
      : (e.key === 'ArrowRight' ? '#archiveNextPreviewBtn' : '');
    const navBtn = navSel ? $(navSel) : null;
    if (navBtn && !navBtn.disabled) {
      e.preventDefault();
      navBtn.click();
    }
  });
}

export function openArchiveModal(itemId, opener = null) {
  const dialog = $('#archiveDialog');
  if (!dialog) return;

  bindArchiveModal();
  currentItemId = itemId;
  currentArchiveData = null;
  currentArchivePassword = '';

  const pwdInput = $('#archivePasswordInput');
  if (pwdInput) pwdInput.value = '';
  const pwdRow = $('#archivePasswordRow');
  if (pwdRow) pwdRow.style.display = 'none';
  clearSavedPasswordsBox($('#archiveSavedPasswords'));

  const preferredMode = resetArchiveCommonControls({
    scopeRoot: null,
    radioName: 'archiveTargetMode',
    storageKey: ARCHIVE_TARGET_MODE_KEY,
    defaultMode: 'current_folder',
    recycleSel: '#archiveRecycleSource',
    autoArchiveSel: '#archiveAutoArchive',
    statusSel: '#archiveStatusMsg',
  });
  const customFolderInput = $('#archiveCustomFolderName');
  if (customFolderInput) {
    customFolderInput.style.display = preferredMode === 'new_folder' ? 'block' : 'none';
    customFolderInput.value = '';
  }

  const extractBtn = $('#archiveExtractBtn');
  if (extractBtn) {
    extractBtn.disabled = false;
    extractBtn.textContent = '立即解压';
  }
  const titleEl = $('#archiveDialogTitle');
  if (titleEl) {
    titleEl.removeAttribute?.('data-i18n-skip');
    titleEl.textContent = '压缩包预览与解压';
  }
  const tree = $('#archiveEntriesTree');
  if (tree) tree.innerHTML = '<div class="archive-loading">读取中</div>';
  $('#archiveInfoSummary')?.replaceChildren();

  openModalDialog(dialog, { opener });
  loadArchiveInspection(itemId, '');
}

export function closeArchiveModal() {
  closeModalDialog($('#archiveDialog'));
  currentItemId = null;
  currentArchiveData = null;
  currentArchivePassword = '';
  inspectionToken += 1;
}

async function loadArchiveInspection(itemId, password = '') {
  const token = ++inspectionToken;
  const tree = $('#archiveEntriesTree');
  const statusMsg = $('#archiveStatusMsg');

  if (tree) tree.innerHTML = '<div class="archive-loading">读取中</div>';
  if (statusMsg) statusMsg.textContent = '';

  try {
    const data = await API.postJson('/api/archives/inspect', {
      item_id: itemId,
      password: password || undefined,
    }, { timeoutMs: 120000 });

    if (token !== inspectionToken || currentItemId !== itemId) return;
    currentArchiveData = data;
    const effectivePassword = password || data.matched_password || '';
    const pwdInput = $('#archivePasswordInput');
    if (!password && data.matched_password && pwdInput) {
      pwdInput.value = data.matched_password;
    }
    renderArchiveInspection(data, effectivePassword);
  } catch (err) {
    if (token !== inspectionToken) return;
    tree?.replaceChildren();
    setArchiveStatus(statusMsg, err.message || String(err), true);
  }
}

function bindArchiveEntriesTree(tree) {
  if (!tree || tree.dataset.entriesDelegated === '1') return;
  tree.dataset.entriesDelegated = '1';
  const resolveEntry = target => {
    if (!(target instanceof Element)) return null;
    const entryEl = target.closest('[data-preview-entry]');
    if (!entryEl) return null;
    if (typeof tree.contains === 'function' && !tree.contains(entryEl)) return null;
    return entryEl;
  };
  const openEntry = entryEl => {
    const entryPath = entryEl?.dataset?.previewEntry;
    if (entryPath) showInlineEntryPreview(entryPath, currentArchivePassword);
  };
  tree.addEventListener('click', e => openEntry(resolveEntry(e.target)));
  tree.addEventListener('keydown', e => {
    const entryEl = resolveEntry(e.target);
    if (!entryEl) return;
    if (e.key === 'Enter') {
      e.preventDefault();
      openEntry(entryEl);
    } else if (e.key === ' ' || e.code === 'Space') {
      e.preventDefault();
    }
  });
  tree.addEventListener('keyup', e => {
    const entryEl = resolveEntry(e.target);
    if (entryEl && (e.key === ' ' || e.code === 'Space')) {
      e.preventDefault();
      openEntry(entryEl);
    }
  });
}

function renderArchiveInspection(data, currentPassword) {
  currentArchivePassword = currentPassword || '';
  const summary = $('#archiveInfoSummary');
  const tree = $('#archiveEntriesTree');
  const pwdRow = $('#archivePasswordRow');
  const customFolderInput = $('#archiveCustomFolderName');

  const titleEl = $('#archiveDialogTitle');
  if (titleEl) {
    if (data.archive_name) {
      titleEl.setAttribute?.('data-i18n-skip', '');
      titleEl.textContent = data.archive_name;
    } else {
      titleEl.removeAttribute?.('data-i18n-skip');
      titleEl.textContent = '压缩包预览与解压';
    }
  }

  if (customFolderInput) {
    const stem = stripArchiveVolumeSuffix(data.archive_name || '');
    customFolderInput.placeholder = stem || t('新建文件夹名称');
    if (!customFolderInput.value) customFolderInput.value = stem;
  }

  const savedPwdBox = $('#archiveSavedPasswords');
  const activeItemId = currentItemId;
  const activeToken = inspectionToken;
  const artistId = resolveArchiveArtistId(activeItemId);
  const needsPasswordUi = Boolean(data.header_encrypted || data.is_encrypted || currentPassword);
  if (needsPasswordUi) {
    renderArchivePasswordSuggestions(
      artistId, savedPwdBox, pickSingleArchivePassword, data.candidate_passwords || [],
      () => activeToken === inspectionToken && currentItemId === activeItemId,
    );
  } else {
    clearSavedPasswordsBox(savedPwdBox);
  }

  if (data.header_encrypted) {
    if (pwdRow) pwdRow.style.display = 'flex';
    $('#archivePasswordInput')?.focus?.();
    if (summary) {
      summary.innerHTML = `<div class="archive-meta-line"><b data-i18n-skip>${escHtml(data.archive_name)}</b>`
        + ` (${formatSize(data.archive_size)}) \u00b7 <span>${t('压缩包已加密')}</span></div>`;
    }
    if (tree) {
      tree.innerHTML = '<div class="archive-notice">文件名已加密，请输入密码后点击“解锁预览”。</div>';
    }
    return;
  }

  if (pwdRow) {
    pwdRow.style.display = needsPasswordUi ? 'flex' : 'none';
    if (needsPasswordUi && !currentPassword) $('#archivePasswordInput')?.focus?.();
  }

  if (summary) {
    const s = data.stats || {};
    const details = [];
    if (s.images > 0) details.push(t('{count} 张图片', { count: s.images }));
    if (s.videos > 0) details.push(t('{count} 个视频', { count: s.videos }));
    const detailsStr = details.length === 2
      ? ` (${t('{a}，{b}', { a: details[0], b: details[1] })})`
      : (details.length === 1 ? ` (${details[0]})` : '');
    const metaSub = `${formatSize(data.archive_size)} \u00b7 ${t('共 {total} 个文件', { total: s.total_files || 0 })}`
      + `${detailsStr} \u00b7 ${t('解压后约 {size}', { size: formatSize(s.total_uncompressed_bytes || 0) })}`;
    summary.innerHTML = `
      <div class="archive-meta-line">
        <span class="archive-meta-badge" data-i18n-skip>${escHtml(data.archive_name)}</span>
        <span class="archive-meta-sub">${metaSub}</span>
      </div>`;
  }

  if (!tree) return;
  const entries = data.entries || [];
  if (!entries.length) {
    tree.innerHTML = '<div class="archive-empty">压缩包内无可见文件</div>';
    return;
  }

  const rows = entries.slice(0, 300).map(entry => {
    const isImg = entry.media_type === 'image';
    const icon = entry.is_dir ? '📁' : (ENTRY_ICONS[entry.media_type] || '📦');
    const sizeStr = entry.is_dir ? '' : formatSize(entry.size);
    const entryClass = isImg ? 'archive-entry-item clickable' : 'archive-entry-item';
    const previewAttr = isImg ? `data-preview-entry="${escHtml(entry.path)}" role="button" tabindex="0"` : '';
    return `
      <div class="${entryClass}" ${previewAttr} data-i18n-skip title="${escHtml(entry.path)}">
        <span class="archive-entry-icon">${icon}</span>
        <span class="archive-entry-path" data-i18n-skip>${escHtml(entry.path)}</span>
        <span class="archive-entry-size">${sizeStr}</span>
      </div>`;
  }).join('');

  const moreNotice = entries.length > 300
    ? `<div class="archive-more-notice">${t('仅展示前 300 项，其余 {count} 项在解压后可见', { count: entries.length - 300 })}</div>`
    : '';
  tree.innerHTML = `<div class="archive-list-container">${rows}</div>${moreNotice}`
    + `<div id="archiveInlinePreview" class="archive-inline-preview" style="display:none"></div>`;
  bindArchiveEntriesTree(tree);
}

function showInlineEntryPreview(entryPath, password) {
  const container = $('#archiveInlinePreview');
  if (!container || !currentItemId) return;

  const tree = $('#archiveEntriesTree');
  const previewableEls = tree ? Array.from(tree.querySelectorAll('[data-preview-entry]')) : [];
  previewableEls.forEach(el => el.classList.toggle('active', el.dataset.previewEntry === entryPath));
  const currentIdx = previewableEls.findIndex(el => el.dataset.previewEntry === entryPath);
  const hasPrev = currentIdx > 0;
  const hasNext = currentIdx >= 0 && currentIdx < previewableEls.length - 1;
  const navBtns = previewableEls.length > 1
    ? `<button class="btn btn-ghost btn-sm" type="button" id="archivePrevPreviewBtn"${hasPrev ? '' : ' disabled'}>${t('上一张')}</button>`
      + `<button class="btn btn-ghost btn-sm" type="button" id="archiveNextPreviewBtn"${hasNext ? '' : ' disabled'}>${t('下一张')}</button>`
    : '';

  const pwdPart = password ? `&password=${encodeURIComponent(password)}` : '';
  const url = `/api/archives/entry?item_id=${currentItemId}&entry=${encodeURIComponent(entryPath)}${pwdPart}`;
  const label = escHtml(entryPath.split('/').pop() || entryPath)
    + (previewableEls.length > 1 ? ` (${currentIdx + 1} / ${previewableEls.length})` : '');
  container.style.display = 'block';
  container.innerHTML = `
    <div class="archive-preview-card">
      <div class="archive-preview-header">
        <span data-i18n-skip>${label}</span>
        <div class="archive-preview-actions">
          ${navBtns}
          <button class="btn btn-ghost btn-sm" type="button" id="archiveClosePreviewBtn">收起预览</button>
        </div>
      </div>
      <div class="archive-preview-img-wrap">
        <img id="archiveInlinePreviewImg" src="${url}" alt="" decoding="async" fetchpriority="high">
      </div>
    </div>`;

  const previewImg = $('#archiveInlinePreviewImg');
  previewImg?.addEventListener('error', () => {
    const wrap = previewImg.closest('.archive-preview-img-wrap');
    if (wrap) {
      wrap.innerHTML = `<div class="archive-notice">${t('预览加载失败（可能受密码保护或超出单文件预览大小限制）')}</div>`;
    }
  });
  $('#archivePrevPreviewBtn')?.addEventListener('click', () => {
    if (hasPrev) showInlineEntryPreview(previewableEls[currentIdx - 1].dataset.previewEntry, password);
  });
  $('#archiveNextPreviewBtn')?.addEventListener('click', () => {
    if (hasNext) showInlineEntryPreview(previewableEls[currentIdx + 1].dataset.previewEntry, password);
  });
  $('#archiveClosePreviewBtn')?.addEventListener('click', () => {
    previewableEls.forEach(el => el.classList.remove('active'));
    container.style.display = 'none';
    container.replaceChildren();
  });
  container.scrollIntoView?.({ behavior: 'smooth', block: 'nearest' });
}

export function resolveExtractionProgressTitle(info = {}) {
  if (typeof info?.title === 'string' && info.title.trim()) return info.title.trim();
  if (info?.mode === 'compress' || (!info?.mode && isActionBusy('compress-cold-storage', ''))) {
    return t('正在压缩源文件');
  }
  return t('正在解压');
}

export function showExtractionProgress(info = {}) {
  const panel = $('#progressPanel');
  if (!panel) return;
  if (panel._hideProgressTimer) {
    clearTimeout(panel._hideProgressTimer);
    panel._hideProgressTimer = null;
  }
  panel.classList.remove('hiding');
  panel.classList.add('visible');
  const current = Number(info.current || 0);
  const total = Number(info.total || 0);
  const titleEl = $('#progressTitle');
  if (titleEl) titleEl.textContent = resolveExtractionProgressTitle(info);
  const pct = total > 0 ? Math.round((current / total) * 100) : (info.indeterminate ? 100 : 0);
  const clampedPct = Math.min(Math.max(pct, 0), 100);
  const fillEl = $('#progressFill');
  if (fillEl) fillEl.style.transform = `scaleX(${(clampedPct / 100).toFixed(4)})`;
  const countEl = $('#progressCount');
  if (countEl) countEl.textContent = total > 1 ? `${current} / ${total}` : (total === 1 ? '1 / 1' : '');
  const pathEl = $('#progressPath');
  if (pathEl) {
    pathEl.textContent = info.currentFile || '';
    pathEl.title = info.currentFile || '';
  }
}

export function hideExtractionProgress() {
  const panel = $('#progressPanel');
  if (!panel || panel._hideProgressTimer) return;
  panel.classList.add('hiding');
  const reducedMotion = typeof window !== 'undefined' && typeof window.matchMedia === 'function'
    && window.matchMedia('(prefers-reduced-motion: reduce)').matches;
  panel._hideProgressTimer = setTimeout(() => {
    panel._hideProgressTimer = null;
    panel.classList.remove('visible', 'hiding');
  }, reducedMotion ? 0 : 150);
}

function postArchiveExtract(payload) {
  return API.postJson('/api/archives/extract', payload, { timeoutMs: 600000 });
}

function readExtractModalOptions({ scopeRoot = null, radioName, defaultMode, recycleSel, autoArchiveSel }) {
  const query = sel => (
    scopeRoot && typeof scopeRoot.querySelector === 'function' ? scopeRoot.querySelector(sel) : $(sel)
  );
  const queryChecked = name => query(`input[name="${name}"]:checked`);
  return {
    targetMode: queryChecked(radioName)?.value || defaultMode,
    recycleSource: $(recycleSel) ? $(recycleSel).checked : true,
    autoArchive: Boolean($(autoArchiveSel)?.checked),
  };
}

function rescanArtistAfterExtract(artistId) {
  return artistId ? API.post(`/api/scan/folder?artist_id=${encodeURIComponent(artistId)}`).catch(() => {}) : null;
}

async function executeArchiveExtraction() {
  const itemId = currentItemId;
  if (!itemId) return;
  const activeToken = inspectionToken;
  const extractSeq = ++activeExtractionSeq;
  const isSameModalSession = () => activeToken === inspectionToken && currentItemId === itemId;
  let closedOwnModal = false;

  const extractBtn = $('#archiveExtractBtn');
  const statusMsg = $('#archiveStatusMsg');
  const autoArchiveInput = $('#archiveAutoArchive');
  const password = $('#archivePasswordInput')?.value || '';
  const { targetMode, recycleSource, autoArchive } = readExtractModalOptions({
    radioName: 'archiveTargetMode',
    defaultMode: 'current_folder',
    recycleSel: '#archiveRecycleSource',
    autoArchiveSel: '#archiveAutoArchive',
  });
  const customFolderName = targetMode === 'new_folder'
    ? ($('#archiveCustomFolderName')?.value.trim() || null)
    : null;
  const archiveArtistId = state.currentArtist?.id || null;
  const archiveName = currentArchiveData?.archive_name || '';

  if (extractBtn) {
    extractBtn.disabled = true;
    extractBtn.textContent = '解压中';
  }
  setArchiveStatus(statusMsg, '正在解压整理文件');
  showExtractionProgress({ mode: 'extract', current: 1, total: 1, currentFile: archiveName, indeterminate: true });
  reportExtractTask(t('解压压缩包'), 'running', archiveName, 0, 1);

  try {
    const res = await postArchiveExtract({
      item_id: itemId,
      password: password || undefined,
      target_mode: targetMode,
      custom_folder_name: customFolderName || undefined,
      recycle_source: recycleSource,
    });

    reportExtractTask(t('解压压缩包'), 'done', archiveName, 1, 1, 100);
    toast(
      res.recycled_source
        ? t('已解压 {count} 项文件，原压缩包已移入回收站', { count: res.extracted_count || 0 })
        : t('已解压 {count} 项文件', { count: res.extracted_count || 0 }),
    );
    if (res.recycled_source && itemId != null) {
      state.selectedIds.delete(Number(itemId));
      const { updateEditBar } = await import('./editbar.js');
      updateEditBar();
    }
    if (isSameModalSession()) {
      closeArchiveModal();
      closedOwnModal = true;
    }
    if (autoArchive && archiveArtistId) scheduleFolderRenamesRefresh(archiveArtistId);
    await refreshCurrentView();
  } catch (err) {
    const msg = err.message || String(err);
    reportExtractTask(t('解压压缩包'), 'error', msg, 0, 1);
    if (isSameModalSession() && statusMsg) {
      setArchiveStatus(statusMsg, t('解压失败：{msg}', { msg }), true);
    } else {
      toast(t('解压失败：{msg}', { msg }), 'error');
    }
  } finally {
    if (extractSeq === activeExtractionSeq) hideExtractionProgress();
    if (isSameModalSession() || (closedOwnModal && currentItemId === null)) {
      if (autoArchiveInput) autoArchiveInput.checked = false;
      if (extractBtn) {
        extractBtn.disabled = false;
        extractBtn.textContent = '立即解压';
      }
    }
  }
}

export function isBatchArchiveExtracting() {
  return isBatchExtracting;
}

export function stopBatchArchiveExtraction() {
  if (!isBatchExtracting) return false;
  batchExtractCancelled = true;
  return true;
}

function extractableSelectedArchives(options = batchArchiveOptions) {
  return Array.isArray(options?.selectedArchives)
    ? options.selectedArchives.filter(isBatchExtractableArchiveItem)
    : [];
}

function updateBatchArchiveSummaryCount() {
  const dialog = $('#batchArchiveDialog');
  const summary = $('#batchArchiveInfoSummary');
  if (!dialog || !summary) return;
  const selectedArchives = extractableSelectedArchives();
  const totalArtistArchives = Number(state.stats?.extractable_archives ?? state.stats?.archives ?? 0);
  const scope = dialog.querySelector('input[name="batchArchiveScope"]:checked')?.value || 'selected';
  const count = scope === 'all_artist' ? totalArtistArchives : selectedArchives.length;
  summary.innerHTML = `<div class="archive-meta-line"><b>${t('批量解压压缩包')}</b>`
    + ` \u00b7 <span>${t('已准备解压 {count} 个压缩包', { count })}</span></div>`;
}

export function bindBatchArchiveModal() {
  const dialog = bindArchiveDialogCommon({
    dialogSel: '#batchArchiveDialog',
    closeSel: '#batchArchiveDialogCloseBtn',
    cancelSel: '#batchArchiveCancelBtn',
    extractSel: '#batchArchiveExtractBtn',
    onClose: closeBatchArchiveModal,
    onExtract: executeBatchArchiveExtraction,
  });
  if (!dialog) return;

  dialog.querySelectorAll('input[name="batchArchiveScope"]').forEach(radio => {
    radio.addEventListener('change', updateBatchArchiveSummaryCount);
  });
  dialog.querySelectorAll('input[name="batchArchiveTargetMode"]').forEach(radio => {
    radio.addEventListener('change', () => writeStoredArchiveTargetMode(BATCH_ARCHIVE_TARGET_MODE_KEY, radio.value));
  });
}

export function openBatchArchiveModal(options = {}) {
  const dialog = $('#batchArchiveDialog');
  if (!dialog) return;

  bindBatchArchiveModal();
  batchArchiveOptions = options;
  const selectedArchives = extractableSelectedArchives(options);
  const artistId = options.artistId || (state.currentArtist ? state.currentArtist.id : null);
  const totalArtistArchives = Number(state.stats?.extractable_archives ?? state.stats?.archives ?? 0);

  const scopeWrap = $('#batchArchiveScopeToggleWrap');
  const selectedRadio = scopeWrap?.querySelector('input[value="selected"]');
  const artistRadio = scopeWrap?.querySelector('input[value="all_artist"]');
  const selectedLabel = $('#batchArchiveScopeSelectedLabel');
  const artistLabel = $('#batchArchiveScopeArtistLabel');

  if (selectedRadio) selectedRadio.disabled = selectedArchives.length === 0;
  const showScope = Boolean(artistId && totalArtistArchives > selectedArchives.length && totalArtistArchives > 0);
  if (scopeWrap) scopeWrap.style.display = showScope ? 'flex' : 'none';
  if (showScope) {
    if (selectedArchives.length > 0 && selectedRadio) selectedRadio.checked = true;
    else if (artistRadio) artistRadio.checked = true;
    if (selectedLabel) {
      selectedLabel.textContent = selectedArchives.length > 0
        ? t('解压选中的压缩包 ({count})', { count: selectedArchives.length })
        : t('解压选中的压缩包 (0)');
    }
    if (artistLabel) artistLabel.textContent = t('解压当前画师全部压缩包 ({count})', { count: totalArtistArchives });
  } else if (selectedRadio) {
    selectedRadio.checked = true;
  }

  updateBatchArchiveSummaryCount();

  const pwdInput = $('#batchArchivePasswordInput');
  if (pwdInput) pwdInput.value = lastBatchArchivePassword || '';
  batchModalToken += 1;
  const activeBatchToken = batchModalToken;
  renderArchivePasswordSuggestions(
    artistId,
    $('#batchArchiveSavedPasswords'),
    picked => { const inp = $('#batchArchivePasswordInput'); if (inp) inp.value = picked; },
    [],
    () => activeBatchToken === batchModalToken,
  );

  resetArchiveCommonControls({
    scopeRoot: dialog,
    radioName: 'batchArchiveTargetMode',
    storageKey: BATCH_ARCHIVE_TARGET_MODE_KEY,
    defaultMode: 'new_folder',
    recycleSel: '#batchArchiveRecycleSource',
    autoArchiveSel: '#batchArchiveAutoArchive',
    statusSel: '#batchArchiveStatusMsg',
  });
  openModalDialog(dialog, { opener: null });
}

export function closeBatchArchiveModal() {
  closeModalDialog($('#batchArchiveDialog'), { restoreOpener: false });
  batchModalToken += 1;
}

async function fetchArtistExtractableArchives(artistId) {
  const pageSize = 500;
  let offset = 0;
  const allItems = [];
  while (true) {
    const res = await API.get(
      `/api/items?artist_id=${artistId}&archive_only=true&limit=${pageSize}&offset=${offset}`,
    );
    const batch = Array.isArray(res?.items) ? res.items : [];
    allItems.push(...batch.filter(item => item && (item.media_type === 'archive' || item.is_archive)));
    if (batch.length < pageSize) break;
    offset += batch.length;
  }
  return allItems.filter(isBatchExtractableArchiveItem);
}

export async function executeBatchArchiveExtraction() {
  if (isBatchExtracting) return;
  const dialog = $('#batchArchiveDialog');
  const statusMsg = $('#batchArchiveStatusMsg');
  const extractBtn = $('#batchArchiveExtractBtn');

  const password = $('#batchArchivePasswordInput')?.value.trim() || '';
  lastBatchArchivePassword = password;
  const { targetMode, recycleSource, autoArchive } = readExtractModalOptions({
    scopeRoot: dialog,
    radioName: 'batchArchiveTargetMode',
    defaultMode: 'new_folder',
    recycleSel: '#batchArchiveRecycleSource',
    autoArchiveSel: '#batchArchiveAutoArchive',
  });
  const scope = dialog?.querySelector('input[name="batchArchiveScope"]:checked')?.value || 'selected';

  const artistId = batchArchiveOptions?.artistId || (state.currentArtist ? state.currentArtist.id : null);
  const artistLoadSeqAtStart = Number(state.artistLoadSeq || 0);
  const isSameArtistContext = () => (
    (state.currentArtist ? Number(state.currentArtist.id) : null) === (artistId != null ? Number(artistId) : null)
    && Number(state.artistLoadSeq || 0) === artistLoadSeqAtStart
  );

  isBatchExtracting = true;
  batchExtractCancelled = false;
  if (extractBtn) extractBtn.disabled = true;

  let targetArchives = [];
  let total = 0;
  let succeeded = 0;
  let skippedPwd = 0;
  let failed = 0;
  let startedExtraction = false;
  const stopBtn = $('#stopScanBtn');

  try {
    if (scope === 'all_artist' && artistId) {
      setArchiveStatus(statusMsg, t('正在准备批量解压'));
      try {
        targetArchives = await fetchArtistExtractableArchives(artistId);
      } catch (e) {
        toast('获取画师压缩包列表失败：' + (e.message || e), 'error');
        return;
      }
    } else {
      targetArchives = extractableSelectedArchives();
    }

    if (!targetArchives.length) {
      toast(t('没有需要解压的压缩包'), 'warn');
      closeBatchArchiveModal();
      return;
    }

    closeBatchArchiveModal();
    startedExtraction = true;
    total = targetArchives.length;
    if (total > 1 && stopBtn) stopBtn.style.display = '';

    const firstFile = targetArchives[0]?.file_name || targetArchives[0]?.file_path || '';
    showExtractionProgress({ mode: 'extract', current: 0, total, currentFile: firstFile });
    reportExtractTask(t('批量解压压缩包'), 'running', firstFile, 0, total, 0);

    for (let i = 0; i < total; i++) {
      if (batchExtractCancelled) break;
      const archive = targetArchives[i];
      const fileName = archive.file_name || archive.file_path || `archive-${archive.id}`;
      showExtractionProgress({ mode: 'extract', current: i + 1, total, currentFile: fileName });
      reportExtractTask(
        t('批量解压压缩包'),
        'running',
        fileName,
        i,
        total,
        total > 0 ? Math.round((i / total) * 100) : 0,
      );

      const isLastArchive = i === total - 1;
      try {
        await postArchiveExtract({
          item_id: archive.id,
          password: password || undefined,
          target_mode: targetMode,
          recycle_source: recycleSource,
          skip_scan: !isLastArchive,
        });
        succeeded += 1;
      } catch (err) {
        if (/password|密码|encrypted|加密/.test(String(err.message || err))) skippedPwd += 1;
        else failed += 1;
        if (isLastArchive && succeeded > 0) await rescanArtistAfterExtract(artistId);
      }
    }
    if (batchExtractCancelled && succeeded > 0) await rescanArtistAfterExtract(artistId);
  } finally {
    isBatchExtracting = false;
    if (extractBtn) extractBtn.disabled = false;
    if (startedExtraction) {
      const finished = succeeded + skippedPwd + failed;
      const finalStatus = batchExtractCancelled ? 'stopped' : (failed > 0 && succeeded === 0 ? 'error' : 'done');
      reportExtractTask(
        t('批量解压压缩包'),
        finalStatus,
        `${succeeded} / ${total}`,
        finished,
        total,
        total > 0 ? Math.round((finished / total) * 100) : 100,
      );
      if (stopBtn && !state.scanRunning) stopBtn.style.display = 'none';
      hideExtractionProgress();
    }
  }

  if (autoArchive && artistId) scheduleFolderRenamesRefresh(artistId);
  if (isSameArtistContext()) {
    const { applySelectionChange } = await import('./editbar.js');
    if (isSameArtistContext()) applySelectionChange([], { reason: 'batch_extract', schedule: false });
  }
  await refreshCurrentView();

  if (batchExtractCancelled) {
    toast(t('批量解压已停止：已完成 {succeeded} / {total} 个', { succeeded, total }), 'info');
  } else if (failed > 0 && succeeded === 0 && skippedPwd === 0) {
    toast(t('批量解压失败：{failed} 个压缩包解压出错', { failed }), 'error');
  } else if (failed > 0) {
    toast(t('批量解压完成：成功 {succeeded} 个，失败 {failed} 个', { succeeded, failed }), 'warn');
  } else if (skippedPwd > 0) {
    toast(
      recycleSource && succeeded > 0
        ? t('批量解压完成：成功 {succeeded} 个，跳过 {skipped} 个需密码，原文件已移入回收站', { succeeded, skipped: skippedPwd })
        : t('批量解压完成：成功 {succeeded} 个，跳过 {skipped} 个需密码', { succeeded, skipped: skippedPwd }),
      'warn',
    );
  } else {
    toast(
      recycleSource
        ? t('已解压 {count} 个压缩包，原文件已移入回收站', { count: succeeded })
        : t('已解压 {count} 个压缩包', { count: succeeded }),
      'success',
    );
  }
}

registerArchiveModalImpl({
  bindArchiveModal,
  bindBatchArchiveModal,
  openArchiveModal,
  openBatchArchiveModal,
  closeArchiveModal,
  closeBatchArchiveModal,
  isBatchArchiveExtracting,
  stopBatchArchiveExtraction,
  showExtractionProgress,
  hideExtractionProgress,
});
