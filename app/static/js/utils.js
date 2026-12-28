// Pure helpers shared by every view. No DOM at import time, no state access
// beyond what callers pass in — this module must stay importable from tests.

export const UI_FIELD_SEPARATOR = ' \u00b7 ';

export const $ = (sel) => document.querySelector(sel);
export const $$ = (sel) => document.querySelectorAll(sel);

export const BUTTON_ICONS = {
  close: '<svg viewBox="0 0 24 24" width="16" height="16" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round"><path d="M6 6l12 12"></path><path d="M18 6 6 18"></path></svg>',
  trash: '<svg viewBox="0 0 24 24" width="16" height="16" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M3 6h18"></path><path d="M8 6V4h8v2"></path><path d="M19 6l-1 14H6L5 6"></path><path d="M10 11v5"></path><path d="M14 11v5"></path></svg>',
  download: '<svg viewBox="0 0 24 24" width="16" height="16" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M12 3v10"></path><path d="M8 9l4 4 4-4"></path><path d="M5 21h14"></path></svg>',
  file: '<svg viewBox="0 0 24 24" width="16" height="16" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"><path d="M6 3h8l4 4v14H6z"></path><path d="M14 3v5h5"></path></svg>',
  folder: '<svg viewBox="0 0 24 24" width="16" height="16" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"><path d="M22 19a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h5l2 3h9a2 2 0 0 1 2 2z"></path></svg>',
  play: '<svg viewBox="0 0 24 24" width="16" height="16" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"><path d="m9 6 9 6-9 6z"></path></svg>',
  image: '<svg viewBox="0 0 24 24" width="16" height="16" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"><rect x="3" y="4" width="18" height="16" rx="2"></rect><circle cx="8.5" cy="9" r="1.5"></circle><path d="m21 15-4.5-4.5L8 19"></path></svg>',
  refresh: '<svg viewBox="0 0 24 24" width="16" height="16" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M21 12a9 9 0 0 1-15.5 6.2"></path><path d="M3 12A9 9 0 0 1 18.5 5.8"></path><path d="M18 2v4h4"></path><path d="M6 22v-4H2"></path></svg>',
  chevronDown: '<svg viewBox="0 0 24 24" width="14" height="14" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="m6 9 6 6 6-6"></path></svg>',
  star: '<svg viewBox="0 0 24 24" width="16" height="16" fill="none" stroke="currentColor" stroke-width="2" stroke-linejoin="round"><path d="M12 3.8l2.5 5.1 5.7.8-4.1 4 1 5.6-5.1-2.7-5.1 2.7 1-5.6-4.1-4 5.7-.8z"/></svg>',
  starFilled: '<svg viewBox="0 0 24 24" width="16" height="16" fill="currentColor" stroke="currentColor" stroke-width="2" stroke-linejoin="round"><path d="M12 3.8l2.5 5.1 5.7.8-4.1 4 1 5.6-5.1-2.7-5.1 2.7 1-5.6-4.1-4 5.7-.8z"/></svg>',
  search: '<svg viewBox="0 0 24 24" width="16" height="16" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><circle cx="11" cy="11" r="8"></circle><path d="m21 21-4.35-4.35"></path></svg>',
};

export function buttonIcon(name) {
  const icon = BUTTON_ICONS[name];
  return icon ? `<span class="btn-glyph" aria-hidden="true">${icon}</span>` : '';
}

export function escHtml(s) {
  if (s === null || s === undefined || s === '') return '';
  const text = typeof s === 'string' ? s : String(s);
  if (!/[&<>"']/.test(text)) return text;
  return text
    .replace(/&/g, '&amp;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;')
    .replace(/"/g, '&quot;')
    .replace(/'/g, '&#39;');
}

class RawHtml {
  constructor(value) {
    this.value = String(value ?? '');
  }
  toString() {
    return this.value;
  }
}

export function rawHtml(value) {
  return value instanceof RawHtml ? value : new RawHtml(value);
}

function appendHtmlValue(parts, value) {
  if (value === null || value === undefined || value === false || value === true) return;
  if (value instanceof RawHtml) {
    parts.push(value.value);
    return;
  }
  if (Array.isArray(value)) {
    for (let i = 0; i < value.length; i += 1) {
      appendHtmlValue(parts, value[i]);
    }
    return;
  }
  parts.push(escHtml(value));
}

export function html(strings, ...values) {
  const parts = [];
  for (let i = 0; i < strings.length; i += 1) {
    parts.push(strings[i]);
    if (i < values.length) appendHtmlValue(parts, values[i]);
  }
  return new RawHtml(parts.join(''));
}

export const mergeTagsByNameCollator = new Intl.Collator(undefined, {numeric: true, sensitivity: 'base'});

export function compareNameParts(a = '', b = '') {
  return mergeTagsByNameCollator.compare(a || '', b || '');
}

export function compareCharacterNames(a = '', b = '') {
  return compareNameParts(a, b);
}

function canonicalizeSearchDates(text) {
  return text.replace(
    /((?:19|20)\d{2})\s*(?:[-./_]\s*(\d{1,2})(?:\s*[-./_]\s*(\d{1,2}))?|年\s*(\d{1,2})\s*月(?:\s*(\d{1,2})\s*日?)?)/g,
    (match, year, m1, d1, m2, d2) => {
      const month = Number(m1 || m2 || 0);
      if (month < 1 || month > 12) return match;
      const mm = String(month).padStart(2, '0');
      const rawDay = d1 || d2;
      if (rawDay !== undefined && rawDay !== '') {
        const day = Number(rawDay);
        if (day < 1 || day > 31) return match;
        return `${year}-${mm}-${String(day).padStart(2, '0')}`;
      }
      return `${year}-${mm}`;
    },
  );
}

const SEARCH_CANDIDATE_CACHE = new Map();
const MAX_SEARCH_CANDIDATE_CACHE = 4096;

function normalizeSearchCandidate(value) {
  const raw = typeof value === 'string' ? value : (value === null || value === undefined ? '' : String(value));
  if (!raw) return null;
  const cached = SEARCH_CANDIDATE_CACHE.get(raw);
  if (cached !== undefined) return cached;
  const text = raw.toLowerCase();
  const noSpace = /\s/.test(text) ? text.replace(/\s+/g, '') : text;
  const canon = /(?:\d{4})/.test(text) ? canonicalizeSearchDates(text) : text;
  const sepFree = /[\s\-./_]/.test(canon) ? canon.replace(/[\s\-./_]+/g, '') : canon;
  const entry = {text, noSpace, canon, sepFree};
  if (SEARCH_CANDIDATE_CACHE.size >= MAX_SEARCH_CANDIDATE_CACHE) {
    SEARCH_CANDIDATE_CACHE.clear();
  }
  SEARCH_CANDIDATE_CACHE.set(raw, entry);
  return entry;
}

function compileSearchNeedle(needle) {
  const compact = /\s/.test(needle) ? needle.replace(/\s+/g, '') : needle;
  const canon = /(?:\d{4})/.test(needle) ? canonicalizeSearchDates(needle) : needle;
  const sepFree = /[\s\-./_]/.test(canon) ? canon.replace(/[\s\-./_]+/g, '') : canon;
  return {
    needle,
    compact,
    canon,
    sepFree,
    hasCompact: Boolean(compact && compact !== needle),
    hasCanon: canon !== needle,
    hasSepFree: sepFree.length >= 2,
    sepFreeDiffers: sepFree !== needle,
  };
}

export function prepareSearchQuery(query) {
  const needle = String(query || '').trim().toLowerCase();
  if (!needle) return null;
  const whole = compileSearchNeedle(needle);
  let tokens = null;
  if (/\s/.test(needle)) {
    const parts = needle.split(/\s+/).filter(Boolean);
    if (parts.length > 1) {
      tokens = parts.map(compileSearchNeedle);
    }
  }
  return {needle, whole, tokens};
}

function compiledNeedleMatches(spec, candidates) {
  const {needle, compact, canon, sepFree, hasCompact, hasCanon, hasSepFree, sepFreeDiffers} = spec;
  for (let i = 0; i < candidates.length; i++) {
    const c = candidates[i];
    if (!c) continue;
    if (c.text.includes(needle)) return true;
    if (compact && (hasCompact || c.noSpace !== c.text) && c.noSpace.includes(compact)) {
      return true;
    }
    if (hasCanon && c.canon.includes(canon)) return true;
    if (hasSepFree && (sepFreeDiffers || c.sepFree !== c.text) && c.sepFree.includes(sepFree)) {
      return true;
    }
  }
  return false;
}

export function preparedSearchMatches(prepared, ...values) {
  if (!prepared) return true;
  const candidates = [];
  for (let i = 0; i < values.length; i++) {
    const c = normalizeSearchCandidate(values[i]);
    if (c) candidates.push(c);
  }
  if (candidates.length === 0) return false;
  if (compiledNeedleMatches(prepared.whole, candidates)) return true;
  if (prepared.tokens) {
    for (let i = 0; i < prepared.tokens.length; i++) {
      if (!compiledNeedleMatches(prepared.tokens[i], candidates)) return false;
    }
    return true;
  }
  return false;
}

export function searchableTextMatches(query, ...values) {
  const prepared = prepareSearchQuery(query);
  if (!prepared) return true;
  return preparedSearchMatches(prepared, ...values);
}

export function setHtmlIfChanged(el, htmlVal) {
  if (!el) return false;
  const next = String(htmlVal ?? '');
  const hasChildren = el.childNodes ? el.childNodes.length > 0 : (el.innerHTML !== '');
  if (el.__lastRenderedHtml === next && (next === '' ? !hasChildren : hasChildren)) {
    return false;
  }
  el.__lastRenderedHtml = next;
  el.innerHTML = next;
  return true;
}

export function fileExtensionLabel(nameOrPath, fallback = '') {
  const base = String(nameOrPath || '').trim().split(/[\\/]/).pop() || '';
  if (!base) return fallback;
  const tarMatch = base.match(/\.tar\.(gz|bz2|xz)$/i);
  if (tarMatch) return `TAR.${tarMatch[1].toUpperCase()}`;
  const splitMatch = base.match(/\.([a-z0-9]{1,8})\.\d{3,4}$/i);
  if (splitMatch && /^(?:7z|zip|rar|tar|gz|bz2|xz)$/i.test(splitMatch[1])) {
    return splitMatch[1].toUpperCase();
  }
  const dot = base.lastIndexOf('.');
  if (dot > 0 && dot < base.length - 1) {
    const ext = base.slice(dot + 1).trim();
    if (/^[a-z0-9]{1,12}$/i.test(ext)) return ext.toUpperCase();
  }
  return fallback;
}

export function artistIdNumber(value) {
  const id = Number(value);
  return Number.isSafeInteger(id) && id > 0 ? id : null;
}

export function validBrowseDate(value) {
  if (!/^\d{4}-\d{2}-\d{2}$/.test(value || '')) return '';
  const date = new Date(`${value}T00:00:00Z`);
  return !Number.isNaN(date.getTime()) && date.toISOString().slice(0, 10) === value ? value : '';
}

export function folderTreeHasPath(node, path) {
  if (!node || typeof node !== 'object' || Array.isArray(node)) return false;
  if (node.path === path) return true;
  const children = Array.isArray(node.children) ? node.children : [];
  return children.some(child => folderTreeHasPath(child, path));
}

export function joinUiMeta(parts) {
  return parts.map(part => String(part || '').trim()).filter(Boolean).join(UI_FIELD_SEPARATOR);
}

export function formatSize(bytes) {
  // A reported number is formatted; anything missing or unusable stays 未知 so
  // a missing size is never presented as a real zero-byte value.
  if (bytes === null || bytes === undefined || bytes === '') return '未知';
  const value = Number(bytes);
  if (!Number.isFinite(value) || value < 0) return '未知';
  if (value === 0) return '0 B';
  const units = ['B', 'KB', 'MB', 'GB', 'TB'];
  let scaled = value;
  let i = 0;
  while (scaled >= 1024 && i < units.length - 1) {
    scaled /= 1024;
    i += 1;
  }
  const text = i === 0 ? String(Math.round(scaled)) : scaled.toFixed(1).replace(/\.0$/, '');
  return `${text} ${units[i]}`;
}

// Compatibility alias kept for legacy callers. Output matches formatSize exactly.
export function formatBytes(bytes) { return formatSize(bytes); }

export function formatHealthTime(timestamp) {
  if (!timestamp) return '无记录';
  const date = new Date(Number(timestamp) * 1000);
  if (Number.isNaN(date.getTime())) return '无记录';
  return date.toLocaleString();
}

// Timestamps arrive in two shapes: the health, operation and recycle payloads
// use epoch seconds, while the Pawchive tables store RFC3339 text. Feeding the
// text shape to `formatHealthTime` yields NaN and a permanent 无记录, so the
// text shape gets its own parser rather than a shared guess.
export function formatServerTime(value) {
  if (!value) return '无记录';
  const date = new Date(value);
  if (Number.isNaN(date.getTime())) return '无记录';
  return date.toLocaleString();
}

export function downloadFileName(item) {
  return (item.file_name || 'image').replace(/[\\/:*?"<>|]/g, '_');
}

// Card and lightbox metadata: one node per tag name so fields and names are
// separated by CSS spacing instead of the global middle-dot separator.
export function renderTagNamesHtml(tags) {
  if (!tags || tags.length === 0) return '<span class="meta-tag meta-tag-empty">未加角色</span>';
  // `data-i18n-skip`: a tag name is user data, so the i18n auto pass must not
  // rewrite it (a tag named 全部 would otherwise render as "All").
  return tags.map(tag => `<span class="meta-tag" data-i18n-skip>${escHtml(tag.name)}</span>`).join('');
}

export async function copyText(text) {
  if (!text) return false;
  if (navigator.clipboard && navigator.clipboard.writeText) {
    try {
      await navigator.clipboard.writeText(text);
      return true;
    } catch (e) {}
  }
  const textarea = document.createElement('textarea');
  textarea.value = text;
  textarea.setAttribute('readonly', '');
  textarea.style.position = 'fixed';
  textarea.style.left = '-9999px';
  document.body.appendChild(textarea);
  textarea.select();
  try {
    return document.execCommand('copy');
  } catch (e) {
    return false;
  } finally {
    textarea.remove();
  }
}

export function debounce(fn, ms) {
  let timer = null;
  const debounced = (...args) => {
    clearTimeout(timer);
    timer = setTimeout(() => {
      timer = null;
      fn(...args);
    }, ms);
  };
  debounced.cancel = () => {
    if (timer !== null) {
      clearTimeout(timer);
      timer = null;
    }
  };
  return debounced;
}

export function isAbortError(error) {
  return Boolean(error && (error.name === 'AbortError' || error.code === 20));
}
