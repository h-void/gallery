// Maintenance characters: built characters, reference images, import job
// poller, and artist character-cluster discovery workbench.

import { API } from '../../api.js';
import { state, nextRequestSeq, isCurrentRequestSeq, isActionBusy } from '../../store.js';
import {
  $, escHtml, joinUiMeta, formatBytes, formatHealthTime,
  buttonIcon, isAbortError, searchableTextMatches,
} from '../../utils.js';
import { toast } from '../../logging.js';
import { t } from '../../i18n.js';
import { createArtistSelectCombobox } from '../../combobox.js';
import { setHtmlIfChanged, invalidateRenderedHtml } from './index.js';
import {
  runBusyAction, createFoldableList, errMsg, fetchOpts,
  setElText, setElHidden, setPressed, htmlEmpty, htmlBtn, htmlArtistOpts,
} from './shared.js';

const CHARACTER_IMPORT_POLL_MS = 1000;
const CHARACTER_LIBRARY_VIEWS = ['characters', 'references'];
const ACTIVE_IMPORT_STATUSES = ['pending', 'running'];
const SOURCE_LABELS = { tag_single: '来自单角色作品', manual: '手动添加', cluster_verified: '来自聚类发现' };
const MEDIA_LABELS = { image: '图片', video: '视频', text: '文本' };
const IMPORT_JOB_LABELS = {
  pending: '等待导入', running: '正在导入', completed: '导入完成', failed: '导入失败', cancelled: '已取消',
};
const CLUSTER_VERDICTS = [
  ['CONFIRMED_CANON', '版权角色'],
  ['ORIGINAL_CHARACTER', '画师原创'],
  ['UNKNOWN_CLUSTER', '暂不处理'],
];

let pendingCharacterListScroll = 0;
let unverifiedCharactersOnly = false;
let characterImportPollInFlight = false;

const characterLibraryIsMobileView = () => (
  typeof window !== 'undefined'
  && typeof window.matchMedia === 'function'
  && window.matchMedia('(max-width:768px)').matches
);

function characterLibraryScrollContainer() {
  const list = $('#characterList');
  if (!list || typeof window === 'undefined') return null;
  for (let node = list.parentElement; node; node = node.parentElement) {
    const oy = window.getComputedStyle?.(node)?.overflowY || '';
    if ((oy === 'auto' || oy === 'scroll') && node.scrollHeight > node.clientHeight) return node;
  }
  return null;
}

export function applyCharacterLibraryMobileView() {
  const active = CHARACTER_LIBRARY_VIEWS.includes(state.characterLibraryMobileView)
    ? state.characterLibraryMobileView : 'characters';
  const mobile = characterLibraryIsMobileView();
  const grid = $('#characterLibraryGrid');
  if (grid) {
    Array.from(grid.querySelectorAll('[data-character-library-panel]')).forEach(panel => {
      panel.hidden = mobile && panel.dataset.characterLibraryPanel !== active;
    });
  }
  const views = $('#characterLibraryViews');
  if (views) {
    Array.from(views.querySelectorAll('[data-character-library-view]')).forEach(btn => {
      setPressed(btn, btn.dataset.characterLibraryView === active, 'aria-selected');
    });
  }
  if (active === 'characters' && pendingCharacterListScroll > 0) {
    const scroller = characterLibraryScrollContainer();
    if (scroller) scroller.scrollTop = pendingCharacterListScroll;
    pendingCharacterListScroll = 0;
  }
}

export function setCharacterLibraryMobileView(view) {
  if (!CHARACTER_LIBRARY_VIEWS.includes(view)) return;
  if (state.characterLibraryMobileView === 'characters' && view !== 'characters') {
    pendingCharacterListScroll = characterLibraryScrollContainer()?.scrollTop || 0;
  }
  state.characterLibraryMobileView = view;
  applyCharacterLibraryMobileView();
}

export function openCharacterReferences() {
  if (characterLibraryIsMobileView()) setCharacterLibraryMobileView('references');
}

export function gotoCharacterLibraryPanel(panel) {
  if (!CHARACTER_LIBRARY_VIEWS.includes(panel)) return;
  if (characterLibraryIsMobileView()) { setCharacterLibraryMobileView(panel); return; }
  document.querySelector(`[data-character-library-panel="${panel}"]`)?.scrollIntoView?.({ block: 'nearest' });
}

async function fetchCharacterReferences(characterId, opts, prev) {
  if (!characterId) return { references: [], error: '' };
  try {
    const res = await API.get(`/api/characters/${characterId}/references?limit=200`, opts);
    return { references: res.references || [], error: '' };
  } catch (err) {
    if (isAbortError(err)) throw err;
    const error = errMsg(err);
    toast('读取角色引用失败：' + error, 'error');
    return { references: prev?.references || [], error };
  }
}

function commitCharacterLibrary(lib, selectedId, { updateState, render, isCurrent, importJob }) {
  if (!isCurrent()) return lib;
  if (updateState) {
    state.characterLibrary = lib;
    state.characterLibrarySelectedCharacterId = selectedId;
    state.characterLibraryLoading = false;
    if (importJob !== undefined) {
      state.characterImportJob = importJob;
      if (characterImportJobBusy()) startCharacterImportPolling();
    }
  }
  if (render) renderCharacterLibrary();
  return lib;
}

export async function loadCharacterLibrary(options = {}) {
  const render = options.render !== false;
  const updateState = options.updateState !== false;
  const opts = fetchOpts(options);
  const reqId = options.characterId != null ? Number(options.characterId) : state.characterLibrarySelectedCharacterId;
  const seq = nextRequestSeq('characterLibraryLoadSeq');
  const isCurrent = () => !updateState || isCurrentRequestSeq('characterLibraryLoadSeq', seq);
  const prev = state.characterLibrary;
  const prevChars = prev?.summary?.characters;

  if (options.referencesOnly && reqId && Array.isArray(prevChars)
      && prevChars.some(c => Number(c.id) === Number(reqId))) {
    const ref = await fetchCharacterReferences(reqId, opts, prev);
    const lib = {
      ...prev,
      selected_character_id: Number(reqId),
      references: ref.references,
      import_job: state.characterImportJob ?? prev?.import_job ?? null,
      reference_error: ref.error,
    };
    return commitCharacterLibrary(lib, Number(reqId), { updateState, render, isCurrent });
  }

  const jobPromise = API.get('/api/characters/import-from-tags/jobs/current', opts)
    .then(job => ({ ok: true, job }), error => ({ ok: false, error }));

  try {
    let summary;
    try {
      summary = await API.get('/api/characters/summary', opts);
    } catch (err) {
      if (isAbortError(err)) throw err;
      const lib = {
        ...(prev || {}),
        summary: prev?.summary || { tags: [], characters: [], totals: {} },
        selected_character_id: reqId,
        references: prev?.references || [],
        import_job: state.characterImportJob,
        summary_error: errMsg(err),
      };
      const out = commitCharacterLibrary(lib, reqId, { updateState, render, isCurrent });
      if (isCurrent()) toast('刷新角色库失败：' + errMsg(err), 'error');
      return out;
    }
    if (!isCurrent()) return { summary };

    const chars = summary.characters || [];
    const selectedId = chars.length
      ? (reqId && chars.some(c => Number(c.id) === Number(reqId)) ? Number(reqId) : Number(chars[0].id))
      : null;
    const ref = await fetchCharacterReferences(selectedId, opts, prev);
    const jobRes = await jobPromise;
    if (!jobRes.ok && isAbortError(jobRes.error)) throw jobRes.error;
    const importJob = jobRes.ok ? jobRes.job : state.characterImportJob;
    const lib = {
      summary,
      selected_character_id: selectedId,
      references: ref.references,
      import_job: importJob,
      reference_error: ref.error,
    };
    return commitCharacterLibrary(lib, selectedId, { updateState, render, isCurrent, importJob });
  } catch (err) {
    if (isAbortError(err)) throw err;
    const lib = {
      error: err.message, summary: { tags: [], characters: [], totals: {} },
      selected_character_id: null, references: [],
    };
    return commitCharacterLibrary(lib, null, { updateState, render, isCurrent });
  }
}

function characterLibrarySummaryText(lib) {
  const s = lib?.summary || {};
  const totals = s.totals || {};
  const status = s.status || {};
  const unverified = Number(totals.unverified_references || 0);
  return joinUiMeta([
    t('范围 {scope}', { scope: '全部画师' }),
    t('{totals} 个可导入角色', { totals: totals.tags || (s.tags || []).length || 0 }),
    t('{totals} 个已建角色', { totals: totals.characters || (s.characters || []).length || 0 }),
    t('{totals} 张参考图', { totals: totals.references || 0 }),
    unverified > 0 ? t('待复核 {totals} 张', { totals: unverified }) : '',
    status.available === false ? t(status.reason || '角色识别未启用') : (status.backend || ''),
  ]);
}

function characterLibrarySelectedCharacter(lib) {
  const chars = lib?.summary?.characters || [];
  const id = lib?.selected_character_id;
  return chars.length && id != null ? (chars.find(c => Number(c.id) === Number(id)) || null) : null;
}

function characterIdFromImportResult(res) {
  const fromIds = (res?.imported_character_ids || []).map(Number).find(Boolean);
  if (fromIds) return fromIds;
  const fromRef = (res?.references || []).find(item => Number(item.character_id));
  if (fromRef) return Number(fromRef.character_id);
  const chars = res?.characters && typeof res.characters === 'object'
    ? Object.values(res.characters).map(Number).filter(Boolean) : [];
  return chars[0] || null;
}

function characterImportFailureText(res) {
  const first = res?.first_failure_reason || res?.reason || '';
  const fromList = (res?.failures || []).map(f => f && (f.reason || f.error || f.message)).find(Boolean) || '';
  return t('导入失败：{reason}', { reason: t(String(first || fromList || '未返回失败原因')) });
}

export const characterImportJobBusy = () => Boolean(
  state.characterImportJob && ACTIVE_IMPORT_STATUSES.includes(state.characterImportJob.status),
);

function characterImportJobMarkup(job) {
  if (!job || job.status === 'idle') return '';
  const total = Number(job.total || 0);
  const processed = Number(job.processed || 0);
  const pct = total > 0 ? Math.min(100, Math.round((processed / total) * 100)) : 0;
  const busy = ACTIVE_IMPORT_STATUSES.includes(job.status);
  const firstFail = (job.failures || [])[0];
  const failText = job.first_failure_reason
    || (firstFail && (firstFail.reason || firstFail.error || firstFail.message)) || '';
  const summary = joinUiMeta([
    t(IMPORT_JOB_LABELS[job.status] || job.status || '导入任务'),
    `${processed} / ${total}`,
    t('新增 {job}', { job: job.added || job.added_references || 0 }),
    t('跳过 {job}', { job: job.skipped_existing || job.skipped_existing_references || 0 }),
    t('失败 {job}', { job: job.failed || 0 }),
    job.current_tag ? t('当前 {job}', { job: job.current_tag }) : '',
  ]);
  const cancelBtn = busy ? htmlBtn(
    'btn-danger', t('{buttonIcon}取消', { buttonIcon: buttonIcon('close') }),
    `data-character-import-cancel="${escHtml(job.job_id || '')}"`,
  ) : '';
  const failHtml = failText
    ? `<div class="character-import-failures">${t('失败：{escHtml}', { escHtml: escHtml(t(failText)) })}</div>` : '';
  return `<div class="character-import-job"><div class="character-import-job-head">`
    + `<span>${escHtml(summary)}</span>${cancelBtn}</div>`
    + `<div class="character-import-progress" aria-label="${t('角色库导入进度')}">`
    + `<span style="width:${pct}%"></span></div>${failHtml}</div>`;
}

export function toggleCharacterUnverifiedFilter() {
  unverifiedCharactersOnly = !unverifiedCharactersOnly;
  renderCharacterLibrary();
}

function renderCharacterCard(c, selectedId) {
  const active = selectedId && Number(c.id) === Number(selectedId);
  const unverified = Number(c.unverified_reference_count || 0);
  const series = String(c.series || '').trim();
  const searchLabel = t('在画廊中检索「{name}」', { name: escHtml(c.name) });
  return `<div class="character-card-shell${active ? ' active' : ''}">`
    + `<button type="button" class="btn character-card-select" data-character-select="${c.id}">`
    + `<div class="character-card-head"><b data-i18n-skip>${escHtml(c.name)}</b></div>`
    + `<div class="character-card-meta"><div class="character-card-meta-row">`
    + (series ? `<span class="badge character-series-badge" data-i18n-skip>${escHtml(series)}</span>` : '')
    + `<span>${escHtml(t('{totals} 张参考图', { totals: Number(c.reference_count || 0) }))}</span>`
    + (unverified > 0 ? `<span class="badge warn">${escHtml(t('待复核 {totals}', { totals: unverified }))}</span>` : '')
    + `</div></div></button><div class="character-card-actions">`
    + htmlBtn('btn-ghost btn-icon character-card-search', buttonIcon('search'),
      `data-character-search="${escHtml(c.name)}" title="${searchLabel}" aria-label="${searchLabel}"`)
    + htmlBtn('btn-danger btn-icon character-card-delete', buttonIcon('trash'),
      `data-character-delete="${c.id}" title="${t('删除角色')}" aria-label="${t('删除角色')}"`)
    + `</div></div>`;
}

function renderCharacterReferenceCard(ref) {
  const pathText = ref.file_path || ref.file_name || t('未绑定文件');
  const ver = ref.file_mtime || ref.updated_at || ref.created_at || ref.file_size || '';
  const previewUrl = ref.has_image
    ? `/api/characters/${ref.character_id}/references/${ref.id}/image`
    : (ref.file_path
        ? (ref.media_type === 'video' ? API.videoFrameUrl(ref.file_path, ver) : API.previewUrl(ref.file_path, ver, 256))
        : '');
  const detail = joinUiMeta([
    t(SOURCE_LABELS[ref.source_type] || ref.source_type || '未知来源'),
    MEDIA_LABELS[ref.media_type] ? t(MEDIA_LABELS[ref.media_type]) : (ref.media_type || ''),
    ref.file_size != null ? formatBytes(ref.file_size) : '',
  ]);
  const rawDetail = `source_type=${ref.source_type || ''} media_type=${ref.media_type || ''}`;
  const isUnverified = ref.verified === false;
  const thumb = previewUrl
    ? `<img src="${escHtml(previewUrl)}" alt="" loading="lazy" decoding="async"`
      + ` onerror="this.closest('.character-reference-thumb').classList.add('failed')">`
    : '<span>无预览</span>';
  const verifyBtn = isUnverified ? htmlBtn(
    'primary character-reference-verify', escHtml(t('通过')),
    `data-character-reference-verify="${ref.id}" data-character-id="${ref.character_id}"`,
  ) : '';
  const delBtn = htmlBtn(
    'btn-danger character-reference-delete', t('{buttonIcon}删除', { buttonIcon: buttonIcon('trash') }),
    `data-character-reference-delete="${ref.id}" data-character-id="${ref.character_id}"`,
  );
  return `<div class="character-reference-card${isUnverified ? ' unverified' : ''}">`
    + `<div class="character-reference-thumb">${thumb}</div><div class="character-reference-detail">`
    + `<div class="character-reference-head"><div title="${escHtml(rawDetail)}">`
    + `<b>${escHtml(ref.character_name || '')}</b>`
    + (isUnverified ? `<span class="badge warn">${escHtml(t('待复核'))}</span>` : '')
    + `<span>${escHtml(detail)}</span></div><div class="character-reference-actions">`
    + `${verifyBtn}${delBtn}</div></div>`
    + `<div class="character-reference-path"><code title="${escHtml(ref.file_path || '')}">${escHtml(pathText)}</code></div>`
    + `</div></div>`;
}

function setBtnState(sel, disabled, title) {
  const btn = $(sel);
  if (!btn) return;
  btn.disabled = Boolean(disabled);
  if (title != null) btn.title = title;
}

export function renderCharacterLibrary() {
  const summaryEl = $('#characterLibrarySummary');
  const charList = $('#characterList');
  const refList = $('#characterReferenceList');
  if (!summaryEl || !charList || !refList) return;

  const lib = state.characterLibrary;
  if (!lib || lib.error) {
    if (!lib) {
      summaryEl.textContent = state.characterLibraryLoading ? '角色库读取中' : '角色特征库未加载';
      setHtmlIfChanged(charList, htmlEmpty(state.characterLibraryLoading ? '角色库读取中' : '暂无已建角色', 'character-library-empty'));
      setHtmlIfChanged(refList, htmlEmpty('请先在「已建角色」列表中选择角色', 'character-library-empty'));
    } else {
      summaryEl.textContent = t('角色库读取失败：{library}', { library: lib.error });
      setHtmlIfChanged(charList, htmlEmpty('角色库不可用', 'character-library-empty'));
      setHtmlIfChanged(refList, htmlEmpty('角色库不可用', 'character-library-empty'));
    }
    renderCharacterClusterPanel();
    applyCharacterLibraryMobileView();
    return;
  }

  const summary = lib.summary || {};
  const rawQuery = state.characterLibrarySearchQuery || '';
  const query = String(rawQuery).trim().toLowerCase();
  const searchInput = $('#characterLibrarySearchInput');
  if (searchInput && document.activeElement !== searchInput && searchInput.value !== rawQuery) {
    searchInput.value = rawQuery;
  }
  setElHidden('#characterLibrarySearchClearBtn', !query);

  const rawChars = summary.characters || [];
  const distinctSeries = Array.from(new Set(rawChars.map(c => String(c.series || '').trim()).filter(Boolean)))
    .sort((a, b) => a.localeCompare(b, 'zh-CN'));
  let activeSeries = String(state.characterLibrarySeriesFilter || '');
  if (activeSeries && activeSeries !== '__none__' && !distinctSeries.includes(activeSeries)) {
    activeSeries = '';
    state.characterLibrarySeriesFilter = '';
  }

  const seriesSel = $('#characterLibrarySeriesFilter');
  if (seriesSel) {
    const opts = [`<option value="">${escHtml(t('全部作品'))}</option>`];
    if (distinctSeries.length && rawChars.some(c => !String(c.series || '').trim())) {
      opts.push(`<option value="__none__">${escHtml(t('未设作品'))}</option>`);
    }
    distinctSeries.forEach(s => opts.push(`<option value="${escHtml(s)}" data-i18n-skip>${escHtml(s)}</option>`));
    setHtmlIfChanged(seriesSel, opts.join(''));
    if (seriesSel.value !== activeSeries) seriesSel.value = activeSeries;
    seriesSel.disabled = distinctSeries.length === 0;
  }

  let chars = query
    ? rawChars.filter(c => searchableTextMatches(query, c.name, c.series, c.id, c.search_text)) : rawChars;
  if (activeSeries === '__none__') chars = chars.filter(c => !String(c.series || '').trim());
  else if (activeSeries) chars = chars.filter(c => String(c.series || '').trim() === activeSeries);
  if (unverifiedCharactersOnly) chars = chars.filter(c => Number(c.unverified_reference_count || 0) > 0);

  const unverifiedBtn = $('#characterUnverifiedFilterBtn');
  if (unverifiedBtn) {
    const unverifiedTotal = Number(summary.totals?.unverified_references || 0);
    setPressed(unverifiedBtn, unverifiedCharactersOnly);
    unverifiedBtn.textContent = unverifiedTotal > 0 ? t('待复核 ({totals})', { totals: unverifiedTotal }) : t('待复核');
  }

  if (chars.length && (lib.selected_character_id == null || lib.selected_character_id === '')
      && (state.characterLibrarySelectedCharacterId == null || state.characterLibrarySelectedCharacterId === '')) {
    const firstId = Number(chars[0].id);
    lib.selected_character_id = firstId;
    state.characterLibrarySelectedCharacterId = firstId;
    loadCharacterLibrary({ characterId: firstId, referencesOnly: true }).catch(() => {});
  }

  const refs = lib.references || [];
  const selected = characterLibrarySelectedCharacter(lib);
  const selectedId = selected ? Number(selected.id) : null;
  summaryEl.textContent = characterLibrarySummaryText(lib);

  const emptyChars = unverifiedCharactersOnly
    ? `<div class="character-library-empty"><span>${escHtml(t('当前没有待复核的角色，可选择角色后点击右侧「发现候选图」'))}</span></div>`
    : `<div class="character-library-empty"><span>${query ? t('未找到匹配的角色 "{query}"', { query: escHtml(query) }) : t('暂无角色')}</span>`
      + htmlBtn('character-library-empty-action', t('导入角色'), 'data-character-import-trigger')
      + htmlBtn('character-library-empty-action', t('新建角色'), 'data-character-create-trigger') + `</div>`;
  const unverifiedRefs = refs.filter(r => r && r.verified === false);
  const verifyAllBar = selectedId && unverifiedRefs.length
    ? `<div class="character-reference-review-bar">`
      + `<span>${escHtml(t('待复核参考图 {totals} 张', { totals: unverifiedRefs.length }))}</span>`
      + htmlBtn('primary character-reference-verify-all', escHtml(t('全部通过')),
        `data-character-reference-verify-all="${selectedId}"`) + `</div>`
    : '';

  renderCharacterImportJob();
  setHtmlIfChanged(charList, chars.length ? chars.map(c => renderCharacterCard(c, selectedId)).join('') : emptyChars);
  setHtmlIfChanged(refList, refs.length
    ? verifyAllBar + refs.map(renderCharacterReferenceCard).join('')
    : htmlEmpty(selectedId ? '该角色暂无参考图' : '请选择角色后查看参考图', 'character-library-empty'));

  setElText('#characterLibrarySelectedMeta', selected ? joinUiMeta([
    `#${selected.id}`,
    String(selected.series || '').trim(),
    selected.created_at ? t('创建于 {formatHealthTime}', { formatHealthTime: formatHealthTime(selected.created_at) }) : '',
  ]) : '');
  setBtnState('#characterEditBtn', !selectedId || isActionBusy('character-library-update', String(selectedId)),
    selectedId ? t('修改角色名称或所属作品') : t('先选择一个角色'));
  if (!selectedId) setElHidden('#characterEditBox', true);
  setBtnState('#characterRebuildIndexBtn', isActionBusy('character-library-rebuild'), '重建角色识别用的参考索引');
  setBtnState('#characterReferenceUploadBtn', !selectedId || isActionBusy('character-reference-upload', ''),
    selectedId ? '从本机选一张照片作为该角色的参考图' : '先选择一个角色');
  setBtnState('#characterDiscoverCandidatesBtn', !selectedId || isActionBusy('character-discover-candidates', ''),
    selectedId ? '从该角色的作品与相似未标图中发现候选参考图' : '先选择一个角色');
  renderCharacterClusterPanel();
  applyCharacterLibraryMobileView();
}

export function renderCharacterImportJob(jobMarkup = characterImportJobMarkup(state.characterImportJob)) {
  const container = $('#characterImportJobContainer');
  if (container) setHtmlIfChanged(container, jobMarkup);
  const artistId = state.currentArtist ? Number(state.currentArtist.id) : null;
  const importBusy = characterImportJobBusy();
  const artistDis = !artistId || importBusy || isActionBusy('character-library-import', 'artist');
  const allDis = importBusy || isActionBusy('character-library-import', 'all');
  const scopeSel = $('#characterImportScopeSelect');
  if (scopeSel) {
    const artistOpt = scopeSel.querySelector?.('option[value="artist"]');
    if (artistOpt) artistOpt.disabled = !artistId;
    if (!artistId && scopeSel.value !== 'all') scopeSel.value = 'all';
    scopeSel.disabled = artistDis && allDis;
    scopeSel.title = artistId ? t('当前画师：{state}', { state: state.currentArtist.name }) : '先选择画师';
  }
  const scope = scopeSel?.value === 'all' ? 'all' : 'artist';
  setBtnState('#characterImportBtn', scope === 'artist' ? artistDis : allDis, scope === 'artist'
    ? (artistId ? t('导入当前画师 {state}', { state: state.currentArtist.name }) : '先选择画师')
    : '导入全库中符合条件的角色');
}

function rememberCharacterImportJob(job) {
  state.characterImportJob = job && job.status ? job : null;
  if (state.characterLibrary) state.characterLibrary.import_job = state.characterImportJob;
  renderCharacterImportJob();
}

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
  if (state.mode !== 'moves' || document.hidden) { stopCharacterImportPolling(); return; }
  if (characterImportPollInFlight) return;
  characterImportPollInFlight = true;
  try {
    const job = await API.get('/api/characters/import-from-tags/jobs/current');
    if (state.mode !== 'moves' || !state.characterImportJobTimer) return;
    state.characterImportPollFailures = 0;
    rememberCharacterImportJob(job);
    if (!job || !ACTIVE_IMPORT_STATUSES.includes(job.status)) {
      stopCharacterImportPolling();
      await finishCharacterImportJob(job);
    }
  } catch (err) {
    if (isAbortError(err) || state.mode !== 'moves' || !state.characterImportJobTimer) return;
    state.characterImportPollFailures = (state.characterImportPollFailures || 0) + 1;
    if (state.characterImportPollFailures === 5) toast('读取角色库导入进度失败：' + errMsg(err), 'error');
  } finally {
    characterImportPollInFlight = false;
  }
}

async function finishCharacterImportJob(res) {
  if (!res || res.status === 'idle') return;
  if (res.job_id && state.characterImportFinishedJobId === res.job_id) return;
  if (res.job_id) state.characterImportFinishedJobId = res.job_id;
  state.characterSuggestionCache?.clear();
  const added = res.added || res.added_references || 0;
  const failed = res.failed || 0;
  if ((Number(added) === 0 && Number(failed) > 0) || res.status === 'skipped') {
    toast(characterImportFailureText(res), 'error');
  } else if (res.status === 'cancelled') {
    toast('角色库导入已取消', 'error');
  } else if (res.status === 'failed') {
    toast(t('部分导入失败：成功 {result}，失败 {result2}', {
      result: added,
      result2: failed,
    }), 'error');
  } else {
    toast(t('已导入 {result} 张参考图', { result: added }), 'success');
  }
  await loadCharacterLibrary({
    characterId: characterIdFromImportResult(res) || state.characterLibrarySelectedCharacterId,
  });
}

export async function importCharacterLibraryReferences(payload) {
  const scope = payload.scope || '';
  if (isActionBusy('character-library-import', scope)) return;
  if (characterImportJobBusy()) {
    try { rememberCharacterImportJob(await API.get('/api/characters/import-from-tags/jobs/current')); }
    catch (err) { if (isAbortError(err)) return; }
  }
  if (characterImportJobBusy()) {
    toast('已有角色库导入任务在运行', 'error');
    startCharacterImportPolling();
    return;
  }
  await runBusyAction('character-library-import', async () => {
    const res = await API.postJson('/api/characters/import-from-tags/jobs', payload.body || {}, { timeoutMs: 600000 });
    rememberCharacterImportJob(res);
    if (res?.busy) { toast('已有角色库导入任务在运行', 'error'); startCharacterImportPolling(); }
    else if (res?.status && !ACTIVE_IMPORT_STATUSES.includes(res.status)) await finishCharacterImportJob(res);
    else { toast('角色库导入已开始', 'success'); startCharacterImportPolling(); }
  }, { id: scope, errorToast: err => '导入角色失败：' + errMsg(err), onFinally: renderCharacterImportJob });
}

export async function cancelCharacterImportJob(jobId) {
  if (!jobId) return;
  await runBusyAction('character-library-import-cancel', async () => {
    rememberCharacterImportJob(await API.post(`/api/characters/import-from-tags/jobs/${jobId}/cancel`));
  }, { id: jobId, errorToast: err => '取消角色库导入失败：' + errMsg(err), onFinally: renderCharacterImportJob });
}

export async function deleteCharacterReference(characterId, referenceId) {
  if (!characterId || !referenceId) return;
  await runBusyAction('character-library-delete', async () => {
    await API.del(`/api/characters/${characterId}/references/${referenceId}`);
    state.characterSuggestionCache?.clear();
    toast('参考图已删除', 'success');
    await loadCharacterLibrary({ characterId });
  }, {
    id: `${characterId}:${referenceId}`,
    confirm: t('确定要移除此参考图片吗？'),
    errorToast: err => '删除参考图失败：' + errMsg(err),
  });
}

export async function verifyCharacterReference(characterId, referenceId) {
  if (!characterId || !referenceId) return;
  await runBusyAction('character-library-verify', async () => {
    await API.post(`/api/characters/${characterId}/references/${referenceId}/verify`);
    state.characterSuggestionCache?.clear();
    toast('参考图已通过复核', 'success');
    await loadCharacterLibrary({ characterId });
  }, { id: `${characterId}:${referenceId}`, errorToast: err => '复核参考图失败：' + errMsg(err) });
}

export async function verifyAllCharacterReferences(characterId) {
  if (!characterId) return;
  await runBusyAction('character-library-verify-all', async () => {
    const res = await API.post(`/api/characters/${characterId}/references/verify-all`);
    state.characterSuggestionCache?.clear();
    toast(t('已通过 {totals} 张参考图', { totals: Number(res?.verified || 0) }), 'success');
    await loadCharacterLibrary({ characterId });
  }, { id: String(characterId), errorToast: err => '批量复核参考图失败：' + errMsg(err) });
}

export async function discoverCharacterReferenceCandidates(characterId) {
  if (!characterId) { toast('请先选择角色', 'error'); return; }
  await runBusyAction('character-discover-candidates', async () => {
    const res = await API.post(
      `/api/characters/${characterId}/references/discover-candidates`, undefined, { timeoutMs: 120000 },
    );
    const added = Number(res?.added || 0);
    toast(added > 0 ? t('已发现 {totals} 张候选参考图，请复核', { totals: added }) : t('未发现新的候选参考图'),
      added > 0 ? 'success' : 'info');
    await loadCharacterLibrary({ characterId });
  }, {
    renderBefore: renderCharacterLibrary,
    errorToast: err => '发现候选参考图失败：' + errMsg(err),
    onFinally: renderCharacterLibrary,
  });
}

export async function uploadCharacterReference(characterId, file) {
  if (!characterId || !file) return;
  await runBusyAction('character-reference-upload', async () => {
    await API.postFile(`/api/characters/${characterId}/references/upload`, file);
    state.characterSuggestionCache?.clear();
    toast('参考图已添加', 'success');
    await loadCharacterLibrary({ characterId });
  }, {
    renderBefore: renderCharacterLibrary,
    errorToast: err => '添加参考图失败：' + errMsg(err),
    onFinally: renderCharacterLibrary,
  });
}

export async function deleteCharacter(characterId) {
  if (!characterId) return;
  await runBusyAction('character-library-character-delete', async () => {
    await API.del(`/api/characters/${characterId}`);
    state.characterSuggestionCache?.clear();
    toast('角色已删除', 'success');
    const nextId = Number(state.characterLibrarySelectedCharacterId) === Number(characterId)
      ? null : state.characterLibrarySelectedCharacterId;
    await loadCharacterLibrary({ characterId: nextId });
    if (nextId == null && characterLibraryIsMobileView()) setCharacterLibraryMobileView('characters');
  }, {
    id: characterId,
    confirm: t('确定删除该角色及其全部参考图记录？不会删除原图片。再次导入，或启用后台导入后，可能重新建立。'),
    errorToast: err => '删除角色失败：' + errMsg(err),
  });
}

export async function rebuildCharacterIndex() {
  await runBusyAction('character-library-rebuild', async () => {
    const res = await API.post('/api/admin/rebuild-character-index', undefined, { timeoutMs: 600000 });
    state.characterSuggestionCache?.clear();
    const total = Number(res.reference_count ?? res.vector_count ?? 0);
    toast(res.ok ? t('角色参考已刷新：{referenceTotal} 条', { referenceTotal: total }) : (res.reason || '刷新失败'),
      res.ok ? 'success' : 'error');
    await loadCharacterLibrary({ characterId: state.characterLibrarySelectedCharacterId });
  }, { errorToast: err => '刷新角色参考失败：' + errMsg(err) });
}

export async function createCharacter(name, series = '') {
  const cleanName = String(name || '').trim();
  const cleanSeries = String(series || '').trim();
  if (!cleanName) {
    toast('请输入角色名称', 'warning');
    return null;
  }
  try {
    const body = cleanSeries ? { name: cleanName, series: cleanSeries } : { name: cleanName };
    const res = await API.postJson('/api/characters', body);
    toast(t('已创建角色「{cleanName}」', { cleanName }));
    await loadCharacterLibrary({ characterId: res && (res.id || res.character_id) });
    return res;
  } catch (err) {
    toast(err?.message || '创建角色失败', 'error');
    return null;
  }
}

export async function updateCharacter(characterId, { name, series } = {}) {
  const id = Number(characterId);
  if (!id) return null;
  const cleanName = String(name ?? '').trim();
  if (!cleanName) { toast(t('请输入角色名称'), 'warning'); return null; }
  return runBusyAction('character-library-update', async () => {
    const res = await API.putJson(`/api/characters/${id}`, { name: cleanName, series: String(series ?? '').trim() });
    state.characterSuggestionCache?.clear();
    toast(t('角色信息已更新'), 'success');
    await loadCharacterLibrary({ characterId: id });
    return res;
  }, {
    id: String(id),
    fallback: null,
    renderBefore: renderCharacterLibrary,
    errorToast: err => t('更新角色失败：{reason}', { reason: errMsg(err) }),
    onFinally: renderCharacterLibrary,
  });
}

function knownSeriesForCharacterName(name) {
  const clean = String(name || '').trim().toLowerCase();
  if (!clean) return '';
  const found = (state.characterLibrary?.summary?.characters || [])
    .find(c => String(c.name || '').trim().toLowerCase() === clean);
  return found?.series ? String(found.series).trim() : '';
}

function clusterDraftOf(clusterId) {
  const existing = (state.characterClusterDrafts || {})[String(clusterId)];
  return {
    verdict: existing?.verdict || 'CONFIRMED_CANON',
    name: existing?.name || '',
    series: existing?.series || '',
    matchedTextHint: existing?.matchedTextHint || '',
    isMultiShot: Boolean(existing?.isMultiShot),
  };
}

function syncClusterCommitAllBtn(clusters) {
  const btn = $('#characterClusterCommitAllBtn');
  if (!btn) return;
  const ready = clusters.filter(c => {
    const d = clusterDraftOf(c.cluster_id);
    return d.verdict !== 'UNKNOWN_CLUSTER' && String(d.name || '').trim().length > 0;
  }).length;
  btn.hidden = ready === 0;
  btn.disabled = isActionBusy('character-cluster-commit', 'all');
  btn.textContent = ready > 0 ? t('提交已填簇 ({count})', { count: ready }) : t('提交已填簇');
}

export function updateCharacterClusterDraft(clusterId, patch = {}) {
  const key = String(clusterId);
  const next = { ...clusterDraftOf(key), ...patch };
  if (patch.name !== undefined && !next.series) {
    const inferred = knownSeriesForCharacterName(String(next.name).split(/[,，、]/)[0] || '');
    if (inferred) {
      next.series = inferred;
      const inp = $('#characterClusterList')?.querySelector?.(`[data-cluster-series="${key}"]`);
      if (inp && !inp.value) inp.value = inferred;
    }
  }
  state.characterClusterDrafts = { ...(state.characterClusterDrafts || {}), [key]: next };
  syncClusterCommitAllBtn(state.characterClusterDiscovery?.clusters || []);
}

export function applyCharacterClusterHint(clusterId, hintName, matchedTextHint = '') {
  const clean = String(hintName || '').trim();
  if (!clean) return;
  const draft = clusterDraftOf(clusterId);
  updateCharacterClusterDraft(clusterId, {
    name: clean,
    series: draft.series || knownSeriesForCharacterName(clean),
    matchedTextHint: matchedTextHint ? String(matchedTextHint).trim() : draft.matchedTextHint,
    verdict: draft.verdict === 'UNKNOWN_CLUSTER' ? 'CONFIRMED_CANON' : draft.verdict,
  });
  renderCharacterClusterPanel();
}

export const CHARACTER_CLUSTER_FOLD_THRESHOLD = 6;

const characterClustersFold = createFoldableList({
  stateKey: 'characterClustersExpanded',
  threshold: CHARACTER_CLUSTER_FOLD_THRESHOLD,
  wrapSel: '#characterClustersFoldWrap',
  btnSel: '#characterClustersFoldBtn',
  render: renderCharacterClusterPanel,
});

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

export const bindCharacterClusterArtistCombo = () => characterClusterArtistCombobox.bind();
export const closeCharacterClusterArtistComboIfOutside = target => (
  characterClusterArtistCombobox.closeIfOutside(target)
);
export const toggleCharacterClustersFold = () => characterClustersFold.toggle();

function clearClusterContainer(el, hide = false) {
  if (!el) return;
  if (hide) el.hidden = true;
  el.replaceChildren();
  invalidateRenderedHtml(el);
}

function renderClusterCard(cluster, displayNo) {
  const cid = Number(cluster.cluster_id);
  const draft = clusterDraftOf(cid);
  const samples = Array.isArray(cluster.representative_samples) ? cluster.representative_samples : [];
  const simPct = Math.round(Number(cluster.mean_similarity || 0) * 100);
  const textHints = Array.isArray(cluster.text_hints) ? cluster.text_hints.slice(0, 12) : [];
  const ccip = cluster.ccip_hint && typeof cluster.ccip_hint === 'object' ? cluster.ccip_hint : null;
  const ccipName = ccip ? String(ccip.character_name || ccip.top_character || '').trim() : '';
  const ccipScore = ccip ? Math.round(Number(ccip.score || ccip.top_score || 0) * 100) : 0;
  const busyOne = isActionBusy('character-cluster-commit', String(cid)) || isActionBusy('character-cluster-commit', 'all');

  const thumbs = samples.map(s => (
    `<div class="character-cluster-thumb"><img src="${escHtml(s.preview_url || '')}" alt="" loading="lazy" decoding="async"`
    + ` onerror="this.closest('.character-cluster-thumb').classList.add('failed')">`
    + `<span class="character-cluster-thumb-role">${escHtml(s.role === 'diverse' ? t('差异图') : t('中心图'))}</span></div>`
  )).join('');

  const hints = [];
  if (ccipName) {
    hints.push(htmlBtn('btn-ghost btn-sm character-cluster-hint-chip ccip', escHtml(`${ccipName} (${ccipScore}%)`),
      `data-cluster-hint-cluster="${cid}" data-cluster-hint-name="${escHtml(ccipName)}" data-i18n-skip`));
  }
  textHints.forEach(h => {
    const clean = String(h || '').trim();
    if (clean) {
      hints.push(htmlBtn('btn-ghost btn-sm character-cluster-hint-chip', escHtml(clean),
        `data-cluster-hint-cluster="${cid}" data-cluster-hint-name="${escHtml(clean)}"`
        + ` data-cluster-matched-hint="${escHtml(clean)}" data-i18n-skip`));
    }
  });
  const verdicts = CLUSTER_VERDICTS.map(([v, label]) => (
    `<option value="${v}"${draft.verdict === v ? ' selected' : ''}>${escHtml(t(label))}</option>`
  )).join('');
  const isUnknown = draft.verdict === 'UNKNOWN_CLUSTER';

  return `<div class="character-cluster-card" data-cluster-card="${cid}">`
    + `<div class="character-cluster-thumbs">${thumbs}</div><div class="character-cluster-body">`
    + `<div class="character-cluster-head">`
    + `<b>${escHtml(t('簇 #{id}（{count} 张）', { id: displayNo, count: Number(cluster.size || 0) }))}</b>`
    + `<span class="health-subtitle">${escHtml(t('相似度 {pct}%', { pct: simPct }))}</span></div>`
    + (hints.length ? `<div class="character-cluster-chips">${hints.join('')}</div>` : '')
    + `<div class="character-cluster-controls">`
    + `<select data-cluster-verdict="${cid}" aria-label="${escHtml(t('角色类型'))}">${verdicts}</select>`
    + `<input type="text" maxlength="100" data-cluster-name="${cid}" placeholder="${escHtml(t('角色名称（多个用逗号分隔）'))}"`
    + ` value="${escHtml(draft.name)}"${isUnknown ? ' disabled' : ''}>`
    + `<input type="text" maxlength="120" data-cluster-series="${cid}" placeholder="${escHtml(t('所属作品（可选）'))}"`
    + ` value="${escHtml(draft.series)}"${draft.verdict !== 'CONFIRMED_CANON' ? ' disabled' : ''}>`
    + `<label class="character-cluster-check"><input type="checkbox" data-cluster-multi="${cid}"`
    + `${draft.isMultiShot ? ' checked' : ''}${isUnknown ? ' disabled' : ''}><span>${escHtml(t('多人同框'))}</span></label>`
    + htmlBtn('btn-ops', escHtml(isUnknown ? t('跳过本簇') : t('提交本簇')),
      `data-cluster-commit-one="${cid}"${busyOne ? ' disabled' : ''}`)
    + `</div></div></div>`;
}

export function renderCharacterClusterPanel() {
  const selectEl = $('#characterClusterArtistSelect');
  const discoverBtn = $('#characterClusterDiscoverBtn');
  const nextBatchBtn = $('#characterClusterNextBatchBtn');
  const summaryEl = $('#characterClusterSummary');
  const prefilterEl = $('#characterClusterPrefilter');
  const listEl = $('#characterClusterList');
  if (!summaryEl || !listEl) return;

  const artists = Array.isArray(state.artists) ? state.artists : [];
  let selectedArtistId = state.characterClusterArtistId != null
    ? Number(state.characterClusterArtistId) : (state.currentArtist ? Number(state.currentArtist.id) : null);
  if (selectedArtistId && artists.length && !artists.some(a => Number(a.id) === selectedArtistId)) {
    selectedArtistId = state.currentArtist ? Number(state.currentArtist.id) : null;
  }
  const discovering = Boolean(state.characterClusterLoading) || isActionBusy('character-cluster-discover', '');
  if (selectEl) {
    const nextVal = selectedArtistId ? String(selectedArtistId) : '';
    setHtmlIfChanged(selectEl, htmlArtistOpts(selectedArtistId, t('选择画师')));
    if (selectEl.value !== nextVal) selectEl.value = nextVal;
    selectEl.disabled = discovering;
  }
  characterClusterArtistCombobox.bind();
  characterClusterArtistCombobox.sync();

  if (discoverBtn) {
    discoverBtn.disabled = discovering || !selectedArtistId;
    discoverBtn.textContent = discovering ? t('分析中') : t('发现角色簇');
  }

  const raw = state.characterClusterDiscovery;
  const discovery = raw && selectedArtistId && Number(raw.artist_id) === Number(selectedArtistId) ? raw : null;
  if (!discovery) {
    summaryEl.textContent = discovering
      ? t('正在提取特征并聚类未整理作品，请稍候') : t('选择画师后点击「发现角色簇」开始分析');
    clearClusterContainer(prefilterEl, true);
    setElHidden('#characterClusterNextBatchBtn', true);
    setElHidden('#characterClusterCommitAllBtn', true);
    characterClustersFold.hide();
    clearClusterContainer(listEl);
    return;
  }

  const clusters = Array.isArray(discovery.clusters) ? discovery.clusters : [];
  const prefilter = Array.isArray(discovery.prefilter_candidates) ? discovery.prefilter_candidates : [];
  const batchCount = Number(discovery.total_unorganized_items || 0);
  const artistTotal = Number(discovery.total_artist_unorganized || 0);
  summaryEl.textContent = joinUiMeta([
    discovery.artist_name ? String(discovery.artist_name) : '',
    artistTotal > batchCount
      ? t('本批 {count} / 共 {total} 张', { count: batchCount, total: artistTotal })
      : t('未整理 {count} 张', { count: batchCount }),
    t('角色簇 {count} 组', { count: clusters.length }),
    t('离散 {count} 张', { count: Number(discovery.unclustered_noise_count || 0) }),
    prefilter.length > 0 ? t('高置信已知角色 {count} 张', { count: prefilter.length }) : '',
    discovery.truncated ? t('已按上限截断') : '',
  ]);
  if (nextBatchBtn) {
    nextBatchBtn.hidden = !(Boolean(discovery.truncated) && Number(discovery.next_after_item_id || 0) > 0);
    nextBatchBtn.disabled = discovering;
  }

  if (prefilterEl) {
    if (prefilter.length > 0) {
      const byChar = new Map();
      prefilter.forEach(item => {
        const name = String(item?.character_name || '').trim();
        if (name) byChar.set(name, (byChar.get(name) || 0) + 1);
      });
      const chips = Array.from(byChar.entries()).map(([n, cnt]) => (
        `<span class="badge character-series-badge" data-i18n-skip>${escHtml(`${n} × ${cnt}`)}</span>`
      )).join('');
      const applyBusy = isActionBusy('character-cluster-prefilter', '');
      prefilterEl.hidden = false;
      setHtmlIfChanged(prefilterEl, `<div class="character-cluster-prefilter-bar">`
        + `<div class="character-cluster-prefilter-info">`
        + `<b>${escHtml(t('已知角色高置信匹配 ({count} 张)', { count: prefilter.length }))}</b>`
        + `<div class="character-cluster-chips">${chips}</div></div>`
        + htmlBtn('btn-ops', escHtml(t('应用预筛标签')), `data-cluster-apply-prefilter${applyBusy ? ' disabled' : ''}`)
        + `</div>`);
    } else clearClusterContainer(prefilterEl, true);
  }

  syncClusterCommitAllBtn(clusters);
  if (!clusters.length) {
    setHtmlIfChanged(listEl, htmlEmpty(t('未发现待标注的角色簇'), 'character-library-empty'));
    characterClustersFold.hide();
    return;
  }
  const headIds = new Set(clusters.slice(0, CHARACTER_CLUSTER_FOLD_THRESHOLD).map(c => Number(c.cluster_id)));
  const { visible } = characterClustersFold.apply(clusters, {
    collapseText: () => t('收起'),
    expandText: hiddenCount => t('展开剩余 {hiddenCount} 组角色簇', { hiddenCount }),
    keepWhileCollapsed: c => (
      !headIds.has(Number(c.cluster_id)) && String(clusterDraftOf(c.cluster_id).name || '').trim().length > 0
    ),
  });
  const orderById = new Map(clusters.map((c, idx) => [Number(c.cluster_id), idx + 1]));
  setHtmlIfChanged(
    listEl,
    visible.map((c, idx) => renderClusterCard(c, orderById.get(Number(c.cluster_id)) || idx + 1)).join(''),
  );
}

export async function discoverCharacterClusters(rawArtistId, options = {}) {
  const artistId = Number(rawArtistId || state.characterClusterArtistId || state.currentArtist?.id || 0);
  if (!artistId) { toast(t('请先选择画师'), 'warning'); return null; }
  const afterItemId = Number(options?.afterItemId || 0);
  let seq = 0;
  return runBusyAction('character-cluster-discover', async () => {
    state.characterClusterArtistId = artistId;
    state.characterClusterLoading = true;
    seq = nextRequestSeq('characterClusterDiscoverSeq');
    renderCharacterClusterPanel();
    const payload = afterItemId > 0 ? { artist_id: artistId, after_item_id: afterItemId } : { artist_id: artistId };
    const res = await API.postJson('/api/characters/clusters/discover', payload, { timeoutMs: 180000 });
    if (!isCurrentRequestSeq('characterClusterDiscoverSeq', seq)) return null;
    state.characterClusterDiscovery = res;
    state.characterClusterDrafts = {};
    toast(t('发现 {clusters} 个角色簇，{prefilter} 张已知角色匹配', {
      clusters: Array.isArray(res?.clusters) ? res.clusters.length : 0,
      prefilter: Array.isArray(res?.prefilter_candidates) ? res.prefilter_candidates.length : 0,
    }), 'success');
    return res;
  }, {
    fallback: null,
    errorToast: err => t('角色聚类发现失败：{reason}', { reason: errMsg(err) }),
    onFinally: () => {
      if (seq && isCurrentRequestSeq('characterClusterDiscoverSeq', seq)) state.characterClusterLoading = false;
      renderCharacterClusterPanel();
    },
  });
}

export async function applyCharacterClusterPrefilter() {
  const discovery = state.characterClusterDiscovery;
  const candidates = Array.isArray(discovery?.prefilter_candidates) ? discovery.prefilter_candidates : [];
  if (!candidates.length) return;
  await runBusyAction('character-cluster-prefilter', async () => {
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
      const res = await API.putJson(
        '/api/items/tags-by-name', { item_ids: itemIds, tag_names: [name], mode: 'add' }, { timeoutMs: 60000 },
      );
      taggedTotal += Array.isArray(res?.changed_item_ids) ? res.changed_item_ids.length : itemIds.length;
    }
    if (state.characterClusterDiscovery === discovery) {
      state.characterClusterDiscovery = { ...discovery, prefilter_candidates: [], pre_filter_candidates_count: 0 };
    }
    toast(t('已标注 {count} 张已知角色作品', { count: taggedTotal }), 'success');
    await loadCharacterLibrary({ characterId: state.characterLibrarySelectedCharacterId });
  }, {
    renderBefore: renderCharacterClusterPanel,
    errorToast: err => t('应用预筛标签失败：{reason}', { reason: errMsg(err) }),
    onFinally: renderCharacterClusterPanel,
  });
}

export async function commitCharacterClusterDecisions(onlyClusterIds = null) {
  const discovery = state.characterClusterDiscovery;
  const artistId = Number(discovery?.artist_id || state.characterClusterArtistId || 0);
  if (!discovery || !artistId) return null;
  const clusters = Array.isArray(discovery.clusters) ? discovery.clusters : [];
  const targetSet = Array.isArray(onlyClusterIds) && onlyClusterIds.length ? new Set(onlyClusterIds.map(Number)) : null;
  const targetClusters = targetSet
    ? clusters.filter(c => targetSet.has(Number(c.cluster_id)))
    : clusters.filter(c => {
      const d = clusterDraftOf(c.cluster_id);
      return d.verdict !== 'UNKNOWN_CLUSTER' && String(d.name || '').trim().length > 0;
    });
  if (!targetClusters.length) { toast(t('请先填写角色名称'), 'warning'); return null; }

  if (targetClusters.length === 1 && clusterDraftOf(targetClusters[0].cluster_id).verdict === 'UNKNOWN_CLUSTER') {
    const skipId = Number(targetClusters[0].cluster_id);
    state.characterClusterDiscovery = {
      ...discovery, clusters: clusters.filter(c => Number(c.cluster_id) !== skipId),
    };
    renderCharacterClusterPanel();
    return { skipped: true };
  }

  const decisions = [];
  for (const cluster of targetClusters) {
    const cid = Number(cluster.cluster_id);
    const draft = clusterDraftOf(cid);
    if (draft.verdict === 'UNKNOWN_CLUSTER') continue;
    const names = String(draft.name || '').split(/[,，、]/).map(s => s.trim()).filter(Boolean);
    if (!names.length) { toast(t('请输入角色名称'), 'warning'); return null; }
    const cleanSeries = draft.verdict === 'CONFIRMED_CANON' ? String(draft.series || '').trim() : '';
    const primary = names[0].toLowerCase();
    const autoHint = (cluster.text_hints || []).find(h => String(h || '').trim().toLowerCase() === primary) || '';
    const matchedHint = draft.matchedTextHint && String(draft.matchedTextHint).trim().toLowerCase() === primary
      ? String(draft.matchedTextHint).trim() : autoHint;
    decisions.push({
      cluster_id: cid,
      item_ids: Array.isArray(cluster.item_ids) ? cluster.item_ids : [],
      verdict: draft.verdict,
      matched_text_hint: matchedHint || null,
      is_multi_character_shot: Boolean(draft.isMultiShot || names.length > 1),
      characters: names.map((n, idx) => ({ name: n, series: idx === 0 && cleanSeries ? cleanSeries : null })),
    });
  }
  if (!decisions.length) return null;

  const busyId = targetSet && targetClusters.length === 1 ? String(targetClusters[0].cluster_id) : 'all';
  return runBusyAction('character-cluster-commit', async () => {
    const payload = { artist_id: artistId, decisions };
    if (Number(discovery.after_item_id || 0) > 0) payload.after_item_id = Number(discovery.after_item_id);
    const res = await API.postJson('/api/characters/clusters/commit', payload, { timeoutMs: 120000 });
    const results = Array.isArray(res?.results) ? res.results : [];
    const committedIds = new Set(
      results
        .filter(r => r && ['applied', 'needs_review', 'skipped'].includes(r.status))
        .map(r => Number(r.cluster_id)),
    );
    const needsReview = results.filter(r => r?.status === 'needs_review').length;
    const rejected = results.filter(r => r?.status === 'rejected');
    if (committedIds.size > 0 && state.characterClusterDiscovery === discovery) {
      state.characterClusterDiscovery = {
        ...discovery, clusters: clusters.filter(c => !committedIds.has(Number(c.cluster_id))),
      };
    }
    state.characterSuggestionCache?.clear();
    if (rejected.length > 0 && committedIds.size === 0) {
      toast(t('提交未生效：{reason}', { reason: rejected[0].reason || 'rejected' }), 'error');
    } else if (needsReview > 0) {
      toast(t('已提交 {count} 个角色簇（参考图已加入待复核）', { count: committedIds.size }), 'success');
    } else toast(t('已提交 {count} 个角色簇', { count: committedIds.size }), 'success');
    await loadCharacterLibrary({ characterId: state.characterLibrarySelectedCharacterId });
    return res;
  }, {
    id: busyId,
    fallback: null,
    renderBefore: renderCharacterClusterPanel,
    errorToast: err => t('提交角色聚类失败：{reason}', { reason: errMsg(err) }),
    onFinally: renderCharacterClusterPanel,
  });
}
