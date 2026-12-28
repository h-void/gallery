// Shared modal dialog shell, lifecycle, Escape dismissal stack, and global shortcut guards.

import { state } from './store.js';
import { $, $$, html, rawHtml, buttonIcon } from './utils.js';

let overlayActions = {};
const managedDialogs = new Set();

const DIALOG_CLOSE_ACTION = {
  itemMoveFolderDialog: 'closeItemMoveFolderDialog',
  artistFolderMoveDirectoryDialog: 'closeDirectoryPicker',
  archiveDialog: 'closeArchiveModal',
  batchArchiveDialog: 'closeBatchArchiveModal',
  namingMigrationDialog: 'closeNamingMigration',
  errorArtistsDialog: 'closeErrorArtistsDialog',
};

const POPUP_LAYERS = [
  { isOpen: () => Boolean(state.filterDrawerOpen), action: 'closeFilterDrawer' },
  { isOpen: () => Boolean($('#editTagPicker')?.classList?.contains('open')), action: 'closeEditTagPicker' },
  { isOpen: () => Boolean($('#artistDropdown')?.classList?.contains('open')), action: 'closeArtistDropdown' },
  { isOpen: () => Boolean(state.searchOptionsOpen), action: 'closeSearchOptions' },
  { isOpen: () => Boolean(state.mobileHeaderToolsOpen), action: 'closeMobileHeaderTools' },
];

export function registerOverlayActions(actions = {}) {
  overlayActions = { ...overlayActions, ...actions };
}

export function supportsNativeClosedBy() {
  return typeof HTMLDialogElement !== 'undefined' && 'closedBy' in HTMLDialogElement.prototype;
}

export function restoreFocus(opener) {
  if (!opener || !opener.isConnected || opener.hidden || opener.offsetParent === null) return;
  if (typeof opener.focus === 'function') {
    try { opener.focus({ preventScroll: true }); } catch (_) {}
  }
}

export function dialogCloseButtonHtml(id, label, attrs = '') {
  const idAttr = id ? html` id="${id}"` : '';
  const extra = attrs ? rawHtml(` ${attrs}`) : '';
  return String(html`<button class="btn btn-ghost btn-icon"${idAttr} type="button" aria-label="${label}" title="${label}"${extra}>${rawHtml(buttonIcon('close'))}</button>`);
}

export function dialogFrameHtml({
  titleId,
  title,
  closeId = '',
  closeLabel = '',
  bodyId = '',
  bodyClass = '',
  headClass = '',
  headActionsHtml = '',
  titleExtraHtml = '',
  bodyHtml = '',
  skipI18nTitle = false,
} = {}) {
  const skip = skipI18nTitle ? rawHtml(' data-i18n-skip') : '';
  const titleHtml = html`<h2 id="${titleId}"${skip}>${title}</h2>`;
  const left = titleExtraHtml
    ? html`<div class="${headClass || 'dialog-title-group'}">${titleHtml}${rawHtml(titleExtraHtml)}</div>`
    : titleHtml;
  const closeBtn = closeId ? rawHtml(dialogCloseButtonHtml(closeId, closeLabel)) : '';
  const right = headActionsHtml
    ? html`<div class="p1-dialog-head-actions">${rawHtml(headActionsHtml)}${closeBtn}</div>`
    : closeBtn;
  const headExtra = headClass && !titleExtraHtml ? html` ${headClass}` : '';
  const bodyCls = bodyClass ? `artist-links-dialog-body ${bodyClass}` : 'artist-links-dialog-body';
  const bodyIdAttr = bodyId ? html` id="${bodyId}"` : '';
  return String(html`<div class="artist-links-dialog-head${headExtra}">${left}${right}</div><div class="${bodyCls}"${bodyIdAttr}>${rawHtml(bodyHtml)}</div>`);
}

export function openModalDialog(dialog, { focusSelector = '', opener = undefined } = {}) {
  if (!dialog) return null;
  if (!dialog.open) {
    const active = typeof document !== 'undefined' && document.activeElement instanceof Element
      ? document.activeElement
      : null;
    dialog.__modalOpener = opener !== undefined ? opener : active;
    if (typeof dialog.showModal === 'function') dialog.showModal();
    else dialog.open = true;
  }
  if (focusSelector && typeof dialog.querySelector === 'function') {
    const el = dialog.querySelector(focusSelector);
    if (el && typeof el.focus === 'function') {
      try { el.focus(); } catch (_) {}
    }
  }
  return dialog;
}

export function closeModalDialog(dialog, { restoreOpener = true } = {}) {
  if (!dialog) return;
  if (dialog.open && typeof dialog.close === 'function') {
    dialog.close();
  } else if (dialog.open) {
    dialog.open = false;
  }
  if (restoreOpener) {
    const opener = dialog.__modalOpener || null;
    dialog.__modalOpener = null;
    restoreFocus(opener);
  }
}

// Shared `<dialog>` binding: Escape suppression + drag-safe backdrop light-dismiss.
// Text-selection drags that start inside the dialog and release on the backdrop
// must not close it (`pointerdown` + `pointerup` outside bounding box, falling
// back to backdrop `click` only on minimal headless DOM stubs).
export function bindModalDialog(dialog, { onClose = null, lightDismiss = true } = {}) {
  if (!dialog || dialog.dataset?.modalDialogBound === '1') return dialog;
  if (dialog.dataset) dialog.dataset.modalDialogBound = '1';
  managedDialogs.add(dialog);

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
  dialog.__overlayInvokeClose = invokeClose;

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

export function createDialogShell({
  id,
  className = 'artist-links-dialog',
  titleId = '',
  ariaLabel = '',
  html = '',
  lightDismiss = true,
  onClose = null,
  onInit = null,
  reuseExisting = false,
} = {}) {
  if (typeof document === 'undefined' || !document.body) return null;
  let dialog = reuseExisting && id ? $(`#${id}`) : null;
  if (dialog && dialog.id === id && dialog.isConnected !== false) {
    bindModalDialog(dialog, { onClose, lightDismiss });
    return dialog;
  }
  dialog = document.createElement('dialog');
  if (id) dialog.id = id;
  if (className) dialog.className = className;
  if (titleId) dialog.setAttribute('aria-labelledby', titleId);
  if (ariaLabel) dialog.setAttribute('aria-label', ariaLabel);
  if (html) dialog.innerHTML = String(html);
  bindModalDialog(dialog, { onClose, lightDismiss });
  if (typeof onInit === 'function') onInit(dialog);
  document.body.appendChild(dialog);
  return dialog;
}

function findOpenBySelectors(selectors, fallbackClass) {
  for (const sel of selectors) {
    const dialog = $(sel);
    if (dialog && dialog.open) return dialog;
  }
  return [...$$(fallbackClass)].find(dialog => dialog && dialog.open) || null;
}

function findOpenExtraDialog() {
  for (const dialog of Array.from(managedDialogs)) {
    if (dialog.isConnected === false) {
      managedDialogs.delete(dialog);
      continue;
    }
    if (dialog.open) return dialog;
  }
  if (typeof $$ === 'function') {
    return [...$$('dialog[open]')].find(dialog => dialog && dialog.open !== false) || null;
  }
  return null;
}

function findOpenDialogGroup() {
  const guide = $('#maintenanceGuideDialog');
  if (guide && guide.open) return { dialog: guide, fallback: null };
  const folder = findOpenBySelectors(
    ['#itemMoveFolderDialog', '#artistFolderMoveDirectoryDialog'],
    '.artist-folder-picker-dialog',
  );
  if (folder) return { dialog: folder, fallback: null };
  const links = findOpenBySelectors(
    ['#archiveDialog', '#batchArchiveDialog', '#namingMigrationDialog', '#errorArtistsDialog'],
    '.artist-links-dialog',
  );
  if (links) return { dialog: links, fallback: 'closeArtistLinksDialog' };
  const extra = findOpenExtraDialog();
  return extra ? { dialog: extra, fallback: null } : null;
}

function isLightboxActive() {
  const lb = $('#lightbox');
  return Boolean(lb && lb.style.display === 'flex' && !lb.classList?.contains('is-closing'));
}

export function hasOpenModalDialog() {
  return Boolean(findOpenDialogGroup());
}

// Delete/Backspace and single-letter global shortcuts may fire only when no modal,
// drawer, or popup owns focus. Keeps the exact same overlay set as closeTopmostOverlay.
export function globalDeleteShortcutBlocked() {
  return isLightboxActive() || hasOpenModalDialog() || POPUP_LAYERS.some(layer => layer.isOpen());
}

function dismissDialog(dialog, fallbackAction = null) {
  const actionKey = DIALOG_CLOSE_ACTION[dialog.id];
  if (actionKey && typeof overlayActions[actionKey] === 'function') {
    overlayActions[actionKey](dialog);
  } else if (fallbackAction && typeof overlayActions[fallbackAction] === 'function') {
    overlayActions[fallbackAction](dialog);
  } else if (typeof dialog.__overlayInvokeClose === 'function') {
    dialog.__overlayInvokeClose();
  } else if (typeof dialog.close === 'function') {
    dialog.close();
  }
}

export function closeTopmostOverlay() {
  const top = findOpenDialogGroup();
  if (top) {
    dismissDialog(top.dialog, top.fallback);
    return true;
  }
  if (isLightboxActive()) {
    return Boolean(overlayActions.handleLightboxEscape?.());
  }
  for (const layer of POPUP_LAYERS) {
    if (layer.isOpen()) {
      overlayActions[layer.action]?.();
      return true;
    }
  }
  if (state.editMode || state.selectedIds.size > 0) {
    overlayActions.exitEditMode?.();
    return true;
  }
  return false;
}
