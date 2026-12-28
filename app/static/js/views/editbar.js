// Selection context and batch-edit bar: tag picking/creation, character
// suggestions, date editing, bulk delete, bundling, compression, and moves.

import {
  API, isEndpointUnavailableError, scheduleFolderRenamesRefresh, consumeLastDeleteFileResponse,
} from '../api.js';
import {
  state, storage, createLatestRequest, nextRequestSeq, isCurrentRequestSeq,
  isActionBusy, setActionBusy, reportClientTask,
} from '../store.js';
import {
  $, escHtml, buttonIcon, formatSize, searchableTextMatches, UI_FIELD_SEPARATOR, compareCharacterNames,
} from '../utils.js';
import { toast, logUiAction, collectUiLogContext, collectSelectionLayoutLogContext } from '../logging.js';
import { t } from '../i18n.js';
import { openModalDialog, closeModalDialog } from '../overlays.js';
import { tagNameKey, numericTagId, mergeTagsByName, stepActiveOption } from '../tag_picker.js';
import { pushUndoAction, extractRestorableRecycleEntries, offerRecycleDeleteUndo } from '../undo.js';
import {
  isTaggableItem, captureGridScrollAnchor, restoreGridScrollAnchor, renderGrid, syncSelectedCards,
} from './grid.js';
import { loadItems, loadItemsPreservingDepth, isCurrentFolderScopeActive } from './sidebar.js';
import { deleteMediaItem, loadLightboxModule } from './lightbox_lazy.js';
import {
  isBatchExtractableArchiveItem, loadArchiveModal, showExtractionProgress, hideExtractionProgress,
} from './archive_modal_lazy.js';
import { loadArchiveWorkbench } from './maintenance/lazy.js';

export { mergeTagsByName };

const CHARACTER_SUGGESTION_SELECTED_LIMIT = 3;
const CHARACTER_SUGGESTION_DELAY_MS = 120;
// Cold recognition session build can take far longer than the default 15s timeout.
const CHARACTER_SUGGESTION_TIMEOUT_MS = 60000;
const CHARACTER_SUGGESTION_CACHE_MAX = 200;
const DEFAULT_GLOBAL_EDIT_TAG_CACHE_TTL_MS = 30000;
const COLD_STORAGE_BATCH_LIMIT = 200;
const RECENT_MOVE_FOLDERS_KEY = 'gallery_recent_move_folders';
const ARCHIVE_CONFIRMABLE_STATUSES = ['ready', 'confirmed', 'manual_review', 'draft'];

let editTagContextLoadToken = 0;
let editTagContextInFlight = null;
const editGlobalTagSearchAbortController = createLatestRequest();
let defaultGlobalEditTagCache = null;
let editGlobalTagSearchTimer = null;
let editTagPickerActiveIndex = -1;
let lastSelectionLayoutSnapshot = null;
let crossArtistMovePreviewState = null;

let editItemsIndexRef = null;
let editItemsIndexLen = -1;
let editTaggableIdSet = new Set();
let editTaggableItems = [];
let editTaggableIndexById = new Map();
let editItemsById = new Map();
let editHasExtractableArchive = false;
let editHasCompressibleSource = false;
let editSingleArtistId = null;
let editMultipleArtists = false;
let editCandidateTotal = 0;
let editFirstCandidates = [];

function setElHidden(selector, hidden) {
  const el = $(selector);
  if (el) el.hidden = hidden;
}

async function runBusyAction(busyKey, busyId, fn) {
  if (isActionBusy(busyKey, busyId)) return undefined;
  setActionBusy(busyKey, busyId, true);
  try {
    return await fn();
  } finally {
    setActionBusy(busyKey, busyId, false);
  }
}

async function refreshCurrentViewLazy(opts) {
  const { refreshCurrentView } = await import('../events.js');
  return refreshCurrentView(opts);
}

function selectedEditItems(predicate = null) {
  if (!state.selectedIds || state.selectedIds.size === 0) return [];
  ensureEditItemsIndex();
  const out = [];
  for (const id of state.selectedIds) {
    const item = editItemsById.get(Number(id));
    if (item && (!predicate || predicate(item))) out.push(item);
  }
  return out;
}

async function finishGridEditMutation(ctx, gridScrollAnchor, layoutMeta = null) {
  await loadItemsPreservingDepth();
  if (!ctx.isCurrent()) return false;
  const restoreResult = restoreGridScrollAnchor(gridScrollAnchor);
  refreshOpenArchiveWorkbench();
  if (layoutMeta) logEditApplyLayout(layoutMeta, restoreResult);
  return true;
}

async function openLazyEditFeature(loadMod, exportName, unavailableMsg, failMsg, run) {
  try {
    const mod = await loadMod();
    if (typeof mod?.[exportName] !== 'function') {
      toast(unavailableMsg, 'info');
      return false;
    }
    return await run(mod);
  } catch (_) {
    toast(failMsg, 'error');
    return false;
  }
}

function captureArtistContext({ requireBrowse = false } = {}) {
  const artistId = state.currentArtist ? Number(state.currentArtist.id) : null;
  const seq = Number(state.artistLoadSeq || 0);
  return {
    artistId,
    isCurrent() {
      if (requireBrowse && state.mode === 'moves') return false;
      const currentId = state.currentArtist ? Number(state.currentArtist.id) : null;
      return currentId === artistId && isCurrentRequestSeq('artistLoadSeq', seq);
    },
  };
}

function refreshOpenArchiveWorkbench() {
  const workbench = $('#archiveWorkbenchPanel');
  if (workbench && workbench.open) {
    loadArchiveWorkbench({ keepPreview: false, autoPreview: false }).catch(() => {});
  }
}

async function refreshArtistBrowseState(artistId, {
  isCurrent = null,
  tags = false,
  folders = false,
  toolbar = false,
  editPicker = false,
} = {}) {
  if (!artistId) return false;
  const reqs = [API.get(`/api/artists/${artistId}/stats`)];
  if (tags) reqs.push(API.get(`/api/tags?artist_id=${artistId}`));
  if (folders) reqs.push(API.get(`/api/folders?artist_id=${artistId}`));
  const results = await Promise.all(reqs);
  const stillCurrent = isCurrent
    ? isCurrent()
    : Boolean(state.currentArtist && Number(state.currentArtist.id) === Number(artistId));
  if (!stillCurrent) return false;
  let idx = 0;
  const stats = results[idx++];
  if (stats) state.stats = stats;
  if (tags) state.tags = results[idx++];
  if (folders) {
    const nextFolders = results[idx++];
    if (nextFolders) state.folders = nextFolders;
  }
  if (editPicker) renderEditTagPicker();
  renderSidebar();
  if (toolbar) renderToolbar();
  if (folders) renderFolderTree();
  return true;
}

function logEditApplyLayout(meta, restoreResult) {
  const roundOrNull = v => (v == null ? null : Math.round(v));
  const gridContainer = $('#gridContainer');
  const editBar = $('#editBar');
  logUiAction('edit_apply_layout', collectUiLogContext({
    ...meta,
    first_visible_id: restoreResult?.first_visible_id ?? null,
    before_top: roundOrNull(restoreResult?.before_top),
    after_top: roundOrNull(restoreResult?.after_top),
    top_delta: roundOrNull(restoreResult?.top_delta),
    grid_scroll_top: restoreResult?.grid_scroll_top
      ?? (gridContainer ? Math.round(gridContainer.scrollTop) : 0),
    edit_bar_height: restoreResult?.edit_bar_height
      ?? (editBar ? Math.round(editBar.getBoundingClientRect().height) : 0),
    restored: Boolean(restoreResult?.restored),
  }));
}

function indexEditItem(item) {
  if (!item || item.id == null) return;
  const id = Number(item.id);
  editItemsById.set(id, item);
  if (!editHasExtractableArchive && isBatchExtractableArchiveItem(item)) {
    editHasExtractableArchive = true;
  }
  if (!editHasCompressibleSource && isCompressibleRawSourceItem(item)) {
    editHasCompressibleSource = true;
  }
  if (isTaggableItem(item)) {
    editTaggableIdSet.add(id);
    editTaggableIndexById.set(id, editTaggableItems.length);
    editTaggableItems.push(item);
    const aid = Number(item.artist_id);
    if (aid > 0) {
      if (editSingleArtistId == null) editSingleArtistId = aid;
      else if (editSingleArtistId !== aid) editMultipleArtists = true;
    } else {
      editMultipleArtists = true;
    }
  }
  if (isCharacterSuggestionCandidate(item)) {
    editCandidateTotal += 1;
    if (editFirstCandidates.length < CHARACTER_SUGGESTION_SELECTED_LIMIT) {
      editFirstCandidates.push(item);
    }
  }
}

function ensureEditItemsIndex() {
  const items = state.allItems || [];
  if (items === editItemsIndexRef) {
    if (items.length === editItemsIndexLen) return;
    if (items.length > editItemsIndexLen) {
      for (let i = editItemsIndexLen; i < items.length; i += 1) {
        indexEditItem(items[i]);
      }
      editItemsIndexLen = items.length;
      return;
    }
  }
  editItemsIndexRef = items;
  editItemsIndexLen = items.length;
  editTaggableIdSet = new Set();
  editTaggableItems = [];
  editTaggableIndexById = new Map();
  editItemsById = new Map();
  editHasExtractableArchive = false;
  editHasCompressibleSource = false;
  editSingleArtistId = null;
  editMultipleArtists = false;
  editCandidateTotal = 0;
  editFirstCandidates = [];
  for (let i = 0; i < items.length; i += 1) {
    indexEditItem(items[i]);
  }
}

function normalizeSelectionIds(ids) {
  ensureEditItemsIndex();
  const out = new Set();
  if (!ids) return out;
  for (const raw of ids) {
    const id = Number(raw);
    if (editTaggableIdSet.has(id)) out.add(id);
  }
  return out;
}

function selectionSetsEqual(a, b) {
  if (a.size !== b.size) return false;
  for (const id of a) {
    if (!b.has(id)) return false;
  }
  return true;
}

function logItemSelectAction(id, reason) {
  logUiAction('item_select', collectSelectionLayoutLogContext({
    ...(lastSelectionLayoutSnapshot || {}),
    reason,
    id,
    selected: state.selectedIds.has(id),
    selected_count: state.selectedIds.size,
  }));
}

export function applySelectionChange(ids, options = {}) {
  const nextIds = normalizeSelectionIds(ids);
  const changed = !selectionSetsEqual(state.selectedIds, nextIds);
  if (!changed && options.reason === 'selection_box' && !options.forceLog) {
    if (nextIds.size === 0) state.lastSelectedItemId = null;
    return false;
  }
  const gridScrollAnchor = options.reason === 'selection_box'
    ? null
    : captureGridScrollAnchor();
  const restoreSeq = nextRequestSeq('selectionRestoreSeq');
  if (nextIds.size === 0) state.lastSelectedItemId = null;
  const prevSelectedIds = state.selectedIds;
  let changedIds = null;
  if (changed) {
    if (prevSelectedIds.size === 0) {
      changedIds = Array.from(nextIds);
    } else if (nextIds.size === 0) {
      changedIds = Array.from(prevSelectedIds);
    } else {
      changedIds = [];
      for (const id of prevSelectedIds) {
        if (!nextIds.has(id)) changedIds.push(id);
      }
      for (const id of nextIds) {
        if (!prevSelectedIds.has(id)) changedIds.push(id);
      }
    }
    state.selectedIds = nextIds;
    resetCharacterTagSuggestions();
    resetEditDeleteSelectedButton();
  }
  updateEditBar();
  if (changed && changedIds) {
    syncSelectedCards($('#grid'), null, changedIds);
  } else {
    syncSelectedCards();
  }
  const restoreResult = restoreGridScrollAnchor(gridScrollAnchor);
  lastSelectionLayoutSnapshot = gridScrollAnchor
    ? {
      first_visible_id: restoreResult?.first_visible_id
        ?? (gridScrollAnchor.id != null ? Number(gridScrollAnchor.id) : null),
      edit_bar_height: restoreResult?.edit_bar_height ?? gridScrollAnchor.edit_bar_height,
    }
    : null;
  if (gridScrollAnchor) {
    requestAnimationFrame(() => {
      if (!isCurrentRequestSeq('selectionRestoreSeq', restoreSeq)) return;
      restoreGridScrollAnchor(gridScrollAnchor);
    });
  }
  if (options.log !== false && (changed || options.forceLog)) {
    logUiAction(options.event || 'selection_change', collectSelectionLayoutLogContext({
      ...(lastSelectionLayoutSnapshot || {}),
      reason: options.reason || 'selection',
      selected_count: state.selectedIds.size,
      boxed_count: options.boxed_count ?? null,
      modifier: Boolean(options.modifier),
    }));
  }
  if (changed && options.schedule !== false) {
    scheduleCharacterTagSuggestions({ reason: 'selection' });
  }
  return changed;
}

export function toggleSelect(id, options = {}) {
  const numId = Number(id);
  const nextIds = new Set(state.selectedIds);
  let handledRange = false;
  if (options.shift && state.lastSelectedItemId != null) {
    ensureEditItemsIndex();
    const prevIdx = editTaggableIndexById.get(Number(state.lastSelectedItemId));
    const currIdx = editTaggableIndexById.get(numId);
    if (prevIdx != null && currIdx != null) {
      const start = Math.min(prevIdx, currIdx);
      const end = Math.max(prevIdx, currIdx);
      for (let i = start; i <= end; i += 1) {
        nextIds.add(Number(editTaggableItems[i].id));
      }
      handledRange = true;
    }
  }
  if (!handledRange) {
    if (state.selectedIds.has(id)) nextIds.delete(id);
    else nextIds.add(id);
  }
  if (Number.isFinite(numId)) state.lastSelectedItemId = numId;
  const reason = options.reason || 'toggle';
  const changed = applySelectionChange(nextIds, { reason, event: 'item_select', log: false });
  logItemSelectAction(id, reason);
  if (!changed && options.schedule) {
    scheduleCharacterTagSuggestions({ reason: 'selection' });
  }
}

export function selectOnly(id, options = {}) {
  const numId = Number(id);
  const reason = options.reason || 'click';
  applySelectionChange([id], { reason, event: 'item_select', log: false });
  if (Number.isFinite(numId)) state.lastSelectedItemId = numId;
  logItemSelectAction(id, reason);
}

function selectedMediaItemsForDelete() {
  return selectedEditItems(item => Boolean(item.file_path));
}

function resetEditDeleteSelectedButton(btn = $('#editDeleteSelectedBtn')) {
  if (!btn || isActionBusy('edit-delete-selected')) return;
  btn.disabled = Boolean(state.readOnlyMode);
  btn.classList.remove('deleting');
  btn.textContent = '删除所选';
  btn.title = '';
}

export async function deleteSelectedMediaItems() {
  if (state.readOnlyMode || isActionBusy('edit-delete-selected')) return;
  const btn = $('#editDeleteSelectedBtn');
  const ids = [...state.selectedIds];
  const items = selectedMediaItemsForDelete();
  if (items.length === 0) {
    toast('请先选择要删除的媒体作品', 'error');
    return;
  }
  if (!window.confirm(t('确定要将选中的 {count} 项移入回收站吗？', { count: items.length }))) {
    return;
  }

  setActionBusy('edit-delete-selected', '', true);
  if (btn) {
    btn.disabled = true;
    btn.classList.add('deleting');
    btn.textContent = items.length > 1
      ? t('删除中 ({done}/{total})', { done: 0, total: items.length })
      : '删除中';
  }
  const deletedItemIds = [];
  const failedItemIds = [];
  const restorableEntryIds = [];
  const seenRestorableIds = new Set();
  const collectRestorable = payload => {
    for (const entryId of extractRestorableRecycleEntries(payload)) {
      if (!seenRestorableIds.has(entryId)) {
        seenRestorableIds.add(entryId);
        restorableEntryIds.push(entryId);
      }
    }
  };
  const DELETE_BATCH_LIMIT = 500;
  try {
    if (items.length === 1) {
      const item = items[0];
      const itemId = Number(item.id);
      const ok = await deleteMediaItem({
        filePath: item.file_path,
        itemId,
        fileName: item.file_name || '',
        skipConfirm: true,
        renderAfter: false,
        toastOnSuccess: false,
      });
      const singleResp = consumeLastDeleteFileResponse(item.file_path)
        || (ok && typeof ok === 'object' ? ok : null);
      if (ok) {
        deletedItemIds.push(itemId);
        collectRestorable(singleResp);
      } else {
        failedItemIds.push(itemId);
      }
    } else {
      const lightboxPromise = loadLightboxModule();
      for (let offset = 0; offset < items.length; offset += DELETE_BATCH_LIMIT) {
        const chunkIds = items.slice(offset, offset + DELETE_BATCH_LIMIT).map(it => Number(it.id));
        try {
          const [res, lightboxMod] = await Promise.all([
            API.postJson('/api/file/delete-batch', { item_ids: chunkIds }, { timeoutMs: 120000 }),
            lightboxPromise,
          ]);
          collectRestorable(res);
          const failedSet = new Set(
            Array.isArray(res?.failed)
              ? res.failed.map(e => Number(e?.item_id)).filter(Number.isFinite)
              : []
          );
          const deletedSet = Array.isArray(res?.deleted_item_ids)
            ? new Set(res.deleted_item_ids.map(Number).filter(Number.isFinite))
            : null;
          for (const itemId of chunkIds) {
            const ok = deletedSet ? deletedSet.has(itemId) : !failedSet.has(itemId);
            if (ok) {
              lightboxMod.applyLocalMediaDeletion(itemId);
              deletedItemIds.push(itemId);
            } else {
              failedItemIds.push(itemId);
            }
          }
        } catch (_) {
          chunkIds.forEach(itemId => failedItemIds.push(itemId));
        }
        if (btn) {
          const done = deletedItemIds.length + failedItemIds.length;
          btn.textContent = t('删除中 ({done}/{total})', { done, total: items.length });
        }
      }
    }
    if (deletedItemIds.length) {
      renderSidebar();
      renderToolbar();
      renderGrid();
      const aid = state.currentArtist?.id;
      if (aid) {
        refreshArtistBrowseState(aid, { folders: true, toolbar: true }).catch(() => {});
      }
    }
    applySelectionChange([], { reason: 'delete_selected', log: false });
    logUiAction('edit_delete_selected_result', {
      item_ids: ids,
      deleted_item_ids: deletedItemIds,
      failed_item_ids: failedItemIds,
      deleted_count: deletedItemIds.length,
      failed_count: failedItemIds.length,
    });
    if (failedItemIds.length) {
      toast(t('已移入回收站 {deleted} 项，{failed} 项处理失败', {
        deleted: deletedItemIds.length,
        failed: failedItemIds.length,
      }), 'error');
    } else if (restorableEntryIds.length > 0) {
      offerRecycleDeleteUndo({
        label: t('已成功将 {count} 项移入回收站', { count: deletedItemIds.length }),
        response: {
          recycled_entries: restorableEntryIds.map(entryId => ({
            recycle_entry_id: entryId,
            restorable: true,
          })),
        },
        onRestored: () => refreshCurrentViewLazy({ reason: 'undo_recycle_restore' }),
      });
    } else {
      toast(t('已成功将 {count} 项移入回收站', { count: deletedItemIds.length }), 'success');
    }
  } finally {
    setActionBusy('edit-delete-selected', '', false);
    resetEditDeleteSelectedButton(btn);
  }
}

export function setEditMode(on) {
  const next = Boolean(on);
  if (state.editMode === next) {
    if (!next && state.selectedIds.size > 0) {
      applySelectionChange([], { reason: 'exit_edit_mode' });
      syncEditModeButton();
      updateEditBar();
    }
    return;
  }
  state.editMode = next;
  document.body.classList.toggle('edit-mode', next);
  if (!next) applySelectionChange([], { reason: 'exit_edit_mode' });
  syncEditModeButton();
  updateEditBar();
}

export function syncEditModeButton() {
  const btn = $('#editModeBtn');
  if (!btn) return;
  const on = Boolean(state.editMode || state.selectedIds.size > 0);
  btn.textContent = on ? '完成' : '选择';
  btn.title = on ? '退出编辑模式' : '进入编辑模式';
  btn.setAttribute('aria-label', btn.title);
  btn.setAttribute('aria-pressed', on ? 'true' : 'false');
  btn.classList.toggle('active', on);
}

const EDIT_WRITE_SELECTORS = [
  '#editApplyBtn',
  '#editDeleteRoleBtn',
  '#editArchiveFolderBtn',
  '#editExtractArchivesBtn',
  '#editBundleItemsBtn',
  '#editCrossArtistMoveBtn',
  '#editTagSearch',
  '#editDatePrecision',
  '#editDateMonth',
  '#editDateDay',
];

function syncEditBarReadOnlyState() {
  const readOnly = Boolean(state.readOnlyMode);
  for (const selector of EDIT_WRITE_SELECTORS) {
    const el = $(selector);
    if (el) el.disabled = readOnly;
  }
  const compressBtn = $('#editCompressSourcesBtn');
  if (compressBtn) {
    compressBtn.disabled = readOnly || isActionBusy('compress-cold-storage', '');
  }
  const deleteBtn = $('#editDeleteSelectedBtn');
  if (deleteBtn) {
    deleteBtn.disabled = readOnly || isActionBusy('edit-delete-selected');
  }
}

export function updateEditBar() {
  syncEditModeButton();
  if (
    state.selectedIds.size === 0
    && (state.characterSuggestionLoading || (state.characterTagSuggestions || []).length)
  ) {
    resetCharacterTagSuggestions();
  }
  const bar = $('#editBar');
  if (!bar) return;
  const selectionActive = state.selectedIds.size > 0;
  const folderScopeActive = isCurrentFolderScopeActive();
  const editBarActive = state.editMode || selectionActive || folderScopeActive;
  document.body.classList.toggle('edit-bar-active', editBarActive);
  if (editBarActive) {
    bar.classList.add('visible');
    bar.classList.toggle('is-empty-selection', !selectionActive);
    bar.classList.toggle('has-folder-scope', folderScopeActive);
    const countEl = $('#selectedCount');
    if (countEl) {
      if (selectionActive) {
        countEl.textContent = t('已选 {count} 项', { count: state.selectedIds.size });
      } else if (folderScopeActive) {
        countEl.textContent = t('当前文件夹：{name}', { name: state.activeFolder });
      } else {
        countEl.textContent = t('已选 {count} 项', { count: 0 });
      }
    }
    const selectAllBtn = $('#editSelectAllBtn');
    if (selectAllBtn) {
      ensureEditItemsIndex();
      const allSelected = editTaggableIdSet.size > 0
        && state.selectedIds.size >= editTaggableIdSet.size;
      selectAllBtn.textContent = allSelected ? '取消全选' : '全选';
    }
    setElHidden('#editArchiveFolderBtn', !folderScopeActive);
    setElHidden('#editBundleItemsBtn', !selectionActive);
    setElHidden('#editCrossArtistMoveBtn', !selectionActive);
    setElHidden('#editAddToPoolBtn', !selectionActive);
    setElHidden('#editCompareBtn', !(selectionActive && state.selectedIds.size >= 2 && state.selectedIds.size <= 4));
    const openReaderBtn = $('#editOpenReaderBtn');
    if (openReaderBtn) {
      let singleArchive = false;
      if (selectionActive && state.selectedIds.size === 1) {
        ensureEditItemsIndex();
        const onlyItem = editItemsById.get(Number(state.selectedIds.values().next().value));
        singleArchive = Boolean(onlyItem && (onlyItem.media_type === 'archive' || onlyItem.is_archive));
      }
      openReaderBtn.hidden = !(folderScopeActive || singleArchive);
    }
    const extractBtn = $('#editExtractArchivesBtn');
    const compressBtn = $('#editCompressSourcesBtn');
    let archiveCount = 0;
    let sourceCount = 0;
    const countArchives = Boolean(extractBtn && editHasExtractableArchive);
    const countSources = Boolean(compressBtn && editHasCompressibleSource);
    if (selectionActive && (countArchives || countSources)) {
      ensureEditItemsIndex();
      for (const id of state.selectedIds) {
        const item = editItemsById.get(Number(id));
        if (!item) continue;
        if (countArchives && isBatchExtractableArchiveItem(item)) archiveCount += 1;
        if (countSources && isCompressibleRawSourceItem(item)) sourceCount += 1;
      }
    }
    if (extractBtn) {
      extractBtn.hidden = archiveCount <= 0;
      if (archiveCount > 0) {
        extractBtn.textContent = t('解压所选 ({count})', { count: archiveCount });
      }
    }
    if (compressBtn) {
      compressBtn.hidden = sourceCount <= 0;
      if (sourceCount > 0) {
        compressBtn.disabled = Boolean(state.readOnlyMode) || isActionBusy('compress-cold-storage', '');
        compressBtn.textContent = t('压缩源文件 ({count})', { count: sourceCount });
      }
    }
  } else {
    bar.classList.remove('visible', 'is-empty-selection', 'has-folder-scope');
    [
      '#editArchiveFolderBtn',
      '#editBundleItemsBtn',
      '#editCrossArtistMoveBtn',
      '#editCompareBtn',
      '#editExtractArchivesBtn',
      '#editCompressSourcesBtn',
    ].forEach(sel => setElHidden(sel, true));
  }
  if (!selectionActive) resetEditDeleteSelectedButton();
  syncEditBarReadOnlyState();
  renderCharacterTagSuggestions();
  renderEditDateControl();
  ensureEditTagContext();
}

function effectiveRawDateOf(item) {
  return String(item.manual_date || item.detected_date || item.date || '').trim();
}

export function syncEditDatePrecisionInputs() {
  const precision = $('#editDatePrecision');
  const monthInput = $('#editDateMonth');
  const dayInput = $('#editDateDay');
  if (!precision || !monthInput || !dayInput) return;
  const useDay = precision.value === 'day';
  monthInput.hidden = useDay;
  dayInput.hidden = !useDay;
  if (useDay && monthInput.value && !dayInput.value) dayInput.value = monthInput.value + '-01';
  if (!useDay && !monthInput.value && dayInput.value) monthInput.value = dayInput.value.slice(0, 7);
}

export function renderEditDateControl() {
  syncEditBarReadOnlyState();
  const picker = $('#editDatePicker');
  if (!picker) return;
  picker.classList.toggle('visible', state.selectedIds.size > 0);
  if (state.selectedIds.size === 0) return;
  const applyBtn = $('#editDateApplyBtn');
  const resetBtn = $('#editDateResetBtn');
  const summary = $('#editDateSummary');
  const monthInput = $('#editDateMonth');
  const dayInput = $('#editDateDay');
  ensureEditItemsIndex();
  let itemCount = 0;
  let first = '';
  let shared = true;
  for (const id of state.selectedIds) {
    const item = editItemsById.get(Number(id));
    if (!item) continue;
    itemCount += 1;
    if (itemCount === 1) {
      first = effectiveRawDateOf(item);
      if (!first) shared = false;
    } else if (shared && effectiveRawDateOf(item) !== first) {
      shared = false;
    }
    if (!shared && itemCount >= 2) break;
  }
  const disabled = itemCount === 0 || Boolean(state.readOnlyMode);
  if (applyBtn) applyBtn.disabled = disabled;
  if (resetBtn) resetBtn.disabled = disabled;
  if (itemCount === 0) {
    if (summary) summary.textContent = '';
    return;
  }
  const precision = $('#editDatePrecision');
  if (shared && first) {
    if (precision) precision.value = /^\d{4}-\d{2}-\d{2}$/.test(first) ? 'day' : 'month';
    if (monthInput) monthInput.value = first.slice(0, 7);
    if (dayInput) dayInput.value = first;
    if (summary) summary.textContent = '';
    syncEditDatePrecisionInputs();
  } else {
    if (monthInput) monthInput.value = '';
    if (dayInput) dayInput.value = '';
    if (summary) summary.textContent = itemCount > 1 ? '' : t('未识别日期');
  }
}

export function editDateEnteredValue() {
  const precision = $('#editDatePrecision');
  if (!precision) return '';
  const input = precision.value === 'day' ? $('#editDateDay') : $('#editDateMonth');
  return String(input.value || '').trim();
}

export async function openCompareForSelectedItems() {
  const selectedItems = selectedEditItems();
  if (selectedItems.length < 2 || selectedItems.length > 4) {
    toast(t('请选择 2 至 4 项进行对比'), 'warn');
    return false;
  }
  return openLazyEditFeature(
    () => import('./compare.js'),
    'openCompareModal',
    t('对比工作台暂不可用'),
    t('对比工作台暂不可用'),
    async mod => {
      await mod.openCompareModal(selectedItems, {
        onItemMutated: () => refreshCurrentViewLazy({ reason: 'compare_mutated' }),
      });
      return true;
    },
  );
}

export async function applyItemDateBatch(manualDate) {
  if (state.readOnlyMode || isActionBusy('edit-date-batch')) return;
  const ids = [...state.selectedIds].map(Number).filter(id => id > 0);
  if (ids.length === 0) return toast('请选择要操作的作品', 'error');
  const artistId = currentEditArtistId();
  if (!artistId) return toast('无法确定当前画师', 'error');
  ensureEditItemsIndex();
  const previousGroups = new Map();
  for (const itemId of ids) {
    const prevManual = String(editItemsById.get(itemId)?.manual_date || '').trim() || null;
    const key = prevManual ?? '__null__';
    if (!previousGroups.has(key)) previousGroups.set(key, { manualDate: prevManual, ids: [] });
    previousGroups.get(key).ids.push(itemId);
  }
  const ctx = captureArtistContext({ requireBrowse: true });
  const gridScrollAnchor = captureGridScrollAnchor();
  return runBusyAction('edit-date-batch', '', async () => {
    try {
      const result = await API.putJson('/api/items/date', {
        artist_id: artistId, item_ids: ids, manual_date: manualDate,
      });
      const mode = manualDate ? 'set' : 'reset';
      logUiAction('edit_date_apply', {
        mode, requested_count: ids.length, item_ids: ids,
        updated: result?.updated || 0, manual_date: manualDate || null,
        plans_invalidated: result?.plans_invalidated || 0,
      });
      const dateMsg = manualDate
        ? t('已设置日期 {manualDate}（{updated} 项）', { manualDate, updated: result.updated })
        : t('已恢复检测日期（{updated} 项）', { updated: result.updated });
      if (Number(result?.updated || 0) > 0) {
        const undoGroups = Array.from(previousGroups.values());
        pushUndoAction({
          label: dateMsg, kind: 'date', meta: { artistId, itemIds: ids, manualDate: manualDate || null },
          undo: async () => {
            for (const grp of undoGroups) {
              await API.putJson('/api/items/date', {
                artist_id: artistId, item_ids: grp.ids, manual_date: grp.manualDate,
              });
            }
            scheduleFolderRenamesRefresh(artistId);
            if (state.mode !== 'moves') {
              refreshArtistBrowseState(artistId, { toolbar: true }).catch(() => {});
              await loadItemsPreservingDepth();
            }
          },
        });
      } else {
        toast(dateMsg, 'success');
      }
      scheduleFolderRenamesRefresh(artistId);
      if (!ctx.isCurrent()) return result;
      renderEditDateControl();
      if (ctx.artistId != null && Number(ctx.artistId) === Number(artistId)) {
        refreshArtistBrowseState(artistId, { isCurrent: ctx.isCurrent, toolbar: true }).catch(() => {});
      }
      await finishGridEditMutation(ctx, gridScrollAnchor);
      return result;
    } catch (e) {
      const message = e.message || String(e);
      logUiAction('edit_date_apply', {
        mode: manualDate ? 'set' : 'reset', requested_count: ids.length, item_ids: ids, error: message,
      });
      toast('设置日期失败：' + message, 'error');
      return { failed: true, error: message };
    }
  });
}

function tagMatchesEditQuery(tag, query) {
  const needle = (query || '').trim();
  if (!needle || tag.global) return true;
  return searchableTextMatches(query, tag.name, tag.search_text);
}

export function selectedEditArtistIds() {
  ensureEditItemsIndex();
  if (state.selectedIds.size > 0 && !editMultipleArtists && editSingleArtistId != null) {
    return [editSingleArtistId];
  }
  const artistIds = new Set();
  for (const id of state.selectedIds) {
    const item = editItemsById.get(Number(id));
    if (item && isTaggableItem(item)) artistIds.add(Number(item.artist_id));
  }
  if (artistIds.size === 0 && state.currentArtist) {
    artistIds.add(Number(state.currentArtist.id));
  }
  return [...artistIds].filter(Boolean).sort((a, b) => a - b);
}

export function currentEditArtistId() {
  const ids = selectedEditArtistIds();
  if (ids.length === 1) return ids[0];
  return state.editContextArtistId || (state.currentArtist ? state.currentArtist.id : null);
}

let cachedEditTagsRef = null;
let cachedEditGlobalTagsRef = null;
let cachedEditCharTagsRef = null;
let cachedEditAvailableTags = [];

export function editAvailableTags() {
  const t1 = state.tags || [];
  const t2 = state.editGlobalTagResults || [];
  const t3 = state.editCharacterResults || [];
  if (
    t1 === cachedEditTagsRef
    && t2 === cachedEditGlobalTagsRef
    && t3 === cachedEditCharTagsRef
  ) {
    return cachedEditAvailableTags;
  }
  cachedEditTagsRef = t1;
  cachedEditGlobalTagsRef = t2;
  cachedEditCharTagsRef = t3;
  cachedEditAvailableTags = mergeTagsByName([t1, t2, t3]);
  return cachedEditAvailableTags;
}

export function invalidateDefaultGlobalEditTagCache() {
  defaultGlobalEditTagCache = null;
}

async function loadGlobalEditTagResults(query = '') {
  const clean = (query || '').trim();
  const req = editGlobalTagSearchAbortController.next();
  if (clean === '' && defaultGlobalEditTagCache) {
    if (Date.now() - defaultGlobalEditTagCache.fetchedAt < DEFAULT_GLOBAL_EDIT_TAG_CACHE_TTL_MS) {
      state.editGlobalTagSearchLoading = false;
      state.editGlobalTagResults = defaultGlobalEditTagCache.globalTags.slice();
      state.editCharacterResults = defaultGlobalEditTagCache.characters.slice();
      renderEditTagPicker();
      return;
    }
    defaultGlobalEditTagCache = null;
  }
  const fetchOpts = req.signal ? { signal: req.signal } : undefined;
  state.editGlobalTagSearchLoading = true;
  logUiAction('edit_tag_search', {
    search: clean,
    scope: state.searchScope,
    selected_count: state.selectedIds.size,
    artist_ids: selectedEditArtistIds(),
  });
  renderEditTagPicker();
  try {
    const params = new URLSearchParams({ limit: 100 });
    if (clean) params.set('search', clean);
    const charParams = clean ? `?search=${encodeURIComponent(clean)}` : '';
    const [tagData, charData] = await Promise.all([
      API.get('/api/tags/search?' + params.toString(), fetchOpts),
      API.get('/api/characters' + charParams, fetchOpts).catch(() => ({ characters: [] })),
    ]);
    if (!req.isCurrent()) return;
    state.editGlobalTagResults = (tagData.tags || []).map(tag => ({ ...tag, global: true }));
    state.editCharacterResults = (charData.characters || []).map(row => ({
      id: `name:${tagNameKey(row.name)}`,
      name: row.name,
      item_count: 0,
      virtual: true,
      character_library: true,
    }));
    if (clean === '') {
      defaultGlobalEditTagCache = {
        fetchedAt: Date.now(),
        globalTags: state.editGlobalTagResults.slice(),
        characters: state.editCharacterResults.slice(),
      };
    }
  } catch (_) {
    if (req.isCurrent()) {
      state.editGlobalTagResults = [];
      state.editCharacterResults = [];
    }
  } finally {
    if (req.isCurrent()) {
      state.editGlobalTagSearchLoading = false;
      renderEditTagPicker();
    }
  }
}

function editTagOptions(query = '') {
  return editAvailableTags().filter(tag => tagMatchesEditQuery(tag, query));
}

function isCharacterSuggestionCandidate(item) {
  const mediaType = item.media_type || (item.is_archive ? 'archive' : 'image');
  return Boolean(
    (mediaType === 'image' || mediaType === 'video')
    && !item.missing
    && !item.is_archive
    && item.file_path
  );
}

function characterSuggestionItemKey(item) {
  const mtime = Math.round(Number(item.file_mtime || item.mtime || 0));
  return `${item.id}:${item.file_size || 0}:${mtime}`;
}

function characterSuggestionCandidateSelection() {
  ensureEditItemsIndex();
  const selected = state.selectedIds;
  const limit = CHARACTER_SUGGESTION_SELECTED_LIMIT;
  if (selected.size === 0) return { items: [], total: 0, limit };
  if (editTaggableIdSet.size > 0 && selected.size === editTaggableIdSet.size) {
    return { items: editFirstCandidates.slice(), total: editCandidateTotal, limit };
  }
  const loadedItems = state.allItems || [];
  if (selected.size <= 32 && loadedItems.length > 64) {
    const picked = [];
    for (const rawId of selected) {
      const item = editItemsById.get(Number(rawId));
      if (item && isCharacterSuggestionCandidate(item)) picked.push(item);
    }
    picked.sort((a, b) => (
      (editTaggableIndexById.get(Number(a.id)) ?? Number.MAX_SAFE_INTEGER)
      - (editTaggableIndexById.get(Number(b.id)) ?? Number.MAX_SAFE_INTEGER)
    ));
    return { items: picked.slice(0, limit), total: picked.length, limit };
  }
  const items = [];
  let total = 0;
  for (let i = 0; i < loadedItems.length; i += 1) {
    const item = loadedItems[i];
    if (!item || !selected.has(item.id) || !isCharacterSuggestionCandidate(item)) continue;
    total += 1;
    if (items.length < limit) items.push(item);
  }
  return { items, total, limit };
}

function characterSuggestionPageKey() {
  const selection = characterSuggestionCandidateSelection();
  return [
    selection.total,
    selection.limit,
    ...selection.items.map(characterSuggestionItemKey),
  ].join('|');
}

function clearCharacterSuggestionTimers() {
  if (state.characterSuggestionScheduleFrame != null) {
    cancelAnimationFrame(state.characterSuggestionScheduleFrame);
    state.characterSuggestionScheduleFrame = null;
  }
  if (state.characterSuggestionScheduleTimer != null) {
    clearTimeout(state.characterSuggestionScheduleTimer);
    state.characterSuggestionScheduleTimer = null;
  }
}

export function resetCharacterTagSuggestions({ clearCache = false } = {}) {
  clearCharacterSuggestionTimers();
  state.characterTagSuggestions = [];
  state.characterSuggestionLoading = false;
  state.characterSuggestionStatus = 'idle';
  state.characterSuggestionMessage = '';
  state.characterSuggestionSelectedNames.clear();
  state.characterSuggestionSampleTotal = 0;
  state.characterSuggestionSampleLimit = 0;
  state.characterSuggestionPageKey = '';
  nextRequestSeq('characterSuggestionSeq');
  nextRequestSeq('characterSuggestionScheduleSeq');
  if (clearCache) state.characterSuggestionCache.clear();
  renderCharacterTagSuggestions();
}

function characterSuggestionStatusText() {
  const total = Number(state.characterSuggestionSampleTotal || 0);
  const limit = Number(state.characterSuggestionSampleLimit || 0);
  const sampleText = total > limit && limit > 0
    ? t('已抽样 {limit}/{total} 张', { limit, total })
    : '';
  const withSample = base => (sampleText ? `${base}${UI_FIELD_SEPARATOR}${sampleText}` : base);
  if (state.selectedIds.size === 0) return t('未识别');
  if (state.characterSuggestionLoading) return withSample(t('正在识别'));
  if (state.characterSuggestionStatus === 'unavailable') return t('角色识别不可用');
  if (state.characterSuggestionStatus === 'empty') return t('无可识别媒体');
  if (state.characterSuggestionStatus === 'none') return withSample(t('暂无建议'));
  if (state.characterSuggestionMessage) return t(state.characterSuggestionMessage);
  if (state.characterTagSuggestions.length) {
    return withSample(t('建议 {count} 个', { count: state.characterTagSuggestions.length }));
  }
  return t('未识别');
}

export function renderCharacterTagSuggestions() {
  const panel = $('#characterSuggestions');
  if (!panel) return;
  const status = $('#characterSuggestionsStatus');
  const list = $('#characterSuggestionsList');
  const suggestions = state.characterTagSuggestions || [];
  const show = state.selectedIds.size > 0
    && (state.characterSuggestionLoading || suggestions.length > 0);
  panel.hidden = !show;
  panel.setAttribute('aria-hidden', show ? 'false' : 'true');
  if (status) status.textContent = characterSuggestionStatusText();
  if (!list) return;
  if (!suggestions.length) {
    list.replaceChildren();
    return;
  }
  const selectedNameKeys = selectedEditTagNameKeys();
  const chipsHtml = suggestions.map(suggestion => {
    const name = suggestion.name || '';
    const weak = suggestion.status === 'needs_review' ? ' weak' : '';
    const selected = selectedNameKeys.has(tagNameKey(name));
    const meta = suggestion.count > 1
      ? t('{count} 张', { count: suggestion.count })
      : `${Math.round((suggestion.confidence || 0) * 100)}%`;
    return `
      <button class="btn character-suggestion-chip${weak}${selected ? ' selected' : ''}"
        type="button" data-character-suggestion-tag="${escHtml(name)}"
        aria-pressed="${selected ? 'true' : 'false'}">
        <span data-i18n-skip>${escHtml(name)}</span>
        <em>${escHtml(meta)}</em>
      </button>
    `;
  }).join('');
  const acceptAllBtn = suggestions.length > 1
    ? '<button class="btn btn-ghost character-suggestion-accept-all" type="button" data-character-suggestion-accept-all>全部采纳</button>'
    : '';
  list.innerHTML = acceptAllBtn + chipsHtml;
}

export function selectAllCharacterSuggestions() {
  (state.characterTagSuggestions || []).forEach(suggestion => {
    if (suggestion.name) selectCharacterSuggestionTag(suggestion.name);
  });
}

export function selectCharacterSuggestionTag(tagName) {
  if (!addVirtualEditTag(tagName)) return;
  state.characterSuggestionSelectedNames.add(tagNameKey(tagName));
  logUiAction('edit_tag_suggestion_select', collectSelectionLayoutLogContext({
    name: tagName,
    selected_count: state.selectedIds.size,
    artist_ids: selectedEditArtistIds(),
  }));
  renderCharacterTagSuggestions();
}

function aggregateCharacterTagSuggestions(results) {
  const byName = new Map();
  const coveredItemCount = new Map();
  ensureEditItemsIndex();
  state.selectedIds.forEach(id => {
    const item = editItemsById.get(Number(id));
    if (!item) return;
    (item.tags || []).forEach(tag => {
      const key = tagNameKey(tag.name || tag.tag_name || '');
      if (key) coveredItemCount.set(key, (coveredItemCount.get(key) || 0) + 1);
    });
  });
  const selectedTotal = state.selectedIds.size;
  results.forEach(result => {
    const status = result?.status || '';
    if (status !== 'accepted' && status !== 'needs_review') return;
    const firstPred = Array.isArray(result?.predictions) ? result.predictions[0] : null;
    const name = String(
      result?.character?.name || result?.character_name || firstPred?.character_name || firstPred?.name || ''
    ).trim();
    const key = tagNameKey(name);
    if (!key) return;
    if (selectedTotal > 0 && (coveredItemCount.get(key) || 0) >= selectedTotal) return;
    const rawConf = Number(result?.confidence ?? result?.score ?? firstPred?.score ?? 0);
    const confidence = Number.isFinite(rawConf) ? rawConf : 0;
    const itemId = Number(result?.item_id);
    const existing = byName.get(key);
    if (existing) {
      existing.count += 1;
      existing.confidence = Math.max(existing.confidence, confidence);
      if (Number.isFinite(itemId) && !existing.item_ids.includes(itemId)) {
        existing.item_ids.push(itemId);
      }
      if (existing.status !== 'accepted' && status === 'accepted') existing.status = status;
      return;
    }
    byName.set(key, {
      name,
      status,
      confidence,
      count: 1,
      item_ids: Number.isFinite(itemId) ? [itemId] : [],
    });
  });
  return [...byName.values()].sort((a, b) => (
    (a.status !== b.status ? (a.status === 'accepted' ? -1 : 1) : 0)
    || b.count - a.count
    || b.confidence - a.confidence
    || compareCharacterNames(a.name || '', b.name || '')
  ));
}

function summarizeRecognitionMeta(src, includeErrorFields = false) {
  const obj = src && typeof src === 'object' ? src : {};
  const base = {
    provider: obj.provider || '',
    requested_provider: obj.requested_provider || '',
    active_device: obj.active_device || '',
    fallback_reason: obj.fallback_reason || '',
    indexed_references: obj.indexed_references || 0,
  };
  if (includeErrorFields) {
    return {
      ...base,
      available_providers: obj.available_providers || [],
      render_device: obj.render_device || '',
      model_variant: obj.model_variant || '',
      reason: obj.reason || '',
      message: obj.message || '',
    };
  }
  return { ...base, duration_ms: obj.duration_ms || 0 };
}

function isCurrentCharacterSuggestionRequest(seq, pageKey) {
  return isCurrentRequestSeq('characterSuggestionSeq', seq)
    && state.characterSuggestionPageKey === pageKey
    && characterSuggestionPageKey() === pageKey;
}

async function recognizeCharacterSuggestionItem(item) {
  const key = characterSuggestionItemKey(item);
  if (state.characterSuggestionCache.has(key)) {
    return state.characterSuggestionCache.get(key);
  }
  const pending = API.postJson(
    `/api/items/${item.id}/character-recognition?top_k=3`,
    {},
    { timeoutMs: CHARACTER_SUGGESTION_TIMEOUT_MS }
  );
  state.characterSuggestionCache.set(key, pending);
  while (state.characterSuggestionCache.size > CHARACTER_SUGGESTION_CACHE_MAX) {
    const oldestKey = state.characterSuggestionCache.keys().next().value;
    if (oldestKey === undefined) break;
    state.characterSuggestionCache.delete(oldestKey);
  }
  try {
    const result = await pending;
    state.characterSuggestionCache.set(key, result);
    return result;
  } catch (e) {
    state.characterSuggestionCache.delete(key);
    throw e;
  }
}

async function loadCharacterTagSuggestions() {
  const seq = nextRequestSeq('characterSuggestionSeq');
  const selection = characterSuggestionCandidateSelection();
  const candidates = selection.items;
  const pageKey = characterSuggestionPageKey();
  state.characterSuggestionPageKey = pageKey;
  state.characterTagSuggestions = [];
  state.characterSuggestionMessage = '';
  state.characterSuggestionSampleTotal = selection.total;
  state.characterSuggestionSampleLimit = selection.limit;
  if (!candidates.length) {
    state.characterSuggestionStatus = 'empty';
    state.characterSuggestionLoading = false;
    renderCharacterTagSuggestions();
    return;
  }

  state.characterSuggestionStatus = 'loading';
  state.characterSuggestionLoading = true;
  const commonLog = {
    candidate_count: candidates.length,
    sample_total: selection.total,
    sample_limit: selection.limit,
  };
  logUiAction('edit_character_suggestions_start', {
    ...commonLog,
    selected_count: state.selectedIds.size,
    artist_id: state.currentArtist ? state.currentArtist.id : null,
  });
  renderCharacterTagSuggestions();
  const results = [];
  let failedCount = 0;
  try {
    const settled = await Promise.allSettled(
      candidates.map(item => recognizeCharacterSuggestionItem(item))
    );
    if (!isCurrentCharacterSuggestionRequest(seq, pageKey)) return;
    const runtimeOf = () => (results.find(r => r && r.runtime)?.runtime || null);
    for (let i = 0; i < settled.length; i += 1) {
      const entry = settled[i];
      const item = candidates[i];
      if (entry.status === 'fulfilled') {
        const result = entry.value || {};
        results.push({ ...result, item_id: result.item_id || item.id });
        if (result.reason === 'no_references' || result.reason === 'disabled') {
          state.characterSuggestionCache.delete(characterSuggestionItemKey(item));
        }
      } else {
        failedCount += 1;
        const e = entry.reason;
        logUiAction('edit_character_suggestions_failed', {
          ...commonLog,
          success_count: results.length,
          failed_count: failedCount,
          suggestion_count: 0,
          item_id: item.id,
          file_name: item.file_name || '',
          artist_id: item.artist_id || null,
          error: e?.message || String(e),
          ...(results.length
            ? summarizeRecognitionMeta(runtimeOf(), false)
            : summarizeRecognitionMeta(e?.detail, true)),
        });
      }
    }
    if (!results.length && failedCount > 0) {
      state.characterSuggestionStatus = 'unavailable';
      state.characterSuggestionMessage = '识别不可用';
      return;
    }
    if (!isCurrentCharacterSuggestionRequest(seq, pageKey)) return;
    state.characterTagSuggestions = aggregateCharacterTagSuggestions(results);
    state.characterSuggestionStatus = state.characterTagSuggestions.length ? 'ready' : 'none';
    state.characterSuggestionMessage = '';
    logUiAction('edit_character_suggestions_done', {
      ...commonLog,
      success_count: results.length,
      failed_count: failedCount,
      suggestion_count: state.characterTagSuggestions.length,
      ...summarizeRecognitionMeta(runtimeOf(), false),
    });
  } finally {
    if (isCurrentCharacterSuggestionRequest(seq, pageKey)) {
      state.characterSuggestionLoading = false;
      renderCharacterTagSuggestions();
    }
  }
}

export function scheduleCharacterTagSuggestions() {
  if (state.selectedIds.size === 0) return;
  const pageKey = characterSuggestionPageKey();
  const scheduleSeq = nextRequestSeq('characterSuggestionScheduleSeq');
  clearCharacterSuggestionTimers();
  state.characterSuggestionScheduleFrame = requestAnimationFrame(() => {
    state.characterSuggestionScheduleFrame = null;
    state.characterSuggestionScheduleTimer = setTimeout(() => {
      state.characterSuggestionScheduleTimer = null;
      if (!isCurrentRequestSeq('characterSuggestionScheduleSeq', scheduleSeq)) return;
      if (state.selectedIds.size === 0 || pageKey !== characterSuggestionPageKey()) return;
      const settled = state.characterSuggestionStatus !== 'idle'
        && state.characterSuggestionStatus !== 'unavailable';
      if (
        pageKey === state.characterSuggestionPageKey
        && (state.characterSuggestionLoading || settled)
      ) {
        renderCharacterTagSuggestions();
        return;
      }
      loadCharacterTagSuggestions();
    }, CHARACTER_SUGGESTION_DELAY_MS);
  });
}

export async function ensureEditTagContext() {
  const artistIds = selectedEditArtistIds();
  const contextKey = artistIds.join(',');
  state.editContextArtistId = artistIds.length === 1 ? artistIds[0] : null;
  if (!artistIds.length) {
    editTagContextLoadToken++;
    editTagContextInFlight = null;
    state.editTagContextLoading = false;
    state.editContextKey = '';
    renderEditTagPicker();
    return;
  }
  if (contextKey && state.editContextKey === contextKey) {
    editTagContextLoadToken++;
    editTagContextInFlight = null;
    state.editTagContextLoading = false;
    pruneSelectedEditTags();
    renderEditTagPicker();
    return;
  }
  if (editTagContextInFlight && editTagContextInFlight.contextKey === contextKey) {
    renderEditTagPicker();
    await editTagContextInFlight.promise;
    return;
  }

  const token = ++editTagContextLoadToken;
  state.editTagContextLoading = true;
  renderEditTagPicker();
  const promise = (async () => {
    try {
      const groups = await Promise.all(
        artistIds.map(id => API.get(`/api/tags?artist_id=${id}`).catch(() => []))
      );
      if (token !== editTagContextLoadToken) return;
      state.tags = mergeTagsByName(groups);
      state.editContextKey = contextKey;
      pruneSelectedEditTags();
      logUiAction('edit_tag_context_loaded', {
        artist_ids: artistIds,
        tag_count: state.tags.length,
        selected_count: state.selectedIds.size,
      });
    } finally {
      if (editTagContextInFlight && editTagContextInFlight.token === token) {
        editTagContextInFlight = null;
      }
      if (token === editTagContextLoadToken) {
        state.editTagContextLoading = false;
        renderEditTagPicker();
      }
    }
  })();
  editTagContextInFlight = { contextKey, token, promise };
  await promise;
}

function pruneSelectedEditTags() {
  // Keep only numeric ids so name-keyed virtual rows (`name:*`) never store NaN.
  const existing = new Set(
    editAvailableTags().map(tag => numericTagId(tag.id)).filter(id => id != null)
  );
  state.selectedEditTagIds = new Set(
    [...state.selectedEditTagIds].map(numericTagId).filter(id => id != null && existing.has(id))
  );
  state.selectedEditTagNames = new Set(
    [...state.selectedEditTagNames].filter(name => tagNameKey(name))
  );
}

function exactEditTagMatch(query) {
  const q = tagNameKey(query);
  if (!q) return null;
  return editAvailableTags().find(tag => tagNameKey(tag.name) === q) || null;
}

function selectedEditTagNameKeys() {
  return new Set(selectedEditTagNames().map(tagNameKey));
}

function selectedItemExistingEditTagKeys() {
  ensureEditItemsIndex();
  const keys = new Set();
  state.selectedIds.forEach(id => {
    const item = editItemsById.get(Number(id));
    if (!item) return;
    (item.tags || []).forEach(tag => {
      const key = tagNameKey(tag.name || tag.tag_name || '');
      if (key) keys.add(key);
    });
  });
  return keys;
}

export function renderEditTagPicker() {
  const panel = $('#editTagPickerPanel');
  if (!panel) return;
  if (state.editTagContextLoading) {
    panel.innerHTML = '<div class="tag-picker-empty">正在读取角色</div>';
    updateEditTagPickerSummary();
    return;
  }
  pruneSelectedEditTags();
  const query = (state.editTagQuery || '').trim();
  const tags = editTagOptions(query);
  const selectedNameKeys = selectedEditTagNameKeys();
  const existingNameKeys = selectedItemExistingEditTagKeys();
  const selectedIdSet = new Set(
    [...state.selectedEditTagIds].map(numericTagId).filter(id => id != null)
  );
  const isSelected = tag => {
    const id = numericTagId(tag.id);
    return (id != null && selectedIdSet.has(id)) || selectedNameKeys.has(tagNameKey(tag.name));
  };
  const renderRow = tag => {
    const selected = isSelected(tag);
    const globalAttr = tag.global ? ` data-global-tag-id="${tag.id}"` : '';
    const meta = tag.character_library ? '角色库' : (tag.item_count || 0);
    return `
      <button class="btn tag-picker-option${selected ? ' selected' : ''}" type="button"
        data-tag-id="${tag.id}"${globalAttr} data-tag-name="${escHtml(tag.name)}"
        aria-pressed="${selected ? 'true' : 'false'}">
        <span data-i18n-skip>${escHtml(tag.name)}</span>
        <em>${escHtml(String(meta))}</em>
      </button>
    `;
  };
  const renderGroup = (label, groupTags, hint) => {
    if (!groupTags.length) return '';
    return `
      <div class="tag-picker-group">${escHtml(label)}${hint ? `<em>${escHtml(hint)}</em>` : ''}</div>
      ${groupTags.map(renderRow).join('')}
    `;
  };
  const selectedTags = [];
  const existingTags = [];
  const otherTags = [];
  for (const tag of tags) {
    if (isSelected(tag)) selectedTags.push(tag);
    else if (existingNameKeys.has(tagNameKey(tag.name))) existingTags.push(tag);
    else otherTags.push(tag);
  }
  const rows = [
    renderGroup('已选角色', selectedTags, '点击移除'),
    renderGroup('图上已有角色', existingTags, '点击移除'),
    renderGroup('其他角色', otherTags, ''),
  ];
  if (state.editGlobalTagSearchLoading) {
    rows.push('<div class="tag-picker-empty">正在搜索全局角色</div>');
  }
  if (query && !state.editGlobalTagSearchLoading && !exactEditTagMatch(query)) {
    rows.push(`
      <button class="btn tag-picker-option tag-picker-create" type="button"
        data-create-tag="${escHtml(query)}">
        <span>${t('创建角色：{query}', { query: escHtml(query) })}</span>
      </button>
    `);
  }
  const emptyText = query ? '没有匹配的全局角色，按回车创建' : '输入角色名搜索全局角色';
  editTagPickerActiveIndex = -1;
  panel.innerHTML = rows.join('') || `<div class="tag-picker-empty">${emptyText}</div>`;
  if (panel.dataset.pickerBound !== '1') {
    panel.dataset.pickerBound = '1';
    panel.addEventListener('click', e => {
      const target = e.target instanceof Element ? e.target : null;
      if (!target) return;
      const createBtn = target.closest('[data-create-tag]');
      if (createBtn && panel.contains(createBtn)) {
        createOrSelectEditTag(createBtn.dataset.createTag || '');
        return;
      }
      const tagBtn = target.closest('[data-tag-id]');
      if (tagBtn && panel.contains(tagBtn)) {
        toggleEditTagSelection(tagBtn.dataset.tagId, tagBtn.dataset.tagName || '');
      }
    });
  }
  updateEditTagPickerSummary();
}

function updateEditTagPickerSummary() {
  const names = selectedEditTagNames();
  const count = names.length;
  const summary = $('#editTagPickerSummary');
  if (summary) {
    summary.textContent = count ? t('已选 {count} 个角色', { count }) : '未选角色';
    summary.title = count ? names.join('、') : '';
    summary.classList.toggle('has-selection', count > 0);
  }
  const input = $('#editTagSearch');
  if (input) input.placeholder = count ? '继续搜索角色' : '选择或搜索角色';
}

export function cancelGlobalEditTagSearch() {
  editGlobalTagSearchAbortController.cancel();
  state.editGlobalTagSearchLoading = false;
  if (editGlobalTagSearchTimer) {
    clearTimeout(editGlobalTagSearchTimer);
    editGlobalTagSearchTimer = null;
  }
}

export function scheduleGlobalEditTagSearch(query = state.editTagQuery, delay = 250) {
  cancelGlobalEditTagSearch();
  editGlobalTagSearchTimer = setTimeout(() => {
    editGlobalTagSearchTimer = null;
    loadGlobalEditTagResults(query);
  }, delay);
}

function clearEditTagQuery() {
  cancelGlobalEditTagSearch();
  state.editTagQuery = '';
  const input = $('#editTagSearch');
  if (input) input.value = '';
}

export function openEditTagPicker(options = {}) {
  $('#editTagPicker').classList.add('open');
  renderEditTagPicker();
  ensureEditTagContext();
  if (options.immediate !== false) {
    cancelGlobalEditTagSearch();
    loadGlobalEditTagResults(state.editTagQuery);
  } else {
    scheduleGlobalEditTagSearch(state.editTagQuery, 250);
  }
}

export function closeEditTagPicker() {
  cancelGlobalEditTagSearch();
  $('#editTagPicker').classList.remove('open');
  clearEditTagQuery();
  renderEditTagPicker();
}

function setSelectedEditTagName(name, selected) {
  const key = tagNameKey(name);
  if (!key) return;
  const retained = [...state.selectedEditTagNames].filter(existing => tagNameKey(existing) !== key);
  if (selected) retained.push(name.trim());
  state.selectedEditTagNames = new Set(retained);
}

function resolveEditTag(tagId, tagName = '') {
  const id = numericTagId(tagId);
  const nameKey = tagNameKey(tagName);
  const tag = id != null
    ? editAvailableTags().find(row => numericTagId(row.id) === id)
    : (nameKey ? editAvailableTags().find(row => tagNameKey(row.name) === nameKey) : null);
  return { id, tag: tag || null, name: tagName || tag?.name || '' };
}

function removeSelectedEditTag(tagId, tagName = '') {
  const { id, name } = resolveEditTag(tagId, tagName);
  if (id != null) state.selectedEditTagIds.delete(id);
  setSelectedEditTagName(name, false);
  state.characterSuggestionSelectedNames.delete(tagNameKey(name));
}

function logEditTagSelect(name, selected, tag) {
  logUiAction('edit_tag_select', {
    name,
    selected,
    global: Boolean(tag?.global),
    selected_count: state.selectedIds.size,
    artist_ids: selectedEditArtistIds(),
  });
}

function selectEditTag(tagId, tagName = '') {
  const { id, tag, name } = resolveEditTag(tagId, tagName);
  if (!name) return;
  if (id != null) state.selectedEditTagIds.add(id);
  setSelectedEditTagName(name, true);
  logEditTagSelect(name, true, tag);
  clearEditTagQuery();
  openEditTagPicker();
}

function toggleEditTagSelection(tagId, tagName = '') {
  const { id, tag, name } = resolveEditTag(tagId, tagName);
  const selected = (id != null && state.selectedEditTagIds.has(id))
    || selectedEditTagNameKeys().has(tagNameKey(name));
  if (selected) {
    removeSelectedEditTag(id, name);
  } else if (name) {
    if (id != null) state.selectedEditTagIds.add(id);
    setSelectedEditTagName(name, true);
  }
  logEditTagSelect(name, !selected, tag);
  clearEditTagQuery();
  renderEditTagPicker();
  loadGlobalEditTagResults('');
  ensureEditTagContext();
}

export function moveEditTagPickerActive(step) {
  const picker = $('#editTagPicker');
  if (picker && !picker.classList.contains('open')) openEditTagPicker();
  const res = stepActiveOption($('#editTagPickerPanel'), '.tag-picker-option', editTagPickerActiveIndex, step);
  editTagPickerActiveIndex = res.index;
}

export function selectFirstEditTagResult() {
  const panel = $('#editTagPickerPanel');
  if (panel && editTagPickerActiveIndex >= 0) {
    const active = Array.from(panel.querySelectorAll('.tag-picker-option'))[editTagPickerActiveIndex];
    if (active) {
      editTagPickerActiveIndex = -1;
      if (active.dataset.createTag) {
        createOrSelectEditTag(active.dataset.createTag);
      } else if (active.dataset.tagId) {
        toggleEditTagSelection(active.dataset.tagId, active.dataset.tagName || '');
      }
      return;
    }
  }
  const query = (state.editTagQuery || '').trim();
  const exact = exactEditTagMatch(query);
  if (exact) {
    selectEditTag(exact.id, exact.name);
    return;
  }
  const first = $('#editTagPickerPanel [data-tag-id]');
  if (first) {
    selectEditTag(first.dataset.tagId, first.dataset.tagName || '');
    return;
  }
  if (query) createOrSelectEditTag(query);
}

function addVirtualEditTag(tagName) {
  const key = tagNameKey(tagName);
  if (!key) return null;
  const existing = exactEditTagMatch(tagName);
  if (existing) {
    selectEditTag(existing.id, existing.name);
    return existing;
  }
  const virtual = { id: `name:${key}`, name: tagName.trim(), item_count: 0, virtual: true };
  state.tags = [...(state.tags || []).filter(tag => tagNameKey(tag.name) !== key), virtual];
  setSelectedEditTagName(tagName, true);
  clearEditTagQuery();
  renderEditTagPicker();
  openEditTagPicker();
  return virtual;
}

async function createOrSelectEditTag(name = '') {
  if (state.readOnlyMode) return null;
  const tagName = (name || state.editTagQuery || $('#editTagSearch')?.value || '').trim();
  if (!tagName) {
    toast('请输入角色名', 'error');
    return null;
  }
  const existing = exactEditTagMatch(tagName);
  if (existing) {
    selectEditTag(existing.id, existing.name);
    return existing;
  }
  const artistId = currentEditArtistId();
  if (!artistId) return addVirtualEditTag(tagName);
  if (isActionBusy('edit-create-tag', tagName)) return null;
  const artistLoadSeqAtStart = Number(state.artistLoadSeq || 0);
  const artistChanged = () => Number(state.artistLoadSeq || 0) !== artistLoadSeqAtStart;
  return runBusyAction('edit-create-tag', tagName, async () => {
    try {
      const created = await API.post(`/api/tags?artist_id=${artistId}&name=${encodeURIComponent(tagName)}`);
      invalidateDefaultGlobalEditTagCache();
      if (artistChanged()) return null;
      const refreshedTags = await API.get(`/api/tags?artist_id=${artistId}`);
      if (artistChanged()) return null;
      state.tags = refreshedTags;
      if (created && created.id) selectEditTag(Number(created.id), created.name || tagName);
      setSelectedEditTagName(tagName, true);
      clearEditTagQuery();
      renderEditTagPicker();
      openEditTagPicker();
      toast('角色已创建', 'success');
      return created;
    } catch (e) {
      toast(e && e.message ? e.message : '创建角色失败', 'error');
      return null;
    }
  });
}

export async function selectOrCreateEditTagQuery(query = '') {
  const tagName = (String(query || '').trim() || state.editTagQuery || $('#editTagSearch')?.value || '').trim();
  return tagName ? createOrSelectEditTag(tagName) : null;
}

export function selectedEditTagIds() {
  const selected = new Set([...state.selectedEditTagIds].map(numericTagId).filter(id => id != null));
  const selectedNames = selectedEditTagNameKeys();
  return editAvailableTags()
    .filter(tag => selected.has(numericTagId(tag.id)) || selectedNames.has(tagNameKey(tag.name)))
    .map(tag => numericTagId(tag.id))
    .filter(id => id != null);
}

export function selectedEditTagNames(extraTagIds = []) {
  const names = [...state.selectedEditTagNames];
  const ids = new Set(
    [...state.selectedEditTagIds, ...(extraTagIds || [])].map(numericTagId).filter(id => id != null)
  );
  editAvailableTags().forEach(tag => {
    const id = numericTagId(tag.id);
    if (id != null && ids.has(id) && tag.name) names.push(tag.name);
  });
  const byKey = new Map();
  names.forEach(name => {
    const key = tagNameKey(name);
    if (key && !byKey.has(key)) byKey.set(key, name.trim());
  });
  return [...byKey.values()];
}

export function clearSelectedEditTags() {
  state.selectedEditTagIds.clear();
  state.selectedEditTagNames.clear();
  state.characterSuggestionSelectedNames.clear();
  renderEditTagPicker();
  updateEditTagPickerSummary();
}

export function characterSuggestionCoverageWarning(itemIds, tagNames) {
  const selectedItemIds = itemIds || [];
  const selectedSuggestionNames = state.characterSuggestionSelectedNames || new Set();
  const suggestion = (state.characterTagSuggestions || []).find(row => {
    if (!selectedSuggestionNames.has(tagNameKey(row.name))) return false;
    if (!(tagNames || []).some(name => tagNameKey(name) === tagNameKey(row.name))) return false;
    const hitIds = new Set((row.item_ids || []).map(Number));
    return selectedItemIds.filter(id => hitIds.has(Number(id))).length < selectedItemIds.length;
  });
  if (!suggestion) return '';
  const hitIds = new Set((suggestion.item_ids || []).map(Number));
  const hitCount = selectedItemIds.filter(id => hitIds.has(Number(id))).length;
  return t('角色建议命中 {hit}/{total} 项，角色仍会应用到全部 {total} 项；是否继续？', {
    hit: hitCount,
    total: selectedItemIds.length,
  });
}

async function putItemTags(ids, tagNames, tagIds, artistId, mode) {
  if (tagNames.length) {
    return API.putJson(
      '/api/items/tags-by-name',
      { item_ids: ids, tag_names: tagNames, mode },
      { timeoutMs: 60000 }
    );
  }
  if (artistId) {
    return API.put(
      `/api/items/tags?artist_id=${artistId}&item_ids=${ids.join(',')}&tag_ids=${tagIds.join(',')}&mode=${mode}`
    );
  }
  return null;
}

export async function classifyItems(ids, tagIds, mode = 'add') {
  if (state.readOnlyMode || !ids.length || isActionBusy('edit-classify-items')) return;
  const tagNames = selectedEditTagNames(tagIds);
  if (!tagNames.length && !tagIds.length) return;
  const artistId = currentEditArtistId();
  const ctx = captureArtistContext();
  const gridScrollAnchor = captureGridScrollAnchor();
  return runBusyAction('edit-classify-items', '', async () => {
    try {
      const result = await putItemTags(ids, tagNames, tagIds, artistId, mode);
      invalidateDefaultGlobalEditTagCache();
      logUiAction('edit_apply_result', {
        target: 'items', mode, requested_count: ids.length, item_ids: ids,
        updated: result?.updated || 0, artists: result?.artists || 0,
        tags: result?.tags || tagNames.length || tagIds.length, propagated: result?.propagated || 0,
        tag_ids: tagIds, tag_names: tagNames,
        changed_count: result?.changed_count || 0, changed_item_ids: result?.changed_item_ids || [],
      });
      const changedCount = Number(result?.changed_count ?? result?.updated ?? 0);
      if (changedCount > 0) {
        const undoItemIds = Array.isArray(result?.changed_item_ids) && result.changed_item_ids.length
          ? result.changed_item_ids.map(Number).filter(Boolean)
          : ids.map(Number).filter(Boolean);
        const reverseMode = mode === 'remove' ? 'add' : 'remove';
        const undoTagNames = [...tagNames];
        const undoTagIds = [...tagIds];
        pushUndoAction({
          label: '角色已更新', kind: 'tags',
          meta: { mode, reverseMode, itemIds: undoItemIds, tagNames: undoTagNames, tagIds: undoTagIds },
          undo: async () => {
            await putItemTags(undoItemIds, undoTagNames, undoTagIds, artistId, reverseMode);
            invalidateDefaultGlobalEditTagCache();
            if (ctx.artistId) scheduleFolderRenamesRefresh(ctx.artistId);
            resetCharacterTagSuggestions({ clearCache: true });
            if (state.mode !== 'moves') {
              await refreshArtistBrowseState(ctx.artistId, { tags: true });
              renderEditTagPicker();
              await loadItemsPreservingDepth();
            }
          },
        });
        if (ctx.artistId) scheduleFolderRenamesRefresh(ctx.artistId);
      } else {
        toast('角色未变化', 'warn');
      }

      if (!ctx.isCurrent()) {
        state.characterSuggestionCache?.clear?.();
        return;
      }
      clearSelectedEditTags();
      applySelectionChange([], { reason: 'classify_items_cleared', schedule: false });
      resetCharacterTagSuggestions({ clearCache: true });
      if (ctx.artistId) {
        if (!(await refreshArtistBrowseState(ctx.artistId, { isCurrent: ctx.isCurrent, tags: true }))) return;
      } else {
        await ensureEditTagContext();
        if (!ctx.isCurrent()) return;
      }
      renderEditTagPicker();
      if (!(await finishGridEditMutation(ctx, gridScrollAnchor, { target: 'items', mode }))) return;
      return result;
    } catch (e) {
      const message = e.message || String(e);
      logUiAction('edit_apply_result', {
        target: 'items', mode, requested_count: ids.length, item_ids: ids,
        tag_ids: tagIds, tag_names: tagNames, error: message,
      });
      toast((mode === 'remove' ? '移除角色失败：' : '添加角色失败：') + message, 'error');
      return { failed: true, error: message };
    }
  });
}

export async function classifyFolder(folder, tagIds, mode = 'add', explicitTagNames = null) {
  if (state.readOnlyMode || !state.currentArtist || !folder) return;
  if (isActionBusy('edit-classify-folder', folder)) return;
  const tagNames = explicitTagNames && explicitTagNames.length
    ? [...explicitTagNames]
    : selectedEditTagNames(tagIds);
  if (!tagNames.length && !tagIds.length) return;
  const ctx = captureArtistContext({ requireBrowse: true });
  const gridScrollAnchor = captureGridScrollAnchor();
  return runBusyAction('edit-classify-folder', folder, async () => {
    try {
      const result = tagNames.length
        ? await API.putJson(
          '/api/folders/tags-by-name',
          { artist_id: ctx.artistId, folder, tag_names: tagNames, mode },
          { timeoutMs: 60000 },
        )
        : await API.put(
          `/api/folders/tags?artist_id=${ctx.artistId}&folder=${encodeURIComponent(folder)}&tag_ids=${tagIds.join(',')}&mode=${mode}`,
        );
      invalidateDefaultGlobalEditTagCache();
      logUiAction('edit_apply_result', {
        target: 'folder', mode, folder, updated: result?.updated || 0,
        tag_ids: tagIds, tag_names: result?.tag_names || tagNames,
      });
      if (Number(result?.updated ?? 0) > 0) {
        toast(t('文件夹角色已更新：{count} 张', { count: result.updated }), 'success');
        scheduleFolderRenamesRefresh(ctx.artistId);
      } else {
        toast('角色未变化', 'warn');
      }
      if (!ctx.isCurrent()) {
        state.characterSuggestionCache?.clear?.();
        return;
      }
      clearSelectedEditTags();
      resetCharacterTagSuggestions({ clearCache: true });
      updateEditBar();
      const ok = await refreshArtistBrowseState(ctx.artistId, {
        isCurrent: ctx.isCurrent, tags: true, folders: true, editPicker: true,
      });
      if (!ok) return;
      await finishGridEditMutation(ctx, gridScrollAnchor, { target: 'folder', mode, folder });
    } catch (e) {
      logUiAction('edit_apply_result', { target: 'folder', mode, folder, error: e.message });
      toast('更新文件夹角色失败：' + e.message, 'error');
    }
  });
}

function archivePlanHasMoveTarget(plan) {
  return plan?.plan_kind === 'split_by_tag'
    ? Number(plan.split_action_count || 0) > 0
    : Boolean(plan?.target_folder);
}

function archivePlanTargetLabel(plan) {
  if (plan?.plan_kind === 'split_by_tag') {
    const targets = (Array.isArray(plan.target_folders) ? plan.target_folders : [])
      .map(value => String(value || '')).filter(Boolean);
    return targets.join('；')
      || t('拆分到 {count} 个位置', { count: Number(plan.split_action_count || 0) });
  }
  return String(plan?.target_folder || '');
}

const ARCHIVE_NOT_READY_MESSAGES = {
  needs_tags: '文件夹尚未就绪（缺少角色或有效日期）',
  needs_date: '文件夹尚未就绪（缺少角色或有效日期）',
  date_conflict: '文件夹尚未就绪（日期跨月冲突）',
  inconsistent_tags: '文件夹尚未就绪（角色不一致）',
  blocked: '文件夹尚未就绪（路径不安全）',
  failed: '文件夹尚未就绪（上次整理失败）',
  error: '文件夹尚未就绪（上次整理失败）',
  executed: '该文件夹已整理',
  reverted: '文件夹尚未就绪（整理已撤销）',
};

export async function archiveCurrentFolder() {
  if (state.readOnlyMode) return;
  const folder = state.activeFolder;
  const artist = state.currentArtist;
  if (!artist || !folder || isActionBusy('edit-archive-folder', folder)) return;
  const ctx = captureArtistContext();
  return runBusyAction('edit-archive-folder', folder, async () => {
    try {
      const plansResult = await API.get(`/api/folder-renames?artist_id=${encodeURIComponent(artist.id)}`);
      if (!ctx.isCurrent()) return;
      const plans = Array.isArray(plansResult?.plans) ? plansResult.plans : [];
      const plan = plans.find(p => p.source_folder === folder);
      if (!plan) return toast('文件夹尚未就绪（未生成整理计划）', 'warn');
      if (!ARCHIVE_CONFIRMABLE_STATUSES.includes(plan.status)) {
        return toast(ARCHIVE_NOT_READY_MESSAGES[plan.status] || '文件夹尚未就绪', 'warn');
      }
      if (!archivePlanHasMoveTarget(plan)) {
        return toast(
          plan.plan_kind === 'split_by_tag' ? '文件夹尚未就绪（未生成拆分目标）' : '文件夹尚未就绪（未生成目标路径）',
          'warn',
        );
      }
      const otherRuns = plans.filter(p => p !== plan && p.status === 'confirmed' && archivePlanHasMoveTarget(p));
      const runList = [plan, ...otherRuns];
      const confirmMsg = t(
        '整理归档将执行该画师全部已确认计划，共移动 {count} 个文件夹：\n{lines}\n确定继续？',
        { count: runList.length, lines: runList.map(p => `${p.source_folder} → ${archivePlanTargetLabel(p)}`).join('\n') },
      );
      if (!confirm(confirmMsg) || !ctx.isCurrent()) return;
      if (plan.status !== 'confirmed') {
        await API.post(`/api/folder-renames/plans/${plan.id}/reconfirm`);
        if (!ctx.isCurrent()) return;
      }
      const result = await API.postJson(
        '/api/folder-renames/execute', { artist_id: artist.id, dry_run: false }, { timeoutMs: 600000 },
      );
      if (!ctx.isCurrent()) return;
      const rows = Array.isArray(result?.results) ? result.results : [];
      const currentExecuted = rows.find(r => Number(r.plan_id) === Number(plan.id))?.status === 'executed';
      const successful = rows.filter(r => r.status === 'executed').length;
      const failed = rows.filter(r => r.status === 'error').length;
      const skipped = Math.max(0, rows.length - successful - failed);
      if (failed > 0 && successful > 0) {
        toast(
          skipped
            ? t('部分整理失败：{successful} 个成功、{skipped} 个跳过、{failed} 个失败', { successful, skipped, failed })
            : t('部分整理失败：{successful} 个成功、{failed} 个失败', { successful, failed }),
          'error',
        );
      } else if (failed > 0) {
        toast(
          skipped
            ? t('整理失败：{failed} 个整理项、{skipped} 个跳过', { failed, skipped })
            : t('整理失败：{failed} 个整理项', { failed }),
          'error',
        );
      } else {
        toast(t('整理完成：{successful} 个整理项', { successful }), successful ? 'success' : 'info');
      }
      if (currentExecuted) state.activeFolder = null;
      if (!(await refreshArtistBrowseState(artist.id, { isCurrent: ctx.isCurrent, folders: true }))) return;
      updateEditBar();
      syncBrowseUrl('replace');
      loadItems();
    } catch (e) {
      toast('归档执行失败：' + (e.message || e), 'error');
    }
  });
}

export async function removeSelectedTagsFromItems() {
  if (state.readOnlyMode || isActionBusy('edit-remove-tags')) return;
  const ids = [...state.selectedIds];
  const tagIds = selectedEditTagIds();
  const tagNames = selectedEditTagNames(tagIds);
  if (state.selectedIds.size === 0) return toast('请先选择要移除角色的媒体', 'error');
  if (tagIds.length === 0 && tagNames.length === 0) return toast('请选择要移除的角色', 'error');
  const baseLog = { mode: 'remove', item_ids: ids, tag_ids: tagIds, tag_names: tagNames };
  return runBusyAction('edit-remove-tags', '', async () => {
    try {
      const result = await classifyItems(ids, tagIds, 'remove');
      if (result?.failed) {
        logUiAction('edit_remove_tags_result', { ...baseLog, error: result.error || 'failed' });
        return result;
      }
      tagIds.forEach(tagId => {
        const tag = editAvailableTags().find(c => Number(c.id) === Number(tagId));
        removeSelectedEditTag(tagId, tag?.name || '');
      });
      logUiAction('edit_remove_tags_result', {
        ...baseLog, updated: result?.updated || 0,
        changed_count: result?.changed_count || 0, changed_item_ids: result?.changed_item_ids || [],
      });
      return result;
    } catch (e) {
      logUiAction('edit_remove_tags_result', { ...baseLog, error: e.message });
      toast('移除角色失败：' + e.message, 'error');
    }
  });
}

function recentMoveFoldersKey() {
  const artistId = state.currentArtist ? Number(state.currentArtist.id) : null;
  return artistId ? `${RECENT_MOVE_FOLDERS_KEY}:${artistId}` : RECENT_MOVE_FOLDERS_KEY;
}

function getRecentMoveFolders() {
  const list = storage.getJson(recentMoveFoldersKey(), []);
  return Array.isArray(list) ? list.filter(s => typeof s === 'string' && s.trim()) : [];
}

function saveRecentMoveFolder(folder) {
  const list = getRecentMoveFolders().filter(f => f !== folder);
  list.unshift(folder);
  storage.setJson(recentMoveFoldersKey(), list.slice(0, 8));
}

export function closeItemMoveFolderDialog() {
  closeModalDialog($('#itemMoveFolderDialog'), { restoreOpener: false });
}

export function openItemMoveFolderDialog() {
  if (state.readOnlyMode || state.selectedIds.size === 0 || !state.currentArtist) return;
  const dialog = $('#itemMoveFolderDialog');
  if (!dialog || typeof dialog.showModal !== 'function') return;
  state.itemMoveFolderTarget = '';
  state.itemMoveFolderFilter = '';
  const searchInput = $('#itemMoveFolderSearch');
  if (searchInput) searchInput.value = '';
  renderItemMoveFolderDialog();
  openModalDialog(dialog, { opener: null, focusSelector: '#itemMoveFolderSearch' });
}

export function setItemMoveFolderFilter(query) {
  state.itemMoveFolderFilter = String(query || '');
  renderItemMoveFolderDialog();
}

let moveFolderFlatCache = { source: null, list: [] };

function flatMoveFolders(root) {
  if (moveFolderFlatCache.source === root) return moveFolderFlatCache.list;
  const allFolders = [];
  const collect = (node, level = 0) => {
    if (!node || typeof node !== 'object' || Array.isArray(node)) return;
    if (node.path) {
      allFolders.push({
        path: node.path,
        pathLower: node.path.toLowerCase(),
        name: node.name || node.path,
        nameLower: (node.name || node.path).toLowerCase(),
        item_count: node.item_count || 0,
        level,
      });
    }
    const children = Array.isArray(node.children) ? node.children : [];
    for (const child of children) collect(child, node.path ? level + 1 : 0);
  };
  collect(root);
  moveFolderFlatCache = { source: root, list: allFolders };
  return allFolders;
}

function syncItemMoveFolderSelectionDom() {
  const currentTarget = state.itemMoveFolderTarget;
  const filter = String(state.itemMoveFolderFilter || '').trim();
  const recentList = $('#itemMoveRecentList');
  if (recentList?.querySelectorAll) {
    recentList.querySelectorAll('[data-item-move-folder]').forEach(el => {
      el.classList.toggle('active', el.dataset.itemMoveFolder === currentTarget);
    });
  }
  const tree = $('#itemMoveFolderTree');
  if (tree?.querySelectorAll) {
    tree.querySelectorAll('[data-item-move-folder]').forEach(el => {
      el.classList.toggle('selected', el.dataset.itemMoveFolder === currentTarget);
    });
  }
  const preview = $('#itemMoveTargetPreview');
  if (preview) {
    if (currentTarget) {
      preview.textContent = t('目标文件夹：{folder}', { folder: currentTarget });
    } else if (filter) {
      preview.textContent = t('将创建新文件夹：{folder}', { folder: filter });
    } else {
      preview.textContent = t('未选择目标文件夹');
    }
  }
  const confirmBtn = $('#itemMoveFolderConfirmBtn');
  if (confirmBtn) {
    confirmBtn.disabled = Boolean(state.readOnlyMode) || (!currentTarget && !filter);
  }
}

export function selectItemMoveFolderTarget(folder) {
  state.itemMoveFolderTarget = String(folder || '').trim();
  const tree = $('#itemMoveFolderTree');
  if (tree?.querySelector?.('[data-item-move-folder]')) {
    syncItemMoveFolderSelectionDom();
  } else {
    renderItemMoveFolderDialog();
  }
}

export function moveItemMoveFolderActive(step) {
  const tree = $('#itemMoveFolderTree');
  if (!tree) return;
  const entries = Array.from(tree.querySelectorAll('[data-item-move-folder]'));
  const currentIdx = entries.findIndex(el => el.dataset.itemMoveFolder === state.itemMoveFolderTarget);
  const res = stepActiveOption(tree, '[data-item-move-folder]', currentIdx, step, 'selected');
  const target = res.element?.dataset?.itemMoveFolder || '';
  if (target) selectItemMoveFolderTarget(target);
}

export function renderItemMoveFolderDialog() {
  if (!$('#itemMoveFolderDialog')) return;
  const filter = String(state.itemMoveFolderFilter || '').trim();
  const filterLower = filter.toLowerCase();
  const recentBar = $('#itemMoveRecentBar');
  const recentList = $('#itemMoveRecentList');
  if (recentBar && recentList) {
    const recents = getRecentMoveFolders();
    if (recents.length > 0 && !filter) {
      recentBar.hidden = false;
      recentList.innerHTML = recents.map(folder => `
        <button class="item-move-recent-pill${state.itemMoveFolderTarget === folder ? ' active' : ''}"
          type="button" data-i18n-skip data-i18n-skip-subtree
          data-item-move-folder="${escHtml(folder)}">${escHtml(folder)}</button>
      `).join('');
    } else {
      recentBar.hidden = true;
      recentList.replaceChildren();
    }
  }
  const treeContainer = $('#itemMoveFolderTree');
  if (treeContainer) {
    const allFolders = flatMoveFolders(state.folders);
    const filtered = filterLower
      ? allFolders.filter(f => f.pathLower.includes(filterLower) || f.nameLower.includes(filterLower))
      : allFolders;
    const folderIcon = buttonIcon('folder');
    const parts = [];
    if (filter && !allFolders.some(f => f.pathLower === filterLower)) {
      const selected = state.itemMoveFolderTarget === filter;
      parts.push(`
        <button class="artist-folder-picker-entry item-move-create-entry${selected ? ' selected' : ''}"
          type="button" data-item-move-folder="${escHtml(filter)}">
          <span class="artist-folder-entry-icon" aria-hidden="true">${folderIcon}</span>
          <span class="artist-folder-entry-name">${t('创建「{folder}」并移动', { folder: escHtml(filter) })}</span>
        </button>
      `);
    }
    if (filtered.length > 0) {
      for (const folder of filtered) {
        const selected = state.itemMoveFolderTarget === folder.path;
        parts.push(`
          <button class="artist-folder-picker-entry${selected ? ' selected' : ''}"
            type="button" data-i18n-skip-subtree
            data-item-move-folder="${escHtml(folder.path)}" style="--level: ${folder.level}">
            <span class="artist-folder-entry-icon" aria-hidden="true">${folderIcon}</span>
            <span class="artist-folder-entry-name" data-i18n-skip>${escHtml(folder.path)}</span>
            <span class="artist-folder-entry-count">${folder.item_count}</span>
          </button>
        `);
      }
    } else if (!filter) {
      parts.push(`<div class="move-empty small">${t('当前画师暂无子文件夹，可直接在上方输入新文件夹名')}</div>`);
    } else if (!parts.length) {
      parts.push(`<div class="move-empty small">${t('未找到匹配的文件夹')}</div>`);
    }
    treeContainer.innerHTML = parts.join('');
  }
  syncItemMoveFolderSelectionDom();
}

export async function executeBundleSelectedItems(targetFolder) {
  if (state.readOnlyMode) return;
  const artist = state.currentArtist;
  const selectedCount = state.selectedIds.size;
  if (!artist || selectedCount === 0 || isActionBusy('edit-bundle-items')) return;
  const trimmedTarget = String(targetFolder || '').trim();
  if (!trimmedTarget) return;
  const ctx = captureArtistContext();
  saveRecentMoveFolder(trimmedTarget);
  closeItemMoveFolderDialog();
  return runBusyAction('edit-bundle-items', '', async () => {
    try {
      const res = await API.postJson(
        '/api/items/bundle',
        { artist_id: artist.id, item_ids: [...state.selectedIds], target_folder: trimmedTarget },
        { timeoutMs: 300000 },
      );
      if (!ctx.isCurrent()) return;
      const moved = Number(res?.moved_count ?? 0);
      const unmoved = selectedCount - moved;
      toast(
        unmoved > 0
          ? t('已移动 {moved} 项，{unmoved} 项未移动', { moved, unmoved })
          : t('已将 {moved} 项移至「{folder}」', { moved, folder: trimmedTarget }),
        unmoved > 0 ? 'error' : 'success',
      );
      logUiAction('edit_bundle_items_result', {
        target_folder: trimmedTarget, requested_count: selectedCount, moved_count: moved, unmoved_count: unmoved,
      });
      applySelectionChange([], { reason: 'bundle_items', log: false });
      if (!(await refreshArtistBrowseState(artist.id, { isCurrent: ctx.isCurrent, folders: true }))) return;
      await loadItems();
      refreshOpenArchiveWorkbench();
    } catch (e) {
      toast('打包失败：' + (e.message || e), 'error');
    }
  });
}

export async function repeatLastBundleSelectedItems() {
  if (state.readOnlyMode || state.selectedIds.size === 0 || !state.currentArtist) return;
  const recents = getRecentMoveFolders();
  if (recents.length > 0) {
    const folder = recents[0];
    if (!window.confirm(t('确定要将选中的 {count} 项移动到「{folder}」吗？', {
      count: state.selectedIds.size,
      folder,
    }))) {
      return;
    }
    return executeBundleSelectedItems(folder);
  }
  openItemMoveFolderDialog();
}

export async function bundleSelectedItems(directTarget) {
  if (state.readOnlyMode) return;
  if (typeof directTarget === 'string' && directTarget.trim()) {
    return executeBundleSelectedItems(directTarget.trim());
  }
  const dialog = $('#itemMoveFolderDialog');
  if (dialog && typeof dialog.showModal === 'function') {
    openItemMoveFolderDialog();
    return;
  }
  const folderName = window.prompt(t('输入目标文件夹名称（例如 2024-05 [展会]）：'));
  if (!folderName || !folderName.trim()) return;
  return executeBundleSelectedItems(folderName.trim());
}

export function isCompressibleRawSourceItem(item) {
  if (!item || item.media_type !== 'source') return false;
  const name = String(item.file_name || item.file_path || '').toLowerCase();
  return name.endsWith('.psd') || name.endsWith('.psb') || name.endsWith('.clip');
}

export async function compressSelectedSourceFiles() {
  if (state.readOnlyMode || isActionBusy('compress-cold-storage', '')) return null;
  const sourceItems = selectedEditItems(isCompressibleRawSourceItem);
  if (!sourceItems.length) return null;
  if (typeof window !== 'undefined' && typeof window.confirm === 'function') {
    const ok = window.confirm(
      t('将选中的 {count} 个源文件压缩为 .7z 并将原文件移入回收站？', { count: sourceItems.length }),
    );
    if (!ok) return null;
  }
  setActionBusy('compress-cold-storage', '', true);
  updateEditBar();
  const total = sourceItems.length;
  const allSourceIds = sourceItems.map(it => Number(it.id));
  const primaryArtistId = state.currentArtist?.id ?? sourceItems[0]?.artist_id ?? null;
  const reportCompress = (status, current, progress, detail) => reportClientTask(
    'cold-storage-compress',
    { kind: 'compress', title: t('压缩源文件'), status, current, total, progress, detail, tab: 'organize' },
  );
  let usedProgressPanel = false;

  try {
    try {
      const asyncRes = await API.postJson(
        API.coldStorageAsyncUrl(), { item_ids: allSourceIds, artist_id: primaryArtistId }, { timeoutMs: 30000 },
      );
      const isQueued = obj => Boolean(
        obj && (obj.id != null || obj.job_id != null || obj.queued === true
          || obj.status === 'queued' || obj.status === 'running'),
      );
      const asyncJob = asyncRes?.job || (isQueued(asyncRes) ? asyncRes : null);
      if (isQueued(asyncJob)) {
        const msg = t('已加入后台冷存储压缩队列（共 {count} 个源文件）', { count: total });
        reportCompress('running', 0, 0, msg);
        allSourceIds.forEach(id => state.selectedIds.delete(id));
        toast(msg, 'success');
        const jobId = asyncJob.id ?? asyncJob.job_id ?? null;
        logUiAction('cold_storage_compress_async', { count: total, job_id: jobId });
        return { ok: true, async: true, queued: true, job: asyncJob, job_id: jobId };
      }
    } catch (asyncErr) {
      if (!isEndpointUnavailableError(asyncErr)) {
        const reason = asyncErr?.message || String(asyncErr);
        toast(t('提交后台压缩失败：{reason}', { reason }), 'error');
        return { ok: false, errors: [reason] };
      }
    }

    let totalCompressed = 0;
    let totalSavedBytes = 0;
    let totalFailed = 0;
    const allResults = [];
    const allErrors = [];
    const compressedIds = new Set();
    let processed = 0;

    await loadArchiveModal();
    reportCompress('running', 0, 0, sourceItems[0]?.file_name || '');
    for (let offset = 0; offset < total; offset += COLD_STORAGE_BATCH_LIMIT) {
      const chunk = sourceItems.slice(offset, offset + COLD_STORAGE_BATCH_LIMIT);
      const chunkIds = chunk.map(it => Number(it.id));
      reportCompress('running', processed, total > 0 ? Math.round((processed / total) * 100) : 0, chunk[0]?.file_name || '');
      if (!state.scanRunning) {
        usedProgressPanel = true;
        showExtractionProgress({
          mode: 'compress',
          current: total <= COLD_STORAGE_BATCH_LIMIT ? 1 : processed,
          total,
          currentFile: chunk[0]?.file_name || '',
          indeterminate: total <= COLD_STORAGE_BATCH_LIMIT,
        });
      }
      try {
        const res = await API.postJson('/api/sources/compress-cold-storage', { item_ids: chunkIds }, { timeoutMs: 600000 });
        totalCompressed += Number(res?.compressed_count || 0);
        totalSavedBytes += Math.max(0, Number(res?.saved_bytes || 0));
        for (const row of (Array.isArray(res?.results) ? res.results : [])) {
          allResults.push(row);
          if (Number(row?.item_id)) compressedIds.add(Number(row.item_id));
        }
        const errs = Array.isArray(res?.errors) ? res.errors.filter(Boolean) : [];
        allErrors.push(...errs);
        totalFailed += Number(res?.failed_count || 0) || errs.length;
      } catch (err) {
        totalFailed += chunk.length;
        allErrors.push(err?.message || String(err));
      }
      processed += chunk.length;
      const lastFile = chunk[chunk.length - 1]?.file_name || '';
      reportCompress('running', processed, total > 0 ? Math.round((processed / total) * 100) : 100, lastFile);
      if (!state.scanRunning) {
        usedProgressPanel = true;
        showExtractionProgress({ mode: 'compress', current: processed, total, currentFile: lastFile });
      }
    }
    const ok = allErrors.length === 0 && totalFailed === 0;
    const savedMsg = t('已压缩 {count} 个源文件，节省 {size}', {
      count: totalCompressed, size: formatSize(totalSavedBytes),
    });
    const finalDetail = totalCompressed > 0 ? savedMsg : (allErrors[0] || t('源文件压缩未完成'));
    reportCompress(ok ? 'done' : 'error', processed, 100, finalDetail);
    compressedIds.forEach(id => state.selectedIds.delete(id));
    updateEditBar();
    if (totalCompressed > 0 || allResults.length > 0) await refreshCurrentViewLazy();
    if (totalCompressed > 0 && allErrors.length === 0) {
      toast(savedMsg, 'success');
    } else if (totalCompressed > 0) {
      toast(savedMsg, 'warn');
      toast(t('源文件压缩失败：{reason}', { reason: allErrors[0] }), 'error');
    } else if (allErrors.length > 0) {
      toast(t('源文件压缩失败：{reason}', { reason: allErrors[0] }), 'error');
    } else {
      toast(t('源文件压缩未完成'), 'error');
    }
    return {
      ok, compressed_count: totalCompressed, failed_count: totalFailed,
      saved_bytes: totalSavedBytes, results: allResults, errors: allErrors,
    };
  } finally {
    if (usedProgressPanel) hideExtractionProgress();
    setActionBusy('compress-cold-storage', '', false);
    updateEditBar();
  }
}

export function openPoolsForSelectedItems() {
  const selectedItemIds = Array.from(state.selectedIds || []).map(Number).filter(Number.isFinite);
  return openLazyEditFeature(
    () => import('./pools.js'),
    'openPoolsModal',
    t('虚拟画集模块暂不可用'),
    t('虚拟画集模块加载失败'),
    mod => mod.openPoolsModal({ onSelectPool: pool => selectPool(pool), selectedItemIds }),
  );
}

export function openReaderForEditContext() {
  return openLazyEditFeature(
    () => import('./reader.js'),
    'openReaderModal',
    t('阅读器模块暂不可用'),
    t('阅读器模块加载失败'),
    async mod => {
      if (state.selectedIds.size === 1) {
        ensureEditItemsIndex();
        const onlyItem = editItemsById.get(Number(state.selectedIds.values().next().value));
        if (onlyItem && (onlyItem.media_type === 'archive' || onlyItem.is_archive)) {
          return mod.openReaderModal({ itemId: onlyItem.id, title: onlyItem.file_name || '' });
        }
      }
      if (state.currentArtist && state.activeFolder) {
        return mod.openReaderModal({
          artistId: state.currentArtist.id, folder: state.activeFolder, title: state.activeFolder,
        });
      }
      toast(t('请先选择压缩包或进入文件夹后再开启沉浸阅读'), 'info');
    },
  );
}

export function validateCrossArtistMoveDraft({
  itemIds = [],
  sourceArtistId = null,
  targetArtistId = null,
  targetSubfolder = '',
} = {}) {
  const cleanIds = Array.from(new Set(
    (Array.isArray(itemIds) ? itemIds : []).map(Number).filter(n => Number.isInteger(n) && n > 0)
  ));
  if (!cleanIds.length) {
    return { valid: false, error: t('请先选择要跨画师移动的作品'), payload: null };
  }
  const targetId = Number(targetArtistId);
  if (!Number.isInteger(targetId) || targetId <= 0) {
    return { valid: false, error: t('请选择目标画师'), payload: null };
  }
  const sourceId = sourceArtistId != null && sourceArtistId !== '' ? Number(sourceArtistId) : null;
  if (Number.isInteger(sourceId) && sourceId > 0 && sourceId === targetId) {
    return { valid: false, error: t('目标画师不能与当前画师相同'), payload: null };
  }
  const subfolder = String(targetSubfolder || '').trim().replace(/^\/+|\/+$/g, '');
  if (
    subfolder
    && (subfolder.includes('\\') || subfolder.includes('\0')
      || subfolder.split('/').some(seg => seg === '..' || seg === '.'))
  ) {
    return { valid: false, error: t('目标子目录包含非法路径字符'), payload: null };
  }
  return {
    valid: true,
    error: '',
    payload: { item_ids: cleanIds, target_artist_id: targetId, target_subfolder: subfolder },
  };
}

export function invalidateCrossArtistMovePreview() {
  crossArtistMovePreviewState = null;
  const previewEl = $('#crossArtistMovePreview');
  if (previewEl) {
    previewEl.hidden = true;
    previewEl.innerHTML = '';
  }
  const confirmBtn = $('#crossArtistMoveConfirmBtn');
  if (confirmBtn) confirmBtn.disabled = true;
}

function reportCrossArtistMoveError(e, failMsgFn) {
  if (isEndpointUnavailableError(e)) {
    toast(t('当前后端暂未启用跨画师移动接口'), 'info');
  } else {
    toast(failMsgFn(e?.message || String(e)), 'error');
  }
  return null;
}

export function closeCrossArtistMoveDialog() {
  invalidateCrossArtistMovePreview();
  closeModalDialog($('#crossArtistMoveDialog'), { restoreOpener: false });
}

export function openCrossArtistMoveDialog() {
  if (state.readOnlyMode) return false;
  const itemIds = Array.from(state.selectedIds || []).map(Number).filter(n => Number.isInteger(n) && n > 0);
  if (!itemIds.length) {
    toast(t('请先选择要跨画师移动的作品'), 'error');
    return false;
  }
  const dialog = $('#crossArtistMoveDialog');
  if (!dialog) return false;
  const currentId = state.currentArtist ? Number(state.currentArtist.id) : null;
  const select = $('#crossArtistMoveTargetArtist');
  if (select) {
    const candidates = (state.artists || []).filter(a => a && Number(a.id) !== currentId);
    select.innerHTML = `<option value="">${escHtml(t('选择目标画师'))}</option>`
      + candidates.map(a => (
        `<option value="${escHtml(String(a.id))}" data-i18n-skip>`
        + `${escHtml(a.name || `#${a.id}`)} (${Number(a.item_count || 0)})</option>`
      )).join('');
    select.value = '';
  }
  const subInput = $('#crossArtistMoveSubfolder');
  if (subInput) subInput.value = '';
  const summaryEl = $('#crossArtistMoveSummary');
  if (summaryEl) summaryEl.textContent = t('将移动所选 {count} 项作品至其他画师目录', { count: itemIds.length });
  invalidateCrossArtistMovePreview();
  if (typeof dialog.showModal === 'function') openModalDialog(dialog, { opener: null });
  return true;
}

export async function previewCrossArtistMove(overrides = null) {
  if (state.readOnlyMode) return null;
  const itemIds = overrides?.itemIds ?? Array.from(state.selectedIds || []);
  const targetArtistId = overrides?.targetArtistId ?? $('#crossArtistMoveTargetArtist')?.value ?? '';
  const targetSubfolder = overrides?.targetSubfolder ?? $('#crossArtistMoveSubfolder')?.value ?? '';
  const sourceArtistId = overrides && 'sourceArtistId' in overrides
    ? overrides.sourceArtistId
    : (selectedEditArtistIds().length === 1 ? selectedEditArtistIds()[0] : null);
  const check = validateCrossArtistMoveDraft({ itemIds, sourceArtistId, targetArtistId, targetSubfolder });
  if (!check.valid) {
    toast(check.error, 'error');
    return null;
  }
  if (isActionBusy('cross-artist-move-preview')) return null;
  return runBusyAction('cross-artist-move-preview', '', async () => {
    try {
      const res = await API.postJson(API.crossArtistMovePreviewUrl(), check.payload);
      crossArtistMovePreviewState = { payload: check.payload, response: res || {} };
      const previewEl = $('#crossArtistMovePreview');
      if (previewEl) {
        const moveCount = Number(
          res?.files_to_move ?? res?.file_count ?? res?.item_count ?? check.payload.item_ids.length,
        );
        const conflictCount = Number(
          res?.conflict_count ?? res?.collision_count
          ?? (Array.isArray(res?.conflicts) ? res.conflicts.length : 0),
        );
        const targetName = res?.target_artist_name
          || (state.artists || []).find(a => Number(a.id) === check.payload.target_artist_id)?.name
          || `#${check.payload.target_artist_id}`;
        const destLine = check.payload.target_subfolder
          ? `${targetName}/${check.payload.target_subfolder}`
          : targetName;
        const summaryLine = t(
          '待移动 {count} 项，冲突 {conflicts} 项（系统将先备份并记录可撤销审计批次）',
          { count: moveCount, conflicts: conflictCount },
        );
        previewEl.hidden = false;
        previewEl.innerHTML = `<div class="cross-artist-move-preview-line">${escHtml(t('目标位置'))}: `
          + `<strong data-i18n-skip>${escHtml(destLine)}</strong></div>`
          + `<div class="cross-artist-move-preview-line">${escHtml(summaryLine)}</div>`;
      }
      const confirmBtn = $('#crossArtistMoveConfirmBtn');
      if (confirmBtn) confirmBtn.disabled = false;
      return res;
    } catch (e) {
      invalidateCrossArtistMovePreview();
      return reportCrossArtistMoveError(e, detail => t('预览跨画师移动失败：{detail}', { detail }));
    }
  });
}

export async function executeCrossArtistMove(overrides = null) {
  if (state.readOnlyMode) return null;
  const payload = overrides?.payload || crossArtistMovePreviewState?.payload || null;
  if (!payload) {
    toast(t('请先点击「预览移动」核对目标路径'), 'error');
    return null;
  }
  if (isActionBusy('cross-artist-move-execute')) return null;
  return runBusyAction('cross-artist-move-execute', '', async () => {
    try {
      const res = await API.postJson(API.crossArtistMoveExecuteUrl(), payload, { timeoutMs: 600000 });
      payload.item_ids.forEach(id => state.selectedIds.delete(id));
      closeCrossArtistMoveDialog();
      updateEditBar();
      await Promise.all([loadArtists().catch(() => {}), refreshCurrentViewLazy().catch(() => {})]);
      const movedCount = Number(res?.moved_count ?? res?.moved_files?.length ?? payload.item_ids.length);
      logUiAction('cross_artist_move_execute', {
        moved_count: movedCount, target_artist_id: payload.target_artist_id, batch_id: res?.batch_id || '',
      });
      toast(t('已跨画师移动 {count} 项作品（可在整理审计中一键撤销）', { count: movedCount }), 'success');
      return res;
    } catch (e) {
      return reportCrossArtistMoveError(e, detail => t('跨画师移动失败：{detail}', { detail }));
    }
  });
}

import { renderSidebar, renderFolderTree, renderToolbar } from './sidebar.js';
import { syncBrowseUrl, selectPool, loadArtists } from '../router.js';
