// Grid rendering: keyed card reconcile, virtualized justified rows, lazy
// image/video queues, marquee selection, favorites, and scroll anchoring.

import { API } from '../api.js';
import { state, isActionBusy, setActionBusy, isCurrentRequestSeq } from '../store.js';
import {
  $, $$, escHtml, buttonIcon, downloadFileName, renderTagNamesHtml, fileExtensionLabel,
} from '../utils.js';
import {
  computeJustifiedRows, justifiedRowHeight, JUSTIFIED_ROW_GAP_PX,
  VIRTUAL_ROW_THRESHOLD, VIRTUAL_ROW_OVERSCAN_PX, estimateRowHeightPx,
  computeRowOffsets, computeVisibleRowWindow, recomputeJustifiedRowsIncremental,
} from '../justified.js';
import { toast, logUiAction, collectSelectionLayoutLogContext } from '../logging.js';
import { t } from '../i18n.js';
import {
  renderTagSearchResults, isGlobalSearchActive, renderSidebar, renderMediaFilter,
  loadItemsPreservingDepth, isMobileViewport, renderLibraryEmptyState, syncSearchOptionsControl,
} from './sidebar.js';
import {
  toggleSelect, selectOnly, applySelectionChange, scheduleCharacterTagSuggestions,
  executeBundleSelectedItems, classifyItems,
} from './editbar.js';
import { pushUndoAction } from '../undo.js';
import { openLightbox } from './lightbox_lazy.js';
import { openArchiveModal } from './archive_modal_lazy.js';
import { selectArtist } from '../router.js';

const SELECTION_MARQUEE_THRESHOLD_PX = 10;
const CARD_DRAG_MARQUEE_THRESHOLD_PX = 20;
export const MARQUEE_AUTOSCROLL_EDGE_PX = 48;
const MARQUEE_AUTOSCROLL_MIN_SPEED = 4;
const MARQUEE_AUTOSCROLL_MAX_SPEED = 24;
const MAX_IMAGE_LOADS_DESKTOP = 6;
const MAX_IMAGE_LOADS_MOBILE = 4;
const IMAGE_OBSERVER_ROOT_MARGIN = '480px';
const IMAGE_LOAD_TIMEOUT_MS = 12000;
const MAX_GIF_ASPECT_PROBES = 3;
const MAX_VIDEO_PREVIEW_LOADS = 1;
const VIDEO_PREVIEW_HOVER_DELAY_MS = 250;
const VIDEO_PREVIEW_LOAD_TIMEOUT_MS = 8000;
const IMAGE_PREVIEW_MAX_EDGE = 512;
const IMAGE_PRIORITY_HIGH_COUNT = 12;
const READER_BOOK_ICON_HTML =
  '<span class="btn-glyph" aria-hidden="true"><svg viewBox="0 0 24 24" width="16" height="16"'
  + ' fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">'
  + '<path d="M2 5.5A2.5 2.5 0 0 1 4.5 3H12v18H4.5A2.5 2.5 0 0 1 2 18.5v-13Z"></path>'
  + '<path d="M22 5.5A2.5 2.5 0 0 0 19.5 3H12v18h7.5a2.5 2.5 0 0 0 2.5-2.5v-13Z"></path></svg></span>';

let activeVideoPreviewLoads = 0;
const pendingVideoPreviews = [];
let videoPreviewObserver = null;
let intersectingVideoPreviews = new WeakSet();
let activeImageLoads = 0;
const pendingImageLoads = [];
let imageObserver = null;
let intersectingImages = new WeakSet();
let gifAspectObserver = null;
const pendingGifAspectProbes = [];
const activeGifAspectProbes = new Map();
let activeGifAspectProbeCount = 0;

let itemByIdMemo = { source: null, len: 0, map: null };
let gridContentRevision = 0;
let gridIndexedEl = null;
let gridIndexedRev = -1;
let gridCardList = [];
let gridCardById = new Map();
let gridCardIdsRev = -1;
let gridCardIdsCache = null;
let renderedSelectedIds = new Set();
let lastJustifiedLayout = {
  grid: null, width: 0, targetHeight: 0, mobileColumns: undefined, count: 0, revision: -1,
};

let virtualRows = [];
let virtualRowOffsets = [];
let virtualItemToRow = new Map();
let virtualGridEl = null;
let virtualActive = false;
let virtualWindowRange = { start: 0, end: -1 };
let virtualizedCount = 0;
let virtualScrollRaf = 0;
let virtualScrollBoundEl = null;
let virtualWindowScrollBound = false;
let lastIncrementalRelayoutStats = {
  incremental: false, preservedRowCount: 0, recomputedRowCount: 0, startItemIndex: 0,
};
let activeCardRenderCtx = null;
const cachedCardIcons = new Map();
let activeSidebarDragOverEl = null;
let justifiedResizeTimer = 0;

function currentMaxImageLoads() {
  return (typeof window !== 'undefined' && window.innerWidth <= 768)
    ? MAX_IMAGE_LOADS_MOBILE
    : MAX_IMAGE_LOADS_DESKTOP;
}

function clearElTimer(el, key) {
  if (!el?.dataset?.[key]) return;
  clearTimeout(Number(el.dataset[key]));
  delete el.dataset[key];
}

function consumeSuppressedClick(e) {
  if (!state.suppressNextGridClick) return false;
  state.suppressNextGridClick = false;
  e?.preventDefault?.();
  return true;
}

export function itemsByIdMap() {
  const items = state.allItems || [];
  if (itemByIdMemo.source === items && itemByIdMemo.map) {
    if (items.length > itemByIdMemo.len) {
      for (let i = itemByIdMemo.len; i < items.length; i += 1) {
        const item = items[i];
        if (item && item.id != null) itemByIdMemo.map.set(Number(item.id), item);
      }
      itemByIdMemo.len = items.length;
      return itemByIdMemo.map;
    }
    if (items.length === itemByIdMemo.len) return itemByIdMemo.map;
  }
  itemByIdMemo = {
    source: items,
    len: items.length,
    map: new Map(items.map(item => [Number(item.id), item])),
  };
  return itemByIdMemo.map;
}

function resetVirtualJustifiedState() {
  if (virtualScrollRaf && typeof cancelAnimationFrame === 'function') {
    cancelAnimationFrame(virtualScrollRaf);
  }
  virtualScrollRaf = 0;
  virtualRows = [];
  virtualRowOffsets = [];
  virtualItemToRow = new Map();
  virtualGridEl = null;
  virtualActive = false;
  virtualWindowRange = { start: 0, end: -1 };
  virtualizedCount = 0;
}

function collectMaterializedVirtualCards() {
  const cards = [];
  for (const entry of virtualRows) {
    if (!entry?.materialized || !entry.rowEl?.children) continue;
    for (const card of entry.rowEl.children) {
      if (card?.dataset?.id != null) cards.push(card);
    }
  }
  return cards;
}

function rebuildVirtualItemIndex() {
  const map = new Map();
  for (let r = 0; r < virtualRows.length; r += 1) {
    const entry = virtualRows[r];
    if (!entry) continue;
    entry.rowIndex = r;
    if (entry.rowEl?.dataset) entry.rowEl.dataset.vrowIdx = String(r);
    for (const cell of entry.rowData?.items || []) {
      const idNum = Number(cell?.item?.id);
      if (Number.isFinite(idNum)) map.set(idNum, r);
    }
  }
  virtualItemToRow = map;
}

function resetThumbNode(img, { unobserve = false, removeFromQueue = false, clearLoaded = false } = {}) {
  if (!img) return;
  if (img.dataset?.imageLoading === '1') {
    activeImageLoads = Math.max(0, activeImageLoads - 1);
  }
  clearElTimer(img, 'imageLoadTimer');
  img.onload = null;
  img.onerror = null;
  if (unobserve && typeof imageObserver?.unobserve === 'function') {
    try { imageObserver.unobserve(img); } catch (_) {}
  }
  intersectingImages.delete(img);
  if (removeFromQueue) {
    const idx = pendingImageLoads.indexOf(img);
    if (idx >= 0) pendingImageLoads.splice(idx, 1);
  }
  if (img.dataset) {
    if (!img.dataset.src && img.dataset.imageSource) img.dataset.src = img.dataset.imageSource;
    delete img.dataset.imageLoading;
    delete img.dataset.imageQueued;
    delete img.dataset.imageObserved;
    if (clearLoaded) delete img.dataset.imageLoaded;
  }
  img.classList?.remove('loading');
  img.removeAttribute?.('src');
}

function resetVideoNode(video, { unobserve = false, removeFromQueue = false, clearReady = false } = {}) {
  if (!video) return;
  clearElTimer(video, 'previewTimer');
  clearElTimer(video, 'previewLoadTimer');
  video.onload = null;
  video.onerror = null;
  if (unobserve && typeof videoPreviewObserver?.unobserve === 'function') {
    try { videoPreviewObserver.unobserve(video); } catch (_) {}
  }
  if (removeFromQueue) {
    const idx = pendingVideoPreviews.indexOf(video);
    if (idx >= 0) pendingVideoPreviews.splice(idx, 1);
  }
  if (video.dataset) {
    delete video.dataset.loading;
    delete video.dataset.previewObserved;
    delete video.dataset.loaded;
  }
  if (clearReady) video.classList?.remove('ready', 'loading');
  video.removeAttribute?.('src');
}

function releaseRowMediaNodes(rowEl) {
  if (!rowEl || typeof rowEl.querySelectorAll !== 'function') return;
  for (const img of rowEl.querySelectorAll('.thumb')) {
    resetThumbNode(img, { unobserve: true, removeFromQueue: true, clearLoaded: true });
  }
  for (const video of rowEl.querySelectorAll('.video-thumb')) {
    resetVideoNode(video, { unobserve: true, removeFromQueue: true });
  }
  for (const gif of rowEl.querySelectorAll('.gif-thumb')) gif?.removeAttribute?.('src');
  if (typeof gifAspectObserver?.unobserve === 'function') {
    for (const card of rowEl.querySelectorAll('.gif-card')) {
      try { gifAspectObserver.unobserve(card); } catch (_) {}
    }
  }
  pumpImageLoadQueue();
}

function evictVirtualRow(entry) {
  if (!entry?.materialized || !entry.rowEl) return false;
  const measured = Number(entry.rowEl.offsetHeight || entry.rowEl.getBoundingClientRect?.().height || 0);
  if (Number.isFinite(measured) && measured > 0) {
    entry.height = Math.round(measured);
    entry.measuredHeight = entry.height;
    entry.measured = true;
  }
  releaseRowMediaNodes(entry.rowEl);
  const hPx = `${Math.round(entry.height)}px`;
  entry.rowEl.style.height = hPx;
  entry.rowEl.style.minHeight = hPx;
  if (entry.rowEl.dataset) entry.rowEl.dataset.virtualized = '1';
  entry.rowEl.classList?.add('jrow-virtualized');
  entry.rowEl.replaceChildren();
  entry.materialized = false;
  virtualizedCount += 1;
  const cells = entry.rowData?.items || [];
  for (let c = 0; c < cells.length; c += 1) {
    const idNum = Number(cells[c]?.item?.id);
    if (Number.isFinite(idNum)) {
      gridCardById.delete(idNum);
      renderedSelectedIds.delete(idNum);
    }
    const slotIdx = entry.startItemIdx + c;
    if (slotIdx >= 0 && slotIdx < gridCardList.length) gridCardList[slotIdx] = null;
  }
  return true;
}

function applyJustifiedCardSize(node, wStr, hStr) {
  if (node.__jw !== wStr || node.style.width !== wStr) {
    node.style.width = wStr;
    node.__jw = wStr;
  }
  if (node.__jh !== hStr || !node.style.getPropertyValue?.('--jh')) {
    node.style.setProperty?.('--jh', hStr);
    node.__jh = hStr;
  }
}

function materializeVirtualRow(entry, grid) {
  if (!entry || entry.materialized || !entry.rowEl) return [];
  const cells = entry.rowData?.items || [];
  if (cells.length === 0) {
    entry.materialized = true;
    virtualizedCount = Math.max(0, virtualizedCount - 1);
    return [];
  }
  const renderCtx = createCardRenderCtx();
  const itemMap = itemsByIdMap();
  const freshEntries = cells.map((cell, c) => {
    const latest = itemMap.get(Number(cell.item.id)) || cell.item;
    cell.item = latest;
    return cardEntry(latest, entry.startItemIdx + c, renderCtx);
  });
  const nodesById = new Map();
  parseCardNodesBatch(freshEntries, nodesById);
  const hStr = `${Math.round(entry.rowData.height)}px`;
  const fragment = document.createDocumentFragment();
  const rebuiltCards = [];
  for (let c = 0; c < cells.length; c += 1) {
    const cell = cells[c];
    const node = nodesById.get(String(cell.item.id));
    if (!node) continue;
    applyJustifiedCardSize(node, `${Math.round(cell.width)}px`, hStr);
    fragment.appendChild(node);
    rebuiltCards.push(node);
    const idNum = Number(cell.item.id);
    if (Number.isFinite(idNum)) {
      gridCardById.set(idNum, node);
      if (node.classList?.contains('selected')) renderedSelectedIds.add(idNum);
    }
    const slotIdx = entry.startItemIdx + c;
    if (slotIdx >= 0 && slotIdx < gridCardList.length) gridCardList[slotIdx] = node;
  }
  entry.rowEl.replaceChildren(fragment);
  entry.rowEl.style.height = '';
  entry.rowEl.style.minHeight = '';
  if (entry.rowEl.dataset) delete entry.rowEl.dataset.virtualized;
  entry.rowEl.classList?.remove('jrow-virtualized');
  entry.materialized = true;
  virtualizedCount = Math.max(0, virtualizedCount - 1);
  if (rebuiltCards.length > 0) {
    syncSelectedCards(grid, rebuiltCards);
    observeImages(rebuiltCards);
    observeVideoPreviews(rebuiltCards);
  }
  return rebuiltCards;
}

function materializeVirtualRowForItemIndex(itemIdx) {
  const grid = $('#grid');
  if (!virtualActive || !grid || virtualGridEl !== grid || virtualRows.length === 0) return null;
  let lo = 0;
  let hi = virtualRows.length - 1;
  while (lo <= hi) {
    const mid = (lo + hi) >>> 1;
    const entry = virtualRows[mid];
    const start = entry.startItemIdx;
    const end = start + (entry.rowData?.items?.length || 0) - 1;
    if (itemIdx < start) hi = mid - 1;
    else if (itemIdx > end) lo = mid + 1;
    else {
      if (!entry.materialized) materializeVirtualRow(entry, grid);
      return entry.rowEl?.children?.[itemIdx - start] || null;
    }
  }
  return null;
}

function materializeVirtualRowForItemId(itemId) {
  const grid = $('#grid');
  if (!virtualActive || !grid || virtualGridEl !== grid) return null;
  const rowIndex = virtualItemToRow.get(Number(itemId));
  const entry = rowIndex != null ? virtualRows[rowIndex] : null;
  if (!entry) return null;
  if (!entry.materialized) materializeVirtualRow(entry, grid);
  return gridCardById.get(Number(itemId)) || null;
}

function bindVirtualScrollListeners() {
  const onScroll = () => {
    if (virtualActive) scheduleVirtualJustifiedWindow({ force: true });
  };
  const container = $('#gridContainer');
  if (container && virtualScrollBoundEl !== container) {
    virtualScrollBoundEl = container;
    container.addEventListener('scroll', onScroll, { passive: true });
  }
  if (!virtualWindowScrollBound && typeof window?.addEventListener === 'function') {
    virtualWindowScrollBound = true;
    window.addEventListener('scroll', onScroll, { passive: true });
  }
}

export function scheduleVirtualJustifiedWindow(options = {}) {
  if (!virtualActive || virtualRows.length < VIRTUAL_ROW_THRESHOLD || virtualScrollRaf) return;
  const run = () => {
    virtualScrollRaf = 0;
    syncVirtualJustifiedWindow(options);
  };
  if (typeof requestAnimationFrame === 'function') virtualScrollRaf = requestAnimationFrame(run);
  else run();
}

export function syncVirtualJustifiedWindow(options = {}) {
  const grid = $('#grid');
  if (!virtualActive || !grid || virtualGridEl !== grid || virtualRows.length < VIRTUAL_ROW_THRESHOLD) {
    return {
      active: false,
      start: 0,
      end: Math.max(-1, virtualRows.length - 1),
      materialized: virtualRows.length,
      virtualized: 0,
      totalRows: virtualRows.length,
    };
  }
  const overscan = Number.isFinite(Number(options.overscanPx))
    ? Math.max(0, Number(options.overscanPx))
    : VIRTUAL_ROW_OVERSCAN_PX;
  for (const entry of virtualRows) {
    if (!entry?.materialized || !entry.rowEl) continue;
    const h = Number(entry.rowEl.offsetHeight || 0);
    if (Number.isFinite(h) && h > 0) {
      entry.height = Math.round(h);
      entry.measuredHeight = entry.height;
      entry.measured = true;
    }
  }
  const { offsets } = computeRowOffsets(virtualRows, { rowGap: JUSTIFIED_ROW_GAP_PX });
  virtualRowOffsets = offsets;

  let viewportTop = 0;
  let viewportBottom = Number(typeof window !== 'undefined' ? window.innerHeight : 900) || 900;
  if (Number.isFinite(Number(options.viewportTop)) && Number.isFinite(Number(options.viewportBottom))) {
    viewportTop = Math.max(0, Number(options.viewportTop));
    viewportBottom = Math.max(viewportTop, Number(options.viewportBottom));
  } else {
    const container = $('#gridContainer');
    if (container) {
      const containerScrollable = (container.scrollHeight || 0) > (container.clientHeight || 0) + 1;
      if (containerScrollable || (container.scrollTop || 0) > 0) {
        viewportTop = Math.max(0, (container.scrollTop || 0) - Number(grid.offsetTop || 0));
        viewportBottom = viewportTop + (container.clientHeight || viewportBottom);
      } else {
        const docScroller = document.scrollingElement || document.documentElement;
        viewportTop = Math.max(0, Number(window.scrollY ?? docScroller?.scrollTop ?? 0));
        viewportBottom += viewportTop;
      }
    }
  }

  let { start, end } = computeVisibleRowWindow(offsets, viewportTop, viewportBottom, overscan);
  if (start > end && virtualRows.length > 0) {
    start = Math.min(virtualRows.length - 1, Math.max(0, start));
    end = start;
  }
  for (let r = 0; r < virtualRows.length; r += 1) {
    const entry = virtualRows[r];
    if (!entry) continue;
    const inWindow = r >= start && r <= end;
    if (inWindow && !entry.materialized) materializeVirtualRow(entry, grid);
    else if (!inWindow && entry.materialized) evictVirtualRow(entry);
  }
  virtualWindowRange = { start, end };
  return {
    active: true,
    start,
    end,
    materialized: virtualRows.length - virtualizedCount,
    virtualized: virtualizedCount,
    totalRows: virtualRows.length,
  };
}

export function getVirtualJustifiedState() {
  return {
    active: virtualActive,
    totalRows: virtualRows.length,
    materializedRows: virtualRows.length - virtualizedCount,
    virtualizedRows: virtualizedCount,
    windowStart: virtualWindowRange.start,
    windowEnd: virtualWindowRange.end,
    lastIncrementalRelayout: { ...lastIncrementalRelayoutStats },
  };
}

function bumpGridContentRevision() {
  gridContentRevision += 1;
  gridCardIdsRev = -1;
  gridCardIdsCache = null;
}

function resetLastJustifiedLayout() {
  lastJustifiedLayout = {
    grid: null, width: 0, targetHeight: 0, mobileColumns: undefined, count: 0, revision: -1,
  };
}

function clearGridCardIndex() {
  gridIndexedEl = null;
  gridIndexedRev = -1;
  gridCardList = [];
  gridCardById = new Map();
  gridCardIdsRev = -1;
  gridCardIdsCache = null;
  renderedSelectedIds.clear();
  resetLastJustifiedLayout();
  resetVirtualJustifiedState();
}

function setGridCardIndex(grid, cards) {
  gridIndexedEl = grid;
  gridIndexedRev = gridContentRevision;
  gridCardList = cards;
  const byId = new Map();
  const nextSelected = new Set();
  for (const card of cards) {
    const cid = card?.dataset?.id != null ? Number(card.dataset.id) : NaN;
    if (!Number.isFinite(cid)) continue;
    byId.set(cid, card);
    if (card.classList?.contains('selected')) nextSelected.add(cid);
  }
  gridCardById = byId;
  renderedSelectedIds = nextSelected;
}

function appendGridCardIndex(grid, appendedCards, carriedCount = 0) {
  if (!grid || gridIndexedEl !== grid || gridIndexedRev !== gridContentRevision - 1) {
    setGridCardIndex(grid, collectCardsFromNodes(grid?.children));
    return;
  }
  if (carriedCount > 0 && gridCardList.length >= carriedCount) {
    gridCardList.length -= carriedCount;
  }
  for (const card of appendedCards) {
    if (!card?.dataset || card.dataset.id == null) continue;
    const cid = Number(card.dataset.id);
    gridCardList.push(card);
    if (Number.isFinite(cid)) {
      gridCardById.set(cid, card);
      if (card.classList?.contains('selected')) renderedSelectedIds.add(cid);
    }
  }
  gridIndexedRev = gridContentRevision;
}

function collectCardsFromNodes(nodes) {
  if (!nodes || !nodes.length) return [];
  const cards = [];
  for (let i = 0; i < nodes.length; i += 1) {
    const node = nodes[i];
    if (!node) continue;
    if (node.classList?.contains('jrow') && node.children) {
      for (let j = 0; j < node.children.length; j += 1) {
        const child = node.children[j];
        if (child?.dataset?.id != null) cards.push(child);
      }
    } else if (node.dataset?.id != null) {
      cards.push(node);
    }
  }
  return cards;
}

function hasLiveGridCardIndex(grid = $('#grid')) {
  if (!grid || gridIndexedEl !== grid || gridIndexedRev !== gridContentRevision) return false;
  if (virtualActive && virtualGridEl === grid && virtualRows.length > 0) {
    return virtualRows[0]?.rowEl?.isConnected !== false;
  }
  return Boolean(gridCardList.length > 0 && gridCardList[0]?.isConnected !== false);
}

function getGridCards(grid = $('#grid')) {
  if (hasLiveGridCardIndex(grid)) {
    return (virtualActive && virtualGridEl === grid && virtualizedCount > 0)
      ? collectMaterializedVirtualCards()
      : gridCardList;
  }
  return [...$$('#grid .card[data-id]')];
}

function getGridCardById(id, grid = $('#grid')) {
  if (!hasLiveGridCardIndex(grid)) return null;
  const card = gridCardById.get(Number(id));
  return card && card.isConnected !== false ? card : null;
}

export function syncSelectedCards(root = $('#grid'), cards = null, changedIds = null) {
  const applyCardSelectedState = (card, selected, cid = null) => {
    card.classList.toggle('selected', selected);
    let chk = card.__checkEl;
    if (chk === undefined) {
      const first = card.firstElementChild || card.children?.[0] || null;
      chk = first?.classList?.contains('check')
        ? first
        : (typeof card.querySelector === 'function' ? card.querySelector('.check') : null);
      if (chk) card.__checkEl = chk;
    }
    if (chk) {
      chk.classList.toggle('visible', selected);
      chk.classList.toggle('checked', selected);
      chk.setAttribute?.('aria-checked', selected ? 'true' : 'false');
    }
    const idNum = cid != null ? cid : Number(card.dataset?.id);
    if (Number.isFinite(idNum)) {
      if (selected) renderedSelectedIds.add(idNum);
      else renderedSelectedIds.delete(idNum);
    }
  };
  if (Array.isArray(cards)) {
    if (cards.length === 0) return;
    if (state.selectedIds.size === 0) {
      const hasSelected = cards.some(card => {
        if (!card) return false;
        if (card.classList?.contains('selected')) return true;
        const first = card.firstElementChild || card.children?.[0] || null;
        return Boolean(first?.classList && (first.classList.contains('visible') || first.classList.contains('checked')));
      });
      if (!hasSelected) return;
    }
    for (const card of cards) {
      if (!card?.dataset || card.dataset.id == null) continue;
      const cid = Number(card.dataset.id);
      applyCardSelectedState(card, state.selectedIds.has(cid), cid);
    }
    return;
  }
  const scope = root || document;
  const liveIndexed = hasLiveGridCardIndex(scope);
  if (Array.isArray(changedIds)) {
    if (changedIds.length === 0) return;
    if (liveIndexed) {
      const allCleared = state.selectedIds.size === 0;
      for (const raw of changedIds) {
        const cid = Number(raw);
        const card = gridCardById.get(cid);
        if (card) applyCardSelectedState(card, allCleared ? false : state.selectedIds.has(cid), cid);
      }
      return;
    }
    if (typeof scope.querySelector === 'function' && changedIds.length <= 200) {
      let allMatched = true;
      for (const raw of changedIds) {
        const cid = Number(raw);
        const card = scope.querySelector(`.card[data-id="${cid}"]`);
        if (!card) {
          allMatched = false;
          break;
        }
        applyCardSelectedState(card, state.selectedIds.has(cid), cid);
      }
      if (allMatched) return;
    }
  }
  if (liveIndexed) {
    if (state.selectedIds.size === 0 && renderedSelectedIds.size === 0) return;
    for (const cid of Array.from(renderedSelectedIds)) {
      if (!state.selectedIds.has(cid)) {
        const card = gridCardById.get(cid);
        if (card) applyCardSelectedState(card, false, cid);
        else renderedSelectedIds.delete(cid);
      }
    }
    for (const rawId of state.selectedIds) {
      const cid = Number(rawId);
      if (!renderedSelectedIds.has(cid)) {
        const card = gridCardById.get(cid);
        if (card) applyCardSelectedState(card, true, cid);
      }
    }
    return;
  }
  if (!scope.querySelectorAll) return;
  if (
    state.selectedIds.size === 0
    && typeof scope.querySelector === 'function'
    && !scope.querySelector('.card.selected, .check.visible, .check.checked')
  ) {
    return;
  }
  scope.querySelectorAll('.card[data-id]').forEach(card => {
    const cid = Number(card.dataset.id);
    applyCardSelectedState(card, state.selectedIds.has(cid), cid);
  });
}

function justifiedOptions() {
  const mobile = window.innerWidth <= 768;
  return { mobile, mobileColumns: mobile ? state.mobileColumns : undefined };
}

function isJustifiedTarget(duplicatesOnly) {
  if (duplicatesOnly || state.view === 'list') return false;
  if (justifiedOptions().mobile && state.mobileColumns !== 1) return false;
  return true;
}

function justifiedTargetRowHeight() {
  return justifiedRowHeight(state.view === 'compact' ? 'compact' : 'grid', justifiedOptions());
}

function gridViewportWidth(grid) {
  return grid.clientWidth || ($('#gridContainer') || {}).clientWidth || window.innerWidth;
}

function matchesLastJustifiedLayout(grid, width, targetHeight, opts) {
  return Boolean(
    lastJustifiedLayout.grid === grid
    && lastJustifiedLayout.width === width
    && lastJustifiedLayout.targetHeight === targetHeight
    && lastJustifiedLayout.mobileColumns === opts.mobileColumns
  );
}

function snapshotItemFields(item, globalSearch) {
  const tags = Array.isArray(item.tags) ? item.tags : null;
  const tagNames = tags && tags.length > 0 ? tags.map(tg => (tg ? (tg.name || '') : '')) : null;
  return {
    id: item.id,
    file_name: item.file_name || '',
    file_path: item.file_path || '',
    file_size: item.file_size || 0,
    file_mtime: item.file_mtime || item.mtime || 0,
    media_type: item.media_type || '',
    is_archive: Boolean(item.is_archive),
    favorite: Boolean(item.favorite),
    display_date: item.display_date || item.date || '',
    manual_date: item.manual_date || '',
    width: item.width || 0,
    height: item.height || 0,
    stack_id: item.stack_id || 0,
    stack_count: Number(item.stack_count || 0),
    stars: Number(item.stars || 0),
    globalSearch: Boolean(globalSearch),
    artist_id: globalSearch ? (item.artist_id || '') : '',
    artist_name: globalSearch ? (item.artist_name || '') : '',
    tagNames,
  };
}

function itemMatchesSnapshot(snap, item, globalSearch) {
  if (!snap) return false;
  if (
    snap.id !== item.id
    || snap.file_name !== (item.file_name || '')
    || snap.file_path !== (item.file_path || '')
    || snap.file_size !== (item.file_size || 0)
    || snap.file_mtime !== (item.file_mtime || item.mtime || 0)
    || snap.media_type !== (item.media_type || '')
    || snap.is_archive !== Boolean(item.is_archive)
    || snap.favorite !== Boolean(item.favorite)
    || snap.display_date !== (item.display_date || item.date || '')
    || snap.manual_date !== (item.manual_date || '')
    || snap.width !== (item.width || 0)
    || snap.height !== (item.height || 0)
    || snap.stack_id !== (item.stack_id || 0)
    || snap.stack_count !== Number(item.stack_count || 0)
    || snap.stars !== Number(item.stars || 0)
    || snap.globalSearch !== Boolean(globalSearch)
  ) {
    return false;
  }
  if (globalSearch && (snap.artist_id !== (item.artist_id || '') || snap.artist_name !== (item.artist_name || ''))) {
    return false;
  }
  const tags = Array.isArray(item.tags) ? item.tags : null;
  const prevTags = snap.tagNames;
  const nextLen = tags ? tags.length : 0;
  if (nextLen !== (prevTags ? prevTags.length : 0)) return false;
  for (let i = 0; i < nextLen; i += 1) {
    if (prevTags[i] !== (tags[i] ? (tags[i].name || '') : '')) return false;
  }
  return true;
}

function buildCardWithCtx(item, idx, ctx = null) {
  const renderCtx = ctx || createCardRenderCtx();
  const prevCtx = activeCardRenderCtx;
  activeCardRenderCtx = renderCtx;
  try {
    return { plain: buildItemCardHtml(item, idx, renderCtx), renderCtx };
  } finally {
    activeCardRenderCtx = prevCtx;
  }
}

function cardEntry(item, idx, ctx = null) {
  const { plain, renderCtx } = buildCardWithCtx(item, idx, ctx);
  const key = itemCardRenderKey(plain);
  return {
    item,
    idx,
    key,
    itemSnap: snapshotItemFields(item, renderCtx.globalSearch),
    html: plain.replace(`data-id="${item.id}"`, `data-id="${item.id}" data-rk="${key}"`),
  };
}

function collectGridCards(grid) {
  const list = hasLiveGridCardIndex(grid) ? gridCardList : collectCardsFromNodes(grid?.children);
  const byId = new Map();
  for (const card of list) {
    if (card?.dataset?.id) byId.set(card.dataset.id, card);
  }
  return byId;
}

function buildJustifiedRowElement(row, rowIndex, resolveNode, orderedCards) {
  const rowDiv = document.createElement('div');
  rowDiv.className = 'jrow';
  if (rowDiv.dataset) rowDiv.dataset.vrowIdx = String(rowIndex);
  if (row.trailing || row.single) rowDiv.dataset.trailing = '1';
  const hStr = `${Math.round(row.height)}px`;
  for (const cell of row.items) {
    const node = resolveNode(String(cell.item.id), cell);
    if (!node) continue;
    applyJustifiedCardSize(node, `${Math.round(cell.width)}px`, hStr);
    rowDiv.appendChild(node);
    orderedCards.push(node);
  }
  return rowDiv;
}

function makeVirtualRowEntry(row, rowIndex, rowEl, startItemIdx) {
  return {
    rowIndex,
    rowEl,
    rowData: row,
    startItemIdx,
    height: estimateRowHeightPx(row),
    measuredHeight: 0,
    measured: false,
    materialized: true,
  };
}

function syncVirtualActivation(grid, { fromAppend = false } = {}) {
  virtualGridEl = grid;
  virtualActive = virtualRows.length >= VIRTUAL_ROW_THRESHOLD;
  if (virtualActive) {
    bindVirtualScrollListeners();
    if (fromAppend || Number(virtualRows[0]?.rowEl?.offsetHeight || 0) > 0) {
      scheduleVirtualJustifiedWindow();
    }
  } else {
    virtualWindowRange = { start: 0, end: Math.max(-1, virtualRows.length - 1) };
  }
}

function applyJustifiedRows(grid, items, resolveNode, gridWidth, mode, startItemIdxOffset = 0) {
  const opts = justifiedOptions();
  const targetHeight = justifiedTargetRowHeight();
  const width = gridWidth || gridViewportWidth(grid);
  const rows = computeJustifiedRows(items, width, targetHeight, opts);
  const fragment = document.createDocumentFragment();
  const orderedCards = [];
  const baseRowIndex = mode === 'append' ? virtualRows.length : 0;
  const newVirtualEntries = new Array(rows.length);
  let itemCursor = mode === 'append' ? startItemIdxOffset : 0;
  for (let r = 0; r < rows.length; r += 1) {
    const row = rows[r];
    const rowDiv = buildJustifiedRowElement(row, baseRowIndex + r, resolveNode, orderedCards);
    fragment.appendChild(rowDiv);
    newVirtualEntries[r] = makeVirtualRowEntry(row, baseRowIndex + r, rowDiv, itemCursor);
    itemCursor += row.items.length;
  }
  const rowNodes = Array.from(fragment.children || []);
  if (mode === 'append') {
    grid.appendChild(fragment);
    virtualRows.push(...newVirtualEntries);
    rebuildVirtualItemIndex();
    syncVirtualActivation(grid, { fromAppend: true });
  } else {
    resetVirtualJustifiedState();
    grid.replaceChildren(fragment);
    setGridCardIndex(grid, orderedCards);
    virtualRows = newVirtualEntries;
    rebuildVirtualItemIndex();
    syncVirtualActivation(grid, { fromAppend: false });
    lastIncrementalRelayoutStats = {
      incremental: false, preservedRowCount: 0, recomputedRowCount: rows.length, startItemIndex: 0,
    };
  }
  lastJustifiedLayout = {
    grid,
    width,
    targetHeight,
    mobileColumns: opts.mobileColumns,
    count: mode === 'append' ? gridCardList.length : items.length,
    revision: gridContentRevision,
  };
  return rowNodes;
}

function parseCardNodesBatch(entries, targetMap) {
  if (!entries.length) return;
  const template = document.createElement('template');
  template.innerHTML = entries.map(e => e.html).join('');
  const children = template.content?.children;
  if (children && children.length === entries.length) {
    const parsed = Array.from(children);
    for (let i = 0; i < parsed.length; i += 1) {
      if (entries[i].itemSnap) parsed[i].__itemSnap = entries[i].itemSnap;
      targetMap.set(String(entries[i].item.id), parsed[i]);
    }
    return;
  }
  for (const entry of entries) {
    template.innerHTML = entry.html;
    const node = template.content.firstElementChild;
    if (node) {
      if (entry.itemSnap) node.__itemSnap = entry.itemSnap;
      targetMap.set(String(entry.item.id), node);
    }
  }
}

function reconcileCardNodes(items, previousById, renderCtx, { clearJustified = false, checkOrder = false } = {}) {
  const globalSearch = renderCtx.globalSearch;
  const nodesById = new Map();
  const freshEntries = [];
  let allReusedInSameOrder = checkOrder;
  for (let i = 0; i < items.length; i += 1) {
    const item = items[i];
    const id = String(item.id);
    const previous = previousById ? previousById.get(id) : null;
    if (previous && itemMatchesSnapshot(previous.__itemSnap, item, globalSearch)) {
      if (previous.dataset.idx !== String(i)) previous.dataset.idx = String(i);
      if (clearJustified) clearJustifiedInlineSizes(previous);
      nodesById.set(id, previous);
      if (allReusedInSameOrder && gridCardList[i] !== previous) allReusedInSameOrder = false;
      continue;
    }
    const entry = cardEntry(item, i, renderCtx);
    if (previous && previous.dataset.rk === entry.key) {
      if (previous.dataset.idx !== String(i)) previous.dataset.idx = String(i);
      previous.__itemSnap = entry.itemSnap;
      if (clearJustified) clearJustifiedInlineSizes(previous);
      nodesById.set(id, previous);
      if (allReusedInSameOrder && gridCardList[i] !== previous) allReusedInSameOrder = false;
    } else {
      allReusedInSameOrder = false;
      freshEntries.push(entry);
    }
  }
  return { nodesById, freshEntries, allReusedInSameOrder };
}

function justifyReplace(grid, items, previousById) {
  const renderCtx = createCardRenderCtx();
  const firstChild = grid.firstElementChild || grid.children?.[0] || null;
  const hasJrowTree = Boolean(firstChild?.classList?.contains('jrow'));
  const checkOrder = Boolean(
    hasJrowTree
    && previousById
    && gridIndexedEl === grid
    && gridCardList.length === items.length
    && grid.childElementCount > 0
  );
  const { nodesById, freshEntries, allReusedInSameOrder } = reconcileCardNodes(
    items, previousById, renderCtx, { checkOrder }
  );
  const opts = justifiedOptions();
  const targetHeight = justifiedTargetRowHeight();
  const width = gridViewportWidth(grid);
  const sameLayoutMetrics = matchesLastJustifiedLayout(grid, width, targetHeight, opts);
  if (
    allReusedInSameOrder
    && freshEntries.length === 0
    && sameLayoutMetrics
    && lastJustifiedLayout.count === items.length
  ) {
    gridIndexedRev = gridContentRevision;
    lastJustifiedLayout.revision = gridContentRevision;
    return Array.from(grid.children || []);
  }
  parseCardNodesBatch(freshEntries, nodesById);

  if (hasJrowTree && sameLayoutMetrics && virtualGridEl === grid && virtualRows.length > 0 && items.length > 0) {
    const firstDirtyItemIndex = freshEntries.length > 0 ? freshEntries[0].idx : items.length;
    const inc = recomputeJustifiedRowsIncremental(
      virtualRows.map(e => e.rowData),
      items,
      width,
      targetHeight,
      { ...opts, maxPreserveItemIndex: firstDirtyItemIndex }
    );
    if (inc.preservedRowCount > 0) {
      const keptRows = virtualRows.slice(0, inc.preservedRowCount);
      const removedRows = virtualRows.slice(inc.preservedRowCount);
      const suffixRowDatas = inc.rows.slice(inc.preservedRowCount);
      const suffixItemIds = new Set();
      for (let i = inc.startItemIndex; i < items.length; i += 1) suffixItemIds.add(String(items[i].id));
      for (const oldEntry of removedRows) {
        if (!oldEntry) continue;
        if (!oldEntry.materialized) {
          virtualizedCount = Math.max(0, virtualizedCount - 1);
        } else if (oldEntry.rowEl) {
          for (const kid of Array.from(oldEntry.rowEl.children || [])) {
            if (kid?.dataset && !suffixItemIds.has(String(kid.dataset.id))) releaseRowMediaNodes(kid);
          }
        }
        oldEntry.rowEl?.remove?.();
      }
      const suffixOrderedCards = [];
      const fragment = document.createDocumentFragment();
      const suffixVirtualEntries = new Array(suffixRowDatas.length);
      let cursor = inc.startItemIndex;
      for (let r = 0; r < suffixRowDatas.length; r += 1) {
        const rowData = suffixRowDatas[r];
        const rowIdx = inc.preservedRowCount + r;
        const rowDiv = buildJustifiedRowElement(rowData, rowIdx, id => nodesById.get(id) || null, suffixOrderedCards);
        fragment.appendChild(rowDiv);
        suffixVirtualEntries[r] = makeVirtualRowEntry(rowData, rowIdx, rowDiv, cursor);
        cursor += rowData.items.length;
      }
      grid.appendChild(fragment);
      virtualRows = keptRows.concat(suffixVirtualEntries);
      rebuildVirtualItemIndex();

      const nextCardList = new Array(items.length).fill(null);
      const nextById = new Map();
      const nextSelected = new Set();
      for (const entry of virtualRows) {
        if (!entry?.materialized || !entry.rowEl?.children) continue;
        const kids = entry.rowEl.children;
        for (let c = 0; c < kids.length; c += 1) {
          const card = kids[c];
          const slot = entry.startItemIdx + c;
          if (slot >= 0 && slot < nextCardList.length) nextCardList[slot] = card;
          const cid = Number(card?.dataset?.id);
          if (Number.isFinite(cid)) {
            nextById.set(cid, card);
            if (card.classList?.contains('selected')) nextSelected.add(cid);
          }
        }
      }
      gridIndexedEl = grid;
      gridIndexedRev = gridContentRevision;
      gridCardList = nextCardList;
      gridCardById = nextById;
      renderedSelectedIds = nextSelected;
      lastJustifiedLayout = {
        grid, width, targetHeight, mobileColumns: opts.mobileColumns,
        count: items.length, revision: gridContentRevision,
      };
      lastIncrementalRelayoutStats = {
        incremental: true,
        preservedRowCount: inc.preservedRowCount,
        recomputedRowCount: inc.recomputedRowCount,
        startItemIndex: inc.startItemIndex,
      };
      syncVirtualActivation(grid, { fromAppend: false });
      return virtualRows.map(entry => entry.rowEl);
    }
  }
  return applyJustifiedRows(grid, items, id => nodesById.get(id), width, 'replace', 0);
}

function justifyAppend(grid, items, startIndex, reuse) {
  const renderCtx = createCardRenderCtx();
  const nodesById = new Map(reuse);
  const freshEntries = [];
  for (let i = 0; i < items.length; i += 1) {
    const item = items[i];
    const existing = nodesById.get(String(item.id));
    if (existing) {
      existing.dataset.idx = String(startIndex + i);
      continue;
    }
    freshEntries.push(cardEntry(item, startIndex + i, renderCtx));
  }
  parseCardNodesBatch(freshEntries, nodesById);
  return applyJustifiedRows(grid, items, id => nodesById.get(id) || null, 0, 'append', startIndex);
}

export function patchGridCard(itemId) {
  const numericId = Number(itemId);
  if (!Number.isFinite(numericId)) return false;
  const item = itemsByIdMap().get(numericId)
    || (state.allItems || []).find(row => row && Number(row.id) === numericId);
  if (!item) return false;
  const card = getGridCardById(item.id) || $(`#grid .card[data-id="${item.id}"]`);
  if (!card || typeof card.querySelector !== 'function') {
    const vRowIdx = virtualItemToRow.get(numericId);
    const cells = vRowIdx != null ? virtualRows[vRowIdx]?.rowData?.items : null;
    if (cells) {
      const hit = cells.find(cell => Number(cell?.item?.id) === numericId);
      if (hit) {
        hit.item = item;
        return true;
      }
    }
    return false;
  }
  const info = card.querySelector('.info');
  if (!info) return false;
  const cardMetaFields = [renderTagNamesHtml(item.tags), renderRecognizedDatePreview(item)].filter(Boolean);
  let metaRow = typeof info.querySelector === 'function' ? info.querySelector('.card-meta') : null;
  if (cardMetaFields.length > 0) {
    if (!metaRow) {
      metaRow = document.createElement('div');
      metaRow.className = 'date card-meta';
      const titleRow = typeof info.querySelector === 'function' ? info.querySelector('.card-title-row') : null;
      if (titleRow?.after) titleRow.after(metaRow);
      else info.appendChild(metaRow);
    }
    metaRow.innerHTML = cardMetaFields.join('');
  } else if (metaRow) {
    metaRow.remove();
  }
  const stars = Math.max(0, Math.min(5, Math.round(Number(item.stars || 0))));
  let starsEl = card.querySelector('.card-stars-badge');
  if (stars > 0) {
    if (!starsEl && typeof document.createElement === 'function') {
      starsEl = document.createElement('span');
      starsEl.className = 'card-stars-badge';
      starsEl.setAttribute?.('data-i18n-skip', '');
      card.appendChild?.(starsEl);
    }
    if (starsEl) {
      starsEl.textContent = `\u2605 ${stars}`;
      starsEl.title = t('评分 {stars} 星', { stars });
    }
  } else if (starsEl?.remove) {
    starsEl.remove();
  }
  const idx = Number(card.dataset?.idx);
  const { plain, renderCtx } = buildCardWithCtx(item, Number.isFinite(idx) ? idx : 0);
  if (card.dataset) card.dataset.rk = itemCardRenderKey(plain);
  card.__itemSnap = snapshotItemFields(item, renderCtx.globalSearch);
  return true;
}

export function scheduleJustifiedRelayout() {
  clearTimeout(justifiedResizeTimer);
  justifiedResizeTimer = setTimeout(() => {
    const grid = $('#grid');
    if (!grid || !grid.classList.contains('justified') || !grid.childElementCount) return;
    const opts = justifiedOptions();
    const targetHeight = justifiedTargetRowHeight();
    const width = gridViewportWidth(grid);
    if (
      matchesLastJustifiedLayout(grid, width, targetHeight, opts)
      && lastJustifiedLayout.count === (state.allItems || []).length
      && lastJustifiedLayout.revision === gridContentRevision
    ) {
      return;
    }
    const nodesById = collectGridCards(grid);
    bumpGridContentRevision();
    applyJustifiedRows(grid, state.allItems, id => nodesById.get(id), width, 'replace');
  }, 150);
}

function resetGridResources() {
  bumpGridContentRevision();
  clearGridCardIndex();
  releaseAllImageLoads();
  releaseAllVideoPreviews();
}

function finalizeGridRender(grid, scopeCards = null) {
  syncSelectedCards(grid, scopeCards);
  bindGridEvents();
  observeImages(scopeCards);
  bindGifPreviewEvents();
  bindVideoPreviewEvents();
  observeVideoPreviews(scopeCards);
}

export function renderGrid() {
  const grid = $('#grid');
  if (!grid) return;
  const items = state.allItems;
  const tagResultsVisible = renderTagSearchResults();
  if (!state.currentArtist && !isGlobalSearchActive()) {
    resetGridResources();
    grid.replaceChildren();
    renderLibraryEmptyState();
    return;
  }
  if (items.length === 0 && !tagResultsVisible) {
    resetGridResources();
    const msg = state.itemsLoadError
      ? '加载失败，请重试'
      : (state.duplicatesOnly ? '当前范围没有重复文件' : '当前范围没有文件');
    grid.innerHTML = `<div class="empty library-empty-compact">${msg}</div>`;
    return;
  }
  const justified = isJustifiedTarget(state.duplicatesOnly);
  grid.className = state.duplicatesOnly ? 'duplicate-groups' : 'grid';
  if (!state.duplicatesOnly && state.view === 'compact') grid.classList.add('compact');
  if (!state.duplicatesOnly && state.view === 'list') grid.classList.add('list');
  if (justified) grid.classList.add('justified');
  if (!state.duplicatesOnly && grid.childElementCount > 0) {
    reconcileGridCards(grid, items);
    return;
  }
  resetGridResources();
  if (justified) {
    justifyReplace(grid, items, null);
  } else {
    grid.innerHTML = state.duplicatesOnly ? renderDuplicateGroups(items) : renderItemCards(items, 0);
    if (!state.duplicatesOnly) {
      const renderedCards = collectCardsFromNodes(grid.children);
      if (renderedCards.length) setGridCardIndex(grid, renderedCards);
    }
  }
  finalizeGridRender(grid);
}

export function appendItemsToGrid(items, startIndex) {
  if (!items.length) return;
  if (state.duplicatesOnly) {
    renderGrid();
    return;
  }
  const grid = $('#grid');
  if (grid.classList.contains('justified')) {
    const reuse = new Map();
    const trailingRows = grid.querySelectorAll('.jrow[data-trailing]');
    const lastTrailing = trailingRows[trailingRows.length - 1];
    let tail = items;
    let tailStart = startIndex;
    let carriedCount = 0;
    if (lastTrailing) {
      const itemMap = itemsByIdMap();
      const carried = [];
      const lastEntry = virtualRows.length > 0 && virtualRows[virtualRows.length - 1]?.rowEl === lastTrailing
        ? virtualRows.pop()
        : null;
      if (lastEntry && !lastEntry.materialized) {
        virtualizedCount = Math.max(0, virtualizedCount - 1);
        for (const cell of lastEntry.rowData?.items || []) {
          const row = itemMap.get(Number(cell?.item?.id)) || cell?.item;
          if (row) carried.push(row);
        }
      } else {
        Array.from(lastTrailing.children).forEach(card => {
          const idStr = card.dataset.id;
          reuse.set(idStr, card);
          const row = itemMap.get(Number(idStr));
          if (row) carried.push(row);
        });
      }
      carriedCount = carried.length;
      lastTrailing.remove();
      tail = [...carried, ...tail];
      tailStart = startIndex - carried.length;
    }
    bumpGridContentRevision();
    const appendedCards = collectCardsFromNodes(justifyAppend(grid, tail, tailStart, reuse));
    appendGridCardIndex(grid, appendedCards, carriedCount);
    lastJustifiedLayout.count = gridCardList.length;
    finalizeGridRender(grid, appendedCards);
    return;
  }
  bumpGridContentRevision();
  const prevLastChild = grid.lastElementChild || null;
  const prevChildCount = grid.children ? grid.children.length : 0;
  grid.insertAdjacentHTML('beforeend', renderItemCards(items, startIndex));
  const appendedCards = [];
  const startNode = prevLastChild ? prevLastChild.nextElementSibling : grid.firstElementChild;
  if (startNode) {
    for (let node = startNode; node; node = node.nextElementSibling) {
      if (node.dataset?.id != null) appendedCards.push(node);
    }
  } else if (grid.children && grid.children.length > prevChildCount) {
    for (let i = prevChildCount; i < grid.children.length; i += 1) {
      if (grid.children[i]?.dataset?.id != null) appendedCards.push(grid.children[i]);
    }
  }
  appendGridCardIndex(grid, appendedCards, 0);
  finalizeGridRender(grid, appendedCards);
}

function clearJustifiedInlineSizes(node) {
  if (!node?.style) return;
  if (node.__jw !== '' || node.style.width) {
    node.style.width = '';
    node.__jw = '';
  }
  if (node.__jh !== '' || node.style.getPropertyValue?.('--jh')) {
    node.style.removeProperty('--jh');
    node.__jh = '';
  }
}

function reconcileGridCards(grid, items) {
  const firstChild = grid.firstElementChild || grid.children?.[0] || null;
  if (
    grid.classList.contains('justified')
    && hasLiveGridCardIndex(grid)
    && gridCardList.length === items.length
    && firstChild?.classList?.contains('jrow')
  ) {
    const opts = justifiedOptions();
    if (
      matchesLastJustifiedLayout(grid, gridViewportWidth(grid), justifiedTargetRowHeight(), opts)
      && lastJustifiedLayout.count === items.length
      && virtualizedCount === 0
    ) {
      const globalSearch = isGlobalSearchActive();
      const allMatch = items.every(
        (item, i) => gridCardList[i] && itemMatchesSnapshot(gridCardList[i].__itemSnap, item, globalSearch)
      );
      if (allMatch) {
        syncSelectedCards(grid);
        bindGridEvents();
        bindGifPreviewEvents();
        bindVideoPreviewEvents();
        return;
      }
    }
  }
  const previousById = collectGridCards(grid);
  bumpGridContentRevision();
  if (grid.classList.contains('justified')) {
    justifyReplace(grid, items, previousById);
    finalizeGridRender(grid);
    return;
  }
  resetLastJustifiedLayout();
  resetVirtualJustifiedState();
  const renderCtx = createCardRenderCtx();
  const { nodesById, freshEntries } = reconcileCardNodes(items, previousById, renderCtx, { clearJustified: true });
  parseCardNodesBatch(freshEntries, nodesById);
  const nextNodes = items.map(item => nodesById.get(String(item.id))).filter(Boolean);
  grid.replaceChildren(...nextNodes);
  setGridCardIndex(grid, nextNodes);
  finalizeGridRender(grid);
}

function renderDuplicateGroups(items) {
  const groups = [];
  items.forEach(item => {
    const hash = String(item.content_hash || '');
    const current = groups[groups.length - 1];
    if (!current || current.hash !== hash) groups.push({ hash, items: [] });
    groups[groups.length - 1].items.push(item);
  });
  const viewClass = state.view === 'compact' ? ' compact' : (state.view === 'list' ? ' list' : '');
  let startIndex = 0;
  return groups.map((group, index) => {
    const cards = renderItemCards(group.items, startIndex);
    startIndex += group.items.length;
    const count = state.hasMoreItems && index === groups.length - 1
      ? t('已加载 {count} 个相同文件', { count: group.items.length })
      : t('{count} 个相同文件', { count: group.items.length });
    return `<section class="duplicate-file-group">
      <div class="duplicate-file-group-title">${count}</div>
      <div class="duplicate-file-group-items grid${viewClass}">${cards}</div>
    </section>`;
  }).join('');
}

function cachedButtonIcon(name) {
  let svg = cachedCardIcons.get(name);
  if (svg === undefined) {
    svg = buttonIcon(name);
    cachedCardIcons.set(name, svg);
  }
  return svg;
}

function createCardRenderCtx() {
  return {
    globalSearch: isGlobalSearchActive(),
    favLabel: t('收藏'),
    unfavLabel: t('取消收藏'),
    dlTitle: t('下载文件'),
    readerTitle: t('沉浸阅读'),
    ugoiraTitle: t('播放 Ugoira 动图'),
    starIcon: cachedButtonIcon('star'),
    starFilledIcon: cachedButtonIcon('starFilled'),
    dlIcon: cachedButtonIcon('download'),
    readerIcon: READER_BOOK_ICON_HTML,
    playLabel: t('播放'),
    playIcon: cachedButtonIcon('play'),
    imageIcon: cachedButtonIcon('image'),
    fileIcon: cachedButtonIcon('file'),
    longImgLabel: t('长图'),
    manualDateTitle: t('手动设置的日期'),
    scannedDateTitle: t('扫描检测到的日期'),
  };
}

function renderRecognizedDatePreview(item) {
  const date = String(item.display_date || item.date || '').trim();
  if (!/^\d{4}-\d{2}(-\d{2})?$/.test(date)) return '';
  const isManual = Boolean(String(item.manual_date || '').trim());
  const cls = isManual ? ' recognized-date manual' : ' recognized-date';
  const ctx = activeCardRenderCtx;
  const title = isManual
    ? (ctx ? ctx.manualDateTitle : t('手动设置的日期'))
    : (ctx ? ctx.scannedDateTitle : t('扫描检测到的日期'));
  return `<span class="${cls}" title="${title}">${escHtml(date)}</span>`;
}

export function itemCardRenderKey(html) {
  html = html
    .replace(/data-idx="\d+"/, 'data-idx=""')
    .replace(/title="[^"]*"/g, 'title=""')
    .replace(/aria-label="[^"]*"/g, 'aria-label=""');
  let hash = 5381;
  for (let i = 0; i < html.length; i += 1) {
    hash = ((hash << 5) + hash + html.charCodeAt(i)) | 0;
  }
  return `${(hash >>> 0).toString(36)}:${html.length.toString(36)}`;
}

function renderItemCards(items, startIndex = 0) {
  const ctx = createCardRenderCtx();
  const prevCtx = activeCardRenderCtx;
  activeCardRenderCtx = ctx;
  try {
    return items.map((item, offset) => {
      const html = buildItemCardHtml(item, startIndex + offset, ctx);
      return html.replace(`data-id="${item.id}"`, `data-id="${item.id}" data-rk="${itemCardRenderKey(html)}"`);
    }).join('');
  } finally {
    activeCardRenderCtx = prevCtx;
  }
}

function mediaFilePlaceholder(label, icon = 'file') {
  const skipAttr = icon === 'file' ? ' data-i18n-skip' : '';
  return `<div class="media-file-icon">${cachedButtonIcon(icon)}`
    + `<span class="media-file-label"${skipAttr}>${escHtml(label)}</span></div>`;
}

function buildItemCardHtml(item, idx, ctx = null) {
  const c = ctx || activeCardRenderCtx || createCardRenderCtx();
  const globalSearch = ctx ? ctx.globalSearch : isGlobalSearchActive();
  const selected = state.selectedIds.has(item.id);
  const sel = selected ? ' selected' : '';
  const mediaType = item.media_type || (item.is_archive ? 'archive' : 'image');
  const isArchive = mediaType === 'archive' || item.is_archive;
  const fileUrl = API.fileUrl(item.file_path, fileVersionParam(item));
  const previewFileUrl = API.previewUrl(item.file_path, fileVersionParam(item), IMAGE_PREVIEW_MAX_EDGE);
  const imagePriority = idx < IMAGE_PRIORITY_HIGH_COUNT ? 'high' : 'low';
  const cardMetaFields = [renderTagNamesHtml(item.tags), renderRecognizedDatePreview(item)].filter(Boolean);
  const cardMetaRow = cardMetaFields.length ? `<div class="date card-meta">${cardMetaFields.join('')}</div>` : '';
  const rawFileName = item.file_name || '';
  const escapedFileName = escHtml(rawFileName);
  const favoriteLabel = item.favorite ? c.unfavLabel : c.favLabel;
  const favoriteAria = item.favorite
    ? t('取消收藏 {name}', { name: escapedFileName })
    : t('收藏 {name}', { name: escapedFileName });
  const favorite =
    `<button class="btn btn-ghost btn-icon card-favorite${item.favorite ? ' active' : ''}" type="button"`
    + ` data-favorite="${item.id}" title="${favoriteLabel}" aria-label="${favoriteAria}"`
    + ` aria-pressed="${item.favorite ? 'true' : 'false'}"><span data-favorite-glyph aria-hidden="true">`
    + `${item.favorite ? c.starFilledIcon : c.starIcon}</span></button>`;
  const download =
    `<a class="btn btn-ghost btn-icon card-download" data-download href="${fileUrl}"`
    + ` download="${escHtml(downloadFileName(item))}" title="${c.dlTitle}"`
    + ` aria-label="${t('下载 {name}', { name: escapedFileName })}">${c.dlIcon}</a>`;
  const titleRow =
    `<div class="card-title-row"><div class="file-name" data-i18n-skip title="${escapedFileName}">`
    + `${escapedFileName}</div></div>`;
  const starsVal = Math.max(0, Math.min(5, Math.round(Number(item.stars || 0))));
  const cardStarsBadge = starsVal > 0
    ? `<span class="card-stars-badge" data-i18n-skip title="${escHtml(t('评分 {stars} 星', { stars: starsVal }))}">\u2605 ${starsVal}</span>`
    : '';
  const archiveReaderBtn = isArchive
    ? `<button class="btn btn-ghost btn-icon card-reader" type="button" data-open-reader="${item.id}"`
      + ` title="${c.readerTitle}" aria-label="${t('沉浸阅读 {name}', { name: escapedFileName })}">${c.readerIcon}</button>`
    : '';
  const isUgoira = isArchive && (Boolean(item.is_ugoira) || /\.(ugoira|zip)$/i.test(rawFileName));
  const archiveUgoiraBtn = isUgoira
    ? `<button class="btn btn-ghost btn-icon card-ugoira" type="button" data-open-ugoira="${item.id}"`
      + ` title="${c.ugoiraTitle}" aria-label="${t('播放 Ugoira {name}', { name: escapedFileName })}">${c.playIcon}</button>`
    : '';
  const cardActions = `<div class="card-actions">${archiveReaderBtn}${archiveUgoiraBtn}${favorite}${download}</div>`;
  const artistJump = globalSearch && item.artist_id
    ? `<button class="btn btn-ghost artist-jump" type="button" data-artist-jump="${item.artist_id}"`
      + ` title="${t('转到 {name}', { name: escHtml(item.artist_name || '画师') })}">转到画师</button>`
    : '';
  const checkAria = escHtml(t('选择 {name}', { name: rawFileName }));
  const checkBoxHtml =
    `<div class="check${selected ? ' visible checked' : ''}" data-check="${item.id}" role="checkbox"`
    + ` tabindex="0" aria-checked="${selected ? 'true' : 'false'}" aria-label="${checkAria}"></div>`;

  const wrapCard = (typeClass, bodyHtml, extraAttrs = '') => (
    `<div class="card${typeClass ? ' ' + typeClass : ''}${sel}" data-id="${item.id}" data-idx="${idx}"`
    + `${extraAttrs} role="group" tabindex="0" aria-label="${escapedFileName}">`
    + `${checkBoxHtml}${cardActions}${cardStarsBadge}${bodyHtml}`
    + `<div class="info">${titleRow}${cardMetaRow}${artistJump}</div></div>`
  );

  if (isArchive) {
    return wrapCard('archive-card', mediaFilePlaceholder(fileExtensionLabel(item.file_name || item.file_path, 'ZIP')));
  }
  if (mediaType === 'video') {
    const previewUrl = escHtml(videoPreviewUrl(item));
    return wrapCard(
      'video-card',
      `<div class="video-preview"><img class="video-thumb" data-preview-src="${previewUrl}" alt="" decoding="async" draggable="false">`
      + `${mediaFilePlaceholder(c.playLabel, 'play')}</div>`
    );
  }
  if (mediaType === 'source') {
    const sourceExt = fileExtensionLabel(item.file_name || item.file_path, 'SRC');
    const canPreview = /\.(psd|psb|clip)$/i.test(item.file_name || item.file_path || '');
    const sourceBody = canPreview
      ? `<div class="source-preview"><img class="thumb source-thumb" data-src="${previewFileUrl}" alt=""`
        + ` decoding="async" fetchpriority="${imagePriority}" draggable="false">${mediaFilePlaceholder(sourceExt)}`
        + `<span class="source-corner-badge" data-i18n-skip>${escHtml(sourceExt)}</span></div>`
      : mediaFilePlaceholder(sourceExt);
    return wrapCard('source-card', sourceBody);
  }
  if (mediaType === 'text') {
    return wrapCard('text-card', mediaFilePlaceholder(fileExtensionLabel(item.file_name || item.file_path, 'TXT')));
  }
  if (isGifItem(item)) {
    return wrapCard(
      'gif-card',
      `<div class="gif-preview"><img class="thumb gif-thumb" data-gif-src="${fileUrl}" loading="lazy"`
      + ` decoding="async" alt="" draggable="false"><div class="gif-placeholder">${c.imageIcon}<span>GIF</span></div></div>`
    );
  }
  const isLongImage = Number(item.width) > 0 && Number(item.height) > 0
    && (Number(item.width) / Number(item.height)) < 0.52;
  const longImageBadge = isLongImage ? `<span class="long-image-badge">${c.longImgLabel}</span>` : '';
  const stackCount = Number(item.stack_count || 0);
  const stackTitle = stackCount > 1 ? escHtml(t('查看 {count} 张相似/差分变体', { count: stackCount })) : '';
  const stackBadge = stackCount > 1
    ? `<button class="stack-card-badge" type="button" data-stack-open="${escHtml(String(item.stack_id || ''))}"`
      + ` data-stack-item-id="${item.id}" title="${stackTitle}" aria-label="${stackTitle}">`
      + `<span data-i18n-skip>+${stackCount - 1}</span></button>`
    : '';
  return wrapCard(
    '',
    `${stackBadge}${longImageBadge}<img class="thumb" data-src="${previewFileUrl}" alt="" decoding="async"`
    + ` fetchpriority="${imagePriority}" draggable="false">`,
    isLongImage ? ' data-long-image="1"' : ''
  );
}

function openGridReaderFeature(itemId, mode) {
  const item = itemsByIdMap().get(parseInt(itemId, 10)) || null;
  if (!item) return;
  const isUgoira = mode === 'ugoira';
  import('./reader.js')
    .then(mod => {
      const fn = isUgoira ? mod?.openUgoiraPlayer : mod?.openReaderModal;
      if (typeof fn === 'function') {
        return isUgoira ? fn(item) : fn({ itemId: item.id, title: item.file_name || '' });
      }
      toast(t(isUgoira ? '动图播放器暂不可用' : '阅读器模块暂不可用'), 'info');
      return null;
    })
    .catch(() => toast(t(isUgoira ? '动图播放器加载失败' : '阅读器模块加载失败'), 'error'));
}

export function bindGridEvents() {
  const grid = $('#grid');
  if (!grid || grid.dataset.delegated === '1') return;
  grid.dataset.delegated = '1';
  const tagResults = $('#tagResults');
  if (tagResults && tagResults.dataset.delegated !== '1') {
    tagResults.dataset.delegated = '1';
    tagResults.addEventListener('click', e => {
      const tagJump = e.target instanceof Element ? e.target.closest('[data-tag-jump]') : null;
      if (tagJump && tagResults.contains(tagJump)) {
        jumpToTag(parseInt(tagJump.dataset.artistId, 10), parseInt(tagJump.dataset.tagJump, 10));
      }
    });
  }
  grid.addEventListener('click', e => {
    const target = e.target instanceof Element ? e.target : null;
    if (!target) return;
    const hit = sel => {
      const el = target.closest(sel);
      return el && grid.contains(el) ? el : null;
    };
    if (hit('[data-download]')) { e.stopPropagation(); return; }
    const readerBtn = hit('[data-open-reader]');
    if (readerBtn) { e.stopPropagation(); openGridReaderFeature(readerBtn.dataset.openReader, 'reader'); return; }
    const ugoiraBtn = hit('[data-open-ugoira]');
    if (ugoiraBtn) { e.stopPropagation(); openGridReaderFeature(ugoiraBtn.dataset.openUgoira, 'ugoira'); return; }
    const favoriteBtn = hit('[data-favorite]');
    if (favoriteBtn) {
      e.stopPropagation();
      toggleItemFavorite(itemsByIdMap().get(parseInt(favoriteBtn.dataset.favorite, 10)) || null);
      return;
    }
    const artistJump = hit('[data-artist-jump]');
    if (artistJump) { e.stopPropagation(); jumpToArtist(parseInt(artistJump.dataset.artistJump, 10)); return; }
    const stackBtn = hit('[data-stack-open]');
    if (stackBtn) {
      e.stopPropagation();
      const idx = parseInt(stackBtn.closest('.card')?.dataset.idx, 10);
      if (Number.isInteger(idx) && idx >= 0) openLightbox(idx);
      return;
    }
    const chk = hit('.check');
    if (chk) {
      e.stopPropagation();
      if (consumeSuppressedClick(e)) return;
      const reason = e.shiftKey ? 'shift_check' : (selectionModifierActive(e) ? 'ctrl_check' : 'check');
      toggleSelect(parseInt(chk.dataset.check, 10), { reason, shift: Boolean(e.shiftKey) });
      return;
    }
    const card = hit('.card');
    if (!card) {
      if (state.selectedIds.size > 0 && !state.editMode && !selectionModifierActive(e) && !consumeSuppressedClick(e)) {
        applySelectionChange([], { reason: 'exit_selection' });
      }
      return;
    }
    activateCard(card, e);
  });
  grid.addEventListener('pointerdown', e => {
    if (e.button === 0) state.suppressNextGridClick = false;
  });
  grid.addEventListener('keydown', e => {
    const target = e.target instanceof Element ? e.target : null;
    if (!target) return;
    const chkTarget = target.closest('.check');
    if (chkTarget && grid.contains(chkTarget)) {
      if (e.key === 'Enter' || e.key === ' ') {
        e.preventDefault();
        e.stopPropagation();
        toggleSelect(parseInt(chkTarget.dataset.check, 10), {
          reason: e.shiftKey ? 'shift_check' : (selectionModifierActive(e) ? 'ctrl_check' : 'check'),
          shift: Boolean(e.shiftKey),
        });
      }
      return;
    }
    if (cardInnerControlTarget(target)) return;
    const card = target.closest('.card');
    if (!card || !grid.contains(card)) return;
    if (e.key === 'ArrowRight' || e.key === 'ArrowLeft' || e.key === 'Home' || e.key === 'End') {
      const cards = hasLiveGridCardIndex(grid) ? gridCardList : Array.from(grid.querySelectorAll('.card[data-id]'));
      const hintedIdx = Number(card.dataset?.idx);
      const idx = (Number.isInteger(hintedIdx) && cards[hintedIdx] === card) ? hintedIdx : cards.indexOf(card);
      if (idx !== -1 && cards.length > 0) {
        const nextIdx = e.key === 'Home'
          ? 0
          : (e.key === 'End' ? cards.length - 1 : (e.key === 'ArrowRight' ? idx + 1 : idx - 1));
        if (nextIdx >= 0 && nextIdx < cards.length && nextIdx !== idx) {
          e.preventDefault();
          const nextCard = cards[nextIdx] || (virtualActive ? materializeVirtualRowForItemIndex(nextIdx) : null);
          nextCard?.focus?.();
        }
      }
      return;
    }
    if (e.key !== 'Enter' && e.key !== ' ') return;
    e.preventDefault();
    activateCard(card, e);
  });
  bindSelectionMarqueeEvents();
}

function activateCard(card, e) {
  const id = parseInt(card.dataset.id, 10);
  if (state.editMode || (e && e.shiftKey && state.selectedIds.size === 0)) {
    if (consumeSuppressedClick(e)) return;
    if (e && e.shiftKey) {
      toggleSelect(id, { reason: 'shift_click', shift: true });
    } else {
      toggleSelect(id, { reason: selectionModifierActive(e) ? 'ctrl_click' : 'edit_mode_click' });
    }
    return;
  }
  if (state.selectedIds.size > 0 || selectionModifierActive(e)) {
    if (consumeSuppressedClick(e)) return;
    if (e && e.shiftKey) toggleSelect(id, { reason: 'shift_click', shift: true });
    else if (selectionModifierActive(e)) toggleSelect(id, { reason: 'ctrl_click' });
    else selectOnly(id, { reason: 'click' });
    return;
  }
  if (card.classList.contains('archive-card')) {
    if (id) openArchiveModal(id, card);
    return;
  }
  openLightbox(parseInt(card.dataset.idx, 10));
}

export function selectionModifierActive(e) {
  if (e && ('ctrlKey' in e || 'metaKey' in e)) {
    state.selectionModifierDown = Boolean(e.ctrlKey || e.metaKey);
    return state.selectionModifierDown;
  }
  return Boolean(state.selectionModifierDown);
}

function cardInnerControlTarget(target) {
  if (!(target instanceof Element)) return null;
  return target.closest('.check, [data-download], [data-artist-jump], [data-tag-jump], button, a, input, select, textarea, label');
}

function bindSelectionMarqueeEvents() {
  const container = $('#gridContainer');
  if (!container || container.dataset.selectionMarqueeBound === '1') return;
  container.dataset.selectionMarqueeBound = '1';
  container.addEventListener('pointerdown', startSelectionMarquee);
  container.addEventListener('click', e => {
    const target = e.target instanceof Element ? e.target : null;
    if (!target || target.closest('.card, .check, #editBar, .edit-bar, button, a, input, select, textarea, label')) {
      return;
    }
    if (state.selectedIds.size > 0 && !state.editMode && !selectionModifierActive(e) && !consumeSuppressedClick(e)) {
      applySelectionChange([], { reason: 'exit_selection' });
    }
  });
}

export function computeMarqueeAutoScrollDelta(pointerY, containerRect, edgePx = MARQUEE_AUTOSCROLL_EDGE_PX) {
  if (!containerRect || !Number.isFinite(pointerY) || containerRect.height <= 0) return 0;
  const threshold = Math.min(edgePx, containerRect.height * 0.35);
  if (threshold <= 0) return 0;
  const speed = depth => {
    const ratio = Math.min(1, Math.max(0, Math.min(threshold * 2, depth) / threshold));
    const span = MARQUEE_AUTOSCROLL_MAX_SPEED - MARQUEE_AUTOSCROLL_MIN_SPEED;
    return Math.round(MARQUEE_AUTOSCROLL_MIN_SPEED + ratio * span);
  };
  if (pointerY < containerRect.top + threshold) return -speed((containerRect.top + threshold) - pointerY);
  if (pointerY > containerRect.bottom - threshold) return speed(pointerY - (containerRect.bottom - threshold));
  return 0;
}

function effectiveMarqueeStart(selection, container) {
  const dxScroll = container ? (Number(container.scrollLeft || 0) - Number(selection.startScrollLeft || 0)) : 0;
  const dyScroll = container ? (Number(container.scrollTop || 0) - Number(selection.startScrollTop || 0)) : 0;
  return { x: selection.startX - dxScroll, y: selection.startY - dyScroll };
}

function stopMarqueeAutoScroll(selection = state.selectionMarquee) {
  if (selection?.autoScrollFrame) {
    cancelAnimationFrame(selection.autoScrollFrame);
    selection.autoScrollFrame = 0;
    selection.autoScrollLastTs = 0;
  }
}

function syncMarqueeAutoScroll() {
  const selection = state.selectionMarquee;
  const container = $('#gridContainer');
  if (!selection?.active || selection.dropTarget || !container) {
    stopMarqueeAutoScroll(selection);
    return;
  }
  const delta = computeMarqueeAutoScrollDelta(selection.currentY, container.getBoundingClientRect());
  const maxScrollTop = Math.max(0, Number(container.scrollHeight || 0) - Number(container.clientHeight || 0));
  const curTop = Number(container.scrollTop || 0);
  if (!(delta < 0 ? curTop > 0 : (delta > 0 && curTop < maxScrollTop))) {
    stopMarqueeAutoScroll(selection);
    return;
  }
  if (selection.autoScrollFrame) return;
  const step = ts => {
    selection.autoScrollFrame = 0;
    const scroller = $('#gridContainer');
    if (state.selectionMarquee !== selection || !selection.active || selection.dropTarget || !scroller) {
      selection.autoScrollLastTs = 0;
      return;
    }
    const baseDelta = computeMarqueeAutoScrollDelta(selection.currentY, scroller.getBoundingClientRect());
    if (baseDelta === 0) {
      selection.autoScrollLastTs = 0;
      return;
    }
    const limit = Math.max(0, Number(scroller.scrollHeight || 0) - Number(scroller.clientHeight || 0));
    const dtScale = selection.autoScrollLastTs
      ? Math.min(2.5, Math.max(0.5, (ts - selection.autoScrollLastTs) / 16.67))
      : 1;
    selection.autoScrollLastTs = ts;
    const prevTop = Number(scroller.scrollTop || 0);
    const nextTop = Math.max(0, Math.min(limit, prevTop + Math.round(baseDelta * dtScale)));
    if (nextTop !== prevTop) {
      scroller.scrollTop = nextTop;
      updateSelectionMarquee();
      selection.autoScrollFrame = requestAnimationFrame(step);
    } else {
      selection.autoScrollLastTs = 0;
    }
  };
  selection.autoScrollFrame = requestAnimationFrame(step);
}

function startSelectionMarquee(e) {
  const container = $('#gridContainer');
  if (!container || isMobileViewport()) return;
  if (e.pointerType && e.pointerType !== 'mouse' && e.pointerType !== 'pen') return;
  if ((e.pointerType === 'mouse' || e.pointerType === 'pen') && e.button != null && e.button !== 0) return;
  if (cardInnerControlTarget(e.target) || !container.contains(e.target instanceof Node ? e.target : null)) return;
  if (state.selectionMarquee) cleanupSelectionMarquee();
  state.suppressNextGridClick = false;
  const targetCard = e.target instanceof Element ? e.target.closest('.card') : null;
  const cardId = targetCard ? Number(targetCard.dataset.id) : 0;
  state.selectionMarquee = {
    pointerId: e.pointerId,
    pointerType: e.pointerType || 'mouse',
    startX: e.clientX,
    startY: e.clientY,
    startScrollTop: Number(container.scrollTop || 0),
    startScrollLeft: Number(container.scrollLeft || 0),
    currentX: e.clientX,
    currentY: e.clientY,
    active: false,
    moved: false,
    onCard: Boolean(targetCard),
    cardId: Number.isFinite(cardId) ? cardId : 0,
    modifier: selectionModifierActive(e),
    baseSelectedIds: new Set(state.selectedIds),
    overlay: null,
    dropTarget: null,
    dragIds: null,
    dragBadge: null,
    autoScrollFrame: 0,
    autoScrollLastTs: 0,
  };
  window.addEventListener('pointermove', moveSelectionMarquee);
  window.addEventListener('pointerup', finishSelectionMarquee);
  window.addEventListener('pointercancel', cancelSelectionMarquee);
}

function moveSelectionMarquee(e) {
  const sel = state.selectionMarquee;
  if (!sel || e.pointerId !== sel.pointerId) return;
  sel.currentX = e.clientX;
  sel.currentY = e.clientY;
  sel.modifier = selectionModifierActive(e);
  const threshold = (sel.onCard || sel.modifier) ? CARD_DRAG_MARQUEE_THRESHOLD_PX : SELECTION_MARQUEE_THRESHOLD_PX;
  if (!sel.active && Math.max(Math.abs(e.clientX - sel.startX), Math.abs(e.clientY - sel.startY)) < threshold) return;
  if (!sel.active) {
    sel.active = true;
    sel.moved = true;
    const container = $('#gridContainer');
    const overlay = document.createElement('div');
    overlay.className = 'selection-marquee';
    container.appendChild(overlay);
    sel.overlay = overlay;
    container.classList.add('selecting');
    if (container?.setPointerCapture && e.pointerId != null) {
      try { container.setPointerCapture(e.pointerId); } catch (err) {}
    }
    logUiAction('selection_box_start', collectSelectionLayoutLogContext({
      modifier: sel.modifier,
      selected_count: state.selectedIds.size,
    }));
  }
  e.preventDefault();
  scheduleSelectionMarqueeUpdate();
  syncMarqueeAutoScroll();
}

function selectionIdsForMarquee(boxedIds, baseSelectedIds, modifier) {
  if (!modifier) return new Set(boxedIds);
  const nextIds = new Set(baseSelectedIds);
  boxedIds.forEach(id => {
    if (nextIds.has(id)) nextIds.delete(id);
    else nextIds.add(id);
  });
  return nextIds;
}

function marqueeRect(selection, containerRect, container = $('#gridContainer')) {
  const startPoint = effectiveMarqueeStart(selection, container);
  const left = Math.min(startPoint.x, selection.currentX);
  const top = Math.min(startPoint.y, selection.currentY);
  const right = Math.max(startPoint.x, selection.currentX);
  const bottom = Math.max(startPoint.y, selection.currentY);
  return {
    left, top, right, bottom,
    width: right - left,
    height: bottom - top,
    localLeft: left - containerRect.left,
    localTop: top - containerRect.top,
  };
}

function marqueeCardLayout(selection, precomputedContainerRect = null) {
  const grid = $('#grid');
  const container = $('#gridContainer');
  if (!grid || !container) return [];
  const containerRect = precomputedContainerRect || container.getBoundingClientRect();
  const startPoint = selection ? effectiveMarqueeStart(selection, container) : null;
  const minY = startPoint ? Math.min(startPoint.y, selection.currentY) : containerRect.top;
  const maxY = startPoint ? Math.max(startPoint.y, selection.currentY) : containerRect.bottom;
  const bandTop = Math.min(containerRect.top, minY) - 240;
  const bandBottom = Math.max(containerRect.bottom, maxY) + 240;
  const cached = selection?.layoutCache;
  if (
    cached
    && cached.revision === gridContentRevision
    && cached.scrollTop === container.scrollTop
    && cached.scrollLeft === container.scrollLeft
    && cached.containerTop === containerRect.top
    && cached.containerLeft === containerRect.left
    && cached.containerWidth === containerRect.width
    && cached.containerHeight === containerRect.height
    && cached.bandTop <= bandTop
    && cached.bandBottom >= bandBottom
  ) {
    return cached.cards;
  }
  const itemMap = itemsByIdMap();
  const domCards = getGridCards(grid);
  const cards = [];
  if (domCards.length > 120 && containerRect.height > 0) {
    let lo = 0;
    let hi = domCards.length - 1;
    let firstIdx = domCards.length;
    while (lo <= hi) {
      const mid = (lo + hi) >>> 1;
      if (domCards[mid].getBoundingClientRect().bottom >= bandTop) {
        firstIdx = mid;
        hi = mid - 1;
      } else {
        lo = mid + 1;
      }
    }
    for (let i = Math.max(0, firstIdx - 16); i < domCards.length; i += 1) {
      const card = domCards[i];
      const rect = card.getBoundingClientRect();
      if (rect.top > bandBottom && i > firstIdx + 16) break;
      if (rect.bottom < bandTop) continue;
      const id = Number(card.dataset.id);
      const item = itemMap.get(id);
      if (item) cards.push({ id, item, rect });
    }
  } else {
    for (const card of domCards) {
      const id = Number(card.dataset.id);
      const item = itemMap.get(id);
      if (item) cards.push({ id, item, rect: card.getBoundingClientRect() });
    }
  }
  if (selection) {
    selection.layoutCache = {
      revision: gridContentRevision,
      scrollTop: container.scrollTop,
      scrollLeft: container.scrollLeft,
      containerTop: containerRect.top,
      containerLeft: containerRect.left,
      containerWidth: containerRect.width,
      containerHeight: containerRect.height,
      bandTop,
      bandBottom,
      cards,
    };
  }
  return cards;
}

function clearSidebarDragOverHighlights() {
  if (activeSidebarDragOverEl) {
    activeSidebarDragOverEl.classList?.remove('drag-over');
    activeSidebarDragOverEl = null;
    return;
  }
  $$('.folder-item.drag-over, .sidebar-item.drag-over').forEach(el => el.classList.remove('drag-over'));
}

function resolveSidebarDropTarget(clientX, clientY) {
  if (typeof document.elementFromPoint !== 'function') return null;
  const hit = document.elementFromPoint(clientX, clientY);
  const sidebar = $('#filterSidebar');
  if (!(hit instanceof Element) || !sidebar || !sidebar.contains(hit)) return null;
  const folderEl = hit.closest('#folderTree .folder-item');
  if (folderEl) {
    const folderPath = folderEl.dataset.folder || '';
    if (folderPath && folderPath !== state.activeFolder) {
      return {
        type: 'folder',
        path: folderPath,
        name: folderEl.querySelector('.folder-name')?.textContent || folderPath,
        el: folderEl,
      };
    }
    return { type: 'sidebar-idle' };
  }
  const tagEl = hit.closest('#sidebarList .sidebar-item');
  if (tagEl) {
    const role = tagEl.dataset.role || '';
    if (role && !role.startsWith('__')) {
      return {
        type: 'tag',
        role: parseInt(role, 10),
        name: tagEl.querySelector('.tag-name, span')?.textContent || role,
        el: tagEl,
      };
    }
  }
  return { type: 'sidebar-idle' };
}

function resolveDragItemIds(selection) {
  if (!selection) return new Set();
  if (selection.cardId && selection.baseSelectedIds.has(selection.cardId)) {
    return new Set(selection.baseSelectedIds);
  }
  if (selection.boxedIds && selection.boxedIds.length > 1) {
    return new Set(selection.boxedIds);
  }
  if (selection.cardId > 0) {
    return new Set([selection.cardId]);
  }
  if (selection.boxedIds && selection.boxedIds.length > 0) {
    return new Set(selection.boxedIds);
  }
  return new Set(selection.baseSelectedIds);
}

function syncDragGhostBadge(selection, dropTarget, dragCount) {
  if (!selection) return;
  if (!dropTarget || dragCount <= 0) {
    selection.dragBadge?.remove();
    selection.dragBadge = null;
    return;
  }
  let badge = selection.dragBadge;
  if (!badge) {
    badge = document.createElement('div');
    badge.className = 'grid-drag-ghost';
    document.body.appendChild(badge);
    selection.dragBadge = badge;
  }
  if (dropTarget.type === 'folder') {
    badge.textContent = t('移动 {count} 项到「{name}」', { count: dragCount, name: dropTarget.name });
  } else if (dropTarget.type === 'tag') {
    badge.textContent = t('为 {count} 项添加角色「{name}」', { count: dragCount, name: dropTarget.name });
  } else {
    badge.textContent = t('拖放到左侧文件夹或角色（已选 {count} 项）', { count: dragCount });
  }
  badge.classList.toggle('is-valid-target', dropTarget.type === 'folder' || dropTarget.type === 'tag');
  badge.style.left = `${selection.currentX + 14}px`;
  badge.style.top = `${selection.currentY + 14}px`;
}

function updateSelectionMarquee() {
  const selection = state.selectionMarquee;
  if (!selection?.active) return;
  const container = $('#gridContainer');
  const containerRect = container.getBoundingClientRect();
  const dropTarget = state.readOnlyMode ? null : resolveSidebarDropTarget(selection.currentX, selection.currentY);
  clearSidebarDragOverHighlights();
  if (dropTarget) {
    const dragIds = resolveDragItemIds(selection);
    if (dragIds.size > 0) {
      selection.dropTarget = dropTarget;
      selection.dragIds = dragIds;
      stopMarqueeAutoScroll(selection);
      if (dropTarget.el) {
        dropTarget.el.classList.add('drag-over');
        activeSidebarDragOverEl = dropTarget.el;
      }
      if (selection.overlay) selection.overlay.style.opacity = '0';
      syncDragGhostBadge(selection, dropTarget, dragIds.size);
      applySelectionChange(dragIds, {
        reason: 'selection_box', boxed_count: dragIds.size, modifier: selection.modifier, schedule: false, log: false,
      });
      return;
    }
  }
  selection.dropTarget = null;
  selection.dragIds = null;
  syncDragGhostBadge(selection, null, 0);
  const box = marqueeRect(selection, containerRect, container);
  const layoutCards = marqueeCardLayout(selection, containerRect);
  if (selection.overlay) {
    Object.assign(selection.overlay.style, {
      opacity: '',
      left: `${box.localLeft + container.scrollLeft}px`,
      top: `${box.localTop + container.scrollTop}px`,
      width: `${box.width}px`,
      height: `${box.height}px`,
    });
  }
  const boxedIds = [];
  for (const card of layoutCards) {
    if (!card.item || !isTaggableItem(card.item)) continue;
    const r = card.rect;
    if (r.right >= box.left && r.left <= box.right && r.bottom >= box.top && r.top <= box.bottom) {
      boxedIds.push(card.id);
    }
  }
  selection.boxedCount = boxedIds.length;
  selection.boxedIds = boxedIds;
  const nextIds = selectionIdsForMarquee(boxedIds, selection.baseSelectedIds, selection.modifier);
  applySelectionChange(nextIds, {
    reason: 'selection_box', boxed_count: boxedIds.length, modifier: selection.modifier, schedule: false, log: false,
  });
}

function scheduleSelectionMarqueeUpdate() {
  const selection = state.selectionMarquee;
  if (!selection || selection.updateFrame) return;
  selection.updateFrame = requestAnimationFrame(() => {
    selection.updateFrame = 0;
    if (state.selectionMarquee === selection) updateSelectionMarquee();
  });
}

function finishSelectionMarquee(e) {
  const selection = state.selectionMarquee;
  if (!selection || e.pointerId !== selection.pointerId) return;
  if (selection.active) {
    updateSelectionMarquee();
    state.suppressNextGridClick = true;
    setTimeout(() => { state.suppressNextGridClick = false; }, 250);
    const { dropTarget, dragIds } = selection;
    if (!state.readOnlyMode && dropTarget && dragIds && dragIds.size > 0 && (dropTarget.type === 'folder' || dropTarget.type === 'tag')) {
      applySelectionChange(dragIds, { reason: 'drag_drop', schedule: false });
      cleanupSelectionMarquee(e);
      if (dropTarget.type === 'folder' && dropTarget.path) executeBundleSelectedItems(dropTarget.path);
      else if (dropTarget.type === 'tag' && Number.isFinite(dropTarget.role)) classifyItems([...dragIds], [dropTarget.role], 'add');
      return;
    }
    if (dropTarget && dropTarget.type === 'sidebar-idle') {
      applySelectionChange(selection.baseSelectedIds, { reason: 'drag_cancel', schedule: false, log: false });
      cleanupSelectionMarquee(e);
      return;
    }
    logUiAction('selection_box_apply', collectSelectionLayoutLogContext({
      modifier: selection.modifier,
      boxed_count: selection.boxedCount || 0,
      selected_count: state.selectedIds.size,
      boxed_item_ids: selection.boxedIds || [],
      selected_item_ids: [...state.selectedIds],
    }));
    scheduleCharacterTagSuggestions({ reason: 'selection' });
  }
  cleanupSelectionMarquee(e);
}

function cancelSelectionMarquee(e) {
  if (!state.selectionMarquee || e.pointerId !== state.selectionMarquee.pointerId) return;
  if (state.selectionMarquee.active && state.selectionMarquee.baseSelectedIds) {
    applySelectionChange(state.selectionMarquee.baseSelectedIds, {
      reason: 'drag_cancel', schedule: false, log: false,
    });
  }
  cleanupSelectionMarquee(e);
}

function cleanupSelectionMarquee(e) {
  const sel = state.selectionMarquee;
  const container = $('#gridContainer');
  stopMarqueeAutoScroll(sel);
  if (sel?.updateFrame) {
    cancelAnimationFrame(sel.updateFrame);
    sel.updateFrame = 0;
  }
  clearSidebarDragOverHighlights();
  sel?.dragBadge?.remove();
  sel?.overlay?.remove();
  if (container) {
    container.classList.remove('selecting');
    if (container.releasePointerCapture && e?.pointerId != null) {
      try { container.releasePointerCapture(e.pointerId); } catch (err) {}
    }
  }
  window.removeEventListener('pointermove', moveSelectionMarquee);
  window.removeEventListener('pointerup', finishSelectionMarquee);
  window.removeEventListener('pointercancel', cancelSelectionMarquee);
  state.selectionMarquee = null;
}

export function isTaggableItem(item) {
  const mediaType = item.media_type || (item.is_archive ? 'archive' : 'image');
  return mediaType === 'image' || mediaType === 'video' || mediaType === 'source'
    || mediaType === 'archive' || mediaType === 'text' || item.is_archive;
}

export function syncFavoriteButtons(item) {
  if (!item) return;
  const favorite = Boolean(item.favorite);
  const label = favorite ? t('取消收藏') : t('收藏');
  const aria = favorite
    ? t('取消收藏 {name}', { name: item.file_name || '' })
    : t('收藏 {name}', { name: item.file_name || '' });
  const busy = isActionBusy('item-favorite', item.id);
  const iconHtml = buttonIcon(favorite ? 'starFilled' : 'star');
  const updateBtn = btn => {
    btn.classList.toggle('active', favorite);
    btn.setAttribute('aria-pressed', String(favorite));
    btn.setAttribute('aria-label', aria);
    btn.title = label;
    btn.disabled = busy;
    const glyph = btn.querySelector('[data-favorite-glyph]');
    if (glyph) glyph.innerHTML = iconHtml;
  };
  const indexedCard = getGridCardById(item.id);
  if (indexedCard) {
    if (indexedCard.__itemSnap) indexedCard.__itemSnap.favorite = favorite;
    const cardBtn = indexedCard.querySelector?.('.card-favorite')
      || indexedCard.querySelector?.(`[data-favorite="${item.id}"]`);
    if (cardBtn) updateBtn(cardBtn);
    const lbBtn = $('#lightboxFavoriteBtn');
    if (lbBtn && String(lbBtn.dataset?.favorite || '') === String(item.id)) updateBtn(lbBtn);
    return;
  }
  $$(`[data-favorite="${item.id}"]`).forEach(updateBtn);
}

export async function toggleItemFavorite(item, options = {}) {
  if (!item || isActionBusy('item-favorite', item.id)) return;
  const previous = Boolean(item.favorite);
  const targetFavorite = options.targetFavorite !== undefined ? Boolean(options.targetFavorite) : !previous;
  const offerUndo = options.offerUndo !== false;
  const artistId = state.currentArtist ? Number(state.currentArtist.id) : null;
  const itemArtistId = item.artist_id != null ? Number(item.artist_id) : null;
  const artistLoadSeq = Number(state.artistLoadSeq || 0);
  const isFavoritesView = state.activeMedia === '__favorites__' || state.activeRole === '__favorites__';
  const anchor = isFavoritesView ? captureGridScrollAnchor() : null;
  setActionBusy('item-favorite', item.id, true);
  syncFavoriteButtons(item);
  try {
    const result = await API.putJson(`/api/items/${item.id}/favorite`, { favorite: targetFavorite });
    const nextFavorite = Boolean(result.favorite);
    item.favorite = nextFavorite;
    const loaded = itemsByIdMap().get(item.id) || null;
    if (loaded) loaded.favorite = nextFavorite;
    const sameArtistContext = isCurrentRequestSeq('artistLoadSeq', artistLoadSeq)
      && (state.currentArtist ? Number(state.currentArtist.id) : null) === artistId
      && (artistId == null || itemArtistId == null || itemArtistId === artistId);
    if (sameArtistContext && state.stats && nextFavorite !== previous) {
      state.stats.favorites = Math.max(0, Number(state.stats.favorites || 0) + (nextFavorite ? 1 : -1));
      renderMediaFilter();
    }
    const stillFavView = sameArtistContext && (state.activeMedia === '__favorites__' || state.activeRole === '__favorites__');
    if (stillFavView && (!nextFavorite || !offerUndo)) {
      await loadItemsPreservingDepth();
      restoreGridScrollAnchor(anchor);
    } else {
      syncFavoriteButtons(item);
    }
    if (offerUndo && nextFavorite !== previous) {
      pushUndoAction({
        label: nextFavorite ? '已收藏' : '已取消收藏',
        kind: 'favorite',
        meta: { itemId: item.id, previousFavorite: previous },
        undo: async () => { await toggleItemFavorite(item, { targetFavorite: previous, offerUndo: false }); },
      });
    } else if (offerUndo) {
      toast(nextFavorite ? '已收藏' : '已取消收藏', 'success');
    }
  } catch (e) {
    if (offerUndo) toast('更新收藏失败', 'error');
    else throw e;
  } finally {
    setActionBusy('item-favorite', item.id, false);
    syncFavoriteButtons(item);
  }
}

export async function jumpToArtist(artistId) {
  if (!artistId) return;
  state.searchScope = 'auto';
  syncSearchOptionsControl();
  await selectArtist(artistId);
}

export async function jumpToTag(artistId, tagId) {
  if (!artistId || !tagId) return;
  state.search = '';
  $('#searchInput').value = '';
  state.searchScope = 'auto';
  syncSearchOptionsControl();
  await selectArtist(artistId, { tagId });
}

export function fileVersionParam(item) {
  return `${Number(item.file_size || 0)}-${Math.round(Number(item.file_mtime || item.mtime || 0))}`;
}

export function isGifItem(item) {
  const mediaType = item.media_type || (item.is_archive ? 'archive' : 'image');
  return mediaType === 'image' && (item.file_name || item.file_path || '').toLowerCase().endsWith('.gif');
}

function queryElementsInScope(scopeCards, selector) {
  if (!Array.isArray(scopeCards)) return [...$$(`#grid ${selector}`)];
  const out = [];
  for (const card of scopeCards) {
    if (typeof card?.querySelectorAll !== 'function') continue;
    for (const el of card.querySelectorAll(selector)) out.push(el);
  }
  return out;
}

export function observeImages(scopeCards = null) {
  if (!imageObserver) {
    imageObserver = new IntersectionObserver(entries => {
      let queuedAny = false;
      entries.forEach(entry => {
        const img = entry.target;
        if (entry.isIntersecting) {
          intersectingImages.add(img);
          if (img.dataset.src && queueImageLoad(img, true)) queuedAny = true;
        } else {
          intersectingImages.delete(img);
          if (img.dataset.imageQueued === '1') {
            delete img.dataset.imageQueued;
            img.classList.remove('loading');
          }
        }
      });
      if (queuedAny) pumpImageLoadQueue();
    }, { root: $('#gridContainer') || null, rootMargin: IMAGE_OBSERVER_ROOT_MARGIN });
  }
  queryElementsInScope(scopeCards, '.thumb[data-src]').forEach(img => {
    const d = img.dataset;
    if (d.imageObserved === '1' || d.imageQueued === '1' || d.imageLoading === '1' || d.imageLoaded === '1') return;
    d.imageObserved = '1';
    imageObserver.observe(img);
  });
  const mediaThumbs = Array.isArray(scopeCards)
    ? queryElementsInScope(scopeCards, '.thumb, .video-thumb')
    : $$('#grid .thumb, #grid .video-thumb');
  mediaThumbs.forEach(img => {
    if (img.complete && img.naturalWidth > 0) updateItemAspectFromMedia(img);
  });
  observeGifAspectProbes(scopeCards);
}

function pumpGifAspectProbeQueue() {
  if (typeof Image !== 'function') return;
  const itemMap = itemsByIdMap();
  while (activeGifAspectProbeCount < MAX_GIF_ASPECT_PROBES && pendingGifAspectProbes.length) {
    const card = pendingGifAspectProbes.shift();
    if (!card?.dataset) continue;
    delete card.dataset.gifAspectQueued;
    if (card.isConnected === false || card.dataset.gifAspectProbed === '1' || card.dataset.gifAspectProbing === '1') continue;
    const item = itemMap.get(Number(card.dataset.id));
    if (!item || (Number(item.width) > 0 && Number(item.height) > 0)) continue;
    card.dataset.gifAspectProbing = '1';
    activeGifAspectProbeCount += 1;
    const probe = new Image();
    probe.decoding = 'async';
    probe.fetchPriority = 'low';
    activeGifAspectProbes.set(probe, card);
    const finish = ok => {
      if (activeGifAspectProbes.delete(probe)) activeGifAspectProbeCount = Math.max(0, activeGifAspectProbeCount - 1);
      delete card.dataset.gifAspectProbing;
      if (ok) {
        card.dataset.gifAspectProbed = '1';
        updateItemAspectFromMedia({
          naturalWidth: probe.naturalWidth,
          naturalHeight: probe.naturalHeight,
          closest: () => card,
        });
      }
      pumpGifAspectProbeQueue();
    };
    probe.onload = () => finish(true);
    probe.onerror = () => finish(false);
    probe.src = API.previewUrl(item.file_path, fileVersionParam(item), IMAGE_PREVIEW_MAX_EDGE);
  }
}

function queueGifAspectProbe(card) {
  const d = card?.dataset;
  if (!d || d.gifAspectProbed === '1' || d.gifAspectProbing === '1' || d.gifAspectQueued === '1') return;
  d.gifAspectQueued = '1';
  if (!pendingGifAspectProbes.includes(card)) pendingGifAspectProbes.push(card);
  pumpGifAspectProbeQueue();
}

function observeGifAspectProbes(scopeCards = null) {
  if (typeof Image !== 'function') return;
  const gifCards = Array.isArray(scopeCards)
    ? scopeCards.filter(c => c?.classList?.contains('gif-card') && c.dataset?.id != null)
    : $$('#grid .gif-card[data-id]');
  if (!gifCards.length) return;
  if (typeof IntersectionObserver === 'function' && !gifAspectObserver) {
    gifAspectObserver = new IntersectionObserver(entries => {
      entries.forEach(entry => {
        if (!entry.isIntersecting) return;
        const card = entry.target;
        gifAspectObserver?.unobserve(card);
        if (card?.dataset) delete card.dataset.gifAspectObserved;
        queueGifAspectProbe(card);
      });
    }, { root: $('#gridContainer') || null, rootMargin: IMAGE_OBSERVER_ROOT_MARGIN });
  }
  const itemMap = itemsByIdMap();
  gifCards.forEach(card => {
    const item = itemMap.get(Number(card.dataset.id));
    const d = card.dataset;
    if (!item || (Number(item.width) > 0 && Number(item.height) > 0)) return;
    if (d.gifAspectProbed === '1' || d.gifAspectProbing === '1' || d.gifAspectQueued === '1' || d.gifAspectObserved === '1') return;
    if (gifAspectObserver) {
      d.gifAspectObserved = '1';
      gifAspectObserver.observe(card);
    } else {
      queueGifAspectProbe(card);
    }
  });
}

function isNearViewport(el, margin, cachedViewport = null) {
  const container = $('#gridContainer');
  if (!container && !cachedViewport) return true;
  const viewport = cachedViewport || container.getBoundingClientRect();
  const rect = el.getBoundingClientRect();
  return rect.bottom >= viewport.top - margin
    && rect.top <= viewport.bottom + margin
    && rect.right >= viewport.left
    && rect.left <= viewport.right;
}

function reobserveImage(img) {
  delete img.dataset.imageQueued;
  if (!img.isConnected || !img.dataset.src || !imageObserver) return;
  img.dataset.imageObserved = '1';
  imageObserver.observe(img);
}

function queueImageLoad(img, fromObserver = false) {
  const d = img.dataset;
  if (!d.src || d.imageQueued === '1' || d.imageLoading === '1' || d.imageLoaded === '1') return false;
  if (!fromObserver) {
    if (!isNearViewport(img, parseInt(IMAGE_OBSERVER_ROOT_MARGIN, 10) || 0)) {
      reobserveImage(img);
      return false;
    }
    intersectingImages.add(img);
  }
  d.imageQueued = '1';
  img.classList.add('loading');
  if (!pendingImageLoads.includes(img)) pendingImageLoads.push(img);
  if (!fromObserver) pumpImageLoadQueue();
  return true;
}

function pumpImageLoadQueue() {
  const limit = currentMaxImageLoads();
  while (activeImageLoads < limit && pendingImageLoads.length) {
    const img = pendingImageLoads.shift();
    const wasQueued = img.dataset.imageQueued === '1';
    delete img.dataset.imageQueued;
    if (!wasQueued || !img.isConnected || !img.dataset.src || img.dataset.imageLoading === '1' || img.dataset.imageLoaded === '1') continue;
    if (!intersectingImages.has(img)) {
      img.classList.remove('loading');
      reobserveImage(img);
      continue;
    }
    imageObserver?.unobserve(img);
    delete img.dataset.imageObserved;
    intersectingImages.delete(img);
    activeImageLoads += 1;
    img.dataset.imageLoading = '1';
    img.classList.remove('failed');
    img.onload = () => finishImageLoad(img, true);
    img.onerror = () => finishImageLoad(img, false, true);
    img.dataset.imageLoadTimer = String(setTimeout(() => finishImageLoad(img, false, true), IMAGE_LOAD_TIMEOUT_MS));
    const src = img.dataset.src;
    img.dataset.imageSource = src;
    img.src = src;
    img.removeAttribute('data-src');
  }
}

export function updateItemAspectFromMedia(media) {
  const width = Number(media?.naturalWidth);
  const height = Number(media?.naturalHeight);
  if (!Number.isFinite(width) || !Number.isFinite(height) || width <= 0 || height <= 0) return false;
  const card = media.closest?.('.card[data-id]');
  const item = itemsByIdMap().get(Number(card?.dataset?.id));
  if (!item || (Number(item.width) > 0 && Number(item.height) > 0)) return false;
  item.width = width;
  item.height = height;
  scheduleJustifiedRelayout();
  return true;
}

function finishImageLoad(img, loaded, clearSource = false) {
  if (img.dataset.imageLoading === '1') activeImageLoads = Math.max(0, activeImageLoads - 1);
  clearElTimer(img, 'imageLoadTimer');
  delete img.dataset.imageLoading;
  delete img.dataset.imageQueued;
  img.onload = null;
  img.onerror = null;
  img.classList.remove('loading');
  if (loaded) {
    img.dataset.imageLoaded = '1';
    img.classList.remove('failed');
    updateItemAspectFromMedia(img);
  } else {
    delete img.dataset.imageLoaded;
    img.classList.add('failed');
  }
  if (clearSource) img.removeAttribute('src');
  pumpImageLoadQueue();
}

export function releaseAllImageLoads() {
  if (imageObserver) {
    imageObserver.disconnect();
    imageObserver = null;
  }
  intersectingImages = new WeakSet();
  const images = new Set([
    ...pendingImageLoads,
    ...$$('#grid .thumb[data-image-loading="1"], #grid .thumb[data-image-queued="1"], #grid .thumb[data-image-observed="1"]'),
  ]);
  pendingImageLoads.splice(0);
  activeImageLoads = 0;
  images.forEach(img => resetThumbNode(img));
  if (gifAspectObserver) {
    gifAspectObserver.disconnect();
    gifAspectObserver = null;
  }
  pendingGifAspectProbes.forEach(card => {
    if (card?.dataset) {
      delete card.dataset.gifAspectQueued;
      delete card.dataset.gifAspectObserved;
    }
  });
  pendingGifAspectProbes.splice(0);
  activeGifAspectProbeCount = 0;
  activeGifAspectProbes.forEach((card, probe) => {
    probe.onload = null;
    probe.onerror = null;
    probe.src = '';
    if (card?.dataset) {
      delete card.dataset.gifAspectProbing;
      delete card.dataset.gifAspectObserved;
    }
  });
  activeGifAspectProbes.clear();
  $$('#grid .gif-card[data-gif-aspect-observed="1"]').forEach(card => {
    if (card?.dataset) delete card.dataset.gifAspectObserved;
  });
}

function videoPreviewUrl(item) {
  return API.videoFrameUrl(item.file_path, fileVersionParam(item));
}

function isRelatedTargetInside(container, relatedTarget) {
  if (!relatedTarget || typeof container.contains !== 'function') return false;
  if (typeof Node === 'function' && !(relatedTarget instanceof Node)) return false;
  try { return container.contains(relatedTarget); } catch (_) { return false; }
}

function bindGridHoverPreview(flagKey, cardSelector, mediaSelector, onEnter, onLeave) {
  const grid = $('#grid');
  if (!grid || grid.dataset[flagKey] === '1') return;
  grid.dataset[flagKey] = '1';
  const handle = (e, cb) => {
    const card = e.target instanceof Element ? e.target.closest(cardSelector) : null;
    if (!card || !grid.contains(card) || isRelatedTargetInside(card, e.relatedTarget)) return;
    const media = card.querySelector(mediaSelector);
    if (media) cb(media);
  };
  grid.addEventListener('pointerover', e => handle(e, onEnter));
  grid.addEventListener('pointerout', e => handle(e, onLeave));
}

function bindGifPreviewEvents() {
  bindGridHoverPreview(
    'gifDelegated',
    '.gif-card',
    '.gif-thumb[data-gif-src]',
    img => {
      if (!img.dataset.gifSrc) return;
      img.onload = () => updateItemAspectFromMedia(img);
      img.src = img.dataset.gifSrc;
      img.classList.add('playing');
    },
    img => {
      img.onload = null;
      img.onerror = null;
      img.classList.remove('playing');
      img.removeAttribute('src');
    }
  );
}

function bindVideoPreviewEvents() {
  bindGridHoverPreview(
    'videoDelegated',
    '.video-card',
    '.video-thumb[data-preview-src]',
    video => scheduleVideoPreview(video),
    video => clearElTimer(video, 'previewTimer')
  );
}

function isVideoPreviewNearLoadWindow(video, cachedViewport = null) {
  return isNearViewport(video, 200, cachedViewport);
}

function observeVideoPreviews(scopeCards = null) {
  if (!videoPreviewObserver) {
    videoPreviewObserver = new IntersectionObserver(entries => {
      entries.forEach(entry => {
        if (entry.isIntersecting) {
          intersectingVideoPreviews.add(entry.target);
          queueVideoPreview(entry.target);
          videoPreviewObserver?.unobserve(entry.target);
        } else {
          intersectingVideoPreviews.delete(entry.target);
        }
      });
    }, { root: $('#gridContainer') || null, rootMargin: '200px' });
  }
  queryElementsInScope(scopeCards, '.video-thumb[data-preview-src]').forEach(video => {
    const d = video.dataset;
    if (d.previewObserved === '1' || d.loading === '1' || d.loaded === '1') return;
    d.previewObserved = '1';
    videoPreviewObserver.observe(video);
  });
}

function scheduleVideoPreview(video) {
  if (!video.dataset.previewSrc || video.dataset.loading === '1' || video.dataset.loaded === '1') return;
  clearElTimer(video, 'previewTimer');
  video.dataset.previewTimer = String(setTimeout(() => {
    delete video.dataset.previewTimer;
    intersectingVideoPreviews.add(video);
    queueVideoPreview(video);
  }, VIDEO_PREVIEW_HOVER_DELAY_MS));
}

function queueVideoPreview(video) {
  if (!video.dataset.previewSrc || video.dataset.loading === '1' || video.dataset.loaded === '1') return;
  if (!pendingVideoPreviews.includes(video)) pendingVideoPreviews.push(video);
  pumpVideoPreviewQueue();
}

function pumpVideoPreviewQueue() {
  let cachedViewport = null;
  let viewportRead = false;
  while (activeVideoPreviewLoads < MAX_VIDEO_PREVIEW_LOADS && pendingVideoPreviews.length) {
    const video = pendingVideoPreviews.shift();
    if (!video.isConnected || !video.dataset.previewSrc || video.dataset.loading === '1' || video.dataset.loaded === '1') continue;
    if (!intersectingVideoPreviews.has(video)) {
      if (!viewportRead) {
        const container = $('#gridContainer');
        cachedViewport = container ? container.getBoundingClientRect() : null;
        viewportRead = true;
      }
      if (!isVideoPreviewNearLoadWindow(video, cachedViewport)) {
        if (video.isConnected && video.dataset.previewSrc && videoPreviewObserver) {
          videoPreviewObserver.observe(video);
        }
        continue;
      }
    }
    intersectingVideoPreviews.delete(video);
    activeVideoPreviewLoads += 1;
    video.dataset.loading = '1';
    video.classList.add('loading');
    video.onload = () => finishVideoPreview(video, true);
    video.onerror = () => finishVideoPreview(video, false, true);
    video.dataset.previewLoadTimer = String(
      setTimeout(() => finishVideoPreview(video, false, true), VIDEO_PREVIEW_LOAD_TIMEOUT_MS)
    );
    video.src = video.dataset.previewSrc;
  }
}

function finishVideoPreview(video, loaded, clearSource = false) {
  if (video.dataset.loading === '1') activeVideoPreviewLoads = Math.max(0, activeVideoPreviewLoads - 1);
  clearElTimer(video, 'previewLoadTimer');
  delete video.dataset.loading;
  video.onload = null;
  video.onerror = null;
  video.classList.remove('loading');
  if (loaded) {
    video.dataset.loaded = '1';
    video.classList.add('ready');
    updateItemAspectFromMedia(video);
  }
  if (clearSource) video.removeAttribute('src');
  pumpVideoPreviewQueue();
}

export function releaseAllVideoPreviewLoads(includeLoaded = false) {
  if (videoPreviewObserver) {
    videoPreviewObserver.disconnect();
    videoPreviewObserver = null;
  }
  intersectingVideoPreviews = new WeakSet();
  const selector = includeLoaded ? '#grid .video-thumb' : '#grid .video-thumb:not([data-loaded="1"])';
  const videos = new Set([...pendingVideoPreviews, ...$$(selector)]);
  pendingVideoPreviews.splice(0);
  activeVideoPreviewLoads = 0;
  videos.forEach(video => resetVideoNode(video, { clearReady: true }));
}

export function releaseAllVideoPreviews() {
  releaseAllVideoPreviewLoads(true);
}

export function captureGridScrollAnchor() {
  const container = $('#gridContainer');
  if (!container) return null;
  const containerRect = container.getBoundingClientRect();
  const cards = getGridCards();
  let fullyVisible = null;
  let fullyVisibleRect = null;
  let fullyVisibleIndex = -1;
  let partiallyVisible = null;
  let partiallyVisibleRect = null;
  let partiallyVisibleIndex = -1;
  if (cards.length > 0) {
    let lo = 0;
    let hi = cards.length - 1;
    let firstCandidate = cards.length;
    while (lo <= hi) {
      const mid = (lo + hi) >>> 1;
      if (cards[mid].getBoundingClientRect().bottom > containerRect.top) {
        firstCandidate = mid;
        hi = mid - 1;
      } else {
        lo = mid + 1;
      }
    }
    if (firstCandidate < cards.length) {
      const candidateRect = cards[firstCandidate].getBoundingClientRect();
      let start = firstCandidate;
      for (let steps = 0; start > 0 && steps < 16; steps += 1) {
        const prevRect = cards[start - 1].getBoundingClientRect();
        if (prevRect.bottom <= containerRect.top && prevRect.top < candidateRect.top - 4) break;
        start -= 1;
      }
      for (let i = start; i < cards.length; i += 1) {
        const card = cards[i];
        const rect = card.getBoundingClientRect();
        if (rect.top >= containerRect.top && rect.bottom <= containerRect.bottom) {
          fullyVisible = card;
          fullyVisibleRect = rect;
          fullyVisibleIndex = i;
          break;
        }
        if (!partiallyVisible && rect.bottom > containerRect.top && rect.top < containerRect.bottom) {
          partiallyVisible = card;
          partiallyVisibleRect = rect;
          partiallyVisibleIndex = i;
        }
        if (rect.top >= containerRect.bottom && partiallyVisible) break;
      }
    }
  }
  const firstVisible = fullyVisible || partiallyVisible || cards[0] || null;
  const documentScroller = document.scrollingElement || document.documentElement;
  const actualScrollSource = container.scrollHeight > container.clientHeight + 1 ? 'grid' : 'document';
  const scrollTarget = actualScrollSource === 'grid' ? container : documentScroller;
  const editBarHeight = $('#editBar') ? Math.round($('#editBar').getBoundingClientRect().height) : 0;
  if (!firstVisible) {
    return {
      id: null, nextIds: [], orderedIds: [], visibleIndex: -1, viewportTop: null, offset: 0,
      fallbackScrollTop: scrollTarget ? scrollTarget.scrollTop : 0,
      gridScrollTop: container.scrollTop, edit_bar_height: editBarHeight, actualScrollSource,
    };
  }
  const visibleIndex = fullyVisible ? fullyVisibleIndex : (partiallyVisible ? partiallyVisibleIndex : 0);
  const firstVisibleRect = fullyVisibleRect || partiallyVisibleRect || firstVisible.getBoundingClientRect();
  const cachedIds = (gridCardIdsCache && gridCardIdsRev === gridContentRevision && cards === gridCardList)
    ? gridCardIdsCache
    : null;
  const orderedIds = cachedIds || cards.map(card => card.dataset.id).filter(Boolean);
  if (!cachedIds && cards === gridCardList) {
    gridCardIdsRev = gridContentRevision;
    gridCardIdsCache = orderedIds;
  }
  return {
    id: firstVisible.dataset.id,
    orderedIds,
    visibleIndex,
    viewportTop: firstVisibleRect.top,
    offset: firstVisibleRect.top - containerRect.top,
    fallbackScrollTop: scrollTarget ? scrollTarget.scrollTop : container.scrollTop,
    gridScrollTop: container.scrollTop,
    edit_bar_height: editBarHeight,
    actualScrollSource,
  };
}

export function restoreGridScrollAnchor(anchor) {
  const container = $('#gridContainer');
  if (!anchor || !container) return { restored: false, missing_anchor: true };
  let target = anchor.id ? getGridCardById(anchor.id) : null;
  if (!target && anchor.id && virtualActive && virtualItemToRow.has(Number(anchor.id))) {
    target = materializeVirtualRowForItemId(anchor.id);
  }
  if (!target) {
    const cardsById = new Map(getGridCards().map(card => [String(card.dataset.id), card]));
    target = anchor.id ? (cardsById.get(String(anchor.id)) || null) : null;
    if (!target) {
      const oldIds = (anchor.orderedIds || []).map(String);
      const originalIndex = Math.max(
        0, Number.isFinite(anchor.visibleIndex) ? anchor.visibleIndex : oldIds.indexOf(String(anchor.id))
      );
      const tailIds = oldIds.slice(originalIndex + 1);
      const fallbackId = tailIds.find(id => cardsById.has(id));
      target = fallbackId ? cardsById.get(fallbackId) : null;
      if (!target && virtualActive) {
        const vId = tailIds.find(id => virtualItemToRow.has(Number(id)));
        target = vId ? materializeVirtualRowForItemId(vId) : null;
      }
    }
  }
  const documentScroller = document.scrollingElement || document.documentElement;
  const scrollTarget = anchor.actualScrollSource === 'document' ? documentScroller : container;
  const maxScrollTop = Math.max(0, scrollTarget.scrollHeight - scrollTarget.clientHeight);
  const editBarHeight = $('#editBar') ? Math.round($('#editBar').getBoundingClientRect().height) : 0;
  const scrollSource = scrollTarget === document.scrollingElement ? 'document' : 'grid';
  const beforeTop = Number.isFinite(anchor.viewportTop) ? anchor.viewportTop : null;
  if (target) {
    const containerRect = container.getBoundingClientRect();
    const targetRect = target.getBoundingClientRect();
    const topDelta = Number.isFinite(beforeTop)
      ? targetRect.top - anchor.viewportTop
      : targetRect.top - containerRect.top - anchor.offset;
    const beforeScrollTop = scrollTarget.scrollTop;
    let afterRect = targetRect;
    if (Math.abs(topDelta) >= 0.5) {
      scrollTarget.scrollTop = Math.max(0, Math.min(scrollTarget.scrollTop + topDelta, maxScrollTop));
      afterRect = target.getBoundingClientRect();
    }
    const id = target.dataset.id ? Number(target.dataset.id) : null;
    return {
      restored: true,
      id,
      first_visible_id: id,
      before_top: beforeTop,
      after_top: afterRect.top,
      top_delta: beforeTop == null ? null : afterRect.top - beforeTop,
      requested_delta: topDelta,
      applied_scroll_delta: scrollTarget.scrollTop - beforeScrollTop,
      scroll_source: scrollSource,
      grid_scroll_top: Math.round(container.scrollTop),
      edit_bar_height: editBarHeight,
    };
  }
  scrollTarget.scrollTop = Math.max(0, Math.min(anchor.fallbackScrollTop || 0, maxScrollTop));
  return {
    restored: false,
    fallback: true,
    first_visible_id: null,
    before_top: beforeTop,
    after_top: null,
    top_delta: null,
    scroll_source: scrollSource,
    grid_scroll_top: Math.round(container.scrollTop),
    edit_bar_height: editBarHeight,
  };
}
