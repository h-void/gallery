// Lazy-loaded Virtual Pools, Tag Taxonomy (Aliases/IP Implications),
// Advanced Filter Modal (NOT/OR/Resolution/Aspect/Stars/Seeded Random) & Stars Helper (P1-1).

import { API, isEndpointUnavailableError, normalizeStars } from '../api.js';
import { state, isActionBusy, setActionBusy, createLatestRequest } from '../store.js';
import { escHtml, buttonIcon, joinUiMeta, isAbortError } from '../utils.js';
import { toast, logUiAction } from '../logging.js';
import { t } from '../i18n.js';
import {
  createDialogShell, openModalDialog, closeModalDialog, dialogFrameHtml,
} from '../overlays.js';
import {
  generateRandomSeed as generateRouterRandomSeed,
  normalizeAdvancedFilters as normalizeRouterAdvancedFilters,
} from '../router.js';
import { ensureMaintenanceStyles } from './maintenance/lazy.js';

export const ADVANCED_ASPECTS = ['', 'landscape', 'portrait', 'square'];
export const TAG_NAMESPACES = ['character', 'series', 'general', 'artist'];

const poolsReq = createLatestRequest();
const taxonomyReq = createLatestRequest();

let poolsDialogEl = null;
let poolsState = null;
let taxonomyDialogEl = null;
let taxonomyState = null;
let filterDialogEl = null;
let filterDraft = null;
let filterOnApply = null;

// ---- Pure helpers (exported for unit tests) ----

export function clampStars(value) {
  return normalizeStars(value);
}

export function generateRandomSeed() {
  return Math.max(1, Number(generateRouterRandomSeed()) || 1);
}

export function parseTagListInput(raw) {
  const parts = Array.isArray(raw) ? raw : String(raw || '').split(/[,，;\n]+/);
  const seen = new Set();
  const out = [];
  for (const entry of parts) {
    const clean = String(entry ?? '').trim();
    if (!clean || seen.has(clean)) continue;
    seen.add(clean);
    out.push(clean);
  }
  return out;
}

export function normalizePoolRecord(raw) {
  if (!raw || typeof raw !== 'object') return null;
  const src = raw.pool && typeof raw.pool === 'object' ? { ...raw.pool, ...raw } : raw;
  const id = Number(src.id ?? src.pool_id);
  if (!Number.isFinite(id) || id <= 0) return null;
  const rawItems = Array.isArray(src.items) ? src.items : [];
  const items = rawItems
    .filter(item => item && typeof item === 'object')
    .map((item, idx) => {
      const itemId = Number(item.item_id ?? item.id);
      const filePath = String(item.file_path || item.path || '');
      return {
        ...item,
        id: itemId,
        item_id: itemId,
        position: Number.isFinite(Number(item.position)) ? Number(item.position) : idx,
        file_path: filePath,
        file_name: String(item.file_name || (filePath ? filePath.split(/[\\/]/).pop() : '') || `#${itemId}`),
        artist_name: String(item.artist_name || ''),
      };
    })
    .filter(item => Number.isFinite(item.item_id) && item.item_id > 0);
  const coverId = src.cover_item_id != null && Number(src.cover_item_id) > 0
    ? Number(src.cover_item_id)
    : null;
  const countNum = Number(src.item_count ?? src.count);
  return {
    id,
    name: String(src.name || `#${id}`).trim(),
    description: String(src.description || '').trim(),
    cover_item_id: coverId,
    cover_file_path: String(src.cover_file_path || src.cover_path || ''),
    cover_url: String(src.cover_url || ''),
    item_count: Number.isFinite(countNum) ? countNum : items.length,
    created_at: String(src.created_at || ''),
    updated_at: String(src.updated_at || ''),
    items,
  };
}

export function reorderPoolItemList(items, itemId, direction) {
  const list = Array.isArray(items)
    ? items
      .map(entry => (typeof entry === 'object' ? Number(entry.item_id ?? entry.id) : Number(entry)))
      .filter(id => Number.isFinite(id) && id > 0)
    : [];
  const idx = list.indexOf(Number(itemId));
  if (idx < 0) return list;
  const swapIdx = idx + ((direction === 'up' || Number(direction) < 0) ? -1 : 1);
  if (swapIdx < 0 || swapIdx >= list.length) return list;
  const copy = [...list];
  [copy[idx], copy[swapIdx]] = [copy[swapIdx], copy[idx]];
  return copy;
}

function positiveIntOrNull(value) {
  if (value === null || value === undefined || value === '') return null;
  const num = Number(value);
  return Number.isFinite(num) && num > 0 ? Math.floor(num) : null;
}

export function normalizeAdvancedFilters(raw = {}) {
  const src = raw && typeof raw === 'object' ? raw : {};
  const base = normalizeRouterAdvancedFilters({
    ...src,
    excludeTags: parseTagListInput(src.excludeTags ?? src.exclude_tags ?? []),
  });
  const sortRaw = String(src.sort ?? '').trim().toLowerCase();
  const randomSort = Boolean(src.randomSort ?? src.randomWalk ?? (sortRaw === 'random'));
  const rawSeed = src.seed != null && String(src.seed).trim() !== '' ? Number(src.seed) : null;
  const seed = Number.isFinite(rawSeed) && rawSeed > 0
    ? Math.floor(rawSeed)
    : (randomSort ? generateRandomSeed() : null);

  return {
    excludeTags: base.excludeTags,
    tagsMode: base.tagsMode,
    minWidth: base.minWidth,
    maxWidth: base.maxWidth,
    minHeight: base.minHeight,
    maxHeight: base.maxHeight,
    aspect: base.aspect,
    minStars: base.minStars,
    randomSort,
    sort: randomSort ? 'random' : '',
    seed: randomSort ? seed : null,
  };
}

export function serializeAdvancedFilterParams(filters = {}) {
  const norm = normalizeAdvancedFilters(filters);
  const params = {};
  if (norm.excludeTags.length > 0) params.exclude_tags = norm.excludeTags.join(',');
  if (norm.tagsMode === 'or') params.tags_mode = 'or';
  if (norm.minWidth != null) params.min_width = String(norm.minWidth);
  if (norm.maxWidth != null) params.max_width = String(norm.maxWidth);
  if (norm.minHeight != null) params.min_height = String(norm.minHeight);
  if (norm.maxHeight != null) params.max_height = String(norm.maxHeight);
  if (norm.aspect) params.aspect = norm.aspect;
  if (norm.minStars > 0) params.min_stars = String(norm.minStars);
  if (norm.randomSort) {
    params.sort = 'random';
    params.seed = String(norm.seed || generateRandomSeed());
  }
  return params;
}

export function buildAdvancedFilterSearchParams(filters = {}) {
  const usp = new URLSearchParams();
  for (const [k, v] of Object.entries(serializeAdvancedFilterParams(filters))) {
    usp.set(k, v);
  }
  return usp;
}

export function countActiveAdvancedFilters(filters = {}) {
  const norm = normalizeAdvancedFilters(filters);
  let count = 0;
  if (norm.excludeTags.length > 0) count += 1;
  if (norm.tagsMode === 'or') count += 1;
  if (norm.minWidth != null || norm.maxWidth != null || norm.minHeight != null || norm.maxHeight != null) {
    count += 1;
  }
  if (norm.aspect) count += 1;
  if (norm.minStars > 0) count += 1;
  if (norm.randomSort) count += 1;
  return count;
}

// ---- Shared mutation & Star Rating Helpers ----

async function runModalAction(errorMsgFn, task) {
  try {
    return await task();
  } catch (err) {
    toast(errorMsgFn(err?.message || String(err)), 'error');
    return null;
  }
}

async function runStarMutation({ busyKey, busyId = '', errorMsgFn, task }) {
  if (state.readOnlyMode) {
    toast(t('只读模式下不可修改'), 'warn');
    return false;
  }
  if (isActionBusy(busyKey, busyId)) return false;
  setActionBusy(busyKey, busyId, true);
  try {
    await task();
    return true;
  } catch (err) {
    if (isEndpointUnavailableError(err)) {
      toast(t('当前后端暂未启用星级评分接口'), 'info');
    } else {
      toast(errorMsgFn(err?.message || String(err)), 'error');
    }
    return false;
  } finally {
    setActionBusy(busyKey, busyId, false);
  }
}

export function setItemStars(itemId, stars) {
  const id = Number(itemId);
  if (!Number.isFinite(id) || id <= 0) return Promise.resolve(false);
  const clamped = clampStars(stars);
  return runStarMutation({
    busyKey: 'item-stars',
    busyId: id,
    errorMsgFn: detail => t('设置星级失败：{detail}', { detail }),
    async task() {
      await API.putJson(`/api/items/${encodeURIComponent(id)}/stars`, { stars: clamped });
      const target = Array.isArray(state.allItems) ? state.allItems.find(it => Number(it?.id) === id) : null;
      if (target) target.stars = clamped;
      logUiAction('item_stars_set', { item_id: id, stars: clamped });
      toast(clamped > 0 ? t('已设为 {stars} 星评分', { stars: clamped }) : t('已清除星级评分'), 'success');
    },
  });
}

export function setItemsStarsBatch(itemIds, stars) {
  const raw = Array.isArray(itemIds) ? itemIds : [...(itemIds || [])];
  const ids = [...new Set(raw.map(Number).filter(n => Number.isFinite(n) && n > 0))];
  if (!ids.length) return Promise.resolve(false);
  const clamped = clampStars(stars);
  return runStarMutation({
    busyKey: 'item-stars-batch',
    errorMsgFn: detail => t('批量设置星级失败：{detail}', { detail }),
    async task() {
      await API.postJson('/api/items/stars-batch', { item_ids: ids, stars: clamped });
      const idSet = new Set(ids);
      for (const it of (Array.isArray(state.allItems) ? state.allItems : [])) {
        if (it && idSet.has(Number(it.id))) it.stars = clamped;
      }
      logUiAction('items_stars_batch', { count: ids.length, stars: clamped });
      toast(t('已更新 {count} 项作品的星级评分', { count: ids.length }), 'success');
    },
  });
}

// ---- 1. Virtual Pools Modal ----

function resolvePreviewSrc(url, filePath, itemId, maxEdge) {
  if (url) return url;
  if (filePath) return API.previewUrl(filePath, '', maxEdge);
  if (itemId) return `/api/file/preview?item_id=${encodeURIComponent(itemId)}&max=${maxEdge}`;
  return '';
}

function renderSpinnerState(label) {
  return `<div class="p1-empty-state"><span class="spinner" aria-hidden="true"></span>`
    + `<span>${escHtml(label)}</span></div>`;
}

function openLazyModal(ensureFn, frameOpts) {
  if (typeof document === 'undefined' || !document.body) return null;
  void ensureMaintenanceStyles().catch(() => false);
  const dialog = ensureFn();
  dialog.innerHTML = dialogFrameHtml(frameOpts);
  openModalDialog(dialog);
  return dialog;
}

async function loadModalResource({ req, getState, fetchFn, applyFn, errorMsgFn, render }) {
  const cur = getState();
  if (!cur) return;
  const ticket = req.next();
  cur.loading = true;
  cur.unavailable = false;
  render();
  try {
    const res = await fetchFn(ticket.signal ? { signal: ticket.signal } : {});
    if (!ticket.isCurrent() || !getState()) return;
    getState().loading = false;
    await applyFn(res);
  } catch (err) {
    if (isAbortError(err) || !ticket.isCurrent() || !getState()) return;
    getState().loading = false;
    if (isEndpointUnavailableError(err)) getState().unavailable = true;
    else toast(errorMsgFn(err?.message || String(err)), 'error');
    render();
  } finally {
    ticket.release();
  }
}

function renderPoolsModalBody() {
  if (!poolsDialogEl || !poolsState) return;
  const body = poolsDialogEl.querySelector('#poolsModalBody');
  if (!body) return;
  const readOnly = Boolean(state.readOnlyMode);

  if (poolsState.loading) {
    body.innerHTML = renderSpinnerState(t('正在读取虚拟画集'));
    return;
  }
  if (poolsState.unavailable) {
    body.innerHTML = `<div class="p1-empty-state">${escHtml(t('当前后端暂未启用虚拟画集接口'))}</div>`;
    return;
  }

  const selectedCount = poolsState.selectedItemIds.length;
  const bannerHtml = selectedCount > 0
    ? `<div class="pools-selection-banner"><span>`
      + `${escHtml(t('已选中 {count} 项作品，可一键加入下方画集', { count: selectedCount }))}</span></div>`
    : '';
  const createHtml = readOnly ? '' : `
    <form class="pools-create-row" id="poolCreateForm">
      <input type="text" id="poolCreateName" placeholder="${escHtml(t('新建画集名称'))}" maxlength="120" required>
      <input type="text" id="poolCreateDesc" placeholder="${escHtml(t('画集说明（可选）'))}" maxlength="300">
      <button type="submit" class="btn btn-primary btn-sm">${escHtml(t('新建画集'))}</button>
    </form>`;

  const listHtml = poolsState.pools.length
    ? poolsState.pools.map(pool => {
      const active = Number(poolsState.activePool?.id) === pool.id;
      const coverSrc = resolvePreviewSrc(pool.cover_url, pool.cover_file_path, pool.cover_item_id, 240);
      const addBtn = selectedCount > 0 && !readOnly
        ? `<button type="button" class="btn btn-soft-primary btn-sm" data-pool-add-selected="${pool.id}">`
          + `${escHtml(t('加入所选'))}</button>`
        : '';
      return `<article class="pool-row-card${active ? ' active' : ''}" data-pool-id="${pool.id}">`
        + `<div class="pool-row-thumb">${coverSrc
          ? `<img src="${escHtml(coverSrc)}" alt="" loading="lazy" decoding="async">`
          : `<span class="pool-row-thumb-empty">${buttonIcon('image')}</span>`}</div>`
        + `<div class="pool-row-info"><div class="pool-row-title" data-i18n-skip>${escHtml(pool.name)}</div>`
        + (pool.description ? `<div class="pool-row-desc" data-i18n-skip>${escHtml(pool.description)}</div>` : '')
        + `<div class="pool-row-meta">${escHtml(t('{count} 项作品', { count: pool.item_count }))}</div></div>`
        + `<div class="pool-row-actions">${addBtn}`
        + `<button type="button" class="btn btn-ghost btn-sm" data-pool-browse="${pool.id}">${escHtml(t('浏览'))}</button>`
        + `<button type="button" class="btn btn-ghost btn-sm" data-pool-inspect="${pool.id}">${escHtml(t('管理'))}</button>`
        + `</div></article>`;
    }).join('')
    : `<div class="p1-empty-state">${escHtml(t('还没有虚拟画集，可先创建一个跨画师画集'))}</div>`;

  let detailHtml = `<div class="pools-detail-placeholder">`
    + `${escHtml(t('点击左侧画集的「管理」可调整名称、封面与作品顺序'))}</div>`;
  if (poolsState.detailLoading) {
    detailHtml = renderSpinnerState(t('正在读取画集内容'));
  } else if (poolsState.activePool) {
    const pool = poolsState.activePool;
    const items = pool.items || [];
    const itemsHtml = items.length
      ? items.map((item, idx) => {
        const thumb = resolvePreviewSrc('', item.file_path, item.item_id, 180);
        const isCover = Number(pool.cover_item_id) === Number(item.item_id);
        const actions = readOnly ? '' : `<div class="pool-item-actions">`
          + `<button type="button" class="btn btn-ghost btn-sm" data-pool-move-up="${item.item_id}"`
          + `${idx === 0 ? ' disabled' : ''} title="${escHtml(t('上移'))}">↑</button>`
          + `<button type="button" class="btn btn-ghost btn-sm" data-pool-move-down="${item.item_id}"`
          + `${idx === items.length - 1 ? ' disabled' : ''} title="${escHtml(t('下移'))}">↓</button>`
          + `<button type="button" class="btn btn-ghost btn-sm" data-pool-set-cover="${item.item_id}"`
          + `${isCover ? ' disabled' : ''}>${escHtml(t('设为封面'))}</button>`
          + `<button type="button" class="btn btn-ghost btn-sm" data-pool-remove-item="${item.item_id}">`
          + `${escHtml(t('移出'))}</button></div>`;
        return `<div class="pool-item-row" data-pool-item-id="${item.item_id}">`
          + `<span class="pool-item-order">#${idx + 1}</span>`
          + `<div class="pool-item-thumb">${thumb
            ? `<img src="${escHtml(thumb)}" alt="" loading="lazy" decoding="async">`
            : buttonIcon('image')}</div>`
          + `<div class="pool-item-meta"><div class="pool-item-name" data-i18n-skip>${escHtml(item.file_name)}</div>`
          + `<div class="pool-item-sub" data-i18n-skip>`
          + `${escHtml(joinUiMeta([item.artist_name, isCover ? t('当前封面') : '']))}</div></div>`
          + `${actions}</div>`;
      }).join('')
      : `<div class="p1-empty-state">${escHtml(t('该画集暂无作品'))}</div>`;

    const delBtn = readOnly ? ''
      : `<button type="button" class="btn btn-danger btn-sm" data-pool-delete="${pool.id}">${escHtml(t('删除画集'))}</button>`;
    const editForm = readOnly ? '' : `
      <form class="pools-edit-form" id="poolEditForm" data-pool-id="${pool.id}">
        <input type="text" id="poolEditName" value="${escHtml(pool.name)}" maxlength="120" required>
        <input type="text" id="poolEditDesc" value="${escHtml(pool.description)}" placeholder="${escHtml(t('画集说明'))}" maxlength="300">
        <button type="submit" class="btn btn-ghost btn-sm">${escHtml(t('保存信息'))}</button>
      </form>
      <p class="pools-safe-note">${escHtml(t('删除画集或移出作品仅移除虚拟分组关系，绝不会删除磁盘文件'))}</p>`;
    detailHtml = `<div class="pools-detail-card"><div class="pools-detail-head">`
      + `<strong data-i18n-skip>${escHtml(pool.name)}</strong><div class="pools-detail-head-actions">`
      + `<button type="button" class="btn btn-primary btn-sm" data-pool-browse="${pool.id}">`
      + `${escHtml(t('进入画集浏览'))}</button>${delBtn}</div></div>${editForm}`
      + `<div class="pools-items-list">${itemsHtml}</div></div>`;
  }

  body.innerHTML = `${bannerHtml}${createHtml}<div class="pools-split">`
    + `<div class="pools-list-col">${listHtml}</div>`
    + `<div class="pools-detail-col">${detailHtml}</div></div>`;
}

function loadPoolsList(selectPoolId = null) {
  return loadModalResource({
    req: poolsReq,
    getState: () => poolsState,
    fetchFn: opts => API.get('/api/pools', opts),
    errorMsgFn: detail => t('读取虚拟画集失败：{detail}', { detail }),
    render: renderPoolsModalBody,
    async applyFn(res) {
      const rawList = Array.isArray(res) ? res : (Array.isArray(res?.pools) ? res.pools : []);
      poolsState.pools = rawList.map(normalizePoolRecord).filter(Boolean);
      renderPoolsModalBody();
      const targetId = selectPoolId || poolsState.activePool?.id;
      if (targetId && poolsState.pools.some(p => p.id === Number(targetId))) {
        await loadPoolDetail(Number(targetId));
      }
    },
  });
}

async function loadPoolDetail(poolId) {
  if (!poolsState) return;
  poolsState.detailLoading = true;
  renderPoolsModalBody();
  try {
    const raw = await API.get(`/api/pools/${encodeURIComponent(poolId)}`);
    if (!poolsState) return;
    poolsState.activePool = normalizePoolRecord(raw);
    poolsState.detailLoading = false;
    renderPoolsModalBody();
  } catch (err) {
    if (!poolsState) return;
    poolsState.detailLoading = false;
    toast(t('读取画集详情失败：{detail}', { detail: err?.message || String(err) }), 'error');
    renderPoolsModalBody();
  }
}

function handlePoolsSubmit(dialog, e) {
  const form = e.target;
  if (!form || !poolsState || state.readOnlyMode) return;
  if (form.id === 'poolCreateForm') {
    e.preventDefault();
    const name = String(dialog.querySelector('#poolCreateName')?.value || '').trim();
    const description = String(dialog.querySelector('#poolCreateDesc')?.value || '').trim();
    if (!name) return;
    runModalAction(detail => t('创建画集失败：{detail}', { detail }), async () => {
      const created = await API.postJson('/api/pools', { name, description });
      toast(t('已创建虚拟画集'), 'success');
      logUiAction('pool_create', { name });
      await loadPoolsList(normalizePoolRecord(created)?.id || null);
    });
    return;
  }
  if (form.id === 'poolEditForm') {
    e.preventDefault();
    const poolId = Number(form.dataset.poolId);
    const name = String(dialog.querySelector('#poolEditName')?.value || '').trim();
    const description = String(dialog.querySelector('#poolEditDesc')?.value || '').trim();
    if (!poolId || !name) return;
    runModalAction(detail => t('保存画集信息失败：{detail}', { detail }), async () => {
      await API.putJson(`/api/pools/${encodeURIComponent(poolId)}`, {
        name,
        description,
        cover_item_id: poolsState.activePool?.cover_item_id ?? null,
      });
      toast(t('画集信息已保存'), 'success');
      await loadPoolsList(poolId);
    });
  }
}

function handlePoolsClick(e) {
  const target = e.target instanceof Element ? e.target : null;
  if (!target || !poolsState) return;
  if (target.closest('#poolsCloseBtn')) {
    closePoolsModal();
    return;
  }
  if (target.closest('#poolsOpenTaxonomyBtn')) {
    openTagTaxonomyModal();
    return;
  }
  const browseBtn = target.closest('[data-pool-browse]');
  if (browseBtn) {
    const id = Number(browseBtn.dataset.poolBrowse);
    const pool = poolsState.pools.find(p => p.id === id) || poolsState.activePool;
    const cb = poolsState.onSelectPool;
    closePoolsModal();
    if (pool && typeof cb === 'function') cb(pool);
    return;
  }
  const inspectBtn = target.closest('[data-pool-inspect]');
  if (inspectBtn) {
    const id = Number(inspectBtn.dataset.poolInspect);
    if (id > 0) loadPoolDetail(id);
    return;
  }
  if (state.readOnlyMode) return;

  const addSelBtn = target.closest('[data-pool-add-selected]');
  if (addSelBtn) {
    const id = Number(addSelBtn.dataset.poolAddSelected);
    if (!id || !poolsState.selectedItemIds.length) return;
    runModalAction(detail => t('加入画集失败：{detail}', { detail }), async () => {
      await API.postJson(`/api/pools/${encodeURIComponent(id)}/items`, { item_ids: poolsState.selectedItemIds });
      toast(t('已将 {count} 项作品加入画集', { count: poolsState.selectedItemIds.length }), 'success');
      logUiAction('pool_add_items', { pool_id: id, count: poolsState.selectedItemIds.length });
      await loadPoolsList(id);
    });
    return;
  }
  const upBtn = target.closest('[data-pool-move-up]');
  const downBtn = target.closest('[data-pool-move-down]');
  if ((upBtn || downBtn) && poolsState.activePool) {
    const itemId = Number((upBtn || downBtn).dataset.poolMoveUp || (upBtn || downBtn).dataset.poolMoveDown);
    const nextOrder = reorderPoolItemList(poolsState.activePool.items, itemId, upBtn ? 'up' : 'down');
    runModalAction(detail => t('调整顺序失败：{detail}', { detail }), async () => {
      await API.putJson(`/api/pools/${encodeURIComponent(poolsState.activePool.id)}/reorder`, { item_ids: nextOrder });
      await loadPoolDetail(poolsState.activePool.id);
    });
    return;
  }
  const coverBtn = target.closest('[data-pool-set-cover]');
  if (coverBtn && poolsState.activePool) {
    const pool = poolsState.activePool;
    const itemId = Number(coverBtn.dataset.poolSetCover);
    runModalAction(detail => t('更新封面失败：{detail}', { detail }), async () => {
      await API.putJson(`/api/pools/${encodeURIComponent(pool.id)}`, {
        name: pool.name,
        description: pool.description,
        cover_item_id: itemId,
      });
      toast(t('已更新画集封面'), 'success');
      await loadPoolsList(pool.id);
    });
    return;
  }
  const removeBtn = target.closest('[data-pool-remove-item]');
  if (removeBtn && poolsState.activePool) {
    const poolId = poolsState.activePool.id;
    const itemId = Number(removeBtn.dataset.poolRemoveItem);
    runModalAction(detail => t('移出作品失败：{detail}', { detail }), async () => {
      await API.del(`/api/pools/${encodeURIComponent(poolId)}/items/${encodeURIComponent(itemId)}`);
      toast(t('已从画集移出'), 'success');
      await loadPoolsList(poolId);
    });
    return;
  }
  const delBtn = target.closest('[data-pool-delete]');
  if (delBtn) {
    const poolId = Number(delBtn.dataset.poolDelete);
    if (typeof window !== 'undefined' && typeof window.confirm === 'function') {
      if (!window.confirm(t('确定删除该虚拟画集？此操作不会删除任何磁盘文件。'))) return;
    }
    runModalAction(detail => t('删除画集失败：{detail}', { detail }), async () => {
      await API.del(`/api/pools/${encodeURIComponent(poolId)}`);
      poolsState.activePool = null;
      toast(t('已删除虚拟画集'), 'success');
      await loadPoolsList();
    });
  }
}

function ensurePoolsDialog() {
  if (poolsDialogEl && poolsDialogEl.isConnected) return poolsDialogEl;
  poolsDialogEl = createDialogShell({
    id: 'poolsModalDialog',
    className: 'artist-links-dialog pools-dialog',
    titleId: 'poolsDialogTitle',
    onClose: closePoolsModal,
    onInit: dialog => {
      dialog.addEventListener('submit', e => handlePoolsSubmit(dialog, e));
      dialog.addEventListener('click', handlePoolsClick);
    },
  });
  return poolsDialogEl;
}

export function closePoolsModal() {
  poolsReq.cancel();
  poolsState = null;
  closeModalDialog(poolsDialogEl);
}

export function openPoolsModal({ onSelectPool = null, selectedItemIds = null } = {}) {
  const rawIds = selectedItemIds != null
    ? (Array.isArray(selectedItemIds) ? selectedItemIds : [...selectedItemIds])
    : [...(state.selectedIds || [])];
  const ids = [...new Set(rawIds.map(Number).filter(n => Number.isFinite(n) && n > 0))];
  poolsState = {
    onSelectPool, selectedItemIds: ids, pools: [], activePool: null,
    loading: true, detailLoading: false, unavailable: false,
  };
  const taxBtn = `<button type="button" class="btn btn-ghost btn-sm" id="poolsOpenTaxonomyBtn">`
    + `${escHtml(t('标签别名与 IP 规则'))}</button>`;
  const dialog = openLazyModal(ensurePoolsDialog, {
    titleId: 'poolsDialogTitle', title: t('虚拟画集'), closeId: 'poolsCloseBtn',
    closeLabel: t('关闭虚拟画集'), bodyId: 'poolsModalBody', headActionsHtml: taxBtn,
  });
  if (!dialog) return null;
  loadPoolsList();
  return dialog;
}

// ---- 2. Tag Taxonomy Modal (Aliases & IP Implications) ----

function renderTaxonomyRuleSection({
  title, formId, fromId, fromPh, toId, toPh, nsId, defaultNs, submitLabel, rows, arrow, emptyText, readOnly, delAttrs,
}) {
  const nsOpts = TAG_NAMESPACES.map(ns => (
    `<option value="${ns}"${ns === defaultNs ? ' selected' : ''}>${escHtml(ns)}</option>`
  )).join('');
  const formHtml = readOnly ? '' : `<form class="taxonomy-add-form" id="${formId}">`
    + `<input type="text" id="${fromId}" placeholder="${escHtml(fromPh)}" maxlength="120" required>`
    + `<input type="text" id="${toId}" placeholder="${escHtml(toPh)}" maxlength="120" required>`
    + `<select id="${nsId}">${nsOpts}</select>`
    + `<button type="submit" class="btn btn-primary btn-sm">${escHtml(submitLabel)}</button></form>`;
  const listHtml = rows.length
    ? rows.map(row => {
      const delBtn = readOnly ? ''
        : `<button type="button" class="btn btn-ghost btn-sm" ${delAttrs(row)}>${escHtml(t('删除'))}</button>`;
      return `<div class="taxonomy-rule-row"><span class="taxonomy-rule-main">`
        + `<span class="meta-tag" data-i18n-skip>${escHtml(row.from)}</span>`
        + `<span class="taxonomy-arrow" aria-hidden="true">${arrow}</span>`
        + `<strong data-i18n-skip>${escHtml(row.to)}</strong>`
        + `<span class="taxonomy-ns-pill" data-i18n-skip>${escHtml(row.ns)}</span>`
        + `</span>${delBtn}</div>`;
    }).join('')
    : `<div class="taxonomy-empty-line">${escHtml(emptyText)}</div>`;
  return `<section class="taxonomy-section"><h3>${escHtml(title)}</h3>${formHtml}`
    + `<div class="taxonomy-rule-list">${listHtml}</div></section>`;
}

function renderTaxonomyBody() {
  if (!taxonomyDialogEl || !taxonomyState) return;
  const body = taxonomyDialogEl.querySelector('#taxonomyModalBody');
  if (!body) return;
  const readOnly = Boolean(state.readOnlyMode);

  if (taxonomyState.loading) {
    body.innerHTML = renderSpinnerState(t('正在读取标签本体规则'));
    return;
  }
  if (taxonomyState.unavailable) {
    body.innerHTML = `<div class="p1-empty-state">${escHtml(t('当前后端暂未启用标签别名与 IP 蕴含接口'))}</div>`;
    return;
  }

  let expandResultHtml = '';
  if (taxonomyState.expandResult) {
    const exp = taxonomyState.expandResult;
    const expandedTags = Array.isArray(exp.expanded_tags)
      ? exp.expanded_tags
      : (Array.isArray(exp.tags) ? exp.tags : (Array.isArray(exp.expanded) ? exp.expanded : []));
    const canon = exp.canonical_tag
      ? `<span>${escHtml(t('规范标签'))}: <strong data-i18n-skip>${escHtml(exp.canonical_tag)}</strong></span>`
      : '';
    expandResultHtml = `<div class="taxonomy-expand-result"><div class="taxonomy-expand-meta">${canon}`
      + `<span>${escHtml(t('共展开 {count} 个匹配标签', { count: expandedTags.length }))}</span></div>`
      + `<div class="taxonomy-pill-list">`
      + expandedTags.map(tag => `<span class="meta-tag" data-i18n-skip>${escHtml(tag)}</span>`).join('')
      + `</div></div>`;
  }

  const aliasSec = renderTaxonomyRuleSection({
    title: t('标签别名'), formId: 'taxonomyAliasForm', fromId: 'taxonomyAliasFrom', fromPh: t('别名（如 雷电将军）'),
    toId: 'taxonomyAliasTo', toPh: t('规范标签（如 Raiden Shogun）'), nsId: 'taxonomyAliasNs', defaultNs: 'character',
    submitLabel: t('添加别名'), arrow: '→', emptyText: t('暂无标签别名规则'), readOnly,
    rows: taxonomyState.aliases.map(r => ({ from: r.alias, to: r.canonical_tag, ns: r.namespace || 'character' })),
    delAttrs: r => `data-delete-alias="${escHtml(r.from)}"`,
  });
  const implSec = renderTaxonomyRuleSection({
    title: t('标签蕴含与 IP 归属'), formId: 'taxonomyImplForm', fromId: 'taxonomyImplChild', fromPh: t('子标签 / 角色'),
    toId: 'taxonomyImplParent', toPh: t('父标签 / 作品 IP'), nsId: 'taxonomyImplNs', defaultNs: 'series',
    submitLabel: t('添加蕴含'), arrow: '⊂', emptyText: t('暂无蕴含规则（角色库中的作品 IP 会自动展开匹配）'), readOnly,
    rows: taxonomyState.implications.map(r => ({ from: r.child_tag, to: r.parent_tag, ns: r.namespace || 'series' })),
    delAttrs: r => `data-delete-impl-child="${escHtml(r.from)}" data-delete-impl-parent="${escHtml(r.to)}"`,
  });

  body.innerHTML = `<section class="taxonomy-section"><h3>${escHtml(t('标签 / IP 展开预览'))}</h3>`
    + `<form class="taxonomy-inline-form" id="taxonomyExpandForm">`
    + `<input type="text" id="taxonomyExpandInput" value="${escHtml(taxonomyState.expandQuery)}"`
    + ` placeholder="${escHtml(t('输入别名、角色或作品 IP（如 明日方舟）测试展开'))}" maxlength="120">`
    + `<button type="submit" class="btn btn-ghost btn-sm">${escHtml(t('展开预览'))}</button></form>`
    + `${expandResultHtml}</section><div class="taxonomy-grid">${aliasSec}${implSec}</div>`;
}

function loadTaxonomyData() {
  return loadModalResource({
    req: taxonomyReq,
    getState: () => taxonomyState,
    fetchFn: opts => Promise.all([API.get('/api/tags/aliases', opts), API.get('/api/tags/implications', opts)]),
    errorMsgFn: detail => t('读取标签规则失败：{detail}', { detail }),
    render: renderTaxonomyBody,
    applyFn([aliasRes, implRes]) {
      taxonomyState.aliases = Array.isArray(aliasRes) ? aliasRes : (Array.isArray(aliasRes?.aliases) ? aliasRes.aliases : []);
      taxonomyState.implications = Array.isArray(implRes)
        ? implRes
        : (Array.isArray(implRes?.implications) ? implRes.implications : []);
      renderTaxonomyBody();
    },
  });
}

function runTaxonomyMutation(errorMsgFn, okMsg, task) {
  runModalAction(errorMsgFn, async () => {
    await task();
    toast(okMsg, 'success');
    taxonomyState.onChanged?.();
    await loadTaxonomyData();
  });
}

function ensureTaxonomyDialog() {
  if (taxonomyDialogEl && taxonomyDialogEl.isConnected) return taxonomyDialogEl;
  taxonomyDialogEl = createDialogShell({
    id: 'tagTaxonomyDialog',
    className: 'artist-links-dialog taxonomy-dialog',
    titleId: 'taxonomyDialogTitle',
    onClose: closeTagTaxonomyModal,
    onInit: dialog => {
      dialog.addEventListener('submit', e => {
        const form = e.target;
        if (!form || !taxonomyState) return;
        const val = sel => String(dialog.querySelector(sel)?.value || '').trim();
        if (form.id === 'taxonomyExpandForm') {
          e.preventDefault();
          const query = val('#taxonomyExpandInput');
          taxonomyState.expandQuery = query;
          if (!query) {
            taxonomyState.expandResult = null;
            renderTaxonomyBody();
            return;
          }
          runModalAction(detail => t('展开预览失败：{detail}', { detail }), async () => {
            taxonomyState.expandResult = await API.get(`/api/tags/expand?tag=${encodeURIComponent(query)}`);
            renderTaxonomyBody();
          });
          return;
        }
        if (state.readOnlyMode) return;
        if (form.id === 'taxonomyAliasForm') {
          e.preventDefault();
          const alias = val('#taxonomyAliasFrom');
          const canonicalTag = val('#taxonomyAliasTo');
          const namespace = val('#taxonomyAliasNs') || 'character';
          if (!alias || !canonicalTag) return;
          runTaxonomyMutation(
            detail => t('添加别名失败：{detail}', { detail }),
            t('已添加标签别名'),
            () => API.postJson('/api/tags/aliases', { alias, canonical_tag: canonicalTag, namespace }),
          );
        } else if (form.id === 'taxonomyImplForm') {
          e.preventDefault();
          const childTag = val('#taxonomyImplChild');
          const parentTag = val('#taxonomyImplParent');
          const namespace = val('#taxonomyImplNs') || 'series';
          if (!childTag || !parentTag) return;
          runTaxonomyMutation(
            detail => t('添加蕴含规则失败：{detail}', { detail }),
            t('已添加蕴含规则'),
            () => API.postJson('/api/tags/implications', { child_tag: childTag, parent_tag: parentTag, namespace }),
          );
        }
      });

      dialog.addEventListener('click', e => {
        const target = e.target instanceof Element ? e.target : null;
        if (!target || !taxonomyState) return;
        if (target.closest('#taxonomyCloseBtn')) return closeTagTaxonomyModal();
        if (state.readOnlyMode) return;
        const delAlias = target.closest('[data-delete-alias]');
        if (delAlias) {
          return runTaxonomyMutation(
            detail => t('删除别名失败：{detail}', { detail }),
            t('已删除标签别名'),
            () => API.del(`/api/tags/aliases/${encodeURIComponent(delAlias.dataset.deleteAlias)}`),
          );
        }
        const delImpl = target.closest('[data-delete-impl-child]');
        if (delImpl) {
          const childTag = delImpl.dataset.deleteImplChild;
          const parentTag = delImpl.dataset.deleteImplParent;
          const query = `child_tag=${encodeURIComponent(childTag)}&parent_tag=${encodeURIComponent(parentTag)}`;
          runTaxonomyMutation(
            detail => t('删除蕴含规则失败：{detail}', { detail }),
            t('已删除蕴含规则'),
            () => API.del(`/api/tags/implications?${query}`, {
              headers: { 'Content-Type': 'application/json' },
              body: JSON.stringify({ child_tag: childTag, parent_tag: parentTag }),
            }),
          );
        }
      });
    },
  });
  return taxonomyDialogEl;
}

export function closeTagTaxonomyModal() {
  taxonomyReq.cancel();
  taxonomyState = null;
  closeModalDialog(taxonomyDialogEl);
}

export function openTagTaxonomyModal({ onChanged = null } = {}) {
  taxonomyState = {
    onChanged, aliases: [], implications: [], expandQuery: '', expandResult: null, loading: true, unavailable: false,
  };
  const dialog = openLazyModal(ensureTaxonomyDialog, {
    titleId: 'taxonomyDialogTitle', title: t('标签别名与 IP 规则'), closeId: 'taxonomyCloseBtn',
    closeLabel: t('关闭标签规则'), bodyId: 'taxonomyModalBody',
  });
  if (!dialog) return null;
  loadTaxonomyData();
  return dialog;
}

// ---- 3. Advanced Filter Modal ----

function renderAdvancedFilterBody() {
  if (!filterDialogEl || !filterDraft) return;
  const body = filterDialogEl.querySelector('#advFilterBody');
  if (!body) return;
  const d = filterDraft;

  const starButtons = [0, 1, 2, 3, 4, 5].map(n => `
    <button type="button" class="btn btn-segment btn-sm${d.minStars === n ? ' active' : ''}" data-adv-stars="${n}">
      ${escHtml(n === 0 ? t('不限') : t('{stars} 星+', { stars: n }))}
    </button>`).join('');

  const aspectItems = [
    { value: '', label: t('不限') },
    { value: 'landscape', label: t('横图') },
    { value: 'portrait', label: t('竖图') },
    { value: 'square', label: t('方图') },
  ];
  const aspectButtons = aspectItems.map(item => `
    <button type="button" class="btn btn-segment btn-sm${d.aspect === item.value ? ' active' : ''}" data-adv-aspect="${item.value}">
      ${escHtml(item.label)}
    </button>`).join('');

  const excludedPills = d.excludeTags.length
    ? `<div class="adv-filter-pills">${d.excludeTags.map(tag => `
        <span class="meta-tag adv-exclude-pill" data-i18n-skip>
          <span>-${escHtml(tag)}</span>
          <button type="button" class="adv-pill-remove" data-adv-remove-exclude="${escHtml(tag)}" aria-label="${escHtml(t('移除'))}">×</button>
        </span>`).join('')}</div>`
    : '';

  body.innerHTML = `
    <div class="adv-filter-grid">
      <div class="adv-filter-field">
        <label class="adv-filter-label">${escHtml(t('多标签组合逻辑'))}</label>
        <div class="segment-group">
          <button type="button" class="btn btn-segment btn-sm${d.tagsMode === 'and' ? ' active' : ''}" data-adv-tags-mode="and">${escHtml(t('全部满足 (AND)'))}</button>
          <button type="button" class="btn btn-segment btn-sm${d.tagsMode === 'or' ? ' active' : ''}" data-adv-tags-mode="or">${escHtml(t('任一满足 (OR)'))}</button>
        </div>
      </div>
      <div class="adv-filter-field">
        <label class="adv-filter-label" for="advExcludeInput">${escHtml(t('排除标签 (NOT)'))}</label>
        <input type="text" id="advExcludeInput" value="${escHtml(d.excludeTags.join(', '))}" placeholder="${escHtml(t('输入要排除的标签，多个用逗号分隔'))}">
        ${excludedPills}
      </div>
      <div class="adv-filter-field">
        <label class="adv-filter-label">${escHtml(t('最低星级评分'))}</label>
        <div class="segment-group adv-stars-group">${starButtons}</div>
      </div>
      <div class="adv-filter-field">
        <label class="adv-filter-label">${escHtml(t('画面纵横比'))}</label>
        <div class="segment-group">${aspectButtons}</div>
      </div>
      <div class="adv-filter-field">
        <label class="adv-filter-label">${escHtml(t('分辨率范围（像素）'))}</label>
        <div class="adv-resolution-row">
          <input type="number" id="advMinWidth" min="1" step="1" value="${d.minWidth ?? ''}" placeholder="${escHtml(t('最小宽度'))}">
          <input type="number" id="advMinHeight" min="1" step="1" value="${d.minHeight ?? ''}" placeholder="${escHtml(t('最小高度'))}">
          <input type="number" id="advMaxWidth" min="1" step="1" value="${d.maxWidth ?? ''}" placeholder="${escHtml(t('最大宽度'))}">
          <input type="number" id="advMaxHeight" min="1" step="1" value="${d.maxHeight ?? ''}" placeholder="${escHtml(t('最大高度'))}">
        </div>
        <div class="adv-preset-row">
          <button type="button" class="btn btn-ghost btn-sm" data-adv-res-preset="1920x1080">1080p+</button>
          <button type="button" class="btn btn-ghost btn-sm" data-adv-res-preset="2560x1440">2K+</button>
          <button type="button" class="btn btn-ghost btn-sm" data-adv-res-preset="3840x2160">4K+</button>
          <button type="button" class="btn btn-ghost btn-sm" data-adv-res-preset="clear">${escHtml(t('清除尺寸'))}</button>
        </div>
      </div>
      <div class="adv-filter-field">
        <label class="adv-filter-label">${escHtml(t('种子随机漫游'))}</label>
        <div class="adv-random-row">
          <label class="adv-checkbox-label">
            <input type="checkbox" id="advRandomToggle"${d.randomSort ? ' checked' : ''}>
            <span>${escHtml(t('启用确定性随机排序（分页不重不漏）'))}</span>
          </label>
          <input type="number" id="advSeedInput" min="1" step="1" value="${d.seed ?? ''}" placeholder="${escHtml(t('随机种子'))}"${d.randomSort ? '' : ' disabled'}>
          <button type="button" class="btn btn-ghost btn-sm" id="advRollSeedBtn">${escHtml(t('换个种子'))}</button>
        </div>
      </div>
    </div>
    <div class="adv-filter-footer">
      <button type="button" class="btn btn-ghost btn-sm" id="advOpenTaxonomyBtn">${escHtml(t('标签别名与 IP 规则'))}</button>
      <div class="adv-filter-footer-right">
        <button type="button" class="btn btn-ghost btn-sm" id="advResetBtn">${escHtml(t('重置筛选'))}</button>
        <button type="button" class="btn btn-ghost btn-sm" id="advCancelBtn">${escHtml(t('取消'))}</button>
        <button type="button" class="btn btn-primary btn-sm" id="advApplyBtn">${escHtml(t('应用筛选'))}</button>
      </div>
    </div>`;
}

function readAdvancedFilterInputsIntoDraft() {
  if (!filterDialogEl || !filterDraft) return;
  const q = sel => filterDialogEl.querySelector(sel);
  const exInput = q('#advExcludeInput');
  if (exInput) filterDraft.excludeTags = parseTagListInput(exInput.value);
  for (const [sel, key] of [
    ['#advMinWidth', 'minWidth'],
    ['#advMinHeight', 'minHeight'],
    ['#advMaxWidth', 'maxWidth'],
    ['#advMaxHeight', 'maxHeight'],
  ]) {
    const el = q(sel);
    if (el) filterDraft[key] = positiveIntOrNull(el.value);
  }
  const randToggle = q('#advRandomToggle');
  if (randToggle) filterDraft.randomSort = Boolean(randToggle.checked);
  const seedInput = q('#advSeedInput');
  if (seedInput) {
    const num = positiveIntOrNull(seedInput.value);
    filterDraft.seed = filterDraft.randomSort ? (num || generateRandomSeed()) : null;
  }
}

function handleFilterDialogClick(e) {
  const target = e.target instanceof Element ? e.target : null;
  if (!target || !filterDraft) return;
  if (target.closest('#advFilterCloseBtn') || target.closest('#advCancelBtn')) {
    closeAdvancedFilterModal();
    return;
  }
  if (target.closest('#advOpenTaxonomyBtn')) {
    openTagTaxonomyModal();
    return;
  }
  if (target.closest('#advResetBtn')) {
    filterDraft = normalizeAdvancedFilters({});
    renderAdvancedFilterBody();
    return;
  }
  if (target.closest('#advApplyBtn')) {
    readAdvancedFilterInputsIntoDraft();
    const normalized = normalizeAdvancedFilters(filterDraft);
    const result = { ...normalized, params: serializeAdvancedFilterParams(normalized) };
    const cb = filterOnApply;
    closeAdvancedFilterModal();
    logUiAction('advanced_filter_apply', result.params);
    if (typeof cb === 'function') cb(result);
    return;
  }

  readAdvancedFilterInputsIntoDraft();
  const modeBtn = target.closest('[data-adv-tags-mode]');
  const starsBtn = target.closest('[data-adv-stars]');
  const aspectBtn = target.closest('[data-adv-aspect]');
  const removeBtn = target.closest('[data-adv-remove-exclude]');
  const presetBtn = target.closest('[data-adv-res-preset]');
  if (modeBtn) {
    filterDraft.tagsMode = modeBtn.dataset.advTagsMode === 'or' ? 'or' : 'and';
  } else if (starsBtn) {
    filterDraft.minStars = clampStars(starsBtn.dataset.advStars);
  } else if (aspectBtn) {
    const aspect = aspectBtn.dataset.advAspect;
    filterDraft.aspect = ADVANCED_ASPECTS.includes(aspect) ? aspect : '';
  } else if (removeBtn) {
    const tag = removeBtn.dataset.advRemoveExclude;
    filterDraft.excludeTags = filterDraft.excludeTags.filter(item => item !== tag);
  } else if (presetBtn) {
    const val = presetBtn.dataset.advResPreset;
    if (val === 'clear') {
      Object.assign(filterDraft, { minWidth: null, minHeight: null, maxWidth: null, maxHeight: null });
    } else {
      const [w, h] = val.split('x').map(Number);
      filterDraft.minWidth = positiveIntOrNull(w);
      filterDraft.minHeight = positiveIntOrNull(h);
    }
  } else if (target.closest('#advRollSeedBtn')) {
    filterDraft.randomSort = true;
    filterDraft.seed = generateRandomSeed();
  } else {
    return;
  }
  renderAdvancedFilterBody();
}

function ensureFilterDialog() {
  if (filterDialogEl && filterDialogEl.isConnected) return filterDialogEl;
  filterDialogEl = createDialogShell({
    id: 'advancedFilterDialog',
    className: 'artist-links-dialog adv-filter-dialog',
    titleId: 'advFilterDialogTitle',
    onClose: closeAdvancedFilterModal,
    onInit: dialog => {
      dialog.addEventListener('click', handleFilterDialogClick);
      dialog.addEventListener('change', e => {
        if (e.target?.id === 'advRandomToggle' && filterDraft) {
          readAdvancedFilterInputsIntoDraft();
          filterDraft.randomSort = Boolean(e.target.checked);
          if (filterDraft.randomSort && !filterDraft.seed) filterDraft.seed = generateRandomSeed();
          renderAdvancedFilterBody();
        }
      });
    },
  });
  return filterDialogEl;
}

export function closeAdvancedFilterModal() {
  filterDraft = null;
  filterOnApply = null;
  closeModalDialog(filterDialogEl);
}

export function openAdvancedFilterModal({ currentFilters = {}, onApply = null } = {}) {
  filterDraft = normalizeAdvancedFilters(currentFilters);
  filterOnApply = onApply;
  const dialog = openLazyModal(ensureFilterDialog, {
    titleId: 'advFilterDialogTitle', title: t('高级筛选'), closeId: 'advFilterCloseBtn',
    closeLabel: t('关闭高级筛选'), bodyId: 'advFilterBody',
  });
  if (!dialog) return null;
  renderAdvancedFilterBody();
  return dialog;
}
