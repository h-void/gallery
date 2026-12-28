// Edit-bar and item-move folder picker event listeners extracted from events.js.

import { API } from './api.js';
import { state } from './store.js';
import { $ } from './utils.js';
import { toast, logUiAction } from './logging.js';
import { bindModalDialog } from './overlays.js';
import { isTaggableItem } from './views/grid.js';
import {
  applySelectionChange, ensureEditTagContext, selectOrCreateEditTagQuery, selectedEditTagIds, selectedEditTagNames,
  characterSuggestionCoverageWarning, applyItemDateBatch, editDateEnteredValue, syncEditDatePrecisionInputs,
  deleteSelectedMediaItems, removeSelectedTagsFromItems, selectAllCharacterSuggestions, selectCharacterSuggestionTag,
  closeEditTagPicker, archiveCurrentFolder, bundleSelectedItems, closeItemMoveFolderDialog, setItemMoveFolderFilter,
  selectItemMoveFolderTarget, moveItemMoveFolderActive, executeBundleSelectedItems, renderEditDateControl,
  moveEditTagPickerActive, compressSelectedSourceFiles, openEditTagPicker, selectFirstEditTagResult, classifyItems,
  classifyFolder, currentEditArtistId, openCrossArtistMoveDialog, closeCrossArtistMoveDialog,
  invalidateCrossArtistMovePreview, previewCrossArtistMove, executeCrossArtistMove,
} from './views/editbar.js';
import { openBatchArchiveModal, isBatchExtractableArchiveItem } from './views/archive_modal_lazy.js';
import { isCurrentFolderScopeActive } from './views/sidebar.js';
import { bindOn, bindClicks, bindDelegated } from './views/maintenance/shared.js';

function submitMoveFolderTarget(fallbackVal = '') {
  const target = state.itemMoveFolderTarget || fallbackVal.trim();
  if (target) executeBundleSelectedItems(target);
}

function bindListNavKeydown(sel, { onMove, onEnter, onEscape }) {
  bindOn(sel, 'keydown', e => {
    if (e.isComposing || e.keyCode === 229) return;
    if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
      e.preventDefault();
      onMove(e.key === 'ArrowDown' ? 1 : -1);
    } else if (e.key === 'Enter') {
      e.preventDefault();
      onEnter(e);
    } else if (e.key === 'Escape') {
      e.stopPropagation();
      onEscape();
    }
  });
}

export function bindEditbarEvents() {
  if ($('#itemMoveFolderDialog')) {
    bindModalDialog($('#itemMoveFolderDialog'), { onClose: closeItemMoveFolderDialog });
  }
  if ($('#crossArtistMoveDialog')) {
    bindModalDialog($('#crossArtistMoveDialog'), { onClose: closeCrossArtistMoveDialog });
  }

  bindOn('#itemMoveFolderSearch', 'input', e => setItemMoveFolderFilter(e.target.value));
  bindListNavKeydown('#itemMoveFolderSearch', {
    onMove: moveItemMoveFolderActive,
    onEnter: e => submitMoveFolderTarget(e.target.value),
    onEscape: closeItemMoveFolderDialog,
  });
  bindDelegated('#itemMoveRecentList', 'click', [
    ['[data-item-move-folder]', el => selectItemMoveFolderTarget(el.dataset.itemMoveFolder)],
  ]);
  bindDelegated('#itemMoveFolderTree', 'click', [
    ['[data-item-move-folder]', el => selectItemMoveFolderTarget(el.dataset.itemMoveFolder)],
  ]);
  bindDelegated('#itemMoveFolderTree', 'dblclick', [
    ['[data-item-move-folder]', el => {
      if (el.dataset.itemMoveFolder) executeBundleSelectedItems(el.dataset.itemMoveFolder);
    }],
  ]);

  bindOn('#crossArtistMoveTargetArtist', 'change', invalidateCrossArtistMovePreview);
  bindOn('#crossArtistMoveSubfolder', 'input', invalidateCrossArtistMovePreview);
  bindOn('#editDatePrecision', 'change', syncEditDatePrecisionInputs);
  bindOn('#editDateMonth', 'input', () => {
    const monthEl = $('#editDateMonth');
    const dayInput = $('#editDateDay');
    if (monthEl && dayInput && !dayInput.hidden && monthEl.value && !dayInput.value) {
      dayInput.value = monthEl.value + '-01';
    }
  });

  bindOn('#editTagSearch', 'focus', e => {
    state.editTagQuery = e.target.value;
    openEditTagPicker();
  });
  bindOn('#editTagSearch', 'input', e => {
    state.editTagQuery = e.target.value;
    openEditTagPicker({ immediate: false });
  });
  bindListNavKeydown('#editTagSearch', {
    onMove: moveEditTagPickerActive,
    onEnter: () => selectFirstEditTagResult(),
    onEscape: closeEditTagPicker,
  });

  bindDelegated('#characterSuggestionsList', 'click', [
    ['[data-character-suggestion-accept-all]', () => { selectAllCharacterSuggestions(); }],
    ['[data-character-suggestion-tag]', btn => {
      selectCharacterSuggestionTag((btn.dataset.characterSuggestionTag || '').trim());
    }],
  ]);

  bindClicks({
    '#itemMoveFolderCloseBtn': closeItemMoveFolderDialog,
    '#itemMoveFolderCancelBtn': closeItemMoveFolderDialog,
    '#itemMoveFolderConfirmBtn': () => submitMoveFolderTarget($('#itemMoveFolderSearch')?.value || ''),
    '#crossArtistMoveCloseBtn': closeCrossArtistMoveDialog,
    '#crossArtistMoveCancelBtn': closeCrossArtistMoveDialog,
    '#crossArtistMovePreviewBtn': () => previewCrossArtistMove(),
    '#crossArtistMoveConfirmBtn': () => executeCrossArtistMove(),
    '#editArchiveFolderBtn': () => archiveCurrentFolder(),
    '#editBundleItemsBtn': () => bundleSelectedItems(),
    '#editCrossArtistMoveBtn': () => openCrossArtistMoveDialog(),
    '#editCompressSourcesBtn': () => compressSelectedSourceFiles(),
    '#editDeleteSelectedBtn': () => deleteSelectedMediaItems(),
    '#editDeleteRoleBtn': removeSelectedTagsFromItems,
    '#editDateResetBtn': () => applyItemDateBatch(null),
    '#editCancelBtn': () => applySelectionChange([], { reason: 'cancel_selection' }),
    '#editTagPickerSummary': () => { openEditTagPicker(); $('#editTagSearch')?.focus?.(); },
    '#editExtractArchivesBtn': () => {
      const selectedArchives = (state.allItems || []).filter(
        item => state.selectedIds.has(item.id) && isBatchExtractableArchiveItem(item),
      );
      if (selectedArchives.length > 0) {
        openBatchArchiveModal({ selectedArchives, artistId: state.currentArtist?.id });
      }
    },
    '#extractArtistArchivesBtn': () => {
      openBatchArchiveModal({ selectedArchives: [], artistId: state.currentArtist?.id });
    },
    '#editDateApplyBtn': () => {
      const value = editDateEnteredValue();
      if (!value) { toast('请先选择要设置的日期', 'error'); return; }
      applyItemDateBatch(value);
    },
    '#editSelectAllBtn': () => {
      const taggable = (state.allItems || []).filter(isTaggableItem);
      const isAllSelected = taggable.length > 0 && state.selectedIds.size >= taggable.length;
      applySelectionChange(
        isAllSelected ? [] : taggable.map(item => item.id),
        { reason: isAllSelected ? 'deselect_all' : 'select_all' },
      );
    },
    '#editApplyBtn': async () => {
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
        const warning = characterSuggestionCoverageWarning([...state.selectedIds], tagNames);
        if (warning && !window.confirm(warning)) return;
        classifyItems([...state.selectedIds], tagIds, 'add');
        return;
      }
      if (isCurrentFolderScopeActive()) {
        classifyFolder(state.activeFolder, tagIds, 'add');
        return;
      }
      toast('请选择作品或文件夹', 'error');
    },
  });

  API.get('/api/capabilities')
    .then(caps => { state.readOnlyMode = Boolean(caps && caps.read_only); renderEditDateControl(); })
    .catch(() => {});
}
