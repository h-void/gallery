// Gallery Offline Shell Service Worker (PWA).
// Security & freshness invariants:
// 1. Strictly caches ONLY the static application shell (HTML/CSS/JS/manifest/icons).
// 2. NEVER intercepts or caches /api/*, /mcp*, /opds*, /metrics*, /ws*, non-GET,
//    or cross-origin requests.
// 3. Cache name binds to index.html's ?v= asset version (passed via /static/sw.js?v=...)
//    and activate purges all older gallery-shell-* caches so upgrades never trap stale shells.

(function initGalleryServiceWorker(globalScope) {
  'use strict';

  const CACHE_PREFIX = 'gallery-shell-';
  const NEVER_CACHE_PREFIXES = ['/api', '/mcp', '/opds', '/metrics', '/ws'];
  const STATIC_SHELL_EXT_RE = /\.(?:css|js|webmanifest|html|svg|png|ico|webp)$/i;

  function resolveShellVersion(scriptHref) {
    try {
      const url = new URL(String(scriptHref || ''), 'http://localhost/');
      const raw = (url.searchParams.get('v') || '').trim();
      const safe = raw.replace(/[^A-Za-z0-9._-]/g, '');
      return safe || 'v1';
    } catch (_) {
      return 'v1';
    }
  }

  function resolveShellCacheName(scriptHref) {
    return CACHE_PREFIX + resolveShellVersion(scriptHref);
  }

  function resolveBasePath(scriptHref) {
    try {
      const url = new URL(String(scriptHref || ''), 'http://localhost/');
      const idx = url.pathname.indexOf('/static/sw.js');
      if (idx <= 0) return '';
      return url.pathname.slice(0, idx).replace(/\/+$/, '');
    } catch (_) {
      return '';
    }
  }

  function stripBase(pathname, basePath) {
    const clean = String(pathname || '');
    if (!basePath) return clean;
    if (clean === basePath) return '/';
    if (clean.startsWith(basePath + '/')) return clean.slice(basePath.length);
    return clean;
  }

  function isForbiddenPath(pathname) {
    const clean = stripBase(pathname, BASE_PATH);
    for (let i = 0; i < NEVER_CACHE_PREFIXES.length; i += 1) {
      const prefix = NEVER_CACHE_PREFIXES[i];
      if (clean === prefix || clean.startsWith(prefix + '/')) {
        return true;
      }
    }
    return false;
  }

  function isStaticShellAssetPath(pathname) {
    const clean = stripBase(pathname, BASE_PATH);
    if (isForbiddenPath(clean)) return false;
    if (clean === '/static/sw.js') return false;
    if (clean === '/favicon.ico') return true;
    if (clean === '/static/manifest.webmanifest' || clean === '/static/index.html') return true;
    if (clean.startsWith('/static/') && STATIC_SHELL_EXT_RE.test(clean)) return true;
    return false;
  }

  function shouldCacheRequest(requestLike, origin, fallbackMethod) {
    if (!requestLike) return false;
    const method = String((typeof requestLike === 'object' && requestLike.method) || fallbackMethod || 'GET').toUpperCase();
    if (method !== 'GET') return false;
    const rawUrl = typeof requestLike === 'string' ? requestLike : requestLike.url;
    if (!rawUrl) return false;
    let url;
    try {
      url = new URL(String(rawUrl), origin || 'http://localhost');
    } catch (_) {
      return false;
    }
    if (origin && url.origin !== origin) return false;
    if (isForbiddenPath(url.pathname)) return false;
    return isStaticShellAssetPath(url.pathname);
  }

  function buildPrecacheUrls(version) {
    const v = version ? '?v=' + encodeURIComponent(version) : '';
    const p = BASE_PATH || '';
    return [
      p + '/static/manifest.webmanifest',
      p + '/static/styles/tokens.css' + v,
      p + '/static/styles/base.css' + v,
      p + '/static/styles/layout.css' + v,
      p + '/static/styles/views.css' + v,
      p + '/static/js/main.js' + v,
    ];
  }

  async function purgeObsoleteCaches(cacheStorage, activeCacheName) {
    if (!cacheStorage || typeof cacheStorage.keys !== 'function') return [];
    const keys = await cacheStorage.keys();
    const deleted = [];
    await Promise.all(keys.map(key => {
      if (typeof key === 'string' && key.startsWith(CACHE_PREFIX) && key !== activeCacheName) {
        deleted.push(key);
        return cacheStorage.delete(key);
      }
      return Promise.resolve(false);
    }));
    return deleted;
  }

  function isCacheableResponse(response) {
    if (!response || !response.ok) return false;
    if (response.type && response.type !== 'basic' && response.type !== 'default') return false;
    return true;
  }

  const scriptHref = (globalScope && globalScope.location && globalScope.location.href) || '';
  const BASE_PATH = resolveBasePath(scriptHref);
  const SHELL_VERSION = resolveShellVersion(scriptHref);
  const CACHE_NAME = CACHE_PREFIX + SHELL_VERSION;

  const swExports = {
    CACHE_PREFIX,
    NEVER_CACHE_PREFIXES,
    SHELL_VERSION,
    CACHE_NAME,
    resolveShellVersion,
    resolveShellCacheName,
    isForbiddenPath,
    isStaticShellAssetPath,
    shouldCacheRequest,
    buildPrecacheUrls,
    purgeObsoleteCaches,
  };

  if (globalScope && typeof globalScope === 'object') {
    globalScope.__GALLERY_SW__ = swExports;
  }

  if (!globalScope || typeof globalScope.addEventListener !== 'function') {
    return;
  }

  globalScope.addEventListener('install', event => {
    const urls = buildPrecacheUrls(SHELL_VERSION);
    event.waitUntil((async () => {
      try {
        const cache = await globalScope.caches.open(CACHE_NAME);
        await Promise.allSettled(urls.map(url => cache.add(url)));
      } catch (_) {}
      if (typeof globalScope.skipWaiting === 'function') {
        await globalScope.skipWaiting();
      }
    })());
  });

  globalScope.addEventListener('activate', event => {
    event.waitUntil((async () => {
      try {
        await purgeObsoleteCaches(globalScope.caches, CACHE_NAME);
      } catch (_) {}
      if (globalScope.clients && typeof globalScope.clients.claim === 'function') {
        await globalScope.clients.claim();
      }
    })());
  });

  globalScope.addEventListener('fetch', event => {
    const request = event && event.request;
    if (!request || String(request.method || 'GET').toUpperCase() !== 'GET') return;
    const origin = globalScope.location ? globalScope.location.origin : '';
    let url;
    try {
      url = new URL(request.url, origin || undefined);
    } catch (_) {
      return;
    }
    if (origin && url.origin !== origin) return;
    // Strict security redline: never intercept dynamic API, MCP, OPDS, metrics, or WS paths.
    if (isForbiddenPath(url.pathname)) return;

    if (request.mode === 'navigate') {
      const rootPath = BASE_PATH ? BASE_PATH + '/' : '/';
      const fallbackIndex = (BASE_PATH || '') + '/static/index.html';
      event.respondWith((async () => {
        try {
          const networkResponse = await globalScope.fetch(request);
          if (isCacheableResponse(networkResponse) && (url.pathname === rootPath || (BASE_PATH && url.pathname === BASE_PATH))) {
            const cache = await globalScope.caches.open(CACHE_NAME);
            cache.put(rootPath, networkResponse.clone()).catch(() => {});
          }
          return networkResponse;
        } catch (err) {
          const cache = await globalScope.caches.open(CACHE_NAME);
          const fallback = (await cache.match(rootPath)) || (await cache.match(fallbackIndex));
          if (fallback) return fallback;
          throw err;
        }
      })());
      return;
    }

    if (!isStaticShellAssetPath(url.pathname)) return;

    const isVersionedAsset = url.searchParams.has('v');
    if (isVersionedAsset) {
      // Versioned shell assets (?v=...) are immutable per release -> cache-first.
      event.respondWith((async () => {
        const cache = await globalScope.caches.open(CACHE_NAME);
        const cached = await cache.match(request);
        if (cached) return cached;
        const networkResponse = await globalScope.fetch(request);
        if (isCacheableResponse(networkResponse)) {
          cache.put(request, networkResponse.clone()).catch(() => {});
        }
        return networkResponse;
      })());
      return;
    }

    // Unversioned static ES modules / manifest -> network-first with offline cache fallback.
    event.respondWith((async () => {
      const cache = await globalScope.caches.open(CACHE_NAME);
      try {
        const networkResponse = await globalScope.fetch(request);
        if (isCacheableResponse(networkResponse)) {
          cache.put(request, networkResponse.clone()).catch(() => {});
        }
        return networkResponse;
      } catch (err) {
        const cached = await cache.match(request);
        if (cached) return cached;
        throw err;
      }
    })());
  });
})(typeof self !== 'undefined' ? self : globalThis);
