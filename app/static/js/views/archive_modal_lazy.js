// Lazy facade for the archive inspection & batch extraction modal.
// Keeps pure archive-volume helpers synchronous for editbar/grid while
// deferring the ~40 KB modal implementation until first user interaction.

import { createLazyFacade } from './maintenance/shared.js';

const ARCHIVE_VOLUME_SUFFIX_RE = new RegExp(
  '\\.(?:part0*\\d+\\.(?:rar|zip|7z)|tar\\.(?:gz|bz2|xz|zst|lz4)\\.\\d{3,4}'
  + '|(?:7z|zip|rar|tar|gz|bz2|xz)\\.\\d{3,4}|tar\\.(?:gz|bz2|xz|zst|lz4)|[^/.]+)$',
  'i',
);

export function stripArchiveVolumeSuffix(filename) {
  return String(filename || '').replace(ARCHIVE_VOLUME_SUFFIX_RE, '');
}

export function isSecondaryArchiveVolume(filename) {
  const name = String(filename || '').split(/[\\/]/).pop().toLowerCase();
  const partMatch = name.match(/\.part0*(\d+)\.(?:rar|zip|7z)$/);
  if (partMatch) return parseInt(partMatch[1], 10) !== 1;
  const splitMatch = name.match(/\.(?:7z|zip|rar|tar|gz|bz2|xz)\.(\d{3,4})$/);
  if (splitMatch) return parseInt(splitMatch[1], 10) !== 1;
  return /\.(?:z\d{2,}|[r-y]\d{2,})$/.test(name);
}

export function isBatchExtractableArchiveItem(item) {
  if (!item || !(item.media_type === 'archive' || item.is_archive)) return false;
  if (isSecondaryArchiveVolume(item.file_name || item.file_path || '')) return false;
  return typeof item.extractable_archive === 'boolean' ? item.extractable_archive : true;
}

const facade = createLazyFacade(() => import('./archive_modal.js'));

export const registerArchiveModalImpl = facade.register;
export const loadArchiveModal = facade.load;

export const openBatchArchiveModal = facade.asyncCall(
  'openBatchArchiveModal',
  mod => mod.bindBatchArchiveModal(),
);

const {
  openArchiveModal,
  showExtractionProgress,
  hideExtractionProgress,
} = facade.async;

const {
  bindArchiveModal,
  bindBatchArchiveModal,
  closeArchiveModal,
  closeBatchArchiveModal,
} = facade.sync;

const {
  isBatchArchiveExtracting,
  stopBatchArchiveExtraction,
} = facade.syncBool;

export {
  bindArchiveModal,
  bindBatchArchiveModal,
  openArchiveModal,
  closeArchiveModal,
  closeBatchArchiveModal,
  isBatchArchiveExtracting,
  stopBatchArchiveExtraction,
  showExtractionProgress,
  hideExtractionProgress,
};
