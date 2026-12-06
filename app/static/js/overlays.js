// Shared modal dialog lifecycle, Escape dismissal stack, and global shortcut guards.

import { state } from './store.js';
import { $, $$ } from './utils.js';

let overlayActions = {
  closeItemMoveFolderDialog: null,
  closeDirectoryPicker: null,
  closeArchiveModal: null,
  closeBatchArchiveModal: null,
  closeNamingMigration: null,
  closeErrorArtistsDialog: null,
  closeArtistLinksDialog: null,
  handleLightboxEscape: null,
  closeFilterDrawer: null,
  closeEditTagPicker: null,
  closeArtistDropdown: null,
  closeSearchOptions: null,
  closeMobileHeaderTools: null,
  exitEditMode: null,
};

export function registerOverlayActions(actions = {}) {
  overlayActions = {...overlayActions, ...actions};
}

export function supportsNativeClosedBy() {
  return typeof HTMLDialogElement !== 'undefined' && 'closedBy' in HTMLDialogElement.prototype;
}

// Shared `<dialog>` binding: Escape suppression + drag-safe backdrop light-dismiss.
// Text-selection drags that start inside the dialog and release on the backdrop
// must not close it (`pointerdown` + `pointerup` outside bounding box, falling
// back to backdrop `click` only on minimal headless DOM stubs).
export function bindModalDialog(dialog, { onClose = null, lightDismiss = true } = {}) {
  if (!dialog || dialog.dataset?.modalDialogBound === '1') return dialog;
  if (dialog.dataset) dialog.dataset.modalDialogBound = '1';

  let closing = false;
  const invokeClose = () => {
    if (closing) return;
    closing = true;
    try {
      if (typeof onClose === 'function') {
        onClose(dialog);
      } else if (dialog.open && typeof dialog.close === 'function') {
        dialog.close();
      }
    } finally {
      closing = false;
    }
  };

  dialog.addEventListener('cancel', e => {
    e.preventDefault();
    invokeClose();
  });

  dialog.addEventListener('close', () => {
    if (!closing && typeof onClose === 'function') {
      closing = true;
      try {
        onClose(dialog);
      } finally {
        closing = false;
      }
    }
  });

  if (lightDismiss) {
    if (supportsNativeClosedBy() && typeof dialog.setAttribute === 'function') {
      dialog.setAttribute('closedby', 'any');
    } else if (typeof dialog.getBoundingClientRect === 'function') {
      let pressedOutside = false;
      const outside = e => {
        const r = dialog.getBoundingClientRect();
        return e.clientX < r.left || e.clientX > r.right || e.clientY < r.top || e.clientY > r.bottom;
      };
      dialog.addEventListener('pointerdown', e => { pressedOutside = outside(e); });
      dialog.addEventListener('pointerup', e => {
        if (pressedOutside && outside(e) && dialog.open) invokeClose();
      });
    } else {
      dialog.addEventListener('click', e => {
        if (e.target === dialog && dialog.open) invokeClose();
      });
    }
  }

  return dialog;
}

function findOpenFolderPickerDialog() {
  for (const sel of ['#itemMoveFolderDialog', '#artistFolderMoveDirectoryDialog']) {
    const dialog = $(sel);
    if (dialog && dialog.open) return dialog;
  }
  return [...$$('.artist-folder-picker-dialog')].find(dialog => dialog && dialog.open) || null;
}

function findOpenArtistLinksDialog() {
  for (const sel of ['#archiveDialog', '#batchArchiveDialog', '#namingMigrationDialog', '#errorArtistsDialog']) {
    const dialog = $(sel);
    if (dialog && dialog.open) return dialog;
  }
  return [...$$('.artist-links-dialog')].find(dialog => dialog && dialog.open) || null;
}

export function hasOpenModalDialog() {
  if ($('#maintenanceGuideDialog')?.open) return true;
  if (findOpenFolderPickerDialog()) return true;
  if (findOpenArtistLinksDialog()) return true;
  if (typeof $$ === 'function') {
    return [...$$('dialog[open]')].some(dialog => dialog && dialog.open !== false);
  }
  return false;
}

// Delete/Backspace and single-letter global shortcuts may fire only when no modal,
// drawer, or popup owns focus. Keeps the exact same overlay set as closeTopmostOverlay.
export function globalDeleteShortcutBlocked() {
  if ($('#lightbox')?.style.display === 'flex' && !$('#lightbox')?.classList?.contains('is-closing')) return true;
  if ($('#maintenanceGuideDialog')?.open) return true;
  if (findOpenFolderPickerDialog()) return true;
  if (findOpenArtistLinksDialog()) return true;
  if (state.filterDrawerOpen) return true;
  if ($('#editTagPicker')?.classList.contains('open')) return true;
  if ($('#artistDropdown')?.classList.contains('open')) return true;
  if (state.searchOptionsOpen) return true;
  if (state.mobileHeaderToolsOpen) return true;
  return false;
}

export function closeTopmostOverlay() {
  const guideDialog = $('#maintenanceGuideDialog');
  if (guideDialog && guideDialog.open) {
    guideDialog.close();
    return true;
  }
  const folderPickerDialog = findOpenFolderPickerDialog();
  if (folderPickerDialog) {
    if (folderPickerDialog.id === 'itemMoveFolderDialog') {
      overlayActions.closeItemMoveFolderDialog?.();
    } else if (folderPickerDialog.id === 'artistFolderMoveDirectoryDialog') {
      overlayActions.closeDirectoryPicker?.();
    } else if (typeof folderPickerDialog.close === 'function') {
      folderPickerDialog.close();
    }
    return true;
  }
  const artistLinksDialog = findOpenArtistLinksDialog();
  if (artistLinksDialog) {
    if (artistLinksDialog.id === 'archiveDialog') {
      overlayActions.closeArchiveModal?.();
    } else if (artistLinksDialog.id === 'batchArchiveDialog') {
      overlayActions.closeBatchArchiveModal?.();
    } else if (artistLinksDialog.id === 'namingMigrationDialog') {
      overlayActions.closeNamingMigration?.();
    } else if (artistLinksDialog.id === 'errorArtistsDialog') {
      overlayActions.closeErrorArtistsDialog?.();
    } else if (overlayActions.closeArtistLinksDialog) {
      overlayActions.closeArtistLinksDialog(artistLinksDialog);
    } else if (typeof artistLinksDialog.close === 'function') {
      artistLinksDialog.close();
    }
    return true;
  }
  if ($('#lightbox')?.style.display === 'flex' && !$('#lightbox')?.classList?.contains('is-closing')) {
    return Boolean(overlayActions.handleLightboxEscape?.());
  }
  if (state.filterDrawerOpen) {
    overlayActions.closeFilterDrawer?.();
    return true;
  }
  if ($('#editTagPicker')?.classList.contains('open')) {
    overlayActions.closeEditTagPicker?.();
    return true;
  }
  if ($('#artistDropdown')?.classList.contains('open')) {
    overlayActions.closeArtistDropdown?.();
    return true;
  }
  if (state.searchOptionsOpen) {
    overlayActions.closeSearchOptions?.();
    return true;
  }
  if (state.mobileHeaderToolsOpen) {
    overlayActions.closeMobileHeaderTools?.();
    return true;
  }
  if (state.editMode || state.selectedIds.size > 0) {
    overlayActions.exitEditMode?.();
    return true;
  }
  return false;
}
