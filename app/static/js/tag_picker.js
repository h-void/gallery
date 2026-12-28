// Shared tag normalization, candidate filtering, template storage, and
// keyboard-navigable picker helpers shared by editbar.js and lightbox.js.

import { storage } from './store.js';
import { escHtml, searchableTextMatches, compareNameParts } from './utils.js';
import { t } from './i18n.js';

// Tag names are case-sensitive identities (BINARY in SQLite), so trim only.
export function tagNameKey(name) {
  return (name || '').trim();
}

export function numericTagId(value) {
  if (value == null || value === '') return null;
  const number = Number(value);
  return Number.isFinite(number) ? number : null;
}

export function sanitizeTagList(tags) {
  const rawList = Array.isArray(tags) ? tags : String(tags || '').split(/[,，]/);
  const out = [];
  const seen = new Set();
  for (const item of rawList) {
    const clean = String(item || '').trim();
    if (!clean || seen.has(clean)) continue;
    seen.add(clean);
    out.push(clean);
  }
  return out;
}

function tagRecordsForTag(tag) {
  const source = tag && Array.isArray(tag.tag_records) && tag.tag_records.length
    ? tag.tag_records
    : [tag];
  const records = [];
  source.forEach(record => {
    const tagId = numericTagId(record?.tag_id ?? record?.id);
    const artistId = numericTagId(record?.artist_id);
    const name = tagNameKey(record?.name || tag?.name);
    if (tagId == null || artistId == null || !name) return;
    records.push({ tag_id: tagId, artist_id: artistId, name });
  });
  return records;
}

function mergeTagRecords(existingRecords, nextRecords) {
  const byKey = new Map();
  [...(existingRecords || []), ...(nextRecords || [])].forEach(record => {
    const tagId = numericTagId(record?.tag_id);
    const artistId = numericTagId(record?.artist_id);
    const name = tagNameKey(record?.name);
    if (tagId == null || artistId == null || !name) return;
    byKey.set(`${artistId}:${tagId}`, { tag_id: tagId, artist_id: artistId, name });
  });
  return [...byKey.values()];
}

export function mergeTagsByName(tagGroups) {
  const byName = new Map();
  tagGroups.flat().forEach(tag => {
    const key = tagNameKey(tag.name);
    if (!key) return;
    const countKey = tag.id != null ? `tag:${tag.id}` : `name:${key}`;
    const countedTagIds = tag.countedTagIds instanceof Set
      ? tag.countedTagIds
      : new Set([countKey]);
    const tagRecords = tagRecordsForTag(tag);
    const rawArtistIds = Array.isArray(tag.artist_ids)
      ? tag.artist_ids
      : [tag.artist_id, ...tagRecords.map(r => r.artist_id)];
    const artistIds = rawArtistIds.filter(id => id != null).map(Number);
    const existing = byName.get(key);
    if (existing) {
      if (!existing.countedTagIds.has(countKey)) {
        const seen = [...countedTagIds].some(id => existing.countedTagIds.has(id));
        if (!seen) existing.item_count += tag.item_count || 0;
        existing.countedTagIds.add(countKey);
        countedTagIds.forEach(id => existing.countedTagIds.add(id));
      }
      artistIds.forEach(id => {
        if (!existing.artist_ids.includes(id)) existing.artist_ids.push(id);
      });
      existing.tag_records = mergeTagRecords(existing.tag_records, tagRecords);
      existing.global = Boolean(existing.global || tag.global);
    } else {
      byName.set(key, {
        ...tag,
        name: tag.name,
        item_count: tag.item_count || 0,
        artist_ids: artistIds,
        countedTagIds: new Set(countedTagIds),
        tag_records: tagRecords,
      });
    }
  });
  return [...byName.values()].sort((a, b) => compareNameParts(a.name || '', b.name || ''));
}

export function collectTagEntries({
  tags = null,
  statsTags = null,
  items = null,
  charSuggestions = null,
  extraTagLists = null,
} = {}) {
  const byName = new Map();
  const upsert = (rawTag, suggested = false) => {
    const name = tagNameKey(rawTag?.name);
    if (!name) return;
    const prev = byName.get(name);
    const searchText = String(rawTag?.search_text || '').trim();
    const count = Number(rawTag?.count || 0) || 0;
    if (!prev) {
      byName.set(name, {
        name,
        search_text: searchText,
        count,
        suggested: Boolean(suggested),
      });
    } else {
      if (!prev.search_text && searchText) prev.search_text = searchText;
      if (count > prev.count) prev.count = count;
      if (suggested) prev.suggested = true;
    }
  };
  if (tags) tags.forEach(tag => upsert(tag));
  if (statsTags) statsTags.forEach(tag => upsert(tag));
  if (charSuggestions) charSuggestions.forEach(tag => upsert(tag, true));
  if (items) {
    items.forEach(item => {
      if (Array.isArray(item.tags)) item.tags.forEach(tag => upsert(tag));
    });
  }
  if (extraTagLists) {
    extraTagLists.forEach(list => {
      if (Array.isArray(list)) list.forEach(tag => upsert(tag));
    });
  }
  const entries = [...byName.values()].sort((a, b) => compareNameParts(a.name, b.name));
  const names = entries.map(entry => entry.name);
  const datalistHtml = names.map(name => `<option value="${escHtml(name)}">`).join('');
  return { entries, names, datalistHtml };
}

export function filterTagCandidates(candidates, query = '', existingNames = [], limit = 12) {
  const existing = new Set(
    (existingNames || []).map(name => tagNameKey(name)).filter(Boolean)
  );
  const needle = String(query || '').trim();
  const needleLower = needle.toLowerCase();
  const matched = [];
  for (const raw of (candidates || [])) {
    const entry = typeof raw === 'string'
      ? { name: raw.trim(), search_text: '', count: 0, suggested: false }
      : {
          name: tagNameKey(raw?.name),
          search_text: String(raw?.search_text || '').trim(),
          count: Number(raw?.count || 0) || 0,
          suggested: Boolean(raw?.suggested),
        };
    if (!entry.name || existing.has(entry.name)) continue;
    if (needle && !searchableTextMatches(needle, entry.name, entry.search_text)) continue;
    const lowerName = entry.name.toLowerCase();
    let rank = 3;
    if (needle) {
      if (lowerName === needleLower) rank = 0;
      else if (lowerName.startsWith(needleLower)) rank = 1;
      else if (lowerName.includes(needleLower)) rank = 2;
    } else {
      rank = entry.suggested ? 0 : 1;
    }
    matched.push({ ...entry, _rank: rank });
  }
  matched.sort((a, b) => (
    a._rank - b._rank
    || Number(b.suggested) - Number(a.suggested)
    || b.count - a.count
    || compareNameParts(a.name, b.name)
  ));
  return matched.slice(0, Math.max(1, limit)).map(({ _rank, ...rest }) => rest);
}

export function readTagTemplates(storageKey, maxTemplates = 12) {
  const parsed = storage.getJson(storageKey, []);
  if (!Array.isArray(parsed)) return [];
  const out = [];
  for (const row of parsed) {
    if (!row || typeof row !== 'object') continue;
    const name = String(row.name || '').trim();
    const tags = sanitizeTagList(row.tags);
    if (!name || tags.length === 0) continue;
    const nextNum = out.length + 1;
    out.push({ id: String(row.id || `tpl-${nextNum}`), name, tags });
    if (out.length >= maxTemplates) break;
  }
  return out;
}

export function saveTagTemplate(storageKey, maxTemplates, name, tags) {
  const cleanName = String(name || '').trim().slice(0, 40);
  const cleanTags = sanitizeTagList(tags);
  if (!cleanName || cleanTags.length === 0) return null;
  const existing = readTagTemplates(storageKey, maxTemplates);
  const idx = existing.findIndex(row => row.name === cleanName);
  const rand = Math.random().toString(36).slice(2, 6);
  const entry = {
    id: idx >= 0 ? existing[idx].id : `tpl-${Date.now().toString(36)}-${rand}`,
    name: cleanName,
    tags: cleanTags,
  };
  const next = idx >= 0
    ? [entry, ...existing.filter((_, i) => i !== idx)]
    : [entry, ...existing];
  storage.setJson(storageKey, next.slice(0, maxTemplates));
  return entry;
}

export function deleteTagTemplate(storageKey, maxTemplates, idOrName) {
  const key = String(idOrName || '').trim();
  if (!key) return readTagTemplates(storageKey, maxTemplates);
  const next = readTagTemplates(storageKey, maxTemplates)
    .filter(row => row.id !== key && row.name !== key);
  storage.setJson(storageKey, next);
  return next;
}

export function stepActiveOption(container, selector, currentIdx, step, activeClass = 'active') {
  if (!container) return { index: -1, element: null };
  const options = Array.from(container.querySelectorAll(selector));
  if (!options.length) return { index: -1, element: null };
  const count = options.length;
  const nextIdx = currentIdx < 0
    ? (step > 0 ? 0 : count - 1)
    : (currentIdx + step + count) % count;
  options.forEach((opt, idx) => opt.classList.toggle(activeClass, idx === nextIdx));
  options[nextIdx]?.scrollIntoView?.({ block: 'nearest' });
  return { index: nextIdx, element: options[nextIdx] || null };
}

export function renderTagSuggestHtml(candidates, activeIdx) {
  return candidates.map((cand, idx) => {
    const active = idx === activeIdx;
    let badge = '';
    if (cand.suggested) {
      badge = `<span class="lb-sug-badge">${t('建议')}</span>`;
    } else if (cand.count > 0) {
      badge = `<span class="lb-sug-cnt" data-i18n-skip>${cand.count}</span>`;
    }
    return `
      <button type="button" class="lb-sug-item${active ? ' active' : ''}" role="option"
        aria-selected="${active ? 'true' : 'false'}"
        data-suggest-idx="${idx}" data-suggest-name="${escHtml(cand.name)}">
        <span class="lb-sug-name" data-i18n-skip>${escHtml(cand.name)}</span>
        ${badge}
      </button>
    `;
  }).join('');
}

export function renderTagTemplatePopoverHtml(templates, currentTagNames) {
  const delTitle = escHtml(t('删除模板'));
  const listHtml = templates.length
    ? templates.map(tpl => `
        <div class="lb-tpl-row" data-template-id="${escHtml(tpl.id)}">
          <button type="button" class="lb-tpl-apply" data-apply-template="${escHtml(tpl.id)}">
            <strong data-i18n-skip>${escHtml(tpl.name)}</strong>
            <span data-i18n-skip>${escHtml(tpl.tags.join(', '))}</span>
          </button>
          <button type="button" class="meta-tag-remove" data-delete-template="${escHtml(tpl.id)}"
            title="${delTitle}" aria-label="${delTitle}">×</button>
        </div>
      `).join('')
    : `<div class="lb-tpl-empty">${t('暂无标签模板')}</div>`;
  const namePh = escHtml(t('模板名称'));
  const tagsPh = escHtml(t('角色名，逗号分隔'));
  return `
    <div class="lb-tpl-head">${t('标签模板')}</div>
    <div class="lb-tpl-list">${listHtml}</div>
    <form class="lb-tpl-form" data-template-form>
      <input type="text" class="input input-sm" name="tplName"
        placeholder="${namePh}" aria-label="${namePh}" maxlength="40" autocomplete="off">
      <input type="text" class="input input-sm" name="tplTags"
        placeholder="${tagsPh}" aria-label="${tagsPh}"
        value="${escHtml(currentTagNames.join(', '))}" maxlength="200" autocomplete="off">
      <button type="submit" class="btn btn-primary btn-sm">${t('保存模板')}</button>
    </form>
  `;
}
