// Lazy-loaded Perceptual Duplicate & Variant Stacks UI (P0-1).
// Serves both the lightbox horizontal variant switcher strip and the
// maintenance "相似与差分管理" panel without entering the cold boot module graph.

import { API, isEndpointUnavailableError } from '../api.js';
import { state, isActionBusy, setActionBusy, createLatestRequest } from '../store.js';
import {
  $, html, rawHtml, formatSize, fileExtensionLabel, joinUiMeta, isAbortError,
} from '../utils.js';
import { toast, logUiAction } from '../logging.js';
import { t } from '../i18n.js';
import { fileVersionParam } from './grid.js';

const LOSSLESS_EXTENSIONS = new Set(['PNG', 'BMP', 'TIF', 'TIFF', 'PSD', 'PSB', 'CLIP', 'KRA']);
const STACK_STRIP_PREVIEW_EDGE = 256;

const stripReq = createLatestRequest();
let stripMembers = [];
let stripCurrentItem = null;
let stripOnSelectMember = null;
let stripHost = null;
let stripEl = null;

export function stackKindLabel(kind) {
  const k = String(kind || '').trim().toLowerCase();
  if (k === 'quality_dup') return t('画质重复');
  if (k === 'variant_diff') return t('差分变体');
  return t('相似组');
}

export function scoreQualityCandidate(item) {
  if (!item || typeof item !== 'object') return -1;
  const w = Number(item.width || 0);
  const h = Number(item.height || 0);
  const pixels = w > 0 && h > 0 ? w * h : 0;
  const ext = fileExtensionLabel(item.file_name || item.file_path || '', '').toUpperCase();
  const lossless = LOSSLESS_EXTENSIONS.has(ext) ? 1 : 0;
  const size = Math.max(0, Number(item.file_size || 0));
  return pixels * 10 + (lossless ? 500000 : 0) + Math.min(size, 500000000) / 10000;
}

export function normalizeStackMember(raw) {
  if (!raw || typeof raw !== 'object') return null;
  const id = Number(raw.item_id ?? raw.id);
  if (!Number.isFinite(id) || id <= 0) return null;
  const filePath = String(raw.file_path || raw.path || '');
  const fileName = String(raw.file_name || (filePath ? filePath.split(/[\\/]/).pop() : '') || `#${id}`);
  return {
    ...raw,
    id,
    item_id: id,
    file_path: filePath,
    file_name: fileName,
    media_type: raw.media_type || 'image',
    width: Number(raw.width || 0),
    height: Number(raw.height || 0),
    file_size: Number(raw.file_size || 0),
    distance: raw.distance != null ? Number(raw.distance) : null,
  };
}

export function pickRecommendedKeepId(stack) {
  if (!stack || typeof stack !== 'object') return null;
  const explicit = Number(stack.recommended_keep_id || 0);
  const members = Array.isArray(stack.members) ? stack.members : [];
  if (explicit > 0 && (members.length === 0 || members.some(m => Number(m.id) === explicit))) {
    return explicit;
  }
  if (!members.length) return Number(stack.cover_item_id || 0) || null;
  let best = members[0];
  let bestScore = scoreQualityCandidate(best);
  for (let i = 1; i < members.length; i += 1) {
    const score = scoreQualityCandidate(members[i]);
    if (score > bestScore) {
      best = members[i];
      bestScore = score;
    }
  }
  return Number(best?.id || 0) || null;
}

export function normalizeStackRecord(raw) {
  if (!raw || typeof raw !== 'object') return null;
  const id = Number(raw.id ?? raw.stack_id);
  if (!Number.isFinite(id) || id <= 0) return null;
  const rawMembers = Array.isArray(raw.members)
    ? raw.members
    : (Array.isArray(raw.items) ? raw.items : []);
  const members = rawMembers.map(normalizeStackMember).filter(Boolean);
  const normalized = {
    id,
    artist_id: raw.artist_id != null ? Number(raw.artist_id) : null,
    artist_name: String(raw.artist_name || ''),
    kind: String(raw.kind || 'variant_diff'),
    label: String(raw.label || ''),
    cover_item_id: raw.cover_item_id != null ? Number(raw.cover_item_id) : (members[0]?.id || null),
    member_count: Number(raw.member_count ?? raw.count ?? members.length) || members.length,
    recommended_keep_id: raw.recommended_keep_id != null ? Number(raw.recommended_keep_id) : null,
    members,
    created_at: raw.created_at || '',
    updated_at: raw.updated_at || '',
  };
  normalized.recommended_keep_id = pickRecommendedKeepId(normalized);
  return normalized;
}

function previewSrcForMember(item) {
  return item?.file_path
    ? API.previewUrl(item.file_path, fileVersionParam(item), STACK_STRIP_PREVIEW_EDGE)
    : '';
}

async function openMembersInCompare(members) {
  const valid = (Array.isArray(members) ? members : []).filter(m => m && m.file_path).slice(0, 4);
  if (valid.length < 2) {
    toast(t('至少需要 2 张变体才能打开对比'), 'info');
    return false;
  }
  try {
    const mod = await import('./compare.js');
    if (typeof mod?.openCompareModal === 'function') {
      mod.openCompareModal(valid);
      return true;
    }
  } catch (_) {
    toast(t('打开对比视图失败'), 'error');
  }
  return false;
}

function ensureLightboxStackStripEl() {
  const lightbox = $('#lightbox');
  if (!lightbox || typeof document === 'undefined' || typeof document.createElement !== 'function') return null;
  if (!stripEl || stripHost !== lightbox) {
    const el = document.createElement('div');
    el.id = 'lightboxStackStrip';
    el.className = 'lightbox-stack-strip';
    el.hidden = true;
    el.setAttribute('role', 'region');
    el.setAttribute('aria-label', t('相似与差分变体'));
    el.addEventListener('click', e => {
      e.stopPropagation();
      const target = e.target instanceof Element ? e.target : null;
      if (!target) return;
      if (target.closest('[data-stack-strip-close]')) return hideLightboxStackStrip();
      if (target.closest('[data-stack-strip-compare]')) return openMembersInCompare(stripMembers);
      const memberBtn = target.closest('[data-stack-member-id]');
      if (!memberBtn || !el.contains(memberBtn)) return;
      const targetId = Number(memberBtn.dataset.stackMemberId);
      const member = stripMembers.find(m => Number(m.id) === targetId);
      if (!member) return;
      const handled = typeof stripOnSelectMember === 'function'
        ? Boolean(stripOnSelectMember(targetId, member))
        : false;
      if (!handled && stripCurrentItem && Number(stripCurrentItem.id) !== targetId) {
        openMembersInCompare([stripCurrentItem, member]);
      }
    });
    el.addEventListener('pointerdown', e => e.stopPropagation());
    const caption = $('#lightboxCaption');
    if (caption && typeof lightbox.insertBefore === 'function' && caption.parentNode === lightbox) {
      lightbox.insertBefore(el, caption);
    } else {
      lightbox.appendChild(el);
    }
    stripEl = el;
    stripHost = lightbox;
  }
  return stripEl;
}

function stripHeaderHtml(titleText, extraActions = null) {
  const closeBtn = html`<button type="button" class="btn btn-ghost btn-sm" data-stack-strip-close>${t('收起')}</button>`;
  return html`<div class="stack-strip-head"><span class="stack-strip-title">${titleText}</span>${extraActions ? html`<div class="stack-strip-actions">${extraActions}${closeBtn}</div>` : closeBtn}</div>`;
}

function renderLightboxStackStrip({ kind = 'variant_diff', recommendedKeepId = null, loading = false, emptyText = '' } = {}) {
  const el = ensureLightboxStackStripEl();
  if (!el) return;
  if (loading) {
    el.hidden = false;
    el.innerHTML = String(stripHeaderHtml(t('正在读取相似与差分变体')));
    return;
  }
  if (!stripMembers.length) {
    el.hidden = !emptyText;
    el.innerHTML = emptyText ? String(stripHeaderHtml(emptyText)) : '';
    return;
  }
  const activeId = Number(stripCurrentItem?.id || 0);
  const titleText = joinUiMeta([stackKindLabel(kind), t('{count} 张', { count: stripMembers.length })]);
  const thumbsHtml = stripMembers.map(member => {
    const isActive = Number(member.id) === activeId;
    const isKeep = recommendedKeepId != null && Number(member.id) === Number(recommendedKeepId);
    const ext = fileExtensionLabel(member.file_name || member.file_path, 'IMG');
    const res = member.width > 0 && member.height > 0 ? `${member.width}x${member.height}` : ext;
    const src = previewSrcForMember(member);
    return html`<button type="button" class="stack-strip-thumb${isActive ? ' active' : ''}" data-stack-member-id="${member.id}" aria-pressed="${isActive ? 'true' : 'false'}" title="${member.file_name}">${src ? html`<img src="${src}" alt="" loading="lazy" decoding="async" draggable="false">` : html`<span class="stack-strip-ext" data-i18n-skip>${ext}</span>`}<span class="stack-strip-meta" data-i18n-skip>${res}</span>${isKeep ? html`<span class="stack-keep-pill">${t('优选')}</span>` : null}</button>`;
  });

  const compareBtn = html`<button type="button" class="btn btn-ops btn-sm" data-stack-strip-compare${stripMembers.length < 2 ? rawHtml(' disabled') : ''}>${t('并排对比')}</button>`;
  el.hidden = false;
  el.innerHTML = String(html`${stripHeaderHtml(titleText, compareBtn)}<div class="stack-strip-track" role="list">${thumbsHtml}</div>`);
}

export function hideLightboxStackStrip() {
  stripReq.cancel();
  stripMembers = [];
  stripCurrentItem = null;
  state.lightboxStackId = null;
  if (stripEl) {
    stripEl.hidden = true;
    stripEl.innerHTML = '';
  }
}

export async function syncLightboxStackStrip(item, { forceSimilar = false, onSelectMember = null } = {}) {
  stripOnSelectMember = typeof onSelectMember === 'function' ? onSelectMember : stripOnSelectMember;
  const hasStack = Number(item?.stack_count || 0) > 1 || Number(item?.stack_id || 0) > 0;
  if (!item || item.id == null || (!forceSimilar && !hasStack)) {
    hideLightboxStackStrip();
    return false;
  }
  const req = stripReq.next();
  stripCurrentItem = item;
  const stackId = Number(item.stack_id || 0) || null;
  state.lightboxStackId = stackId;
  renderLightboxStackStrip({ loading: true });

  try {
    let members = [];
    let kind = item.stack_kind || 'variant_diff';
    let recommendedKeepId = null;
    const fetchOpts = req.signal
      ? { signal: req.signal, skipInitializingRetry: true }
      : { skipInitializingRetry: true };

    if (stackId && !forceSimilar) {
      const data = await API.get(API.stackUrl(stackId), fetchOpts);
      if (!req.isCurrent()) return false;
      const norm = normalizeStackRecord(data?.stack || data);
      if (norm) {
        members = norm.members;
        kind = norm.kind;
        recommendedKeepId = norm.recommended_keep_id;
      }
    } else {
      const params = new URLSearchParams({ max_distance: '14', limit: '24' });
      const data = await API.get(API.itemSimilarUrl(item.id, params), fetchOpts);
      if (!req.isCurrent()) return false;
      const rawList = Array.isArray(data?.items)
        ? data.items
        : (Array.isArray(data?.similar) ? data.similar : []);
      const seen = new Set();
      for (const row of [item, ...rawList]) {
        const m = normalizeStackMember(row);
        if (!m || seen.has(m.id)) continue;
        seen.add(m.id);
        members.push(m);
      }
      kind = 'variant_diff';
      recommendedKeepId = pickRecommendedKeepId({ members });
    }

    if (!req.isCurrent()) return false;
    stripMembers = members;
    if (members.length < 2) {
      if (forceSimilar) renderLightboxStackStrip({ emptyText: t('未找到视觉相似或差分变体') });
      else hideLightboxStackStrip();
      return false;
    }
    renderLightboxStackStrip({ kind, recommendedKeepId });
    return true;
  } catch (e) {
    if (isAbortError(e) || !req.isCurrent()) return false;
    if (forceSimilar) {
      toast(
        isEndpointUnavailableError(e)
          ? t('当前后端暂未启用相似查重与差分堆栈')
          : t('加载相似变体失败'),
        isEndpointUnavailableError(e) ? 'info' : 'error',
      );
    }
    hideLightboxStackStrip();
    return false;
  } finally {
    req.release();
  }
}

// ---- Maintenance "相似与差分管理" panel ----

function renderPhashStatusSummary() {
  const el = $('#stacksPhashSummary');
  if (!el) return;
  if (state.stacksUnavailable) {
    el.textContent = t('当前后端暂未启用感知哈希与差分堆栈功能');
    return;
  }
  const s = state.phashStatus;
  if (!s) {
    el.textContent = t('点击刷新或自动发现以检查相似与差分作品');
    return;
  }
  const hashed = Number(s.hashed_count ?? s.indexed_count ?? s.completed ?? 0);
  const total = Number(s.total_images ?? s.total_count ?? s.total ?? 0);
  const pending = Number(s.pending_count ?? Math.max(0, total - hashed));
  const stackTotal = Array.isArray(state.stacksList) ? state.stacksList.length : 0;
  el.textContent = joinUiMeta([
    t('感知哈希已索引 {hashed} / {total}', { hashed, total }),
    pending > 0 ? t('待回填 {count} 张', { count: pending }) : t('索引已完整'),
    t('已加载 {count} 组堆栈', { count: stackTotal }),
  ]);
}

export function renderStacksPanel() {
  renderPhashStatusSummary();
  const listEl = $('#stacksManageList');
  if (!listEl) return;
  if (state.stacksUnavailable) {
    listEl.innerHTML = String(html`<div class="move-empty small">${t('当前后端暂未启用相似查重与差分堆栈')}</div>`);
    return;
  }
  if (state.stacksLoading) {
    listEl.innerHTML = String(html`<div class="move-empty small">${t('正在读取相似与差分分组')}</div>`);
    return;
  }
  const stacks = Array.isArray(state.stacksList) ? state.stacksList : [];
  if (!stacks.length) {
    listEl.innerHTML = String(html`<div class="move-empty small">${t('暂无相似或差分堆栈分组')}</div>`);
    return;
  }
  const readOnly = Boolean(state.readOnlyMode);
  listEl.innerHTML = String(html`${stacks.map(stack => {
    const keepId = pickRecommendedKeepId(stack);
    const members = Array.isArray(stack.members) ? stack.members : [];
    const shownMembers = members.slice(0, 6);
    const moreCount = Math.max(0, members.length - shownMembers.length);
    const titleBits = [
      t('{count} 项', { count: stack.member_count || members.length }),
      stack.artist_name || '',
      stack.label || '',
    ].filter(Boolean);

    const membersHtml = shownMembers.map(member => {
      const isKeep = keepId != null && Number(member.id) === Number(keepId);
      const ext = fileExtensionLabel(member.file_name || member.file_path, 'IMG');
      const dims = member.width > 0 && member.height > 0 ? `${member.width}x${member.height}` : '';
      const size = member.file_size > 0 ? formatSize(member.file_size) : '';
      const spec = joinUiMeta([dims, size, ext].filter(Boolean));
      const src = previewSrcForMember(member);
      return html`<div class="stack-member-card${isKeep ? ' is-recommended' : ''}"><div class="stack-member-thumb">${src ? html`<img src="${src}" alt="" loading="lazy" decoding="async">` : html`<span data-i18n-skip>${ext}</span>`}${isKeep ? html`<span class="stack-keep-pill">${t('推荐保留')}</span>` : null}</div><div class="stack-member-name" data-i18n-skip title="${member.file_name}">${member.file_name}</div><div class="stack-member-spec" data-i18n-skip>${spec || ext}</div></div>`;
    });

    const canResolve = Boolean(keepId && members.length >= 2 && !readOnly);
    return html`<article class="maintenance-card stack-group-card" data-stack-card-id="${stack.id}"><div class="stack-group-head"><div class="stack-group-title"><span class="stack-kind-badge is-${stack.kind === 'quality_dup' ? 'dup' : 'diff'}">${stackKindLabel(stack.kind)}</span><span class="stack-group-meta" data-i18n-skip>${joinUiMeta(titleBits)}</span></div><div class="stack-group-actions"><button class="btn btn-ghost btn-sm" type="button" data-stack-compare="${stack.id}"${members.length < 2 ? rawHtml(' disabled') : ''}>${t('并排对比')}</button><button class="btn btn-ops btn-sm" type="button" data-stack-resolve="${stack.id}" data-keep-id="${keepId || ''}"${canResolve ? '' : rawHtml(' disabled')}>${t('保留最优并回收低质版')}</button><button class="btn btn-ghost btn-sm" type="button" data-stack-ungroup="${stack.id}"${readOnly ? rawHtml(' disabled') : ''}>${t('仅解组')}</button></div></div><div class="stack-member-row">${membersHtml}${moreCount > 0 ? html`<div class="stack-member-more">+${moreCount}</div>` : null}</div></article>`;
  })}`);
}

export async function loadStacksPanel(options = {}) {
  const render = options.render !== false;
  const fetchOptions = options.signal
    ? { signal: options.signal, skipInitializingRetry: true }
    : { skipInitializingRetry: true };
  state.stacksLoading = true;
  if (render) renderStacksPanel();

  const stackParams = new URLSearchParams({ limit: '60' });
  if (state.currentArtist?.id) stackParams.set('artist_id', String(state.currentArtist.id));

  try {
    const [phashRes, stacksRes] = await Promise.all([
      API.get(API.phashStatusUrl(), fetchOptions),
      API.get(API.stacksUrl(stackParams), fetchOptions),
    ]);
    state.stacksUnavailable = false;
    state.phashStatus = phashRes || null;
    const rawStacks = Array.isArray(stacksRes?.stacks)
      ? stacksRes.stacks
      : (Array.isArray(stacksRes) ? stacksRes : []);
    state.stacksList = rawStacks.map(normalizeStackRecord).filter(Boolean);
    state.stacksLoading = false;
    if (render) renderStacksPanel();
    return { phashStatus: state.phashStatus, stacks: state.stacksList };
  } catch (e) {
    state.stacksLoading = false;
    if (isAbortError(e)) throw e;
    if (isEndpointUnavailableError(e)) {
      state.stacksUnavailable = true;
      state.phashStatus = null;
      state.stacksList = [];
      if (render) renderStacksPanel();
      return { unavailable: true };
    }
    if (render) renderStacksPanel();
    if (!options.quiet) {
      toast(t('读取相似与差分分组失败：{detail}', { detail: e?.message || String(e) }), 'error');
    }
    return { error: e };
  }
}

async function runStackMutation({ busyKey, busyId = '', btnSel = '', markUnavailable = false, onError, task }) {
  if (state.readOnlyMode) {
    toast(t('只读模式下不可修改'), 'warn');
    return null;
  }
  if (isActionBusy(busyKey, busyId)) return null;
  setActionBusy(busyKey, busyId, true);
  const btn = btnSel ? $(btnSel) : null;
  if (btn) btn.disabled = true;
  try {
    return await task();
  } catch (e) {
    if (isEndpointUnavailableError(e)) {
      if (markUnavailable) {
        state.stacksUnavailable = true;
        renderStacksPanel();
      }
      toast(t('当前后端暂未启用相似查重与差分堆栈'), 'info');
      return null;
    }
    toast(onError(e?.message || String(e)), 'error');
    return null;
  } finally {
    setActionBusy(busyKey, busyId, false);
    if (btn) btn.disabled = false;
  }
}

export function triggerPhashBackfill(limit = 500) {
  return runStackMutation({
    busyKey: 'phash-backfill', btnSel: '#phashBackfillBtn', markUnavailable: true,
    onError: detail => t('感知哈希回填失败：{detail}', { detail }),
    async task() {
      const res = await API.postJson(API.phashBackfillUrl(), { limit });
      const processed = Number(res?.processed ?? res?.hashed ?? res?.updated ?? 0);
      toast(t('感知哈希回填完成，已处理 {count} 项', { count: processed }), 'success');
      logUiAction('phash_backfill', { processed });
      await loadStacksPanel({ quiet: true });
      return res;
    },
  });
}

export function triggerStacksAutoGroup(artistId = null) {
  const targetArtistId = artistId ?? (state.currentArtist?.id ? Number(state.currentArtist.id) : null);
  return runStackMutation({
    busyKey: 'stacks-auto-group', btnSel: '#stacksAutoGroupBtn', markUnavailable: true,
    onError: detail => t('自动发现相似分组失败：{detail}', { detail }),
    async task() {
      const res = await API.postJson(API.stacksAutoGroupUrl(), targetArtistId ? { artist_id: targetArtistId } : {});
      const created = Number(res?.created_stacks ?? res?.created ?? res?.stacks_created ?? 0);
      toast(
        created > 0 ? t('已自动发现 {count} 组相似与差分堆栈', { count: created }) : t('未发现新的相似或差分分组'),
        created > 0 ? 'success' : 'info',
      );
      logUiAction('stacks_auto_group', { artist_id: targetArtistId, created });
      await loadStacksPanel({ quiet: true });
      return res;
    },
  });
}

export async function resolveQualityStack(stackId, keepItemId, { skipConfirm = false } = {}) {
  const sid = Number(stackId);
  const kid = Number(keepItemId);
  if (!Number.isFinite(sid) || sid <= 0 || !Number.isFinite(kid) || kid <= 0) return null;
  if (state.readOnlyMode) {
    toast(t('只读模式下不可修改'), 'warn');
    return null;
  }
  if (!skipConfirm && typeof window !== 'undefined' && typeof window.confirm === 'function') {
    const ok = window.confirm(
      t('将保留推荐的高画质版本（自动合并标签与收藏），并将其余低画质版本移入回收站，是否继续？'),
    );
    if (!ok) return null;
  }
  return runStackMutation({
    busyKey: 'stack-resolve', busyId: sid,
    onError: detail => t('保留最优版本失败：{detail}', { detail }),
    async task() {
      const res = await API.postJson(API.stackResolveQualityUrl(sid), { keep_item_id: kid });
      const recycled = Number(res?.recycled_count ?? res?.removed_count ?? res?.moved_to_recycle ?? 1);
      state.stacksList = (state.stacksList || []).filter(s => Number(s.id) !== sid);
      renderStacksPanel();
      toast(t('已保留最优版本并将 {count} 项移入回收站', { count: recycled }), 'success');
      logUiAction('stack_resolve_quality', { stack_id: sid, keep_item_id: kid, recycled });
      return res;
    },
  });
}

export function ungroupStack(stackId) {
  const sid = Number(stackId);
  if (!Number.isFinite(sid) || sid <= 0) return Promise.resolve(null);
  return runStackMutation({
    busyKey: 'stack-ungroup', busyId: sid,
    onError: detail => t('解组失败：{detail}', { detail }),
    async task() {
      const res = await API.del(API.stackUrl(sid));
      state.stacksList = (state.stacksList || []).filter(s => Number(s.id) !== sid);
      renderStacksPanel();
      toast(t('已解组，未删除任何文件'), 'success');
      logUiAction('stack_ungroup', { stack_id: sid });
      return res;
    },
  });
}

export function compareStackById(stackId) {
  const sid = Number(stackId);
  const stack = (state.stacksList || []).find(s => Number(s.id) === sid);
  if (!stack || !Array.isArray(stack.members) || stack.members.length < 2) {
    toast(t('至少需要 2 张变体才能打开对比'), 'info');
    return Promise.resolve(false);
  }
  return openMembersInCompare(stack.members);
}
