/* Gallery Web Clipper — Shared Utilities (MV3 worker, content, popup, options, Node) */

'use strict';

(function initGalleryClipperShared(globalScope) {
  const STORAGE_KEYS = ['galleryUrl', 'clipperToken', 'defaultTags'];

  function parseHttpUrl(raw, base) {
    if (!raw || typeof raw !== 'string') return null;
    try {
      const parsed = base ? new URL(raw.trim(), base) : new URL(raw.trim());
      if (parsed.protocol !== 'http:' && parsed.protocol !== 'https:') return null;
      return parsed;
    } catch {
      return null;
    }
  }

  function safeHttpUrl(raw, base) {
    const parsed = parseHttpUrl(raw, base);
    return parsed ? parsed.toString() : '';
  }

  function validateBaseUrl(rawUrl) {
    const trimmed = String(rawUrl || '').trim();
    if (!trimmed) return { ok: false, reason: 'empty', url: '' };
    try {
      const parsed = new URL(trimmed);
      if (parsed.protocol !== 'http:' && parsed.protocol !== 'https:') {
        return { ok: false, reason: 'scheme', url: '' };
      }
      return { ok: true, reason: '', url: parsed.origin + parsed.pathname.replace(/\/+$/, '') };
    } catch {
      return { ok: false, reason: 'invalid', url: '' };
    }
  }

  function normalizeBaseUrl(rawUrl) {
    return validateBaseUrl(rawUrl).url;
  }

  function inferFilename(rawUrl, fallback = 'clip.png') {
    try {
      const u = new URL(rawUrl);
      const parts = u.pathname.split('/').filter(Boolean);
      let name = parts.length ? decodeURIComponent(parts[parts.length - 1]) : '';
      name = name.replace(/[<>:"/\\|?*\x00-\x1f]/g, '_').trim();
      const fmt = u.searchParams.get('format');
      if (name && fmt && !/\.[a-z0-9]{2,5}$/i.test(name)) {
        name = `${name}.${fmt.toLowerCase()}`;
      }
      return name || fallback;
    } catch {
      return fallback;
    }
  }

  function parseTagList(raw) {
    const items = Array.isArray(raw) ? raw : String(raw || '').split(/[,;\n]/);
    return items.map((t) => String(t || '').trim()).filter(Boolean);
  }

  async function loadConfigFromStorage(storageArea) {
    if (!storageArea) return { galleryUrl: '', clipperToken: '', defaultTags: '' };
    const stored = await storageArea.get(STORAGE_KEYS);
    return {
      galleryUrl: String(stored.galleryUrl || ''),
      clipperToken: String(stored.clipperToken || ''),
      defaultTags: String(stored.defaultTags || ''),
    };
  }

  async function saveConfigToStorage(storageArea, cfg) {
    if (!storageArea) return;
    await storageArea.set({
      galleryUrl: normalizeBaseUrl(cfg?.galleryUrl) || String(cfg?.galleryUrl || '').trim(),
      clipperToken: String(cfg?.clipperToken || '').trim(),
      defaultTags: String(cfg?.defaultTags || '').trim(),
    });
  }

  function exportApi(scope, name, api, mod) {
    if (mod && mod.exports) mod.exports = api;
    else if (scope) scope[name] = api;
  }

  const exported = {
    STORAGE_KEYS,
    parseHttpUrl,
    safeHttpUrl,
    validateBaseUrl,
    normalizeBaseUrl,
    inferFilename,
    parseTagList,
    loadConfigFromStorage,
    saveConfigToStorage,
    exportApi,
  };
  exportApi(globalScope, 'GalleryClipperShared', exported, typeof module !== 'undefined' ? module : null);
})(typeof globalThis !== 'undefined' ? globalThis : this);
