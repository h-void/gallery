// Edit-bar and item-move folder picker event listeners extracted from events.js.

import { API } from './api.js';
import { state } from './store.js';
import { $ } from './utils.js';
import { toast, logUiAction } from './logging.js';
import { bindModalDialog } from './overlays.js';
import { isTaggableItem } from './views/grid.js';
import {
  applySelectionChange, ensureEditTagContext, selectOrCreateEditTagQuery, selectedEditTagIds, selectedEditTagNames, characterSuggestionCoverageWarning,
  applyItemDateBatch, editDateEnteredValue, syncEditDatePrecisionInputs, deleteSelectedMediaItems, removeSelectedTagsFromItems, selectAllCharacterSuggestions,
  selectCharacterSuggestionTag, closeEditTagPicker, archiveCurrentFolder, bundleSelectedItems, closeItemMoveFolderDialog, setItemMoveFolderFilter,
  selectItemMoveFolderTarget, moveItemMoveFolderActive, executeBundleSelectedItems, renderEditDateControl, moveEditTagPickerActive, compressSelectedSourceFiles,
  openEditTagPicker, selectFirstEditTagResult, classifyItems, classifyFolder, currentEditArtistId,
} from './views/editbar.js';
import { openBatchArchiveModal, isBatchExtractableArchiveItem } from './views/archive_modal.js';
import { isCurrentFolderScopeActive } from './views/sidebar.js';

export function bindEditbarEvents() {
  const itemMoveFolderDialog = $('#itemMoveFolderDialog');
  if (itemMoveFolderDialog) {
    bindModalDialog(itemMoveFolderDialog, { onClose: closeItemMoveFolderDialog });
  }
  const itemMoveFolderCloseBtn = $('#itemMoveFolderCloseBtn');
  if (itemMoveFolderCloseBtn) itemMoveFolderCloseBtn.addEventListener('click', closeItemMoveFolderDialog);
  const itemMoveFolderCancelBtn = $('#itemMoveFolderCancelBtn');
  if (itemMoveFolderCancelBtn) itemMoveFolderCancelBtn.addEventListener('click', closeItemMoveFolderDialog);
  const itemMoveFolderConfirmBtn = $('#itemMoveFolderConfirmBtn');
  if (itemMoveFolderConfirmBtn) itemMoveFolderConfirmBtn.addEventListener('click', () => {
    const searchVal = $('#itemMoveFolderSearch')?.value?.trim();
    const target = state.itemMoveFolderTarget || searchVal;
    if (target) executeBundleSelectedItems(target);
  });
  const itemMoveFolderSearch = $('#itemMoveFolderSearch');
  if (itemMoveFolderSearch) {
    itemMoveFolderSearch.addEventListener('input', e => {
      setItemMoveFolderFilter(e.target.value);
    });
    itemMoveFolderSearch.addEventListener('keydown', e => {
      if (e.isComposing || e.keyCode === 229) return;
      if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
        e.preventDefault();
        moveItemMoveFolderActive(e.key === 'ArrowDown' ? 1 : -1);
      } else if (e.key === 'Enter') {
        e.preventDefault();
        const searchVal = e.target.value.trim();
        const target = state.itemMoveFolderTarget || searchVal;
        if (target) executeBundleSelectedItems(target);
      } else if (e.key === 'Escape') {
        e.stopPropagation();
        closeItemMoveFolderDialog();
      }
    });
  }
  const itemMoveRecentList = $('#itemMoveRecentList');
  if (itemMoveRecentList) {
    itemMoveRecentList.addEventListener('click', e => {
      const pill = e.target instanceof Element ? e.target.closest('[data-item-move-folder]') : null;
      if (pill && itemMoveRecentList.contains(pill)) {
        selectItemMoveFolderTarget(pill.dataset.itemMoveFolder);
      }
    });
  }
  const itemMoveFolderTree = $('#itemMoveFolderTree');
  if (itemMoveFolderTree) {
    itemMoveFolderTree.addEventListener('click', e => {
      const entry = e.target instanceof Element ? e.target.closest('[data-item-move-folder]') : null;
      if (entry && itemMoveFolderTree.contains(entry)) {
        selectItemMoveFolderTarget(entry.dataset.itemMoveFolder);
      }
    });
    itemMoveFolderTree.addEventListener('dblclick', e => {
      const entry = e.target instanceof Element ? e.target.closest('[data-item-move-folder]') : null;
      if (entry && itemMoveFolderTree.contains(entry)) {
        const target = entry.dataset.itemMoveFolder;
        if (target) executeBundleSelectedItems(target);
      }
    });
  }

  $('#editApplyBtn').addEventListener('click', async () => {
    const pendingTagQuery = (state.editTagQuery || $('#editTagSearch')?.value || '').trim();
    await ensureEditTagContext();
    if (pendingTagQuery && !(state.editTagQuery || '').trim()) {
      await selectOrCreateEditTagQuery(pendingTagQuery);
    } else {
      await selectOrCreateEditTagQuery();
    }
    const tagIds = selectedEditTagIds();
    const tagNames = selectedEditTagNames(tagIds);
    logUiAction('edit_apply_click', {
      selected_count: state.selectedIds.size,
      item_ids: [...state.selectedIds],
      folder: state.activeFolder || '',
      artist_id: currentEditArtistId(),
      mode: 'add',
      tag_ids: tagIds,
      tag_names: tagNames,
    });
    if (tagIds.length === 0 && tagNames.length === 0) { toast('请选择要操作的目标角色', 'error'); return; }
    if (state.selectedIds.size > 0) {
      const suggestionWarning = characterSuggestionCoverageWarning([...state.selectedIds], tagNames);
      if (suggestionWarning && !window.confirm(suggestionWarning)) return;
      classifyItems([...state.selectedIds], tagIds, 'add');
      return;
    }
    if (isCurrentFolderScopeActive()) {
      classifyFolder(state.activeFolder, tagIds, 'add');
      return;
    }
    toast('请选择作品或文件夹', 'error');
  });

  $('#editSelectAllBtn').addEventListener('click', () => {
    const taggable = (state.allItems || []).filter(isTaggableItem);
    const isAllSelected = taggable.length > 0 && state.selectedIds.size >= taggable.length;
    if (isAllSelected) {
      applySelectionChange([], {reason: 'deselect_all'});
    } else {
      applySelectionChange(taggable.map(item => item.id), {reason: 'select_all'});
    }
  });

  const editArchiveFolderBtn = $('#editArchiveFolderBtn');
  if (editArchiveFolderBtn) {
    editArchiveFolderBtn.addEventListener('click', () => archiveCurrentFolder());
  }

  const editBundleItemsBtn = $('#editBundleItemsBtn');
  if (editBundleItemsBtn) {
    editBundleItemsBtn.addEventListener('click', () => bundleSelectedItems());
  }

  const editExtractArchivesBtn = $('#editExtractArchivesBtn');
  if (editExtractArchivesBtn) {
    editExtractArchivesBtn.addEventListener('click', () => {
      const selectedArchives = (state.allItems || []).filter(
        item => state.selectedIds.has(item.id) && isBatchExtractableArchiveItem(item),
      );
      if (selectedArchives.length === 0) return;
      openBatchArchiveModal({
        selectedArchives,
        artistId: state.currentArtist?.id,
      });
    });
  }

  const editCompressSourcesBtn = $('#editCompressSourcesBtn');
  if (editCompressSourcesBtn) {
    editCompressSourcesBtn.addEventListener('click', () => compressSelectedSourceFiles());
  }

  const extractArtistArchivesBtn = $('#extractArtistArchivesBtn');
  if (extractArtistArchivesBtn) {
    extractArtistArchivesBtn.addEventListener('click', () => {
      openBatchArchiveModal({
        selectedArchives: [],
        artistId: state.currentArtist?.id,
      });
    });
  }

  $('#editDeleteSelectedBtn').addEventListener('click', () => deleteSelectedMediaItems());

  $('#editTagSearch').addEventListener('focus', e => {
    state.editTagQuery = e.target.value;
    openEditTagPicker();
  });
  const editTagPickerSummary = $('#editTagPickerSummary');
  if (editTagPickerSummary) {
    editTagPickerSummary.addEventListener('click', () => {
      openEditTagPicker();
      const input = $('#editTagSearch');
      if (input && typeof input.focus === 'function') input.focus();
    });
  }
  $('#editTagSearch').addEventListener('input', e => {
    state.editTagQuery = e.target.value;
    openEditTagPicker({immediate: false});
  });
  $('#editTagSearch').addEventListener('keydown', e => {
    if (e.isComposing || e.keyCode === 229) return;
    if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
      e.preventDefault();
      moveEditTagPickerActive(e.key === 'ArrowDown' ? 1 : -1);
    } else if (e.key === 'Enter') {
      e.preventDefault();
      selectFirstEditTagResult();
    } else if (e.key === 'Escape') {
      e.stopPropagation();
      closeEditTagPicker();
    }
  });

  const editDatePrecision = $('#editDatePrecision');
  if (editDatePrecision) {
    editDatePrecision.addEventListener('change', syncEditDatePrecisionInputs);
  }
  const editDateMonth = $('#editDateMonth');
  if (editDateMonth) {
    editDateMonth.addEventListener('input', () => {
      const dayInput = $('#editDateDay');
      if (dayInput && !dayInput.hidden && editDateMonth.value && !dayInput.value) {
        dayInput.value = editDateMonth.value + '-01';
      }
    });
  }
  $('#editDateApplyBtn').addEventListener('click', () => {
    const value = editDateEnteredValue();
    if (!value) {
      toast('请先选择要设置的日期', 'error');
      return;
    }
    applyItemDateBatch(value);
  });
  $('#editDateResetBtn').addEventListener('click', () => applyItemDateBatch(null));
  API.get('/api/capabilities')
    .then(caps => { state.readOnlyMode = Boolean(caps && caps.read_only); renderEditDateControl(); })
    .catch(() => {});

  $('#editDeleteRoleBtn').addEventListener('click', removeSelectedTagsFromItems);
  const characterSuggestionsList = $('#characterSuggestionsList');
  if (characterSuggestionsList) {
    characterSuggestionsList.addEventListener('click', e => {
      const target = e.target instanceof Element ? e.target : null;
      if (!target) return;
      const acceptAll = target.closest('[data-character-suggestion-accept-all]');
      if (acceptAll && characterSuggestionsList.contains(acceptAll)) {
        return void selectAllCharacterSuggestions();
      }
      const btn = target.closest('[data-character-suggestion-tag]');
      if (!btn || !characterSuggestionsList.contains(btn)) return;
      selectCharacterSuggestionTag((btn.dataset.characterSuggestionTag || '').trim());
    });
  }

  $('#editCancelBtn').addEventListener('click', () => {
    applySelectionChange([], {reason: 'cancel_selection'});
  });

}
