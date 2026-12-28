/* Gallery Web Clipper — Content Script
 * Sniffs high-resolution media URLs, author profile URLs, post IDs, and tags on
 * Pixiv, X (Twitter), Fanbox, Danbooru, ArtStation, and generic image pages.
 * Zero external dependencies; works directly as an MV3 content script or Node module.
 */

'use strict';

(function initGalleryClipperContent(globalScope) {
  const shared =
    typeof require === 'function'
      ? require('./shared.js')
      : globalScope.GalleryClipperShared;
  const { safeHttpUrl, inferFilename } = shared;

  const TWITTER_HOSTS = new Set([
    'x.com',
    'www.x.com',
    'mobile.x.com',
    'twitter.com',
    'www.twitter.com',
    'mobile.twitter.com',
  ]);
  const SITE_IMG_FILTERS = {
    twitter: 'pbs.twimg.com/media/',
    pixiv: 'pximg.net',
    artstation: 'artstation.com/p/assets/images/',
  };

  function detectSite(pageUrl) {
    try {
      const host = new URL(pageUrl).hostname.toLowerCase();
      if (host === 'www.pixiv.net' || host === 'pixiv.net') return 'pixiv';
      if (TWITTER_HOSTS.has(host)) return 'twitter';
      if (host === 'fanbox.cc' || host === 'www.fanbox.cc' || host.endsWith('.fanbox.cc')) {
        return 'fanbox';
      }
      if (host.endsWith('danbooru.donmai.us')) return 'danbooru';
      if (host === 'www.artstation.com' || host === 'artstation.com') return 'artstation';
      return host;
    } catch {
      return 'unknown';
    }
  }

  function upgradeImageUrl(rawUrl, _site) {
    const clean = safeHttpUrl(rawUrl);
    if (!clean) return '';
    try {
      const u = new URL(clean);
      const host = u.hostname.toLowerCase();

      // Twitter / X: force name=orig while preserving format
      if (host === 'pbs.twimg.com' && u.pathname.startsWith('/media/')) {
        let format = u.searchParams.get('format') || '';
        const dotMatch = u.pathname.match(/\.([a-zA-Z0-9]+)$/);
        if (!format && dotMatch) {
          format = dotMatch[1].toLowerCase();
          u.pathname = u.pathname.slice(0, -dotMatch[0].length);
        }
        if (format) u.searchParams.set('format', format);
        u.searchParams.set('name', 'orig');
        return u.toString();
      }

      // ArtStation: upgrade thumbnail variants -> large
      if (host.endsWith('.artstation.com') && u.pathname.includes('/assets/images/')) {
        u.pathname = u.pathname.replace(
          /\/(micro_square|smaller_square|small|medium)\//,
          '/large/',
        );
      }
      return u.toString();
    } catch {
      return clean;
    }
  }

  function inferFilenameFromUrl(rawUrl, fallbackPrefix = 'clip') {
    return inferFilename(rawUrl, `${fallbackPrefix}.png`);
  }

  function numericAfter(segs, marker) {
    const idx = segs.indexOf(marker);
    return idx >= 0 && /^\d+$/.test(segs[idx + 1] || '') ? segs[idx + 1] : '';
  }

  function extractPageMetadata(pageUrl, doc) {
    const site = detectSite(pageUrl);
    let post_id = '';
    let author_url = '';
    let author_handle = '';
    const suggested_tags = [];
    const seenTags = new Set();

    const addTag = (t) => {
      const clean = String(t || '').trim().replace(/^#/, '');
      if (clean && !seenTags.has(clean.toLowerCase()) && suggested_tags.length < 24) {
        seenTags.add(clean.toLowerCase());
        suggested_tags.push(clean);
      }
    };

    try {
      const u = new URL(pageUrl);
      const segs = u.pathname.split('/').filter(Boolean);

      if (site === 'pixiv') {
        post_id = numericAfter(segs, 'artworks');
        const userLink = doc?.querySelector?.('aside a[href*="/users/"], a[href*="/users/"]');
        const resolved = safeHttpUrl(userLink?.getAttribute?.('href'), pageUrl);
        const match = resolved.match(/\/users\/(\d+)/);
        if (match) {
          author_handle = match[1];
          author_url = `https://www.pixiv.net/users/${match[1]}`;
        }
        for (const el of doc?.querySelectorAll?.('footer a[href*="/tags/"], a[href*="/tags/"]') || []) {
          addTag(el.textContent);
        }
      } else if (site === 'twitter') {
        const statusIdx = segs.indexOf('status');
        if (statusIdx >= 1 && /^\d+$/.test(segs[statusIdx + 1] || '')) {
          post_id = segs[statusIdx + 1];
          author_handle = segs[statusIdx - 1].replace(/^@/, '');
          author_url = `https://x.com/${author_handle}`;
        } else if (segs.length >= 1 && !['home', 'explore', 'search', 'i'].includes(segs[0])) {
          author_handle = segs[0].replace(/^@/, '');
          author_url = `https://x.com/${author_handle}`;
        }
      } else if (site === 'fanbox') {
        const host = u.hostname.toLowerCase();
        if (host.endsWith('.fanbox.cc') && host !== 'www.fanbox.cc' && host !== 'downloads.fanbox.cc') {
          author_handle = host.slice(0, -'.fanbox.cc'.length);
          author_url = `https://${author_handle}.fanbox.cc`;
        } else if (segs[0]?.startsWith('@')) {
          author_handle = segs[0].slice(1);
          author_url = `https://www.fanbox.cc/@${author_handle}`;
        }
        post_id = numericAfter(segs, 'posts');
      } else if (site === 'danbooru') {
        post_id = numericAfter(segs, 'posts');
        const artistLink = doc?.querySelector?.(
          '.artist-tag-list a.search-tag, li.tag-type-1 a.search-tag',
        );
        if (artistLink) {
          author_handle = String(artistLink.textContent || '').trim();
          author_url = safeHttpUrl(artistLink.getAttribute?.('href'), pageUrl);
        }
        for (const el of doc?.querySelectorAll?.('.character-tag-list a.search-tag') || []) {
          addTag(el.textContent);
        }
      } else if (site === 'artstation') {
        const artIdx = segs.indexOf('artwork');
        if (artIdx >= 0 && segs[artIdx + 1]) post_id = segs[artIdx + 1];
        const artistLink = doc?.querySelector?.(
          'a.project-author-name, a[href^="https://www.artstation.com/"]:not([href*="/artwork/"])',
        );
        const resolved = safeHttpUrl(artistLink?.getAttribute?.('href'), pageUrl);
        if (resolved) {
          author_url = resolved;
          author_handle = new URL(resolved).pathname.split('/').filter(Boolean)[0] || '';
        }
      }
    } catch {
      // Fall back to empty metadata on malformed URLs
    }

    return { site, page_url: pageUrl, post_id, author_url, author_handle, suggested_tags };
  }

  function sniffPageImages(pageUrl, doc) {
    const meta = extractPageMetadata(pageUrl, doc);
    const images = [];
    const seen = new Set();

    const pushImage = (rawUrl, extra = {}) => {
      const upgraded = upgradeImageUrl(rawUrl, meta.site);
      if (!upgraded || seen.has(upgraded)) return;
      seen.add(upgraded);
      images.push({
        url: upgraded,
        preview_url: safeHttpUrl(extra.preview_url || rawUrl, pageUrl) || upgraded,
        filename: extra.filename || inferFilenameFromUrl(upgraded, `${meta.site}_${meta.post_id || 'clip'}`),
        width: Number(extra.width || 0) || 0,
        height: Number(extra.height || 0) || 0,
        alt: String(extra.alt || '').trim().slice(0, 120),
      });
    };

    if (!doc) return { ...meta, images };

    const pushAnchorLinks = (selector, includeAlt) => {
      for (const link of doc.querySelectorAll?.(selector) || []) {
        const img = link.querySelector?.('img');
        pushImage(link.getAttribute?.('href'), {
          preview_url: img?.getAttribute?.('src'),
          width: img?.naturalWidth,
          height: img?.naturalHeight,
          alt: includeAlt ? img?.getAttribute?.('alt') : undefined,
        });
      }
    };

    if (meta.site === 'pixiv') {
      pushAnchorLinks('a[href*="i.pximg.net/img-original/"]', true);
    } else if (meta.site === 'danbooru') {
      const container = doc.querySelector?.('#image-container');
      const dataFileUrl = container?.getAttribute?.('data-file-url');
      if (dataFileUrl) {
        const img = doc.querySelector?.('#image');
        pushImage(safeHttpUrl(dataFileUrl, pageUrl), {
          preview_url: img?.getAttribute?.('src'),
          width: Number(container.getAttribute?.('data-width') || img?.naturalWidth || 0),
          height: Number(container.getAttribute?.('data-height') || img?.naturalHeight || 0),
          alt: img?.getAttribute?.('alt'),
        });
      }
      const origLink = doc.querySelector?.('#image-resize-link, a[href*="/original/"]');
      if (origLink) pushImage(safeHttpUrl(origLink.getAttribute?.('href'), pageUrl));
    } else if (meta.site === 'fanbox') {
      pushAnchorLinks('a[href*="downloads.fanbox.cc/images/"]', false);
    }

    const hostFilter = SITE_IMG_FILTERS[meta.site];
    for (const img of doc.querySelectorAll?.('img') || []) {
      const rawSrc = img.currentSrc || img.getAttribute?.('src') || img.getAttribute?.('data-src') || '';
      const resolved = safeHttpUrl(rawSrc, pageUrl);
      if (!resolved) continue;
      const w = Number(img.naturalWidth || img.width || 0) || 0;
      const h = Number(img.naturalHeight || img.height || 0) || 0;
      if (w > 0 && h > 0 && Math.max(w, h) < 200) continue;
      if (hostFilter && !resolved.includes(hostFilter)) continue;
      pushImage(resolved, {
        preview_url: resolved,
        width: w,
        height: h,
        alt: img.getAttribute?.('alt'),
      });
    }

    return { ...meta, images };
  }

  // Register MV3 runtime message listener when running inside a browser tab
  if (
    typeof chrome !== 'undefined' &&
    chrome.runtime?.onMessage &&
    typeof window !== 'undefined' &&
    typeof document !== 'undefined'
  ) {
    chrome.runtime.onMessage.addListener((message, _sender, sendResponse) => {
      if (message?.type !== 'GALLERY_CLIPPER_SCAN_PAGE') return false;
      try {
        sendResponse({ ok: true, data: sniffPageImages(window.location.href, document) });
      } catch (err) {
        sendResponse({ ok: false, error: err?.message || 'scan failed' });
      }
      return false;
    });
  }

  const exported = {
    safeHttpUrl,
    detectSite,
    upgradeImageUrl,
    inferFilenameFromUrl,
    extractPageMetadata,
    sniffPageImages,
  };

  shared.exportApi(
    globalScope,
    'GalleryClipperContent',
    exported,
    typeof module !== 'undefined' ? module : null,
  );
})(typeof globalThis !== 'undefined' ? globalThis : this);
