/* Gallery Web Clipper — Popup Controller
 * Displays live "已在库中" status, matched artist routing, batch image selection,
 * and one-click upload to Gallery /api/ingest/upload.
 */

'use strict';

(function initGalleryClipperPopup(globalScope) {
  const shared =
    typeof require === 'function'
      ? require('./shared.js')
      : globalScope.GalleryClipperShared;
  const parseTags = shared.parseTagList;

  function formatStatusSummary(checkResult) {
    if (!checkResult) return { cls: 'status-banner', text: '准备就绪' };
    if (!checkResult.ok) {
      if (checkResult.status === 0 || checkResult.status === 401) {
        const fallback = '请前往设置页填写 Gallery 地址与 Clipper Token';
        return {
          cls: 'status-banner warn',
          text: `未配置或 Token 无效：${checkResult.error || fallback}`,
        };
      }
      return {
        cls: 'status-banner error',
        text: `检查失败：${checkResult.error || '无法连接 Gallery'}`,
      };
    }
    if (checkResult.already_in_db) {
      const artist = checkResult.matches?.[0]?.artist_name || checkResult.matched_artist?.name || '';
      const detail = artist ? `（画师：${artist}，命中 ${checkResult.matches.length} 项）` : '';
      return { cls: 'status-banner in-db', text: `已在库中 ${detail}`.trim() };
    }
    if (checkResult.matched_artist?.name) {
      return {
        cls: 'status-banner',
        text: `未入库 · 已自动匹配画师：${checkResult.matched_artist.name}`,
      };
    }
    return { cls: 'status-banner', text: '未入库 · 将归档到默认收件箱 (_Inbox)' };
  }

  function summarizeBatchResults(results) {
    let created = 0;
    let duplicated = 0;
    let failed = 0;
    for (const r of results) {
      if (!r || !r.ok) failed += 1;
      else if (r.duplicate) duplicated += 1;
      else created += 1;
    }
    return { created, duplicated, failed };
  }

  function createEl(doc, tag, className, text) {
    const node = doc.createElement(tag);
    if (className) node.className = className;
    if (text != null) node.textContent = text;
    return node;
  }

  function renderImageList(container, images, selectedSet, onSelectionChange) {
    if (!container) return;
    const doc = container.ownerDocument;
    container.textContent = '';
    if (!images.length) {
      container.appendChild(createEl(doc, 'div', 'image-dims', '当前页面未嗅探到可入库的高清图片。'));
      return;
    }
    for (const img of images) {
      const row = createEl(doc, 'label', 'image-row');
      const cb = createEl(doc, 'input');
      cb.type = 'checkbox';
      cb.checked = selectedSet.has(img.url);
      cb.addEventListener('change', () => {
        if (cb.checked) selectedSet.add(img.url);
        else selectedSet.delete(img.url);
        onSelectionChange();
      });

      const thumb = createEl(doc, 'img', 'image-thumb');
      thumb.src = img.preview_url || img.url;
      thumb.alt = img.filename || '';

      const meta = createEl(doc, 'div', 'image-meta');
      const dims = img.width > 0 && img.height > 0 ? `${img.width} × ${img.height}` : '原始分辨率';
      meta.appendChild(createEl(doc, 'div', 'image-name', img.filename || img.url));
      meta.appendChild(createEl(doc, 'div', 'image-dims', dims));

      row.append(cb, thumb, meta);
      container.appendChild(row);
    }
  }

  async function initPopupDom() {
    const byId = (id) => document.getElementById(id);
    const statusBanner = byId('statusBanner');
    const artistInput = byId('artistInput');
    const dateInput = byId('dateInput');
    const tagsInput = byId('tagsInput');
    const imageCountLabel = byId('imageCountLabel');
    const imageList = byId('imageList');
    const clipBtn = byId('clipSelectedBtn');
    const resultLog = byId('resultLog');

    byId('openOptionsBtn')?.addEventListener('click', () => chrome.runtime.openOptionsPage());

    const [activeTab] = await chrome.tabs.query({ active: true, currentWindow: true });
    if (!activeTab?.id) {
      statusBanner.className = 'status-banner error';
      statusBanner.textContent = '无法读取当前标签页';
      return;
    }

    let scanData = {
      site: '',
      page_url: activeTab.url || '',
      post_id: '',
      author_url: '',
      author_handle: '',
      suggested_tags: [],
      images: [],
    };
    try {
      const scanResp = await chrome.tabs.sendMessage(activeTab.id, {
        type: 'GALLERY_CLIPPER_SCAN_PAGE',
      });
      if (scanResp?.ok && scanResp.data) scanData = scanResp.data;
    } catch {
      // Page may not have content script injected; keep page_url for URL check
    }

    if (scanData.suggested_tags?.length && !tagsInput.value) {
      tagsInput.value = scanData.suggested_tags.slice(0, 8).join(', ');
    }

    const checkResp = await chrome.runtime.sendMessage({
      type: 'CLIPPER_CHECK_URL',
      tabId: activeTab.id,
      payload: {
        url: scanData.page_url || activeTab.url || '',
        author_url: scanData.author_url || undefined,
      },
    });
    const statusInfo = formatStatusSummary(checkResp);
    statusBanner.className = statusInfo.cls;
    statusBanner.textContent = statusInfo.text;
    if (checkResp?.matched_artist?.name && !artistInput.value) {
      artistInput.placeholder = `自动匹配：${checkResp.matched_artist.name}`;
    }

    const images = scanData.images || [];
    const selected = new Set(images.map((i) => i.url));
    const syncButton = () => {
      imageCountLabel.textContent = `检测到 ${images.length} 张图片（已选 ${selected.size}）`;
      clipBtn.disabled = selected.size === 0;
    };
    const redraw = () => {
      renderImageList(imageList, images, selected, syncButton);
      syncButton();
    };
    redraw();

    byId('selectAllBtn')?.addEventListener('click', () => {
      for (const img of images) selected.add(img.url);
      redraw();
    });
    byId('clearAllBtn')?.addEventListener('click', () => {
      selected.clear();
      redraw();
    });

    clipBtn?.addEventListener('click', async () => {
      const chosen = images.filter((img) => selected.has(img.url));
      if (!chosen.length) return;
      clipBtn.disabled = true;
      resultLog.textContent = `正在入库 0 / ${chosen.length}…`;
      const results = [];
      const customArtist = artistInput.value.trim();
      const customDate = dateInput.value.trim();
      const tags = parseTags(tagsInput.value);

      for (let i = 0; i < chosen.length; i += 1) {
        const img = chosen[i];
        resultLog.textContent = `正在入库 ${i + 1} / ${chosen.length}：${img.filename}`;
        results.push(
          await chrome.runtime.sendMessage({
            type: 'CLIPPER_UPLOAD_IMAGE',
            tabId: activeTab.id,
            payload: {
              image_url: img.url,
              filename: img.filename,
              source_url: scanData.page_url || activeTab.url || img.url,
              author_url: scanData.author_url || undefined,
              author_handle: scanData.author_handle || undefined,
              post_id: scanData.post_id || undefined,
              site: scanData.site || undefined,
              artist_name: customArtist || undefined,
              tags,
              date: customDate || undefined,
            },
          }),
        );
      }

      const summary = summarizeBatchResults(results);
      resultLog.textContent =
        `完成：新增 ${summary.created}，已存在去重 ${summary.duplicated}，失败 ${summary.failed}`;
      if (summary.created > 0 || summary.duplicated > 0) {
        statusBanner.className = 'status-banner in-db';
        statusBanner.textContent = '已在库中';
      }
      clipBtn.disabled = false;
    });
  }

  if (typeof document !== 'undefined' && typeof chrome !== 'undefined' && chrome.tabs) {
    document.addEventListener('DOMContentLoaded', () => {
      initPopupDom().catch(() => {});
    });
  }

  const exported = {
    parseTags,
    formatStatusSummary,
    summarizeBatchResults,
    renderImageList,
  };

  shared.exportApi(
    globalScope,
    'GalleryClipperPopup',
    exported,
    typeof module !== 'undefined' ? module : null,
  );
})(typeof globalThis !== 'undefined' ? globalThis : this);
