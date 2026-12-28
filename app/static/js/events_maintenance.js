// Maintenance workbench, netdisk, organize, downloads, recycle, and character events.
// Demand-loaded only when entering maintenance mode, so it imports maintenance
// sub-modules directly rather than routing 154 calls through maintenance/lazy.js.

import { API } from './api.js';
import { state } from './store.js';
import { $, $$, debounce, isAbortError } from './utils.js';
import { toast } from './logging.js';
import { bindModalDialog } from './overlays.js';
import { handleComboboxKeydown } from './combobox.js';
import { syncBrowseUrl } from './router.js';
import { syncClearSearch, setCardRatio } from './views/sidebar.js';
import { setThemeMode } from './views/theme.js';
import {
  downloadTemplateInputSelector, saveDownloadCalendarOpen, errMsg,
  bindOn, bindClicks, bindDelegated, bindLazyPanel, runBusyAction, setPressed,
} from './views/maintenance/shared.js';
import { bindMaintenanceGuideDialogIfPresent } from './views/maintenance/lazy.js';
import * as maintIndex from './views/maintenance/index.js';
import * as overview from './views/maintenance/overview.js';
import * as paths from './views/maintenance/paths.js';
import * as organize from './views/maintenance/organize.js';
import * as characters from './views/maintenance/characters.js';
import * as records from './views/maintenance/records.js';
import * as downloads from './views/maintenance/downloads.js';
import * as netdisk from './views/maintenance/netdisk.js';
import { applyMode } from './events.js';

const SEARCH_DEBOUNCE_MS = 140;

const toastMaintError = err => {
  if (!isAbortError(err)) toast('维护页面刷新失败：' + errMsg(err), 'error');
};

function bindButtonKeyActivation(el, activate, matchEvent = () => true) {
  if (!el) return;
  el.addEventListener('keydown', e => {
    if (!matchEvent(e)) return;
    if (e.key === 'Enter') { e.preventDefault(); activate(e); }
    else if (e.key === ' ' || e.key === 'Spacebar') e.preventDefault();
  });
  el.addEventListener('keyup', e => {
    if (matchEvent(e) && (e.key === ' ' || e.key === 'Spacebar')) { e.preventDefault(); activate(e); }
  });
}

function bindTablistKeyboardNav(tablist, onActivate, { allowVertical = false } = {}) {
  if (!tablist || tablist.dataset?.tablistKeyboardBound === '1') return;
  if (tablist.dataset) tablist.dataset.tablistKeyboardBound = '1';
  tablist.addEventListener('keydown', e => {
    const isNext = e.key === 'ArrowRight' || (allowVertical && e.key === 'ArrowDown');
    const isPrev = e.key === 'ArrowLeft' || (allowVertical && e.key === 'ArrowUp');
    if (!isNext && !isPrev && e.key !== 'Home' && e.key !== 'End') return;
    const cur = e.target instanceof Element ? e.target.closest('[role="tab"]') : null;
    if (!cur || !tablist.contains(cur)) return;
    const tabs = Array.from(tablist.querySelectorAll('[role="tab"]')).filter(el => !el.disabled && !el.hidden);
    const idx = tabs.indexOf(cur);
    if (!tabs.length || idx < 0) return;
    const nextIdx = isNext ? (idx + 1) % tabs.length
      : isPrev ? (idx - 1 + tabs.length) % tabs.length
      : (e.key === 'Home' ? 0 : tabs.length - 1);
    const nextTab = tabs[nextIdx];
    if (!nextTab || nextTab === cur) return;
    e.preventDefault();
    nextTab.focus?.();
    if (typeof onActivate === 'function') onActivate(nextTab);
    else nextTab.click?.();
  });
}

function bindDebouncedSearch(sel, stateKey, onRender, delay = SEARCH_DEBOUNCE_MS) {
  const run = debounce(onRender, delay);
  return bindOn(sel, 'input', e => { state[stateKey] = e.target.value; run(); });
}

function bindEnterEscape(el, onEnter, onEscape) {
  bindOn(el, 'keydown', e => {
    if (e.isComposing || e.keyCode === 229) return;
    if (e.key === 'Enter') { e.preventDefault(); onEnter(e); }
    else if (e.key === 'Escape' && onEscape) { e.preventDefault(); onEscape(e); }
  });
}

function bindScrollBottom(sel, threshold, onNearBottom) {
  const el = $(sel);
  if (!el) return;
  let raf = 0;
  el.addEventListener('scroll', () => {
    if (raf) return;
    raf = requestAnimationFrame(() => {
      raf = 0;
      if (el.scrollTop + el.clientHeight >= el.scrollHeight - threshold) onNearBottom();
    });
  }, { passive: true });
}

function bindNetdiskPanel() {
  bindClicks({
    '#netdiskSaveBtn': netdisk.saveNetdiskSettings,
    '#netdiskTestBtn': netdisk.testNetdiskConnection,
    '#netdiskPathCheckBtn': netdisk.checkNetdiskPaths,
    '#netdiskScriptBtn': netdisk.generateNetdiskScript,
    '#netdiskResetPairingBtn': netdisk.resetNetdiskPairing,
    '#netdiskScriptCopyBtn': netdisk.copyNetdiskScript,
    '#netdiskConnectBtn': netdisk.connectNetdisk,
    '#netdiskDisconnectBtn': netdisk.disconnectNetdisk,
    '#netdiskDispatchResolveBtn': netdisk.resolveNetdiskDispatchPost,
    '#netdiskDispatchSubmitBtn': netdisk.submitNetdiskDispatch,
  });
  bindEnterEscape('#netdiskDispatchInput', () => netdisk.resolveNetdiskDispatchPost());
  const panel = $('#netdiskPanel');
  if (!panel) return;
  for (const evt of ['change', 'input']) {
    panel.addEventListener(evt, e => {
      if (!e?.target?.closest('#netdiskDispatchSection, #netdiskJobHead')) netdisk.markNetdiskSettingsDirty();
    });
  }
  bindDebouncedSearch('#netdiskJobSearch', 'netdiskJobSearch', () => netdisk.renderNetdiskJobs());
  bindDelegated(panel, 'click', [
    ['[data-netdisk-filter]', btn => netdisk.setNetdiskJobFilter(btn.dataset.netdiskFilter || 'all')],
    ['#netdiskJobsFoldBtn', () => netdisk.toggleNetdiskJobsFold()],
    ['[data-netdisk-job-action]', b => netdisk.runNetdiskJobAction(
      b.dataset.netdiskJob || '', b.dataset.netdiskJobAction,
    )],
  ]);
}

function bindOrganizeAndDirectoryEvents() {
  bindClicks({
    '#organizeArtistPrevBtn': () => organize.stepOrganizeArtist('prev'),
    '#organizeArtistNextBtn': () => organize.stepOrganizeArtist('next'),
    '#archiveProfileSaveBtn': organize.saveArchiveSettings,
    '#archivePlansRefreshBtn': () => organize.refreshArchivePlans(),
    '#archivePlansPreviewBtn': organize.previewArchivePlans,
    '#archivePlansApplyBtn': organize.applyArchiveTemplate,
    '#archivePlansConfirmAllBtn': organize.toggleAllArchivePlansConfirmation,
    '#archivePlansDryRunBtn': () => organize.executeArchivePlans(true),
    '#archivePlansExecuteBtn': () => organize.executeArchivePlans(false),
    '#archivePlansFoldBtn': organize.toggleArchivePlansFold,
    '#artistFolderMovePreviewBtn': organize.previewArtistFolderMove,
    '#artistFolderMoveBrowseBtn': () => organize.openDirectoryPicker(
      'artistMove', $('#artistFolderMoveBrowseBtn'),
    ),
    '#artistFolderMoveExecuteBtn': organize.executeArtistFolderMove,
    '#artistFolderMoveDirectoryCloseBtn': organize.closeDirectoryPicker,
    '#artistFolderMoveDirectoryUpBtn': () => organize.loadDirectoryPicker(
      state.directoryPickerPath.split('/').slice(0, -1).join('/'),
    ),
    '#artistFolderMoveDirectorySelectBtn': organize.chooseDirectoryPicker,
  });
  const onRuleEdit = () => { organize.syncArchiveRuleDirtyState(); organize.scheduleArchiveDraftPreview(); };
  bindOn('#organizeArtistSelect', 'change', e => organize.switchOrganizeArtist(e.target.value));
  bindOn('#archiveTemplateInput', 'input', onRuleEdit);
  bindOn('#archiveCollisionSelect', 'change', onRuleEdit);
  bindOn('#artistFolderMoveForm', 'submit', e => { e.preventDefault(); organize.previewArtistFolderMove(); });
  bindOn('#artistFolderMoveRoot', 'change', () => {
    state.artistFolderMoveParentPath = '';
    organize.invalidateArtistFolderMovePreview();
  });
  bindOn('#artistFolderMoveDestination', 'input', organize.invalidateArtistFolderMovePreview);
  if ($('#artistFolderMoveDirectoryDialog')) {
    bindModalDialog($('#artistFolderMoveDirectoryDialog'), { onClose: organize.closeDirectoryPicker });
  }
  $$('.archive-token-strip [data-insert-token]').forEach(token => {
    const activate = () => {
      const input = $('#archiveTemplateInput');
      if (!input || input.disabled) return;
      const val = token.dataset.insertToken || token.textContent || '';
      const start = input.selectionStart ?? input.value.length;
      const end = input.selectionEnd ?? input.value.length;
      input.value = input.value.slice(0, start) + val + input.value.slice(end);
      input.focus();
      input.setSelectionRange(start + val.length, start + val.length);
      onRuleEdit();
    };
    token.addEventListener('click', activate);
    bindButtonKeyActivation(token, activate);
  });
  bindDelegated('#archivePlanList', 'click', [
    ['[data-archive-plan-undo]', el => organize.undoArchivePlan(el.dataset.archivePlanUndo)],
    ['[data-archive-plan-confirm]', el => organize.toggleArchivePlanConfirmation(el.dataset.archivePlanConfirm)],
    ['[data-archive-plan-jump]', el => organize.jumpToArchivePlanFolder(el.dataset.archivePlanJump)],
    ['[data-archive-plan-annotate]', el => organize.annotateArchivePlan(el.dataset.archivePlanAnnotate)],
    ['[data-archive-plan-pick-date]', el => organize.pickArchivePlanDate(
      el.dataset.archivePlanFolder, el.dataset.archivePlanPickDate,
    )],
  ]);
  bindDebouncedSearch('#archivePlanSearch', 'archivePlanSearch', () => organize.renderArchiveWorkbench());
  bindDelegated('#archivePlanFilterTags', 'click', [
    ['[data-archive-plan-filter]', b => organize.setArchivePlanFilter(b.dataset.archivePlanFilter || 'all')],
  ]);
  bindDelegated('#artistFolderMoveDirectoryList', 'click', [
    ['[data-artist-folder-directory]', el => organize.loadDirectoryPicker(
      [state.directoryPickerPath, el.dataset.artistFolderDirectory].filter(Boolean).join('/'),
    )],
  ]);
  bindDelegated('#artistFolderMoveDirectoryPath', 'click', [
    ['[data-artist-folder-breadcrumb]', el => organize.loadDirectoryPicker(
      el.dataset.artistFolderBreadcrumb || '',
    )],
  ]);
  bindOn('#artistFolderMoveDirectorySearch', 'input', e => {
    state.directoryPickerFilter = e.target.value;
    organize.renderDirectoryPicker();
  });
  bindOn('#artistFolderMoveDirectorySearch', 'keydown', e => {
    if (e.key !== 'Escape') return;
    e.stopPropagation();
    if (e.target.value) {
      e.target.value = '';
      state.directoryPickerFilter = '';
      organize.renderDirectoryPicker();
    } else organize.closeDirectoryPicker();
  });
}

function bindDownloadsEvents() {
  bindClicks({
    '#downloadSettingsSaveBtn': downloads.saveDownloadsSettings,
    '#downloadCheckBtn': downloads.checkDownloadMissing,
    '#downloadReconcileBtn': downloads.reconcileDownloadLibrary,
    '#downloadLogRefreshBtn': downloads.refreshDownloadLog,
    '#downloadLogFoldBtn': downloads.toggleDownloadLogFold,
    '#downloadSubscriptionCalendarsBtn': downloads.toggleAllSubscriptionCalendars,
    '#downloadSubscriptionsFoldBtn': downloads.toggleDownloadSubscriptionsFold,
    '#downloadTemplateResetBtn': downloads.resetDownloadTemplates,
    '#downloadSyncBtn': downloads.startDownloadSync,
    '#downloadSubscriptionFolderBrowseBtn': () => organize.openDirectoryPicker(
      'downloadArtist', $('#downloadSubscriptionFolderBrowseBtn'),
    ),
    '#downloadWorksClearBtn': () => downloads.clearDownloadWorksSelection(),
    '#downloadWorksDownloadBtn': async () => downloads.downloadWorksSelection(
      await downloads.downloadWorksSelected(),
    ),
    '#downloadWorksNetdiskBtn': async () => downloads.downloadWorksNetdiskSelection(
      await downloads.downloadWorksSelected(),
    ),
  });

  bindDebouncedSearch(
    '#downloadSubscriptionSearch', 'downloadSubscriptionSearch', () => downloads.renderDownloadSubscriptions(),
  );
  bindDelegated('#downloadSubscriptionTags', 'click', [
    ['[data-download-subscription-filter]', b => downloads.setDownloadSubscriptionFilter(
      b.dataset.downloadSubscriptionFilter || 'all',
    )],
  ]);

  const settingsPanel = $('#downloadSettingsPanel');
  if (settingsPanel) {
    bindDelegated(settingsPanel, 'click', [
      ['[data-download-type]', el => downloads.toggleDownloadType(el.dataset.downloadType)],
    ]);
    for (const evt of ['change', 'input']) {
      settingsPanel.addEventListener(evt, () => downloads.markDownloadSettingsDirty());
    }
  }
  bindOn('#downloadSubscriptionForm', 'submit', e => { e.preventDefault(); downloads.addDownloadSubscription(); });

  const artistInput = $('#downloadSubscriptionArtistInput');
  if (artistInput) {
    artistInput.addEventListener('focus', downloads.openDownloadArtistCombo);
    artistInput.addEventListener('click', () => {
      if ($('#downloadSubscriptionArtistListbox')?.hidden) downloads.openDownloadArtistCombo();
    });
    artistInput.addEventListener('input', () => {
      const hidden = $('#downloadSubscriptionArtistSelect');
      if (hidden) {
        hidden.value = '';
        if (hidden.dataset) delete hidden.dataset.createNew;
      }
      downloads.openDownloadArtistCombo();
      downloads.renderDownloadArtistFolder();
    });
    artistInput.addEventListener('keydown', e => handleComboboxKeydown(e, {
      isOpen: () => !$('#downloadSubscriptionArtistListbox')?.hidden,
      onMove: downloads.moveDownloadArtistComboActive,
      onSelect: downloads.selectActiveDownloadArtistCombo,
      onClose: downloads.closeDownloadArtistCombo,
    }, { selectOnlyWhenOpen: true }));
  }
  bindDelegated('#downloadSubscriptionArtistListbox', 'click', [
    ['[data-download-artist-value]', opt => {
      downloads.pickDownloadArtist(opt.dataset.downloadArtistValue, {
        createNew: opt.dataset.downloadArtistCreate === '1',
      });
      downloads.renderDownloadArtistCombo();
    }],
  ]);
  bindOn('#downloadSubscriptionRoot', 'change', e => {
    state.downloadArtistRootIndex = Number(e.target.value) || 0;
    state.downloadArtistParentPath = '';
    downloads.renderDownloadArtistFolder();
  });

  for (const id of ['folder', 'image', 'attachment']) {
    const sel = downloadTemplateInputSelector(id);
    if (sel) bindOn(sel, 'focus', () => downloads.rememberDownloadTemplateInput(id));
  }
  $$('.download-token-strip [data-download-token]').forEach(token => {
    const activate = () => downloads.insertDownloadTemplateToken(
      token.dataset.downloadToken || token.textContent || '',
    );
    token.addEventListener('click', activate);
    bindButtonKeyActivation(token, activate);
  });

  const subList = $('#downloadSubscriptionList');
  if (subList) {
    const activateDay = target => {
      const day = target.closest('[data-download-day]');
      const item = day && subList.contains(day) ? day.closest('[data-download-subscription]') : null;
      if (!item) return false;
      downloads.openDownloadDay(item.dataset.downloadSubscription, day.dataset.downloadDay);
      return true;
    };
    subList.addEventListener('toggle', e => {
      const details = e.target?.closest?.('.download-subscription-calendar-details');
      const item = details?.closest('[data-download-subscription]');
      if (!item) return;
      const subId = Number(item.dataset?.downloadSubscription);
      if (Number.isFinite(subId)) saveDownloadCalendarOpen(subId, Boolean(details.open));
      if (details.open && details.dataset?.calendarLazy === '1') {
        downloads.hydrateLazySubscriptionCalendar(details);
      }
    }, true);
    bindDelegated(subList, 'click', [
      ['[data-download-subscription-delete]', el => downloads.deleteDownloadSubscription(
        el.dataset.downloadSubscriptionDelete,
      )],
      ['[data-download-subscription-check]', el => downloads.checkSubscriptionMissing(
        el.dataset.downloadSubscriptionCheck,
      )],
      ['[data-download-subscription-reconcile]', el => downloads.reconcileSubscriptionLibrary(
        el.dataset.downloadSubscriptionReconcile,
      )],
      ['[data-download-post-decision]', el => downloads.decideDownloadPost(
        el.dataset.downloadPostId, el.dataset.downloadPostDecision,
      )],
      ['[data-download-post-candidate-bind]', el => downloads.bindDownloadCandidate(
        el.dataset.downloadPostCandidateBind, el.dataset.downloadCandidatePath,
      )],
      ['[data-download-post-stop]', el => downloads.stopDownloadPost(el.dataset.downloadPostStop)],
      ['[data-download-post-import]', el => downloads.importDownloadPost(el.dataset.downloadPostImport)],
      ['[data-download-post-files]', el => downloads.openDownloadPostFiles(el.dataset.downloadPostFiles)],
      ['[data-download-file-retry]', el => downloads.retryDownloadFile(
        el.dataset.downloadFilePost, el.dataset.downloadFileRetry,
      )],
      ['[data-download-post-verify]', el => downloads.verifyDownloadPost(el.dataset.downloadPostVerify)],
      ['[data-download-post-candidates]', el => downloads.loadDownloadCandidates(
        el.dataset.downloadPostCandidates,
      )],
      ['[data-download-post-naming]', el => downloads.openNamingMigrationPreview(el.dataset.downloadPostNaming)],
      ['[data-download-day-more]', () => downloads.loadMoreDownloadDayPosts()],
      ['[data-download-post-fetch]', el => downloads.downloadPostByHand(el.dataset.downloadPostFetch)],
      ['[data-download-day]', el => { activateDay(el); }],
    ]);
    subList.addEventListener('keydown', e => {
      if ((e.key === 'Enter' || e.key === ' ') && e.target instanceof Element && activateDay(e.target)) {
        e.preventDefault();
      }
    });
    bindDelegated(subList, 'change', [
      ['[data-download-subscription-mode]', el => downloads.setDownloadSubscriptionMode(
        el.dataset.downloadSubscriptionMode, el.value,
      )],
      ['[data-download-subscription-toggle]', el => downloads.toggleDownloadSubscription(
        el.dataset.downloadSubscriptionToggle, el.checked,
      )],
    ]);
  }

  const worksPanel = $('#downloadWorksPanel');
  if (worksPanel) {
    let lastDownloadPickShiftKey = false;
    bindDelegated(worksPanel, 'click', [
      ['[data-download-works-pick]', (_el, e) => { lastDownloadPickShiftKey = Boolean(e.shiftKey); }],
      ['[data-download-works-jump-day]', el => downloads.jumpToDownloadWorkFolder(
        el.dataset.downloadWorksJumpArtist, el.dataset.downloadWorksJumpDay, el.dataset.downloadWorksJumpTitle || '',
      )],
      ['[data-download-works-fetch]', el => downloads.downloadWorksPost(el.dataset.downloadWorksFetch)],
      ['[data-download-works-netdisk]', el => downloads.deliverPostToNetdisk(el.dataset.downloadWorksNetdisk)],
    ]);
    bindScrollBottom('#downloadWorksList', 150, () => {
      if (!state.downloadAllWorks?.loading && state.downloadAllWorks?.next_cursor) {
        downloads.loadMoreDownloadWorks();
      }
    });
    downloads.bindDownloadWorksArtistCombo();
    bindOn('#downloadWorksArtistInput', 'input', e => {
      if (e.isComposing) return;
      const hidden = $('#downloadWorksArtist');
      if (hidden && !e.target.value.trim() && (hidden.value || state.downloadAllFilter?.artistId != null)) {
        hidden.value = '';
        downloads.applyDownloadWorksFilter({ artistId: null });
      }
    });
    bindDelegated(worksPanel, 'change', [
      ['[data-download-works-pick]', el => {
        const shift = lastDownloadPickShiftKey;
        lastDownloadPickShiftKey = false;
        downloads.toggleDownloadWorkSelection(el.dataset.downloadWorksPick, el.checked, { shift });
      }],
      ['#downloadWorksSelectAll', el => downloads.toggleDownloadWorksSelectAll(el.checked)],
      ['#downloadWorksArtist', el => downloads.applyDownloadWorksFilter({
        artistId: el.value ? Number(el.value) : null,
      })],
      ['#downloadWorksDay', el => downloads.applyDownloadWorksFilter({ day: el.value || '' })],
      ['#downloadWorksState', el => downloads.applyDownloadWorksFilter({ state: el.value || '' })],
    ]);
    bindDelegated(worksPanel, 'input', [
      ['#downloadWorksSearch', el => downloads.scheduleDownloadWorksSearch(el.value)],
    ]);
  }
}

function bindRecordsEvents() {
  bindClicks({
    '#recycleRefreshBtn': () => records.loadRecycleBin(),
    '#recycleClearBtn': () => records.clearRecycleBin(),
    '#operationErrorsFoldBtn': records.toggleOperationErrorsFold,
    '#recycleStrategySystemBtn': () => records.setRecycleStrategy('system'),
    '#recycleStrategyAppBtn': () => records.setRecycleStrategy('app'),
    '#recycleViewGridBtn': () => records.setRecycleViewMode('grid'),
    '#recycleViewTableBtn': () => records.setRecycleViewMode('table'),
    '#recycleBatchRestoreBtn': () => records.batchRestoreRecycleEntries(),
    '#recycleBatchPurgeBtn': () => records.batchPurgeRecycleEntries(),
    '#recycleBatchCancelBtn': () => records.clearRecycleSelection(),
  });
  bindOn('#recycleSelectAll', 'change', e => records.selectAllRecycleEntries(e.target.checked));
  bindDebouncedSearch('#recycleSearchInput', 'recycleSearchQuery', () => records.renderRecycleBin());
  if ($('#operationLogFilter')) {
    bindTablistKeyboardNav($('#operationLogFilter'), tab => records.setOperationHistoryFilter(
      tab.dataset.operationFilter || 'all',
    ));
  }
  bindDelegated('#operationHistoryPanel', 'click', [
    ['[data-operation-filter]', b => records.setOperationHistoryFilter(b.dataset.operationFilter || 'all')],
    ['#operationSuccessFoldBtn', () => records.toggleOperationHistoryFold()],
  ]);
  bindDelegated('#recycleBinList', 'click', [
    ['[data-recycle-restore]', el => records.restoreRecycleEntry(el.dataset.recycleRestore)],
    ['[data-recycle-record-only]', el => records.purgeRecycleEntry(
      el.dataset.recycleRecordOnly, { recordOnly: true },
    )],
    ['[data-recycle-purge]', el => records.purgeRecycleEntry(el.dataset.recyclePurge)],
    ['[data-recycle-table-select-all]', el => records.selectAllRecycleEntries(el.checked)],
    ['[data-recycle-check]', (el, e) => {
      e.stopPropagation();
      records.toggleRecycleSelection(el.dataset.recycleCheck, { shift: e.shiftKey });
    }],
    ['[data-recycle-id]', (el, e) => {
      if (e.target instanceof Element && e.target.closest('button, a, input, select')) return false;
      records.toggleRecycleSelection(el.dataset.recycleId, { shift: e.shiftKey });
    }],
  ]);
  bindDelegated('#recycleBinMore', 'click', [
    ['[data-recycle-load-more]', () => records.loadRecycleBin({ append: true })],
  ]);
}

function bindCharacterInlineBox({ boxSel, nameSel, seriesSel, toggleSel, submitSel, cancelSel, getInitial, onSubmit }) {
  const box = $(boxSel);
  const nameInput = $(nameSel);
  const seriesInput = $(seriesSel);
  const close = () => {
    if (!box) return;
    box.hidden = true;
    if (getInitial === null) {
      if (nameInput) nameInput.value = '';
      if (seriesInput) seriesInput.value = '';
    }
  };
  const open = () => {
    if (!box || !nameInput) return;
    const init = getInitial ? getInitial() : { name: '', series: '' };
    if (!init) return;
    box.hidden = false;
    nameInput.value = init.name;
    if (seriesInput) seriesInput.value = init.series;
    nameInput.focus();
  };
  const submit = async () => {
    if (!nameInput) return;
    const name = nameInput.value.trim();
    if (!name) { toast('请输入角色名称', 'warning'); nameInput.focus(); return; }
    if (await onSubmit(name, seriesInput ? seriesInput.value.trim() : '')) close();
  };
  bindClicks({
    [toggleSel]: () => (box && !box.hidden ? close() : open()),
    [submitSel]: submit,
    [cancelSel]: close,
  });
  for (const el of [nameInput, seriesInput]) bindEnterEscape(el, submit, close);
  return { open, close };
}

function bindCharactersEvents() {
  const startImport = () => {
    const scopeSel = $('#characterImportScopeSelect');
    if (!state.currentArtist && scopeSel && scopeSel.value !== 'all') scopeSel.value = 'all';
    const scope = scopeSel?.value === 'all' ? 'all' : 'artist';
    if (scope === 'artist' && !state.currentArtist) { toast('请先在上方选择画师', 'error'); return; }
    characters.importCharacterLibraryReferences({
      scope,
      body: scope === 'artist' ? { artist_id: state.currentArtist.id, limit_per_tag: 3 } : { limit_per_tag: 3 },
    });
  };

  const createBox = bindCharacterInlineBox({
    boxSel: '#characterCreateBox',
    nameSel: '#characterCreateInput',
    seriesSel: '#characterCreateSeriesInput',
    toggleSel: '#characterCreateBtn',
    submitSel: '#characterCreateConfirmBtn',
    cancelSel: '#characterCreateCancelBtn',
    getInitial: null,
    onSubmit: (name, series) => characters.createCharacter(name, series),
  });
  const editBox = bindCharacterInlineBox({
    boxSel: '#characterEditBox',
    nameSel: '#characterEditNameInput',
    seriesSel: '#characterEditSeriesInput',
    toggleSel: '#characterEditBtn',
    submitSel: '#characterEditSaveBtn',
    cancelSel: '#characterEditCancelBtn',
    getInitial: () => {
      const cid = state.characterLibrarySelectedCharacterId;
      if (!cid) { toast('请先选择角色', 'error'); return null; }
      const cur = (state.characterLibrary?.summary?.characters || []).find(c => Number(c.id) === Number(cid));
      return { name: String(cur?.name || ''), series: String(cur?.series || '') };
    },
    onSubmit: (name, series) => {
      const cid = state.characterLibrarySelectedCharacterId;
      return cid ? characters.updateCharacter(cid, { name, series }) : false;
    },
  });

  bindClicks({
    '#characterImportBtn': startImport,
    '#characterRebuildIndexBtn': characters.rebuildCharacterIndex,
    '#characterLibrarySearchClearBtn': () => {
      const inp = $('#characterLibrarySearchInput');
      if (inp) inp.value = '';
      state.characterLibrarySearchQuery = '';
      characters.renderCharacterLibrary();
      inp?.focus();
    },
    '#characterLibraryBackBtn': () => characters.setCharacterLibraryMobileView('characters'),
    '#characterUnverifiedFilterBtn': () => characters.toggleCharacterUnverifiedFilter(),
    '#characterDiscoverCandidatesBtn': () => characters.discoverCharacterReferenceCandidates(
      state.characterLibrarySelectedCharacterId,
    ),
    '#characterClusterDiscoverBtn': () => characters.discoverCharacterClusters(
      Number($('#characterClusterArtistSelect')?.value || state.characterClusterArtistId || state.currentArtist?.id || 0),
    ),
    '#characterClusterNextBatchBtn': () => {
      const d = state.characterClusterDiscovery;
      const nextAfter = Number(d?.next_after_item_id || 0);
      const aid = Number(
        d?.artist_id || $('#characterClusterArtistSelect')?.value || state.characterClusterArtistId || state.currentArtist?.id || 0,
      );
      if (aid && nextAfter > 0) characters.discoverCharacterClusters(aid, { afterItemId: nextAfter });
    },
    '#characterClusterCommitAllBtn': () => characters.commitCharacterClusterDecisions(),
    '#characterClustersFoldBtn': characters.toggleCharacterClustersFold,
  });

  bindOn('#characterLibrarySeriesFilter', 'change', e => {
    state.characterLibrarySeriesFilter = e.target.value || '';
    characters.renderCharacterLibrary();
  });
  bindOn('#characterImportScopeSelect', 'change', () => characters.renderCharacterLibrary());
  bindDebouncedSearch(
    '#characterLibrarySearchInput', 'characterLibrarySearchQuery', () => characters.renderCharacterLibrary(), 150,
  );
  bindOn('#characterLibrarySearchInput', 'keydown', e => {
    if (e.isComposing || e.keyCode === 229 || e.key !== 'Escape') return;
    e.stopPropagation();
    e.target.value = '';
    state.characterLibrarySearchQuery = '';
    characters.renderCharacterLibrary();
  });
  bindDelegated('#characterImportJobContainer', 'click', [
    ['[data-character-import-cancel]', b => characters.cancelCharacterImportJob(b.dataset.characterImportCancel)],
  ]);
  bindDelegated('#characterList', 'click', [
    ['[data-character-delete]', b => {
      const id = Number(b.dataset.characterDelete);
      if (id === Number(state.characterLibrarySelectedCharacterId)) editBox.close();
      characters.deleteCharacter(id);
    }],
    ['[data-character-search]', b => {
      const query = b.dataset.characterSearch;
      if (!query) return;
      const input = $('#searchInput');
      if (input) input.value = query;
      state.search = query;
      syncClearSearch();
      applyMode('browse');
      syncBrowseUrl('push');
    }],
    ['[data-character-library-goto]', b => characters.gotoCharacterLibraryPanel(b.dataset.characterLibraryGoto)],
    ['[data-character-create-trigger]', createBox.open],
    ['[data-character-import-trigger]', startImport],
    ['[data-character-select], .character-card-shell', el => {
      const btn = el.matches?.('[data-character-select]') ? el : el.querySelector('[data-character-select]');
      const cid = Number(btn?.dataset?.characterSelect);
      if (!cid) return;
      if (Number(state.characterLibrarySelectedCharacterId) !== cid) editBox.close();
      state.characterLibrarySelectedCharacterId = cid;
      characters.openCharacterReferences();
      characters.loadCharacterLibrary({ characterId: cid, referencesOnly: true });
    }],
  ]);
  const viewsEl = $('#characterLibraryViews');
  if (viewsEl) {
    bindDelegated(viewsEl, 'click', [
      ['[data-character-library-view]', b => characters.setCharacterLibraryMobileView(
        b.dataset.characterLibraryView,
      )],
    ]);
    bindTablistKeyboardNav(viewsEl, tab => characters.setCharacterLibraryMobileView(
      tab.dataset.characterLibraryView,
    ));
  }
  const uploadInput = $('#characterReferenceUploadInput');
  if ($('#characterReferenceUploadBtn') && uploadInput) {
    bindOn('#characterReferenceUploadBtn', 'click', () => {
      if (!state.characterLibrarySelectedCharacterId) { toast('请先选择角色', 'error'); return; }
      uploadInput.click();
    });
    uploadInput.addEventListener('change', () => {
      const file = uploadInput.files?.[0];
      uploadInput.value = '';
      if (file) characters.uploadCharacterReference(state.characterLibrarySelectedCharacterId, file);
    });
  }
  bindDelegated('#characterReferenceList', 'click', [
    ['[data-character-reference-verify-all]', b => characters.verifyAllCharacterReferences(
      Number(b.dataset.characterReferenceVerifyAll),
    )],
    ['[data-character-reference-verify]', b => characters.verifyCharacterReference(
      Number(b.dataset.characterId), Number(b.dataset.characterReferenceVerify),
    )],
    ['[data-character-reference-delete]', b => characters.deleteCharacterReference(
      Number(b.dataset.characterId), Number(b.dataset.characterReferenceDelete),
    )],
  ]);
  bindOn('#characterClusterArtistSelect', 'change', e => {
    state.characterClusterArtistId = Number(e.target.value || 0) || null;
    characters.renderCharacterClusterPanel();
  });
  bindDelegated('#characterClusterPrefilter', 'click', [
    ['[data-cluster-apply-prefilter]', () => characters.applyCharacterClusterPrefilter()],
  ]);
  bindDelegated('#characterClusterList', 'click', [
    ['[data-cluster-hint-cluster]', b => characters.applyCharacterClusterHint(
      Number(b.dataset.clusterHintCluster), b.dataset.clusterHintName || '', b.dataset.clusterMatchedHint || '',
    )],
    ['[data-cluster-commit-one]', b => characters.commitCharacterClusterDecisions([
      Number(b.dataset.clusterCommitOne),
    ])],
  ]);
  bindOn('#characterClusterList', 'input', e => {
    const el = e.target instanceof Element ? e.target : null;
    if (el?.dataset.clusterName) {
      characters.updateCharacterClusterDraft(Number(el.dataset.clusterName), { name: el.value });
    } else if (el?.dataset.clusterSeries) {
      characters.updateCharacterClusterDraft(
        Number(el.dataset.clusterSeries),
        { series: el.value },
      );
    }
  });
  bindOn('#characterClusterList', 'change', e => {
    const el = e.target instanceof Element ? e.target : null;
    if (el?.dataset.clusterVerdict) {
      characters.updateCharacterClusterDraft(Number(el.dataset.clusterVerdict), { verdict: el.value });
      characters.renderCharacterClusterPanel();
    } else if (el?.dataset.clusterMulti) {
      characters.updateCharacterClusterDraft(Number(el.dataset.clusterMulti), { isMultiShot: Boolean(el.checked) });
    }
  });
}

function bindLazySubPanels() {
  const loadStacks = () => import('./views/stacks.js');
  const loadAuto = () => import('./views/maintenance/automation.js');
  bindLazyPanel('#stackManagePanel', 'stacksBound', loadStacks, {
    onOpen: call => call('loadStacksPanel', { quiet: true }),
    clicks: {
      '#phashBackfillBtn': 'triggerPhashBackfill',
      '#stacksAutoGroupBtn': 'triggerStacksAutoGroup',
      '#stacksRefreshBtn': 'loadStacksPanel',
    },
    delegated: [['#stacksManageList', [
      ['[data-stack-compare]', (b, call) => call('compareStackById', b.dataset.stackCompare)],
      ['[data-stack-resolve]', (b, call) => call('resolveQualityStack', b.dataset.stackResolve, b.dataset.keepId)],
      ['[data-stack-ungroup]', (b, call) => call('ungroupStack', b.dataset.stackUngroup)],
    ]]],
  });
  bindLazyPanel('#aiPipelinePanel', 'aiBound', loadAuto, {
    onOpen: 'loadAiPipelinePanel',
    clicks: {
      '#aiPipelineRefreshBtn': 'loadAiPipelinePanel',
      '#ccipPreembedBtn': 'triggerCcipPreembed',
      '#clusterCooldownClearBtn': 'clearClusterCooldowns',
      '#wd14SaveSettingsBtn': 'saveWd14Settings',
      '#wd14TagBatchBtn': 'triggerWd14TagBatch',
    },
  });
  bindLazyPanel('#mcpAutomationPanel', 'mcpBound', loadAuto, {
    clicks: { '#mcpSettingsSaveBtn': 'saveMcpSettings', '#mcpApprovalsRefreshBtn': 'loadMcpPanel' },
    delegated: [
      ['#mcpApprovalsFilterGroup', [['[data-mcp-filter]', (b, call) => {
        const next = b.dataset.mcpFilter || 'pending';
        state.mcpApprovalsFilter = next;
        $$('#mcpApprovalsFilterGroup [data-mcp-filter]').forEach(el => setPressed(el, el.dataset.mcpFilter === next));
        call('loadMcpPanel');
      }]]],
      ['#mcpApprovalsList', [
        ['[data-mcp-approve]', (b, call) => call('approveMcpAction', b.dataset.mcpApprove)],
        ['[data-mcp-reject]', (b, call) => call('rejectMcpAction', b.dataset.mcpReject)],
      ]],
    ],
  });
  bindLazyPanel('#notificationCenterPanel', 'notifBound', loadAuto, {
    clicks: { '#notifSaveBtn': 'saveNotificationsSettings', '#notifTestBtn': 'sendTestNotification' },
    dirtyForm: ['#notificationSettingsForm', 'markNotificationSettingsDirty'],
  });
  bindLazyPanel('#workerSchedulePanel', 'workerBound', loadAuto, {
    clicks: {
      '#workerSchedulePauseBtn': 'toggleWorkerSchedulePausedFromMaintenance',
      '#workerScheduleSaveBtn': 'saveWorkerScheduleSettings',
    },
    dirtyForm: ['#workerScheduleForm', 'markWorkerScheduleDirty'],
  });
}

export function bindMaintenanceEvents() {
  for (const [sel, val, handler] of [
    ['#cardRatioSelect', state.cardRatio || '4x3', el => setCardRatio(el.value, true)],
    ['#themeModeSelect', state.themeMode || 'light', el => setThemeMode(el.value, true)],
  ]) {
    const el = $(sel);
    if (!el) continue;
    el.value = val;
    if (el.dataset?.bound !== '1') {
      if (el.dataset) el.dataset.bound = '1';
      el.addEventListener('change', () => handler(el));
    }
  }
  bindMaintenanceGuideDialogIfPresent(document);

  bindClicks({
    '#moveRefreshBtn': () => maintIndex.loadMoveWorkbench({ preserveScroll: true }).catch(toastMaintError),
    '#moveAutoResolveBtn': paths.autoResolveMoveCandidates,
    '#moveCandidateGroupsFoldBtn': paths.toggleMoveCandidateGroupsFold,
    '#folderRenameRunAllBtn': overview.runFolderRenameAllNow,
    '#mlRuntimeRetryBtn': () => overview.retryMlRuntime(),
    '#errorArtistsCloseBtn': overview.closeErrorArtistsDialog,
    '#errorArtistsMore': () => overview.loadErrorArtistsPage(),
    '#dimensionBackfillBtn': overview.backfillItemDimensions,
    '#manualBackupBtn': async () => {
      const result = $('#backupResult');
      await runBusyAction('backup-manual', async () => {
        if (result) { result.textContent = ''; result.style.color = ''; }
        const r = await API.post('/api/backup');
        if (result) {
          result.textContent = r.ok ? '备份完成' : '备份失败';
          result.style.color = r.ok ? 'var(--status-ok)' : 'var(--status-danger)';
        }
        await overview.loadHealthSummary();
      }, {
        button: '#manualBackupBtn',
        busyText: '备份中',
        idleText: '立即备份数据库',
        silentAbort: false,
        onError: e => {
          if (result) {
            result.textContent = '备份失败：' + errMsg(e);
            result.style.color = 'var(--status-danger)';
          }
        },
      });
    },
  });
  bindOn('#folderRenameAutoExecuteToggle', 'change', e => overview.setFolderRenameAutoEnabled(e.target.checked));
  bindOn('#mlDownloadSourceSelect', 'change', () => overview.saveMlDownloadSource());

  bindNetdiskPanel();
  bindOrganizeAndDirectoryEvents();
  bindDownloadsEvents();
  bindRecordsEvents();
  bindCharactersEvents();

  document.addEventListener('click', e => {
    const target = e.target instanceof Element ? e.target : null;
    if (!$('#downloadWorksArtistListbox')?.hidden && !target?.closest('#downloadWorksArtistCombo')) {
      downloads.closeDownloadWorksArtistCombo();
    }
    if (!$('#downloadSubscriptionArtistListbox')?.hidden
        && !target?.closest('.download-subscription-artist .download-artist-combo')) {
      downloads.closeDownloadArtistCombo();
    }
    if (!$('#organizeArtistListbox')?.hidden) organize.closeOrganizeArtistComboIfOutside(target);
    if (!$('#characterClusterArtistListbox')?.hidden) characters.closeCharacterClusterArtistComboIfOutside(target);
    if (!$('#netdiskDispatchArtistListbox')?.hidden) netdisk.closeNetdiskDispatchArtistComboIfOutside(target);
  });

  const maintTabs = $('.maintenance-view-tabs');
  if (maintTabs) {
    maintTabs.addEventListener('scroll', maintIndex.syncMaintenanceTabsEdge, { passive: true });
    let resizeFrame = 0;
    window.addEventListener('resize', () => {
      if (state.mode !== 'moves' || resizeFrame) return;
      resizeFrame = requestAnimationFrame(() => {
        resizeFrame = 0;
        if (state.mode !== 'moves') return;
        maintIndex.syncMaintenanceTabsEdge();
        characters.applyCharacterLibraryMobileView();
      });
    });
    maintIndex.syncMaintenanceTabsEdge();
    const activateTab = btn => {
      maintIndex.setMaintenanceView(btn.dataset.maintenanceView);
      if (state.mode === 'moves') {
        maintIndex.refreshActiveMaintenanceView({ preserveScroll: true, reason: 'tab' }).catch(toastMaintError);
      }
    };
    bindDelegated(maintTabs, 'click', [['[data-maintenance-view]', activateTab]]);
    bindTablistKeyboardNav(maintTabs, activateTab, { allowVertical: true });
  }

  bindDelegated('#overviewActionCards', 'click', [
    ['[data-maintenance-jump]', card => maintIndex.handleMaintenanceJump(card.dataset.maintenanceJump)],
  ]);

  const healthGrid = $('#healthGrid');
  if (healthGrid) {
    const jumpRecentErrors = () => {
      maintIndex.setMaintenanceView('records');
      maintIndex.loadMoveWorkbench({ view: 'records' }).then(() => {
        const panel = $('#operationRuntimeLogPanel');
        if (panel) {
          panel.open = true;
          panel.scrollIntoView?.({ behavior: 'smooth', block: 'start' });
        }
      }).catch(() => {});
    };
    const isErrCard = e => {
      const target = e.target instanceof Element ? e.target : null;
      const errCard = target?.closest('[data-recent-errors-jump]');
      return Boolean(errCard && healthGrid.contains(errCard) && !target.closest('summary'));
    };
    bindDelegated(healthGrid, 'click', [
      ['[data-error-artists-open]', () => overview.openErrorArtistsDialog()],
      ['[data-recent-errors-jump]', (_el, e) => { if (isErrCard(e)) jumpRecentErrors(); }],
    ]);
    bindButtonKeyActivation(healthGrid, jumpRecentErrors, isErrCard);
  }

  if ($('#errorArtistsDialog')) {
    bindModalDialog($('#errorArtistsDialog'), { onClose: overview.closeErrorArtistsDialog });
  }
  bindScrollBottom('#errorArtistsDialog .artist-links-dialog-body', 80, () => overview.loadErrorArtistsPage());
  bindOn('#errorArtistsSearch', 'input', debounce(e => {
    state.errorArtistsQuery = e.target.value.trim();
    state.errorArtistsRequestSeq += 1;
    overview.loadErrorArtistsPage({ reset: true });
  }, 300));
  bindOn('#errorArtistsSort', 'change', e => {
    state.errorArtistsSort = e.target.value === 'count' ? 'count' : 'recent';
    state.errorArtistsRequestSeq += 1;
    overview.loadErrorArtistsPage({ reset: true });
  });
  bindDelegated('#errorArtistsList', 'click', [
    ['[data-error-artist-id]', el => overview.jumpToErrorArtist({
      artist_id: el.dataset.errorArtistId,
      latest_plan_id: el.dataset.errorLatestPlanId,
    })],
  ]);

  document.addEventListener('visibilitychange', () => {
    if (state.mode === 'moves' && !document.hidden) {
      maintIndex.refreshActiveMaintenanceView({ preserveScroll: true, reason: 'visible' }).catch(toastMaintError);
      maintIndex.scheduleMaintenanceAutoRefresh();
    }
  });

  bindLazySubPanels();
}
