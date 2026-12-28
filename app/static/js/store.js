// Per-domain stores plus the request-sequence and busy-guard tools. Plan §2
// C3 (G1) replaces the original single mutable state blob with three named
// stores (browse / selection / maintenance). Every field is declared up front
// and set/patch reject undeclared keys. The legacy `state` export is a
// read-write proxy that resolves `state.field` into the matching domain so
// the existing call sites keep working without rewrites.
//
// Store API:
//   store.get(key) / store.set(key, value) / store.patch({...})
//   store.keys() / store.fields() for inspection and tests.
//
// Request-sequence and busy-guard tools (nextRequestSeq, isCurrentRequestSeq,
// setActionBusy, ...) still operate through the selection store, so they keep
// the same observable behavior as before.
//
// There is deliberately no subscribe/emit: no product module ever subscribed,
// and static controls bind their own DOM listeners (see events.js), so the
// change-notification plumbing carried no consumer.

// Safe localStorage wrapper shared across views (replaces scattered try/catch blocks).
// Even evaluating `typeof localStorage` triggers the browser's global getter and
// throws SecurityError when storage access is blocked, so keep detection inside try/catch.
function safeLocalStorage() {
  try {
    return typeof localStorage === 'undefined' ? null : localStorage;
  } catch (_) {
    return null;
  }
}

export const storage = {
  get(key, fallback = null) {
    try {
      const ls = safeLocalStorage();
      if (!ls) return fallback;
      const val = ls.getItem(key);
      return val === null ? fallback : val;
    } catch (_) {
      return fallback;
    }
  },
  set(key, value) {
    try {
      const ls = safeLocalStorage();
      if (!ls) return false;
      if (value === null || value === undefined) ls.removeItem(key);
      else ls.setItem(key, String(value));
      return true;
    } catch (_) {
      return false;
    }
  },
  remove(key) {
    return storage.set(key, null);
  },
  getJson(key, fallback = null) {
    const raw = storage.get(key, null);
    if (!raw) return fallback;
    try {
      return JSON.parse(raw);
    } catch (_) {
      return fallback;
    }
  },
  setJson(key, value) {
    try {
      return storage.set(key, JSON.stringify(value));
    } catch (_) {
      return false;
    }
  },
};

const FIELDS = Symbol('fields');

function createStore(initial) {
  const fields = {...initial};

  function assertField(key) {
    if (!Object.prototype.hasOwnProperty.call(fields, key)) {
      throw new Error(`store: unknown field "${String(key)}"`);
    }
  }

  return {
    [FIELDS]: fields,
    has(key) {
      return Object.prototype.hasOwnProperty.call(fields, key);
    },
    keys() {
      return Object.keys(fields);
    },
    fields() {
      return {...fields};
    },
    get(key) {
      assertField(key);
      return fields[key];
    },
    set(key, value) {
      assertField(key);
      fields[key] = value;
      return value;
    },
    patch(updates) {
      if (!updates || typeof updates !== 'object') {
        throw new Error('store.patch requires a plain object of updates');
      }
      const changed = [];
      for (const key of Object.keys(updates)) {
        assertField(key);
        const prev = fields[key];
        const next = updates[key];
        if (!Object.is(prev, next)) {
          fields[key] = next;
          changed.push(key);
        }
      }
      return changed;
    },
  };
}

// ---- Domain declarations ----
//
// Every field is declared up front. `selection` owns the cross-cutting
// request-sequence counters and busy-guard set so existing tools continue to
// find them where callers expect.

const browse = createStore({
  artists: [],
  artistsLoaded: false,
  artistsLoadError: false,
  bootInitializing: null,
  currentArtist: null,
  stats: null,
  mode: 'browse',
  view: 'grid',
  cardRatio: '4x3',
  themeMode: 'light',
  lang: 'zh',
  activeRole: null,
  activeMedia: null,
  globalTagName: '',
  selectedTags: [],
  activeFolder: null,
  activeTriage: 'all',
  search: '',
  searchScope: 'auto',
  searchTarget: 'all',
  itemSort: 'date_desc',
  itemDateFrom: '',
  itemDateTo: '',
  itemUndatedOnly: false,
  itemSortExplicit: false,
  searchOptionsOpen: false,
  duplicatesOnly: false,
  duplicatesRefreshInFlight: false,
  duplicatesRefreshFingerprint: null,
  duplicatesRefreshFailures: 0,
  allItems: [],
  itemsTotal: 0,
  itemsOffset: 0,
  itemsCursor: null,
  hasMoreItems: false,
  loadingItems: false,
  itemsLoadError: false,
  loadingMoreItems: false,
  itemLoadSeq: 0,
  artistLoadSeq: 0,
  urlRestoreSeq: 0,
  scanRefreshSeq: 0,
  browseUrlRestored: false,
  returnToView: null,
  tags: [],
  tagSearchResults: [],
  folders: null,
  duplicateFolders: [],
  filterDrawerOpen: false,
  mobileHeaderToolsOpen: false,
  mobileColumns: 2,
  sidebarWidth: 260,
  sidebarTagRatio: 46,
  sidebarCollapsed: {filters: false, tags: false, folders: false, duplicates: true},
  sidebarRailCollapsed: false,
  excludeTags: [],
  tagsMode: 'and',
  minWidth: null,
  maxWidth: null,
  minHeight: null,
  maxHeight: null,
  aspect: '',
  minStars: 0,
  poolId: null,
  poolName: '',
  randomSeed: '',
  sfwEnabled: false,
  sfwUnavailable: false,
  sfwSettings: null,
});

const selection = createStore({
  selectedIds: new Set(),
  lastSelectedItemId: null,
  editMode: false,
  selectedEditTagIds: new Set(),
  selectedEditTagNames: new Set(),
  editTagQuery: '',
  editContextArtistId: null,
  editContextKey: '',
  editTagContextLoading: false,
  editGlobalTagResults: [],
  editGlobalTagSearchLoading: false,
  editCharacterResults: [],
  characterTagSuggestions: [],
  characterSuggestionSelectedNames: new Set(),
  characterSuggestionCache: new Map(),
  characterSuggestionSeq: 0,
  characterSuggestionPageKey: '',
  characterSuggestionScheduleSeq: 0,
  characterSuggestionScheduleTimer: null,
  characterSuggestionScheduleFrame: null,
  characterSuggestionLoading: false,
  characterSuggestionStatus: 'idle',
  characterSuggestionMessage: '',
  characterSuggestionSampleTotal: 0,
  characterSuggestionSampleLimit: 0,
  selectionMarquee: null,
  selectionModifierDown: false,
  suppressNextGridClick: false,
  selectionRestoreSeq: 0,
  maintenanceLoadSeq: 0,
  recycleLoadSeq: 0,
  characterLibraryLoadSeq: 0,
  characterClusterDiscoverSeq: 0,
  errorArtistsRequestSeq: 0,
  actionBusy: new Set(),
  lightboxIndex: -1,
  lastFocusedBeforeLightbox: null,
  lightboxZoom: 1,
  lightboxPanX: 0,
  lightboxPanY: 0,
  lightboxPanActive: false,
  lightboxPanPointerX: 0,
  lightboxPanPointerY: 0,
  lightboxPanStartX: 0,
  lightboxPanStartY: 0,
  lightboxPointers: new Map(),
  lightboxPinchActive: false,
  lightboxPinchStartDistance: 0,
  lightboxPinchStartZoom: 1,
  lightboxTapPointerId: null,
  lightboxTapStartX: 0,
  lightboxTapStartY: 0,
  lightboxTapMoved: false,
  lightboxLastTapAt: 0,
  lightboxLastTapX: 0,
  lightboxLastTapY: 0,
  lightboxWheelLastAt: 0,
  lightboxLoadToken: 0,
  lightboxMetadataOpen: false,
  lightboxMetadataItemId: null,
  lightboxStackId: null,
});

const maintenance = createStore({
  maintenanceView: 'overview',
  scanRunning: false,
  lastScanState: null,
  lastSeenScanRun: null,
  moveCandidates: [],
  movePendingTotal: 0,
  moveCandidateGroups: [],
  moveWaitingHashCount: 0,
  moveHistory: [],
  moveHistoryTotal: 0,
  moveHistoryHasMore: false,
  moveHistoryLimit: 0,
  moveHistoryLoading: false,
  folderRenameAuto: null,
  recycleBin: null,
  recycleSelectedIds: new Set(),
  lastRecycleSelectedId: null,
  recycleViewMode: (() => {
    const saved = storage.get('gallery_recycle_view_mode', 'grid');
    return (saved === 'grid' || saved === 'table') ? saved : 'grid';
  })(),
  recycleStrategy: 'system',
  recycleSystemSupported: true,
  archivePlans: [],
  archiveSettings: null,
  archivePreview: null,
  archiveRun: null,
  archiveWorkbenchLoading: false,
  artistFolderMoveRoots: [],
  artistFolderMovePreview: null,
  artistFolderMoveLoading: false,
  artistFolderMoveError: '',
  artistFolderMoveParentPath: '',
  // One directory browser serves every caller that has to pick a folder under
  // a media root (the artist move destination, a new subscription's parent).
  // `directoryPickerPurpose` names which field the confirmed path lands in.
  directoryPickerPurpose: '',
  directoryPickerPath: '',
  directoryPickerEntries: [],
  directoryPickerLoading: false,
  directoryPickerFilter: '',
  itemMoveFolderTarget: '',
  itemMoveFolderFilter: '',
  downloadArtistRoots: [],
  downloadArtistRootIndex: 0,
  downloadArtistParentPath: '',
  artistLinks: null,
  artistLinksLoading: false,
  artistLinksCategory: 'all',
  artistLinksProvider: 'all',
  artistLinksAvailability: 'all',
  artistLinksQuery: '',
  artistProfileLinks: null,
  artistProfileLinksLoading: false,
  artistArchivePasswords: [],
  characterLibrary: null,
  characterLibraryLoading: false,
  characterLibrarySelectedCharacterId: null,
  characterLibrarySearchQuery: '',
  characterLibrarySeriesFilter: '',
  characterLibraryMobileView: 'characters',
  characterImportJob: null,
  characterImportJobTimer: null,
  characterImportFinishedJobId: null,
  characterImportPollFailures: 0,
  characterClusterArtistId: null,
  characterClusterDiscovery: null,
  characterClusterLoading: false,
  characterClusterDrafts: {},
  hashStatus: null,
  dimensionBackfill: null,
  healthSummary: null,
  mlRuntimeStatus: null,
  mlRuntimeSettings: null,
  mlRuntimeSaving: false,
  readOnlyMode: false,
  errorArtists: [],
  errorArtistsTotal: null,
  errorArtistsQuery: '',
  errorArtistsSort: 'recent',
  errorArtistsOffset: 0,
  errorArtistsHasMore: false,
  errorArtistsLoading: false,
  errorArtistsScrollTop: 0,
  operationLog: null,
  // 下载与订阅面板（Pawchive 订阅下载 + 命名模板）
  downloadSettings: null,
  downloadDefaults: null,
  downloadSubscriptions: [],
  downloadEvents: [],
  downloadArtists: [],
  downloadSyncStatus: null,
  downloadLoading: false,
  // The day whose post list is open under its subscription, and that list. The
  // per-post verdicts are derived by the backend, so the panel shows what it
  // last read rather than a guess made from the click.
  downloadOpenDay: null,
  downloadDayPosts: null,
  downloadDayPostsRequest: null,
  downloadCalendarOpen: {},
  // Candidate lists the panel has asked for, keyed by post id. Cleared for a
  // post once its candidate is bound.
  downloadCandidates: {},
  // 全部作品视图：跨订阅的稳定游标列表、当前筛选、以及跨页选择。
  // `downloadAllSelection` 是显式勾选的 post id；`downloadAllSelectAll` 表示
  // 「当前筛选的全部作品」——它不是一个 id 列表，所以不能与前者混为一谈。
  downloadAllWorks: null,
  // Query string the in-flight 全部作品 read was built from; a late response
  // for an older filter/cursor is dropped instead of overwriting newer rows.
  downloadAllWorksRequest: null,
  // Bumped when the panel is opened, so the 全部作品 list is re-read then and not
  // on every auto-refresh tick; `...LoadedRevision` records what has been read.
  downloadAllWorksRevision: 0,
  downloadAllWorksLoadedRevision: 0,
  downloadAllFilter: {subscriptionId: null, day: '', state: '', search: '', artistId: null},
  downloadAllSelection: new Set(),
  lastDownloadWorkSelectedId: null,
  downloadAllSelectAll: false,
  downloadAllSearchTimer: null,
  downloadSyncPolling: false,
  downloadSyncPollTimer: null,
  downloadActiveTemplateInput: '',
  // True while the settings form holds edits that have not been saved yet.
  // The page auto-refresh re-reads the settings; without this it would
  // repopulate the form from the server and silently drop those edits.
  downloadSettingsDirty: false,
  downloadSubscriptionSearch: '',
  downloadSubscriptionFilter: 'all',
  downloadSubscriptionsExpanded: false,
  downloadLogExpanded: false,
  operationHistoryExpanded: false,
  operationErrorsExpanded: false,
  archivePlansExpanded: false,
  archivePlanSearch: '',
  archivePlanFilter: 'all',
  characterClustersExpanded: false,
  moveCandidateGroupsExpanded: false,
  recycleSearchQuery: '',
  // 网盘下载面板（JDownloader 本地桥）。
  netdiskSettings: null,
  netdiskConnection: null,
  netdiskJobs: [],
  netdiskJobFilter: 'all',
  netdiskJobSearch: '',
  netdiskJobsExpanded: false,
  netdiskLoading: false,
  // Same reason as `downloadSettingsDirty`: the maintenance page re-reads the
  // panel on a timer, and repopulating the form on every tick would drop
  // whatever the user has typed but not saved.
  netdiskSettingsDirty: false,
  // The generated pairing script and its token, held only in memory. The
  // backend never returns the token again, so it is shown once and not kept in
  // a store that a refresh could clear while the user is copying it.
  netdiskScript: null,
  // The netdisk panel's manual dispatch form: the post resolved from an id /
  // link, or the raw link when it matches no library post. Held until submit
  // or re-resolve so the busy submit button keeps its enabled state in sync.
  netdiskResolvedPost: null,
  netdiskResolvedLink: null,
  // Per-work file lists for 单文件重试, keyed by post id. Read on demand: a
  // subscription day can hold dozens of works and the list is only interesting
  // once the user asks for one.
  downloadPostFiles: {},
  _filterFocusReturn: null,
  activityTasks: [],
  activityClientTasks: {},
  activityActiveCount: 0,
  activityPaused: false,
  activityDrawerOpen: false,
  activitySseConnected: false,
  activityEndpointUnavailable: false,
  phashStatus: null,
  stacksList: [],
  stacksLoading: false,
  stacksUnavailable: false,
  ccipEmbeddingsStatus: null,
  clusterCooldowns: null,
  wd14Status: null,
  mcpSettings: null,
  mcpApprovals: [],
  mcpApprovalsFilter: 'pending',
  mcpUnavailable: false,
  notificationSettings: null,
  notificationSettingsDirty: false,
  notificationUnavailable: false,
  workerSchedule: null,
  workerScheduleDirty: false,
  workerScheduleUnavailable: false,
});

const DOMAINS = {browse, selection, maintenance};

function lookup(key) {
  for (const store of [browse, selection, maintenance]) {
    if (store.has(key)) return store;
  }
  return null;
}

// Legacy compatibility: `state.field` reads/writes the matching domain. Reads
// are cheap; writes route through the store so subscribers fire. Unknown keys
// throw on set (mirroring the per-store contract) and return undefined on
// get (to keep `state.someMissingField ?? defaultValue` patterns working).
export const state = new Proxy({}, {
  get(_target, key) {
    if (typeof key !== 'string') return undefined;
    const store = lookup(key);
    if (!store) return undefined;
    return store.get(key);
  },
  set(_target, key, value) {
    if (typeof key !== 'string') return true;
    const store = lookup(key);
    if (!store) {
      throw new Error(`store: unknown field "${key}"`);
    }
    store.set(key, value);
    return true;
  },
  has(_target, key) {
    if (typeof key !== 'string') return false;
    return Boolean(lookup(key));
  },
  ownKeys() {
    return [...browse.keys(), ...selection.keys(), ...maintenance.keys()];
  },
  getOwnPropertyDescriptor(_target, key) {
    if (typeof key !== 'string') return undefined;
    const store = lookup(key);
    if (!store) return undefined;
    return {enumerable: true, configurable: true};
  },
});

export {browse, selection, maintenance, DOMAINS};

// ---- Request-sequence and busy-guard tools ----
//
// These tools historically lived on the monolithic state. They continue to
// read/write through the per-domain stores so observable behavior matches.

export function nextRequestSeq(name) {
  const store = lookup(name);
  if (!store) {
    throw new Error(`nextRequestSeq: unknown counter "${name}"`);
  }
  const next = Number(store.get(name) || 0) + 1;
  store.set(name, next);
  return next;
}

export function isCurrentRequestSeq(name, seq) {
  const store = lookup(name);
  if (!store) return false;
  return Number(store.get(name) || 0) === Number(seq);
}

// Unified AbortController + monotonic sequence guard for latest-wins async loads.
export function createLatestRequest(seqName = null) {
  let controller = null;
  let localSeq = 0;

  function abort() {
    if (controller) {
      try { controller.abort(); } catch (_) {}
      controller = null;
    }
  }

  function next() {
    abort();
    const seq = seqName ? nextRequestSeq(seqName) : (localSeq += 1);
    controller = typeof AbortController === 'function' ? new AbortController() : null;
    const ctrl = controller;
    return {
      seq,
      signal: ctrl ? ctrl.signal : undefined,
      controller: ctrl,
      isCurrent: () => (seqName ? isCurrentRequestSeq(seqName, seq) : localSeq === seq),
      release: () => {
        if (controller === ctrl) controller = null;
      },
    };
  }

  function cancel() {
    abort();
    if (seqName) nextRequestSeq(seqName);
    else localSeq += 1;
  }

  return {
    next,
    abort,
    cancel,
    isCurrent: seq => (seqName ? isCurrentRequestSeq(seqName, seq) : localSeq === seq),
    get signal() { return controller ? controller.signal : undefined; },
  };
}

export function isTerminalScanState(s) {
  return Boolean(
    s && (
      (s.status === 'idle' && ['complete', 'stopped', 'interrupted', 'error', 'partial', 'failed'].includes(s.phase))
      || s.status === 'error'
    )
  );
}

export function scanRunKeyOf(s) {
  if (!s || typeof s !== 'object') return null;
  if (s.scan_id) return `scan_id:${s.scan_id}`;
  if (s.started_at != null) return `started_at:${s.started_at}`;
  if (s.updated_at != null) return `updated_at:${s.updated_at}`;
  return null;
}

export function shouldRefreshScanRun(s, lastSeenRun) {
  const key = scanRunKeyOf(s);
  if (key == null) return {refresh: false, key: null};
  if (isTerminalScanState(s) && key !== lastSeenRun) return {refresh: true, key};
  return {refresh: false, key};
}

export function ingestScanState(s) {
  const isInitialScanSnapshot = !maintenance.get('lastScanState');
  const wasScanning = Boolean(maintenance.get('lastScanState') && maintenance.get('lastScanState').status === 'scanning');
  maintenance.patch({lastScanState: s, scanRunning: s.status === 'scanning'});
  const gate = shouldRefreshScanRun(s, maintenance.get('lastSeenScanRun'));
  const isError = Boolean(s && (s.phase === 'error' || s.phase === 'failed' || s.status === 'error'));
  const isPartial = Boolean(s && s.phase === 'partial');
  const scanJustFinished = Boolean(wasScanning && isTerminalScanState(s));
  let refresh = false;
  if (s.status !== 'scanning' && gate.refresh) {
    maintenance.set('lastSeenScanRun', gate.key);
    if (!(isInitialScanSnapshot && isTerminalScanState(s))) {
      refresh = true;
    }
  }
  return {
    scanning: s.status === 'scanning',
    refresh,
    toast: scanJustFinished,
    phase: s ? s.phase : '',
    error: isError ? (s.current_path || s.error || '扫描出错') : (isPartial ? (s.current_path || '部分未完成') : null),
  };
}

export function actionBusyKey(name, id = '') {
  return id ? `${name}:${id}` : name;
}

export function isActionBusy(name, id = '') {
  return selection.get('actionBusy').has(actionBusyKey(name, id));
}

export function setActionBusy(name, id = '', busy = true) {
  const set = selection.get('actionBusy');
  const key = actionBusyKey(name, id);
  if (busy) set.add(key);
  else set.delete(key);
  // The Set reference rarely changes; rebroadcast for any subscribers that
  // capture it directly rather than reading through get().
  selection.set('actionBusy', set);
}

// ---- Unified Activity Task aggregation & client task reporting ----
// Pure helpers live here so main.js, editbar.js, and the lazy activity_drawer
// share one deduplication contract without pulling the drawer into boot JS.

const ACTIVE_TASK_STATUSES = new Set([
  'running', 'active', 'scanning', 'processing', 'extracting', 'compressing', 'queued', 'pending',
]);
const activityUpdateListeners = new Set();

export function onActivityStateChange(fn) {
  if (typeof fn !== 'function') return () => {};
  activityUpdateListeners.add(fn);
  return () => { activityUpdateListeners.delete(fn); };
}

export function notifyActivityStateChange() {
  for (const fn of Array.from(activityUpdateListeners)) {
    try { fn(); } catch (_) {}
  }
}

export function isActivityTaskActive(task) {
  const status = String(task?.status || '').trim().toLowerCase();
  return ACTIVE_TASK_STATUSES.has(status);
}

export function normalizeActivityTask(raw, fallbackSource = 'server') {
  if (!raw || typeof raw !== 'object') return null;
  const id = String(raw.id || '').trim();
  if (!id) return null;
  const kind = String(raw.kind || 'task').trim();
  const status = String(raw.status || 'idle').trim().toLowerCase();
  const currentNum = raw.current != null && Number.isFinite(Number(raw.current)) ? Math.max(0, Number(raw.current)) : null;
  const totalNum = raw.total != null && Number.isFinite(Number(raw.total)) ? Math.max(0, Number(raw.total)) : null;
  let progress = raw.progress != null && Number.isFinite(Number(raw.progress)) ? Number(raw.progress) : null;
  if (progress === null && currentNum !== null && totalNum !== null && totalNum > 0) {
    progress = (currentNum / totalNum) * 100;
  }
  if (progress !== null) {
    if (progress > 0 && progress <= 1 && (totalNum == null || totalNum > 1) && raw.progress != null && Number(raw.progress) <= 1 && !Number.isInteger(Number(raw.progress))) {
      progress *= 100;
    }
    progress = Math.max(0, Math.min(100, Math.round(progress)));
  }
  const updatedRaw = raw.updated_at;
  let updatedAt = 0;
  if (typeof updatedRaw === 'number' && Number.isFinite(updatedRaw)) {
    updatedAt = updatedRaw;
  } else if (typeof updatedRaw === 'string' && updatedRaw.trim()) {
    const parsed = Date.parse(updatedRaw);
    updatedAt = Number.isFinite(parsed) ? parsed : 0;
  }
  return {
    id,
    kind,
    title: String(raw.title || kind || id),
    status,
    progress,
    current: currentNum,
    total: totalNum,
    detail: raw.detail != null ? String(raw.detail) : '',
    updated_at: updatedAt,
    tab: raw.tab ? String(raw.tab).trim() : '',
    source: raw.source === 'client' || fallbackSource === 'client' ? 'client' : 'server',
  };
}

export function mergeActivityTasks(serverTasks = [], clientTasks = {}) {
  const byId = new Map();
  const listServer = Array.isArray(serverTasks) ? serverTasks : [];
  for (let i = 0; i < listServer.length; i += 1) {
    const norm = normalizeActivityTask(listServer[i], 'server');
    if (!norm) continue;
    byId.set(norm.id, norm);
  }
  const clientEntries = clientTasks instanceof Map
    ? Array.from(clientTasks.values())
    : (clientTasks && typeof clientTasks === 'object' ? Object.values(clientTasks) : []);
  for (let i = 0; i < clientEntries.length; i += 1) {
    const norm = normalizeActivityTask(clientEntries[i], 'client');
    if (!norm) continue;
    // Deduplicate against an existing server task sharing the same id or the
    // canonical 'scan' kind so WS scan telemetry and /api/tasks/summary never
    // show duplicate rows for the same scan.
    let existingKey = byId.has(norm.id) ? norm.id : null;
    if (!existingKey && norm.kind === 'scan') {
      for (const [k, existing] of byId.entries()) {
        if (existing.kind === 'scan') {
          existingKey = k;
          break;
        }
      }
    }
    if (existingKey) {
      const prev = byId.get(existingKey);
      const clientIsFresher = (norm.updated_at || 0) >= (prev.updated_at || 0)
        || (isActivityTaskActive(norm) && !isActivityTaskActive(prev));
      const merged = clientIsFresher
        ? {
          ...prev,
          ...norm,
          id: prev.id,
          tab: norm.tab || prev.tab,
          detail: norm.detail || prev.detail,
        }
        : {
          ...norm,
          ...prev,
          detail: prev.detail || norm.detail,
          tab: prev.tab || norm.tab,
        };
      byId.set(existingKey, merged);
    } else {
      byId.set(norm.id, norm);
    }
  }
  const tasks = Array.from(byId.values()).sort((a, b) => {
    const aActive = isActivityTaskActive(a) ? 1 : 0;
    const bActive = isActivityTaskActive(b) ? 1 : 0;
    if (aActive !== bActive) return bActive - aActive;
    if ((b.updated_at || 0) !== (a.updated_at || 0)) return (b.updated_at || 0) - (a.updated_at || 0);
    return a.id.localeCompare(b.id);
  });
  let activeCount = 0;
  for (let i = 0; i < tasks.length; i += 1) {
    if (isActivityTaskActive(tasks[i])) activeCount += 1;
  }
  return { tasks, activeCount };
}

function syncActivityState(reportedActive = 0) {
  const merged = mergeActivityTasks(maintenance.get('activityTasks'), maintenance.get('activityClientTasks'));
  maintenance.set('activityActiveCount', Math.max(merged.activeCount, reportedActive));
  notifyActivityStateChange();
}

export function reportClientTask(id, patch = null) {
  const key = String(id || '').trim();
  if (!key) return null;
  const currentMap = {...(maintenance.get('activityClientTasks') || {})};
  if (patch === null || patch?.remove === true) {
    delete currentMap[key];
    maintenance.set('activityClientTasks', currentMap);
    syncActivityState();
    return null;
  }
  const next = normalizeActivityTask({
    ...(currentMap[key] || {}),
    ...patch,
    id: key,
    updated_at: patch.updated_at ?? Date.now(),
  }, 'client');
  if (!next) return null;
  currentMap[key] = next;
  maintenance.set('activityClientTasks', currentMap);
  syncActivityState();
  return next;
}

export function applyServerTaskSummary(summary) {
  if (!summary || typeof summary !== 'object') return;
  if (Array.isArray(summary.tasks)) {
    maintenance.set('activityTasks', summary.tasks.map(task => normalizeActivityTask(task, 'server')).filter(Boolean));
  }
  if (typeof summary.paused === 'boolean') maintenance.set('activityPaused', summary.paused);
  const reportedActive = summary.active_count != null && Number.isFinite(Number(summary.active_count))
    ? Math.max(0, Number(summary.active_count))
    : 0;
  syncActivityState(reportedActive);
}

export function upsertServerTask(task) {
  const norm = normalizeActivityTask(task, 'server');
  if (!norm) return;
  const prevList = Array.isArray(maintenance.get('activityTasks')) ? maintenance.get('activityTasks') : [];
  maintenance.set('activityTasks', [...prevList.filter(row => row && row.id !== norm.id), norm]);
  syncActivityState();
}
