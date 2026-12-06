// Archive inspection and extraction modal.

import { $, $$, escHtml, formatSize, buttonIcon } from '../utils.js';
import { state } from '../store.js';
import { API, scheduleFolderRenamesRefresh } from '../api.js';
import { toast, logUiAction, collectUiLogContext } from '../logging.js';
import { t } from '../i18n.js';
import { bindModalDialog } from '../overlays.js';
import { refreshCurrentView, applyMode } from '../events.js';

let currentItemId = null;
let currentArchiveData = null;
let currentArchivePassword = '';
let archiveDialogOpener = null;
// Bumped whenever the dialog opens, closes, or re-inspects. The inspect request
// can take a minute (its own timeout is 120s), so a response for archive A that
// lands after the user opened B must be dropped: rendering it wrote A's entries
// and name into B's dialog, and extraction then used B's item id with A's
// listing on screen.
let inspectionToken = 0;
let activeExtractionSeq = 0;
let batchModalToken = 0;

const ARCHIVE_TARGET_MODE_KEY = 'gallery_archive_target_mode';
const BATCH_ARCHIVE_TARGET_MODE_KEY = 'gallery_batch_archive_target_mode';

function readStoredArchiveTargetMode(key, fallback) {
  try {
    const val = typeof localStorage !== 'undefined' && localStorage ? localStorage.getItem(key) : null;
    if (val === 'current_folder' || val === 'new_folder') return val;
  } catch (_) {}
  return fallback;
}

function writeStoredArchiveTargetMode(key, mode) {
  if (mode !== 'current_folder' && mode !== 'new_folder') return;
  try {
    if (typeof localStorage !== 'undefined' && localStorage) {
      localStorage.setItem(key, mode);
    }
  } catch (_) {}
}

function resolveArchiveArtistId(itemId) {
  if (itemId != null && Array.isArray(state.allItems)) {
    const found = state.allItems.find(it => Number(it?.id) === Number(itemId));
    if (found && Number(found.artist_id) > 0) return Number(found.artist_id);
  }
  return state.currentArtist?.id ? Number(state.currentArtist.id) : null;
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
      const res = await API.get(`/api/artists/${encodeURIComponent(artistId)}/archive-passwords`);
      if (typeof isCurrent === 'function' && !isCurrent()) return;
      const rows = Array.isArray(res?.passwords) ? res.passwords : [];
      rows.forEach(r => push(r?.password));
    } catch (_) {
      if (typeof isCurrent === 'function' && !isCurrent()) return;
    }
  }
  if (typeof isCurrent === 'function' && !isCurrent()) return;
  if (!merged.length) {
    containerEl.hidden = true;
    containerEl.replaceChildren();
    return;
  }
  containerEl.hidden = false;
  containerEl.innerHTML = `<span class="archive-saved-pwd-label">${escHtml(t('常用密码'))}</span>` + merged.slice(0, 12).map(pwd => (
    `<button type="button" class="btn btn-ghost btn-sm archive-pwd-chip" data-pick-archive-pwd="${escHtml(pwd)}" data-i18n-skip>${escHtml(pwd)}</button>`
  )).join('');
  containerEl.querySelectorAll('[data-pick-archive-pwd]')?.forEach?.(btn => {
    btn.addEventListener('click', () => {
      const picked = btn.dataset.pickArchivePwd || '';
      if (picked && typeof onPick === 'function') onPick(picked);
    });
  });
}

export function stripArchiveVolumeSuffix(filename) {
  const name = String(filename || '');
  return name.replace(
    /\.(?:part0*\d+\.(?:rar|zip|7z)|tar\.(?:gz|bz2|xz|zst|lz4)\.\d{3,4}|(?:7z|zip|rar|tar|gz|bz2|xz)\.\d{3,4}|tar\.(?:gz|bz2|xz|zst|lz4)|[^/.]+)$/i,
    '',
  );
}

export function isSecondaryArchiveVolume(filename) {
  const name = String(filename || '').split(/[\\/]/).pop().toLowerCase();
  const partMatch = name.match(/\.part0*(\d+)\.(?:rar|zip|7z)$/);
  if (partMatch) {
    return parseInt(partMatch[1], 10) !== 1;
  }
  const splitMatch = name.match(/\.(?:7z|zip|rar|tar|gz|bz2|xz)\.(\d{3,4})$/);
  if (splitMatch) {
    return parseInt(splitMatch[1], 10) !== 1;
  }
  return /\.(?:z\d{2,}|[r-y]\d{2,})$/.test(name);
}

export function bindArchiveModal() {
  bindBatchArchiveModal();
  const dialog = $('#archiveDialog');
  if (!dialog || dialog.dataset.bound) return;
  dialog.dataset.bound = '1';

  const closeBtn = $('#archiveDialogCloseBtn');
  if (closeBtn) {
    closeBtn.addEventListener('click', closeArchiveModal);
  }
  const cancelBtn = $('#archiveCancelBtn');
  if (cancelBtn) {
    cancelBtn.addEventListener('click', closeArchiveModal);
  }

  bindModalDialog(dialog, { onClose: closeArchiveModal });

  // Password retry button
  const retryBtn = $('#archivePasswordRetryBtn');
  if (retryBtn) {
    retryBtn.addEventListener('click', () => {
      const pwd = $('#archivePasswordInput')?.value || '';
      if (currentItemId) loadArchiveInspection(currentItemId, pwd);
    });
  }

  const savePwdBtn = $('#archivePasswordSaveBtn');
  if (savePwdBtn) {
    savePwdBtn.addEventListener('click', async () => {
      const pwd = String($('#archivePasswordInput')?.value || '').trim();
      const activeItemId = currentItemId;
      const activeToken = inspectionToken;
      const artistId = resolveArchiveArtistId(activeItemId);
      if (!pwd) {
        toast(t('请先输入解压密码'), 'warn');
        return;
      }
      if (!artistId) {
        toast(t('未关联画师，无法保存密码'), 'warn');
        return;
      }
      try {
        await API.postJson(`/api/artists/${encodeURIComponent(artistId)}/archive-passwords`, { password: pwd });
        toast(t('已存入画师密码库'), 'success');
        const isCurrent = () => activeToken === inspectionToken && currentItemId === activeItemId;
        if (!isCurrent()) return;
        await renderArchivePasswordSuggestions(
          artistId,
          $('#archiveSavedPasswords'),
          picked => {
            const inp = $('#archivePasswordInput');
            if (inp) inp.value = picked;
            if (currentItemId) loadArchiveInspection(currentItemId, picked);
          },
          currentArchiveData?.candidate_passwords || [],
          isCurrent,
        );
      } catch (err) {
        toast(err?.message || String(err), 'error');
      }
    });
  }

  const pwdInput = $('#archivePasswordInput');
  if (pwdInput) {
    pwdInput.addEventListener('keydown', e => {
      if (e.key === 'Enter') {
        e.preventDefault();
        if (e.isComposing || e.keyCode === 229) return;
        const pwd = pwdInput.value || '';
        if (currentItemId) loadArchiveInspection(currentItemId, pwd);
      }
    });
  }

  // Radio button toggle for custom folder name
  $$('input[name="archiveTargetMode"]').forEach(radio => {
    radio.addEventListener('change', () => {
      writeStoredArchiveTargetMode(ARCHIVE_TARGET_MODE_KEY, radio.value);
      const customInput = $('#archiveCustomFolderName');
      if (customInput) {
        customInput.style.display = radio.value === 'new_folder' ? 'block' : 'none';
        if (radio.value === 'new_folder') {
          customInput.focus?.();
          customInput.select?.();
        }
      }
    });
  });

  // Extract button
  const extractBtn = $('#archiveExtractBtn');
  if (extractBtn) {
    extractBtn.addEventListener('click', executeArchiveExtraction);
  }

  bindArchiveEntriesTree($('#archiveEntriesTree'));

  dialog.addEventListener('keydown', e => {
    const inlinePreview = $('#archiveInlinePreview');
    if (!inlinePreview || inlinePreview.style.display === 'none') return;
    if (e.target && (e.target.tagName === 'INPUT' || e.target.tagName === 'TEXTAREA')) return;
    if (e.key === 'ArrowLeft') {
      const prevBtn = $('#archivePrevPreviewBtn');
      if (prevBtn && !prevBtn.disabled) {
        e.preventDefault();
        prevBtn.click();
      }
    } else if (e.key === 'ArrowRight') {
      const nextBtn = $('#archiveNextPreviewBtn');
      if (nextBtn && !nextBtn.disabled) {
        e.preventDefault();
        nextBtn.click();
      }
    }
  });
}

export function openArchiveModal(itemId, opener = null) {
  const dialog = $('#archiveDialog');
  if (!dialog) return;

  // Ensure listeners are wired even when opened directly before bindArchiveModal runs.
  bindArchiveModal();
  archiveDialogOpener = opener;
  currentItemId = itemId;
  currentArchiveData = null;
  currentArchivePassword = '';

  // Reset inputs
  const pwdInput = $('#archivePasswordInput');
  if (pwdInput) pwdInput.value = '';
  const pwdRow = $('#archivePasswordRow');
  if (pwdRow) pwdRow.style.display = 'none';
  const savedPwdBox = $('#archiveSavedPasswords');
  if (savedPwdBox) {
    savedPwdBox.hidden = true;
    savedPwdBox.replaceChildren();
  }

  const preferredMode = readStoredArchiveTargetMode(ARCHIVE_TARGET_MODE_KEY, 'current_folder');
  const customFolderInput = $('#archiveCustomFolderName');
  if (customFolderInput) {
    customFolderInput.style.display = preferredMode === 'new_folder' ? 'block' : 'none';
    customFolderInput.value = '';
  }

  const preferredRadio = $(`input[name="archiveTargetMode"][value="${preferredMode}"]`);
  const currentFolderRadio = $('input[name="archiveTargetMode"][value="current_folder"]');
  if (preferredRadio) {
    preferredRadio.checked = true;
  } else if (currentFolderRadio) {
    currentFolderRadio.checked = true;
  }

  const recycleCheckbox = $('#archiveRecycleSource');
  if (recycleCheckbox) recycleCheckbox.checked = true;

  // One-shot option: it applies to the next extraction only, so a fresh dialog
  // always starts with it unchecked.
  const autoArchiveInput = $('#archiveAutoArchive');
  if (autoArchiveInput) autoArchiveInput.checked = false;

  const extractBtn = $('#archiveExtractBtn');
  if (extractBtn) {
    extractBtn.disabled = false;
    extractBtn.textContent = '立即解压';
  }

  const statusMsg = $('#archiveStatusMsg');
  if (statusMsg) {
    statusMsg.textContent = '';
    statusMsg.className = 'archive-status-msg';
  }

  const titleEl = $('#archiveDialogTitle');
  if (titleEl) {
    titleEl.removeAttribute?.('data-i18n-skip');
    titleEl.textContent = '压缩包预览与解压';
  }

  const tree = $('#archiveEntriesTree');
  if (tree) tree.innerHTML = '<div class="archive-loading">读取中</div>';

  const summary = $('#archiveInfoSummary');
  if (summary) summary.replaceChildren();

  dialog.showModal();
  loadArchiveInspection(itemId, '');
}

export function closeArchiveModal() {
  const dialog = $('#archiveDialog');
  if (dialog?.open) {
    dialog.close();
  }
  if (archiveDialogOpener && document.contains(archiveDialogOpener)) {
    archiveDialogOpener.focus();
  }
  archiveDialogOpener = null;
  currentItemId = null;
  currentArchiveData = null;
  currentArchivePassword = '';
  // Invalidate an inspect request still in flight: its response must not
  // repopulate a dialog the user has already closed.
  inspectionToken += 1;
}

async function loadArchiveInspection(itemId, password = '') {
  const token = ++inspectionToken;
  const summary = $('#archiveInfoSummary');
  const tree = $('#archiveEntriesTree');
  const pwdRow = $('#archivePasswordRow');
  const statusMsg = $('#archiveStatusMsg');

  if (tree) tree.innerHTML = '<div class="archive-loading">读取中</div>';
  if (statusMsg) statusMsg.textContent = '';

  try {
    const data = await API.postJson('/api/archives/inspect', {
      item_id: itemId,
      password: password || undefined,
    }, {timeoutMs: 120000});

    // A response for another archive, a superseded retry, or a dialog already
    // closed is not about what the user is looking at any more.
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
    const msg = err.message || String(err);
    if (tree) tree.replaceChildren();
    if (statusMsg) {
      statusMsg.textContent = msg;
      statusMsg.className = 'archive-status-msg error';
    }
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
  tree.addEventListener('click', e => {
    const entryEl = resolveEntry(e.target);
    if (!entryEl) return;
    const entryPath = entryEl.dataset.previewEntry;
    if (entryPath) showInlineEntryPreview(entryPath, currentArchivePassword);
  });
  tree.addEventListener('keydown', e => {
    const entryEl = resolveEntry(e.target);
    if (!entryEl) return;
    if (e.key === 'Enter') {
      e.preventDefault();
      const entryPath = entryEl.dataset.previewEntry;
      if (entryPath) showInlineEntryPreview(entryPath, currentArchivePassword);
    } else if (e.key === ' ' || e.code === 'Space') {
      e.preventDefault();
    }
  });
  tree.addEventListener('keyup', e => {
    const entryEl = resolveEntry(e.target);
    if (!entryEl) return;
    if (e.key === ' ' || e.code === 'Space') {
      e.preventDefault();
      const entryPath = entryEl.dataset.previewEntry;
      if (entryPath) showInlineEntryPreview(entryPath, currentArchivePassword);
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

  // Pre-fill folder name if empty
  if (customFolderInput) {
    const stem = stripArchiveVolumeSuffix(data.archive_name || '');
    customFolderInput.placeholder = stem || t('新建文件夹名称');
    if (!customFolderInput.value) {
      customFolderInput.value = stem;
    }
  }

  const savedPwdBox = $('#archiveSavedPasswords');
  const activeItemId = currentItemId;
  const activeToken = inspectionToken;
  const artistId = resolveArchiveArtistId(activeItemId);
  const needsPasswordUi = Boolean(data.header_encrypted || data.is_encrypted || currentPassword);
  if (needsPasswordUi) {
    renderArchivePasswordSuggestions(
      artistId,
      savedPwdBox,
      picked => {
        const inp = $('#archivePasswordInput');
        if (inp) inp.value = picked;
        if (currentItemId) loadArchiveInspection(currentItemId, picked);
      },
      data.candidate_passwords || [],
      () => activeToken === inspectionToken && currentItemId === activeItemId,
    );
  } else if (savedPwdBox) {
    savedPwdBox.hidden = true;
    savedPwdBox.replaceChildren();
  }

  // Handle encryption
  if (data.header_encrypted) {
    if (pwdRow) pwdRow.style.display = 'flex';
    $('#archivePasswordInput')?.focus?.();
    if (summary) {
      summary.innerHTML = `<div class="archive-meta-line"><b data-i18n-skip>${escHtml(data.archive_name)}</b> (${formatSize(data.archive_size)}) \u00b7 <span>${t('压缩包已加密')}</span></div>`;
    }
    if (tree) {
      tree.innerHTML = '<div class="archive-notice">文件名已加密，请输入密码后点击“解锁预览”。</div>';
    }
    return;
  }

  if (needsPasswordUi && pwdRow) {
    pwdRow.style.display = 'flex';
    if (!currentPassword) $('#archivePasswordInput')?.focus?.();
  } else if (pwdRow) {
    pwdRow.style.display = 'none';
  }

  // Summary header
  if (summary) {
    const s = data.stats || {};
    const imgCount = s.images || 0;
    const vidCount = s.videos || 0;
    const details = [];
    if (imgCount > 0) details.push(t('{count} 张图片', {count: imgCount}));
    if (vidCount > 0) details.push(t('{count} 个视频', {count: vidCount}));
    const detailsStr = details.length === 2 ? ` (${t('{a}，{b}', {a: details[0], b: details[1]})})` : (details.length === 1 ? ` (${details[0]})` : '');

    summary.innerHTML = `
      <div class="archive-meta-line">
        <span class="archive-meta-badge" data-i18n-skip>${escHtml(data.archive_name)}</span>
        <span class="archive-meta-sub">${formatSize(data.archive_size)} \u00b7 ${t('共 {total} 个文件', {total: s.total_files || 0})}${detailsStr} \u00b7 ${t('解压后约 {size}', {size: formatSize(s.total_uncompressed_bytes || 0)})}</span>
      </div>
    `;
  }

  // File list
  if (tree) {
    const entries = data.entries || [];
    if (entries.length === 0) {
      tree.innerHTML = '<div class="archive-empty">压缩包内无可见文件</div>';
      return;
    }

    const rows = entries.slice(0, 300).map(entry => {
      const isImg = entry.media_type === 'image';
      const icon = entry.is_dir
        ? '📁'
        : (isImg ? '🖼️' : (entry.media_type === 'video' ? '🎬' : (entry.media_type === 'source' ? '🎨' : (entry.media_type === 'text' ? '📄' : '📦'))));

      const sizeStr = entry.is_dir ? '' : formatSize(entry.size);
      const entryClass = isImg ? 'archive-entry-item clickable' : 'archive-entry-item';
      const previewAttr = isImg ? `data-preview-entry="${escHtml(entry.path)}" role="button" tabindex="0"` : '';

      return `
        <div class="${entryClass}" ${previewAttr} data-i18n-skip title="${escHtml(entry.path)}">
          <span class="archive-entry-icon">${icon}</span>
          <span class="archive-entry-path" data-i18n-skip>${escHtml(entry.path)}</span>
          <span class="archive-entry-size">${sizeStr}</span>
        </div>
      `;
    }).join('');

    const moreNotice = entries.length > 300
      ? `<div class="archive-more-notice">${t('仅展示前 300 项，其余 {count} 项在解压后可见', {count: entries.length - 300})}</div>`
      : '';

    tree.innerHTML = `<div class="archive-list-container">${rows}</div>${moreNotice}<div id="archiveInlinePreview" class="archive-inline-preview" style="display:none"></div>`;
    bindArchiveEntriesTree(tree);
  }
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
    ? `<button class="btn btn-ghost btn-sm" type="button" id="archivePrevPreviewBtn" ${hasPrev ? '' : 'disabled'}>${t('上一张')}</button>
       <button class="btn btn-ghost btn-sm" type="button" id="archiveNextPreviewBtn" ${hasNext ? '' : 'disabled'}>${t('下一张')}</button>`
    : '';

  const url = `/api/archives/entry?item_id=${currentItemId}&entry=${encodeURIComponent(entryPath)}${password ? `&password=${encodeURIComponent(password)}` : ''}`;
  container.style.display = 'block';
  container.innerHTML = `
    <div class="archive-preview-card">
      <div class="archive-preview-header">
        <span data-i18n-skip>${escHtml(entryPath.split('/').pop() || entryPath)}${previewableEls.length > 1 ? ` (${currentIdx + 1} / ${previewableEls.length})` : ''}</span>
        <div class="archive-preview-actions">
          ${navBtns}
          <button class="btn btn-ghost btn-sm" type="button" id="archiveClosePreviewBtn">收起预览</button>
        </div>
      </div>
      <div class="archive-preview-img-wrap">
        <img id="archiveInlinePreviewImg" src="${url}" alt="" decoding="async" fetchpriority="high">
      </div>
    </div>
  `;

  const previewImg = $('#archiveInlinePreviewImg');
  if (previewImg) {
    previewImg.addEventListener('error', () => {
      const wrap = previewImg.closest('.archive-preview-img-wrap');
      if (wrap) wrap.innerHTML = `<div class="archive-notice">${t('预览加载失败（可能受密码保护或超出单文件预览大小限制）')}</div>`;
    });
  }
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
  container.scrollIntoView?.({behavior: 'smooth', block: 'nearest'});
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
  if (titleEl) titleEl.textContent = t('正在解压');
  const pct = total > 0 ? Math.round((current / total) * 100) : (info.indeterminate ? 100 : 0);
  const clampedPct = Math.min(Math.max(pct, 0), 100);
  const fillEl = $('#progressFill');
  if (fillEl) {
    fillEl.style.transform = `scaleX(${(clampedPct / 100).toFixed(4)})`;
  }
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
  if (!panel) return;
  if (panel._hideProgressTimer) return;
  panel.classList.add('hiding');
  const reducedMotion = typeof window !== 'undefined' && typeof window.matchMedia === 'function'
    && window.matchMedia('(prefers-reduced-motion: reduce)').matches;
  panel._hideProgressTimer = setTimeout(() => {
    panel._hideProgressTimer = null;
    panel.classList.remove('visible', 'hiding');
  }, reducedMotion ? 0 : 150);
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
  const pwdInput = $('#archivePasswordInput');
  const targetModeRadio = $('input[name="archiveTargetMode"]:checked');
  const customFolderInput = $('#archiveCustomFolderName');
  const recycleCheckbox = $('#archiveRecycleSource');
  const autoArchiveInput = $('#archiveAutoArchive');

  const password = pwdInput ? pwdInput.value : '';
  const targetMode = targetModeRadio ? targetModeRadio.value : 'current_folder';
  const customFolderName = targetMode === 'new_folder' && customFolderInput ? customFolderInput.value.trim() : null;
  const recycleSource = recycleCheckbox ? recycleCheckbox.checked : true;
  const autoArchive = Boolean(autoArchiveInput && autoArchiveInput.checked);
  // Capture the owning artist now: the view refresh below can swap or clear
  // state.currentArtist, and the plan refresh must still hit the right artist.
  const archiveArtistId = state.currentArtist?.id || null;

  if (extractBtn) {
    extractBtn.disabled = true;
    extractBtn.textContent = '解压中';
  }
  if (statusMsg) {
    statusMsg.textContent = '正在解压整理文件';
    statusMsg.className = 'archive-status-msg';
  }
  showExtractionProgress({
    current: 1,
    total: 1,
    currentFile: currentArchiveData?.archive_name || '',
    indeterminate: true,
  });

  try {
    const res = await API.postJson('/api/archives/extract', {
      item_id: itemId,
      password: password || undefined,
      target_mode: targetMode,
      custom_folder_name: customFolderName || undefined,
      recycle_source: recycleSource,
    }, {timeoutMs: 600000});

    toast(res.recycled_source
      ? t('已解压 {count} 项文件，原压缩包已移入回收站', {count: res.extracted_count || 0})
      : t('已解压 {count} 项文件', {count: res.extracted_count || 0}));
    if (res.recycled_source && itemId != null) {
      state.selectedIds.delete(Number(itemId));
      const { updateEditBar } = await import('./editbar.js');
      updateEditBar();
    }
    if (isSameModalSession()) {
      closeArchiveModal();
      closedOwnModal = true;
    }

    // Schedule before the view refresh: the scheduler debounces it anyway and
    // a failing refresh must not drop the plan update.
    if (autoArchive && archiveArtistId) {
      scheduleFolderRenamesRefresh(archiveArtistId);
    }

    // Trigger instant refresh of current view so newly extracted files appear
    await refreshCurrentView();
  } catch (err) {
    const msg = err.message || String(err);
    if (isSameModalSession() && statusMsg) {
      statusMsg.textContent = t('解压失败：{msg}', {msg});
      statusMsg.className = 'archive-status-msg error';
    } else {
      toast(t('解压失败：{msg}', {msg}), 'error');
    }
  } finally {
    if (extractSeq === activeExtractionSeq) {
      hideExtractionProgress();
    }
    if (isSameModalSession() || (closedOwnModal && currentItemId === null)) {
      // The plan-generation checkbox is a one-shot option for this extraction,
      // success or failure alike.
      if (autoArchiveInput) autoArchiveInput.checked = false;
      if (extractBtn) {
        extractBtn.disabled = false;
        extractBtn.textContent = '立即解压';
      }
    }
  }
}


let batchArchiveOptions = null;
let isBatchExtracting = false;
let batchExtractCancelled = false;
let lastBatchArchivePassword = '';

export function isBatchArchiveExtracting() {
  return isBatchExtracting;
}

export function stopBatchArchiveExtraction() {
  if (!isBatchExtracting) return false;
  batchExtractCancelled = true;
  return true;
}

export function isBatchExtractableArchiveItem(item) {
  if (!item || !(item.media_type === 'archive' || item.is_archive)) return false;
  if (isSecondaryArchiveVolume(item.file_name || item.file_path || '')) return false;
  if (typeof item.extractable_archive === 'boolean') return item.extractable_archive;
  return true;
}

function updateBatchArchiveSummaryCount() {
  const dialog = $('#batchArchiveDialog');
  const summary = $('#batchArchiveInfoSummary');
  if (!dialog || !summary) return;
  const selectedArchives = Array.isArray(batchArchiveOptions?.selectedArchives)
    ? batchArchiveOptions.selectedArchives.filter(isBatchExtractableArchiveItem)
    : [];
  const totalArtistArchives = Number(state.stats?.extractable_archives ?? state.stats?.archives ?? 0);
  const scopeRadio = dialog.querySelector('input[name="batchArchiveScope"]:checked');
  const scope = scopeRadio ? scopeRadio.value : 'selected';
  const count = scope === 'all_artist' ? totalArtistArchives : selectedArchives.length;
  summary.innerHTML = `<div class="archive-meta-line"><b>${t('批量解压压缩包')}</b> \u00b7 <span>${t('已准备解压 {count} 个压缩包', {count})}</span></div>`;
}

export function bindBatchArchiveModal() {
  const dialog = $('#batchArchiveDialog');
  if (!dialog || dialog.dataset.bound) return;
  dialog.dataset.bound = '1';

  const closeBtn = $('#batchArchiveDialogCloseBtn');
  if (closeBtn) closeBtn.addEventListener('click', closeBatchArchiveModal);
  const cancelBtn = $('#batchArchiveCancelBtn');
  if (cancelBtn) cancelBtn.addEventListener('click', closeBatchArchiveModal);

  bindModalDialog(dialog, { onClose: closeBatchArchiveModal });

  dialog.querySelectorAll('input[name="batchArchiveScope"]').forEach(radio => {
    radio.addEventListener('change', updateBatchArchiveSummaryCount);
  });
  dialog.querySelectorAll('input[name="batchArchiveTargetMode"]').forEach(radio => {
    radio.addEventListener('change', () => {
      writeStoredArchiveTargetMode(BATCH_ARCHIVE_TARGET_MODE_KEY, radio.value);
    });
  });

  const extractBtn = $('#batchArchiveExtractBtn');
  if (extractBtn) extractBtn.addEventListener('click', executeBatchArchiveExtraction);
}

export function openBatchArchiveModal(options = {}) {
  const dialog = $('#batchArchiveDialog');
  if (!dialog) return;

  bindBatchArchiveModal();
  batchArchiveOptions = options;
  const selectedArchives = Array.isArray(options.selectedArchives)
    ? options.selectedArchives.filter(isBatchExtractableArchiveItem)
    : [];
  const artistId = options.artistId || (state.currentArtist ? state.currentArtist.id : null);
  const totalArtistArchives = Number(state.stats?.extractable_archives ?? state.stats?.archives ?? 0);

  const scopeWrap = $('#batchArchiveScopeToggleWrap');
  const selectedRadio = scopeWrap ? scopeWrap.querySelector('input[value="selected"]') : null;
  const artistRadio = scopeWrap ? scopeWrap.querySelector('input[value="all_artist"]') : null;
  const selectedLabel = $('#batchArchiveScopeSelectedLabel');
  const artistLabel = $('#batchArchiveScopeArtistLabel');

  if (selectedRadio) selectedRadio.disabled = selectedArchives.length === 0;

  if (selectedArchives.length > 0 && artistId && totalArtistArchives > selectedArchives.length) {
    if (scopeWrap) scopeWrap.style.display = 'flex';
    if (selectedRadio) selectedRadio.checked = true;
    if (selectedLabel) selectedLabel.textContent = t('解压选中的压缩包 ({count})', {count: selectedArchives.length});
    if (artistLabel) artistLabel.textContent = t('解压当前画师全部压缩包 ({count})', {count: totalArtistArchives});
  } else if (selectedArchives.length === 0 && artistId && totalArtistArchives > 0) {
    if (scopeWrap) scopeWrap.style.display = 'flex';
    if (artistRadio) artistRadio.checked = true;
    if (selectedLabel) selectedLabel.textContent = t('解压选中的压缩包 (0)');
    if (artistLabel) artistLabel.textContent = t('解压当前画师全部压缩包 ({count})', {count: totalArtistArchives});
  } else {
    if (scopeWrap) scopeWrap.style.display = 'none';
    if (selectedRadio) selectedRadio.checked = true;
  }

  updateBatchArchiveSummaryCount();

  const pwdInput = $('#batchArchivePasswordInput');
  if (pwdInput) pwdInput.value = lastBatchArchivePassword || '';
  batchModalToken += 1;
  const activeBatchToken = batchModalToken;
  renderArchivePasswordSuggestions(
    artistId,
    $('#batchArchiveSavedPasswords'),
    picked => {
      const inp = $('#batchArchivePasswordInput');
      if (inp) inp.value = picked;
    },
    [],
    () => activeBatchToken === batchModalToken,
  );

  const preferredBatchMode = readStoredArchiveTargetMode(BATCH_ARCHIVE_TARGET_MODE_KEY, 'new_folder');
  const targetRadio = dialog.querySelector(`input[name="batchArchiveTargetMode"][value="${preferredBatchMode}"]`)
    || dialog.querySelector('input[name="batchArchiveTargetMode"][value="new_folder"]');
  if (targetRadio) targetRadio.checked = true;

  const recycleCheckbox = $('#batchArchiveRecycleSource');
  if (recycleCheckbox) recycleCheckbox.checked = true;

  const autoArchiveCheckbox = $('#batchArchiveAutoArchive');
  if (autoArchiveCheckbox) autoArchiveCheckbox.checked = false;

  const statusMsg = $('#batchArchiveStatusMsg');
  if (statusMsg) {
    statusMsg.textContent = '';
    statusMsg.className = 'archive-status-msg';
  }

  dialog.showModal();
}

export function closeBatchArchiveModal() {
  const dialog = $('#batchArchiveDialog');
  if (dialog?.open) dialog.close();
  batchModalToken += 1;
}

export async function executeBatchArchiveExtraction() {
  if (isBatchExtracting) return;
  const dialog = $('#batchArchiveDialog');
  const statusMsg = $('#batchArchiveStatusMsg');
  const extractBtn = $('#batchArchiveExtractBtn');

  const pwdInput = $('#batchArchivePasswordInput');
  const targetModeRadio = dialog ? dialog.querySelector('input[name="batchArchiveTargetMode"]:checked') : null;
  const scopeRadio = dialog ? dialog.querySelector('input[name="batchArchiveScope"]:checked') : null;
  const recycleCheckbox = $('#batchArchiveRecycleSource');
  const autoArchiveInput = $('#batchArchiveAutoArchive');

  const password = pwdInput ? pwdInput.value.trim() : '';
  lastBatchArchivePassword = password;
  const targetMode = targetModeRadio ? targetModeRadio.value : 'new_folder';
  const scope = scopeRadio ? scopeRadio.value : 'selected';
  const recycleSource = recycleCheckbox ? recycleCheckbox.checked : true;
  const autoArchive = Boolean(autoArchiveInput && autoArchiveInput.checked);

  const artistId = batchArchiveOptions?.artistId || (state.currentArtist ? state.currentArtist.id : null);
  const artistLoadSeqAtStart = Number(state.artistLoadSeq || 0);
  const isSameArtistContext = () =>
    (state.currentArtist ? Number(state.currentArtist.id) : null) === (artistId != null ? Number(artistId) : null)
    && Number(state.artistLoadSeq || 0) === artistLoadSeqAtStart;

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
      if (statusMsg) {
        statusMsg.textContent = t('正在准备批量解压');
        statusMsg.className = 'archive-status-msg';
      }
      try {
        const pageSize = 500;
        let offset = 0;
        const allItems = [];
        while (true) {
          const res = await API.get(
            `/api/items?artist_id=${artistId}&archive_only=true&limit=${pageSize}&offset=${offset}`,
          );
          const batch = Array.isArray(res?.items) ? res.items : [];
          allItems.push(
            ...batch.filter(item => item && (item.media_type === 'archive' || item.is_archive)),
          );
          if (batch.length < pageSize) break;
          offset += batch.length;
        }
        targetArchives = allItems.filter(isBatchExtractableArchiveItem);
      } catch (e) {
        toast('获取画师压缩包列表失败：' + (e.message || e), 'error');
        return;
      }
    } else {
      targetArchives = (
        Array.isArray(batchArchiveOptions?.selectedArchives)
          ? batchArchiveOptions.selectedArchives
          : []
      ).filter(isBatchExtractableArchiveItem);
    }

    if (targetArchives.length === 0) {
      toast(t('没有需要解压的压缩包'), 'warn');
      closeBatchArchiveModal();
      return;
    }

    closeBatchArchiveModal();
    startedExtraction = true;
    total = targetArchives.length;

    if (total > 1 && stopBtn) stopBtn.style.display = '';

    showExtractionProgress({
      current: 0,
      total,
      currentFile: targetArchives[0]?.file_name || targetArchives[0]?.file_path || '',
    });

    for (let i = 0; i < total; i++) {
      if (batchExtractCancelled) break;
      const archive = targetArchives[i];
      const fileName = archive.file_name || archive.file_path || `archive-${archive.id}`;
      showExtractionProgress({
        current: i + 1,
        total,
        currentFile: fileName,
      });

      const isLastArchive = i === total - 1;
      try {
        await API.postJson('/api/archives/extract', {
          item_id: archive.id,
          password: password || undefined,
          target_mode: targetMode,
          recycle_source: recycleSource,
          skip_scan: !isLastArchive,
        }, {timeoutMs: 600000});
        succeeded += 1;
      } catch (err) {
        const msg = String(err.message || err);
        if (msg.includes('password') || msg.includes('密码') || msg.includes('encrypted') || msg.includes('加密')) {
          skippedPwd += 1;
        } else {
          failed += 1;
        }
        if (isLastArchive && succeeded > 0 && artistId) {
          await API.post(`/api/scan/folder?artist_id=${encodeURIComponent(artistId)}`).catch(() => {});
        }
      }
    }
    if (batchExtractCancelled && succeeded > 0 && artistId) {
      await API.post(`/api/scan/folder?artist_id=${encodeURIComponent(artistId)}`).catch(() => {});
    }
  } finally {
    isBatchExtracting = false;
    if (extractBtn) extractBtn.disabled = false;
    if (startedExtraction) {
      if (stopBtn && !state.scanRunning) stopBtn.style.display = 'none';
      hideExtractionProgress();
    }
  }

  if (autoArchive && artistId) {
    scheduleFolderRenamesRefresh(artistId);
  }

  // Only clear selections when the user is still viewing the same artist;
  // switching artists mid-batch must not wipe the new artist's selection.
  if (isSameArtistContext()) {
    const { applySelectionChange } = await import('./editbar.js');
    if (isSameArtistContext()) {
      applySelectionChange([], {reason: 'batch_extract', schedule: false});
    }
  }
  await refreshCurrentView();

  if (batchExtractCancelled) {
    toast(t('批量解压已停止：已完成 {succeeded} / {total} 个', {succeeded, total}), 'info');
  } else if (failed > 0 && succeeded === 0 && skippedPwd === 0) {
    toast(t('批量解压失败：{failed} 个压缩包解压出错', {failed}), 'error');
  } else if (failed > 0) {
    toast(t('批量解压完成：成功 {succeeded} 个，失败 {failed} 个', {succeeded, failed}), 'warn');
  } else if (skippedPwd > 0) {
    toast(recycleSource && succeeded > 0
      ? t('批量解压完成：成功 {succeeded} 个，跳过 {skipped} 个需密码，原文件已移入回收站', {succeeded, skipped: skippedPwd})
      : t('批量解压完成：成功 {succeeded} 个，跳过 {skipped} 个需密码', {succeeded, skipped: skippedPwd}), 'warn');
  } else {
    toast(recycleSource
      ? t('已解压 {count} 个压缩包，原文件已移入回收站', {count: succeeded})
      : t('已解压 {count} 个压缩包', {count: succeeded}), 'success');
  }
}
