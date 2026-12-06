// Grid rendering: keyed card reconcile, lazy image/video queues, marquee
// selection, favorites, and the scroll anchor used by silent reloads.

import { API } from '../api.js';
import { state, isActionBusy, setActionBusy } from '../store.js';
import {
  $, $$, escHtml, buttonIcon, downloadFileName, renderTagNamesHtml, fileExtensionLabel,
} from '../utils.js';
import { computeJustifiedRows, justifiedRowHeight } from '../justified.js';
import { toast, logUiAction, collectSelectionLayoutLogContext } from '../logging.js';
import { t } from '../i18n.js';
import {
  renderTagSearchResults, isGlobalSearchActive, renderSidebar, renderMediaFilter, loadItemsPreservingDepth,
} from './sidebar.js';
import { toggleSelect, selectOnly, applySelectionChange, scheduleCharacterTagSuggestions, executeBundleSelectedItems, classifyItems } from './editbar.js';
import { openLightbox } from './lightbox.js';
import { openArchiveModal } from './archive_modal.js';
import { selectArtist } from '../router.js';

const SELECTION_MARQUEE_THRESHOLD_PX = 10;
const CARD_DRAG_MARQUEE_THRESHOLD_PX = 20;
const MAX_IMAGE_LOADS_DESKTOP = 6;
const MAX_IMAGE_LOADS_MOBILE = 4;
const MAX_IMAGE_LOADS = MAX_IMAGE_LOADS_DESKTOP;
const IMAGE_OBSERVER_ROOT_MARGIN = '480px';
const IMAGE_LOAD_TIMEOUT_MS = 12000;
const MAX_GIF_ASPECT_PROBES = 3;
const MAX_VIDEO_PREVIEW_LOADS = 1;
const VIDEO_PREVIEW_HOVER_DELAY_MS = 250;
const VIDEO_PREVIEW_LOAD_TIMEOUT_MS = 8000;

let activeVideoPreviewLoads = 0;
const pendingVideoPreviews = [];
let videoPreviewObserver = null;
let activeImageLoads = 0;
const pendingImageLoads = [];
let imageObserver = null;
let intersectingImages = new WeakSet();

function currentMaxImageLoads() {
  return (typeof window !== 'undefined' && window.innerWidth <= 768)
    ? MAX_IMAGE_LOADS_MOBILE
    : MAX_IMAGE_LOADS_DESKTOP;
}

// Id -> item lookup memoized on the state.allItems array reference. The hot
// paths below (thumbnail aspect backfill, marquee hit-testing) ran a linear
// scan per call, which is O(n^2) across a full page of thumbnails or a single
// pointermove storm. allItems is only ever replaced, never mutated in place,
// so a map built from one array reference stays valid until that reference
// changes; mutated item fields are shared through the same object references.
let itemByIdMemo = {source: null, len: 0, map: null};

export function itemsByIdMap() {
  const items = state.allItems || [];
  if (itemByIdMemo.source === items && itemByIdMemo.map) {
    if (items.length > itemByIdMemo.len) {
      for (let i = itemByIdMemo.len; i < items.length; i += 1) {
        const item = items[i];
        if (item && item.id != null) itemByIdMemo.map.set(Number(item.id), item);
      }
      itemByIdMemo.len = items.length;
    } else if (items.length < itemByIdMemo.len) {
      itemByIdMemo = {
        source: items,
        len: items.length,
        map: new Map(items.map(item => [Number(item.id), item])),
      };
    }
    return itemByIdMemo.map;
  }
  itemByIdMemo = {
    source: items,
    len: items.length,
    map: new Map(items.map(item => [Number(item.id), item])),
  };
  return itemByIdMemo.map;
}

// Bumped whenever #grid children are (re)built so caches that captured DOM
// geometry (the marquee card layout) know their snapshot is stale.
let gridContentRevision = 0;

function bumpGridContentRevision() {
  gridContentRevision += 1;
}

export function syncSelectedCards(root = $('#grid'), cards = null, changedIds = null) {
  const applyCardSelectedState = (card, selected) => {
    card.classList.toggle('selected', selected);
    const first = card.firstElementChild;
    const chk = first && first.classList && first.classList.contains('check')
      ? first
      : (typeof card.querySelector === 'function' ? card.querySelector('.check') : null);
    if (chk) {
      chk.classList.toggle('visible', selected);
      chk.classList.toggle('checked', selected);
      chk.setAttribute?.('aria-checked', selected ? 'true' : 'false');
    }
  };
  if (Array.isArray(cards)) {
    if (cards.length === 0) return;
    if (state.selectedIds.size === 0) {
      let hasAnySelected = false;
      for (let i = 0; i < cards.length; i += 1) {
        const card = cards[i];
        if (!card) continue;
        if (card.classList && card.classList.contains('selected')) {
          hasAnySelected = true;
          break;
        }
        const first = card.firstElementChild;
        if (first && first.classList && (first.classList.contains('visible') || first.classList.contains('checked'))) {
          hasAnySelected = true;
          break;
        }
      }
      if (!hasAnySelected) return;
    }
    for (let i = 0; i < cards.length; i += 1) {
      const card = cards[i];
      if (!card || !card.dataset || card.dataset.id == null) continue;
      const cid = Number(card.dataset.id);
      applyCardSelectedState(card, state.selectedIds.has(cid));
    }
    return;
  }
  const scope = root || document;
  if (!scope.querySelectorAll) return;
  if (Array.isArray(changedIds)) {
    if (changedIds.length === 0) return;
    if (typeof scope.querySelector === 'function' && changedIds.length <= 200) {
      let allMatched = true;
      for (let i = 0; i < changedIds.length; i += 1) {
        const cid = Number(changedIds[i]);
        const card = scope.querySelector(`.card[data-id="${cid}"]`);
        if (!card) {
          allMatched = false;
          break;
        }
        applyCardSelectedState(card, state.selectedIds.has(cid));
      }
      if (allMatched) return;
    }
  }
  if (state.selectedIds.size === 0 && typeof scope.querySelector === 'function' && !scope.querySelector('.card.selected, .check.visible, .check.checked')) {
    return;
  }
  scope.querySelectorAll('.card[data-id]').forEach(card => {
    const cid = Number(card.dataset.id);
    applyCardSelectedState(card, state.selectedIds.has(cid));
  });
}

// Justified layout (§3.3): the browse grid (gallery/compact views) renders
// equal-height rows that preserve each item's aspect ratio. List view and
// duplicate groups keep the CSS-column layouts. Tag-only search chips live
// in their own container above the grid, so they no longer force flat rows.
function isJustifiedTarget(duplicatesOnly) {
  if (duplicatesOnly || state.view === 'list') return false;
  // Mobile column preference is a real slot count: 2/3 columns render the
  // fixed CSS grid (views.css repeats var(--mobile-grid-columns)) so narrow
  // slots never depend on a row-height hint; only the 1-column tier keeps the
  // justified full-width natural-aspect rows. Desktop stays justified.
  if (justifiedOptions().mobile && state.mobileColumns !== 1) return false;
  return true;
}

function justifiedOptions() {
  const mobile = window.innerWidth <= 768;
  return {
    mobile,
    // The saved column preference is a mobile layout contract. Forwarding it
    // on desktop let a stored 1-column choice render every desktop card as a
    // full-width natural-aspect row instead of equal-height justified rows.
    mobileColumns: mobile ? state.mobileColumns : undefined,
  };
}

function cardEntry(item, idx) {
  const plain = buildItemCardHtml(item, idx);
  const key = itemCardRenderKey(plain);
  return {
    item,
    idx,
    key,
    html: plain.replace(
      `data-id="${item.id}"`,
      `data-id="${item.id}" data-rk="${key}"`,
    ),
  };
}

function collectGridCards(grid) {
  const byId = new Map();
  Array.from(grid.children).forEach(node => {
    if (node.classList && node.classList.contains('jrow')) {
      Array.from(node.children).forEach(card => {
        if (card.dataset && card.dataset.id) byId.set(card.dataset.id, card);
      });
    } else if (node.dataset && node.dataset.id) {
      byId.set(node.dataset.id, node);
    }
  });
  return byId;
}

function justifiedTargetRowHeight() {
  return justifiedRowHeight(state.view === 'compact' ? 'compact' : 'grid', justifiedOptions());
}

// Partition items into justified rows and park one node per item into its row
// cell. Nodes come from `resolveNode(id)`; sizes are applied as inline styles
// so render keys stay size-independent and relayouts reuse loaded thumbnails.
function applyJustifiedRows(grid, items, resolveNode, gridWidth, mode) {
  const width = gridWidth
    || grid.clientWidth
    || ($('#gridContainer') || {}).clientWidth
    || window.innerWidth;
  const rows = computeJustifiedRows(items, width, justifiedTargetRowHeight(), justifiedOptions());
  const fragment = document.createDocumentFragment();
  rows.forEach(row => {
    const rowDiv = document.createElement('div');
    rowDiv.className = 'jrow';
    if (row.trailing || row.single) rowDiv.dataset.trailing = '1';
    row.items.forEach(cell => {
      const node = resolveNode(String(cell.item.id), cell);
      if (!node) return;
      node.style.width = `${Math.round(cell.width)}px`;
      node.style.setProperty('--jh', `${Math.round(cell.height)}px`);
      rowDiv.appendChild(node);
    });
    fragment.appendChild(rowDiv);
  });
  const rowNodes = Array.from(fragment.children || []);
  if (mode === 'append') grid.appendChild(fragment);
  else grid.replaceChildren(fragment);
  return rowNodes;
}

function parseCardNodesBatch(entries, targetMap) {
  if (!entries.length) return;
  const template = document.createElement('template');
  template.innerHTML = entries.map(entry => entry.html).join('');
  const children = template.content?.children;
  if (children && children.length === entries.length) {
    const parsed = Array.from(children);
    for (let i = 0; i < parsed.length; i += 1) {
      targetMap.set(String(entries[i].item.id), parsed[i]);
    }
    return;
  }
  // Fallback for minimal test stubs where template.content only exposes firstElementChild.
  for (let i = 0; i < entries.length; i += 1) {
    template.innerHTML = entries[i].html;
    const node = template.content.firstElementChild;
    if (node) targetMap.set(String(entries[i].item.id), node);
  }
}

// Silent-refresh path for the justified grid: unchanged cards keep their live
// DOM, everything lands in freshly computed rows.
function justifyReplace(grid, entries, previousById) {
  const nodesById = new Map();
  const freshEntries = [];
  for (let i = 0; i < entries.length; i += 1) {
    const entry = entries[i];
    const id = String(entry.item.id);
    const previous = previousById ? previousById.get(id) : null;
    if (previous && previous.dataset.rk === entry.key) {
      previous.dataset.idx = String(entry.idx);
      nodesById.set(id, previous);
    } else {
      freshEntries.push(entry);
    }
  }
  parseCardNodesBatch(freshEntries, nodesById);
  return applyJustifiedRows(grid, entries.map(entry => entry.item), id => nodesById.get(id), 0, 'replace');
}

// Infinite-scroll append: the previous trailing row merges into the new page's
// layout so rows stay seamless; its cards are reused, thumbs included.
function justifyAppend(grid, entries, reuse) {
  const nodesById = new Map(reuse);
  const freshEntries = [];
  for (let i = 0; i < entries.length; i += 1) {
    const entry = entries[i];
    if (!nodesById.has(String(entry.item.id))) freshEntries.push(entry);
  }
  parseCardNodesBatch(freshEntries, nodesById);
  return applyJustifiedRows(
    grid,
    entries.map(entry => entry.item),
    id => nodesById.get(id) || null,
    0,
    'append',
  );
}

function collectCardsFromNodes(nodes) {
  if (!Array.isArray(nodes) || nodes.length === 0) return [];
  const cards = [];
  for (let i = 0; i < nodes.length; i += 1) {
    const node = nodes[i];
    if (!node) continue;
    if (node.classList && node.classList.contains('jrow') && node.children) {
      for (let j = 0; j < node.children.length; j += 1) {
        const child = node.children[j];
        if (child && child.dataset && child.dataset.id != null) cards.push(child);
      }
    } else if (node.dataset && node.dataset.id != null) {
      cards.push(node);
    }
  }
  return cards;
}

// Surgically patch a single grid card's tag/date metadata in place without
// rebuilding justified `.jrow` containers or re-running full grid reconcile.
export function patchGridCard(itemId) {
  const numericId = Number(itemId);
  if (!Number.isFinite(numericId)) return false;
  const item = itemsByIdMap().get(numericId)
    || (state.allItems || []).find(row => row && Number(row.id) === numericId);
  if (!item) return false;
  const card = $(`#grid .card[data-id="${item.id}"]`);
  if (!card || typeof card.querySelector !== 'function') return false;
  const info = card.querySelector('.info');
  if (!info) return false;
  const recognizedDateHtml = renderRecognizedDatePreview(item);
  const cardMetaFields = [renderTagNamesHtml(item.tags), recognizedDateHtml].filter(part => part);
  let metaRow = typeof info.querySelector === 'function' ? info.querySelector('.card-meta') : null;
  if (cardMetaFields.length > 0) {
    if (!metaRow) {
      metaRow = document.createElement('div');
      metaRow.className = 'date card-meta';
      const titleRow = typeof info.querySelector === 'function' ? info.querySelector('.card-title-row') : null;
      if (titleRow && typeof titleRow.after === 'function') {
        titleRow.after(metaRow);
      } else {
        info.appendChild(metaRow);
      }
    }
    metaRow.innerHTML = cardMetaFields.join('');
  } else if (metaRow) {
    metaRow.remove();
  }
  const idx = Number(card.dataset && card.dataset.idx);
  const plain = buildItemCardHtml(item, Number.isFinite(idx) ? idx : 0);
  if (card.dataset) card.dataset.rk = itemCardRenderKey(plain);
  return true;
}

// Window resizes re-partition rows once per settle; card nodes are reused as-is.
let justifiedResizeTimer = 0;
export function scheduleJustifiedRelayout() {
  clearTimeout(justifiedResizeTimer);
  justifiedResizeTimer = setTimeout(() => {
    const grid = $('#grid');
    if (!grid || !grid.classList.contains('justified') || !grid.childElementCount) return;
    bumpGridContentRevision();
    const nodesById = collectGridCards(grid);
    applyJustifiedRows(grid, state.allItems, id => nodesById.get(id), 0, 'replace');
  }, 150);
}

export function renderGrid() {
  const grid = $('#grid');
  if (!grid) return;
  bumpGridContentRevision();
  const items = state.allItems;
  // Sync the tag-results container first: it sits outside #grid and must also
  // hide on the early returns below (e.g. leaving an artist clears the view).
  const tagResultsVisible = renderTagSearchResults();
  const globalSearch = isGlobalSearchActive();

  if (!state.currentArtist && !globalSearch) {
    releaseAllImageLoads();
    releaseAllVideoPreviews();
    grid.replaceChildren();
    renderLibraryEmptyState();
    return;
  }

  if (items.length === 0 && !tagResultsVisible) {
    releaseAllImageLoads();
    releaseAllVideoPreviews();
   grid.innerHTML = state.itemsLoadError
      ? '<div class="empty library-empty-compact">加载失败，请重试</div>'
      : state.duplicatesOnly
        ? '<div class="empty library-empty-compact">当前范围没有重复文件</div>'
        : '<div class="empty library-empty-compact">当前范围没有文件</div>';
    return;
  }

  const justified = isJustifiedTarget(state.duplicatesOnly);
  grid.className = state.duplicatesOnly ? 'duplicate-groups' : 'grid';
  if (!state.duplicatesOnly && state.view === 'compact') grid.classList.add('compact');
  if (!state.duplicatesOnly && state.view === 'list') grid.classList.add('list');
  if (justified) grid.classList.add('justified');

  // Silent refreshes reuse unchanged cards so loaded thumbnails never flash.
  if (!state.duplicatesOnly && grid.childElementCount > 0) {
    reconcileGridCards(grid, items);
    return;
  }

  releaseAllImageLoads();
  releaseAllVideoPreviews();
  if (justified) {
    justifyReplace(grid, items.map((item, idx) => cardEntry(item, idx)), null);
  } else {
    const html = state.duplicatesOnly ? renderDuplicateGroups(items) : renderItemCards(items, 0);
    grid.innerHTML = html;
  }
  syncSelectedCards(grid);
  bindGridEvents();
  observeImages();
  bindGifPreviewEvents();
  bindVideoPreviewEvents();
  observeVideoPreviews();
}

export function appendItemsToGrid(items, startIndex) {
  if (!items.length) return;
  bumpGridContentRevision();
  // ponytail: duplicate pages are small and rerendering keeps cross-page groups correct.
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
    if (lastTrailing) {
      const itemMap = itemsByIdMap();
      const carried = [];
      Array.from(lastTrailing.children).forEach(card => {
        const idStr = card.dataset.id;
        reuse.set(idStr, card);
        const row = itemMap.get(Number(idStr));
        if (row) carried.push(row);
      });
      lastTrailing.remove();
      tail = [...carried, ...tail];
      tailStart = startIndex - carried.length;
    }
    const appendedRows = justifyAppend(grid, tail.map((item, offset) => cardEntry(item, tailStart + offset)), reuse);
    const appendedCards = collectCardsFromNodes(appendedRows);
    syncSelectedCards(grid, appendedCards);
    bindGridEvents();
    observeImages(appendedCards);
    bindGifPreviewEvents();
    bindVideoPreviewEvents();
    observeVideoPreviews(appendedCards);
    return;
  }
  const prevLastChild = grid.lastElementChild || null;
  const prevChildCount = grid.children ? grid.children.length : 0;
  grid.insertAdjacentHTML('beforeend', renderItemCards(items, startIndex));
  const appendedCards = [];
  if (prevLastChild && prevLastChild.nextElementSibling) {
    for (let node = prevLastChild.nextElementSibling; node; node = node.nextElementSibling) {
      if (node.dataset && node.dataset.id != null) appendedCards.push(node);
    }
  } else if (!prevLastChild && grid.firstElementChild) {
    for (let node = grid.firstElementChild; node; node = node.nextElementSibling) {
      if (node.dataset && node.dataset.id != null) appendedCards.push(node);
    }
  } else if (grid.children && grid.children.length > prevChildCount) {
    for (let i = prevChildCount; i < grid.children.length; i += 1) {
      const node = grid.children[i];
      if (node && node.dataset && node.dataset.id != null) appendedCards.push(node);
    }
  }
  syncSelectedCards(grid, appendedCards);
  bindGridEvents();
  observeImages(appendedCards);
  bindGifPreviewEvents();
  bindVideoPreviewEvents();
  observeVideoPreviews(appendedCards);
}

// Leaving the justified engine: card nodes reused from a justified partition
// still carry the inline width/--jh of their old row cell. Clear them so the
// list/duplicate/fixed-grid CSS slots size themselves again.
function clearJustifiedInlineSizes(node) {
  if (!node || !node.style) return;
  node.style.width = '';
  node.style.removeProperty('--jh');
}

// Keyed card reuse for silent refreshes: a card whose render key is unchanged
// keeps its live DOM (loaded images included); only new or changed cards are
// rebuilt. Position stability is handled by the scroll anchor in this module.
function reconcileGridCards(grid, items) {
  bumpGridContentRevision();
  const previousById = collectGridCards(grid);
  if (grid.classList.contains('justified')) {
    justifyReplace(grid, items.map((item, idx) => cardEntry(item, idx)), previousById);
    syncSelectedCards(grid);
    bindGridEvents();
    observeImages();
    bindGifPreviewEvents();
    bindVideoPreviewEvents();
    observeVideoPreviews();
    return;
  }
  const template = document.createElement('template');
  const nextNodes = [];
  items.forEach((item, idx) => {
    const plain = buildItemCardHtml(item, idx);
    const key = itemCardRenderKey(plain);
    const previous = previousById.get(String(item.id));
    if (previous && previous.dataset.rk === key) {
      previous.dataset.idx = String(idx);
      clearJustifiedInlineSizes(previous);
      nextNodes.push(previous);
      return;
    }
    template.innerHTML = plain.replace(
      `data-id="${item.id}"`,
      `data-id="${item.id}" data-rk="${key}"`,
    );
    const node = template.content.firstElementChild;
    if (node) nextNodes.push(node);
  });
  grid.replaceChildren(...nextNodes);
  syncSelectedCards(grid);
  bindGridEvents();
  observeImages();
  bindGifPreviewEvents();
  bindVideoPreviewEvents();
  observeVideoPreviews();
}

function renderDuplicateGroups(items) {
  const groups = [];
  items.forEach(item => {
    const hash = String(item.content_hash || '');
    const current = groups[groups.length - 1];
    if (!current || current.hash !== hash) groups.push({hash, items: []});
    groups[groups.length - 1].items.push(item);
  });
  const viewClass = state.view === 'compact' ? ' compact' : (state.view === 'list' ? ' list' : '');
  let startIndex = 0;
  return groups.map((group, index) => {
    const cards = renderItemCards(group.items, startIndex);
    startIndex += group.items.length;
    const count = state.hasMoreItems && index === groups.length - 1
      ? t('已加载 {count} 个相同文件', {count: group.items.length})
      : t('{count} 个相同文件', {count: group.items.length});
    return `<section class="duplicate-file-group">
      <div class="duplicate-file-group-title">${count}</div>
      <div class="duplicate-file-group-items grid${viewClass}">${cards}</div>
    </section>`;
  }).join('');
}

function renderRecognizedDatePreview(item) {
  const date = String(item.display_date || item.date || '').trim();
  if (!/^\d{4}-\d{2}(-\d{2})?$/.test(date)) return '';
  const cls = String(item.manual_date || '').trim() ? ' recognized-date manual' : ' recognized-date';
  return `<span class="${cls}" title="${String(item.manual_date || '').trim() ? t('手动设置的日期') : t('扫描检测到的日期')}">${escHtml(date)}</span>`;
}

export function itemCardRenderKey(html) {
  html = html.replace(/data-idx="\d+"/, 'data-idx=""');
  // Language-independent key: title/aria-label values change with the UI
  // language (they carry t() output and item names) but not with item content.
  // Content changes still move the key through the title text, classes, and
  // data attributes, so a language switch can never rebuild unchanged cards.
  html = html.replace(/title="[^"]*"/g, 'title=""');
  html = html.replace(/aria-label="[^"]*"/g, 'aria-label=""');
  let hash = 5381;
  for (let i = 0; i < html.length; i += 1) {
    hash = ((hash << 5) + hash + html.charCodeAt(i)) | 0;
  }
  return `${(hash >>> 0).toString(36)}:${html.length.toString(36)}`;
}

function renderItemCardHtml(item, idx) {
  const html = buildItemCardHtml(item, idx);
  return html.replace(
    `data-id="${item.id}"`,
    `data-id="${item.id}" data-rk="${itemCardRenderKey(html)}"`,
  );
}

function renderItemCards(items, startIndex = 0) {
  let html = '';
  items.forEach((item, offset) => {
    html += renderItemCardHtml(item, startIndex + offset);
  });
  return html;
}

function mediaFilePlaceholder(label, icon = 'file') {
  const skipAttr = icon === 'file' ? ' data-i18n-skip' : '';
  return `<div class="media-file-icon">${buttonIcon(icon)}<span class="media-file-label"${skipAttr}>${escHtml(label)}</span></div>`;
}

function buildItemCardHtml(item, idx) {
    const selected = state.selectedIds.has(item.id);
    const sel = selected ? ' selected' : '';
    const chk = selected ? ' checked' : '';
    const mediaType = item.media_type || (item.is_archive ? 'archive' : 'image');
    const isArchive = mediaType === 'archive' || item.is_archive;
    const fileUrl = API.fileUrl(item.file_path, fileVersionParam(item));
    const previewFileUrl = API.previewUrl(item.file_path, fileVersionParam(item), IMAGE_PREVIEW_MAX_EDGE);
    const checkVisible = selected ? ' visible' : '';
    const imagePriority = idx < IMAGE_PRIORITY_HIGH_COUNT ? 'high' : 'low';
    const recognizedDateHtml = renderRecognizedDatePreview(item);
    const cardMetaFields = [renderTagNamesHtml(item.tags), recognizedDateHtml].filter(part => part);
    const cardMetaRow = cardMetaFields.length
      ? `<div class="date card-meta">${cardMetaFields.join('')}</div>`
      : '';
    // Translated slots stay literal-first-argument t() calls (the drift guard
    // checks them); visible label text stays Chinese source so the render key
    // and the DOM auto-translation both keep working.
    const favoriteLabel = item.favorite ? t('取消收藏') : t('收藏');
    const favoriteAria = item.favorite
      ? t('取消收藏 {name}', {name: escHtml(item.file_name)})
      : t('收藏 {name}', {name: escHtml(item.file_name)});
    const favorite = `<button class="btn btn-ghost btn-icon card-favorite${item.favorite ? ' active' : ''}" type="button" data-favorite="${item.id}" title="${favoriteLabel}" aria-label="${favoriteAria}" aria-pressed="${item.favorite ? 'true' : 'false'}"><span data-favorite-glyph aria-hidden="true">${buttonIcon(item.favorite ? 'starFilled' : 'star')}</span></button>`;
    const download = `<a class="btn btn-ghost btn-icon card-download" data-download href="${fileUrl}" download="${escHtml(downloadFileName(item))}" title="${t('下载文件')}" aria-label="${t('下载 {name}', {name: escHtml(item.file_name)})}">${buttonIcon('download')}</a>`;
    // Full file name stays reachable on every card (hover/AT tooltip) even
    // when the one-line title truncates.
    const titleRow = `<div class="card-title-row"><div class="file-name" data-i18n-skip title="${escHtml(item.file_name)}">${escHtml(item.file_name)}</div></div>`;
    const cardActions = `<div class="card-actions">${favorite}${download}</div>`;
    const artistJump = isGlobalSearchActive() && item.artist_id
      ? `<button class="btn btn-ghost artist-jump" type="button" data-artist-jump="${item.artist_id}" title="${t('转到 {name}', {name: escHtml(item.artist_name || '画师')})}">转到画师</button>`
      : '';

    const cardAria = escHtml(item.file_name || '');
    const checkAria = escHtml(t('选择 {name}', {name: item.file_name || ''}));
    const checkBoxHtml = `<div class="check${checkVisible}${chk}" data-check="${item.id}" role="checkbox" tabindex="0" aria-checked="${selected ? 'true' : 'false'}" aria-label="${checkAria}"></div>`;

    if (isArchive) {
      const archiveExt = fileExtensionLabel(item.file_name || item.file_path, 'ZIP');
      return `<div class="card archive-card${sel}" data-id="${item.id}" data-idx="${idx}" role="group" tabindex="0" aria-label="${cardAria}">
        ${checkBoxHtml}
        ${cardActions}
        ${mediaFilePlaceholder(archiveExt)}
        <div class="info">
          ${titleRow}
          ${cardMetaRow}
          ${artistJump}
        </div>
      </div>`;
    }
    if (mediaType === 'video') {
      const previewUrl = escHtml(videoPreviewUrl(item));
      return `<div class="card video-card${sel}" data-id="${item.id}" data-idx="${idx}" role="group" tabindex="0" aria-label="${cardAria}">
        ${checkBoxHtml}
        ${cardActions}
        <div class="video-preview">
          <img class="video-thumb" data-preview-src="${previewUrl}" alt="" decoding="async" draggable="false">
          ${mediaFilePlaceholder(t('播放'), 'play')}
        </div>
        <div class="info">
          ${titleRow}
          ${cardMetaRow}
          ${artistJump}
        </div>
      </div>`;
    }
    if (mediaType === 'source') {
      const sourceExt = fileExtensionLabel(item.file_name || item.file_path, 'SRC');
      const canPreviewSource = /\.(psd|psb|clip)$/i.test(item.file_name || item.file_path || '');
      const sourceBody = canPreviewSource
        ? `<div class="source-preview">
          <img class="thumb source-thumb" data-src="${previewFileUrl}" alt="" decoding="async" fetchpriority="${imagePriority}" draggable="false">
          ${mediaFilePlaceholder(sourceExt)}
          <span class="source-corner-badge" data-i18n-skip>${escHtml(sourceExt)}</span>
        </div>`
        : mediaFilePlaceholder(sourceExt);
      return `<div class="card source-card${sel}" data-id="${item.id}" data-idx="${idx}" role="group" tabindex="0" aria-label="${cardAria}">
        ${checkBoxHtml}
        ${cardActions}
        ${sourceBody}
        <div class="info">
          ${titleRow}
          ${cardMetaRow}
          ${artistJump}
        </div>
      </div>`;
    }
    if (mediaType === 'text') {
      const textExt = fileExtensionLabel(item.file_name || item.file_path, 'TXT');
      return `<div class="card text-card${sel}" data-id="${item.id}" data-idx="${idx}" role="group" tabindex="0" aria-label="${cardAria}">
        ${checkBoxHtml}
        ${cardActions}
        ${mediaFilePlaceholder(textExt)}
        <div class="info">
          ${titleRow}
          ${cardMetaRow}
          ${artistJump}
        </div>
      </div>`;
    }
    if (isGifItem(item)) {
      return `<div class="card gif-card${sel}" data-id="${item.id}" data-idx="${idx}" role="group" tabindex="0" aria-label="${cardAria}">
        ${checkBoxHtml}
        ${cardActions}
        <div class="gif-preview">
          <img class="thumb gif-thumb" data-gif-src="${fileUrl}" loading="lazy" decoding="async" alt="" draggable="false">
          <div class="gif-placeholder">${buttonIcon('image')}<span>GIF</span></div>
        </div>
        <div class="info">
          ${titleRow}
          ${cardMetaRow}
          ${artistJump}
        </div>
      </div>`;
    }
    const isLongImage = Number(item.width) > 0 && Number(item.height) > 0 && (Number(item.width) / Number(item.height)) < 0.52;
    const longImageBadge = isLongImage ? `<span class="long-image-badge">${t('长图')}</span>` : '';
    return `<div class="card${sel}" data-id="${item.id}" data-idx="${idx}"${isLongImage ? ' data-long-image="1"' : ''} role="group" tabindex="0" aria-label="${cardAria}">
        ${checkBoxHtml}
        ${cardActions}
        ${longImageBadge}
        <img class="thumb" data-src="${previewFileUrl}" alt="" decoding="async" fetchpriority="${imagePriority}" draggable="false">
        <div class="info">
          ${titleRow}
          ${cardMetaRow}
          ${artistJump}
        </div>
      </div>`;
}

const IMAGE_PREVIEW_MAX_EDGE = 512;
// Priority is decided at build time, never rewritten on scroll: the first
// screen of cards loads at high priority, every later page stays low so the
// browser scheduler keeps a sane order on large grids.
const IMAGE_PRIORITY_HIGH_COUNT = 12;

// Grid interactions use one delegated listener on the container: reconcile
// swaps card nodes freely and no per-card binding ever needs a rebind.
export function bindGridEvents() {
  const grid = $('#grid');
  if (!grid || grid.dataset.delegated === '1') return;
  grid.dataset.delegated = '1';
  // Tag-result chips live in #tagResults above the grid, so they need their
  // own delegation; bound once, it survives chip rebuilds.
  const tagResults = $('#tagResults');
  if (tagResults && tagResults.dataset.delegated !== '1') {
    tagResults.dataset.delegated = '1';
    tagResults.addEventListener('click', e => {
      const tagJump = e.target instanceof Element ? e.target.closest('[data-tag-jump]') : null;
      if (!tagJump || !tagResults.contains(tagJump)) return;
      jumpToTag(parseInt(tagJump.dataset.artistId), parseInt(tagJump.dataset.tagJump));
    });
  }
  grid.addEventListener('click', e => {
    const target = e.target instanceof Element ? e.target : null;
    if (!target) return;
    const download = target.closest('[data-download]');
    if (download && grid.contains(download)) {
      e.stopPropagation();
      return;
    }
    const favoriteBtn = target.closest('[data-favorite]');
    if (favoriteBtn && grid.contains(favoriteBtn)) {
      e.stopPropagation();
      const item = itemsByIdMap().get(parseInt(favoriteBtn.dataset.favorite)) || null;
      toggleItemFavorite(item);
      return;
    }
    const artistJump = target.closest('[data-artist-jump]');
    if (artistJump && grid.contains(artistJump)) {
      e.stopPropagation();
      jumpToArtist(parseInt(artistJump.dataset.artistJump));
      return;
    }
    const chk = target.closest('.check');
    if (chk && grid.contains(chk)) {
      e.stopPropagation();
      if (state.suppressNextGridClick) {
        state.suppressNextGridClick = false;
        e.preventDefault();
        return;
      }
      if (e.shiftKey) {
        toggleSelect(parseInt(chk.dataset.check), {reason: 'shift_check', shift: true});
      } else {
        toggleSelect(parseInt(chk.dataset.check), {reason: selectionModifierActive(e) ? 'ctrl_check' : 'check'});
      }
      return;
    }
    const card = target.closest('.card');
    if (!card || !grid.contains(card)) {
      if (state.selectedIds.size > 0 && !state.editMode && !selectionModifierActive(e)) {
        if (state.suppressNextGridClick) {
          state.suppressNextGridClick = false;
          e.preventDefault();
          return;
        }
        applySelectionChange([], {reason: 'exit_selection'});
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
        toggleSelect(parseInt(chkTarget.dataset.check), {
          reason: e.shiftKey ? 'shift_check' : (selectionModifierActive(e) ? 'ctrl_check' : 'check'),
          shift: Boolean(e.shiftKey),
        });
      }
      return;
    }
    // Only proxy when the card itself is focused. A focused favorite button or
    // download link keeps its native Enter/Space behavior (one favorite toggle,
    // a real download) and must never open the lightbox or toggle selection.
    if (cardInnerControlTarget(target)) return;
    const card = target.closest('.card');
    if (!card || !grid.contains(card)) return;
    if (e.key === 'ArrowRight' || e.key === 'ArrowLeft' || e.key === 'Home' || e.key === 'End') {
      const cards = Array.from(grid.querySelectorAll('.card[data-id]'));
      const idx = cards.indexOf(card);
      if (idx !== -1 && cards.length > 0) {
        const nextIdx = e.key === 'Home' ? 0 : (e.key === 'End' ? cards.length - 1 : (e.key === 'ArrowRight' ? idx + 1 : idx - 1));
        if (nextIdx >= 0 && nextIdx < cards.length && nextIdx !== idx) {
          e.preventDefault();
          cards[nextIdx].focus();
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
  // Edit mode (§4.1) is explicit: while it is on, a plain click toggles
  // selection and never opens the viewer. With it off, selection stays the
  // implicit state it has always been — any selection or a ctrl/meta click
  // keeps selecting, a plain click otherwise opens the viewer.
  if (state.editMode) {
    if (state.suppressNextGridClick) {
      state.suppressNextGridClick = false;
      e.preventDefault();
      return;
    }
    if (e && e.shiftKey) {
      toggleSelect(parseInt(card.dataset.id), {reason: 'shift_click', shift: true});
      return;
    }
    toggleSelect(parseInt(card.dataset.id), {reason: selectionModifierActive(e) ? 'ctrl_click' : 'edit_mode_click'});
    return;
  }
  if (e && e.shiftKey && state.selectedIds.size === 0) {
    if (state.suppressNextGridClick) {
      state.suppressNextGridClick = false;
      e.preventDefault();
      return;
    }
    toggleSelect(parseInt(card.dataset.id), {reason: 'shift_click', shift: true});
    return;
  }
  if (state.selectedIds.size > 0 || selectionModifierActive(e)) {
    if (state.suppressNextGridClick) {
      state.suppressNextGridClick = false;
      e.preventDefault();
      return;
    }
    if (e && e.shiftKey) {
      toggleSelect(parseInt(card.dataset.id), {reason: 'shift_click', shift: true});
    } else if (selectionModifierActive(e)) {
      toggleSelect(parseInt(card.dataset.id), {reason: 'ctrl_click'});
    } else {
      selectOnly(parseInt(card.dataset.id), {reason: 'click'});
    }
  } else {
    if (card.classList.contains('archive-card')) {
      const id = parseInt(card.dataset.id);
      if (id) openArchiveModal(id, card);
      return;
    }
    const idx = parseInt(card.dataset.idx);
    openLightbox(idx);
  }
}

export function selectionModifierActive(e) {
  if (e && ('ctrlKey' in e || 'metaKey' in e)) {
    state.selectionModifierDown = Boolean(e.ctrlKey || e.metaKey);
    return state.selectionModifierDown;
  }
  return Boolean(state.selectionModifierDown);
}

// Interactive controls that live inside a card and handle themselves: clicks,
// Enter and Space on them must never fall through to the card's own activate
// proxy (marquee, keyboard, and click delegation share this boundary).
function cardInnerControlTarget(target) {
  if (!(target instanceof Element)) return null;
  return target.closest('.check, [data-download], [data-artist-jump], [data-tag-jump], button, a, input, select, textarea, label');
}

function selectionMarqueeBlockedTarget(target) {
  return Boolean(cardInnerControlTarget(target));
}

function bindSelectionMarqueeEvents() {
  const container = $('#gridContainer');
  if (!container || container.dataset.selectionMarqueeBound === '1') return;
  container.dataset.selectionMarqueeBound = '1';
  container.addEventListener('pointerdown', startSelectionMarquee);
  container.addEventListener('click', e => {
    const target = e.target instanceof Element ? e.target : null;
    if (!target) return;
    if (target.closest('.card, .check, #editBar, .edit-bar, button, a, input, select, textarea, label')) return;
    if (state.selectedIds.size > 0 && !state.editMode && !selectionModifierActive(e)) {
      if (state.suppressNextGridClick) {
        state.suppressNextGridClick = false;
        e.preventDefault();
        return;
      }
      applySelectionChange([], {reason: 'exit_selection'});
    }
  });
}

function startSelectionMarquee(e) {
  const container = $('#gridContainer');
  if (!container) return;
  if (e.pointerType && e.pointerType !== 'mouse') return;
  if (e.pointerType === 'mouse' && e.button !== 0) return;
  if (selectionMarqueeBlockedTarget(e.target)) return;
  if (!container.contains(e.target instanceof Node ? e.target : null)) return;
  if (state.selectionMarquee) cleanupSelectionMarquee();
  state.suppressNextGridClick = false;
  const targetCard = e.target instanceof Element ? e.target.closest('.card') : null;
  const cardId = targetCard ? Number(targetCard.dataset.id) : 0;
  state.selectionMarquee = {
    pointerId: e.pointerId,
    startX: e.clientX,
    startY: e.clientY,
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
  };
  window.addEventListener('pointermove', moveSelectionMarquee);
  window.addEventListener('pointerup', finishSelectionMarquee);
  window.addEventListener('pointercancel', cancelSelectionMarquee);
}

function moveSelectionMarquee(e) {
  if (!state.selectionMarquee || e.pointerId !== state.selectionMarquee.pointerId) return;
  state.selectionMarquee.currentX = e.clientX;
  state.selectionMarquee.currentY = e.clientY;
  state.selectionMarquee.modifier = selectionModifierActive(e);
  const movedX = Math.abs(e.clientX - state.selectionMarquee.startX);
  const movedY = Math.abs(e.clientY - state.selectionMarquee.startY);
  const threshold = (state.selectionMarquee.onCard || state.selectionMarquee.modifier)
    ? CARD_DRAG_MARQUEE_THRESHOLD_PX
    : SELECTION_MARQUEE_THRESHOLD_PX;
  if (!state.selectionMarquee.active && Math.max(movedX, movedY) < threshold) return;
  if (!state.selectionMarquee.active) {
    state.selectionMarquee.active = true;
    state.selectionMarquee.moved = true;
    const overlay = document.createElement('div');
    overlay.className = 'selection-marquee';
    $('#gridContainer').appendChild(overlay);
    state.selectionMarquee.overlay = overlay;
    $('#gridContainer').classList.add('selecting');
    const container = $('#gridContainer');
    if (container && container.setPointerCapture && e.pointerId != null) {
      try { container.setPointerCapture(e.pointerId); } catch (err) {}
    }
    logUiAction('selection_box_start', collectSelectionLayoutLogContext({
      modifier: state.selectionMarquee.modifier,
      selected_count: state.selectedIds.size,
    }));
  }
  e.preventDefault();
  scheduleSelectionMarqueeUpdate();
}

function selectionIdsForMarquee(boxedIds, baseSelectedIds, modifier) {
  if (!modifier) return new Set(boxedIds);
  const nextIds = new Set(baseSelectedIds);
  boxedIds.forEach(id => {
    if (nextIds.has(id)) {
      nextIds.delete(id);
    } else {
      nextIds.add(id);
    }
  });
  return nextIds;
}

function marqueeRect(selection, containerRect) {
  const left = Math.min(selection.startX, selection.currentX);
  const top = Math.min(selection.startY, selection.currentY);
  const right = Math.max(selection.startX, selection.currentX);
  const bottom = Math.max(selection.startY, selection.currentY);
  return {
    left,
    top,
    right,
    bottom,
    width: right - left,
    height: bottom - top,
    localLeft: left - containerRect.left,
    localTop: top - containerRect.top,
  };
}

function cardRectIntersectsMarquee(cardRect, box) {
  return cardRect.right >= box.left
    && cardRect.left <= box.right
    && cardRect.bottom >= box.top
    && cardRect.top <= box.bottom;
}

// Card geometry snapshot for marquee hit-testing. Each pointermove used to
// rebuild an id -> item map and read every card's bounding box — two forced
// layout passes per move on large grids. A drag only needs the boxes, and
// they stay valid until the grid content, the container geometry, or its
// scroll position changes; the snapshot fingerprint records all three.
function marqueeCardLayout(selection, precomputedContainerRect = null) {
  const grid = $('#grid');
  const container = $('#gridContainer');
  if (!grid || !container) return [];
  const containerRect = precomputedContainerRect || container.getBoundingClientRect();
  const cached = selection && selection.layoutCache;
  if (
    cached
    && cached.revision === gridContentRevision
    && cached.scrollTop === container.scrollTop
    && cached.scrollLeft === container.scrollLeft
    && cached.containerTop === containerRect.top
    && cached.containerLeft === containerRect.left
    && cached.containerWidth === containerRect.width
    && cached.containerHeight === containerRect.height
  ) {
    return cached.cards;
  }
  const itemMap = itemsByIdMap();
  const cards = [];
  $$('#grid .card[data-id]').forEach(card => {
    const id = Number(card.dataset.id);
    const item = itemMap.get(id);
    if (!item) return;
    cards.push({id, item, rect: card.getBoundingClientRect()});
  });
  if (selection) {
    selection.layoutCache = {
      revision: gridContentRevision,
      scrollTop: container.scrollTop,
      scrollLeft: container.scrollLeft,
      containerTop: containerRect.top,
      containerLeft: containerRect.left,
      containerWidth: containerRect.width,
      containerHeight: containerRect.height,
      cards,
    };
  }
  return cards;
}

function clearSidebarDragOverHighlights() {
  $$('.folder-item.drag-over, .sidebar-item.drag-over').forEach(el => el.classList.remove('drag-over'));
}

function resolveSidebarDropTarget(clientX, clientY) {
  if (typeof document.elementFromPoint !== 'function') return null;
  const hit = document.elementFromPoint(clientX, clientY);
  if (!(hit instanceof Element)) return null;
  const sidebar = $('#filterSidebar');
  if (!sidebar || !sidebar.contains(hit)) return null;
  const folderEl = hit.closest('#folderTree .folder-item');
  if (folderEl) {
    const folderPath = folderEl.dataset.folder || '';
    if (folderPath && folderPath !== state.activeFolder) {
      const nameEl = folderEl.querySelector('.folder-name');
      return {
        type: 'folder',
        path: folderPath,
        name: (nameEl ? nameEl.textContent : folderPath) || folderPath,
        el: folderEl,
      };
    }
    return {type: 'sidebar-idle'};
  }
  const tagEl = hit.closest('#sidebarList .sidebar-item');
  if (tagEl) {
    const role = tagEl.dataset.role || '';
    if (role && !role.startsWith('__')) {
      const nameEl = tagEl.querySelector('.tag-name, span');
      return {
        type: 'tag',
        role: parseInt(role, 10),
        name: (nameEl ? nameEl.textContent : role) || role,
        el: tagEl,
      };
    }
    return {type: 'sidebar-idle'};
  }
  return {type: 'sidebar-idle'};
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
    if (selection.dragBadge) {
      selection.dragBadge.remove();
      selection.dragBadge = null;
    }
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
    badge.textContent = t('移动 {count} 项到「{name}」', {count: dragCount, name: dropTarget.name});
    badge.classList.add('is-valid-target');
  } else if (dropTarget.type === 'tag') {
    badge.textContent = t('为 {count} 项添加角色「{name}」', {count: dragCount, name: dropTarget.name});
    badge.classList.add('is-valid-target');
  } else {
    badge.textContent = t('拖放到左侧文件夹或角色（已选 {count} 项）', {count: dragCount});
    badge.classList.remove('is-valid-target');
  }
  badge.style.left = `${selection.currentX + 14}px`;
  badge.style.top = `${selection.currentY + 14}px`;
}

function updateSelectionMarquee() {
  if (!state.selectionMarquee || !state.selectionMarquee.active) return;
  const selection = state.selectionMarquee;
  const container = $('#gridContainer');
  const containerRect = container.getBoundingClientRect();
  const dropTarget = state.readOnlyMode ? null : resolveSidebarDropTarget(selection.currentX, selection.currentY);
  clearSidebarDragOverHighlights();
  if (dropTarget) {
    const dragIds = resolveDragItemIds(selection);
    if (dragIds.size > 0) {
      selection.dropTarget = dropTarget;
      selection.dragIds = dragIds;
      if (dropTarget.el) dropTarget.el.classList.add('drag-over');
      if (selection.overlay) selection.overlay.style.opacity = '0';
      syncDragGhostBadge(selection, dropTarget, dragIds.size);
      applySelectionChange(dragIds, {reason: 'selection_box', boxed_count: dragIds.size, modifier: selection.modifier, schedule: false, log: false});
      return;
    }
  }
  selection.dropTarget = null;
  selection.dragIds = null;
  syncDragGhostBadge(selection, null, 0);
  const box = marqueeRect(selection, containerRect);
  // Read card layout before mutating overlay styles to prevent forced layout thrash.
  const layoutCards = marqueeCardLayout(state.selectionMarquee, containerRect);
  const overlay = selection.overlay;
  if (overlay) {
    overlay.style.opacity = '';
    overlay.style.left = `${box.localLeft + container.scrollLeft}px`;
    overlay.style.top = `${box.localTop + container.scrollTop}px`;
    overlay.style.width = `${box.width}px`;
    overlay.style.height = `${box.height}px`;
  }
  const boxedIds = [];
  for (let i = 0; i < layoutCards.length; i += 1) {
    const card = layoutCards[i];
    const item = card.item;
    if (!item || !isTaggableItem(item)) continue;
    if (cardRectIntersectsMarquee(card.rect, box)) boxedIds.push(card.id);
  }
  const nextIds = selectionIdsForMarquee(boxedIds, state.selectionMarquee.baseSelectedIds, state.selectionMarquee.modifier);
  state.selectionMarquee.boxedCount = boxedIds.length;
  state.selectionMarquee.boxedIds = boxedIds;
  applySelectionChange(nextIds, {reason: 'selection_box', boxed_count: boxedIds.length, modifier: state.selectionMarquee.modifier, schedule: false, log: false});
}

// Coalesce pointer-event bursts into one hit test per frame: every update
// walks the cached card layout and re-applies the selection, so running it
// per event starves the frame budget on grids with thousands of cards.
function scheduleSelectionMarqueeUpdate() {
  const selection = state.selectionMarquee;
  if (!selection || selection.updateFrame) return;
  selection.updateFrame = requestAnimationFrame(() => {
    selection.updateFrame = 0;
    if (state.selectionMarquee !== selection) return;
    updateSelectionMarquee();
  });
}

function finishSelectionMarquee(e) {
  if (!state.selectionMarquee || e.pointerId !== state.selectionMarquee.pointerId) return;
  const selection = state.selectionMarquee;
  if (selection.active) {
    updateSelectionMarquee();
    state.suppressNextGridClick = true;
    setTimeout(() => { state.suppressNextGridClick = false; }, 250);
    const dropTarget = selection.dropTarget;
    const dragIds = selection.dragIds;
    if (!state.readOnlyMode && dropTarget && dragIds && dragIds.size > 0 && (dropTarget.type === 'folder' || dropTarget.type === 'tag')) {
      applySelectionChange(dragIds, {reason: 'drag_drop', schedule: false});
      cleanupSelectionMarquee(e);
      if (dropTarget.type === 'folder' && dropTarget.path) {
        executeBundleSelectedItems(dropTarget.path);
      } else if (dropTarget.type === 'tag' && Number.isFinite(dropTarget.role)) {
        classifyItems([...dragIds], [dropTarget.role], 'add');
      }
      return;
    }
    if (dropTarget && dropTarget.type === 'sidebar-idle') {
      applySelectionChange(selection.baseSelectedIds, {reason: 'drag_cancel', schedule: false, log: false});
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
    scheduleCharacterTagSuggestions({reason: 'selection'});
  }
  cleanupSelectionMarquee(e);
}

function cancelSelectionMarquee(e) {
  if (!state.selectionMarquee || e.pointerId !== state.selectionMarquee.pointerId) return;
  if (state.selectionMarquee.active && state.selectionMarquee.baseSelectedIds) {
    applySelectionChange(state.selectionMarquee.baseSelectedIds, {reason: 'drag_cancel', schedule: false, log: false});
  }
  cleanupSelectionMarquee(e);
}

function cleanupSelectionMarquee(e) {
  const container = $('#gridContainer');
  if (state.selectionMarquee && state.selectionMarquee.updateFrame) {
    cancelAnimationFrame(state.selectionMarquee.updateFrame);
    state.selectionMarquee.updateFrame = 0;
  }
  clearSidebarDragOverHighlights();
  if (state.selectionMarquee && state.selectionMarquee.dragBadge) {
    state.selectionMarquee.dragBadge.remove();
    state.selectionMarquee.dragBadge = null;
  }
  if (state.selectionMarquee && state.selectionMarquee.overlay) {
    state.selectionMarquee.overlay.remove();
  }
  if (container) {
    container.classList.remove('selecting');
    if (container.releasePointerCapture && e && e.pointerId != null) {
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
  return mediaType === 'image' || mediaType === 'video' || mediaType === 'source' || mediaType === 'archive' || mediaType === 'text' || item.is_archive;
}

export function syncFavoriteButtons(item) {
  if (!item) return;
  $$(`[data-favorite="${item.id}"]`).forEach(btn => {
    const favorite = Boolean(item.favorite);
    const label = favorite ? t('取消收藏') : t('收藏');
    btn.classList.toggle('active', favorite);
    btn.setAttribute('aria-pressed', String(favorite));
    btn.setAttribute('aria-label', favorite
      ? t('取消收藏 {name}', {name: item.file_name || ''})
      : t('收藏 {name}', {name: item.file_name || ''}));
    btn.title = label;
    btn.disabled = isActionBusy('item-favorite', item.id);
    const glyph = btn.querySelector('[data-favorite-glyph]');
    if (glyph) glyph.innerHTML = buttonIcon(favorite ? 'starFilled' : 'star');
  });
}

export async function toggleItemFavorite(item) {
  if (!item || isActionBusy('item-favorite', item.id)) return;
  const previous = Boolean(item.favorite);
  const artistId = state.currentArtist ? Number(state.currentArtist.id) : null;
  const itemArtistId = item.artist_id != null ? Number(item.artist_id) : null;
  const artistLoadSeq = Number(state.artistLoadSeq || 0);
  const isFavoritesView = state.activeMedia === '__favorites__' || state.activeRole === '__favorites__';
  const anchor = isFavoritesView ? captureGridScrollAnchor() : null;
  setActionBusy('item-favorite', item.id, true);
  syncFavoriteButtons(item);
  try {
    const result = await API.putJson(`/api/items/${item.id}/favorite`, {favorite: !previous});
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
    const stillFavoritesView = sameArtistContext
      && (state.activeMedia === '__favorites__' || state.activeRole === '__favorites__');
    if (stillFavoritesView && !nextFavorite) {
      await loadItemsPreservingDepth();
      restoreGridScrollAnchor(anchor);
    } else {
      syncFavoriteButtons(item);
    }
    toast(nextFavorite ? '已收藏' : '已取消收藏', 'success');
  } catch (e) {
    toast('更新收藏失败', 'error');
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
  await selectArtist(artistId, {tagId});
}

export function fileVersionParam(item) {
  const size = Number(item.file_size || 0);
  const mtime = Math.round(Number(item.file_mtime || item.mtime || 0));
  return `${size}-${mtime}`;
}

export function isGifItem(item) {
  const mediaType = item.media_type || (item.is_archive ? 'archive' : 'image');
  if (mediaType !== 'image') return false;
  const name = (item.file_name || item.file_path || '').toLowerCase();
  return name.endsWith('.gif');
}

function queryElementsInScope(scopeCards, selector) {
  const out = [];
  for (let i = 0; i < scopeCards.length; i += 1) {
    const card = scopeCards[i];
    if (!card || typeof card.querySelectorAll !== 'function') continue;
    const found = card.querySelectorAll(selector);
    for (let j = 0; j < found.length; j += 1) out.push(found[j]);
  }
  return out;
}

export function observeImages(scopeCards = null) {
  if (!imageObserver) {
    const container = $('#gridContainer');
    imageObserver = new IntersectionObserver((entries) => {
      let queuedAny = false;
      entries.forEach(entry => {
        const img = entry.target;
        if (entry.isIntersecting) {
          intersectingImages.add(img);
          if (img.dataset.src) {
            if (queueImageLoad(img, true)) queuedAny = true;
          }
        } else {
          intersectingImages.delete(img);
          if (img.dataset.imageQueued === '1') {
            delete img.dataset.imageQueued;
            img.classList.remove('loading');
          }
        }
      });
      if (queuedAny) pumpImageLoadQueue();
    }, { root: container || null, rootMargin: IMAGE_OBSERVER_ROOT_MARGIN });
  }

  const pendingThumbs = Array.isArray(scopeCards)
    ? queryElementsInScope(scopeCards, '.thumb[data-src]')
    : $$('#grid .thumb[data-src]');
  pendingThumbs.forEach(img => {
    if (img.dataset.imageObserved === '1' || img.dataset.imageQueued === '1' || img.dataset.imageLoading === '1' || img.dataset.imageLoaded === '1') return;
    img.dataset.imageObserved = '1';
    imageObserver.observe(img);
  });

  // Cached previews can already be decoded when the load handler is rebound.
  // Apply their intrinsic ratio so a mode switch cannot leave fallback rows.
  const mediaThumbs = Array.isArray(scopeCards)
    ? queryElementsInScope(scopeCards, '.thumb, .video-thumb')
    : $$('#grid .thumb, #grid .video-thumb');
  mediaThumbs.forEach(img => {
    if (img.complete && img.naturalWidth > 0) updateItemAspectFromMedia(img);
  });
  observeGifAspectProbes(scopeCards);
}

let gifAspectObserver = null;
const pendingGifAspectProbes = [];
const activeGifAspectProbes = new Map();
let activeGifAspectProbeCount = 0;

function pumpGifAspectProbeQueue() {
  if (typeof Image !== 'function') return;
  const itemMap = itemsByIdMap();
  while (activeGifAspectProbeCount < MAX_GIF_ASPECT_PROBES && pendingGifAspectProbes.length) {
    const card = pendingGifAspectProbes.shift();
    if (!card || !card.dataset) continue;
    delete card.dataset.gifAspectQueued;
    if (card.isConnected === false) continue;
    if (card.dataset.gifAspectProbed === '1' || card.dataset.gifAspectProbing === '1') continue;
    const id = Number(card.dataset.id);
    const item = itemMap.get(id);
    if (!item || (Number(item.width) > 0 && Number(item.height) > 0)) continue;
    card.dataset.gifAspectProbing = '1';
    activeGifAspectProbeCount += 1;
    const probe = new Image();
    probe.decoding = 'async';
    probe.fetchPriority = 'low';
    activeGifAspectProbes.set(probe, card);
    const previewSrc = API.previewUrl(item.file_path, fileVersionParam(item), IMAGE_PREVIEW_MAX_EDGE);
    probe.onload = () => {
      if (activeGifAspectProbes.delete(probe)) {
        activeGifAspectProbeCount = Math.max(0, activeGifAspectProbeCount - 1);
      }
      delete card.dataset.gifAspectProbing;
      card.dataset.gifAspectProbed = '1';
      updateItemAspectFromMedia({
        naturalWidth: probe.naturalWidth,
        naturalHeight: probe.naturalHeight,
        closest: () => card,
      });
      pumpGifAspectProbeQueue();
    };
    probe.onerror = () => {
      if (activeGifAspectProbes.delete(probe)) {
        activeGifAspectProbeCount = Math.max(0, activeGifAspectProbeCount - 1);
      }
      delete card.dataset.gifAspectProbing;
      pumpGifAspectProbeQueue();
    };
    probe.src = previewSrc;
  }
}

function queueGifAspectProbe(card) {
  if (!card || !card.dataset) return;
  if (card.dataset.gifAspectProbed === '1' || card.dataset.gifAspectProbing === '1' || card.dataset.gifAspectQueued === '1') return;
  card.dataset.gifAspectQueued = '1';
  if (!pendingGifAspectProbes.includes(card)) pendingGifAspectProbes.push(card);
  pumpGifAspectProbeQueue();
}

function observeGifAspectProbes(scopeCards = null) {
  if (typeof Image !== 'function') return;
  const itemMap = itemsByIdMap();
  const gifCards = Array.isArray(scopeCards)
    ? scopeCards.filter(card => card && card.classList && card.classList.contains('gif-card') && card.dataset && card.dataset.id != null)
    : $$('#grid .gif-card[data-id]');
  if (!gifCards.length) return;
  const useObserver = typeof IntersectionObserver === 'function';
  if (useObserver && !gifAspectObserver) {
    const container = $('#gridContainer');
    gifAspectObserver = new IntersectionObserver((entries) => {
      entries.forEach(entry => {
        if (!entry.isIntersecting) return;
        const card = entry.target;
        if (gifAspectObserver) gifAspectObserver.unobserve(card);
        if (card && card.dataset) delete card.dataset.gifAspectObserved;
        queueGifAspectProbe(card);
      });
    }, { root: container || null, rootMargin: IMAGE_OBSERVER_ROOT_MARGIN });
  }
  gifCards.forEach(card => {
    const id = Number(card.dataset.id);
    const item = itemMap.get(id);
    if (!item || (Number(item.width) > 0 && Number(item.height) > 0)) return;
    if (card.dataset.gifAspectProbed === '1' || card.dataset.gifAspectProbing === '1' || card.dataset.gifAspectQueued === '1' || card.dataset.gifAspectObserved === '1') return;
    if (gifAspectObserver) {
      card.dataset.gifAspectObserved = '1';
      gifAspectObserver.observe(card);
    } else {
      queueGifAspectProbe(card);
    }
  });
}

function isImageNearLoadWindow(img, cachedViewport = null) {
  const container = $('#gridContainer');
  if (!container) return true;
  const margin = parseInt(IMAGE_OBSERVER_ROOT_MARGIN, 10) || 0;
  const viewport = cachedViewport || container.getBoundingClientRect();
  const rect = img.getBoundingClientRect();
  return rect.bottom >= viewport.top - margin
    && rect.top <= viewport.bottom + margin
    && rect.right >= viewport.left
    && rect.left <= viewport.right;
}

function reobserveImage(img) {
  delete img.dataset.imageQueued;
  if (!img.isConnected || !img.dataset.src || !imageObserver) return;
  delete img.dataset.imageObserved;
  img.dataset.imageObserved = '1';
  imageObserver.observe(img);
}

function queueImageLoad(img, fromObserver = false) {
  if (!img.dataset.src || img.dataset.imageQueued === '1' || img.dataset.imageLoading === '1' || img.dataset.imageLoaded === '1') return false;
  if (!fromObserver) {
    if (!isImageNearLoadWindow(img)) {
      reobserveImage(img);
      return false;
    }
    intersectingImages.add(img);
  }
  img.dataset.imageQueued = '1';
  // The pulse placeholder marks queued-or-loading thumbs only. Attaching it in
  // the card HTML left thousands of idle thumbnails running an infinite
  // animation for the whole session — style recalc per frame on cards that may
  // never be scrolled to — so the class now travels with the load queue.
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
      // Leaving the queue without a load: drop the pulse placeholder so only
      // queued-or-loading thumbs animate (it returns when the thumb re-queues).
      img.classList.remove('loading');
      reobserveImage(img);
      continue;
    }
    if (imageObserver) imageObserver.unobserve(img);
    delete img.dataset.imageObserved;
    intersectingImages.delete(img);
    activeImageLoads += 1;
    img.dataset.imageLoading = '1';
    img.classList.remove('failed');
    img.onload = () => finishImageLoad(img, true);
    img.onerror = () => finishImageLoad(img, false, true);
    img.dataset.imageLoadTimer = String(setTimeout(() => {
      finishImageLoad(img, false, true);
    }, IMAGE_LOAD_TIMEOUT_MS));
    const src = img.dataset.src;
    // Keep the source recoverable when a mode switch cancels this request.
    img.dataset.imageSource = src;
    img.src = src;
    img.removeAttribute('data-src');
  }
}

function clearImageLoadTimer(img) {
  if (!img.dataset.imageLoadTimer) return;
  clearTimeout(Number(img.dataset.imageLoadTimer));
  delete img.dataset.imageLoadTimer;
}

// A backfill can take a while on a large library. Use the decoded preview's
// intrinsic ratio for cards whose database dimensions are still missing, then
// let the normal justified relayout apply the measured width.
export function updateItemAspectFromMedia(media) {
  const width = Number(media && media.naturalWidth);
  const height = Number(media && media.naturalHeight);
  if (!Number.isFinite(width) || !Number.isFinite(height) || width <= 0 || height <= 0) return false;
  const card = media.closest ? media.closest('.card[data-id]') : null;
  const id = Number(card && card.dataset && card.dataset.id);
  const item = itemsByIdMap().get(id);
  if (!item || (Number(item.width) > 0 && Number(item.height) > 0)) return false;
  item.width = width;
  item.height = height;
  scheduleJustifiedRelayout();
  return true;
}

function finishImageLoad(img, loaded, clearSource = false) {
  if (img.dataset.imageLoading === '1') {
    activeImageLoads = Math.max(0, activeImageLoads - 1);
  }
  clearImageLoadTimer(img);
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
  if (clearSource) {
    img.removeAttribute('src');
  }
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
  images.forEach(img => {
    if (!img) return;
    if (!img.dataset.src && img.dataset.imageSource) img.dataset.src = img.dataset.imageSource;
    clearImageLoadTimer(img);
    img.onload = null;
    img.onerror = null;
    img.classList.remove('loading');
    delete img.dataset.imageLoading;
    delete img.dataset.imageObserved;
    delete img.dataset.imageQueued;
    img.removeAttribute('src');
  });
  if (gifAspectObserver) {
    gifAspectObserver.disconnect();
    gifAspectObserver = null;
  }
  pendingGifAspectProbes.forEach(card => {
    if (card && card.dataset) {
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
    if (card && card.dataset) {
      delete card.dataset.gifAspectProbing;
      delete card.dataset.gifAspectObserved;
    }
  });
  activeGifAspectProbes.clear();
  $$('#grid .gif-card[data-gif-aspect-observed="1"]').forEach(card => {
    if (card && card.dataset) delete card.dataset.gifAspectObserved;
  });
}

function videoPreviewUrl(item) {
  return API.videoFrameUrl(item.file_path, fileVersionParam(item));
}

function isRelatedTargetInside(container, relatedTarget) {
  if (!relatedTarget || typeof container.contains !== 'function') return false;
  if (typeof Node === 'function' && !(relatedTarget instanceof Node)) return false;
  try {
    return container.contains(relatedTarget);
  } catch (_) {
    return false;
  }
}

function bindGifPreviewEvents() {
  const grid = $('#grid');
  if (!grid || grid.dataset.gifDelegated === '1') return;
  grid.dataset.gifDelegated = '1';
  grid.addEventListener('pointerover', e => {
    const target = e.target instanceof Element ? e.target : null;
    const card = target ? target.closest('.gif-card') : null;
    if (!card || !grid.contains(card)) return;
    if (isRelatedTargetInside(card, e.relatedTarget)) return;
    const img = card.querySelector('.gif-thumb[data-gif-src]');
    if (img) playGifPreview(img);
  });
  grid.addEventListener('pointerout', e => {
    const target = e.target instanceof Element ? e.target : null;
    const card = target ? target.closest('.gif-card') : null;
    if (!card || !grid.contains(card)) return;
    if (isRelatedTargetInside(card, e.relatedTarget)) return;
    const img = card.querySelector('.gif-thumb[data-gif-src]');
    if (img) stopGifPreview(img);
  });
}

function playGifPreview(img) {
  if (!img.dataset.gifSrc) return;
  img.onload = () => updateItemAspectFromMedia(img);
  img.src = img.dataset.gifSrc;
  img.classList.add('playing');
}

function stopGifPreview(img) {
  img.onload = null;
  img.onerror = null;
  img.classList.remove('playing');
  img.removeAttribute('src');
}

function bindVideoPreviewEvents() {
  const grid = $('#grid');
  if (!grid || grid.dataset.videoDelegated === '1') return;
  grid.dataset.videoDelegated = '1';
  grid.addEventListener('pointerover', e => {
    const target = e.target instanceof Element ? e.target : null;
    const card = target ? target.closest('.video-card') : null;
    if (!card || !grid.contains(card)) return;
    if (isRelatedTargetInside(card, e.relatedTarget)) return;
    const video = card.querySelector('.video-thumb[data-preview-src]');
    if (video) scheduleVideoPreview(video);
  });
  grid.addEventListener('pointerout', e => {
    const target = e.target instanceof Element ? e.target : null;
    const card = target ? target.closest('.video-card') : null;
    if (!card || !grid.contains(card)) return;
    if (isRelatedTargetInside(card, e.relatedTarget)) return;
    const video = card.querySelector('.video-thumb[data-preview-src]');
    if (video) clearVideoPreviewTimer(video);
  });
}

function isVideoPreviewNearLoadWindow(video, cachedViewport = null) {
  const container = $('#gridContainer');
  if (!container && !cachedViewport) return true;
  const margin = 200;
  const viewport = cachedViewport || container.getBoundingClientRect();
  const rect = video.getBoundingClientRect();
  return rect.bottom >= viewport.top - margin
    && rect.top <= viewport.bottom + margin
    && rect.right >= viewport.left
    && rect.left <= viewport.right;
}

function reobserveVideoPreview(video) {
  if (!video.isConnected || !video.dataset.previewSrc || !videoPreviewObserver) return;
  videoPreviewObserver.observe(video);
}

let intersectingVideoPreviews = new WeakSet();

function observeVideoPreviews(scopeCards = null) {
  if (!videoPreviewObserver) {
    const container = $('#gridContainer');
    videoPreviewObserver = new IntersectionObserver((entries) => {
      entries.forEach(entry => {
        if (entry.isIntersecting) {
          intersectingVideoPreviews.add(entry.target);
          queueVideoPreview(entry.target);
          if (videoPreviewObserver) videoPreviewObserver.unobserve(entry.target);
        } else {
          intersectingVideoPreviews.delete(entry.target);
        }
      });
    }, { root: container || null, rootMargin: '200px' });
  }

  const videos = Array.isArray(scopeCards)
    ? queryElementsInScope(scopeCards, '.video-thumb[data-preview-src]')
    : $$('#grid .video-thumb[data-preview-src]');
  videos.forEach(video => {
    if (video.dataset.previewObserved === '1' || video.dataset.loading === '1' || video.dataset.loaded === '1') return;
    video.dataset.previewObserved = '1';
    videoPreviewObserver.observe(video);
  });
}

function scheduleVideoPreview(video) {
  if (!video.dataset.previewSrc || video.dataset.loading === '1' || video.dataset.loaded === '1') return;
  clearVideoPreviewTimer(video);
  video.dataset.previewTimer = String(setTimeout(() => {
    delete video.dataset.previewTimer;
    intersectingVideoPreviews.add(video);
    queueVideoPreview(video);
  }, VIDEO_PREVIEW_HOVER_DELAY_MS));
}

function clearVideoPreviewTimer(video) {
  if (!video.dataset.previewTimer) return;
  clearTimeout(Number(video.dataset.previewTimer));
  delete video.dataset.previewTimer;
}

function clearVideoPreviewLoadTimer(video) {
  if (!video.dataset.previewLoadTimer) return;
  clearTimeout(Number(video.dataset.previewLoadTimer));
  delete video.dataset.previewLoadTimer;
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
        reobserveVideoPreview(video);
        continue;
      }
    }
    intersectingVideoPreviews.delete(video);
    activeVideoPreviewLoads += 1;
    video.dataset.loading = '1';
    video.classList.add('loading');
    video.onload = () => finishVideoPreview(video, true);
    video.onerror = () => finishVideoPreview(video, false, true);
    video.dataset.previewLoadTimer = String(setTimeout(() => {
      finishVideoPreview(video, false, true);
    }, VIDEO_PREVIEW_LOAD_TIMEOUT_MS));
    video.src = video.dataset.previewSrc;
  }
}

function finishVideoPreview(video, loaded, clearSource = false) {
  if (video.dataset.loading === '1') {
    activeVideoPreviewLoads = Math.max(0, activeVideoPreviewLoads - 1);
  }
  clearVideoPreviewLoadTimer(video);
  delete video.dataset.loading;
  video.onload = null;
  video.onerror = null;
  video.classList.remove('loading');
  if (loaded) {
    video.dataset.loaded = '1';
    video.classList.add('ready');
    updateItemAspectFromMedia(video);
  }
  if (clearSource) {
    video.removeAttribute('src');
  }
  pumpVideoPreviewQueue();
}

export function releaseAllVideoPreviewLoads(includeLoaded = false) {
  if (videoPreviewObserver) {
    videoPreviewObserver.disconnect();
    videoPreviewObserver = null;
  }
  intersectingVideoPreviews = new WeakSet();
  const selector = includeLoaded ? '#grid .video-thumb' : '#grid .video-thumb:not([data-loaded="1"])';
  const videos = new Set([
    ...pendingVideoPreviews,
    ...$$(selector),
  ]);
  pendingVideoPreviews.splice(0);
  activeVideoPreviewLoads = 0;
  videos.forEach(video => {
    if (!video) return;
    clearVideoPreviewTimer(video);
    clearVideoPreviewLoadTimer(video);
    video.onload = null;
    video.onerror = null;
    delete video.dataset.loading;
    delete video.dataset.previewObserved;
    delete video.dataset.loaded;
    video.classList.remove('ready');
    video.classList.remove('loading');
    video.removeAttribute('src');
  });
}

export function releaseAllVideoPreviews() {
  releaseAllVideoPreviewLoads(true);
}

// An anchored reload needs the first visible card id plus its pixel offset so
// the refreshed DOM can be scrolled back to the same artwork, not the same
// scrollTop. Cards carry stable data-id values, so the anchor survives reorders.
export function captureGridScrollAnchor() {
  const container = $('#gridContainer');
  if (!container) return null;
  const containerRect = container.getBoundingClientRect();
  const cards = [...$$('#grid .card[data-id]')];
  let fullyVisible = null;
  let fullyVisibleRect = null;
  let fullyVisibleIndex = -1;
  let partiallyVisible = null;
  let partiallyVisibleRect = null;
  let partiallyVisibleIndex = -1;
  if (cards.length > 0) {
    // O(log N) binary search for the first card whose bottom enters the viewport.
    let lo = 0;
    let hi = cards.length - 1;
    let firstCandidate = cards.length;
    while (lo <= hi) {
      const mid = (lo + hi) >>> 1;
      const rect = cards[mid].getBoundingClientRect();
      if (rect.bottom > containerRect.top) {
        firstCandidate = mid;
        hi = mid - 1;
      } else {
        lo = mid + 1;
      }
    }
    if (firstCandidate < cards.length) {
      const candidateRect = cards[firstCandidate].getBoundingClientRect();
      let start = firstCandidate;
      let steps = 0;
      // Step back across cards on the same visual row so an uneven row height
      // cannot hide an earlier visible sibling to the left of firstCandidate.
      while (start > 0 && steps < 16) {
        const prevRect = cards[start - 1].getBoundingClientRect();
        if (prevRect.bottom <= containerRect.top && prevRect.top < candidateRect.top - 4) break;
        start -= 1;
        steps += 1;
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
        if (rect.top >= containerRect.bottom && partiallyVisible) {
          break;
        }
      }
    }
  }
  const firstVisible = fullyVisible || partiallyVisible || cards[0] || null;
  const documentScroller = document.scrollingElement || document.documentElement;
  const containerScrollable = container.scrollHeight > container.clientHeight + 1;
  const actualScrollSource = containerScrollable ? 'grid' : 'document';
  const scrollTarget = actualScrollSource === 'grid' ? container : documentScroller;
  const editBar = $('#editBar');
  if (!firstVisible) {
    return {
      id: null,
      nextIds: [],
      orderedIds: [],
      visibleIndex: -1,
      viewportTop: null,
      offset: 0,
      fallbackScrollTop: scrollTarget ? scrollTarget.scrollTop : 0,
      gridScrollTop: container.scrollTop,
      edit_bar_height: editBar ? Math.round(editBar.getBoundingClientRect().height) : 0,
      actualScrollSource,
    };
  }
  const visibleIndex = fullyVisible ? fullyVisibleIndex : (partiallyVisible ? partiallyVisibleIndex : 0);
  const firstVisibleRect = fullyVisibleRect || partiallyVisibleRect || firstVisible.getBoundingClientRect();
  return {
    id: firstVisible.dataset.id,
    orderedIds: cards.map(card => card.dataset.id).filter(Boolean),
    visibleIndex,
    viewportTop: firstVisibleRect.top,
    offset: firstVisibleRect.top - containerRect.top,
    fallbackScrollTop: scrollTarget ? scrollTarget.scrollTop : container.scrollTop,
    gridScrollTop: container.scrollTop,
    edit_bar_height: editBar ? Math.round(editBar.getBoundingClientRect().height) : 0,
    actualScrollSource,
  };
}

export function restoreGridScrollAnchor(anchor) {
  const container = $('#gridContainer');
  if (!anchor || !container) return {restored: false, missing_anchor: true};
  const cards = [...$$('#grid .card[data-id]')];
  const cardsById = new Map(cards.map(card => [String(card.dataset.id), card]));
  let target = anchor.id ? (cardsById.get(String(anchor.id)) || null) : null;
  if (!target) {
    const oldIds = (anchor.orderedIds || []).map(id => String(id));
    const originalIndex = Math.max(0, Number.isFinite(anchor.visibleIndex) ? anchor.visibleIndex : oldIds.indexOf(String(anchor.id)));
    const fallbackId = oldIds.slice(originalIndex + 1).find(id => cardsById.has(id));
    target = fallbackId ? cardsById.get(fallbackId) : null;
  }
  const documentScroller = document.scrollingElement || document.documentElement;
  const scrollTarget = anchor.actualScrollSource === 'document' ? documentScroller : container;
  const maxScrollTop = Math.max(0, scrollTarget.scrollHeight - scrollTarget.clientHeight);
  if (target) {
    const containerRect = container.getBoundingClientRect();
    const beforeTop = Number.isFinite(anchor.viewportTop) ? anchor.viewportTop : null;
    const targetRect = target.getBoundingClientRect();
    const topDelta = Number.isFinite(beforeTop)
      ? targetRect.top - anchor.viewportTop
      : targetRect.top - containerRect.top - anchor.offset;
    const beforeScrollTop = scrollTarget.scrollTop;
    scrollTarget.scrollTop = Math.max(0, Math.min(scrollTarget.scrollTop + topDelta, maxScrollTop));
    const afterRect = target.getBoundingClientRect();
    return {
      restored: true,
      id: target.dataset.id ? Number(target.dataset.id) : null,
      first_visible_id: target.dataset.id ? Number(target.dataset.id) : null,
      before_top: beforeTop,
      after_top: afterRect.top,
      top_delta: beforeTop == null ? null : afterRect.top - beforeTop,
      requested_delta: topDelta,
      applied_scroll_delta: scrollTarget.scrollTop - beforeScrollTop,
      scroll_source: scrollTarget === document.scrollingElement ? 'document' : 'grid',
      grid_scroll_top: Math.round(container.scrollTop),
      edit_bar_height: $('#editBar') ? Math.round($('#editBar').getBoundingClientRect().height) : 0,
    };
  }
  scrollTarget.scrollTop = Math.max(0, Math.min(anchor.fallbackScrollTop || 0, maxScrollTop));
  return {
    restored: false,
    fallback: true,
    first_visible_id: null,
    before_top: Number.isFinite(anchor.viewportTop) ? anchor.viewportTop : null,
    after_top: null,
    top_delta: null,
    scroll_source: scrollTarget === document.scrollingElement ? 'document' : 'grid',
    grid_scroll_top: Math.round(container.scrollTop),
    edit_bar_height: $('#editBar') ? Math.round($('#editBar').getBoundingClientRect().height) : 0,
  };
}

// Late module-binding imports that close the sidebar/lightbox cycles; every
// call site here runs after all modules have evaluated.
import { renderLibraryEmptyState, syncSearchOptionsControl } from './sidebar.js';
import { isCurrentRequestSeq } from '../store.js';
