/* Gallery Web Clipper — Manifest V3 Background Service Worker
 * - Context menu: "保存到 Gallery" (Save to Gallery)
 * - Real-time URL duplicate check badge via POST /api/ingest/check-url
 * - Image fetch + chunked base64 upload via POST /api/ingest/upload
 *   authenticated with X-Gallery-Clipper-Token.
 */

'use strict';

if (typeof importScripts === 'function' && !globalThis.GalleryClipperShared) {
  importScripts('shared.js');
}

(function initGalleryClipperBackground(globalScope) {
  const shared =
    typeof require === 'function'
      ? require('./shared.js')
      : globalScope.GalleryClipperShared;
  const {
    normalizeBaseUrl,
    inferFilename,
    parseTagList,
    loadConfigFromStorage,
    saveConfigToStorage,
  } = shared;

  const CONTEXT_MENU_ID = 'gallery-clipper-save-image';

  function buildClipperHeaders(token, extra = {}) {
    const headers = { 'Content-Type': 'application/json', ...extra };
    const trimmed = String(token || '').trim();
    if (trimmed) headers['X-Gallery-Clipper-Token'] = trimmed;
    return headers;
  }

  function resolveConfigAuth(config) {
    const baseUrl = normalizeBaseUrl(config?.galleryUrl);
    if (!baseUrl) {
      return { error: { ok: false, status: 0, error: 'Gallery URL is not configured' } };
    }
    const token = String(config?.clipperToken || '').trim();
    if (!token) {
      return { error: { ok: false, status: 401, error: 'Clipper token is not configured' } };
    }
    return { baseUrl, token };
  }

  function arrayBufferToBase64(buffer) {
    const bytes = new Uint8Array(buffer);
    const chunkSize = 0x8000;
    let binary = '';
    for (let i = 0; i < bytes.length; i += chunkSize) {
      const slice = bytes.subarray(i, Math.min(i + chunkSize, bytes.length));
      binary += String.fromCharCode.apply(null, slice);
    }
    return typeof btoa === 'function' ? btoa(binary) : Buffer.from(bytes).toString('base64');
  }

  async function checkUrlInGallery(config, payload, fetchImpl = globalScope.fetch) {
    const auth = resolveConfigAuth(config);
    if (auth.error) return auth.error;
    const resp = await fetchImpl(`${auth.baseUrl}/api/ingest/check-url`, {
      method: 'POST',
      headers: buildClipperHeaders(auth.token),
      body: JSON.stringify({
        url: payload?.url || '',
        author_url: payload?.author_url || undefined,
        blake3: payload?.blake3 || undefined,
      }),
    });
    const data = await resp.json().catch(() => ({}));
    if (!resp.ok) {
      return { ok: false, status: resp.status, error: data?.error || `HTTP ${resp.status}` };
    }
    return {
      ok: true,
      status: resp.status,
      already_in_db: Boolean(data.already_in_db),
      matches: Array.isArray(data.matches) ? data.matches : [],
      matched_artist: data.matched_artist || null,
    };
  }

  async function clipImageToGallery(config, payload, fetchImpl = globalScope.fetch) {
    const auth = resolveConfigAuth(config);
    if (auth.error) return auth.error;
    const imageUrl = String(payload?.image_url || '').trim();
    if (!shared.parseHttpUrl(imageUrl)) {
      return { ok: false, status: 400, error: 'Invalid image URL' };
    }

    const imgResp = await fetchImpl(imageUrl, { method: 'GET' });
    if (!imgResp.ok) {
      return {
        ok: false,
        status: imgResp.status,
        error: `Failed to download image (HTTP ${imgResp.status})`,
      };
    }
    const data_base64 = arrayBufferToBase64(await imgResp.arrayBuffer());
    const mergedTags = Array.from(
      new Set([...parseTagList(config?.defaultTags), ...parseTagList(payload?.tags)]),
    );

    const body = {
      filename: payload?.filename || inferFilename(imageUrl),
      data_base64,
      source_url: payload?.source_url || imageUrl,
      author_url: payload?.author_url || undefined,
      author_handle: payload?.author_handle || undefined,
      post_id: payload?.post_id || undefined,
      site: payload?.site || undefined,
      artist_id: payload?.artist_id || undefined,
      artist_name: payload?.artist_name || undefined,
      tags: mergedTags,
      date: payload?.date || undefined,
    };

    const uploadResp = await fetchImpl(`${auth.baseUrl}/api/ingest/upload`, {
      method: 'POST',
      headers: buildClipperHeaders(auth.token),
      body: JSON.stringify(body),
    });
    const data = await uploadResp.json().catch(() => ({}));
    if (!uploadResp.ok) {
      return {
        ok: false,
        status: uploadResp.status,
        error: data?.error || `Upload failed (HTTP ${uploadResp.status})`,
      };
    }
    return { ok: true, status: uploadResp.status, ...data };
  }

  async function setBadge(actionApi, tabId, text, color) {
    await actionApi.setBadgeText({ tabId, text });
    if (color) await actionApi.setBadgeBackgroundColor({ tabId, color });
  }

  async function updateBadgeForTab(tabId, checkResult, actionApi) {
    if (!actionApi || typeof tabId !== 'number') return;
    if (!checkResult) {
      await setBadge(actionApi, tabId, '');
      return;
    }
    if (!checkResult.ok) {
      const authErr = checkResult.status === 401 || checkResult.status === 403;
      await setBadge(actionApi, tabId, authErr ? '!' : '', authErr ? '#b45309' : '');
      return;
    }
    await setBadge(
      actionApi,
      tabId,
      checkResult.already_in_db ? '✓' : '',
      checkResult.already_in_db ? '#2e7d5b' : '',
    );
  }

  // Register Chrome/Firefox MV3 listeners when running inside extension service worker
  if (typeof chrome !== 'undefined' && chrome.runtime) {
    const setupContextMenu = () => {
      if (!chrome.contextMenus) return;
      chrome.contextMenus.removeAll(() => {
        chrome.contextMenus.create({
          id: CONTEXT_MENU_ID,
          title: '保存到 Gallery',
          contexts: ['image'],
        });
      });
    };

    chrome.runtime.onInstalled?.addListener(setupContextMenu);
    chrome.runtime.onStartup?.addListener(setupContextMenu);

    chrome.contextMenus?.onClicked?.addListener(async (info, tab) => {
      if (info.menuItemId !== CONTEXT_MENU_ID || !info.srcUrl) return;
      const config = await loadConfigFromStorage(chrome.storage?.local);
      const res = await clipImageToGallery(config, {
        image_url: info.srcUrl,
        source_url: info.pageUrl || tab?.url || info.srcUrl,
      });
      if (tab?.id != null && chrome.action) {
        await setBadge(
          chrome.action,
          tab.id,
          res.ok ? '✓' : '!',
          res.ok ? '#2e7d5b' : '#b91c1c',
        );
      }
    });

    chrome.tabs?.onUpdated?.addListener(async (tabId, changeInfo, tab) => {
      if (changeInfo.status !== 'complete' || !shared.parseHttpUrl(tab?.url)) return;
      const config = await loadConfigFromStorage(chrome.storage?.local);
      if (!config.galleryUrl || !config.clipperToken) return;
      try {
        const result = await checkUrlInGallery(config, { url: tab.url });
        await updateBadgeForTab(tabId, result, chrome.action);
      } catch {
        // Silent fail on offline NAS
      }
    });

    const messageHandlers = {
      async CLIPPER_GET_CONFIG(_msg, storage) {
        return { ok: true, config: await loadConfigFromStorage(storage) };
      },
      async CLIPPER_SAVE_CONFIG(msg, storage) {
        await saveConfigToStorage(storage, msg.config);
        return { ok: true };
      },
      async CLIPPER_CHECK_URL(msg, storage) {
        const cfg = msg.config || (await loadConfigFromStorage(storage));
        const res = await checkUrlInGallery(cfg, msg.payload);
        if (msg.tabId != null && chrome.action) {
          await updateBadgeForTab(msg.tabId, res, chrome.action);
        }
        return res;
      },
      async CLIPPER_UPLOAD_IMAGE(msg, storage) {
        const cfg = msg.config || (await loadConfigFromStorage(storage));
        const res = await clipImageToGallery(cfg, msg.payload);
        if (res.ok && msg.tabId != null && chrome.action) {
          await updateBadgeForTab(msg.tabId, { ok: true, already_in_db: true }, chrome.action);
        }
        return res;
      },
      async CLIPPER_TEST_CONNECTION(msg, storage) {
        const cfg = msg.config || (await loadConfigFromStorage(storage));
        return checkUrlInGallery(cfg, { url: 'https://www.pixiv.net/artworks/0' });
      },
    };

    chrome.runtime.onMessage?.addListener((message, _sender, sendResponse) => {
      if (!message || !message.type) return false;
      const handler = messageHandlers[message.type];
      (handler
        ? handler(message, chrome.storage?.local)
        : Promise.resolve({ ok: false, error: 'Unknown clipper action' })
      )
        .then(sendResponse)
        .catch((err) => {
          sendResponse({ ok: false, error: err?.message || 'Unexpected background error' });
        });
      return true;
    });
  }

  const exported = {
    CONTEXT_MENU_ID,
    normalizeBaseUrl,
    buildClipperHeaders,
    arrayBufferToBase64,
    inferFilename,
    parseTagList,
    checkUrlInGallery,
    clipImageToGallery,
    updateBadgeForTab,
    loadConfigFromStorage,
    saveConfigToStorage,
  };

  shared.exportApi(
    globalScope,
    'GalleryClipperBackground',
    exported,
    typeof module !== 'undefined' ? module : null,
  );
})(typeof globalThis !== 'undefined' ? globalThis : this);
