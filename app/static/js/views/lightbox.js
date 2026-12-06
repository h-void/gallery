// Lightbox: zoom/pan/pinch/double-tap, media loading with video fallback
// chains, text/source rendering, and the single-item recycle-bin delete.

import { API, scheduleFolderRenamesRefresh } from '../api.js';
import { state, isActionBusy, setActionBusy } from '../store.js';
import {
  $, $$, escHtml, formatSize, copyText, downloadFileName, renderTagNamesHtml, joinUiMeta, fileExtensionLabel,
} from '../utils.js';
import { toast, logUiAction, collectUiLogContext, frontendErrorText } from '../logging.js';
import { t } from '../i18n.js';
import { syncFavoriteButtons, toggleItemFavorite, isGifItem, fileVersionParam, renderGrid, patchGridCard, jumpToTag } from './grid.js';
import { renderSidebar, renderToolbar, renderFolderTree, selectFolder, isGlobalSearchActive, syncClearSearch, loadItems } from './sidebar.js';
import { updateEditBar, invalidateDefaultGlobalEditTagCache } from './editbar.js';
import { selectArtist, syncBrowseUrl } from '../router.js';

const LIGHTBOX_ZOOM_MIN = 0.5;
const LIGHTBOX_ZOOM_MAX = 4;
const LIGHTBOX_ZOOM_STEP = 0.15;
export const LIGHTBOX_DOUBLE_CLICK_ZOOM = 2.5;
export const LIGHTBOX_DOUBLE_TAP_ZOOM = LIGHTBOX_DOUBLE_CLICK_ZOOM;
const LIGHTBOX_DOUBLE_TAP_DELAY_MS = 320;
const LIGHTBOX_DOUBLE_TAP_DISTANCE_PX = 36;
const LIGHTBOX_SWIPE_LOCK_PX = 14;
const LIGHTBOX_SWIPE_THRESHOLD_PX = 64;
const LIGHTBOX_SWIPE_VELOCITY_PX_MS = 0.45;
const LIGHTBOX_WHEEL_NAV_DELAY = 180;
const LIGHTBOX_VIDEO_FALLBACK_DELAY_MS = 12000;
const VIDEO_TRANSCODE_POLL_INTERVAL_MS = 1000;
const VIDEO_TRANSCODE_WAIT_TIMEOUT_MS = 120000;
const LIGHTBOX_CLOSE_MS = 150;
// Occluded or heavily throttled tabs can stop firing requestAnimationFrame
// entirely; without a fallback the lightbox then sits at display:flex with
// opacity 0 and pointer-events:auto — an invisible full-screen click shield.
const LIGHTBOX_OPEN_FALLBACK_MS = 120;
let lightboxCloseTimer = 0;
let lightboxOpenRaf = 0;
let lightboxOpenFallbackTimer = 0;
let lightboxTextAbortController = null;
let activeLightboxImageLoader = null;
let lightboxSwipe = null;
const lightboxArtistTagsById = new Map();

function cancelActiveLightboxImageLoader() {
  if (!activeLightboxImageLoader) return;
  const loader = activeLightboxImageLoader;
  activeLightboxImageLoader = null;
  loader.onload = null;
  loader.onerror = null;
  try { loader.src = ''; } catch (e) {}
}

function clearActiveLightboxImageLoader(loader) {
  if (activeLightboxImageLoader === loader) {
    activeLightboxImageLoader = null;
  }
}

function abortLightboxTextFetch() {
  if (lightboxTextAbortController) {
    lightboxTextAbortController.abort();
    lightboxTextAbortController = null;
  }
}

function markLightboxOpen(lightbox) {
  if (lightboxOpenRaf) {
    cancelAnimationFrame(lightboxOpenRaf);
    lightboxOpenRaf = 0;
  }
  if (lightboxOpenFallbackTimer) {
    clearTimeout(lightboxOpenFallbackTimer);
    lightboxOpenFallbackTimer = 0;
  }
  lightbox.classList.add('is-open');
}

function lightboxPreviewPlaceholderUrl(item) {
  if (!item || item.id === undefined || item.id === null) return '';
  const card = $(`#grid .card[data-id="${item.id}"]`);
  if (!card) return '';
  const thumb = card.querySelector('img.thumb');
  if (!thumb || thumb.classList.contains('failed')) return '';
  if (thumb.dataset.imageLoaded !== '1' && !(thumb.complete && thumb.naturalWidth > 0)) return '';
  return thumb.currentSrc || thumb.src || '';
}

function clearLightboxVideoFallbackTimer(video) {
  if (!video || !video.dataset.videoFallbackTimer) return;
  clearTimeout(Number(video.dataset.videoFallbackTimer));
  delete video.dataset.videoFallbackTimer;
}

function lightboxVideoLogData(video, extra = {}) {
  return collectUiLogContext(Object.assign({
    item_id: video.dataset.itemId || '',
    file_name: video.dataset.fileName || '',
    file_path: video.dataset.filePath || '',
    current_src: video.currentSrc || video.src || '',
    hls_tried: video.dataset.hlsTried === '1',
    compatible_tried: video.dataset.compatibleTried === '1',
    network_state: video.networkState,
    ready_state: video.readyState,
    error_code: video.error ? video.error.code : 0,
    error_message: video.error ? video.error.message : '',
  }, extra));
}

function logLightboxVideoEvent(event, video, extra = {}) {
  if (!video || !video.dataset.filePath) return;
  logUiAction(event, lightboxVideoLogData(video, extra));
}

function switchLightboxVideoToTranscode(video, reason) {
  if (!video || !video.dataset.filePath) return false;
  if (!video.dataset.transcodeSrc || video.dataset.transcodeTried === '1') return false;
  clearLightboxVideoFallbackTimer(video);
  video.dataset.transcodeTried = '1';
  logLightboxVideoEvent('video_transcode_start', video, {reason});
  startLightboxVideoTranscode(video);
  return true;
}

function switchLightboxVideoToCompatible(video, reason) {
  if (!video || !video.dataset.filePath) return false;
  const compatibleSrc = video.dataset.compatibleSrc || '';
  if (!compatibleSrc || video.dataset.compatibleTried === '1') return false;
  const wasPlaying = !video.paused && !video.ended;
  clearLightboxVideoFallbackTimer(video);
  video.dataset.compatibleTried = '1';
  logLightboxVideoEvent('video_fallback_start', video, {reason});
  video.src = compatibleSrc;
  video.load();
  if (wasPlaying && video.play) {
    video.play().catch(error => {
      logLightboxVideoEvent('video_fallback_play_rejected', video, {message: frontendErrorText(error)});
    });
  }
  return true;
}

function shouldPreferCompatibleVideoStream() {
  const ua = navigator.userAgent || '';
  const vendor = navigator.vendor || '';
  const isIOS = /iPad|iPhone|iPod/.test(ua) || (navigator.platform === 'MacIntel' && navigator.maxTouchPoints > 1);
  const isSafari = /Safari/.test(ua) && /Apple/.test(vendor) && !/Chrome|CriOS|FxiOS|Edg|OPR|Android/.test(ua);
  return isIOS || isSafari;
}

function shouldUseVideoHls() {
  return shouldPreferCompatibleVideoStream();
}

function setLightboxVideoStatus(text) {
  const info = $('#lightboxInfo');
  if (!info) return;
  const status = info.querySelector('[data-video-status]');
  if (status) status.textContent = text || '';
}

async function waitForVideoTranscode(video, token) {
  const deadline = performance.now() + VIDEO_TRANSCODE_WAIT_TIMEOUT_MS;
  while (performance.now() < deadline) {
    if (token !== video.dataset.loadToken || !video.dataset.transcodeStatusSrc) return null;
    const status = await API.get(video.dataset.transcodeStatusSrc);
    if (token !== video.dataset.loadToken) return null;
    if (status.status === 'ready') return status;
    if (status.status === 'error') {
      throw new Error(status.message || status.error || 'video transcode failed');
    }
    await new Promise(resolve => setTimeout(resolve, VIDEO_TRANSCODE_POLL_INTERVAL_MS));
  }
  if (token !== video.dataset.loadToken) return null;
  throw new Error('video transcode timed out');
}

async function startLightboxVideoTranscode(video) {
  if (!video || !video.dataset.filePath || !video.dataset.transcodeStatusSrc) return;
  const token = video.dataset.loadToken || '';
  const transcodeStartedAt = performance.now();
  try {
    setLightboxVideoStatus('正在为 Safari 准备视频');
    let status = await API.get(video.dataset.transcodeStatusSrc);
    if (token !== video.dataset.loadToken) return;
    if (status.status !== 'ready') {
      await API.post(video.dataset.transcodeSrc);
      if (token !== video.dataset.loadToken) return;
      status = await waitForVideoTranscode(video, token);
      if (!status) return;
    }
    if (status.status !== 'ready') {
      throw new Error(status.error || 'video transcode did not finish');
    }
    video.src = video.dataset.transcodedSrc;
    video.load();
    setLightboxVideoStatus('Safari 视频准备完成');
    logLightboxVideoEvent('video_transcode_ready', video, {
      key: status.key || '',
      elapsed_ms: Math.round(performance.now() - transcodeStartedAt)
    });
  } catch (error) {
    if (token !== video.dataset.loadToken) return;
    setLightboxVideoStatus('Safari 视频准备失败，正在尝试兼容流');
    logLightboxVideoEvent('video_transcode_error', video, {
      message: frontendErrorText(error),
      elapsed_ms: Math.round(performance.now() - transcodeStartedAt)
    });
    if (!switchLightboxVideoToCompatible(video, 'transcode_error')) {
      showLightboxVideoFailure(video, 'transcode_error');
    }
  }
}

function showLightboxVideoFailure(video, reason) {
  if (!video || !video.dataset.filePath) return;
  setLightboxVideoStatus('视频加载失败：文件不可访问或格式不受支持');
  logLightboxVideoEvent('video_terminal_error', video, {reason});
}

function handleLightboxVideoReadinessFailure(video, reason) {
  if (video && video.dataset.hlsTried === '1' && video.dataset.transcodeTried !== '1') {
    return switchLightboxVideoToTranscode(video, reason);
  }
  if (video && reason !== 'media_error') {
    logLightboxVideoEvent('video_stream_waiting', video, {reason});
    return false;
  }
  if (switchLightboxVideoToCompatible(video, reason)) return true;
  showLightboxVideoFailure(video, reason);
  return false;
}

function scheduleLightboxVideoFallback(video) {
  clearLightboxVideoFallbackTimer(video);
  if (!video || (!video.dataset.compatibleSrc && !video.dataset.transcodeSrc)) return;
  if (video.dataset.compatibleTried === '1' || video.dataset.transcodeTried === '1') return;
  video.dataset.videoFallbackTimer = String(setTimeout(() => {
    delete video.dataset.videoFallbackTimer;
    if (!video.isConnected || video.style.display === 'none' || !video.dataset.filePath) return;
    if (video.readyState < 3) {
      handleLightboxVideoReadinessFailure(video, 'canplay_timeout');
    }
  }, LIGHTBOX_VIDEO_FALLBACK_DELAY_MS));
}

export function bindLightboxVideoDiagnostics() {
  const video = $('#lightboxVideo');
  if (!video || video.dataset.diagnosticsBound === '1') return;
  video.dataset.diagnosticsBound = '1';
  video.addEventListener('loadstart', () => {
    logLightboxVideoEvent('video_loadstart', video);
  });
  video.addEventListener('loadedmetadata', () => {
    logLightboxVideoEvent('video_loadedmetadata', video, {
      duration: Number.isFinite(video.duration) ? Number(video.duration.toFixed(3)) : null,
      video_width: video.videoWidth || 0,
      video_height: video.videoHeight || 0,
    });
  });
  video.addEventListener('canplay', () => {
    clearLightboxVideoFallbackTimer(video);
    logLightboxVideoEvent('video_canplay', video, {
      video_width: video.videoWidth || 0,
      video_height: video.videoHeight || 0,
    });
  });
  video.addEventListener('stalled', () => {
    logLightboxVideoEvent('video_stalled', video);
    if (video.readyState < 1) handleLightboxVideoReadinessFailure(video, 'stalled_before_metadata');
  });
  video.addEventListener('error', () => {
    clearLightboxVideoFallbackTimer(video);
    logLightboxVideoEvent('video_error', video);
    if (video.dataset.compatibleTried === '1') {
      showLightboxVideoFailure(video, 'media_error');
      return;
    }
    handleLightboxVideoReadinessFailure(video, 'media_error');
  });
}

// S5: the lightbox is a real modal. role="dialog" + aria-modal="true" declare
// the boundary; while it is open the background chrome (header + main) is made
// inert so background controls leave both the Tab order and the accessibility
// tree. The lightbox itself and toasts (body children) stay live, and the
// mobile filter drawer keeps managing the sidebar's own inert attribute.
let lightboxBackgroundInert = false;

function setLightboxBackgroundInert(on) {
  const targets = ['#appHeader', 'main']
    .map(selector => document.querySelector(selector))
    .filter(Boolean);
  if (on) {
    targets.forEach(el => {
      if (!el.hasAttribute('inert')) el.setAttribute('inert', '');
    });
    lightboxBackgroundInert = true;
  } else if (lightboxBackgroundInert) {
    targets.forEach(el => el.removeAttribute('inert'));
    lightboxBackgroundInert = false;
  }
}

// The dialog name follows the current media so screen-reader users hear which
// file they are looking at, including while navigating with the lightbox nav.
function syncLightboxAccessibleName(item) {
  const lightbox = $('#lightbox');
  if (!lightbox) return;
  const name = item && (item.file_name || '').trim();
  lightbox.setAttribute('aria-label', name ? t('{name} 预览', {name}) : '预览');
}

export function openLightbox(idx) {
  const selected = state.allItems[idx];
  const items = lightboxItems();
  if (items.length === 0) return;
  const nextIndex = selected ? items.findIndex(item => item.id === selected.id) : -1;
  if (nextIndex < 0) return;
  state.lastFocusedBeforeLightbox = document.activeElement;
  state.lightboxIndex = nextIndex;
  resetLightboxTransform();
  showLightboxImage(items);
  const lightbox = $('#lightbox');
  if (lightboxCloseTimer) {
    clearTimeout(lightboxCloseTimer);
    lightboxCloseTimer = 0;
  }
  lightbox.style.display = 'flex';
  lightbox.classList.remove('is-closing');
  document.body.classList.add('lightbox-open');
  setLightboxBackgroundInert(true);
  // Trigger the §3.4 open animation on the next frame so the transition runs
  // from the .98 / opacity:0 resting state to .is-open. The timeout is the
  // rAF-stalled fallback: whichever runs first wins, the second is a no-op.
  if (lightboxOpenRaf) {
    cancelAnimationFrame(lightboxOpenRaf);
    lightboxOpenRaf = 0;
  }
  if (lightboxOpenFallbackTimer) {
    clearTimeout(lightboxOpenFallbackTimer);
    lightboxOpenFallbackTimer = 0;
  }
  lightboxOpenRaf = requestAnimationFrame(() => {
    markLightboxOpen(lightbox);
  });
  lightboxOpenFallbackTimer = setTimeout(() => {
    markLightboxOpen(lightbox);
  }, LIGHTBOX_OPEN_FALLBACK_MS);
  document.addEventListener('keydown', onLightboxKey);
  // Move focus into the dialog for keyboard/screen-reader users.
  const closeBtn = $('#lightbox .close');
  if (closeBtn && typeof closeBtn.focus === 'function') {
    try { closeBtn.focus(); } catch (e) {}
  }
}

let cachedLightboxAllItemsRef = null;
let cachedLightboxAllItemsLen = -1;
let cachedLightboxItemsList = [];

export function lightboxItems() {
  const all = state.allItems || [];
  if (all === cachedLightboxAllItemsRef && all.length === cachedLightboxAllItemsLen) {
    return cachedLightboxItemsList;
  }
  cachedLightboxAllItemsRef = all;
  cachedLightboxAllItemsLen = all.length;
  cachedLightboxItemsList = all.filter(isLightboxItem);
  return cachedLightboxItemsList;
}

export function isLightboxItem(item) {
  const mediaType = item.media_type || (item.is_archive ? 'archive' : 'image');
  return mediaType === 'image' || mediaType === 'video' || mediaType === 'source' || mediaType === 'text';
}

export function toggleLightboxCaption(force) {
  const lightbox = $('#lightbox');
  if (!lightbox) return;
  const isHidden = lightbox.classList.contains('caption-hidden');
  const nextHidden = typeof force === 'boolean' ? !force : !isHidden;
  lightbox.classList.toggle('caption-hidden', nextHidden);
  const toggleBtn = $('#lightboxInfoToggleBtn');
  if (toggleBtn) {
    toggleBtn.classList.toggle('active', !nextHidden);
    toggleBtn.setAttribute('aria-pressed', String(!nextHidden));
  }
}

const LIGHTBOX_PRELOAD_LIMIT = 4;
const lightboxPreloadCache = new Map();
let lightboxPreloadGeneration = 0;
let lightboxPreloadActive = null;
const lightboxPreloadQueue = [];

// Full cancel: dropping queued entries and aborting the in-flight fetch keeps
// a fast close (or a fast arrow run) from leaving neighbor downloads running
// against the media share.
function cancelLightboxPreloadWork() {
  lightboxPreloadGeneration += 1;
  if (lightboxPreloadActive) {
    const {img} = lightboxPreloadActive;
    img.onload = null;
    img.onerror = null;
    try { img.src = ''; } catch (e) {}
    lightboxPreloadActive = null;
  }
  lightboxPreloadQueue.length = 0;
}

export function clearLightboxPreloadCache() {
  cancelLightboxPreloadWork();
  lightboxPreloadCache.clear();
}

function finishLightboxPreload(entry, img, loaded) {
  if (lightboxPreloadActive && lightboxPreloadActive.img === img) lightboxPreloadActive = null;
  if (entry.generation === lightboxPreloadGeneration && loaded) {
    lightboxPreloadCache.set(entry.url, img);
    if (lightboxPreloadCache.size > LIGHTBOX_PRELOAD_LIMIT) {
      const firstKey = lightboxPreloadCache.keys().next().value;
      lightboxPreloadCache.delete(firstKey);
    }
  }
  pumpLightboxPreloadQueue();
}

function pumpLightboxPreloadQueue() {
  if (lightboxPreloadActive) return;
  while (lightboxPreloadQueue.length) {
    const entry = lightboxPreloadQueue.shift();
    if (entry.generation !== lightboxPreloadGeneration) continue;
    if (lightboxPreloadCache.has(entry.url)) continue;
    const img = new Image();
    img.decoding = 'async';
    img.fetchPriority = 'low';
    lightboxPreloadActive = {url: entry.url, img};
    img.onload = () => finishLightboxPreload(entry, img, true);
    img.onerror = () => finishLightboxPreload(entry, img, false);
    img.src = entry.url;
    return;
  }
}

// Neighbor originals (images only) queue behind the current image's decode:
// steady-state concurrency stays at one fetch, repeats are deduplicated, and
// the list ends clamp instead of wrap so the first/last item preloads exactly
// one neighbor.
export function preloadAdjacentLightboxMedia(items, currentIndex) {
  if (!Array.isArray(items) || items.length <= 1) return;
  cancelLightboxPreloadWork();
  const generation = lightboxPreloadGeneration;
  for (const delta of [1, -1]) {
    const targetIdx = Math.min(items.length - 1, Math.max(0, currentIndex + delta));
    if (targetIdx === currentIndex) continue;
    const targetItem = items[targetIdx];
    if (!targetItem) continue;
    const mediaType = targetItem.media_type || (targetItem.is_archive ? 'archive' : 'image');
    if (mediaType !== 'image' || isGifItem(targetItem)) continue;
    const url = API.fileUrl(targetItem.file_path, fileVersionParam(targetItem));
    if (lightboxPreloadCache.has(url)) continue;
    if (lightboxPreloadQueue.some(queued => queued.url === url)) continue;
    lightboxPreloadQueue.push({url, generation});
  }
  if (generation === lightboxPreloadGeneration) pumpLightboxPreloadQueue();
}

export function showLightboxImage(items) {
  const item = items[state.lightboxIndex];
  if (!item) return;
  syncLightboxAccessibleName(item);
  const loadToken = ++state.lightboxLoadToken;
  const activeIndex = state.lightboxIndex;
  cancelActiveLightboxImageLoader();
  cancelLightboxPreloadWork();
  const scheduleAdjacentPreload = () => {
    if (loadToken !== state.lightboxLoadToken) return;
    preloadAdjacentLightboxMedia(items, activeIndex);
  };
  const mediaType = item.media_type || 'image';
  const lightbox = $('#lightbox');
  lightbox.classList.toggle('text-mode', mediaType === 'text');
  const toggleBtn = $('#lightboxInfoToggleBtn');
  if (toggleBtn) {
    const isHidden = lightbox.classList.contains('caption-hidden');
    toggleBtn.classList.toggle('active', !isHidden);
    toggleBtn.setAttribute('aria-pressed', String(!isHidden));
  }
  const fileUrl = API.fileUrl(item.file_path, fileVersionParam(item));
  const displayFileUrl = fileUrl;
  const placeholderUrl = mediaType === 'image' && !isGifItem(item) ? lightboxPreviewPlaceholderUrl(item) : '';
  const img = $('#lightboxImg');
  const video = $('#lightboxVideo');
  const file = $('#lightboxFile');
  img.onload = null;
  img.onerror = null;
  img.style.display = 'none';
  img.classList.remove('ready', 'failed', 'placeholder');
  img.classList.add('loading');
  img.removeAttribute('src');
  img.alt = item.file_name || '';
  delete img.dataset.fallbackSrc;
  video.style.display = 'none';
  file.style.display = 'none';
  const textEl = $('#lightboxText');
  if (textEl) { textEl.style.display = 'none'; textEl.replaceChildren(); }
  abortLightboxTextFetch();
  clearLightboxVideoFallbackTimer(video);
  video.pause();
  video.removeAttribute('src');
  delete video.dataset.itemId;
  delete video.dataset.fileName;
  delete video.dataset.filePath;
  delete video.dataset.originalSrc;
  delete video.dataset.hlsSrc;
  delete video.dataset.hlsTried;
  delete video.dataset.compatibleSrc;
  delete video.dataset.compatibleTried;
  delete video.dataset.transcodeSrc;
  delete video.dataset.transcodeStatusSrc;
  delete video.dataset.transcodedSrc;
  delete video.dataset.transcodeTried;
  delete video.dataset.loadToken;
  video.load();

  let preloadDeferredToLoader = false;
  if (mediaType === 'video') {
    img.classList.remove('loading');
    video.dataset.itemId = String(item.id);
    video.dataset.fileName = item.file_name || '';
    video.dataset.filePath = item.file_path || '';
    video.dataset.loadToken = String(loadToken);
    video.dataset.originalSrc = API.streamUrl(item.file_path);
    video.dataset.hlsSrc = API.videoHlsUrl(item.file_path);
    video.dataset.compatibleSrc = API.videoCompatibleUrl(item.file_path);
    video.dataset.transcodeSrc = API.videoTranscodeUrl(item.file_path);
    video.dataset.transcodeStatusSrc = API.videoTranscodeStatusUrl(item.file_path);
    video.dataset.transcodedSrc = API.videoTranscodedUrl(item.file_path);
    const useHlsStream = shouldUseVideoHls();
    video.dataset.hlsTried = '0';
    video.dataset.compatibleTried = '0';
    video.dataset.transcodeTried = '0';
    if (useHlsStream) {
      video.dataset.hlsTried = '1';
      video.src = video.dataset.hlsSrc;
      video.load();
      scheduleLightboxVideoFallback(video);
      logLightboxVideoEvent('video_hls_start', video, {reason: 'apple_webkit'});
    } else {
      video.src = video.dataset.originalSrc;
      video.load();
      scheduleLightboxVideoFallback(video);
    }
    video.style.display = '';
  } else if (mediaType === 'source') {
    img.classList.remove('loading');
    const sourceExt = fileExtensionLabel(item.file_name || item.file_path, 'SRC');
    file.innerHTML = `<div class="source-mark" data-i18n-skip>${escHtml(sourceExt)}</div><div data-i18n-skip>${escHtml(item.file_name)}</div><small>${formatSize(item.file_size)}</small>`;
    file.style.display = 'flex';
    if (typeof Image === 'function' && /\.(psd|psb|clip)$/i.test(item.file_name || item.file_path || '')) {
      preloadDeferredToLoader = true;
      const sourcePreviewUrl = API.previewUrl(item.file_path, fileVersionParam(item), 2048);
      const sourceLoader = new Image();
      sourceLoader.decoding = 'async';
      sourceLoader.fetchPriority = 'high';
      activeLightboxImageLoader = sourceLoader;
      sourceLoader.onload = () => {
        clearActiveLightboxImageLoader(sourceLoader);
        if (loadToken !== state.lightboxLoadToken) return;
        file.style.display = 'none';
        img.src = sourcePreviewUrl;
        img.classList.remove('loading', 'failed', 'placeholder');
        img.classList.add('ready');
        img.style.display = '';
        if (sourceLoader.naturalWidth > 0 && sourceLoader.naturalHeight > 0) {
          item.width = item.width || sourceLoader.naturalWidth;
          item.height = item.height || sourceLoader.naturalHeight;
          const specsEl = $('#lightboxMetaSpecs');
          if (specsEl) {
            const nextSpecs = formatLightboxSpecs(item, sourceLoader.naturalWidth, sourceLoader.naturalHeight);
            specsEl.textContent = nextSpecs;
            specsEl.hidden = !nextSpecs;
          }
        }
        scheduleAdjacentPreload();
      };
      sourceLoader.onerror = () => {
        clearActiveLightboxImageLoader(sourceLoader);
        scheduleAdjacentPreload();
      };
      sourceLoader.src = sourcePreviewUrl;
    }
  } else if (mediaType === 'text') {
    img.classList.remove('loading');
    const textEl = $('#lightboxText');
    textEl.innerHTML = `<div class="lightbox-text-loading">读取中</div>`;
    textEl.style.display = 'flex';
    if (lightboxTextAbortController) {
      lightboxTextAbortController.abort();
    }
    lightboxTextAbortController = typeof AbortController === 'function' ? new AbortController() : null;
    const textFetchOptions = lightboxTextAbortController ? {signal: lightboxTextAbortController.signal} : {};
    API.get(API.textUrl(item.file_path), textFetchOptions)
      .then(data => {
        if (loadToken !== state.lightboxLoadToken) return;
        const truncNote = data.truncated ? `<div class="lightbox-text-truncated">${t('仅显示部分内容，文件共 {size}', {size: formatSize(data.size)})}</div>` : '';
        textEl.innerHTML = `<pre class="lightbox-text-pre">${escHtml(data.content)}</pre>${truncNote}`;
      })
      .catch(() => {
        if (loadToken !== state.lightboxLoadToken) return;
        textEl.innerHTML = `<div class="lightbox-text-loading">读取失败</div>`;
      });
  } else {
    preloadDeferredToLoader = true;
    if (displayFileUrl !== fileUrl) img.dataset.fallbackSrc = fileUrl;
    const revealLoadedImage = (src) => {
      if (loadToken !== state.lightboxLoadToken) return;
      activeLightboxImageLoader = null;
      img.src = src;
      const reveal = () => {
        if (loadToken !== state.lightboxLoadToken) return;
        img.classList.remove('loading', 'failed', 'placeholder');
        img.classList.add('ready');
        img.style.display = '';
        if (img.naturalWidth > 0 && img.naturalHeight > 0) {
          item.width = item.width || img.naturalWidth;
          item.height = item.height || img.naturalHeight;
          const specsEl = $('#lightboxMetaSpecs');
          if (specsEl) {
            const nextSpecs = formatLightboxSpecs(item, img.naturalWidth, img.naturalHeight);
            specsEl.textContent = nextSpecs;
            specsEl.hidden = !nextSpecs;
          }
        }
        scheduleAdjacentPreload();
      };
      if (img.decode) {
        img.decode().then(reveal).catch(reveal);
      } else {
        reveal();
      }
    };
    const loadFallbackImage = (fallbackSrc) => {
      if (loadToken !== state.lightboxLoadToken) return;
      cancelActiveLightboxImageLoader();
      const fallbackLoader = new Image();
      fallbackLoader.decoding = 'async';
      fallbackLoader.fetchPriority = 'high';
      activeLightboxImageLoader = fallbackLoader;
      fallbackLoader.onload = () => revealLoadedImage(fallbackSrc);
      fallbackLoader.onerror = () => {
        clearActiveLightboxImageLoader(fallbackLoader);
        if (loadToken !== state.lightboxLoadToken) return;
        img.classList.remove('loading', 'ready', 'placeholder');
        img.classList.add('failed');
        if (!placeholderUrl) img.style.display = '';
        scheduleAdjacentPreload();
      };
      fallbackLoader.src = fallbackSrc;
    };
    const preloaded = lightboxPreloadCache.get(displayFileUrl);
    if (preloaded && preloaded.complete && preloaded.naturalWidth > 0) {
      revealLoadedImage(displayFileUrl);
    } else {
      const loader = new Image();
      loader.decoding = 'async';
      loader.fetchPriority = 'high';
      activeLightboxImageLoader = loader;
      loader.onload = () => revealLoadedImage(displayFileUrl);
      loader.onerror = () => {
        clearActiveLightboxImageLoader(loader);
        if (loadToken !== state.lightboxLoadToken) return;
        if (img.dataset.fallbackSrc) {
          const fallbackSrc = img.dataset.fallbackSrc;
          delete img.dataset.fallbackSrc;
          loadFallbackImage(fallbackSrc);
          return;
        }
        img.classList.remove('loading', 'ready', 'placeholder');
        img.classList.add('failed');
        if (!placeholderUrl) img.style.display = '';
        scheduleAdjacentPreload();
      };
      if (placeholderUrl) {
        img.src = placeholderUrl;
        img.classList.remove('loading', 'failed');
        img.classList.add('ready', 'placeholder');
        img.style.display = '';
      }
      loader.src = displayFileUrl;
    }
  }
  applyLightboxZoom();
  const download = $('#lightboxDownloadBtn');
  download.href = fileUrl;
  download.download = downloadFileName(item);
  download.setAttribute('aria-label', t('下载 {name}', {name: item.file_name}));
  const favoriteBtn = $('#lightboxFavoriteBtn');
  favoriteBtn.dataset.favorite = String(item.id);
  syncFavoriteButtons(item);
  const deleteBtn = $('#lightboxDeleteBtn');
  if (deleteBtn) {
    deleteBtn.dataset.filePath = item.file_path;
    deleteBtn.dataset.itemId = String(item.id);
    deleteBtn.dataset.fileName = item.file_name || '';
    resetLightboxDeleteBtn(deleteBtn);
  }
  const copyPath = item.real_file_path || item.file_path;
  const normFile = String(copyPath || '').replace(/\\/g, '/');
  const normArtist = String(item.artist_path || state.currentArtist?.path || '').replace(/\\/g, '/').replace(/\/+$/, '');
  const lastSlash = normFile.lastIndexOf('/');
  let itemFolderRel = item.folder_name || '';
  if (lastSlash > 0 && normArtist && normFile.slice(0, lastSlash).startsWith(normArtist + '/')) {
    itemFolderRel = normFile.slice(normArtist.length + 1, lastSlash);
  } else if (lastSlash > 0 && normArtist && normFile.slice(0, lastSlash) === normArtist) {
    itemFolderRel = '';
  }
  const canJumpFolder = Boolean(itemFolderRel && (state.activeFolder !== itemFolderRel || isGlobalSearchActive()));
  const jumpFolderBtnHtml = canJumpFolder
    ? `<button type="button" class="btn btn-ghost btn-sm lightbox-folder-jump" id="lightboxFolderJumpBtn" data-jump-folder="${escHtml(itemFolderRel)}" data-jump-artist="${item.artist_id || ''}" title="${t('定位到所在文件夹')}">${t('定位文件夹')}</button>`
    : '';
  const nonLightboxLoaded = Math.max(0, (state.allItems ? state.allItems.length : 0) - items.length);
  const totalCount = state.hasMoreItems && Number(state.itemsTotal) > items.length
    ? Math.max(items.length, Number(state.itemsTotal) - nonLightboxLoaded)
    : items.length;
  const indexBadgeHtml = items.length > 0
    ? `<span class="lightbox-meta-index" data-i18n-skip>${state.lightboxIndex + 1} / ${totalCount}</span>`
    : '';
  const initialSpecs = formatLightboxSpecs(item);
  const specsBadgeHtml = `<span class="lightbox-meta-specs" id="lightboxMetaSpecs" data-i18n-skip${initialSpecs ? '' : ' hidden'}>${escHtml(initialSpecs)}</span>`;
  const lightboxMeta = [
    indexBadgeHtml,
    `<span class="lightbox-meta-tags">${renderTagNamesHtml(item.tags)}</span>`,
    item.date ? `<span class="lightbox-meta-date">${escHtml(item.date)}</span>` : '<span class="lightbox-meta-date"></span>',
    specsBadgeHtml,
    item.file_name ? `<span class="lightbox-meta-name" data-i18n-skip>${escHtml(item.file_name)}</span>` : '',
  ];
  $('#lightboxPath').innerHTML = `
    <button type="button" class="btn lightbox-path-panel" data-i18n-skip data-copy-path="${escHtml(copyPath)}" title="${escHtml(copyPath)}">${escHtml(item.display_file_path || item.real_file_path || item.file_path)}</button>${jumpFolderBtnHtml}
  `;
  $('#lightboxInfo').innerHTML = `
    ${lightboxMeta.filter(part => part).join('')}
    ${mediaType === 'video' ? '<span class="lightbox-meta-status" data-video-status></span>' : ''}
  `;
  const pathButton = $('#lightboxPath .lightbox-path-panel');
  if (pathButton) {
    pathButton.addEventListener('click', async e => {
      e.stopPropagation();
      const ok = await copyText(pathButton.dataset.copyPath || '');
      toast(ok ? '真实路径已复制' : '复制路径失败', ok ? 'success' : 'error');
    });
  }
  const jumpFolderBtn = $('#lightboxFolderJumpBtn');
  if (jumpFolderBtn) {
    jumpFolderBtn.addEventListener('click', async e => {
      e.stopPropagation();
      const targetFolder = jumpFolderBtn.dataset.jumpFolder || '';
      const targetArtistId = Number(jumpFolderBtn.dataset.jumpArtist || 0);
      if (!targetFolder) return;
      const wasGlobalSearch = isGlobalSearchActive();
      closeLightbox();
      if (wasGlobalSearch) state.searchScope = 'auto';
      if (targetArtistId > 0 && (!state.currentArtist || Number(state.currentArtist.id) !== targetArtistId)) {
        const switched = await selectArtist(targetArtistId, {loadItems: false});
        if (!switched) return;
      } else if (wasGlobalSearch) {
        state.activeRole = null;
        state.activeMedia = null;
        state.duplicatesOnly = false;
        state.globalTagName = '';
        renderSidebar();
        renderToolbar();
      }
      selectFolder(targetFolder);
    });
  }
  bindLightboxInPlaceEditing(item);
  syncLightboxZoomBadge();
  if (!preloadDeferredToLoader) {
    scheduleAdjacentPreload();
  }
}

function formatLightboxSpecs(item, naturalW = 0, naturalH = 0) {
  if (!item) return '';
  const w = Number(naturalW) > 0 ? Number(naturalW) : Number(item.width || 0);
  const h = Number(naturalH) > 0 ? Number(naturalH) : Number(item.height || 0);
  const size = Number(item.file_size || 0);
  const parts = [];
  if (w > 0 && h > 0) parts.push(`${w} × ${h}`);
  if (size > 0) parts.push(formatSize(size));
  return joinUiMeta(parts);
}

let lightboxJustPanned = false;
let lightboxJustPannedTimer = 0;

export function consumeLightboxJustPanned() {
  if (!lightboxJustPanned) return false;
  lightboxJustPanned = false;
  if (lightboxJustPannedTimer) {
    clearTimeout(lightboxJustPannedTimer);
    lightboxJustPannedTimer = 0;
  }
  return true;
}

function syncLightboxZoomBadge() {
  const info = $('#lightboxInfo');
  if (!info) return;
  let badge = $('#lightboxZoomResetBtn');
  const zoomed = Math.abs((state.lightboxZoom || 1) - 1) > 0.01;
  if (!zoomed) {
    if (badge) badge.remove();
    return;
  }
  if (!badge) {
    badge = document.createElement('button');
    badge.type = 'button';
    badge.id = 'lightboxZoomResetBtn';
    badge.className = 'btn btn-ghost btn-sm lightbox-zoom-reset';
    badge.title = t('点击重置缩放 (100%)');
    badge.addEventListener('click', e => {
      e.stopPropagation();
      resetLightboxTransform();
    });
    info.prepend(badge);
  }
  badge.textContent = `${Math.round(state.lightboxZoom * 100)}%`;
}

export function applyLightboxZoom() {
  const img = $('#lightboxImg');
  if (!img) return;
  img.classList.toggle('panning', Boolean(state.lightboxPanActive));
  Object.assign(img.style, {
    transform: `translate(${state.lightboxPanX}px, ${state.lightboxPanY}px) scale(${state.lightboxZoom})`,
    cursor: state.lightboxZoom > 1 ? 'grab' : 'default',
  });
  syncLightboxZoomBadge();
}

export function clampLightboxZoom(value) {
  const parsed = Number(value);
  if (!Number.isFinite(parsed)) return 1;
  return Math.max(LIGHTBOX_ZOOM_MIN, Math.min(LIGHTBOX_ZOOM_MAX, Number(parsed.toFixed(2))));
}

function clampLightboxPan() {
  if (state.lightboxZoom <= 1) {
    state.lightboxPanX = 0;
    state.lightboxPanY = 0;
    return;
  }
  const img = $('#lightboxImg');
  const stage = $('#lightboxStage');
  const viewW = (stage && stage.clientWidth) || (typeof window !== 'undefined' && window.innerWidth) || 0;
  const viewH = (stage && stage.clientHeight) || (typeof window !== 'undefined' && window.innerHeight) || 0;
  const baseW = (img && (img.clientWidth || img.offsetWidth)) || viewW;
  const baseH = (img && (img.clientHeight || img.offsetHeight)) || viewH;
  if (baseW > 0 && viewW > 0) {
    const maxPanX = Math.max(0, Math.ceil((baseW * state.lightboxZoom - viewW) / 2));
    state.lightboxPanX = Math.max(-maxPanX, Math.min(maxPanX, state.lightboxPanX));
  }
  if (baseH > 0 && viewH > 0) {
    const maxPanY = Math.max(0, Math.ceil((baseH * state.lightboxZoom - viewH) / 2));
    state.lightboxPanY = Math.max(-maxPanY, Math.min(maxPanY, state.lightboxPanY));
  }
}

export function setLightboxZoom(value) {
  state.lightboxZoom = clampLightboxZoom(value);
  if (state.lightboxZoom <= 1) {
    state.lightboxPanX = 0;
    state.lightboxPanY = 0;
    state.lightboxPanActive = false;
  } else {
    clampLightboxPan();
  }
  applyLightboxZoom();
}

export function resetLightboxTransform() {
  state.lightboxZoom = 1;
  state.lightboxPanX = 0;
  state.lightboxPanY = 0;
  state.lightboxPanActive = false;
  state.lightboxPointers.clear();
  state.lightboxPinchActive = false;
  state.lightboxPinchStartDistance = 0;
  state.lightboxPinchStartZoom = 1;
  state.lightboxTapPointerId = null;
  state.lightboxTapMoved = false;
  state.lightboxLastTapAt = 0;
  lightboxSwipe = null;
  applyLightboxZoom();
}

function isTouchLightboxPointer(e) {
  return e && (e.pointerType === 'touch' || e.pointerType === 'pen');
}

function lightboxPointerDistance(a, b) {
  if (!a || !b) return 0;
  return Math.hypot(a.x - b.x, a.y - b.y);
}

function lightboxPointerPoints() {
  return [...state.lightboxPointers.values()];
}

function startLightboxPinch() {
  const points = lightboxPointerPoints();
  if (points.length < 2) return;
  const distance = lightboxPointerDistance(points[0], points[1]);
  if (distance <= 0) return;
  lightboxSwipe = null;
  state.lightboxPinchActive = true;
  state.lightboxPinchStartDistance = distance;
  state.lightboxPinchStartZoom = state.lightboxZoom;
  state.lightboxPanActive = false;
  state.lightboxTapPointerId = null;
  state.lightboxTapMoved = true;
}

function updateLightboxPinchZoom(e) {
  if (!state.lightboxPinchActive || state.lightboxPointers.size < 2) return;
  e.preventDefault();
  e.stopPropagation();
  const points = lightboxPointerPoints();
  const distance = lightboxPointerDistance(points[0], points[1]);
  if (distance <= 0 || state.lightboxPinchStartDistance <= 0) return;
  setLightboxZoom(state.lightboxPinchStartZoom * (distance / state.lightboxPinchStartDistance));
}

function handleLightboxDoubleTap(e) {
  if (!isTouchLightboxPointer(e) || state.lightboxTapMoved) return false;
  const now = Date.now();
  const distance = Math.hypot(e.clientX - state.lightboxLastTapX, e.clientY - state.lightboxLastTapY);
  const isDoubleTap = (
    state.lightboxLastTapAt > 0
    && now - state.lightboxLastTapAt <= LIGHTBOX_DOUBLE_TAP_DELAY_MS
    && distance <= LIGHTBOX_DOUBLE_TAP_DISTANCE_PX
  );
  state.lightboxLastTapAt = now;
  state.lightboxLastTapX = e.clientX;
  state.lightboxLastTapY = e.clientY;
  if (!isDoubleTap) return false;
  e.preventDefault();
  e.stopPropagation();
  state.lightboxLastTapAt = 0;
  setLightboxZoom(state.lightboxZoom > 1 ? 1 : LIGHTBOX_DOUBLE_TAP_ZOOM);
  return true;
}

function markLightboxJustPanned() {
  lightboxJustPanned = true;
  if (lightboxJustPannedTimer) clearTimeout(lightboxJustPannedTimer);
  lightboxJustPannedTimer = setTimeout(() => {
    lightboxJustPanned = false;
    lightboxJustPannedTimer = 0;
  }, 250);
}

export function startLightboxPan(e) {
  if (e.pointerType === 'mouse' && e.button !== 0) return;
  if (e.pointerId != null) {
    state.lightboxPointers.set(e.pointerId, {x: e.clientX, y: e.clientY});
  }
  const img = $('#lightboxImg');
  if (img && img.setPointerCapture && e.pointerId != null) {
    try { img.setPointerCapture(e.pointerId); } catch (err) {}
  }
  if (state.lightboxPointers.size === 2) {
    e.preventDefault();
    e.stopPropagation();
    startLightboxPinch();
    return;
  }
  if (isTouchLightboxPointer(e)) {
    state.lightboxTapPointerId = e.pointerId;
    state.lightboxTapStartX = e.clientX;
    state.lightboxTapStartY = e.clientY;
    state.lightboxTapMoved = false;
    if (state.lightboxZoom <= 1 && state.lightboxPointers.size <= 1) {
      lightboxSwipe = {
        pointerId: e.pointerId,
        startX: e.clientX,
        startY: e.clientY,
        startAt: Date.now(),
        dx: 0,
        dy: 0,
        locked: null,
      };
    }
  }
  if (state.lightboxZoom <= 1) return;
  e.preventDefault();
  e.stopPropagation();
  state.lightboxPanActive = true;
  state.lightboxPanPointerX = e.clientX;
  state.lightboxPanPointerY = e.clientY;
  state.lightboxPanStartX = state.lightboxPanX;
  state.lightboxPanStartY = state.lightboxPanY;
}

export function moveLightboxPan(e) {
  if (e.pointerId != null && state.lightboxPointers.has(e.pointerId)) {
    state.lightboxPointers.set(e.pointerId, {x: e.clientX, y: e.clientY});
  }
  if (state.lightboxTapPointerId === e.pointerId) {
    const tapDistance = Math.hypot(e.clientX - state.lightboxTapStartX, e.clientY - state.lightboxTapStartY);
    if (tapDistance > LIGHTBOX_DOUBLE_TAP_DISTANCE_PX) state.lightboxTapMoved = true;
  }
  if (state.lightboxPointers.size === 2) {
    if (!state.lightboxPinchActive) startLightboxPinch();
    updateLightboxPinchZoom(e);
    return;
  }
  if (lightboxSwipe && lightboxSwipe.pointerId === e.pointerId && state.lightboxZoom <= 1 && state.lightboxPointers.size <= 1) {
    const dx = e.clientX - lightboxSwipe.startX;
    const dy = e.clientY - lightboxSwipe.startY;
    lightboxSwipe.dx = dx;
    lightboxSwipe.dy = dy;
    if (!lightboxSwipe.locked) {
      if (Math.abs(dx) >= LIGHTBOX_SWIPE_LOCK_PX && Math.abs(dx) > Math.abs(dy) * 1.2) {
        lightboxSwipe.locked = 'x';
        state.lightboxTapMoved = true;
      } else if (Math.abs(dy) >= LIGHTBOX_SWIPE_LOCK_PX && Math.abs(dy) >= Math.abs(dx)) {
        lightboxSwipe.locked = 'y';
      }
    }
    if (lightboxSwipe.locked === 'x') {
      e.preventDefault();
      e.stopPropagation();
      markLightboxJustPanned();
      const items = lightboxItems();
      const atStart = state.lightboxIndex <= 0 && dx > 0;
      const atEnd = state.lightboxIndex >= items.length - 1 && !state.hasMoreItems && dx < 0;
      const visualDx = (atStart || atEnd) ? dx * 0.3 : dx;
      const img = $('#lightboxImg');
      if (img) {
        img.classList.add('panning');
        img.style.transform = `translate(${Math.round(visualDx)}px, 0px) scale(${state.lightboxZoom})`;
      }
    }
    return;
  }
  if (!state.lightboxPanActive || state.lightboxZoom <= 1) return;
  e.preventDefault();
  e.stopPropagation();
  const dx = e.clientX - state.lightboxPanPointerX;
  const dy = e.clientY - state.lightboxPanPointerY;
  if (Math.hypot(dx, dy) > 3) {
    markLightboxJustPanned();
  }
  state.lightboxPanX = state.lightboxPanStartX + (e.clientX - state.lightboxPanPointerX);
  state.lightboxPanY = state.lightboxPanStartY + (e.clientY - state.lightboxPanPointerY);
  clampLightboxPan();
  applyLightboxZoom();
}

export function stopLightboxPan(e) {
  const wasPinching = state.lightboxPinchActive || state.lightboxPointers.size > 1;
  const img = $('#lightboxImg');
  if (img && img.releasePointerCapture && e && e.pointerId != null) {
    try { img.releasePointerCapture(e.pointerId); } catch (err) {}
  }
  if (e && e.pointerId != null) {
    state.lightboxPointers.delete(e.pointerId);
  } else {
    state.lightboxPointers.clear();
  }
  let swipedHorizontally = false;
  if (lightboxSwipe && (!e || e.pointerId == null || lightboxSwipe.pointerId === e.pointerId)) {
    const swipe = lightboxSwipe;
    lightboxSwipe = null;
    if (swipe.locked === 'x') {
      swipedHorizontally = true;
      if (!wasPinching && e?.type !== 'pointercancel') {
        const elapsed = Math.max(1, Date.now() - swipe.startAt);
        const velocity = Math.abs(swipe.dx) / elapsed;
        const shouldNavigate = Math.abs(swipe.dx) >= LIGHTBOX_SWIPE_THRESHOLD_PX
          || (Math.abs(swipe.dx) >= 30 && velocity >= LIGHTBOX_SWIPE_VELOCITY_PX_MS);
        const prevIndex = state.lightboxIndex;
        if (shouldNavigate) {
          moveLightbox(swipe.dx < 0 ? 1 : -1);
        }
        if (!shouldNavigate || state.lightboxIndex === prevIndex) {
          applyLightboxZoom();
        }
      } else {
        applyLightboxZoom();
      }
    }
  }
  if (state.lightboxPanActive) {
    state.lightboxPanActive = false;
    applyLightboxZoom();
  }
  if (state.lightboxPointers.size < 2) {
    state.lightboxPinchActive = false;
    state.lightboxPinchStartDistance = 0;
    state.lightboxPinchStartZoom = state.lightboxZoom;
  }
  if (!wasPinching && !swipedHorizontally && e && state.lightboxTapPointerId === e.pointerId) {
    handleLightboxDoubleTap(e);
  }
  if (state.lightboxPointers.size === 0) {
    state.lightboxTapPointerId = null;
    state.lightboxTapMoved = false;
  }
}

export function moveLightbox(delta) {
  const items = lightboxItems();
  if (!items.length) return;
  const targetIndex = state.lightboxIndex + delta;
  if (delta > 0 && targetIndex >= items.length && state.hasMoreItems && !state.loadingItems && !state.loadingMoreItems) {
    const prevIdx = state.lightboxIndex;
    loadItems({append: true}).then(loaded => {
      if (!loaded || state.lightboxIndex !== prevIdx) return;
      const updated = lightboxItems();
      if (prevIdx + 1 < updated.length) {
        state.lightboxIndex = prevIdx + 1;
        resetLightboxTransform();
        showLightboxImage(updated);
      }
    });
    return;
  }
  const nextIndex = Math.max(0, Math.min(items.length - 1, targetIndex));
  if (nextIndex === state.lightboxIndex) return;
  state.lightboxIndex = nextIndex;
  resetLightboxTransform();
  showLightboxImage(items);
  if (delta > 0 && nextIndex >= items.length - 3 && state.hasMoreItems && !state.loadingItems && !state.loadingMoreItems) {
    loadItems({append: true}).then(loaded => {
      if (loaded && state.lightboxIndex >= 0) {
        const updated = lightboxItems();
        const indexEl = $('#lightboxInfo .lightbox-meta-index');
        if (indexEl && updated.length > 0) {
          const nonLightboxLoaded = Math.max(0, (state.allItems ? state.allItems.length : 0) - updated.length);
          const totalCount = state.hasMoreItems && Number(state.itemsTotal) > updated.length
            ? Math.max(updated.length, Number(state.itemsTotal) - nonLightboxLoaded)
            : updated.length;
          indexEl.textContent = `${state.lightboxIndex + 1} / ${totalCount}`;
        }
      }
    });
  }
}

export function closeLightboxInlineEditors() {
  let closed = false;
  const inputWrap = $('#lightboxTagInputWrap');
  const addBtn = $('#lightboxTagAddBtn');
  const tagInput = $('#lightboxTagInput');
  if (inputWrap && inputWrap.style.display && inputWrap.style.display !== 'none') {
    inputWrap.style.display = 'none';
    if (tagInput) tagInput.value = '';
    if (addBtn) {
      addBtn.style.display = '';
      if (typeof addBtn.focus === 'function') addBtn.focus();
    }
    closed = true;
  }
  const dateInput = $('#lightboxDateInput');
  const dateBtn = $('#lightboxDateBtn');
  if (dateInput && dateInput.style.display && dateInput.style.display !== 'none') {
    if (dateInput.dataset?.initialValue !== undefined) {
      dateInput.value = dateInput.dataset.initialValue;
    }
    dateInput.style.display = 'none';
    if (dateBtn) {
      dateBtn.style.display = '';
      if (typeof dateBtn.focus === 'function') dateBtn.focus();
    }
    closed = true;
  }
  return closed;
}

function isCurrentLightboxItem(item) {
  if (!item) return false;
  const items = lightboxItems();
  const current = items[state.lightboxIndex];
  return Boolean(current && Number(current.id) === Number(item.id));
}

export function handleLightboxEscape() {
  if (closeLightboxInlineEditors()) return true;
  if (state.lightboxZoom > 1) {
    setLightboxZoom(1);
    return true;
  }
  closeLightbox();
  return true;
}

export function onLightboxKey(e) {
  if (['INPUT', 'TEXTAREA', 'SELECT'].includes(e.target?.tagName) || e.target?.isContentEditable) {
    if (e.key === 'Escape') {
      if (!closeLightboxInlineEditors()) e.target.blur();
    }
    return;
  }
  if (e.key === 'Escape') {
    handleLightboxEscape();
    return;
  }
  if ((e.key === 't' || e.key === 'T') && !e.ctrlKey && !e.metaKey && !e.altKey) {
    if (state.readOnlyMode) return;
    e.preventDefault();
    openLightboxTagInput();
    return;
  }
  if ((e.key === 'd' || e.key === 'D') && !e.ctrlKey && !e.metaKey && !e.altKey) {
    if (state.readOnlyMode) return;
    const dateBtn = $('#lightboxDateBtn');
    if (dateBtn && dateBtn.style.display !== 'none') {
      e.preventDefault();
      dateBtn.click();
    }
    return;
  }
  if ((e.key === 'c' || e.key === 'C') && !e.ctrlKey && !e.metaKey && !e.altKey) {
    const pathBtn = $('#lightboxPath .lightbox-path-panel');
    if (pathBtn) {
      e.preventDefault();
      pathBtn.click();
    }
    return;
  }
  if ((e.key === 'i' || e.key === 'I') && !e.ctrlKey && !e.metaKey && !e.altKey) {
    e.preventDefault();
    toggleLightboxCaption();
    return;
  }
  if ((e.key === 'f' || e.key === 'F') && !e.ctrlKey && !e.metaKey && !e.altKey) {
    e.preventDefault();
    if (!document.fullscreenElement) {
      $('#lightbox')?.requestFullscreen?.().catch(() => {});
    } else {
      document.exitFullscreen?.().catch(() => {});
    }
    return;
  }
  if (e.key === '0' && !e.ctrlKey && !e.metaKey && !e.altKey) {
    e.preventDefault();
    setLightboxZoom(1);
    return;
  }
  if (e.key === '1' && !e.ctrlKey && !e.metaKey && !e.altKey) {
    e.preventDefault();
    setLightboxZoom(state.lightboxZoom > 1 ? 1 : LIGHTBOX_DOUBLE_CLICK_ZOOM);
    return;
  }
  if ((e.key === '+' || e.key === '=') && !e.ctrlKey && !e.metaKey && !e.altKey) {
    e.preventDefault();
    setLightboxZoom(state.lightboxZoom + 0.25);
    return;
  }
  if ((e.key === '-' || e.key === '_') && !e.ctrlKey && !e.metaKey && !e.altKey) {
    e.preventDefault();
    setLightboxZoom(state.lightboxZoom - 0.25);
    return;
  }
  if ((e.key === 's' || e.key === 'S') && !e.ctrlKey && !e.metaKey && !e.altKey) {
    if (state.readOnlyMode) return;
    e.preventDefault();
    const items = lightboxItems();
    const item = items[state.lightboxIndex];
    if (item) toggleItemFavorite(item);
    return;
  }
  if ((e.key === ' ' || e.code === 'Space') && !e.ctrlKey && !e.metaKey && !e.altKey) {
    const video = $('#lightboxVideo');
    if (video && video.style.display !== 'none') {
      e.preventDefault();
      if (video.paused) {
        video.play?.().catch(() => {});
      } else {
        video.pause?.();
      }
      return;
    }
  }
  if (e.key === 'Home') {
    e.preventDefault();
    const items = lightboxItems();
    if (items.length && state.lightboxIndex !== 0) {
      state.lightboxIndex = 0;
      resetLightboxTransform();
      showLightboxImage(items);
    }
    return;
  }
  if (e.key === 'End') {
    e.preventDefault();
    const items = lightboxItems();
    if (items.length && state.lightboxIndex !== items.length - 1) {
      state.lightboxIndex = items.length - 1;
      resetLightboxTransform();
      showLightboxImage(items);
    }
    return;
  }
  if ((e.key === 'Delete' || e.key === 'Backspace') && !e.ctrlKey && !e.metaKey && !e.altKey) {
    if (state.readOnlyMode) return;
    const deleteBtn = $('#lightboxDeleteBtn');
    if (deleteBtn && deleteBtn.style.display !== 'none') {
      e.preventDefault();
      onLightboxDelete(deleteBtn);
      return;
    }
  }
  if (e.key === 'ArrowLeft') moveLightbox(-1);
  if (e.key === 'ArrowRight') moveLightbox(1);
}

let lightboxTagSuggestionsCache = null;
let lightboxTagDatalistHtmlCache = '';
let lightboxTagSuggestionsTagsRef = null;
let lightboxTagSuggestionsStatsTagsRef = null;
let lightboxTagSuggestionsItemsRef = null;
let lightboxTagSuggestionsItemsLen = -1;
let lightboxTagSuggestionsRevision = 0;
let lightboxTagSuggestionsCachedRevision = -1;

function invalidateLightboxTagSuggestions() {
  lightboxTagSuggestionsRevision += 1;
}

function collectLightboxTagSuggestions() {
  const tagsRef = Array.isArray(state.tags) ? state.tags : null;
  const statsTagsRef = Array.isArray(state.stats?.tags) ? state.stats.tags : null;
  const itemsRef = Array.isArray(state.allItems) ? state.allItems : null;
  const itemsLen = itemsRef ? itemsRef.length : -1;
  if (
    lightboxTagSuggestionsCache !== null
    && tagsRef === lightboxTagSuggestionsTagsRef
    && statsTagsRef === lightboxTagSuggestionsStatsTagsRef
    && itemsRef === lightboxTagSuggestionsItemsRef
    && itemsLen === lightboxTagSuggestionsItemsLen
    && lightboxTagSuggestionsRevision === lightboxTagSuggestionsCachedRevision
  ) {
    return lightboxTagSuggestionsCache;
  }
  const suggestions = new Set();
  if (tagsRef) {
    tagsRef.forEach(tag => { if (tag && tag.name) suggestions.add(tag.name); });
  }
  if (statsTagsRef) {
    statsTagsRef.forEach(tag => { if (tag && tag.name) suggestions.add(tag.name); });
  }
  if (itemsRef) {
    itemsRef.forEach(i => {
      if (Array.isArray(i.tags)) {
        i.tags.forEach(tag => { if (tag && tag.name) suggestions.add(tag.name); });
      }
    });
  }
  lightboxArtistTagsById.forEach(tagList => {
    if (Array.isArray(tagList)) {
      tagList.forEach(tag => { if (tag && tag.name) suggestions.add(tag.name); });
    }
  });
  const sorted = [...suggestions].sort();
  lightboxTagSuggestionsTagsRef = tagsRef;
  lightboxTagSuggestionsStatsTagsRef = statsTagsRef;
  lightboxTagSuggestionsItemsRef = itemsRef;
  lightboxTagSuggestionsItemsLen = itemsLen;
  lightboxTagSuggestionsCachedRevision = lightboxTagSuggestionsRevision;
  lightboxTagSuggestionsCache = sorted;
  lightboxTagDatalistHtmlCache = sorted.map(s => `<option value="${escHtml(s)}">`).join('');
  return sorted;
}

function collectLightboxTagDatalistHtml() {
  collectLightboxTagSuggestions();
  return lightboxTagDatalistHtmlCache;
}

function refreshLightboxArtistTagContext(artistId) {
  const targetArtistId = artistId || state.currentArtist?.id;
  if (!targetArtistId) return;
  const numericArtistId = Number(targetArtistId);
  scheduleFolderRenamesRefresh(targetArtistId);
  Promise.all([
    API.get(`/api/artists/${targetArtistId}/stats`),
    API.get(`/api/tags?artist_id=${targetArtistId}`),
  ]).then(([stats, tags]) => {
    const tagList = Array.isArray(tags) ? tags : (Array.isArray(tags?.tags) ? tags.tags : null);
    if (tagList) {
      lightboxArtistTagsById.set(numericArtistId, tagList);
      const byName = new Map();
      tagList.forEach(row => {
        if (row && row.name && row.id) byName.set(row.name, row.id);
      });
      if (byName.size > 0 && Array.isArray(state.allItems)) {
        state.allItems.forEach(row => {
          if (row && Number(row.artist_id) === numericArtistId && Array.isArray(row.tags)) {
            row.tags.forEach(tag => {
              if (tag && !tag.id && byName.has(tag.name)) tag.id = byName.get(tag.name);
            });
          }
        });
      }
    }
    if (state.currentArtist && Number(state.currentArtist.id) === numericArtistId) {
      if (stats && typeof stats === 'object') state.stats = stats;
      if (tagList) state.tags = tagList;
      renderSidebar();
    } else if (tagList && state.editContextKey === String(numericArtistId)) {
      state.tags = tagList;
    }
    invalidateLightboxTagSuggestions();
    const datalist = $('#lightboxTagDatalist');
    if (datalist) {
      datalist.innerHTML = collectLightboxTagDatalistHtml();
    }
  }).catch(() => {});
}

export function openLightboxTagInput() {
  if (state.readOnlyMode) return;
  const addBtn = $('#lightboxTagAddBtn');
  const inputWrap = $('#lightboxTagInputWrap');
  const input = $('#lightboxTagInput');
  if (!inputWrap || !input) return;
  inputWrap.style.display = 'inline-flex';
  if (addBtn) addBtn.style.display = 'none';
  input.focus();
  input.select();
}

function renderLightboxTags(item) {
  const container = $('#lightboxInfo .lightbox-meta-tags');
  if (!container) return;
  const tags = Array.isArray(item.tags) ? item.tags : [];
  const readOnly = Boolean(state.readOnlyMode);
  let html = '';
  if (tags.length === 0) {
    html += '<span class="meta-tag meta-tag-empty">未加角色</span>';
  } else {
    html += tags.map(tag => `
      <span class="meta-tag meta-tag-editable" data-tag-name="${escHtml(tag.name)}">
        <button type="button" class="meta-tag-jump" data-i18n-skip title="${t('转到 {name}', {name: escHtml(tag.name)})}">${escHtml(tag.name)}</button>
        ${readOnly ? '' : `<button type="button" class="meta-tag-remove" data-remove-tag="${escHtml(tag.name)}" title="${t('移除角色')}" aria-label="${t('移除角色 {name}', {name: escHtml(tag.name)})}">×</button>`}
      </span>
    `).join('');
  }
  const datalistOptions = readOnly ? '' : collectLightboxTagDatalistHtml();
  if (!readOnly) {
    html += `
      <button type="button" class="btn btn-ghost btn-xs lightbox-btn-tag-add" id="lightboxTagAddBtn" title="添加角色 (快捷键 T)" aria-label="添加角色">+ 角色</button>
      <span class="lightbox-tag-input-wrap" id="lightboxTagInputWrap" style="display:none">
        <input type="text" class="input input-sm lightbox-tag-input" id="lightboxTagInput" placeholder="输入角色名按回车" aria-label="${escHtml(t('输入角色名按回车'))}" maxlength="50" autocomplete="off" list="lightboxTagDatalist">
        <datalist id="lightboxTagDatalist" data-i18n-skip>${datalistOptions}</datalist>
      </span>
    `;
  }
  container.innerHTML = html;

  container.querySelectorAll('.meta-tag-editable').forEach(chip => {
    chip.addEventListener('click', e => {
      if (e.target instanceof Element && e.target.closest('.meta-tag-remove')) return;
      e.stopPropagation();
      const tagName = (chip.dataset.tagName || '').trim();
      if (!tagName) return;
      const artistId = item.artist_id || state.currentArtist?.id;
      const numericArtistId = artistId ? Number(artistId) : null;
      const cachedArtistTags = numericArtistId ? lightboxArtistTagsById.get(numericArtistId) : null;
      const sameCurrentArtist = Boolean(
        numericArtistId && state.currentArtist && Number(state.currentArtist.id) === numericArtistId
      );
      const matchedTag = (Array.isArray(item.tags) ? item.tags : []).find(row => row && row.name === tagName && row.id)
        || (Array.isArray(cachedArtistTags) ? cachedArtistTags : []).find(row => row && row.name === tagName && row.id)
        || (Array.isArray(state.tags) ? state.tags : []).find(
          row => row && row.name === tagName && row.id && (sameCurrentArtist || Number(row.artist_id) === numericArtistId)
        )
        || (sameCurrentArtist && Array.isArray(state.stats?.tags) ? state.stats.tags : []).find(
          row => row && row.name === tagName && row.id
        );
      closeLightbox();
      if (matchedTag?.id && artistId) {
        jumpToTag(Number(artistId), Number(matchedTag.id));
      } else {
        const searchInput = $('#searchInput');
        if (searchInput) searchInput.value = tagName;
        state.search = tagName;
        syncClearSearch();
        syncBrowseUrl('push');
        loadItems();
      }
    });
  });

  container.querySelectorAll('.meta-tag-remove').forEach(btn => {
    btn.addEventListener('click', async e => {
      e.stopPropagation();
      const tagName = btn.dataset.removeTag;
      if (!tagName || isActionBusy('lightbox-tag', String(item.id))) return;
      setActionBusy('lightbox-tag', String(item.id), true);
      try {
        const res = await API.putJson('/api/items/tags-by-name', {
          item_ids: [item.id],
          tag_names: [tagName],
          mode: 'remove',
        });
        const changedIds = new Set(Array.isArray(res?.changed_item_ids) ? res.changed_item_ids.map(Number) : [Number(item.id)]);
        changedIds.add(Number(item.id));
        if (Array.isArray(state.allItems)) {
          state.allItems.forEach(row => {
            if (row && changedIds.has(Number(row.id))) {
              row.tags = (row.tags || []).filter(tag => tag.name !== tagName);
            }
          });
        }
        item.tags = (item.tags || []).filter(tag => tag.name !== tagName);
        invalidateLightboxTagSuggestions();
        invalidateDefaultGlobalEditTagCache();
        if (isCurrentLightboxItem(item)) {
          renderLightboxTags(item);
        }
        changedIds.forEach(id => patchGridCard(id));
        toast('已移除角色', 'success');
        refreshLightboxArtistTagContext(item.artist_id);
      } catch (err) {
        toast('移除角色失败', 'error');
      } finally {
        setActionBusy('lightbox-tag', String(item.id), false);
      }
    });
  });

  const addBtn = $('#lightboxTagAddBtn');
  const inputWrap = $('#lightboxTagInputWrap');
  const input = $('#lightboxTagInput');

  if (addBtn && inputWrap && input) {
    addBtn.addEventListener('click', e => {
      e.stopPropagation();
      openLightboxTagInput();
    });

    input.addEventListener('keydown', async e => {
      e.stopPropagation();
      if (e.isComposing || e.keyCode === 229) return;
      if (e.key === 'Escape') {
        closeLightboxInlineEditors();
        return;
      }
      if (e.key === 'Enter') {
        e.preventDefault();
        const raw = input.value.trim();
        if (!raw) {
          closeLightboxInlineEditors();
          return;
        }
        const names = raw.split(/[,，]/).map(s => s.trim()).filter(Boolean);
        if (names.length === 0) return;
        if (isActionBusy('lightbox-tag', String(item.id))) return;
        setActionBusy('lightbox-tag', String(item.id), true);
        try {
          const res = await API.putJson('/api/items/tags-by-name', {
            item_ids: [item.id],
            tag_names: names,
            mode: 'add',
          });
          const changedIds = new Set(Array.isArray(res?.changed_item_ids) ? res.changed_item_ids.map(Number) : [Number(item.id)]);
          changedIds.add(Number(item.id));
          const appendNames = target => {
            if (!Array.isArray(target.tags)) target.tags = [];
            names.forEach(name => {
              if (!target.tags.some(tag => tag.name === name)) {
                target.tags.push({name});
              }
            });
          };
          appendNames(item);
          if (Array.isArray(state.allItems)) {
            state.allItems.forEach(row => {
              if (row && changedIds.has(Number(row.id))) appendNames(row);
            });
          }
          invalidateLightboxTagSuggestions();
          invalidateDefaultGlobalEditTagCache();
          toast('已添加角色', 'success');
          if (isCurrentLightboxItem(item)) {
            renderLightboxTags(item);
            openLightboxTagInput();
          }
          changedIds.forEach(id => patchGridCard(id));
          refreshLightboxArtistTagContext(item.artist_id);
        } catch (err) {
          toast('添加角色失败', 'error');
        } finally {
          setActionBusy('lightbox-tag', String(item.id), false);
        }
      }
    });

    input.addEventListener('blur', () => {
      setTimeout(() => {
        if (inputWrap.style.display !== 'none' && !input.value.trim()) {
          inputWrap.style.display = 'none';
          addBtn.style.display = '';
        }
      }, 200);
    });
  }
}

function renderLightboxDate(item) {
  const container = $('#lightboxInfo .lightbox-meta-date');
  if (!container) return;
  const displayDate = item.display_date || item.date || '';
  const rawDate = item.manual_date || (/^\d{4}-\d{2}-\d{2}$/.test(displayDate) ? displayDate : (item.date || ''));
  let inputVal = '';
  if (/^\d{4}-\d{2}-\d{2}$/.test(rawDate)) {
    inputVal = rawDate;
  } else if (/^\d{4}-\d{2}$/.test(rawDate)) {
    const candidateDay = item.detected_date || item.date || '';
    inputVal = (candidateDay.startsWith(`${rawDate}-`) && /^\d{4}-\d{2}-\d{2}$/.test(candidateDay))
      ? candidateDay
      : `${rawDate}-01`;
  }
  const isMonthManual = /^\d{4}-\d{2}$/.test(String(item.manual_date || ''));
  container.innerHTML = `
    <button type="button" class="btn btn-ghost btn-xs lightbox-meta-date-btn" id="lightboxDateBtn" title="${t('修改日期')}" aria-label="${t('修改日期')}"${state.readOnlyMode ? ' disabled' : ''}>${escHtml(displayDate || t('设置日期'))}</button>
    <input type="date" class="input input-sm lightbox-date-input" id="lightboxDateInput" data-initial-value="${escHtml(inputVal)}" style="display:none" value="${escHtml(inputVal)}" aria-label="${t('设置有效日期')}">
  `;

  const dateBtn = $('#lightboxDateBtn');
  const dateInput = $('#lightboxDateInput');
  if (!dateBtn || !dateInput || state.readOnlyMode) return;

  dateBtn.addEventListener('click', e => {
    e.stopPropagation();
    dateBtn.style.display = 'none';
    dateInput.style.display = 'inline-block';
    dateInput.focus();
    if (typeof dateInput.showPicker === 'function') {
      try { dateInput.showPicker(); } catch (err) {}
    }
  });

  const saveDate = async ({fromEnter = false} = {}) => {
    const nextDate = dateInput.value.trim();
    if (nextDate === inputVal && (!fromEnter || isMonthManual || nextDate === rawDate)) {
      dateInput.style.display = 'none';
      dateBtn.style.display = '';
      return;
    }
    const artistId = item.artist_id || (state.currentArtist ? state.currentArtist.id : null);
    if (!artistId) {
      toast('无法确定当前画师', 'error');
      dateInput.style.display = 'none';
      dateBtn.style.display = '';
      return;
    }
    if (isActionBusy('lightbox-date', String(item.id))) return;
    setActionBusy('lightbox-date', String(item.id), true);
    try {
      const res = await API.putJson('/api/items/date', {
        artist_id: artistId,
        item_ids: [item.id],
        manual_date: nextDate || null,
      });
      const updated = Array.isArray(res?.items)
        ? res.items.find(row => Number(row?.item_id) === Number(item.id)) || res.items[0]
        : null;
      if (updated && typeof updated === 'object') {
        item.date = updated.date ?? (nextDate || null);
        item.manual_date = updated.manual_date ?? (nextDate || null);
        item.display_date = updated.display_date ?? (nextDate || item.detected_date || item.date || '');
        if (updated.detected_date !== undefined) item.detected_date = updated.detected_date;
      } else {
        const fallbackDate = nextDate || item.detected_date || null;
        item.date = fallbackDate;
        item.manual_date = nextDate || null;
        item.display_date = fallbackDate || '';
      }
      if (Array.isArray(state.allItems)) {
        state.allItems.forEach(row => {
          if (row && Number(row.id) === Number(item.id)) {
            row.date = item.date;
            row.manual_date = item.manual_date;
            row.display_date = item.display_date;
            if (item.detected_date !== undefined) row.detected_date = item.detected_date;
          }
        });
      }
      scheduleFolderRenamesRefresh(artistId);
      if (state.currentArtist && Number(state.currentArtist.id) === Number(artistId)) {
        API.get(`/api/artists/${artistId}/stats`).then(stats => {
          if (state.currentArtist && Number(state.currentArtist.id) === Number(artistId) && stats) {
            state.stats = stats;
            renderSidebar();
            renderToolbar();
          }
        }).catch(() => {});
      }
      toast(nextDate ? t('已设置日期 {date}', {date: nextDate}) : '已恢复检测日期', 'success');
      if (isCurrentLightboxItem(item)) {
        renderLightboxDate(item);
      }
      patchGridCard(item.id);
    } catch (err) {
      toast('设置日期失败', 'error');
      dateInput.style.display = 'none';
      dateBtn.style.display = '';
    } finally {
      setActionBusy('lightbox-date', String(item.id), false);
    }
  };

  dateInput.addEventListener('change', async e => {
    e.stopPropagation();
    await saveDate({fromEnter: false});
  });

  dateInput.addEventListener('keydown', async e => {
    e.stopPropagation();
    if (e.key === 'Escape') {
      closeLightboxInlineEditors();
      return;
    }
    if (e.key === 'Enter') {
      e.preventDefault();
      if (e.isComposing || e.keyCode === 229) return;
      await saveDate({fromEnter: true});
    }
  });

  dateInput.addEventListener('blur', () => {
    setTimeout(() => {
      if (dateInput.style.display !== 'none' && !isActionBusy('lightbox-date', String(item.id))) {
        dateInput.value = inputVal;
        dateInput.style.display = 'none';
        dateBtn.style.display = '';
      }
    }, 200);
  });
}

function bindLightboxInPlaceEditing(item) {
  if (!item) return;
  renderLightboxTags(item);
  renderLightboxDate(item);
}

export function onLightboxWheel(e) {
  if (Math.abs(e.deltaY) < 1) return;
  if (!e.ctrlKey && e.target instanceof Element) {
    const textHost = e.target.closest('#lightboxText');
    if (textHost && textHost.scrollHeight > textHost.clientHeight + 1) {
      return;
    }
  }
  e.preventDefault();
  e.stopPropagation();

  if (e.ctrlKey || state.lightboxZoom > 1) {
    const direction = e.deltaY < 0 ? 1 : -1;
    const zoom = state.lightboxZoom + direction * LIGHTBOX_ZOOM_STEP;
    setLightboxZoom(zoom);
    return;
  }

  const now = Date.now();
  if (now - state.lightboxWheelLastAt < LIGHTBOX_WHEEL_NAV_DELAY) return;
  state.lightboxWheelLastAt = now;
  moveLightbox(e.deltaY > 0 ? 1 : -1);
}

export function resetLightboxDeleteBtn(btn) {
  if (!btn) return;
  btn.classList.remove('deleting');
  btn.title = '删除文件';
  btn.setAttribute('aria-label', '删除文件');
}

export async function onLightboxDelete(btn) {
  if (!btn) return;
  if (btn.classList.contains('deleting')) return;
  await deleteMediaItem({
    filePath: btn.dataset.filePath,
    itemId: parseInt(btn.dataset.itemId),
    fileName: btn.dataset.fileName || '',
    button: btn,
    advanceLightboxAfter: true,
    onError: () => resetLightboxDeleteBtn(btn),
  });
  resetLightboxDeleteBtn(btn);
}

export async function deleteMediaItem({filePath, itemId, fileName = '', button = null, closeLightboxAfter = false, advanceLightboxAfter = false, skipConfirm = false, onError = null, renderAfter = true, toastOnSuccess = true}) {
  if (!filePath || !itemId) return false;
  const busyId = String(itemId);
  if (isActionBusy('media-delete', busyId)) return false;
  if (!skipConfirm && !window.confirm(t('确定要将文件「{name}」移入回收站吗？', {name: fileName || t('此文件')}))) return false;
  setActionBusy('media-delete', busyId, true);
  if (button) button.classList.add('deleting');
  try {
    await API.del(API.deleteFileUrl(filePath));
    const prevLightboxIndex = state.lightboxIndex;
    const viewingBeforeDelete = prevLightboxIndex >= 0 ? lightboxItems()[prevLightboxIndex] : null;
    const {removedItem, wasSelected, targetArtistId} = applyLocalMediaDeletion(itemId);
    if (advanceLightboxAfter) {
      if (state.lightboxIndex >= 0) {
        const remaining = lightboxItems();
        if (remaining.length === 0) {
          closeLightbox();
        } else if (viewingBeforeDelete && Number(viewingBeforeDelete.id) !== Number(itemId)) {
          const preservedIdx = remaining.findIndex(row => Number(row.id) === Number(viewingBeforeDelete.id));
          state.lightboxIndex = preservedIdx >= 0
            ? preservedIdx
            : Math.min(Math.max(0, prevLightboxIndex), remaining.length - 1);
          const indexEl = $('#lightboxInfo .lightbox-meta-index');
          if (indexEl) {
            const nonLightboxLoaded = Math.max(0, (state.allItems ? state.allItems.length : 0) - remaining.length);
            const totalCount = state.hasMoreItems && Number(state.itemsTotal) > remaining.length
              ? Math.max(remaining.length, Number(state.itemsTotal) - nonLightboxLoaded)
              : remaining.length;
            indexEl.textContent = `${state.lightboxIndex + 1} / ${totalCount}`;
          }
        } else {
          state.lightboxIndex = Math.min(Math.max(0, prevLightboxIndex), remaining.length - 1);
          resetLightboxTransform();
          showLightboxImage(remaining);
        }
      }
    } else if (closeLightboxAfter) {
      closeLightbox();
    }
    if (renderAfter) {
      if (wasSelected) updateEditBar();
      if (removedItem && state.stats) {
        renderSidebar();
        renderToolbar();
      }
      renderGrid();
      if (targetArtistId && state.currentArtist && Number(state.currentArtist.id) === Number(targetArtistId)) {
        Promise.all([
          API.get(`/api/artists/${targetArtistId}/stats`),
          API.get(`/api/folders?artist_id=${targetArtistId}`),
        ]).then(([stats, folders]) => {
          if (state.currentArtist && Number(state.currentArtist.id) === Number(targetArtistId)) {
            if (stats) state.stats = stats;
            if (folders) state.folders = folders;
            renderSidebar();
            renderToolbar();
            renderFolderTree();
          }
        }).catch(() => {});
      }
    }
    if (toastOnSuccess) toast('文件已移入回收站', 'success');
    return true;
  } catch (e) {
    if (onError) onError(e);
    toast('移入回收站失败', 'error');
    return false;
  } finally {
    if (button) button.classList.remove('deleting');
    setActionBusy('media-delete', busyId, false);
  }
}

export function applyLocalMediaDeletion(rawItemId) {
  const itemId = Number(rawItemId);
  const removedItem = state.allItems.find(i => i.id === itemId) || null;
  state.allItems = state.allItems.filter(i => i.id !== itemId);
  state.itemsOffset = state.allItems.length;
  if (typeof state.itemsTotal === 'number' && state.itemsTotal > 0) {
    state.itemsTotal = Math.max(0, state.itemsTotal - 1);
  }
  const wasSelected = state.selectedIds.delete(itemId);
  if (removedItem && state.stats) {
    if (typeof state.stats.total === 'number') state.stats.total = Math.max(0, state.stats.total - 1);
    if (removedItem.favorite && typeof state.stats.favorites === 'number') state.stats.favorites = Math.max(0, state.stats.favorites - 1);
    const rType = removedItem.media_type || (removedItem.is_archive ? 'archive' : 'image');
    if ((rType === 'archive' || removedItem.is_archive) && typeof state.stats.archives === 'number') state.stats.archives = Math.max(0, state.stats.archives - 1);
    if (rType === 'video' && typeof state.stats.videos === 'number') state.stats.videos = Math.max(0, state.stats.videos - 1);
    if (rType === 'source' && typeof state.stats.sources === 'number') state.stats.sources = Math.max(0, state.stats.sources - 1);
    const rTags = Array.isArray(removedItem.tags) ? removedItem.tags : [];
    if (rTags.length === 0 && typeof state.stats.untagged === 'number') state.stats.untagged = Math.max(0, state.stats.untagged - 1);
    if (rTags.length > 0 && Array.isArray(state.stats.tags)) {
      const tagNames = new Set(rTags.map(tag => tag && tag.name).filter(Boolean));
      state.stats.tags.forEach(tag => {
        if (tag && tagNames.has(tag.name) && typeof tag.count === 'number') {
          tag.count = Math.max(0, tag.count - 1);
        }
      });
    }
  }
  const targetArtistId = removedItem?.artist_id || state.currentArtist?.id;
  if (targetArtistId) {
    scheduleFolderRenamesRefresh(targetArtistId);
  }
  return {removedItem, wasSelected, targetArtistId};
}

export function closeLightbox() {
  const lightbox = $('#lightbox');
  abortLightboxTextFetch();
  cancelActiveLightboxImageLoader();
  if (lightboxOpenRaf) {
    cancelAnimationFrame(lightboxOpenRaf);
    lightboxOpenRaf = 0;
  }
  if (lightboxOpenFallbackTimer) {
    clearTimeout(lightboxOpenFallbackTimer);
    lightboxOpenFallbackTimer = 0;
  }
  document.body.classList.remove('lightbox-open');
  setLightboxBackgroundInert(false);
  lightbox.classList.remove('is-open');
  lightbox.classList.add('is-closing');
  if (lightboxCloseTimer) clearTimeout(lightboxCloseTimer);
  const reducedMotion = typeof window.matchMedia === 'function'
    && window.matchMedia('(prefers-reduced-motion: reduce)').matches;
  lightboxCloseTimer = setTimeout(() => {
    lightbox.style.display = 'none';
    lightbox.classList.remove('is-closing');
    lightboxCloseTimer = 0;
  }, reducedMotion ? 0 : LIGHTBOX_CLOSE_MS);
  lightbox.classList.remove('text-mode');
  lightbox.classList.remove('caption-hidden');
  const toggleBtn = $('#lightboxInfoToggleBtn');
  if (toggleBtn) {
    toggleBtn.classList.add('active');
    toggleBtn.setAttribute('aria-pressed', 'true');
  }
  state.lightboxLoadToken += 1;
  // 关灯箱即失去「当前作品」：迟到的加标签/改日期完成回调仍会走
  // isCurrentLightboxItem，索引若停留在最后一项，它们会在已关闭的弹层上
  // 重开内联编辑器并抢走刚恢复的焦点。
  state.lightboxIndex = -1;
  clearLightboxPreloadCache();
  resetLightboxTransform();
  const img = $('#lightboxImg');
  img.onload = null;
  img.onerror = null;
  img.removeAttribute('src');
  img.style.display = 'none';
  img.classList.remove('loading', 'ready', 'failed', 'placeholder');
  delete img.dataset.fallbackSrc;
  const video = $('#lightboxVideo');
  clearLightboxVideoFallbackTimer(video);
  video.pause();
  video.removeAttribute('src');
  delete video.dataset.itemId;
  delete video.dataset.fileName;
  delete video.dataset.filePath;
  delete video.dataset.originalSrc;
  delete video.dataset.hlsSrc;
  delete video.dataset.hlsTried;
  delete video.dataset.compatibleSrc;
  delete video.dataset.compatibleTried;
  delete video.dataset.transcodeSrc;
  delete video.dataset.transcodeStatusSrc;
  delete video.dataset.transcodedSrc;
  delete video.dataset.loadToken;
  video.load();
  document.removeEventListener('keydown', onLightboxKey);
  const previousFocus = state.lastFocusedBeforeLightbox;
  state.lastFocusedBeforeLightbox = null;
  if (previousFocus && previousFocus.isConnected && previousFocus.focus) {
    previousFocus.focus();
  }
}
