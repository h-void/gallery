// Maintenance downloads view: Pawchive subscription settings, artist
// subscriptions, manual check/sync actions, and event log.

import { API } from '../../api.js';
import { state, isActionBusy } from '../../store.js';
import { $, $$, escHtml, formatServerTime, isAbortError, searchableTextMatches } from '../../utils.js';
import { toast, logUiAction } from '../../logging.js';
import { t } from '../../i18n.js';
import { createComboboxController } from '../../combobox.js';
import {
  dayComplete, downloadCalendar, downloadCalendarHtml, downloadCoverageText,
  downloadDayMissing, downloadDayPostsHtml,
} from './downloads_calendar.js';
import { loadDownloadAllWorks, renderDownloadAllWorks } from './downloads_works.js';
import { setHtmlIfChanged, invalidateRenderedHtml } from './index.js';
import {
  downloadTemplateInputSelector, TEMPLATE_INPUTS,
  DOWNLOAD_CALENDAR_OPEN_STORAGE_KEY, readDownloadCalendarOpen, saveDownloadCalendarOpen,
  createFoldableList, createSettingsForm, runBusyAction,
  elVal, elChecked, setElVal, setElChecked, setElDisabled, setElHidden, setElText,
} from './shared.js';

export {
  downloadTemplateInputSelector,
  DOWNLOAD_CALENDAR_OPEN_STORAGE_KEY, readDownloadCalendarOpen, saveDownloadCalendarOpen,
};

const SYNC_POLL_MS = 2000;
const SYNC_POLL_MAX = 300;
const DOWNLOAD_LOG_LIMIT = 50;

let downloadSettingsSaveRevision = 0;

export const DOWNLOAD_INTERVAL_HOURS = [1, 3, 6, 12, 24];
export const SUBSCRIPTION_FOLD_THRESHOLD = 5;
export const DOWNLOAD_LOG_FOLD_THRESHOLD = 5;

export const DOWNLOAD_TYPES = [
  { key: 'images', label: '图片' },
  { key: 'videos', label: '视频' },
  { key: 'audio', label: '音频' },
  { key: 'archives', label: '压缩包' },
  { key: 'others', label: '其他文件' },
  { key: 'content', label: '正文' },
  { key: 'links', label: '外链' },
];

const downloadSettingsForm = createSettingsForm({ dirtyKey: 'downloadSettingsDirty' });
const subscriptionsFold = createFoldableList({
  stateKey: 'downloadSubscriptionsExpanded',
  threshold: SUBSCRIPTION_FOLD_THRESHOLD,
  wrapSel: '#downloadSubscriptionsFoldWrap',
  btnSel: '#downloadSubscriptionsFoldBtn',
  render: renderDownloadSubscriptions,
});
const downloadLogFold = createFoldableList({
  stateKey: 'downloadLogExpanded',
  threshold: DOWNLOAD_LOG_FOLD_THRESHOLD,
  wrapSel: '#downloadLogFoldWrap',
  btnSel: '#downloadLogFoldBtn',
  render: renderDownloadLog,
});

export function downloadTypeSegments() {
  return $$('[data-download-type]');
}

export function downloadTypeEnabled(key) {
  return Boolean(state.downloadSettings?.[`download_${key}`]);
}

export function toggleDownloadType(key) {
  if (!state.downloadSettings) return;
  const field = `download_${key}`;
  state.downloadSettings = { ...state.downloadSettings, [field]: !state.downloadSettings[field] };
  markDownloadSettingsDirty();
  renderDownloadTypeSegments();
}

export function markDownloadSettingsDirty() {
  downloadSettingsForm.markDirty();
}

export async function loadDownloadsPanel(options = {}) {
  const render = options.render !== false;
  const settingsSaveRevision = downloadSettingsSaveRevision;
  state.downloadLoading = true;
  try {
    const fetchOptions = options.signal ? { signal: options.signal } : {};
    if (!state.downloadArtists.length && Array.isArray(state.artists) && state.artists.length) {
      state.downloadArtists = state.artists.filter(row => row && typeof row === 'object');
    }
    if (!state.downloadArtistRoots.length && state.artistFolderMoveRoots?.length) {
      state.downloadArtistRoots = state.artistFolderMoveRoots.slice();
    }
    const needsAllWorks = Boolean(
      state.downloadAllWorks && state.downloadAllWorksRevision !== state.downloadAllWorksLoadedRevision,
    );
    if (needsAllWorks) state.downloadAllWorksLoadedRevision = state.downloadAllWorksRevision;

    const wrapOutcome = promise => promise.then(result => ({ ok: true, result }), error => ({ ok: false, error }));
    const [[settingsResult, subscriptionsResult], eventsOutcome, statusOutcome] = await Promise.all([
      Promise.all([
        API.get('/api/pawchive/settings', fetchOptions),
        API.get('/api/pawchive/subscriptions', fetchOptions),
      ]),
      wrapOutcome(API.get('/api/pawchive/events?limit=' + DOWNLOAD_LOG_LIMIT, fetchOptions)),
      wrapOutcome(API.get('/api/pawchive/status', fetchOptions)),
      !state.downloadArtists.length ? loadDownloadArtists(fetchOptions) : Promise.resolve(),
      !state.downloadArtistRoots.length ? loadDownloadArtistRoots(fetchOptions) : Promise.resolve(),
      needsAllWorks ? loadDownloadAllWorks({ signal: options.signal }).catch(e => {
        if (isAbortError(e)) throw e;
      }) : Promise.resolve(),
    ]);

    if (!downloadSettingsForm.isDirty() && !isActionBusy('downloadSettingsSave')
        && settingsSaveRevision === downloadSettingsSaveRevision) {
      state.downloadSettings = settingsResult?.settings || null;
    }
    state.downloadDefaults = settingsResult?.defaults || null;
    state.downloadSubscriptions = Array.isArray(subscriptionsResult?.subscriptions)
      ? subscriptionsResult.subscriptions : [];
    if (eventsOutcome.ok) {
      state.downloadEvents = Array.isArray(eventsOutcome.result?.events) ? eventsOutcome.result.events : [];
    } else if (isAbortError(eventsOutcome.error)) {
      throw eventsOutcome.error;
    } else {
      state.downloadEvents = [];
    }
    if (statusOutcome.ok) applySyncStatus(statusOutcome.result?.status || null, { render: false });
    else if (isAbortError(statusOutcome.error)) throw statusOutcome.error;
  } catch (error) {
    if (isAbortError(error)) throw error;
    state.downloadSubscriptions = [];
    state.downloadEvents = [];
    toast('读取下载设置失败：' + (error.message || error), 'error');
  } finally {
    state.downloadLoading = false;
    if (render) renderDownloadsPanel();
  }
}

async function loadDownloadArtists(fetchOptions) {
  try {
    const artists = await API.get('/api/artists', fetchOptions);
    state.downloadArtists = Array.isArray(artists) ? artists.filter(row => row && typeof row === 'object') : [];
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

function downloadArtistRootPath() {
  const roots = Array.isArray(state.downloadArtistRoots) ? state.downloadArtistRoots : [];
  const root = roots.find(r => Number(r.index) === Number(state.downloadArtistRootIndex)) || roots[0] || null;
  return String(root?.label || root?.path || '').replace(/\/+$/, '');
}

export function downloadArtistParentLocation() {
  const parent = String(state.downloadArtistParentPath || '').replace(/^\/+|\/+$/g, '');
  return [downloadArtistRootPath(), parent].filter(Boolean).join('/');
}

export function downloadArtistNewFolderPath(name) {
  const trimmed = String(name || '').trim();
  return trimmed ? [downloadArtistParentLocation(), trimmed].filter(Boolean).join('/') : '';
}

export function downloadArtistRows() {
  return (Array.isArray(state.downloadArtists) ? state.downloadArtists : []).filter(a => a && a.path);
}

export function boundDownloadArtist() {
  const select = $('#downloadSubscriptionArtistSelect');
  if (select?.dataset?.createNew === '1') return null;
  const rows = downloadArtistRows();
  const picked = String(select?.value || '').trim();
  if (picked) return rows.find(row => String(row.path) === picked) || null;
  const typed = elVal('#downloadSubscriptionArtistInput').trim();
  if (!typed) return null;
  const typedLower = typed.toLowerCase();
  const exact = rows.filter(row => (
    String(row.name || '').trim().toLowerCase() === typedLower || String(row.path || '').trim() === typed
  ));
  return exact.length === 1 ? exact[0] : null;
}

export function renderDownloadArtistFolder() {
  const roots = Array.isArray(state.downloadArtistRoots) ? state.downloadArtistRoots : [];
  const bound = boundDownloadArtist();
  if (!roots.some(r => Number(r.index) === Number(state.downloadArtistRootIndex))) {
    state.downloadArtistRootIndex = roots.length ? Number(roots[0].index) : 0;
  }
  $('#downloadSubscriptionFolderField')?.classList.toggle('is-bound', Boolean(bound));
  setElText('#downloadSubscriptionFolderLabel', bound ? t('已有画师目录') : t('新建位置'));
  const rootSelect = $('#downloadSubscriptionRoot');
  if (rootSelect) {
    setHtmlIfChanged(rootSelect, roots.map(r => (
      `<option value="${Number(r.index)}">${escHtml(r.label || r.path || t('目录 {index}', { index: +r.index + 1 }))}</option>`
    )).join(''));
    const nextVal = String(state.downloadArtistRootIndex);
    if (rootSelect.value !== nextVal) rootSelect.value = nextVal;
    rootSelect.disabled = Boolean(bound) || !roots.length;
    rootSelect.hidden = Boolean(bound);
  }
  setElDisabled('#downloadSubscriptionFolderBrowseBtn', Boolean(bound) || !roots.length);
  setElHidden('#downloadSubscriptionFolderBrowseBtn', Boolean(bound));
  const parentOutput = $('#downloadSubscriptionFolderParent');
  if (parentOutput) {
    const customPath = bound ? String(bound.path || '') : String(state.downloadArtistParentPath || '');
    const label = customPath || t('根目录');
    parentOutput.textContent = label;
    parentOutput.title = label;
    if (customPath) parentOutput.setAttribute('data-i18n-skip', '');
    else parentOutput.removeAttribute('data-i18n-skip');
  }
}

export function renderDownloadArtistCombo() {
  const input = $('#downloadSubscriptionArtistInput');
  const select = $('#downloadSubscriptionArtistSelect');
  const listbox = $('#downloadSubscriptionArtistListbox');
  if (!input || !select || !listbox) return;
  const query = String(input.value || '').trim();
  const rows = downloadArtistRows();
  const matches = query
    ? rows.filter(a => searchableTextMatches(query, a.name, a.path, a.id, a.search_text)).slice(0, 500)
    : rows.slice(0, 500);
  const picked = String(select.value || '');
  const activePath = boundDownloadArtist() ? String(boundDownloadArtist().path || '') : picked;
  if (picked && !matches.some(a => String(a.path) === picked)) {
    const cur = rows.find(row => String(row.path) === picked);
    if (cur) matches.unshift(cur);
  }
  const createValue = downloadArtistNewFolderPath(query);
  const createLabel = query ? t('新建目录“{query}”', { query }) : t('按作者 ID 新建目录');
  listbox.innerHTML = `<li role="option" data-download-artist-create="1"`
    + ` data-download-artist-value="${escHtml(createValue)}" class="create-new">${escHtml(createLabel)}</li>`
    + matches.map(a => {
      const path = String(a.path || '');
      const cls = activePath === path ? ' active' : '';
      return `<li role="option" data-i18n-skip data-download-artist-value="${escHtml(path)}"`
        + ` class="${cls}" title="${escHtml(path)}">${escHtml(String(a.name || ''))}</li>`;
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
  getOptions: () => Array.from($('#downloadSubscriptionArtistListbox')?.querySelectorAll('[data-download-artist-value]') || []),
  isOpen: () => Boolean($('#downloadSubscriptionArtistListbox') && !$('#downloadSubscriptionArtistListbox').hidden),
  open: openDownloadArtistCombo,
  close: closeDownloadArtistCombo,
  onSelect: option => {
    pickDownloadArtist(option.dataset.downloadArtistValue, { createNew: option.dataset.downloadArtistCreate === '1' });
    renderDownloadArtistCombo();
  },
  idPrefix: 'download-artist-option-',
});

export const moveDownloadArtistComboActive = step => downloadArtistCombo.move(step);
export function selectActiveDownloadArtistCombo() {
  const listbox = $('#downloadSubscriptionArtistListbox');
  return listbox && !listbox.hidden ? downloadArtistCombo.selectActive() : false;
}

export function pickDownloadArtist(value, options = {}) {
  const select = $('#downloadSubscriptionArtistSelect');
  const input = $('#downloadSubscriptionArtistInput');
  if (!select || !input) return;
  if (options?.createNew) {
    select.value = '';
    if (select.dataset) select.dataset.createNew = '1';
  } else {
    const path = String(value || '');
    select.value = path;
    if (select.dataset) delete select.dataset.createNew;
    if (path) {
      const artist = downloadArtistRows().find(row => String(row.path) === path);
      if (artist) input.value = String(artist.name || path);
    }
  }
  closeDownloadArtistCombo();
  renderDownloadArtistFolder();
}

function renderDownloadTypeSegments() {
  const settings = state.downloadSettings;
  for (const button of downloadTypeSegments()) {
    const enabled = Boolean(settings?.[`download_${button.dataset.downloadType}`]);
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
  const disabled = !settings;
  if (!downloadSettingsForm.isDirty()) {
    setElChecked('#downloadEnabledToggle', settings?.enabled);
    setElChecked('#downloadJdownloaderToggle', settings?.auto_netdisk);
    setElChecked('#downloadAutoIngestToggle', settings?.auto_ingest);
    if (settings) {
      setElVal('#downloadIntervalSelect', String(settings.interval_hours));
      setElVal('#downloadFolderTemplateInput', String(settings.folder_template || ''));
      setElVal('#downloadImageTemplateInput', String(settings.image_template || ''));
      setElVal('#downloadAttachmentTemplateInput', String(settings.attachment_template || ''));
    }
    renderDownloadTypeSegments();
  }
  for (const selector of Object.values(TEMPLATE_INPUTS)) setElDisabled(selector, disabled);
  setElDisabled('#downloadSettingsSaveBtn', disabled || isActionBusy('downloadSettingsSave'));
  setElDisabled('#downloadTemplateResetBtn', disabled);
  renderDownloadArtistFolder();
  renderDownloadSubscriptions();
  renderDownloadLog();
  renderDownloadSyncStatus();
  renderDownloadAllWorks();
}

export function isSubscriptionComplete(row) {
  const days = (Array.isArray(row?.coverage) ? row.coverage : [])
    .filter(day => day && day.day && Number(day.total_posts || 0) > 0);
  return days.length > 0 && days.every(dayComplete);
}

export function isSubscriptionMissing(row) {
  if (row?.last_error) return true;
  return (Array.isArray(row?.coverage) ? row.coverage : [])
    .some(day => day && day.day && downloadDayMissing(day) > 0);
}

export function setDownloadSubscriptionFilter(filter) {
  state.downloadSubscriptionFilter = ['missing', 'complete', 'disabled'].includes(filter) ? filter : 'all';
  state.downloadSubscriptionsExpanded = false;
  renderDownloadSubscriptions();
}

export const toggleDownloadSubscriptionsFold = () => subscriptionsFold.toggle();
export const toggleDownloadLogFold = () => downloadLogFold.toggle();

export function hydrateLazySubscriptionCalendar(detailsEl) {
  if (!detailsEl || !detailsEl.open || detailsEl.dataset?.calendarLazy !== '1') return;
  const subId = Number(detailsEl.closest?.('[data-download-subscription]')?.dataset?.downloadSubscription);
  if (!Number.isFinite(subId)) return;
  const row = (state.downloadSubscriptions || []).find(entry => Number(entry?.id) === subId);
  if (!row) return;
  const calHtml = downloadCalendarHtml(row.coverage, subId);
  delete detailsEl.dataset.calendarLazy;
  if (calHtml && typeof detailsEl.insertAdjacentHTML === 'function') {
    detailsEl.insertAdjacentHTML('beforeend', calHtml);
    invalidateRenderedHtml($('#downloadSubscriptionList'));
  }
}

function subscriptionCalendarIsOpen(rowId, totalSubscriptions) {
  const id = Number(rowId);
  if (state.downloadOpenDay && Number(state.downloadOpenDay.subscriptionId) === id) return true;
  if (state.downloadCalendarOpen && typeof state.downloadCalendarOpen[id] === 'boolean') {
    return state.downloadCalendarOpen[id];
  }
  return totalSubscriptions <= SUBSCRIPTION_FOLD_THRESHOLD;
}

export function toggleAllSubscriptionCalendars() {
  const subscriptions = Array.isArray(state.downloadSubscriptions) ? state.downloadSubscriptions : [];
  const withCal = subscriptions.filter(row => downloadCalendar(row?.coverage).activeDays > 0);
  if (!withCal.length) return;
  const nextOpen = !withCal.every(row => subscriptionCalendarIsOpen(row.id, subscriptions.length));
  if (!state.downloadCalendarOpen) state.downloadCalendarOpen = {};
  for (const row of withCal) {
    const id = Number(row.id);
    if (Number.isFinite(id)) saveDownloadCalendarOpen(id, nextOpen);
  }
  invalidateRenderedHtml($('#downloadSubscriptionList'));
  renderDownloadSubscriptions({ preserveDomOpen: false });
}

function subscriptionArtistSearchLookup() {
  const byId = new Map();
  const byName = new Map();
  for (const artist of [...(state.downloadArtists || []), ...(state.artists || [])]) {
    if (!artist?.search_text) continue;
    if (artist.id != null && !byId.has(Number(artist.id))) byId.set(Number(artist.id), artist.search_text);
    if (artist.name && !byName.has(String(artist.name))) byName.set(String(artist.name), artist.search_text);
  }
  return { byId, byName };
}

export function renderDownloadSubscriptions(options = {}) {
  const { preserveDomOpen = true } = options || {};
  const list = $('#downloadSubscriptionList');
  const count = $('#downloadSubscriptionCount');
  const calBtn = $('#downloadSubscriptionCalendarsBtn');
  const subscriptions = Array.isArray(state.downloadSubscriptions) ? state.downloadSubscriptions : [];
  const searchQuery = String($('#downloadSubscriptionSearch')?.value ?? state.downloadSubscriptionSearch ?? '').trim();
  const currentFilter = ['missing', 'complete', 'disabled'].includes(state.downloadSubscriptionFilter)
    ? state.downloadSubscriptionFilter : 'all';

  let searched = subscriptions;
  if (searchQuery) {
    const { byId, byName } = subscriptionArtistSearchLookup();
    searched = subscriptions.filter(row => {
      const pinyin = (row?.artist_id != null && byId.get(Number(row.artist_id)))
        || (row?.artist_name && byName.get(String(row.artist_name))) || '';
      return searchableTextMatches(
        searchQuery, row.artist_name, row.user_id,
        row.target_dir, row.target_folder, row.service, pinyin,
      );
    });
  }
  const byFilter = {
    all: searched,
    missing: searched.filter(isSubscriptionMissing),
    complete: searched.filter(row => isSubscriptionComplete(row) && !row.last_error),
    disabled: searched.filter(row => row.enabled === false),
  };
  for (const [key, sel] of [
    ['all', '#downloadSubscriptionCountAll'],
    ['missing', '#downloadSubscriptionCountMissing'],
    ['complete', '#downloadSubscriptionCountComplete'],
    ['disabled', '#downloadSubscriptionCountDisabled'],
  ]) {
    setElText(sel, byFilter[key].length ? `（${byFilter[key].length}）` : '');
  }
  $$('#downloadSubscriptionTags [data-download-subscription-filter]')?.forEach(btn => {
    const active = btn.dataset.downloadSubscriptionFilter === currentFilter;
    btn.classList.toggle('active', active);
    btn.setAttribute?.('aria-pressed', active ? 'true' : 'false');
  });

  const visibleSubs = byFilter[currentFilter];
  if (count) {
    if (!subscriptions.length) count.textContent = '';
    else if (searchQuery || currentFilter !== 'all') {
      count.textContent = t('找到 {visibleSubs} / 共 {subscriptions} 个订阅', {
        visibleSubs: visibleSubs.length, subscriptions: subscriptions.length,
      });
    } else {
      count.textContent = t('共 {subscriptions} 个订阅', { subscriptions: subscriptions.length });
    }
  }
  if (!list) return;
  const setEmpty = msg => {
    setHtmlIfChanged(list, `<div class="move-empty small">${msg}</div>`);
    subscriptionsFold.hide();
    if (calBtn) calBtn.hidden = true;
  };
  if (state.downloadLoading && !subscriptions.length) return setEmpty('读取订阅中');
  if (!subscriptions.length) return setEmpty('还没有订阅。粘贴画师主页链接即可添加');
  if (!visibleSubs.length) return setEmpty('未找到匹配的画师订阅');

  if (!state.downloadCalendarOpen || Object.keys(state.downloadCalendarOpen).length === 0) {
    const saved = readDownloadCalendarOpen();
    if (saved && typeof saved === 'object') state.downloadCalendarOpen = { ...saved };
  }
  if (preserveDomOpen && typeof list.querySelectorAll === 'function') {
    for (const item of list.querySelectorAll('.download-subscription-item[data-download-subscription]')) {
      const subId = Number(item.dataset?.downloadSubscription);
      const details = item.querySelector?.('.download-subscription-calendar-details');
      if (details && Number.isFinite(subId)) {
        if (!state.downloadCalendarOpen) state.downloadCalendarOpen = {};
        state.downloadCalendarOpen[subId] = Boolean(details.open);
      }
    }
  }

  const canFold = !searchQuery && currentFilter === 'all';
  let renderedSubs = visibleSubs;
  if (canFold) {
    const fold = subscriptionsFold.apply(visibleSubs, {
      expandText: n => t('展开剩余 {hiddenCount} 个订阅', { hiddenCount: n }),
      collapseText: t('收起'),
    });
    renderedSubs = fold.visible;
    if (fold.shouldFold && !fold.expanded && state.downloadOpenDay) {
      const openSubId = Number(state.downloadOpenDay.subscriptionId);
      if (!renderedSubs.some(r => Number(r.id) === openSubId)) {
        const openRow = visibleSubs.find(r => Number(r.id) === openSubId);
        if (openRow) {
          renderedSubs = [...renderedSubs, openRow];
          const hiddenCount = Math.max(0, visibleSubs.length - renderedSubs.length);
          setElText('#downloadSubscriptionsFoldBtn', t('展开剩余 {hiddenCount} 个订阅', { hiddenCount }));
        }
      }
    }
  } else {
    subscriptionsFold.hide();
  }

  const totalSubscriptions = subscriptions.length;
  const subsWithCal = subscriptions.filter(row => downloadCalendar(row.coverage).activeDays > 0);
  if (calBtn) {
    if (subsWithCal.length > 0) {
      const allOpen = subsWithCal.every(row => subscriptionCalendarIsOpen(row.id, totalSubscriptions));
      calBtn.hidden = false;
      calBtn.setAttribute('aria-expanded', allOpen ? 'true' : 'false');
      calBtn.textContent = allOpen ? t('收起日历') : t('展开日历');
    } else {
      calBtn.hidden = true;
    }
  }

  setHtmlIfChanged(list, renderedSubs.map(row => {
    const id = Number(row.id);
    const roundBusy = isActionBusy('downloadSubscriptionRound', id) || Boolean(state.downloadSyncStatus?.running);
    const name = String(row.artist_name || row.user_id || '');
    const target = String(row.target_dir || '');
    const since = row.since_date ? String(row.since_date) : t('不限');
    const lastSync = row.last_discovery_at ? t(formatServerTime(row.last_discovery_at)) : t('尚未同步');
    const coverage = downloadCoverageText(row.coverage);
    const isOpen = subscriptionCalendarIsOpen(id, totalSubscriptions);
    let calendarDetails = '';
    if (isOpen || totalSubscriptions <= SUBSCRIPTION_FOLD_THRESHOLD) {
      const calHtml = downloadCalendarHtml(row.coverage, id);
      if (calHtml) {
        calendarDetails = `<details class="download-subscription-calendar-details" ${isOpen ? 'open' : ''}>`
          + `<summary class="download-subscription-calendar-summary"><span>作品日历</span></summary>${calHtml}</details>`;
      }
    } else if (downloadCalendar(row.coverage).activeDays > 0) {
      calendarDetails = `<details class="download-subscription-calendar-details" data-calendar-lazy="1">`
        + `<summary class="download-subscription-calendar-summary"><span>作品日历</span></summary></details>`;
    }
    const mode = String(row.mode || 'manual');
    const meta = t('{escHtml} \u00b7 {escHtml2} \u00b7 起始 {escHtml3} \u00b7 上次同步 {escHtml4}', {
      escHtml: escHtml(String(row.service || '')),
      escHtml2: escHtml(String(row.user_id || '')),
      escHtml3: escHtml(since),
      escHtml4: escHtml(lastSync),
    });
    return `<div class="download-subscription-item" data-download-subscription="${id}"><div class="download-subscription-main">`
      + `<div class="download-subscription-title" data-i18n-skip>${escHtml(name)}</div>`
      + `<div class="download-subscription-meta">${meta}</div>`
      + `<div class="download-subscription-path" data-i18n-skip title="${escHtml(target)}">${escHtml(target)}</div>`
      + (coverage ? `<div class="download-subscription-coverage">${escHtml(coverage)}</div>` : '')
      + calendarDetails + downloadDayPostsHtml(id)
      + (row.last_error ? `<div class="download-subscription-error">${escHtml(String(row.last_error))}</div>` : '')
      + `</div><div class="download-subscription-item-actions">`
      + `<label class="download-subscription-mode" title="${t('自动：由轮次按已有记录补缺；手动：从全部作品里自己选着下')}">`
      + `<span>模式</span><select data-download-subscription-mode="${id}">`
      + `<option value="manual"${mode === 'manual' ? ' selected' : ''}>手动</option>`
      + `<option value="auto"${mode === 'auto' ? ' selected' : ''}>自动</option></select></label>`
      + `<label class="maintenance-auto-toggle" title="${t('停用后不再检查这个画师的新作品')}">`
      + `<input type="checkbox" data-download-subscription-toggle="${id}"${row.enabled ? ' checked' : ''}><span>启用</span></label>`
      + `<button class="btn btn-ghost" type="button" data-download-subscription-check="${id}"${roundBusy ? ' disabled' : ''}`
      + ` title="${t('只发现这个画师的新作品并重算每天的缺失，不下载文件')}">检查缺失</button>`
      + `<button class="btn btn-ghost" type="button" data-download-subscription-reconcile="${id}"${roundBusy ? ' disabled' : ''}`
      + ` title="${t('只读取这个画师的本地目录与账本，重算每篇作品的状态')}">核对本地</button>`
      + `<button class="btn btn-danger" type="button" data-download-subscription-delete="${id}">删除</button>`
      + `</div></div>`;
  }).join(''));
}

export function downloadEventWho(event) {
  return String(event?.artist_name || '').trim();
}

export function downloadEventText(event) {
  const message = t(String(event?.message || '').trim());
  const detail = t(String(event?.detail || '').trim());
  return detail ? t('{message}（{detail}）', { message, detail }) : message;
}

export function formatDownloadEventTime(value) {
  const date = new Date(String(value || ''));
  if (Number.isNaN(date.getTime())) return '';
  const pad = n => String(n).padStart(2, '0');
  return `${pad(date.getMonth() + 1)}-${pad(date.getDate())} ${pad(date.getHours())}:${pad(date.getMinutes())}`;
}

function renderDownloadLog() {
  const list = $('#downloadLogList');
  if (!list) return;
  const events = Array.isArray(state.downloadEvents) ? state.downloadEvents : [];
  if (state.downloadLoading && !events.length) {
    setHtmlIfChanged(list, '<div class="move-empty small">读取日志中</div>');
    downloadLogFold.hide();
    return;
  }
  if (!events.length) {
    setHtmlIfChanged(list, '<div class="move-empty small">暂无记录。点「检查缺哪些」或「立即同步全部」后会写入这里</div>');
    downloadLogFold.hide();
    return;
  }
  const { visible } = downloadLogFold.apply(events, {
    expandText: n => t('展开剩余 {hiddenCount} 条日志', { hiddenCount: n }),
    collapseText: '收起',
  });
  setHtmlIfChanged(list, visible.map(event => {
    const level = escHtml(String(event?.level || 'info').toLowerCase());
    const who = downloadEventWho(event);
    return `<div class="download-log-row" data-download-log-level="${level}">`
      + `<span class="download-log-time">${escHtml(formatDownloadEventTime(event?.created_at))}</span>`
      + `<span class="download-log-text">${who ? `<span class="download-log-who">${escHtml(who)}</span> &#183; ` : ''}`
      + `${escHtml(downloadEventText(event))}</span></div>`;
  }).join(''));
}

export async function refreshDownloadLog() {
  try {
    const result = await API.get('/api/pawchive/events?limit=' + DOWNLOAD_LOG_LIMIT);
    state.downloadEvents = Array.isArray(result?.events) ? result.events : [];
    renderDownloadLog();
  } catch (error) {
    if (!isAbortError(error)) toast('读取下载日志失败：' + (error.message || error), 'error');
  }
}

function renderDownloadSyncStatus() {
  const el = $('#downloadSyncStatus');
  const status = state.downloadSyncStatus;
  const running = Boolean(status && status.running);
  setElDisabled('#downloadSyncBtn', running || !state.downloadSettings?.enabled);
  setElDisabled('#downloadCheckBtn', running || !state.downloadSettings?.enabled);
  setElDisabled('#downloadReconcileBtn', running || isActionBusy('downloadReconcile'));
  if (!el) return;
  const check = String(status?.trigger || '') === 'check';
  if (running) { el.textContent = check ? '检查中' : '同步中'; return; }
  if (status?.last_error) {
    el.textContent = (check ? '上次检查失败：' : '上次同步失败：') + String(status.last_error);
    return;
  }
  const result = status?.last_summary;
  if (!result) { el.textContent = ''; return; }
  if (result.enabled === false) { el.textContent = '订阅下载未启用'; return; }
  if (result.claimable !== undefined) {
    el.textContent = t(
      '上次核对：{posts} 篇作品，{verified} 篇已核验，{confirmed} 篇已确认，{unverified} 篇待核验，{claimable} 篇可下载',
      {
        posts: Number(result.posts || 0),
        verified: Number(result.verified || 0),
        confirmed: Number(result.confirmed || 0),
        unverified: Number(result.unverified || 0),
        claimable: Number(result.claimable || 0),
      },
    );
    return;
  }
  const subscriptions = Number(result.synced_subscriptions || 0);
  const discovered = Number(result.discovered_posts || 0);
  const missing = Number(result.missing_days || 0);
  el.textContent = String(result.trigger || '') === 'check'
    ? t('上次检查：订阅 {subscriptions} 个，新增 {discovered} 篇，{missing} 天待补', { subscriptions, discovered, missing })
    : t('上次同步：订阅 {subscriptions} 个，新增 {discovered} 篇，下载 {Number} 个文件', {
      subscriptions, discovered, Number: Number(result.downloaded_files || 0),
    });
}

function readDownloadsSettingsFromForm() {
  const form = {
    enabled: elChecked('#downloadEnabledToggle'),
    auto_netdisk: elChecked('#downloadJdownloaderToggle'),
    auto_ingest: elChecked('#downloadAutoIngestToggle'),
    interval_hours: Number(elVal('#downloadIntervalSelect', '6') || 6),
    folder_template: elVal('#downloadFolderTemplateInput'),
    image_template: elVal('#downloadImageTemplateInput'),
    attachment_template: elVal('#downloadAttachmentTemplateInput'),
  };
  for (const { key } of DOWNLOAD_TYPES) form[`download_${key}`] = downloadTypeEnabled(key);
  return form;
}

export async function saveDownloadsSettings() {
  if (isActionBusy('downloadSettingsSave')) return;
  if (!state.downloadSettings) { toast('下载设置尚未读取，暂时无法保存', 'error'); return; }
  downloadSettingsSaveRevision += 1;
  const save = downloadSettingsForm.beginSave();
  const payload = readDownloadsSettingsFromForm();
  await runBusyAction('downloadSettingsSave', async () => {
    setElText('#downloadSettingsStatus', '保存中');
    const result = await API.putJson('/api/pawchive/settings', payload);
    if (save.commit()) {
      state.downloadSettings = result?.settings || payload;
      setElText('#downloadSettingsStatus', '已保存');
    } else {
      setElText('#downloadSettingsStatus', '');
    }
    logUiAction('download_settings_save', { enabled: Boolean(result?.settings?.enabled ?? payload.enabled) });
  }, {
    silentAbort: false,
    onError: error => {
      setElText('#downloadSettingsStatus', '');
      toast('保存下载设置失败：' + (error.message || error), 'error');
    },
    onFinally: () => {
      downloadSettingsSaveRevision += 1;
      renderDownloadsPanel();
    },
  });
}

export async function addDownloadSubscription() {
  if (isActionBusy('downloadSubscriptionAdd')) return;
  const url = elVal('#downloadSubscriptionUrl').trim();
  if (!url) { setElText('#downloadSubscriptionStatus', '请先填写作者主页链接'); return; }
  const artistSelect = $('#downloadSubscriptionArtistSelect');
  const bound = boundDownloadArtist();
  const explicitPath = artistSelect?.dataset?.createNew === '1' ? '' : String(artistSelect?.value || '').trim();
  const typedDir = elVal('#downloadSubscriptionArtistInput').trim();
  const targetDir = bound ? String(bound.path || '') : (explicitPath || downloadArtistNewFolderPath(typedDir));
  const parentDir = targetDir ? null : (downloadArtistParentLocation() || null);
  const sinceDate = elVal('#downloadSubscriptionSince').trim();
  await runBusyAction('downloadSubscriptionAdd', async () => {
    setElText('#downloadSubscriptionStatus', '添加中');
    const payload = { url, target_dir: targetDir || null, since_date: sinceDate || null };
    if (parentDir) payload.parent_dir = parentDir;
    const result = await API.postJson('/api/pawchive/subscriptions', payload);
    setElVal('#downloadSubscriptionUrl', '');
    resetDownloadArtistCombo();
    const name = result?.subscription?.artist_name || result?.subscription?.user_id || '';
    setElText('#downloadSubscriptionStatus', name ? t('已添加 {name}，见下方列表', { name }) : '已添加，见下方列表');
    logUiAction('download_subscription_add', {
      service_bound: Boolean(bound || explicitPath),
      typed_folder: Boolean(!bound && !explicitPath && typedDir),
    });
    await loadDownloadsPanel();
    const addedId = Number(result?.subscription?.id);
    if (Number.isFinite(addedId)) startSubscriptionRound(addedId, 'check');
  }, {
    silentAbort: false,
    onError: error => {
      setElText('#downloadSubscriptionStatus', '');
      toast('添加订阅失败：' + (error.message || error), 'error');
    },
    onFinally: renderDownloadsPanel,
  });
}

export function resetDownloadArtistCombo() {
  const select = $('#downloadSubscriptionArtistSelect');
  if (select) {
    select.value = '';
    if (select.dataset) delete select.dataset.createNew;
  }
  setElVal('#downloadSubscriptionArtistInput', '');
  closeDownloadArtistCombo();
  renderDownloadArtistFolder();
}

export async function deleteDownloadSubscription(id) {
  const subscriptionId = Number(id);
  if (!Number.isFinite(subscriptionId) || !window.confirm(t('删除这个订阅？已下载的文件不会删除。'))) return;
  try {
    await API.del(`/api/pawchive/subscriptions/${subscriptionId}`);
    logUiAction('download_subscription_delete', { id: subscriptionId });
    await loadDownloadsPanel();
  } catch (error) {
    toast('删除订阅失败：' + (error.message || error), 'error');
  }
}

export async function toggleDownloadSubscription(id, enabled) {
  const subscriptionId = Number(id);
  if (!Number.isFinite(subscriptionId)) return;
  try {
    await API.postJson(`/api/pawchive/subscriptions/${subscriptionId}/toggle`, { enabled: Boolean(enabled) });
    logUiAction('download_subscription_toggle', { id: subscriptionId, enabled: Boolean(enabled) });
  } catch (error) {
    toast('更新订阅状态失败：' + (error.message || error), 'error');
  }
  await loadDownloadsPanel();
}

export async function setDownloadSubscriptionMode(id, mode) {
  const subscriptionId = Number(id);
  if (!Number.isFinite(subscriptionId)) return;
  const next = String(mode) === 'auto' ? 'auto' : 'manual';
  await runBusyAction('downloadSubscriptionMode', async () => {
    try {
      await API.postJson(`/api/pawchive/subscriptions/${subscriptionId}/mode`, { mode: next });
      logUiAction('download_subscription_mode', { id: subscriptionId, mode: next });
    } catch (error) {
      toast('切换下载模式失败，已恢复原设置：' + (error.message || error), 'error');
    }
    await loadDownloadsPanel();
  }, { id, silentAbort: false, onFinally: renderDownloadsPanel });
}

async function startPawchiveRound({ key, id = '', url, fallbackStatus, logEvent, logMeta = {}, errorMsg, onFinally }) {
  await runBusyAction(key, async () => {
    try {
      const result = await API.postJson(url, {});
      applySyncStatus(result?.status || fallbackStatus);
      logUiAction(logEvent, logMeta);
    } catch (error) {
      let status = null;
      try { status = (await API.get('/api/pawchive/status'))?.status || null; } catch {}
      if (status?.running) applySyncStatus(status);
      else toast(errorMsg(error), 'error');
    }
  }, { id, silentAbort: false, onFinally });
}

export const startDownloadSync = () => startPawchiveRound({
  key: 'downloadSync', url: '/api/pawchive/sync', fallbackStatus: { running: true },
  logEvent: 'download_sync_start', errorMsg: e => '启动同步失败：' + (e.message || e),
  onFinally: renderDownloadSyncStatus,
});

export const checkDownloadMissing = () => startPawchiveRound({
  key: 'downloadCheck', url: '/api/pawchive/check', fallbackStatus: { running: true, trigger: 'check' },
  logEvent: 'download_check_start', errorMsg: e => '启动检查失败：' + (e.message || e),
  onFinally: renderDownloadSyncStatus,
});

export const reconcileDownloadLibrary = () => startPawchiveRound({
  key: 'downloadReconcile', url: '/api/pawchive/reconcile', fallbackStatus: { running: true, trigger: 'check' },
  logEvent: 'download_reconcile_start', errorMsg: e => '启动核对失败：' + (e.message || e),
  onFinally: renderDownloadSyncStatus,
});

function startSubscriptionRound(subscriptionId, action) {
  const label = action === 'reconcile' ? t('核对') : t('检查');
  return startPawchiveRound({
    key: 'downloadSubscriptionRound', id: subscriptionId,
    url: `/api/pawchive/subscriptions/${subscriptionId}/${action}`,
    fallbackStatus: { running: true, trigger: 'check' },
    logEvent: action === 'reconcile' ? 'download_reconcile_start' : 'download_check_start',
    logMeta: { id: subscriptionId },
    errorMsg: e => t('启动{label}失败：{error}', { label, error: e.message || e }),
    onFinally: renderDownloadsPanel,
  });
}

export function checkSubscriptionMissing(id) {
  const subId = Number(id);
  return Number.isFinite(subId) ? startSubscriptionRound(subId, 'check') : undefined;
}

export function reconcileSubscriptionLibrary(id) {
  const subId = Number(id);
  return Number.isFinite(subId) ? startSubscriptionRound(subId, 'reconcile') : undefined;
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
    if (!state.downloadSyncPolling || !canPollDownloadSync()) { stopDownloadSyncPolling(); return; }
    if (++attempts > SYNC_POLL_MAX) {
      stopDownloadSyncPolling();
      toast('同步仍在进行，请稍后刷新查看结果', 'error');
      return;
    }
    try {
      const status = (await API.get('/api/pawchive/status'))?.status || null;
      if (!state.downloadSyncPolling || state.mode !== 'moves') { stopDownloadSyncPolling(); return; }
      state.downloadSyncStatus = status;
      renderDownloadSyncStatus();
      if (!status || !status.running) {
        stopDownloadSyncPolling();
        state.downloadAllWorksRevision = Number(state.downloadAllWorksRevision || 0) + 1;
        await loadDownloadsPanel();
        return;
      }
    } catch {}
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

export {
  resetDownloadTemplates, rememberDownloadTemplateInput, insertDownloadTemplateToken,
  namingMigrationPreviewHtml, closeNamingMigration, openNamingMigrationPreview,
  selectNamingMigrationRule, applyNamingMigrationSwitch,
} from './downloads_naming.js';
export {
  downloadCoverageText, downloadDayMissing, downloadCalendar, DOWNLOAD_POST_STATES,
  downloadPostStateLabel, downloadAttemptStateLabel, downloadPostByHand, downloadOpenDay,
  openDownloadDay, loadDownloadDayPosts, loadMoreDownloadDayPosts, decideDownloadPost,
  downloadSelectionWorks, previewDownloadSelection, startDownloadSelection,
  loadDownloadPostAttempts, downloadAttemptText, downloadCandidateReason,
  loadDownloadCandidates, bindDownloadCandidate, stopDownloadPost, openDownloadPostFiles,
  downloadPostFiles, retryDownloadFile, importDownloadPost, verifyDownloadPost,
} from './downloads_calendar.js';
export {
  DOWNLOAD_WORKS_PAGE_SIZE, downloadWorksFilterActive, downloadWorksSelected,
  downloadWorksSelectAllActive, downloadWorksFilter, downloadWorksQuery,
  downloadWorksDayPosts, renderDownloadWorksArtistCombo, openDownloadWorksArtistCombo,
  closeDownloadWorksArtistCombo, moveDownloadWorksArtistComboActive,
  selectActiveDownloadWorksArtistCombo, pickDownloadWorksArtist, bindDownloadWorksArtistCombo,
  loadDownloadAllWorks, loadMoreDownloadWorks, openDownloadAllWorks,
  toggleDownloadWorkSelection, toggleDownloadWorksSelectAll, clearDownloadWorksSelection,
  setDownloadWorksFilter, applyDownloadWorksFilter, scheduleDownloadWorksSearch,
  findFolderMatchingDay, jumpToDownloadWorkFolder, deliverPostToNetdisk,
  renderDownloadAllWorks, downloadWorksSelection, downloadWorksPost,
  downloadWorksNetdiskSelection,
} from './downloads_works.js';
