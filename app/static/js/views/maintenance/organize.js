// Maintenance organize (organize): artist folder move and the folder
// archive workbench (template editor, plan list, execute/undo).

import { API } from '../../api.js';
import { state, isActionBusy, setActionBusy, isCurrentRequestSeq } from '../../store.js';
import { $, $$, escHtml, formatBytes, formatSize, joinUiMeta, isAbortError, copyText, folderTreeHasPath, buttonIcon, searchableTextMatches } from '../../utils.js';
import { toast } from '../../logging.js';
import { t } from '../../i18n.js';
import { createArtistSelectCombobox } from '../../combobox.js';
import { loadArtists, selectArtist } from '../../router.js';
import { applyMode } from '../../events.js';
import { selectFolder } from '../sidebar.js';
import { renderDownloadArtistFolder } from './downloads.js';
import { syncMaintenanceTabBadges, setHtmlIfChanged, invalidateRenderedHtml } from './index.js';

export async function loadArtistFolderMove(options = {}) {
  try {
    const fetchOptions = options.signal ? {signal: options.signal} : {};
    const result = await API.get('/api/media-roots', fetchOptions);
    state.artistFolderMoveRoots = Array.isArray(result?.roots) ? result.roots : [];
    state.artistFolderMoveError = '';
  } catch (error) {
    if (isAbortError(error)) throw error;
    state.artistFolderMoveRoots = [];
    state.artistFolderMoveError = error.message || String(error);
  }
}

function artistFolderDefaultName(artist) {
  const path = String(artist?.path || '').replace(/\\/g, '/').replace(/\/+$/, '');
  return path.split('/').pop() || String(artist?.name || '').trim();
}

// P6: the destination sent to the backend stays `root_index + relative path`,
// composed from the picked parent directory plus the folder name — no new
// path protocol.
function artistFolderMoveRelativeDestination() {
  const parent = String(state.artistFolderMoveParentPath || '').replace(/^\/+|\/+$/g, '');
  const name = String($('#artistFolderMoveDestination')?.value || '').trim();
  return [parent, name].filter(Boolean).join('/');
}

// Which root the browser walks, and where a confirmed path lands. Each caller
// keeps its own root select and its own destination field, so one dialog serves
// both the artist-move destination and a new subscription's parent folder.
function artistFolderMoveRootIndex() {
  const rootIndex = Number($('#artistFolderMoveRoot')?.value);
  return Number.isInteger(rootIndex) ? rootIndex : null;
}

function directoryPickerRootIndex() {
  const selector = state.directoryPickerPurpose === 'downloadArtist'
    ? '#downloadSubscriptionRoot'
    : '#artistFolderMoveRoot';
  const rootIndex = Number($(selector)?.value);
  return Number.isInteger(rootIndex) ? rootIndex : null;
}

function directoryPickerRoots() {
  const roots = state.directoryPickerPurpose === 'downloadArtist'
    ? state.downloadArtistRoots
    : state.artistFolderMoveRoots;
  return Array.isArray(roots) ? roots : [];
}

export function closeDirectoryPicker() {
  const dialog = $('#artistFolderMoveDirectoryDialog');
  if (dialog?.open) dialog.close();
}

export function renderDirectoryPicker() {
  const path = $('#artistFolderMoveDirectoryPath');
  const list = $('#artistFolderMoveDirectoryList');
  const up = $('#artistFolderMoveDirectoryUpBtn');
  const select = $('#artistFolderMoveDirectorySelectBtn');
  const title = $('#artistFolderMoveDirectoryDialogTitle');
  if (!path || !list || !up || !select) return;
  if (title) {
    title.textContent = state.directoryPickerPurpose === 'downloadArtist'
      ? '选择新增目录的位置'
      : '选择目标存储目录';
  }
  const currentPath = state.directoryPickerPath || '';
  const root = directoryPickerRoots().find(item => Number(item.index) === directoryPickerRootIndex());
  const rootLabel = root?.label || root?.path || '媒体目录';

  const segments = currentPath ? currentPath.split('/').filter(Boolean) : [];
  let trail = `<button class="artist-folder-breadcrumb-item" type="button" data-artist-folder-breadcrumb="">${escHtml(rootLabel)}</button>`;
  let cur = '';
  for (let i = 0; i < segments.length; i++) {
    cur = cur ? `${cur}/${segments[i]}` : segments[i];
    trail += ` <span class="artist-folder-breadcrumb-sep" aria-hidden="true">/</span> `;
    if (i === segments.length - 1) {
      trail += `<span class="artist-folder-breadcrumb-current">${escHtml(segments[i])}</span>`;
    } else {
      trail += `<button class="artist-folder-breadcrumb-item" type="button" data-artist-folder-breadcrumb="${escHtml(cur)}">${escHtml(segments[i])}</button>`;
    }
  }
  path.innerHTML = trail;

  up.disabled = state.directoryPickerLoading || !currentPath;
  select.disabled = state.directoryPickerLoading;
  select.textContent = state.directoryPickerLoading ? '读取中' : '确定选择此目录';

  const filterText = String(state.directoryPickerFilter || '').trim().toLowerCase();
  const entries = state.directoryPickerEntries || [];
  const filtered = filterText
    ? entries.filter(name => String(name).toLowerCase().includes(filterText))
    : entries;

  list.innerHTML = state.directoryPickerLoading
    ? `<div class="move-empty small">${t('读取目录中')}</div>`
    : (filtered.length
      ? filtered.map(name => `
        <button class="artist-folder-picker-entry" type="button" data-artist-folder-directory="${escHtml(name)}">
          <span class="artist-folder-entry-icon" aria-hidden="true">${buttonIcon('folder')}</span>
          <span class="artist-folder-entry-name" data-i18n-skip>${escHtml(name)}</span>
        </button>
      `).join('')
      : `<div class="move-empty small">${filterText ? t('未找到匹配的文件夹') : t('这个目录下没有可进入的文件夹')}</div>`);
}

export async function loadDirectoryPicker(path = '') {
  const rootIndex = directoryPickerRootIndex();
  if (rootIndex == null || state.directoryPickerLoading) return;
  state.directoryPickerFilter = '';
  const searchInput = $('#artistFolderMoveDirectorySearch');
  if (searchInput) searchInput.value = '';
  state.directoryPickerLoading = true;
  renderDirectoryPicker();
  try {
    const params = new URLSearchParams({root_index: String(rootIndex)});
    if (path) params.set('path', path);
    const result = await API.get(`/api/media-roots/directories?${params}`);
    state.directoryPickerPath = String(result?.path || '');
    state.directoryPickerEntries = Array.isArray(result?.directories) ? result.directories : [];
  } catch (error) {
    state.directoryPickerEntries = [];
    toast('读取目录失败：' + (error.message || error), 'error');
  } finally {
    state.directoryPickerLoading = false;
    renderDirectoryPicker();
  }
}

export async function openDirectoryPicker(purpose, opener) {
  const dialog = $('#artistFolderMoveDirectoryDialog');
  if (!dialog || typeof dialog.showModal !== 'function') return;
  state.directoryPickerPurpose = purpose;
  if (purpose === 'artistMove' && !state.currentArtist) return;
  if (directoryPickerRootIndex() == null) return;
  state.directoryPickerPath = '';
  state.directoryPickerEntries = [];
  state.directoryPickerFilter = '';
  const searchInput = $('#artistFolderMoveDirectorySearch');
  if (searchInput) searchInput.value = '';
  dialog.showModal();
  await loadDirectoryPicker();
  opener?.blur();
}

export function chooseDirectoryPicker() {
  const path = String(state.directoryPickerPath || '').replace(/^\/+|\/+$/g, '');
  if (state.directoryPickerPurpose === 'downloadArtist') {
    state.downloadArtistParentPath = path;
    renderDownloadArtistFolder();
  } else {
    // The artist-move panel owns the destination field; without it there is
    // nothing to fill in, and the dialog is left as it was.
    if (!$('#artistFolderMoveDestination')) return;
    // P6: the picker fills the parent directory only; the folder name keeps
    // its own field and the final target is composed from both.
    state.artistFolderMoveParentPath = path;
    invalidateArtistFolderMovePreview();
  }
  closeDirectoryPicker();
}

export function renderOrganizeScopeArtist() {
  const scopeArtist = $('#organizeScopeArtist');
  if (scopeArtist) {
    const artist = state.currentArtist;
    const name = artist && artist.name ? String(artist.name) : '';
    // The artist name is user data, so the i18n auto pass must not rewrite it
    // (an artist named "All" would show as 全部 in an English session). The
    // empty-state copy is the app's own text and stays translatable, so the
    // marker follows the value rather than sitting on the element.
    scopeArtist.textContent = name || '未选择画师';
    if (name) scopeArtist.setAttribute('data-i18n-skip', '');
    else scopeArtist.removeAttribute('data-i18n-skip');
  }
  renderOrganizeArtistSelect();
}

export const organizeArtistCombobox = createArtistSelectCombobox({
  inputSelector: '#organizeArtistInput',
  selectSelector: '#organizeArtistSelect',
  listboxSelector: '#organizeArtistListbox',
  comboSelector: '#organizeArtistCombo',
  getArtists: () => state.artists,
  onPick: val => {
    if (val) switchOrganizeArtist(val);
  },
  idPrefix: 'organize-artist-option-',
});

export function bindOrganizeArtistCombo() {
  organizeArtistCombobox.bind();
}

export function closeOrganizeArtistComboIfOutside(target) {
  organizeArtistCombobox.closeIfOutside(target);
}

export function renderOrganizeArtistSelect() {
  const select = $('#organizeArtistSelect');
  const prevBtn = $('#organizeArtistPrevBtn');
  const nextBtn = $('#organizeArtistNextBtn');
  if (!select) return;
  const artists = Array.isArray(state.artists) ? state.artists : [];
  const currentId = state.currentArtist ? Number(state.currentArtist.id) : null;
  const currentIndex = currentId != null ? artists.findIndex(a => Number(a.id) === currentId) : -1;

  const options = [
    '<option value="">选择画师...</option>',
    // `data-i18n-skip`: the option label is the artist name (user data).
    ...artists.map(a => `<option value="${Number(a.id)}"${currentId === Number(a.id) ? ' selected' : ''} data-i18n-skip>${escHtml(a.name || a.path || t('画师 #{id}', {id: a.id}))}</option>`),
  ];
  const nextSelectValue = currentId != null ? String(currentId) : '';
  setHtmlIfChanged(select, options.join(''));
  if (select.value !== nextSelectValue) select.value = nextSelectValue;
  organizeArtistCombobox.bind();
  organizeArtistCombobox.sync();

  if (prevBtn) {
    prevBtn.disabled = currentIndex <= 0;
  }
  if (nextBtn) {
    nextBtn.disabled = currentIndex < 0 || currentIndex >= artists.length - 1;
  }
}

export async function switchOrganizeArtist(targetArtistId) {
  const id = Number(targetArtistId);
  if (!id) return;
  state.archivePlanSearch = '';
  state.archivePlanFilter = 'all';
  state.archivePlansExpanded = false;
  const planSearch = $('#archivePlanSearch');
  if (planSearch) planSearch.value = '';
  const beforeSeq = state.maintenanceLoadSeq || 0;
  await selectArtist(id, {history: false, loadItems: false});
  // `selectArtist` already refreshes the organize workbench via
  // `loadMoveWorkbench` when `state.mode === 'moves'`; avoid duplicate loads.
  if (state.mode !== 'moves' || (state.maintenanceLoadSeq || 0) === beforeSeq) {
    await Promise.all([
      loadArtistFolderMove(),
      loadArchiveWorkbench(),
    ]);
    renderArtistFolderMove();
    renderArchiveWorkbench();
  }
}

export async function stepOrganizeArtist(direction) {
  const artists = Array.isArray(state.artists) ? state.artists : [];
  if (!artists.length) return;
  const currentId = state.currentArtist ? Number(state.currentArtist.id) : null;
  const currentIndex = currentId != null ? artists.findIndex(a => Number(a.id) === currentId) : -1;
  const targetIndex = direction === 'next' ? currentIndex + 1 : currentIndex - 1;
  if (targetIndex >= 0 && targetIndex < artists.length) {
    await switchOrganizeArtist(artists[targetIndex].id);
  }
}

export function renderArtistFolderMove() {
  const panel = $('#artistFolderMovePanel');
  if (!panel) return;
  const artist = state.currentArtist;
  renderOrganizeScopeArtist();
  const source = $('#artistFolderMoveSource');
  const rootSelect = $('#artistFolderMoveRoot');
  const destination = $('#artistFolderMoveDestination');
  const parentOutput = $('#artistFolderMoveParent');
  const targetOutput = $('#artistFolderMoveTarget');
  const browseButton = $('#artistFolderMoveBrowseBtn');
  const previewButton = $('#artistFolderMovePreviewBtn');
  const executeButton = $('#artistFolderMoveExecuteBtn');
  const result = $('#artistFolderMoveResult');
  const artistKey = artist ? String(artist.id) : '';
  const changedArtist = panel.dataset.artistId !== artistKey;
  panel.dataset.artistId = artistKey;

  if (source) source.textContent = artist?.path || '选择画师';
  if (changedArtist) {
    if (destination) destination.value = artist ? artistFolderDefaultName(artist) : '';
    state.artistFolderMoveParentPath = '';
  }
  const selectedRoot = changedArtist
    ? ''
    : String(rootSelect?.value ?? state.artistFolderMovePreview?.target_root_index ?? '');
  if (rootSelect) {
    const nextRootsHtml = state.artistFolderMoveRoots.map(root => (
      // Media-root labels are operator data; the `目录 N` fallback is already
      // translated here, so skipping the auto pass keeps both intact.
      `<option value="${Number(root.index)}" data-i18n-skip>${escHtml(root.label || root.path || t('目录 {index}', {index: +root.index + 1}))}</option>`
    )).join('');
    setHtmlIfChanged(rootSelect, nextRootsHtml);
    if (selectedRoot && state.artistFolderMoveRoots.some(root => String(root.index) === selectedRoot)) {
      if (rootSelect.value !== selectedRoot) rootSelect.value = selectedRoot;
    }
  }

  if (parentOutput) {
    parentOutput.textContent = state.artistFolderMoveParentPath || '根目录';
  }
  if (targetOutput) {
    const root = state.artistFolderMoveRoots.find(item => Number(item.index) === Number(rootSelect?.value));
    const rootLabel = root ? String(root.label || root.path || '').replace(/\/+$/, '') : '';
    const relative = artistFolderMoveRelativeDestination();
    targetOutput.textContent = rootLabel && relative ? `${rootLabel}/${relative}` : '';
  }

  const busy = state.artistFolderMoveLoading;
  const available = Boolean(artist && state.artistFolderMoveRoots.length && artistFolderMoveRelativeDestination());
  if (rootSelect) rootSelect.disabled = busy || !artist;
  if (destination) destination.disabled = busy || !artist;
  if (browseButton) browseButton.disabled = busy || !artist || !state.artistFolderMoveRoots.length;
  if (previewButton) {
    previewButton.disabled = busy || !available;
    previewButton.textContent = busy ? '处理中' : '预览';
  }
  const preview = state.artistFolderMovePreview;
  const canExecute = Boolean(preview?.can_execute && Number(preview.artist_id) === Number(artist?.id));
  if (executeButton) executeButton.disabled = busy || !canExecute;

  if (!result) return;
  if (!artist) {
    invalidateRenderedHtml(result);
    result.textContent = '先选择画师';
  } else if (state.artistFolderMoveError) {
    invalidateRenderedHtml(result);
    result.textContent = `${t('读取失败：{state}', {state: state.artistFolderMoveError})}`;
  } else if (!preview || Number(preview.artist_id) !== Number(artist.id)) {
    invalidateRenderedHtml(result);
    result.textContent = '';
  } else {
    const conflicts = Array.isArray(preview.conflicts) ? preview.conflicts : [];
    const status = preview.can_execute
      ? t('可以移动')
      : (preview.target_exists ? t('目标文件夹已存在，不会覆盖') : `${t('与现有记录冲突（{conflicts} 处）', {conflicts: conflicts.length})}`);
    const conflictPaths = conflicts.map(row => String(row?.path || '')).filter(Boolean).slice(0, 2);
    const conflictNote = conflicts.length
      ? `<div class="move-warning">${escHtml(conflictPaths.join('；'))}${conflicts.length > 2 ? ` ${t('等 {count} 处', {count: conflicts.length})}` : ''}</div>`
      : '';
    // P6: 来源与去向并排展示，容量随 P1 的 formatSize。
    setHtmlIfChanged(result, `
      <strong>${escHtml(status)}</strong>
      <div class="artist-folder-move-paths">
        <div><span>${t('来源')}</span><code title="${escHtml(preview.source || '')}">${escHtml(preview.source || '')}</code></div>
        <div><span>${t('去向')}</span><code title="${escHtml(preview.target || '')}">${escHtml(preview.target || '')}</code></div>
      </div>
      <span>${joinUiMeta([t('{count} 个文件', {count: Number(preview.item_count || 0)}), preview.total_size != null ? formatSize(preview.total_size) : t('容量未上报')])}</span>
      ${conflictNote}`);
  }
}

export function invalidateArtistFolderMovePreview() {
  state.artistFolderMovePreview = null;
  renderArtistFolderMove();
}

export async function previewArtistFolderMove() {
  const artist = state.currentArtist;
  const rootIndex = artistFolderMoveRootIndex();
  const destination = artistFolderMoveRelativeDestination();
  if (!artist || rootIndex == null || !destination || state.artistFolderMoveLoading) return;
  state.artistFolderMoveLoading = true;
  state.artistFolderMoveError = '';
  renderArtistFolderMove();
  try {
    state.artistFolderMovePreview = await API.postJson(`/api/artists/${artist.id}/folder-move/preview`, {
      root_index: rootIndex,
      destination,
    });
  } catch (error) {
    state.artistFolderMovePreview = null;
    state.artistFolderMoveError = error.message || String(error);
    toast('预览画师文件夹移动失败', 'error');
  } finally {
    state.artistFolderMoveLoading = false;
    renderArtistFolderMove();
  }
}

export async function executeArtistFolderMove() {
  const artist = state.currentArtist;
  const preview = state.artistFolderMovePreview;
  if (!artist || !preview?.can_execute || state.artistFolderMoveLoading) return;
  // P6 确认终稿：路径来自当前有效预览。
  if (!confirm(`${t('将整个画师文件夹从以下位置移动到新位置。 从：{preview} 到：{preview2} 执行前会备份数据库。目标已存在时不会覆盖。', {preview: preview.source || '', preview2: preview.target || ''})}`)) return;
  state.artistFolderMoveLoading = true;
  state.artistFolderMoveError = '';
  renderArtistFolderMove();
  try {
    const moveResult = await API.postJson(`/api/artists/${artist.id}/folder-move/execute`, {
      root_index: Number(preview.target_root_index),
      destination: preview.destination,
    }, {timeoutMs: 600000});
    state.artistFolderMovePreview = null;
    await loadArtists();
    toast(moveResult?.cleanup_error ? '文件夹已移动，但旧目录临时副本清理失败' : '画师文件夹已移动', moveResult?.cleanup_error ? 'error' : 'success');
  } catch (error) {
    state.artistFolderMoveError = error.message || String(error);
    toast('移动画师文件夹失败', 'error');
  } finally {
    state.artistFolderMoveLoading = false;
    renderArtistFolderMove();
  }
}

export function archiveCurrentArtistId() {
  return state.currentArtist ? Number(state.currentArtist.id) : 0;
}

function archiveSettingsPayload(value = state.archiveSettings) {
  return value?.settings && typeof value.settings === 'object' ? value.settings : value;
}

function archiveProfiles(settings = archiveSettingsPayload()) {
  return Array.isArray(settings?.profiles) ? settings.profiles.filter(Boolean) : [];
}

function archiveSelectedProfileId(settings = archiveSettingsPayload()) {
  const profiles = archiveProfiles(settings);
  return String(profiles.find(profile => String(profile.id) === 'default')?.id || profiles[0]?.id || '');
}

function archiveProfileById(profileId, settings = archiveSettingsPayload()) {
  return archiveProfiles(settings).find(profile => String(profile.id) === String(profileId)) || null;
}

function cloneArchiveSettings(settings = archiveSettingsPayload()) {
  return structuredClone(settings || {});
}

// The rule editor holds a user draft between saves: a re-render (the debounced
// draft preview, a plan refresh, or a live update) must not clobber in-progress
// input back to the saved template. Hydrate once, then only refresh the fields
// while they still match the persisted rule.
let archiveEditorHydrated = false;

function populateArchiveProfileEditor(profile) {
  const template = $('#archiveTemplateInput');
  const collision = $('#archiveCollisionSelect');
  if (template) template.value = String(profile?.template || '');
  if (collision) collision.value = ['reject', 'merge'].includes(profile?.collision_strategy) ? profile.collision_strategy : 'suffix';
}

function archiveSettingsFromEditor() {
  const settings = cloneArchiveSettings();
  const profileId = archiveSelectedProfileId(settings);
  const profile = archiveProfileById(profileId, settings);
  const template = String($('#archiveTemplateInput')?.value || '').trim();
  if (!profile || !template) throw new Error('目标文件夹命名不能为空');
  profile.name = 'Default';
  profile.template = template;
  const collision = $('#archiveCollisionSelect')?.value;
  profile.collision_strategy = ['reject', 'merge'].includes(collision) ? collision : 'suffix';
  settings.active_profile_id = profileId;
  settings.default_profile_id = profileId;
  settings.artist_profile_ids = {};
  return settings;
}

async function persistArchiveSettings(artistId) {
  const settings = archiveSettingsFromEditor();
  const result = await API.putJson('/api/folder-renames/settings', {settings, artist_id: artistId});
  state.archiveSettings = archiveSettingsPayload(result) || settings;
}

// S1: the editor is only a draft until 保存规则 commits it; this compares the
// editor against the persisted profile so preview can refuse stale rules.
function archiveEditorIsDirty() {
  const settings = archiveSettingsPayload();
  const profile = archiveProfileById(archiveSelectedProfileId(settings), settings);
  if (!profile) return false;
  const template = String($('#archiveTemplateInput')?.value || '').trim();
  const collision = $('#archiveCollisionSelect')?.value;
  const normalizedCollision = ['reject', 'merge'].includes(collision) ? collision : 'suffix';
  return template !== String(profile.template || '').trim()
    || normalizedCollision !== profile.collision_strategy;
}

export function syncArchiveRuleDirtyState() {
  const ruleStatus = $('#archiveRuleStatus');
  if (!ruleStatus) return;
  if (archiveEditorIsDirty()) {
    if (!ruleStatus.dataset.baseText) ruleStatus.dataset.baseText = ruleStatus.textContent;
    ruleStatus.textContent = '规则未保存（草稿已生效，执行时自动保存）';
  } else if (ruleStatus.dataset.baseText) {
    ruleStatus.textContent = ruleStatus.dataset.baseText;
    delete ruleStatus.dataset.baseText;
  }
  const previewBtn = $('#archivePlansPreviewBtn');
  if (previewBtn) previewBtn.disabled = !archiveCurrentArtistId();
}

let archiveDraftPreviewTimer = null;
let archivePreviewAbortController = null;
let archivePreviewReqSeq = 0;

export function scheduleArchiveDraftPreview(delayMs = 350) {
  if (archiveDraftPreviewTimer) clearTimeout(archiveDraftPreviewTimer);
  archiveDraftPreviewTimer = setTimeout(() => {
    archiveDraftPreviewTimer = null;
    if (archiveEditorIsDirty() && archiveCurrentArtistId()) {
      previewArchivePlans({silent: true}).catch(() => {});
    }
  }, delayMs);
}

export async function saveArchiveSettings() {
  const artistId = archiveCurrentArtistId();
  if (!artistId || isActionBusy('archive-settings-save')) return;
  setActionBusy('archive-settings-save', '', true);
  try {
    await persistArchiveSettings(artistId);
    state.archivePreview = null;
    await loadArchiveWorkbench({keepRun: true});
    toast('整理方式已保存', 'success');
  } catch (e) {
    toast('保存整理方式失败：' + (e.message || e), 'error');
  } finally {
    setActionBusy('archive-settings-save', '', false);
  }
}

export async function previewArchivePlans(options = {}) {
  const artistId = archiveCurrentArtistId();
  if (!artistId) return;
  const isDirty = archiveEditorIsDirty();
  // S1: previewing must not silently save the editor; only 保存规则 persists.
  if (isDirty) {
    syncArchiveRuleDirtyState();
    // 规则未保存：以草稿规则直接生成预览，不提前静默持久化到数据库
  }
  if (archivePreviewAbortController) {
    try { archivePreviewAbortController.abort(); } catch (_) {}
  }
  archivePreviewAbortController = new AbortController();
  const currentSeq = ++archivePreviewReqSeq;
  setActionBusy('archive-preview', '', true);
  try {
    const templateInput = $('#archiveTemplateInput');
    const collisionSelect = $('#archiveCollisionSelect');
    const payload = {
      artist_id: artistId,
      profile_id: archiveSelectedProfileId(),
    };
    if (isDirty && templateInput && templateInput.value.trim()) {
      payload.template = templateInput.value.trim();
    }
    if (isDirty && collisionSelect && collisionSelect.value) {
      payload.collision_strategy = collisionSelect.value;
    }
    const res = await API.postJson('/api/folder-renames/preview', payload, {
      signal: archivePreviewAbortController.signal,
    });
    if (currentSeq !== archivePreviewReqSeq) return;
    // A preview is only valid for the artist it was requested for; switching
    // artists mid-flight must not land artist A's targets on artist B's panel.
    if (archiveCurrentArtistId() !== artistId) return;
    state.archivePreview = res;
    renderArchiveWorkbench();
  } catch (e) {
    if (isAbortError(e)) return;
    if (currentSeq !== archivePreviewReqSeq) return;
    if (archiveCurrentArtistId() !== artistId) return;
    state.archivePreview = {error: e.message || String(e)};
    renderArchiveWorkbench();
    if (!options.silent) toast('预览目标失败：' + (e.message || e), 'error');
  } finally {
    if (currentSeq === archivePreviewReqSeq) {
      setActionBusy('archive-preview', '', false);
    }
  }
}

export async function applyArchiveTemplate() {
  const artistId = archiveCurrentArtistId();
  if (!artistId || isActionBusy('archive-apply')) return;
  const profileId = archiveSelectedProfileId();
  setActionBusy('archive-apply', '', true);
  try {
    await persistArchiveSettings(artistId);
    const result = await API.postJson('/api/folder-renames/apply-template', {
      artist_id: artistId,
      profile_id: profileId,
    }, {timeoutMs: 120000});
    const updated = Number(result.updated || result.applied || 0);
    toast(updated ? `${t('已更新 {updated} 个整理项', {updated: updated})}` : '没有可更新的整理项', updated ? 'success' : 'info');
    if (archiveCurrentArtistId() !== artistId) return;
    state.archivePreview = result.preview || result;
    await loadArchiveWorkbench({keepRun: true});
  } catch (e) {
    toast('更新整理项失败：' + (e.message || e), 'error');
  } finally {
    setActionBusy('archive-apply', '', false);
  }
}

function archivePlanRows(value = state.archivePlans) {
  if (Array.isArray(value)) return value.filter(plan => plan && typeof plan === 'object');
  if (value && Array.isArray(value.plans)) return value.plans.filter(plan => plan && typeof plan === 'object');
  return [];
}

function archivePlanHasTarget(plan) {
  return plan?.plan_kind === 'split_by_tag'
    ? Number(plan.split_action_count || 0) > 0
    : Boolean(plan?.target_folder);
}

function archiveStatusLabel(status) {
  const labels = {
    draft: '草稿',
    needs_date: '缺少有效日期',
    date_conflict: '跨月份冲突',
    needs_tags: '待补角色',
    inconsistent_tags: '角色不一致',
    manual_review: '需人工处理',
    aligned: '已符合规则',
    stale: '已过期',
    ready: '待确认',
    confirmed: '已确认',
    executed: '已整理',
    reverted: '已撤销',
    blocked: '已阻止',
    error: '失败',
  };
  return labels[status] || status || '草稿';
}

function archiveStatusExplanation(plan) {
  const status = plan.status;
  if (status === 'needs_tags') return '文件夹内媒体均未添加角色，请先添加角色后再整理';
  if (status === 'needs_date') return '文件夹内媒体缺少有效识别或手动日期，请在媒体卡片或批量修改中设置日期';
  if (status === 'date_conflict') return '文件夹内媒体的有效日期跨越了多个月份，请统一月份后再整理';
  if (status === 'inconsistent_tags') return '文件会按各自的有效月份和角色分开整理，未加角色的文件保留原处';
  if (status === 'aligned') return '目录已符合 Default 规则，无需整理';
  if (status === 'manual_review') return '此项需要核对，请查看执行记录';
  if (status === 'blocked') return '当前路径不能安全整理，未执行移动';
  if (plan.plan_kind === 'split_by_tag' && status !== 'executed') return '将按每个文件的有效月份和角色分开整理；未加角色的文件保留原处';
  return '';
}

export async function refreshArchivePlans() {
  const artistId = archiveCurrentArtistId();
  if (!artistId) {
    await loadArchiveWorkbench();
    return;
  }
  let refreshFailed = false;
  try {
    await API.post(`/api/folder-renames/refresh?artist_id=${encodeURIComponent(artistId)}`, undefined, {timeoutMs: 120000});
  } catch (e) {
    // S8: a failed refresh must be visible; the list below stays as-is.
    if (!isAbortError(e)) refreshFailed = true;
  }
  await loadArchiveWorkbench();
  if (refreshFailed) toast('刷新整理项失败，当前列表可能不是最新', 'error');
}

// Every workbench load stamps itself. Its result may only reach the shared
// state while it is still the newest load, for the artist it was requested for,
// inside the maintenance request that started it. A late artist-A response must
// not overwrite artist B's rules and plans, and a late failure must not wipe
// them either.
let archiveWorkbenchLoadSeq = 0;

export async function loadArchiveWorkbench(options = {}) {
  // P6: no implicit artist selection any more — entering the organize view
  // with no artist picked shows 先选择画师 and keeps the move actions disabled
  // until the user chooses one from the artist picker.
  const artistId = archiveCurrentArtistId();
  const render = options.render !== false;
  const updateState = options.updateState !== false;
  const fetchOptions = options.signal ? {signal: options.signal} : {};
  const loadSeq = ++archiveWorkbenchLoadSeq;
  const isStale = () => loadSeq !== archiveWorkbenchLoadSeq
    || archiveCurrentArtistId() !== artistId
    || (options.maintenanceSeq != null && !isCurrentRequestSeq('maintenanceLoadSeq', options.maintenanceSeq));
  if (!artistId) {
    if (updateState) {
      state.archiveSettings = null;
      state.archivePlans = [];
      state.archivePreview = null;
      state.archiveRun = null;
    }
    if (render) renderArchiveWorkbench();
    return {plans: []};
  }
  try {
    const [settingsResult, plansResult] = await Promise.all([
      API.get(`/api/folder-renames/settings?artist_id=${encodeURIComponent(artistId)}`, fetchOptions),
      API.get(`/api/folder-renames?artist_id=${encodeURIComponent(artistId)}`, fetchOptions),
    ]);
    const settings = archiveSettingsPayload(settingsResult);
    const plans = archivePlanRows(plansResult);
    if (isStale()) return {settings, plans};
    if (updateState) {
      state.archiveSettings = settings;
      state.archivePlans = plans;
      if (!options.keepPreview) state.archivePreview = null;
      if (!options.keepRun) {
        state.archiveRun = null;
      }
      state.archiveWorkbenchLoading = false;
    }
    if (render) renderArchiveWorkbench();
    return {settings, plans};
  } catch (e) {
    if (isAbortError(e)) throw e;
    if (isStale()) return {plans: []};
    if (updateState) {
      state.archiveSettings = {error: e.message || String(e), profiles: []};
      state.archivePlans = [];
      state.archivePreview = null;
      state.archiveRun = null;
      state.archiveWorkbenchLoading = false;
    }
    if (render) renderArchiveWorkbench();
    return {plans: []};
  }
}

export const ARCHIVE_PLANS_FOLD_THRESHOLD = 5;

function archivePlanNeedsAttention(plan) {
  return ['needs_date', 'date_conflict', 'needs_tags', 'inconsistent_tags', 'manual_review', 'blocked', 'error'].includes(plan?.status);
}

export function setArchivePlanFilter(filter) {
  state.archivePlanFilter = ['ready', 'attention', 'confirmed'].includes(filter) ? filter : 'all';
  state.archivePlansExpanded = false;
  renderArchiveWorkbench();
}

export function toggleArchivePlansFold() {
  state.archivePlansExpanded = !state.archivePlansExpanded;
  renderArchiveWorkbench();
}

export function renderArchiveWorkbench() {
  syncMaintenanceTabBadges();
  const planList = $('#archivePlanList');
  const planSummary = $('#archivePlanSummary');
  const previewSummary = $('#archivePreviewSummary');
  const ruleStatus = $('#archiveRuleStatus');
  const templateInput = $('#archiveTemplateInput');
  const collisionSelect = $('#archiveCollisionSelect');
  if (!planList || !planSummary || !previewSummary || !ruleStatus) return;

  const artistId = archiveCurrentArtistId();
  const controls = [
    $('#archiveProfileSaveBtn'),
    $('#archivePlansRefreshBtn'),
    $('#archivePlansPreviewBtn'),
    $('#archivePlansApplyBtn'),
    $('#archivePlansConfirmAllBtn'),
    $('#archivePlansDryRunBtn'),
    $('#archivePlansExecuteBtn'),
  ].filter(Boolean);

  for (const control of controls) control.disabled = !artistId;
  const settings = archiveSettingsPayload();
  const profile = archiveProfileById(archiveSelectedProfileId(settings), settings);
  if (templateInput) templateInput.disabled = !artistId || !profile;
  if (collisionSelect) collisionSelect.disabled = !artistId || !profile;
  if (!archiveEditorHydrated || !archiveEditorIsDirty()) {
    populateArchiveProfileEditor(profile);
    archiveEditorHydrated = Boolean(profile);
  }

  if (!artistId) {
    ruleStatus.textContent = '选择画师后编辑 Default 命名规则';
    planSummary.textContent = '选择画师后读取整理项';
    previewSummary.textContent = '';
    setHtmlIfChanged(planList, '<div class="move-empty small">选择画师后管理待整理的文件夹</div>');
    const toolsWrap = $('#archivePlanTools');
    if (toolsWrap) toolsWrap.hidden = true;
    const foldWrapEmpty = $('#archivePlansFoldWrap');
    if (foldWrapEmpty) foldWrapEmpty.hidden = true;
    return;
  }

  if (settings?.error) {
    ruleStatus.textContent = `${t('读取 Default 规则失败：{settings}', {settings: settings.error})}`;
  } else if (profile) {
    const collisionLabel = profile.collision_strategy === 'reject'
      ? '冲突跳过'
      : (profile.collision_strategy === 'merge' ? '合并同名文件夹' : '冲突自动编号');
    ruleStatus.textContent = `Default \u00b7 ${collisionLabel}`;
  } else {
    ruleStatus.textContent = 'Default 规则不可用';
  }
  // S1: unsaved editor edits surface as draft state; previewing remains enabled.
  if (archiveEditorIsDirty()) {
    ruleStatus.dataset.baseText = ruleStatus.textContent;
    ruleStatus.textContent = '规则未保存（草稿已生效，执行时自动保存）';
  } else {
    delete ruleStatus.dataset.baseText;
  }
  const previewBtn = $('#archivePlansPreviewBtn');
  if (previewBtn) previewBtn.disabled = !artistId;

  const plans = archivePlanRows();
  const confirmed = plans.filter(plan => plan.status === 'confirmed').length;
  const ready = plans.filter(plan => plan.status === 'ready').length;
  const executed = plans.filter(plan => plan.status === 'executed').length;
  const reverted = plans.filter(plan => plan.status === 'reverted').length;
  const needsAttention = plans.filter(plan => ['needs_date', 'date_conflict', 'needs_tags', 'inconsistent_tags', 'manual_review', 'blocked'].includes(plan.status)).length;
  planSummary.textContent = joinUiMeta([
    `${t('{plans} 个文件夹', {plans: plans.length})}`,
    ready ? `${t('{ready} 待确认', {ready: ready})}` : '',
    confirmed ? `${t('{confirmed} 已确认（将执行）', {confirmed: confirmed})}` : '',
    needsAttention ? `${t('{needsAttention} 需处理', {needsAttention: needsAttention})}` : '',
    executed ? `${t('{executed} 已整理', {executed: executed})}` : '',
    reverted ? `${t('{reverted} 已撤销', {reverted: reverted})}` : '',
  ]);

  if (state.archiveRun?.results?.length) {
    const blocked = state.archiveRun.results.filter(row => row.status === 'error' || row.reason || row.error).length;
    previewSummary.textContent = joinUiMeta([
      `${t(state.archiveRun.dry_run ? '检查完成：{count} 个整理项' : '执行完成：{count} 个整理项', {count: state.archiveRun.results.length})}`,
      blocked ? `${t('{blocked} 个需处理', {blocked: blocked})}` : state.archiveRun.dry_run ? t('全部可以执行') : t('全部成功'),
    ]);
  } else {
    const previewPlans = state.archivePreview?.plans || [];
    if (state.archivePreview?.error) {
      previewSummary.textContent = `${t('预览失败：{state}', {state: state.archivePreview.error})}`;
    } else if (previewPlans.length) {
      const conflicts = state.archivePreview?.conflicts?.length || 0;
      previewSummary.textContent = conflicts
        ? t('{count} 个目标预览，{conflicts} 个冲突', {count: previewPlans.length, conflicts: conflicts})
        : t('{count} 个目标预览，均可应用', {count: previewPlans.length});
    } else {
      previewSummary.textContent = '';
    }
  }

  const isAutoOrganize = Boolean(state.folderRenameAuto?.enabled);
  const confirmAllBtn = $('#archivePlansConfirmAllBtn');
  if (confirmAllBtn) {
    let autoBadge = $('#archiveAutoBadge');
    if (isAutoOrganize) {
      // Auto mode makes manual confirmation meaningless; render the state as a
      // plain badge instead of a disabled button that looks broken.
      confirmAllBtn.hidden = true;
      if (!autoBadge) {
        autoBadge = document.createElement('span');
        autoBadge.id = 'archiveAutoBadge';
        autoBadge.className = 'archive-auto-badge';
        confirmAllBtn.after(autoBadge);
      }
      autoBadge.textContent = t('自动整理已开启（无需确认）');
      autoBadge.title = t('自动整理开启时，符合规则的文件夹将在全库扫描时自动处理，无需手动确认');
    } else {
      confirmAllBtn.hidden = false;
      if (autoBadge) autoBadge.remove();
      const unconfirmedReady = plans.filter(plan => plan.status === 'ready' && archivePlanHasTarget(plan));
      const confirmedPlans = plans.filter(plan => plan.status === 'confirmed');
      if (unconfirmedReady.length > 0) {
        confirmAllBtn.textContent = `${t('全部确认（{unconfirmedReady}）', {unconfirmedReady: unconfirmedReady.length})}`;
        confirmAllBtn.disabled = !artistId;
      } else if (confirmedPlans.length > 0) {
        confirmAllBtn.textContent = `${t('全部取消确认（{confirmedPlans}）', {confirmedPlans: confirmedPlans.length})}`;
        confirmAllBtn.disabled = !artistId;
      } else {
        confirmAllBtn.textContent = t('全部确认');
        confirmAllBtn.disabled = true;
      }
    }
  }

  const toolsWrap = $('#archivePlanTools');
  const searchInput = $('#archivePlanSearch');
  const planQuery = String(searchInput?.value ?? state.archivePlanSearch ?? '').trim();
  const planFilter = ['ready', 'attention', 'confirmed'].includes(state.archivePlanFilter)
    ? state.archivePlanFilter
    : 'all';
  if (toolsWrap) {
    toolsWrap.hidden = plans.length <= ARCHIVE_PLANS_FOLD_THRESHOLD && !planQuery && planFilter === 'all';
  }

  const searchedPlans = planQuery
    ? plans.filter(plan => searchableTextMatches(
        planQuery,
        plan.source_folder,
        plan.target_folder,
        ...(Array.isArray(plan.target_folders) ? plan.target_folders : []),
        archiveStatusLabel(plan.status),
      ))
    : plans;

  const filterCounts = {
    all: searchedPlans.length,
    ready: searchedPlans.filter(plan => plan.status === 'ready').length,
    attention: searchedPlans.filter(archivePlanNeedsAttention).length,
    confirmed: searchedPlans.filter(plan => plan.status === 'confirmed').length,
  };
  const countAllEl = $('#archivePlanCountAll');
  if (countAllEl) countAllEl.textContent = filterCounts.all ? `（${filterCounts.all}）` : '';
  const countReadyEl = $('#archivePlanCountReady');
  if (countReadyEl) countReadyEl.textContent = filterCounts.ready ? `（${filterCounts.ready}）` : '';
  const countAttnEl = $('#archivePlanCountAttention');
  if (countAttnEl) countAttnEl.textContent = filterCounts.attention ? `（${filterCounts.attention}）` : '';
  const countConfEl = $('#archivePlanCountConfirmed');
  if (countConfEl) countConfEl.textContent = filterCounts.confirmed ? `（${filterCounts.confirmed}）` : '';
  if (typeof $$ === 'function') {
    const btns = $$('#archivePlanFilterTags [data-archive-plan-filter]');
    if (btns) {
      btns.forEach(btn => {
        const active = btn.dataset.archivePlanFilter === planFilter;
        btn.classList.toggle('active', active);
        btn.setAttribute?.('aria-pressed', active ? 'true' : 'false');
      });
    }
  }

  let filteredPlans = searchedPlans;
  if (planFilter === 'ready') filteredPlans = searchedPlans.filter(plan => plan.status === 'ready');
  else if (planFilter === 'attention') filteredPlans = searchedPlans.filter(archivePlanNeedsAttention);
  else if (planFilter === 'confirmed') filteredPlans = searchedPlans.filter(plan => plan.status === 'confirmed');

  const foldWrap = $('#archivePlansFoldWrap');
  const foldBtn = $('#archivePlansFoldBtn');

  const shouldFold = !planQuery && planFilter === 'all' && filteredPlans.length > ARCHIVE_PLANS_FOLD_THRESHOLD;
  const isExpanded = Boolean(state.archivePlansExpanded);
  const visiblePlans = (shouldFold && !isExpanded)
    ? filteredPlans.slice(0, ARCHIVE_PLANS_FOLD_THRESHOLD)
    : filteredPlans;

  if (foldWrap && foldBtn) {
    if (shouldFold) {
      foldWrap.hidden = false;
      const hiddenCount = filteredPlans.length - ARCHIVE_PLANS_FOLD_THRESHOLD;
      foldBtn.setAttribute?.('aria-expanded', isExpanded ? 'true' : 'false');
      foldBtn.textContent = isExpanded ? '收起' : `${t('展开剩余 {hiddenCount} 项', {hiddenCount: hiddenCount})}`;
    } else {
      foldWrap.hidden = true;
    }
  }

  const emptyMessage = plans.length && !filteredPlans.length
    ? '<div class="move-empty small">没有匹配的整理项</div>'
    : '<div class="move-empty small">暂无待整理的文件夹</div>';

  setHtmlIfChanged(planList, visiblePlans.length ? visiblePlans.map(plan => {
    const planId = Number(plan.id);
    const locked = plan.status === 'executed';
    const isSplit = plan.plan_kind === 'split_by_tag';
    const splitTargets = (Array.isArray(plan.target_folders) ? plan.target_folders : [])
      .map(value => String(value || '')).filter(Boolean);
    const hasTarget = archivePlanHasTarget(plan);
    const canConfirm = (plan.status === 'ready' || plan.status === 'confirmed') && hasTarget;
    const undoing = isActionBusy('archive-plan-undo', String(planId));
    const canUndo = !isSplit && plan.status === 'executed' && Number.isFinite(planId) && !undoing;
    const target = isSplit ? splitTargets.join('；') : String(plan.target_folder || '');
    const explanation = archiveStatusExplanation(plan);
    const confirmLabel = plan.status === 'confirmed' ? '取消确认' : '确认';
    const confirmBtnMarkup = isAutoOrganize
      ? `<span class="archive-auto-hint" title="${t('自动整理开启时，全库扫描完成后自动处理')}">${t('自动就绪')}</span>`
      : `<button class="btn btn-ghost" type="button" data-archive-plan-confirm="${planId}" ${locked || !canConfirm ? 'disabled' : ''}>${confirmLabel}</button>`;
    const candidateDates = (plan.status === 'date_conflict' || plan.status === 'needs_date') && Array.isArray(plan.candidate_dates)
      ? plan.candidate_dates.filter(item => item && item.date)
      : [];
    const candidateDatesMarkup = candidateDates.length ? `
        <div class="archive-plan-date-candidates">
          <span class="diff-tag">${escHtml(t('选用日期'))}</span>
          ${candidateDates.map(item => {
            const d = String(item.date || '');
            const c = Number(item.count || 0);
            const label = c > 0 ? `${d} (${c})` : d;
            return `<button class="btn btn-ghost archive-date-candidate-btn" type="button" data-archive-plan-pick-date="${escHtml(d)}" data-archive-plan-folder="${escHtml(String(plan.source_folder || ''))}" title="${escHtml(t('将该文件夹统一设为 {date}', {date: d}))}">${escHtml(label)}</button>`;
          }).join('')}
        </div>` : '';
    return `
      <div class="archive-plan-row${plan.status === 'executed' ? ' executed' : ''}${plan.status === 'reverted' ? ' reverted' : ''}" data-archive-plan-id="${planId}">
        <div class="archive-plan-row-head">
          <code title="${escHtml(String(plan.source_folder || ''))}">${escHtml(String(plan.source_folder || '-'))}</code>
          <span class="archive-plan-status ${escHtml(String(plan.status || 'draft'))}">${escHtml(archiveStatusLabel(plan.status))}</span>
        </div>
        <div class="archive-plan-diff">
          <div class="archive-diff-source" title="${escHtml(String(plan.source_folder || ''))}">
            <span class="diff-tag">原路径</span>
            <code>${escHtml(String(plan.source_folder || '-'))}</code>
          </div>
          <span class="archive-diff-arrow">➔</span>
          <div class="archive-diff-target" title="${escHtml(target)}">
            <span class="diff-tag">归档至</span>
            <code>${escHtml(target || t('（未生成目标路径）'))}</code>
          </div>
        </div>
        ${explanation ? `<div class="archive-plan-preview${plan.status === 'aligned' ? '' : ' blocked'}">${escHtml(explanation)}</div>` : ''}
        ${candidateDatesMarkup}
        <div class="archive-plan-row-actions">
          <span>${plan.file_count ? t('{count} 项', {count: plan.file_count}) : ''}</span>
          <div class="archive-plan-row-controls">
            <button class="btn btn-ghost" type="button" data-archive-plan-jump="${planId}" title="${t('在画库中定位对应文件夹')}">${t('在画库中定位')}</button>
            ${plan.status === 'needs_tags' ? `<button class="btn btn-ghost" type="button" data-archive-plan-annotate="${planId}" title="${t('为该文件夹设置角色')}">${t('设置角色')}</button>` : ''}
            ${(plan.status === 'needs_date' || plan.status === 'date_conflict') ? `<button class="btn btn-ghost" type="button" data-archive-plan-annotate="${planId}" title="${t('为该文件夹设置日期')}">${t('设置日期')}</button>` : ''}
            ${confirmBtnMarkup}
            ${plan.status === 'executed' && !isSplit ? `<button class="btn btn-ops" type="button" data-archive-plan-undo="${planId}" ${canUndo ? '' : 'disabled'} ${undoing ? 'aria-busy="true"' : ''}>${undoing ? '撤销中' : '撤销整理'}</button>` : ''}
          </div>
        </div>
      </div>`;
  }).join('') : emptyMessage);
}

export async function jumpToArchivePlanFolder(planId) {
  const pid = Number(planId);
  const plan = (state.archivePlans || []).find(p => Number(p.id) === pid);
  if (!plan) return;
  const targetFolder = String(plan.status === 'executed' && plan.target_folder ? plan.target_folder : (plan.source_folder || '')).trim();
  if (!targetFolder) {
    toast('无有效文件夹路径', 'warn');
    return;
  }
  const aid = Number(plan.artist_id || archiveCurrentArtistId());
  if (!Number.isFinite(aid) || aid <= 0) {
    toast('未关联画师', 'warn');
    return;
  }
  if (!state.artists.length) await loadArtists();
  const artist = state.artists.find(item => Number(item.id) === aid);
  if (!artist) {
    toast('目标画师不存在', 'error');
    return;
  }

  let folders = (state.currentArtist && Number(state.currentArtist.id) === aid && state.folders)
    ? state.folders
    : null;
  if (!folders) {
    try {
      folders = await API.get(`/api/folders?artist_id=${aid}`);
    } catch {
      folders = null;
    }
  }

  const exists = folderTreeHasPath(folders, targetFolder);
  if (exists) {
    state.returnToView = 'organize';
    applyMode('browse', {skipLoad: true});
    await selectArtist(aid, {loadItems: false});
    selectFolder(targetFolder);
  } else {
    const ok = await copyText(targetFolder);
    toast(ok ? '未在画库树中直接匹配到文件夹，已复制路径至剪贴板' : '未在画库树中直接匹配到文件夹', 'info');
  }
}

export async function toggleArchivePlanConfirmation(planId) {
  const plan = archivePlanRows().find(item => Number(item.id) === Number(planId));
  if (!plan || isActionBusy('archive-plan-confirm', String(planId))) return;
  const endpoint = plan.status === 'confirmed' ? 'unconfirm' : 'reconfirm';
  setActionBusy('archive-plan-confirm', String(planId), true);
  try {
    await API.post(`/api/folder-renames/plans/${Number(planId)}/${endpoint}`);
    await loadArchiveWorkbench();
    toast(plan.status === 'confirmed' ? '已取消确认' : '整理项已确认', 'success');
  } catch (e) {
    toast('更新整理项失败：' + (e.message || e), 'error');
  } finally {
    setActionBusy('archive-plan-confirm', String(planId), false);
  }
}

export async function toggleAllArchivePlansConfirmation() {
  const artistId = archiveCurrentArtistId();
  if (!artistId || isActionBusy('archive-confirm-all')) return;
  const plans = archivePlanRows();
  const unconfirmedReady = plans.filter(plan => plan.status === 'ready' && archivePlanHasTarget(plan));
  setActionBusy('archive-confirm-all', '', true);
  try {
    if (unconfirmedReady.length > 0) {
      const result = await API.postJson('/api/folder-renames/confirm-all', {artist_id: artistId});
      const count = Number(result?.confirmed || 0);
      toast(count ? `${t('已全部确认 {count} 个整理项', {count: count})}` : '没有可确认的整理项', count ? 'success' : 'info');
    } else {
      const result = await API.postJson('/api/folder-renames/unconfirm-all', {artist_id: artistId});
      const count = Number(result?.unconfirmed || 0);
      toast(`${t('已全部取消确认（{count} 个整理项）', {count: count})}`, 'info');
    }
    await loadArchiveWorkbench();
  } catch (e) {
    toast('批量确认失败：' + (e.message || e), 'error');
  } finally {
    setActionBusy('archive-confirm-all', '', false);
  }
}

export async function undoArchivePlan(planId) {
  const id = Number(planId);
  const plan = archivePlanRows().find(item => Number(item.id) === id);
  if (!plan || !Number.isFinite(id) || plan.status !== 'executed' || isActionBusy('archive-plan-undo', String(id))) return;
  const source = String(plan.source_folder || '原始位置');
  const target = String(plan.target_folder || '整理后的位置');
  if (!window.confirm(`${t('确定要撤销本次整理吗？ 将把「{target}」恢复至原始路径「{source}」。', {target: target, source: source})}`)) return;
  setActionBusy('archive-plan-undo', String(id), true);
  renderArchiveWorkbench();
  try {
    const result = await API.post(`/api/folder-renames/plans/${id}/undo`, undefined, {timeoutMs: 600000});
    if (result?.ok === false) throw new Error(archiveUndoFailureLabel(result.message || result.reason));
    await Promise.all([
      loadArchiveWorkbench({render: false}),
      loadOperationLog({render: false}),
    ]);
    renderArchiveWorkbench();
    renderOperationLog();
    toast(result?.message || '整理已撤销', 'success');
  } catch (e) {
    const reason = e?.body?.message || e?.body?.reason || e?.body?.error
      || e?.detail?.message || e?.detail?.reason || e?.message || e;
    toast('撤销整理失败：' + archiveUndoFailureLabel(reason), 'error');
  } finally {
    setActionBusy('archive-plan-undo', String(id), false);
    renderArchiveWorkbench();
  }
}

function archiveUndoFailureLabel(reason) {
  const labels = {
    plan_not_found: '整理项不存在',
    plan_not_executed: '该整理项当前不能撤销',
    not_executed: '该整理项当前不能撤销',
    artist_missing: '画师目录不存在',
    target_missing: '整理后的文件夹不存在',
    target_not_directory: '整理后的位置不是文件夹',
    source_exists: '原始位置已被占用',
    stale_state: '整理项状态已变更，请刷新后重试',
    outside_artist: '路径不在画师目录内',
  };
  return labels[reason] || String(reason || '当前无法撤销整理');
}

export async function executeArchivePlans(dryRun) {
  const artistId = archiveCurrentArtistId();
  if (!artistId || isActionBusy('archive-plan-execute')) return;
  const isDirty = archiveEditorIsDirty();
  const template = String($('#archiveTemplateInput')?.value || '').trim();
  const plans = archivePlanRows();
  const unconfirmedReady = plans.filter(p => p.status === 'ready' && archivePlanHasTarget(p));
  const confirmMsg = isDirty
    ? `${t('确定要执行整理操作吗？ 将同时保存当前修改的规则模板「{template}」并执行整理。系统将在执行前自动创建数据库备份，确保数据安全。', {template: template})}`
    : t('确定要执行整理操作吗？\n系统将在执行前自动创建数据库备份，确保数据安全。');
  if (!dryRun && !window.confirm(confirmMsg)) return;
  setActionBusy('archive-plan-execute', '', true);
  try {
    if (!dryRun && isDirty) {
      try {
        await persistArchiveSettings(artistId);
        if (archiveCurrentArtistId() === artistId) {
          syncArchiveRuleDirtyState();
        }
      } catch (saveErr) {
        toast('保存整理规则失败，已中止整理：' + (saveErr.message || saveErr), 'error');
        return;
      }
    }
    const isAuto = Boolean(state.folderRenameAuto?.enabled);
    // S2: 检查（dry run）never confirms; and an auto-confirm failure must be
    // visible instead of silently falling through to execution.
    if (!dryRun && isAuto && unconfirmedReady.length > 0) {
      try {
        await API.postJson('/api/folder-renames/confirm-all', {artist_id: artistId});
      } catch (e) {
        toast('自动确认待整理项失败：' + (e.message || e), 'error');
        return;
      }
    }
    const result = await API.postJson('/api/folder-renames/execute', {artist_id: artistId, dry_run: Boolean(dryRun)}, {timeoutMs: 600000});
    const rows = result.results || [];
    const successful = rows.filter(row => row.status === (dryRun ? 'dry_run' : 'executed')).length;
    const failed = rows.filter(row => row.status === 'error').length;
    const skipped = Math.max(0, rows.length - successful - failed);
    if (dryRun && successful === 0) {
      const confirmed = plans.filter(p => p.status === 'confirmed' && archivePlanHasTarget(p));
      if (confirmed.length > 0) {
        toast(`${t('检查完成：0 个可执行（{confirmed} 个已确认但未通过检查）', {confirmed: confirmed.length})}`, 'info');
      } else if (unconfirmedReady.length > 0) {
        toast(`${t('检查完成：0 个可执行（{unconfirmedReady} 个待确认）', {unconfirmedReady: unconfirmedReady.length})}`, 'info');
      } else {
        toast('检查完成：0 个可执行', 'info');
      }
    } else if (!dryRun && failed > 0) {
      // S9: a mixed run must not read as a full success.
      toast((skipped ? t('部分整理失败：{successful} 个成功、{skipped} 个跳过、{failed} 个失败', {successful, skipped, failed}) : t('部分整理失败：{successful} 个成功、{failed} 个失败', {successful, failed})), 'error');
    } else {
      toast(dryRun ? `${t('检查完成：{successful} 个整理项可执行', {successful: successful})}` : `${t('整理完成：{successful} 个整理项', {successful: successful})}`, successful ? 'success' : 'info');
    }
    if (archiveCurrentArtistId() !== artistId) return;
    state.archiveRun = {dry_run: Boolean(dryRun), results: result.results || [], execution: result};
    await loadArchiveWorkbench({keepRun: true});
  } catch (e) {
    toast((dryRun ? '执行检查失败：' : '整理操作失败：') + (e.message || e), 'error');
  } finally {
    setActionBusy('archive-plan-execute', '', false);
  }
}

// Late imports closing the organize <-> records cycle; undoArchivePlan refreshes
// the operation log after a successful undo.
import { loadOperationLog, renderOperationLog } from './records.js';


export async function annotateArchivePlan(planId) {
  const pid = Number(planId);
  const plan = (state.archivePlans || []).find(p => Number(p.id) === pid);
  if (!plan) return;
  const aid = Number(plan.artist_id || archiveCurrentArtistId());
  // Each gap gets its own fix: needs_tags lacks roles, needs_date lacks a valid
  // date. The date gap cannot be closed by tagging, so it asks for a date and
  // sends the manual_date the annotate endpoint already accepts.
  if (plan.status === 'needs_date' || plan.status === 'date_conflict') {
    const rawDate = window.prompt(`${t('为「{plan}」设置日期（YYYY-MM 或 YYYY-MM-DD）：', {plan: plan.source_folder})}`);
    if (rawDate == null || !rawDate.trim()) return;
    const manualDate = rawDate.trim();
    if (!/^\d{4}-\d{2}(-\d{2})?$/.test(manualDate)) {
      toast('日期格式：YYYY-MM 或 YYYY-MM-DD', 'error');
      return;
    }
    try {
      await API.postJson('/api/folders/annotate', {
        artist_id: aid,
        folder: plan.source_folder,
        manual_date: manualDate,
      });
      toast(`${t('已设置日期 {manualDate}', {manualDate: manualDate})}`, 'success');
      await loadArchiveWorkbench({keepPreview: true});
    } catch (e) {
      toast('设置日期失败：' + (e.message || e), 'error');
    }
    return;
  }
  const tagName = window.prompt(`${t('为「{plan}」补充角色：', {plan: plan.source_folder})}`);
  if (!tagName || !tagName.trim()) return;
  try {
    await API.postJson('/api/folders/annotate', {
      artist_id: aid,
      folder: plan.source_folder,
      tag_names: [tagName.trim()],
      mode: 'add',
    });
    toast('已设置角色并更新计划', 'success');
    await loadArchiveWorkbench({keepPreview: true});
  } catch (e) {
    toast('设置角色失败：' + (e.message || e), 'error');
  }
}

export async function pickArchivePlanDate(sourceFolder, dateValue) {
  const folder = String(sourceFolder || '').trim();
  const manualDate = String(dateValue || '').trim();
  const aid = Number(archiveCurrentArtistId());
  if (!folder || !manualDate || !aid) return;
  if (isActionBusy('archive-plan-pick-date', `${aid}:${folder}`)) return;
  setActionBusy('archive-plan-pick-date', `${aid}:${folder}`, true);
  try {
    await API.postJson('/api/folders/annotate', {
      artist_id: aid,
      folder,
      manual_date: manualDate,
    });
    toast(`${t('已设置日期 {manualDate}', {manualDate})}`, 'success');
    await loadArchiveWorkbench({keepPreview: true});
  } catch (e) {
    toast('设置日期失败：' + (e.message || e), 'error');
  } finally {
    setActionBusy('archive-plan-pick-date', `${aid}:${folder}`, false);
  }
}
