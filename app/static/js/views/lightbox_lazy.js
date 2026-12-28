// Lazy facade for the lightbox viewer (~79 KB).
// Defers the full viewer module until first openLightbox() or batch deletion,
// forwarding synchronously whenever lightbox.js is already loaded.

import { createLazyFacade } from './maintenance/shared.js';

export const LIGHTBOX_DOUBLE_CLICK_ZOOM = 2.5;

let videoDiagnosticsPending = false;

const facade = createLazyFacade(() => import('./lightbox.js'), {
  onLoad(mod) {
    if (videoDiagnosticsPending) {
      videoDiagnosticsPending = false;
      mod.bindLightboxVideoDiagnostics?.();
    }
  },
});

export const registerLightboxImpl = facade.register;
export const loadLightboxModule = facade.load;

export function bindLightboxVideoDiagnostics() {
  const impl = facade.get();
  if (impl) impl.bindLightboxVideoDiagnostics();
  else videoDiagnosticsPending = true;
}

const {
  openLightbox,
  onLightboxDelete,
  deleteMediaItem,
} = facade.async;

const {
  closeLightbox,
  moveLightbox,
  onLightboxWheel,
  startLightboxPan,
  moveLightboxPan,
  stopLightboxPan,
  setLightboxZoom,
  toggleLightboxCaption,
  applyLocalMediaDeletion,
} = facade.sync;

// Arrow-style proxy bindings keep the real declarations unique inside lightbox.js.
const {
  closeLightboxInlineEditors,
  consumeLightboxJustPanned,
  handleLightboxEscape,
} = facade.syncBool;

export {
  openLightbox,
  onLightboxDelete,
  deleteMediaItem,
  closeLightbox,
  closeLightboxInlineEditors,
  moveLightbox,
  onLightboxWheel,
  startLightboxPan,
  moveLightboxPan,
  consumeLightboxJustPanned,
  stopLightboxPan,
  setLightboxZoom,
  toggleLightboxCaption,
  handleLightboxEscape,
  applyLocalMediaDeletion,
};
