// API client and URL builders (the former core.js API object).

import { withBasePath, stripBasePath } from './base_path.js';

const API_TIMEOUT_MS = 15000;
const KEEPALIVE_MAX_BYTES = 60000;
let utf8Encoder = null;

function utf8ByteLength(text) {
  if (typeof TextEncoder === 'function') {
    if (!utf8Encoder) utf8Encoder = new TextEncoder();
    return utf8Encoder.encode(text).byteLength;
  }
  if (typeof Blob === 'function') {
    return new Blob([text]).size;
  }
  return text.length * 3;
}

let pageUnloading = false;
let unloadResetTimer = null;
const responseRequestPaths = new WeakMap();
const lastDeleteFileResponses = new Map();

function recordDeleteFileResponseFromUrl(url, body) {
  try {
    const qIdx = url.indexOf('?');
    if (qIdx < 0) return;
    const params = new URLSearchParams(url.slice(qIdx + 1));
    const filePath = params.get('path');
    if (!filePath) return;
    lastDeleteFileResponses.set(filePath, body);
    if (lastDeleteFileResponses.size > 32) {
      const oldest = lastDeleteFileResponses.keys().next().value;
      if (oldest !== undefined) lastDeleteFileResponses.delete(oldest);
    }
  } catch (_) {}
}

export function consumeLastDeleteFileResponse(filePath) {
  if (!filePath) return null;
  const key = String(filePath);
  if (!lastDeleteFileResponses.has(key)) return null;
  const body = lastDeleteFileResponses.get(key);
  lastDeleteFileResponses.delete(key);
  return body;
}

export function clearLastDeleteFileResponses() {
  lastDeleteFileResponses.clear();
}

function clearUnloadResetTimer() {
  if (unloadResetTimer !== null) {
    clearTimeout(unloadResetTimer);
    unloadResetTimer = null;
  }
}

export function installPageUnloadTracking() {
  if (typeof window === 'undefined' || typeof window.addEventListener !== 'function') return;
  const resetPageUnloading = () => {
    clearUnloadResetTimer();
    pageUnloading = false;
  };
  // `<a download>` and canceled unload prompts fire `beforeunload` without ever
  // firing `pagehide`/`pageshow`; auto-reset after a short window and on focus /
  // visibility restoration so real network errors are not masked indefinitely.
  window.addEventListener('beforeunload', () => {
    pageUnloading = true;
    clearUnloadResetTimer();
    unloadResetTimer = setTimeout(() => {
      unloadResetTimer = null;
      pageUnloading = false;
    }, 1500);
  });
  window.addEventListener('pagehide', () => {
    clearUnloadResetTimer();
    pageUnloading = true;
  });
  window.addEventListener('pageshow', resetPageUnloading);
  window.addEventListener('focus', resetPageUnloading);
  if (typeof document !== 'undefined' && typeof document.addEventListener === 'function') {
    document.addEventListener('visibilitychange', () => {
      if (!document.hidden) resetPageUnloading();
    });
  }
}

function requestOptionsWithTimeout(options = {}) {
  const {timeoutMs, ...rest} = options || {};
  delete rest.skipInitializingRetry;
  if (typeof AbortSignal === 'undefined' || typeof AbortSignal.timeout !== 'function') {
    return rest;
  }
  const timeout = (Number.isFinite(timeoutMs) && timeoutMs > 0) ? timeoutMs : API_TIMEOUT_MS;
  const timeoutSignal = AbortSignal.timeout(timeout);
  if (rest.signal) {
    if (typeof AbortSignal.any === 'function' && rest.signal instanceof AbortSignal) {
      return {...rest, signal: AbortSignal.any([rest.signal, timeoutSignal])};
    }
    return rest;
  }
  return {...rest, signal: timeoutSignal};
}

// fetch 拒绝时抛的是浏览器英文 DOMException（AbortSignal.timeout 的
// "signal timed out"、取消的 "The operation was aborted."、断网的
// "NetworkError when attempting to fetch resource."），toast 会把
// error.message 原样拼接展示。在此统一转成中文终稿；取消保留
// AbortError 身份，isAbortError 的调用方仍按静默取消处理。
function normalizedFetchError(error) {
  if (!error || typeof error !== 'object') return error;
  const name = String(error.name || '');
  const message = String(error.message || error);
  const offline = error instanceof TypeError
    || /networkerror|failed to fetch|load failed|network request failed/i.test(message);
  const canceled = name === 'AbortError'
    || Number(error.code) === 20
    || (pageUnloading && offline);
  const timedOut = name === 'TimeoutError'
    || (!canceled && /timed?\s*out|timeout/i.test(message));
  let normalized = null;
  if (timedOut) {
    normalized = new Error('请求超时', {cause: error});
    normalized.name = 'TimeoutError';
  } else if (canceled) {
    normalized = new Error('请求已中断', {cause: error});
    normalized.name = 'AbortError';
    normalized.code = 20;
  } else if (offline) {
    normalized = new Error('网络连接失败', {cause: error});
    normalized.name = 'NetworkError';
  }
  if (!normalized) return error;
  return normalized;
}

function fetchWithTimeout(path, options = {}) {
  return fetch(withBasePath(path), requestOptionsWithTimeout(options)).catch(error => {
    throw normalizedFetchError(error);
  });
}

// 启动门在进程仍在初始化时对其余路由回答 503 {"error":"initializing"}。
// 在该窗口内打开的页面若不做处理，所有面板都会显示加载失败，直到手动
// 刷新；这里做有上限的短退避重试，让请求搭过窗口的尾巴。上限 4 次
// （1s/2s/4s/8s，最坏约 15s）后按原样抛出，不掩盖真正的服务故障。
export const initializingRetry = {max: 4, baseMs: 1000};
export const bootGatePoll = {intervalMs: 2000, maxConsecutiveErrors: 5};

let initializingListener = null;

export function setInitializingListener(fn) {
  initializingListener = typeof fn === 'function' ? fn : null;
}

export function isInitializingError(error) {
  if (!error) return false;
  if (error.status === 503 && (error.body?.error === 'initializing' || error.message === 'initializing')) {
    return true;
  }
  return error.message === 'initializing';
}

function abortableSleep(ms, signal) {
  if (signal && signal.aborted) return Promise.reject(makeAbortError());
  return new Promise((resolve, reject) => {
    let timer = null;
    const onAbort = () => {
      clearTimeout(timer);
      reject(makeAbortError());
    };
    timer = setTimeout(() => {
      if (signal) signal.removeEventListener('abort', onAbort);
      resolve();
    }, ms);
    if (signal) signal.addEventListener('abort', onAbort, {once: true});
  });
}

async function requestWithInitializingRetry(path, options = {}) {
  const skipInitializingRetry = Boolean(options?.skipInitializingRetry);
  let delay = initializingRetry.baseMs;
  for (let attempt = 0; ; attempt++) {
    const r = await fetchWithTimeout(path, options);
    if (r.status === 503) {
      let body = {};
      try { body = await r.clone().json(); } catch (e) { body = {}; }
      if (body && body.error === 'initializing') {
        if (initializingListener) {
          try { initializingListener(body, path); } catch (_) {}
        }
        if (!skipInitializingRetry && attempt < initializingRetry.max) {
          await abortableSleep(delay, options.signal);
          delay *= 2;
          continue;
        }
      }
    }
    if (r && typeof r === 'object') {
      try { responseRequestPaths.set(r, String(path || '')); } catch (_) {}
    }
    return r;
  }
}

function withQueryUrl(base, params) {
  const query = params instanceof URLSearchParams ? params.toString() : String(params || '');
  return withBasePath(query ? `${base}?${query}` : base);
}

function fileQueryUrl(base, filePath, extras = '') {
  return withBasePath(`${base}?path=${encodeURIComponent(filePath)}${extras}`);
}

function limitQueryUrl(base, limit = 30) {
  return withBasePath(limit ? `${base}?limit=${encodeURIComponent(String(limit))}` : base);
}

function makeAbortError(cause) {
  const error = cause ? new Error('请求已中断', { cause }) : new Error('请求已中断');
  error.name = 'AbortError';
  error.code = 20;
  return error;
}

export const API = {
  async parseResponse(r) {
    let body = {};
    try {
      body = await r.json();
    } catch (e) {
      body = {};
    }
    if (!r.ok) {
      const detail = body.detail || body.message || body.error;
      const message = (detail && typeof detail === 'object')
        ? (detail.error || detail.message || r.statusText || `HTTP ${r.status}`)
        : (detail || r.statusText || `HTTP ${r.status}`);
      const error = new Error(message);
      error.status = r.status;
      error.detail = detail;
      error.body = body;
      throw error;
    }
    const reqPath = r && typeof r === 'object' ? stripBasePath(responseRequestPaths.get(r) || '') : '';
    if (reqPath && reqPath.startsWith('/api/file/delete?') && body && typeof body === 'object') {
      recordDeleteFileResponseFromUrl(reqPath, body);
    }
    return body;
  },
  async get(path, options = {}) {
    const r = await requestWithInitializingRetry(path, options);
    return this.parseResponse(r);
  },
  async post(path, data, options = {}) {
    if (data !== undefined && data !== null) return this.postJson(path, data, options);
    const r = await requestWithInitializingRetry(path, {method:'POST', keepalive:true, ...options});
    return this.parseResponse(r);
  },
  async put(path, options = {}) {
    const r = await requestWithInitializingRetry(path, {method:'PUT', ...options});
    return this.parseResponse(r);
  },
  async putJson(path, data, options = {}) {
    const r = await requestWithInitializingRetry(path, {
      method:'PUT',
      headers:{'Content-Type':'application/json'},
      body: JSON.stringify(data || {}),
      ...options
    });
    return this.parseResponse(r);
  },
  async postJson(path, data, options = {}) {
    const body = JSON.stringify(data || {});
    const {keepalive, ...rest} = options || {};
    const init = {
      method:'POST',
      headers:{'Content-Type':'application/json'},
      body,
      ...rest
    };
    if (keepalive === true && utf8ByteLength(body) <= KEEPALIVE_MAX_BYTES) {
      init.keepalive = true;
    }
    const r = await requestWithInitializingRetry(path, init);
    return this.parseResponse(r);
  },
  // Raw-body upload: the File is the request body, so there is no JSON encoding
  // and the server, not a multipart boundary, decides the type from the bytes.
  // No `keepalive` either: it is capped at 64 KiB and throws on a real photo.
  async postFile(path, file, options = {}) {
    const {timeoutMs = 300000, ...rest} = options;
    const r = await requestWithInitializingRetry(path, {
      method:'POST',
      headers:{'Content-Type': (file && file.type) || 'application/octet-stream'},
      body: file,
      timeoutMs,
      ...rest
    });
    return this.parseResponse(r);
  },
  async del(path, options = {}) {
    const r = await requestWithInitializingRetry(path, {method:'DELETE', ...options});
    return this.parseResponse(r);
  },
  fileUrl(filePath, version) {
    return fileQueryUrl('/api/file', filePath, version ? `&v=${encodeURIComponent(version)}` : '');
  },
  previewUrl: (filePath, version, maxEdge) => fileQueryUrl(
    '/api/file/preview',
    filePath,
    (version ? `&v=${encodeURIComponent(version)}` : '') + (maxEdge ? `&max=${encodeURIComponent(String(maxEdge))}` : ''),
  ),
  videoFrameUrl: (filePath, version) => fileQueryUrl(
    '/api/file/video-frame',
    filePath,
    `&t=0.1${version ? `&v=${encodeURIComponent(version)}` : ''}`,
  ),
  artistProfileLinkUrl: (artistId, linkId) => (
    withBasePath(`/api/artists/${encodeURIComponent(artistId)}/profile-links/${encodeURIComponent(linkId)}`)
  ),
  itemSimilarUrl: (id, params) => withQueryUrl(`/api/items/${encodeURIComponent(id)}/similar`, params),
  stacksUrl: params => withQueryUrl('/api/stacks', params),
  itemMetadataUrl(itemId, { refresh = false, includeWorkflow = false } = {}) {
    const params = new URLSearchParams();
    if (refresh) params.set('refresh', '1');
    if (includeWorkflow) params.set('include_workflow', '1');
    return withQueryUrl(`/api/items/${encodeURIComponent(itemId)}/metadata`, params);
  },
  metadataSearchUrl: params => withQueryUrl('/api/metadata/search', params),
  mcpApprovalsUrl(status = 'pending', limit = 50) {
    const params = new URLSearchParams();
    if (status && status !== 'all') params.set('status', String(status));
    if (limit) params.set('limit', String(limit));
    return withQueryUrl('/api/mcp/approvals', params);
  },
  setItemStars(itemId, stars, options = {}) {
    return this.putJson(this.itemStarsUrl(itemId), { stars: normalizeStars(stars) }, options);
  },
  setItemsStarsBatch(itemIds, stars, options = {}) {
    return this.postJson(this.itemsStarsBatchUrl(), { item_ids: itemIds, stars: normalizeStars(stars) }, options);
  },
  organizeAuditUrl: (limit = 30) => limitQueryUrl('/api/organize/audit', limit),
  coldStorageJobsUrl: (limit = 30) => limitQueryUrl('/api/sources/compress-cold-storage/jobs', limit),
};

const FILE_PATH_URLS = {
  streamUrl: '/api/file/stream',
  videoCompatibleUrl: '/api/file/video-compatible',
  videoHlsUrl: '/api/file/video-hls',
  videoTranscodeUrl: '/api/file/video-transcode',
  videoTranscodeStatusUrl: '/api/file/video-transcode-status',
  videoTranscodedUrl: '/api/file/video-transcoded',
  textUrl: '/api/file/text',
  deleteFileUrl: '/api/file/delete',
};
const STATIC_API_URLS = {
  tasksSummaryUrl: '/api/tasks/summary',
  eventsStreamUrl: '/api/events/stream',
  workersScheduleUrl: '/api/workers/schedule',
  recycleRestoreBatchUrl: '/api/recycle/restore-batch',
  phashStatusUrl: '/api/phash/status',
  phashBackfillUrl: '/api/phash/backfill',
  stacksAutoGroupUrl: '/api/stacks/auto-group',
  sfwSettingsUrl: '/api/sfw/settings',
  ccipEmbeddingsStatusUrl: '/api/characters/embeddings/status',
  ccipPreembedUrl: '/api/characters/embeddings/preembed',
  clusterCooldownsUrl: '/api/characters/clusters/cooldowns',
  wd14StatusUrl: '/api/wd14/status',
  wd14SettingsUrl: '/api/wd14/settings',
  wd14TagBatchUrl: '/api/wd14/tag-batch',
  mcpSettingsUrl: '/api/mcp/settings',
  notificationsSettingsUrl: '/api/notifications/settings',
  notificationsTestUrl: '/api/notifications/test',
  itemsStarsBatchUrl: '/api/items/stars-batch',
  reverseLookupSettingsUrl: '/api/reverse-lookup/settings',
  ingestSettingsUrl: '/api/ingest/settings',
  ingestTokenRotateUrl: '/api/ingest/token/rotate',
  bridgeSourcesUrl: '/api/bridges/sources',
  aria2SettingsUrl: '/api/bridges/aria2/settings',
  aria2StatusUrl: '/api/bridges/aria2/status',
  aria2DispatchUrl: '/api/bridges/aria2/dispatch',
  artistMergePreviewUrl: '/api/organize/artists/merge/preview',
  artistMergeExecuteUrl: '/api/organize/artists/merge/execute',
  crossArtistMovePreviewUrl: '/api/organize/items/cross-artist-move/preview',
  crossArtistMoveExecuteUrl: '/api/organize/items/cross-artist-move/execute',
  coldStorageAsyncUrl: '/api/sources/compress-cold-storage/async',
};
const ID_API_URLS = {
  artistLinksUrl: ['/api/artists/', '/links'],
  artistLinksReindexUrl: ['/api/artists/', '/links/reindex'],
  artistProfileLinksUrl: ['/api/artists/', '/profile-links'],
  artistArchivePasswordsUrl: ['/api/artists/', '/archive-passwords'],
  recycleRestoreUrl: ['/api/recycle/', '/restore'],
  stackUrl: ['/api/stacks/', ''],
  stackResolveQualityUrl: ['/api/stacks/', '/resolve-quality'],
  itemAutoTagsUrl: ['/api/items/', '/auto-tags'],
  itemRatingUrl: ['/api/items/', '/rating'],
  mcpApprovalApproveUrl: ['/api/mcp/approvals/', '/approve'],
  mcpApprovalRejectUrl: ['/api/mcp/approvals/', '/reject'],
  itemStarsUrl: ['/api/items/', '/stars'],
  itemReverseLookupUrl: ['/api/items/', '/reverse-lookup'],
  itemApplySourceUrl: ['/api/items/', '/apply-source'],
  bridgeSourceUrl: ['/api/bridges/sources/', ''],
  bridgeSourcePollUrl: ['/api/bridges/sources/', '/poll'],
  organizeAuditUndoUrl: ['/api/organize/audit/', '/undo'],
};
for (const [k, p] of Object.entries(FILE_PATH_URLS)) API[k] = fp => fileQueryUrl(p, fp);
for (const [k, p] of Object.entries(STATIC_API_URLS)) API[k] = () => withBasePath(p);
for (const [k, [pre, suf]] of Object.entries(ID_API_URLS)) {
  API[k] = id => withBasePath(`${pre}${encodeURIComponent(id)}${suf}`);
}

export function normalizeStars(value) {
  const n = Math.round(Number(value));
  if (!Number.isFinite(n) || n <= 0) return 0;
  return Math.min(5, n);
}

export function isEndpointUnavailableError(error) {
  return Boolean(error && (error.status === 404 || error.status === 405 || error.status === 501));
}

// Folder-rename plan refresh is expensive (auto-discover + target recompute for
// a whole artist), and tag/date edits fire it from several places. Collapse a
// burst of triggers into one refresh per artist: debounce the request and skip
// firing while an earlier refresh for the same artist is still in flight (the
// deferred run then happens after it settles, so no update is dropped).
const FOLDER_RENAMES_REFRESH_DELAY_MS = 1200;
const folderRenamesRefreshTimers = new Map();
const folderRenamesRefreshInFlight = new Set();

export function scheduleFolderRenamesRefresh(artistId, delayMs = FOLDER_RENAMES_REFRESH_DELAY_MS) {
  const key = String(artistId || '');
  if (!key) return;
  const previous = folderRenamesRefreshTimers.get(key);
  if (previous) clearTimeout(previous);
  const timer = setTimeout(() => {
    folderRenamesRefreshTimers.delete(key);
    if (folderRenamesRefreshInFlight.has(key)) {
      scheduleFolderRenamesRefresh(artistId, delayMs);
      return;
    }
    folderRenamesRefreshInFlight.add(key);
    API.post(`/api/folder-renames/refresh?artist_id=${encodeURIComponent(key)}`, undefined, {timeoutMs: 120000})
      .catch(() => {})
      .finally(() => folderRenamesRefreshInFlight.delete(key));
  }, delayMs);
  folderRenamesRefreshTimers.set(key, timer);
}
