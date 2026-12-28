// Lazy facade for artist links and profile-links dialogs (~38 KB).
// Defers the full links module until an artist is selected, forwarding
// synchronously once links.js is loaded.

import { state } from '../store.js';
import { $ } from '../utils.js';
import { createLazyFacade, setElVal } from './maintenance/shared.js';

let bindLinksPending = false;
let bindProfileLinksPending = false;
let hasPendingAbortSignal = false;
let pendingAbortSignal = undefined;

const facade = createLazyFacade(() => import('./links.js'), {
  onLoad(mod) {
    if (hasPendingAbortSignal) {
      hasPendingAbortSignal = false;
      mod.setArtistLinksAbortSignal?.(pendingAbortSignal);
    }
    if (bindLinksPending) {
      bindLinksPending = false;
      mod.bindArtistLinks?.();
    }
    if (bindProfileLinksPending) {
      bindProfileLinksPending = false;
      mod.bindArtistProfileLinks?.();
    }
  },
});

export const registerLinksImpl = facade.register;
export const loadLinksModule = facade.load;

function syncLauncherHidden() {
  const launcher = $('.artist-links-launcher');
  if (!launcher) return;
  const profileBtn = $('#artistProfileLinksOpenBtn');
  const linksBtn = $('#artistLinksOpenBtn');
  const anyVisible = Boolean((profileBtn && !profileBtn.hidden) || (linksBtn && !linksBtn.hidden));
  launcher.classList.toggle('has-visible-entry', anyVisible);
}

export const bindArtistLinks = () => {
  const impl = facade.get();
  if (impl) impl.bindArtistLinks();
  else bindLinksPending = true;
};

export const bindArtistProfileLinks = () => {
  const impl = facade.get();
  if (impl) impl.bindArtistProfileLinks();
  else bindProfileLinksPending = true;
};

export const setArtistLinksAbortSignal = (signal = undefined) => {
  const impl = facade.get();
  if (impl) {
    impl.setArtistLinksAbortSignal(signal);
    return;
  }
  hasPendingAbortSignal = true;
  pendingAbortSignal = signal || undefined;
};

export const closeArtistLinksDialog = dialog => {
  const impl = facade.get();
  if (impl) return impl.closeArtistLinksDialog(dialog);
  const el = typeof dialog === 'string' ? document.getElementById(dialog) : dialog;
  if (el && el.open && typeof el.close === 'function') el.close();
};

const hideLauncherBtn = (name, sel) => () => {
  const impl = facade.get();
  if (impl) return impl[name]();
  const btn = $(sel);
  if (btn) btn.hidden = true;
  syncLauncherHidden();
};

export const renderArtistLinks = hideLauncherBtn('renderArtistLinks', '#artistLinksOpenBtn');
export const renderArtistProfileLinks = hideLauncherBtn('renderArtistProfileLinks', '#artistProfileLinksOpenBtn');

export const resetArtistLinks = () => {
  const impl = facade.get();
  if (impl) return impl.resetArtistLinks();
  Object.assign(state, {
    artistLinks: null,
    artistLinksLoading: false,
    artistLinksCategory: 'all',
    artistLinksProvider: 'all',
    artistLinksAvailability: 'all',
    artistLinksQuery: '',
  });
  setElVal('#artistLinksSearch', '');
  closeArtistLinksDialog($('#artistLinksDialog'));
  renderArtistLinks();
};

export const resetArtistProfileLinks = () => {
  const impl = facade.get();
  if (impl) return impl.resetArtistProfileLinks();
  Object.assign(state, {
    artistProfileLinks: null,
    artistProfileLinksLoading: false,
    artistArchivePasswords: [],
  });
  setElVal('#artistProfileLinkKind', 'social');
  setElVal('#artistProfileLinkPlatform', '');
  setElVal('#artistProfileLinkUrl', '');
  setElVal('#artistArchivePasswordInput', '');
  closeArtistLinksDialog($('#artistProfileLinksDialog'));
  renderArtistProfileLinks();
};

export const loadArtistLinks = facade.asyncCall('loadArtistLinks');
export const loadArtistProfileLinks = facade.asyncCall('loadArtistProfileLinks');
