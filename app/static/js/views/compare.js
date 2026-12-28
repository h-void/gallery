// A/B side-by-side, split-curtain, and blink-diff compare workbench (lazy-loaded).

import { API } from '../api.js';
import { state } from '../store.js';
import {
  escHtml, formatSize, fileExtensionLabel, buttonIcon, joinUiMeta,
} from '../utils.js';
import { toast } from '../logging.js';
import { t } from '../i18n.js';
import { createDialogShell, openModalDialog, closeModalDialog } from '../overlays.js';
import { toggleItemFavorite, fileVersionParam } from './grid.js';
import { deleteMediaItem } from './lightbox_lazy.js';

export const COMPARE_MODES = ['side-by-side', 'split', 'blink'];
const COMPARE_MAX_ITEMS = 4;
const COMPARE_ZOOM_MIN = 0.5;
const COMPARE_ZOOM_MAX = 8;
const COMPARE_ZOOM_STEP = 0.25;
const COMPARE_AUTO_BLINK_MS = 650;
const SLOT_LABELS = ['A', 'B', 'C', 'D'];

let compareDialogEl = null;
let activeCompareState = null;
let activeOnItemMutated = null;
let autoBlinkTimer = 0;

export function normalizeCompareItems(items) {
  if (!Array.isArray(items)) return [];
  const seen = new Set();
  const out = [];
  for (const item of items) {
    if (!item || typeof item !== 'object') continue;
    const key = item.id != null ? String(item.id) : String(item.file_path || '');
    if (!key || seen.has(key)) continue;
    seen.add(key);
    out.push(item);
    if (out.length >= COMPARE_MAX_ITEMS) break;
  }
  return out;
}

export function resolveCompareMode(requestedMode, itemCount) {
  const mode = COMPARE_MODES.includes(requestedMode) ? requestedMode : 'side-by-side';
  return ((mode === 'split' || mode === 'blink') && Number(itemCount) !== 2)
    ? 'side-by-side'
    : mode;
}

export function clampCompareZoom(value) {
  const num = Number(value);
  return Number.isFinite(num)
    ? Math.max(COMPARE_ZOOM_MIN, Math.min(COMPARE_ZOOM_MAX, Number(num.toFixed(2))))
    : 1;
}

export function clampCompareSplitPercent(value) {
  const num = Number(value);
  return Number.isFinite(num)
    ? Math.max(2, Math.min(98, Number(num.toFixed(2))))
    : 50;
}

export function computeCompareDiffHighlights(items) {
  const rows = (Array.isArray(items) ? items : []).map(item => {
    const w = Number(item?.width || 0);
    const h = Number(item?.height || 0);
    const pixels = w > 0 && h > 0 ? w * h : 0;
    const size = Number(item?.file_size || 0);
    const ext = fileExtensionLabel(item?.file_name || item?.file_path || '', '');
    return { w, h, pixels, size, ext };
  });

  const knownPixels = rows.filter(r => r.pixels > 0).map(r => r.pixels);
  const knownSizes = rows.filter(r => r.size > 0).map(r => r.size);
  const hasResDiff = new Set(rows.filter(r => r.pixels > 0).map(r => `${r.w}x${r.h}`)).size > 1;
  const hasSizeDiff = new Set(knownSizes).size > 1;
  const hasFormatDiff = new Set(rows.map(r => r.ext).filter(Boolean)).size > 1;
  const maxPixels = knownPixels.length ? Math.max(...knownPixels) : 0;
  const maxSize = knownSizes.length ? Math.max(...knownSizes) : 0;
  const minSize = knownSizes.length ? Math.min(...knownSizes) : 0;

  return {
    hasResDiff,
    hasSizeDiff,
    hasFormatDiff,
    maxPixels,
    maxSize,
    minSize,
    perItem: rows.map(r => ({
      width: r.w,
      height: r.h,
      pixels: r.pixels,
      size: r.size,
      ext: r.ext,
      resDiff: hasResDiff && r.pixels > 0,
      bestRes: hasResDiff && maxPixels > 0 && r.pixels === maxPixels,
      sizeDiff: hasSizeDiff && r.size > 0,
      smallestSize: hasSizeDiff && minSize > 0 && r.size === minSize,
      largestSize: hasSizeDiff && maxSize > 0 && r.size === maxSize,
      formatDiff: hasFormatDiff && Boolean(r.ext),
    })),
  };
}

export function createCompareState(items) {
  return {
    items: normalizeCompareItems(items),
    mode: 'side-by-side',
    zoom: 1,
    panX: 0,
    panY: 0,
    splitPercent: 50,
    blinkIndex: 0,
    autoBlink: false,
  };
}

export function stepCompareBlink(cmpState) {
  if (!cmpState || !Array.isArray(cmpState.items) || cmpState.items.length !== 2) return 0;
  cmpState.blinkIndex = cmpState.blinkIndex === 0 ? 1 : 0;
  return cmpState.blinkIndex;
}

function stopCompareAutoBlink() {
  if (autoBlinkTimer) {
    clearInterval(autoBlinkTimer);
    autoBlinkTimer = 0;
  }
  if (activeCompareState) activeCompareState.autoBlink = false;
}

function manualStepBlink() {
  if (!activeCompareState) return;
  stopCompareAutoBlink();
  stepCompareBlink(activeCompareState);
  syncCompareBlinkVisual();
  syncCompareHeader();
}

function startCompareAutoBlink() {
  stopCompareAutoBlink();
  if (!activeCompareState || activeCompareState.mode !== 'blink' || activeCompareState.items.length !== 2) return;
  activeCompareState.autoBlink = true;
  autoBlinkTimer = setInterval(() => {
    const valid = activeCompareState && activeCompareState.mode === 'blink'
      && activeCompareState.items.length === 2 && compareDialogEl?.open;
    if (!valid) {
      stopCompareAutoBlink();
      return;
    }
    stepCompareBlink(activeCompareState);
    syncCompareBlinkVisual();
  }, COMPARE_AUTO_BLINK_MS);
  syncCompareHeader();
}

function itemMediaSrc(item) {
  const mediaType = item?.media_type || (item?.is_archive ? 'archive' : 'image');
  if (mediaType === 'video') return { kind: 'video', url: API.streamUrl(item.file_path) };
  if (mediaType === 'source') {
    if (/\.(psd|psb|clip)$/i.test(item.file_name || item.file_path || '')) {
      return { kind: 'image', url: API.previewUrl(item.file_path, fileVersionParam(item), 2048) };
    }
    return { kind: 'fallback', url: '' };
  }
  if (mediaType === 'image') {
    return { kind: 'image', url: API.fileUrl(item.file_path, fileVersionParam(item)) };
  }
  return { kind: 'fallback', url: '' };
}

function renderMediaElHtml(item, slotIdx, extraClass = '') {
  const { kind, url } = itemMediaSrc(item);
  const ext = fileExtensionLabel(item.file_name || item.file_path || '', 'FILE');
  const cls = extraClass ? ` ${extraClass}` : '';
  if (kind === 'image') {
    return `<img class="cmp-img${cls}" data-compare-slot="${slotIdx}" src="${escHtml(url)}"`
      + ` alt="${escHtml(item.file_name || '')}" draggable="false" decoding="async">`;
  }
  if (kind === 'video') {
    return `<video class="cmp-vid${cls}" data-compare-slot="${slotIdx}" src="${escHtml(url)}"`
      + ` controls muted playsinline preload="metadata"></video>`;
  }
  return `
    <div class="cmp-fb${cls}" data-compare-slot="${slotIdx}">
      <div class="cmp-fb-ext" data-i18n-skip>${escHtml(ext)}</div>
      <div class="cmp-fb-name" data-i18n-skip>${escHtml(item.file_name || '')}</div>
    </div>
  `;
}

function renderItemSpecsHtml(item, diffInfo, slotIdx) {
  const slot = SLOT_LABELS[slotIdx] || String(slotIdx + 1);
  const resText = diffInfo.width > 0 && diffInfo.height > 0
    ? `${diffInfo.width} × ${diffInfo.height}`
    : t('尺寸未知');
  const sizeText = diffInfo.size > 0 ? formatSize(diffInfo.size) : '--';
  const extText = diffInfo.ext || '--';
  const fav = Boolean(item.favorite);
  const readOnlyAttr = state.readOnlyMode ? ' disabled' : '';
  const favTitle = fav ? t('取消收藏') : t('收藏');

  return `
    <div class="cmp-meta" data-compare-meta-slot="${slotIdx}">
      <div class="cmp-meta-top">
        <span class="cmp-slot" data-i18n-skip>${slot}</span>
        <span class="cmp-fname" data-i18n-skip title="${escHtml(item.file_name || '')}">${escHtml(item.file_name || '')}</span>
      </div>
      <div class="cmp-specs">
        <span class="cmp-pill${diffInfo.resDiff ? ' is-diff' : ''}${diffInfo.bestRes ? ' is-best' : ''}" data-i18n-skip>
          ${escHtml(resText)}${diffInfo.bestRes ? ` \u00b7 ${escHtml(t('更高清'))}` : ''}
        </span>
        <span class="cmp-pill${diffInfo.sizeDiff ? ' is-diff' : ''}${diffInfo.smallestSize ? ' is-best' : ''}" data-i18n-skip>
          ${escHtml(sizeText)}${diffInfo.smallestSize ? ` \u00b7 ${escHtml(t('更小'))}` : ''}
        </span>
        <span class="cmp-pill${diffInfo.formatDiff ? ' is-diff' : ''}" data-i18n-skip>${escHtml(extText)}</span>
      </div>
      <div class="cmp-acts">
        <button type="button" class="btn btn-ghost btn-sm cmp-fav${fav ? ' active' : ''}" data-compare-fav="${slotIdx}" aria-pressed="${fav ? 'true' : 'false'}"${readOnlyAttr}>
          ${buttonIcon(fav ? 'starFilled' : 'star')}
          <span>${escHtml(favTitle)}</span>
        </button>
        <button type="button" class="btn btn-ghost btn-sm cmp-del" data-compare-del="${slotIdx}"${readOnlyAttr}>
          ${buttonIcon('trash')}
          <span>${escHtml(t('移入回收站'))}</span>
        </button>
      </div>
    </div>
  `;
}

function applyCompareTransform() {
  if (!compareDialogEl || !activeCompareState) return;
  const { zoom, panX, panY } = activeCompareState;
  const transform = `translate(${panX}px, ${panY}px) scale(${zoom})`;
  const cursor = zoom > 1 ? 'grab' : 'default';
  compareDialogEl.querySelectorAll('.cmp-img').forEach(img => {
    img.style.transform = transform;
    img.style.cursor = cursor;
  });
  const resetBtn = compareDialogEl.querySelector('[data-compare-action="zoom-reset"]');
  if (resetBtn) resetBtn.textContent = `${Math.round(zoom * 100)}%`;
}

function syncCompareSplitVisual() {
  if (!compareDialogEl || !activeCompareState) return;
  const pct = activeCompareState.splitPercent;
  const overlay = compareDialogEl.querySelector('.cmp-split-ov');
  const handle = compareDialogEl.querySelector('.cmp-handle');
  if (overlay) overlay.style.clipPath = `inset(0 0 0 ${pct}%)`;
  if (handle) {
    handle.style.left = `${pct}%`;
    handle.setAttribute('aria-valuenow', String(Math.round(pct)));
  }
}

function syncCompareBlinkVisual() {
  if (!compareDialogEl || !activeCompareState) return;
  const activeIdx = activeCompareState.blinkIndex;
  compareDialogEl.querySelectorAll('.cmp-blink-ly').forEach(layer => {
    layer.classList.toggle('is-active', Number(layer.dataset.blinkIdx) === activeIdx);
  });
  const badge = compareDialogEl.querySelector('[data-compare-blink-badge]');
  const activeItem = activeCompareState.items[activeIdx];
  if (badge && activeItem) {
    badge.textContent = joinUiMeta([SLOT_LABELS[activeIdx] || String(activeIdx + 1), activeItem.file_name || '']);
  }
}

function syncCompareHeader() {
  if (!compareDialogEl || !activeCompareState) return;
  const { mode, items, zoom, autoBlink } = activeCompareState;
  const canDual = items.length === 2;
  compareDialogEl.querySelectorAll('[data-compare-mode]').forEach(btn => {
    const targetMode = btn.dataset.compareMode;
    const active = targetMode === mode;
    btn.classList.toggle('active', active);
    btn.setAttribute('aria-pressed', String(active));
    btn.disabled = (targetMode === 'split' || targetMode === 'blink') && !canDual;
  });
  const blinkControls = compareDialogEl.querySelector('[data-compare-blink-controls]');
  if (blinkControls) blinkControls.hidden = mode !== 'blink';
  const autoBlinkBtn = compareDialogEl.querySelector('[data-compare-action="blink-auto"]');
  if (autoBlinkBtn) {
    autoBlinkBtn.classList.toggle('active', Boolean(autoBlink));
    autoBlinkBtn.setAttribute('aria-pressed', String(Boolean(autoBlink)));
    autoBlinkBtn.textContent = autoBlink ? t('停止闪烁') : t('自动闪烁');
  }
  const resetBtn = compareDialogEl.querySelector('[data-compare-action="zoom-reset"]');
  if (resetBtn) resetBtn.textContent = `${Math.round(zoom * 100)}%`;
  const countBadge = compareDialogEl.querySelector('[data-compare-count]');
  if (countBadge) countBadge.textContent = t('{count} 项', { count: items.length });
}

function renderCompareWorkbench() {
  if (!compareDialogEl || !activeCompareState) return;
  const { items, mode, splitPercent, blinkIndex } = activeCompareState;
  const diff = computeCompareDiffHighlights(items);
  const canDual = items.length === 2;
  const dualSpecs = canDual
    ? `<div class="cmp-dual">${renderItemSpecsHtml(items[0], diff.perItem[0], 0)}`
      + `${renderItemSpecsHtml(items[1], diff.perItem[1], 1)}</div>`
    : '';

  let stageHtml = '';
  if (mode === 'side-by-side') {
    const panes = items.map((item, idx) => `
      <div class="cmp-pane" data-compare-pane="${idx}">
        <div class="cmp-vp" data-compare-pan-surface>
          <span class="cmp-tag" data-i18n-skip>${SLOT_LABELS[idx] || idx + 1}</span>
          ${renderMediaElHtml(item, idx)}
        </div>
        ${renderItemSpecsHtml(item, diff.perItem[idx], idx)}
      </div>
    `).join('');
    stageHtml = `<div class="cmp-grid" data-count="${items.length}">${panes}</div>`;
  } else if (mode === 'split' && canDual) {
    stageHtml = `
      <div class="cmp-split" data-compare-pan-surface>
        <div class="cmp-split-ly">${renderMediaElHtml(items[0], 0)}</div>
        <div class="cmp-split-ly cmp-split-ov" style="clip-path:inset(0 0 0 ${splitPercent}%)">
          ${renderMediaElHtml(items[1], 1)}
        </div>
        <span class="cmp-tag" data-i18n-skip>A \u00b7 ${escHtml(items[0].file_name || '')}</span>
        <span class="cmp-tag is-right" data-i18n-skip>B \u00b7 ${escHtml(items[1].file_name || '')}</span>
        <div class="cmp-handle" role="slider" tabindex="0" aria-label="${escHtml(t('拖动对比分割线'))}" aria-valuemin="2" aria-valuemax="98" aria-valuenow="${Math.round(splitPercent)}" style="left:${splitPercent}%">
          <span class="cmp-knob" aria-hidden="true">⇄</span>
        </div>
      </div>
      ${dualSpecs}`;
  } else if (mode === 'blink' && canDual) {
    stageHtml = `
      <div class="cmp-blink" data-compare-pan-surface>
        <div class="cmp-blink-ly${blinkIndex === 0 ? ' is-active' : ''}" data-blink-idx="0">
          ${renderMediaElHtml(items[0], 0)}
        </div>
        <div class="cmp-blink-ly${blinkIndex === 1 ? ' is-active' : ''}" data-blink-idx="1">
          ${renderMediaElHtml(items[1], 1)}
        </div>
        <span class="cmp-tag" data-compare-blink-badge data-i18n-skip>
          ${SLOT_LABELS[blinkIndex]} \u00b7 ${escHtml(items[blinkIndex]?.file_name || '')}
        </span>
      </div>
      ${dualSpecs}`;
  }

  const body = compareDialogEl.querySelector('#compareDialogBody');
  if (body) {
    body.innerHTML = stageHtml;
    bindCompareStageInteractions(body);
  }
  syncCompareHeader();
  applyCompareTransform();
}

function bindCompareStageInteractions(body) {
  if (!body || !activeCompareState) return;

  body.querySelectorAll('.cmp-img').forEach(img => {
    img.addEventListener('load', () => {
      if (!activeCompareState) return;
      const item = activeCompareState.items[Number(img.dataset.compareSlot)];
      if (item && img.naturalWidth > 0 && img.naturalHeight > 0 && (!item.width || !item.height)) {
        item.width = item.width || img.naturalWidth;
        item.height = item.height || img.naturalHeight;
        refreshCompareDiffFooters();
      }
    });
  });

  body.querySelectorAll('[data-compare-pan-surface]').forEach(surface => {
    surface.addEventListener('wheel', e => {
      if (!activeCompareState) return;
      e.preventDefault();
      e.stopPropagation();
      setCompareZoom(activeCompareState.zoom + (e.deltaY < 0 ? 1 : -1) * COMPARE_ZOOM_STEP);
    }, { passive: false });

    let panPointerId = null;
    let startX = 0;
    let startY = 0;
    let basePanX = 0;
    let basePanY = 0;
    let moved = false;

    surface.addEventListener('pointerdown', e => {
      if (!activeCompareState) return;
      if (e.target instanceof Element && e.target.closest('.cmp-handle, video, button')) return;
      if (e.pointerType === 'mouse' && e.button !== 0) return;
      panPointerId = e.pointerId;
      startX = e.clientX;
      startY = e.clientY;
      basePanX = activeCompareState.panX;
      basePanY = activeCompareState.panY;
      moved = false;
      if (activeCompareState.zoom > 1) {
        e.preventDefault();
        surface.setPointerCapture?.(e.pointerId);
      }
    });

    surface.addEventListener('pointermove', e => {
      if (!activeCompareState || panPointerId !== e.pointerId || activeCompareState.zoom <= 1) return;
      const dx = e.clientX - startX;
      const dy = e.clientY - startY;
      if (Math.hypot(dx, dy) > 3) moved = true;
      activeCompareState.panX = Math.round(basePanX + dx);
      activeCompareState.panY = Math.round(basePanY + dy);
      applyCompareTransform();
    });

    const endPan = e => {
      if (panPointerId !== e.pointerId) return;
      surface.releasePointerCapture?.(e.pointerId);
      panPointerId = null;
      if (!moved && activeCompareState?.mode === 'blink') manualStepBlink();
    };
    surface.addEventListener('pointerup', endPan);
    surface.addEventListener('pointercancel', endPan);
  });

  const handle = body.querySelector('.cmp-handle');
  const splitStage = body.querySelector('.cmp-split');
  if (!handle || !splitStage) return;

  let dragging = false;
  const updateFromClientX = clientX => {
    if (!activeCompareState) return;
    const rect = splitStage.getBoundingClientRect();
    if (!rect || rect.width <= 0) return;
    activeCompareState.splitPercent = clampCompareSplitPercent(((clientX - rect.left) / rect.width) * 100);
    syncCompareSplitVisual();
  };
  handle.addEventListener('pointerdown', e => {
    e.preventDefault();
    e.stopPropagation();
    dragging = true;
    handle.setPointerCapture?.(e.pointerId);
    updateFromClientX(e.clientX);
  });
  handle.addEventListener('pointermove', e => {
    if (!dragging) return;
    e.preventDefault();
    updateFromClientX(e.clientX);
  });
  const stopDrag = e => {
    if (!dragging) return;
    dragging = false;
    handle.releasePointerCapture?.(e.pointerId);
  };
  handle.addEventListener('pointerup', stopDrag);
  handle.addEventListener('pointercancel', stopDrag);
  handle.addEventListener('keydown', e => {
    if (!activeCompareState || (e.key !== 'ArrowLeft' && e.key !== 'ArrowRight')) return;
    e.preventDefault();
    e.stopPropagation();
    const step = e.shiftKey ? 10 : 2;
    activeCompareState.splitPercent = clampCompareSplitPercent(
      activeCompareState.splitPercent + (e.key === 'ArrowRight' ? step : -step),
    );
    syncCompareSplitVisual();
  });
}

function refreshCompareDiffFooters() {
  if (!compareDialogEl || !activeCompareState) return;
  const diff = computeCompareDiffHighlights(activeCompareState.items);
  activeCompareState.items.forEach((item, idx) => {
    const existing = compareDialogEl.querySelector(`[data-compare-meta-slot="${idx}"]`);
    if (!existing || !existing.parentNode) return;
    const tmp = document.createElement('div');
    tmp.innerHTML = renderItemSpecsHtml(item, diff.perItem[idx], idx);
    if (tmp.firstElementChild) existing.parentNode.replaceChild(tmp.firstElementChild, existing);
  });
}

function setCompareZoom(value) {
  if (!activeCompareState) return;
  activeCompareState.zoom = clampCompareZoom(value);
  if (activeCompareState.zoom <= 1) {
    activeCompareState.panX = 0;
    activeCompareState.panY = 0;
  }
  applyCompareTransform();
}

function setCompareMode(nextMode) {
  if (!activeCompareState) return;
  const resolved = resolveCompareMode(nextMode, activeCompareState.items.length);
  if (resolved === activeCompareState.mode) return;
  stopCompareAutoBlink();
  activeCompareState.mode = resolved;
  renderCompareWorkbench();
}

async function handleCompareFavorite(slotIdx) {
  const item = activeCompareState?.items[slotIdx];
  if (!item) return;
  await toggleItemFavorite(item);
  refreshCompareDiffFooters();
  try { activeOnItemMutated?.({ type: 'favorite', item }); } catch (_) {}
}

async function handleCompareDelete(slotIdx) {
  const item = activeCompareState?.items[slotIdx];
  if (!item) return;
  const ok = await deleteMediaItem({
    filePath: item.file_path,
    itemId: item.id,
    fileName: item.file_name || '',
    closeLightboxAfter: false,
    advanceLightboxAfter: false,
  });
  if (!ok || !activeCompareState) return;
  activeCompareState.items = activeCompareState.items.filter((_, idx) => idx !== slotIdx);
  try { activeOnItemMutated?.({ type: 'delete', item }); } catch (_) {}
  if (activeCompareState.items.length < 2) {
    closeCompareModal();
    toast(t('剩余作品不足 2 项，已退出对比'), 'info');
    return;
  }
  stopCompareAutoBlink();
  activeCompareState.mode = resolveCompareMode(activeCompareState.mode, activeCompareState.items.length);
  activeCompareState.blinkIndex = 0;
  renderCompareWorkbench();
}

function onCompareDialogKeydown(e) {
  if (!activeCompareState || !compareDialogEl?.open) return;
  if (['INPUT', 'TEXTAREA', 'SELECT'].includes(e.target?.tagName) || e.target?.isContentEditable) return;
  if (e.ctrlKey || e.metaKey || e.altKey) return;
  const { items, mode, zoom } = activeCompareState;
  const key = e.key;
  if (key === '1') {
    e.preventDefault();
    setCompareMode('side-by-side');
  } else if ((key === '2' || key === '3') && items.length === 2) {
    e.preventDefault();
    setCompareMode(key === '2' ? 'split' : 'blink');
  } else if (key === '0') {
    e.preventDefault();
    setCompareZoom(1);
  } else if (key === '+' || key === '=' || key === '-' || key === '_') {
    e.preventDefault();
    setCompareZoom(zoom + ((key === '+' || key === '=') ? COMPARE_ZOOM_STEP : -COMPARE_ZOOM_STEP));
  } else if ((key === ' ' || e.code === 'Space') && mode === 'blink') {
    e.preventDefault();
    manualStepBlink();
  } else if (key === 'ArrowLeft' || key === 'ArrowRight') {
    if (mode === 'split') {
      e.preventDefault();
      const step = e.shiftKey ? 10 : 5;
      activeCompareState.splitPercent = clampCompareSplitPercent(
        activeCompareState.splitPercent + (key === 'ArrowRight' ? step : -step),
      );
      syncCompareSplitVisual();
    } else if (mode === 'blink') {
      e.preventDefault();
      manualStepBlink();
    }
  }
}

function cleanupCompareSession() {
  stopCompareAutoBlink();
  activeCompareState = null;
  activeOnItemMutated = null;
}

function handleCompareClick(e) {
  const target = e.target instanceof Element ? e.target.closest('button') : null;
  if (!target) return;
  if (target.dataset.compareMode) return setCompareMode(target.dataset.compareMode);
  const actions = {
    close: closeCompareModal,
    'zoom-in': () => activeCompareState && setCompareZoom(activeCompareState.zoom + COMPARE_ZOOM_STEP),
    'zoom-out': () => activeCompareState && setCompareZoom(activeCompareState.zoom - COMPARE_ZOOM_STEP),
    'zoom-reset': () => setCompareZoom(1),
    'blink-toggle': () => activeCompareState && manualStepBlink(),
    'blink-auto': () => {
      if (!activeCompareState) return;
      if (activeCompareState.autoBlink) {
        stopCompareAutoBlink();
        syncCompareHeader();
      } else {
        startCompareAutoBlink();
      }
    },
  };
  if (target.dataset.compareAction && actions[target.dataset.compareAction]) {
    return actions[target.dataset.compareAction]();
  }
  if (target.dataset.compareFav != null) return handleCompareFavorite(Number(target.dataset.compareFav));
  if (target.dataset.compareDel != null) return handleCompareDelete(Number(target.dataset.compareDel));
}

function ensureCompareDialog() {
  if (compareDialogEl && compareDialogEl.isConnected) return compareDialogEl;
  const html = `
    <div class="artist-links-dialog-head cmp-head">
      <div class="cmp-htitle">
        <h2 id="compareDialogTitle">${escHtml(t('作品对比'))}</h2>
        <span class="cmp-cnt" data-compare-count></span>
      </div>
      <div class="cmp-hctrl">
        <div class="cmp-seg" role="group" aria-label="${escHtml(t('对比模式'))}">
          <button type="button" class="btn btn-ghost btn-sm" data-compare-mode="side-by-side" aria-pressed="true">${escHtml(t('并排'))}</button>
          <button type="button" class="btn btn-ghost btn-sm" data-compare-mode="split" aria-pressed="false" title="${escHtml(t('仅支持 2 项对比'))}">${escHtml(t('卷帘'))}</button>
          <button type="button" class="btn btn-ghost btn-sm" data-compare-mode="blink" aria-pressed="false" title="${escHtml(t('仅支持 2 项对比'))}">${escHtml(t('闪烁'))}</button>
        </div>
        <div class="cmp-seg" role="group" aria-label="${escHtml(t('同步缩放'))}">
          <button type="button" class="btn btn-ghost btn-sm" data-compare-action="zoom-out" aria-label="${escHtml(t('缩小'))}">-</button>
          <button type="button" class="btn btn-ghost btn-sm cmp-zval" data-compare-action="zoom-reset" title="${escHtml(t('重置缩放'))}">100%</button>
          <button type="button" class="btn btn-ghost btn-sm" data-compare-action="zoom-in" aria-label="${escHtml(t('放大'))}">+</button>
        </div>
        <div class="cmp-seg" data-compare-blink-controls hidden>
          <button type="button" class="btn btn-ghost btn-sm" data-compare-action="blink-toggle">${escHtml(t('切换 A / B'))}</button>
          <button type="button" class="btn btn-ghost btn-sm" data-compare-action="blink-auto" aria-pressed="false">${escHtml(t('自动闪烁'))}</button>
        </div>
        <button type="button" class="btn btn-ghost btn-sm" data-compare-action="close" aria-label="${escHtml(t('关闭对比'))}">${escHtml(t('关闭对比'))}</button>
      </div>
    </div>
    <div class="cmp-body" id="compareDialogBody"></div>
  `;
  compareDialogEl = createDialogShell({
    id: 'compareDialog',
    className: 'artist-links-dialog compare-dialog',
    titleId: 'compareDialogTitle',
    html,
    onClose: () => {
      cleanupCompareSession();
      closeModalDialog(compareDialogEl);
    },
    onInit: dialog => {
      dialog.addEventListener('click', handleCompareClick);
      dialog.addEventListener('keydown', onCompareDialogKeydown);
    },
  });
  return compareDialogEl;
}

export function closeCompareModal() {
  cleanupCompareSession();
  closeModalDialog(compareDialogEl);
}

export function openCompareModal(items, { onItemMutated } = {}) {
  const normalized = normalizeCompareItems(items);
  if (normalized.length < 2) {
    toast(t('请至少选择 2 项作品进行对比'), 'warn');
    return null;
  }
  stopCompareAutoBlink();
  const dialog = ensureCompareDialog();
  if (!dialog) return null;
  activeCompareState = createCompareState(normalized);
  activeOnItemMutated = typeof onItemMutated === 'function' ? onItemMutated : null;
  renderCompareWorkbench();
  return openModalDialog(dialog, { focusSelector: '[data-compare-action="close"]' });
}
