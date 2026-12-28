// Frontend internationalization (i18n): Chinese (zh-CN) & English (en).
// Manages language state, lazy dictionary loading, bidirectional lookup,
// and DOM auto-translation via MutationObserver.

import { state, storage } from './store.js';
import { $ } from './utils.js';

export const LANG_STORAGE_KEY = 'gallery.lang';
export const TRANSLATIONS = {};
export const ENABLED_LANGS = ['zh', 'en'];

const PLACEHOLDER_RE = /\{(\w+)\}/g;
const MAX_I18N_LOOKUP_CACHE = 2000;
const ATTR_KEYS = [
  ['data-i18n-title', 'title'],
  ['data-i18n-placeholder', 'placeholder'],
  ['data-i18n-aria-label', 'aria-label'],
];

const USER_DATA_PARAMS = new Set([
  'artist', 'cleanName', 'code', 'fileName', 'folder', 'name',
  'originalPath', 'plan', 'preview', 'preview2', 'query', 'source',
  'target', 'template', 'userID',
]);

const NUMERIC_PLACEHOLDERS = new Set([
  'DOWNLOAD_CALENDAR_WEEKS', 'Number', 'Number2', 'addedAsNew', 'allJobs',
  'amount', 'amount2', 'amount3', 'applicableCount', 'applied', 'artistCount',
  'backupRetainedCount', 'blocked', 'blockedCount', 'calendar', 'claimable',
  'completedJobs', 'confirmed', 'confirmedPlans', 'conflicts', 'count',
  'count2', 'covered', 'covered_subscriptions', 'created', 'current_version',
  'database', 'days', 'deferred', 'deleted', 'delivered', 'direct',
  'directPosts', 'discovered', 'discovered_posts', 'discovery_failures',
  'downloadDayMissing', 'downloaded_files', 'drives', 'entries', 'errors',
  'executed', 'external', 'externalPosts', 'failed', 'failedHistory',
  'fetched', 'final_missing_days', 'gaps', 'generation', 'group',
  'hiddenCount', 'hit', 'id', 'idle', 'importRemaining', 'index',
  'integrity_failed', 'intervalHours', 'limit', 'line', 'linked', 'links',
  'matched', 'mismatched', 'missing', 'moved', 'needsAttention', 'observed',
  'occupied', 'operation', 'outstanding_posts', 'page_posts', 'pages_saved',
  'pending', 'pendingJobs', 'plans', 'posts', 'processed', 'purged',
  'queued', 'read', 'ready', 'recycled', 'recovered', 'referenceTotal',
  'remaining', 'resolveNetdiskBatchDeliveredCount', 'resolved', 'restored',
  'result', 'result2', 'reverted', 'reviewed_version', 'skipped',
  'skippedCount', 'social', 'stale', 'sub', 'subscriptions', 'success',
  'successful', 'successfulHistory', 'synced_subs', 'system', 'tags',
  'total', 'totals', 'unavailable', 'unconfirmedReady', 'unmoved',
  'unverified', 'updated', 'verified', 'visibleSubs', 'waiting', 'year',
  'PAWCHIVE_OBSERVE_MAX_POSTS', 'PAWCHIVE_ROUND_MAX_POSTS_PER_SUBSCRIPTION',
]);

const enLookupCache = new Map();
const zhLookupCache = new Map();
let translationsLoad = null;
let currentLangCache = null;
let templateMatchersEn = null;
let templateMatchersZh = null;
let reverseMap = null;
let domObserver = null;
let observedRoot = null;
let domTranslatedToEn = false;

function invalidateI18nCaches() {
  reverseMap = null;
  templateMatchersEn = null;
  templateMatchersZh = null;
  enLookupCache.clear();
  zhLookupCache.clear();
}

export function ensureTranslations() {
  if (!translationsLoad) {
    translationsLoad = import('./i18n_dict.js').then(mod => {
      for (const key of Object.keys(mod.TRANSLATIONS)) {
        if (!Object.prototype.hasOwnProperty.call(TRANSLATIONS, key)) {
          TRANSLATIONS[key] = mod.TRANSLATIONS[key];
        }
      }
      invalidateI18nCaches();
      return TRANSLATIONS;
    }).catch(error => {
      translationsLoad = null;
      throw error;
    });
  }
  return translationsLoad;
}

export function registerTranslations(map) {
  if (!map || typeof map !== 'object') return;
  Object.assign(TRANSLATIONS, map);
  invalidateI18nCaches();
}

export function normalizeLanguage(value) {
  return value === 'en' && ENABLED_LANGS.indexOf('en') !== -1 ? 'en' : 'zh';
}

export function getLanguage() {
  if (currentLangCache && state && state.lang === currentLangCache) return currentLangCache;
  let lang = 'zh';
  if (state && state.lang) {
    lang = normalizeLanguage(state.lang);
  } else {
    const saved = storage.get(LANG_STORAGE_KEY);
    if (saved) lang = normalizeLanguage(saved);
  }
  if (state && state.lang) currentLangCache = lang;
  return lang;
}

function resolveEntry(key, context) {
  if (context) {
    const scoped = `${key}#${context}`;
    if (Object.prototype.hasOwnProperty.call(TRANSLATIONS, scoped)) return TRANSLATIONS[scoped];
  }
  return Object.prototype.hasOwnProperty.call(TRANSLATIONS, key) ? TRANSLATIONS[key] : null;
}

function interpolate(template, params, isEn = false) {
  if (!params || typeof params !== 'object') return template;
  return template.replace(PLACEHOLDER_RE, (match, name) => {
    if (!Object.prototype.hasOwnProperty.call(params, name)) return match;
    const raw = String(params[name]);
    if (isEn && !USER_DATA_PARAMS.has(name) && /[\u4e00-\u9fff]/.test(raw)) {
      const tr = lookupEn(raw, 1);
      return tr !== null ? tr : raw;
    }
    return raw;
  });
}

export function t(text, params, context) {
  if (!text) return '';
  const legacyFallback = typeof params === 'string' ? params : undefined;
  const dictParams = typeof params === 'object' && params !== null ? params : undefined;
  const scoped = typeof context === 'string' ? context : undefined;
  if (ENABLED_LANGS.indexOf('en') === -1 || getLanguage() === 'zh') {
    return interpolate(text, dictParams, false);
  }
  const en = resolveEntry(text, scoped) || (scoped ? null : lookupEn(text, 0));
  if (en !== null) return interpolate(en, dictParams, true);
  return legacyFallback !== undefined ? legacyFallback : interpolate(text, dictParams, true);
}

function escapeRegExp(str) {
  return str.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
}

function splitTemplate(tpl) {
  const parts = tpl.split(/\{(\w+)\}/g);
  const literals = [];
  const names = [];
  for (let i = 0; i < parts.length; i += 1) {
    if (i % 2 === 0) literals.push(parts[i]);
    else names.push(parts[i]);
  }
  return { literals, names };
}

function buildTemplateMatcher(sourceTpl, targetTpl, { charRe, minChars, maxNumChars, allowSingleIfNumeric }) {
  const { literals, names } = splitTemplate(sourceTpl);
  const staticText = literals.join('');
  const charCount = (staticText.match(charRe) || []).length;
  if (charCount < minChars) return null;
  if (allowSingleIfNumeric && staticText.trim().length <= 1 && !names.every(n => NUMERIC_PLACEHOLDERS.has(n))) {
    return null;
  }
  let longestLiteral = '';
  for (const lit of literals) {
    if (lit.length > longestLiteral.length) longestLiteral = lit;
  }
  const multiline = sourceTpl.indexOf('\n') !== -1;
  let pattern = '^';
  for (let i = 0; i < literals.length; i += 1) {
    pattern += escapeRegExp(literals[i]);
    if (i < names.length) {
      pattern += (charCount <= maxNumChars && NUMERIC_PLACEHOLDERS.has(names[i]))
        ? '(\\d+(?:\\.\\d+)?)'
        : (multiline ? '([\\s\\S]+?)' : '(.+?)');
    }
  }
  return {
    regex: new RegExp(pattern + '$'),
    names,
    targetTemplate: targetTpl,
    longestLiteral,
    charCount,
    staticLen: staticText.length,
  };
}

function ensureTemplateMatchers() {
  if (templateMatchersEn && templateMatchersZh) return;
  templateMatchersEn = [];
  templateMatchersZh = [];

  const enCounts = new Map();
  for (const key of Object.keys(TRANSLATIONS)) {
    if (key.indexOf('#') !== -1) continue;
    const en = TRANSLATIONS[key];
    if (typeof en === 'string') enCounts.set(en, (enCounts.get(en) || 0) + 1);
  }

  for (const zhKey of Object.keys(TRANSLATIONS)) {
    if (zhKey.indexOf('#') !== -1) continue;
    const enVal = TRANSLATIONS[zhKey];
    if (typeof enVal !== 'string' || !/\{\w+\}/.test(zhKey)) continue;

    const enMatcher = buildTemplateMatcher(zhKey, enVal, {
      charRe: /[\u4e00-\u9fff]/g,
      minChars: 1,
      maxNumChars: 1,
      allowSingleIfNumeric: true,
    });
    if (enMatcher) templateMatchersEn.push(enMatcher);

    if (enCounts.get(enVal) === 1 && /\{\w+\}/.test(enVal)) {
      const zhNames = splitTemplate(zhKey).names;
      const enNames = splitTemplate(enVal).names;
      const enNameSet = new Set(enNames);
      if (zhNames.every(n => enNameSet.has(n))) {
        const zhMatcher = buildTemplateMatcher(enVal, zhKey, {
          charRe: /[A-Za-z]/g,
          minChars: 3,
          maxNumChars: 6,
          allowSingleIfNumeric: false,
        });
        if (zhMatcher) templateMatchersZh.push(zhMatcher);
      }
    }
  }

  const cmp = (a, b) => (b.charCount - a.charCount) || (b.staticLen - a.staticLen);
  templateMatchersEn.sort(cmp);
  templateMatchersZh.sort(cmp);
}

function matchTemplate(matchers, text, depth, recurseRe, lookupFn) {
  for (const m of matchers) {
    if (m.longestLiteral && text.indexOf(m.longestLiteral) === -1) continue;
    const match = m.regex.exec(text);
    if (!match) continue;
    const params = {};
    for (let j = 0; j < m.names.length; j += 1) {
      const name = m.names[j];
      const val = match[j + 1];
      params[name] = (!USER_DATA_PARAMS.has(name) && recurseRe.test(val))
        ? (lookupFn(val, depth + 1) ?? val)
        : val;
    }
    return interpolate(m.targetTemplate, params, false);
  }
  return null;
}

function cacheLookup(cache, key, value, depth) {
  if (depth === 0) {
    if (cache.size >= MAX_I18N_LOOKUP_CACHE) cache.clear();
    cache.set(key, value);
  }
  return value;
}

function lookupEn(zhText, depth = 0) {
  if (!zhText || typeof zhText !== 'string') return null;
  const direct = resolveEntry(zhText, undefined);
  if (direct !== null) return direct;
  if (depth === 0 && enLookupCache.has(zhText)) return enLookupCache.get(zhText);
  if (depth > 3 || !/[\u4e00-\u9fa5]/.test(zhText)) return cacheLookup(enLookupCache, zhText, null, depth);

  const matchFailed = zhText.match(/^执行失败\s+(\d+)$/);
  if (matchFailed) return cacheLookup(enLookupCache, zhText, `Execution failed: ${matchFailed[1]}`, depth);

  const colonIdx = zhText.indexOf('：');
  if (colonIdx > 0 && colonIdx < zhText.length - 1 && zhText.indexOf('\n') === -1) {
    const enPrefix = resolveEntry(zhText.slice(0, colonIdx + 1), undefined);
    if (enPrefix !== null && !/\{\w+\}/.test(enPrefix)) {
      const rest = zhText.slice(colonIdx + 1).trim();
      const enRest = lookupEn(rest, depth + 1) ?? rest;
      return cacheLookup(enLookupCache, zhText, `${enPrefix.trimEnd()} ${enRest}`, depth);
    }
  }

  ensureTemplateMatchers();
  const tplMatch = matchTemplate(templateMatchersEn, zhText, depth, /[\u4e00-\u9fff]/, lookupEn);
  if (tplMatch !== null) return cacheLookup(enLookupCache, zhText, tplMatch, depth);

  for (const [sep, enSep] of [[' \u00b7 ', ' \u00b7 '], ['，', ', '], ['、', ', ']]) {
    if (!zhText.includes(sep)) continue;
    const translatedParts = [];
    let anyTranslated = false;
    let allValid = true;
    for (const part of zhText.split(sep)) {
      const trimmed = part.trim();
      if (!trimmed || !/[\u4e00-\u9fa5]/.test(trimmed)) {
        translatedParts.push(trimmed);
        continue;
      }
      const tr = lookupEn(trimmed, depth + 1);
      if (tr !== null) {
        translatedParts.push(tr);
        anyTranslated = true;
      } else {
        allValid = false;
        break;
      }
    }
    if (allValid && anyTranslated) {
      return cacheLookup(enLookupCache, zhText, translatedParts.join(enSep), depth);
    }
  }
  return cacheLookup(enLookupCache, zhText, null, depth);
}

function ensureReverseMap() {
  if (reverseMap) return;
  reverseMap = new Map();
  const ambiguous = new Set();
  for (const key of Object.keys(TRANSLATIONS)) {
    if (key.indexOf('#') !== -1) continue;
    const en = TRANSLATIONS[key];
    if (typeof en !== 'string' || /\{\w+\}/.test(en) || ambiguous.has(en)) continue;
    if (reverseMap.has(en)) {
      reverseMap.delete(en);
      ambiguous.add(en);
    } else {
      reverseMap.set(en, key);
    }
  }
}

function lookupZh(enText, depth = 0) {
  if (!enText || typeof enText !== 'string') return null;
  ensureReverseMap();
  if (reverseMap.has(enText)) return reverseMap.get(enText);
  if (depth === 0 && zhLookupCache.has(enText)) return zhLookupCache.get(enText);
  if (depth > 3 || !/[a-zA-Z]/.test(enText)) return cacheLookup(zhLookupCache, enText, null, depth);

  const matchFailedEn = enText.match(/^Execution failed:\s*(\d+)$/);
  if (matchFailedEn) return cacheLookup(zhLookupCache, enText, `执行失败 ${matchFailedEn[1]}`, depth);

  const colonIdx = enText.indexOf(': ');
  if (colonIdx > 0 && enText.indexOf('\n') === -1) {
    const zhPrefix = reverseMap.get(enText.slice(0, colonIdx + 1));
    if (zhPrefix && zhPrefix.endsWith('：')) {
      const rest = enText.slice(colonIdx + 2).trim();
      const zhRest = lookupZh(rest, depth + 1) ?? rest;
      return cacheLookup(zhLookupCache, enText, `${zhPrefix}${zhRest}`, depth);
    }
  }

  ensureTemplateMatchers();
  const tplMatch = matchTemplate(templateMatchersZh, enText, depth, /[A-Za-z]/, lookupZh);
  if (tplMatch !== null) return cacheLookup(zhLookupCache, enText, tplMatch, depth);

  if (enText.includes(' \u00b7 ')) {
    const sep = ' \u00b7 ';
    const zhParts = [];
    let anyRestored = false;
    for (const part of enText.split(sep)) {
      const trimmed = part.trim();
      if (!trimmed) { zhParts.push(''); continue; }
      const zh = lookupZh(trimmed, depth + 1);
      if (zh !== null) {
        zhParts.push(zh);
        anyRestored = true;
      } else if (!/[a-zA-Z]/.test(trimmed)) {
        zhParts.push(trimmed);
      } else {
        return cacheLookup(zhLookupCache, enText, null, depth);
      }
    }
    if (anyRestored) return cacheLookup(zhLookupCache, enText, zhParts.join(sep), depth);
  }
  return cacheLookup(zhLookupCache, enText, null, depth);
}

function hasElementChildren(el) {
  return !!(el.children && el.children.length > 0);
}

function swapText(el, sourceText, enText, isEn) {
  if (isEn) {
    if (el._i18nAppliedText !== undefined && el.textContent === el._i18nAppliedText) return;
    el._i18nOrigText = sourceText !== undefined ? sourceText : el.textContent;
    el._i18nAppliedText = enText;
    el.textContent = enText;
    return;
  }
  if (el._i18nOrigText !== undefined && el._i18nAppliedText !== undefined && el.textContent === el._i18nAppliedText) {
    el.textContent = el._i18nOrigText;
  }
  el._i18nAppliedText = undefined;
}

function swapAttr(el, attr, sourceValue, enValue, isEn) {
  const appliedKey = `_i18nApplied_${attr}`;
  const origKey = `_i18nOrig_${attr}`;
  const current = el.getAttribute(attr) || '';
  if (isEn) {
    if (el[appliedKey] !== undefined && current === el[appliedKey]) return;
    el[origKey] = sourceValue !== undefined ? sourceValue : current;
    el[appliedKey] = enValue;
    el.setAttribute(attr, enValue);
    return;
  }
  if (el[origKey] !== undefined && el[appliedKey] !== undefined && current === el[appliedKey]) {
    el.setAttribute(attr, el[origKey]);
  }
  el[appliedKey] = undefined;
}

function applyKeyed(el, key, isEn, attr) {
  const en = lookupEn(key);
  if (attr) {
    const source = el.getAttribute(attr) || key;
    swapAttr(el, attr, source, en !== null ? en : source, isEn);
    return;
  }
  if (hasElementChildren(el)) return;
  const source = el.textContent || key;
  swapText(el, source, en !== null ? en : source, isEn);
}

function setNodeTextValue(node, value) {
  if (node.nodeValue !== undefined) node.nodeValue = value;
  else node.textContent = value;
}

function applyAutoTextNode(node, isEn) {
  const current = node.nodeValue !== undefined ? (node.nodeValue || '') : (node.textContent || '');
  const trimmed = current.trim();
  if (!trimmed) return;
  const startIdx = current.indexOf(trimmed);
  const lead = current.slice(0, startIdx);
  const trail = current.slice(startIdx + trimmed.length);
  if (isEn) {
    if (node._i18nAppliedText !== undefined && current === node._i18nAppliedText) return;
    const en = lookupEn(trimmed);
    if (en === null) return;
    const needLead = !lead && node.previousSibling?.nodeType === 1 && /^[A-Za-z0-9(]/.test(en);
    const needTrail = !trail && node.nextSibling?.nodeType === 1 && /[A-Za-z0-9):]$/.test(en);
    const applied = `${lead || (needLead ? ' ' : '')}${en}${trail || (needTrail ? ' ' : '')}`;
    node._i18nOrigText = current;
    node._i18nAppliedText = applied;
    setNodeTextValue(node, applied);
    return;
  }
  if (node._i18nOrigText !== undefined && node._i18nAppliedText !== undefined && current === node._i18nAppliedText) {
    setNodeTextValue(node, node._i18nOrigText);
    node._i18nAppliedText = undefined;
    return;
  }
  node._i18nAppliedText = undefined;
  const zh = lookupZh(trimmed);
  if (zh !== null) {
    const restored = `${lead}${zh}${trail}`;
    if (current !== restored) setNodeTextValue(node, restored);
  }
}

function applyAutoText(el, isEn) {
  const tagName = (el.tagName || '').toUpperCase();
  if (tagName === 'SCRIPT' || tagName === 'STYLE') return;
  if (hasElementChildren(el)) {
    for (const child of el.childNodes || []) {
      if (child && child.nodeType === 3) applyAutoTextNode(child, isEn);
    }
    return;
  }
  const current = el.textContent || '';
  const trimmed = current.trim();
  if (!trimmed) return;
  if (isEn) {
    const en = lookupEn(trimmed);
    if (en !== null) swapText(el, current, en, true);
    return;
  }
  swapText(el, undefined, undefined, false);
  const zh = lookupZh((el.textContent || '').trim());
  if (zh !== null && el.textContent !== zh) {
    el.textContent = zh;
    el._i18nAppliedText = undefined;
  }
}

function applyAutoAttr(el, attr, isEn) {
  const current = el.getAttribute(attr) || '';
  if (isEn) {
    const en = lookupEn(current.trim());
    if (en !== null) swapAttr(el, attr, current, en, true);
    return;
  }
  swapAttr(el, attr, undefined, undefined, false);
  const zh = lookupZh((el.getAttribute(attr) || '').trim());
  if (zh !== null && (el.getAttribute(attr) || '') !== zh) {
    el.setAttribute(attr, zh);
    el[`_i18nApplied_${attr}`] = undefined;
  }
}

function isUserDataElement(el) {
  return typeof el.hasAttribute === 'function' && el.hasAttribute('data-i18n-skip');
}

function isSkipSubtreeElement(el) {
  return typeof el.hasAttribute === 'function' && el.hasAttribute('data-i18n-skip-subtree');
}

function isInsideSkippedSubtree(el) {
  if (!el) return false;
  return typeof el.closest === 'function' ? Boolean(el.closest('[data-i18n-skip-subtree]')) : isSkipSubtreeElement(el);
}

function walkElement(el, isEn, recurse = true) {
  if (!el) return;
  const tagName = typeof el.tagName === 'string' ? el.tagName.toUpperCase() : '';
  if (tagName === 'SCRIPT' || tagName === 'STYLE' || tagName === 'SVG' || tagName === 'DATALIST') return;
  if (isSkipSubtreeElement(el)) return;
  if (typeof el.getAttribute === 'function') {
    const userData = isUserDataElement(el);
    const key = el.getAttribute('data-i18n');
    if (key) applyKeyed(el, key, isEn, null);
    else if (!userData) applyAutoText(el, isEn);

    for (const [dataAttr, attr] of ATTR_KEYS) {
      const attrKey = el.getAttribute(dataAttr);
      if (attrKey) applyKeyed(el, attrKey, isEn, attr);
      else if (!userData) applyAutoAttr(el, attr, isEn);
    }
  }
  if (recurse && el.children?.length > 0) {
    for (let i = 0; i < el.children.length; i += 1) walkElement(el.children[i], isEn, true);
  }
}

export function translateDom(root) {
  if (typeof document === 'undefined') return;
  const isEn = getLanguage() === 'en';
  if (typeof document.title === 'string') {
    if (!document._i18nOrigTitle && document.title.includes('画廊')) {
      document._i18nOrigTitle = document.title;
    }
    if (document._i18nOrigTitle) {
      document.title = isEn ? document._i18nOrigTitle.replace('画廊', 'Gallery') : document._i18nOrigTitle;
    }
  }
  const target = (root && root !== document) ? root : (document.body || document.documentElement);
  if (target) walkElement(target, isEn);
}

function translateMutationTarget(node, isEn) {
  if (!node) return;
  if (node.nodeType === 3) {
    const parent = node.parentElement || (node.parentNode?.nodeType === 1 ? node.parentNode : null);
    if (parent && !isUserDataElement(parent)) applyAutoText(parent, isEn);
    return;
  }
  walkElement(node, isEn);
}

function disconnectDomObserver() {
  if (domObserver && typeof domObserver.disconnect === 'function') domObserver.disconnect();
  domObserver = null;
  observedRoot = null;
}

function ensureDomObserver() {
  if (typeof MutationObserver === 'undefined' || typeof document === 'undefined') return;
  if (getLanguage() !== 'en') {
    disconnectDomObserver();
    return;
  }
  const root = document.body || document.documentElement;
  if (!root || (domObserver && observedRoot === root)) return;
  disconnectDomObserver();
  domObserver = new MutationObserver(records => {
    if (getLanguage() !== 'en') return;
    const walkedSubtrees = new Set();
    const walkedAttrs = new Set();
    for (const record of records) {
      if (record.type === 'characterData') {
        const parent = record.target && (record.target.parentElement || record.target.parentNode);
        if (!parent || walkedSubtrees.has(parent) || isInsideSkippedSubtree(parent)) continue;
        walkedSubtrees.add(parent);
        translateMutationTarget(record.target, true);
      } else if (record.type === 'childList') {
        for (const node of record.addedNodes || []) {
          if (!node || walkedSubtrees.has(node)) continue;
          if (node.nodeType === 1 && isInsideSkippedSubtree(node)) continue;
          walkedSubtrees.add(node);
          translateMutationTarget(node, true);
        }
      } else if (record.type === 'attributes') {
        if (!record.target || walkedSubtrees.has(record.target) || walkedAttrs.has(record.target) || isInsideSkippedSubtree(record.target)) {
          continue;
        }
        walkedAttrs.add(record.target);
        walkElement(record.target, true, false);
      }
    }
    domObserver?.takeRecords?.();
  });
  domObserver.observe(root, {
    subtree: true,
    childList: true,
    characterData: true,
    attributes: true,
    attributeFilter: ['title', 'placeholder', 'aria-label'],
  });
  observedRoot = root;
}

export function setLanguage(lang, persist = false) {
  const normalized = normalizeLanguage(lang);
  const dictionaryPending = normalized === 'en' && !translationsLoad;
  if (normalized === 'en') {
    domTranslatedToEn = true;
    ensureTranslations().catch(() => {});
  }
  if (state && state.lang !== undefined) state.lang = normalized;

  if (typeof document !== 'undefined' && document.documentElement) {
    const htmlLang = normalized === 'en' ? 'en' : 'zh-CN';
    if (typeof document.documentElement.setAttribute === 'function') {
      document.documentElement.setAttribute('lang', htmlLang);
      document.documentElement.setAttribute('data-lang', normalized);
    }
    document.documentElement.lang = htmlLang;
    const langBtn = $('#langToggleBtn');
    if (langBtn) {
      langBtn.textContent = normalized === 'en' ? '中' : 'EN';
      const title = normalized === 'en' ? 'Switch to Chinese' : '切换为英文';
      langBtn.setAttribute('title', title);
      langBtn.setAttribute('aria-label', title);
    }
    if (normalized === 'en' || domTranslatedToEn) translateDom(document);
    ensureDomObserver();
  }

  if (persist) storage.set(LANG_STORAGE_KEY, normalized);
  if (typeof window !== 'undefined' && window.dispatchEvent) {
    window.dispatchEvent(new CustomEvent('gallery:lang', { detail: { lang: normalized } }));
  }

  if (dictionaryPending) {
    ensureTranslations().then(() => {
      if (typeof document !== 'undefined' && document.documentElement && getLanguage() === 'en') {
        translateDom(document);
        if (typeof window !== 'undefined' && window.dispatchEvent) {
          window.dispatchEvent(new CustomEvent('gallery:lang', { detail: { lang: 'en', delayed: true } }));
        }
      }
    }).catch(() => {});
  }
  return normalized;
}

export function toggleLanguage() {
  return setLanguage(getLanguage() === 'en' ? 'zh' : 'en', true);
}

function installLanguageStorageSync() {
  if (typeof window === 'undefined' || typeof window.addEventListener !== 'function') return;
  if (window._galleryLangStorageSyncBound) return;
  window._galleryLangStorageSyncBound = true;
  window.addEventListener('storage', event => {
    if (!event || (event.key !== LANG_STORAGE_KEY && event.key !== null)) return;
    currentLangCache = null;
    setLanguage(normalizeLanguage(storage.get(LANG_STORAGE_KEY)), false);
  });
}

export function initI18n() {
  setLanguage(normalizeLanguage(storage.get(LANG_STORAGE_KEY)), false);
  installLanguageStorageSync();
  const langBtn = $('#langToggleBtn');
  if (langBtn && !langBtn._langBound) {
    langBtn._langBound = true;
    langBtn.addEventListener('click', () => toggleLanguage());
  }
}
