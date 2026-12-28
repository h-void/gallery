// User-interface logging and toast feedback. Everything here must stay
// diagnosable per the UI logging rules: bounded payloads, no credentials, and
// every user-visible toast goes through logUiAction.

import { $, $$ } from './utils.js';
import { state } from './store.js';
import { t } from './i18n.js';
import { installPageUnloadTracking } from './api.js';
import { withBasePath } from './base_path.js';

const FRONTEND_ERROR_LOG_LIMIT = 20;
const FRONTEND_ERROR_DEDUPE_MS = 30000;
const MAX_LOGGED_SELECTED_IDS = 50;
let frontendErrorLogCount = 0;
const frontendErrorLastSeen = new Map();

function findFirstVisibleCardBinary(cards, containerRect) {
  if (!containerRect || !cards || !cards.length) return null;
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
  if (firstCandidate >= cards.length) return null;
  const candidateRect = cards[firstCandidate].getBoundingClientRect();
  let start = firstCandidate;
  let steps = 0;
  while (start > 0 && steps < 16) {
    const prevRect = cards[start - 1].getBoundingClientRect();
    if (prevRect.bottom <= containerRect.top && prevRect.top < candidateRect.top - 4) break;
    start -= 1;
    steps += 1;
  }
  for (let i = start; i < cards.length; i += 1) {
    const rect = cards[i].getBoundingClientRect();
    if (rect.bottom > containerRect.top && rect.top < containerRect.bottom) {
      return cards[i];
    }
    if (rect.top >= containerRect.bottom) break;
  }
  return null;
}

export function logUiAction(event, data = {}) {
  const payload = JSON.stringify({event, data});
  const uiLogUrl = withBasePath('/api/ui-log');
  try {
    if (navigator.sendBeacon) {
      const blob = new Blob([payload], {type:'application/json'});
      if (navigator.sendBeacon(uiLogUrl, blob)) return;
    }
  } catch (e) {}
  fetch(uiLogUrl, {
    method:'POST',
    headers:{'Content-Type':'application/json'},
    body: payload,
    keepalive:true,
    priority: 'low',
  }).catch(() => {});
}

export function collectUiLogContext(extra = {}) {
  const grid = $('#grid');
  const container = $('#gridContainer');
  return Object.assign({
    mode: state.mode,
    artist_id: state.currentArtist ? state.currentArtist.id : null,
    artist_name: state.currentArtist ? state.currentArtist.name : '',
    folder: state.activeFolder || '',
    search_scope: state.searchScope,
    search_target: state.searchTarget,
    loaded_count: state.allItems.length,
    card_count: grid ? (typeof grid.childElementCount === 'number' ? grid.childElementCount : grid.querySelectorAll('.card').length) : 0,
    has_more: state.hasMoreItems,
    mobile_columns: state.mobileColumns,
    viewport: `${window.innerWidth}x${window.innerHeight}`,
    scroll_top: container ? Math.round(container.scrollTop) : Math.round(window.scrollY || 0),
    user_agent: navigator.userAgent,
  }, extra);
}

export function collectSelectionLayoutLogContext(extra = {}) {
  const editBar = $('#editBar');
  const container = $('#gridContainer');
  let firstVisibleId = extra && extra.first_visible_id !== undefined ? extra.first_visible_id : undefined;
  if (firstVisibleId === undefined) {
    const containerRect = container ? container.getBoundingClientRect() : null;
    const cards = containerRect ? [...$$('#grid .card[data-id]')] : [];
    const firstVisible = containerRect ? findFirstVisibleCardBinary(cards, containerRect) : null;
    firstVisibleId = firstVisible ? Number(firstVisible.dataset.id) : null;
  }
  const editBarHeight = extra && extra.edit_bar_height !== undefined
    ? extra.edit_bar_height
    : (editBar ? Math.round(editBar.getBoundingClientRect().height) : 0);
  const selectedCount = state.selectedIds.size;
  let selectedItemIds;
  if (selectedCount <= MAX_LOGGED_SELECTED_IDS) {
    selectedItemIds = [...state.selectedIds];
  } else {
    selectedItemIds = [];
    for (const id of state.selectedIds) {
      selectedItemIds.push(id);
      if (selectedItemIds.length >= MAX_LOGGED_SELECTED_IDS) break;
    }
  }
  const sanitizedExtra = extra ? {...extra} : {};
  if (Array.isArray(sanitizedExtra.selected_item_ids) && sanitizedExtra.selected_item_ids.length > MAX_LOGGED_SELECTED_IDS) {
    sanitizedExtra.selected_item_ids = sanitizedExtra.selected_item_ids.slice(0, MAX_LOGGED_SELECTED_IDS);
  }
  if (Array.isArray(sanitizedExtra.boxed_item_ids) && sanitizedExtra.boxed_item_ids.length > MAX_LOGGED_SELECTED_IDS) {
    sanitizedExtra.boxed_item_ids = sanitizedExtra.boxed_item_ids.slice(0, MAX_LOGGED_SELECTED_IDS);
  }
  return collectUiLogContext(Object.assign({
    edit_bar_height: editBarHeight,
    grid_scroll_top: container ? Math.round(container.scrollTop) : Math.round(window.scrollY || 0),
    grid_client_height: container ? Math.round(container.clientHeight) : Math.round(window.innerHeight || 0),
    first_visible_id: firstVisibleId,
    selected_count: selectedCount,
    selected_item_ids: selectedItemIds,
  }, sanitizedExtra));
}

export function frontendErrorText(value) {
  if (!value) return '';
  if (value.message) return String(value.message);
  try {
    return typeof value === 'string' ? value : JSON.stringify(value);
  } catch (e) {
    return String(value);
  }
}

export function frontendErrorStack(value) {
  if (!value || !value.stack) return '';
  return String(value.stack);
}

export function logFrontendError(event, data) {
  if (frontendErrorLogCount >= FRONTEND_ERROR_LOG_LIMIT) return;
  const key = `${event}:${data.message || data.reason || ''}:${data.source || ''}:${data.line || ''}`;
  const now = Date.now();
  const lastSeen = frontendErrorLastSeen.get(key) || 0;
  if (now - lastSeen < FRONTEND_ERROR_DEDUPE_MS) return;
  frontendErrorLastSeen.set(key, now);
  frontendErrorLogCount += 1;
  logUiAction(event, collectUiLogContext(data));
}

export function installFrontendErrorLogging() {
  installPageUnloadTracking();
  window.addEventListener('error', event => {
    logFrontendError('frontend_error', {
      message: frontendErrorText(event.error) || String(event.message || ''),
      source: event.filename || '',
      line: event.lineno || 0,
      column: event.colno || 0,
      stack: frontendErrorStack(event.error),
    });
  });
  window.addEventListener('unhandledrejection', event => {
    const reason = event.reason;
    logFrontendError('frontend_rejection', {
      reason: frontendErrorText(reason),
      stack: frontendErrorStack(reason),
    });
  });
}

export function toast(msg, type) {
  // The UI log keeps the caller's source text; the visible toast speaks the
  // active language. t() is idempotent, so call sites that already pass
  // translated text translate again to themselves.
  logUiAction('toast', {message: String(msg ?? ''), type: String(type || '')});
  const normalizedType = type === 'warning' ? 'warn' : (type || 'info');
  const el = document.createElement('div');
  // Untyped call sites used to render `toast undefined`, leaving the status
  // dot colorless; `info` is the neutral style they mean.
  el.className = `toast ${normalizedType}`;
  el.textContent = t(msg);
  // 错误提示立即播报（alert），其余礼貌播报（status），保证辅助技术能收到。
  el.setAttribute('role', type === 'error' ? 'alert' : 'status');
  const openDialogs = typeof document.querySelectorAll === 'function'
    ? Array.from(document.querySelectorAll('dialog[open]'))
    : [];
  const target = openDialogs.length ? openDialogs[openDialogs.length - 1] : (document.body || document.documentElement);
  target.appendChild(el);
  if (target !== document.body && typeof target.addEventListener === 'function') {
    target.addEventListener('close', () => {
      if (el.isConnected && document.body) {
        document.body.appendChild(el);
      }
    }, { once: true });
  }
  // Three-second visible window plus a 150ms fade-out before DOM removal.
  setTimeout(() => {
    el.classList.add('toast-leaving');
    const reducedMotion = typeof window.matchMedia === 'function'
      && window.matchMedia('(prefers-reduced-motion: reduce)').matches;
    setTimeout(() => el.remove(), reducedMotion ? 0 : 150);
  }, 3000);
}
