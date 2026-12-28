// Lightbox: zoom/pan/pinch/double-tap, media loading with video fallback
// chains, text/source rendering, in-place tag/date editing, and deletion.

import { API, isEndpointUnavailableError, normalizeStars, scheduleFolderRenamesRefresh } from '../api.js';
import { state, storage, createLatestRequest, isActionBusy, setActionBusy } from '../store.js';
import {
  $, escHtml, formatSize, copyText, downloadFileName, renderTagNamesHtml, joinUiMeta, fileExtensionLabel,
} from '../utils.js';
import { toast, logUiAction, collectUiLogContext, frontendErrorText } from '../logging.js';
import { t } from '../i18n.js';
import {
  sanitizeTagList, collectTagEntries, filterTagCandidates,
  readTagTemplates, saveTagTemplate, deleteTagTemplate,
  renderTagSuggestHtml, renderTagTemplatePopoverHtml,
} from '../tag_picker.js';
import {
  syncFavoriteButtons, toggleItemFavorite, isGifItem, fileVersionParam, renderGrid, patchGridCard, jumpToTag,
} from './grid.js';
import {
  renderSidebar, renderToolbar, renderFolderTree, selectFolder, isGlobalSearchActive, syncClearSearch, loadItems,
} from './sidebar.js';
import { updateEditBar, invalidateDefaultGlobalEditTagCache } from './editbar.js';
import { selectArtist, syncBrowseUrl } from '../router.js';
import { registerLightboxImpl } from './lightbox_lazy.js';

const LIGHTBOX_ZOOM_MIN = 0.5;
const LIGHTBOX_ZOOM_MAX = 8;
const LIGHTBOX_ZOOM_STEP = 0.15;
export const LIGHTBOX_DOUBLE_CLICK_ZOOM = 2.5;
export const LIGHTBOX_DOUBLE_TAP_ZOOM = LIGHTBOX_DOUBLE_CLICK_ZOOM;
export const LIGHTBOX_VIDEO_RATES = [0.25, 0.5, 1, 1.25, 1.5, 2];
export const LIGHTBOX_VIDEO_FRAME_STEP = 1 / 30;
export const LIGHTBOX_VIDEO_PREFS_KEY = 'gallery.lightbox.videoPrefs';
export const LIGHTBOX_SLIDESHOW_INTERVALS = [3000, 5000, 8000, 15000];
export const LIGHTBOX_SLIDESHOW_INTERVAL_KEY = 'gallery.lightbox.slideshowIntervalMs';
export const LIGHTBOX_TAG_TEMPLATES_KEY = 'gallery.lightbox.tagTemplates';
const LIGHTBOX_TAG_TEMPLATES_MAX = 24;
const LIGHTBOX_DOUBLE_TAP_DELAY_MS = 320;
const LIGHTBOX_DOUBLE_TAP_DISTANCE_PX = 36;
const LIGHTBOX_SWIPE_LOCK_PX = 14;
const LIGHTBOX_SWIPE_THRESHOLD_PX = 64;
const LIGHTBOX_SWIPE_VELOCITY_PX_MS = 0.45;
export const LIGHTBOX_UNZOOMED_SCALE_EPSILON = 1.02;
export const LIGHTBOX_DISMISS_THRESHOLD_PX = 96;
export const LIGHTBOX_DISMISS_VELOCITY_PX_MS = 0.55;
const LIGHTBOX_WHEEL_NAV_DELAY = 180;
const LIGHTBOX_VIDEO_FALLBACK_DELAY_MS = 12000;
const VIDEO_TRANSCODE_POLL_INTERVAL_MS = 1000;
const VIDEO_TRANSCODE_WAIT_TIMEOUT_MS = 120000;
const LIGHTBOX_CLOSE_MS = 150;
const LIGHTBOX_OPEN_FALLBACK_MS = 120;
const LIGHTBOX_PRELOAD_LIMIT = 4;

const handledLightboxPointerEvents = new WeakSet();
const lightboxTextAbortController = createLatestRequest();
const lightboxArtistTagsById = new Map();
const lightboxPreloadCache = new Map();
const lightboxPreloadQueue = [];

let lightboxCloseTimer = 0;
let lightboxOpenRaf = 0;
let lightboxOpenFallbackTimer = 0;
let activeLightboxImageLoader = null;
let lightboxSwipe = null;
let lightboxRotation = 0;
let lightboxFlipH = false;
let lightboxLastPickedHex = '';
let lightboxVideoAbLoop = { a: null, b: null };
let applyingLightboxVideoPrefs = false;
let lightboxSlideshowTimer = 0;
let lightboxSlideshowRunning = false;
let lightboxSlideshowIntervalMs = 5000;
let lightboxSlideshowVisibilityBound = false;
let lightboxProToolbarHost = null;
let lightboxProToolbarEl = null;
let lightboxVideoControlsHost = null;
let lightboxVideoControlsEl = null;
let lightboxTagSuggestActiveIdx = -1;
let lightboxTagTemplateOpen = false;
let loadedMetadataDrawerMod = null;
let loadedStacksMod = null;
let lightboxBackgroundInert = false;
let lightboxPreloadGeneration = 0;
let lightboxPreloadActive = null;
let lightboxJustPanned = false;
let lightboxJustPannedTimer = 0;

function setBtnPressed(btn, active) {
  if (!btn) return;
  btn.classList.toggle('active', Boolean(active));
  btn.setAttribute('aria-pressed', String(Boolean(active)));
}

function clearLightboxOpenTimers() {
  if (lightboxOpenRaf) {
    cancelAnimationFrame(lightboxOpenRaf);
    lightboxOpenRaf = 0;
  }
  if (lightboxOpenFallbackTimer) {
    clearTimeout(lightboxOpenFallbackTimer);
    lightboxOpenFallbackTimer = 0;
  }
}

function computeLightboxTotal(items) {
  const nonLightboxLoaded = Math.max(0, (state.allItems ? state.allItems.length : 0) - items.length);
  return state.hasMoreItems && Number(state.itemsTotal) > items.length
    ? Math.max(items.length, Number(state.itemsTotal) - nonLightboxLoaded)
    : items.length;
}

function syncLightboxIndexBadge(items) {
  const indexEl = $('#lightboxInfo .lightbox-meta-index');
  if (indexEl && items.length > 0) {
    indexEl.textContent = `${state.lightboxIndex + 1} / ${computeLightboxTotal(items)}`;
  }
}

function jumpToLightboxIndex(items, idx) {
  state.lightboxIndex = idx;
  resetLightboxTransform();
  showLightboxImage(items);
}

function jumpLightboxToItemId(targetItemId) {
  const items = lightboxItems();
  const nextIdx = items.findIndex(row => Number(row.id) === Number(targetItemId));
  if (nextIdx < 0) return false;
  if (nextIdx !== state.lightboxIndex) jumpToLightboxIndex(items, nextIdx);
  return true;
}

function loadMetadataDrawerMod() {
  return loadedMetadataDrawerMod
    ? Promise.resolve(loadedMetadataDrawerMod)
    : import('./metadata_drawer.js').then(mod => (loadedMetadataDrawerMod = mod));
}

function loadStacksMod() {
  return loadedStacksMod
    ? Promise.resolve(loadedStacksMod)
    : import('./stacks.js').then(mod => (loadedStacksMod = mod));
}

function refreshLightboxArtistState(artistId, includeFolders = false) {
  if (!artistId || !state.currentArtist || Number(state.currentArtist.id) !== Number(artistId)) return;
  const reqs = [API.get(`/api/artists/${artistId}/stats`)];
  if (includeFolders) reqs.push(API.get(`/api/folders?artist_id=${artistId}`));
  Promise.all(reqs).then(([stats, folders]) => {
    if (!state.currentArtist || Number(state.currentArtist.id) !== Number(artistId)) return;
    if (stats) state.stats = stats;
    if (includeFolders && folders) state.folders = folders;
    renderSidebar();
    renderToolbar();
    if (includeFolders) renderFolderTree();
  }).catch(() => {});
}

export function toggleLightboxMetadata() {
  const item = lightboxItems()[state.lightboxIndex];
  if (!item) return Promise.resolve(false);
  return loadMetadataDrawerMod().then(mod => mod.toggleLightboxMetadataDrawer(item)).catch(() => false);
}

function cancelActiveLightboxImageLoader() {
  if (!activeLightboxImageLoader) return;
  const loader = activeLightboxImageLoader;
  activeLightboxImageLoader = null;
  loader.onload = null;
  loader.onerror = null;
  try { loader.src = ''; } catch (e) {}
}

function clearActiveLightboxImageLoader(loader) {
  if (activeLightboxImageLoader === loader) activeLightboxImageLoader = null;
}

function markLightboxOpen(lightbox) {
  clearLightboxOpenTimers();
  lightbox.classList.add('is-open');
}

function lightboxPreviewPlaceholderUrl(item) {
  if (!item || item.id == null) return '';
  const thumb = $(`#grid .card[data-id="${item.id}"]`)?.querySelector('img.thumb');
  if (!thumb || thumb.classList.contains('failed')) return '';
  if (thumb.dataset.imageLoaded !== '1' && !(thumb.complete && thumb.naturalWidth > 0)) return '';
  return thumb.currentSrc || thumb.src || '';
}

function clearLightboxVideoFallbackTimer(video) {
  if (!video || !video.dataset.videoFallbackTimer) return;
  clearTimeout(Number(video.dataset.videoFallbackTimer));
  delete video.dataset.videoFallbackTimer;
}

const VIDEO_DATASET_KEYS = [
  'itemId', 'fileName', 'filePath', 'originalSrc', 'hlsSrc', 'hlsTried',
  'compatibleSrc', 'compatibleTried', 'transcodeSrc', 'transcodeStatusSrc',
  'transcodedSrc', 'transcodeTried', 'loadToken',
];

function resetLightboxVideo(video) {
  if (!video) return;
  clearLightboxVideoFallbackTimer(video);
  video.pause();
  video.removeAttribute('src');
  for (const key of VIDEO_DATASET_KEYS) delete video.dataset[key];
  video.load();
}

function resetLightboxImg(img, { loading = false, alt = '' } = {}) {
  if (!img) return;
  img.onload = null;
  img.onerror = null;
  img.style.display = 'none';
  img.classList.remove('loading', 'ready', 'failed', 'placeholder');
  if (loading) img.classList.add('loading');
  img.removeAttribute('src');
  if (alt !== undefined) img.alt = alt;
  delete img.dataset.fallbackSrc;
}

function lightboxVideoLogData(video, extra = {}) {
  return collectUiLogContext({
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
    ...extra,
  });
}

function logLightboxVideoEvent(event, video, extra = {}) {
  if (video?.dataset?.filePath) logUiAction(event, lightboxVideoLogData(video, extra));
}

function switchLightboxVideoToTranscode(video, reason) {
  if (!video?.dataset?.filePath || !video.dataset.transcodeSrc || video.dataset.transcodeTried === '1') {
    return false;
  }
  clearLightboxVideoFallbackTimer(video);
  video.dataset.transcodeTried = '1';
  logLightboxVideoEvent('video_transcode_start', video, { reason });
  startLightboxVideoTranscode(video);
  return true;
}

function switchLightboxVideoToCompatible(video, reason) {
  const compatibleSrc = video?.dataset?.compatibleSrc || '';
  if (!video?.dataset?.filePath || !compatibleSrc || video.dataset.compatibleTried === '1') return false;
  const wasPlaying = !video.paused && !video.ended;
  clearLightboxVideoFallbackTimer(video);
  video.dataset.compatibleTried = '1';
  logLightboxVideoEvent('video_fallback_start', video, { reason });
  video.src = compatibleSrc;
  video.load();
  if (wasPlaying && video.play) {
    video.play().catch(error => {
      logLightboxVideoEvent('video_fallback_play_rejected', video, { message: frontendErrorText(error) });
    });
  }
  return true;
}

function shouldUseVideoHls() {
  const ua = navigator.userAgent || '';
  const vendor = navigator.vendor || '';
  const isIOS = /iPad|iPhone|iPod/.test(ua) || (navigator.platform === 'MacIntel' && navigator.maxTouchPoints > 1);
  const isSafari = /Safari/.test(ua) && /Apple/.test(vendor) && !/Chrome|CriOS|FxiOS|Edg|OPR|Android/.test(ua);
  return isIOS || isSafari;
}

function setLightboxVideoStatus(text) {
  const status = $('#lightboxInfo')?.querySelector('[data-video-status]');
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
  if (!video?.dataset?.filePath || !video.dataset.transcodeStatusSrc) return;
  const token = video.dataset.loadToken || '';
  const startedAt = performance.now();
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
    if (status.status !== 'ready') throw new Error(status.error || 'video transcode did not finish');
    video.src = video.dataset.transcodedSrc;
    video.load();
    setLightboxVideoStatus('Safari 视频准备完成');
    logLightboxVideoEvent('video_transcode_ready', video, {
      key: status.key || '',
      elapsed_ms: Math.round(performance.now() - startedAt),
    });
  } catch (error) {
    if (token !== video.dataset.loadToken) return;
    setLightboxVideoStatus('Safari 视频准备失败，正在尝试兼容流');
    logLightboxVideoEvent('video_transcode_error', video, {
      message: frontendErrorText(error),
      elapsed_ms: Math.round(performance.now() - startedAt),
    });
    if (!switchLightboxVideoToCompatible(video, 'transcode_error')) {
      showLightboxVideoFailure(video, 'transcode_error');
    }
  }
}

function showLightboxVideoFailure(video, reason) {
  if (!video?.dataset?.filePath) return;
  setLightboxVideoStatus('视频加载失败：文件不可访问或格式不受支持');
  logLightboxVideoEvent('video_terminal_error', video, { reason });
}

function handleLightboxVideoReadinessFailure(video, reason) {
  if (video?.dataset?.hlsTried === '1' && video.dataset.transcodeTried !== '1') {
    return switchLightboxVideoToTranscode(video, reason);
  }
  if (video && reason !== 'media_error') {
    logLightboxVideoEvent('video_stream_waiting', video, { reason });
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
    if (video.readyState < 3) handleLightboxVideoReadinessFailure(video, 'canplay_timeout');
  }, LIGHTBOX_VIDEO_FALLBACK_DELAY_MS));
}

function sanitizeVideoPrefs(raw = {}) {
  const volNum = Number(raw?.volume);
  const rateNum = Number(raw?.playbackRate);
  return {
    muted: Boolean(raw && raw.muted),
    volume: Number.isFinite(volNum) ? Math.max(0, Math.min(1, Number(volNum.toFixed(2)))) : 1,
    playbackRate: Number.isFinite(rateNum) && rateNum >= 0.25 && rateNum <= 4
      ? Number(rateNum.toFixed(2))
      : 1,
    loop: Boolean(raw && raw.loop),
  };
}

export function readLightboxVideoPrefs() {
  const parsed = storage.getJson(LIGHTBOX_VIDEO_PREFS_KEY, null);
  return sanitizeVideoPrefs(parsed && typeof parsed === 'object' ? parsed : {});
}

export function writeLightboxVideoPrefs(patch = {}) {
  const next = sanitizeVideoPrefs({
    ...readLightboxVideoPrefs(),
    ...(patch && typeof patch === 'object' ? patch : {}),
  });
  storage.setJson(LIGHTBOX_VIDEO_PREFS_KEY, next);
  return next;
}

export function applyLightboxVideoPrefs(video, prefs = readLightboxVideoPrefs()) {
  const safe = sanitizeVideoPrefs(prefs);
  if (!video) return safe;
  applyingLightboxVideoPrefs = true;
  try {
    video.muted = safe.muted;
    video.volume = safe.volume;
    video.playbackRate = safe.playbackRate;
    video.loop = safe.loop;
  } catch (e) {} finally {
    applyingLightboxVideoPrefs = false;
  }
  return safe;
}

export function setVideoAbLoopPoint(point, time, current = lightboxVideoAbLoop, duration = Infinity) {
  const base = {
    a: Number.isFinite(current?.a) && current.a >= 0 ? Number(current.a) : null,
    b: Number.isFinite(current?.b) && current.b >= 0 ? Number(current.b) : null,
  };
  if (point === 'clear') return { a: null, b: null };
  const rawTime = Number(time);
  if (!Number.isFinite(rawTime) || rawTime < 0) return base;
  const maxDur = Number.isFinite(duration) && duration > 0 ? Number(duration) : Infinity;
  const clamped = Number(Math.min(rawTime, maxDur).toFixed(3));
  if (point === 'a') {
    return { a: clamped, b: base.b != null && base.b > clamped + 0.05 ? base.b : null };
  }
  if (point === 'b') {
    if (base.a == null) return clamped <= 0.05 ? base : { a: 0, b: clamped };
    if (Math.abs(clamped - base.a) < 0.05) return base;
    return clamped < base.a ? { a: clamped, b: base.a } : { a: base.a, b: clamped };
  }
  return base;
}

export function resolveVideoAbLoopSeek(currentTime, abLoop = lightboxVideoAbLoop) {
  const cur = Number(currentTime);
  if (!Number.isFinite(cur) || !abLoop) return null;
  const { a, b } = abLoop;
  return Number.isFinite(a) && Number.isFinite(b) && b > a && cur >= b ? a : null;
}

export function stepLightboxVideoFrame(video, direction = 1, { requirePaused = true } = {}) {
  if (!video || (requirePaused && !video.paused)) return false;
  const cur = Number(video.currentTime);
  const base = Number.isFinite(cur) && cur >= 0 ? cur : 0;
  let next = Math.max(0, base + (direction >= 0 ? 1 : -1) * LIGHTBOX_VIDEO_FRAME_STEP);
  if (Number.isFinite(video.duration) && video.duration > 0) next = Math.min(video.duration, next);
  try {
    video.currentTime = Number(next.toFixed(4));
    return true;
  } catch (e) {
    return false;
  }
}

export function formatVideoTimecode(seconds) {
  const num = Number(seconds);
  if (!Number.isFinite(num) || num < 0) return '--';
  const mins = Math.floor(num / 60);
  const secs = Math.floor(num % 60);
  const tenths = Math.floor((num % 1) * 10);
  return `${mins}:${String(secs).padStart(2, '0')}.${tenths}`;
}

export function captureLightboxVideoFrame(video, item = null) {
  if (!video) return false;
  const w = Number(video.videoWidth || 0);
  const h = Number(video.videoHeight || 0);
  if (w <= 0 || h <= 0) {
    toast(t('视频尚未就绪，无法截帧'), 'warn');
    return false;
  }
  try {
    const canvas = document.createElement('canvas');
    canvas.width = w;
    canvas.height = h;
    const ctx = typeof canvas.getContext === 'function' ? canvas.getContext('2d') : null;
    if (!ctx) {
      toast(t('截帧失败'), 'error');
      return false;
    }
    ctx.drawImage(video, 0, 0, w, h);
    const rawName = (item?.file_name || video.dataset?.fileName || 'video').replace(/\.[^.]+$/, '');
    const tc = formatVideoTimecode(video.currentTime || 0).replace(/[:.]/g, '-');
    const fileName = `${rawName}_${tc}.png`;
    const triggerDownload = (href, revoke = false) => {
      const a = document.createElement('a');
      a.href = href;
      a.download = fileName;
      document.body.appendChild(a);
      a.click();
      a.remove();
      if (revoke && typeof URL?.revokeObjectURL === 'function') {
        setTimeout(() => URL.revokeObjectURL(href), 1500);
      }
      toast(t('已保存截帧图片'), 'success');
    };
    if (typeof canvas.toBlob === 'function' && typeof URL?.createObjectURL === 'function') {
      canvas.toBlob(blob => {
        if (!blob) {
          toast(t('截帧失败'), 'error');
          return;
        }
        triggerDownload(URL.createObjectURL(blob), true);
      }, 'image/png');
    } else if (typeof canvas.toDataURL === 'function') {
      triggerDownload(canvas.toDataURL('image/png'), false);
    } else {
      toast(t('截帧失败'), 'error');
      return false;
    }
    return true;
  } catch (err) {
    toast(t('截帧失败'), 'error');
    return false;
  }
}

export function bindLightboxVideoDiagnostics() {
  const video = $('#lightboxVideo');
  if (!video || video.dataset.diagnosticsBound === '1') return;
  video.dataset.diagnosticsBound = '1';
  video.addEventListener('loadstart', () => logLightboxVideoEvent('video_loadstart', video));
  video.addEventListener('loadedmetadata', () => {
    if (video.dataset.filePath) {
      applyLightboxVideoPrefs(video);
      syncLightboxVideoControls();
    }
    logLightboxVideoEvent('video_loadedmetadata', video, {
      duration: Number.isFinite(video.duration) ? Number(video.duration.toFixed(3)) : null,
      video_width: video.videoWidth || 0,
      video_height: video.videoHeight || 0,
    });
  });
  video.addEventListener('volumechange', () => {
    if (!applyingLightboxVideoPrefs && video.dataset.filePath) {
      writeLightboxVideoPrefs({ muted: Boolean(video.muted), volume: Number(video.volume) });
    }
  });
  video.addEventListener('ratechange', () => {
    if (!applyingLightboxVideoPrefs && video.dataset.filePath) {
      writeLightboxVideoPrefs({ playbackRate: Number(video.playbackRate) });
      syncLightboxVideoControls();
    }
  });
  video.addEventListener('timeupdate', () => {
    const seekTo = resolveVideoAbLoopSeek(video.currentTime, lightboxVideoAbLoop);
    if (seekTo != null) {
      try { video.currentTime = seekTo; } catch (e) {}
    }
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
    } else {
      handleLightboxVideoReadinessFailure(video, 'media_error');
    }
  });
}

export function supportsEyeDropper() {
  return typeof window !== 'undefined' && typeof window.EyeDropper === 'function';
}

export async function pickLightboxColor() {
  if (!supportsEyeDropper()) return null;
  stopLightboxSlideshow();
  try {
    const result = await new window.EyeDropper().open();
    const hex = String(result?.sRGBHex || '').trim().toUpperCase();
    if (!hex) return null;
    lightboxLastPickedHex = hex;
    syncLightboxProToolbar();
    const copied = await copyText(hex);
    toast(copied ? t('已吸取并复制颜色 {hex}', { hex }) : t('已吸取颜色 {hex}', { hex }), 'success');
    return hex;
  } catch (err) {
    if (err && err.name === 'AbortError') return null;
    toast(t('取色失败'), 'error');
    return null;
  }
}

export function readLightboxSlideshowInterval() {
  const raw = Number(storage.get(LIGHTBOX_SLIDESHOW_INTERVAL_KEY));
  return LIGHTBOX_SLIDESHOW_INTERVALS.includes(raw) ? raw : 5000;
}

export function isLightboxSlideshowRunning() {
  return lightboxSlideshowRunning;
}

export function setLightboxSlideshowInterval(ms) {
  const num = Number(ms);
  const next = LIGHTBOX_SLIDESHOW_INTERVALS.includes(num) ? num : 5000;
  lightboxSlideshowIntervalMs = next;
  storage.set(LIGHTBOX_SLIDESHOW_INTERVAL_KEY, String(next));
  if (lightboxSlideshowRunning) scheduleNextSlideshowStep();
  syncLightboxProToolbar();
  return next;
}

export function stopLightboxSlideshow() {
  if (lightboxSlideshowTimer) {
    clearTimeout(lightboxSlideshowTimer);
    lightboxSlideshowTimer = 0;
  }
  if (!lightboxSlideshowRunning) {
    syncLightboxProToolbar();
    return false;
  }
  lightboxSlideshowRunning = false;
  syncLightboxProToolbar();
  return true;
}

function scheduleNextSlideshowStep() {
  if (lightboxSlideshowTimer) {
    clearTimeout(lightboxSlideshowTimer);
    lightboxSlideshowTimer = 0;
  }
  if (!lightboxSlideshowRunning) return;
  lightboxSlideshowTimer = setTimeout(() => {
    lightboxSlideshowTimer = 0;
    if (!lightboxSlideshowRunning || state.lightboxIndex < 0 || (typeof document !== 'undefined' && document.hidden)) {
      stopLightboxSlideshow();
      return;
    }
    const video = $('#lightboxVideo');
    if (getCurrentLightboxMediaKind() === 'video' && video?.style.display !== 'none' && video?.paused === false && !video.ended) {
      scheduleNextSlideshowStep();
      return;
    }
    const items = lightboxItems();
    if (state.lightboxIndex >= items.length - 1 && !state.hasMoreItems) {
      stopLightboxSlideshow();
      toast(t('幻灯片已播放完毕'), 'info');
      return;
    }
    moveLightbox(1, { fromSlideshow: true });
    if (lightboxSlideshowRunning) scheduleNextSlideshowStep();
  }, lightboxSlideshowIntervalMs);
}

export function startLightboxSlideshow(intervalMs) {
  if (intervalMs !== undefined) {
    const num = Number(intervalMs);
    if (LIGHTBOX_SLIDESHOW_INTERVALS.includes(num)) lightboxSlideshowIntervalMs = num;
  } else {
    lightboxSlideshowIntervalMs = readLightboxSlideshowInterval();
  }
  if (state.lightboxIndex < 0) return false;
  lightboxSlideshowRunning = true;
  if (!lightboxSlideshowVisibilityBound && typeof document?.addEventListener === 'function') {
    lightboxSlideshowVisibilityBound = true;
    document.addEventListener('visibilitychange', () => {
      if (document.hidden) stopLightboxSlideshow();
    });
  }
  scheduleNextSlideshowStep();
  syncLightboxProToolbar();
  return true;
}

export function toggleLightboxSlideshow() {
  if (lightboxSlideshowRunning) {
    stopLightboxSlideshow();
    return false;
  }
  return startLightboxSlideshow();
}

function getCurrentLightboxMediaKind() {
  const item = state.lightboxIndex >= 0 ? lightboxItems()[state.lightboxIndex] : null;
  return item ? (item.media_type || (item.is_archive ? 'archive' : 'image')) : 'image';
}

function isLightboxImageReadyForProTools() {
  const mediaType = getCurrentLightboxMediaKind();
  if (mediaType === 'image') return true;
  if (mediaType === 'source') {
    const img = $('#lightboxImg');
    return Boolean(img && img.style.display !== 'none' && img.classList.contains('ready'));
  }
  return false;
}

function resolveLightboxItemFolderRel(item) {
  if (!item) return '';
  const normFile = String(item.real_file_path || item.file_path || '').replace(/\\/g, '/');
  const normArtist = String(item.artist_path || state.currentArtist?.path || '')
    .replace(/\\/g, '/').replace(/\/+$/, '');
  const lastSlash = normFile.lastIndexOf('/');
  if (lastSlash > 0 && normArtist) {
    const dir = normFile.slice(0, lastSlash);
    if (dir.startsWith(normArtist + '/')) return normFile.slice(normArtist.length + 1, lastSlash);
    if (dir === normArtist) return '';
  }
  return item.folder_name || '';
}

function isLightboxUgoiraCandidate(item) {
  if (!item) return false;
  return Boolean(item.is_ugoira || /\.(ugoira|zip)$/i.test(String(item.file_name || item.file_path || '')));
}

async function setLightboxItemStars(item, requestedStars) {
  if (!item?.id) return false;
  if (state.readOnlyMode) {
    toast(t('只读模式下不可修改'), 'warn');
    return false;
  }
  const prev = normalizeStars(item.stars);
  const next = prev === normalizeStars(requestedStars) ? 0 : normalizeStars(requestedStars);
  const applyStars = value => {
    item.stars = value;
    syncLightboxProToolbar();
    patchGridCard(item.id);
  };
  applyStars(next);
  try {
    const res = await API.setItemStars(item.id, next);
    const confirmed = res && res.stars != null ? normalizeStars(res.stars) : next;
    applyStars(confirmed);
    toast(confirmed > 0 ? t('已评分为 {stars} 星', { stars: confirmed }) : t('已清除星级评分'), 'success');
    return true;
  } catch (e) {
    applyStars(prev);
    toast(
      isEndpointUnavailableError(e) ? t('当前后端暂未启用星级评分') : t('更新星级评分失败'),
      isEndpointUnavailableError(e) ? 'info' : 'error'
    );
    return false;
  }
}

async function openLightboxReaderFeature(item, mode) {
  if (!item) return;
  stopLightboxSlideshow();
  try {
    const mod = await import('./reader.js');
    if (mode === 'ugoira') {
      if (typeof mod?.openUgoiraPlayer !== 'function') {
        toast(t('动图播放器暂不可用'), 'info');
        return;
      }
      await mod.openUgoiraPlayer(item);
      return;
    }
    if (typeof mod?.openReaderModal !== 'function') {
      toast(t('阅读器模块暂不可用'), 'info');
      return;
    }
    const isArchive = item.media_type === 'archive' || Boolean(item.is_archive);
    const artistId = Number(item.artist_id || state.currentArtist?.id || 0);
    if (isArchive) {
      await mod.openReaderModal({ itemId: item.id, title: item.file_name || '' });
    } else if (artistId > 0) {
      const folderRel = resolveLightboxItemFolderRel(item);
      await mod.openReaderModal({
        artistId,
        folder: folderRel,
        title: folderRel || item.artist_name || state.currentArtist?.name || item.file_name || '',
      });
    } else {
      toast(t('当前作品缺少可阅读的文件夹或压缩包上下文'), 'info');
    }
  } catch (_) {
    toast(mode === 'ugoira' ? t('动图播放器加载失败') : t('阅读器模块加载失败'), 'error');
  }
}

export function evaluateLightboxSwipeGesture({
  dx = 0, dy = 0, elapsedMs = 200, zoom = 1, locked = null,
  canPrev = true, canNext = true, allowVerticalDismiss = true,
} = {}) {
  if (Number(zoom || 1) > LIGHTBOX_UNZOOMED_SCALE_EPSILON) {
    return { allowed: false, axis: null, action: 'none', translateX: 0, translateY: 0, backdropOpacity: 1 };
  }
  const numDx = Number(dx || 0);
  const numDy = Number(dy || 0);
  const dt = Math.max(1, Number(elapsedMs || 1));
  let axis = locked || null;
  if (!axis) {
    if (Math.abs(numDx) >= LIGHTBOX_SWIPE_LOCK_PX && Math.abs(numDx) > Math.abs(numDy) * 1.2) {
      axis = 'x';
    } else if (allowVerticalDismiss && numDy >= LIGHTBOX_SWIPE_LOCK_PX && Math.abs(numDy) > Math.abs(numDx) * 1.15) {
      axis = 'y';
    }
  }
  if (axis === 'x') {
    const resistance = ((!canPrev && numDx > 0) || (!canNext && numDx < 0)) ? 0.3 : 1;
    const shouldNav = Math.abs(numDx) >= LIGHTBOX_SWIPE_THRESHOLD_PX
      || (Math.abs(numDx) >= 30 && Math.abs(numDx) / dt >= LIGHTBOX_SWIPE_VELOCITY_PX_MS);
    return {
      allowed: true,
      axis: 'x',
      action: shouldNav ? (numDx < 0 ? 'next' : 'prev') : 'snap-back',
      translateX: Math.round(numDx * resistance),
      translateY: 0,
      backdropOpacity: 1,
    };
  }
  if (axis === 'y') {
    if (!allowVerticalDismiss) {
      return { allowed: true, axis: 'y', action: 'snap-back', translateX: 0, translateY: 0, backdropOpacity: 1 };
    }
    const shouldDismiss = numDy >= LIGHTBOX_DISMISS_THRESHOLD_PX
      || (numDy >= 48 && numDy / dt >= LIGHTBOX_DISMISS_VELOCITY_PX_MS);
    return {
      allowed: true,
      axis: 'y',
      action: shouldDismiss ? 'close' : 'snap-back',
      translateX: 0,
      translateY: Math.round(numDy > 0 ? numDy : numDy * 0.15),
      backdropOpacity: numDy > 0 ? Math.max(0.25, Number((1 - numDy / 320).toFixed(3))) : 1,
    };
  }
  return { allowed: true, axis: null, action: 'none', translateX: 0, translateY: 0, backdropOpacity: 1 };
}

function resetLightboxSwipeVisuals() {
  const lightbox = $('#lightbox');
  const stage = $('#lightboxStage');
  if (lightbox) {
    lightbox.classList?.remove('is-swiping');
    if (lightbox.style) lightbox.style.opacity = '';
  }
  if (stage) {
    stage.classList?.remove('is-swiping');
    if (stage.style) stage.style.transform = '';
  }
}

function lbSvg(paths) {
  return `<span class="btn-glyph" aria-hidden="true"><svg viewBox="0 0 24 24" width="16" height="16"`
    + ` fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">`
    + `${paths}</svg></span>`;
}

function ensureLightboxProChrome() {
  const lightbox = $('#lightbox');
  if (!lightbox || typeof document?.createElement !== 'function') return;

  if (!lightboxProToolbarEl || lightboxProToolbarHost !== lightbox) {
    const bar = document.createElement('div');
    bar.id = 'lightboxProToolbar';
    bar.className = 'lightbox-pro-toolbar';
    bar.setAttribute('role', 'toolbar');
    bar.setAttribute('aria-label', t('灯箱工具栏'));
    const intervalsHtml = LIGHTBOX_SLIDESHOW_INTERVALS
      .map(ms => `<option value="${ms}">${ms / 1000}s</option>`).join('');
    const starsHtml = [1, 2, 3, 4, 5].map(n => {
      const label = escHtml(t('设为 {stars} 星', { stars: n }));
      return `<button type="button" class="btn btn-ghost btn-icon lb-star-btn" data-lb-star="${n}"`
        + ` aria-pressed="false" title="${label}" aria-label="${label}">\u2605</button>`;
    }).join('');
    const lbBtn = (cls, action, title, label, body, extra = '') => (
      `<button type="button" class="btn btn-ghost ${cls}" data-lb-action="${action}"`
      + `${extra} title="${escHtml(title)}"`
      + `${label ? ` aria-label="${escHtml(label)}"` : ''}>${body}</button>`
    );
    bar.innerHTML = `
      <div class="lb-grp" data-lightbox-image-tools>
        ${lbBtn('btn-icon lb-btn', 'rotate-ccw', t('逆时针旋转 90° (Shift+R)'), t('逆时针旋转 90°'), lbSvg('<path d="M3 12a9 9 0 1 0 3-6.7L3 8"/><path d="M3 3v5h5"/>'))}
        ${lbBtn('btn-icon lb-btn', 'rotate-cw', t('顺时针旋转 90° (R)'), t('顺时针旋转 90°'), lbSvg('<path d="M21 12a9 9 0 1 1-3-6.7L21 8"/><path d="M21 3v5h-5"/>'))}
        ${lbBtn('btn-icon lb-btn', 'flip-h', t('水平镜像翻转 (H)'), t('水平镜像翻转'), lbSvg('<path d="M12 3v18"/><path d="m8 7-5 5 5 5V7Z"/><path d="m16 7 5 5-5 5V7Z"/>'), ' aria-pressed="false"')}
        ${lbBtn('btn-sm lb-btn lb-txt', 'zoom-1to1', t('切换 1:1 原始像素 (1)'), t('切换 1:1 原始像素'), '1:1', ' aria-pressed="false"')}
        ${lbBtn(
          'btn-icon lb-btn', 'eyedropper', t('吸管取色'), t('吸管取色'),
          lbSvg('<path d="m2 22 1-1h3l9-9"/><path d="M3 21v-3l9-9"/><path d="m15 6 3.4-3.4a2.1 2.1 0 1 1 3 3L18 9l.4.4a2.1 2.1 0 1 1-3 3l-3.8-3.8a2.1 2.1 0 1 1 3-3l.4.4Z"/>'),
          supportsEyeDropper() ? '' : ' hidden'
        )}
        ${lbBtn('btn-sm lb-swatch', 'copy-hex', t('点击复制色值'), t('复制色值'), '', ' hidden')}
      </div>
      <span class="lb-div" data-lightbox-image-divider aria-hidden="true"></span>
      <div class="lb-grp lb-stars-grp" data-lightbox-stars role="group" aria-label="${escHtml(t('星级评分'))}">${starsHtml}</div>
      <span class="lb-div" aria-hidden="true"></span>
      <div class="lb-grp" data-lightbox-slideshow-tools>
        ${lbBtn('btn-sm lb-btn lb-txt', 'reader', t('以沉浸阅读器浏览当前图集'), t('沉浸阅读'), t('沉浸阅读'))}
        ${lbBtn('btn-sm lb-btn lb-txt', 'ugoira', t('播放 Ugoira 动图'), t('播放 Ugoira 动图'), 'Ugoira', ' hidden')}
        ${lbBtn('btn-sm lb-btn lb-txt', 'metadata', t('详情与元数据 (M / Shift+I)'), t('详情与元数据'), t('元数据'), ' id="lightboxMetadataBtn" aria-pressed="false"')}
        ${lbBtn('btn-sm lb-btn lb-txt', 'similar', t('查找视觉相似与差分变体'), t('相似变体'), t('相似'))}
        ${lbBtn('btn-sm lb-btn lb-txt', 'slideshow-toggle', t('幻灯片自动播放'), '', t('幻灯片'), ' aria-pressed="false"')}
        <select class="lb-sel" data-lb-slideshow-interval aria-label="${escHtml(t('幻灯片翻页间隔'))}">${intervalsHtml}</select>
        ${lbBtn('btn-icon lb-btn', 'shortcuts', t('快捷键速查 (?)'), t('快捷键速查'), '?')}
      </div>
    `;
    const curItem = () => lightboxItems()[state.lightboxIndex] || null;
    const actions = {
      'rotate-ccw': () => rotateLightbox(-90),
      'rotate-cw': () => rotateLightbox(90),
      'flip-h': () => toggleLightboxFlipH(),
      'zoom-1to1': () => toggleLightboxActualSizeZoom(),
      eyedropper: () => pickLightboxColor(),
      'copy-hex': () => {
        if (!lightboxLastPickedHex) return;
        copyText(lightboxLastPickedHex).then(ok => {
          toast(ok ? t('已复制颜色 {hex}', { hex: lightboxLastPickedHex }) : t('复制失败'), ok ? 'success' : 'error');
        });
      },
      reader: () => { const cur = curItem(); if (cur) openLightboxReaderFeature(cur, 'reader'); },
      ugoira: () => { const cur = curItem(); if (cur) openLightboxReaderFeature(cur, 'ugoira'); },
      metadata: () => toggleLightboxMetadata(),
      similar: () => {
        const cur = curItem();
        if (cur) {
          loadStacksMod()
            .then(mod => mod.syncLightboxStackStrip(cur, { forceSimilar: true, onSelectMember: jumpLightboxToItemId }))
            .catch(() => {});
        }
      },
      'slideshow-toggle': () => toggleLightboxSlideshow(),
      shortcuts: () => {
        stopLightboxSlideshow();
        import('./shortcuts.js').then(mod => mod.openShortcutsDialog?.()).catch(() => {});
      },
    };
    bar.addEventListener('click', e => {
      e.stopPropagation();
      const starTarget = e.target instanceof Element ? e.target.closest('[data-lb-star]') : null;
      if (starTarget) {
        const cur = curItem();
        if (cur) setLightboxItemStars(cur, Number(starTarget.dataset.lbStar));
        return;
      }
      const target = e.target instanceof Element ? e.target.closest('[data-lb-action]') : null;
      if (target) actions[target.dataset.lbAction]?.();
    });
    bar.addEventListener('change', e => {
      e.stopPropagation();
      const sel = e.target instanceof Element ? e.target.closest('[data-lb-slideshow-interval]') : null;
      if (sel) setLightboxSlideshowInterval(Number(sel.value));
    });
    bar.addEventListener('pointerdown', e => e.stopPropagation());
    lightbox.appendChild(bar);
    lightboxProToolbarEl = bar;
    lightboxProToolbarHost = lightbox;
  }

  if (!lightboxVideoControlsEl || lightboxVideoControlsHost !== lightbox) {
    const vbar = document.createElement('div');
    vbar.id = 'lightboxVideoControls';
    vbar.className = 'lightbox-video-controls';
    vbar.hidden = true;
    vbar.setAttribute('role', 'toolbar');
    vbar.setAttribute('aria-label', t('视频专业控制'));
    const vBtn = (action, title, label, extra = '') => (
      `<button type="button" class="btn btn-ghost btn-sm lb-vbtn" data-lb-vaction="${action}"`
      + `${extra} title="${escHtml(title)}">${label}</button>`
    );
    const rateOptions = LIGHTBOX_VIDEO_RATES.map(rate => `<option value="${rate}">${rate}x</option>`).join('');
    vbar.innerHTML = `<label class="lb-vrate"><span>${t('倍速')}</span>`
      + `<select class="lb-sel" data-lb-video-rate aria-label="${escHtml(t('视频播放倍速'))}">${rateOptions}</select></label>`
      + vBtn('loop', t('单曲循环'), t('循环'), ' aria-pressed="false"')
      + `<span class="lb-div" aria-hidden="true"></span>`
      + vBtn('ab-a', t('设置 A-B 循环起点'), t('设 A'))
      + vBtn('ab-b', t('设置 A-B 循环终点'), t('设 B'))
      + vBtn('ab-clear', t('清除 A-B 片段循环'), t('清除 A-B'), ' hidden')
      + `<span class="lb-div" aria-hidden="true"></span>`
      + vBtn('frame-prev', t('上一帧 (,)'), t('上一帧'), ` aria-label="${escHtml(t('上一帧'))}"`)
      + vBtn('frame-next', t('下一帧 (.)'), t('下一帧'), ` aria-label="${escHtml(t('下一帧'))}"`)
      + vBtn('capture', t('截取当前画面为 PNG'), t('截帧'));
    const stepFrame = (video, dir) => {
      if (!video.paused) video.pause?.();
      stepLightboxVideoFrame(video, dir, { requirePaused: false });
    };
    const vActions = {
      loop: video => {
        video.loop = !video.loop;
        writeLightboxVideoPrefs({ loop: video.loop });
        syncLightboxVideoControls();
      },
      'ab-a': video => {
        lightboxVideoAbLoop = setVideoAbLoopPoint('a', video.currentTime, lightboxVideoAbLoop, video.duration);
        syncLightboxVideoControls();
      },
      'ab-b': video => {
        const prev = lightboxVideoAbLoop;
        const next = setVideoAbLoopPoint('b', video.currentTime, prev, video.duration);
        if (next.b == null && prev.b == null) {
          toast(t('请将 B 点设在大于 A 点的位置'), 'warn');
        } else {
          lightboxVideoAbLoop = next;
          if (next.a != null && next.b != null && video.currentTime >= next.b) {
            try { video.currentTime = next.a; } catch (err) {}
          }
        }
        syncLightboxVideoControls();
      },
      'ab-clear': () => {
        lightboxVideoAbLoop = setVideoAbLoopPoint('clear');
        syncLightboxVideoControls();
      },
      'frame-prev': video => stepFrame(video, -1),
      'frame-next': video => stepFrame(video, 1),
      capture: video => captureLightboxVideoFrame(video, lightboxItems()[state.lightboxIndex] || null),
    };
    vbar.addEventListener('click', e => {
      e.stopPropagation();
      const target = e.target instanceof Element ? e.target.closest('[data-lb-vaction]') : null;
      const video = $('#lightboxVideo');
      if (target && video) vActions[target.dataset.lbVaction]?.(video);
    });
    vbar.addEventListener('change', e => {
      e.stopPropagation();
      const sel = e.target instanceof Element ? e.target.closest('[data-lb-video-rate]') : null;
      if (!sel) return;
      const nextRate = Number(sel.value);
      if (!Number.isFinite(nextRate) || nextRate <= 0) return;
      writeLightboxVideoPrefs({ playbackRate: nextRate });
      const video = $('#lightboxVideo');
      if (video) {
        applyingLightboxVideoPrefs = true;
        try { video.playbackRate = nextRate; } catch (err) {} finally {
          applyingLightboxVideoPrefs = false;
        }
      }
      syncLightboxVideoControls();
    });
    vbar.addEventListener('pointerdown', e => e.stopPropagation());
    const caption = $('#lightboxCaption');
    if (caption && typeof lightbox.insertBefore === 'function' && caption.parentNode === lightbox) {
      lightbox.insertBefore(vbar, caption);
    } else {
      lightbox.appendChild(vbar);
    }
    lightboxVideoControlsEl = vbar;
    lightboxVideoControlsHost = lightbox;
  }
}

function syncLightboxProToolbar() {
  if (!lightboxProToolbarEl) return;
  const q = sel => lightboxProToolbarEl.querySelector(sel);
  const showImageTools = isLightboxImageReadyForProTools();
  const imgGroup = q('[data-lightbox-image-tools]');
  const divider = q('[data-lightbox-image-divider]');
  if (imgGroup) imgGroup.hidden = !showImageTools;
  if (divider) divider.hidden = !showImageTools;

  setBtnPressed(q('[data-lb-action="flip-h"]'), lightboxFlipH);
  setBtnPressed(q('[data-lb-action="zoom-1to1"]'), Math.abs((state.lightboxZoom || 1) - 1) > 0.02);
  setBtnPressed(q('[data-lb-action="metadata"]'), state.lightboxMetadataOpen);
  const eyeBtn = q('[data-lb-action="eyedropper"]');
  if (eyeBtn) eyeBtn.hidden = !supportsEyeDropper();
  const swatchBtn = q('[data-lb-action="copy-hex"]');
  if (swatchBtn) {
    swatchBtn.hidden = !lightboxLastPickedHex || !supportsEyeDropper();
    if (lightboxLastPickedHex) {
      swatchBtn.style.setProperty('--picked-color', lightboxLastPickedHex);
      swatchBtn.innerHTML = `<span class="lb-dot" aria-hidden="true"></span>`
        + `<span data-i18n-skip>${escHtml(lightboxLastPickedHex)}</span>`;
    }
  }
  const currentItem = lightboxItems()[state.lightboxIndex] || null;
  const currentStars = normalizeStars(currentItem?.stars);
  (lightboxProToolbarEl.querySelectorAll?.('[data-lb-star]') || []).forEach(btn => {
    const n = Number(btn.dataset.lbStar || 0);
    btn.classList.toggle('active', n > 0 && n <= currentStars);
    btn.setAttribute('aria-pressed', String(n === currentStars));
  });
  const readerBtn = q('[data-lb-action="reader"]');
  if (readerBtn) {
    const canRead = Boolean(currentItem && (
      currentItem.media_type === 'archive'
      || currentItem.is_archive
      || Number(currentItem.artist_id || state.currentArtist?.id || 0) > 0
    ));
    readerBtn.hidden = !canRead;
  }
  const ugoiraBtn = q('[data-lb-action="ugoira"]');
  if (ugoiraBtn) ugoiraBtn.hidden = !isLightboxUgoiraCandidate(currentItem);
  const slideBtn = q('[data-lb-action="slideshow-toggle"]');
  if (slideBtn) {
    setBtnPressed(slideBtn, lightboxSlideshowRunning);
    slideBtn.textContent = lightboxSlideshowRunning ? t('暂停幻灯片') : t('幻灯片');
  }
  const intervalSel = q('[data-lb-slideshow-interval]');
  if (intervalSel) {
    intervalSel.value = String(lightboxSlideshowIntervalMs || readLightboxSlideshowInterval());
  }
}

function syncLightboxVideoControls() {
  if (!lightboxVideoControlsEl) return;
  const isVideo = getCurrentLightboxMediaKind() === 'video';
  lightboxVideoControlsEl.hidden = !isVideo;
  if (!isVideo) return;
  const q = sel => lightboxVideoControlsEl.querySelector(sel);
  const video = $('#lightboxVideo');
  const prefs = readLightboxVideoPrefs();
  const rateSel = q('[data-lb-video-rate]');
  if (rateSel) {
    const activeRate = Number(video?.playbackRate || prefs.playbackRate || 1);
    const closest = LIGHTBOX_VIDEO_RATES.reduce(
      (best, cur) => (Math.abs(cur - activeRate) < Math.abs(best - activeRate) ? cur : best),
      1
    );
    rateSel.value = String(closest);
  }
  setBtnPressed(q('[data-lb-vaction="loop"]'), video ? video.loop : prefs.loop);
  const syncAb = (sel, val, labelKey, prefix) => {
    const btn = q(sel);
    if (!btn) return;
    btn.classList.toggle('active', val != null);
    btn.textContent = val != null ? `${prefix} ${formatVideoTimecode(val)}` : t(labelKey);
  };
  syncAb('[data-lb-vaction="ab-a"]', lightboxVideoAbLoop.a, '设 A', 'A');
  syncAb('[data-lb-vaction="ab-b"]', lightboxVideoAbLoop.b, '设 B', 'B');
  const btnClear = q('[data-lb-vaction="ab-clear"]');
  if (btnClear) btnClear.hidden = lightboxVideoAbLoop.a == null && lightboxVideoAbLoop.b == null;
}

function setLightboxBackgroundInert(on) {
  const targets = ['#appHeader', 'main'].map(sel => document.querySelector(sel)).filter(Boolean);
  if (on) {
    targets.forEach(el => { if (!el.hasAttribute('inert')) el.setAttribute('inert', ''); });
    lightboxBackgroundInert = true;
  } else if (lightboxBackgroundInert) {
    targets.forEach(el => el.removeAttribute('inert'));
    lightboxBackgroundInert = false;
  }
}

function syncLightboxAccessibleName(item) {
  const lightbox = $('#lightbox');
  if (!lightbox) return;
  const name = item && (item.file_name || '').trim();
  lightbox.setAttribute('aria-label', name ? t('{name} 预览', { name }) : '预览');
}

export function openLightbox(idx) {
  const selected = state.allItems[idx];
  const items = lightboxItems();
  if (items.length === 0) return;
  const nextIndex = selected ? items.findIndex(item => item.id === selected.id) : -1;
  if (nextIndex < 0) return;
  state.lastFocusedBeforeLightbox = document.activeElement;
  state.lightboxIndex = nextIndex;
  lightboxSlideshowIntervalMs = readLightboxSlideshowInterval();
  ensureLightboxProChrome();
  bindLightboxVideoDiagnostics();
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
  clearLightboxOpenTimers();
  lightboxOpenRaf = requestAnimationFrame(() => markLightboxOpen(lightbox));
  lightboxOpenFallbackTimer = setTimeout(() => markLightboxOpen(lightbox), LIGHTBOX_OPEN_FALLBACK_MS);
  document.addEventListener('keydown', onLightboxKey);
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
  const nextHidden = typeof force === 'boolean' ? !force : !lightbox.classList.contains('caption-hidden');
  lightbox.classList.toggle('caption-hidden', nextHidden);
  setBtnPressed($('#lightboxInfoToggleBtn'), !nextHidden);
}

function cancelLightboxPreloadWork() {
  lightboxPreloadGeneration += 1;
  if (lightboxPreloadActive) {
    const { img } = lightboxPreloadActive;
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
      lightboxPreloadCache.delete(lightboxPreloadCache.keys().next().value);
    }
  }
  pumpLightboxPreloadQueue();
}

function pumpLightboxPreloadQueue() {
  if (lightboxPreloadActive) return;
  while (lightboxPreloadQueue.length) {
    const entry = lightboxPreloadQueue.shift();
    if (entry.generation !== lightboxPreloadGeneration || lightboxPreloadCache.has(entry.url)) continue;
    const img = new Image();
    img.decoding = 'async';
    img.fetchPriority = 'low';
    lightboxPreloadActive = { url: entry.url, img };
    img.onload = () => finishLightboxPreload(entry, img, true);
    img.onerror = () => finishLightboxPreload(entry, img, false);
    img.src = entry.url;
    return;
  }
}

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
    if (lightboxPreloadCache.has(url) || lightboxPreloadQueue.some(q => q.url === url)) continue;
    lightboxPreloadQueue.push({ url, generation });
  }
  if (generation === lightboxPreloadGeneration) pumpLightboxPreloadQueue();
}

function applyLoadedLightboxDimensions(item, w, h) {
  if (!(w > 0 && h > 0)) return;
  item.width = item.width || w;
  item.height = item.height || h;
  const specsEl = $('#lightboxMetaSpecs');
  if (specsEl) {
    const nextSpecs = formatLightboxSpecs(item, w, h);
    specsEl.textContent = nextSpecs;
    specsEl.hidden = !nextSpecs;
  }
}

export function showLightboxImage(items) {
  const item = items[state.lightboxIndex];
  if (!item) return;
  ensureLightboxProChrome();
  lightboxVideoAbLoop = { a: null, b: null };
  syncLightboxAccessibleName(item);
  if (state.lightboxMetadataOpen) {
    loadMetadataDrawerMod().then(mod => mod.syncLightboxMetadataDrawer(item)).catch(() => {});
  }
  if (Number(item.stack_count || 0) > 1 || Number(item.stack_id || 0) > 0) {
    loadStacksMod()
      .then(mod => mod.syncLightboxStackStrip(item, { onSelectMember: jumpLightboxToItemId }))
      .catch(() => {});
  } else if (loadedStacksMod) {
    loadedStacksMod.hideLightboxStackStrip();
  }
  const loadToken = ++state.lightboxLoadToken;
  const activeIndex = state.lightboxIndex;
  cancelActiveLightboxImageLoader();
  cancelLightboxPreloadWork();
  const scheduleAdjacentPreload = () => {
    if (loadToken === state.lightboxLoadToken) preloadAdjacentLightboxMedia(items, activeIndex);
  };
  const mediaType = item.media_type || 'image';
  const lightbox = $('#lightbox');
  lightbox.classList.toggle('text-mode', mediaType === 'text');
  setBtnPressed($('#lightboxInfoToggleBtn'), !lightbox.classList.contains('caption-hidden'));
  const fileUrl = API.fileUrl(item.file_path, fileVersionParam(item));
  const placeholderUrl = mediaType === 'image' && !isGifItem(item) ? lightboxPreviewPlaceholderUrl(item) : '';
  const img = $('#lightboxImg');
  const video = $('#lightboxVideo');
  const file = $('#lightboxFile');
  resetLightboxImg(img, { loading: mediaType === 'image', alt: item.file_name || '' });
  video.style.display = 'none';
  file.style.display = 'none';
  const textEl = $('#lightboxText');
  if (textEl) {
    textEl.style.display = 'none';
    textEl.replaceChildren();
  }
  lightboxTextAbortController.cancel();
  resetLightboxVideo(video);

  const finishImageReveal = (w, h) => {
    img.classList.remove('loading', 'failed', 'placeholder');
    img.classList.add('ready');
    img.style.display = '';
    syncLightboxProToolbar();
    applyLoadedLightboxDimensions(item, w, h);
    scheduleAdjacentPreload();
  };
  const startHighPriLoader = (url, onLoad, onError) => {
    const loader = new Image();
    loader.decoding = 'async';
    loader.fetchPriority = 'high';
    activeLightboxImageLoader = loader;
    loader.onload = () => onLoad(loader);
    loader.onerror = () => onError(loader);
    loader.src = url;
    return loader;
  };
  let preloadDeferredToLoader = false;
  if (mediaType === 'video') {
    bindLightboxVideoDiagnostics();
    Object.assign(video.dataset, {
      itemId: String(item.id),
      fileName: item.file_name || '',
      filePath: item.file_path || '',
      loadToken: String(loadToken),
      originalSrc: API.streamUrl(item.file_path),
      hlsSrc: API.videoHlsUrl(item.file_path),
      compatibleSrc: API.videoCompatibleUrl(item.file_path),
      transcodeSrc: API.videoTranscodeUrl(item.file_path),
      transcodeStatusSrc: API.videoTranscodeStatusUrl(item.file_path),
      transcodedSrc: API.videoTranscodedUrl(item.file_path),
      hlsTried: '0',
      compatibleTried: '0',
      transcodeTried: '0',
    });
    const useHls = shouldUseVideoHls();
    if (useHls) video.dataset.hlsTried = '1';
    video.src = useHls ? video.dataset.hlsSrc : video.dataset.originalSrc;
    video.load();
    scheduleLightboxVideoFallback(video);
    if (useHls) logLightboxVideoEvent('video_hls_start', video, { reason: 'apple_webkit' });
    applyLightboxVideoPrefs(video);
    video.style.display = '';
  } else if (mediaType === 'source') {
    const sourceExt = fileExtensionLabel(item.file_name || item.file_path, 'SRC');
    file.innerHTML = `<div class="source-mark" data-i18n-skip>${escHtml(sourceExt)}</div>`
      + `<div data-i18n-skip>${escHtml(item.file_name)}</div><small>${formatSize(item.file_size)}</small>`;
    file.style.display = 'flex';
    if (typeof Image === 'function' && /\.(psd|psb|clip)$/i.test(item.file_name || item.file_path || '')) {
      preloadDeferredToLoader = true;
      const sourcePreviewUrl = API.previewUrl(item.file_path, fileVersionParam(item), 2048);
      startHighPriLoader(
        sourcePreviewUrl,
        loader => {
          clearActiveLightboxImageLoader(loader);
          if (loadToken !== state.lightboxLoadToken) return;
          file.style.display = 'none';
          img.src = sourcePreviewUrl;
          finishImageReveal(loader.naturalWidth, loader.naturalHeight);
        },
        loader => {
          clearActiveLightboxImageLoader(loader);
          scheduleAdjacentPreload();
        },
      );
    }
  } else if (mediaType === 'text') {
    textEl.innerHTML = '<div class="lightbox-text-loading">读取中</div>';
    textEl.style.display = 'flex';
    const textReq = lightboxTextAbortController.next();
    API.get(API.textUrl(item.file_path), textReq.signal ? { signal: textReq.signal } : {})
      .then(data => {
        if (loadToken !== state.lightboxLoadToken) return;
        const truncNote = data.truncated
          ? `<div class="lightbox-text-truncated">${t('仅显示部分内容，文件共 {size}', { size: formatSize(data.size) })}</div>`
          : '';
        textEl.innerHTML = `<pre class="lightbox-text-pre">${escHtml(data.content)}</pre>${truncNote}`;
      })
      .catch(() => {
        if (loadToken === state.lightboxLoadToken) {
          textEl.innerHTML = '<div class="lightbox-text-loading">读取失败</div>';
        }
      });
  } else {
    preloadDeferredToLoader = true;
    const revealLoadedImage = src => {
      if (loadToken !== state.lightboxLoadToken) return;
      activeLightboxImageLoader = null;
      img.src = src;
      const reveal = () => {
        if (loadToken === state.lightboxLoadToken) finishImageReveal(img.naturalWidth, img.naturalHeight);
      };
      if (img.decode) img.decode().then(reveal).catch(reveal);
      else reveal();
    };
    const preloaded = lightboxPreloadCache.get(fileUrl);
    if (preloaded && preloaded.complete && preloaded.naturalWidth > 0) {
      revealLoadedImage(fileUrl);
    } else {
      if (placeholderUrl) {
        img.src = placeholderUrl;
        img.classList.remove('loading', 'failed');
        img.classList.add('ready', 'placeholder');
        img.style.display = '';
      }
      startHighPriLoader(
        fileUrl,
        () => revealLoadedImage(fileUrl),
        loader => {
          clearActiveLightboxImageLoader(loader);
          if (loadToken !== state.lightboxLoadToken) return;
          img.classList.remove('loading', 'ready', 'placeholder');
          img.classList.add('failed');
          if (!placeholderUrl) img.style.display = '';
          scheduleAdjacentPreload();
        },
      );
    }
  }
  applyLightboxZoom();
  const download = $('#lightboxDownloadBtn');
  download.href = fileUrl;
  download.download = downloadFileName(item);
  download.setAttribute('aria-label', t('下载 {name}', { name: item.file_name }));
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
  const itemFolderRel = resolveLightboxItemFolderRel(item);
  const canJumpFolder = Boolean(itemFolderRel && (state.activeFolder !== itemFolderRel || isGlobalSearchActive()));
  const jumpFolderBtnHtml = canJumpFolder
    ? `<button type="button" class="btn btn-ghost btn-sm lightbox-folder-jump" id="lightboxFolderJumpBtn"`
      + ` data-jump-folder="${escHtml(itemFolderRel)}" data-jump-artist="${item.artist_id || ''}"`
      + ` title="${t('定位到所在文件夹')}">${t('定位文件夹')}</button>`
    : '';
  const totalCount = computeLightboxTotal(items);
  const indexBadgeHtml = items.length > 0
    ? `<span class="lightbox-meta-index" data-i18n-skip>${state.lightboxIndex + 1} / ${totalCount}</span>`
    : '';
  const initialSpecs = formatLightboxSpecs(item);
  const specsBadgeHtml = `<span class="lightbox-meta-specs" id="lightboxMetaSpecs" data-i18n-skip`
    + `${initialSpecs ? '' : ' hidden'}>${escHtml(initialSpecs)}</span>`;
  const lightboxMeta = [
    indexBadgeHtml,
    `<span class="lightbox-meta-tags">${renderTagNamesHtml(item.tags)}</span>`,
    `<span class="lightbox-meta-date">${item.date ? escHtml(item.date) : ''}</span>`,
    specsBadgeHtml,
    item.file_name ? `<span class="lightbox-meta-name" data-i18n-skip>${escHtml(item.file_name)}</span>` : '',
  ];
  $('#lightboxPath').innerHTML =
    `<button type="button" class="btn lightbox-path-panel" data-i18n-skip data-copy-path="${escHtml(copyPath)}"`
    + ` title="${escHtml(copyPath)}">${escHtml(item.display_file_path || copyPath)}</button>${jumpFolderBtnHtml}`;
  $('#lightboxInfo').innerHTML = lightboxMeta.filter(Boolean).join('')
    + (mediaType === 'video' ? '<span class="lightbox-meta-status" data-video-status></span>' : '');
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
        if (!(await selectArtist(targetArtistId, { loadItems: false }))) return;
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
  renderLightboxTags(item);
  renderLightboxDate(item);
  syncLightboxZoomBadge();
  syncLightboxProToolbar();
  syncLightboxVideoControls();
  if (!preloadDeferredToLoader) scheduleAdjacentPreload();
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

export function consumeLightboxJustPanned() {
  if (!lightboxJustPanned) return false;
  lightboxJustPanned = false;
  if (lightboxJustPannedTimer) {
    clearTimeout(lightboxJustPannedTimer);
    lightboxJustPannedTimer = 0;
  }
  return true;
}

export function normalizeLightboxRotation(deg) {
  return ((Math.round((Number(deg) || 0) / 90) * 90 % 360) + 360) % 360;
}

export function getLightboxTransformState() {
  return {
    zoom: state.lightboxZoom,
    panX: state.lightboxPanX,
    panY: state.lightboxPanY,
    rotation: lightboxRotation,
    flipH: lightboxFlipH,
  };
}

export function computeLightboxActualSizeZoom({
  naturalWidth = 0, naturalHeight = 0, displayedWidth = 0, displayedHeight = 0, stageWidth = 0, stageHeight = 0,
} = {}) {
  const natW = Number(naturalWidth) || 0;
  const natH = Number(naturalHeight) || 0;
  if (natW <= 0 || natH <= 0) return LIGHTBOX_DOUBLE_CLICK_ZOOM;
  let dispW = Number(displayedWidth) || 0;
  let dispH = Number(displayedHeight) || 0;
  if (dispW <= 0 || dispH <= 0) {
    const stW = Number(stageWidth) || 0;
    const stH = Number(stageHeight) || 0;
    if (stW <= 0 || stH <= 0) return LIGHTBOX_DOUBLE_CLICK_ZOOM;
    const fit = Math.min(1, stW / natW, stH / natH);
    dispW = natW * fit;
    dispH = natH * fit;
  }
  const exact = Math.max(natW / dispW, natH / dispH);
  if (!Number.isFinite(exact) || exact <= 0) return LIGHTBOX_DOUBLE_CLICK_ZOOM;
  return exact <= 1 ? 1 : clampLightboxZoom(exact);
}

export function toggleLightboxActualSizeZoom() {
  stopLightboxSlideshow();
  if (Math.abs((state.lightboxZoom || 1) - 1) > 0.02) {
    setLightboxZoom(1);
    return state.lightboxZoom;
  }
  const img = $('#lightboxImg');
  const stage = $('#lightboxStage');
  const item = state.lightboxIndex >= 0 ? lightboxItems()[state.lightboxIndex] : null;
  const natW = Number(img?.naturalWidth || item?.width || 0);
  const natH = Number(img?.naturalHeight || item?.height || 0);
  const target = computeLightboxActualSizeZoom({
    naturalWidth: natW,
    naturalHeight: natH,
    displayedWidth: Number(img?.clientWidth || img?.offsetWidth || 0),
    displayedHeight: Number(img?.clientHeight || img?.offsetHeight || 0),
    stageWidth: Number(stage?.clientWidth || 0),
    stageHeight: Number(stage?.clientHeight || 0),
  });
  setLightboxZoom(target);
  if (natW > 0 && natH > 0 && Math.abs(target - 1) <= 0.02) {
    toast(t('当前已是 1:1 原始像素'), 'info');
  }
  return state.lightboxZoom;
}

function isLightboxVideoVisible() {
  const video = $('#lightboxVideo');
  return Boolean(video && video.style.display && video.style.display !== 'none');
}

export function rotateLightbox(delta = 90) {
  stopLightboxSlideshow();
  if (isLightboxVideoVisible()) return lightboxRotation;
  lightboxRotation = normalizeLightboxRotation(lightboxRotation + delta);
  clampLightboxPan();
  applyLightboxZoom();
  syncLightboxProToolbar();
  return lightboxRotation;
}

export function toggleLightboxFlipH() {
  stopLightboxSlideshow();
  if (isLightboxVideoVisible()) return lightboxFlipH;
  lightboxFlipH = !lightboxFlipH;
  applyLightboxZoom();
  syncLightboxProToolbar();
  return lightboxFlipH;
}

function syncLightboxZoomBadge() {
  const info = $('#lightboxInfo');
  if (!info) return;
  let badge = $('#lightboxZoomResetBtn');
  const zoomed = Math.abs((state.lightboxZoom || 1) - 1) > 0.01;
  if (!zoomed && lightboxRotation === 0 && !lightboxFlipH) {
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
  if (lightboxRotation === 0 && !lightboxFlipH) {
    badge.textContent = `${Math.round(state.lightboxZoom * 100)}%`;
  } else {
    const parts = [];
    if (zoomed) parts.push(`${Math.round(state.lightboxZoom * 100)}%`);
    if (lightboxRotation !== 0) parts.push(`${lightboxRotation}°`);
    if (lightboxFlipH) parts.push(t('镜像'));
    badge.textContent = joinUiMeta(parts);
  }
}

export function applyLightboxZoom() {
  const img = $('#lightboxImg');
  if (!img) return;
  img.classList.toggle('panning', Boolean(state.lightboxPanActive));
  const scaleX = lightboxFlipH ? -state.lightboxZoom : state.lightboxZoom;
  const transform = lightboxRotation === 0 && !lightboxFlipH
    ? `translate(${state.lightboxPanX}px, ${state.lightboxPanY}px) scale(${state.lightboxZoom})`
    : `translate(${state.lightboxPanX}px, ${state.lightboxPanY}px) scale(${scaleX}, ${state.lightboxZoom}) rotate(${lightboxRotation}deg)`;
  Object.assign(img.style, { transform, cursor: state.lightboxZoom > 1 ? 'grab' : 'default' });
  syncLightboxZoomBadge();
  syncLightboxProToolbar();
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
  const viewW = stage?.clientWidth || (typeof window !== 'undefined' && window.innerWidth) || 0;
  const viewH = stage?.clientHeight || (typeof window !== 'undefined' && window.innerHeight) || 0;
  const rawW = (img && (img.clientWidth || img.offsetWidth)) || viewW;
  const rawH = (img && (img.clientHeight || img.offsetHeight)) || viewH;
  const swapped = lightboxRotation === 90 || lightboxRotation === 270;
  const baseW = swapped ? rawH : rawW;
  const baseH = swapped ? rawW : rawH;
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
  lightboxRotation = 0;
  lightboxFlipH = false;
  state.lightboxPointers.clear();
  state.lightboxPinchActive = false;
  state.lightboxPinchStartDistance = 0;
  state.lightboxPinchStartZoom = 1;
  state.lightboxTapPointerId = null;
  state.lightboxTapMoved = false;
  state.lightboxLastTapAt = 0;
  lightboxSwipe = null;
  resetLightboxSwipeVisuals();
  applyLightboxZoom();
}

function isTouchLightboxPointer(e) {
  return e && (e.pointerType === 'touch' || e.pointerType === 'pen');
}

function lightboxPinchDistance() {
  const pts = [...state.lightboxPointers.values()];
  return pts.length >= 2 ? Math.hypot(pts[0].x - pts[1].x, pts[0].y - pts[1].y) : 0;
}

function startLightboxPinch() {
  const distance = lightboxPinchDistance();
  if (distance <= 0) return;
  lightboxSwipe = null;
  resetLightboxSwipeVisuals();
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
  const distance = lightboxPinchDistance();
  if (distance > 0 && state.lightboxPinchStartDistance > 0) {
    setLightboxZoom(state.lightboxPinchStartZoom * (distance / state.lightboxPinchStartDistance));
  }
}

function handleLightboxDoubleTap(e) {
  if (!isTouchLightboxPointer(e) || state.lightboxTapMoved) return false;
  const now = Date.now();
  const distance = Math.hypot(e.clientX - state.lightboxLastTapX, e.clientY - state.lightboxLastTapY);
  const isDoubleTap = state.lightboxLastTapAt > 0
    && now - state.lightboxLastTapAt <= LIGHTBOX_DOUBLE_TAP_DELAY_MS
    && distance <= LIGHTBOX_DOUBLE_TAP_DISTANCE_PX;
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

function isVideoControlsHit(e) {
  const video = $('#lightboxVideo');
  const target = e?.target;
  if (!video || !target) return false;
  if (target !== video && !(typeof video.contains === 'function' && video.contains(target))) return false;
  const rect = typeof video.getBoundingClientRect === 'function' ? video.getBoundingClientRect() : null;
  return Boolean(rect && rect.height > 80 && e.clientY >= rect.bottom - 56);
}

function evalCurrentSwipe(swipe, dx, dy) {
  const items = lightboxItems();
  return evaluateLightboxSwipeGesture({
    dx,
    dy,
    elapsedMs: Date.now() - swipe.startAt,
    zoom: state.lightboxZoom,
    locked: swipe.locked,
    canPrev: state.lightboxIndex > 0,
    canNext: state.lightboxIndex < items.length - 1 || Boolean(state.hasMoreItems),
    allowVerticalDismiss: swipe.allowVerticalDismiss !== false,
  });
}

export function startLightboxPan(e) {
  if (!e || (typeof e === 'object' && handledLightboxPointerEvents.has(e))) return;
  if (typeof e === 'object') handledLightboxPointerEvents.add(e);
  stopLightboxSlideshow();
  if (e.pointerType === 'mouse' && e.button !== 0) return;
  if (isTouchLightboxPointer(e) && isVideoControlsHit(e)) return;
  if (e.pointerId != null) state.lightboxPointers.set(e.pointerId, { x: e.clientX, y: e.clientY });
  const captureEl = typeof e.currentTarget?.setPointerCapture === 'function'
    ? e.currentTarget
    : $('#lightboxImg');
  if (captureEl?.setPointerCapture && e.pointerId != null) {
    try { captureEl.setPointerCapture(e.pointerId); } catch (err) {}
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
    if (state.lightboxZoom <= LIGHTBOX_UNZOOMED_SCALE_EPSILON && state.lightboxPointers.size <= 1) {
      const textEl = $('#lightboxText');
      const allowVerticalDismiss = !(textEl && textEl.style?.display !== 'none' && Number(textEl.scrollTop || 0) > 1);
      lightboxSwipe = {
        pointerId: e.pointerId,
        startX: e.clientX,
        startY: e.clientY,
        startAt: Date.now(),
        dx: 0,
        dy: 0,
        locked: null,
        allowVerticalDismiss,
        captureEl,
      };
    }
  }
  if (state.lightboxZoom <= LIGHTBOX_UNZOOMED_SCALE_EPSILON) return;
  e.preventDefault();
  e.stopPropagation();
  state.lightboxPanActive = true;
  state.lightboxPanPointerX = e.clientX;
  state.lightboxPanPointerY = e.clientY;
  state.lightboxPanStartX = state.lightboxPanX;
  state.lightboxPanStartY = state.lightboxPanY;
}

export function moveLightboxPan(e) {
  if (!e || (typeof e === 'object' && handledLightboxPointerEvents.has(e))) return;
  if (typeof e === 'object') handledLightboxPointerEvents.add(e);
  if (e.pointerId != null && state.lightboxPointers.has(e.pointerId)) {
    state.lightboxPointers.set(e.pointerId, { x: e.clientX, y: e.clientY });
  }
  if (state.lightboxTapPointerId === e.pointerId) {
    const tapDist = Math.hypot(e.clientX - state.lightboxTapStartX, e.clientY - state.lightboxTapStartY);
    if (tapDist > LIGHTBOX_DOUBLE_TAP_DISTANCE_PX) state.lightboxTapMoved = true;
  }
  if (state.lightboxPointers.size === 2) {
    if (!state.lightboxPinchActive) startLightboxPinch();
    updateLightboxPinchZoom(e);
    return;
  }
  if (
    lightboxSwipe
    && lightboxSwipe.pointerId === e.pointerId
    && state.lightboxZoom <= LIGHTBOX_UNZOOMED_SCALE_EPSILON
    && state.lightboxPointers.size <= 1
  ) {
    const dx = e.clientX - lightboxSwipe.startX;
    const dy = e.clientY - lightboxSwipe.startY;
    lightboxSwipe.dx = dx;
    lightboxSwipe.dy = dy;
    const evalRes = evalCurrentSwipe(lightboxSwipe, dx, dy);
    if (!lightboxSwipe.locked && evalRes.axis) {
      lightboxSwipe.locked = evalRes.axis;
      state.lightboxTapMoved = true;
    }
    if (lightboxSwipe.locked === 'x' || lightboxSwipe.locked === 'y') {
      e.preventDefault();
      e.stopPropagation();
      markLightboxJustPanned();
      const stage = $('#lightboxStage');
      const lightbox = $('#lightbox');
      if (lightbox) {
        lightbox.classList?.add('is-swiping');
        if (lightboxSwipe.locked === 'y' && lightbox.style) {
          lightbox.style.opacity = String(evalRes.backdropOpacity);
        }
      }
      if (stage) {
        stage.classList?.add('is-swiping');
        stage.style.transform = lightboxSwipe.locked === 'x'
          ? `translate3d(${evalRes.translateX}px, 0px, 0px)`
          : `translate3d(0px, ${evalRes.translateY}px, 0px)`;
      } else if (lightboxSwipe.locked === 'x') {
        const img = $('#lightboxImg');
        if (img) {
          img.classList.add('panning');
          img.style.transform = `translate(${evalRes.translateX}px, 0px) scale(${state.lightboxZoom})`;
        }
      }
    }
    return;
  }
  if (!state.lightboxPanActive || state.lightboxZoom <= LIGHTBOX_UNZOOMED_SCALE_EPSILON) return;
  e.preventDefault();
  e.stopPropagation();
  const dx = e.clientX - state.lightboxPanPointerX;
  const dy = e.clientY - state.lightboxPanPointerY;
  if (Math.hypot(dx, dy) > 3) markLightboxJustPanned();
  state.lightboxPanX = state.lightboxPanStartX + dx;
  state.lightboxPanY = state.lightboxPanStartY + dy;
  clampLightboxPan();
  applyLightboxZoom();
}

export function stopLightboxPan(e) {
  if (e && typeof e === 'object') {
    if (handledLightboxPointerEvents.has(e)) return;
    handledLightboxPointerEvents.add(e);
  }
  const wasPinching = state.lightboxPinchActive || state.lightboxPointers.size > 1;
  const releaseTarget = lightboxSwipe?.captureEl
    || (typeof e?.currentTarget?.releasePointerCapture === 'function' ? e.currentTarget : null)
    || $('#lightboxImg');
  if (releaseTarget?.releasePointerCapture && e?.pointerId != null) {
    try { releaseTarget.releasePointerCapture(e.pointerId); } catch (err) {}
  }
  if (e?.pointerId != null) state.lightboxPointers.delete(e.pointerId);
  else state.lightboxPointers.clear();

  let swiped = false;
  if (lightboxSwipe && (!e || e.pointerId == null || lightboxSwipe.pointerId === e.pointerId)) {
    const swipe = lightboxSwipe;
    lightboxSwipe = null;
    if (swipe.locked === 'x' || swipe.locked === 'y') {
      swiped = true;
      const evalRes = evalCurrentSwipe(swipe, swipe.dx, swipe.dy);
      resetLightboxSwipeVisuals();
      if (!wasPinching && e?.type !== 'pointercancel') {
        if (evalRes.action === 'next' || evalRes.action === 'prev') {
          const prevIndex = state.lightboxIndex;
          moveLightbox(evalRes.action === 'next' ? 1 : -1);
          if (state.lightboxIndex === prevIndex) applyLightboxZoom();
        } else if (evalRes.action === 'close') {
          closeLightbox();
        } else {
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
  if (!wasPinching && !swiped && e && state.lightboxTapPointerId === e.pointerId) {
    handleLightboxDoubleTap(e);
  }
  if (state.lightboxPointers.size === 0) {
    state.lightboxTapPointerId = null;
    state.lightboxTapMoved = false;
  }
}

export function moveLightbox(delta, { fromSlideshow = false } = {}) {
  if (!fromSlideshow) stopLightboxSlideshow();
  const items = lightboxItems();
  if (!items.length) return;
  const targetIndex = state.lightboxIndex + delta;
  const canLoadMore = Boolean(state.hasMoreItems && !state.loadingItems && !state.loadingMoreItems);
  if (delta > 0 && targetIndex >= items.length && canLoadMore) {
    const prevIdx = state.lightboxIndex;
    loadItems({ append: true }).then(loaded => {
      if (!loaded || state.lightboxIndex !== prevIdx) return;
      const updated = lightboxItems();
      if (prevIdx + 1 < updated.length) jumpToLightboxIndex(updated, prevIdx + 1);
    });
    return;
  }
  const nextIndex = Math.max(0, Math.min(items.length - 1, targetIndex));
  if (nextIndex === state.lightboxIndex) return;
  jumpToLightboxIndex(items, nextIndex);
  if (delta > 0 && nextIndex >= items.length - 3 && canLoadMore) {
    loadItems({ append: true }).then(loaded => {
      if (loaded && state.lightboxIndex >= 0) syncLightboxIndexBadge(lightboxItems());
    });
  }
}

export function closeLightboxInlineEditors() {
  let closed = false;
  const suggest = $('#lightboxTagSuggest');
  if (suggest && !suggest.hidden) {
    suggest.hidden = true;
    lightboxTagSuggestActiveIdx = -1;
  }
  const tplPopover = $('#lightboxTagTemplatePopover');
  const tplBtn = $('#lightboxTagTemplateBtn');
  if (tplPopover && !tplPopover.hidden) {
    tplPopover.hidden = true;
    lightboxTagTemplateOpen = false;
    if (tplBtn) tplBtn.setAttribute('aria-expanded', 'false');
    closed = true;
  }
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
  const current = item ? lightboxItems()[state.lightboxIndex] : null;
  return Boolean(current && Number(current.id) === Number(item.id));
}

export function handleLightboxEscape() {
  if (closeLightboxInlineEditors()) return true;
  if (state.lightboxMetadataOpen && loadedMetadataDrawerMod) {
    loadedMetadataDrawerMod.closeLightboxMetadataDrawer();
    return true;
  }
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
  if (e.key === 'ArrowLeft') { moveLightbox(-1); return; }
  if (e.key === 'ArrowRight') { moveLightbox(1); return; }
  if (e.key === 'Home' || e.key === 'End') {
    e.preventDefault();
    stopLightboxSlideshow();
    const items = lightboxItems();
    const target = e.key === 'Home' ? 0 : items.length - 1;
    if (items.length && state.lightboxIndex !== target) jumpToLightboxIndex(items, target);
    return;
  }
  if (e.ctrlKey || e.metaKey || e.altKey) return;

  if (e.key === 't' || e.key === 'T') {
    if (state.readOnlyMode) return;
    e.preventDefault();
    openLightboxTagInput();
    return;
  }
  if (e.key === 'd' || e.key === 'D') {
    if (state.readOnlyMode) return;
    const dateBtn = $('#lightboxDateBtn');
    if (dateBtn && dateBtn.style.display !== 'none') {
      e.preventDefault();
      dateBtn.click();
    }
    return;
  }
  if (e.key === 'c' || e.key === 'C') {
    const pathBtn = $('#lightboxPath .lightbox-path-panel');
    if (pathBtn) {
      e.preventDefault();
      pathBtn.click();
    }
    return;
  }
  if (e.key === 'i' || e.key === 'I') {
    e.preventDefault();
    if (e.shiftKey) toggleLightboxMetadata();
    else toggleLightboxCaption();
    return;
  }
  if (e.key === 'm' || e.key === 'M') {
    e.preventDefault();
    toggleLightboxMetadata();
    return;
  }
  if (e.key === 'f' || e.key === 'F') {
    e.preventDefault();
    if (!document.fullscreenElement) $('#lightbox')?.requestFullscreen?.().catch(() => {});
    else document.exitFullscreen?.().catch(() => {});
    return;
  }
  if (e.key === '0') {
    e.preventDefault();
    stopLightboxSlideshow();
    resetLightboxTransform();
    return;
  }
  if (e.key === '1') {
    e.preventDefault();
    toggleLightboxActualSizeZoom();
    return;
  }
  if (e.key === 'r' || e.key === 'R') {
    e.preventDefault();
    rotateLightbox(e.shiftKey ? -90 : 90);
    return;
  }
  if (e.key === 'h' || e.key === 'H') {
    e.preventDefault();
    toggleLightboxFlipH();
    return;
  }
  if (e.key === ',' || e.key === '.') {
    const video = $('#lightboxVideo');
    if (video && video.style.display !== 'none' && video.paused) {
      e.preventDefault();
      stopLightboxSlideshow();
      stepLightboxVideoFrame(video, e.key === '.' ? 1 : -1, { requirePaused: true });
    }
    return;
  }
  if (e.key === '?') {
    e.preventDefault();
    stopLightboxSlideshow();
    import('./shortcuts.js').then(mod => mod.openShortcutsDialog?.()).catch(() => {});
    return;
  }
  if (e.key === '+' || e.key === '=' || e.key === '-' || e.key === '_') {
    e.preventDefault();
    stopLightboxSlideshow();
    setLightboxZoom(state.lightboxZoom + (e.key === '+' || e.key === '=' ? 0.25 : -0.25));
    return;
  }
  if (e.key === 's' || e.key === 'S') {
    if (state.readOnlyMode) return;
    e.preventDefault();
    const item = lightboxItems()[state.lightboxIndex];
    if (item) toggleItemFavorite(item);
    return;
  }
  if (e.key === ' ' || e.code === 'Space') {
    const video = $('#lightboxVideo');
    if (video && video.style.display !== 'none') {
      e.preventDefault();
      if (video.paused) video.play?.().catch(() => {});
      else video.pause?.();
    }
    return;
  }
  if (e.key === 'Delete' || e.key === 'Backspace') {
    if (state.readOnlyMode) return;
    const deleteBtn = $('#lightboxDeleteBtn');
    if (deleteBtn && deleteBtn.style.display !== 'none') {
      e.preventDefault();
      onLightboxDelete(deleteBtn);
    }
  }
}

let tagCache = {
  entries: null,
  datalistHtml: '',
  tagsRef: null,
  statsTagsRef: null,
  itemsRef: null,
  itemsLen: -1,
  charRef: null,
  rev: 0,
  cachedRev: -1,
};

function invalidateLightboxTagSuggestions() {
  tagCache.rev += 1;
}

export function collectLightboxTagEntries() {
  const tagsRef = Array.isArray(state.tags) ? state.tags : null;
  const statsTagsRef = Array.isArray(state.stats?.tags) ? state.stats.tags : null;
  const itemsRef = Array.isArray(state.allItems) ? state.allItems : null;
  const charRef = Array.isArray(state.characterTagSuggestions) ? state.characterTagSuggestions : null;
  const itemsLen = itemsRef ? itemsRef.length : -1;
  if (
    tagCache.entries !== null
    && tagsRef === tagCache.tagsRef
    && statsTagsRef === tagCache.statsTagsRef
    && itemsRef === tagCache.itemsRef
    && itemsLen === tagCache.itemsLen
    && charRef === tagCache.charRef
    && tagCache.rev === tagCache.cachedRev
  ) {
    return tagCache.entries;
  }
  const built = collectTagEntries({
    tags: tagsRef,
    statsTags: statsTagsRef,
    items: itemsRef,
    charSuggestions: charRef,
    extraTagLists: [...lightboxArtistTagsById.values()],
  });
  Object.assign(tagCache, {
    entries: built.entries,
    datalistHtml: built.datalistHtml,
    tagsRef,
    statsTagsRef,
    itemsRef,
    itemsLen,
    charRef,
    cachedRev: tagCache.rev,
  });
  return built.entries;
}

function collectLightboxTagDatalistHtml() {
  collectLightboxTagEntries();
  return tagCache.datalistHtml;
}

export function filterLightboxTagCandidates(candidates, query = '', existingNames = [], limit = 12) {
  return filterTagCandidates(candidates, query, existingNames, limit);
}

export function readLightboxTagTemplates() {
  return readTagTemplates(LIGHTBOX_TAG_TEMPLATES_KEY, LIGHTBOX_TAG_TEMPLATES_MAX);
}

export function saveLightboxTagTemplate(name, tags) {
  return saveTagTemplate(LIGHTBOX_TAG_TEMPLATES_KEY, LIGHTBOX_TAG_TEMPLATES_MAX, name, tags);
}

export function deleteLightboxTagTemplate(idOrName) {
  return deleteTagTemplate(LIGHTBOX_TAG_TEMPLATES_KEY, LIGHTBOX_TAG_TEMPLATES_MAX, idOrName);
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
      tagList.forEach(row => { if (row?.name && row.id) byName.set(row.name, row.id); });
      if (byName.size > 0 && Array.isArray(state.allItems)) {
        state.allItems.forEach(row => {
          if (row && Number(row.artist_id) === numericArtistId && Array.isArray(row.tags)) {
            row.tags.forEach(tag => { if (tag && !tag.id && byName.has(tag.name)) tag.id = byName.get(tag.name); });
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
    if (datalist) datalist.innerHTML = collectLightboxTagDatalistHtml();
  }).catch(() => {});
}

export function openLightboxTagInput() {
  if (state.readOnlyMode) return;
  stopLightboxSlideshow();
  const tplPopover = $('#lightboxTagTemplatePopover');
  const tplBtn = $('#lightboxTagTemplateBtn');
  if (tplPopover && !tplPopover.hidden) {
    tplPopover.hidden = true;
    lightboxTagTemplateOpen = false;
    if (tplBtn) tplBtn.setAttribute('aria-expanded', 'false');
  }
  const addBtn = $('#lightboxTagAddBtn');
  const inputWrap = $('#lightboxTagInputWrap');
  const input = $('#lightboxTagInput');
  if (!inputWrap || !input) return;
  inputWrap.style.display = 'inline-flex';
  if (addBtn) addBtn.style.display = 'none';
  input.focus();
  input.select();
  input.dispatchEvent?.(typeof Event === 'function' ? new Event('input') : { type: 'input' });
}

async function mutateLightboxItemTags(item, rawNames, mode, { templateName = '', keepInputOpen = false } = {}) {
  const names = sanitizeTagList(rawNames);
  if (!item || names.length === 0 || isActionBusy('lightbox-tag', String(item.id))) return false;
  setActionBusy('lightbox-tag', String(item.id), true);
  try {
    const res = await API.putJson('/api/items/tags-by-name', {
      item_ids: [item.id],
      tag_names: names,
      mode,
    });
    const changedIds = new Set(
      Array.isArray(res?.changed_item_ids) ? res.changed_item_ids.map(Number) : [Number(item.id)]
    );
    changedIds.add(Number(item.id));
    const nameSet = new Set(names);
    const updateRow = target => {
      if (mode === 'remove') {
        target.tags = (target.tags || []).filter(tag => !nameSet.has(tag.name));
      } else {
        if (!Array.isArray(target.tags)) target.tags = [];
        names.forEach(name => {
          if (!target.tags.some(tag => tag.name === name)) target.tags.push({ name });
        });
      }
    };
    updateRow(item);
    if (Array.isArray(state.allItems)) {
      state.allItems.forEach(row => {
        if (row && changedIds.has(Number(row.id))) updateRow(row);
      });
    }
    invalidateLightboxTagSuggestions();
    invalidateDefaultGlobalEditTagCache();
    if (isCurrentLightboxItem(item)) {
      renderLightboxTags(item);
      if (keepInputOpen) openLightboxTagInput();
    }
    changedIds.forEach(id => patchGridCard(id));
    const okMsg = mode === 'remove'
      ? '已移除角色'
      : (templateName ? t('已应用模板「{name}」', { name: templateName }) : '已添加角色');
    toast(okMsg, 'success');
    refreshLightboxArtistTagContext(item.artist_id);
    return true;
  } catch (_) {
    toast(mode === 'remove' ? '移除角色失败' : '添加角色失败', 'error');
    return false;
  } finally {
    setActionBusy('lightbox-tag', String(item.id), false);
  }
}

function renderLightboxTags(item) {
  const container = $('#lightboxInfo .lightbox-meta-tags');
  if (!container) return;
  const tags = Array.isArray(item.tags) ? item.tags : [];
  const readOnly = Boolean(state.readOnlyMode);
  lightboxTagSuggestActiveIdx = -1;
  lightboxTagTemplateOpen = false;
  let html = tags.length === 0
    ? '<span class="meta-tag meta-tag-empty">未加角色</span>'
    : tags.map(tag => `
        <span class="meta-tag meta-tag-editable" data-tag-name="${escHtml(tag.name)}">
          <button type="button" class="meta-tag-jump" data-i18n-skip
            title="${t('转到 {name}', { name: escHtml(tag.name) })}">${escHtml(tag.name)}</button>
          ${readOnly ? '' : `<button type="button" class="meta-tag-remove" data-remove-tag="${escHtml(tag.name)}"
            title="${t('移除角色')}" aria-label="${t('移除角色 {name}', { name: escHtml(tag.name) })}">×</button>`}
        </span>
      `).join('');
  if (!readOnly) {
    html += `
      <button type="button" class="btn btn-ghost btn-xs lightbox-btn-tag-add" id="lightboxTagAddBtn" title="添加角色 (快捷键 T)" aria-label="添加角色">+ 角色</button>
      <span class="lightbox-tag-input-wrap" id="lightboxTagInputWrap" style="display:none">
        <input type="text" class="input input-sm lightbox-tag-input" id="lightboxTagInput"
          placeholder="${escHtml(t('输入角色名或拼音'))}" aria-label="${escHtml(t('输入角色名按回车'))}"
          maxlength="120" autocomplete="off" list="lightboxTagDatalist">
        <datalist id="lightboxTagDatalist" data-i18n-skip>${collectLightboxTagDatalistHtml()}</datalist>
        <div class="lb-sug" id="lightboxTagSuggest" role="listbox" hidden></div>
      </span>
      <span class="lb-tpl-wrap">
        <button type="button" class="btn btn-ghost btn-xs lb-tpl-btn" id="lightboxTagTemplateBtn"
          aria-expanded="false" aria-haspopup="dialog" title="${escHtml(t('标签模板'))}">${t('模板')}</button>
        <div class="lb-tpl-pop" id="lightboxTagTemplatePopover" hidden></div>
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
      const sameCurrent = Boolean(
        numericArtistId && state.currentArtist && Number(state.currentArtist.id) === numericArtistId
      );
      const findMatch = list => (Array.isArray(list) ? list : []).find(r => r && r.name === tagName && r.id);
      const matchedTag = findMatch(item.tags)
        || findMatch(numericArtistId ? lightboxArtistTagsById.get(numericArtistId) : null)
        || (Array.isArray(state.tags) ? state.tags : []).find(
          r => r && r.name === tagName && r.id && (sameCurrent || Number(r.artist_id) === numericArtistId)
        )
        || (sameCurrent ? findMatch(state.stats?.tags) : null);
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
      if (btn.dataset.removeTag) await mutateLightboxItemTags(item, [btn.dataset.removeTag], 'remove');
    });
  });

  const addBtn = $('#lightboxTagAddBtn');
  const inputWrap = $('#lightboxTagInputWrap');
  const input = $('#lightboxTagInput');
  const suggestBox = $('#lightboxTagSuggest');
  if (addBtn && inputWrap && input) {
    let visibleCandidates = [];
    const renderSuggestions = () => {
      if (!suggestBox) return;
      const parts = (input.value || '').split(/[,，]/);
      const activeQuery = (parts[parts.length - 1] || '').trim();
      const existingNames = [...tags.map(tg => tg.name), ...parts.slice(0, -1).map(s => s.trim()).filter(Boolean)];
      visibleCandidates = filterLightboxTagCandidates(collectLightboxTagEntries(), activeQuery, existingNames, 8);
      if (visibleCandidates.length === 0) {
        suggestBox.hidden = true;
        suggestBox.replaceChildren();
        lightboxTagSuggestActiveIdx = -1;
        return;
      }
      if (lightboxTagSuggestActiveIdx >= visibleCandidates.length) {
        lightboxTagSuggestActiveIdx = visibleCandidates.length - 1;
      }
      suggestBox.innerHTML = renderTagSuggestHtml(visibleCandidates, lightboxTagSuggestActiveIdx);
      suggestBox.hidden = false;
    };
    const pickSuggestion = async (chosenName, { submit = true } = {}) => {
      const parts = (input.value || '').split(/[,，]/);
      parts[parts.length - 1] = chosenName;
      const nextNames = sanitizeTagList(parts);
      lightboxTagSuggestActiveIdx = -1;
      if (submit) {
        if (suggestBox) suggestBox.hidden = true;
        await mutateLightboxItemTags(item, nextNames, 'add', { keepInputOpen: true });
      } else {
        input.value = nextNames.join(', ') + ', ';
        renderSuggestions();
        input.focus();
      }
    };
    if (suggestBox) {
      suggestBox.addEventListener('mousedown', e => {
        e.preventDefault();
        e.stopPropagation();
        const opt = e.target instanceof Element ? e.target.closest('[data-suggest-name]') : null;
        if (opt?.dataset.suggestName) pickSuggestion(opt.dataset.suggestName, { submit: true });
      });
    }
    addBtn.addEventListener('click', e => {
      e.stopPropagation();
      openLightboxTagInput();
    });
    input.addEventListener('input', () => {
      lightboxTagSuggestActiveIdx = -1;
      renderSuggestions();
    });
    input.addEventListener('keydown', async e => {
      e.stopPropagation();
      if (e.isComposing || e.keyCode === 229) return;
      if (e.key === 'Escape') { closeLightboxInlineEditors(); return; }
      if ((e.key === 'ArrowDown' || e.key === 'ArrowUp') && visibleCandidates.length > 0) {
        e.preventDefault();
        const len = visibleCandidates.length;
        lightboxTagSuggestActiveIdx = e.key === 'ArrowDown'
          ? (lightboxTagSuggestActiveIdx + 1) % len
          : (lightboxTagSuggestActiveIdx <= 0 ? len - 1 : lightboxTagSuggestActiveIdx - 1);
        renderSuggestions();
        return;
      }
      if (e.key === 'Tab' && visibleCandidates.length > 0) {
        e.preventDefault();
        const chosen = visibleCandidates[Math.max(0, lightboxTagSuggestActiveIdx)];
        if (chosen) await pickSuggestion(chosen.name, { submit: false });
        return;
      }
      if (e.key === 'Enter') {
        e.preventDefault();
        if (lightboxTagSuggestActiveIdx >= 0 && visibleCandidates[lightboxTagSuggestActiveIdx]) {
          await pickSuggestion(visibleCandidates[lightboxTagSuggestActiveIdx].name, { submit: true });
          return;
        }
        const raw = input.value.trim();
        if (!raw) { closeLightboxInlineEditors(); return; }
        const names = sanitizeTagList(raw);
        if (names.length > 0) await mutateLightboxItemTags(item, names, 'add', { keepInputOpen: true });
      }
    });
    input.addEventListener('blur', () => {
      setTimeout(() => {
        if (suggestBox) suggestBox.hidden = true;
        if (inputWrap.style.display !== 'none' && !input.value.trim()) {
          inputWrap.style.display = 'none';
          addBtn.style.display = '';
        }
      }, 200);
    });
  }

  const tplBtn = $('#lightboxTagTemplateBtn');
  const tplPopover = $('#lightboxTagTemplatePopover');
  if (tplBtn && tplPopover) {
    const renderTemplatePopover = () => {
      tplPopover.innerHTML = renderTagTemplatePopoverHtml(
        readLightboxTagTemplates(),
        tags.map(tg => tg.name).filter(Boolean)
      );
    };
    const setPopoverOpen = open => {
      if (open) renderTemplatePopover();
      tplPopover.hidden = !open;
      lightboxTagTemplateOpen = open;
      tplBtn.setAttribute('aria-expanded', String(open));
    };
    tplBtn.addEventListener('click', e => {
      e.stopPropagation();
      stopLightboxSlideshow();
      setPopoverOpen(tplPopover.hidden);
    });
    tplPopover.addEventListener('click', async e => {
      e.stopPropagation();
      const delBtn = e.target instanceof Element ? e.target.closest('[data-delete-template]') : null;
      if (delBtn) {
        deleteLightboxTagTemplate(delBtn.dataset.deleteTemplate);
        renderTemplatePopover();
        toast(t('已删除模板'), 'info');
        return;
      }
      const applyBtn = e.target instanceof Element ? e.target.closest('[data-apply-template]') : null;
      if (applyBtn) {
        const tpl = readLightboxTagTemplates().find(row => row.id === applyBtn.dataset.applyTemplate);
        if (!tpl) return;
        setPopoverOpen(false);
        await mutateLightboxItemTags(item, tpl.tags, 'add', { templateName: tpl.name });
      }
    });
    tplPopover.addEventListener('submit', e => {
      e.preventDefault();
      e.stopPropagation();
      const saved = saveLightboxTagTemplate(
        e.target?.elements?.tplName?.value || '',
        e.target?.elements?.tplTags?.value || ''
      );
      if (!saved) {
        toast(t('请填写模板名称和至少一个角色'), 'warn');
        return;
      }
      renderTemplatePopover();
      toast(t('已保存模板「{name}」', { name: saved.name }), 'success');
    });
    tplPopover.addEventListener('keydown', e => {
      e.stopPropagation();
      if (e.key === 'Escape') closeLightboxInlineEditors();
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
    const cand = item.detected_date || item.date || '';
    inputVal = cand.startsWith(`${rawDate}-`) && /^\d{4}-\d{2}-\d{2}$/.test(cand) ? cand : `${rawDate}-01`;
  }
  const isMonthManual = /^\d{4}-\d{2}$/.test(String(item.manual_date || ''));
  container.innerHTML =
    `<button type="button" class="btn btn-ghost btn-xs lightbox-meta-date-btn" id="lightboxDateBtn"`
    + ` title="${t('修改日期')}" aria-label="${t('修改日期')}"${state.readOnlyMode ? ' disabled' : ''}>`
    + `${escHtml(displayDate || t('设置日期'))}</button>`
    + `<input type="date" class="input input-sm lightbox-date-input" id="lightboxDateInput"`
    + ` data-initial-value="${escHtml(inputVal)}" style="display:none" value="${escHtml(inputVal)}"`
    + ` aria-label="${t('设置有效日期')}">`;
  const dateBtn = $('#lightboxDateBtn');
  const dateInput = $('#lightboxDateInput');
  if (!dateBtn || !dateInput || state.readOnlyMode) return;
  const hideInput = () => {
    dateInput.style.display = 'none';
    dateBtn.style.display = '';
  };
  dateBtn.addEventListener('click', e => {
    e.stopPropagation();
    dateBtn.style.display = 'none';
    dateInput.style.display = 'inline-block';
    dateInput.focus();
    if (typeof dateInput.showPicker === 'function') {
      try { dateInput.showPicker(); } catch (err) {}
    }
  });
  const saveDate = async ({ fromEnter = false } = {}) => {
    const nextDate = dateInput.value.trim();
    if (nextDate === inputVal && (!fromEnter || isMonthManual || nextDate === rawDate)) {
      hideInput();
      return;
    }
    const artistId = item.artist_id || state.currentArtist?.id || null;
    if (!artistId) {
      toast('无法确定当前画师', 'error');
      hideInput();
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
      const fallbackDate = nextDate || item.detected_date || null;
      item.date = updated ? (updated.date ?? (nextDate || null)) : fallbackDate;
      item.manual_date = updated ? (updated.manual_date ?? (nextDate || null)) : (nextDate || null);
      item.display_date = updated
        ? (updated.display_date ?? (nextDate || item.detected_date || item.date || ''))
        : (fallbackDate || '');
      if (updated && updated.detected_date !== undefined) item.detected_date = updated.detected_date;
      if (Array.isArray(state.allItems)) {
        state.allItems.forEach(row => {
          if (row && Number(row.id) === Number(item.id)) {
            Object.assign(row, {
              date: item.date,
              manual_date: item.manual_date,
              display_date: item.display_date,
              ...(item.detected_date !== undefined ? { detected_date: item.detected_date } : {}),
            });
          }
        });
      }
      scheduleFolderRenamesRefresh(artistId);
      refreshLightboxArtistState(artistId);
      toast(nextDate ? t('已设置日期 {date}', { date: nextDate }) : '已恢复检测日期', 'success');
      if (isCurrentLightboxItem(item)) renderLightboxDate(item);
      patchGridCard(item.id);
    } catch (_) {
      toast('设置日期失败', 'error');
      hideInput();
    } finally {
      setActionBusy('lightbox-date', String(item.id), false);
    }
  };
  dateInput.addEventListener('change', async e => {
    e.stopPropagation();
    await saveDate({ fromEnter: false });
  });
  dateInput.addEventListener('keydown', async e => {
    e.stopPropagation();
    if (e.key === 'Escape') { closeLightboxInlineEditors(); return; }
    if (e.key === 'Enter') {
      e.preventDefault();
      if (!e.isComposing && e.keyCode !== 229) await saveDate({ fromEnter: true });
    }
  });
  dateInput.addEventListener('blur', () => {
    setTimeout(() => {
      if (dateInput.style.display !== 'none' && !isActionBusy('lightbox-date', String(item.id))) {
        dateInput.value = inputVal;
        hideInput();
      }
    }, 200);
  });
}

export function onLightboxWheel(e) {
  if (Math.abs(e.deltaY) < 1) return;
  stopLightboxSlideshow();
  if (!e.ctrlKey && e.target instanceof Element) {
    const textHost = e.target.closest('#lightboxText');
    if (textHost && textHost.scrollHeight > textHost.clientHeight + 1) return;
  }
  e.preventDefault();
  e.stopPropagation();
  if (e.ctrlKey || state.lightboxZoom > 1) {
    setLightboxZoom(state.lightboxZoom + (e.deltaY < 0 ? 1 : -1) * LIGHTBOX_ZOOM_STEP);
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
  if (!btn || btn.classList.contains('deleting')) return;
  await deleteMediaItem({
    filePath: btn.dataset.filePath,
    itemId: parseInt(btn.dataset.itemId, 10),
    fileName: btn.dataset.fileName || '',
    button: btn,
    advanceLightboxAfter: true,
    onError: () => resetLightboxDeleteBtn(btn),
  });
  resetLightboxDeleteBtn(btn);
}

export async function deleteMediaItem({
  filePath, itemId, fileName = '', button = null, closeLightboxAfter = false,
  advanceLightboxAfter = false, skipConfirm = false, onError = null,
  renderAfter = true, toastOnSuccess = true,
}) {
  if (!filePath || !itemId) return false;
  const busyId = String(itemId);
  if (isActionBusy('media-delete', busyId)) return false;
  if (!skipConfirm && !window.confirm(t('确定要将文件「{name}」移入回收站吗？', { name: fileName || t('此文件') }))) {
    return false;
  }
  setActionBusy('media-delete', busyId, true);
  if (button) button.classList.add('deleting');
  try {
    await API.del(API.deleteFileUrl(filePath));
    const prevLightboxIndex = state.lightboxIndex;
    const viewingBeforeDelete = prevLightboxIndex >= 0 ? lightboxItems()[prevLightboxIndex] : null;
    const { removedItem, wasSelected, targetArtistId } = applyLocalMediaDeletion(itemId);
    if (advanceLightboxAfter && state.lightboxIndex >= 0) {
      const remaining = lightboxItems();
      if (remaining.length === 0) {
        closeLightbox();
      } else if (viewingBeforeDelete && Number(viewingBeforeDelete.id) !== Number(itemId)) {
        const preservedIdx = remaining.findIndex(row => Number(row.id) === Number(viewingBeforeDelete.id));
        state.lightboxIndex = preservedIdx >= 0
          ? preservedIdx
          : Math.min(Math.max(0, prevLightboxIndex), remaining.length - 1);
        syncLightboxIndexBadge(remaining);
      } else {
        jumpToLightboxIndex(remaining, Math.min(Math.max(0, prevLightboxIndex), remaining.length - 1));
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
      refreshLightboxArtistState(targetArtistId, true);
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
  const decStat = key => {
    if (typeof state.stats[key] === 'number') state.stats[key] = Math.max(0, state.stats[key] - 1);
  };
  if (removedItem && state.stats) {
    decStat('total');
    if (removedItem.favorite) decStat('favorites');
    const rType = removedItem.media_type || (removedItem.is_archive ? 'archive' : 'image');
    if (rType === 'archive' || removedItem.is_archive) decStat('archives');
    if (rType === 'video') decStat('videos');
    if (rType === 'source') decStat('sources');
    const rTags = Array.isArray(removedItem.tags) ? removedItem.tags : [];
    if (rTags.length === 0) decStat('untagged');
    if (rTags.length > 0 && Array.isArray(state.stats.tags)) {
      const tagNames = new Set(rTags.map(tag => tag?.name).filter(Boolean));
      state.stats.tags.forEach(tag => {
        if (tag && tagNames.has(tag.name) && typeof tag.count === 'number') {
          tag.count = Math.max(0, tag.count - 1);
        }
      });
    }
  }
  const targetArtistId = removedItem?.artist_id || state.currentArtist?.id;
  if (targetArtistId) scheduleFolderRenamesRefresh(targetArtistId);
  return { removedItem, wasSelected, targetArtistId };
}

export function closeLightbox() {
  const lightbox = $('#lightbox');
  stopLightboxSlideshow();
  if (loadedMetadataDrawerMod) {
    loadedMetadataDrawerMod.closeLightboxMetadataDrawer();
  } else {
    state.lightboxMetadataOpen = false;
    state.lightboxMetadataItemId = null;
  }
  if (loadedStacksMod) loadedStacksMod.hideLightboxStackStrip();
  else state.lightboxStackId = null;
  lightboxVideoAbLoop = { a: null, b: null };
  if (lightboxVideoControlsEl) lightboxVideoControlsEl.hidden = true;
  lightboxTextAbortController.cancel();
  cancelActiveLightboxImageLoader();
  clearLightboxOpenTimers();
  document.body.classList.remove('lightbox-open');
  setLightboxBackgroundInert(false);
  lightbox.classList.remove('is-open', 'text-mode', 'caption-hidden');
  lightbox.classList.add('is-closing');
  if (lightboxCloseTimer) clearTimeout(lightboxCloseTimer);
  const reducedMotion = typeof window.matchMedia === 'function'
    && window.matchMedia('(prefers-reduced-motion: reduce)').matches;
  lightboxCloseTimer = setTimeout(() => {
    lightbox.style.display = 'none';
    lightbox.classList.remove('is-closing');
    lightboxCloseTimer = 0;
  }, reducedMotion ? 0 : LIGHTBOX_CLOSE_MS);
  setBtnPressed($('#lightboxInfoToggleBtn'), true);
  state.lightboxLoadToken += 1;
  state.lightboxIndex = -1;
  clearLightboxPreloadCache();
  resetLightboxTransform();
  resetLightboxImg($('#lightboxImg'));
  resetLightboxVideo($('#lightboxVideo'));
  document.removeEventListener('keydown', onLightboxKey);
  const previousFocus = state.lastFocusedBeforeLightbox;
  state.lastFocusedBeforeLightbox = null;
  if (previousFocus?.isConnected && previousFocus.focus) previousFocus.focus();
}

registerLightboxImpl({
  bindLightboxVideoDiagnostics,
  openLightbox,
  closeLightbox,
  closeLightboxInlineEditors,
  moveLightbox,
  onLightboxWheel,
  startLightboxPan,
  moveLightboxPan,
  consumeLightboxJustPanned,
  stopLightboxPan,
  onLightboxDelete,
  setLightboxZoom,
  toggleLightboxCaption,
  handleLightboxEscape,
  deleteMediaItem,
  applyLocalMediaDeletion,
});
