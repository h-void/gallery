// Lazy-loaded Comic/Album Immersive Reader & Pixiv Ugoira Canvas Player (P1-2).
// Loaded strictly on demand via dynamic import from browse/lightbox/editbar hooks.

import { API, isEndpointUnavailableError } from '../api.js';
import { withBasePath } from '../base_path.js';
import { storage, createLatestRequest } from '../store.js';
import { escHtml, copyText, joinUiMeta, isAbortError } from '../utils.js';
import { toast, logUiAction } from '../logging.js';
import { t } from '../i18n.js';
import {
  createDialogShell, openModalDialog, closeModalDialog, dialogCloseButtonHtml, dialogFrameHtml,
} from '../overlays.js';
import { ensureMaintenanceStyles } from './maintenance/lazy.js';

export const READER_MODES = ['vertical', 'single', 'dual-ltr', 'dual-rtl'];
export const READER_PREFS_STORAGE_KEY = 'gallery.readerPrefs.v1';
export const READER_MAX_EDGE = 1600;
export const READER_PRELOAD_RADIUS = 2;
export const READER_ZOOM_MIN = 0.5;
export const READER_ZOOM_MAX = 3;
export const READER_ZOOM_STEP = 0.25;
export const UGOIRA_SPEEDS = [0.5, 1, 2];

const DEFAULT_UGOIRA_DELAY_MS = 100;
const MIN_UGOIRA_DELAY_MS = 16;

const readerReq = createLatestRequest();
const ugoiraReq = createLatestRequest();

let readerDialogEl = null;
let readerState = null;
let readerPreloadCache = new Map();
let readerBlobUrls = new Map();

let ugoiraDialogEl = null;
let ugoiraState = null;

// ---- Pure state, layout, preload & timing helpers (exported for tests) ----

export function normalizeReaderMode(mode) {
  const key = String(mode || '').trim().toLowerCase();
  return READER_MODES.includes(key) ? key : 'single';
}

export function clampReaderZoom(zoom) {
  const num = Number(zoom);
  return Number.isFinite(num)
    ? Math.max(READER_ZOOM_MIN, Math.min(READER_ZOOM_MAX, Number(num.toFixed(2))))
    : 1;
}

export function clampPageIndex(index, total) {
  const count = Math.max(0, Math.floor(Number(total) || 0));
  if (count <= 0) return 0;
  return Math.max(0, Math.min(count - 1, Math.floor(Number(index) || 0)));
}

export function loadReaderPrefs() {
  const parsed = storage.getJson(READER_PREFS_STORAGE_KEY, null);
  if (!parsed || typeof parsed !== 'object') return { mode: 'single', zoom: 1 };
  return {
    mode: normalizeReaderMode(parsed.mode),
    zoom: clampReaderZoom(parsed.zoom),
  };
}

export function saveReaderPrefs(prefs = {}) {
  const normalized = {
    mode: normalizeReaderMode(prefs.mode),
    zoom: clampReaderZoom(prefs.zoom),
  };
  storage.setJson(READER_PREFS_STORAGE_KEY, normalized);
  return normalized;
}

export function appendMaxQuery(url, maxEdge = READER_MAX_EDGE) {
  const raw = String(url || '').trim();
  if (!raw || /^(?:blob|data):/i.test(raw)) return raw;
  const edge = Math.max(128, Math.floor(Number(maxEdge) || READER_MAX_EDGE));
  const [base, hashPart] = raw.split('#', 2);
  const qIdx = base.indexOf('?');
  const pathPart = qIdx >= 0 ? base.slice(0, qIdx) : base;
  const params = new URLSearchParams(qIdx >= 0 ? base.slice(qIdx + 1) : '');
  if (!params.has('max')) params.set('max', String(edge));
  const query = params.toString();
  const rebuilt = query ? `${pathPart}?${query}` : pathPart;
  return hashPart != null ? `${rebuilt}#${hashPart}` : rebuilt;
}

export function buildOpdsCatalogUrl(origin = '') {
  const base = String(
    origin || (typeof window !== 'undefined' && window.location?.origin) || '',
  ).replace(/\/+$/, '');
  const opdsPath = withBasePath('/opds');
  return base ? `${base}${opdsPath}` : opdsPath;
}

export function normalizeReaderManifest(raw, fallbackTitle = '') {
  const src = raw && typeof raw === 'object' ? raw : {};
  const rawPages = Array.isArray(src.pages)
    ? src.pages
    : (Array.isArray(src.entries) ? src.entries : []);
  const pages = rawPages
    .filter(p => p && typeof p === 'object')
    .map((p, idx) => ({
      index: Number.isFinite(Number(p.index)) ? Number(p.index) : idx,
      item_id: p.item_id != null ? Number(p.item_id) : null,
      name: String(p.name || p.file_name || `#${idx + 1}`),
      url: String(p.url || ''),
      width: Number(p.width || 0),
      height: Number(p.height || 0),
    }))
    .filter(p => Boolean(p.url));
  return {
    source: String(src.source || 'archive').toLowerCase() === 'folder' ? 'folder' : 'archive',
    title: String(src.title || fallbackTitle || t('沉浸阅读')),
    page_count: pages.length,
    pages,
  };
}

export function computeSpreadPages(totalOrPages, currentIndex, mode = 'single') {
  const total = Array.isArray(totalOrPages)
    ? totalOrPages.length
    : Math.max(0, Math.floor(Number(totalOrPages) || 0));
  if (total <= 0) return [];
  const normalizedMode = normalizeReaderMode(mode);
  const idx = clampPageIndex(currentIndex, total);
  if (normalizedMode !== 'dual-ltr' && normalizedMode !== 'dual-rtl') return [idx];
  const pairStart = idx - (idx % 2);
  const second = pairStart + 1;
  if (second >= total) return [pairStart];
  return normalizedMode === 'dual-rtl' ? [second, pairStart] : [pairStart, second];
}

export function stepReaderIndex(currentIndex, total, mode = 'single', direction = 1) {
  const count = Math.max(0, Math.floor(Number(total) || 0));
  if (count <= 0) return 0;
  const normalizedMode = normalizeReaderMode(mode);
  const dir = Number(direction) < 0 ? -1 : 1;
  const idx = clampPageIndex(currentIndex, count);
  if (normalizedMode === 'dual-ltr' || normalizedMode === 'dual-rtl') {
    const next = (idx - (idx % 2)) + dir * 2;
    if (next < 0) return 0;
    if (next >= count) return count - 1 - ((count - 1) % 2);
    return next;
  }
  return clampPageIndex(idx + dir, count);
}

export function stepReaderByKey(key, currentIndex, total, mode = 'single') {
  const normalizedMode = normalizeReaderMode(mode);
  if (key === 'ArrowLeft' || key === 'ArrowRight') {
    const isForward = key === 'ArrowRight';
    const dir = normalizedMode === 'dual-rtl' ? (isForward ? -1 : 1) : (isForward ? 1 : -1);
    return stepReaderIndex(currentIndex, total, normalizedMode, dir);
  }
  return clampPageIndex(currentIndex, total);
}

export function computePreloadIndices(currentIndex, total, mode = 'single', radius = READER_PRELOAD_RADIUS) {
  const count = Math.max(0, Math.floor(Number(total) || 0));
  if (count <= 0) return [];
  const r = Math.max(0, Math.floor(Number(radius) || 0));
  const active = computeSpreadPages(count, currentIndex, mode);
  if (!active.length) return [];
  const start = Math.max(0, Math.min(...active) - r);
  const end = Math.min(count - 1, Math.max(...active) + r);
  const activeSet = new Set(active);
  const out = [];
  for (let i = start; i <= end; i += 1) {
    if (!activeSet.has(i)) out.push(i);
  }
  return out;
}

export function normalizeUgoiraPayload(raw, item = null) {
  const src = raw && typeof raw === 'object' ? raw : {};
  const itemId = item?.id != null ? Number(item.id) : Number(src.item_id || 0);
  const frames = (Array.isArray(src.frames) ? src.frames : [])
    .filter(f => f && typeof f === 'object')
    .map((f, idx) => {
      const delayNum = Number(f.delay_ms ?? f.delay ?? DEFAULT_UGOIRA_DELAY_MS);
      const delayMs = Number.isFinite(delayNum) && delayNum > 0
        ? Math.max(MIN_UGOIRA_DELAY_MS, Math.round(delayNum))
        : DEFAULT_UGOIRA_DELAY_MS;
      const index = Number.isFinite(Number(f.index)) ? Number(f.index) : idx;
      const fallbackUrl = itemId > 0
        ? `/api/items/${encodeURIComponent(itemId)}/ugoira/frame/${encodeURIComponent(index)}`
        : '';
      return {
        index,
        file: String(f.file || f.name || `frame_${idx}`),
        delay_ms: delayMs,
        url: withBasePath(String(f.url || fallbackUrl)),
      };
    })
    .filter(f => Boolean(f.url));
  const totalDuration = frames.reduce((sum, f) => sum + f.delay_ms, 0);
  return {
    is_ugoira: src.is_ugoira !== false && frames.length > 0,
    frame_count: frames.length,
    total_duration_ms: Number(src.total_duration_ms) > 0 ? Number(src.total_duration_ms) : totalDuration,
    frames,
  };
}

export function computeUgoiraFrameDelay(frame, speed = 1) {
  const base = Number(frame?.delay_ms ?? frame?.delay ?? DEFAULT_UGOIRA_DELAY_MS);
  const safeBase = Number.isFinite(base) && base > 0 ? base : DEFAULT_UGOIRA_DELAY_MS;
  const safeSpeed = Number.isFinite(Number(speed)) && Number(speed) > 0 ? Number(speed) : 1;
  return Math.max(MIN_UGOIRA_DELAY_MS, Math.round(safeBase / safeSpeed));
}

export function advanceUgoiraFrame(currentFrame, frameCount) {
  const count = Math.max(0, Math.floor(Number(frameCount) || 0));
  if (count <= 0) return 0;
  const cur = Math.floor(Number(currentFrame) || 0);
  return ((cur + 1) % count + count) % count;
}

// ---- Reader resource & preload management ----

function releaseReaderPreloadResources() {
  for (const img of readerPreloadCache.values()) {
    try { img.src = ''; } catch (_) {}
  }
  readerPreloadCache.clear();
  if (typeof URL !== 'undefined' && typeof URL.revokeObjectURL === 'function') {
    for (const blobUrl of readerBlobUrls.values()) {
      try { URL.revokeObjectURL(blobUrl); } catch (_) {}
    }
  }
  readerBlobUrls.clear();
}

function pageDisplayUrl(page) {
  return page?.url ? withBasePath(appendMaxQuery(page.url, READER_MAX_EDGE)) : '';
}

async function resolvePageImageSrc(page, password, signal) {
  const url = pageDisplayUrl(page);
  if (!url || !password) return url;
  if (readerBlobUrls.has(url)) return readerBlobUrls.get(url);
  if (typeof fetch !== 'function' || typeof URL === 'undefined' || typeof URL.createObjectURL !== 'function') {
    return url;
  }
  const resp = await fetch(url, { headers: { 'X-Archive-Password': password }, signal });
  if (!resp.ok) throw new Error(`HTTP ${resp.status}`);
  const objUrl = URL.createObjectURL(await resp.blob());
  readerBlobUrls.set(url, objUrl);
  return objUrl;
}

function cachePreloadImage(idx, src) {
  const img = new Image();
  img.decoding = 'async';
  img.fetchPriority = 'low';
  img.src = src;
  readerPreloadCache.set(idx, img);
}

function scheduleControlledPreload() {
  const pages = readerState?.manifest?.pages;
  if (!pages?.length) return;
  const preloadList = computePreloadIndices(
    readerState.currentIndex,
    pages.length,
    readerState.mode,
    READER_PRELOAD_RADIUS,
  );
  const keepIndices = new Set([
    ...computeSpreadPages(pages, readerState.currentIndex, readerState.mode),
    ...preloadList,
  ]);
  for (const [idx, img] of readerPreloadCache.entries()) {
    if (!keepIndices.has(idx)) {
      try { img.src = ''; } catch (_) {}
      readerPreloadCache.delete(idx);
    }
  }
  if (typeof Image !== 'function') return;
  const signal = readerReq.signal;
  for (const idx of preloadList) {
    if (readerPreloadCache.has(idx) || !pages[idx]) continue;
    if (readerState.password) {
      resolvePageImageSrc(pages[idx], readerState.password, signal)
        .then(src => { if (readerState && keepIndices.has(idx)) cachePreloadImage(idx, src); })
        .catch(() => {});
    } else {
      cachePreloadImage(idx, pageDisplayUrl(pages[idx]));
    }
  }
}

function isEditableEventTarget(target) {
  if (!target || typeof target !== 'object') return false;
  const tag = String(target.tagName || '').toLowerCase();
  return tag === 'input' || tag === 'textarea' || tag === 'select' || Boolean(target.isContentEditable);
}

function toggleReaderFullscreen() {
  if (!readerDialogEl || typeof document === 'undefined') return;
  try {
    if (document.fullscreenElement) {
      document.exitFullscreen?.().catch?.(() => {});
    } else if (typeof readerDialogEl.requestFullscreen === 'function') {
      readerDialogEl.requestFullscreen().catch?.(() => {});
    } else {
      toast(t('当前浏览器不支持全屏切换'), 'info');
    }
  } catch (_) {}
}

function setCenteredReaderStage(stage, html) {
  if (!stage) return;
  stage.className = 'reader-stage is-centered';
  stage.innerHTML = html;
}

function updateReaderStageHtml() {
  if (!readerDialogEl || !readerState) return;
  const q = sel => readerDialogEl.querySelector(sel);
  const stage = q('#readerStage');

  readerDialogEl.querySelectorAll('[data-reader-mode]')?.forEach?.(btn => {
    const active = btn.dataset.readerMode === readerState.mode;
    btn.classList.toggle('active', active);
    btn.setAttribute('aria-pressed', active ? 'true' : 'false');
  });

  const zoomLabel = q('#readerZoomLabel');
  if (zoomLabel) zoomLabel.textContent = `${Math.round(readerState.zoom * 100)}%`;

  if (readerState.loading) {
    setCenteredReaderStage(
      stage,
      `<div class="reader-state-msg"><span class="spinner" aria-hidden="true"></span>`
        + `<span>${escHtml(t('正在读取阅读清单'))}</span></div>`,
    );
    return;
  }

  if (readerState.passwordRequired) {
    setCenteredReaderStage(stage, `
      <div class="reader-password-box">
        <p class="reader-state-title">${escHtml(t('此压缩包需要解压密码'))}</p>
        <div class="reader-password-row">
          <input type="password" id="readerPasswordInput" class="reader-password-input" placeholder="${escHtml(t('输入压缩包密码'))}" autocomplete="off">
          <button type="button" id="readerPasswordSubmitBtn" class="btn btn-primary btn-sm">${escHtml(t('重新读取'))}</button>
        </div>
      </div>`);
    return;
  }

  if (readerState.unavailable || readerState.error) {
    const msg = readerState.unavailable
      ? t('当前后端暂未启用漫画阅读器接口')
      : t('读取阅读清单失败：{detail}', { detail: readerState.error });
    setCenteredReaderStage(stage, `<div class="reader-state-msg">${escHtml(msg)}</div>`);
    return;
  }

  const pages = readerState.manifest?.pages || [];
  const total = pages.length;
  if (!total) {
    setCenteredReaderStage(stage, `<div class="reader-state-msg">${escHtml(t('当前图集没有可阅读的图片页'))}</div>`);
    return;
  }

  const cur = clampPageIndex(readerState.currentIndex, total);
  readerState.currentIndex = cur;
  const spread = computeSpreadPages(pages, cur, readerState.mode);

  const counterEl = q('#readerPageCounter');
  if (counterEl) {
    if (spread.length === 2) {
      const low = Math.min(spread[0], spread[1]) + 1;
      const high = Math.max(spread[0], spread[1]) + 1;
      counterEl.textContent = t('第 {from}-{to} / {total} 页', { from: low, to: high, total });
    } else {
      const current = cur + 1;
      counterEl.textContent = t('第 {current} / {total} 页', { current, total });
    }
  }
  const slider = q('#readerPageSlider');
  if (slider) {
    slider.min = '1';
    slider.max = String(total);
    slider.value = String(cur + 1);
    slider.disabled = total <= 1;
  }
  const jumpInput = q('#readerJumpInput');
  if (jumpInput) {
    jumpInput.max = String(total);
    jumpInput.placeholder = String(cur + 1);
  }
  const prevBtn = q('#readerPrevBtn');
  if (prevBtn) prevBtn.disabled = cur <= 0;
  const nextBtn = q('#readerNextBtn');
  if (nextBtn) nextBtn.disabled = Math.max(...spread) >= total - 1;
  if (!stage) return;

  const zoomPct = Math.round(readerState.zoom * 100);
  if (readerState.mode === 'vertical') {
    stage.className = 'reader-stage is-vertical';
    const windowStart = Math.max(0, cur - 6);
    const windowEnd = Math.min(total - 1, cur + 14);
    const pieces = [];
    if (windowStart > 0) {
      pieces.push(
        `<button type="button" class="btn btn-ghost btn-sm reader-window-btn"`
        + ` data-reader-jump="${windowStart - 1}">${escHtml(t('加载更早页码'))}</button>`,
      );
    }
    for (let i = windowStart; i <= windowEnd; i += 1) {
      const page = pages[i];
      const directSrc = readerState.password ? '' : pageDisplayUrl(page);
      pieces.push(`
        <figure class="reader-page-frame is-vertical-page" data-reader-page-index="${i}">
          <img class="reader-page-img" data-reader-img-index="${i}" src="${escHtml(directSrc)}" alt="${escHtml(page.name)}" loading="${Math.abs(i - cur) <= 2 ? 'eager' : 'lazy'}" decoding="async" style="width:${zoomPct}%">
          <figcaption class="reader-page-caption" data-i18n-skip>${i + 1} / ${total} ${escHtml(page.name)}</figcaption>
        </figure>`);
    }
    if (windowEnd < total - 1) {
      pieces.push(
        `<button type="button" class="btn btn-ghost btn-sm reader-window-btn"`
        + ` data-reader-jump="${windowEnd + 1}">${escHtml(t('继续向下浏览'))}</button>`,
      );
    }
    stage.innerHTML = `<div class="reader-vertical-stream">${pieces.join('')}</div>`;
  } else {
    const isDual = spread.length === 2;
    const dirClass = readerState.mode === 'dual-rtl' ? 'is-rtl' : 'is-ltr';
    stage.className = `reader-stage is-paged ${isDual ? 'is-dual' : 'is-single'} ${dirClass}`;
    const maxWidthPct = isDual ? Math.round(zoomPct * 0.48) : zoomPct;
    const pagesHtml = spread.map(idx => {
      const page = pages[idx];
      const directSrc = readerState.password ? '' : pageDisplayUrl(page);
      return `
        <figure class="reader-page-frame" data-reader-page-index="${idx}">
          <img class="reader-page-img" data-reader-img-index="${idx}" src="${escHtml(directSrc)}" alt="${escHtml(page.name)}" decoding="async" fetchpriority="high" style="max-height:calc(${zoomPct}vh - 140px);max-width:${maxWidthPct}%">
          <figcaption class="reader-page-caption" data-i18n-skip>${idx + 1} / ${total}</figcaption>
        </figure>`;
    }).join('');
    const leftLabel = escHtml(readerState.mode === 'dual-rtl' ? t('下一页') : t('上一页'));
    const rightLabel = escHtml(readerState.mode === 'dual-rtl' ? t('上一页') : t('下一页'));
    stage.innerHTML = `
      <div class="reader-spread-wrap">
        <button type="button" class="reader-tap-zone is-left" data-reader-tap="left" aria-label="${leftLabel}"></button>
        <div class="reader-spread-pages">${pagesHtml}</div>
        <button type="button" class="reader-tap-zone is-right" data-reader-tap="right" aria-label="${rightLabel}"></button>
      </div>`;
  }

  if (readerState.password) {
    const signal = readerReq.signal;
    const activeToken = readerState.token;
    stage.querySelectorAll?.('img[data-reader-img-index]')?.forEach?.(imgEl => {
      const page = pages[Number(imgEl.dataset.readerImgIndex)];
      if (!page) return;
      resolvePageImageSrc(page, readerState.password, signal)
        .then(src => {
          if (!readerState || readerState.token !== activeToken || !imgEl.isConnected) return;
          imgEl.src = src;
        })
        .catch(() => {});
    });
  }

  scheduleControlledPreload();
}

function goToReaderPage(nextIndex) {
  if (!readerState?.manifest?.pages?.length) return;
  const clamped = clampPageIndex(nextIndex, readerState.manifest.pages.length);
  if (clamped === readerState.currentIndex && readerState.mode !== 'vertical') return;
  readerState.currentIndex = clamped;
  updateReaderStageHtml();
  if (readerState.mode === 'vertical' && readerDialogEl) {
    readerDialogEl.querySelector?.(`[data-reader-page-index="${clamped}"]`)
      ?.scrollIntoView?.({ block: 'start' });
  }
}

function setReaderMode(mode) {
  if (!readerState) return;
  readerState.mode = normalizeReaderMode(mode);
  saveReaderPrefs({ mode: readerState.mode, zoom: readerState.zoom });
  updateReaderStageHtml();
}

function adjustReaderZoom(deltaOrValue, absolute = false) {
  if (!readerState) return;
  const next = clampReaderZoom(absolute ? deltaOrValue : readerState.zoom + deltaOrValue);
  if (next === readerState.zoom) return;
  readerState.zoom = next;
  saveReaderPrefs({ mode: readerState.mode, zoom: readerState.zoom });
  updateReaderStageHtml();
}

async function fetchReaderManifest() {
  if (!readerState) return;
  const req = readerReq.next();
  readerState.token = req.seq;
  readerState.loading = true;
  readerState.error = '';
  readerState.unavailable = false;
  readerState.passwordRequired = false;
  updateReaderStageHtml();

  const params = new URLSearchParams();
  if (readerState.itemId != null && Number(readerState.itemId) > 0) {
    params.set('item_id', String(Number(readerState.itemId)));
  } else if (readerState.artistId != null && Number(readerState.artistId) > 0) {
    params.set('artist_id', String(Number(readerState.artistId)));
    params.set('folder', String(readerState.folder || ''));
  }
  const fetchOpts = { timeoutMs: 30000 };
  if (req.signal) fetchOpts.signal = req.signal;
  if (readerState.password) fetchOpts.headers = { 'X-Archive-Password': readerState.password };

  try {
    const payload = await API.get(`/api/reader/manifest?${params.toString()}`, fetchOpts);
    if (!req.isCurrent() || !readerState) return;
    readerState.manifest = normalizeReaderManifest(payload, readerState.title);
    readerState.title = readerState.manifest.title;
    readerState.currentIndex = 0;
    readerState.loading = false;
    const titleEl = readerDialogEl?.querySelector('#readerDialogTitle');
    if (titleEl) titleEl.textContent = readerState.title;
    const sourceBadge = readerDialogEl?.querySelector('#readerSourceBadge');
    if (sourceBadge) {
      sourceBadge.textContent = readerState.manifest.source === 'folder' ? t('文件夹图集') : t('压缩包漫画');
    }
    updateReaderStageHtml();
  } catch (err) {
    if (isAbortError(err) || !req.isCurrent() || !readerState) return;
    readerState.loading = false;
    if (isEndpointUnavailableError(err)) {
      readerState.unavailable = true;
    } else if (err?.status === 401 || err?.status === 403 || /password|密码|encrypted/i.test(String(err?.message || ''))) {
      if (err?.status === 403 && /sfw/i.test(String(err?.message || ''))) {
        readerState.error = t('当前处于安全模式，已拦截敏感内容');
      } else {
        readerState.passwordRequired = true;
      }
    } else {
      readerState.error = err?.message || String(err);
    }
    updateReaderStageHtml();
  } finally {
    req.release();
  }
}

function renderReaderChrome(dialog) {
  const opdsUrl = buildOpdsCatalogUrl();
  const modeBtns = [
    ['vertical', t('条漫')], ['single', t('单页')], ['dual-ltr', t('双页')], ['dual-rtl', t('日漫右翻')],
  ].map(([mode, label]) => (
    `<button type="button" class="btn btn-segment btn-sm" data-reader-mode="${mode}">${escHtml(label)}</button>`
  )).join('');
  dialog.innerHTML = `
    <div class="artist-links-dialog-head reader-head">
      <div class="reader-title-group">
        <h2 id="readerDialogTitle" data-i18n-skip>${escHtml(readerState?.title || t('沉浸阅读'))}</h2>
        <span class="reader-source-badge" id="readerSourceBadge">${escHtml(t('压缩包漫画'))}</span>
        <span class="reader-page-counter" id="readerPageCounter"></span>
      </div>
      <div class="reader-head-tools">
        <div class="segment-group reader-mode-group" role="group" aria-label="${escHtml(t('阅读模式'))}">${modeBtns}</div>
        <div class="reader-zoom-group" role="group" aria-label="${escHtml(t('缩放控制'))}">
          <button type="button" class="btn btn-ghost btn-sm" data-reader-zoom="-0.25" aria-label="${escHtml(t('缩小'))}">-</button>
          <button type="button" class="btn btn-ghost btn-sm reader-zoom-readout" id="readerZoomLabel" data-reader-zoom-reset title="${escHtml(t('重置缩放'))}">100%</button>
          <button type="button" class="btn btn-ghost btn-sm" data-reader-zoom="0.25" aria-label="${escHtml(t('放大'))}">+</button>
        </div>
        <button type="button" class="btn btn-ghost btn-sm" id="readerOpdsCopyBtn" title="${escHtml(t('复制 OPDS 订阅地址：{url}', { url: opdsUrl }))}">${escHtml(t('复制 OPDS'))}</button>
        <button type="button" class="btn btn-ghost btn-sm" id="readerFullscreenBtn" title="${escHtml(t('切换全屏 (F)'))}">${escHtml(t('全屏'))}</button>
        ${dialogCloseButtonHtml('readerCloseBtn', t('关闭阅读器'))}
      </div>
    </div>
    <div class="reader-stage is-centered" id="readerStage"></div>
    <div class="reader-footer">
      <button type="button" class="btn btn-ghost btn-sm" id="readerPrevBtn">${escHtml(t('上一页'))}</button>
      <input type="range" id="readerPageSlider" class="reader-slider" min="1" max="1" value="1" aria-label="${escHtml(t('页码进度'))}">
      <button type="button" class="btn btn-ghost btn-sm" id="readerNextBtn">${escHtml(t('下一页'))}</button>
      <div class="reader-jump-group">
        <input type="number" id="readerJumpInput" class="reader-jump-input" min="1" step="1" aria-label="${escHtml(t('跳转页码'))}" placeholder="1">
        <button type="button" class="btn btn-ghost btn-sm" id="readerJumpBtn">${escHtml(t('跳转'))}</button>
      </div>
      <span class="reader-kbd-hint">${escHtml(t('快捷键：←/→ 翻页、Space 下一页、G 跳页、F 全屏、Esc 关闭'))}</span>
    </div>`;
}

function applyReaderJumpValue(raw) {
  const val = Number(raw || 0);
  if (Number.isFinite(val) && val >= 1) goToReaderPage(val - 1);
}

function submitReaderPasswordValue(raw, warnEmpty = false) {
  const pwd = String(raw || '');
  if (!pwd) {
    if (warnEmpty) toast(t('请输入解压密码'), 'warn');
    return;
  }
  readerState.password = pwd;
  fetchReaderManifest();
}

function handleReaderClick(dialog, e) {
  const target = e.target instanceof Element ? e.target : null;
  if (!target || !readerState) return;
  const total = readerState.manifest?.pages?.length || 0;
  if (target.closest('#readerCloseBtn')) return closeReaderModal();
  const modeBtn = target.closest('[data-reader-mode]');
  if (modeBtn) return setReaderMode(modeBtn.dataset.readerMode);
  const zoomBtn = target.closest('[data-reader-zoom]');
  if (zoomBtn) return adjustReaderZoom(Number(zoomBtn.dataset.readerZoom), false);
  if (target.closest('[data-reader-zoom-reset]')) return adjustReaderZoom(1, true);
  if (target.closest('#readerFullscreenBtn')) return toggleReaderFullscreen();
  if (target.closest('#readerOpdsCopyBtn')) {
    const opdsUrl = buildOpdsCatalogUrl();
    copyText(opdsUrl).then(ok => {
      toast(ok ? t('已复制 OPDS 订阅地址：{url}', { url: opdsUrl }) : t('复制失败'), ok ? 'success' : 'error');
    });
    return;
  }
  if (target.closest('#readerPrevBtn')) {
    return goToReaderPage(stepReaderIndex(readerState.currentIndex, total, readerState.mode, -1));
  }
  if (target.closest('#readerNextBtn')) {
    return goToReaderPage(stepReaderIndex(readerState.currentIndex, total, readerState.mode, 1));
  }
  if (target.closest('#readerJumpBtn')) return applyReaderJumpValue(dialog.querySelector('#readerJumpInput')?.value);
  const jumpPageBtn = target.closest('[data-reader-jump]');
  if (jumpPageBtn) return goToReaderPage(Number(jumpPageBtn.dataset.readerJump));
  const tapZone = target.closest('[data-reader-tap]');
  if (tapZone) {
    const key = tapZone.dataset.readerTap === 'left' ? 'ArrowLeft' : 'ArrowRight';
    return goToReaderPage(stepReaderByKey(key, readerState.currentIndex, total, readerState.mode));
  }
  if (target.closest('#readerPasswordSubmitBtn')) {
    submitReaderPasswordValue(dialog.querySelector('#readerPasswordInput')?.value, true);
  }
}

function handleReaderKeydown(dialog, e) {
  if (!readerState) return;
  const target = e.target;
  if (e.key === 'Enter' && (target?.id === 'readerJumpInput' || target?.id === 'readerPasswordInput')) {
    if (e.isComposing || e.keyCode === 229) return;
    e.preventDefault();
    if (target.id === 'readerJumpInput') applyReaderJumpValue(target.value);
    else submitReaderPasswordValue(target.value, false);
    return;
  }
  if (isEditableEventTarget(target)) return;
  const total = readerState.manifest?.pages?.length || 0;
  if (e.key === 'ArrowLeft' || e.key === 'ArrowRight') {
    e.preventDefault();
    goToReaderPage(stepReaderByKey(e.key, readerState.currentIndex, total, readerState.mode));
  } else if (e.key === ' ' || e.code === 'Space') {
    e.preventDefault();
    if (readerState.mode === 'vertical') {
      dialog.querySelector('#readerStage')?.scrollBy?.({ top: e.shiftKey ? -500 : 500, behavior: 'smooth' });
    } else {
      goToReaderPage(stepReaderIndex(readerState.currentIndex, total, readerState.mode, e.shiftKey ? -1 : 1));
    }
  } else if (e.key === 'g' || e.key === 'G') {
    e.preventDefault();
    const jump = dialog.querySelector('#readerJumpInput');
    jump?.focus?.();
    jump?.select?.();
  } else if (e.key === 'f' || e.key === 'F') {
    e.preventDefault();
    toggleReaderFullscreen();
  } else if (e.key === '+' || e.key === '=' || e.key === '-' || e.key === '0') {
    e.preventDefault();
    adjustReaderZoom(e.key === '0' ? 1 : (e.key === '-' ? -READER_ZOOM_STEP : READER_ZOOM_STEP), e.key === '0');
  }
}

function ensureReaderDialog() {
  if (readerDialogEl && readerDialogEl.isConnected) return readerDialogEl;
  readerDialogEl = createDialogShell({
    id: 'comicReaderDialog',
    className: 'artist-links-dialog reader-dialog',
    titleId: 'readerDialogTitle',
    lightDismiss: false,
    onClose: closeReaderModal,
    onInit: dialog => {
      dialog.addEventListener('click', e => handleReaderClick(dialog, e));
      dialog.addEventListener('input', e => {
        if (e.target?.id === 'readerPageSlider' && readerState?.manifest?.pages?.length) {
          goToReaderPage(Number(e.target.value || 1) - 1);
        }
      });
      dialog.addEventListener('keydown', e => handleReaderKeydown(dialog, e));
    },
  });
  return readerDialogEl;
}

export function closeReaderModal() {
  readerReq.cancel();
  releaseReaderPreloadResources();
  readerState = null;
  if (typeof document !== 'undefined' && document.fullscreenElement === readerDialogEl) {
    try { document.exitFullscreen?.().catch?.(() => {}); } catch (_) {}
  }
  closeModalDialog(readerDialogEl);
}

export function openReaderModal({ itemId = null, artistId = null, folder = '', title = '', password = '' } = {}) {
  if (typeof document === 'undefined' || !document.body) return null;
  void ensureMaintenanceStyles().catch(() => false);
  const prefs = loadReaderPrefs();
  readerState = {
    itemId: itemId != null ? Number(itemId) : null,
    artistId: artistId != null ? Number(artistId) : null,
    folder: String(folder || ''),
    title: String(title || t('沉浸阅读')),
    password: String(password || ''),
    mode: prefs.mode,
    zoom: prefs.zoom,
    manifest: null,
    currentIndex: 0,
    loading: true,
    error: '',
    unavailable: false,
    passwordRequired: false,
    token: 0,
  };
  const dialog = ensureReaderDialog();
  renderReaderChrome(dialog);
  openModalDialog(dialog);
  logUiAction('reader_open', {
    item_id: readerState.itemId, artist_id: readerState.artistId,
    folder: readerState.folder, mode: readerState.mode,
  });
  fetchReaderManifest();
  return dialog;
}

// ---- Pixiv Ugoira Canvas Player ----

function stopUgoiraLoop() {
  if (!ugoiraState) return;
  if (ugoiraState.rafId && typeof cancelAnimationFrame === 'function') {
    cancelAnimationFrame(ugoiraState.rafId);
  }
  if (ugoiraState.timerId) clearTimeout(ugoiraState.timerId);
  ugoiraState.rafId = 0;
  ugoiraState.timerId = 0;
  ugoiraState.lastTickAt = 0;
}

function toggleUgoiraPlayback() {
  if (!ugoiraState) return;
  ugoiraState.playing = !ugoiraState.playing;
  syncUgoiraControls();
  if (ugoiraState.playing) scheduleUgoiraTick();
  else stopUgoiraLoop();
}

function drawUgoiraFrame(index) {
  if (!ugoiraState || !ugoiraDialogEl) return;
  const frames = ugoiraState.payload?.frames || [];
  if (!frames.length) return;
  const idx = clampPageIndex(index, frames.length);
  ugoiraState.currentFrame = idx;
  const img = ugoiraState.images[idx];
  const canvas = ugoiraDialogEl.querySelector('#ugoiraCanvas');
  if (canvas && img && typeof canvas.getContext === 'function') {
    const w = Number(img.naturalWidth || img.width || 640);
    const h = Number(img.naturalHeight || img.height || 640);
    if (w > 0 && h > 0 && (canvas.width !== w || canvas.height !== h)) {
      canvas.width = w;
      canvas.height = h;
    }
    const ctx = canvas.getContext('2d');
    if (ctx && typeof ctx.drawImage === 'function') {
      ctx.clearRect(0, 0, canvas.width, canvas.height);
      ctx.drawImage(img, 0, 0, canvas.width, canvas.height);
    }
  }
  const slider = ugoiraDialogEl.querySelector('#ugoiraFrameSlider');
  if (slider) {
    slider.max = String(frames.length);
    slider.value = String(idx + 1);
  }
  const readout = ugoiraDialogEl.querySelector('#ugoiraFrameReadout');
  if (readout) {
    const totalSec = ((ugoiraState.payload.total_duration_ms || 0) / 1000).toFixed(2);
    const frameNum = idx + 1;
    readout.textContent = joinUiMeta([
      t('第 {current} / {total} 帧', { current: frameNum, total: frames.length }),
      `${frames[idx].delay_ms} ms`,
      `${totalSec} s`,
    ]);
  }
}

function syncUgoiraControls() {
  if (!ugoiraDialogEl || !ugoiraState) return;
  const toggleBtn = ugoiraDialogEl.querySelector('#ugoiraPlayPauseBtn');
  if (toggleBtn) {
    toggleBtn.textContent = ugoiraState.playing ? t('暂停') : t('播放');
    toggleBtn.setAttribute('aria-pressed', ugoiraState.playing ? 'true' : 'false');
  }
  ugoiraDialogEl.querySelectorAll('[data-ugoira-speed]')?.forEach?.(btn => {
    const active = Number(btn.dataset.ugoiraSpeed) === ugoiraState.speed;
    btn.classList.toggle('active', active);
    btn.setAttribute('aria-pressed', active ? 'true' : 'false');
  });
}

function scheduleUgoiraTick() {
  stopUgoiraLoop();
  if (!ugoiraState?.playing || !ugoiraState.payload?.frames?.length) return;
  const frames = ugoiraState.payload.frames;
  const step = () => {
    if (!ugoiraState?.playing || !ugoiraDialogEl?.open) {
      stopUgoiraLoop();
      return;
    }
    const nextIdx = advanceUgoiraFrame(ugoiraState.currentFrame, frames.length);
    drawUgoiraFrame(nextIdx);
    ugoiraState.timerId = setTimeout(step, computeUgoiraFrameDelay(frames[nextIdx], ugoiraState.speed));
  };
  ugoiraState.timerId = setTimeout(step, computeUgoiraFrameDelay(frames[ugoiraState.currentFrame], ugoiraState.speed));
}

function ensureUgoiraDialog() {
  if (ugoiraDialogEl && ugoiraDialogEl.isConnected) return ugoiraDialogEl;
  ugoiraDialogEl = createDialogShell({
    id: 'ugoiraPlayerDialog',
    className: 'artist-links-dialog ugoira-dialog',
    titleId: 'ugoiraDialogTitle',
    onClose: closeUgoiraPlayer,
    onInit: dialog => {
      dialog.addEventListener('click', e => {
        const target = e.target instanceof Element ? e.target : null;
        if (!target || !ugoiraState) return;
        if (target.closest('#ugoiraCloseBtn')) return closeUgoiraPlayer();
        if (target.closest('#ugoiraPlayPauseBtn')) return toggleUgoiraPlayback();
        const speedBtn = target.closest('[data-ugoira-speed]');
        if (speedBtn) {
          const speed = Number(speedBtn.dataset.ugoiraSpeed);
          if (UGOIRA_SPEEDS.includes(speed)) {
            ugoiraState.speed = speed;
            syncUgoiraControls();
            if (ugoiraState.playing) scheduleUgoiraTick();
          }
        }
      });
      dialog.addEventListener('input', e => {
        if (e.target?.id === 'ugoiraFrameSlider' && ugoiraState?.payload?.frames?.length) {
          drawUgoiraFrame(Number(e.target.value || 1) - 1);
          if (ugoiraState.playing) scheduleUgoiraTick();
        }
      });
      dialog.addEventListener('keydown', e => {
        if (!ugoiraState || isEditableEventTarget(e.target)) return;
        if (e.key === ' ' || e.code === 'Space') {
          e.preventDefault();
          toggleUgoiraPlayback();
        } else if (e.key === 'ArrowLeft' || e.key === 'ArrowRight') {
          const frames = ugoiraState.payload?.frames || [];
          if (!frames.length) return;
          e.preventDefault();
          ugoiraState.playing = false;
          stopUgoiraLoop();
          syncUgoiraControls();
          const next = (ugoiraState.currentFrame + (e.key === 'ArrowLeft' ? -1 : 1) + frames.length) % frames.length;
          drawUgoiraFrame(next);
        }
      });
    },
  });
  return ugoiraDialogEl;
}

export function closeUgoiraPlayer() {
  ugoiraReq.cancel();
  stopUgoiraLoop();
  for (const img of (ugoiraState?.images || [])) {
    if (img) {
      try { img.src = ''; } catch (_) {}
    }
  }
  ugoiraState = null;
  closeModalDialog(ugoiraDialogEl);
}

function loadUgoiraFrameImage(url) {
  return new Promise((resolve, reject) => {
    if (typeof Image !== 'function') {
      resolve({ width: 640, height: 640, naturalWidth: 640, naturalHeight: 640, src: url });
      return;
    }
    const img = new Image();
    img.decoding = 'async';
    img.onload = () => resolve(img);
    img.onerror = () => reject(new Error(t('动图帧加载失败')));
    img.src = url;
  });
}

async function hydrateUgoiraPlayer(item) {
  if (!ugoiraState || !ugoiraDialogEl) return;
  const req = ugoiraReq.next();
  const statusEl = ugoiraDialogEl.querySelector('#ugoiraStatusMsg');
  const controlsEl = ugoiraDialogEl.querySelector('#ugoiraControls');
  const canvasWrap = ugoiraDialogEl.querySelector('#ugoiraCanvasWrap');
  const setStatus = text => {
    if (!statusEl) return;
    statusEl.hidden = !text;
    statusEl.textContent = text || '';
  };

  setStatus(t('正在解析 Ugoira 动图帧序列'));
  try {
    const raw = await API.get(
      `/api/items/${encodeURIComponent(item.id)}/ugoira`,
      req.signal ? { signal: req.signal } : {},
    );
    if (!req.isCurrent() || !ugoiraState) return;
    const payload = normalizeUgoiraPayload(raw, item);
    if (!payload.is_ugoira || !payload.frames.length) {
      setStatus(t('当前文件不是有效的 Ugoira 动图'));
      return;
    }
    ugoiraState.payload = payload;
    ugoiraState.images = new Array(payload.frames.length).fill(null);

    let loaded = 0;
    let cursor = 0;
    const loadNext = async () => {
      while (cursor < payload.frames.length) {
        if (!req.isCurrent() || !ugoiraState) return;
        const idx = cursor++;
        try {
          const img = await loadUgoiraFrameImage(payload.frames[idx].url);
          if (!req.isCurrent() || !ugoiraState) return;
          ugoiraState.images[idx] = img;
          loaded += 1;
          setStatus(
            loaded < payload.frames.length
              ? t('正在加载动图帧 {loaded} / {total}', { loaded, total: payload.frames.length })
              : '',
          );
          if (idx === 0) {
            if (canvasWrap) canvasWrap.hidden = false;
            drawUgoiraFrame(0);
          }
        } catch (_) {
          loaded += 1;
        }
      }
    };
    const workerCount = Math.min(4, payload.frames.length);
    await Promise.all(Array.from({ length: workerCount }, () => loadNext()));
    if (!req.isCurrent() || !ugoiraState) return;

    if (canvasWrap) canvasWrap.hidden = false;
    if (controlsEl) controlsEl.hidden = false;
    setStatus('');
    drawUgoiraFrame(0);
    ugoiraState.playing = true;
    syncUgoiraControls();
    scheduleUgoiraTick();
  } catch (err) {
    if (isAbortError(err) || !req.isCurrent() || !ugoiraState) return;
    setStatus(
      isEndpointUnavailableError(err)
        ? t('当前后端暂未启用 Ugoira 播放器接口')
        : t('加载 Ugoira 动图失败：{detail}', { detail: err?.message || String(err) }),
    );
  } finally {
    req.release();
  }
}

export function openUgoiraPlayer(item) {
  if (typeof document === 'undefined' || !document.body) return null;
  if (!item || !item.id) {
    toast(t('缺少有效的作品信息'), 'warn');
    return null;
  }
  void ensureMaintenanceStyles().catch(() => false);
  ugoiraState = {
    item, payload: null, images: [], currentFrame: 0, playing: false, speed: 1, rafId: 0, timerId: 0, lastTickAt: 0,
  };
  const dialog = ensureUgoiraDialog();
  const speedBtns = UGOIRA_SPEEDS.map(sp => (
    `<button type="button" class="btn btn-segment btn-sm${sp === 1 ? ' active' : ''}"`
    + ` data-ugoira-speed="${sp}">${sp}x</button>`
  )).join('');
  dialog.innerHTML = dialogFrameHtml({
    titleId: 'ugoiraDialogTitle',
    title: String(item.file_name || `#${item.id}`),
    skipI18nTitle: true,
    closeId: 'ugoiraCloseBtn',
    closeLabel: t('关闭动图播放器'),
    bodyClass: 'ugoira-body',
    bodyHtml: `<div class="ugoira-status" id="ugoiraStatusMsg"></div>`
      + `<div class="ugoira-canvas-wrap" id="ugoiraCanvasWrap" hidden>`
      + `<canvas id="ugoiraCanvas" class="ugoira-canvas"></canvas></div>`
      + `<div class="ugoira-controls" id="ugoiraControls" hidden>`
      + `<button type="button" class="btn btn-primary btn-sm" id="ugoiraPlayPauseBtn">${escHtml(t('暂停'))}</button>`
      + `<div class="segment-group ugoira-speed-group" role="group" aria-label="${escHtml(t('播放倍速'))}">${speedBtns}</div>`
      + `<input type="range" id="ugoiraFrameSlider" class="ugoira-slider" min="1" max="1" value="1" aria-label="${escHtml(t('帧进度'))}">`
      + `<span class="ugoira-readout" id="ugoiraFrameReadout"></span></div>`,
  });
  openModalDialog(dialog);
  logUiAction('ugoira_open', { item_id: Number(item.id) });
  hydrateUgoiraPlayer(item);
  return dialog;
}
