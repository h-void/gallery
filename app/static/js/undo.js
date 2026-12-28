// Safe-scope global toast undo stack (10s window).
// Covers reversible metadata mutations (tag add/remove, date edits, favorites)
// and in-app recycle-bin deletions ONLY when the backend explicitly returns
// `restorable === true` with a valid numeric `recycle_entry_id`.
// System recycle bins (fnOS unlinkat -7126 where restorable === false or
// unknown) NEVER enter the undo stack and NEVER display a fake undo action.

import { API } from './api.js';
import { t } from './i18n.js';
import { toast, logUiAction } from './logging.js';

export const UNDO_WINDOW_MS = 10000;
const UNDO_STACK_MAX = 20;

let undoSeq = 0;
let undoStack = [];
let activeUndoToastEl = null;

function isValidRecycleEntryId(value) {
  const num = Number(value);
  return Number.isSafeInteger(num) && num > 0;
}

// Extract strictly restorable in-app recycle entry IDs from either a single
// `/api/file/delete` response or a `/api/file/delete-batch` response.
export function extractRestorableRecycleEntries(response) {
  if (!response || typeof response !== 'object') return [];
  const ids = [];
  const seen = new Set();
  const pushIfRestorable = entry => {
    if (!entry || typeof entry !== 'object') return;
    if (entry.restorable !== true) return;
    if (!isValidRecycleEntryId(entry.recycle_entry_id)) return;
    const id = Number(entry.recycle_entry_id);
    if (!seen.has(id)) {
      seen.add(id);
      ids.push(id);
    }
  };
  if (Array.isArray(response.recycled_entries)) {
    response.recycled_entries.forEach(pushIfRestorable);
  }
  if (Array.isArray(response.deleted)) {
    response.deleted.forEach(pushIfRestorable);
  }
  if (!Array.isArray(response.recycled_entries) && !Array.isArray(response.deleted)) {
    pushIfRestorable(response);
  }
  return ids;
}

function dismissToastElement(el) {
  if (!el) return;
  if (activeUndoToastEl === el) activeUndoToastEl = null;
  if (el.classList && typeof el.classList.add === 'function') {
    el.classList.add('toast-leaving');
  }
  const reducedMotion = typeof window !== 'undefined'
    && typeof window.matchMedia === 'function'
    && window.matchMedia('(prefers-reduced-motion: reduce)').matches;
  const fadeTimer = setTimeout(() => {
    if (typeof el.remove === 'function') el.remove();
  }, reducedMotion ? 0 : 150);
  if (fadeTimer && typeof fadeTimer.unref === 'function') fadeTimer.unref();
}

function pruneExpiredEntries(now = Date.now()) {
  const next = [];
  for (let i = 0; i < undoStack.length; i += 1) {
    const entry = undoStack[i];
    if (!entry || entry.undone || entry.expired || entry.expiresAt <= now) {
      if (entry && entry.timer) {
        clearTimeout(entry.timer);
        entry.timer = null;
      }
      continue;
    }
    next.push(entry);
  }
  undoStack = next;
}

function showUndoToast(entry) {
  if (typeof document === 'undefined' || typeof document.createElement !== 'function') return null;
  if (activeUndoToastEl) {
    dismissToastElement(activeUndoToastEl);
  }
  logUiAction('toast', {message: String(entry.label ?? ''), type: 'success', undo_kind: entry.kind});
  const el = document.createElement('div');
  el.className = 'toast success toast-undo';
  el.setAttribute('role', 'status');
  el.dataset.undoId = String(entry.id);

  const msgEl = document.createElement('span');
  msgEl.className = 'toast-undo-msg';
  msgEl.textContent = t(entry.label);
  el.appendChild(msgEl);

  const btn = document.createElement('button');
  btn.className = 'btn btn-sm btn-soft-primary toast-undo-btn';
  btn.type = 'button';
  btn.textContent = t('撤销');
  btn.dataset.undoAction = String(entry.id);
  btn.addEventListener('click', () => {
    executeUndoEntry(entry.id);
  });
  el.appendChild(btn);

  const openDialogs = typeof document.querySelectorAll === 'function'
    ? Array.from(document.querySelectorAll('dialog[open]'))
    : [];
  const target = openDialogs.length ? openDialogs[openDialogs.length - 1] : (document.body || document.documentElement);
  if (target && typeof target.appendChild === 'function') {
    target.appendChild(el);
    if (target !== document.body && typeof target.addEventListener === 'function') {
      target.addEventListener('close', () => {
        if (el.isConnected && document.body && typeof document.body.appendChild === 'function') {
          document.body.appendChild(el);
        }
      }, { once: true });
    }
  }
  activeUndoToastEl = el;
  entry.toastEl = el;
  return el;
}

export function pushUndoAction({ label, kind = 'action', undo, timeoutMs = UNDO_WINDOW_MS, meta = {} } = {}) {
  if (typeof undo !== 'function') return null;
  pruneExpiredEntries();
  const windowMs = Number.isFinite(Number(timeoutMs)) && Number(timeoutMs) > 0
    ? Number(timeoutMs)
    : UNDO_WINDOW_MS;
  const now = Date.now();
  const entry = {
    id: ++undoSeq,
    kind: String(kind || 'action'),
    label: String(label || ''),
    undo,
    meta: meta && typeof meta === 'object' ? {...meta} : {},
    createdAt: now,
    expiresAt: now + windowMs,
    undone: false,
    expired: false,
    running: false,
    timer: null,
    toastEl: null,
  };
  undoStack.push(entry);
  while (undoStack.length > UNDO_STACK_MAX) {
    const oldest = undoStack.shift();
    if (oldest?.timer) clearTimeout(oldest.timer);
  }
  showUndoToast(entry);
  entry.timer = setTimeout(() => {
    entry.timer = null;
    entry.expired = true;
    if (entry.toastEl) {
      dismissToastElement(entry.toastEl);
      entry.toastEl = null;
    }
    undoStack = undoStack.filter(item => item.id !== entry.id);
  }, windowMs);
  if (entry.timer && typeof entry.timer.unref === 'function') entry.timer.unref();
  return entry;
}

export async function executeUndoEntry(id) {
  pruneExpiredEntries();
  const idx = id != null
    ? undoStack.findIndex(item => item.id === Number(id))
    : undoStack.length - 1;
  if (idx < 0) return { ok: false, reason: 'expired' };
  const entry = undoStack[idx];
  if (!entry || entry.undone || entry.expired || entry.running) {
    return { ok: false, reason: 'unavailable' };
  }
  entry.running = true;
  if (entry.timer) {
    clearTimeout(entry.timer);
    entry.timer = null;
  }
  const btn = entry.toastEl && typeof entry.toastEl.querySelector === 'function'
    ? entry.toastEl.querySelector('.toast-undo-btn')
    : null;
  if (btn) btn.disabled = true;
  try {
    await entry.undo();
    entry.undone = true;
    undoStack = undoStack.filter(item => item.id !== entry.id);
    if (entry.toastEl) {
      dismissToastElement(entry.toastEl);
      entry.toastEl = null;
    }
    logUiAction('undo_execute', { kind: entry.kind, ok: true });
    toast(t('已撤销'), 'info');
    return { ok: true, entry };
  } catch (e) {
    entry.running = false;
    entry.expired = true;
    undoStack = undoStack.filter(item => item.id !== entry.id);
    if (entry.toastEl) {
      dismissToastElement(entry.toastEl);
      entry.toastEl = null;
    }
    const detail = e?.message || String(e);
    logUiAction('undo_execute', { kind: entry.kind, ok: false, error: detail });
    toast(t('撤销失败：{detail}', { detail }), 'error');
    return { ok: false, error: detail };
  }
}

export function undoLastAction() {
  return executeUndoEntry(null);
}

export function getUndoStack() {
  pruneExpiredEntries();
  return undoStack.map(entry => ({
    id: entry.id,
    kind: entry.kind,
    label: entry.label,
    createdAt: entry.createdAt,
    expiresAt: entry.expiresAt,
    meta: {...entry.meta},
  }));
}

export function clearUndoStack() {
  for (const entry of undoStack) {
    if (entry.timer) clearTimeout(entry.timer);
    if (entry.toastEl && typeof entry.toastEl.remove === 'function') {
      entry.toastEl.remove();
    }
  }
  undoStack = [];
  if (activeUndoToastEl && typeof activeUndoToastEl.remove === 'function') {
    activeUndoToastEl.remove();
  }
  activeUndoToastEl = null;
}

// Safely offer an undo toast for recycle-bin deletion ONLY when the backend
// explicitly confirms restorable in-app recycle entries. Otherwise falls back
// to a plain toast without pushing anything onto the undo stack.
export function offerRecycleDeleteUndo({ label, response, onRestored = null, timeoutMs = UNDO_WINDOW_MS } = {}) {
  const entryIds = extractRestorableRecycleEntries(response);
  if (entryIds.length === 0) {
    if (label) toast(label, 'success');
    return null;
  }
  return pushUndoAction({
    label,
    kind: 'recycle_delete',
    timeoutMs,
    meta: { entryIds },
    undo: async () => {
      if (entryIds.length === 1) {
        await API.post(API.recycleRestoreUrl(entryIds[0]));
      } else {
        await API.postJson(API.recycleRestoreBatchUrl(), { entry_ids: entryIds }, { timeoutMs: 120000 });
      }
      if (typeof onRestored === 'function') {
        await onRestored(entryIds);
      }
    },
  });
}
