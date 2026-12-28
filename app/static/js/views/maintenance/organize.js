// Maintenance organize (organize): artist folder move, folder archive
// workbench (template editor, plan list, execute/undo), and safety primitives.

import { API } from '../../api.js';
import { state, isActionBusy, setActionBusy, isCurrentRequestSeq } from '../../store.js';
import {
  $, $$, escHtml, formatSize, formatServerTime, joinUiMeta, isAbortError,
  copyText, folderTreeHasPath, buttonIcon, searchableTextMatches,
} from '../../utils.js';
import { toast, logUiAction } from '../../logging.js';
import { t } from '../../i18n.js';
import { createArtistSelectCombobox } from '../../combobox.js';
import { loadArtists, selectArtist } from '../../router.js';
import { applyMode } from '../../events.js';
import { selectFolder } from '../sidebar.js';
import { renderDownloadArtistFolder } from './downloads.js';
import { syncMaintenanceTabBadges, setHtmlIfChanged, invalidateRenderedHtml } from './index.js';
import { loadOperationLog, renderOperationLog } from './records.js';
import {
  bindOnceDelegated, createFoldableList, loadEndpoint, runBusyAction,
  errMsg, fetchOpts, elVal, setElVal, setElText, setElDisabled, setElHidden,
  setPressed, htmlEmpty, htmlBtn, htmlSection, htmlArtistOpts,
} from './shared.js';

export const ARCHIVE_PLANS_FOLD_THRESHOLD = 5;

const ARCHIVE_STATUS_LABELS = {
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

const ARCHIVE_STATUS_EXPLANATIONS = {
  needs_tags: '文件夹内媒体均未添加角色，请先添加角色后再整理',
  needs_date: '文件夹内媒体缺少有效识别或手动日期，请在媒体卡片或批量修改中设置日期',
  date_conflict: '文件夹内媒体的有效日期跨越了多个月份，请统一月份后再整理',
  inconsistent_tags: '文件会按各自的有效月份和角色分开整理，未加角色的文件保留原处',
  aligned: '目录已符合 Default 规则，无需整理',
  manual_review: '此项需要核对，请查看执行记录',
  blocked: '当前路径不能安全整理，未执行移动',
};

const ARCHIVE_UNDO_FAILURE_LABELS = {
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

const ATTENTION_STATUSES = new Set([
  'needs_date', 'date_conflict', 'needs_tags',
  'inconsistent_tags', 'manual_review', 'blocked', 'error',
]);

const WORKBENCH_BTNS = [
  '#archiveProfileSaveBtn', '#archivePlansRefreshBtn', '#archivePlansPreviewBtn',
  '#archivePlansApplyBtn', '#archivePlansConfirmAllBtn',
  '#archivePlansDryRunBtn', '#archivePlansExecuteBtn',
];

let archiveEditorHydrated = false;
let archiveDraftPreviewTimer = null;
let archivePreviewAbortController = null;
let archivePreviewReqSeq = 0;
let archiveWorkbenchLoadSeq = 0;
let organizeSafetyRefreshInFlight = null;

const archivePlansFold = createFoldableList({
  stateKey: 'archivePlansExpanded',
  threshold: ARCHIVE_PLANS_FOLD_THRESHOLD,
  wrapSel: '#archivePlansFoldWrap',
  btnSel: '#archivePlansFoldBtn',
  render: renderArchiveWorkbench,
});

export async function loadArtistFolderMove(options = {}) {
  await loadEndpoint(
    async () => {
      const result = await API.get('/api/media-roots', fetchOpts(options));
      state.artistFolderMoveRoots = Array.isArray(result?.roots) ? result.roots : [];
      state.artistFolderMoveError = '';
    },
    {
      shouldRender: false,
      onError: error => {
        state.artistFolderMoveRoots = [];
        state.artistFolderMoveError = errMsg(error);
      },
    },
  );
}

function artistFolderDefaultName(artist) {
  const path = String(artist?.path || '').replace(/\\/g, '/').replace(/\/+$/, '');
  return path.split('/').pop() || String(artist?.name || '').trim();
}

function artistFolderMoveRelativeDestination() {
  const parent = String(state.artistFolderMoveParentPath || '').replace(/^\/+|\/+$/g, '');
  const name = elVal('#artistFolderMoveDestination').trim();
  return [parent, name].filter(Boolean).join('/');
}

function parseRootIdx(sel) {
  const idx = Number($(sel)?.value);
  return Number.isInteger(idx) ? idx : null;
}

const artistFolderMoveRootIndex = () => parseRootIdx('#artistFolderMoveRoot');
const directoryPickerRootIndex = () => parseRootIdx(
  state.directoryPickerPurpose === 'downloadArtist'
    ? '#downloadSubscriptionRoot'
    : '#artistFolderMoveRoot',
);

const directoryPickerRoots = () => {
  const roots = state.directoryPickerPurpose === 'downloadArtist'
    ? state.downloadArtistRoots
    : state.artistFolderMoveRoots;
  return Array.isArray(roots) ? roots : [];
};

export function closeDirectoryPicker() {
  const dialog = $('#artistFolderMoveDirectoryDialog');
  if (dialog?.open) dialog.close();
}

export function renderDirectoryPicker() {
  const path = $('#artistFolderMoveDirectoryPath');
  const list = $('#artistFolderMoveDirectoryList');
  const up = $('#artistFolderMoveDirectoryUpBtn');
  const select = $('#artistFolderMoveDirectorySelectBtn');
  if (!path || !list || !up || !select) return;
  setElText(
    '#artistFolderMoveDirectoryDialogTitle',
    state.directoryPickerPurpose === 'downloadArtist' ? '选择新增目录的位置' : '选择目标存储目录',
  );
  const currentPath = state.directoryPickerPath || '';
  const root = directoryPickerRoots().find(
    item => Number(item.index) === directoryPickerRootIndex(),
  );
  const rootLabel = root?.label || root?.path || '媒体目录';
  const segments = currentPath ? currentPath.split('/').filter(Boolean) : [];
  const crumbBtn = (val, label) => (
    `<button class="artist-folder-breadcrumb-item" type="button"`
    + ` data-artist-folder-breadcrumb="${escHtml(val)}">${escHtml(label)}</button>`
  );
  let trail = crumbBtn('', rootLabel);
  let cur = '';
  segments.forEach((seg, i) => {
    cur = cur ? `${cur}/${seg}` : seg;
    trail += ' <span class="artist-folder-breadcrumb-sep" aria-hidden="true">/</span> ';
    trail += i === segments.length - 1
      ? `<span class="artist-folder-breadcrumb-current">${escHtml(seg)}</span>`
      : crumbBtn(cur, seg);
  });
  path.innerHTML = trail;
  up.disabled = state.directoryPickerLoading || !currentPath;
  select.disabled = state.directoryPickerLoading;
  select.textContent = state.directoryPickerLoading ? '读取中' : '确定选择此目录';

  const filterText = String(state.directoryPickerFilter || '').trim().toLowerCase();
  const entries = state.directoryPickerEntries || [];
  const filtered = filterText
    ? entries.filter(n => String(n).toLowerCase().includes(filterText))
    : entries;
  list.innerHTML = state.directoryPickerLoading
    ? htmlEmpty(t('读取目录中'))
    : (filtered.length
      ? filtered.map(name => (
        `<button class="artist-folder-picker-entry" type="button"`
        + ` data-artist-folder-directory="${escHtml(name)}">`
        + `<span class="artist-folder-entry-icon" aria-hidden="true">${buttonIcon('folder')}</span>`
        + `<span class="artist-folder-entry-name" data-i18n-skip>${escHtml(name)}</span>`
        + `</button>`
      )).join('')
      : htmlEmpty(filterText ? t('未找到匹配的文件夹') : t('这个目录下没有可进入的文件夹')));
}

export async function loadDirectoryPicker(path = '') {
  const rootIndex = directoryPickerRootIndex();
  if (rootIndex == null || state.directoryPickerLoading) return;
  state.directoryPickerFilter = '';
  setElVal('#artistFolderMoveDirectorySearch', '');
  state.directoryPickerLoading = true;
  renderDirectoryPicker();
  try {
    const params = new URLSearchParams({ root_index: String(rootIndex) });
    if (path) params.set('path', path);
    const result = await API.get(`/api/media-roots/directories?${params}`);
    state.directoryPickerPath = String(result?.path || '');
    state.directoryPickerEntries = Array.isArray(result?.directories) ? result.directories : [];
  } catch (error) {
    state.directoryPickerEntries = [];
    toast('读取目录失败：' + errMsg(error), 'error');
  } finally {
    state.directoryPickerLoading = false;
    renderDirectoryPicker();
  }
}

export async function openDirectoryPicker(purpose, opener) {
  const dialog = $('#artistFolderMoveDirectoryDialog');
  if (!dialog || typeof dialog.showModal !== 'function') return;
  state.directoryPickerPurpose = purpose;
  if ((purpose === 'artistMove' && !state.currentArtist) || directoryPickerRootIndex() == null) {
    return;
  }
  state.directoryPickerPath = '';
  state.directoryPickerEntries = [];
  state.directoryPickerFilter = '';
  setElVal('#artistFolderMoveDirectorySearch', '');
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
    if (!$('#artistFolderMoveDestination')) return;
    state.artistFolderMoveParentPath = path;
    invalidateArtistFolderMovePreview();
  }
  closeDirectoryPicker();
}

export function renderOrganizeScopeArtist() {
  const scopeArtist = $('#organizeScopeArtist');
  if (scopeArtist) {
    const name = state.currentArtist?.name ? String(state.currentArtist.name) : '';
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
  onPick: val => { if (val) switchOrganizeArtist(val); },
  idPrefix: 'organize-artist-option-',
});

export const bindOrganizeArtistCombo = () => organizeArtistCombobox.bind();
export const closeOrganizeArtistComboIfOutside = target => (
  organizeArtistCombobox.closeIfOutside(target)
);

export function renderOrganizeArtistSelect() {
  const select = $('#organizeArtistSelect');
  if (!select) return;
  const artists = Array.isArray(state.artists) ? state.artists : [];
  const currentId = state.currentArtist ? Number(state.currentArtist.id) : null;
  const currentIndex = currentId != null
    ? artists.findIndex(a => Number(a.id) === currentId)
    : -1;
  const options = [
    '<option value="">选择画师...</option>',
    ...artists.map(a => {
      const sel = currentId === Number(a.id) ? ' selected' : '';
      const label = a.name || a.path || t('画师 #{id}', { id: a.id });
      return `<option value="${Number(a.id)}"${sel} data-i18n-skip>${escHtml(label)}</option>`;
    }),
  ];
  const nextVal = currentId != null ? String(currentId) : '';
  setHtmlIfChanged(select, options.join(''));
  if (select.value !== nextVal) select.value = nextVal;
  organizeArtistCombobox.bind();
  organizeArtistCombobox.sync();
  setElDisabled('#organizeArtistPrevBtn', currentIndex <= 0);
  setElDisabled('#organizeArtistNextBtn', currentIndex < 0 || currentIndex >= artists.length - 1);
}

export async function switchOrganizeArtist(targetArtistId) {
  const id = Number(targetArtistId);
  if (!id) return;
  state.archivePlanSearch = '';
  state.archivePlanFilter = 'all';
  state.archivePlansExpanded = false;
  setElVal('#archivePlanSearch', '');
  const beforeSeq = state.maintenanceLoadSeq || 0;
  await selectArtist(id, { history: false, loadItems: false });
  if (state.mode !== 'moves' || (state.maintenanceLoadSeq || 0) === beforeSeq) {
    await Promise.all([loadArtistFolderMove(), loadArchiveWorkbench()]);
    renderArtistFolderMove();
    renderArchiveWorkbench();
  }
}

export async function stepOrganizeArtist(direction) {
  const artists = Array.isArray(state.artists) ? state.artists : [];
  const currentId = state.currentArtist ? Number(state.currentArtist.id) : null;
  const idx = currentId != null ? artists.findIndex(a => Number(a.id) === currentId) : -1;
  const target = artists[direction === 'next' ? idx + 1 : idx - 1];
  if (target) await switchOrganizeArtist(target.id);
}

export function renderArtistFolderMove() {
  const panel = $('#artistFolderMovePanel');
  if (!panel) return;
  const artist = state.currentArtist;
  renderOrganizeScopeArtist();
  const rootSelect = $('#artistFolderMoveRoot');
  const artistKey = artist ? String(artist.id) : '';
  const changedArtist = panel.dataset.artistId !== artistKey;
  panel.dataset.artistId = artistKey;

  setElText('#artistFolderMoveSource', artist?.path || '选择画师');
  if (changedArtist) {
    setElVal('#artistFolderMoveDestination', artist ? artistFolderDefaultName(artist) : '');
    state.artistFolderMoveParentPath = '';
  }
  const selectedRoot = changedArtist
    ? ''
    : String(rootSelect?.value ?? state.artistFolderMovePreview?.target_root_index ?? '');
  if (rootSelect) {
    setHtmlIfChanged(rootSelect, state.artistFolderMoveRoots.map(r => {
      const label = r.label || r.path || t('目录 {index}', { index: +r.index + 1 });
      return `<option value="${Number(r.index)}" data-i18n-skip>${escHtml(label)}</option>`;
    }).join(''));
    const hasRoot = selectedRoot
      && state.artistFolderMoveRoots.some(r => String(r.index) === selectedRoot);
    if (hasRoot && rootSelect.value !== selectedRoot) rootSelect.value = selectedRoot;
  }
  setElText('#artistFolderMoveParent', state.artistFolderMoveParentPath || '根目录');
  const root = state.artistFolderMoveRoots.find(
    item => Number(item.index) === Number(rootSelect?.value),
  );
  const rootLabel = root ? String(root.label || root.path || '').replace(/\/+$/, '') : '';
  const relative = artistFolderMoveRelativeDestination();
  setElText('#artistFolderMoveTarget', rootLabel && relative ? `${rootLabel}/${relative}` : '');

  const busy = state.artistFolderMoveLoading;
  const available = Boolean(artist && state.artistFolderMoveRoots.length && relative);
  setElDisabled('#artistFolderMoveRoot', busy || !artist);
  setElDisabled('#artistFolderMoveDestination', busy || !artist);
  setElDisabled('#artistFolderMoveBrowseBtn', busy || !artist || !state.artistFolderMoveRoots.length);
  setElDisabled('#artistFolderMovePreviewBtn', busy || !available);
  setElText('#artistFolderMovePreviewBtn', busy ? '处理中' : '预览');
  const preview = state.artistFolderMovePreview;
  const canExec = Boolean(preview?.can_execute && Number(preview.artist_id) === Number(artist?.id));
  setElDisabled('#artistFolderMoveExecuteBtn', busy || !canExec);

  const result = $('#artistFolderMoveResult');
  if (!result) return;
  if (!artist || state.artistFolderMoveError || !preview
      || Number(preview.artist_id) !== Number(artist.id)) {
    invalidateRenderedHtml(result);
    result.textContent = !artist ? '先选择画师'
      : state.artistFolderMoveError
        ? t('读取失败：{state}', { state: state.artistFolderMoveError })
        : '';
    return;
  }
  const conflicts = Array.isArray(preview.conflicts) ? preview.conflicts : [];
  const status = preview.can_execute
    ? t('可以移动')
    : (preview.target_exists
      ? t('目标文件夹已存在，不会覆盖')
      : t('与现有记录冲突（{conflicts} 处）', { conflicts: conflicts.length }));
  const conflictPaths = conflicts.map(r => String(r?.path || '')).filter(Boolean).slice(0, 2);
  const moreConflicts = conflicts.length > 2
    ? ` ${t('等 {count} 处', { count: conflicts.length })}`
    : '';
  const conflictNote = conflicts.length
    ? `<div class="move-warning">${escHtml(conflictPaths.join('；'))}${moreConflicts}</div>`
    : '';
  const metaText = joinUiMeta([
    t('{count} 个文件', { count: Number(preview.item_count || 0) }),
    preview.total_size != null ? formatSize(preview.total_size) : t('容量未上报'),
  ]);
  const srcEsc = escHtml(preview.source || '');
  const dstEsc = escHtml(preview.target || '');
  setHtmlIfChanged(
    result,
    `<strong>${escHtml(status)}</strong><div class="artist-folder-move-paths">`
    + `<div><span>${t('来源')}</span><code title="${srcEsc}">${srcEsc}</code></div>`
    + `<div><span>${t('去向')}</span><code title="${dstEsc}">${dstEsc}</code></div></div>`
    + `<span>${metaText}</span>${conflictNote}`,
  );
}

export function invalidateArtistFolderMovePreview() {
  state.artistFolderMovePreview = null;
  renderArtistFolderMove();
}

async function runArtistMoveAction(fn, errToastMsg, onFail) {
  state.artistFolderMoveLoading = true;
  state.artistFolderMoveError = '';
  renderArtistFolderMove();
  try {
    await fn();
  } catch (error) {
    onFail?.();
    state.artistFolderMoveError = errMsg(error);
    toast(errToastMsg, 'error');
  } finally {
    state.artistFolderMoveLoading = false;
    renderArtistFolderMove();
  }
}

export async function previewArtistFolderMove() {
  const artist = state.currentArtist;
  const rootIndex = artistFolderMoveRootIndex();
  const destination = artistFolderMoveRelativeDestination();
  if (!artist || rootIndex == null || !destination || state.artistFolderMoveLoading) return;
  await runArtistMoveAction(
    async () => {
      state.artistFolderMovePreview = await API.postJson(
        `/api/artists/${artist.id}/folder-move/preview`,
        { root_index: rootIndex, destination },
      );
    },
    '预览画师文件夹移动失败',
    () => { state.artistFolderMovePreview = null; },
  );
}

export async function executeArtistFolderMove() {
  const artist = state.currentArtist;
  const preview = state.artistFolderMovePreview;
  if (!artist || !preview?.can_execute || state.artistFolderMoveLoading) return;
  if (!confirm(t(
    '将整个画师文件夹从以下位置移动到新位置。 从：{preview} 到：{preview2} 执行前会备份数据库。目标已存在时不会覆盖。',
    { preview: preview.source || '', preview2: preview.target || '' },
  ))) return;
  await runArtistMoveAction(
    async () => {
      const moveResult = await API.postJson(
        `/api/artists/${artist.id}/folder-move/execute`,
        { root_index: Number(preview.target_root_index), destination: preview.destination },
        { timeoutMs: 600000 },
      );
      state.artistFolderMovePreview = null;
      await loadArtists();
      const hasErr = Boolean(moveResult?.cleanup_error);
      toast(
        hasErr ? '文件夹已移动，但旧目录临时副本清理失败' : '画师文件夹已移动',
        hasErr ? 'error' : 'success',
      );
    },
    '移动画师文件夹失败',
  );
}

export function archiveCurrentArtistId() {
  return state.currentArtist ? Number(state.currentArtist.id) : 0;
}

const archiveSettingsPayload = (v = state.archiveSettings) => (
  v?.settings && typeof v.settings === 'object' ? v.settings : v
);
const archiveProfiles = (s = archiveSettingsPayload()) => (
  Array.isArray(s?.profiles) ? s.profiles.filter(Boolean) : []
);
const archiveSelectedProfileId = (s = archiveSettingsPayload()) => {
  const list = archiveProfiles(s);
  return String(list.find(p => String(p.id) === 'default')?.id || list[0]?.id || '');
};
const archiveProfileById = (id, s = archiveSettingsPayload()) => (
  archiveProfiles(s).find(p => String(p.id) === String(id)) || null
);
const normalizeCollision = v => (['reject', 'merge'].includes(v) ? v : 'suffix');

function populateArchiveProfileEditor(profile) {
  setElVal('#archiveTemplateInput', String(profile?.template || ''));
  setElVal('#archiveCollisionSelect', normalizeCollision(profile?.collision_strategy));
}

function archiveSettingsFromEditor() {
  const settings = structuredClone(archiveSettingsPayload() || {});
  const profileId = archiveSelectedProfileId(settings);
  const profile = archiveProfileById(profileId, settings);
  const template = elVal('#archiveTemplateInput').trim();
  if (!profile || !template) throw new Error('目标文件夹命名不能为空');
  profile.name = 'Default';
  profile.template = template;
  profile.collision_strategy = normalizeCollision(elVal('#archiveCollisionSelect'));
  settings.active_profile_id = profileId;
  settings.default_profile_id = profileId;
  settings.artist_profile_ids = {};
  return settings;
}

async function persistArchiveSettings(artistId) {
  const settings = archiveSettingsFromEditor();
  const result = await API.putJson('/api/folder-renames/settings', {
    settings, artist_id: artistId,
  });
  state.archiveSettings = archiveSettingsPayload(result) || settings;
}

function archiveEditorIsDirty() {
  const s = archiveSettingsPayload();
  const profile = archiveProfileById(archiveSelectedProfileId(s), s);
  if (!profile) return false;
  return elVal('#archiveTemplateInput').trim() !== String(profile.template || '').trim()
    || normalizeCollision(elVal('#archiveCollisionSelect')) !== profile.collision_strategy;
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
  setElDisabled('#archivePlansPreviewBtn', !archiveCurrentArtistId());
}

export function scheduleArchiveDraftPreview(delayMs = 350) {
  if (archiveDraftPreviewTimer) clearTimeout(archiveDraftPreviewTimer);
  archiveDraftPreviewTimer = setTimeout(() => {
    archiveDraftPreviewTimer = null;
    if (archiveEditorIsDirty() && archiveCurrentArtistId()) {
      previewArchivePlans({ silent: true }).catch(() => {});
    }
  }, delayMs);
}

export async function saveArchiveSettings() {
  const artistId = archiveCurrentArtistId();
  if (!artistId) return;
  await runBusyAction('archive-settings-save', async () => {
    await persistArchiveSettings(artistId);
    state.archivePreview = null;
    await loadArchiveWorkbench({ keepRun: true });
    toast('整理方式已保存', 'success');
  }, { silentAbort: false, errorToast: e => '保存整理方式失败：' + errMsg(e) });
}

export async function previewArchivePlans(options = {}) {
  const artistId = archiveCurrentArtistId();
  if (!artistId) return;
  const isDirty = archiveEditorIsDirty();
  if (isDirty) syncArchiveRuleDirtyState();
  if (archivePreviewAbortController) {
    try { archivePreviewAbortController.abort(); } catch {}
  }
  archivePreviewAbortController = new AbortController();
  const currentSeq = ++archivePreviewReqSeq;
  setActionBusy('archive-preview', '', true);
  try {
    const payload = { artist_id: artistId, profile_id: archiveSelectedProfileId() };
    const tpl = elVal('#archiveTemplateInput').trim();
    const col = elVal('#archiveCollisionSelect');
    if (isDirty && tpl) payload.template = tpl;
    if (isDirty && col) payload.collision_strategy = col;
    const res = await API.postJson(
      '/api/folder-renames/preview',
      payload,
      { signal: archivePreviewAbortController.signal },
    );
    if (currentSeq !== archivePreviewReqSeq || archiveCurrentArtistId() !== artistId) return;
    state.archivePreview = res;
    renderArchiveWorkbench();
  } catch (e) {
    const stale = currentSeq !== archivePreviewReqSeq || archiveCurrentArtistId() !== artistId;
    if (isAbortError(e) || stale) return;
    state.archivePreview = { error: errMsg(e) };
    renderArchiveWorkbench();
    if (!options.silent) toast('预览目标失败：' + errMsg(e), 'error');
  } finally {
    if (currentSeq === archivePreviewReqSeq) setActionBusy('archive-preview', '', false);
  }
}

export async function applyArchiveTemplate() {
  const artistId = archiveCurrentArtistId();
  if (!artistId) return;
  const profileId = archiveSelectedProfileId();
  await runBusyAction('archive-apply', async () => {
    await persistArchiveSettings(artistId);
    const result = await API.postJson(
      '/api/folder-renames/apply-template',
      { artist_id: artistId, profile_id: profileId },
      { timeoutMs: 120000 },
    );
    const updated = Number(result.updated || result.applied || 0);
    toast(
      updated ? t('已更新 {updated} 个整理项', { updated }) : '没有可更新的整理项',
      updated ? 'success' : 'info',
    );
    if (archiveCurrentArtistId() !== artistId) return;
    state.archivePreview = result.preview || result;
    await loadArchiveWorkbench({ keepRun: true });
  }, { silentAbort: false, errorToast: e => '更新整理项失败：' + errMsg(e) });
}

function archivePlanRows(value = state.archivePlans) {
  const list = Array.isArray(value)
    ? value
    : (Array.isArray(value?.plans) ? value.plans : []);
  return list.filter(plan => plan && typeof plan === 'object');
}

const archivePlanHasTarget = plan => (
  plan?.plan_kind === 'split_by_tag'
    ? Number(plan.split_action_count || 0) > 0
    : Boolean(plan?.target_folder)
);
const archiveStatusLabel = status => ARCHIVE_STATUS_LABELS[status] || status || '草稿';
const archiveStatusExplanation = plan => ARCHIVE_STATUS_EXPLANATIONS[plan.status]
  || (plan.plan_kind === 'split_by_tag' && plan.status !== 'executed'
    ? '将按每个文件的有效月份和角色分开整理；未加角色的文件保留原处'
    : '');

export async function refreshArchivePlans() {
  const artistId = archiveCurrentArtistId();
  if (!artistId) {
    await loadArchiveWorkbench();
    return;
  }
  let refreshFailed = false;
  try {
    await API.post(
      `/api/folder-renames/refresh?artist_id=${encodeURIComponent(artistId)}`,
      undefined,
      { timeoutMs: 120000 },
    );
  } catch (e) {
    if (!isAbortError(e)) refreshFailed = true;
  }
  await loadArchiveWorkbench();
  if (refreshFailed) toast('刷新整理项失败，当前列表可能不是最新', 'error');
}

export async function loadArchiveWorkbench(options = {}) {
  const artistId = archiveCurrentArtistId();
  const render = options.render !== false;
  const updateState = options.updateState !== false;
  const fOpts = fetchOpts(options);
  const loadSeq = ++archiveWorkbenchLoadSeq;
  const isStale = () => (
    loadSeq !== archiveWorkbenchLoadSeq
    || archiveCurrentArtistId() !== artistId
    || (options.maintenanceSeq != null
      && !isCurrentRequestSeq('maintenanceLoadSeq', options.maintenanceSeq))
  );
  if (!artistId) {
    if (updateState) {
      Object.assign(state, {
        archiveSettings: null, archivePlans: [], archivePreview: null, archiveRun: null,
      });
    }
    if (render) renderArchiveWorkbench();
    return { plans: [] };
  }
  try {
    const q = `artist_id=${encodeURIComponent(artistId)}`;
    const [settingsRes, plansRes] = await Promise.all([
      API.get(`/api/folder-renames/settings?${q}`, fOpts),
      API.get(`/api/folder-renames?${q}`, fOpts),
    ]);
    const settings = archiveSettingsPayload(settingsRes);
    const plans = archivePlanRows(plansRes);
    if (isStale()) return { settings, plans };
    if (updateState) {
      state.archiveSettings = settings;
      state.archivePlans = plans;
      if (!options.keepPreview) state.archivePreview = null;
      if (!options.keepRun) state.archiveRun = null;
      state.archiveWorkbenchLoading = false;
    }
    if (render) renderArchiveWorkbench();
    return { settings, plans };
  } catch (e) {
    if (isAbortError(e)) throw e;
    if (isStale()) return { plans: [] };
    if (updateState) {
      Object.assign(state, {
        archiveSettings: { error: errMsg(e), profiles: [] },
        archivePlans: [],
        archivePreview: null,
        archiveRun: null,
        archiveWorkbenchLoading: false,
      });
    }
    if (render) renderArchiveWorkbench();
    return { plans: [] };
  }
}

export function setArchivePlanFilter(filter) {
  state.archivePlanFilter = ['ready', 'attention', 'confirmed'].includes(filter) ? filter : 'all';
  state.archivePlansExpanded = false;
  renderArchiveWorkbench();
}

export const toggleArchivePlansFold = () => archivePlansFold.toggle();

function renderArchivePlanRow(plan, isAutoOrganize) {
  const planId = Number(plan.id);
  const isSplit = plan.plan_kind === 'split_by_tag';
  const hasTarget = archivePlanHasTarget(plan);
  const canConfirm = (plan.status === 'ready' || plan.status === 'confirmed') && hasTarget;
  const undoing = isActionBusy('archive-plan-undo', String(planId));
  const canUndo = !isSplit && plan.status === 'executed' && Number.isFinite(planId) && !undoing;
  const target = isSplit
    ? (Array.isArray(plan.target_folders) ? plan.target_folders : [])
      .map(v => String(v || '')).filter(Boolean).join('；')
    : String(plan.target_folder || '');
  const explanation = archiveStatusExplanation(plan);
  const confirmMarkup = isAutoOrganize
    ? `<span class="archive-auto-hint" title="${t('自动整理开启时，全库扫描完成后自动处理')}">`
      + `${t('自动就绪')}</span>`
    : htmlBtn(
      'btn-ghost',
      plan.status === 'confirmed' ? '取消确认' : '确认',
      `data-archive-plan-confirm="${planId}"`
        + (plan.status === 'executed' || !canConfirm ? ' disabled' : ''),
    );
  const showDates = plan.status === 'date_conflict' || plan.status === 'needs_date';
  const candidateDates = showDates && Array.isArray(plan.candidate_dates)
    ? plan.candidate_dates.filter(item => item && item.date)
    : [];
  const srcRaw = String(plan.source_folder || '');
  const srcEsc = escHtml(srcRaw);
  const datesHtml = candidateDates.length
    ? `<div class="archive-plan-date-candidates">`
      + `<span class="diff-tag">${escHtml(t('选用日期'))}</span>`
      + candidateDates.map(item => {
        const d = String(item.date || '');
        const c = Number(item.count || 0);
        return htmlBtn(
          'btn-ghost archive-date-candidate-btn',
          escHtml(c > 0 ? `${d} (${c})` : d),
          `data-archive-plan-pick-date="${escHtml(d)}"`
            + ` data-archive-plan-folder="${srcEsc}"`
            + ` title="${escHtml(t('将该文件夹统一设为 {date}', { date: d }))}"`,
        );
      }).join('')
      + `</div>`
    : '';
  const rowCls = `archive-plan-row${plan.status === 'executed' ? ' executed' : ''}`
    + `${plan.status === 'reverted' ? ' reverted' : ''}`;
  const annotateBtn = plan.status === 'needs_tags'
    ? htmlBtn(
      'btn-ghost', t('设置角色'),
      `data-archive-plan-annotate="${planId}" title="${t('为该文件夹设置角色')}"`,
    )
    : showDates
      ? htmlBtn(
        'btn-ghost', t('设置日期'),
        `data-archive-plan-annotate="${planId}" title="${t('为该文件夹设置日期')}"`,
      )
      : '';
  const undoBtn = plan.status === 'executed' && !isSplit
    ? htmlBtn(
      'btn-ops',
      undoing ? '撤销中' : '撤销整理',
      `data-archive-plan-undo="${planId}"${canUndo ? '' : ' disabled'}`
        + `${undoing ? ' aria-busy="true"' : ''}`,
    )
    : '';
  const explainHtml = explanation
    ? `<div class="archive-plan-preview${plan.status === 'aligned' ? '' : ' blocked'}">`
      + `${escHtml(explanation)}</div>`
    : '';
  return `<div class="${rowCls}" data-archive-plan-id="${planId}">`
    + `<div class="archive-plan-row-head"><code title="${srcEsc}">${escHtml(srcRaw || '-')}</code>`
    + `<span class="archive-plan-status ${escHtml(String(plan.status || 'draft'))}">`
    + `${escHtml(archiveStatusLabel(plan.status))}</span></div>`
    + `<div class="archive-plan-diff">`
    + `<div class="archive-diff-source" title="${srcEsc}">`
    + `<span class="diff-tag">原路径</span><code>${escHtml(srcRaw || '-')}</code></div>`
    + `<span class="archive-diff-arrow">➔</span>`
    + `<div class="archive-diff-target" title="${escHtml(target)}">`
    + `<span class="diff-tag">归档至</span>`
    + `<code>${escHtml(target || t('（未生成目标路径）'))}</code></div></div>`
    + explainHtml + datesHtml
    + `<div class="archive-plan-row-actions">`
    + `<span>${plan.file_count ? t('{count} 项', { count: plan.file_count }) : ''}</span>`
    + `<div class="archive-plan-row-controls">`
    + htmlBtn(
      'btn-ghost', t('在画库中定位'),
      `data-archive-plan-jump="${planId}" title="${t('在画库中定位对应文件夹')}"`,
    )
    + annotateBtn + confirmMarkup + undoBtn
    + `</div></div></div>`;
}

export function renderArchiveWorkbench() {
  syncMaintenanceTabBadges();
  const planList = $('#archivePlanList');
  const planSummary = $('#archivePlanSummary');
  const previewSummary = $('#archivePreviewSummary');
  const ruleStatus = $('#archiveRuleStatus');
  if (!planList || !planSummary || !previewSummary || !ruleStatus) return;

  const artistId = archiveCurrentArtistId();
  for (const sel of WORKBENCH_BTNS) setElDisabled(sel, !artistId);
  const settings = archiveSettingsPayload();
  const profile = archiveProfileById(archiveSelectedProfileId(settings), settings);
  setElDisabled('#archiveTemplateInput', !artistId || !profile);
  setElDisabled('#archiveCollisionSelect', !artistId || !profile);
  if (!archiveEditorHydrated || !archiveEditorIsDirty()) {
    populateArchiveProfileEditor(profile);
    archiveEditorHydrated = Boolean(profile);
  }

  if (!artistId) {
    ruleStatus.textContent = '选择画师后编辑 Default 命名规则';
    planSummary.textContent = '选择画师后读取整理项';
    previewSummary.textContent = '';
    setHtmlIfChanged(planList, htmlEmpty('选择画师后管理待整理的文件夹'));
    setElHidden('#archivePlanTools', true);
    archivePlansFold.hide();
    return;
  }

  if (settings?.error) {
    ruleStatus.textContent = t('读取 Default 规则失败：{settings}', { settings: settings.error });
  } else if (profile) {
    const colLabel = profile.collision_strategy === 'reject' ? '冲突跳过'
      : (profile.collision_strategy === 'merge' ? '合并同名文件夹' : '冲突自动编号');
    ruleStatus.textContent = `Default \u00b7 ${colLabel}`;
  } else {
    ruleStatus.textContent = 'Default 规则不可用';
  }

  if (archiveEditorIsDirty()) {
    ruleStatus.dataset.baseText = ruleStatus.textContent;
    ruleStatus.textContent = '规则未保存（草稿已生效，执行时自动保存）';
  } else {
    delete ruleStatus.dataset.baseText;
  }
  setElDisabled('#archivePlansPreviewBtn', !artistId);

  const plans = archivePlanRows();
  const countBy = fn => plans.filter(fn).length;
  const ready = countBy(p => p.status === 'ready');
  const confirmed = countBy(p => p.status === 'confirmed');
  const executed = countBy(p => p.status === 'executed');
  const reverted = countBy(p => p.status === 'reverted');
  const needsAttention = countBy(p => ATTENTION_STATUSES.has(p.status) && p.status !== 'error');
  planSummary.textContent = joinUiMeta([
    t('{plans} 个文件夹', { plans: plans.length }),
    ready ? t('{ready} 待确认', { ready }) : '',
    confirmed ? t('{confirmed} 已确认（将执行）', { confirmed }) : '',
    needsAttention ? t('{needsAttention} 需处理', { needsAttention }) : '',
    executed ? t('{executed} 已整理', { executed }) : '',
    reverted ? t('{reverted} 已撤销', { reverted }) : '',
  ]);

  if (state.archiveRun?.results?.length) {
    const run = state.archiveRun;
    const blocked = run.results.filter(r => r.status === 'error' || r.reason || r.error).length;
    previewSummary.textContent = joinUiMeta([
      run.dry_run
        ? t('检查完成：{count} 个整理项', { count: run.results.length })
        : t('执行完成：{count} 个整理项', { count: run.results.length }),
      blocked
        ? t('{blocked} 个需处理', { blocked })
        : (run.dry_run ? t('全部可以执行') : t('全部成功')),
    ]);
  } else if (state.archivePreview?.error) {
    previewSummary.textContent = t('预览失败：{state}', { state: state.archivePreview.error });
  } else if (state.archivePreview?.plans?.length) {
    const count = state.archivePreview.plans.length;
    const conflicts = state.archivePreview.conflicts?.length || 0;
    previewSummary.textContent = conflicts
      ? t('{count} 个目标预览，{conflicts} 个冲突', { count, conflicts })
      : t('{count} 个目标预览，均可应用', { count });
  } else {
    previewSummary.textContent = '';
  }

  const isAutoOrganize = Boolean(state.folderRenameAuto?.enabled);
  const confirmAllBtn = $('#archivePlansConfirmAllBtn');
  if (confirmAllBtn) {
    let autoBadge = $('#archiveAutoBadge');
    if (isAutoOrganize) {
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
      autoBadge?.remove();
      const unconfirmedReady = countBy(p => p.status === 'ready' && archivePlanHasTarget(p));
      if (unconfirmedReady > 0) {
        confirmAllBtn.textContent = t('全部确认（{unconfirmedReady}）', { unconfirmedReady });
        confirmAllBtn.disabled = !artistId;
      } else if (confirmed > 0) {
        confirmAllBtn.textContent = t('全部取消确认（{confirmedPlans}）', {
          confirmedPlans: confirmed,
        });
        confirmAllBtn.disabled = !artistId;
      } else {
        confirmAllBtn.textContent = t('全部确认');
        confirmAllBtn.disabled = true;
      }
    }
  }

  const planQuery = String($('#archivePlanSearch')?.value ?? state.archivePlanSearch ?? '').trim();
  const planFilter = ['ready', 'attention', 'confirmed'].includes(state.archivePlanFilter)
    ? state.archivePlanFilter
    : 'all';
  setElHidden(
    '#archivePlanTools',
    plans.length <= ARCHIVE_PLANS_FOLD_THRESHOLD && !planQuery && planFilter === 'all',
  );

  const searched = planQuery
    ? plans.filter(p => searchableTextMatches(
      planQuery,
      p.source_folder,
      p.target_folder,
      ...(Array.isArray(p.target_folders) ? p.target_folders : []),
      archiveStatusLabel(p.status),
    ))
    : plans;
  const groups = {
    all: searched,
    ready: searched.filter(p => p.status === 'ready'),
    attention: searched.filter(p => ATTENTION_STATUSES.has(p?.status)),
    confirmed: searched.filter(p => p.status === 'confirmed'),
  };
  const countSels = [
    ['all', '#archivePlanCountAll'],
    ['ready', '#archivePlanCountReady'],
    ['attention', '#archivePlanCountAttention'],
    ['confirmed', '#archivePlanCountConfirmed'],
  ];
  for (const [k, sel] of countSels) {
    setElText(sel, groups[k].length ? `（${groups[k].length}）` : '');
  }

  $$('#archivePlanFilterTags [data-archive-plan-filter]')?.forEach(btn => {
    setPressed(btn, btn.dataset.archivePlanFilter === planFilter);
  });

  const filtered = groups[planFilter];
  let visible = filtered;
  if (!planQuery && planFilter === 'all') {
    ({ visible } = archivePlansFold.apply(filtered, {
      expandText: n => t('展开剩余 {hiddenCount} 项', { hiddenCount: n }),
      collapseText: '收起',
    }));
  } else {
    archivePlansFold.hide();
  }

  const emptyMessage = plans.length && !filtered.length
    ? htmlEmpty('没有匹配的整理项')
    : htmlEmpty('暂无待整理的文件夹');
  setHtmlIfChanged(
    planList,
    visible.length ? visible.map(p => renderArchivePlanRow(p, isAutoOrganize)).join('') : emptyMessage,
  );
}

export async function jumpToArchivePlanFolder(planId) {
  const plan = (state.archivePlans || []).find(p => Number(p.id) === Number(planId));
  if (!plan) return;
  const rawFolder = plan.status === 'executed' && plan.target_folder
    ? plan.target_folder
    : (plan.source_folder || '');
  const targetFolder = String(rawFolder).trim();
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
  if (!state.artists.find(item => Number(item.id) === aid)) {
    toast('目标画师不存在', 'error');
    return;
  }
  let folders = state.currentArtist && Number(state.currentArtist.id) === aid && state.folders
    ? state.folders
    : null;
  if (!folders) {
    try { folders = await API.get(`/api/folders?artist_id=${aid}`); } catch { folders = null; }
  }
  if (folderTreeHasPath(folders, targetFolder)) {
    state.returnToView = 'organize';
    applyMode('browse', { skipLoad: true });
    await selectArtist(aid, { loadItems: false });
    selectFolder(targetFolder);
  } else {
    const ok = await copyText(targetFolder);
    toast(
      ok ? '未在画库树中直接匹配到文件夹，已复制路径至剪贴板' : '未在画库树中直接匹配到文件夹',
      'info',
    );
  }
}

export async function toggleArchivePlanConfirmation(planId) {
  const plan = archivePlanRows().find(item => Number(item.id) === Number(planId));
  if (!plan) return;
  const endpoint = plan.status === 'confirmed' ? 'unconfirm' : 'reconfirm';
  await runBusyAction('archive-plan-confirm', async () => {
    await API.post(`/api/folder-renames/plans/${Number(planId)}/${endpoint}`);
    await loadArchiveWorkbench();
    toast(plan.status === 'confirmed' ? '已取消确认' : '整理项已确认', 'success');
  }, { id: String(planId), silentAbort: false, errorToast: e => '更新整理项失败：' + errMsg(e) });
}

export async function toggleAllArchivePlansConfirmation() {
  const artistId = archiveCurrentArtistId();
  if (!artistId) return;
  const unconfirmedReady = archivePlanRows().filter(
    p => p.status === 'ready' && archivePlanHasTarget(p),
  );
  await runBusyAction('archive-confirm-all', async () => {
    if (unconfirmedReady.length > 0) {
      const res = await API.postJson('/api/folder-renames/confirm-all', { artist_id: artistId });
      const count = Number(res?.confirmed || 0);
      toast(
        count ? t('已全部确认 {count} 个整理项', { count }) : '没有可确认的整理项',
        count ? 'success' : 'info',
      );
    } else {
      const res = await API.postJson('/api/folder-renames/unconfirm-all', { artist_id: artistId });
      const count = Number(res?.unconfirmed || 0);
      toast(t('已全部取消确认（{count} 个整理项）', { count }), 'info');
    }
    await loadArchiveWorkbench();
  }, { silentAbort: false, errorToast: e => '批量确认失败：' + errMsg(e) });
}

const archiveUndoFailureLabel = reason => (
  ARCHIVE_UNDO_FAILURE_LABELS[reason] || String(reason || '当前无法撤销整理')
);

export async function undoArchivePlan(planId) {
  const id = Number(planId);
  const plan = archivePlanRows().find(item => Number(item.id) === id);
  if (!plan || !Number.isFinite(id) || plan.status !== 'executed') return;
  await runBusyAction('archive-plan-undo', async () => {
    const result = await API.post(
      `/api/folder-renames/plans/${id}/undo`, undefined, { timeoutMs: 600000 },
    );
    if (result?.ok === false) {
      throw new Error(archiveUndoFailureLabel(result.message || result.reason));
    }
    await Promise.all([
      loadArchiveWorkbench({ render: false }),
      loadOperationLog({ render: false }),
    ]);
    renderArchiveWorkbench();
    renderOperationLog();
    toast(result?.message || '整理已撤销', 'success');
  }, {
    id: String(id),
    confirm: () => t('确定要撤销本次整理吗？ 将把「{target}」恢复至原始路径「{source}」。', {
      target: String(plan.target_folder || '整理后的位置'),
      source: String(plan.source_folder || '原始位置'),
    }),
    renderBefore: renderArchiveWorkbench,
    silentAbort: false,
    errorToast: e => '撤销整理失败：' + archiveUndoFailureLabel(
      e?.body?.message || e?.body?.reason || e?.body?.error
        || e?.detail?.message || e?.detail?.reason || errMsg(e),
    ),
    onFinally: renderArchiveWorkbench,
  });
}

export async function executeArchivePlans(dryRun) {
  const artistId = archiveCurrentArtistId();
  if (!artistId) return;
  const isDirty = archiveEditorIsDirty();
  const template = elVal('#archiveTemplateInput').trim();
  const plans = archivePlanRows();
  const unconfirmedReady = plans.filter(p => p.status === 'ready' && archivePlanHasTarget(p));
  const confirmMsg = isDirty
    ? t(
      '确定要执行整理操作吗？ 将同时保存当前修改的规则模板「{template}」并执行整理。系统将在执行前自动创建数据库备份，确保数据安全。',
      { template },
    )
    : t('确定要执行整理操作吗？\n系统将在执行前自动创建数据库备份，确保数据安全。');
  await runBusyAction('archive-plan-execute', async () => {
    if (!dryRun && isDirty) {
      try {
        await persistArchiveSettings(artistId);
        if (archiveCurrentArtistId() === artistId) syncArchiveRuleDirtyState();
      } catch (saveErr) {
        toast('保存整理规则失败，已中止整理：' + errMsg(saveErr), 'error');
        return;
      }
    }
    if (!dryRun && state.folderRenameAuto?.enabled && unconfirmedReady.length > 0) {
      try {
        await API.postJson('/api/folder-renames/confirm-all', { artist_id: artistId });
      } catch (e) {
        toast('自动确认待整理项失败：' + errMsg(e), 'error');
        return;
      }
    }
    const result = await API.postJson(
      '/api/folder-renames/execute',
      { artist_id: artistId, dry_run: Boolean(dryRun) },
      { timeoutMs: 600000 },
    );
    const rows = result.results || [];
    const successful = rows.filter(r => r.status === (dryRun ? 'dry_run' : 'executed')).length;
    const failed = rows.filter(r => r.status === 'error').length;
    const skipped = Math.max(0, rows.length - successful - failed);
    if (dryRun && successful === 0) {
      const confirmed = plans.filter(
        p => p.status === 'confirmed' && archivePlanHasTarget(p),
      ).length;
      toast(
        confirmed > 0
          ? t('检查完成：0 个可执行（{confirmed} 个已确认但未通过检查）', { confirmed })
          : unconfirmedReady.length > 0
            ? t('检查完成：0 个可执行（{unconfirmedReady} 个待确认）', {
              unconfirmedReady: unconfirmedReady.length,
            })
            : '检查完成：0 个可执行',
        'info',
      );
    } else if (!dryRun && failed > 0) {
      toast(
        skipped
          ? t('部分整理失败：{successful} 个成功、{skipped} 个跳过、{failed} 个失败', {
            successful, skipped, failed,
          })
          : t('部分整理失败：{successful} 个成功、{failed} 个失败', { successful, failed }),
        'error',
      );
    } else {
      toast(
        dryRun
          ? t('检查完成：{successful} 个整理项可执行', { successful })
          : t('整理完成：{successful} 个整理项', { successful }),
        successful ? 'success' : 'info',
      );
    }
    if (archiveCurrentArtistId() !== artistId) return;
    state.archiveRun = { dry_run: Boolean(dryRun), results: rows, execution: result };
    await loadArchiveWorkbench({ keepRun: true });
  }, {
    confirm: dryRun ? null : confirmMsg,
    silentAbort: false,
    errorToast: e => (dryRun ? '执行检查失败：' : '整理操作失败：') + errMsg(e),
  });
}

async function annotateFolder(artistId, folder, extra, okMsg, errPrefix) {
  try {
    await API.postJson('/api/folders/annotate', { artist_id: artistId, folder, ...extra });
    toast(okMsg, 'success');
    await loadArchiveWorkbench({ keepPreview: true });
  } catch (e) {
    toast(errPrefix + errMsg(e), 'error');
  }
}

export async function annotateArchivePlan(planId) {
  const plan = (state.archivePlans || []).find(p => Number(p.id) === Number(planId));
  if (!plan) return;
  const aid = Number(plan.artist_id || archiveCurrentArtistId());
  if (plan.status === 'needs_date' || plan.status === 'date_conflict') {
    const manualDate = (
      window.prompt(t('为「{plan}」设置日期（YYYY-MM 或 YYYY-MM-DD）：', {
        plan: plan.source_folder,
      })) || ''
    ).trim();
    if (!manualDate) return;
    if (!/^\d{4}-\d{2}(-\d{2})?$/.test(manualDate)) {
      toast('日期格式：YYYY-MM 或 YYYY-MM-DD', 'error');
      return;
    }
    await annotateFolder(
      aid, plan.source_folder, { manual_date: manualDate },
      t('已设置日期 {manualDate}', { manualDate }), '设置日期失败：',
    );
    return;
  }
  const tagName = (
    window.prompt(t('为「{plan}」补充角色：', { plan: plan.source_folder })) || ''
  ).trim();
  if (!tagName) return;
  await annotateFolder(
    aid, plan.source_folder, { tag_names: [tagName], mode: 'add' },
    '已设置角色并更新计划', '设置角色失败：',
  );
}

export async function pickArchivePlanDate(sourceFolder, dateValue) {
  const folder = String(sourceFolder || '').trim();
  const manualDate = String(dateValue || '').trim();
  const aid = Number(archiveCurrentArtistId());
  if (!folder || !manualDate || !aid) return;
  await runBusyAction('archive-plan-pick-date', async () => {
    await API.postJson('/api/folders/annotate', {
      artist_id: aid, folder, manual_date: manualDate,
    });
    toast(t('已设置日期 {manualDate}', { manualDate }), 'success');
    await loadArchiveWorkbench({ keepPreview: true });
  }, { id: `${aid}:${folder}`, silentAbort: false, errorToast: e => '设置日期失败：' + errMsg(e) });
}

// ---- Wave 4 (P1-6): Archive Audit Undo, Safe Duplicate Artist Merge & Async Cold-Storage Queue ----

const INITIAL_SAFETY = {
  auditBatches: [], auditUnavailable: false,
  mergeSourceId: '', mergeTargetId: '', mergePreview: null, mergeUnavailable: false,
  coldStorageJobs: [], coldStorageUnavailable: false,
};
const organizeSafetyState = { ...INITIAL_SAFETY };

export function resetOrganizeSafetyState() {
  Object.assign(organizeSafetyState, { ...INITIAL_SAFETY, auditBatches: [], coldStorageJobs: [] });
}

export function getOrganizeSafetyStateSnapshot() {
  const { mergeUnavailable: _, ...snap } = organizeSafetyState;
  return snap;
}

export function hasActiveColdStorageJobs() {
  return (organizeSafetyState.coldStorageJobs || []).some(
    j => j && (j.status === 'queued' || j.status === 'running'),
  );
}

export function validateArtistMergeDraft(sourceArtistId, targetArtistId) {
  const sourceId = Number(sourceArtistId);
  const targetId = Number(targetArtistId);
  if (!Number.isInteger(sourceId) || sourceId <= 0) {
    return {
      valid: false, error: t('请选择要合并的源画师'),
      source_artist_id: null, target_artist_id: null,
    };
  }
  if (!Number.isInteger(targetId) || targetId <= 0) {
    return {
      valid: false, error: t('请选择要保留的目标画师'),
      source_artist_id: sourceId, target_artist_id: null,
    };
  }
  if (sourceId === targetId) {
    return {
      valid: false, error: t('源画师与目标画师不能相同'),
      source_artist_id: sourceId, target_artist_id: targetId,
    };
  }
  return { valid: true, error: '', source_artist_id: sourceId, target_artist_id: targetId };
}

function parseMovedFilesCount(batch) {
  if (Number.isFinite(Number(batch?.moved_count))) return Number(batch.moved_count);
  if (Number.isFinite(Number(batch?.file_count))) return Number(batch.file_count);
  if (Array.isArray(batch?.moved_files)) return batch.moved_files.length;
  if (typeof batch?.moved_files_json === 'string' && batch.moved_files_json.trim()) {
    try {
      const parsed = JSON.parse(batch.moved_files_json);
      if (Array.isArray(parsed)) return parsed.length;
    } catch {}
  }
  return 0;
}

const AUDIT_MODE_LABELS = {
  split_by_tag: '按标签拆分',
  cross_artist_move: '跨画师移动',
  folder_rename: '目录整理',
  folder_move: '目录整理',
  archive: '目录整理',
};
const AUDIT_STATUS_LABELS = { applied: '已执行', undone: '已撤销', failed: '失败' };
const COLD_JOB_STATUS_LABELS = {
  queued: '排队中', running: '压缩中', completed: '已完成', failed: '失败',
};

function labelFrom(map, raw, fallback) {
  const key = String(raw || '').trim().toLowerCase();
  return map[key] ? t(map[key]) : (raw || fallback);
}

function organizeArtistNameById(artistId) {
  if (artistId == null || artistId === '') return '';
  return (state.artists || []).find(a => Number(a.id) === Number(artistId))?.name || `#${artistId}`;
}

function pickFirstArray(res, keys) {
  for (const k of keys) if (Array.isArray(res?.[k])) return res[k];
  return Array.isArray(res) ? res : [];
}

function loadSafetyList(url, listKey, unavailKey, keys, options = {}) {
  return loadEndpoint(
    async () => {
      const res = await API.get(url, fetchOpts(options, { skipInitializingRetry: true }));
      organizeSafetyState[unavailKey] = false;
      organizeSafetyState[listKey] = pickFirstArray(res, keys)
        .filter(row => row && typeof row === 'object');
      return organizeSafetyState[listKey];
    },
    {
      render: renderOrganizeSafetyPrimitives,
      shouldRender: options.render !== false,
      unavailableResult: [],
      onUnavailable: () => {
        organizeSafetyState[unavailKey] = true;
        organizeSafetyState[listKey] = [];
      },
      onError: () => [],
    },
  );
}

export const loadOrganizeAuditBatches = (options = {}) => loadSafetyList(
  API.organizeAuditUrl(30), 'auditBatches', 'auditUnavailable',
  ['batches', 'audit', 'entries'], options,
);

export const loadColdStorageJobs = (options = {}) => loadSafetyList(
  API.coldStorageJobsUrl(30), 'coldStorageJobs', 'coldStorageUnavailable',
  ['jobs', 'items'], options,
);

export async function undoOrganizeAuditBatch(batchId, { skipConfirm = false } = {}) {
  const id = String(batchId || '').trim();
  if (!id) return null;
  return runBusyAction('organize-audit-undo', async () => {
    const res = await API.postJson(API.organizeAuditUndoUrl(id), {}, { timeoutMs: 600000 });
    organizeSafetyState.auditBatches = (organizeSafetyState.auditBatches || []).map(row => (
      String(row.batch_id || row.id) === id ? { ...row, status: 'undone' } : row
    ));
    await Promise.all([
      loadOrganizeAuditBatches({ render: false }),
      loadArchiveWorkbench({ render: false }).catch(() => {}),
      loadArtists().catch(() => {}),
    ]);
    renderOrganizeSafetyPrimitives();
    renderArchiveWorkbench();
    logUiAction('organize_audit_undo', { batch_id: id });
    toast(t('已撤销整理批次「{batchId}」', { batchId: id }), 'success');
    return res;
  }, {
    id,
    readOnly: true,
    confirm: skipConfirm ? null : () => t(
      '确定要撤销审计批次「{batchId}」吗？系统将先创建在线备份，再把文件恢复至原路径。',
      { batchId: id },
    ),
    renderBefore: renderOrganizeSafetyPrimitives,
    silentAbort: false,
    fallback: null,
    unavailable: { msg: t('当前后端暂未启用归档审计撤销接口') },
    errorToast: e => t('撤销整理批次失败：{detail}', { detail: errMsg(e) }),
    onFinally: renderOrganizeSafetyPrimitives,
  });
}

export async function previewArtistMerge(sourceArtistId, targetArtistId) {
  const check = validateArtistMergeDraft(sourceArtistId, targetArtistId);
  if (!check.valid) {
    toast(check.error, 'error');
    return null;
  }
  return runBusyAction('artist-merge-preview', async () => {
    organizeSafetyState.mergeSourceId = String(check.source_artist_id);
    organizeSafetyState.mergeTargetId = String(check.target_artist_id);
    renderOrganizeSafetyPrimitives();
    const res = await API.postJson(API.artistMergePreviewUrl(), {
      source_artist_id: check.source_artist_id,
      target_artist_id: check.target_artist_id,
    });
    organizeSafetyState.mergeUnavailable = false;
    organizeSafetyState.mergePreview = {
      ...(res && typeof res === 'object' ? res : {}),
      source_artist_id: check.source_artist_id,
      target_artist_id: check.target_artist_id,
    };
    renderOrganizeSafetyPrimitives();
    logUiAction('artist_merge_preview', {
      source_artist_id: check.source_artist_id,
      target_artist_id: check.target_artist_id,
    });
    return organizeSafetyState.mergePreview;
  }, {
    silentAbort: false,
    fallback: null,
    unavailable: {
      msg: t('当前后端暂未启用画师合并接口'),
      onHit: () => {
        organizeSafetyState.mergePreview = null;
        organizeSafetyState.mergeUnavailable = true;
      },
    },
    onError: e => {
      organizeSafetyState.mergePreview = null;
      toast(t('预览画师合并失败：{detail}', { detail: errMsg(e) }), 'error');
    },
    onFinally: renderOrganizeSafetyPrimitives,
  });
}

export async function executeArtistMerge({ skipConfirm = false } = {}) {
  if (state.readOnlyMode) {
    toast(t('只读模式下不可修改'), 'warn');
    return null;
  }
  const preview = organizeSafetyState.mergePreview;
  const check = validateArtistMergeDraft(
    preview?.source_artist_id ?? organizeSafetyState.mergeSourceId,
    preview?.target_artist_id ?? organizeSafetyState.mergeTargetId,
  );
  if (!check.valid) {
    toast(check.error, 'error');
    return null;
  }
  const matches = preview
    && Number(preview.source_artist_id) === check.source_artist_id
    && Number(preview.target_artist_id) === check.target_artist_id;
  if (!matches) {
    toast(t('请先预览画师合并影响后再执行'), 'error');
    return null;
  }
  const srcName = organizeArtistNameById(check.source_artist_id);
  const dstName = organizeArtistNameById(check.target_artist_id);
  return runBusyAction('artist-merge-execute', async () => {
    const res = await API.postJson(
      API.artistMergeExecuteUrl(),
      { source_artist_id: check.source_artist_id, target_artist_id: check.target_artist_id },
      { timeoutMs: 600000 },
    );
    organizeSafetyState.mergePreview = null;
    organizeSafetyState.mergeSourceId = '';
    await Promise.all([
      loadArtists().catch(() => {}),
      loadOrganizeAuditBatches({ render: false }).catch(() => {}),
    ]);
    renderOrganizeScopeArtist();
    renderOrganizeSafetyPrimitives();
    logUiAction('artist_merge_execute', {
      source_artist_id: check.source_artist_id,
      target_artist_id: check.target_artist_id,
    });
    toast(t('已将画师「{source}」安全合并至「{target}」', {
      source: srcName, target: dstName,
    }), 'success');
    return res;
  }, {
    confirm: skipConfirm ? null : () => t(
      '确定要将画师「{source}」安全合并至「{target}」吗？系统将先创建在线备份，冲突文件自动加后缀绝不覆盖。',
      { source: srcName, target: dstName },
    ),
    renderBefore: renderOrganizeSafetyPrimitives,
    silentAbort: false,
    fallback: null,
    unavailable: { msg: t('当前后端暂未启用画师合并接口') },
    errorToast: e => t('执行画师合并失败：{detail}', { detail: errMsg(e) }),
    onFinally: renderOrganizeSafetyPrimitives,
  });
}

export async function loadOrganizeSafetyPrimitives(options = {}) {
  const subOpts = { ...options, render: false };
  await Promise.all([loadOrganizeAuditBatches(subOpts), loadColdStorageJobs(subOpts)]);
  if (options.render !== false) renderOrganizeSafetyPrimitives();
}

export function triggerOrganizeSafetyPrimitivesRefresh() {
  if (!$('#organizeSafetyPrimitivesRoot')) return null;
  if (organizeSafetyRefreshInFlight) return organizeSafetyRefreshInFlight;
  const pending = loadOrganizeSafetyPrimitives({ render: true }).catch(() => {}).finally(() => {
    if (organizeSafetyRefreshInFlight === pending) organizeSafetyRefreshInFlight = null;
  });
  organizeSafetyRefreshInFlight = pending;
  return pending;
}

const safetySec = (id, title, sub, actions = '', body = '') => htmlSection(
  'organize-safety-section', id, title, sub, actions, body,
);

function renderAuditSectionHtml(readOnly) {
  if (organizeSafetyState.auditUnavailable) {
    return safetySec(
      'organizeAuditPanel', t('归档审计与一键撤销'), t('当前后端暂未启用归档审计撤销接口'),
    );
  }
  const rows = organizeSafetyState.auditBatches || [];
  const listHtml = rows.length ? rows.map(row => {
    const batchId = String(row.batch_id || row.id || '');
    const status = String(row.status || 'applied').toLowerCase();
    const mode = String(row.mode || '');
    const movedCount = parseMovedFilesCount(row);
    const splitCount = Number(
      row.split_by_tag_count ?? (mode === 'split_by_tag' ? movedCount : 0),
    );
    const undoBusy = isActionBusy('organize-audit-undo', batchId);
    const meta = [
      row.artist_name || organizeArtistNameById(row.artist_id),
      movedCount > 0 ? t('移动 {count} 个文件', { count: movedCount }) : '',
      splitCount > 0 ? t('按标签拆分 {count} 项', { count: splitCount }) : '',
      row.created_at ? formatServerTime(row.created_at) : '',
    ].filter(Boolean);
    const pathLine = row.source_path || row.target_path
      ? `${row.source_path || '--'} -> ${row.target_path || '--'}`
      : '';
    const statusCls = escHtml(status === 'applied' ? 'executed' : status);
    const undoBtn = status === 'applied'
      ? htmlBtn(
        'btn-ghost btn-sm',
        escHtml(undoBusy ? t('撤销中') : t('撤销此批次')),
        `data-organize-audit-undo="${escHtml(batchId)}"`
          + (!batchId || readOnly || undoBusy ? ' disabled' : ''),
      )
      : '';
    return `<article class="maintenance-card organize-audit-card"`
      + ` data-audit-batch-id="${escHtml(batchId)}">`
      + `<div class="bridge-card-head"><div class="bridge-card-title-row">`
      + `<span class="mcp-action-badge">`
      + `${escHtml(labelFrom(AUDIT_MODE_LABELS, mode, t('目录整理')))}</span>`
      + `<code class="organize-audit-id" data-i18n-skip>${escHtml(batchId)}</code>`
      + `<span class="mcp-status-badge is-${statusCls}">`
      + `${escHtml(labelFrom(AUDIT_STATUS_LABELS, status, '--'))}</span>`
      + `</div><div class="bridge-card-actions">${undoBtn}</div></div>`
      + (pathLine ? `<div class="bridge-url-line" data-i18n-skip>${escHtml(pathLine)}</div>` : '')
      + (meta.length
        ? `<div class="bridge-meta-line" data-i18n-skip>${escHtml(joinUiMeta(meta))}</div>`
        : '')
      + (row.error_message
        ? `<div class="mcp-approval-error" data-i18n-skip>${escHtml(row.error_message)}</div>`
        : '')
      + `</article>`;
  }).join('') : htmlEmpty(t('近期暂无归档或跨画师移动审计批次'));
  return safetySec(
    'organizeAuditPanel',
    t('归档审计与一键撤销'),
    t('查看近期目录整理、按标签拆分及跨画师移动批次，支持按批次安全撤销还原'),
    htmlBtn('btn-ghost', escHtml(t('刷新审计')), 'id="organizeAuditRefreshBtn" data-organize-audit-refresh'),
    `<div class="bridge-list" id="organizeAuditList">${listHtml}</div>`,
  );
}

function renderArtistMergeWizardHtml(readOnly) {
  if (organizeSafetyState.mergeUnavailable) {
    return safetySec(
      'artistMergeWizardPanel', t('重复画师安全合并向导'), t('当前后端暂未启用画师合并接口'),
    );
  }
  const { mergeSourceId: srcId, mergeTargetId: dstId, mergePreview: preview } = organizeSafetyState;
  const previewMatches = Boolean(
    preview
    && String(preview.source_artist_id) === String(srcId)
    && String(preview.target_artist_id) === String(dstId),
  );
  const previewBusy = isActionBusy('artist-merge-preview');
  const execBusy = isActionBusy('artist-merge-execute');
  let previewHtml = '';
  if (previewMatches) {
    const filesCount = Number(
      preview.files_to_move ?? preview.file_count ?? preview.item_count ?? preview.items_count ?? 0,
    );
    const conflictArrLen = Array.isArray(preview.conflicts) ? preview.conflicts.length : 0;
    const conflictsCount = Number(
      preview.conflict_count ?? preview.conflicts ?? preview.collision_count ?? conflictArrLen,
    );
    const tagsArrLen = Array.isArray(preview.tags) ? preview.tags.length : 0;
    const tagsCount = Number(preview.tags_to_merge ?? preview.tag_count ?? tagsArrLen);
    const linksCount = Number(preview.links_to_merge ?? preview.link_count ?? 0);
    const warnings = Array.isArray(preview.warnings) ? preview.warnings : [];
    const warnHtml = warnings.length
      ? `<ul class="insights-migrate-warnings">`
        + warnings.map(w => `<li data-i18n-skip>${escHtml(String(w))}</li>`).join('')
        + `</ul>`
      : '';
    previewHtml = `<div class="organize-merge-preview" id="artistMergePreviewBox">`
      + `<div class="organize-merge-preview-stats">`
      + `<span>${escHtml(t('待迁移文件 {count} 个', { count: filesCount }))}</span>`
      + `<span>${escHtml(t('重名冲突 {count} 个（自动加后缀不覆盖）', { count: conflictsCount }))}</span>`
      + `<span>${escHtml(t('待合并标签 {count} 个', { count: tagsCount }))}</span>`
      + (linksCount > 0 ? `<span>${escHtml(t('待合并外链 {count} 条', { count: linksCount }))}</span>` : '')
      + `</div>${warnHtml}</div>`;
  }
  const artistSel = (id, label, aria, selected) => (
    `<label class="archive-field"><span>${escHtml(label)}</span>`
    + `<select id="${id}" aria-label="${escHtml(aria)}"${readOnly ? ' disabled' : ''}>`
    + `${htmlArtistOpts(selected, t('选择画师'), { withCount: true })}</select></label>`
  );
  const actions = htmlBtn(
    'btn-ghost',
    escHtml(previewBusy ? t('预览中') : t('预览合并影响')),
    `id="artistMergePreviewBtn" data-artist-merge-preview${previewBusy ? ' disabled' : ''}`,
  ) + htmlBtn(
    'btn-danger',
    escHtml(execBusy ? t('合并中') : t('确认执行安全合并')),
    `id="artistMergeExecuteBtn" data-artist-merge-execute`
      + `${readOnly || !previewMatches || execBusy ? ' disabled' : ''}`,
  );
  return safetySec(
    'artistMergeWizardPanel',
    t('重复画师安全合并向导'),
    t('先预览文件迁移、重名冲突与标签合并影响，确认后自动备份再执行安全合并'),
    actions,
    `<div class="automation-form-body"><div class="bridge-form-grid">`
      + artistSel('artistMergeSourceSelect', t('源画师（合并后清空并移除）'), t('源画师'), srcId)
      + artistSel('artistMergeTargetSelect', t('目标画师（保留并接收作品）'), t('目标画师'), dstId)
      + `</div>${previewHtml}</div>`,
  );
}

function renderColdStorageJobsSectionHtml() {
  if (organizeSafetyState.coldStorageUnavailable) {
    return safetySec(
      'coldStorageJobsPanel', t('后台冷存储 .7z 压缩队列'), t('当前后端暂未启用后台冷存储队列接口'),
    );
  }
  const jobs = organizeSafetyState.coldStorageJobs || [];
  const listHtml = jobs.length ? jobs.map(job => {
    const total = Math.max(0, Number(job.total_files || 0));
    const done = Math.max(0, Number(job.processed_files || 0));
    const pct = total > 0
      ? Math.min(100, Math.round((done / total) * 100))
      : (job.status === 'completed' ? 100 : 0);
    const saved = Number(job.bytes_saved ?? job.saved_bytes ?? 0);
    const fallbackTitle = job.artist_id ? organizeArtistNameById(job.artist_id) : `#${job.id}`;
    const title = job.archive_name || job.target_archive_path || fallbackTitle;
    const ts = job.updated_at || job.created_at;
    const meta = [
      job.artist_id ? organizeArtistNameById(job.artist_id) : '',
      total > 0 ? `${done} / ${total} (${pct}%)` : '',
      saved > 0 ? t('节省 {size}', { size: formatSize(saved) }) : '',
      ts ? formatServerTime(ts) : '',
    ].filter(Boolean);
    return `<article class="maintenance-card organize-job-card"`
      + ` data-cold-job-id="${escHtml(String(job.id ?? ''))}">`
      + `<div class="bridge-card-head"><div class="bridge-card-title-row">`
      + `<span class="mcp-status-badge is-${escHtml(job.status || 'queued')}">`
      + `${escHtml(labelFrom(COLD_JOB_STATUS_LABELS, job.status, '--'))}</span>`
      + `<strong data-i18n-skip>${escHtml(String(title))}</strong></div>`
      + `<span class="bridge-meta-line" data-i18n-skip>${escHtml(joinUiMeta(meta))}</span></div>`
      + `<div class="insights-meter-track">`
      + `<div class="insights-meter-fill organize-job-bar" style="width:${pct}%"></div></div>`
      + (job.error_message
        ? `<div class="mcp-approval-error" data-i18n-skip>${escHtml(job.error_message)}</div>`
        : '')
      + `</article>`;
  }).join('') : htmlEmpty(t('近期暂无后台冷存储 .7z 压缩任务'));
  return safetySec(
    'coldStorageJobsPanel',
    t('后台冷存储 .7z 压缩队列'),
    t('展示桌面编辑栏提交的非阻塞 .psd / .psb / .clip / .kra 冷存储后台压缩任务进度'),
    htmlBtn('btn-ghost', escHtml(t('刷新队列')), 'id="coldStorageJobsRefreshBtn" data-cold-jobs-refresh'),
    `<div class="bridge-list" id="coldStorageJobsList">${listHtml}</div>`,
  );
}

function bindOrganizeSafetyRootOnce(root) {
  if (!bindOnceDelegated(root, 'safetyBound', [
    ['[data-organize-audit-refresh]', () => loadOrganizeAuditBatches()],
    ['[data-organize-audit-undo]', btn => undoOrganizeAuditBatch(btn.dataset.organizeAuditUndo)],
    ['[data-artist-merge-preview]', () => previewArtistMerge(
      $('#artistMergeSourceSelect')?.value ?? organizeSafetyState.mergeSourceId,
      $('#artistMergeTargetSelect')?.value ?? organizeSafetyState.mergeTargetId,
    )],
    ['[data-artist-merge-execute]', () => executeArtistMerge()],
    ['[data-cold-jobs-refresh]', () => loadColdStorageJobs()],
  ])) return;
  root.addEventListener('change', e => {
    const tEl = e.target instanceof Element ? e.target : null;
    if (tEl?.id === 'artistMergeSourceSelect' || tEl?.id === 'artistMergeTargetSelect') {
      const key = tEl.id === 'artistMergeSourceSelect' ? 'mergeSourceId' : 'mergeTargetId';
      organizeSafetyState[key] = String(tEl.value || '');
      organizeSafetyState.mergePreview = null;
      renderOrganizeSafetyPrimitives();
    }
  });
}

export function renderOrganizeSafetyPrimitives() {
  const root = $('#organizeSafetyPrimitivesRoot');
  if (!root) return;
  bindOrganizeSafetyRootOnce(root);
  const readOnly = Boolean(state.readOnlyMode);
  root.innerHTML = renderAuditSectionHtml(readOnly)
    + renderArtistMergeWizardHtml(readOnly)
    + renderColdStorageJobsSectionHtml();
}
