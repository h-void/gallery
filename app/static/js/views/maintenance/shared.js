// Eagerly-loaded micro-helpers & shared workbench primitives.
//
// Stays in the static boot graph so browse startup and all lazy facades share
// `createLazyFacade`, event delegation, endpoint loaders, and maintenance
// primitives without adding any new boot-graph module files.

import { isEndpointUnavailableError } from '../../api.js';
import { $, escHtml, isAbortError } from '../../utils.js';
import { state, storage, isActionBusy, setActionBusy } from '../../store.js';
import { toast } from '../../logging.js';
import { t } from '../../i18n.js';

export const TEMPLATE_INPUTS = {
  folder: '#downloadFolderTemplateInput',
  image: '#downloadImageTemplateInput',
  attachment: '#downloadAttachmentTemplateInput',
};

export const downloadTemplateInputSelector = inputId => TEMPLATE_INPUTS[inputId] || '';
export const errMsg = err => (err && err.message ? err.message : String(err));
export const fetchOpts = (options = {}, extra = null) => (
  options?.signal
    ? (extra ? { ...extra, signal: options.signal } : { signal: options.signal })
    : (extra ? { ...extra } : {})
);

export function movePanelScrollTop() {
  const panel = $('#movePanel');
  return panel ? panel.scrollTop : 0;
}

export function restoreMovePanelScroll(top) {
  if (top == null) return;
  const panel = $('#movePanel');
  if (!panel) return;
  panel.scrollTop = top;
  requestAnimationFrame(() => { panel.scrollTop = top; });
}

export const DOWNLOAD_CALENDAR_OPEN_STORAGE_KEY = 'gallery.downloadCalendarOpen';

export function readDownloadCalendarOpen() {
  const parsed = storage.getJson(DOWNLOAD_CALENDAR_OPEN_STORAGE_KEY, null);
  return parsed && typeof parsed === 'object' && !Array.isArray(parsed) ? parsed : {};
}

export function saveDownloadCalendarOpen(subId, isOpen) {
  const id = Number(subId);
  if (!Number.isFinite(id)) return;
  if (!state.downloadCalendarOpen) state.downloadCalendarOpen = {};
  state.downloadCalendarOpen[id] = Boolean(isOpen);
  storage.setJson(DOWNLOAD_CALENDAR_OPEN_STORAGE_KEY, state.downloadCalendarOpen);
}

export function createLazyFacade(importer, { onLoad = null } = {}) {
  let loadedImpl = null;
  let loadPromise = null;

  const settle = mod => {
    loadedImpl = mod;
    onLoad?.(mod);
    return mod;
  };
  const register = impl => { settle(impl); };
  const load = () => {
    if (loadedImpl) return Promise.resolve(loadedImpl);
    if (!loadPromise) {
      const pending = Promise.resolve().then(importer).then(settle);
      loadPromise = pending;
      pending.catch(() => { if (loadPromise === pending) loadPromise = null; });
    }
    return loadPromise;
  };
  const get = () => loadedImpl;
  const asyncCall = (name, before = null) => (...args) => {
    if (loadedImpl) {
      before?.(loadedImpl);
      return loadedImpl[name](...args);
    }
    return load().then(mod => {
      before?.(mod);
      return mod[name](...args);
    });
  };
  const syncCall = (name, fallback = undefined) => (...args) => (
    loadedImpl ? loadedImpl[name](...args) : fallback
  );
  const proxy = fn => new Proxy({}, { get: (_, prop) => fn(String(prop)) });

  return {
    register,
    load,
    get,
    asyncCall,
    syncCall,
    async: proxy(name => asyncCall(name)),
    sync: proxy(name => syncCall(name)),
    syncBool: proxy(name => syncCall(name, false)),
  };
}

export function bindOn(target, type, fn, opts) {
  const el = typeof target === 'string' ? $(target) : target;
  if (el && typeof el.addEventListener === 'function') el.addEventListener(type, fn, opts);
  return el;
}

export function bindClicks(map) {
  for (const [sel, fn] of Object.entries(map)) bindOn(sel, 'click', fn);
}

export function bindEventsMap(entries) {
  for (const [target, type, fn, opts] of entries) bindOn(target, type, fn, opts);
}

export function bindDelegated(rootSel, type, handlers) {
  const root = typeof rootSel === 'string' ? $(rootSel) : rootSel;
  if (!root || typeof root.addEventListener !== 'function') return null;
  root.addEventListener(type, e => {
    const target = e.target instanceof Element ? e.target : null;
    if (!target) return;
    for (const [selector, fn] of handlers) {
      const match = target.closest(selector);
      if (match && root.contains(match) && fn(match, e, root) !== false) return;
    }
  });
  return root;
}

export function bindOnceDelegated(rootSel, boundKey, handlers, type = 'click') {
  const root = typeof rootSel === 'string' ? $(rootSel) : rootSel;
  if (!root || root.dataset?.[boundKey] === '1') return null;
  if (root.dataset) root.dataset[boundKey] = '1';
  return bindDelegated(root, type, handlers);
}

export function bindLazyPanel(panelSel, boundKey, loader, {
  onOpen = null,
  clicks = null,
  delegated = null,
  dirtyForm = null,
  setup = null,
} = {}) {
  const panel = $(panelSel);
  if (!panel || panel.dataset?.[boundKey] === '1') return null;
  if (panel.dataset) panel.dataset[boundKey] = '1';
  const call = (fn, ...args) => loader().then(m => m[fn](...args)).catch(() => {});
  if (onOpen) {
    panel.addEventListener('toggle', () => {
      if (panel.open) {
        if (typeof onOpen === 'function') onOpen(call);
        else call(onOpen);
      }
    });
  }
  if (clicks) {
    const mapped = {};
    for (const [sel, fn] of Object.entries(clicks)) {
      mapped[sel] = typeof fn === 'function' ? () => fn(call) : () => call(fn);
    }
    bindClicks(mapped);
  }
  if (delegated) {
    for (const [rootSel, list] of delegated) {
      bindDelegated(rootSel, 'click', list.map(([sel, fn]) => [sel, el => fn(el, call)]));
    }
  }
  if (dirtyForm) {
    const [formSel, fnName] = dirtyForm;
    const form = $(formSel);
    if (form) {
      for (const evt of ['input', 'change']) form.addEventListener(evt, () => call(fnName));
    }
  }
  setup?.(panel, call);
  return panel;
}

export async function loadEndpoint(fn, {
  onUnavailable = null,
  onError = null,
  render = null,
  shouldRender = true,
  unavailableResult = { unavailable: true },
} = {}) {
  try {
    const result = await fn();
    if (shouldRender) render?.();
    return result;
  } catch (err) {
    if (isAbortError(err)) throw err;
    if (onUnavailable && isEndpointUnavailableError(err)) {
      onUnavailable(err);
      if (shouldRender) render?.();
      return unavailableResult;
    }
    const out = onError ? onError(err) : { error: err };
    if (shouldRender) render?.();
    return out;
  }
}

export async function runBusyAction(key, fn, opts = {}) {
  const {
    id = '',
    readOnly = false,
    confirm: confirmMsg = null,
    button = null,
    busyText = null,
    idleText = null,
    renderBefore = null,
    unavailable = null,
    errorToast = null,
    silentAbort = true,
    fallback = undefined,
    onError = null,
    onFinally = null,
  } = opts;
  if (readOnly && state.readOnlyMode) {
    toast(t('只读模式下不可修改'), 'warn');
    return fallback;
  }
  if (isActionBusy(key, id)) return fallback;
  if (confirmMsg && typeof window !== 'undefined' && typeof window.confirm === 'function') {
    const msg = typeof confirmMsg === 'function' ? confirmMsg() : confirmMsg;
    if (msg && !window.confirm(msg)) return fallback;
  }
  setActionBusy(key, id, true);
  const btn = typeof button === 'string' ? $(button) : button;
  const prevText = btn && busyText != null ? btn.textContent : null;
  if (btn) {
    btn.disabled = true;
    if (busyText != null) btn.textContent = busyText;
  }
  renderBefore?.();
  try {
    const out = await fn();
    return out === undefined ? fallback : out;
  } catch (err) {
    if (silentAbort && isAbortError(err)) return fallback;
    if (unavailable && isEndpointUnavailableError(err)) {
      unavailable.onHit?.(err);
      if (unavailable.msg) toast(unavailable.msg, 'info');
      return fallback;
    }
    if (typeof onError === 'function') {
      await onError(err);
    } else if (errorToast) {
      const msg = typeof errorToast === 'function' ? errorToast(err) : errorToast;
      if (msg) toast(msg, 'error');
    }
    return fallback;
  } finally {
    setActionBusy(key, id, false);
    if (btn) {
      btn.disabled = false;
      if (busyText != null) btn.textContent = idleText != null ? idleText : prevText;
    }
    onFinally?.();
  }
}

export function createFoldableList({ stateKey, threshold, wrapSel, btnSel, render }) {
  const toggle = () => {
    state[stateKey] = !state[stateKey];
    render?.();
  };
  const hide = () => { setElHidden(wrapSel, true); };
  const apply = (items, { expandText, collapseText, keepWhileCollapsed = null } = {}) => {
    const list = Array.isArray(items) ? items : [];
    const shouldFold = list.length > threshold;
    const expanded = Boolean(state[stateKey]);
    let visible = shouldFold && !expanded ? list.slice(0, threshold) : list;
    if (shouldFold && !expanded && typeof keepWhileCollapsed === 'function') {
      visible = [...visible, ...list.slice(threshold).filter(keepWhileCollapsed)];
    }
    const hiddenCount = Math.max(0, list.length - visible.length);
    setElHidden(wrapSel, !shouldFold);
    const btn = btnSel ? $(btnSel) : null;
    if (btn && shouldFold) {
      const label = expanded
        ? (typeof collapseText === 'function' ? collapseText(list.length) : collapseText)
        : (typeof expandText === 'function' ? expandText(hiddenCount, list.length) : expandText);
      if (label != null) btn.textContent = label;
      btn.setAttribute?.('aria-expanded', expanded ? 'true' : 'false');
    }
    return { visible, shouldFold, expanded, hiddenCount };
  };
  return { toggle, hide, apply };
}

export function createSettingsForm({ dirtyKey, badgeSel = '', onDirtyChange = null }) {
  let editRev = 0;
  const syncBadge = () => { if (badgeSel) setElHidden(badgeSel, !state[dirtyKey]); };
  const markDirty = () => {
    editRev += 1;
    state[dirtyKey] = true;
    syncBadge();
    onDirtyChange?.(true);
  };
  const beginSave = () => {
    const rev = editRev;
    return {
      rev,
      isStale: () => editRev !== rev,
      commit: () => {
        if (editRev !== rev) return false;
        state[dirtyKey] = false;
        syncBadge();
        onDirtyChange?.(false);
        return true;
      },
    };
  };
  const reset = () => {
    state[dirtyKey] = false;
    syncBadge();
    onDirtyChange?.(false);
  };
  return {
    markDirty,
    syncBadge,
    beginSave,
    reset,
    isDirty: () => Boolean(state[dirtyKey]),
    revision: () => editRev,
  };
}

export function isValidHttpUrl(raw) {
  const value = String(raw || '').trim();
  if (!value) return false;
  try {
    const parsed = new URL(value);
    return (parsed.protocol === 'http:' || parsed.protocol === 'https:') && Boolean(parsed.host);
  } catch {
    return false;
  }
}

export const elVal = (sel, fallback = '') => {
  const el = $(sel);
  return el ? String(el.value ?? fallback) : fallback;
};
export const elChecked = (sel, fallback = false) => {
  const el = $(sel);
  return el ? Boolean(el.checked) : fallback;
};
export const setElVal = (sel, value) => {
  const el = $(sel);
  if (el) el.value = value ?? '';
};
export const setElChecked = (sel, checked) => {
  const el = $(sel);
  if (el) el.checked = Boolean(checked);
};
export const setElText = (sel, text) => {
  const el = $(sel);
  if (el) el.textContent = text ?? '';
};
export const setElDisabled = (sel, disabled) => {
  const el = $(sel);
  if (el) el.disabled = Boolean(disabled);
};
export const setElHidden = (sel, hidden) => {
  const el = $(sel);
  if (el) el.hidden = Boolean(hidden);
};

export function setPressed(target, active, attr = 'aria-pressed') {
  const el = typeof target === 'string' ? $(target) : target;
  if (!el) return;
  const on = Boolean(active);
  el.classList.toggle('active', on);
  el.setAttribute?.(attr, on ? 'true' : 'false');
}

export function setFields(specs, disabled = false) {
  for (const [sel, val, kind = 'val', fallback = false] of specs) {
    const el = $(sel);
    if (!el) continue;
    if (kind === 'check') el.checked = val !== undefined ? Boolean(val) : fallback;
    else el.value = val != null ? String(val) : '';
    el.disabled = Boolean(disabled);
  }
}

export const htmlEmpty = (text, cls = 'move-empty small') => (
  `<div class="${cls}">${escHtml(text)}</div>`
);

export const htmlBtn = (cls, label, attrs = '') => (
  `<button class="btn ${cls}" type="button"${attrs ? ` ${attrs}` : ''}>${label}</button>`
);

export function htmlSection(cls, id, title, subtitle, actionsHtml = '', bodyHtml = '', opts = {}) {
  const { subAttrs = '', headingTag = 'div', subCls = 'health-subtitle' } = opts;
  const headTitle = headingTag === 'h3'
    ? `<h3>${escHtml(title)}</h3>`
    : `<div class="move-section-title">${escHtml(title)}</div>`;
  const subTag = headingTag === 'h3' ? 'p' : 'div';
  const actions = actionsHtml
    ? (headingTag === 'h3' ? actionsHtml : `<div class="maintenance-section-actions">${actionsHtml}</div>`)
    : '';
  return `<section class="maintenance-section ${cls}"${id ? ` id="${id}"` : ''}>`
    + `<div class="maintenance-section-head"><div>${headTitle}`
    + `<${subTag} class="${subCls}"${subAttrs}>${escHtml(subtitle)}</${subTag}>`
    + `</div>${actions}</div>${bodyHtml}</section>`;
}

export function htmlArtistOpts(selectedId, emptyLabel, { withCount = false } = {}) {
  const list = Array.isArray(state.artists) ? state.artists : [];
  const selStr = selectedId != null && selectedId !== '' ? String(selectedId) : '';
  return `<option value="">${escHtml(emptyLabel)}</option>`
    + list.filter(a => a && a.id != null).map(a => {
      const label = `${a.name || `#${a.id}`}${withCount ? ` (${Number(a.item_count || 0)})` : ''}`;
      return `<option value="${escHtml(String(a.id))}"`
        + `${String(a.id) === selStr ? ' selected' : ''} data-i18n-skip>${escHtml(label)}</option>`;
    }).join('');
}
