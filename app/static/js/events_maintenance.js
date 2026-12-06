// Maintenance workbench, netdisk, organize, downloads, recycle, and character events.

import { API } from './api.js';
import { state, isActionBusy, setActionBusy } from './store.js';
import { $, $$, debounce, isAbortError } from './utils.js';
import { toast } from './logging.js';
import { bindModalDialog } from './overlays.js';
import { handleComboboxKeydown } from './combobox.js';
import { syncBrowseUrl } from './router.js';
import { syncClearSearch } from './views/sidebar.js';
import { downloadTemplateInputSelector, saveDownloadCalendarOpen } from './views/maintenance/shared.js';
import {
  loadMoveWorkbench, refreshActiveMaintenanceView, scheduleMaintenanceAutoRefresh, setMaintenanceView, syncMaintenanceTabsEdge, handleMaintenanceJump,
  runFolderRenameAllNow, saveMlDownloadSource, retryMlRuntime, loadHealthSummary, setFolderRenameAutoEnabled, backfillItemDimensions,
  openErrorArtistsDialog, closeErrorArtistsDialog, loadErrorArtistsPage, jumpToErrorArtist, autoResolveMoveCandidates, saveArchiveSettings,
  refreshArchivePlans, previewArchivePlans, applyArchiveTemplate, syncArchiveRuleDirtyState, scheduleArchiveDraftPreview, switchOrganizeArtist,
  stepOrganizeArtist, toggleAllArchivePlansConfirmation, executeArchivePlans, invalidateArtistFolderMovePreview, previewArtistFolderMove, executeArtistFolderMove,
  openDirectoryPicker, closeDirectoryPicker, chooseDirectoryPicker, loadDirectoryPicker, renderDirectoryPicker, toggleArchivePlansFold,
  rebuildCharacterIndex, importCharacterLibraryReferences, cancelCharacterImportJob, deleteCharacter, deleteCharacterReference, loadCharacterLibrary,
  renderCharacterLibrary, setCharacterLibraryMobileView, gotoCharacterLibraryPanel, openCharacterReferences, applyCharacterLibraryMobileView, uploadCharacterReference,
  createCharacter, loadRecycleBin, restoreRecycleEntry, purgeRecycleEntry, clearRecycleBin, setOperationHistoryFilter,
  toggleOperationHistoryFold, setRecycleViewMode, toggleRecycleSelection, selectAllRecycleEntries, clearRecycleSelection, batchRestoreRecycleEntries,
  batchPurgeRecycleEntries, setRecycleStrategy, saveDownloadsSettings, resetDownloadTemplates, addDownloadSubscription, deleteDownloadSubscription,
  toggleDownloadSubscription, setDownloadSubscriptionMode, startDownloadSync, downloadPostByHand, insertDownloadTemplateToken, rememberDownloadTemplateInput,
  toggleDownloadType, openDownloadArtistCombo, closeDownloadArtistCombo, pickDownloadArtist, renderDownloadArtistCombo, moveDownloadArtistComboActive,
  selectActiveDownloadArtistCombo, markDownloadSettingsDirty, checkDownloadMissing, refreshDownloadLog, reconcileDownloadLibrary, openDownloadDay,
  checkSubscriptionMissing, reconcileSubscriptionLibrary, renderDownloadArtistFolder, loadMoreDownloadDayPosts, decideDownloadPost, loadDownloadCandidates,
  bindDownloadCandidate, verifyDownloadPost, stopDownloadPost, importDownloadPost, openDownloadPostFiles, retryDownloadFile,
  applyDownloadWorksFilter, openNamingMigrationPreview, scheduleDownloadWorksSearch, toggleDownloadWorksSelectAll, clearDownloadWorksSelection, loadMoreDownloadWorks,
  downloadWorksSelection, downloadWorksNetdiskSelection, downloadWorksPost, toggleDownloadWorkSelection, downloadWorksSelected, openDownloadWorksArtistCombo,
  closeDownloadWorksArtistCombo, pickDownloadWorksArtist, moveDownloadWorksArtistComboActive, selectActiveDownloadWorksArtistCombo, jumpToDownloadWorkFolder, deliverPostToNetdisk,
  renderDownloadSubscriptions, toggleDownloadLogFold, saveNetdiskSettings, testNetdiskConnection, checkNetdiskPaths, connectNetdisk,
  disconnectNetdisk, generateNetdiskScript, resetNetdiskPairing, copyNetdiskScript, runNetdiskJobAction, markNetdiskSettingsDirty,
  resolveNetdiskDispatchPost, submitNetdiskDispatch, setNetdiskJobFilter, toggleNetdiskJobsFold, toggleArchivePlanConfirmation, undoArchivePlan,
  jumpToArchivePlanFolder, annotateArchivePlan, pickArchivePlanDate, verifyCharacterReference, verifyAllCharacterReferences, discoverCharacterReferenceCandidates,
  toggleCharacterUnverifiedFilter, updateCharacter, renderCharacterClusterPanel, discoverCharacterClusters, applyCharacterClusterPrefilter, updateCharacterClusterDraft,
  applyCharacterClusterHint, commitCharacterClusterDecisions,
  closeOrganizeArtistComboIfOutside, closeCharacterClusterArtistComboIfOutside, closeNetdiskDispatchArtistComboIfOutside,
  hydrateLazySubscriptionCalendar, renderArchiveWorkbench, renderNetdiskJobs, renderRecycleBin,
  setArchivePlanFilter, setDownloadSubscriptionFilter, toggleAllSubscriptionCalendars, toggleDownloadSubscriptionsFold,
  toggleCharacterClustersFold, toggleMoveCandidateGroupsFold, toggleOperationErrorsFold,
} from './views/maintenance/lazy.js';
import { applyMode } from './events.js';

const MAINTENANCE_SEARCH_DEBOUNCE_MS = 140;

// Match native <button> keyboard semantics on role="button" controls:
// Enter activates on keydown; Space prevents scroll on keydown and activates on keyup.
function bindButtonKeyActivation(el, activate, matchEvent = () => true) {
  if (!el) return;
  el.addEventListener('keydown', e => {
    if (!matchEvent(e)) return;
    if (e.key === 'Enter') {
      e.preventDefault();
      activate(e);
    } else if (e.key === ' ' || e.key === 'Spacebar') {
      e.preventDefault();
    }
  });
  el.addEventListener('keyup', e => {
    if (!matchEvent(e)) return;
    if (e.key === ' ' || e.key === 'Spacebar') {
      e.preventDefault();
      activate(e);
    }
  });
}

// WAI-ARIA tablist keyboard navigation: ArrowLeft / ArrowRight / Home / End
// (plus ArrowUp / ArrowDown for vertical desktop tab rails) move focus and
// activate the target tab across all maintenance tab strips.
function bindTablistKeyboardNav(tablist, onActivate, {allowVertical = false} = {}) {
  if (!tablist || tablist.dataset?.tablistKeyboardBound === '1') return;
  if (tablist.dataset) tablist.dataset.tablistKeyboardBound = '1';
  tablist.addEventListener('keydown', e => {
    const isNext = e.key === 'ArrowRight' || (allowVertical && e.key === 'ArrowDown');
    const isPrev = e.key === 'ArrowLeft' || (allowVertical && e.key === 'ArrowUp');
    if (!isNext && !isPrev && e.key !== 'Home' && e.key !== 'End') return;
    const target = e.target instanceof Element ? e.target : null;
    const current = target ? target.closest('[role="tab"]') : null;
    if (!current || !tablist.contains(current)) return;
    const tabs = Array.from(tablist.querySelectorAll('[role="tab"]'))
      .filter(tab => !tab.disabled && !tab.hidden);
    if (!tabs.length) return;
    const idx = tabs.indexOf(current);
    if (idx < 0) return;
    let nextIdx = idx;
    if (isNext) nextIdx = (idx + 1) % tabs.length;
    else if (isPrev) nextIdx = (idx - 1 + tabs.length) % tabs.length;
    else if (e.key === 'Home') nextIdx = 0;
    else if (e.key === 'End') nextIdx = tabs.length - 1;
    const nextTab = tabs[nextIdx];
    if (!nextTab || nextTab === current) return;
    e.preventDefault();
    nextTab.focus?.();
    if (typeof onActivate === 'function') onActivate(nextTab);
    else nextTab.click?.();
  });
}

// The 网盘下载 section under 下载. Everything here is one command the plan
// names; there is deliberately no global speed limit, stop-downloader or
// account management button, because those belong to the downloader itself.
function bindNetdiskPanel() {
  const saveBtn = $('#netdiskSaveBtn');
  if (saveBtn) saveBtn.addEventListener('click', saveNetdiskSettings);
  const testBtn = $('#netdiskTestBtn');
  if (testBtn) testBtn.addEventListener('click', testNetdiskConnection);
  const pathBtn = $('#netdiskPathCheckBtn');
  if (pathBtn) pathBtn.addEventListener('click', checkNetdiskPaths);
  const scriptBtn = $('#netdiskScriptBtn');
  if (scriptBtn) scriptBtn.addEventListener('click', generateNetdiskScript);
  const resetPairingBtn = $('#netdiskResetPairingBtn');
  if (resetPairingBtn) resetPairingBtn.addEventListener('click', resetNetdiskPairing);
  const scriptCopyBtn = $('#netdiskScriptCopyBtn');
  if (scriptCopyBtn) scriptCopyBtn.addEventListener('click', copyNetdiskScript);
  const disconnectBtn = $('#netdiskDisconnectBtn');
  const connectBtn = $('#netdiskConnectBtn');
  if (connectBtn) connectBtn.addEventListener('click', connectNetdisk);
  if (disconnectBtn) disconnectBtn.addEventListener('click', disconnectNetdisk);

  const resolveBtn = $('#netdiskDispatchResolveBtn');
  if (resolveBtn) resolveBtn.addEventListener('click', resolveNetdiskDispatchPost);
  const submitBtn = $('#netdiskDispatchSubmitBtn');
  if (submitBtn) submitBtn.addEventListener('click', submitNetdiskDispatch);
  const dispatchInput = $('#netdiskDispatchInput');
  if (dispatchInput) {
    dispatchInput.addEventListener('keydown', e => {
      if (e.key === 'Enter') {
        e.preventDefault();
        if (e.isComposing || e.keyCode === 229) return;
        resolveNetdiskDispatchPost();
      }
    });
  }

  const panel = $('#netdiskPanel');
  if (panel) {
    // Same reason as the subscription settings: the page re-reads on a timer and
    // must not overwrite edits the user has not saved.
    for (const eventName of ['change', 'input']) {
      panel.addEventListener(eventName, e => {
        if (e?.target?.closest('#netdiskDispatchSection, #netdiskJobHead')) return;
        markNetdiskSettingsDirty();
      });
    }
    const netdiskJobSearch = $('#netdiskJobSearch');
    if (netdiskJobSearch) {
      const renderNetdiskJobsDebounced = debounce(() => renderNetdiskJobs(), MAINTENANCE_SEARCH_DEBOUNCE_MS);
      netdiskJobSearch.addEventListener('input', e => {
        state.netdiskJobSearch = e.target.value;
        renderNetdiskJobsDebounced();
      });
    }
    panel.addEventListener('click', e => {
      const target = e.target instanceof Element ? e.target : null;
      if (!target) return;
      const tagBtn = target.closest('[data-netdisk-filter]');
      if (tagBtn && panel.contains(tagBtn)) {
        setNetdiskJobFilter(tagBtn.dataset.netdiskFilter || 'all');
        return;
      }
      const foldBtn = target.closest('#netdiskJobsFoldBtn');
      if (foldBtn && panel.contains(foldBtn)) {
        toggleNetdiskJobsFold();
        return;
      }
      const button = target.closest('[data-netdisk-job-action]');
      if (!button || !panel.contains(button)) return;
      runNetdiskJobAction(button.dataset.netdiskJob || '', button.dataset.netdiskJobAction);
    });
  }
}

export function bindMaintenanceEvents() {
  $('#moveRefreshBtn').addEventListener('click', () => {
    loadMoveWorkbench({preserveScroll: true}).catch(e => {
      if (!isAbortError(e)) toast('维护页面刷新失败：' + (e.message || e), 'error');
    });
  });
  $('#moveAutoResolveBtn').addEventListener('click', autoResolveMoveCandidates);
  const moveCandidateGroupsFoldBtn = $('#moveCandidateGroupsFoldBtn');
  if (moveCandidateGroupsFoldBtn) moveCandidateGroupsFoldBtn.addEventListener('click', toggleMoveCandidateGroupsFold);
  const folderRenameRunAllBtn = $('#folderRenameRunAllBtn');
  if (folderRenameRunAllBtn) folderRenameRunAllBtn.addEventListener('click', runFolderRenameAllNow);
  const folderRenameAutoToggle = $('#folderRenameAutoExecuteToggle');
  if (folderRenameAutoToggle) {
    folderRenameAutoToggle.addEventListener('change', e => {
      setFolderRenameAutoEnabled(e.target.checked);
    });
  }
  const organizeArtistSelect = $('#organizeArtistSelect');
  if (organizeArtistSelect) organizeArtistSelect.addEventListener('change', e => switchOrganizeArtist(e.target.value));
  const organizeArtistPrevBtn = $('#organizeArtistPrevBtn');
  if (organizeArtistPrevBtn) organizeArtistPrevBtn.addEventListener('click', () => stepOrganizeArtist('prev'));
  const organizeArtistNextBtn = $('#organizeArtistNextBtn');
  if (organizeArtistNextBtn) organizeArtistNextBtn.addEventListener('click', () => stepOrganizeArtist('next'));
  const archiveProfileSaveBtn = $('#archiveProfileSaveBtn');
  if (archiveProfileSaveBtn) archiveProfileSaveBtn.addEventListener('click', saveArchiveSettings);
  const archiveTemplateInput = $('#archiveTemplateInput');
  if (archiveTemplateInput) {
    archiveTemplateInput.addEventListener('input', () => {
      syncArchiveRuleDirtyState();
      scheduleArchiveDraftPreview();
    });
  }
  const archiveCollisionSelect = $('#archiveCollisionSelect');
  if (archiveCollisionSelect) {
    archiveCollisionSelect.addEventListener('change', () => {
      syncArchiveRuleDirtyState();
      scheduleArchiveDraftPreview();
    });
  }
  const archivePlansRefreshBtn = $('#archivePlansRefreshBtn');
  if (archivePlansRefreshBtn) archivePlansRefreshBtn.addEventListener('click', () => refreshArchivePlans());
  const archivePlansPreviewBtn = $('#archivePlansPreviewBtn');
  if (archivePlansPreviewBtn) archivePlansPreviewBtn.addEventListener('click', previewArchivePlans);
  const archivePlansApplyBtn = $('#archivePlansApplyBtn');
  if (archivePlansApplyBtn) archivePlansApplyBtn.addEventListener('click', applyArchiveTemplate);
  const archivePlansConfirmAllBtn = $('#archivePlansConfirmAllBtn');
  if (archivePlansConfirmAllBtn) archivePlansConfirmAllBtn.addEventListener('click', toggleAllArchivePlansConfirmation);
  $$('.archive-token-strip [data-insert-token]').forEach(token => {
    const activateToken = () => {
      const input = $('#archiveTemplateInput');
      if (!input || input.disabled) return;
      const value = token.dataset.insertToken || token.textContent || '';
      const start = input.selectionStart ?? input.value.length;
      const end = input.selectionEnd ?? input.value.length;
      input.value = input.value.slice(0, start) + value + input.value.slice(end);
      input.focus();
      input.setSelectionRange(start + value.length, start + value.length);
      syncArchiveRuleDirtyState();
      scheduleArchiveDraftPreview();
    };
    token.addEventListener('click', activateToken);
    bindButtonKeyActivation(token, activateToken);
  });
  const archivePlansDryRunBtn = $('#archivePlansDryRunBtn');
  if (archivePlansDryRunBtn) archivePlansDryRunBtn.addEventListener('click', () => executeArchivePlans(true));
  const archivePlansExecuteBtn = $('#archivePlansExecuteBtn');
  if (archivePlansExecuteBtn) archivePlansExecuteBtn.addEventListener('click', () => executeArchivePlans(false));
  const archivePlanList = $('#archivePlanList');
  if (archivePlanList) archivePlanList.addEventListener('click', e => {
    const target = e.target instanceof Element ? e.target : null;
    if (!target) return;
    const undo = target.closest('[data-archive-plan-undo]');
    if (undo && archivePlanList.contains(undo)) return void undoArchivePlan(undo.dataset.archivePlanUndo);
    const confirm = target.closest('[data-archive-plan-confirm]');
    if (confirm && archivePlanList.contains(confirm)) return void toggleArchivePlanConfirmation(confirm.dataset.archivePlanConfirm);
    const jump = target.closest('[data-archive-plan-jump]');
    if (jump && archivePlanList.contains(jump)) return void jumpToArchivePlanFolder(jump.dataset.archivePlanJump);
    const annotate = target.closest('[data-archive-plan-annotate]');
    if (annotate && archivePlanList.contains(annotate)) return void annotateArchivePlan(annotate.dataset.archivePlanAnnotate);
    const pickDate = target.closest('[data-archive-plan-pick-date]');
    if (pickDate && archivePlanList.contains(pickDate)) {
      return void pickArchivePlanDate(pickDate.dataset.archivePlanFolder, pickDate.dataset.archivePlanPickDate);
    }
  });
  const archivePlansFoldBtn = $('#archivePlansFoldBtn');
  if (archivePlansFoldBtn) archivePlansFoldBtn.addEventListener('click', toggleArchivePlansFold);
  const archivePlanSearch = $('#archivePlanSearch');
  if (archivePlanSearch) {
    const renderArchiveWorkbenchDebounced = debounce(() => renderArchiveWorkbench(), MAINTENANCE_SEARCH_DEBOUNCE_MS);
    archivePlanSearch.addEventListener('input', e => {
      state.archivePlanSearch = e.target.value;
      renderArchiveWorkbenchDebounced();
    });
  }
  const archivePlanFilterTags = $('#archivePlanFilterTags');
  if (archivePlanFilterTags) {
    archivePlanFilterTags.addEventListener('click', e => {
      const target = e.target instanceof Element ? e.target : null;
      const btn = target?.closest('[data-archive-plan-filter]');
      if (btn && archivePlanFilterTags.contains(btn)) {
        setArchivePlanFilter(btn.dataset.archivePlanFilter || 'all');
      }
    });
  }
  bindNetdiskPanel();
  const downloadSettingsSaveBtn = $('#downloadSettingsSaveBtn');
  if (downloadSettingsSaveBtn) downloadSettingsSaveBtn.addEventListener('click', saveDownloadsSettings);
  const downloadCheckBtn = $('#downloadCheckBtn');
  if (downloadCheckBtn) downloadCheckBtn.addEventListener('click', checkDownloadMissing);
  const downloadReconcileBtn = $('#downloadReconcileBtn');
  if (downloadReconcileBtn) downloadReconcileBtn.addEventListener('click', reconcileDownloadLibrary);
  const downloadLogRefreshBtn = $('#downloadLogRefreshBtn');
  if (downloadLogRefreshBtn) downloadLogRefreshBtn.addEventListener('click', refreshDownloadLog);
  const downloadLogFoldBtn = $('#downloadLogFoldBtn');
  if (downloadLogFoldBtn) downloadLogFoldBtn.addEventListener('click', toggleDownloadLogFold);
  const downloadSubSearch = $('#downloadSubscriptionSearch');
  if (downloadSubSearch) {
    const renderDownloadSubscriptionsDebounced = debounce(() => renderDownloadSubscriptions(), MAINTENANCE_SEARCH_DEBOUNCE_MS);
    downloadSubSearch.addEventListener('input', e => {
      state.downloadSubscriptionSearch = e.target.value;
      renderDownloadSubscriptionsDebounced();
    });
  }
  const downloadSubTags = $('#downloadSubscriptionTags');
  if (downloadSubTags) {
    downloadSubTags.addEventListener('click', e => {
      const target = e.target instanceof Element ? e.target : null;
      const btn = target?.closest('[data-download-subscription-filter]');
      if (btn && downloadSubTags.contains(btn)) {
        setDownloadSubscriptionFilter(btn.dataset.downloadSubscriptionFilter || 'all');
      }
    });
  }
  const downloadSubCalendarsBtn = $('#downloadSubscriptionCalendarsBtn');
  if (downloadSubCalendarsBtn) {
    downloadSubCalendarsBtn.addEventListener('click', toggleAllSubscriptionCalendars);
  }
  const downloadSubscriptionsFoldBtn = $('#downloadSubscriptionsFoldBtn');
  if (downloadSubscriptionsFoldBtn) {
    downloadSubscriptionsFoldBtn.addEventListener('click', toggleDownloadSubscriptionsFold);
  }
  const downloadSettingsPanel = $('#downloadSettingsPanel');
  if (downloadSettingsPanel) {
    downloadSettingsPanel.addEventListener('click', e => {
      const target = e.target instanceof Element ? e.target : null;
      const segment = target?.closest('[data-download-type]');
      if (segment && downloadSettingsPanel.contains(segment)) {
        toggleDownloadType(segment.dataset.downloadType);
      }
    });
    // Any hand edit to the switches, interval or template fields marks the form
    // dirty, so the page auto-refresh stops repopulating it from the server.
    for (const eventName of ['change', 'input']) {
      downloadSettingsPanel.addEventListener(eventName, () => markDownloadSettingsDirty());
    }
  }
  const downloadTemplateResetBtn = $('#downloadTemplateResetBtn');
  if (downloadTemplateResetBtn) downloadTemplateResetBtn.addEventListener('click', resetDownloadTemplates);
  const downloadSubscriptionForm = $('#downloadSubscriptionForm');
  if (downloadSubscriptionForm) {
    downloadSubscriptionForm.addEventListener('submit', e => {
      e.preventDefault();
      addDownloadSubscription();
    });
  }
  const downloadSyncBtn = $('#downloadSyncBtn');
  if (downloadSyncBtn) downloadSyncBtn.addEventListener('click', startDownloadSync);
  const downloadArtistInput = $('#downloadSubscriptionArtistInput');
  if (downloadArtistInput) {
    downloadArtistInput.addEventListener('focus', openDownloadArtistCombo);
    downloadArtistInput.addEventListener('click', () => {
      if ($('#downloadSubscriptionArtistListbox')?.hidden) openDownloadArtistCombo();
    });
    downloadArtistInput.addEventListener('input', () => {
      // Typing clears a previous pick: the box is a search again, not a name.
      const hidden = $('#downloadSubscriptionArtistSelect');
      if (hidden) {
        hidden.value = '';
        if (hidden.dataset) delete hidden.dataset.createNew;
      }
      openDownloadArtistCombo();
      renderDownloadArtistFolder();
    });
    downloadArtistInput.addEventListener('keydown', e => {
      handleComboboxKeydown(e, {
        isOpen: () => !$('#downloadSubscriptionArtistListbox')?.hidden,
        onMove: step => moveDownloadArtistComboActive(step),
        onSelect: () => selectActiveDownloadArtistCombo(),
        onClose: closeDownloadArtistCombo,
      }, { selectOnlyWhenOpen: true });
    });
  }
  const downloadArtistListbox = $('#downloadSubscriptionArtistListbox');
  if (downloadArtistListbox) {
    downloadArtistListbox.addEventListener('click', e => {
      const target = e.target instanceof Element ? e.target : null;
      const option = target?.closest('[data-download-artist-value]');
      if (option && downloadArtistListbox.contains(option)) {
        pickDownloadArtist(option.dataset.downloadArtistValue, {
          createNew: option.dataset.downloadArtistCreate === '1',
        });
        renderDownloadArtistCombo();
      }
    });
  }
  const downloadSubscriptionRoot = $('#downloadSubscriptionRoot');
  if (downloadSubscriptionRoot) {
    // A different root invalidates the picked parent: a relative path means a
    // different folder under a different root.
    downloadSubscriptionRoot.addEventListener('change', () => {
      state.downloadArtistRootIndex = Number(downloadSubscriptionRoot.value) || 0;
      state.downloadArtistParentPath = '';
      renderDownloadArtistFolder();
    });
  }
  const downloadSubscriptionFolderBrowseBtn = $('#downloadSubscriptionFolderBrowseBtn');
  if (downloadSubscriptionFolderBrowseBtn) {
    downloadSubscriptionFolderBrowseBtn.addEventListener('click', () => openDirectoryPicker('downloadArtist', downloadSubscriptionFolderBrowseBtn));
  }
  document.addEventListener('click', e => {
    const target = e.target instanceof Element ? e.target : null;
    if (!$('#downloadWorksArtistListbox')?.hidden && !target?.closest('#downloadWorksArtistCombo')) {
      closeDownloadWorksArtistCombo();
    }
    if (!$('#downloadSubscriptionArtistListbox')?.hidden && !target?.closest('.download-subscription-artist .download-artist-combo')) {
      closeDownloadArtistCombo();
    }
    if (!$('#organizeArtistListbox')?.hidden) {
      closeOrganizeArtistComboIfOutside(target);
    }
    if (!$('#characterClusterArtistListbox')?.hidden) {
      closeCharacterClusterArtistComboIfOutside(target);
    }
    if (!$('#netdiskDispatchArtistListbox')?.hidden) {
      closeNetdiskDispatchArtistComboIfOutside(target);
    }
  });
  // Remember which template input the variable chips should insert into: the
  // chips sit below all three fields, so the caret target is ambiguous.
  for (const inputId of ['folder', 'image', 'attachment']) {
    const selector = downloadTemplateInputSelector(inputId);
    const input = selector ? $(selector) : null;
    if (input) input.addEventListener('focus', () => rememberDownloadTemplateInput(inputId));
  }
  $$('.download-token-strip [data-download-token]').forEach(token => {
    const activateToken = () => {
      insertDownloadTemplateToken(token.dataset.downloadToken || token.textContent || '');
    };
    token.addEventListener('click', activateToken);
    bindButtonKeyActivation(token, activateToken);
  });
  const downloadSubscriptionList = $('#downloadSubscriptionList');
  if (downloadSubscriptionList) {
    // A day cell is a span with `role="button"`, so it needs the key handling a
    // real button would have given it for free.
    const activateDay = target => {
      const day = target.closest('[data-download-day]');
      if (!day || !downloadSubscriptionList.contains(day)) return false;
      const item = day.closest('[data-download-subscription]');
      if (!item) return false;
      openDownloadDay(item.dataset.downloadSubscription, day.dataset.downloadDay);
      return true;
    };
    downloadSubscriptionList.addEventListener('toggle', e => {
      const details = e.target?.closest ? e.target.closest('.download-subscription-calendar-details') : null;
      if (!details) return;
      const item = details.closest('[data-download-subscription]');
      if (!item) return;
      const subId = Number(item.dataset?.downloadSubscription);
      if (Number.isFinite(subId)) {
        saveDownloadCalendarOpen(subId, Boolean(details.open));
      }
      if (details.open && details.dataset?.calendarLazy === '1') {
        hydrateLazySubscriptionCalendar(details);
      }
    }, true);
    downloadSubscriptionList.addEventListener('click', e => {
      const target = e.target instanceof Element ? e.target : null;
      if (!target) return;
      const remove = target.closest('[data-download-subscription-delete]');
      if (remove && downloadSubscriptionList.contains(remove)) {
        deleteDownloadSubscription(remove.dataset.downloadSubscriptionDelete);
        return;
      }
      // Per-artist halves of 立即操作: same rounds, one subscription.
      const subCheck = target.closest('[data-download-subscription-check]');
      if (subCheck && downloadSubscriptionList.contains(subCheck)) {
        checkSubscriptionMissing(subCheck.dataset.downloadSubscriptionCheck);
        return;
      }
      const subReconcile = target.closest('[data-download-subscription-reconcile]');
      if (subReconcile && downloadSubscriptionList.contains(subReconcile)) {
        reconcileSubscriptionLibrary(subReconcile.dataset.downloadSubscriptionReconcile);
        return;
      }
      const decision = target.closest('[data-download-post-decision]');
      if (decision && downloadSubscriptionList.contains(decision)) {
        decideDownloadPost(decision.dataset.downloadPostId, decision.dataset.downloadPostDecision);
        return;
      }
      const bind = target.closest('[data-download-post-candidate-bind]');
      if (bind && downloadSubscriptionList.contains(bind)) {
        bindDownloadCandidate(bind.dataset.downloadPostCandidateBind, bind.dataset.downloadCandidatePath);
        return;
      }
      // 停止 / 单文件重试 / 手动导入. Each is one work's own instruction, so
      // they sit next to the work rather than in the panel header.
      const stopPost = target.closest('[data-download-post-stop]');
      if (stopPost && downloadSubscriptionList.contains(stopPost)) {
        stopDownloadPost(stopPost.dataset.downloadPostStop);
        return;
      }
      const importPost = target.closest('[data-download-post-import]');
      if (importPost && downloadSubscriptionList.contains(importPost)) {
        importDownloadPost(importPost.dataset.downloadPostImport);
        return;
      }
      const postFiles = target.closest('[data-download-post-files]');
      if (postFiles && downloadSubscriptionList.contains(postFiles)) {
        openDownloadPostFiles(postFiles.dataset.downloadPostFiles);
        return;
      }
      const fileRetry = target.closest('[data-download-file-retry]');
      if (fileRetry && downloadSubscriptionList.contains(fileRetry)) {
        retryDownloadFile(fileRetry.dataset.downloadFilePost, fileRetry.dataset.downloadFileRetry);
        return;
      }
      const verify = target.closest('[data-download-post-verify]');
      if (verify && downloadSubscriptionList.contains(verify)) {
        verifyDownloadPost(verify.dataset.downloadPostVerify);
        return;
      }
      const candidates = target.closest('[data-download-post-candidates]');
      if (candidates && downloadSubscriptionList.contains(candidates)) {
        loadDownloadCandidates(candidates.dataset.downloadPostCandidates);
        return;
      }
      const naming = target.closest('[data-download-post-naming]');
      if (naming && downloadSubscriptionList.contains(naming)) {
        openNamingMigrationPreview(naming.dataset.downloadPostNaming);
        return;
      }
      if (target.closest('[data-download-day-more]')) {
        loadMoreDownloadDayPosts();
        return;
      }
      activateDay(target);
    });
    downloadSubscriptionList.addEventListener('keydown', e => {
      if (e.key !== 'Enter' && e.key !== ' ') return;
      const target = e.target instanceof Element ? e.target : null;
      if (!target || !activateDay(target)) return;
      e.preventDefault();
    });
    downloadSubscriptionList.addEventListener('click', e => {
      const target = e.target instanceof Element ? e.target : null;
      if (!target) return;
      const fetch = target.closest('[data-download-post-fetch]');
      if (fetch && downloadSubscriptionList.contains(fetch)) {
        downloadPostByHand(fetch.dataset.downloadPostFetch);
      }
    });
    downloadSubscriptionList.addEventListener('change', e => {
      const target = e.target instanceof Element ? e.target : null;
      if (!target) return;
      const mode = target.closest('[data-download-subscription-mode]');
      if (mode && downloadSubscriptionList.contains(mode)) {
        setDownloadSubscriptionMode(mode.dataset.downloadSubscriptionMode, mode.value);
        return;
      }
      const toggle = target.closest('[data-download-subscription-toggle]');
      if (toggle && downloadSubscriptionList.contains(toggle)) {
        toggleDownloadSubscription(toggle.dataset.downloadSubscriptionToggle, toggle.checked);
      }
    });
  }
  const downloadWorksPanel = $('#downloadWorksPanel');
  if (downloadWorksPanel) {
    let lastDownloadPickShiftKey = false;
    downloadWorksPanel.addEventListener('click', e => {
      const target = e.target instanceof Element ? e.target : null;
      if (!target) return;
      const pick = target.closest('[data-download-works-pick]');
      if (pick && downloadWorksPanel.contains(pick)) {
        lastDownloadPickShiftKey = Boolean(e.shiftKey);
        return;
      }
      const dayJump = target.closest('[data-download-works-jump-day]');
      if (dayJump && downloadWorksPanel.contains(dayJump)) {
        jumpToDownloadWorkFolder(
          dayJump.dataset.downloadWorksJumpArtist,
          dayJump.dataset.downloadWorksJumpDay,
          dayJump.dataset.downloadWorksJumpTitle || ''
        );
        return;
      }
      const fetch = target.closest('[data-download-works-fetch]');
      if (fetch && downloadWorksPanel.contains(fetch)) {
        downloadWorksPost(fetch.dataset.downloadWorksFetch);
        return;
      }
      const netdisk = target.closest('[data-download-works-netdisk]');
      if (netdisk && downloadWorksPanel.contains(netdisk)) {
        deliverPostToNetdisk(netdisk.dataset.downloadWorksNetdisk);
        return;
      }
    });
    const downloadWorksList = $('#downloadWorksList');
    if (downloadWorksList) {
      let worksScrollRaf = 0;
      downloadWorksList.addEventListener('scroll', () => {
        if (worksScrollRaf) return;
        worksScrollRaf = requestAnimationFrame(() => {
          worksScrollRaf = 0;
          if (downloadWorksList.scrollTop + downloadWorksList.clientHeight >= downloadWorksList.scrollHeight - 150) {
            if (!state.downloadAllWorks?.loading && state.downloadAllWorks?.next_cursor) {
              loadMoreDownloadWorks();
            }
          }
        });
      }, {passive: true});
    }
    const downloadWorksArtistInput = $('#downloadWorksArtistInput');
    if (downloadWorksArtistInput) {
      let worksArtistComposing = false;
      downloadWorksArtistInput.addEventListener('focus', openDownloadWorksArtistCombo);
      downloadWorksArtistInput.addEventListener('compositionstart', () => {
        worksArtistComposing = true;
      });
      const handleWorksArtistInput = () => {
        const hidden = $('#downloadWorksArtist');
        if (hidden && !downloadWorksArtistInput.value.trim()) {
          const hadArtist = Boolean(hidden.value) || state.downloadAllFilter?.artistId != null;
          hidden.value = '';
          if (hadArtist) applyDownloadWorksFilter({artistId: null});
        }
        openDownloadWorksArtistCombo();
      };
      downloadWorksArtistInput.addEventListener('compositionend', () => {
        worksArtistComposing = false;
        handleWorksArtistInput();
      });
      downloadWorksArtistInput.addEventListener('input', e => {
        if (worksArtistComposing || e.isComposing) return;
        handleWorksArtistInput();
      });
      downloadWorksArtistInput.addEventListener('keydown', e => {
        handleComboboxKeydown(e, {
          isOpen: () => !$('#downloadWorksArtistListbox')?.hidden,
          onMove: step => moveDownloadWorksArtistComboActive(step),
          onSelect: () => selectActiveDownloadWorksArtistCombo(),
          onClose: closeDownloadWorksArtistCombo,
        }, { selectOnlyWhenOpen: true });
      });
    }
    const downloadWorksArtistListbox = $('#downloadWorksArtistListbox');
    if (downloadWorksArtistListbox) {
      downloadWorksArtistListbox.addEventListener('click', e => {
        const target = e.target instanceof Element ? e.target : null;
        const option = target?.closest('[data-download-works-artist-value]');
        if (option && downloadWorksArtistListbox.contains(option)) {
          pickDownloadWorksArtist(option.dataset.downloadWorksArtistValue, option.textContent);
        }
      });
    }
    downloadWorksPanel.addEventListener('change', e => {
      const target = e.target instanceof Element ? e.target : null;
      if (!target) return;
      const pick = target.closest('[data-download-works-pick]');
      if (pick && downloadWorksPanel.contains(pick)) {
        const shift = lastDownloadPickShiftKey;
        lastDownloadPickShiftKey = false;
        toggleDownloadWorkSelection(pick.dataset.downloadWorksPick, pick.checked, {shift});
        return;
      }
      const selectAll = target.closest('#downloadWorksSelectAll');
      if (selectAll && downloadWorksPanel.contains(selectAll)) {
        toggleDownloadWorksSelectAll(selectAll.checked);
        return;
      }
      const artist = target.closest('#downloadWorksArtist');
      if (artist && downloadWorksPanel.contains(artist)) {
        applyDownloadWorksFilter({artistId: artist.value ? Number(artist.value) : null});
        return;
      }
      const day = target.closest('#downloadWorksDay');
      if (day && downloadWorksPanel.contains(day)) {
        applyDownloadWorksFilter({day: day.value || ''});
        return;
      }
      const stateFilter = target.closest('#downloadWorksState');
      if (stateFilter && downloadWorksPanel.contains(stateFilter)) {
        applyDownloadWorksFilter({state: stateFilter.value || ''});
      }
    });
    downloadWorksPanel.addEventListener('input', e => {
      const target = e.target instanceof Element ? e.target : null;
      if (!target) return;
      // The search box re-reads after the typing stops; the other controls are
      // discrete and commit on `change`.
      if (target.closest('#downloadWorksSearch')) scheduleDownloadWorksSearch(target.value);
    });
  }
  const downloadWorksClearBtn = $('#downloadWorksClearBtn');
  if (downloadWorksClearBtn) {
    downloadWorksClearBtn.addEventListener('click', () => clearDownloadWorksSelection());
  }
  const downloadWorksDownloadBtn = $('#downloadWorksDownloadBtn');
  if (downloadWorksDownloadBtn) {
    downloadWorksDownloadBtn.addEventListener('click', async () => downloadWorksSelection(await downloadWorksSelected()));
  }
  const downloadWorksNetdiskBtn = $('#downloadWorksNetdiskBtn');
  if (downloadWorksNetdiskBtn) {
    downloadWorksNetdiskBtn.addEventListener('click', async () => downloadWorksNetdiskSelection(await downloadWorksSelected()));
  }
  const recycleRefreshBtn = $('#recycleRefreshBtn');
  if (recycleRefreshBtn) recycleRefreshBtn.addEventListener('click', () => loadRecycleBin());
  const recycleClearBtn = $('#recycleClearBtn');
  if (recycleClearBtn) recycleClearBtn.addEventListener('click', () => clearRecycleBin());
  const operationLogFilter = $('#operationLogFilter');
  if (operationLogFilter) {
    bindTablistKeyboardNav(operationLogFilter, tab => {
      setOperationHistoryFilter(tab.dataset.operationFilter || 'all');
    });
  }
  const operationHistoryPanel = $('#operationHistoryPanel');
  if (operationHistoryPanel) {
    operationHistoryPanel.addEventListener('click', e => {
      const target = e.target instanceof Element ? e.target : null;
      if (!target) return;
      const btn = target.closest('[data-operation-filter]');
      if (btn && operationHistoryPanel.contains(btn)) {
        setOperationHistoryFilter(btn.dataset.operationFilter || 'all');
        return;
      }
      const foldBtn = target.closest('#operationSuccessFoldBtn');
      if (foldBtn && operationHistoryPanel.contains(foldBtn)) {
        toggleOperationHistoryFold();
      }
    });
  }
  const operationErrorsFoldBtn = $('#operationErrorsFoldBtn');
  if (operationErrorsFoldBtn) {
    operationErrorsFoldBtn.addEventListener('click', toggleOperationErrorsFold);
  }
  const artistFolderMoveForm = $('#artistFolderMoveForm');
  if (artistFolderMoveForm) artistFolderMoveForm.addEventListener('submit', e => { e.preventDefault(); previewArtistFolderMove(); });
  const artistFolderMovePreviewBtn = $('#artistFolderMovePreviewBtn');
  if (artistFolderMovePreviewBtn) artistFolderMovePreviewBtn.addEventListener('click', previewArtistFolderMove);
  const artistFolderMoveRoot = $('#artistFolderMoveRoot');
  if (artistFolderMoveRoot) artistFolderMoveRoot.addEventListener('change', () => {
    // 父目录相对于所选根目录：换根目录即清空旧父目录与预览（P6）。
    state.artistFolderMoveParentPath = '';
    invalidateArtistFolderMovePreview();
  });
  const artistFolderMoveDestination = $('#artistFolderMoveDestination');
  if (artistFolderMoveDestination) artistFolderMoveDestination.addEventListener('input', invalidateArtistFolderMovePreview);
  const artistFolderMoveBrowseBtn = $('#artistFolderMoveBrowseBtn');
  if (artistFolderMoveBrowseBtn) artistFolderMoveBrowseBtn.addEventListener('click', () => openDirectoryPicker('artistMove', artistFolderMoveBrowseBtn));
  const artistFolderMoveExecuteBtn = $('#artistFolderMoveExecuteBtn');
  if (artistFolderMoveExecuteBtn) artistFolderMoveExecuteBtn.addEventListener('click', executeArtistFolderMove);
  const artistFolderMoveDirectoryDialog = $('#artistFolderMoveDirectoryDialog');
  if (artistFolderMoveDirectoryDialog) {
    bindModalDialog(artistFolderMoveDirectoryDialog, { onClose: closeDirectoryPicker });
  }
  const artistFolderMoveDirectoryCloseBtn = $('#artistFolderMoveDirectoryCloseBtn');
  if (artistFolderMoveDirectoryCloseBtn) artistFolderMoveDirectoryCloseBtn.addEventListener('click', closeDirectoryPicker);
  const artistFolderMoveDirectoryUpBtn = $('#artistFolderMoveDirectoryUpBtn');
  if (artistFolderMoveDirectoryUpBtn) artistFolderMoveDirectoryUpBtn.addEventListener('click', () => loadDirectoryPicker(state.directoryPickerPath.split('/').slice(0, -1).join('/')));
  const artistFolderMoveDirectorySelectBtn = $('#artistFolderMoveDirectorySelectBtn');
  if (artistFolderMoveDirectorySelectBtn) artistFolderMoveDirectorySelectBtn.addEventListener('click', chooseDirectoryPicker);
  const artistFolderMoveDirectoryList = $('#artistFolderMoveDirectoryList');
  if (artistFolderMoveDirectoryList) artistFolderMoveDirectoryList.addEventListener('click', event => {
    const target = event.target instanceof Element ? event.target.closest('[data-artist-folder-directory]') : null;
    if (target && artistFolderMoveDirectoryList.contains(target)) loadDirectoryPicker([state.directoryPickerPath, target.dataset.artistFolderDirectory].filter(Boolean).join('/'));
  });
  const artistFolderMoveDirectoryPath = $('#artistFolderMoveDirectoryPath');
  if (artistFolderMoveDirectoryPath) artistFolderMoveDirectoryPath.addEventListener('click', event => {
    const target = event.target instanceof Element ? event.target.closest('[data-artist-folder-breadcrumb]') : null;
    if (target && artistFolderMoveDirectoryPath.contains(target)) loadDirectoryPicker(target.dataset.artistFolderBreadcrumb || '');
  });
  const artistFolderMoveDirectorySearch = $('#artistFolderMoveDirectorySearch');
  if (artistFolderMoveDirectorySearch) {
    artistFolderMoveDirectorySearch.addEventListener('input', e => {
      state.directoryPickerFilter = e.target.value;
      renderDirectoryPicker();
    });
    artistFolderMoveDirectorySearch.addEventListener('keydown', e => {
      if (e.key === 'Escape') {
        e.stopPropagation();
        if (e.target.value) {
          e.target.value = '';
          state.directoryPickerFilter = '';
          renderDirectoryPicker();
        } else {
          closeDirectoryPicker();
        }
      }
    });
  }

  const recycleStrategySystemBtn = $('#recycleStrategySystemBtn');
  if (recycleStrategySystemBtn) recycleStrategySystemBtn.addEventListener('click', () => setRecycleStrategy('system'));
  const recycleStrategyAppBtn = $('#recycleStrategyAppBtn');
  if (recycleStrategyAppBtn) recycleStrategyAppBtn.addEventListener('click', () => setRecycleStrategy('app'));
  const recycleViewGridBtn = $('#recycleViewGridBtn');
  if (recycleViewGridBtn) recycleViewGridBtn.addEventListener('click', () => setRecycleViewMode('grid'));
  const recycleViewTableBtn = $('#recycleViewTableBtn');
  if (recycleViewTableBtn) recycleViewTableBtn.addEventListener('click', () => setRecycleViewMode('table'));
  const recycleSelectAll = $('#recycleSelectAll');
  if (recycleSelectAll) recycleSelectAll.addEventListener('change', e => selectAllRecycleEntries(e.target.checked));
  const recycleBatchRestoreBtn = $('#recycleBatchRestoreBtn');
  if (recycleBatchRestoreBtn) recycleBatchRestoreBtn.addEventListener('click', () => batchRestoreRecycleEntries());
  const recycleBatchPurgeBtn = $('#recycleBatchPurgeBtn');
  if (recycleBatchPurgeBtn) recycleBatchPurgeBtn.addEventListener('click', () => batchPurgeRecycleEntries());
  const recycleBatchCancelBtn = $('#recycleBatchCancelBtn');
  if (recycleBatchCancelBtn) recycleBatchCancelBtn.addEventListener('click', () => clearRecycleSelection());
  const recycleSearchInput = $('#recycleSearchInput');
  if (recycleSearchInput) {
    const renderRecycleBinDebounced = debounce(() => renderRecycleBin(), MAINTENANCE_SEARCH_DEBOUNCE_MS);
    recycleSearchInput.addEventListener('input', e => {
      state.recycleSearchQuery = e.target.value;
      renderRecycleBinDebounced();
    });
  }

  const recycleBinList = $('#recycleBinList');
  if (recycleBinList) recycleBinList.addEventListener('click', e => {
    const target = e.target instanceof Element ? e.target : null;
    if (!target) return;
    const restore = target.closest('[data-recycle-restore]');
    if (restore && recycleBinList.contains(restore)) return void restoreRecycleEntry(restore.dataset.recycleRestore);
    const recordOnly = target.closest('[data-recycle-record-only]');
    if (recordOnly && recycleBinList.contains(recordOnly)) return void purgeRecycleEntry(recordOnly.dataset.recycleRecordOnly, {recordOnly: true});
    const purge = target.closest('[data-recycle-purge]');
    if (purge && recycleBinList.contains(purge)) return void purgeRecycleEntry(purge.dataset.recyclePurge);
    const tableSelectAll = target.closest('[data-recycle-table-select-all]');
    if (tableSelectAll && recycleBinList.contains(tableSelectAll)) {
      return void selectAllRecycleEntries(tableSelectAll.checked);
    }
    const check = target.closest('[data-recycle-check]');
    if (check && recycleBinList.contains(check)) {
      e.stopPropagation();
      return void toggleRecycleSelection(check.dataset.recycleCheck, {shift: e.shiftKey});
    }
    const row = target.closest('[data-recycle-id]');
    if (row && recycleBinList.contains(row) && !target.closest('button, a, input, select')) {
      return void toggleRecycleSelection(row.dataset.recycleId, {shift: e.shiftKey});
    }
  });
  const recycleBinMore = $('#recycleBinMore');
  if (recycleBinMore) recycleBinMore.addEventListener('click', e => {
    const target = e.target instanceof Element ? e.target : null;
    const more = target ? target.closest('[data-recycle-load-more]') : null;
    if (more && recycleBinMore.contains(more)) loadRecycleBin({append: true});
  });
  // One import entry serves both the header button and the empty-list
  // shortcut: same scope rules, same payload.
  function startCharacterTagImport() {
    const scopeSelect = $('#characterImportScopeSelect');
    if (!state.currentArtist && scopeSelect && scopeSelect.value !== 'all') {
      scopeSelect.value = 'all';
    }
    const scope = $('#characterImportScopeSelect')?.value === 'all' ? 'all' : 'artist';
    if (scope === 'artist' && !state.currentArtist) {
      toast('请先在上方选择画师', 'error');
      return;
    }
    importCharacterLibraryReferences({
      scope,
      body: scope === 'artist'
        ? {artist_id: state.currentArtist.id, limit_per_tag: 3}
        : {limit_per_tag: 3},
    });
  }
  const characterImportBtn = $('#characterImportBtn');
  if (characterImportBtn) characterImportBtn.addEventListener('click', startCharacterTagImport);
  $('#characterRebuildIndexBtn').addEventListener('click', rebuildCharacterIndex);

  const characterCreateBtn = $('#characterCreateBtn');
  const characterCreateBox = $('#characterCreateBox');
  const characterCreateInput = $('#characterCreateInput');
  const characterCreateSeriesInput = $('#characterCreateSeriesInput');
  const characterCreateConfirmBtn = $('#characterCreateConfirmBtn');
  const characterCreateCancelBtn = $('#characterCreateCancelBtn');

  function openCharacterCreate() {
    if (!characterCreateBox || !characterCreateInput) return;
    characterCreateBox.hidden = false;
    characterCreateInput.value = '';
    if (characterCreateSeriesInput) characterCreateSeriesInput.value = '';
    characterCreateInput.focus();
  }

  function closeCharacterCreate() {
    if (!characterCreateBox || !characterCreateInput) return;
    characterCreateBox.hidden = true;
    characterCreateInput.value = '';
    if (characterCreateSeriesInput) characterCreateSeriesInput.value = '';
  }

  async function handleCharacterCreate() {
    if (!characterCreateInput) return;
    const name = characterCreateInput.value.trim();
    const series = characterCreateSeriesInput ? characterCreateSeriesInput.value.trim() : '';
    if (!name) {
      toast('请输入角色名称', 'warning');
      characterCreateInput.focus();
      return;
    }
    const result = await createCharacter(name, series);
    if (result) {
      closeCharacterCreate();
    }
  }

  if (characterCreateBtn) {
    characterCreateBtn.addEventListener('click', () => {
      if (characterCreateBox && !characterCreateBox.hidden) {
        closeCharacterCreate();
      } else {
        openCharacterCreate();
      }
    });
  }
  if (characterCreateConfirmBtn) {
    characterCreateConfirmBtn.addEventListener('click', handleCharacterCreate);
  }
  if (characterCreateCancelBtn) {
    characterCreateCancelBtn.addEventListener('click', closeCharacterCreate);
  }
  if (characterCreateInput) {
    characterCreateInput.addEventListener('keydown', e => {
      if (e.isComposing || e.keyCode === 229) return;
      if (e.key === 'Enter') {
        e.preventDefault();
        handleCharacterCreate();
      } else if (e.key === 'Escape') {
        e.preventDefault();
        closeCharacterCreate();
      }
    });
  }
  if (characterCreateSeriesInput) {
    characterCreateSeriesInput.addEventListener('keydown', e => {
      if (e.isComposing || e.keyCode === 229) return;
      if (e.key === 'Enter') {
        e.preventDefault();
        handleCharacterCreate();
      } else if (e.key === 'Escape') {
        e.preventDefault();
        closeCharacterCreate();
      }
    });
  }

  const characterEditBtn = $('#characterEditBtn');
  const characterEditBox = $('#characterEditBox');
  const characterEditNameInput = $('#characterEditNameInput');
  const characterEditSeriesInput = $('#characterEditSeriesInput');
  const characterEditSaveBtn = $('#characterEditSaveBtn');
  const characterEditCancelBtn = $('#characterEditCancelBtn');

  function openCharacterEdit() {
    const cid = state.characterLibrarySelectedCharacterId;
    if (!cid || !characterEditBox || !characterEditNameInput) {
      toast('请先选择角色', 'error');
      return;
    }
    const characters = state.characterLibrary?.summary?.characters || [];
    const current = characters.find(c => Number(c.id) === Number(cid));
    characterEditBox.hidden = false;
    characterEditNameInput.value = current ? String(current.name || '') : '';
    if (characterEditSeriesInput) {
      characterEditSeriesInput.value = current && current.series ? String(current.series) : '';
    }
    characterEditNameInput.focus();
  }

  function closeCharacterEdit() {
    if (characterEditBox) characterEditBox.hidden = true;
  }

  async function handleCharacterEditSave() {
    const cid = state.characterLibrarySelectedCharacterId;
    if (!cid || !characterEditNameInput) return;
    const name = characterEditNameInput.value.trim();
    const series = characterEditSeriesInput ? characterEditSeriesInput.value.trim() : '';
    if (!name) {
      toast('请输入角色名称', 'warning');
      characterEditNameInput.focus();
      return;
    }
    const updated = await updateCharacter(cid, { name, series });
    if (updated) closeCharacterEdit();
  }

  if (characterEditBtn) {
    characterEditBtn.addEventListener('click', () => {
      if (characterEditBox && !characterEditBox.hidden) {
        closeCharacterEdit();
      } else {
        openCharacterEdit();
      }
    });
  }
  if (characterEditSaveBtn) characterEditSaveBtn.addEventListener('click', handleCharacterEditSave);
  if (characterEditCancelBtn) characterEditCancelBtn.addEventListener('click', closeCharacterEdit);
  [characterEditNameInput, characterEditSeriesInput].forEach(inp => {
    if (!inp) return;
    inp.addEventListener('keydown', e => {
      if (e.isComposing || e.keyCode === 229) return;
      if (e.key === 'Enter') {
        e.preventDefault();
        handleCharacterEditSave();
      } else if (e.key === 'Escape') {
        e.preventDefault();
        closeCharacterEdit();
      }
    });
  });

  const characterLibrarySeriesFilter = $('#characterLibrarySeriesFilter');
  if (characterLibrarySeriesFilter) {
    characterLibrarySeriesFilter.addEventListener('change', e => {
      state.characterLibrarySeriesFilter = e.target.value || '';
      renderCharacterLibrary();
    });
  }
  const characterImportScopeSelect = $('#characterImportScopeSelect');
  if (characterImportScopeSelect) {
    characterImportScopeSelect.addEventListener('change', () => renderCharacterLibrary());
  }
  const characterLibrarySearchInput = $('#characterLibrarySearchInput');
  if (characterLibrarySearchInput) {
    characterLibrarySearchInput.addEventListener('input', debounce(e => {
      state.characterLibrarySearchQuery = e.target.value;
      renderCharacterLibrary();
    }, 150));
    characterLibrarySearchInput.addEventListener('keydown', e => {
      if (e.isComposing || e.keyCode === 229) return;
      if (e.key === 'Escape') {
        e.stopPropagation();
        e.target.value = '';
        state.characterLibrarySearchQuery = '';
        renderCharacterLibrary();
      }
    });
  }
  const characterLibrarySearchClearBtn = $('#characterLibrarySearchClearBtn');
  if (characterLibrarySearchClearBtn) {
    characterLibrarySearchClearBtn.addEventListener('click', () => {
      if (characterLibrarySearchInput) characterLibrarySearchInput.value = '';
      state.characterLibrarySearchQuery = '';
      renderCharacterLibrary();
      if (characterLibrarySearchInput) characterLibrarySearchInput.focus();
    });
  }
  const characterImportJobContainer = $('#characterImportJobContainer');
  if (characterImportJobContainer) {
    characterImportJobContainer.addEventListener('click', e => {
      const target = e.target instanceof Element ? e.target : null;
      const cancelBtn = target ? target.closest('[data-character-import-cancel]') : null;
      if (cancelBtn && characterImportJobContainer.contains(cancelBtn)) {
        cancelCharacterImportJob(cancelBtn.dataset.characterImportCancel);
        return;
      }
    });
  }
  const characterList = $('#characterList');
  if (characterList) {
    characterList.addEventListener('click', e => {
      const target = e.target instanceof Element ? e.target : null;
      const deleteBtn = target ? target.closest('[data-character-delete]') : null;
      if (deleteBtn && characterList.contains(deleteBtn)) {
        if (Number(deleteBtn.dataset.characterDelete) === Number(state.characterLibrarySelectedCharacterId)) {
          closeCharacterEdit();
        }
        deleteCharacter(Number(deleteBtn.dataset.characterDelete));
        return;
      }
      const searchBtn = target ? target.closest('[data-character-search]') : null;
      if (searchBtn && characterList.contains(searchBtn)) {
        const query = searchBtn.dataset.characterSearch;
        if (query) {
          // Search state goes first: applyMode's browse branch loads with the
          // current state.search, so setting it afterwards would fire one
          // unfiltered page load before the real one.
          const searchInput = $('#searchInput');
          if (searchInput) searchInput.value = query;
          state.search = query;
          syncClearSearch();
          applyMode('browse');
          syncBrowseUrl('push');
        }
        return;
      }
      const shell = target ? target.closest('.character-card-shell') : null;
      const btn = target ? (target.closest('[data-character-select]') || shell?.querySelector('[data-character-select]')) : null;
      if (!btn || !characterList.contains(btn)) return;
      const characterId = Number(btn.dataset.characterSelect);
      if (!characterId) return;
      if (Number(state.characterLibrarySelectedCharacterId) !== characterId) {
        closeCharacterEdit();
      }
      state.characterLibrarySelectedCharacterId = characterId;
      openCharacterReferences();
      loadCharacterLibrary({characterId, referencesOnly: true});
    });
  }
  // Empty-state shortcut: no character yet, so offer the import zone directly
  // instead of leaving the user in a dead list.
  if (characterList) {
    characterList.addEventListener('click', e => {
      const target = e.target instanceof Element ? e.target : null;
      const gotoBtn = target ? target.closest('[data-character-library-goto]') : null;
      if (gotoBtn && characterList.contains(gotoBtn)) {
        gotoCharacterLibraryPanel(gotoBtn.dataset.characterLibraryGoto);
        return;
      }
      const createTrigger = target ? target.closest('[data-character-create-trigger]') : null;
      if (createTrigger && characterList.contains(createTrigger)) {
        openCharacterCreate();
        return;
      }
      const importTrigger = target ? target.closest('[data-character-import-trigger]') : null;
      if (importTrigger && characterList.contains(importTrigger)) {
        startCharacterTagImport();
        return;
      }
    });
  }
  const characterLibraryViews = $('#characterLibraryViews');
  if (characterLibraryViews) {
    characterLibraryViews.addEventListener('click', e => {
      const target = e.target instanceof Element ? e.target : null;
      const btn = target ? target.closest('[data-character-library-view]') : null;
      if (!btn || !characterLibraryViews.contains(btn)) return;
      setCharacterLibraryMobileView(btn.dataset.characterLibraryView);
    });
    bindTablistKeyboardNav(characterLibraryViews, tab => {
      setCharacterLibraryMobileView(tab.dataset.characterLibraryView);
    });
  }
  const characterLibraryBackBtn = $('#characterLibraryBackBtn');
  if (characterLibraryBackBtn) {
    characterLibraryBackBtn.addEventListener('click', () => {
      setCharacterLibraryMobileView('characters');
    });
  }
  const characterUnverifiedFilterBtn = $('#characterUnverifiedFilterBtn');
  if (characterUnverifiedFilterBtn) {
    characterUnverifiedFilterBtn.addEventListener('click', () => {
      toggleCharacterUnverifiedFilter();
    });
  }
  const characterDiscoverCandidatesBtn = $('#characterDiscoverCandidatesBtn');
  if (characterDiscoverCandidatesBtn) {
    characterDiscoverCandidatesBtn.addEventListener('click', () => {
      discoverCharacterReferenceCandidates(state.characterLibrarySelectedCharacterId);
    });
  }
  const characterReferenceUploadBtn = $('#characterReferenceUploadBtn');
  const characterReferenceUploadInput = $('#characterReferenceUploadInput');
  if (characterReferenceUploadBtn && characterReferenceUploadInput) {
    characterReferenceUploadBtn.addEventListener('click', () => {
      if (!state.characterLibrarySelectedCharacterId) {
        toast('请先选择角色', 'error');
        return;
      }
      characterReferenceUploadInput.click();
    });
    characterReferenceUploadInput.addEventListener('change', () => {
      const file = characterReferenceUploadInput.files && characterReferenceUploadInput.files[0];
      // Clear before uploading, otherwise re-picking the same file never fires
      // `change` again.
      characterReferenceUploadInput.value = '';
      if (file) {
        uploadCharacterReference(state.characterLibrarySelectedCharacterId, file);
      }
    });
  }
  const characterReferenceList = $('#characterReferenceList');
  if (characterReferenceList) {
    characterReferenceList.addEventListener('click', e => {
      const target = e.target instanceof Element ? e.target : null;
      const verifyAllBtn = target ? target.closest('[data-character-reference-verify-all]') : null;
      if (verifyAllBtn && characterReferenceList.contains(verifyAllBtn)) {
        verifyAllCharacterReferences(Number(verifyAllBtn.dataset.characterReferenceVerifyAll));
        return;
      }
      const verifyBtn = target ? target.closest('[data-character-reference-verify]') : null;
      if (verifyBtn && characterReferenceList.contains(verifyBtn)) {
        verifyCharacterReference(Number(verifyBtn.dataset.characterId), Number(verifyBtn.dataset.characterReferenceVerify));
        return;
      }
      const btn = target ? target.closest('[data-character-reference-delete]') : null;
      if (!btn || !characterReferenceList.contains(btn)) return;
      deleteCharacterReference(Number(btn.dataset.characterId), Number(btn.dataset.characterReferenceDelete));
    });
  }
  const characterClusterArtistSelect = $('#characterClusterArtistSelect');
  if (characterClusterArtistSelect) {
    characterClusterArtistSelect.addEventListener('change', e => {
      const val = Number(e.target.value || 0);
      state.characterClusterArtistId = val || null;
      renderCharacterClusterPanel();
    });
  }
  const characterClusterDiscoverBtn = $('#characterClusterDiscoverBtn');
  if (characterClusterDiscoverBtn) {
    characterClusterDiscoverBtn.addEventListener('click', () => {
      const selectedVal = Number($('#characterClusterArtistSelect')?.value || state.characterClusterArtistId || state.currentArtist?.id || 0);
      discoverCharacterClusters(selectedVal);
    });
  }
  const characterClusterNextBatchBtn = $('#characterClusterNextBatchBtn');
  if (characterClusterNextBatchBtn) {
    characterClusterNextBatchBtn.addEventListener('click', () => {
      const discovery = state.characterClusterDiscovery;
      const nextAfter = Number(discovery?.next_after_item_id || 0);
      const selectedVal = Number(discovery?.artist_id || $('#characterClusterArtistSelect')?.value || state.characterClusterArtistId || state.currentArtist?.id || 0);
      if (selectedVal && nextAfter > 0) {
        discoverCharacterClusters(selectedVal, { afterItemId: nextAfter });
      }
    });
  }
  const characterClusterCommitAllBtn = $('#characterClusterCommitAllBtn');
  if (characterClusterCommitAllBtn) {
    characterClusterCommitAllBtn.addEventListener('click', () => {
      commitCharacterClusterDecisions();
    });
  }
  const characterClustersFoldBtn = $('#characterClustersFoldBtn');
  if (characterClustersFoldBtn) {
    characterClustersFoldBtn.addEventListener('click', toggleCharacterClustersFold);
  }
  const characterClusterPrefilter = $('#characterClusterPrefilter');
  if (characterClusterPrefilter) {
    characterClusterPrefilter.addEventListener('click', e => {
      const target = e.target instanceof Element ? e.target : null;
      const btn = target ? target.closest('[data-cluster-apply-prefilter]') : null;
      if (btn && characterClusterPrefilter.contains(btn)) {
        applyCharacterClusterPrefilter();
      }
    });
  }
  const characterClusterList = $('#characterClusterList');
  if (characterClusterList) {
    characterClusterList.addEventListener('click', e => {
      const target = e.target instanceof Element ? e.target : null;
      if (!target) return;
      const hintBtn = target.closest('[data-cluster-hint-cluster]');
      if (hintBtn && characterClusterList.contains(hintBtn)) {
        applyCharacterClusterHint(
          Number(hintBtn.dataset.clusterHintCluster),
          hintBtn.dataset.clusterHintName || '',
          hintBtn.dataset.clusterMatchedHint || ''
        );
        return;
      }
      const commitBtn = target.closest('[data-cluster-commit-one]');
      if (commitBtn && characterClusterList.contains(commitBtn)) {
        commitCharacterClusterDecisions([Number(commitBtn.dataset.clusterCommitOne)]);
      }
    });
    characterClusterList.addEventListener('input', e => {
      const target = e.target instanceof Element ? e.target : null;
      if (!target) return;
      if (target.dataset.clusterName) {
        updateCharacterClusterDraft(Number(target.dataset.clusterName), { name: target.value });
      } else if (target.dataset.clusterSeries) {
        updateCharacterClusterDraft(Number(target.dataset.clusterSeries), { series: target.value });
      }
    });
    characterClusterList.addEventListener('change', e => {
      const target = e.target instanceof Element ? e.target : null;
      if (!target) return;
      if (target.dataset.clusterVerdict) {
        updateCharacterClusterDraft(Number(target.dataset.clusterVerdict), { verdict: target.value });
        renderCharacterClusterPanel();
      } else if (target.dataset.clusterMulti) {
        updateCharacterClusterDraft(Number(target.dataset.clusterMulti), { isMultiShot: Boolean(target.checked) });
      }
    });
  }
  const maintenanceTabs = $('.maintenance-view-tabs');
  if (maintenanceTabs) {
    // Mirror horizontal scroll state so CSS can show/hide the edge fade that
    // hints at off-screen views on mobile.
    maintenanceTabs.addEventListener('scroll', syncMaintenanceTabsEdge, {passive: true});
    // Coalesce window resize events to one animation frame and skip work
    // entirely while browse mode is active.
    let maintenanceResizeFrame = 0;
    const onMaintenanceResize = () => {
      if (state.mode !== 'moves' || maintenanceResizeFrame) return;
      maintenanceResizeFrame = requestAnimationFrame(() => {
        maintenanceResizeFrame = 0;
        if (state.mode !== 'moves') return;
        syncMaintenanceTabsEdge();
        // Crossing the mobile breakpoint must repaint the character-library
        // view switch: desktop shows all three zones again.
        applyCharacterLibraryMobileView();
      });
    };
    window.addEventListener('resize', onMaintenanceResize);
    syncMaintenanceTabsEdge();
    const activateMaintenanceTab = btn => {
      setMaintenanceView(btn.dataset.maintenanceView);
      if (state.mode === 'moves') {
        refreshActiveMaintenanceView({preserveScroll: true, reason: 'tab'}).catch(e => {
          if (!isAbortError(e)) toast('维护页面刷新失败：' + (e.message || e), 'error');
        });
      }
    };
    maintenanceTabs.addEventListener('click', e => {
      const target = e.target instanceof Element ? e.target : null;
      const btn = target ? target.closest('[data-maintenance-view]') : null;
      if (!btn || !maintenanceTabs.contains(btn)) return;
      activateMaintenanceTab(btn);
    });
    bindTablistKeyboardNav(maintenanceTabs, activateMaintenanceTab, {allowVertical: true});
  }
  const overviewActions = $('#overviewActionCards');
  if (overviewActions) {
    overviewActions.addEventListener('click', e => {
      const target = e.target instanceof Element ? e.target : null;
      const card = target ? target.closest('[data-maintenance-jump]') : null;
      if (!card || !overviewActions.contains(card)) return;
      handleMaintenanceJump(card.dataset.maintenanceJump);
    });
  }
  const healthGrid = $('#healthGrid');
  if (healthGrid) {
    const jumpToRecentErrors = () => {
      setMaintenanceView('records');
      loadMoveWorkbench({view: 'records'}).then(() => {
        const panel = $('#operationRuntimeLogPanel');
        if (panel) {
          panel.open = true;
          panel.scrollIntoView?.({behavior: 'smooth', block: 'start'});
        }
      }).catch(() => {});
    };
    const isRecentErrorsJumpEvent = e => {
      const target = e.target instanceof Element ? e.target : null;
      const errCard = target ? target.closest('[data-recent-errors-jump]') : null;
      return Boolean(errCard && healthGrid.contains(errCard) && !target.closest('summary'));
    };
    healthGrid.addEventListener('click', e => {
      const target = e.target instanceof Element ? e.target.closest('[data-error-artists-open]') : null;
      if (target && healthGrid.contains(target)) {
        openErrorArtistsDialog();
        return;
      }
      if (isRecentErrorsJumpEvent(e)) {
        jumpToRecentErrors();
      }
    });
    bindButtonKeyActivation(healthGrid, jumpToRecentErrors, isRecentErrorsJumpEvent);
  }
  const mlDownloadSourceSelect = $('#mlDownloadSourceSelect');
  if (mlDownloadSourceSelect) {
    mlDownloadSourceSelect.addEventListener('change', () => saveMlDownloadSource());
  }
  const mlRuntimeRetryBtn = $('#mlRuntimeRetryBtn');
  if (mlRuntimeRetryBtn) {
    mlRuntimeRetryBtn.addEventListener('click', () => retryMlRuntime());
  }
  const errorArtistsDialogEl = $('#errorArtistsDialog');
  if (errorArtistsDialogEl) {
    $('#errorArtistsCloseBtn')?.addEventListener('click', closeErrorArtistsDialog);
    bindModalDialog(errorArtistsDialogEl, { onClose: closeErrorArtistsDialog });
  }
  const errorArtistsScroll = $('#errorArtistsDialog .artist-links-dialog-body');
  if (errorArtistsScroll) {
    let errorArtistsScrollRaf = 0;
    errorArtistsScroll.addEventListener('scroll', () => {
      if (errorArtistsScrollRaf) return;
      errorArtistsScrollRaf = requestAnimationFrame(() => {
        errorArtistsScrollRaf = 0;
        if (errorArtistsScroll.scrollTop + errorArtistsScroll.clientHeight >= errorArtistsScroll.scrollHeight - 80) {
          loadErrorArtistsPage();
        }
      });
    }, {passive: true});
  }
  const errorArtistsSearch = $('#errorArtistsSearch');
  if (errorArtistsSearch) {
    errorArtistsSearch.addEventListener('input', debounce(e => {
      state.errorArtistsQuery = e.target.value.trim();
      state.errorArtistsRequestSeq += 1;
      loadErrorArtistsPage({reset: true});
    }, 300));
  }
  const errorArtistsSort = $('#errorArtistsSort');
  if (errorArtistsSort) errorArtistsSort.addEventListener('change', e => {
    state.errorArtistsSort = e.target.value === 'count' ? 'count' : 'recent';
    state.errorArtistsRequestSeq += 1;
    loadErrorArtistsPage({reset: true});
  });
  $('#errorArtistsMore')?.addEventListener('click', () => loadErrorArtistsPage());
  $('#errorArtistsList')?.addEventListener('click', e => {
    const target = e.target instanceof Element ? e.target.closest('[data-error-artist-id]') : null;
    if (!target) return;
    jumpToErrorArtist({artist_id: target.dataset.errorArtistId, latest_plan_id: target.dataset.errorLatestPlanId});
  });

  document.addEventListener('visibilitychange', () => {
    if (state.mode === 'moves' && !document.hidden) {
      refreshActiveMaintenanceView({preserveScroll: true, reason: 'visible'}).catch(e => {
        if (!isAbortError(e)) toast('维护页面刷新失败：' + (e.message || e), 'error');
      });
      scheduleMaintenanceAutoRefresh();
    }
  });

  $('#manualBackupBtn').addEventListener('click', async () => {
    if (isActionBusy('backup-manual')) return;
    setActionBusy('backup-manual', '', true);
    const btn = $('#manualBackupBtn');
    const result = $('#backupResult');
    btn.disabled = true;
    btn.textContent = '备份中';
    result.textContent = '';
    result.style.color = '';
    try {
      const r = await API.post('/api/backup');
      result.textContent = r.ok ? '备份完成' : '备份失败';
      result.style.color = r.ok ? 'var(--status-ok)' : 'var(--status-danger)';
      await loadHealthSummary();
    } catch (e) {
      result.textContent = '备份失败：' + (e.message || e);
      result.style.color = 'var(--status-danger)';
    } finally {
      btn.disabled = false;
      btn.textContent = '立即备份数据库';
      setActionBusy('backup-manual', '', false);
    }
  });

  $('#dimensionBackfillBtn').addEventListener('click', backfillItemDimensions);

}
