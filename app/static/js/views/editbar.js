// Selection context and the batch-edit bar: tag picking/creation, character
// suggestions, date editing, and bulk delete. The bar is shown by the edit
// mode toggle in events.js; P4 turns selection into a modeless state.

import { API, scheduleFolderRenamesRefresh } from '../api.js';
import { state, nextRequestSeq, isCurrentRequestSeq, isActionBusy, setActionBusy } from '../store.js';
import {
  $, $$, escHtml, buttonIcon, formatSize, searchableTextMatches, UI_FIELD_SEPARATOR, compareNameParts, compareCharacterNames,
} from '../utils.js';
import { toast, logUiAction, collectUiLogContext, collectSelectionLayoutLogContext } from '../logging.js';
import { t } from '../i18n.js';
import {
  isTaggableItem, captureGridScrollAnchor, restoreGridScrollAnchor, renderGrid, syncSelectedCards,
} from './grid.js';
import { loadItems, loadItemsPreservingDepth, isCurrentFolderScopeActive } from './sidebar.js';
import { deleteMediaItem, applyLocalMediaDeletion } from './lightbox.js';
import { isBatchExtractableArchiveItem, showExtractionProgress, hideExtractionProgress } from './archive_modal.js';

const CHARACTER_SUGGESTION_SELECTED_LIMIT = 3;
const CHARACTER_SUGGESTION_DELAY_MS = 120;
// A cold recognition session build (the model idle-unloads after 10 minutes)
// can take far longer than the 15s default API timeout; the server itself
// waits up to 15 minutes for the build, so aborting at 15s fails the first
// request after idle for no reason.
const CHARACTER_SUGGESTION_TIMEOUT_MS = 60000;

let editTagContextLoadToken = 0;
let editTagContextInFlight = null;
let editGlobalTagSearchToken = 0;

let editItemsIndexRef = null;
let editItemsIndexLen = -1;
let editTaggableIdSet = new Set();
let editTaggableItems = [];
let editTaggableIndexById = new Map();
let editItemsById = new Map();

function ensureEditItemsIndex() {
  const items = state.allItems || [];
  if (items === editItemsIndexRef) {
    if (items.length === editItemsIndexLen) return;
    if (items.length > editItemsIndexLen) {
      for (let i = editItemsIndexLen; i < items.length; i += 1) {
        const item = items[i];
        if (!item || item.id == null) continue;
        const id = Number(item.id);
        editItemsById.set(id, item);
        if (isTaggableItem(item)) {
          editTaggableIdSet.add(id);
          editTaggableIndexById.set(id, editTaggableItems.length);
          editTaggableItems.push(item);
        }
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
  for (let i = 0; i < items.length; i += 1) {
    const item = items[i];
    if (!item || item.id == null) continue;
    const id = Number(item.id);
    editItemsById.set(id, item);
    if (isTaggableItem(item)) {
      editTaggableIdSet.add(id);
      editTaggableIndexById.set(id, editTaggableItems.length);
      editTaggableItems.push(item);
    }
  }
}

function normalizeSelectionIds(ids) {
  ensureEditItemsIndex();
  return new Set([...ids].map(Number).filter(id => editTaggableIdSet.has(id)));
}

function selectionSetsEqual(a, b) {
  if (a.size !== b.size) return false;
  for (const id of a) {
    if (!b.has(id)) return false;
  }
  return true;
}

let lastSelectionLayoutSnapshot = null;

export function applySelectionChange(ids, options = {}) {
  // A marquee drag never scrolls the grid and selection classes never reflow
  // cards, so the per-frame anchor capture — a getBoundingClientRect walk over
  // every card above the viewport — only burns the frame budget; its restore
  // calls no-op on a null anchor. The drag-end update takes the full path.
  const nextIds = normalizeSelectionIds(ids instanceof Set ? ids : new Set(ids || []));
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
    changedIds = [];
    for (const id of prevSelectedIds) {
      if (!nextIds.has(id)) changedIds.push(id);
    }
    for (const id of nextIds) {
      if (!prevSelectedIds.has(id)) changedIds.push(id);
    }
    state.selectedIds = nextIds;
    resetCharacterTagSuggestions();
    resetEditDeleteSelectedButton();
  }
  updateEditBar();
  if (changed && changedIds) syncSelectedCards($('#grid'), null, changedIds);
  else syncSelectedCards();
  const restoreResult = restoreGridScrollAnchor(gridScrollAnchor);
  lastSelectionLayoutSnapshot = gridScrollAnchor
    ? {
      first_visible_id: restoreResult?.first_visible_id ?? (gridScrollAnchor.id != null ? Number(gridScrollAnchor.id) : null),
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
    scheduleCharacterTagSuggestions({reason: 'selection'});
  }
  return changed;
}

export function toggleSelect(id, options = {}) {
  const numId = Number(id);
  const nextIds = new Set(state.selectedIds);
  if (options.shift && state.lastSelectedItemId != null) {
    ensureEditItemsIndex();
    const prevIdx = editTaggableIndexById.has(Number(state.lastSelectedItemId))
      ? editTaggableIndexById.get(Number(state.lastSelectedItemId))
      : -1;
    const currIdx = editTaggableIndexById.has(numId)
      ? editTaggableIndexById.get(numId)
      : -1;
    if (prevIdx !== -1 && currIdx !== -1) {
      const start = Math.min(prevIdx, currIdx);
      const end = Math.max(prevIdx, currIdx);
      for (let i = start; i <= end; i += 1) {
        nextIds.add(Number(editTaggableItems[i].id));
      }
    } else if (state.selectedIds.has(id)) {
      nextIds.delete(id);
    } else {
      nextIds.add(id);
    }
  } else if (state.selectedIds.has(id)) {
    nextIds.delete(id);
  } else {
    nextIds.add(id);
  }
  if (Number.isFinite(numId)) state.lastSelectedItemId = numId;
  const changed = applySelectionChange(nextIds, {
    reason: options.reason || 'toggle',
    event: 'item_select',
    log: false,
  });
  logUiAction('item_select', collectSelectionLayoutLogContext({
    ...(lastSelectionLayoutSnapshot || {}),
    reason: options.reason || 'toggle',
    id,
    selected: state.selectedIds.has(id),
    selected_count: state.selectedIds.size,
  }));
  if (!changed && options.schedule) {
    scheduleCharacterTagSuggestions({reason: 'selection'});
  }
}

export function selectOnly(id, options = {}) {
  const numId = Number(id);
  applySelectionChange([id], {
    reason: options.reason || 'click',
    event: 'item_select',
    log: false,
  });
  if (Number.isFinite(numId)) state.lastSelectedItemId = numId;
  logUiAction('item_select', collectSelectionLayoutLogContext({
    ...(lastSelectionLayoutSnapshot || {}),
    reason: options.reason || 'click',
    id,
    selected: state.selectedIds.has(id),
    selected_count: state.selectedIds.size,
  }));
}

function selectedMediaItemsForDelete() {
  if (!state.selectedIds || state.selectedIds.size === 0) return [];
  const ids = new Set([...state.selectedIds].map(Number));
  return (state.allItems || []).filter(item => ids.has(Number(item.id)) && item.file_path);
}

function resetEditDeleteSelectedButton(btn = $('#editDeleteSelectedBtn')) {
  if (!btn) return;
  // 批量删除期间任何选择变化都会走到这里；把按钮恢复成可点的「删除所选」
  // 只会让下一次点击被 isActionBusy 静默吞掉。忙碌中保持忙碌，由 finally
  // 在 setActionBusy(..., false) 之后复位。
  if (isActionBusy('edit-delete-selected')) return;
  btn.disabled = Boolean(state.readOnlyMode);
  btn.classList.remove('deleting');
  btn.textContent = '删除所选';
  btn.title = '';
}

export async function deleteSelectedMediaItems() {
  if (state.readOnlyMode) return;
  const btn = $('#editDeleteSelectedBtn');
  if (isActionBusy('edit-delete-selected')) return;
  const ids = [...state.selectedIds];
  const items = selectedMediaItemsForDelete();
  if (items.length === 0) {
    toast('请先选择要删除的媒体作品', 'error');
    return;
  }
  if (!window.confirm(t('确定要将选中的 {count} 项移入回收站吗？', {count: items.length}))) return;

  setActionBusy('edit-delete-selected', '', true);
  if (btn) {
    btn.disabled = true;
    btn.classList.add('deleting');
    btn.textContent = items.length > 1
      ? t('删除中 ({done}/{total})', {done: 0, total: items.length})
      : '删除中';
  }
  const deletedItemIds = [];
  const failedItemIds = [];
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
      if (ok) {
        deletedItemIds.push(itemId);
      } else {
        failedItemIds.push(itemId);
      }
    } else {
      for (let offset = 0; offset < items.length; offset += DELETE_BATCH_LIMIT) {
        const chunk = items.slice(offset, offset + DELETE_BATCH_LIMIT);
        const chunkIds = chunk.map(item => Number(item.id));
        try {
          const res = await API.postJson('/api/file/delete-batch', {item_ids: chunkIds}, {timeoutMs: 120000});
          const failedSet = new Set(
            Array.isArray(res?.failed)
              ? res.failed.map(entry => Number(entry?.item_id)).filter(Number.isFinite)
              : []
          );
          const deletedSet = Array.isArray(res?.deleted_item_ids)
            ? new Set(res.deleted_item_ids.map(Number).filter(Number.isFinite))
            : null;
          for (const itemId of chunkIds) {
            const ok = deletedSet ? deletedSet.has(itemId) : !failedSet.has(itemId);
            if (ok) {
              applyLocalMediaDeletion(itemId);
              deletedItemIds.push(itemId);
            } else {
              failedItemIds.push(itemId);
            }
          }
        } catch (_) {
          chunkIds.forEach(itemId => failedItemIds.push(itemId));
        }
        if (btn) {
          btn.textContent = t('删除中 ({done}/{total})', {
            done: deletedItemIds.length + failedItemIds.length,
            total: items.length,
          });
        }
      }
    }
    if (deletedItemIds.length) {
      renderSidebar();
      renderToolbar();
      renderGrid();
      const aid = state.currentArtist?.id;
      if (aid) {
        Promise.all([
          API.get(`/api/artists/${aid}/stats`),
          API.get(`/api/folders?artist_id=${aid}`),
        ]).then(([stats, folders]) => {
          if (state.currentArtist && Number(state.currentArtist.id) === Number(aid)) {
            if (stats) state.stats = stats;
            if (folders) state.folders = folders;
            renderSidebar();
            renderToolbar();
            renderFolderTree();
          }
        }).catch(() => {});
      }
    }
    applySelectionChange([], {reason: 'delete_selected', log: false});
    logUiAction('edit_delete_selected_result', {
      item_ids: ids,
      deleted_item_ids: deletedItemIds,
      failed_item_ids: failedItemIds,
      deleted_count: deletedItemIds.length,
      failed_count: failedItemIds.length,
    });
    if (failedItemIds.length) {
      toast(t('已移入回收站 {deleted} 项，{failed} 项处理失败', {deleted: deletedItemIds.length, failed: failedItemIds.length}), 'error');
    } else {
      toast(t('已成功将 {count} 项移入回收站', {count: deletedItemIds.length}), 'success');
    }
  } finally {
    setActionBusy('edit-delete-selected', '', false);
    resetEditDeleteSelectedButton(btn);
  }
}

// Edit mode (§4.1) is the explicit counterpart of the implicit selection
// state: the toggle keeps the check marks on screen, turns a plain card
// click into a selection toggle, and holds the edit bar up while nothing
// is selected yet.
export function setEditMode(on) {
  const next = Boolean(on);
  if (state.editMode === next) {
    if (!next && state.selectedIds.size > 0) {
      applySelectionChange([], {reason: 'exit_edit_mode'});
      syncEditModeButton();
      updateEditBar();
    }
    return;
  }
  state.editMode = next;
  document.body.classList.toggle('edit-mode', next);
  // Leaving the mode ends the session, so browsing starts clean again.
  // The edit bar's own 取消 clears the selection without leaving the mode.
  if (!next) applySelectionChange([], {reason: 'exit_edit_mode'});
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

function syncEditBarReadOnlyState() {
  const readOnly = Boolean(state.readOnlyMode);
  const writeSelectors = [
    '#editApplyBtn',
    '#editDeleteRoleBtn',
    '#editArchiveFolderBtn',
    '#editExtractArchivesBtn',
    '#editBundleItemsBtn',
    '#editTagSearch',
    '#editDatePrecision',
    '#editDateMonth',
    '#editDateDay',
  ];
  for (const selector of writeSelectors) {
    const el = $(selector);
    if (el) el.disabled = readOnly;
  }
  const compressSourcesBtn = $('#editCompressSourcesBtn');
  if (compressSourcesBtn) {
    compressSourcesBtn.disabled = readOnly || isActionBusy('compress-cold-storage', '');
  }
  const deleteSelectedBtn = $('#editDeleteSelectedBtn');
  if (deleteSelectedBtn) {
    deleteSelectedBtn.disabled = readOnly || isActionBusy('edit-delete-selected');
  }
}

export function updateEditBar() {
  syncEditModeButton();
  // Several browse paths clear state.selectedIds directly (search, filters,
  // folder switch) without applySelectionChange; reset suggestion state here
  // so a stale in-flight recognition cannot re-render over an empty selection.
  if (state.selectedIds.size === 0
      && (state.characterSuggestionLoading || (state.characterTagSuggestions || []).length)) {
    resetCharacterTagSuggestions();
  }
  const bar = $('#editBar');
  if (!bar) return;
  // Selection context (§4.1) is a state, not a mode: the bar floats in when
  // anything is selected, and stays available with zero selection only while a
  // folder scope is active so folder batch-tagging (classifyFolder) survives.
  const selectionActive = state.selectedIds.size > 0;
  const folderScopeActive = isCurrentFolderScopeActive();
  const editBarActive = state.editMode || selectionActive || folderScopeActive;
  document.body.classList.toggle('edit-bar-active', editBarActive);
  if (editBarActive) {
    bar.classList.add('visible');
    bar.classList.toggle('is-empty-selection', !selectionActive);
    bar.classList.toggle('has-folder-scope', folderScopeActive);
    if (selectionActive) {
      $('#selectedCount').textContent = t('已选 {count} 项', {count: state.selectedIds.size});
    } else if (folderScopeActive) {
      $('#selectedCount').textContent = t('当前文件夹：{name}', {name: state.activeFolder});
    } else {
      // Edit mode holds the bar up with nothing selected yet.
      $('#selectedCount').textContent = t('已选 {count} 项', {count: 0});
    }
    const selectAllBtn = $('#editSelectAllBtn');
    if (selectAllBtn) {
      ensureEditItemsIndex();
      const taggableCount = editTaggableIdSet.size;
      const isAllSelected = taggableCount > 0 && state.selectedIds.size >= taggableCount;
      selectAllBtn.textContent = isAllSelected ? '取消全选' : '全选';
    }
    const archiveBtn = $('#editArchiveFolderBtn');
    if (archiveBtn) {
      archiveBtn.hidden = !folderScopeActive;
    }
    const bundleBtn = $('#editBundleItemsBtn');
    if (bundleBtn) {
      bundleBtn.hidden = !selectionActive;
    }
    const extractArchivesBtn = $('#editExtractArchivesBtn');
    if (extractArchivesBtn) {
      let selectedArchiveCount = 0;
      if (selectionActive) {
        ensureEditItemsIndex();
        state.selectedIds.forEach(id => {
          const item = editItemsById.get(Number(id));
          if (item && isBatchExtractableArchiveItem(item)) selectedArchiveCount += 1;
        });
      }
      if (selectedArchiveCount > 0) {
        extractArchivesBtn.hidden = false;
        extractArchivesBtn.textContent = t('解压所选 ({count})', {count: selectedArchiveCount});
      } else {
        extractArchivesBtn.hidden = true;
      }
    }
    const compressSourcesBtn = $('#editCompressSourcesBtn');
    if (compressSourcesBtn) {
      let selectedSourceCount = 0;
      if (selectionActive) {
        ensureEditItemsIndex();
        state.selectedIds.forEach(id => {
          const item = editItemsById.get(Number(id));
          if (item && isCompressibleRawSourceItem(item)) selectedSourceCount += 1;
        });
      }
      if (selectedSourceCount > 0) {
        compressSourcesBtn.hidden = false;
        compressSourcesBtn.disabled = Boolean(state.readOnlyMode) || isActionBusy('compress-cold-storage', '');
        compressSourcesBtn.textContent = t('压缩源文件 ({count})', {count: selectedSourceCount});
      } else {
        compressSourcesBtn.hidden = true;
      }
    }
  } else {
    bar.classList.remove('visible');
    bar.classList.remove('is-empty-selection');
    bar.classList.remove('has-folder-scope');
    const archiveBtn = $('#editArchiveFolderBtn');
    if (archiveBtn) archiveBtn.hidden = true;
    const bundleBtn = $('#editBundleItemsBtn');
    if (bundleBtn) bundleBtn.hidden = true;
    const extractArchivesBtn = $('#editExtractArchivesBtn');
    if (extractArchivesBtn) extractArchivesBtn.hidden = true;
    const compressSourcesBtn = $('#editCompressSourcesBtn');
    if (compressSourcesBtn) compressSourcesBtn.hidden = true;
  }
  if (!selectionActive) resetEditDeleteSelectedButton();
  syncEditBarReadOnlyState();
  renderCharacterTagSuggestions();
  renderEditDateControl();
  ensureEditTagContext();
}

function selectedEditDateItems() {
  ensureEditItemsIndex();
  const out = [];
  state.selectedIds.forEach(id => {
    const item = editItemsById.get(Number(id));
    if (item) out.push(item);
  });
  return out;
}

function effectiveRawDateOf(item) {
  const manual = String(item.manual_date || '').trim();
  if (manual) return manual;
  const detected = String(item.detected_date || '').trim();
  if (detected) return detected;
  return String(item.date || '').trim();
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
  const items = selectedEditDateItems();
  const disabled = items.length === 0 || Boolean(state.readOnlyMode);
  if (applyBtn) applyBtn.disabled = disabled;
  if (resetBtn) resetBtn.disabled = disabled;
  if (items.length === 0) {
    if (summary) summary.textContent = '';
    return;
  }
  const first = effectiveRawDateOf(items[0]);
  const shared = Boolean(first) && items.every(item => effectiveRawDateOf(item) === first);
  const precision = $('#editDatePrecision');
  if (shared) {
    const isDay = /^\d{4}-\d{2}-\d{2}$/.test(first);
    if (precision) precision.value = isDay ? 'day' : 'month';
    if (monthInput) monthInput.value = first.slice(0, 7);
    if (dayInput) dayInput.value = first;
    if (summary) summary.textContent = '';
    syncEditDatePrecisionInputs();
  } else {
    if (monthInput) monthInput.value = '';
    if (dayInput) dayInput.value = '';
    if (summary) summary.textContent = items.length > 1 ? '' : t('未识别日期');
  }
}

export function editDateEnteredValue() {
  const precision = $('#editDatePrecision');
  const monthInput = $('#editDateMonth');
  const dayInput = $('#editDateDay');
  if (!precision) return '';
  if (precision.value === 'day') return String(dayInput.value || '').trim();
  return String(monthInput.value || '').trim();
}

export async function applyItemDateBatch(manualDate) {
  if (state.readOnlyMode) return;
  if (isActionBusy('edit-date-batch')) return;
  const ids = [...state.selectedIds].map(Number).filter(id => id > 0);
  if (ids.length === 0) {
    toast('请选择要操作的作品', 'error');
    return;
  }
  const artistId = currentEditArtistId();
  if (!artistId) {
    toast('无法确定当前画师', 'error');
    return;
  }
  const refreshArtistId = state.currentArtist ? Number(state.currentArtist.id) : null;
  const artistLoadSeq = Number(state.artistLoadSeq || 0);
  const isSameBrowseContext = () =>
    state.mode !== 'moves'
    && isCurrentRequestSeq('artistLoadSeq', artistLoadSeq)
    && (state.currentArtist ? Number(state.currentArtist.id) : null) === refreshArtistId;
  setActionBusy('edit-date-batch', '', true);
  const gridScrollAnchor = captureGridScrollAnchor();
  try {
    const result = await API.putJson('/api/items/date', {
      artist_id: artistId,
      item_ids: ids,
      manual_date: manualDate,
    });
    logUiAction('edit_date_apply', {
      mode: manualDate ? 'set' : 'reset',
      requested_count: ids.length,
      item_ids: ids,
      updated: result?.updated || 0,
      manual_date: manualDate || null,
      plans_invalidated: result?.plans_invalidated || 0,
    });
    toast(manualDate ? t('已设置日期 {manualDate}（{updated} 项）', {manualDate, updated: result.updated}) : t('已恢复检测日期（{updated} 项）', {updated: result.updated}), 'success');
    scheduleFolderRenamesRefresh(artistId);
    if (!isSameBrowseContext()) return result;
    renderEditDateControl();
    if (refreshArtistId != null && Number(refreshArtistId) === Number(artistId)) {
      API.get(`/api/artists/${artistId}/stats`).then(stats => {
        if (isSameBrowseContext() && stats) {
          state.stats = stats;
          renderSidebar();
          renderToolbar();
        }
      }).catch(() => {});
    }
    await loadItemsPreservingDepth();
    if (!isSameBrowseContext()) return result;
    restoreGridScrollAnchor(gridScrollAnchor);
    const workbench = $('#archiveWorkbenchPanel');
    if (workbench && workbench.open) {
      loadArchiveWorkbench({keepPreview: false, autoPreview: false}).catch(() => {});
    }
    return result;
  } catch (e) {
    const message = e.message || String(e);
    logUiAction('edit_date_apply', {
      mode: manualDate ? 'set' : 'reset',
      requested_count: ids.length,
      item_ids: ids,
      error: message,
    });
    toast('设置日期失败：' + message, 'error');
    return {failed: true, error: message};
  } finally {
    setActionBusy('edit-date-batch', '', false);
  }
}

// Lazy import through the maintenance facade: applyItemDateBatch only refreshes
// an open workbench after a successful date write, and the facade keeps the
// organize module out of the browse bundle until then.
import { loadArchiveWorkbench } from './maintenance/lazy.js';

function tagMatchesEditQuery(tag, query) {
  const needle = (query || '').trim();
  if (!needle) return true;
  if (tag.global) return true;
  return searchableTextMatches(query, tag.name, tag.search_text);
}

// 角色名是大小写敏感的身份（`tags.name` 全程按 BINARY 比较）：`Swim` 与
// `swim` 是两个名字，所以名称键只做 trim，不做小写化。
function tagNameKey(name) {
  return (name || '').trim();
}

function numericTagId(value) {
  if (value == null || value === '') return null;
  const number = Number(value);
  return Number.isFinite(number) ? number : null;
}

function tagRecordsForTag(tag) {
  const sourceRecords = tag && Array.isArray(tag.tag_records) && tag.tag_records.length ? tag.tag_records : [tag];
  const records = [];
  sourceRecords.forEach(record => {
    const tagId = numericTagId(record?.tag_id ?? record?.id);
    const artistId = numericTagId(record?.artist_id);
    const name = (record?.name || tag?.name || '').trim();
    if (tagId == null || artistId == null || !name) return;
    records.push({tag_id: tagId, artist_id: artistId, name});
  });
  return records;
}

function mergeTagRecords(existingRecords, nextRecords) {
  const byKey = new Map();
  [...(existingRecords || []), ...(nextRecords || [])].forEach(record => {
    const tagId = numericTagId(record?.tag_id);
    const artistId = numericTagId(record?.artist_id);
    const name = (record?.name || '').trim();
    if (tagId == null || artistId == null || !name) return;
    byKey.set(`${artistId}:${tagId}`, {tag_id: tagId, artist_id: artistId, name});
  });
  return [...byKey.values()];
}

export function selectedEditArtistIds() {
  ensureEditItemsIndex();
  const artistIds = new Set();
  state.selectedIds.forEach(id => {
    const item = editItemsById.get(Number(id));
    if (item && isTaggableItem(item)) {
      artistIds.add(Number(item.artist_id));
    }
  });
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

export function mergeTagsByName(tagGroups) {
  const byName = new Map();
  tagGroups.flat().forEach(tag => {
    const key = tagNameKey(tag.name);
    if (!key) return;
    const countKey = tag.id != null ? `tag:${tag.id}` : `name:${key}`;
    const countedTagIds = tag.countedTagIds instanceof Set ? tag.countedTagIds : new Set([countKey]);
    const tagRecords = tagRecordsForTag(tag);
    const artistIds = Array.isArray(tag.artist_ids)
      ? tag.artist_ids
      : [tag.artist_id, ...tagRecords.map(record => record.artist_id)];
    const existing = byName.get(key);
    if (existing) {
      if (!existing.countedTagIds.has(countKey)) {
        const alreadyCounted = [...countedTagIds].some(id => existing.countedTagIds.has(id));
        if (!alreadyCounted) existing.item_count += tag.item_count || 0;
        existing.countedTagIds.add(countKey);
        countedTagIds.forEach(id => existing.countedTagIds.add(id));
      }
      artistIds.filter(id => id != null).forEach(id => {
        const artistId = Number(id);
        if (!existing.artist_ids.includes(artistId)) existing.artist_ids.push(artistId);
      });
      existing.tag_records = mergeTagRecords(existing.tag_records, tagRecords);
      existing.global = Boolean(existing.global || tag.global);
    } else {
      byName.set(key, {
        ...tag,
        name: tag.name,
        item_count: tag.item_count || 0,
        artist_ids: artistIds.filter(id => id != null).map(id => Number(id)),
        countedTagIds: new Set(countedTagIds),
        tag_records: tagRecords,
      });
    }
  });
  return [...byName.values()].sort((a, b) => compareNameParts(a.name || '', b.name || ''));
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
    t1 === cachedEditTagsRef &&
    t2 === cachedEditGlobalTagsRef &&
    t3 === cachedEditCharTagsRef
  ) {
    return cachedEditAvailableTags;
  }
  cachedEditTagsRef = t1;
  cachedEditGlobalTagsRef = t2;
  cachedEditCharTagsRef = t3;
  cachedEditAvailableTags = mergeTagsByName([t1, t2, t3]);
  return cachedEditAvailableTags;
}

const DEFAULT_GLOBAL_EDIT_TAG_CACHE_TTL_MS = 30000;
let defaultGlobalEditTagCache = null;
let editGlobalTagSearchAbortController = null;

export function invalidateDefaultGlobalEditTagCache() {
  defaultGlobalEditTagCache = null;
}

function readDefaultGlobalEditTagCache(query) {
  if (query !== '' || !defaultGlobalEditTagCache) return null;
  if ((Date.now() - defaultGlobalEditTagCache.fetchedAt) >= DEFAULT_GLOBAL_EDIT_TAG_CACHE_TTL_MS) {
    defaultGlobalEditTagCache = null;
    return null;
  }
  return defaultGlobalEditTagCache;
}

function writeDefaultGlobalEditTagCache(query, globalTags, characters) {
  if (query !== '') return;
  defaultGlobalEditTagCache = {
    fetchedAt: Date.now(),
    globalTags: globalTags.slice(),
    characters: characters.slice(),
  };
}

async function loadGlobalEditTagResults(query = '') {
  const clean = (query || '').trim();
  const token = ++editGlobalTagSearchToken;
  if (editGlobalTagSearchAbortController) {
    editGlobalTagSearchAbortController.abort();
  }
  const cached = readDefaultGlobalEditTagCache(clean);
  if (cached) {
    editGlobalTagSearchAbortController = null;
    state.editGlobalTagSearchLoading = false;
    state.editGlobalTagResults = cached.globalTags.slice();
    state.editCharacterResults = cached.characters.slice();
    renderEditTagPicker();
    return;
  }
  editGlobalTagSearchAbortController = typeof AbortController === 'function' ? new AbortController() : null;
  const signal = editGlobalTagSearchAbortController ? editGlobalTagSearchAbortController.signal : undefined;
  const fetchOpts = signal ? {signal} : undefined;

  state.editGlobalTagSearchLoading = true;
  logUiAction('edit_tag_search', {
    search: clean,
    scope: state.searchScope,
    selected_count: state.selectedIds.size,
    artist_ids: selectedEditArtistIds(),
  });
  renderEditTagPicker();
  try {
    const params = new URLSearchParams({limit: 100});
    if (clean) params.set('search', clean);
    // The character library is a second source of role names: a character
    // created there must be pickable here even before any tag carries its
    // name. Entries merge by name with tags inside editAvailableTags().
    const charParams = clean ? `?search=${encodeURIComponent(clean)}` : '';
    const [tagData, charData] = await Promise.all([
      API.get('/api/tags/search?' + params.toString(), fetchOpts),
      API.get('/api/characters' + charParams, fetchOpts).catch(() => ({characters: []})),
    ]);
    if (token !== editGlobalTagSearchToken) return;
    state.editGlobalTagResults = (tagData.tags || []).map(tag => ({...tag, global: true}));
    state.editCharacterResults = (charData.characters || []).map(row => ({
      id: `name:${tagNameKey(row.name)}`,
      name: row.name,
      item_count: 0,
      virtual: true,
      character_library: true,
    }));
    writeDefaultGlobalEditTagCache(clean, state.editGlobalTagResults, state.editCharacterResults);
  } catch (e) {
    if (token === editGlobalTagSearchToken) {
      state.editGlobalTagResults = [];
      state.editCharacterResults = [];
    }
  } finally {
    if (token === editGlobalTagSearchToken) {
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
  return Boolean((mediaType === 'image' || mediaType === 'video') && !item.missing && !item.is_archive && item.file_path);
}

function characterSuggestionItemKey(item) {
  const version = [item.file_size || 0, Math.round(Number(item.file_mtime || item.mtime || 0))].join(':');
  return `${item.id}:${version}`;
}

function characterSuggestionCandidateSelection() {
  const loadedItems = state.allItems || [];
  const selectedCandidates = loadedItems
    .filter(item => state.selectedIds.has(item.id))
    .filter(isCharacterSuggestionCandidate);
  return {
    items: selectedCandidates.slice(0, CHARACTER_SUGGESTION_SELECTED_LIMIT),
    total: selectedCandidates.length,
    limit: CHARACTER_SUGGESTION_SELECTED_LIMIT,
  };
}

function characterSuggestionPageKey() {
  const selection = characterSuggestionCandidateSelection();
  return [
    selection.total,
    selection.limit,
    ...selection.items.map(characterSuggestionItemKey),
  ].join('|');
}

export function resetCharacterTagSuggestions({clearCache = false} = {}) {
  if (state.characterSuggestionScheduleFrame != null) {
    cancelAnimationFrame(state.characterSuggestionScheduleFrame);
    state.characterSuggestionScheduleFrame = null;
  }
  if (state.characterSuggestionScheduleTimer != null) {
    clearTimeout(state.characterSuggestionScheduleTimer);
    state.characterSuggestionScheduleTimer = null;
  }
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

function characterSuggestionSampleText() {
  const total = Number(state.characterSuggestionSampleTotal || 0);
  const limit = Number(state.characterSuggestionSampleLimit || 0);
  if (total > limit && limit > 0) return t('已抽样 {limit}/{total} 张', {limit, total});
  return '';
}

function characterSuggestionStatusText() {
  const sampleText = characterSuggestionSampleText();
  if (state.selectedIds.size === 0) return t('未识别');
  if (state.characterSuggestionLoading) return sampleText ? `${t('正在识别')}${UI_FIELD_SEPARATOR}${sampleText}` : t('正在识别');
  if (state.characterSuggestionStatus === 'unavailable') return t('角色识别不可用');
  if (state.characterSuggestionStatus === 'empty') return t('无可识别媒体');
  if (state.characterSuggestionStatus === 'none') return sampleText ? `${t('暂无建议')}${UI_FIELD_SEPARATOR}${sampleText}` : t('暂无建议');
  if (state.characterSuggestionMessage) return t(state.characterSuggestionMessage);
  if (state.characterTagSuggestions.length) {
    const base = t('建议 {count} 个', {count: state.characterTagSuggestions.length});
    return sampleText ? `${base}${UI_FIELD_SEPARATOR}${sampleText}` : base;
  }
  return t('未识别');
}

function characterSuggestionsShouldShow() {
  if (state.selectedIds.size === 0) return false;
  if (state.characterSuggestionLoading) return true;
  return (state.characterTagSuggestions || []).length > 0;
}

export function renderCharacterTagSuggestions() {
  const panel = $('#characterSuggestions');
  if (!panel) return;
  const status = $('#characterSuggestionsStatus');
  const list = $('#characterSuggestionsList');
  const suggestions = state.characterTagSuggestions || [];
  const show = characterSuggestionsShouldShow();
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
    const meta = suggestion.count > 1 ? t('{count} 张', {count: suggestion.count}) : `${Math.round((suggestion.confidence || 0) * 100)}%`;
    return `
      <button class="btn character-suggestion-chip${weak}${selected ? ' selected' : ''}" type="button" data-character-suggestion-tag="${escHtml(name)}" aria-pressed="${selected ? 'true' : 'false'}">
        <span data-i18n-skip>${escHtml(name)}</span>
        <em>${escHtml(meta)}</em>
      </button>
    `;
  }).join('');
  const acceptAllBtn = suggestions.length > 1
    ? `<button class="btn btn-ghost character-suggestion-accept-all" type="button" data-character-suggestion-accept-all>全部采纳</button>`
    : '';
  list.innerHTML = acceptAllBtn + chipsHtml;
}

export function selectAllCharacterSuggestions() {
  const suggestions = state.characterTagSuggestions || [];
  suggestions.forEach(suggestion => {
    if (suggestion.name) selectCharacterSuggestionTag(suggestion.name);
  });
}

export function selectCharacterSuggestionTag(tagName) {
  const selected = addVirtualEditTag(tagName);
  if (!selected) return;
  state.characterSuggestionSelectedNames.add(tagNameKey(tagName));
  logUiAction('edit_tag_suggestion_select', collectSelectionLayoutLogContext({
    name: tagName,
    selected_count: state.selectedIds.size,
    artist_ids: selectedEditArtistIds(),
  }));
  renderCharacterTagSuggestions();
}

function characterSuggestionName(result) {
  const direct = result?.character?.name || result?.character_name || '';
  if (direct) return direct;
  const first = Array.isArray(result?.predictions) ? result.predictions[0] : null;
  return first?.character_name || first?.name || '';
}

function characterSuggestionConfidence(result) {
  const prediction = Array.isArray(result?.predictions) ? result.predictions[0] : null;
  const value = result?.confidence ?? result?.score ?? prediction?.score ?? 0;
  const number = Number(value);
  return Number.isFinite(number) ? number : 0;
}

function aggregateCharacterTagSuggestions(results) {
  const byName = new Map();
  // A name already carried by every sampled item is not a suggestion: showing
  // it again reads as "the add did not take effect" after a re-render.
  const coveredKeys = selectedItemExistingEditTagKeys();
  const coveredItemCount = new Map();
  (state.allItems || []).forEach(item => {
    if (!state.selectedIds.has(item.id)) return;
    (item.tags || []).forEach(tag => {
      const key = tagNameKey(tag.name || tag.tag_name || '');
      if (key) coveredItemCount.set(key, (coveredItemCount.get(key) || 0) + 1);
    });
  });
  const selectedTotal = state.selectedIds.size;
  const fullyCovered = key => selectedTotal > 0 && (coveredItemCount.get(key) || 0) >= selectedTotal;
  results.forEach(result => {
    const status = result?.status || '';
    if (status !== 'accepted' && status !== 'needs_review') return;
    const name = characterSuggestionName(result).trim();
    const key = tagNameKey(name);
    if (!key) return;
    if (coveredKeys.has(key) && fullyCovered(key)) return;
    const confidence = characterSuggestionConfidence(result);
    const itemId = Number(result?.item_id);
    const existing = byName.get(key);
    if (existing) {
      existing.count += 1;
      existing.confidence = Math.max(existing.confidence, confidence);
      if (Number.isFinite(itemId) && !existing.item_ids.includes(itemId)) existing.item_ids.push(itemId);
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
  return [...byName.values()].sort((a, b) => {
    if (a.status !== b.status) return a.status === 'accepted' ? -1 : 1;
    if (b.count !== a.count) return b.count - a.count;
    if (b.confidence !== a.confidence) return b.confidence - a.confidence;
    return compareCharacterNames(a.name || '', b.name || '');
  });
}

function characterSuggestionRuntimeSummary(results) {
  const runtime = (results || []).find(result => result && result.runtime)?.runtime || {};
  return {
    provider: runtime.provider || '',
    requested_provider: runtime.requested_provider || '',
    active_device: runtime.active_device || '',
    fallback_reason: runtime.fallback_reason || '',
    indexed_references: runtime.indexed_references || 0,
    duration_ms: runtime.duration_ms || 0,
  };
}

function characterSuggestionErrorSummary(error) {
  const detail = error && error.detail && typeof error.detail === 'object' ? error.detail : {};
  return {
    provider: detail.provider || '',
    requested_provider: detail.requested_provider || '',
    active_device: detail.active_device || '',
    fallback_reason: detail.fallback_reason || '',
    available_providers: detail.available_providers || [],
    render_device: detail.render_device || '',
    model_variant: detail.model_variant || '',
    reason: detail.reason || '',
    message: detail.message || '',
    indexed_references: detail.indexed_references || 0,
  };
}

function isCurrentCharacterSuggestionRequest(seq, pageKey) {
  return isCurrentRequestSeq('characterSuggestionSeq', seq)
    && state.characterSuggestionPageKey === pageKey
    && characterSuggestionPageKey() === pageKey;
}

// Bound the per-session suggestion cache: long edit sessions otherwise retain
// every resolved recognition result (predictions included) forever.
const CHARACTER_SUGGESTION_CACHE_MAX = 200;

function trimCharacterSuggestionCache() {
  while (state.characterSuggestionCache.size > CHARACTER_SUGGESTION_CACHE_MAX) {
    const oldestKey = state.characterSuggestionCache.keys().next().value;
    if (oldestKey === undefined) break;
    state.characterSuggestionCache.delete(oldestKey);
  }
}

async function recognizeCharacterSuggestionItem(item) {
  const key = characterSuggestionItemKey(item);
  if (state.characterSuggestionCache.has(key)) {
    return state.characterSuggestionCache.get(key);
  }
  const pending = API.postJson(`/api/items/${item.id}/character-recognition?top_k=3`, {}, {timeoutMs: CHARACTER_SUGGESTION_TIMEOUT_MS});
  state.characterSuggestionCache.set(key, pending);
  trimCharacterSuggestionCache();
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
  logUiAction('edit_character_suggestions_start', {
    candidate_count: candidates.length,
    sample_total: selection.total,
    sample_limit: selection.limit,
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
    for (let i = 0; i < settled.length; i += 1) {
      const entry = settled[i];
      const item = candidates[i];
      if (entry.status === 'fulfilled') {
        const result = entry.value || {};
        results.push({...result, item_id: result.item_id || item.id});
        if (result.reason === 'no_references' || result.reason === 'disabled') {
          state.characterSuggestionCache.delete(characterSuggestionItemKey(item));
        }
      } else {
        failedCount += 1;
        const e = entry.reason;
        logUiAction('edit_character_suggestions_failed', {
          candidate_count: candidates.length,
          sample_total: selection.total,
          sample_limit: selection.limit,
          success_count: results.length,
          failed_count: failedCount,
          suggestion_count: 0,
          item_id: item.id,
          file_name: item.file_name || '',
          artist_id: item.artist_id || null,
          error: e?.message || String(e),
          ...(results.length ? characterSuggestionRuntimeSummary(results) : characterSuggestionErrorSummary(e)),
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
      candidate_count: candidates.length,
      sample_total: selection.total,
      sample_limit: selection.limit,
      success_count: results.length,
      failed_count: failedCount,
      suggestion_count: state.characterTagSuggestions.length,
      ...characterSuggestionRuntimeSummary(results),
    });
  } finally {
    if (isCurrentCharacterSuggestionRequest(seq, pageKey)) {
      state.characterSuggestionLoading = false;
      renderCharacterTagSuggestions();
    }
  }
}

function ensureCharacterTagSuggestions(options = {}) {
  if (state.selectedIds.size === 0) return;
  const pageKey = characterSuggestionPageKey();
  // 'unavailable' is retryable: a transient recognition failure must not
  // block the same selection forever. Scheduling only fires on selection
  // changes, so retries stay bounded to real user actions.
  const settled = state.characterSuggestionStatus !== 'idle' && state.characterSuggestionStatus !== 'unavailable';
  if (pageKey === state.characterSuggestionPageKey && (state.characterSuggestionLoading || settled)) {
    renderCharacterTagSuggestions();
    return;
  }
  loadCharacterTagSuggestions();
}

export function scheduleCharacterTagSuggestions(options = {}) {
  if (state.selectedIds.size === 0) return;
  const pageKey = characterSuggestionPageKey();
  const scheduleSeq = nextRequestSeq('characterSuggestionScheduleSeq');
  if (state.characterSuggestionScheduleFrame != null) {
    cancelAnimationFrame(state.characterSuggestionScheduleFrame);
    state.characterSuggestionScheduleFrame = null;
  }
  if (state.characterSuggestionScheduleTimer != null) {
    clearTimeout(state.characterSuggestionScheduleTimer);
    state.characterSuggestionScheduleTimer = null;
  }
  state.characterSuggestionScheduleFrame = requestAnimationFrame(() => {
    state.characterSuggestionScheduleFrame = null;
    state.characterSuggestionScheduleTimer = setTimeout(() => {
      state.characterSuggestionScheduleTimer = null;
      if (!isCurrentRequestSeq('characterSuggestionScheduleSeq', scheduleSeq)) return;
      if (state.selectedIds.size === 0) return;
      if (pageKey !== characterSuggestionPageKey()) return;
      ensureCharacterTagSuggestions();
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
    // A zero-tag artist caches an empty list too: without this early return
    // every updateEditBar (each pointermove during drag-select) would re-hit
    // /api/tags.
    // Returning to this cached context also supersedes a pending load for a
    // different artist; otherwise that response replaces the cached tags.
    editTagContextLoadToken++;
    editTagContextInFlight = null;
    state.editTagContextLoading = false;
    pruneSelectedEditTags();
    renderEditTagPicker();
    return;
  }

  // Reuse one in-flight load per context key instead of firing duplicate
  // concurrent requests.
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
  editTagContextInFlight = {contextKey, token, promise};
  await promise;
}

function pruneSelectedEditTags() {
  // Name-keyed rows (character-library entries, unsaved names) carry string
  // ids whose Number() is NaN; only numeric ids belong in the id set, and a
  // NaN kept here cross-matches every virtual row via Set.has(NaN).
  const existing = new Set(
    editAvailableTags().map(tag => numericTagId(tag.id)).filter(id => id != null)
  );
  state.selectedEditTagIds = new Set(
    [...state.selectedEditTagIds]
      .map(numericTagId)
      .filter(id => id != null && existing.has(id))
  );
  state.selectedEditTagNames = new Set(
    [...state.selectedEditTagNames].filter(name => tagNameKey(name))
  );
}

function exactEditTagMatch(query) {
  // 精确匹配即身份匹配：大小写不同就不是同一个角色，输入 `swim` 不能命中
  // 已有的 `Swim`（那会悄悄用错标签），而是作为待创建角色处理。
  const q = (query || '').trim();
  if (!q) return null;
  return editAvailableTags().find(tag => (tag.name || '').trim() === q) || null;
}

function selectedEditTagNameKeys() {
  const names = selectedEditTagNames();
  return new Set(names.map(tagNameKey));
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
  // Selection for a name-keyed row (id `name:*`) lives in its name key only;
  // coercing that id with Number() yields NaN and would cross-match every
  // virtual row through Set.has(NaN).
  const selectedIdSet = new Set(
    [...state.selectedEditTagIds].map(numericTagId).filter(id => id != null)
  );
  const isSelected = tag => {
    const id = numericTagId(tag.id);
    return (id != null && selectedIdSet.has(id)) || selectedNameKeys.has(tagNameKey(tag.name));
  };
  const rows = [];
  const renderRow = tag => {
    const selected = isSelected(tag);
    const globalAttr = tag.global ? ` data-global-tag-id="${tag.id}"` : '';
    const meta = tag.character_library ? '角色库' : (tag.item_count || 0);
    return `
      <button class="btn tag-picker-option${selected ? ' selected' : ''}" type="button" data-tag-id="${tag.id}"${globalAttr} data-tag-name="${escHtml(tag.name)}" aria-pressed="${selected ? 'true' : 'false'}">
        <span data-i18n-skip>${escHtml(tag.name)}</span>
        <em>${escHtml(String(meta))}</em>
      </button>
    `;
  };
  const selectedTags = tags.filter(tag => isSelected(tag));
  const existingTags = tags.filter(tag =>
    !isSelected(tag) && existingNameKeys.has(tagNameKey(tag.name))
  );
  const otherTags = tags.filter(tag =>
    !isSelected(tag) && !existingNameKeys.has(tagNameKey(tag.name))
  );
  const renderGroup = (label, groupTags, hint) => {
    if (!groupTags.length) return '';
    return `
      <div class="tag-picker-group">${escHtml(label)}${hint ? `<em>${escHtml(hint)}</em>` : ''}</div>
      ${groupTags.map(renderRow).join('')}
    `;
  };
  rows.push(renderGroup('已选角色', selectedTags, '点击移除'));
  rows.push(renderGroup('图上已有角色', existingTags, '点击移除'));
  rows.push(renderGroup('其他角色', otherTags, ''));
  if (state.editGlobalTagSearchLoading) {
    rows.push('<div class="tag-picker-empty">正在搜索全局角色</div>');
  }
  if (query && !state.editGlobalTagSearchLoading && !exactEditTagMatch(query)) {
    rows.push(`
      <button class="btn tag-picker-option tag-picker-create" type="button" data-create-tag="${escHtml(query)}">
        <span>${t('创建角色：{query}', {query: escHtml(query)})}</span>
      </button>
    `);
  }
  const emptyText = query
    ? '没有匹配的全局角色，按回车创建'
    : '输入角色名搜索全局角色';
  editTagPickerActiveIndex = -1;
  panel.innerHTML = rows.join('') || `<div class="tag-picker-empty">${emptyText}</div>`;
  bindEditTagPickerPanel(panel);
  updateEditTagPickerSummary();
}

// One delegated listener covers every picker render; the panel element itself
// is static, only its innerHTML changes.
function bindEditTagPickerPanel(panel) {
  if (panel.dataset.pickerBound === '1') return;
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
      // Raw id: name-keyed rows carry `name:*` strings that numericTagId
      // maps to null so they select by name instead of a NaN id.
      toggleEditTagSelection(tagBtn.dataset.tagId, tagBtn.dataset.tagName || '');
    }
  });
}

function updateEditTagPickerSummary() {
  const names = selectedEditTagNames();
  const count = names.length;
  const summary = $('#editTagPickerSummary');
  if (summary) {
    summary.textContent = count ? t('已选 {count} 个角色', {count}) : '未选角色';
    summary.title = count ? names.join('、') : '';
    summary.classList.toggle('has-selection', count > 0);
  }
  const input = $('#editTagSearch');
  if (input) input.placeholder = count ? '继续搜索角色' : '选择或搜索角色';
}

let editGlobalTagSearchTimer = null;

export function cancelGlobalEditTagSearch() {
  // Invalidate requests already sent as well as the debounce timer. A newer
  // query owns the results immediately, even before its request starts.
  editGlobalTagSearchToken++;
  state.editGlobalTagSearchLoading = false;
  if (editGlobalTagSearchAbortController) {
    editGlobalTagSearchAbortController.abort();
    editGlobalTagSearchAbortController = null;
  }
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
  const immediate = options.immediate !== false;
  $('#editTagPicker').classList.add('open');
  renderEditTagPicker();
  ensureEditTagContext();
  if (immediate) {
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

function removeSelectedEditTag(tagId, tagName = '') {
  const id = numericTagId(tagId);
  const tag = id != null ? editAvailableTags().find(t => numericTagId(t.id) === id) : null;
  const name = tagName || tag?.name || '';
  if (id != null) state.selectedEditTagIds.delete(id);
  setSelectedEditTagName(name, false);
  state.characterSuggestionSelectedNames.delete(tagNameKey(name));
}

function selectEditTag(tagId, tagName = '') {
  const id = numericTagId(tagId);
  const tag = id != null ? editAvailableTags().find(t => numericTagId(t.id) === id) : null;
  const name = tagName || tag?.name || '';
  // A bare id with no resolvable name becomes a phantom selection: prune drops
  // it on the next context reload and the apply button then sees nothing.
  if (!name) return;
  // Name-keyed rows (character-library entries) select by name key alone;
  // storing their string id as NaN would select every virtual row.
  if (id != null) state.selectedEditTagIds.add(id);
  setSelectedEditTagName(name, true);
  logUiAction('edit_tag_select', {
    name,
    selected: true,
    global: Boolean(tag?.global),
    selected_count: state.selectedIds.size,
    artist_ids: selectedEditArtistIds(),
  });
  clearEditTagQuery();
  openEditTagPicker();
}

function toggleEditTagSelection(tagId, tagName = '') {
  const id = numericTagId(tagId);
  const nameKey = tagNameKey(tagName);
  const tag = id != null
    ? editAvailableTags().find(t => numericTagId(t.id) === id)
    : editAvailableTags().find(t => nameKey && tagNameKey(t.name) === nameKey) || null;
  const name = tagName || tag?.name || '';
  const selected = (id != null && state.selectedEditTagIds.has(id))
    || selectedEditTagNameKeys().has(tagNameKey(name));
  if (selected) {
    removeSelectedEditTag(id, name);
  } else {
    if (name) {
      if (id != null) state.selectedEditTagIds.add(id);
      setSelectedEditTagName(name, true);
    }
  }
  logUiAction('edit_tag_select', {
    name,
    selected: !selected,
    global: Boolean(tag?.global),
    selected_count: state.selectedIds.size,
    artist_ids: selectedEditArtistIds(),
  });
  // 点选行即消费输入框文本，与 selectEditTag / addVirtualEditTag 一致：
  // 残留查询（点「锦木千束」建议后剩下的「锦」）不能作为待创建角色
  // 在点击应用时被静默一并提交。
  clearEditTagQuery();
  renderEditTagPicker();
  // 被消费查询的搜索结果要一起换掉：全局/角色库列表仍是「锦」的命中，
  // 而空查询下 tagMatchesEditQuery 全通过，旧结果会一直挂在「其他角色」，
  // 直到输入框重新获得焦点才刷新。回车路径经 openEditTagPicker 已经如此。
  loadGlobalEditTagResults('');
  ensureEditTagContext();
}

let editTagPickerActiveIndex = -1;

export function moveEditTagPickerActive(step) {
  const picker = $('#editTagPicker');
  if (picker && !picker.classList.contains('open')) {
    openEditTagPicker();
  }
  const panel = $('#editTagPickerPanel');
  if (!panel) return;
  const options = Array.from(panel.querySelectorAll('.tag-picker-option'));
  if (!options.length) return;
  const count = options.length;
  editTagPickerActiveIndex = editTagPickerActiveIndex < 0
    ? (step > 0 ? 0 : count - 1)
    : (editTagPickerActiveIndex + step + count) % count;
  options.forEach((opt, idx) => opt.classList.toggle('active', idx === editTagPickerActiveIndex));
  options[editTagPickerActiveIndex]?.scrollIntoView?.({block: 'nearest'});
}

export function selectFirstEditTagResult() {
  const panel = $('#editTagPickerPanel');
  if (panel && editTagPickerActiveIndex >= 0) {
    const options = Array.from(panel.querySelectorAll('.tag-picker-option'));
    const active = options[editTagPickerActiveIndex];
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
  const virtual = {id: `name:${key}`, name: tagName.trim(), item_count: 0, virtual: true};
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
    return;
  }
  const existing = exactEditTagMatch(tagName);
  if (existing) {
    selectEditTag(existing.id, existing.name);
    return existing;
  }
  const artistId = currentEditArtistId();
  if (!artistId) return addVirtualEditTag(tagName);
  const busyId = tagName;
  if (isActionBusy('edit-create-tag', busyId)) return null;
  setActionBusy('edit-create-tag', busyId, true);
  // Both awaits below must not clobber a different artist's tag list when
  // the user switches artists mid-request (selectArtist refreshes tags).
  const artistLoadSeqAtStart = Number(state.artistLoadSeq || 0);
  const artistChanged = () => Number(state.artistLoadSeq || 0) !== artistLoadSeqAtStart;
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
  } finally {
    setActionBusy('edit-create-tag', busyId, false);
  }
}

export async function selectOrCreateEditTagQuery(query = '') {
  const tagName = (String(query || '').trim() || state.editTagQuery || $('#editTagSearch')?.value || '').trim();
  if (!tagName) return null;
  return createOrSelectEditTag(tagName);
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
  // Numeric ids only: a name-keyed row would coerce to NaN and then every
  // virtual row's name would leak into the apply payload.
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
  return t('角色建议命中 {hit}/{total} 项，角色仍会应用到全部 {total} 项；是否继续？', {hit: hitCount, total: selectedItemIds.length});
}

export async function classifyItems(ids, tagIds, mode='add') {
  if (state.readOnlyMode) return;
  if (!ids.length) return;
  if (isActionBusy('edit-classify-items')) return;
  setActionBusy('edit-classify-items', '', true);
  const artistId = currentEditArtistId();
  const refreshArtistId = state.currentArtist ? state.currentArtist.id : null;
  const artistLoadSeq = Number(state.artistLoadSeq || 0);
  const isSameArtistContext = () =>
    (state.currentArtist ? state.currentArtist.id : null) === refreshArtistId
    && isCurrentRequestSeq('artistLoadSeq', artistLoadSeq);
  const tagNames = selectedEditTagNames(tagIds);
  if (!tagNames.length && !tagIds.length) {
    setActionBusy('edit-classify-items', '', false);
    return;
  }
  const gridScrollAnchor = captureGridScrollAnchor();
  try {
    let result = null;
    if (tagNames.length) {
      result = await API.putJson('/api/items/tags-by-name', {item_ids: ids, tag_names: tagNames, mode}, {timeoutMs: 60000});
    } else if (artistId) {
      result = await API.put(`/api/items/tags?artist_id=${artistId}&item_ids=${ids.join(',')}&tag_ids=${tagIds.join(',')}&mode=${mode}`);
    }
    invalidateDefaultGlobalEditTagCache();
    logUiAction('edit_apply_result', {
      target: 'items',
      mode,
      requested_count: ids.length,
      item_ids: ids,
      updated: result?.updated || 0,
      artists: result?.artists || 0,
      tags: result?.tags || tagNames.length || tagIds.length,
      propagated: result?.propagated || 0,
      tag_ids: tagIds,
      tag_names: tagNames,
      changed_count: result?.changed_count || 0,
      changed_item_ids: result?.changed_item_ids || [],
    });
    const changedCount = Number(result?.changed_count ?? result?.updated ?? 0);
    if (changedCount > 0) {
      toast('角色已更新', 'success');
    } else {
      toast('角色未变化', 'warn');
    }
    if (refreshArtistId && changedCount > 0) {
      scheduleFolderRenamesRefresh(refreshArtistId);
    }

    // A concurrent artist switch or view refresh owns newer state now; a late
    // response here must not clear the new artist's selection, tags, or grid.
    if (!isSameArtistContext()) {
      state.characterSuggestionCache?.clear?.();
      return;
    }

    clearSelectedEditTags();
    applySelectionChange([], {reason: 'classify_items_cleared', schedule: false});
    // Tag state changed on these items: recognition cached against the old
    // state would re-surface names that were just applied.
    resetCharacterTagSuggestions({clearCache: true});

    if (refreshArtistId) {
      const [stats, tags] = await Promise.all([
        API.get(`/api/artists/${refreshArtistId}/stats`),
        API.get(`/api/tags?artist_id=${refreshArtistId}`),
      ]);
      if (!isSameArtistContext()) return;
      state.stats = stats;
      state.tags = tags;
      renderSidebar();
    } else {
      await ensureEditTagContext();
      if (!isSameArtistContext()) return;
    }
    renderEditTagPicker();
    await loadItemsPreservingDepth();
    if (!isSameArtistContext()) return;
    const restoreResult = restoreGridScrollAnchor(gridScrollAnchor);
    const workbench = $('#archiveWorkbenchPanel');
    if (workbench && workbench.open) {
      loadArchiveWorkbench({keepPreview: false, autoPreview: false}).catch(() => {});
    }
    logUiAction('edit_apply_layout', collectUiLogContext({
      target: 'items',
      mode,
      first_visible_id: restoreResult?.first_visible_id ?? null,
      before_top: restoreResult?.before_top == null ? null : Math.round(restoreResult.before_top),
      after_top: restoreResult?.after_top == null ? null : Math.round(restoreResult.after_top),
      top_delta: restoreResult?.top_delta == null ? null : Math.round(restoreResult.top_delta),
      grid_scroll_top: restoreResult?.grid_scroll_top ?? ($('#gridContainer') ? Math.round($('#gridContainer').scrollTop) : 0),
      edit_bar_height: restoreResult?.edit_bar_height ?? ($('#editBar') ? Math.round($('#editBar').getBoundingClientRect().height) : 0),
      restored: Boolean(restoreResult?.restored),
    }));
    return result;
  } catch (e) {
    const message = e.message || String(e);
    logUiAction('edit_apply_result', {
      target: 'items',
      mode,
      requested_count: ids.length,
      item_ids: ids,
      tag_ids: tagIds,
      tag_names: tagNames,
      error: message,
    });
    toast((mode === 'remove' ? '移除角色失败：' : '添加角色失败：') + message, 'error');
    return {failed: true, error: message};
  } finally {
    setActionBusy('edit-classify-items', '', false);
  }
}

export async function classifyFolder(folder, tagIds, mode='add', explicitTagNames = null) {
  if (state.readOnlyMode) return;
  if (!state.currentArtist || !folder) return;
  if (isActionBusy('edit-classify-folder', folder)) return;
  setActionBusy('edit-classify-folder', folder, true);
  const refreshArtistId = state.currentArtist.id;
  const artistLoadSeq = Number(state.artistLoadSeq || 0);
  const isSameArtistContext = () =>
    state.mode !== 'moves'
    && state.currentArtist && Number(state.currentArtist.id) === Number(refreshArtistId)
    && isCurrentRequestSeq('artistLoadSeq', artistLoadSeq);
  const tagNames = selectedEditTagNames(tagIds);
  if (explicitTagNames && explicitTagNames.length) {
    tagNames.splice(0, tagNames.length, ...explicitTagNames);
  }
  if (!tagNames.length && !tagIds.length) {
    setActionBusy('edit-classify-folder', folder, false);
    return;
  }
  const gridScrollAnchor = captureGridScrollAnchor();
  try {
    let result = null;
    if (tagNames.length) {
      result = await API.putJson('/api/folders/tags-by-name', {
        artist_id: refreshArtistId,
        folder,
        tag_names: tagNames,
        mode,
      }, {timeoutMs: 60000});
    } else {
      result = await API.put(`/api/folders/tags?artist_id=${refreshArtistId}&folder=${encodeURIComponent(folder)}&tag_ids=${tagIds.join(',')}&mode=${mode}`);
    }
    invalidateDefaultGlobalEditTagCache();
    logUiAction('edit_apply_result', {
      target: 'folder',
      mode,
      folder,
      updated: result?.updated || 0,
      tag_ids: tagIds,
      tag_names: result?.tag_names || tagNames,
    });
    const folderChanged = Number(result?.updated ?? 0);
    if (folderChanged > 0) {
      toast(t('文件夹角色已更新：{count} 张', {count: result.updated}), 'success');
    } else {
      toast('角色未变化', 'warn');
    }

    if (folderChanged > 0) {
      scheduleFolderRenamesRefresh(refreshArtistId);
    }

    // A concurrent artist switch or mode switch owns newer state now; a late
    // response here must not clear the new artist's selected edit tags or grid.
    if (!isSameArtistContext()) {
      state.characterSuggestionCache?.clear?.();
      return;
    }

    clearSelectedEditTags();
    resetCharacterTagSuggestions({clearCache: true});
    updateEditBar();

    const [stats, tags, folders] = await Promise.all([
      API.get(`/api/artists/${refreshArtistId}/stats`),
      API.get(`/api/tags?artist_id=${refreshArtistId}`),
      API.get(`/api/folders?artist_id=${refreshArtistId}`),
    ]);
    // Skip stale overwrites when the artist changed or a newer load started
    // while these refetches were in flight.
    if (isSameArtistContext()) {
      state.stats = stats;
      state.tags = tags;
      state.folders = folders;
      renderEditTagPicker();
      renderSidebar();
      renderFolderTree();
      await loadItemsPreservingDepth();
      if (!isSameArtistContext()) return;
      const restoreResult = restoreGridScrollAnchor(gridScrollAnchor);
      const workbench = $('#archiveWorkbenchPanel');
      if (workbench && workbench.open) {
        loadArchiveWorkbench({keepPreview: false, autoPreview: false}).catch(() => {});
      }
      logUiAction('edit_apply_layout', collectUiLogContext({
        target: 'folder',
        mode,
        folder,
        first_visible_id: restoreResult?.first_visible_id ?? null,
        before_top: restoreResult?.before_top == null ? null : Math.round(restoreResult.before_top),
        after_top: restoreResult?.after_top == null ? null : Math.round(restoreResult.after_top),
        top_delta: restoreResult?.top_delta == null ? null : Math.round(restoreResult.top_delta),
        grid_scroll_top: restoreResult?.grid_scroll_top ?? ($('#gridContainer') ? Math.round($('#gridContainer').scrollTop) : 0),
        edit_bar_height: restoreResult?.edit_bar_height ?? ($('#editBar') ? Math.round($('#editBar').getBoundingClientRect().height) : 0),
        restored: Boolean(restoreResult?.restored),
      }));
    }
  } catch (e) {
    logUiAction('edit_apply_result', {
      target: 'folder',
      mode,
      folder,
      error: e.message,
    });
    toast('更新文件夹角色失败：' + e.message, 'error');
  } finally {
    setActionBusy('edit-classify-folder', folder, false);
  }
}

// A folder plan can only enter the confirm-and-execute flow when its status is
// actionable; everything else needs work elsewhere first (tags, dates, retry
// from the maintenance workbench) and gets its own message.
const ARCHIVE_CONFIRMABLE_STATUSES = ['ready', 'confirmed', 'manual_review', 'draft'];

function archivePlanHasMoveTarget(plan) {
  return plan?.plan_kind === 'split_by_tag'
    ? Number(plan.split_action_count || 0) > 0
    : Boolean(plan?.target_folder);
}

function archivePlanTargetLabel(plan) {
  if (plan?.plan_kind === 'split_by_tag') {
    const targets = (Array.isArray(plan.target_folders) ? plan.target_folders : [])
      .map(value => String(value || '')).filter(Boolean);
    return targets.join('；') || t('拆分到 {count} 个位置', {count: Number(plan.split_action_count || 0)});
  }
  return String(plan?.target_folder || '');
}

function archivePlanNotReadyMessage(plan) {
  const messages = {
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
  return messages[plan?.status] || '文件夹尚未就绪';
}

export async function archiveCurrentFolder() {
  if (state.readOnlyMode) return;
  const folder = state.activeFolder;
  const artist = state.currentArtist;
  const artistIdAtStart = artist ? Number(artist.id) : null;
  const artistLoadSeqAtStart = Number(state.artistLoadSeq || 0);
  const artistRequestIsCurrent = () => Number(state.artistLoadSeq || 0) === artistLoadSeqAtStart
    && Number(state.currentArtist?.id) === artistIdAtStart;
  if (!artist || !folder || isActionBusy('edit-archive-folder', folder)) return;
  setActionBusy('edit-archive-folder', folder, true);
  try {
    const plansResult = await API.get(`/api/folder-renames?artist_id=${encodeURIComponent(artist.id)}`);
    if (!artistRequestIsCurrent()) return;
    const plans = Array.isArray(plansResult?.plans) ? plansResult.plans : [];
    const plan = plans.find(p => p.source_folder === folder);
    if (!plan) {
      toast('文件夹尚未就绪（未生成整理计划）', 'warn');
      return;
    }
    if (!ARCHIVE_CONFIRMABLE_STATUSES.includes(plan.status)) {
      toast(archivePlanNotReadyMessage(plan), 'warn');
      return;
    }
    if (!archivePlanHasMoveTarget(plan)) {
      toast(plan.plan_kind === 'split_by_tag' ? '文件夹尚未就绪（未生成拆分目标）' : '文件夹尚未就绪（未生成目标路径）', 'warn');
      return;
    }
    // execute runs every confirmed plan of the artist, not just this folder's
    // one, so the confirm must list the whole run: this plan (it becomes
    // confirmed by the reconfirm below when needed) plus every other confirmed
    // plan with a move target.
    const otherRuns = plans.filter(p => p !== plan && p.status === 'confirmed' && archivePlanHasMoveTarget(p));
    const runList = [plan, ...otherRuns];
    const runLines = runList.map(p => `${p.source_folder} → ${archivePlanTargetLabel(p)}`);
    const confirmMsg = t('整理归档将执行该画师全部已确认计划，共移动 {count} 个文件夹：\n{lines}\n确定继续？', {count: runList.length, lines: runLines.join('\n')});
    if (!confirm(confirmMsg)) return;
    if (!artistRequestIsCurrent()) return;
    if (plan.status !== 'confirmed') {
      await API.post(`/api/folder-renames/plans/${plan.id}/reconfirm`);
      if (!artistRequestIsCurrent()) return;
    }
    const result = await API.postJson('/api/folder-renames/execute', {artist_id: artist.id, dry_run: false}, {timeoutMs: 600000});
    if (!artistRequestIsCurrent()) return;
    const rows = Array.isArray(result?.results) ? result.results : [];
    const currentPlanResult = rows.find(row => Number(row.plan_id) === Number(plan.id));
    const currentPlanExecuted = currentPlanResult?.status === 'executed';
    const successful = rows.filter(row => row.status === 'executed').length;
    const failed = rows.filter(row => row.status === 'error').length;
    const skipped = Math.max(0, rows.length - successful - failed);
    if (failed > 0 && successful > 0) {
      toast(skipped
        ? t('部分整理失败：{successful} 个成功、{skipped} 个跳过、{failed} 个失败', {successful, skipped, failed})
        : t('部分整理失败：{successful} 个成功、{failed} 个失败', {successful, failed}), 'error');
    } else if (failed > 0) {
      toast(skipped
        ? t('整理失败：{failed} 个整理项、{skipped} 个跳过', {failed, skipped})
        : t('整理失败：{failed} 个整理项', {failed}), 'error');
    } else {
      toast(t('整理完成：{successful} 个整理项', {successful}), successful ? 'success' : 'info');
    }
    if (currentPlanExecuted) state.activeFolder = null;
    const [stats, folders] = await Promise.all([
      API.get(`/api/artists/${artist.id}/stats`),
      API.get(`/api/folders?artist_id=${artist.id}`),
    ]);
    if (!artistRequestIsCurrent()) return;
    state.stats = stats;
    state.folders = folders;
    renderSidebar();
    renderFolderTree();
    updateEditBar();
    syncBrowseUrl('replace');
    loadItems();
  } catch (e) {
    toast('归档执行失败：' + (e.message || e), 'error');
  } finally {
    setActionBusy('edit-archive-folder', folder, false);
  }
}

export async function removeSelectedTagsFromItems() {
  if (state.readOnlyMode) return;
  if (isActionBusy('edit-remove-tags')) return;
  const ids = [...state.selectedIds];
  const tagIds = selectedEditTagIds();
  const tagNames = selectedEditTagNames(tagIds);
  if (state.selectedIds.size === 0) {
    toast('请先选择要移除角色的媒体', 'error');
    return;
  }
  if (tagIds.length === 0 && tagNames.length === 0) {
    toast('请选择要移除的角色', 'error');
    return;
  }
  setActionBusy('edit-remove-tags', '', true);
  try {
    const result = await classifyItems(ids, tagIds, 'remove');
    if (result?.failed) {
      logUiAction('edit_remove_tags_result', {
        mode: 'remove',
        item_ids: ids,
        tag_ids: tagIds,
        tag_names: tagNames,
        error: result.error || 'failed',
      });
      return result;
    }
    tagIds.forEach(tagId => {
      const tag = editAvailableTags().find(candidate => Number(candidate.id) === Number(tagId));
      removeSelectedEditTag(tagId, tag?.name || '');
    });
    logUiAction('edit_remove_tags_result', {
      mode: 'remove',
      item_ids: ids,
      tag_ids: tagIds,
      tag_names: tagNames,
      updated: result?.updated || 0,
      changed_count: result?.changed_count || 0,
      changed_item_ids: result?.changed_item_ids || [],
    });
    return result;
  } catch (e) {
    logUiAction('edit_remove_tags_result', {
      mode: 'remove',
      item_ids: ids,
      tag_ids: tagIds,
      tag_names: tagNames,
      error: e.message,
    });
    toast('移除角色失败：' + e.message, 'error');
  } finally {
    setActionBusy('edit-remove-tags', '', false);
  }
}

const RECENT_MOVE_FOLDERS_KEY = 'gallery_recent_move_folders';
// Folder names are per artist: a name that exists under one artist must not be
// silently reused for another, which would create the folder in the wrong library.
function recentMoveFoldersKey() {
  const artistId = state.currentArtist ? Number(state.currentArtist.id) : null;
  return artistId ? `${RECENT_MOVE_FOLDERS_KEY}:${artistId}` : RECENT_MOVE_FOLDERS_KEY;
}
function getRecentMoveFolders() {
  try {
    const raw = localStorage.getItem(recentMoveFoldersKey());
    if (!raw) return [];
    const list = JSON.parse(raw);
    return Array.isArray(list) ? list.filter(s => typeof s === 'string' && s.trim()) : [];
  } catch {
    return [];
  }
}
function saveRecentMoveFolder(folder) {
  try {
    const list = getRecentMoveFolders().filter(f => f !== folder);
    list.unshift(folder);
    if (list.length > 8) list.length = 8;
    localStorage.setItem(recentMoveFoldersKey(), JSON.stringify(list));
  } catch {}
}

export function closeItemMoveFolderDialog() {
  const dialog = $('#itemMoveFolderDialog');
  if (dialog?.open) dialog.close();
}

export function openItemMoveFolderDialog() {
  if (state.readOnlyMode) return;
  const dialog = $('#itemMoveFolderDialog');
  if (!dialog || typeof dialog.showModal !== 'function') return;
  if (state.selectedIds.size === 0 || !state.currentArtist) return;
  state.itemMoveFolderTarget = '';
  state.itemMoveFolderFilter = '';
  const searchInput = $('#itemMoveFolderSearch');
  if (searchInput) searchInput.value = '';
  renderItemMoveFolderDialog();
  dialog.showModal();
  if (searchInput) searchInput.focus();
}

export function setItemMoveFolderFilter(query) {
  state.itemMoveFolderFilter = String(query || '');
  renderItemMoveFolderDialog();
}

let moveFolderFlatCache = {source: null, list: []};

function flatMoveFolders(root) {
  if (moveFolderFlatCache.source === root) return moveFolderFlatCache.list;
  const allFolders = [];
  function collect(node, level = 0) {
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
    for (let i = 0; i < children.length; i += 1) {
      collect(children[i], node.path ? level + 1 : 0);
    }
  }
  collect(root);
  moveFolderFlatCache = {source: root, list: allFolders};
  return allFolders;
}

function syncItemMoveFolderSelectionDom() {
  const currentTarget = state.itemMoveFolderTarget;
  const filter = String(state.itemMoveFolderFilter || '').trim();
  const tree = $('#itemMoveFolderTree');
  const recentList = $('#itemMoveRecentList');
  if (recentList && typeof recentList.querySelectorAll === 'function') {
    recentList.querySelectorAll('[data-item-move-folder]').forEach(el => {
      el.classList.toggle('active', el.dataset.itemMoveFolder === currentTarget);
    });
  }
  if (tree && typeof tree.querySelectorAll === 'function') {
    tree.querySelectorAll('[data-item-move-folder]').forEach(el => {
      el.classList.toggle('selected', el.dataset.itemMoveFolder === currentTarget);
    });
  }
  const preview = $('#itemMoveTargetPreview');
  const confirmBtn = $('#itemMoveFolderConfirmBtn');
  if (preview) {
    if (currentTarget) {
      preview.textContent = t('目标文件夹：{folder}', {folder: currentTarget});
    } else if (filter) {
      preview.textContent = t('将创建新文件夹：{folder}', {folder: filter});
    } else {
      preview.textContent = t('未选择目标文件夹');
    }
  }
  if (confirmBtn) {
    confirmBtn.disabled = Boolean(state.readOnlyMode) || (!currentTarget && !filter);
  }
}

export function selectItemMoveFolderTarget(folder) {
  state.itemMoveFolderTarget = String(folder || '').trim();
  const tree = $('#itemMoveFolderTree');
  if (tree && typeof tree.querySelector === 'function' && tree.querySelector('[data-item-move-folder]')) {
    syncItemMoveFolderSelectionDom();
  } else {
    renderItemMoveFolderDialog();
  }
}

export function moveItemMoveFolderActive(step) {
  const tree = $('#itemMoveFolderTree');
  if (!tree) return;
  const entries = Array.from(tree.querySelectorAll('[data-item-move-folder]'));
  if (!entries.length) return;
  const currentIdx = entries.findIndex(el => el.dataset.itemMoveFolder === state.itemMoveFolderTarget);
  const count = entries.length;
  const nextIdx = currentIdx < 0
    ? (step > 0 ? 0 : count - 1)
    : (currentIdx + step + count) % count;
  const target = entries[nextIdx]?.dataset?.itemMoveFolder || '';
  if (target) {
    selectItemMoveFolderTarget(target);
    entries[nextIdx]?.scrollIntoView?.({block: 'nearest'});
  }
}

export function renderItemMoveFolderDialog() {
  const dialog = $('#itemMoveFolderDialog');
  if (!dialog) return;

  const filter = String(state.itemMoveFolderFilter || '').trim();
  const filterLower = filter.toLowerCase();

  // 1. Recent Bar
  const recentBar = $('#itemMoveRecentBar');
  const recentList = $('#itemMoveRecentList');
  if (recentBar && recentList) {
    const recents = getRecentMoveFolders();
    if (recents.length > 0 && !filter) {
      recentBar.hidden = false;
      recentList.innerHTML = recents.map(folder => `
        <button class="item-move-recent-pill${state.itemMoveFolderTarget === folder ? ' active' : ''}" type="button" data-i18n-skip data-i18n-skip-subtree data-item-move-folder="${escHtml(folder)}">
          ${escHtml(folder)}
        </button>
      `).join('');
    } else {
      recentBar.hidden = true;
      recentList.replaceChildren();
    }
  }

  // 2. Folder List / Tree
  const treeContainer = $('#itemMoveFolderTree');
  if (treeContainer) {
    const allFolders = flatMoveFolders(state.folders);
    const filtered = filterLower
      ? allFolders.filter(f => f.pathLower.includes(filterLower) || f.nameLower.includes(filterLower))
      : allFolders;
    const folderIcon = buttonIcon('folder');

    const parts = [];
    const exactMatch = filterLower ? allFolders.some(f => f.pathLower === filterLower) : false;

    if (filter && !exactMatch) {
      const isSelected = state.itemMoveFolderTarget === filter;
      parts.push(`
        <button class="artist-folder-picker-entry item-move-create-entry${isSelected ? ' selected' : ''}" type="button" data-item-move-folder="${escHtml(filter)}">
          <span class="artist-folder-entry-icon" aria-hidden="true">${folderIcon}</span>
          <span class="artist-folder-entry-name">${t('创建「{folder}」并移动', {folder: escHtml(filter)})}</span>
        </button>
      `);
    }

    if (filtered.length > 0) {
      for (let i = 0; i < filtered.length; i += 1) {
        const folder = filtered[i];
        const isSelected = state.itemMoveFolderTarget === folder.path;
        parts.push(`
          <button class="artist-folder-picker-entry${isSelected ? ' selected' : ''}" type="button" data-i18n-skip-subtree data-item-move-folder="${escHtml(folder.path)}" style="--level: ${folder.level}">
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

  // 3. Footer Preview & Confirm Button
  const preview = $('#itemMoveTargetPreview');
  const confirmBtn = $('#itemMoveFolderConfirmBtn');
  const currentTarget = state.itemMoveFolderTarget;

  if (preview) {
    if (currentTarget) {
      preview.textContent = t('目标文件夹：{folder}', {folder: currentTarget});
    } else if (filter) {
      preview.textContent = t('将创建新文件夹：{folder}', {folder: filter});
    } else {
      preview.textContent = t('未选择目标文件夹');
    }
  }

  if (confirmBtn) {
    const effectiveTarget = currentTarget || filter;
    confirmBtn.disabled = Boolean(state.readOnlyMode) || !effectiveTarget;
  }
}

export async function executeBundleSelectedItems(targetFolder) {
  if (state.readOnlyMode) return;
  const artist = state.currentArtist;
  const artistIdAtStart = artist ? Number(artist.id) : null;
  const artistLoadSeqAtStart = Number(state.artistLoadSeq || 0);
  const artistRequestIsCurrent = () => Number(state.artistLoadSeq || 0) === artistLoadSeqAtStart
    && Number(state.currentArtist?.id) === artistIdAtStart;
  const selectedCount = state.selectedIds.size;
  if (!artist || selectedCount === 0 || isActionBusy('edit-bundle-items')) return;
  if (!targetFolder || !targetFolder.trim()) return;
  const trimmedTarget = targetFolder.trim();

  saveRecentMoveFolder(trimmedTarget);
  closeItemMoveFolderDialog();
  setActionBusy('edit-bundle-items', '', true);
  try {
    const res = await API.postJson('/api/items/bundle', {
      artist_id: artist.id,
      item_ids: [...state.selectedIds],
      target_folder: trimmedTarget,
    }, {timeoutMs: 300000});
    if (!artistRequestIsCurrent()) return;
    const moved = Number(res?.moved_count ?? 0);
    const unmoved = selectedCount - moved;
    if (unmoved > 0) {
      toast(t('已移动 {moved} 项，{unmoved} 项未移动', {moved, unmoved}), 'error');
    } else {
      toast(t('已将 {moved} 项移至「{folder}」', {moved, folder: trimmedTarget}), 'success');
    }
    logUiAction('edit_bundle_items_result', {
      target_folder: trimmedTarget,
      requested_count: selectedCount,
      moved_count: moved,
      unmoved_count: unmoved,
    });
    applySelectionChange([], {reason: 'bundle_items', log: false});
    const [stats, folders] = await Promise.all([
      API.get(`/api/artists/${artist.id}/stats`),
      API.get(`/api/folders?artist_id=${artist.id}`),
    ]);
    if (!artistRequestIsCurrent()) return;
    state.stats = stats;
    state.folders = folders;
    renderSidebar();
    renderFolderTree();
    await loadItems();
    const workbench = $('#archiveWorkbenchPanel');
    if (workbench && workbench.open) {
      loadArchiveWorkbench({keepPreview: false, autoPreview: false}).catch(() => {});
    }
  } catch (e) {
    toast('打包失败：' + (e.message || e), 'error');
  } finally {
    setActionBusy('edit-bundle-items', '', false);
  }
}

export async function repeatLastBundleSelectedItems() {
  if (state.readOnlyMode) return;
  if (state.selectedIds.size === 0 || !state.currentArtist) return;
  const recents = getRecentMoveFolders();
  if (recents.length > 0) {
    // Shift+D is an easy mis-key: confirm before moving real files, matching the
    // dialog path's explicit "确定移动" step.
    const folder = recents[0];
    if (!window.confirm(t('确定要将选中的 {count} 项移动到「{folder}」吗？', {count: state.selectedIds.size, folder: folder}))) return;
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

const COLD_STORAGE_BATCH_LIMIT = 200;

export async function compressSelectedSourceFiles() {
  if (state.readOnlyMode) return null;
  if (isActionBusy('compress-cold-storage', '')) return null;
  ensureEditItemsIndex();
  const sourceItems = [];
  state.selectedIds.forEach(id => {
    const item = editItemsById.get(Number(id));
    if (item && isCompressibleRawSourceItem(item)) sourceItems.push(item);
  });
  if (!sourceItems.length) return null;
  if (typeof window !== 'undefined' && typeof window.confirm === 'function') {
    const ok = window.confirm(
      t('将选中的 {count} 个源文件压缩为 .7z 并将原文件移入回收站？', {count: sourceItems.length})
    );
    if (!ok) return null;
  }
  setActionBusy('compress-cold-storage', '', true);
  updateEditBar();
  const total = sourceItems.length;
  let totalCompressed = 0;
  let totalSavedBytes = 0;
  let totalFailed = 0;
  const allResults = [];
  const allErrors = [];
  const compressedIds = new Set();
  let processed = 0;
  try {
    for (let offset = 0; offset < total; offset += COLD_STORAGE_BATCH_LIMIT) {
      const chunk = sourceItems.slice(offset, offset + COLD_STORAGE_BATCH_LIMIT);
      const chunkIds = chunk.map(it => Number(it.id));
      showExtractionProgress({
        current: total <= COLD_STORAGE_BATCH_LIMIT ? 1 : processed,
        total,
        currentFile: chunk[0]?.file_name || '',
        indeterminate: total <= COLD_STORAGE_BATCH_LIMIT,
      });
      try {
        const res = await API.postJson(
          '/api/sources/compress-cold-storage',
          { item_ids: chunkIds },
          { timeoutMs: 600000 }
        );
        totalCompressed += Number(res?.compressed_count || 0);
        totalSavedBytes += Math.max(0, Number(res?.saved_bytes || 0));
        if (Array.isArray(res?.results)) {
          for (const row of res.results) {
            allResults.push(row);
            const id = Number(row?.item_id);
            if (id) compressedIds.add(id);
          }
        }
        if (Array.isArray(res?.errors)) {
          for (const err of res.errors) {
            if (err) allErrors.push(err);
          }
        }
        const reportedFailed = Number(res?.failed_count || 0);
        if (reportedFailed > 0) {
          totalFailed += reportedFailed;
        } else if (Array.isArray(res?.errors) && res.errors.length > 0) {
          totalFailed += res.errors.length;
        }
      } catch (err) {
        totalFailed += chunk.length;
        allErrors.push(err?.message || String(err));
      }
      processed += chunk.length;
      showExtractionProgress({
        current: processed,
        total,
        currentFile: chunk[chunk.length - 1]?.file_name || '',
      });
    }
    compressedIds.forEach(id => state.selectedIds.delete(id));
    updateEditBar();
    if (totalCompressed > 0 || allResults.length > 0) {
      const { refreshCurrentView } = await import('../events.js');
      await refreshCurrentView();
    }
    if (totalCompressed > 0 && allErrors.length === 0) {
      toast(t('已压缩 {count} 个源文件，节省 {size}', {count: totalCompressed, size: formatSize(totalSavedBytes)}), 'success');
    } else if (totalCompressed > 0 && allErrors.length > 0) {
      toast(t('已压缩 {count} 个源文件，节省 {size}', {count: totalCompressed, size: formatSize(totalSavedBytes)}), 'warn');
      toast(t('源文件压缩失败：{reason}', {reason: allErrors[0]}), 'error');
    } else if (allErrors.length > 0) {
      toast(t('源文件压缩失败：{reason}', {reason: allErrors[0]}), 'error');
    } else {
      toast(t('源文件压缩未完成'), 'error');
    }
    return {
      ok: allErrors.length === 0 && totalFailed === 0,
      compressed_count: totalCompressed,
      failed_count: totalFailed,
      saved_bytes: totalSavedBytes,
      results: allResults,
      errors: allErrors,
    };
  } finally {
    hideExtractionProgress();
    setActionBusy('compress-cold-storage', '', false);
    updateEditBar();
  }
}

// Cross-module imports closing the editbar cycles; all call sites are inside
// function bodies, never at module evaluation time.
import { renderSidebar, renderFolderTree, renderToolbar } from './sidebar.js';
import { syncBrowseUrl } from '../router.js';
