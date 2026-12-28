// Lazy-loaded Lightbox Metadata Side Drawer (P0-2).
// Fetches /api/items/{id}/metadata and /api/items/{id}/auto-tags on demand,
// renders AI generation prompts (with one-click copy), EXIF details, safe
// gallery-dl source links, read-only WD14 auto-tags, and content rating override.

import { API, isEndpointUnavailableError } from '../api.js';
import { state, isActionBusy, setActionBusy, createLatestRequest } from '../store.js';
import { $, html, rawHtml, formatSize, copyText, joinUiMeta, isAbortError } from '../utils.js';
import { toast, logUiAction } from '../logging.js';
import { t } from '../i18n.js';
import { dialogCloseButtonHtml } from '../overlays.js';

export const CONTENT_RATINGS = ['general', 'sensitive', 'questionable', 'explicit'];
export const DEFAULT_REVERSE_LOOKUP_LINKS = [
  { provider: 'saucenao', label: 'SauceNAO', url: 'https://saucenao.com/' },
  { provider: 'iqdb', label: 'IQDB', url: 'https://iqdb.org/' },
  { provider: 'ascii2d', label: 'ASCII2D', url: 'https://ascii2d.net/' },
];

const drawerReq = createLatestRequest();
let drawerHost = null;
let drawerEl = null;
let drawerSessionSeq = 0;
let currentItem = null;
let currentMeta = null;
let currentAutoTags = null;
let metaUnavailable = false;
let autoTagsUnavailable = false;
let currentReverseLookup = null;
let reverseLookupLoading = false;
let reverseLookupUnavailable = false;
let reverseLookupError = '';
let appliedReverseSourceKeys = new Set();

export function ratingLabel(rating) {
  const labels = {
    general: t('全年龄'), sensitive: t('轻度敏感'), questionable: t('存疑'), explicit: t('限制级'),
  };
  return labels[String(rating || '').trim().toLowerCase()] || t('未分级');
}

export function sanitizeExternalSourceUrl(raw) {
  const text = String(raw || '').trim();
  if (!text) return '';
  try {
    const parsed = new URL(text);
    return parsed.protocol === 'http:' || parsed.protocol === 'https:' ? parsed.href : '';
  } catch (_) {
    return '';
  }
}

function parseSidecarTags(raw) {
  if (Array.isArray(raw)) return raw.map(v => String(v ?? '').trim()).filter(Boolean);
  if (typeof raw === 'string' && raw.trim()) {
    try {
      const parsed = JSON.parse(raw);
      if (Array.isArray(parsed)) return parsed.map(v => String(v ?? '').trim()).filter(Boolean);
    } catch (_) {
      return raw.split(',').map(v => v.trim()).filter(Boolean);
    }
  }
  return [];
}

function finiteOrNull(value) {
  return value != null && value !== '' && Number.isFinite(Number(value)) ? Number(value) : null;
}

export function normalizeMetadataPayload(raw) {
  const src = raw && typeof raw === 'object'
    ? (raw.metadata && typeof raw.metadata === 'object' ? { ...raw, ...raw.metadata } : raw)
    : {};
  return {
    source_kind: String(src.source_kind || '').trim(),
    prompt: String(src.prompt || '').trim(),
    negative_prompt: String(src.negative_prompt || '').trim(),
    model_name: String(src.model_name || '').trim(),
    seed: src.seed != null ? String(src.seed).trim() : '',
    sampler: String(src.sampler || '').trim(),
    steps: finiteOrNull(src.steps),
    cfg_scale: finiteOrNull(src.cfg_scale),
    software: String(src.software || '').trim(),
    camera_make: String(src.camera_make || src.make || '').trim(),
    camera_model: String(src.camera_model || src.model || '').trim(),
    date_taken: String(src.date_taken || '').trim(),
    source_url: sanitizeExternalSourceUrl(src.source_url || ''),
    post_id: String(src.post_id || '').trim(),
    sidecar_title: String(src.sidecar_title || src.title || '').trim(),
    sidecar_tags: parseSidecarTags(src.sidecar_tags ?? src.sidecar_tags_json),
    workflow_available: Boolean(src.workflow_available || src.workflow_cache_key),
    workflow_cache_key: String(src.workflow_cache_key || '').trim(),
    rating: typeof src.rating === 'string' ? src.rating.trim().toLowerCase() : '',
    extracted_at: String(src.extracted_at || '').trim(),
  };
}

export function normalizeAutoTagsPayload(raw) {
  if (!raw || typeof raw !== 'object') {
    return { tags: [], rating: '', rating_source: '', rating_score: null, manual_override: false };
  }
  const rawList = Array.isArray(raw)
    ? raw
    : (Array.isArray(raw.auto_tags) ? raw.auto_tags : (Array.isArray(raw.tags) ? raw.tags : []));
  const tags = rawList
    .filter(row => row && typeof row === 'object' && String(row.tag || row.name || '').trim())
    .map(row => ({
      tag: String(row.tag || row.name).trim(),
      category: String(row.category || 'general').trim().toLowerCase(),
      confidence: finiteOrNull(row.confidence ?? row.score),
    }))
    .sort((a, b) => (b.confidence ?? 0) - (a.confidence ?? 0));

  const ratingObj = raw.content_rating && typeof raw.content_rating === 'object'
    ? raw.content_rating
    : (raw.rating && typeof raw.rating === 'object' ? raw.rating : null);
  const ratingStr = ratingObj
    ? String(ratingObj.rating || '').trim().toLowerCase()
    : (typeof raw.rating === 'string' ? raw.rating.trim().toLowerCase() : '');
  return {
    tags,
    rating: CONTENT_RATINGS.includes(ratingStr) ? ratingStr : '',
    rating_source: String(ratingObj?.source ?? raw.rating_source ?? '').trim(),
    rating_score: finiteOrNull(ratingObj?.score ?? raw.rating_score),
    manual_override: Boolean(ratingObj?.manual_override ?? raw.manual_override),
  };
}

export function formatMetadataParams(meta) {
  if (!meta || typeof meta !== 'object') return [];
  return [
    [meta.model_name, t('模型'), meta.model_name],
    [meta.seed, t('种子'), meta.seed],
    [meta.sampler, t('采样器'), meta.sampler],
    [meta.steps != null, t('步数'), String(meta.steps)],
    [meta.cfg_scale != null, 'CFG', String(meta.cfg_scale)],
  ].filter(([ok]) => Boolean(ok)).map(([, label, value]) => ({ label, value }));
}

export function normalizeReverseDateHint(raw) {
  const match = /^(\d{4}-\d{2}(?:-\d{2})?)/.exec(String(raw || '').trim());
  return match ? match[1] : '';
}

function normalizeReverseExternalLinks(rawLinks) {
  const list = [];
  const labelMap = { saucenao: 'SauceNAO', iqdb: 'IQDB', ascii2d: 'ASCII2D' };
  const pushEntry = (provider, label, url) => {
    const safeUrl = sanitizeExternalSourceUrl(url);
    if (!safeUrl) return;
    list.push({
      provider: String(provider || '').trim().toLowerCase(),
      label: String(label || provider || safeUrl).trim(),
      url: safeUrl,
    });
  };
  if (Array.isArray(rawLinks)) {
    for (const row of rawLinks) {
      if (row && typeof row === 'object') {
        pushEntry(row.provider || row.id || row.name, row.label || row.name || row.provider, row.url || row.href);
      }
    }
  } else if (rawLinks && typeof rawLinks === 'object') {
    for (const [k, v] of Object.entries(rawLinks)) {
      if (typeof v === 'string') pushEntry(k, labelMap[String(k).toLowerCase()] || k, v);
      else if (v && typeof v === 'object') pushEntry(k, v.label || v.name || k, v.url || v.href);
    }
  }
  return list.length ? list : DEFAULT_REVERSE_LOOKUP_LINKS.slice();
}

export function normalizeReverseLookupPayload(raw) {
  const src = raw && typeof raw === 'object' ? raw : {};
  const rawList = Array.isArray(src.candidates)
    ? src.candidates
    : (Array.isArray(src.results) ? src.results : (Array.isArray(src.matches) ? src.matches : []));
  const candidates = rawList
    .filter(row => row && typeof row === 'object')
    .map(row => {
      const simVal = finiteOrNull(row.similarity ?? row.score);
      return {
        similarity: simVal != null ? Math.max(0, Math.min(100, simVal)) : null,
        title: String(row.title || row.material || '').trim(),
        artist: String(row.artist || row.author || row.member_name || '').trim(),
        source_url: sanitizeExternalSourceUrl(row.source_url || row.url || ''),
        pixiv_id: row.pixiv_id != null ? String(row.pixiv_id).trim() : '',
        danbooru_id: row.danbooru_id != null ? String(row.danbooru_id).trim() : '',
        date_hint: normalizeReverseDateHint(row.date_hint || row.date || row.published_at || ''),
        site: String(row.site || row.index_name || row.provider || '').trim(),
      };
    })
    .sort((a, b) => (b.similarity ?? -1) - (a.similarity ?? -1));

  return {
    provider: String(src.provider || '').trim().toLowerCase(),
    candidates,
    external_links: normalizeReverseExternalLinks(src.external_links ?? src.helper_links ?? src.links),
    notice: String(src.notice || src.message || '').trim(),
  };
}

function candidateApplyKey(candidate) {
  return `${candidate?.source_url || ''}|${candidate?.date_hint || ''}`;
}

export function renderReverseLookupCandidateCardHtml(candidate, index, { readOnly = false, applied = false } = {}) {
  const c = candidate && typeof candidate === 'object' ? candidate : {};
  const safeUrl = sanitizeExternalSourceUrl(c.source_url || '');
  const simText = c.similarity != null ? `${c.similarity.toFixed(1)}%` : '';
  const metaParts = [
    c.artist,
    c.date_hint,
    c.pixiv_id ? `Pixiv #${c.pixiv_id}` : '',
    c.danbooru_id ? `Danbooru #${c.danbooru_id}` : '',
  ].filter(Boolean);
  if (c.site && !metaParts.length) metaParts.push(c.site);
  const metaLine = joinUiMeta(metaParts);
  const canApply = Boolean(safeUrl || c.date_hint);
  const displayIndex = Number(index) + 1;
  const titleText = c.title || c.artist || c.site || t('候选来源 #{index}', { index: displayIndex });
  return String(html`<article class="meta-reverse-card"><div class="meta-reverse-card-head">${simText ? html`<span class="meta-reverse-sim" data-i18n-skip>${simText}</span>` : null}<strong class="meta-reverse-title" data-i18n-skip title="${titleText}">${titleText}</strong></div>${metaLine ? html`<div class="meta-reverse-meta" data-i18n-skip>${metaLine}</div>` : null}${safeUrl ? html`<a class="meta-source-link" href="${safeUrl}" target="_blank" rel="noopener noreferrer" data-i18n-skip>${safeUrl}</a>` : null}${canApply ? html`<div class="meta-reverse-card-actions"><button type="button" class="btn btn-soft-primary btn-sm" data-meta-apply-source="${Number(index)}"${readOnly || applied ? rawHtml(' disabled') : ''}>${applied ? t('已应用来源') : t('应用来源与日期')}</button></div>` : null}</article>`);
}

export async function runItemReverseLookup(itemId, provider = 'saucenao') {
  const id = Number(itemId);
  const prov = ['saucenao', 'iqdb', 'links'].includes(String(provider || '').toLowerCase())
    ? String(provider).toLowerCase()
    : 'saucenao';
  if (!Number.isFinite(id) || id <= 0 || isActionBusy('item-reverse-lookup', id)) return null;
  const seq = drawerSessionSeq;
  setActionBusy('item-reverse-lookup', id, true);
  reverseLookupLoading = true;
  reverseLookupError = '';
  renderDrawerContent({ loading: false });
  try {
    const res = await API.postJson(API.itemReverseLookupUrl(id), { provider: prov }, { timeoutMs: 60000 });
    if (seq !== drawerSessionSeq || Number(currentItem?.id) !== id) return null;
    reverseLookupUnavailable = false;
    currentReverseLookup = normalizeReverseLookupPayload(res);
    logUiAction('item_reverse_lookup', {
      item_id: id,
      provider: prov,
      candidates: currentReverseLookup.candidates.length,
    });
    if (!currentReverseLookup.candidates.length && currentReverseLookup.notice) {
      toast(currentReverseLookup.notice, 'info');
    }
    return currentReverseLookup;
  } catch (e) {
    if (seq !== drawerSessionSeq || Number(currentItem?.id) !== id) return null;
    if (isEndpointUnavailableError(e)) {
      reverseLookupUnavailable = true;
      currentReverseLookup = normalizeReverseLookupPayload({ provider: prov, candidates: [] });
      toast(t('当前后端暂未启用反向搜图溯源接口'), 'info');
      return null;
    }
    reverseLookupError = e?.message || String(e);
    toast(t('反向搜图失败：{detail}', { detail: reverseLookupError }), 'error');
    return null;
  } finally {
    setActionBusy('item-reverse-lookup', id, false);
    if (seq === drawerSessionSeq && Number(currentItem?.id) === id) {
      reverseLookupLoading = false;
      renderDrawerContent({ loading: false });
    }
  }
}

async function runReadWriteMetaAction(busyKey, id, unavailableMsg, errorMsgFn, task) {
  if (state.readOnlyMode) {
    toast(t('只读模式下不可修改'), 'warn');
    return false;
  }
  if (isActionBusy(busyKey, id)) return false;
  setActionBusy(busyKey, id, true);
  try {
    return await task();
  } catch (e) {
    if (isEndpointUnavailableError(e)) {
      toast(unavailableMsg, 'info');
    } else {
      toast(errorMsgFn(e?.message || String(e)), 'error');
    }
    return false;
  } finally {
    setActionBusy(busyKey, id, false);
  }
}

export function applyReverseLookupSource(itemId, candidate) {
  const id = Number(itemId);
  if (!Number.isFinite(id) || id <= 0 || !candidate || typeof candidate !== 'object') {
    return Promise.resolve(false);
  }
  if (state.readOnlyMode) {
    toast(t('只读模式下不可修改'), 'warn');
    return Promise.resolve(false);
  }
  const safeUrl = sanitizeExternalSourceUrl(candidate.source_url || '');
  const manualDate = normalizeReverseDateHint(candidate.date_hint || '');
  if (!safeUrl && !manualDate) {
    toast(t('该候选结果缺少可应用的来源链接或日期'), 'error');
    return Promise.resolve(false);
  }
  return runReadWriteMetaAction(
    'item-apply-source',
    id,
    t('当前后端暂未启用应用来源接口'),
    detail => t('应用来源失败：{detail}', { detail }),
    async () => {
      const payload = {};
      if (safeUrl) payload.source_url = safeUrl;
      if (manualDate) payload.manual_date = manualDate;
      if (candidate.pixiv_id) payload.post_id = String(candidate.pixiv_id);
      else if (candidate.danbooru_id) payload.post_id = String(candidate.danbooru_id);
      if (candidate.site) payload.site = String(candidate.site);
      if (candidate.artist) payload.author_handle = String(candidate.artist);
      await API.postJson(API.itemApplySourceUrl(id), payload);
      appliedReverseSourceKeys.add(candidateApplyKey(candidate));
      if (safeUrl) {
        currentMeta = currentMeta
          ? { ...currentMeta, source_url: safeUrl }
          : normalizeMetadataPayload({ source_url: safeUrl });
      }
      if (manualDate && currentItem && Number(currentItem.id) === id) {
        currentItem.manual_date = manualDate;
        currentItem.display_date = manualDate;
      }
      toast(t('已应用来源信息与日期'), 'success');
      logUiAction('item_apply_source', { item_id: id, has_url: Boolean(safeUrl), has_date: Boolean(manualDate) });
      renderDrawerContent({ loading: false });
      return true;
    },
  );
}

export async function copyMetadataPrompt(text, kind = 'positive') {
  const value = String(text || '').trim();
  if (!value) return false;
  const ok = await copyText(value);
  toast(ok ? (kind === 'negative' ? t('已复制负向提示词') : t('已复制正向提示词')) : t('复制失败'), ok ? 'success' : 'error');
  return ok;
}

export function updateItemContentRating(itemId, rating) {
  const id = Number(itemId);
  const nextRating = String(rating || '').trim().toLowerCase();
  if (!Number.isFinite(id) || id <= 0 || !CONTENT_RATINGS.includes(nextRating)) {
    return Promise.resolve(false);
  }
  return runReadWriteMetaAction(
    'item-rating',
    id,
    t('当前后端暂未启用内容分级设置'),
    detail => t('更新内容分级失败：{detail}', { detail }),
    async () => {
      await API.putJson(API.itemRatingUrl(id), { rating: nextRating });
      currentAutoTags = {
        tags: [],
        rating_score: 1,
        ...currentAutoTags,
        rating: nextRating,
        rating_source: 'manual',
        manual_override: true,
      };
      toast(t('内容分级已更新为「{rating}」', { rating: ratingLabel(nextRating) }), 'success');
      logUiAction('item_rating_update', { item_id: id, rating: nextRating });
      renderDrawerContent({ loading: false });
      return true;
    },
  );
}

function syncToolbarButtonState() {
  const open = Boolean(state.lightboxMetadataOpen);
  const btn = $('#lightboxMetadataBtn');
  if (btn) {
    btn.classList.toggle('active', open);
    btn.setAttribute('aria-pressed', open ? 'true' : 'false');
  }
  $('#lightbox')?.classList.toggle('metadata-drawer-open', open);
}

function ensureDrawerEl() {
  const lightbox = $('#lightbox');
  if (!lightbox || typeof document === 'undefined' || typeof document.createElement !== 'function') return null;
  if (!drawerEl || drawerHost !== lightbox) {
    const aside = document.createElement('aside');
    aside.id = 'lightboxMetadataDrawer';
    aside.className = 'lightbox-meta-drawer';
    aside.hidden = true;
    aside.setAttribute('role', 'complementary');
    aside.setAttribute('aria-label', t('作品详情与元数据'));
    aside.addEventListener('click', e => {
      e.stopPropagation();
      const target = e.target instanceof Element ? e.target : null;
      if (!target) return;
      if (target.closest('[data-meta-close]')) return closeLightboxMetadataDrawer();
      if (target.closest('[data-meta-refresh]')) {
        if (currentItem) openLightboxMetadataDrawer(currentItem, { refresh: true });
        return;
      }
      const copyBtn = target.closest('[data-meta-copy]');
      if (copyBtn && aside.contains(copyBtn)) {
        const kind = copyBtn.dataset.metaCopy;
        copyMetadataPrompt(kind === 'negative' ? currentMeta?.negative_prompt : currentMeta?.prompt, kind);
        return;
      }
      const reverseBtn = target.closest('[data-meta-reverse-lookup]');
      if (reverseBtn && aside.contains(reverseBtn) && currentItem?.id != null) {
        runItemReverseLookup(currentItem.id, reverseBtn.dataset.metaReverseLookup || 'saucenao');
        return;
      }
      const applyBtn = target.closest('[data-meta-apply-source]');
      if (applyBtn && aside.contains(applyBtn) && currentItem?.id != null) {
        const cand = currentReverseLookup?.candidates?.[Number(applyBtn.dataset.metaApplySource)];
        if (cand) applyReverseLookupSource(currentItem.id, cand);
      }
    });
    aside.addEventListener('change', e => {
      e.stopPropagation();
      const sel = e.target instanceof Element ? e.target.closest('[data-meta-rating-select]') : null;
      if (sel && currentItem?.id) updateItemContentRating(currentItem.id, sel.value);
    });
    aside.addEventListener('pointerdown', e => e.stopPropagation());
    aside.addEventListener('wheel', e => e.stopPropagation(), { passive: true });
    lightbox.appendChild(aside);
    drawerEl = aside;
    drawerHost = lightbox;
  }
  return drawerEl;
}

function renderPromptBlock(label, kind, text) {
  return html`<div class="meta-prompt-block"><div class="meta-prompt-head"><span>${label}</span><button type="button" class="btn btn-ghost btn-sm" data-meta-copy="${kind}">${t('复制')}</button></div><pre class="meta-prompt-text" data-i18n-skip>${text}</pre></div>`;
}

function renderKvGrid(rows) {
  return html`<dl class="meta-kv-grid">${rows.map(r => html`<div class="meta-kv"><dt>${r.label}</dt><dd data-i18n-skip>${r.value}</dd></div>`)}</dl>`;
}

function renderMetaSection(title, bodyHtml, { id = '', extraClass = '' } = {}) {
  const cls = extraClass ? `meta-section ${extraClass}` : 'meta-section';
  const idAttr = id ? html` id="${id}"` : '';
  return html`<section class="${cls}"${idAttr}><h4>${title}</h4>${bodyHtml}</section>`;
}

function renderReverseLookupSection(item) {
  const readOnly = Boolean(state.readOnlyMode);
  const lookupBusy = reverseLookupLoading || isActionBusy('item-reverse-lookup', Number(item.id));
  const links = currentReverseLookup?.external_links?.length
    ? currentReverseLookup.external_links
    : DEFAULT_REVERSE_LOOKUP_LINKS;
  const linksHtml = html`<div class="meta-reverse-links"><span class="meta-autotag-hint">${t('免 Key 快捷外链')}</span><div class="meta-chip-list">${links.map(link => html`<a class="meta-chip meta-reverse-ext-link" href="${link.url}" target="_blank" rel="noopener noreferrer" data-i18n-skip>${link.label}</a>`)}</div></div>`;

  let resultsHtml = null;
  if (lookupBusy) {
    resultsHtml = html`<div class="meta-autotag-hint">${t('正在反向搜图溯源')}</div>`;
  } else if (reverseLookupUnavailable) {
    resultsHtml = html`<div class="meta-autotag-hint">${t('当前后端暂未启用反向搜图溯源接口')}</div>`;
  } else if (reverseLookupError) {
    resultsHtml = html`<div class="meta-reverse-error" data-i18n-skip>${reverseLookupError}</div>`;
  } else if (currentReverseLookup) {
    const noticeHtml = currentReverseLookup.notice
      ? html`<div class="meta-autotag-hint" data-i18n-skip>${currentReverseLookup.notice}</div>`
      : null;
    if (currentReverseLookup.candidates.length) {
      resultsHtml = html`${noticeHtml}<div class="meta-reverse-list">${currentReverseLookup.candidates.map((cand, idx) => rawHtml(renderReverseLookupCandidateCardHtml(cand, idx, {
        readOnly,
        applied: appliedReverseSourceKeys.has(candidateApplyKey(cand)),
      })))}</div>`;
    } else {
      resultsHtml = noticeHtml || html`<div class="meta-autotag-hint">${t('未找到高于阈值的相似度候选')}</div>`;
    }
  }

  const actionsHtml = html`<div class="meta-reverse-actions"><button type="button" class="btn btn-soft-primary btn-sm" data-meta-reverse-lookup="saucenao"${lookupBusy ? rawHtml(' disabled') : ''}>${t('SauceNAO 反查')}</button><button type="button" class="btn btn-ghost btn-sm" data-meta-reverse-lookup="iqdb"${lookupBusy ? rawHtml(' disabled') : ''}>${t('IQDB 反查')}</button></div>`;
  return renderMetaSection(t('溯源反查'), html`${actionsHtml}${linksHtml}${resultsHtml}`, {
    id: 'metaReverseLookupSection', extraClass: 'meta-reverse-section',
  });
}

function renderDrawerContent({ loading = false } = {}) {
  const el = ensureDrawerEl();
  if (!el) return;
  const item = currentItem;
  const fileName = item?.file_name || '';
  const dims = item && Number(item.width) > 0 && Number(item.height) > 0 ? `${item.width} \u00d7 ${item.height}` : '';
  const sizeText = item && Number(item.file_size) > 0 ? formatSize(item.file_size) : '';
  const basicLine = joinUiMeta([dims, sizeText].filter(Boolean));

  const headHtml = html`<div class="meta-drawer-head"><div class="meta-drawer-title-wrap"><h3>${t('详情与元数据')}</h3>${fileName ? html`<div class="meta-drawer-file" data-i18n-skip title="${fileName}">${fileName}</div>` : null}${basicLine ? html`<div class="meta-drawer-sub" data-i18n-skip>${basicLine}</div>` : null}</div><div class="meta-drawer-head-actions"><button type="button" class="btn btn-ghost btn-sm" data-meta-refresh title="${t('重新提取元数据')}">${t('刷新')}</button>${rawHtml(dialogCloseButtonHtml('', t('关闭元数据抽屉'), 'data-meta-close'))}</div></div>`;

  if (loading) {
    el.innerHTML = String(html`${headHtml}<div class="meta-drawer-body"><div class="meta-drawer-empty">${t('正在读取作品元数据')}</div></div>`);
    return;
  }

  const meta = currentMeta;
  const auto = currentAutoTags;
  const sections = [];

  if (metaUnavailable && autoTagsUnavailable) {
    sections.push(html`<div class="meta-drawer-empty">${t('当前后端暂未启用元数据解析与自动标注')}</div>`);
  } else {
    const params = formatMetadataParams(meta);
    if (meta && (meta.prompt || meta.negative_prompt || params.length || meta.workflow_available)) {
      const aiParts = [];
      if (meta.source_kind) {
        aiParts.push(html`<div class="meta-source-pill" data-i18n-skip>${meta.source_kind}</div>`);
      }
      if (meta.prompt) aiParts.push(renderPromptBlock(t('正向提示词'), 'positive', meta.prompt));
      if (meta.negative_prompt) aiParts.push(renderPromptBlock(t('负向提示词'), 'negative', meta.negative_prompt));
      if (params.length) aiParts.push(renderKvGrid(params));
      if (meta.workflow_available) {
        aiParts.push(html`<div class="meta-workflow-note">${t('含完整 ComfyUI Workflow（已缓存至外部目录）')}</div>`);
      }
      sections.push(renderMetaSection(t('AI 生成参数'), aiParts));
    }

    const cameraText = [meta?.camera_make, meta?.camera_model].filter(Boolean).join(' ').trim();
    const exifRows = [
      cameraText ? { label: t('相机'), value: cameraText } : null,
      meta?.software ? { label: t('软件'), value: meta.software } : null,
      meta?.date_taken ? { label: t('拍摄日期'), value: meta.date_taken } : null,
    ].filter(Boolean);
    if (exifRows.length) sections.push(renderMetaSection(t('EXIF 信息'), renderKvGrid(exifRows)));

    if (meta && (meta.source_url || meta.sidecar_title || meta.post_id || meta.sidecar_tags.length)) {
      const sidecarParts = [
        meta.sidecar_title ? html`<div class="meta-sidecar-title" data-i18n-skip>${meta.sidecar_title}</div>` : null,
        meta.source_url
          ? html`<a class="meta-source-link" href="${meta.source_url}" target="_blank" rel="noopener noreferrer" data-i18n-skip>${meta.source_url}</a>`
          : null,
        meta.post_id
          ? html`<div class="meta-kv-inline"><span>${t('作品 ID')}</span><code data-i18n-skip>${meta.post_id}</code></div>`
          : null,
        meta.sidecar_tags.length
          ? html`<div class="meta-chip-list">${meta.sidecar_tags.slice(0, 32).map(tag => html`<span class="meta-chip" data-i18n-skip>${tag}</span>`)}</div>`
          : null,
      ];
      sections.push(renderMetaSection(t('来源与侧车'), sidecarParts));
    }

    if (!autoTagsUnavailable) {
      const effectiveRating = auto?.rating || meta?.rating || '';
      const ratingOptionsHtml = html`<option value="">${t('未分级')}</option>${CONTENT_RATINGS.map(r => html`<option value="${r}"${effectiveRating === r ? rawHtml(' selected') : ''}>${ratingLabel(r)}</option>`)}`;
      const ratingNote = auto?.manual_override ? t('人工指定') : (auto?.rating_source || '');
      const ratingHtml = html`<div class="meta-rating-row"><label class="meta-rating-field"><span>${t('内容分级')}</span><select data-meta-rating-select aria-label="${t('内容分级')}"${state.readOnlyMode ? rawHtml(' disabled') : ''}>${ratingOptionsHtml}</select></label>${ratingNote ? html`<span class="meta-rating-source" data-i18n-skip>${ratingNote}</span>` : null}</div>`;
      const autoTags = Array.isArray(auto?.tags) ? auto.tags : [];
      const autoTagsHtml = autoTags.length
        ? html`<div class="meta-autotag-hint">${t('WD14 自动属性标签（只读，不写入人工角色表）')}</div><div class="meta-chip-list">${autoTags.slice(0, 40).map(row => {
          const pct = row.confidence != null ? ` ${Math.round(row.confidence * 100)}%` : '';
          return html`<span class="meta-chip is-autotag is-cat-${row.category}" data-i18n-skip>${row.tag}${pct}</span>`;
        })}</div>`
        : html`<div class="meta-autotag-hint">${t('暂无 WD14 自动标签')}</div>`;
      sections.push(renderMetaSection(t('分级与自动标签'), html`${ratingHtml}${autoTagsHtml}`));
    }

    if (!sections.length) {
      sections.push(html`<div class="meta-drawer-empty">${t('该文件未检测到 AI Prompt、EXIF 或侧车元数据')}</div>`);
    }
  }

  if (item && item.id != null) sections.push(renderReverseLookupSection(item));
  el.innerHTML = String(html`${headHtml}<div class="meta-drawer-body">${sections}</div>`);
}

export function closeLightboxMetadataDrawer() {
  drawerReq.cancel();
  drawerSessionSeq += 1;
  state.lightboxMetadataOpen = false;
  state.lightboxMetadataItemId = null;
  if (drawerEl) drawerEl.hidden = true;
  syncToolbarButtonState();
}

export async function openLightboxMetadataDrawer(item, { refresh = false } = {}) {
  if (!item || item.id == null) return false;
  const el = ensureDrawerEl();
  if (!el) return false;
  const req = drawerReq.next();
  drawerSessionSeq += 1;

  currentItem = item;
  currentMeta = null;
  currentAutoTags = null;
  metaUnavailable = false;
  autoTagsUnavailable = false;
  currentReverseLookup = null;
  reverseLookupLoading = false;
  reverseLookupUnavailable = false;
  reverseLookupError = '';
  appliedReverseSourceKeys = new Set();
  state.lightboxMetadataOpen = true;
  state.lightboxMetadataItemId = Number(item.id);
  el.hidden = false;
  syncToolbarButtonState();
  renderDrawerContent({ loading: true });

  const fetchOpts = req.signal
    ? { signal: req.signal, skipInitializingRetry: true }
    : { skipInitializingRetry: true };

  const applyOutcome = (outcome, onOk, onUnavailable) => {
    if (outcome.status === 'fulfilled') onOk(outcome.value);
    else if (isAbortError(outcome.reason)) return false;
    else if (isEndpointUnavailableError(outcome.reason)) onUnavailable();
    return true;
  };
  try {
    const [metaOutcome, tagsOutcome] = await Promise.allSettled([
      API.get(API.itemMetadataUrl(item.id, { refresh }), fetchOpts),
      API.get(API.itemAutoTagsUrl(item.id), fetchOpts),
    ]);
    if (!req.isCurrent() || !state.lightboxMetadataOpen) return false;
    if (!applyOutcome(
      metaOutcome,
      v => { currentMeta = normalizeMetadataPayload(v); },
      () => { metaUnavailable = true; },
    )) {
      return false;
    }
    if (!applyOutcome(
      tagsOutcome,
      v => { currentAutoTags = normalizeAutoTagsPayload(v); },
      () => { autoTagsUnavailable = true; },
    )) {
      return false;
    }
    renderDrawerContent({ loading: false });
    return true;
  } finally {
    req.release();
  }
}

export function toggleLightboxMetadataDrawer(item) {
  if (state.lightboxMetadataOpen) {
    closeLightboxMetadataDrawer();
    return Promise.resolve(false);
  }
  return openLightboxMetadataDrawer(item);
}

export function syncLightboxMetadataDrawer(item) {
  if (!state.lightboxMetadataOpen) return Promise.resolve(false);
  if (!item || item.id == null) {
    closeLightboxMetadataDrawer();
    return Promise.resolve(false);
  }
  return openLightboxMetadataDrawer(item);
}
