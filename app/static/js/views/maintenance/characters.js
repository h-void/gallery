// Maintenance characters (characters): importable single-tag list, built
// characters, reference images, and the import job poller.

import { API } from '../../api.js';
import { state, nextRequestSeq, isCurrentRequestSeq, isActionBusy, setActionBusy } from '../../store.js';
import {
  $, escHtml, joinUiMeta, formatBytes, formatHealthTime, buttonIcon, isAbortError, searchableTextMatches,
} from '../../utils.js';
import { toast } from '../../logging.js';
import { t } from '../../i18n.js';
import { createArtistSelectCombobox } from '../../combobox.js';
import { setHtmlIfChanged, invalidateRenderedHtml } from './index.js';

const CHARACTER_IMPORT_POLL_MS = 1000;
const CHARACTER_LIBRARY_VIEWS = ['characters', 'references'];
// Mobile shows one library zone at a time; the list scroll offset is kept so
// returning from the reference view lands where the user left.
let pendingCharacterListScroll = 0;

function characterLibraryIsMobileView() {
  if (typeof window === 'undefined' || typeof window.matchMedia !== 'function') return false;
  return window.matchMedia('(max-width:768px)').matches;
}

function characterLibraryScrollContainer() {
  const list = $('#characterList');
  if (!list || typeof window === 'undefined' || !list.parentElement) return null;
  let node = list.parentElement;
  while (node) {
    const style = window.getComputedStyle ? window.getComputedStyle(node) : null;
    const overflowY = style ? style.overflowY : '';
    if ((overflowY === 'auto' || overflowY === 'scroll') && node.scrollHeight > node.clientHeight) return node;
    node = node.parentElement;
  }
  return null;
}

function rememberCharacterListScroll() {
  const container = characterLibraryScrollContainer();
  pendingCharacterListScroll = container ? container.scrollTop : 0;
}

function restoreCharacterListScroll() {
  if (pendingCharacterListScroll <= 0) return;
  const container = characterLibraryScrollContainer();
  if (container) container.scrollTop = pendingCharacterListScroll;
  pendingCharacterListScroll = 0;
}

export function applyCharacterLibraryMobileView() {
  const grid = $('#characterLibraryGrid');
  const views = $('#characterLibraryViews');
  const active = CHARACTER_LIBRARY_VIEWS.includes(state.characterLibraryMobileView)
    ? state.characterLibraryMobileView
    : 'characters';
  const mobile = characterLibraryIsMobileView();
  if (grid) {
    Array.from(grid.querySelectorAll('[data-character-library-panel]')).forEach(panel => {
      panel.hidden = mobile && panel.dataset.characterLibraryPanel !== active;
    });
  }
  if (views) {
    Array.from(views.querySelectorAll('[data-character-library-view]')).forEach(btn => {
      const on = btn.dataset.characterLibraryView === active;
      btn.classList.toggle('active', on);
      btn.setAttribute('aria-selected', on ? 'true' : 'false');
    });
  }
  if (active === 'characters') restoreCharacterListScroll();
}

export function setCharacterLibraryMobileView(view) {
  if (!CHARACTER_LIBRARY_VIEWS.includes(view)) return;
  if (state.characterLibraryMobileView === 'characters' && view !== 'characters') {
    rememberCharacterListScroll();
  }
  state.characterLibraryMobileView = view;
  applyCharacterLibraryMobileView();
}

// Selecting a character on mobile jumps straight to its reference images; the
// desktop layout keeps all three columns visible, so nothing changes there.
export function openCharacterReferences() {
  if (!characterLibraryIsMobileView()) return;
  setCharacterLibraryMobileView('references');
}

export function gotoCharacterLibraryPanel(panel) {
  if (!CHARACTER_LIBRARY_VIEWS.includes(panel)) return;
  if (characterLibraryIsMobileView()) {
    setCharacterLibraryMobileView(panel);
    return;
  }
  const target = document.querySelector(`[data-character-library-panel="${panel}"]`);
  if (target && typeof target.scrollIntoView === 'function') {
    target.scrollIntoView({block: 'nearest'});
  }
}

export async function loadCharacterLibrary(options = {}) {
  const render = options.render !== false;
  const updateState = options.updateState !== false;
  const fetchOptions = options.signal ? {signal: options.signal} : {};
  const requestedCharacterId = options.characterId != null
    ? Number(options.characterId)
    : state.characterLibrarySelectedCharacterId;
  // Direct-click path has no shared AbortController: capture a sequence token
  // so an older response can never overwrite a newer selection.
  const seq = nextRequestSeq('characterLibraryLoadSeq');
  const isCurrent = () => !updateState || isCurrentRequestSeq('characterLibraryLoadSeq', seq);
  const previousLibrary = state.characterLibrary;
  // Fast path: clicking a different already-loaded character in #characterList
  // only fetches its references, avoiding redundant summary + import-job loads.
  const previousCharacters = previousLibrary?.summary?.characters;
  if (
    options.referencesOnly
    && requestedCharacterId
    && Array.isArray(previousCharacters)
    && previousCharacters.some(character => Number(character.id) === Number(requestedCharacterId))
  ) {
    let references = {references: []};
    let referenceErrorMessage = '';
    try {
      references = await API.get(`/api/characters/${requestedCharacterId}/references?limit=200`, fetchOptions);
    } catch (refErr) {
      if (isAbortError(refErr)) throw refErr;
      references = {references: previousLibrary?.references || []};
      referenceErrorMessage = refErr.message || String(refErr);
      toast('读取角色引用失败：' + referenceErrorMessage, 'error');
    }
    const characterLibrary = {
      ...previousLibrary,
      selected_character_id: Number(requestedCharacterId),
      references: references.references || [],
      import_job: state.characterImportJob ?? previousLibrary?.import_job ?? null,
      reference_error: referenceErrorMessage,
    };
    if (!isCurrent()) return characterLibrary;
    if (updateState) {
      state.characterLibrary = characterLibrary;
      state.characterLibrarySelectedCharacterId = Number(requestedCharacterId);
      state.characterLibraryLoading = false;
    }
    if (render) renderCharacterLibrary();
    return characterLibrary;
  }
  let summary = null;
  const importJobPromise = API.get('/api/characters/import-from-tags/jobs/current', fetchOptions)
    .then(
      job => ({ok: true, job}),
      error => ({ok: false, error})
    );
  try {
    try {
      summary = await API.get('/api/characters/summary', fetchOptions);
    } catch (summaryError) {
      if (isAbortError(summaryError)) throw summaryError;
      const characterLibrary = {
        ...(previousLibrary || {}),
        summary: previousLibrary?.summary || {tags: [], characters: [], totals: {}},
        selected_character_id: requestedCharacterId,
        references: previousLibrary?.references || [],
        import_job: state.characterImportJob,
        summary_error: summaryError.message || String(summaryError),
      };
      if (!isCurrent()) return characterLibrary;
      if (updateState) {
        state.characterLibrary = characterLibrary;
        state.characterLibrarySelectedCharacterId = requestedCharacterId;
        state.characterLibraryLoading = false;
      }
      if (render) renderCharacterLibrary();
      toast('刷新角色库失败：' + (summaryError.message || summaryError), 'error');
      return characterLibrary;
    }
    if (!isCurrent()) return {summary};
    const characters = summary.characters || [];
    const selectedCharacterId = characters.length
      ? (
        requestedCharacterId && characters.some(character => Number(character.id) === Number(requestedCharacterId))
          ? Number(requestedCharacterId)
          : Number(characters[0].id)
      )
      : null;
    let references = {references: []};
    let referenceErrorMessage = '';
    if (selectedCharacterId) {
      try {
        references = await API.get(`/api/characters/${selectedCharacterId}/references?limit=200`, fetchOptions);
      } catch (referenceError) {
        if (isAbortError(referenceError)) throw referenceError;
        references = {references: previousLibrary?.references || []};
        referenceErrorMessage = referenceError.message || String(referenceError);
        toast('读取角色引用失败：' + referenceErrorMessage, 'error');
      }
    }
    let importJob = null;
    const importJobOutcome = await importJobPromise;
    if (importJobOutcome.ok) {
      importJob = importJobOutcome.job;
    } else if (isAbortError(importJobOutcome.error)) {
      throw importJobOutcome.error;
    } else {
      importJob = state.characterImportJob;
    }
    const characterLibrary = {
      summary,
      selected_character_id: selectedCharacterId,
      references: references.references || [],
      import_job: importJob,
      reference_error: referenceErrorMessage,
    };
    if (!isCurrent()) return characterLibrary;
    if (updateState) {
      state.characterLibrary = characterLibrary;
      state.characterLibrarySelectedCharacterId = selectedCharacterId;
      state.characterLibraryLoading = false;
      state.characterImportJob = importJob;
      if (characterImportJobBusy()) startCharacterImportPolling();
    }
    if (render) renderCharacterLibrary();
    return characterLibrary;
  } catch (e) {
    if (isAbortError(e)) throw e;
    const characterLibrary = {
      error: e.message,
      summary: {tags: [], characters: [], totals: {}},
      selected_character_id: null,
      references: [],
    };
    if (!isCurrent()) return characterLibrary;
    if (updateState) {
      state.characterLibrary = characterLibrary;
      state.characterLibrarySelectedCharacterId = null;
      state.characterLibraryLoading = false;
    }
    if (render) renderCharacterLibrary();
    return characterLibrary;
  }
}

function characterLibrarySummaryText(library) {
  const summary = library && library.summary ? library.summary : {};
  const totals = summary.totals || {};
  const status = summary.status || {};
  const scope = '全部画师';
  const unverifiedTotal = Number(totals.unverified_references || 0);
  const parts = [
    `${t('范围 {scope}', {scope: scope})}`,
    `${t('{totals} 个可导入角色', {totals: totals.tags || (summary.tags || []).length || 0})}`,
    `${t('{totals} 个已建角色', {totals: totals.characters || (summary.characters || []).length || 0})}`,
    `${t('{totals} 张参考图', {totals: totals.references || 0})}`,
  ];
  if (unverifiedTotal > 0) {
    parts.push(`${t('待复核 {totals} 张', {totals: unverifiedTotal})}`);
  }
  if (status.available === false) {
    parts.push(t(status.reason || '角色识别未启用'));
  } else if (status.backend) {
    parts.push(status.backend);
  }
  return joinUiMeta(parts);
}

function characterLibrarySelectedCharacter(library) {
  const summary = library && library.summary ? library.summary : {};
  const characters = summary.characters || [];
  const selectedId = library ? library.selected_character_id : null;
  if (!characters.length || selectedId == null) return null;
  return characters.find(character => Number(character.id) === Number(selectedId)) || null;
}

function characterIdFromImportResult(result) {
  const importedIds = result && Array.isArray(result.imported_character_ids) ? result.imported_character_ids : [];
  const importedId = importedIds.map(value => Number(value)).find(Boolean);
  if (importedId) return importedId;
  const references = result && Array.isArray(result.references) ? result.references : [];
  const reference = references.find(item => Number(item.character_id));
  if (reference) return Number(reference.character_id);
  const characters = result && result.characters && typeof result.characters === 'object' ? result.characters : {};
  const ids = Object.values(characters).map(value => Number(value)).filter(Boolean);
  return ids.length ? ids[0] : null;
}

function characterImportFailureText(result) {
  const firstReason = result && (result.first_failure_reason || result.reason)
    ? String(result.first_failure_reason || result.reason)
    : '';
  const failures = result && Array.isArray(result.failures) ? result.failures : [];
  const failureReasons = failures
    .map(failure => failure && (failure.reason || failure.error || failure.message))
    .filter(Boolean);
  const reason = t(firstReason || failureReasons[0] || '未返回失败原因');
  return `${t('导入失败：{reason}', {reason: reason})}`;
}

export function characterImportJobBusy() {
  const job = state.characterImportJob;
  return Boolean(job && ['pending', 'running'].includes(job.status));
}

function characterImportJobSummary(job) {
  if (!job || job.status === 'idle') return '';
  const labels = {
    pending: '等待导入',
    running: '正在导入',
    completed: '导入完成',
    failed: '导入失败',
    cancelled: '已取消',
  };
  return joinUiMeta([
    t(labels[job.status] || job.status || '导入任务'),
    `${job.processed || 0} / ${job.total || 0}`,
    `${t('新增 {job}', {job: job.added || job.added_references || 0})}`,
    `${t('跳过 {job}', {job: job.skipped_existing || job.skipped_existing_references || 0})}`,
    `${t('失败 {job}', {job: job.failed || 0})}`,
    job.current_tag ? `${t('当前 {job}', {job: job.current_tag})}` : '',
  ]);
}

function characterImportJobMarkup(job) {
  if (!job || job.status === 'idle') return '';
  const total = Number(job.total || 0);
  const processed = Number(job.processed || 0);
  const pct = total > 0 ? Math.min(100, Math.round(processed / total * 100)) : 0;
  const busy = ['pending', 'running'].includes(job.status);
  const failures = Array.isArray(job.failures) ? job.failures : [];
  const failureText = job.first_failure_reason || (failures[0] && (failures[0].reason || failures[0].error || failures[0].message)) || '';
  return `
    <div class="character-import-job">
      <div class="character-import-job-head">
        <span>${escHtml(characterImportJobSummary(job))}</span>
        ${busy ? `<button class="btn btn-danger" type="button" data-character-import-cancel="${escHtml(job.job_id || '')}">${t('{buttonIcon}取消', {buttonIcon: buttonIcon('close')})}</button>` : ''}
      </div>
      <div class="character-import-progress" aria-label="${t('角色库导入进度')}">
        <span style="width:${pct}%"></span>
      </div>
      ${failureText ? `<div class="character-import-failures">${t('失败：{escHtml}', {escHtml: escHtml(t(failureText))})}</div>` : ''}
    </div>
  `;
}

function characterReferencePreviewVersion(reference) {
  return reference.file_mtime || reference.updated_at || reference.created_at || reference.file_size || '';
}

let unverifiedCharactersOnly = false;

export function toggleCharacterUnverifiedFilter() {
  unverifiedCharactersOnly = !unverifiedCharactersOnly;
  renderCharacterLibrary();
}

export function renderCharacterLibrary() {
  const summaryEl = $('#characterLibrarySummary');
  const characterList = $('#characterList');
  const referenceList = $('#characterReferenceList');
  if (!summaryEl || !characterList || !referenceList) return;

  const library = state.characterLibrary;
  if (!library) {
    summaryEl.textContent = state.characterLibraryLoading ? '角色库读取中' : '角色特征库未加载';
    setHtmlIfChanged(characterList, state.characterLibraryLoading
      ? '<div class="character-library-empty">角色库读取中</div>'
      : '<div class="character-library-empty">暂无已建角色</div>');
    setHtmlIfChanged(referenceList, '<div class="character-library-empty">请先在「已建角色」列表中选择角色</div>');
    renderCharacterClusterPanel();
    applyCharacterLibraryMobileView();
    return;
  }
  if (library.error) {
    summaryEl.textContent = `${t('角色库读取失败：{library}', {library: library.error})}`;
    setHtmlIfChanged(characterList, '<div class="character-library-empty">角色库不可用</div>');
    setHtmlIfChanged(referenceList, '<div class="character-library-empty">角色库不可用</div>');
    renderCharacterClusterPanel();
    applyCharacterLibraryMobileView();
    return;
  }

  const summary = library.summary || {};
  const query = String(state.characterLibrarySearchQuery || '').trim().toLowerCase();
  const searchInput = $('#characterLibrarySearchInput');
  const searchClearBtn = $('#characterLibrarySearchClearBtn');
  if (searchInput && document.activeElement !== searchInput && searchInput.value !== (state.characterLibrarySearchQuery || '')) {
    searchInput.value = state.characterLibrarySearchQuery || '';
  }
  if (searchClearBtn) {
    searchClearBtn.hidden = !query;
  }

  // The search box filters the 已建角色 list (by name, series, or id).
  const rawCharacters = summary.characters || [];
  const distinctSeries = Array.from(new Set(
    rawCharacters
      .map(c => String(c.series || '').trim())
      .filter(Boolean)
  )).sort((a, b) => a.localeCompare(b, 'zh-CN'));
  const hasUnassignedSeries = rawCharacters.some(c => !String(c.series || '').trim());
  let activeSeriesFilter = String(state.characterLibrarySeriesFilter || '');
  if (
    activeSeriesFilter
    && activeSeriesFilter !== '__none__'
    && !distinctSeries.includes(activeSeriesFilter)
  ) {
    activeSeriesFilter = '';
    state.characterLibrarySeriesFilter = '';
  }
  const seriesFilterSelect = $('#characterLibrarySeriesFilter');
  if (seriesFilterSelect) {
    const seriesOpts = [`<option value="">${escHtml(t('全部作品'))}</option>`];
    if (distinctSeries.length > 0 && hasUnassignedSeries) {
      seriesOpts.push(`<option value="__none__">${escHtml(t('未设作品'))}</option>`);
    }
    distinctSeries.forEach(s => {
      seriesOpts.push(`<option value="${escHtml(s)}" data-i18n-skip>${escHtml(s)}</option>`);
    });
    setHtmlIfChanged(seriesFilterSelect, seriesOpts.join(''));
    if (seriesFilterSelect.value !== activeSeriesFilter) {
      seriesFilterSelect.value = activeSeriesFilter;
    }
    seriesFilterSelect.disabled = distinctSeries.length === 0;
  }

  const searchedCharacters = query
    ? rawCharacters.filter(c => searchableTextMatches(
        query,
        c.name,
        c.series,
        c.id,
        c.search_text,
      ))
    : rawCharacters;
  const seriesFilteredCharacters = activeSeriesFilter === '__none__'
    ? searchedCharacters.filter(c => !String(c.series || '').trim())
    : (activeSeriesFilter
        ? searchedCharacters.filter(c => String(c.series || '').trim() === activeSeriesFilter)
        : searchedCharacters);
  const characters = unverifiedCharactersOnly
    ? seriesFilteredCharacters.filter(c => Number(c.unverified_reference_count || 0) > 0)
    : seriesFilteredCharacters;
  const unverifiedFilterBtn = $('#characterUnverifiedFilterBtn');
  if (unverifiedFilterBtn) {
    const unverifiedTotal = Number(summary.totals?.unverified_references || 0);
    unverifiedFilterBtn.classList.toggle('active', unverifiedCharactersOnly);
    unverifiedFilterBtn.setAttribute('aria-pressed', unverifiedCharactersOnly ? 'true' : 'false');
    unverifiedFilterBtn.textContent = unverifiedTotal > 0
      ? t('待复核 ({totals})', {totals: unverifiedTotal})
      : t('待复核');
  }

  // Auto-select the first character so the reference column is not blank on open.
  if (
    characters.length
    && (library.selected_character_id == null || library.selected_character_id === '')
    && (state.characterLibrarySelectedCharacterId == null || state.characterLibrarySelectedCharacterId === '')
  ) {
    const firstId = Number(characters[0].id);
    library.selected_character_id = firstId;
    state.characterLibrarySelectedCharacterId = firstId;
    // Load references for the auto-selected character without blocking first paint.
    loadCharacterLibrary({
      characterId: firstId,
      referencesOnly: true,
    }).catch(() => {});
  }
  const references = library.references || [];
  const selectedCharacter = characterLibrarySelectedCharacter(library);
  const selectedCharacterId = selectedCharacter ? Number(selectedCharacter.id) : null;
  const rebuildDisabled = isActionBusy('character-library-rebuild');

  summaryEl.textContent = characterLibrarySummaryText(library);
  const jobMarkup = characterImportJobMarkup(state.characterImportJob);

  const characterButtons = characters.length ? characters.map(character => {
    const active = selectedCharacterId && Number(character.id) === Number(selectedCharacterId);
    const referenceCount = Number(character.reference_count || 0);
    const unverifiedCount = Number(character.unverified_reference_count || 0);
    const seriesText = String(character.series || '').trim();
    return `
      <div class="character-card-shell${active ? ' active' : ''}">
        <button type="button" class="btn character-card-select" data-character-select="${character.id}">
          <div class="character-card-head">
            <b data-i18n-skip>${escHtml(character.name)}</b>
          </div>
          <div class="character-card-meta">
            <div class="character-card-meta-row">
              ${seriesText ? `<span class="badge character-series-badge" data-i18n-skip>${escHtml(seriesText)}</span>` : ''}
              <span>${escHtml(t('{totals} 张参考图', {totals: referenceCount}))}</span>
              ${unverifiedCount > 0 ? `<span class="badge warn">${escHtml(t('待复核 {totals}', {totals: unverifiedCount}))}</span>` : ''}
            </div>
          </div>
        </button>
        <div class="character-card-actions">
          <button type="button" class="btn btn-ghost btn-icon character-card-search" data-character-search="${escHtml(character.name)}" title="${t('在画廊中检索「{name}」', {name: escHtml(character.name)})}" aria-label="${t('在画廊中检索「{name}」', {name: escHtml(character.name)})}">${buttonIcon('search')}</button>
          <button type="button" class="btn btn-danger btn-icon character-card-delete" data-character-delete="${character.id}" title="${t('删除角色')}" aria-label="${t('删除角色')}">${buttonIcon('trash')}</button>
        </div>
      </div>
    `;
  }).join('') : (unverifiedCharactersOnly
    ? `<div class="character-library-empty"><span>${escHtml(t('当前没有待复核的角色，可选择角色后点击右侧「发现候选图」'))}</span></div>`
    : `<div class="character-library-empty"><span>${query ? t('未找到匹配的角色 "{query}"', {query: escHtml(query)}) : t('暂无角色')}</span><button class="btn character-library-empty-action" type="button" data-character-import-trigger>${t('导入角色')}</button><button class="btn character-library-empty-action" type="button" data-character-create-trigger>${t('新建角色')}</button></div>`);
  const unverifiedReferences = references.filter(reference => reference && reference.verified === false);
  const verifyAllBar = (selectedCharacterId && unverifiedReferences.length > 0) ? `
    <div class="character-reference-review-bar">
      <span>${escHtml(t('待复核参考图 {totals} 张', {totals: unverifiedReferences.length}))}</span>
      <button class="btn primary character-reference-verify-all" type="button" data-character-reference-verify-all="${selectedCharacterId}">${escHtml(t('全部通过'))}</button>
    </div>
  ` : '';
  const referenceCards = references.length ? verifyAllBar + references.map(reference => {
    const pathText = reference.file_path || reference.file_name || t('未绑定文件');
    const previewUrl = reference.has_image
      ? `/api/characters/${reference.character_id}/references/${reference.id}/image`
      : (reference.file_path
          ? (reference.media_type === 'video'
              ? API.videoFrameUrl(reference.file_path, characterReferencePreviewVersion(reference))
              : API.previewUrl(reference.file_path, characterReferencePreviewVersion(reference), 256))
          : '');
    const SOURCE_LABELS = {tag_single: '来自单角色作品', manual: '手动添加', cluster_verified: '来自聚类发现'};
    const MEDIA_LABELS = {image: '图片', video: '视频', text: '文本'};
    const sourceLabel = t(SOURCE_LABELS[reference.source_type] || reference.source_type || '未知来源');
    const mediaLabel = MEDIA_LABELS[reference.media_type] ? t(MEDIA_LABELS[reference.media_type]) : (reference.media_type || '');
    const rawDetail = `source_type=${reference.source_type || ''} media_type=${reference.media_type || ''}`;
    const detail = joinUiMeta([
      sourceLabel,
      mediaLabel,
      reference.file_size != null ? formatBytes(reference.file_size) : '',
    ]);
    const isUnverified = reference.verified === false;
    return `
      <div class="character-reference-card${isUnverified ? ' unverified' : ''}">
        <div class="character-reference-thumb">
          ${previewUrl ? `<img src="${escHtml(previewUrl)}" alt="" loading="lazy" decoding="async" onerror="this.closest('.character-reference-thumb').classList.add('failed')">` : '<span>无预览</span>'}
        </div>
        <div class="character-reference-detail">
          <div class="character-reference-head">
            <div title="${escHtml(rawDetail)}">
              <b>${escHtml(reference.character_name || '')}</b>
              ${isUnverified ? `<span class="badge warn">${escHtml(t('待复核'))}</span>` : ''}
              <span>${escHtml(detail)}</span>
            </div>
            <div class="character-reference-actions">
              ${isUnverified ? `<button class="btn primary character-reference-verify" type="button" data-character-reference-verify="${reference.id}" data-character-id="${reference.character_id}">${escHtml(t('通过'))}</button>` : ''}
              <button class="btn btn-danger character-reference-delete" type="button" data-character-reference-delete="${reference.id}" data-character-id="${reference.character_id}">${t('{buttonIcon}删除', {buttonIcon: buttonIcon('trash')})}</button>
            </div>
          </div>
          <div class="character-reference-path">
            <code title="${escHtml(reference.file_path || '')}">${escHtml(pathText)}</code>
          </div>
        </div>
      </div>
    `;
  }).join('') : `<div class="character-library-empty">${selectedCharacterId ? '该角色暂无参考图' : '请选择角色后查看参考图'}</div>`;

  renderCharacterImportJob(jobMarkup);
  setHtmlIfChanged(characterList, characterButtons);
  setHtmlIfChanged(referenceList, referenceCards);

  // P4: id and creation time live with the selected character's details, not
  // repeated on every card in the list.
  const selectedMeta = $('#characterLibrarySelectedMeta');
  if (selectedMeta) {
    const selectedSeries = selectedCharacter ? String(selectedCharacter.series || '').trim() : '';
    selectedMeta.textContent = selectedCharacter
      ? joinUiMeta([
          `#${selectedCharacter.id}`,
          selectedSeries,
          selectedCharacter.created_at ? `${t('创建于 {formatHealthTime}', {formatHealthTime: formatHealthTime(selectedCharacter.created_at)})}` : '',
        ])
      : '';
  }
  const editBtn = $('#characterEditBtn');
  const editBox = $('#characterEditBox');
  if (editBtn) {
    editBtn.disabled = !selectedCharacterId
      || isActionBusy('character-library-update', String(selectedCharacterId));
    editBtn.title = selectedCharacterId
      ? t('修改角色名称或所属作品')
      : t('先选择一个角色');
  }
  if (!selectedCharacterId && editBox) {
    editBox.hidden = true;
  }

  const rebuildBtn = $('#characterRebuildIndexBtn');
  if (rebuildBtn) {
    rebuildBtn.disabled = rebuildDisabled;
    rebuildBtn.title = '重建角色识别用的参考索引';
  }
  const referenceUploadBtn = $('#characterReferenceUploadBtn');
  if (referenceUploadBtn) {
    // Uploading needs a character to attach the photo to, and one upload at a
    // time: the embed is slow and the button is the only feedback there is.
    referenceUploadBtn.disabled = !selectedCharacterId
      || isActionBusy('character-reference-upload', '');
    referenceUploadBtn.title = selectedCharacterId
      ? '从本机选一张照片作为该角色的参考图'
      : '先选择一个角色';
  }
  const discoverCandidatesBtn = $('#characterDiscoverCandidatesBtn');
  if (discoverCandidatesBtn) {
    discoverCandidatesBtn.disabled = !selectedCharacterId
      || isActionBusy('character-discover-candidates', '');
    discoverCandidatesBtn.title = selectedCharacterId
      ? '从该角色的作品与相似未标图中发现候选参考图'
      : '先选择一个角色';
  }
  renderCharacterClusterPanel();
  applyCharacterLibraryMobileView();
}

// Surgical progress renderer for the 1s import poller: updates only the job
// status banner and import action busy controls without tearing down
// #characterList, #characterReferenceList, or #characterClusterList.
export function renderCharacterImportJob(jobMarkup = characterImportJobMarkup(state.characterImportJob)) {
  const jobContainer = $('#characterImportJobContainer');
  if (jobContainer) setHtmlIfChanged(jobContainer, jobMarkup);
  const currentArtistId = state.currentArtist ? Number(state.currentArtist.id) : null;
  const importBusy = characterImportJobBusy();
  const importCurrentDisabled = !currentArtistId || importBusy || isActionBusy('character-library-import', 'artist');
  const importAllDisabled = importBusy || isActionBusy('character-library-import', 'all');
  const importScopeSelect = $('#characterImportScopeSelect');
  if (importScopeSelect) {
    const artistOpt = importScopeSelect.querySelector ? importScopeSelect.querySelector('option[value="artist"]') : null;
    if (artistOpt) artistOpt.disabled = !currentArtistId;
    if (!currentArtistId && importScopeSelect.value !== 'all') {
      importScopeSelect.value = 'all';
    }
    importScopeSelect.disabled = importCurrentDisabled && importAllDisabled;
    importScopeSelect.title = currentArtistId ? `${t('当前画师：{state}', {state: state.currentArtist.name})}` : '先选择画师';
  }
  const importBtn = $('#characterImportBtn');
  if (importBtn) {
    const scope = importScopeSelect && importScopeSelect.value === 'all' ? 'all' : 'artist';
    importBtn.disabled = scope === 'artist' ? importCurrentDisabled : importAllDisabled;
    importBtn.title = scope === 'artist'
      ? (currentArtistId ? `${t('导入当前画师 {state}', {state: state.currentArtist.name})}` : '先选择画师')
      : '导入全库中符合条件的角色';
  }
}

function rememberCharacterImportJob(job) {
  state.characterImportJob = job && job.status ? job : null;
  if (state.characterLibrary) {
    state.characterLibrary.import_job = state.characterImportJob;
  }
  renderCharacterImportJob();
}

let characterImportPollInFlight = false;

// Stopping is also the view switcher's job, not only the poll's own exit paths:
// the interval is 1s and the panel is hidden once the operator leaves 角色, so
// it would otherwise keep hitting the jobs endpoint with nobody watching.
export function stopCharacterImportPolling() {
  if (!state.characterImportJobTimer) return;
  clearInterval(state.characterImportJobTimer);
  state.characterImportJobTimer = null;
}

function startCharacterImportPolling() {
  stopCharacterImportPolling();
  if (state.mode !== 'moves' || document.hidden) return;
  state.characterImportJobTimer = setInterval(pollCharacterImportJob, CHARACTER_IMPORT_POLL_MS);
}

async function pollCharacterImportJob() {
  if (state.mode !== 'moves' || document.hidden) {
    stopCharacterImportPolling();
    return;
  }
  if (characterImportPollInFlight) return;
  characterImportPollInFlight = true;
  try {
    const job = await API.get('/api/characters/import-from-tags/jobs/current');
    if (state.mode !== 'moves' || !state.characterImportJobTimer) return;
    state.characterImportPollFailures = 0;
    rememberCharacterImportJob(job);
    if (!job || !['pending', 'running'].includes(job.status)) {
      stopCharacterImportPolling();
      await finishCharacterImportJob(job);
    }
  } catch (e) {
    if (isAbortError(e)) return;
    if (state.mode !== 'moves' || !state.characterImportJobTimer) return;
    // 单次轮询失败不能让进度条冻结（导入仍在服务端跑）；保持轮询、
    // 每串失败只提示一次。永久停表会让 busy 状态过期，导入按钮变死键。
    state.characterImportPollFailures = (state.characterImportPollFailures || 0) + 1;
    if (state.characterImportPollFailures === 5) {
      toast('读取角色库导入进度失败：' + (e.message || e), 'error');
    }
  } finally {
    characterImportPollInFlight = false;
  }
}

async function finishCharacterImportJob(result) {
  if (!result || result.status === 'idle') return;
  if (result.job_id && state.characterImportFinishedJobId === result.job_id) return;
  if (result.job_id) state.characterImportFinishedJobId = result.job_id;
  state.characterSuggestionCache?.clear();
  if (Number(result.added || result.added_references || 0) === 0 && Number(result.failed || 0) > 0) {
    toast(characterImportFailureText(result), 'error');
  } else if (result.status === 'skipped') {
    toast(characterImportFailureText(result), 'error');
  } else if (result.status === 'cancelled') {
    toast('角色库导入已取消', 'error');
  } else if (result.status === 'failed') {
    toast(`${t('部分导入失败：成功 {result}，失败 {result2}', {result: result.added || result.added_references || 0, result2: result.failed || 0})}`, 'error');
  } else {
    toast(`${t('已导入 {result} 张参考图', {result: result.added || result.added_references || 0})}`, 'success');
  }
  const importedCharacterId = characterIdFromImportResult(result);
  await loadCharacterLibrary({characterId: importedCharacterId || state.characterLibrarySelectedCharacterId});
}

export async function importCharacterLibraryReferences(payload) {
  const busyScope = payload.scope || '';
  if (isActionBusy('character-library-import', busyScope)) return;
  if (characterImportJobBusy()) {
    // 轮询可能已中断（切页、定时器丢失）而任务在服务端已跑完或仍在跑：
    // 先重读任务状态再决定，避免用过期 busy 把按钮永久锁死。
    try {
      rememberCharacterImportJob(await API.get('/api/characters/import-from-tags/jobs/current'));
    } catch (e) {
      if (isAbortError(e)) return;
    }
  }
  if (characterImportJobBusy()) {
    toast('已有角色库导入任务在运行', 'error');
    startCharacterImportPolling();
    return;
  }
  setActionBusy('character-library-import', busyScope, true);
  try {
    const result = await API.postJson('/api/characters/import-from-tags/jobs', payload.body || {}, {timeoutMs: 600000});
    rememberCharacterImportJob(result);
    if (result && result.busy) {
      toast('已有角色库导入任务在运行', 'error');
      startCharacterImportPolling();
    } else if (result && result.status && !['pending', 'running'].includes(result.status)) {
      await finishCharacterImportJob(result);
    } else {
      toast('角色库导入已开始', 'success');
      startCharacterImportPolling();
    }
  } catch (e) {
    toast('导入角色失败：' + (e.message || e), 'error');
  } finally {
    setActionBusy('character-library-import', busyScope, false);
    renderCharacterImportJob();
  }
}

export async function cancelCharacterImportJob(jobId) {
  if (!jobId || isActionBusy('character-library-import-cancel', jobId)) return;
  setActionBusy('character-library-import-cancel', jobId, true);
  try {
    const result = await API.post(`/api/characters/import-from-tags/jobs/${jobId}/cancel`);
    rememberCharacterImportJob(result);
  } catch (e) {
    toast('取消角色库导入失败：' + (e.message || e), 'error');
  } finally {
    setActionBusy('character-library-import-cancel', jobId, false);
    renderCharacterImportJob();
  }
}

export async function deleteCharacterReference(characterId, referenceId) {
  if (!characterId || !referenceId) return;
  if (isActionBusy('character-library-delete', `${characterId}:${referenceId}`)) return;
  if (!confirm(t('确定要移除此参考图片吗？'))) return;
  setActionBusy('character-library-delete', `${characterId}:${referenceId}`, true);
  try {
    await API.del(`/api/characters/${characterId}/references/${referenceId}`);
    state.characterSuggestionCache?.clear();
    toast('参考图已删除', 'success');
    await loadCharacterLibrary({characterId});
  } catch (e) {
    toast('删除参考图失败：' + (e.message || e), 'error');
  } finally {
    setActionBusy('character-library-delete', `${characterId}:${referenceId}`, false);
  }
}

export async function verifyCharacterReference(characterId, referenceId) {
  if (!characterId || !referenceId) return;
  if (isActionBusy('character-library-verify', `${characterId}:${referenceId}`)) return;
  setActionBusy('character-library-verify', `${characterId}:${referenceId}`, true);
  try {
    await API.post(`/api/characters/${characterId}/references/${referenceId}/verify`);
    state.characterSuggestionCache?.clear();
    toast('参考图已通过复核', 'success');
    await loadCharacterLibrary({characterId});
  } catch (e) {
    toast('复核参考图失败：' + (e.message || e), 'error');
  } finally {
    setActionBusy('character-library-verify', `${characterId}:${referenceId}`, false);
  }
}

export async function verifyAllCharacterReferences(characterId) {
  if (!characterId) return;
  if (isActionBusy('character-library-verify-all', String(characterId))) return;
  setActionBusy('character-library-verify-all', String(characterId), true);
  try {
    const res = await API.post(`/api/characters/${characterId}/references/verify-all`);
    state.characterSuggestionCache?.clear();
    toast(t('已通过 {totals} 张参考图', {totals: Number(res?.verified || 0)}), 'success');
    await loadCharacterLibrary({characterId});
  } catch (e) {
    toast('批量复核参考图失败：' + (e.message || e), 'error');
  } finally {
    setActionBusy('character-library-verify-all', String(characterId), false);
  }
}

export async function discoverCharacterReferenceCandidates(characterId) {
  if (!characterId) {
    toast('请先选择角色', 'error');
    return;
  }
  if (isActionBusy('character-discover-candidates', '')) return;
  setActionBusy('character-discover-candidates', '', true);
  renderCharacterLibrary();
  try {
    const res = await API.post(`/api/characters/${characterId}/references/discover-candidates`, undefined, {timeoutMs: 120000});
    const added = Number(res?.added || 0);
    if (added > 0) {
      toast(t('已发现 {totals} 张候选参考图，请复核', {totals: added}), 'success');
    } else {
      toast(t('未发现新的候选参考图'), 'info');
    }
    await loadCharacterLibrary({characterId});
  } catch (e) {
    toast('发现候选参考图失败：' + (e.message || e), 'error');
  } finally {
    setActionBusy('character-discover-candidates', '', false);
    renderCharacterLibrary();
  }
}

// Manual reference photo (参考图 → 添加照片). The picked File goes up as the raw
// request body; the server sniffs the image type, so nothing here has to be
// encoded or declared. Mirrors deleteCharacterReference: busy guard, toast,
// then reload the library so the new card appears.
export async function uploadCharacterReference(characterId, file) {
  if (!characterId || !file) return;
  if (isActionBusy('character-reference-upload', '')) return;
  setActionBusy('character-reference-upload', '', true);
  renderCharacterLibrary();
  try {
    await API.postFile(`/api/characters/${characterId}/references/upload`, file);
    state.characterSuggestionCache?.clear();
    toast('参考图已添加', 'success');
    await loadCharacterLibrary({characterId});
  } catch (e) {
    toast('添加参考图失败：' + (e.message || e), 'error');
  } finally {
    setActionBusy('character-reference-upload', '', false);
    renderCharacterLibrary();
  }
}

export async function deleteCharacter(characterId) {
  if (!characterId) return;
  if (isActionBusy('character-library-character-delete', characterId)) return;
  if (!confirm(t('确定删除该角色及其全部参考图记录？不会删除原图片。再次导入，或启用后台导入后，可能重新建立。'))) return;
  setActionBusy('character-library-character-delete', characterId, true);
  try {
    await API.del(`/api/characters/${characterId}`);
    state.characterSuggestionCache?.clear();
    toast('角色已删除', 'success');
    const nextCharacterId = Number(state.characterLibrarySelectedCharacterId) === Number(characterId) ? null : state.characterLibrarySelectedCharacterId;
    await loadCharacterLibrary({characterId: nextCharacterId});
    // The deleted character left the reference view: go back to the list so the
    // mobile view never keeps an empty zone with no selection.
    if (nextCharacterId == null && characterLibraryIsMobileView()) {
      setCharacterLibraryMobileView('characters');
    }
  } catch (e) {
    toast('删除角色失败：' + (e.message || e), 'error');
  } finally {
    setActionBusy('character-library-character-delete', characterId, false);
  }
}

export async function rebuildCharacterIndex() {
  if (isActionBusy('character-library-rebuild')) return;
  setActionBusy('character-library-rebuild', '', true);
  try {
    const result = await API.post('/api/admin/rebuild-character-index', undefined, {timeoutMs: 600000});
    state.characterSuggestionCache?.clear();
    // The Rust runtime reports reference_count; the legacy runtime reports
    // vector_count. Whichever is present is the number of linked references.
    const referenceTotal = Number(result.reference_count ?? result.vector_count ?? 0);
    const text = result.ok ? `${t('角色参考已刷新：{referenceTotal} 条', {referenceTotal: referenceTotal})}` : (result.reason || '刷新失败');
    toast(text, result.ok ? 'success' : 'error');
    await loadCharacterLibrary({characterId: state.characterLibrarySelectedCharacterId});
  } catch (e) {
    toast('刷新角色参考失败：' + (e.message || e), 'error');
  } finally {
    setActionBusy('character-library-rebuild', '', false);
  }
}

export async function createCharacter(name, series = '') {
  const cleanName = String(name || '').trim();
  const cleanSeries = String(series || '').trim();
  if (!cleanName) {
    toast('请输入角色名称', 'warning');
    return null;
  }
  try {
    const payload = cleanSeries ? { name: cleanName, series: cleanSeries } : { name: cleanName };
    const result = await API.postJson('/api/characters', payload);
    const characterId = result && (result.id || result.character_id);
    toast(`${t('已创建角色「{cleanName}」', {cleanName: cleanName})}`);
    await loadCharacterLibrary({ characterId });
    return result;
  } catch (err) {
    toast(err && err.message ? err.message : '创建角色失败', 'error');
    return null;
  }
}

export async function updateCharacter(characterId, { name, series } = {}) {
  const id = Number(characterId);
  if (!id) return null;
  const cleanName = String(name ?? '').trim();
  const cleanSeries = String(series ?? '').trim();
  if (!cleanName) {
    toast(t('请输入角色名称'), 'warning');
    return null;
  }
  const busyId = String(id);
  if (isActionBusy('character-library-update', busyId)) return null;
  setActionBusy('character-library-update', busyId, true);
  renderCharacterLibrary();
  try {
    const result = await API.putJson(`/api/characters/${id}`, {
      name: cleanName,
      series: cleanSeries,
    });
    state.characterSuggestionCache?.clear();
    toast(t('角色信息已更新'), 'success');
    await loadCharacterLibrary({ characterId: id });
    return result;
  } catch (err) {
    toast(t('更新角色失败：{reason}', {reason: err && err.message ? err.message : String(err)}), 'error');
    return null;
  } finally {
    setActionBusy('character-library-update', busyId, false);
    renderCharacterLibrary();
  }
}

function knownSeriesForCharacterName(name) {
  const clean = String(name || '').trim().toLowerCase();
  if (!clean) return '';
  const characters = state.characterLibrary?.summary?.characters || [];
  const found = characters.find(c => String(c.name || '').trim().toLowerCase() === clean);
  return found && found.series ? String(found.series).trim() : '';
}

function clusterDraftOf(clusterId) {
  const drafts = state.characterClusterDrafts || {};
  const existing = drafts[String(clusterId)];
  return {
    verdict: existing?.verdict || 'CONFIRMED_CANON',
    name: existing?.name || '',
    series: existing?.series || '',
    matchedTextHint: existing?.matchedTextHint || '',
    isMultiShot: Boolean(existing?.isMultiShot),
  };
}

export function updateCharacterClusterDraft(clusterId, patch = {}) {
  const key = String(clusterId);
  const current = clusterDraftOf(key);
  const next = {...current, ...patch};
  if (patch.name !== undefined && !next.series) {
    const first = String(next.name).split(/[,，、]/)[0] || '';
    const inferredSeries = knownSeriesForCharacterName(first);
    if (inferredSeries) {
      next.series = inferredSeries;
      const seriesInput = $('#characterClusterList')?.querySelector?.(`[data-cluster-series="${key}"]`);
      if (seriesInput && !seriesInput.value) seriesInput.value = inferredSeries;
    }
  }
  state.characterClusterDrafts = {
    ...(state.characterClusterDrafts || {}),
    [key]: next,
  };
  const commitAllBtn = $('#characterClusterCommitAllBtn');
  if (commitAllBtn) {
    const clusters = state.characterClusterDiscovery?.clusters || [];
    const readyCount = clusters.filter(c => {
      const d = clusterDraftOf(c.cluster_id);
      return d.verdict !== 'UNKNOWN_CLUSTER' && String(d.name || '').trim().length > 0;
    }).length;
    commitAllBtn.hidden = readyCount === 0;
    commitAllBtn.disabled = isActionBusy('character-cluster-commit', 'all');
    commitAllBtn.textContent = readyCount > 0
      ? t('提交已填簇 ({count})', {count: readyCount})
      : t('提交已填簇');
  }
}

export function applyCharacterClusterHint(clusterId, hintName, matchedTextHint = '') {
  const cleanHint = String(hintName || '').trim();
  if (!cleanHint) return;
  const draft = clusterDraftOf(clusterId);
  const inferredSeries = draft.series || knownSeriesForCharacterName(cleanHint);
  updateCharacterClusterDraft(clusterId, {
    name: cleanHint,
    series: inferredSeries,
    matchedTextHint: matchedTextHint ? String(matchedTextHint).trim() : draft.matchedTextHint,
    verdict: draft.verdict === 'UNKNOWN_CLUSTER' ? 'CONFIRMED_CANON' : draft.verdict,
  });
  renderCharacterClusterPanel();
}

export const CHARACTER_CLUSTER_FOLD_THRESHOLD = 6;

export const characterClusterArtistCombobox = createArtistSelectCombobox({
  inputSelector: '#characterClusterArtistInput',
  selectSelector: '#characterClusterArtistSelect',
  listboxSelector: '#characterClusterArtistListbox',
  comboSelector: '#characterClusterArtistCombo',
  getArtists: () => state.artists,
  onPick: val => {
    state.characterClusterArtistId = Number(val || 0) || null;
    state.characterClustersExpanded = false;
    renderCharacterClusterPanel();
  },
  idPrefix: 'character-cluster-artist-option-',
});

export function bindCharacterClusterArtistCombo() {
  characterClusterArtistCombobox.bind();
}

export function closeCharacterClusterArtistComboIfOutside(target) {
  characterClusterArtistCombobox.closeIfOutside(target);
}

export function toggleCharacterClustersFold() {
  state.characterClustersExpanded = !state.characterClustersExpanded;
  renderCharacterClusterPanel();
}

export function renderCharacterClusterPanel() {
  const selectEl = $('#characterClusterArtistSelect');
  const discoverBtn = $('#characterClusterDiscoverBtn');
  const nextBatchBtn = $('#characterClusterNextBatchBtn');
  const commitAllBtn = $('#characterClusterCommitAllBtn');
  const summaryEl = $('#characterClusterSummary');
  const prefilterEl = $('#characterClusterPrefilter');
  const listEl = $('#characterClusterList');
  const foldWrap = $('#characterClustersFoldWrap');
  const foldBtn = $('#characterClustersFoldBtn');
  if (!summaryEl || !listEl) return;

  const artists = Array.isArray(state.artists) ? state.artists : [];
  let selectedArtistId = state.characterClusterArtistId != null
    ? Number(state.characterClusterArtistId)
    : (state.currentArtist ? Number(state.currentArtist.id) : null);
  if (selectedArtistId && artists.length > 0 && !artists.some(a => Number(a.id) === selectedArtistId)) {
    selectedArtistId = state.currentArtist ? Number(state.currentArtist.id) : null;
  }
  if (selectEl) {
    const opts = [`<option value="">${escHtml(t('选择画师'))}</option>`];
    artists.forEach(a => {
      if (!a || !a.id) return;
      opts.push(`<option value="${Number(a.id)}" data-i18n-skip>${escHtml(a.name || String(a.id))}</option>`);
    });
    const nextValue = selectedArtistId ? String(selectedArtistId) : '';
    setHtmlIfChanged(selectEl, opts.join(''));
    if (selectEl.value !== nextValue) selectEl.value = nextValue;
    selectEl.disabled = Boolean(state.characterClusterLoading) || isActionBusy('character-cluster-discover', '');
  }
  characterClusterArtistCombobox.bind();
  characterClusterArtistCombobox.sync();

  const discovering = Boolean(state.characterClusterLoading) || isActionBusy('character-cluster-discover', '');
  if (discoverBtn) {
    discoverBtn.disabled = discovering || !selectedArtistId;
    discoverBtn.textContent = discovering ? t('分析中') : t('发现角色簇');
  }

  const rawDiscovery = state.characterClusterDiscovery;
  const discovery = rawDiscovery && selectedArtistId && Number(rawDiscovery.artist_id) === Number(selectedArtistId)
    ? rawDiscovery
    : null;
  if (!discovery) {
    summaryEl.textContent = discovering
      ? t('正在提取特征并聚类未整理作品，请稍候')
      : t('选择画师后点击「发现角色簇」开始分析');
    if (prefilterEl) {
      prefilterEl.hidden = true;
      prefilterEl.replaceChildren();
      invalidateRenderedHtml(prefilterEl);
    }
    if (nextBatchBtn) nextBatchBtn.hidden = true;
    if (commitAllBtn) commitAllBtn.hidden = true;
    if (foldWrap) foldWrap.hidden = true;
    listEl.replaceChildren();
    invalidateRenderedHtml(listEl);
    return;
  }

  const clusters = Array.isArray(discovery.clusters) ? discovery.clusters : [];
  const prefilter = Array.isArray(discovery.prefilter_candidates) ? discovery.prefilter_candidates : [];
  const batchCount = Number(discovery.total_unorganized_items || 0);
  const artistTotal = Number(discovery.total_artist_unorganized || 0);
  const nextAfterItemId = Number(discovery.next_after_item_id || 0);
  const hasNextBatch = Boolean(discovery.truncated) && nextAfterItemId > 0;
  const summaryParts = [
    discovery.artist_name ? String(discovery.artist_name) : '',
    artistTotal > batchCount
      ? t('本批 {count} / 共 {total} 张', {count: batchCount, total: artistTotal})
      : t('未整理 {count} 张', {count: batchCount}),
    t('角色簇 {count} 组', {count: clusters.length}),
    t('离散 {count} 张', {count: Number(discovery.unclustered_noise_count || 0)}),
  ];
  if (prefilter.length > 0) {
    summaryParts.push(t('高置信已知角色 {count} 张', {count: prefilter.length}));
  }
  if (discovery.truncated) {
    summaryParts.push(t('已按上限截断'));
  }
  summaryEl.textContent = joinUiMeta(summaryParts);
  if (nextBatchBtn) {
    nextBatchBtn.hidden = !hasNextBatch;
    nextBatchBtn.disabled = discovering;
  }

  if (prefilterEl) {
    if (prefilter.length > 0) {
      const byChar = new Map();
      prefilter.forEach(item => {
        const cname = String(item?.character_name || '').trim();
        if (!cname) return;
        byChar.set(cname, (byChar.get(cname) || 0) + 1);
      });
      const chips = Array.from(byChar.entries()).map(([cname, cnt]) => (
        `<span class="badge character-series-badge" data-i18n-skip>${escHtml(`${cname} × ${cnt}`)}</span>`
      )).join('');
      const applyBusy = isActionBusy('character-cluster-prefilter', '');
      prefilterEl.hidden = false;
      setHtmlIfChanged(prefilterEl, `
        <div class="character-cluster-prefilter-bar">
          <div class="character-cluster-prefilter-info">
            <b>${escHtml(t('已知角色高置信匹配 ({count} 张)', {count: prefilter.length}))}</b>
            <div class="character-cluster-chips">${chips}</div>
          </div>
          <button type="button" class="btn btn-ops" data-cluster-apply-prefilter ${applyBusy ? 'disabled' : ''}>${escHtml(t('应用预筛标签'))}</button>
        </div>
      `);
    } else {
      prefilterEl.hidden = true;
      prefilterEl.replaceChildren();
      invalidateRenderedHtml(prefilterEl);
    }
  }

  const readyCount = clusters.filter(c => {
    const d = clusterDraftOf(c.cluster_id);
    return d.verdict !== 'UNKNOWN_CLUSTER' && String(d.name || '').trim().length > 0;
  }).length;
  if (commitAllBtn) {
    commitAllBtn.hidden = readyCount === 0;
    commitAllBtn.disabled = isActionBusy('character-cluster-commit', 'all');
    commitAllBtn.textContent = readyCount > 0
      ? t('提交已填簇 ({count})', {count: readyCount})
      : t('提交已填簇');
  }

  if (!clusters.length) {
    setHtmlIfChanged(listEl, `<div class="character-library-empty">${escHtml(t('未发现待标注的角色簇'))}</div>`);
    if (foldWrap) foldWrap.hidden = true;
    return;
  }

  const shouldFold = clusters.length > CHARACTER_CLUSTER_FOLD_THRESHOLD;
  const isExpanded = Boolean(state.characterClustersExpanded);
  let visibleClusters = clusters;
  if (shouldFold && !isExpanded) {
    const headSlice = clusters.slice(0, CHARACTER_CLUSTER_FOLD_THRESHOLD);
    const headIds = new Set(headSlice.map(c => Number(c.cluster_id)));
    const editedTail = clusters.slice(CHARACTER_CLUSTER_FOLD_THRESHOLD).filter(c => {
      if (headIds.has(Number(c.cluster_id))) return false;
      const d = clusterDraftOf(c.cluster_id);
      return String(d.name || '').trim().length > 0;
    });
    visibleClusters = [...headSlice, ...editedTail];
  }
  if (foldWrap && foldBtn) {
    if (shouldFold) {
      foldWrap.hidden = false;
      const hiddenCount = Math.max(0, clusters.length - (isExpanded ? CHARACTER_CLUSTER_FOLD_THRESHOLD : visibleClusters.length));
      foldBtn.setAttribute?.('aria-expanded', isExpanded ? 'true' : 'false');
      foldBtn.textContent = isExpanded
        ? t('收起')
        : `${t('展开剩余 {hiddenCount} 组角色簇', {hiddenCount})}`;
    } else {
      foldWrap.hidden = true;
    }
  }

  const clusterOrderById = new Map();
  clusters.forEach((c, idx) => {
    clusterOrderById.set(Number(c.cluster_id), idx + 1);
  });

  setHtmlIfChanged(listEl, visibleClusters.map((cluster, idx) => {
    const cid = Number(cluster.cluster_id);
    const displayNo = clusterOrderById.get(cid) || (idx + 1);
    const draft = clusterDraftOf(cid);
    const samples = Array.isArray(cluster.representative_samples) ? cluster.representative_samples : [];
    const simPct = Math.round(Number(cluster.mean_similarity || 0) * 100);
    const textHints = Array.isArray(cluster.text_hints) ? cluster.text_hints.slice(0, 12) : [];
    const ccipHint = cluster.ccip_hint && typeof cluster.ccip_hint === 'object' ? cluster.ccip_hint : null;
    const ccipName = ccipHint ? String(ccipHint.character_name || ccipHint.top_character || '').trim() : '';
    const ccipScore = ccipHint ? Math.round(Number(ccipHint.score || ccipHint.top_score || 0) * 100) : 0;
    const busyOne = isActionBusy('character-cluster-commit', String(cid)) || isActionBusy('character-cluster-commit', 'all');

    const thumbsHtml = samples.map(sample => {
      const roleLabel = sample.role === 'diverse' ? t('差异图') : t('中心图');
      return `
        <div class="character-cluster-thumb">
          <img src="${escHtml(sample.preview_url || '')}" alt="" loading="lazy" decoding="async" onerror="this.closest('.character-cluster-thumb').classList.add('failed')">
          <span class="character-cluster-thumb-role">${escHtml(roleLabel)}</span>
        </div>
      `;
    }).join('');

    const hintButtons = [];
    if (ccipName) {
      hintButtons.push(
        `<button type="button" class="btn btn-ghost btn-sm character-cluster-hint-chip ccip" data-cluster-hint-cluster="${cid}" data-cluster-hint-name="${escHtml(ccipName)}" data-i18n-skip>${escHtml(`${ccipName} (${ccipScore}%)`)}</button>`
      );
    }
    textHints.forEach(hint => {
      const clean = String(hint || '').trim();
      if (!clean) return;
      hintButtons.push(
        `<button type="button" class="btn btn-ghost btn-sm character-cluster-hint-chip" data-cluster-hint-cluster="${cid}" data-cluster-hint-name="${escHtml(clean)}" data-cluster-matched-hint="${escHtml(clean)}" data-i18n-skip>${escHtml(clean)}</button>`
      );
    });

    return `
      <div class="character-cluster-card" data-cluster-card="${cid}">
        <div class="character-cluster-thumbs">${thumbsHtml}</div>
        <div class="character-cluster-body">
          <div class="character-cluster-head">
            <b>${escHtml(t('簇 #{id}（{count} 张）', {id: displayNo, count: Number(cluster.size || 0)}))}</b>
            <span class="health-subtitle">${escHtml(t('相似度 {pct}%', {pct: simPct}))}</span>
          </div>
          ${hintButtons.length ? `<div class="character-cluster-chips">${hintButtons.join('')}</div>` : ''}
          <div class="character-cluster-controls">
            <select data-cluster-verdict="${cid}" aria-label="${escHtml(t('角色类型'))}">
              <option value="CONFIRMED_CANON"${draft.verdict === 'CONFIRMED_CANON' ? ' selected' : ''}>${escHtml(t('版权角色'))}</option>
              <option value="ORIGINAL_CHARACTER"${draft.verdict === 'ORIGINAL_CHARACTER' ? ' selected' : ''}>${escHtml(t('画师原创'))}</option>
              <option value="UNKNOWN_CLUSTER"${draft.verdict === 'UNKNOWN_CLUSTER' ? ' selected' : ''}>${escHtml(t('暂不处理'))}</option>
            </select>
            <input type="text" maxlength="100" data-cluster-name="${cid}" placeholder="${escHtml(t('角色名称（多个用逗号分隔）'))}" value="${escHtml(draft.name)}" ${draft.verdict === 'UNKNOWN_CLUSTER' ? 'disabled' : ''}>
            <input type="text" maxlength="120" data-cluster-series="${cid}" placeholder="${escHtml(t('所属作品（可选）'))}" value="${escHtml(draft.series)}" ${draft.verdict !== 'CONFIRMED_CANON' ? 'disabled' : ''}>
            <label class="character-cluster-check">
              <input type="checkbox" data-cluster-multi="${cid}" ${draft.isMultiShot ? 'checked' : ''} ${draft.verdict === 'UNKNOWN_CLUSTER' ? 'disabled' : ''}>
              <span>${escHtml(t('多人同框'))}</span>
            </label>
            <button type="button" class="btn btn-ops" data-cluster-commit-one="${cid}" ${busyOne ? 'disabled' : ''}>${escHtml(draft.verdict === 'UNKNOWN_CLUSTER' ? t('跳过本簇') : t('提交本簇'))}</button>
          </div>
        </div>
      </div>
    `;
  }).join(''));
}

export async function discoverCharacterClusters(rawArtistId, options = {}) {
  const artistId = Number(rawArtistId || state.characterClusterArtistId || state.currentArtist?.id || 0);
  if (!artistId) {
    toast(t('请先选择画师'), 'warning');
    return null;
  }
  if (isActionBusy('character-cluster-discover', '')) return null;
  const afterItemId = Number(options?.afterItemId || 0);
  state.characterClusterArtistId = artistId;
  state.characterClusterLoading = true;
  setActionBusy('character-cluster-discover', '', true);
  const seq = nextRequestSeq('characterClusterDiscoverSeq');
  renderCharacterClusterPanel();
  try {
    const payload = { artist_id: artistId };
    if (afterItemId > 0) payload.after_item_id = afterItemId;
    const result = await API.postJson(
      '/api/characters/clusters/discover',
      payload,
      { timeoutMs: 180000 }
    );
    if (!isCurrentRequestSeq('characterClusterDiscoverSeq', seq)) return null;
    state.characterClusterDiscovery = result;
    state.characterClusterDrafts = {};
    const clusterCount = Array.isArray(result?.clusters) ? result.clusters.length : 0;
    const preCount = Array.isArray(result?.prefilter_candidates) ? result.prefilter_candidates.length : 0;
    toast(t('发现 {clusters} 个角色簇，{prefilter} 张已知角色匹配', {clusters: clusterCount, prefilter: preCount}), 'success');
    return result;
  } catch (err) {
    if (isAbortError(err)) return null;
    toast(t('角色聚类发现失败：{reason}', {reason: err && err.message ? err.message : String(err)}), 'error');
    return null;
  } finally {
    if (isCurrentRequestSeq('characterClusterDiscoverSeq', seq)) {
      state.characterClusterLoading = false;
    }
    setActionBusy('character-cluster-discover', '', false);
    renderCharacterClusterPanel();
  }
}

export async function applyCharacterClusterPrefilter() {
  const discovery = state.characterClusterDiscovery;
  const candidates = Array.isArray(discovery?.prefilter_candidates) ? discovery.prefilter_candidates : [];
  if (!candidates.length) return;
  if (isActionBusy('character-cluster-prefilter', '')) return;
  setActionBusy('character-cluster-prefilter', '', true);
  renderCharacterClusterPanel();
  try {
    const groups = new Map();
    candidates.forEach(c => {
      const itemId = Number(c?.item_id);
      const name = String(c?.character_name || '').trim();
      if (!itemId || !name) return;
      if (!groups.has(name)) groups.set(name, []);
      groups.get(name).push(itemId);
    });
    let taggedTotal = 0;
    for (const [name, itemIds] of groups.entries()) {
      const res = await API.putJson('/api/items/tags-by-name', {
        item_ids: itemIds,
        tag_names: [name],
        mode: 'add',
      }, { timeoutMs: 60000 });
      const changed = Array.isArray(res?.changed_item_ids) ? res.changed_item_ids.length : itemIds.length;
      taggedTotal += changed;
    }
    if (state.characterClusterDiscovery === discovery) {
      state.characterClusterDiscovery = {
        ...discovery,
        prefilter_candidates: [],
        pre_filter_candidates_count: 0,
      };
    }
    toast(t('已标注 {count} 张已知角色作品', {count: taggedTotal}), 'success');
    await loadCharacterLibrary({characterId: state.characterLibrarySelectedCharacterId});
  } catch (err) {
    toast(t('应用预筛标签失败：{reason}', {reason: err && err.message ? err.message : String(err)}), 'error');
  } finally {
    setActionBusy('character-cluster-prefilter', '', false);
    renderCharacterClusterPanel();
  }
}

export async function commitCharacterClusterDecisions(onlyClusterIds = null) {
  const discovery = state.characterClusterDiscovery;
  const artistId = Number(discovery?.artist_id || state.characterClusterArtistId || 0);
  if (!discovery || !artistId) return null;
  const clusters = Array.isArray(discovery.clusters) ? discovery.clusters : [];
  const targetSet = Array.isArray(onlyClusterIds) && onlyClusterIds.length
    ? new Set(onlyClusterIds.map(id => Number(id)))
    : null;
  const targetClusters = targetSet
    ? clusters.filter(c => targetSet.has(Number(c.cluster_id)))
    : clusters.filter(c => {
        const d = clusterDraftOf(c.cluster_id);
        return d.verdict !== 'UNKNOWN_CLUSTER' && String(d.name || '').trim().length > 0;
      });
  if (!targetClusters.length) {
    toast(t('请先填写角色名称'), 'warning');
    return null;
  }

  // Handle single-cluster local skip cleanly
  if (targetClusters.length === 1 && clusterDraftOf(targetClusters[0].cluster_id).verdict === 'UNKNOWN_CLUSTER') {
    const skipId = Number(targetClusters[0].cluster_id);
    state.characterClusterDiscovery = {
      ...discovery,
      clusters: clusters.filter(c => Number(c.cluster_id) !== skipId),
    };
    renderCharacterClusterPanel();
    return {skipped: true};
  }

  const decisions = [];
  for (const cluster of targetClusters) {
    const cid = Number(cluster.cluster_id);
    const draft = clusterDraftOf(cid);
    if (draft.verdict === 'UNKNOWN_CLUSTER') continue;
    const names = String(draft.name || '')
      .split(/[,，、]/)
      .map(s => s.trim())
      .filter(Boolean);
    if (!names.length) {
      toast(t('请输入角色名称'), 'warning');
      return null;
    }
    const cleanSeries = draft.verdict === 'CONFIRMED_CANON' ? String(draft.series || '').trim() : '';
    const textHints = Array.isArray(cluster.text_hints) ? cluster.text_hints : [];
    const primaryLower = names[0].toLowerCase();
    const autoHint = textHints.find(h => String(h || '').trim().toLowerCase() === primaryLower) || '';
    const matchedHint = (draft.matchedTextHint && String(draft.matchedTextHint).trim().toLowerCase() === primaryLower)
      ? String(draft.matchedTextHint).trim()
      : autoHint;
    decisions.push({
      cluster_id: cid,
      item_ids: Array.isArray(cluster.item_ids) ? cluster.item_ids : [],
      verdict: draft.verdict,
      matched_text_hint: matchedHint || null,
      is_multi_character_shot: Boolean(draft.isMultiShot || names.length > 1),
      characters: names.map((n, idx) => ({
        name: n,
        series: idx === 0 && cleanSeries ? cleanSeries : null,
      })),
    });
  }
  if (!decisions.length) return null;

  const busyKey = targetSet && targetClusters.length === 1 ? String(targetClusters[0].cluster_id) : 'all';
  if (isActionBusy('character-cluster-commit', busyKey)) return null;
  setActionBusy('character-cluster-commit', busyKey, true);
  renderCharacterClusterPanel();
  try {
    const commitPayload = {
      artist_id: artistId,
      decisions,
    };
    const afterItemId = Number(discovery.after_item_id || 0);
    if (afterItemId > 0) commitPayload.after_item_id = afterItemId;
    const res = await API.postJson('/api/characters/clusters/commit', commitPayload, { timeoutMs: 120000 });
    const results = Array.isArray(res?.results) ? res.results : [];
    const committedIds = new Set(
      results
        .filter(r => r && (r.status === 'applied' || r.status === 'needs_review' || r.status === 'skipped'))
        .map(r => Number(r.cluster_id))
    );
    const needsReviewCount = results.filter(r => r && r.status === 'needs_review').length;
    const rejected = results.filter(r => r && r.status === 'rejected');
    if (committedIds.size > 0 && state.characterClusterDiscovery === discovery) {
      state.characterClusterDiscovery = {
        ...discovery,
        clusters: clusters.filter(c => !committedIds.has(Number(c.cluster_id))),
      };
    }
    state.characterSuggestionCache?.clear();
    if (rejected.length > 0 && committedIds.size === 0) {
      toast(t('提交未生效：{reason}', {reason: rejected[0].reason || 'rejected'}), 'error');
    } else if (needsReviewCount > 0) {
      toast(t('已提交 {count} 个角色簇（参考图已加入待复核）', {count: committedIds.size}), 'success');
    } else {
      toast(t('已提交 {count} 个角色簇', {count: committedIds.size}), 'success');
    }
    await loadCharacterLibrary({characterId: state.characterLibrarySelectedCharacterId});
    return res;
  } catch (err) {
    toast(t('提交角色聚类失败：{reason}', {reason: err && err.message ? err.message : String(err)}), 'error');
    return null;
  } finally {
    setActionBusy('character-cluster-commit', busyKey, false);
    renderCharacterClusterPanel();
  }
}
