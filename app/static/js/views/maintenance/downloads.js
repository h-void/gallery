// Maintenance downloads view: the Pawchive subscription download settings
// (master switch, JDownloader dispatch, auto ingest, interval and file-type
// filters), the per-artist subscription list, manual check/sync actions and event log.
// Calendar/post actions, all-works list, and naming templates/migration live in
// ./downloads_calendar.js, ./downloads_works.js, and ./downloads_naming.js and are
// re-exported here so callers and lazy.js facades keep one entry point.

import { API } from '../../api.js';
import { state, isActionBusy, setActionBusy } from '../../store.js';
import { $, $$, escHtml, formatServerTime, isAbortError, searchableTextMatches } from '../../utils.js';
import { toast, logUiAction } from '../../logging.js';
import { t } from '../../i18n.js';
import { createComboboxController } from '../../combobox.js';
import {
  dayComplete, downloadCalendar, downloadCalendarHtml, downloadCoverageText,
  downloadDayMissing, downloadDayPostsHtml, downloadOpenDay,
} from './downloads_calendar.js';
import { loadDownloadAllWorks, renderDownloadAllWorks } from './downloads_works.js';
import { setHtmlIfChanged, invalidateRenderedHtml } from './index.js';

// Follow the sync round until it finishes. The backend runs it on a background
// task, so the panel polls instead of holding one long request open.
const SYNC_POLL_MS = 2000;
const SYNC_POLL_MAX = 300;

// The log panel is a tail, not a full history: the backend retains 500 rows and
// keeps its own file log, so the panel only needs enough to see the last round.
const DOWNLOAD_LOG_LIMIT = 50;

let downloadSettingsEditRevision = 0;
let downloadSettingsSaveRevision = 0;

export const DOWNLOAD_INTERVAL_HOURS = [1, 3, 6, 12, 24];

// The file-type segments, in panel order. `key` is the settings field
// suffix (`download_${key}`), so render and form-read stay in one place.
export const DOWNLOAD_TYPES = [
  {key: 'images', label: '图片'},
  {key: 'videos', label: '视频'},
  {key: 'audio', label: '音频'},
  {key: 'archives', label: '压缩包'},
  {key: 'others', label: '其他文件'},
  {key: 'content', label: '正文'},
  {key: 'links', label: '外链'},
];

export function downloadTypeSegments() {
  return $$('[data-download-type]');
}

export function downloadTypeEnabled(key) {
  return Boolean(state.downloadSettings?.[`download_${key}`]);
}

export function toggleDownloadType(key) {
  if (!state.downloadSettings) return;
  const field = `download_${key}`;
  state.downloadSettings = {...state.downloadSettings, [field]: !state.downloadSettings[field]};
  markDownloadSettingsDirty();
  renderDownloadTypeSegments();
}

// Flag that the settings form holds unsaved edits. The page auto-refresh
// reloads the whole panel; repopulating the settings controls from the server
// on every tick would silently undo whatever the user just changed, so the
// form is left alone until it is saved.
export function markDownloadSettingsDirty() {
  downloadSettingsEditRevision += 1;
  state.downloadSettingsDirty = true;
}

// The template-input selector map is tiny and must stay eagerly available:
// browse-mode startup wires the variable chips before any maintenance panel
// loads. Its definition lives in shared.js and is re-exported here so existing
// importers keep working unchanged.
import {
  downloadTemplateInputSelector, TEMPLATE_INPUTS,
  DOWNLOAD_CALENDAR_OPEN_STORAGE_KEY, readDownloadCalendarOpen, saveDownloadCalendarOpen,
} from './shared.js';

export {
  downloadTemplateInputSelector,
  DOWNLOAD_CALENDAR_OPEN_STORAGE_KEY, readDownloadCalendarOpen, saveDownloadCalendarOpen,
};

export async function loadDownloadsPanel(options = {}) {
  const render = options.render !== false;
  const settingsSaveRevision = downloadSettingsSaveRevision;
  state.downloadLoading = true;
  try {
    const fetchOptions = options.signal ? {signal: options.signal} : {};
    // Reuse already-loaded library artists and media roots instead of refetching
    // `/api/artists` or `/api/media-roots` when the store already has them.
    if (!state.downloadArtists.length && Array.isArray(state.artists) && state.artists.length) {
      state.downloadArtists = state.artists.filter(row => row && typeof row === 'object');
    }
    if (!state.downloadArtistRoots.length && Array.isArray(state.artistFolderMoveRoots) && state.artistFolderMoveRoots.length) {
      state.downloadArtistRoots = state.artistFolderMoveRoots.slice();
    }

    const needsArtists = !state.downloadArtists.length;
    const needsRoots = !state.downloadArtistRoots.length;
    const needsAllWorks = Boolean(
      state.downloadAllWorks && state.downloadAllWorksRevision !== state.downloadAllWorksLoadedRevision
    );
    if (needsAllWorks) {
      state.downloadAllWorksLoadedRevision = state.downloadAllWorksRevision;
    }

    // Parallelize settings, subscriptions, events, status, and any uncached
    // artist/root lookups in one wave. Events and status settle independently
    // so their failure never blanks settings or subscriptions.
    const corePromise = Promise.all([
      API.get('/api/pawchive/settings', fetchOptions),
      API.get('/api/pawchive/subscriptions', fetchOptions),
    ]);
    const eventsPromise = API.get(
      '/api/pawchive/events?limit=' + DOWNLOAD_LOG_LIMIT,
      fetchOptions
    ).then(result => ({ok: true, result}), error => ({ok: false, error}));
    const statusPromise = API.get('/api/pawchive/status', fetchOptions)
      .then(result => ({ok: true, result}), error => ({ok: false, error}));
    const artistsPromise = needsArtists ? loadDownloadArtists(fetchOptions) : Promise.resolve();
    const rootsPromise = needsRoots ? loadDownloadArtistRoots(fetchOptions) : Promise.resolve();
    const worksPromise = needsAllWorks
      ? loadDownloadAllWorks({signal: options.signal}).catch(e => {
          if (isAbortError(e)) throw e;
        })
      : Promise.resolve();

    const [[settingsResult, subscriptionsResult], eventsOutcome, statusOutcome] = await Promise.all([
      corePromise,
      eventsPromise,
      statusPromise,
      artistsPromise,
      rootsPromise,
      worksPromise,
    ]);

    // Keep the user's unsaved edits instead of overwriting them with the
    // server copy; the form re-reads the server once the save clears the flag.
    if (!state.downloadSettingsDirty && !isActionBusy('downloadSettingsSave')
      && settingsSaveRevision === downloadSettingsSaveRevision) {
      state.downloadSettings = settingsResult?.settings || null;
    }
    state.downloadDefaults = settingsResult?.defaults || null;
    state.downloadSubscriptions = Array.isArray(subscriptionsResult?.subscriptions)
      ? subscriptionsResult.subscriptions
      : [];

    if (eventsOutcome.ok) {
      state.downloadEvents = Array.isArray(eventsOutcome.result?.events) ? eventsOutcome.result.events : [];
    } else if (isAbortError(eventsOutcome.error)) {
      throw eventsOutcome.error;
    } else {
      state.downloadEvents = [];
    }

    if (statusOutcome.ok) {
      applySyncStatus(statusOutcome.result?.status || null, {render: false});
    } else if (isAbortError(statusOutcome.error)) {
      throw statusOutcome.error;
    }
  } catch (error) {
    if (isAbortError(error)) throw error;
    state.downloadSubscriptions = [];
    state.downloadEvents = [];
    toast('读取下载设置失败：' + (error.message || error), 'error');
  } finally {
    state.downloadLoading = false;
    if (render) {
      renderDownloadsPanel();
    }
  }
}

async function loadDownloadArtists(fetchOptions) {
  try {
    const artists = await API.get('/api/artists', fetchOptions);
    state.downloadArtists = Array.isArray(artists)
      ? artists.filter(row => row && typeof row === 'object')
      : [];
  } catch (e) {
    if (isAbortError(e)) throw e;
    state.downloadArtists = [];
  }
}

async function loadDownloadArtistRoots(fetchOptions) {
  try {
    const result = await API.get('/api/media-roots', fetchOptions);
    state.downloadArtistRoots = Array.isArray(result?.roots) ? result.roots : [];
  } catch (e) {
    if (isAbortError(e)) throw e;
    state.downloadArtistRoots = [];
  }
}

function downloadArtistRoot() {
  const roots = Array.isArray(state.downloadArtistRoots) ? state.downloadArtistRoots : [];
  return roots.find(root => Number(root.index) === Number(state.downloadArtistRootIndex)) || roots[0] || null;
}

function downloadArtistRootPath() {
  const root = downloadArtistRoot();
  return String(root?.label || root?.path || '').replace(/\/+$/, '');
}

export function downloadArtistParentLocation() {
  const parent = String(state.downloadArtistParentPath || '').replace(/^\/+|\/+$/g, '');
  return [downloadArtistRootPath(), parent].filter(Boolean).join('/');
}

// The folder a new subscription binds to: the picked media root, the parent
// directory picked inside it, and the name typed in the artist box. Without a
// root list this degrades to `parent/name`, and with nothing picked at all to
// the bare name — which the backend resolves against its first media root.
export function downloadArtistNewFolderPath(name) {
  const trimmed = String(name || '').trim();
  if (!trimmed) return '';
  return [downloadArtistParentLocation(), trimmed].filter(Boolean).join('/');
}

// Resolve whether the subscription form currently targets an existing library
// artist — either picked from the listbox or uniquely matched by exact name
// (unless the user explicitly chose the create-new row).
export function boundDownloadArtist() {
  const select = $('#downloadSubscriptionArtistSelect');
  const input = $('#downloadSubscriptionArtistInput');
  if (select?.dataset?.createNew === '1') return null;
  const rows = downloadArtistRows();
  const picked = String(select?.value || '').trim();
  if (picked) {
    return rows.find(row => String(row.path) === picked) || null;
  }
  const typed = String(input?.value || '').trim();
  if (!typed) return null;
  const typedLower = typed.toLowerCase();
  const exact = rows.filter(row => {
    const name = String(row.name || '').trim().toLowerCase();
    const path = String(row.path || '').trim();
    return name === typedLower || path === typed;
  });
  return exact.length === 1 ? exact[0] : null;
}

// The picker's root select and the chosen parent. Rendered with the panel so a
// reloaded page does not lose which root the browser will walk, and disabled
// with the bound artist's own path whenever an existing artist is targeted.
export function renderDownloadArtistFolder() {
  const folderField = $('#downloadSubscriptionFolderField');
  const folderLabel = $('#downloadSubscriptionFolderLabel');
  const rootSelect = $('#downloadSubscriptionRoot');
  const parentOutput = $('#downloadSubscriptionFolderParent');
  const browseButton = $('#downloadSubscriptionFolderBrowseBtn');
  const roots = Array.isArray(state.downloadArtistRoots) ? state.downloadArtistRoots : [];
  const bound = boundDownloadArtist();
  if (!roots.some(root => Number(root.index) === Number(state.downloadArtistRootIndex))) {
    state.downloadArtistRootIndex = roots.length ? Number(roots[0].index) : 0;
  }
  if (folderField) {
    folderField.classList.toggle('is-bound', Boolean(bound));
  }
  if (folderLabel) {
    folderLabel.textContent = bound ? t('已有画师目录') : t('新建位置');
  }
  if (rootSelect) {
    const nextHtml = roots.map(root => (
      `<option value="${Number(root.index)}">${escHtml(root.label || root.path || t('目录 {index}', {index: +root.index + 1}))}</option>`
    )).join('');
    setHtmlIfChanged(rootSelect, nextHtml);
    const nextVal = String(state.downloadArtistRootIndex);
    if (rootSelect.value !== nextVal) rootSelect.value = nextVal;
    rootSelect.disabled = Boolean(bound) || !roots.length;
    rootSelect.hidden = Boolean(bound);
  }
  if (browseButton) {
    browseButton.disabled = Boolean(bound) || !roots.length;
    browseButton.hidden = Boolean(bound);
  }
  if (parentOutput) {
    if (bound) {
      const boundPath = String(bound.path || '');
      parentOutput.textContent = boundPath;
      parentOutput.title = boundPath;
      parentOutput.setAttribute('data-i18n-skip', '');
    } else if (state.downloadArtistParentPath) {
      parentOutput.textContent = state.downloadArtistParentPath;
      // The field is one line in a narrow column, so the full path is also on the
      // element: an ellipsised parent is still readable on hover.
      parentOutput.title = state.downloadArtistParentPath;
      parentOutput.setAttribute('data-i18n-skip', '');
    } else {
      const rootLabel = t('根目录');
      parentOutput.textContent = rootLabel;
      parentOutput.title = rootLabel;
      parentOutput.removeAttribute('data-i18n-skip');
    }
  }
}

export function downloadArtistRows() {
  const artists = Array.isArray(state.downloadArtists) ? state.downloadArtists : [];
  return artists.filter(artist => artist && artist.path);
}

// The artist picker is a searchable combobox, not a native select: the library
// can hold hundreds of artists, and a dropdown nobody can filter is why the
// binding step felt broken. The visible input is both the search box and the
// name of a folder the library does not have yet; the hidden input carries the
// chosen path (empty means "按作者 ID 新建目录").
function downloadArtistQuery() {
  return String($('#downloadSubscriptionArtistInput')?.value || '').trim().toLowerCase();
}

function matchingDownloadArtists(limit = 500) {
  const query = downloadArtistQuery();
  const rows = downloadArtistRows();
  if (!query) return limit ? rows.slice(0, limit) : rows;
  return rows
    .filter(artist => searchableTextMatches(
      query,
      artist.name,
      artist.path,
      artist.id,
      artist.search_text,
    ))
    .slice(0, limit || rows.length);
}

export function renderDownloadArtistCombo() {
  const input = $('#downloadSubscriptionArtistInput');
  const select = $('#downloadSubscriptionArtistSelect');
  const listbox = $('#downloadSubscriptionArtistListbox');
  if (!input || !select || !listbox) return;
  const matches = matchingDownloadArtists();
  const bound = boundDownloadArtist();
  // The current pick stays visible even when the query no longer matches it.
  const picked = String(select.value || '');
  const activePath = bound ? String(bound.path || '') : picked;
  if (picked && !matches.some(artist => String(artist.path) === picked)) {
    const artist = downloadArtistRows().find(row => String(row.path) === picked);
    if (artist) matches.unshift(artist);
  }
  const query = String(input.value || '').trim();
  // The first row is the only way to bind a folder the library does not have
  // yet. Text in the box names that folder, so the row carries the full target
  // (picked media root + picked parent + name) as its value; an empty box keeps
  // the author-ID default. Typing and then adding without picking therefore
  // creates the folder the user named, in the place the user picked, instead of
  // silently falling back to the numeric source id under the first root.
  const createValue = downloadArtistNewFolderPath(query);
  const createLabel = query ? `${t('新建目录“{query}”', {query: query})}` : t('按作者 ID 新建目录');
  listbox.innerHTML = `<li role="option" data-download-artist-create="1" data-download-artist-value="${escHtml(createValue)}" class="create-new">${escHtml(createLabel)}</li>`
    + matches.map(artist => {
      const name = String(artist.name || '');
      const path = String(artist.path || '');
      const selected = activePath === path ? ' active' : '';
      return `<li role="option" data-i18n-skip data-download-artist-value="${escHtml(path)}" class="${selected}" title="${escHtml(path)}">${escHtml(name)}</li>`;
    }).join('');
  downloadArtistCombo.reset();
}

export function openDownloadArtistCombo() {
  const input = $('#downloadSubscriptionArtistInput');
  const listbox = $('#downloadSubscriptionArtistListbox');
  if (!input || !listbox) return;
  renderDownloadArtistCombo();
  listbox.hidden = false;
  input.setAttribute('aria-expanded', 'true');
}

export function closeDownloadArtistCombo() {
  const input = $('#downloadSubscriptionArtistInput');
  const listbox = $('#downloadSubscriptionArtistListbox');
  if (!input || !listbox) return;
  downloadArtistCombo.reset();
  listbox.hidden = true;
  input.setAttribute('aria-expanded', 'false');
}

const downloadArtistCombo = createComboboxController({
  getInput: () => $('#downloadSubscriptionArtistInput'),
  getListbox: () => $('#downloadSubscriptionArtistListbox'),
  getOptions: () => {
    const listbox = $('#downloadSubscriptionArtistListbox');
    return listbox ? Array.from(listbox.querySelectorAll('[data-download-artist-value]')) : [];
  },
  isOpen: () => {
    const listbox = $('#downloadSubscriptionArtistListbox');
    return Boolean(listbox && !listbox.hidden);
  },
  open: openDownloadArtistCombo,
  close: closeDownloadArtistCombo,
  onSelect: option => {
    pickDownloadArtist(option.dataset.downloadArtistValue, {
      createNew: option.dataset.downloadArtistCreate === '1',
    });
    renderDownloadArtistCombo();
  },
  idPrefix: 'download-artist-option-',
});

export function moveDownloadArtistComboActive(step) {
  return downloadArtistCombo.move(step);
}

export function selectActiveDownloadArtistCombo() {
  const listbox = $('#downloadSubscriptionArtistListbox');
  if (!listbox || listbox.hidden) return false;
  return downloadArtistCombo.selectActive();
}

export function pickDownloadArtist(value, options = {}) {
  const select = $('#downloadSubscriptionArtistSelect');
  const input = $('#downloadSubscriptionArtistInput');
  if (!select || !input) return;
  const createNew = Boolean(options?.createNew);
  if (createNew) {
    // Keep the hidden path empty when the user chooses the create-new row so
    // subsequent edits to root/parent in 新建位置 always recompute freshly.
    select.value = '';
    if (select.dataset) select.dataset.createNew = '1';
  } else {
    const path = String(value || '');
    select.value = path;
    if (select.dataset) delete select.dataset.createNew;
    if (path) {
      const artist = downloadArtistRows().find(row => String(row.path) === path);
      // Echo the chosen artist's name so the box reads as a selection, not a query.
      if (artist) input.value = String(artist.name || path);
    }
  }
  closeDownloadArtistCombo();
  renderDownloadArtistFolder();
}

function renderDownloadTypeSegments() {
  const settings = state.downloadSettings;
  for (const button of downloadTypeSegments()) {
    const key = button.dataset.downloadType;
    const enabled = Boolean(settings?.[`download_${key}`]);
    button.classList.toggle('active', enabled);
    button.setAttribute('aria-checked', enabled ? 'true' : 'false');
  }
}

function applySyncStatus(status, options = {}) {
  state.downloadSyncStatus = status;
  if (options.render !== false) renderDownloadSyncStatus();
  if (status && status.running) startDownloadSyncPolling();
}

export function renderDownloadsPanel() {
  const settings = state.downloadSettings;
  // Not gated on `downloadLoading`: the auto-refresh would grey the whole form
  // and re-enable it every tick. Unsaved edits are protected by the dirty flag
  // instead, so a background read must not disable anything.
  const disabled = !settings;
  // Unsaved edits win over the fetched values: this runs on every page
  // auto-refresh, and repopulating here is what would silently undo a change
  // the user has not saved yet.
  if (!state.downloadSettingsDirty) {
    const enabledToggle = $('#downloadEnabledToggle');
    if (enabledToggle) enabledToggle.checked = Boolean(settings?.enabled);
    const jdownloaderToggle = $('#downloadJdownloaderToggle');
    if (jdownloaderToggle) jdownloaderToggle.checked = Boolean(settings?.auto_netdisk);
    const autoIngestToggle = $('#downloadAutoIngestToggle');
    if (autoIngestToggle) autoIngestToggle.checked = Boolean(settings?.auto_ingest);
    const intervalSelect = $('#downloadIntervalSelect');
    if (intervalSelect && settings) intervalSelect.value = String(settings.interval_hours);
    renderDownloadTypeSegments();

    const folderInput = $('#downloadFolderTemplateInput');
    if (folderInput && settings) folderInput.value = String(settings.folder_template || '');
    const imageInput = $('#downloadImageTemplateInput');
    if (imageInput && settings) imageInput.value = String(settings.image_template || '');
    const attachmentInput = $('#downloadAttachmentTemplateInput');
    if (attachmentInput && settings) attachmentInput.value = String(settings.attachment_template || '');
  }

  for (const selector of Object.values(TEMPLATE_INPUTS)) {
    const input = $(selector);
    if (input) input.disabled = disabled;
  }
  const saveBtn = $('#downloadSettingsSaveBtn');
  if (saveBtn) saveBtn.disabled = disabled || isActionBusy('downloadSettingsSave');
  const resetBtn = $('#downloadTemplateResetBtn');
  if (resetBtn) resetBtn.disabled = disabled;

  renderDownloadArtistFolder();
  renderDownloadSubscriptions();
  renderDownloadLog();
  renderDownloadSyncStatus();
  renderDownloadAllWorks();
}

export const SUBSCRIPTION_FOLD_THRESHOLD = 5;
export const DOWNLOAD_LOG_FOLD_THRESHOLD = 5;

export function isSubscriptionComplete(row) {
  const coverage = Array.isArray(row?.coverage) ? row.coverage : [];
  if (!coverage.length) return false;
  const days = coverage.filter(day => day && day.day && Number(day.total_posts || 0) > 0);
  if (!days.length) return false;
  return days.every(day => dayComplete(day));
}

export function isSubscriptionMissing(row) {
  if (row?.last_error) return true;
  const coverage = Array.isArray(row?.coverage) ? row.coverage : [];
  return coverage.some(day => day && day.day && downloadDayMissing(day) > 0);
}

export function setDownloadSubscriptionFilter(filter) {
  state.downloadSubscriptionFilter = ['missing', 'complete', 'disabled'].includes(filter) ? filter : 'all';
  state.downloadSubscriptionsExpanded = false;
  renderDownloadSubscriptions();
}

export function toggleDownloadSubscriptionsFold() {
  state.downloadSubscriptionsExpanded = !state.downloadSubscriptionsExpanded;
  renderDownloadSubscriptions();
}

export function hydrateLazySubscriptionCalendar(detailsEl) {
  if (!detailsEl || !detailsEl.open || detailsEl.dataset?.calendarLazy !== '1') return;
  const item = detailsEl.closest?.('[data-download-subscription]');
  const subId = Number(item?.dataset?.downloadSubscription);
  if (!Number.isFinite(subId)) return;
  const row = (Array.isArray(state.downloadSubscriptions) ? state.downloadSubscriptions : [])
    .find(entry => Number(entry?.id) === subId);
  if (!row) return;
  const calHtml = downloadCalendarHtml(row.coverage, subId);
  delete detailsEl.dataset.calendarLazy;
  if (calHtml && typeof detailsEl.insertAdjacentHTML === 'function') {
    detailsEl.insertAdjacentHTML('beforeend', calHtml);
    invalidateRenderedHtml($('#downloadSubscriptionList'));
  }
}

function subscriptionCalendarDefaultOpen(totalSubscriptions) {
  return totalSubscriptions <= SUBSCRIPTION_FOLD_THRESHOLD;
}

function subscriptionCalendarIsOpen(rowId, totalSubscriptions) {
  const id = Number(rowId);
  if (Boolean(state.downloadOpenDay && Number(state.downloadOpenDay.subscriptionId) === id)) {
    return true;
  }
  if (state.downloadCalendarOpen && typeof state.downloadCalendarOpen[id] === 'boolean') {
    return state.downloadCalendarOpen[id];
  }
  return subscriptionCalendarDefaultOpen(totalSubscriptions);
}

export function toggleAllSubscriptionCalendars() {
  const subscriptions = Array.isArray(state.downloadSubscriptions) ? state.downloadSubscriptions : [];
  const withCal = subscriptions.filter(row => downloadCalendar(row?.coverage).activeDays > 0);
  if (!withCal.length) return;
  const allOpen = withCal.every(row => subscriptionCalendarIsOpen(row.id, subscriptions.length));
  const nextOpen = !allOpen;
  if (!state.downloadCalendarOpen) state.downloadCalendarOpen = {};
  for (const row of withCal) {
    const id = Number(row.id);
    if (Number.isFinite(id)) {
      saveDownloadCalendarOpen(id, nextOpen);
    }
  }
  invalidateRenderedHtml($('#downloadSubscriptionList'));
  renderDownloadSubscriptions({preserveDomOpen: false});
}

export function toggleDownloadLogFold() {
  state.downloadLogExpanded = !state.downloadLogExpanded;
  renderDownloadLog();
}

function subscriptionArtistSearchLookup() {
  const byId = new Map();
  const byName = new Map();
  const sources = [
    ...(Array.isArray(state.downloadArtists) ? state.downloadArtists : []),
    ...(Array.isArray(state.artists) ? state.artists : []),
  ];
  for (const artist of sources) {
    if (!artist || !artist.search_text) continue;
    if (artist.id != null && !byId.has(Number(artist.id))) {
      byId.set(Number(artist.id), artist.search_text);
    }
    if (artist.name && !byName.has(String(artist.name))) {
      byName.set(String(artist.name), artist.search_text);
    }
  }
  return {byId, byName};
}

export function renderDownloadSubscriptions(options = {}) {
  const {preserveDomOpen = true} = options || {};
  const list = $('#downloadSubscriptionList');
  const count = $('#downloadSubscriptionCount');
  const foldWrap = $('#downloadSubscriptionsFoldWrap');
  const foldBtn = $('#downloadSubscriptionsFoldBtn');
  const calBtn = $('#downloadSubscriptionCalendarsBtn');
  const subscriptions = Array.isArray(state.downloadSubscriptions) ? state.downloadSubscriptions : [];

  const searchInput = $('#downloadSubscriptionSearch');
  const searchQuery = String(searchInput?.value ?? state.downloadSubscriptionSearch ?? '').trim();
  const currentFilter = ['missing', 'complete', 'disabled'].includes(state.downloadSubscriptionFilter)
    ? state.downloadSubscriptionFilter
    : 'all';

  let searchedSubs = subscriptions;
  if (searchQuery) {
    const {byId, byName} = subscriptionArtistSearchLookup();
    searchedSubs = subscriptions.filter(row => {
      const pinyin = (row?.artist_id != null && byId.get(Number(row.artist_id)))
        || (row?.artist_name && byName.get(String(row.artist_name)))
        || '';
      return searchableTextMatches(
        searchQuery,
        row.artist_name,
        row.user_id,
        row.target_dir,
        row.target_folder,
        row.service,
        pinyin,
      );
    });
  }

  const filterCounts = {
    all: searchedSubs.length,
    missing: searchedSubs.filter(isSubscriptionMissing).length,
    complete: searchedSubs.filter(row => isSubscriptionComplete(row) && !row.last_error).length,
    disabled: searchedSubs.filter(row => row.enabled === false).length,
  };
  const countAll = $('#downloadSubscriptionCountAll');
  if (countAll) countAll.textContent = filterCounts.all ? `（${filterCounts.all}）` : '';
  const countMissing = $('#downloadSubscriptionCountMissing');
  if (countMissing) countMissing.textContent = filterCounts.missing ? `（${filterCounts.missing}）` : '';
  const countComplete = $('#downloadSubscriptionCountComplete');
  if (countComplete) countComplete.textContent = filterCounts.complete ? `（${filterCounts.complete}）` : '';
  const countDisabled = $('#downloadSubscriptionCountDisabled');
  if (countDisabled) countDisabled.textContent = filterCounts.disabled ? `（${filterCounts.disabled}）` : '';

  if (typeof $$ === 'function') {
    const filterBtns = $$('#downloadSubscriptionTags [data-download-subscription-filter]');
    if (filterBtns) {
      filterBtns.forEach(btn => {
        const active = btn.dataset.downloadSubscriptionFilter === currentFilter;
        btn.classList.toggle('active', active);
        btn.setAttribute?.('aria-pressed', active ? 'true' : 'false');
      });
    }
  }

  let visibleSubs = searchedSubs;
  if (currentFilter === 'missing') {
    visibleSubs = searchedSubs.filter(isSubscriptionMissing);
  } else if (currentFilter === 'complete') {
    visibleSubs = searchedSubs.filter(row => isSubscriptionComplete(row) && !row.last_error);
  } else if (currentFilter === 'disabled') {
    visibleSubs = searchedSubs.filter(row => row.enabled === false);
  }

  if (count) {
    if (!subscriptions.length) {
      count.textContent = '';
    } else if (searchQuery || currentFilter !== 'all') {
      count.textContent = `${t('找到 {visibleSubs} / 共 {subscriptions} 个订阅', {visibleSubs: visibleSubs.length, subscriptions: subscriptions.length})}`;
    } else {
      count.textContent = `${t('共 {subscriptions} 个订阅', {subscriptions: subscriptions.length})}`;
    }
  }

  if (!list) return;
  if (state.downloadLoading && !subscriptions.length) {
    setHtmlIfChanged(list, '<div class="move-empty small">读取订阅中</div>');
    if (foldWrap) foldWrap.hidden = true;
    if (calBtn) calBtn.hidden = true;
    return;
  }
  if (!subscriptions.length) {
    setHtmlIfChanged(list, '<div class="move-empty small">还没有订阅。粘贴画师主页链接即可添加</div>');
    if (foldWrap) foldWrap.hidden = true;
    if (calBtn) calBtn.hidden = true;
    return;
  }
  if (!visibleSubs.length) {
    setHtmlIfChanged(list, '<div class="move-empty small">未找到匹配的画师订阅</div>');
    if (foldWrap) foldWrap.hidden = true;
    if (calBtn) calBtn.hidden = true;
    return;
  }

  // Initialize state.downloadCalendarOpen from localStorage if empty
  if (!state.downloadCalendarOpen || Object.keys(state.downloadCalendarOpen).length === 0) {
    const saved = readDownloadCalendarOpen();
    if (saved && typeof saved === 'object') {
      state.downloadCalendarOpen = {...saved};
    }
  }

  // Preserve manually toggled calendar details states across background re-renders,
  // unless an explicit batch toggle just updated `state.downloadCalendarOpen`.
  if (preserveDomOpen && typeof list.querySelectorAll === 'function') {
    const existingItems = list.querySelectorAll('.download-subscription-item[data-download-subscription]');
    for (const item of existingItems) {
      const subId = Number(item.dataset?.downloadSubscription);
      const details = typeof item.querySelector === 'function'
        ? item.querySelector('.download-subscription-calendar-details')
        : null;
      if (details && Number.isFinite(subId)) {
        if (!state.downloadCalendarOpen) state.downloadCalendarOpen = {};
        state.downloadCalendarOpen[subId] = Boolean(details.open);
      }
    }
  }

  const shouldFold = !searchQuery
    && currentFilter === 'all'
    && visibleSubs.length > SUBSCRIPTION_FOLD_THRESHOLD;
  const isExpanded = Boolean(state.downloadSubscriptionsExpanded);
  let renderedSubs = visibleSubs;
  if (shouldFold && !isExpanded) {
    renderedSubs = visibleSubs.slice(0, SUBSCRIPTION_FOLD_THRESHOLD);
    const openSubId = state.downloadOpenDay ? Number(state.downloadOpenDay.subscriptionId) : null;
    if (openSubId != null && !renderedSubs.some(row => Number(row.id) === openSubId)) {
      const openRow = visibleSubs.find(row => Number(row.id) === openSubId);
      if (openRow) renderedSubs = [...renderedSubs, openRow];
    }
  }

  if (foldWrap && foldBtn) {
    if (shouldFold) {
      foldWrap.hidden = false;
      const hiddenCount = Math.max(0, visibleSubs.length - (isExpanded ? SUBSCRIPTION_FOLD_THRESHOLD : renderedSubs.length));
      foldBtn.setAttribute('aria-expanded', isExpanded ? 'true' : 'false');
      foldBtn.textContent = isExpanded
        ? t('收起')
        : `${t('展开剩余 {hiddenCount} 个订阅', {hiddenCount})}`;
    } else {
      foldWrap.hidden = true;
    }
  }

  const totalSubscriptions = subscriptions.length;
  const subsWithCalendar = subscriptions.filter(row => downloadCalendar(row.coverage).activeDays > 0);
  if (calBtn) {
    if (subsWithCalendar.length > 0) {
      const allOpen = subsWithCalendar.every(row => subscriptionCalendarIsOpen(row.id, totalSubscriptions));
      calBtn.hidden = false;
      calBtn.setAttribute('aria-expanded', allOpen ? 'true' : 'false');
      calBtn.textContent = allOpen ? t('收起日历') : t('展开日历');
    } else {
      calBtn.hidden = true;
    }
  }

  setHtmlIfChanged(list, renderedSubs.map(row => {
    const id = Number(row.id);
    // One round runs at a time across the whole panel, so a running round
    // disables every per-artist action: offering one would only get a 409.
    const roundBusy = isActionBusy('downloadSubscriptionRound', id)
      || Boolean(state.downloadSyncStatus?.running);
    const name = String(row.artist_name || row.user_id || '');
    const service = String(row.service || '');
    const target = String(row.target_dir || '');
    const since = row.since_date ? String(row.since_date) : t('不限');
    const lastSync = row.last_discovery_at ? t(formatServerTime(row.last_discovery_at)) : t('尚未同步');
    const error = row.last_error ? String(row.last_error) : '';
    const coverage = downloadCoverageText(row.coverage);
    const isOpen = subscriptionCalendarIsOpen(id, totalSubscriptions);
    const dayPostsHtml = downloadDayPostsHtml(id);
    let calendarDetails = '';
    if (isOpen || totalSubscriptions <= SUBSCRIPTION_FOLD_THRESHOLD) {
      const calendarHtml = downloadCalendarHtml(row.coverage, id);
      if (calendarHtml) {
        calendarDetails = `
      <details class="download-subscription-calendar-details" ${isOpen ? 'open' : ''}>
        <summary class="download-subscription-calendar-summary">
          <span>作品日历</span>
        </summary>
        ${calendarHtml}
      </details>`;
      }
    } else if (downloadCalendar(row.coverage).activeDays > 0) {
      calendarDetails = `
      <details class="download-subscription-calendar-details" data-calendar-lazy="1">
        <summary class="download-subscription-calendar-summary">
          <span>作品日历</span>
        </summary>
      </details>`;
    }
    return `
      <div class="download-subscription-item" data-download-subscription="${id}">
        <div class="download-subscription-main">
          <div class="download-subscription-title" data-i18n-skip>${escHtml(name)}</div>
          <div class="download-subscription-meta">${t('{escHtml} \u00b7 {escHtml2} \u00b7 起始 {escHtml3} \u00b7 上次同步 {escHtml4}', {escHtml: escHtml(service), escHtml2: escHtml(String(row.user_id || '')), escHtml3: escHtml(since), escHtml4: escHtml(lastSync)})}</div>
          <div class="download-subscription-path" data-i18n-skip title="${escHtml(target)}">${escHtml(target)}</div>
          ${coverage ? `<div class="download-subscription-coverage">${escHtml(coverage)}</div>` : ''}
          ${calendarDetails}
          ${dayPostsHtml}
          ${error ? `<div class="download-subscription-error">${escHtml(error)}</div>` : ''}
        </div>
        <div class="download-subscription-item-actions">
          <label class="download-subscription-mode" title="${t('自动：由轮次按已有记录补缺；手动：从全部作品里自己选着下')}">
            <span>模式</span>
            <select data-download-subscription-mode="${id}">
              <option value="manual" ${String(row.mode || 'manual') === 'manual' ? 'selected' : ''}>手动</option>
              <option value="auto" ${String(row.mode || 'manual') === 'auto' ? 'selected' : ''}>自动</option>
            </select>
          </label>
          <label class="maintenance-auto-toggle" title="${t('停用后不再检查这个画师的新作品')}">
            <input type="checkbox" data-download-subscription-toggle="${id}" ${row.enabled ? 'checked' : ''}>
            <span>启用</span>
          </label>
          <button class="btn btn-ghost" type="button" data-download-subscription-check="${id}" ${roundBusy ? 'disabled' : ''} title="${t('只发现这个画师的新作品并重算每天的缺失，不下载文件')}">检查缺失</button>
          <button class="btn btn-ghost" type="button" data-download-subscription-reconcile="${id}" ${roundBusy ? 'disabled' : ''} title="${t('只读取这个画师的本地目录与账本，重算每篇作品的状态')}">核对本地</button>
          <button class="btn btn-danger" type="button" data-download-subscription-delete="${id}">删除</button>
        </div>
      </div>`;
  }).join(''));
}

// The event's artist, or '' for a round-level line. Kept separate from the
// message so the row can join the two with an escaped middle-dot entity: this
// codebase writes that separator as an entity to avoid mojibake, and a value
// that goes through `escHtml` would carry a literal entity through as text.
export function downloadEventWho(event) {
  return String(event?.artist_name || '').trim();
}

// `发现 3 个帖子，2 天待补（2026-09-11 缺 3 个）`
export function downloadEventText(event) {
  const message = t(String(event?.message || '').trim());
  const detail = t(String(event?.detail || '').trim());
  return detail ? t('{message}（{detail}）', {message, detail}) : message;
}

// Seconds-resolution stamp for the log rows: these are all within the last few
// rounds, so the date alone would waste the column.
export function formatDownloadEventTime(value) {
  const date = new Date(String(value || ''));
  if (Number.isNaN(date.getTime())) return '';
  const pad = part => String(part).padStart(2, '0');
  return `${pad(date.getMonth() + 1)}-${pad(date.getDate())} ${pad(date.getHours())}:${pad(date.getMinutes())}`;
}

function renderDownloadLog() {
  const list = $('#downloadLogList');
  const foldWrap = $('#downloadLogFoldWrap');
  const foldBtn = $('#downloadLogFoldBtn');
  if (!list) return;
  const events = Array.isArray(state.downloadEvents) ? state.downloadEvents : [];
  if (state.downloadLoading && !events.length) {
    setHtmlIfChanged(list, '<div class="move-empty small">读取日志中</div>');
    if (foldWrap) foldWrap.hidden = true;
    return;
  }
  if (!events.length) {
    setHtmlIfChanged(list, '<div class="move-empty small">暂无记录。点「检查缺哪些」或「立即同步全部」后会写入这里</div>');
    if (foldWrap) foldWrap.hidden = true;
    return;
  }

  const shouldFold = events.length > DOWNLOAD_LOG_FOLD_THRESHOLD;
  const isExpanded = Boolean(state.downloadLogExpanded);
  const visibleEvents = (shouldFold && !isExpanded)
    ? events.slice(0, DOWNLOAD_LOG_FOLD_THRESHOLD)
    : events;

  if (foldWrap && foldBtn) {
    if (shouldFold) {
      foldWrap.hidden = false;
      const hiddenCount = events.length - DOWNLOAD_LOG_FOLD_THRESHOLD;
      foldBtn.setAttribute?.('aria-expanded', isExpanded ? 'true' : 'false');
      foldBtn.textContent = isExpanded ? '收起' : `${t('展开剩余 {hiddenCount} 条日志', {hiddenCount: hiddenCount})}`;
    } else {
      foldWrap.hidden = true;
    }
  }

  setHtmlIfChanged(list, visibleEvents.map(event => {
    const level = String(event?.level || 'info').toLowerCase();
    const who = downloadEventWho(event);
    return `
      <div class="download-log-row" data-download-log-level="${escHtml(level)}">
        <span class="download-log-time">${escHtml(formatDownloadEventTime(event?.created_at))}</span>
        <span class="download-log-text">${who ? `<span class="download-log-who">${escHtml(who)}</span> &#183; ` : ''}${escHtml(downloadEventText(event))}</span>
      </div>`;
  }).join(''));
}

// Re-read just the log, for the panel's own refresh button. `loadDownloadsPanel`
// already refreshes it as part of the round polling.
export async function refreshDownloadLog() {
  try {
    const result = await API.get('/api/pawchive/events?limit=' + DOWNLOAD_LOG_LIMIT);
    state.downloadEvents = Array.isArray(result?.events) ? result.events : [];
    renderDownloadLog();
  } catch (error) {
    if (isAbortError(error)) return;
    toast('读取下载日志失败：' + (error.message || error), 'error');
  }
}

function renderDownloadSyncStatus() {
  const el = $('#downloadSyncStatus');
  const btn = $('#downloadSyncBtn');
  const checkBtn = $('#downloadCheckBtn');
  const reconcileBtn = $('#downloadReconcileBtn');
  const status = state.downloadSyncStatus;
  const running = Boolean(status && status.running);
  if (btn) btn.disabled = running || !state.downloadSettings?.enabled;
  // A check shares the round's single slot and its master switch, so it is
  // gated the same way: offering it while a round runs would only 409.
  if (checkBtn) checkBtn.disabled = running || !state.downloadSettings?.enabled;
  // A reconcile reads only the local library, so the master switch does not
  // apply to it; the single round slot still does.
  if (reconcileBtn) reconcileBtn.disabled = running || isActionBusy('downloadReconcile');
  if (!el) return;
  // A check and a sync share one status slot, so the label follows the round's
  // own trigger rather than assuming every round downloads.
  const check = String(status?.trigger || '') === 'check';
  if (running) {
    el.textContent = check ? '检查中' : '同步中';
    return;
  }
  if (status?.last_error) {
    el.textContent = (check ? '上次检查失败：' : '上次同步失败：') + String(status.last_error);
    return;
  }
  // `last_summary` is the sync round's own counts payload. It is deliberately
  // not named after the legacy hash worker's raw result key, which the static
  // UI contract test bans from the frontend bundle.
  const result = status?.last_summary;
  if (!result) {
    el.textContent = '';
    return;
  }
  if (result.enabled === false) {
    el.textContent = '订阅下载未启用';
    return;
  }
  // A reconcile pass reports what the library holds, not what a round fetched.
  if (result.claimable !== undefined) {
    el.textContent = t(
      '上次核对：{posts} 篇作品，{verified} 篇已核验，{confirmed} 篇已确认，{unverified} 篇待核验，{claimable} 篇可下载',
      {
        posts: Number(result.posts || 0),
        verified: Number(result.verified || 0),
        confirmed: Number(result.confirmed || 0),
        unverified: Number(result.unverified || 0),
        claimable: Number(result.claimable || 0),
      }
    );
    return;
  }
  const subscriptions = Number(result.synced_subscriptions || 0);
  const discovered = Number(result.discovered_posts || 0);
  const missing = Number(result.missing_days || 0);
  const isCheck = String(result.trigger || '') === 'check';
  el.textContent = isCheck
    ? `${t('上次检查：订阅 {subscriptions} 个，新增 {discovered} 篇，{missing} 天待补', {subscriptions: subscriptions, discovered: discovered, missing: missing})}`
    : `${t('上次同步：订阅 {subscriptions} 个，新增 {discovered} 篇，下载 {Number} 个文件', {subscriptions: subscriptions, discovered: discovered, Number: Number(result.downloaded_files || 0)})}`;
}

function readDownloadsSettingsFromForm() {
  const form = {
    enabled: Boolean($('#downloadEnabledToggle')?.checked),
    auto_netdisk: Boolean($('#downloadJdownloaderToggle')?.checked),
    auto_ingest: Boolean($('#downloadAutoIngestToggle')?.checked),
    interval_hours: Number($('#downloadIntervalSelect')?.value || 6),
    folder_template: String($('#downloadFolderTemplateInput')?.value || ''),
    image_template: String($('#downloadImageTemplateInput')?.value || ''),
    attachment_template: String($('#downloadAttachmentTemplateInput')?.value || ''),
  };
  // The segments write straight into state on toggle, so re-reading the DOM
  // would lose the pending change before the save posts it.
  for (const {key} of DOWNLOAD_TYPES) {
    form[`download_${key}`] = downloadTypeEnabled(key);
  }
  return form;
}

export async function saveDownloadsSettings() {
  if (isActionBusy('downloadSettingsSave')) return;
  // Never post a form that was never populated. When the settings read failed
  // every segment reads off and every template reads empty, so saving would
  // overwrite the stored configuration with blanks — which is how a live
  // install lost its templates and every file type.
  if (!state.downloadSettings) {
    toast('下载设置尚未读取，暂时无法保存', 'error');
    return;
  }
  setActionBusy('downloadSettingsSave', '', true);
  // Fence reads begun before or during this save, and preserve any edit made
  // after the submitted snapshot while the form remains interactive.
  downloadSettingsSaveRevision += 1;
  const editRevision = downloadSettingsEditRevision;
  const payload = readDownloadsSettingsFromForm();
  const statusEl = $('#downloadSettingsStatus');
  if (statusEl) statusEl.textContent = '保存中';
  try {
    const result = await API.putJson('/api/pawchive/settings', payload);
    if (editRevision === downloadSettingsEditRevision) {
      state.downloadSettings = result?.settings || payload;
      state.downloadSettingsDirty = false;
      if (statusEl) statusEl.textContent = '已保存';
    } else if (statusEl) {
      statusEl.textContent = '';
    }
    logUiAction('download_settings_save', {enabled: Boolean(result?.settings?.enabled ?? payload.enabled)});
  } catch (error) {
    if (statusEl) statusEl.textContent = '';
    toast('保存下载设置失败：' + (error.message || error), 'error');
  } finally {
    downloadSettingsSaveRevision += 1;
    setActionBusy('downloadSettingsSave', '', false);
    renderDownloadsPanel();
  }
}

export async function addDownloadSubscription() {
  if (isActionBusy('downloadSubscriptionAdd')) return;
  const urlInput = $('#downloadSubscriptionUrl');
  const url = String(urlInput?.value || '').trim();
  const statusEl = $('#downloadSubscriptionStatus');
  if (!url) {
    if (statusEl) statusEl.textContent = '请先填写作者主页链接';
    return;
  }
  // A bound existing artist (picked from the list or uniquely matched by exact
  // name) always uses its own directory and ignores 新建位置. Otherwise a typed
  // name creates under the chosen root/parent, and an empty box creates under
  // that same parent using the creator's source ID.
  const artistSelect = $('#downloadSubscriptionArtistSelect');
  const bound = boundDownloadArtist();
  const explicitPath = artistSelect?.dataset?.createNew === '1'
    ? ''
    : String(artistSelect?.value || '').trim();
  const typedDir = String($('#downloadSubscriptionArtistInput')?.value || '').trim();
  const targetDir = bound
    ? String(bound.path || '')
    : (explicitPath || downloadArtistNewFolderPath(typedDir));
  const parentDir = targetDir ? null : (downloadArtistParentLocation() || null);
  const sinceDate = String($('#downloadSubscriptionSince')?.value || '').trim();
  setActionBusy('downloadSubscriptionAdd', '', true);
  if (statusEl) statusEl.textContent = '添加中';
  try {
    const payload = {
      url,
      target_dir: targetDir || null,
      since_date: sinceDate || null,
    };
    if (parentDir) payload.parent_dir = parentDir;
    const result = await API.postJson('/api/pawchive/subscriptions', payload);
    if (urlInput) urlInput.value = '';
    resetDownloadArtistCombo();
    if (statusEl) {
      const name = result?.subscription?.artist_name || result?.subscription?.user_id || '';
      // The status sits beside the button now: it names the subscription that
      // just landed and points at where to find it in the list below.
      statusEl.textContent = name ? `${t('已添加 {name}，见下方列表', {name: name})}` : '已添加，见下方列表';
    }
    logUiAction('download_subscription_add', {
      service_bound: Boolean(bound || explicitPath),
      typed_folder: Boolean(!bound && !explicitPath && typedDir),
    });
    await loadDownloadsPanel();
    // A brand-new subscription has discovered nothing yet, so 全部作品 is empty
    // for it until a round runs. Run this subscription's check now instead of
    // making the user wait for the scheduled round or press a second button.
    const addedId = Number(result?.subscription?.id);
    if (Number.isFinite(addedId)) startSubscriptionRound(addedId, 'check');
  } catch (error) {
    if (statusEl) statusEl.textContent = '';
    toast('添加订阅失败：' + (error.message || error), 'error');
  } finally {
    setActionBusy('downloadSubscriptionAdd', '', false);
    renderDownloadsPanel();
  }
}

export function resetDownloadArtistCombo() {
  const select = $('#downloadSubscriptionArtistSelect');
  const input = $('#downloadSubscriptionArtistInput');
  if (select) {
    select.value = '';
    if (select.dataset) delete select.dataset.createNew;
  }
  if (input) input.value = '';
  closeDownloadArtistCombo();
  renderDownloadArtistFolder();
}

export async function deleteDownloadSubscription(id) {
  const subscriptionId = Number(id);
  if (!Number.isFinite(subscriptionId)) return;
  if (!window.confirm(t('删除这个订阅？已下载的文件不会删除。'))) return;
  try {
    await API.del(`/api/pawchive/subscriptions/${subscriptionId}`);
    logUiAction('download_subscription_delete', {id: subscriptionId});
    await loadDownloadsPanel();
  } catch (error) {
    toast('删除订阅失败：' + (error.message || error), 'error');
  }
}

export async function toggleDownloadSubscription(id, enabled) {
  const subscriptionId = Number(id);
  if (!Number.isFinite(subscriptionId)) return;
  try {
    await API.postJson(`/api/pawchive/subscriptions/${subscriptionId}/toggle`, {enabled: Boolean(enabled)});
    logUiAction('download_subscription_toggle', {id: subscriptionId, enabled: Boolean(enabled)});
    await loadDownloadsPanel();
  } catch (error) {
    toast('更新订阅状态失败：' + (error.message || error), 'error');
    await loadDownloadsPanel();
  }
}

// Switch a subscription between 自动 and 手动. The round only claims 自动
// subscriptions, so this is what decides whether missing resources are fetched
// on their own or the user picks works from the list. It never starts a
// download and never touches what was already recorded: only the claim rule.
//
// One switch per subscription at a time. Two in flight would race on the same
// row, and the response that lands last would win regardless of which one the
// user chose last — on a control whose whole purpose is to stop automatic
// claiming, silently ending up back on 自动 is the failure that matters.
export async function setDownloadSubscriptionMode(id, mode) {
  const subscriptionId = Number(id);
  if (!Number.isFinite(subscriptionId)) return;
  if (isActionBusy('downloadSubscriptionMode', id)) return;
  setActionBusy('downloadSubscriptionMode', id, true);
  const next = String(mode) === 'auto' ? 'auto' : 'manual';
  try {
    await API.postJson(`/api/pawchive/subscriptions/${subscriptionId}/mode`, {mode: next});
    logUiAction('download_subscription_mode', {id: subscriptionId, mode: next});
    await loadDownloadsPanel();
  } catch (error) {
    // Say that the control is about to move back on its own. The toast is
    // short-lived and the panel re-reads the server value, so without this the
    // only trace of the failure is a select that snapped back.
    toast('切换下载模式失败，已恢复原设置：' + (error.message || error), 'error');
    await loadDownloadsPanel();
  } finally {
    setActionBusy('downloadSubscriptionMode', id, false);
    renderDownloadsPanel();
  }
}

export async function startDownloadSync() {
  if (isActionBusy('downloadSync')) return;
  setActionBusy('downloadSync', '', true);
  try {
    const result = await API.postJson('/api/pawchive/sync', {});
    applySyncStatus(result?.status || {running: true});
    logUiAction('download_sync_start', {});
  } catch (error) {
    // The route answers 409 when a round is already in flight (the background
    // loop, or another tab). That is not a failure the user caused: re-read the
    // status and follow the running round instead of raising an error toast.
    let status = null;
    try {
      const result = await API.get('/api/pawchive/status');
      status = result?.status || null;
    } catch (e) {
      // Keep status null so the original failure is still reported below.
    }
    if (status?.running) {
      applySyncStatus(status);
    } else {
      toast('启动同步失败：' + (error.message || error), 'error');
    }
  } finally {
    setActionBusy('downloadSync', '', false);
    renderDownloadSyncStatus();
  }
}

// Ask for a discovery pass that recomputes coverage without downloading.
export async function checkDownloadMissing() {
  if (isActionBusy('downloadCheck')) return;
  setActionBusy('downloadCheck', '', true);
  try {
    const result = await API.postJson('/api/pawchive/check', {});
    applySyncStatus(result?.status || {running: true, trigger: 'check'});
    logUiAction('download_check_start', {});
  } catch (error) {
    // Same 409 handling as a sync: a round already in flight is not a failure.
    let status = null;
    try {
      const result = await API.get('/api/pawchive/status');
      status = result?.status || null;
    } catch (e) {
      // Keep status null so the original failure is still reported below.
    }
    if (status?.running) {
      applySyncStatus(status);
    } else {
      toast('启动检查失败：' + (error.message || error), 'error');
    }
  } finally {
    setActionBusy('downloadCheck', '', false);
    renderDownloadSyncStatus();
  }
}

// Re-read the local library and re-derive every post, without touching the
// network or downloading anything. This is the action that answers "what do we
// actually have?" before any download is authorised.
export async function reconcileDownloadLibrary() {
  if (isActionBusy('downloadReconcile')) return;
  setActionBusy('downloadReconcile', '', true);
  try {
    const result = await API.postJson('/api/pawchive/reconcile', {});
    applySyncStatus(result?.status || {running: true, trigger: 'check'});
    logUiAction('download_reconcile_start', {});
  } catch (error) {
    // Same 409 handling as a sync: a round already in flight is not a failure.
    let status = null;
    try {
      const result = await API.get('/api/pawchive/status');
      status = result?.status || null;
    } catch (e) {
      // Keep status null so the original failure is still reported below.
    }
    if (status?.running) {
      applySyncStatus(status);
    } else {
      toast('启动核对失败：' + (error.message || error), 'error');
    }
  } finally {
    setActionBusy('downloadReconcile', '', false);
    renderDownloadSyncStatus();
  }
}

// 检查缺失 / 核对本地 for one subscription: the same two rounds as the buttons in
// 立即操作, narrowed to that artist. They share the single round slot, so the
// 409 handling is the same and the panel's status line keeps describing
// whichever round actually won the slot.
async function startSubscriptionRound(subscriptionId, action) {
  const label = action === 'reconcile' ? t('核对') : t('检查');
  if (isActionBusy('downloadSubscriptionRound', subscriptionId)) return;
  setActionBusy('downloadSubscriptionRound', subscriptionId, true);
  try {
    const result = await API.postJson(
      `/api/pawchive/subscriptions/${subscriptionId}/${action}`,
      {}
    );
    applySyncStatus(result?.status || {running: true, trigger: 'check'});
    logUiAction(action === 'reconcile' ? 'download_reconcile_start' : 'download_check_start', {
      id: subscriptionId,
    });
  } catch (error) {
    // Same 409 handling as the panel-wide actions: a round already in flight is
    // not a failure, so follow that round instead of raising an error toast.
    let status = null;
    try {
      const result = await API.get('/api/pawchive/status');
      status = result?.status || null;
    } catch (e) {
      // Keep status null so the original failure is still reported below.
    }
    if (status?.running) {
      applySyncStatus(status);
    } else {
      toast(t('启动{label}失败：{error}', {label, error: error.message || error}), 'error');
    }
  } finally {
    setActionBusy('downloadSubscriptionRound', subscriptionId, false);
    renderDownloadsPanel();
  }
}

export function checkSubscriptionMissing(id) {
  const subscriptionId = Number(id);
  if (Number.isFinite(subscriptionId)) startSubscriptionRound(subscriptionId, 'check');
}

export function reconcileSubscriptionLibrary(id) {
  const subscriptionId = Number(id);
  if (Number.isFinite(subscriptionId)) startSubscriptionRound(subscriptionId, 'reconcile');
}

function canPollDownloadSync() {
  return state.mode === 'moves' && !document.hidden;
}

function startDownloadSyncPolling() {
  if (state.downloadSyncPolling || !canPollDownloadSync()) return;
  state.downloadSyncPolling = true;
  let attempts = 0;
  const tick = async () => {
    state.downloadSyncPollTimer = null;
    if (!state.downloadSyncPolling || !canPollDownloadSync()) {
      stopDownloadSyncPolling();
      return;
    }
    attempts += 1;
    if (attempts > SYNC_POLL_MAX) {
      stopDownloadSyncPolling();
      toast('同步仍在进行，请稍后刷新查看结果', 'error');
      return;
    }
    try {
      const result = await API.get('/api/pawchive/status');
      if (!state.downloadSyncPolling || state.mode !== 'moves') {
        stopDownloadSyncPolling();
        return;
      }
      const status = result?.status || null;
      state.downloadSyncStatus = status;
      renderDownloadSyncStatus();
      if (!status || !status.running) {
        stopDownloadSyncPolling();
        // New posts and file statuses changed while the round ran. 全部作品 is
        // what a round's discovery fills, so an open list re-reads too instead
        // of showing the pre-round page until it is reopened.
        state.downloadAllWorksRevision = Number(state.downloadAllWorksRevision || 0) + 1;
        await loadDownloadsPanel();
        return;
      }
    } catch (e) {
      // A transient status failure is not a sync failure; keep polling.
    }
    if (state.downloadSyncPolling && canPollDownloadSync()) {
      state.downloadSyncPollTimer = setTimeout(tick, SYNC_POLL_MS);
    } else if (state.downloadSyncPolling) {
      stopDownloadSyncPolling();
    }
  };
  state.downloadSyncPollTimer = setTimeout(tick, SYNC_POLL_MS);
}

export function stopDownloadSyncPolling() {
  state.downloadSyncPolling = false;
  if (state.downloadSyncPollTimer) {
    clearTimeout(state.downloadSyncPollTimer);
    state.downloadSyncPollTimer = null;
  }
}

// Re-export split submodule APIs for existing callers and lazy.js facades.
export { resetDownloadTemplates, rememberDownloadTemplateInput, insertDownloadTemplateToken, namingMigrationPreviewHtml, closeNamingMigration, openNamingMigrationPreview, selectNamingMigrationRule, applyNamingMigrationSwitch } from './downloads_naming.js';
export { downloadCoverageText, downloadDayMissing, downloadCalendar, DOWNLOAD_POST_STATES, downloadPostStateLabel, downloadAttemptStateLabel, downloadPostByHand, downloadOpenDay, openDownloadDay, loadDownloadDayPosts, loadMoreDownloadDayPosts, decideDownloadPost, downloadSelectionWorks, previewDownloadSelection, startDownloadSelection, loadDownloadPostAttempts, downloadAttemptText, downloadCandidateReason, loadDownloadCandidates, bindDownloadCandidate, stopDownloadPost, openDownloadPostFiles, downloadPostFiles, retryDownloadFile, importDownloadPost, verifyDownloadPost } from './downloads_calendar.js';
export { DOWNLOAD_WORKS_PAGE_SIZE, downloadWorksFilterActive, downloadWorksSelected, downloadWorksSelectAllActive, downloadWorksFilter, downloadWorksQuery, downloadWorksDayPosts, renderDownloadWorksArtistCombo, openDownloadWorksArtistCombo, closeDownloadWorksArtistCombo, moveDownloadWorksArtistComboActive, selectActiveDownloadWorksArtistCombo, pickDownloadWorksArtist, loadDownloadAllWorks, loadMoreDownloadWorks, openDownloadAllWorks, toggleDownloadWorkSelection, toggleDownloadWorksSelectAll, clearDownloadWorksSelection, setDownloadWorksFilter, applyDownloadWorksFilter, scheduleDownloadWorksSearch, findFolderMatchingDay, jumpToDownloadWorkFolder, deliverPostToNetdisk, renderDownloadAllWorks, downloadWorksSelection, downloadWorksPost, downloadWorksNetdiskSelection } from './downloads_works.js';
