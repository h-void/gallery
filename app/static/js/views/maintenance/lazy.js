// Lazy facade for the maintenance view modules.
//
// Keeps the cold browse boot graph lean: only the 13 cross-boundary functions
// reachable from browse/overlays stay behind cached dynamic `import()` calls.
// `events_maintenance.js` is itself lazy-loaded and imports maintenance
// sub-modules directly.

import {
  createLazyFacade,
  downloadTemplateInputSelector, movePanelScrollTop, restoreMovePanelScroll,
  DOWNLOAD_CALENDAR_OPEN_STORAGE_KEY, readDownloadCalendarOpen, saveDownloadCalendarOpen,
} from './shared.js';
import { $ } from '../../utils.js';
import { getLanguage, ensureTranslations, translateDom } from '../../i18n.js';
import { bindModalDialog } from '../../overlays.js';
import { withBasePath } from '../../base_path.js';

export {
  downloadTemplateInputSelector, movePanelScrollTop, restoreMovePanelScroll,
  DOWNLOAD_CALENDAR_OPEN_STORAGE_KEY, readDownloadCalendarOpen, saveDownloadCalendarOpen,
};

const moduleFacades = new Map();
let maintenanceStylesLoad = null;
let maintenanceStylesDoc = null;
let maintenanceMarkupLoad = null;
let maintenanceMarkupDoc = null;

export function bindMaintenanceGuideDialogIfPresent(doc = typeof document !== 'undefined' ? document : null) {
  const guideDialog = doc?.querySelector?.('#maintenanceGuideDialog');
  if (!guideDialog || guideDialog.dataset?.guideBound === '1') return guideDialog;
  if (guideDialog.dataset) guideDialog.dataset.guideBound = '1';
  const openBtn = doc.querySelector?.('#maintenanceGuideOpenBtn');
  if (openBtn && openBtn.dataset?.guideOpenBound !== '1') {
    if (openBtn.dataset) openBtn.dataset.guideOpenBound = '1';
    openBtn.addEventListener('click', () => {
      if (typeof guideDialog.showModal === 'function') guideDialog.showModal();
    });
  }
  const closeBtn = doc.querySelector?.('#maintenanceGuideCloseBtn');
  if (closeBtn && closeBtn.dataset?.guideCloseBound !== '1') {
    if (closeBtn.dataset) closeBtn.dataset.guideCloseBound = '1';
    closeBtn.addEventListener('click', () => {
      if (guideDialog.open) guideDialog.close();
    });
  }
  bindModalDialog(guideDialog);
  return guideDialog;
}

export function ensureMaintenanceMarkup() {
  const doc = typeof document !== 'undefined' ? document : null;
  if (!doc || !doc.body || typeof doc.createElement !== 'function') {
    return Promise.resolve(false);
  }
  const byId = id => (
    typeof doc.getElementById === 'function' ? doc.getElementById(id) : doc.querySelector?.(`#${id}`)
  );
  const movePanel = $('#movePanel');
  const needsPanel = Boolean(movePanel && movePanel.dataset?.deferHydrate === '1');
  const missingDialogs = ['artistFolderMoveDirectoryDialog', 'errorArtistsDialog', 'maintenanceGuideDialog']
    .filter(id => !byId(id));
  if (!needsPanel && missingDialogs.length === 0) {
    bindMaintenanceGuideDialogIfPresent(doc);
    return Promise.resolve(true);
  }
  if (maintenanceMarkupLoad && maintenanceMarkupDoc === doc) return maintenanceMarkupLoad;
  maintenanceMarkupDoc = doc;
  maintenanceMarkupLoad = import('./template.js').then(async mod => {
    const mountedRoots = [];
    const panel = $('#movePanel');
    if (panel && panel.dataset?.deferHydrate === '1') {
      panel.innerHTML = mod.MAINTENANCE_PANEL_HTML;
      delete panel.dataset.deferHydrate;
      panel.dataset.hydrated = '1';
      mountedRoots.push(panel);
    }
    for (const [id, markup] of Object.entries(mod.MAINTENANCE_DIALOG_MARKUP || {})) {
      if (byId(id) || !markup) continue;
      const tpl = doc.createElement('template');
      tpl.innerHTML = markup;
      const node = tpl.content?.firstElementChild;
      if (node) {
        doc.body.appendChild(node);
        mountedRoots.push(node);
      }
    }
    bindMaintenanceGuideDialogIfPresent(doc);
    if (mountedRoots.length > 0 && getLanguage() === 'en') {
      await ensureTranslations().catch(() => null);
      for (const root of mountedRoots) translateDom(root);
    }
    return true;
  }).catch(err => {
    if (maintenanceMarkupDoc === doc) {
      maintenanceMarkupLoad = null;
      maintenanceMarkupDoc = null;
    }
    throw err;
  });
  return maintenanceMarkupLoad;
}

export async function openMaintenanceGuideDialog() {
  await Promise.all([ensureMaintenanceStyles().catch(() => false), ensureMaintenanceMarkup()]);
  const guideDialog = $('#maintenanceGuideDialog');
  if (guideDialog && typeof guideDialog.showModal === 'function' && !guideDialog.open) {
    guideDialog.showModal();
  }
  return guideDialog;
}

function resolveAssetVersionQuery() {
  if (typeof document === 'undefined' || typeof document.querySelector !== 'function') return '';
  const ref = document.querySelector('link[rel="stylesheet"][href*="/static/styles/views.css"]')
    || document.querySelector('script[src*="/static/js/main.js"]');
  const raw = ref?.getAttribute?.('href') || ref?.getAttribute?.('src') || ref?.href || ref?.src || '';
  const match = String(raw).match(/\?v=([^&#]+)/);
  return match ? `?v=${match[1]}` : '';
}

export function maintenanceStylesHref() {
  return withBasePath(`/static/styles/maintenance.css${resolveAssetVersionQuery()}`);
}

export function ensureMaintenanceStyles() {
  const doc = typeof document !== 'undefined' ? document : null;
  if (!doc || !doc.head || typeof doc.head.appendChild !== 'function' || typeof doc.createElement !== 'function') {
    return Promise.resolve(false);
  }
  if (maintenanceStylesLoad && maintenanceStylesDoc === doc) return maintenanceStylesLoad;
  const existing = doc.querySelector?.('link[rel="stylesheet"][data-maintenance-styles="1"]') || null;
  if (existing && (existing.dataset?.loaded === '1' || existing.sheet)) {
    maintenanceStylesDoc = doc;
    maintenanceStylesLoad = Promise.resolve(true);
    return maintenanceStylesLoad;
  }
  maintenanceStylesDoc = doc;
  maintenanceStylesLoad = new Promise((resolve, reject) => {
    const link = existing || doc.createElement('link');
    link.addEventListener('load', () => {
      if (link.dataset) link.dataset.loaded = '1';
      resolve(true);
    }, { once: true });
    link.addEventListener('error', () => {
      if (maintenanceStylesDoc === doc) {
        maintenanceStylesLoad = null;
        maintenanceStylesDoc = null;
      }
      if (!existing && typeof link.remove === 'function') link.remove();
      reject(new Error('Failed to load maintenance stylesheet'));
    }, { once: true });
    if (!existing) {
      link.rel = 'stylesheet';
      link.href = maintenanceStylesHref();
      link.setAttribute?.('data-maintenance-styles', '1');
      if (link.dataset) link.dataset.maintenanceStyles = '1';
      doc.head.appendChild(link);
    }
  });
  return maintenanceStylesLoad;
}

function moduleFacade(spec) {
  if (!moduleFacades.has(spec)) {
    moduleFacades.set(spec, createLazyFacade(() => Promise.all([
      import(spec),
      ensureMaintenanceStyles().catch(() => false),
      ensureMaintenanceMarkup().catch(() => false),
    ]).then(([mod]) => mod)));
  }
  return moduleFacades.get(spec);
}

const fwd = (spec, name) => moduleFacade(spec).asyncCall(name);

export const loadMoveWorkbench = fwd('./index.js', 'loadMoveWorkbench');
export const refreshActiveMaintenanceView = fwd('./index.js', 'refreshActiveMaintenanceView');
export const startMaintenanceAutoRefresh = fwd('./index.js', 'startMaintenanceAutoRefresh');
export const stopMaintenanceAutoRefresh = fwd('./index.js', 'stopMaintenanceAutoRefresh');
export const setMaintenanceView = fwd('./index.js', 'setMaintenanceView');
export const syncMaintenanceTabsEdge = fwd('./index.js', 'syncMaintenanceTabsEdge');
export const renderHealthSummary = fwd('./overview.js', 'renderHealthSummary');
export const startFullScan = fwd('./overview.js', 'startFullScan');
export const closeErrorArtistsDialog = fwd('./overview.js', 'closeErrorArtistsDialog');
export const closeNamingMigration = fwd('./downloads.js', 'closeNamingMigration');
export const closeDirectoryPicker = fwd('./organize.js', 'closeDirectoryPicker');
export const loadArchiveWorkbench = fwd('./organize.js', 'loadArchiveWorkbench');
export const ensureNetdiskDispatchReady = fwd('./netdisk.js', 'ensureNetdiskDispatchReady');
