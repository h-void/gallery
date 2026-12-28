// Maintenance records: recycle bin, operation history, and runtime error log.

import { API } from '../../api.js';
import {
  state, storage, isActionBusy, setActionBusy, isCurrentRequestSeq, nextRequestSeq,
} from '../../store.js';
import {
  $, escHtml, joinUiMeta, formatHealthTime, formatBytes,
  buttonIcon, isAbortError, searchableTextMatches,
} from '../../utils.js';
import { toast } from '../../logging.js';
import { t } from '../../i18n.js';
import { refreshCurrentView } from '../../events.js';
import { setHtmlIfChanged, invalidateRenderedHtml } from './index.js';
import {
  runBusyAction, loadEndpoint, createFoldableList, fetchOpts,
  setElText, setElHidden, setPressed, htmlEmpty, htmlBtn,
} from './shared.js';

const RECYCLE_BATCH_LIMIT = 500;
const RECYCLE_STATUS_LABELS = { recycled: '可恢复', restored: '已恢复', missing: '文件缺失', error: '需要处理' };
const OP_REASON_LABELS = {
  tagged_file: '已加角色文件归位', folder_rename: '文件夹整理', folder_rename_undo: '已撤销文件夹整理',
  undo: '已撤销文件夹整理', backup_failed: '数据库备份失败', source_missing: '来源文件夹不存在',
  target_exists: '目标已存在', bad_folder_path: '文件夹路径无效', db_update_failed: '数据库路径更新失败',
  outside_artist: '路径不在画师目录内', permission_denied: '文件夹没有改名权限',
  execution_failed: '执行失败', blocked: '当前不安全，已跳过',
};
const OP_STATUS_LABELS = {
  applied: '已确认', executed: '已执行', reverted: '已撤销', preview: '自动确认',
  new: '新文件', ignored: '已忽略', failed: '失败', error: '失败',
};
const EMPTY_FOLDER_REASONS = { missing: '目录不存在', not_empty: '目录非空', outside_cleanup_root: '超出清理范围' };

const recycleEntries = (payload = state.recycleBin) => (
  Array.isArray(payload) ? payload : (Array.isArray(payload?.entries) ? payload.entries : [])
);
const recycleFileExists = e => e?.recycled_file_exists !== false;
const recycleOriginalExists = e => e?.original_file_exists === true;
const recycleSystemTrash = e => e?.system_trash === true;
const recycleBatchBusy = () => isActionBusy('recycle-batch-restore') || isActionBusy('recycle-batch-purge');

export async function loadOperationLog(options = {}) {
  const updateState = options.updateState !== false;
  return loadEndpoint(async () => {
    const log = await API.get('/api/operation-log?limit=80&error_limit=40', fetchOpts(options));
    if (updateState) state.operationLog = log;
    return log;
  }, {
    shouldRender: options.render !== false,
    render: renderOperationLog,
    onError: err => {
      const log = { history: [], errors: [], error: err.message };
      if (updateState) state.operationLog = log;
      return log;
    },
  });
}

export async function loadRecycleSettings(options = {}) {
  await loadEndpoint(async () => {
    const res = await API.get('/api/recycle/settings', fetchOpts(options));
    if (res?.ok) {
      state.recycleStrategy = res.target || 'system';
      state.recycleSystemSupported = Boolean(res.system_supported);
    }
  }, { shouldRender: options.render !== false, render: renderRecycleStrategy });
}

export async function setRecycleStrategy(strategy) {
  if (strategy !== 'system' && strategy !== 'app') return;
  const previous = state.recycleStrategy;
  state.recycleStrategy = strategy;
  renderRecycleStrategy();
  try {
    await API.putJson('/api/recycle/settings', { target: strategy });
    toast(strategy === 'system' ? '已切换为飞牛系统回收站' : '已切换为画廊应用回收站', 'success');
  } catch (err) {
    if (state.recycleStrategy === strategy) { state.recycleStrategy = previous; renderRecycleStrategy(); }
    toast(t('设置保存失败：{error}', { error: err.message || err }), 'error');
  }
}

export function getSavedRecycleViewMode() {
  const saved = storage.get('gallery_recycle_view_mode', 'grid');
  return saved === 'grid' || saved === 'table' ? saved : 'grid';
}

function localizeRecycleError(err) {
  const msg = err?.message || String(err || '');
  if (msg.includes('item is in fnOS system trash; please restore from system trash on desktop')) {
    return t('已移入飞牛系统回收站，请在系统桌面「回收站」中恢复此文件');
  }
  if (msg.includes('item is in fnOS system trash; please empty from system trash on desktop')) {
    return t('文件仍在飞牛系统回收站中，请在系统桌面「回收站」中清空此文件');
  }
  return msg;
}

export function renderRecycleStrategy() {
  const isSystem = (state.recycleStrategy || 'system') === 'system';
  setPressed('#recycleStrategySystemBtn', isSystem);
  setPressed('#recycleStrategyAppBtn', !isSystem);
  setElText('#recycleStrategySubtitle', isSystem
    ? t('当前策略：飞牛系统回收站（移入系统桌面回收站，由飞牛统一管理）')
    : t('当前策略：画廊应用回收站（移入应用私有目录，支持缩略图与就地还原）'));
  const cardTitle = $('#recycleStrategyCardTitle');
  if (cardTitle) {
    setHtmlIfChanged(cardTitle, `<span>${t('当前回收策略：')}</span><strong>${isSystem ? t('飞牛系统回收站') : t('画廊应用回收站')}</strong>`);
  }
  const cardBody = $('#recycleStrategyCardBody');
  if (cardBody) {
    const pro = isSystem
      ? t('与飞牛桌面及手机 App 的系统「回收站」完全打通，支持系统自动清理；受 root 隔离保护，防止外部误改。')
      : t('画廊维护页内完整支持缩略图网格预览；支持在画廊内一键还原并保留画师与标签元数据；支持批量还原。');
    const con = isSystem
      ? t('受权限保护画廊内无法直接预览缩略图；如需恢复文件，请在飞牛系统桌面回收站中操作还原。')
      : t('飞牛系统桌面的回收站中不可见；需在画廊维护页面内手动管理清空；占用画廊应用数据空间。');
    setHtmlIfChanged(cardBody,
      `<div><span class="recycle-strategy-tag-pro">${t('优点：')}</span><span>${pro}</span></div>`
      + `<div><span class="recycle-strategy-tag-con">${t('缺点：')}</span><span>${con}</span></div>`);
  }
}

export async function loadRecycleBin(options = {}) {
  const render = options.render !== false;
  const updateState = options.updateState !== false;
  const opts = fetchOpts(options);
  const append = Boolean(options.append);
  let settingsPromise = null;
  if (!append) {
    settingsPromise = loadRecycleSettings({ signal: opts.signal, render }).catch(err => {
      if (isAbortError(err)) throw err;
    });
    if (!state.recycleViewMode) state.recycleViewMode = getSavedRecycleViewMode();
  }
  const prev = state.recycleBin && typeof state.recycleBin === 'object' ? state.recycleBin : null;
  const offset = append ? Number(prev?.next_offset) : 0;
  if (append && (!Number.isFinite(offset) || offset < 0)) return prev;
  const seq = nextRequestSeq('recycleLoadSeq');
  try {
    const [recycleBin] = await Promise.all([
      API.get(`/api/recycle?status=recycled&limit=80&offset=${encodeURIComponent(offset)}`, opts),
      settingsPromise || Promise.resolve(),
    ]);
    if (!isCurrentRequestSeq('recycleLoadSeq', seq)) return state.recycleBin;
    if (updateState) {
      const entries = append ? [...recycleEntries(prev), ...recycleEntries(recycleBin)] : recycleEntries(recycleBin);
      state.recycleBin = { ...recycleBin, entries };
      const validIds = new Set(entries.map(e => Number(e.id)));
      state.recycleSelectedIds = new Set([...state.recycleSelectedIds].filter(id => validIds.has(Number(id))));
    }
    if (render && isCurrentRequestSeq('recycleLoadSeq', seq)) renderRecycleBin();
    return recycleBin;
  } catch (err) {
    if (isAbortError(err)) throw err;
    if (!isCurrentRequestSeq('recycleLoadSeq', seq)) return state.recycleBin;
    const recycleBin = { entries: [], error: err.message || String(err) };
    if (updateState) state.recycleBin = recycleBin;
    if (render) renderRecycleBin();
    return recycleBin;
  }
}

export function setRecycleViewMode(mode) {
  if (mode !== 'grid' && mode !== 'table') return;
  state.recycleViewMode = mode;
  storage.set('gallery_recycle_view_mode', mode);
  renderRecycleBin();
}

const recycleSearchText = () => String($('#recycleSearchInput')?.value ?? state.recycleSearchQuery ?? '').trim();

function filteredRecycleEntries(payload = state.recycleBin) {
  const entries = recycleEntries(payload);
  const query = recycleSearchText();
  if (!query) return entries;
  return entries.filter(e => searchableTextMatches(
    query, e?.file_name, e?.original_path, e?.restore_path, e?.recycled_path,
  ));
}

function syncRecycleBatchBar(visibleEntries) {
  const visibleSelected = visibleEntries.filter(e => state.recycleSelectedIds.has(Number(e.id))).length;
  const selectedCount = state.recycleSelectedIds.size;
  const batchBar = $('#recycleBatchBar');
  if (batchBar) {
    batchBar.hidden = selectedCount === 0;
    setElText('#recycleSelectedCount', t('已选 {count} 项', { count: selectedCount }));
    const selectAll = $('#recycleSelectAll');
    if (selectAll) {
      selectAll.checked = visibleEntries.length > 0 && visibleSelected >= visibleEntries.length;
      selectAll.indeterminate = visibleSelected > 0 && visibleSelected < visibleEntries.length;
    }
  }
  return visibleSelected;
}

function syncRecycleSelectionUi() {
  const entries = filteredRecycleEntries();
  const visibleSelected = syncRecycleBatchBar(entries);
  const list = $('#recycleBinList');
  if (!list) return;
  list.querySelectorAll('[data-recycle-id]').forEach(row => {
    row.classList.toggle('selected', state.recycleSelectedIds.has(Number(row.dataset.recycleId)));
  });
  list.querySelectorAll('[data-recycle-check]').forEach(box => {
    box.checked = state.recycleSelectedIds.has(Number(box.dataset.recycleCheck));
  });
  const tableSelectAll = list.querySelector('[data-recycle-table-select-all]');
  if (tableSelectAll) tableSelectAll.checked = entries.length > 0 && visibleSelected >= entries.length;
}

export function toggleRecycleSelection(id, options = {}) {
  const numId = Number(id);
  if (!Number.isFinite(numId)) return;
  const entries = filteredRecycleEntries();
  if (options.shift && state.lastRecycleSelectedId != null) {
    const prevIdx = entries.findIndex(e => Number(e.id) === state.lastRecycleSelectedId);
    const currIdx = entries.findIndex(e => Number(e.id) === numId);
    if (prevIdx !== -1 && currIdx !== -1) {
      const [start, end] = prevIdx < currIdx ? [prevIdx, currIdx] : [currIdx, prevIdx];
      for (let i = start; i <= end; i += 1) state.recycleSelectedIds.add(Number(entries[i].id));
      state.lastRecycleSelectedId = numId;
      syncRecycleSelectionUi();
      return;
    }
  }
  if (state.recycleSelectedIds.has(numId)) state.recycleSelectedIds.delete(numId);
  else state.recycleSelectedIds.add(numId);
  state.lastRecycleSelectedId = numId;
  syncRecycleSelectionUi();
}

export function selectAllRecycleEntries(checked) {
  const entries = filteredRecycleEntries();
  if (checked) entries.forEach(e => state.recycleSelectedIds.add(Number(e.id)));
  else if (recycleSearchText()) entries.forEach(e => state.recycleSelectedIds.delete(Number(e.id)));
  else state.recycleSelectedIds.clear();
  syncRecycleSelectionUi();
}

export function clearRecycleSelection() {
  state.recycleSelectedIds.clear();
  syncRecycleSelectionUi();
}

async function resolveRecycleTargets(selectedIds) {
  const wanted = new Set(selectedIds.map(Number));
  const found = new Map();
  const collect = list => {
    for (const entry of list) {
      const id = Number(entry.id);
      if (wanted.has(id)) found.set(id, entry);
    }
  };
  collect(recycleEntries());
  if (found.size >= wanted.size) return [...found.values()];
  for (let page = 0, offset = 0; page < 200; page += 1) {
    const payload = await API.get(`/api/recycle?status=recycled&limit=100&offset=${encodeURIComponent(offset)}`);
    const entries = recycleEntries(payload);
    collect(entries);
    const next = Number(payload?.next_offset);
    if (found.size >= wanted.size || !entries.length || !Number.isFinite(next) || next <= offset) break;
    offset = next;
  }
  return [...found.values()];
}

const parseNums = arr => (
  Array.isArray(arr) ? arr.map(Number).filter(Number.isFinite) : null
);
const parseFailedIdSet = res => new Set(
  (Array.isArray(res?.failed) ? res.failed : [])
    .map(e => Number(e?.id))
    .filter(Number.isFinite),
);

async function refreshAfterRecycleRestore() {
  try { await refreshCurrentView({ reason: 'recycle_restore' }); } catch {}
  await Promise.all([loadRecycleBin({ render: false }), loadOperationLog({ render: false })]);
  renderRecycleBin();
  renderOperationLog();
}

export async function batchRestoreRecycleEntries() {
  if (recycleBatchBusy()) return;
  const selected = [...state.recycleSelectedIds];
  if (!selected.length) return;
  setActionBusy('recycle-batch-restore', '', true);
  let resolved;
  let targets;
  const restoredIds = [];
  let failed = 0;
  let ran = false;
  try {
    try { resolved = await resolveRecycleTargets(selected); }
    catch (err) { toast(t('回收站读取失败：{error}', { error: err.message || String(err) }), 'error'); return; }
    targets = resolved.filter(
      e => recycleFileExists(e) && !recycleOriginalExists(e) && !recycleSystemTrash(e) && e.status === 'recycled',
    );
    if (!targets.length) {
      toast(t('选中的项目中没有可恢复的文件（可能文件缺失或原路径被占用）'), 'warn');
      return;
    }
    if (!window.confirm(t('确定要将选中的 {count} 项作品恢复至原始路径吗？', { count: targets.length }))) return;
    ran = true;
    renderRecycleBin();
    const targetIds = targets.map(item => Number(item.id)).filter(Number.isFinite);
    for (let offset = 0; offset < targetIds.length; offset += RECYCLE_BATCH_LIMIT) {
      const chunkIds = targetIds.slice(offset, offset + RECYCLE_BATCH_LIMIT);
      try {
        const res = await API.postJson('/api/recycle/restore-batch', { entry_ids: chunkIds }, { timeoutMs: 120000 });
        const failedSet = parseFailedIdSet(res);
        const batchOk = parseNums(res?.restored_ids)
          ?? chunkIds.filter(id => !failedSet.has(id));
        restoredIds.push(...batchOk);
        failed += Number.isFinite(Number(res?.failed_count))
          ? Number(res.failed_count) : (chunkIds.length - batchOk.length);
      } catch { failed += chunkIds.length; }
    }
  } finally {
    setActionBusy('recycle-batch-restore', '', false);
  }
  if (!ran) return;
  for (const id of restoredIds) state.recycleSelectedIds.delete(id);
  syncRecycleSelectionUi();
  toast(failed > 0
    ? t('恢复完成：成功 {restored} 项，失败 {failed} 项', { restored: restoredIds.length, failed })
    : t('已成功恢复 {count} 项作品', { count: restoredIds.length }), failed ? 'warn' : 'success');
  if (selected.length - targets.length > 0) {
    toast(t('选中的项目中没有可恢复的文件（可能文件缺失或原路径被占用）'), 'warn');
  }
  await refreshAfterRecycleRestore();
}

export async function batchPurgeRecycleEntries() {
  if (recycleBatchBusy()) return;
  const selected = [...state.recycleSelectedIds];
  if (!selected.length) return;
  if (!window.confirm(t(
    '确定要处理选中的 {count} 项记录吗？普通回收站文件将被彻底删除且无法恢复；飞牛系统回收站中的文件将仅从画廊列表移除。',
    { count: selected.length },
  ))) return;
  setActionBusy('recycle-batch-purge', '', true);
  let purged = 0;
  let dropped = 0;
  let failed = 0;
  const succeededIds = [];
  let ran = false;
  try {
    let resolved;
    try { resolved = await resolveRecycleTargets(selected); }
    catch (err) { toast(t('回收站读取失败：{error}', { error: err.message || String(err) }), 'error'); return; }
    ran = true;
    renderRecycleBin();
    const byId = new Map(resolved.map(e => [Number(e.id), e]));
    for (let offset = 0; offset < selected.length; offset += RECYCLE_BATCH_LIMIT) {
      const entryIds = [];
      const recordOnlyIds = [];
      for (const rawId of selected.slice(offset, offset + RECYCLE_BATCH_LIMIT)) {
        const id = Number(rawId);
        if (!Number.isFinite(id)) continue;
        (recycleSystemTrash(byId.get(id)) ? recordOnlyIds : entryIds).push(id);
      }
      if (!entryIds.length && !recordOnlyIds.length) continue;
      try {
        const res = await API.postJson(
          '/api/recycle/purge-batch', { entry_ids: entryIds, record_only_ids: recordOnlyIds }, { timeoutMs: 120000 },
        );
        const failedSet = parseFailedIdSet(res);
        const chunkFailed = Number.isFinite(Number(res?.failed_count)) ? Number(res.failed_count) : failedSet.size;
        const canInfer = chunkFailed === 0 || failedSet.size > 0;
        const batchPurged = parseNums(res?.purged_ids)
          ?? (canInfer ? entryIds.filter(id => !failedSet.has(id)) : []);
        const batchDropped = parseNums(res?.dropped_ids)
          ?? (canInfer ? recordOnlyIds.filter(id => !failedSet.has(id)) : []);
        succeededIds.push(...batchPurged, ...batchDropped);
        purged += Number.isFinite(Number(res?.purged_count)) ? Number(res.purged_count) : batchPurged.length;
        dropped += Number.isFinite(Number(res?.dropped_count)) ? Number(res.dropped_count) : batchDropped.length;
        failed += chunkFailed;
      } catch { failed += entryIds.length + recordOnlyIds.length; }
    }
  } finally {
    setActionBusy('recycle-batch-purge', '', false);
  }
  if (!ran) return;
  for (const id of succeededIds) state.recycleSelectedIds.delete(id);
  syncRecycleSelectionUi();
  const parts = [
    purged ? t('彻底删除 {count} 项', { count: purged }) : '',
    dropped ? t('移除记录 {count} 项', { count: dropped }) : '',
    failed ? t('失败 {count} 项', { count: failed }) : '',
  ].filter(Boolean);
  toast(parts.join('，'), failed ? 'warn' : 'success');
  await loadRecycleBin();
}

function recycleActionButtonsHtml(info, batchBusy) {
  const { id, entry, canRestore, restoring, purging, restoreTitle } = info;
  const restoreBtn = htmlBtn('btn-ops', restoring ? t('恢复中') : t('恢复'),
    `data-recycle-restore="${id}"${canRestore ? '' : ' disabled'} title="${escHtml(restoreTitle)}"${restoring ? ' aria-busy="true"' : ''}`);
  const dis = batchBusy || purging ? ' disabled aria-busy="true"' : '';
  const purgeBtn = recycleSystemTrash(entry)
    ? htmlBtn('btn-ghost btn-danger', purging ? t('移除中') : t('移除记录'),
      `data-recycle-record-only="${id}"${dis} title="${escHtml(t('文件在飞牛系统回收站中，此操作仅移除画廊记录，不会删除文件'))}"`)
    : htmlBtn('btn-ghost btn-danger', purging ? t('删除中') : t('彻底删除'),
      `data-recycle-purge="${id}"${dis} title="${escHtml(t('从回收站彻底删除'))}"`);
  return `${restoreBtn}${purgeBtn}`;
}

function describeRecycleEntry(entry, batchBusy) {
  const id = Number(entry.id);
  const originalPath = String(entry.original_path || entry.restore_path || '');
  const fileExists = recycleFileExists(entry);
  const originalExists = recycleOriginalExists(entry);
  const systemTrash = recycleSystemTrash(entry);
  const status = String(entry.status || 'recycled');
  const displayStatus = !fileExists ? 'missing' : (originalExists ? 'error' : status);
  const statusClass = ['recycled', 'restored', 'missing', 'error'].includes(displayStatus) ? displayStatus : 'unknown';
  const displayStatusLabel = !fileExists ? t('文件缺失')
    : (originalExists ? t('路径占用') : t(RECYCLE_STATUS_LABELS[status] || status || '可恢复'));
  const restoring = isActionBusy('recycle-restore', String(id));
  const purging = isActionBusy('recycle-purge', String(id));
  const canRestore = Number.isFinite(id) && status === 'recycled' && fileExists
    && !originalExists && !systemTrash && !batchBusy && !restoring && !purging;
  const fileState = !fileExists ? t('文件已缺失')
    : originalExists ? t('原路径已被占用（不可恢复，避免覆盖现有文件）')
    : systemTrash ? t('文件在飞牛系统回收站中，请在系统桌面回收站恢复') : t('可以恢复');
  const restoreTitle = systemTrash ? t('文件在飞牛系统回收站中，请在系统桌面回收站恢复')
    : originalExists ? t('原路径已被同名文件占用，禁止恢复以防误覆盖现有文件')
    : (!fileExists ? t('回收站文件已缺失') : t('恢复到原始路径'));
  const ext = (originalPath.split('.').pop() || '').toLowerCase();
  const isImage = entry.media_type === 'image' || (!entry.media_type && /^(jpe?g|png|webp|gif|bmp|avif|tiff?)$/i.test(ext));
  const isArchive = entry.media_type === 'archive' || (!entry.media_type && /^(zip|rar|7z|tar|gz|bz2|xz)$/i.test(ext));
  const isVideo = entry.media_type === 'video' || (!entry.media_type && /^(mp4|mkv|webm|mov|avi|flv|wmv)$/i.test(ext));
  const iconName = isImage ? 'image' : (isVideo ? 'play' : 'file');
  const previewUrl = fileExists && !systemTrash && (isImage || isArchive || isVideo)
    ? `/api/recycle/${id}/preview?max=240&t=${Math.floor(entry.created_at || 0)}` : '';
  return {
    id, entry, originalPath, recycledPath: String(entry.recycled_path || ''),
    fileName: String(entry.file_name || originalPath.split('/').pop() || '-'),
    statusClass, displayStatusLabel, restoring, purging, canRestore, fileState, restoreTitle,
    isSelected: state.recycleSelectedIds.has(id), iconName, previewUrl,
  };
}

const recycleCheckHtml = (id, checked) => (
  `<input type="checkbox" class="recycle-check" data-recycle-check="${id}"`
  + `${checked ? ' checked' : ''} aria-label="${t('选择此项')}">`
);

function recyclePreviewHtml(url, iconName, imgCls, fbTag, fbCls, fbDisp, plainFallback) {
  const icon = buttonIcon(iconName);
  if (!url) return plainFallback ? icon : `<${fbTag} class="${fbCls}">${icon}</${fbTag}>`;
  return `<img class="${imgCls}" src="${escHtml(url)}" alt="" loading="lazy" decoding="async"`
    + ` onerror="this.style.display='none';this.nextElementSibling.style.display='${fbDisp}'">`
    + `<${fbTag} class="${fbCls}" style="display:none">${icon}</${fbTag}>`;
}

const tdCell = (cls, inner) => `<td class="recycle-td-${cls}">${inner}</td>`;

function renderRecycleTableRow(info, batchBusy) {
  const {
    id, entry, originalPath, fileName, statusClass,
    displayStatusLabel, canRestore, isSelected, iconName, previewUrl,
  } = info;
  const iconHtml = recyclePreviewHtml(
    previewUrl, iconName, 'recycle-table-thumb',
    'span', 'recycle-table-icon-fallback', 'inline-flex', true,
  );
  const pathEsc = escHtml(originalPath);
  const rowCls = `recycle-table-row${canRestore ? '' : ' blocked'}${isSelected ? ' selected' : ''}`;
  return `<tr class="${rowCls}" data-recycle-id="${id}">`
    + tdCell('check', recycleCheckHtml(id, isSelected))
    + tdCell('name',
      `<div class="recycle-table-name">`
      + `<span class="recycle-table-icon" aria-hidden="true">${iconHtml}</span>`
      + `<code class="recycle-table-filename" data-i18n-skip title="${pathEsc}">`
      + `${escHtml(fileName)}</code></div>`,
    )
    + tdCell('path',
      `<code class="recycle-bin-location" data-i18n-skip title="${pathEsc}">${pathEsc}</code>`,
    )
    + tdCell('size', entry.file_size ? escHtml(formatBytes(entry.file_size)) : '-')
    + tdCell('date', entry.created_at ? escHtml(formatHealthTime(entry.created_at)) : '-')
    + tdCell('status',
      `<span class="recycle-bin-status ${statusClass}">${escHtml(displayStatusLabel)}</span>`,
    )
    + tdCell('actions',
      `<div class="recycle-bin-actions"><div class="recycle-bin-btn-group">`
      + `${recycleActionButtonsHtml(info, batchBusy)}</div></div>`,
    )
    + `</tr>`;
}

function renderRecycleGridCard(info, batchBusy) {
  const {
    id, entry, originalPath, recycledPath, fileName, statusClass,
    displayStatusLabel, canRestore, fileState, isSelected, iconName, previewUrl,
  } = info;
  const thumbHtml = recyclePreviewHtml(
    previewUrl, iconName, 'recycle-thumb',
    'div', 'recycle-thumb-placeholder', 'flex', false,
  );
  const rowCls = `recycle-bin-row recycle-card${canRestore ? '' : ' blocked'}`
    + `${isSelected ? ' selected' : ''}`;
  const locHtml = recycledPath
    ? `<code class="recycle-bin-location" title="${escHtml(recycledPath)}">`
      + `${escHtml(recycledPath)}</code>`
    : '';
  return `<div class="${rowCls}" data-recycle-id="${id}">`
    + `<div class="recycle-check-wrap">${recycleCheckHtml(id, isSelected)}</div>`
    + `<div class="recycle-card-thumb-wrap">${thumbHtml}</div>`
    + `<div class="recycle-card-info"><div class="recycle-bin-row-head">`
    + `<code data-i18n-skip title="${escHtml(originalPath)}">${escHtml(fileName)}</code>`
    + `<span class="recycle-bin-status ${statusClass}">${escHtml(displayStatusLabel)}</span></div>`
    + `<div class="recycle-bin-meta">`
    + `<span>${entry.file_size ? escHtml(formatBytes(entry.file_size)) : escHtml(fileState)}</span>`
    + (entry.created_at ? `<span>${escHtml(formatHealthTime(entry.created_at))}</span>` : '')
    + `</div>${locHtml}`
    + `<div class="recycle-bin-actions"><span title="${escHtml(fileState)}">${escHtml(fileState)}</span>`
    + `<div class="recycle-bin-btn-group">${recycleActionButtonsHtml(info, batchBusy)}</div>`
    + `</div></div></div>`;
}

export function renderRecycleBin() {
  const summary = $('#recycleBinSummary');
  const list = $('#recycleBinList');
  const more = $('#recycleBinMore');
  if (!summary || !list || !more) return;

  renderRecycleStrategy();
  const mode = state.recycleViewMode || getSavedRecycleViewMode();
  state.recycleViewMode = mode;
  setPressed('#recycleViewGridBtn', mode === 'grid');
  setPressed('#recycleViewTableBtn', mode === 'table');

  const recycleBin = state.recycleBin;
  if (!recycleBin || recycleBin.error) {
    summary.textContent = recycleBin ? t('回收站读取失败') : t('回收站读取中');
    setHtmlIfChanged(list, recycleBin
      ? `<div class="operation-error">${escHtml(recycleBin.error)}</div>` : htmlEmpty(t('回收站读取中')));
    more.replaceChildren();
    invalidateRenderedHtml(more);
    setElHidden('#recycleBatchBar', true);
    return;
  }

  const entries = recycleEntries(recycleBin);
  const query = recycleSearchText();
  const visibleEntries = filteredRecycleEntries(recycleBin);
  setElHidden('#recycleSearchWrap', entries.length === 0 && !query);
  const batchBusy = recycleBatchBusy();
  const total = Number(recycleBin.total ?? entries.length);
  const unavailable = entries.filter(e => !recycleFileExists(e)).length;
  const occupied = entries.filter(recycleOriginalExists).length;
  summary.textContent = joinUiMeta([
    query
      ? t('筛选到 {visible} / 已显示 {entries}（共 {total} 项）', { visible: visibleEntries.length, entries: entries.length, total })
      : t('已显示 {entries}/{total} 项', { entries: entries.length, total }),
    unavailable ? t('{unavailable} 个文件已缺失', { unavailable }) : '',
    occupied ? t('{occupied} 个原路径已占用', { occupied }) : '',
  ]);

  const visibleSelected = syncRecycleBatchBar(visibleEntries);
  if (!entries.length || !visibleEntries.length) {
    setHtmlIfChanged(list, htmlEmpty(entries.length ? t('未找到匹配的已删除文件') : t('回收站中暂无可恢复的文件'), 'move-empty small empty-state'));
    list.classList.remove('recycle-mode-grid', 'recycle-mode-table');
  } else if (mode === 'table') {
    list.classList.remove('recycle-mode-grid');
    list.classList.add('recycle-mode-table');
    const allChecked = visibleEntries.length > 0 && visibleSelected >= visibleEntries.length;
    const rowsHtml = visibleEntries
      .map(e => renderRecycleTableRow(describeRecycleEntry(e, batchBusy), batchBusy))
      .join('');
    const cols = [
      ['name', t('名称')], ['path', t('原路径')], ['size', t('大小')],
      ['date', t('删除时间')], ['status', t('状态')], ['actions', t('操作')],
    ].map(([c, label]) => `<th class="recycle-th-${c}">${label}</th>`).join('');
    setHtmlIfChanged(
      list,
      `<div class="recycle-table-wrap"><table class="recycle-table"><thead><tr>`
      + `<th class="recycle-th-check"><input type="checkbox" data-recycle-table-select-all`
      + `${allChecked ? ' checked' : ''} aria-label="${t('全选')}"></th>`
      + `${cols}</tr></thead><tbody>${rowsHtml}</tbody></table></div>`,
    );
  } else {
    list.classList.remove('recycle-mode-table');
    list.classList.add('recycle-mode-grid');
    const cardsHtml = visibleEntries
      .map(e => renderRecycleGridCard(describeRecycleEntry(e, batchBusy), batchBusy))
      .join('');
    setHtmlIfChanged(list, `<div class="recycle-grid">${cardsHtml}</div>`);
  }

  const clearBtn = $('#recycleClearBtn');
  if (clearBtn) clearBtn.disabled = isActionBusy('recycle-clear') || Math.max(entries.length, total || 0) === 0;
  const hasNext = entries.length > 0 && typeof recycleBin.next_offset === 'number';
  setHtmlIfChanged(more, hasNext ? htmlBtn('btn-ghost', t('加载更多'), 'data-recycle-load-more') : '');
}

export async function restoreRecycleEntry(entryId) {
  const id = Number(entryId);
  const entry = recycleEntries().find(item => Number(item.id) === id);
  if (!entry || !Number.isFinite(id)) return;
  const originalPath = String(entry.original_path || entry.restore_path || '');
  await runBusyAction('recycle-restore', async () => {
    await API.post(`/api/recycle/${id}/restore`);
    state.recycleSelectedIds.delete(id);
    syncRecycleSelectionUi();
    await refreshAfterRecycleRestore();
    toast(t('文件已恢复到原始路径'), 'success');
  }, {
    id: String(id),
    confirm: t('确定要将文件恢复至原始路径吗？ {originalPath}', { originalPath }),
    silentAbort: false,
    renderBefore: renderRecycleBin,
    onError: async err => {
      if (err.status === 409 || err.status === 404) await loadRecycleBin();
      toast(t('恢复失败：{error}', { error: localizeRecycleError(err) }), 'error');
    },
    onFinally: renderRecycleBin,
  });
}

export async function purgeRecycleEntry(entryId, options = {}) {
  const id = Number(entryId);
  const entry = recycleEntries().find(item => Number(item.id) === id);
  if (!Number.isFinite(id)) return;
  const recordOnly = options.recordOnly === true || recycleSystemTrash(entry);
  const fileName = entry?.file_name || (entry?.original_path ? entry.original_path.split('/').pop() : '该文件');
  const confirmMsg = recordOnly
    ? t('确定要从画廊列表移除该记录吗？ {fileName} 文件仍会保留在飞牛系统回收站中。', { fileName })
    : t('确定要彻底删除该文件吗？ {fileName} 删除后将无法恢复。', { fileName });
  await runBusyAction('recycle-purge', async () => {
    const res = await API.del(`/api/recycle/${id}${recordOnly ? '?record_only=1' : ''}`);
    state.recycleSelectedIds.delete(id);
    syncRecycleSelectionUi();
    toast(recordOnly ? t('已移除记录') : (res?.file_removed === true ? t('已彻底删除') : t('已移除记录，回收站中已无该文件')), 'success');
    await loadRecycleBin();
  }, {
    id: String(id),
    confirm: confirmMsg,
    silentAbort: false,
    renderBefore: renderRecycleBin,
    errorToast: err => t('删除失败：{error}', { error: localizeRecycleError(err) }),
    onFinally: renderRecycleBin,
  });
}

export async function clearRecycleBin() {
  const recycleBin = state.recycleBin;
  const entries = recycleEntries(recycleBin);
  const total = Math.max(entries.length, Number(recycleBin?.total ?? entries.length) || 0);
  if (!total) { toast(t('回收站为空'), 'info'); return; }
  const systemCount = entries.filter(recycleSystemTrash).length;
  const confirmMsg = total > entries.length
    ? (systemCount
        ? t('确定要清空回收站吗？ 共 {total} 项记录（当前已加载 {loaded} 项，其中至少 {system} 项在飞牛系统回收站中）：普通文件将被彻底删除且无法恢复；飞牛系统回收站中的文件需在系统桌面回收站中清空。', { total, loaded: entries.length, system: systemCount })
        : t('确定要清空回收站吗？ 共 {total} 项记录（当前已加载 {loaded} 项）：未加载页的普通文件也会被一并彻底删除且无法恢复；飞牛系统回收站中的文件需在系统桌面回收站中清空。', { total, loaded: entries.length }))
    : (systemCount
        ? t('确定要清空回收站吗？ 共 {entries} 项记录：普通文件将被彻底删除且无法恢复；{system} 项在飞牛系统回收站中，需在系统桌面回收站中清空。', { entries: total, system: systemCount })
        : t('确定要清空回收站吗？ 共 {entries} 项记录，所有文件将被彻底删除且无法恢复。', { entries: total }));
  const clearBtn = $('#recycleClearBtn');
  await runBusyAction('recycle-clear', async () => {
    if (clearBtn) clearBtn.disabled = true;
    const res = await API.post('/api/recycle/clear', undefined, { timeoutMs: 300000 });
    const kept = Number(res?.system_kept ?? 0);
    const failed = Number(res?.failed ?? 0);
    const parts = [
      t('已清空 {count} 项', { count: Number(res?.cleared_count ?? 0) }),
      kept ? t('{count} 项在飞牛系统回收站中，请到系统桌面回收站清空', { count: kept }) : '',
      failed ? t('{count} 项清理失败，记录已保留', { count: failed }) : '',
    ].filter(Boolean);
    toast(parts.join('，'), kept || failed ? 'warn' : 'success');
    await loadRecycleBin();
  }, {
    confirm: confirmMsg,
    silentAbort: false,
    errorToast: err => t('清空失败：{error}', { error: localizeRecycleError(err) }),
    onFinally: () => {
      if (!clearBtn) return;
      const rem = recycleEntries(state.recycleBin);
      clearBtn.disabled = Math.max(rem.length, Number(state.recycleBin?.total ?? rem.length) || 0) === 0;
    },
  });
}

function operationLogKindLabel(op) {
  if (op.reason === 'tagged_file') return '已加角色文件归位';
  if (op.kind === 'folder_rename_undo' || op.reason === 'folder_rename_undo' || op.reason === 'undo') return '撤销文件夹整理';
  return op.kind === 'folder_rename' ? '文件夹整理' : (op.kind === 'move' ? '路径变更' : '操作');
}

function renderEmptyFolderCleanup(records) {
  const cleanup = (records || []).filter(r => r?.path);
  if (!cleanup.length) return '';
  return `<div class="empty-folder-cleanup">${cleanup.map(r => {
    const label = r.status === 'deleted' ? '已删除空文件夹'
      : (r.reason ? t('未删除空文件夹：{reason}', { reason: EMPTY_FOLDER_REASONS[r.reason] || r.reason }) : t('未删除空文件夹'));
    return `<div class="empty-folder-cleanup-row ${escHtml(r.status || 'skipped')}">`
      + `<span>${escHtml(label)}</span><code title="${escHtml(r.path)}">${escHtml(r.path)}</code></div>`;
  }).join('')}</div>`;
}

const opPathHtml = (label, raw, disp) => (
  `<div class="operation-path"><span>${label}</span>`
  + `<code data-i18n-skip title="${escHtml(raw || disp)}">${escHtml(disp || '-')}</code></div>`
);

function renderOperationEntries(operations, emptyText) {
  if (!operations.length) return htmlEmpty(emptyText);
  return operations.map(op => {
    const source = op.display_source || op.source || '';
    const target = op.display_target || op.target || '';
    const isFailed = ['failed', 'error'].includes(String(op.status || '').toLowerCase());
    const isUndo = op.kind === 'folder_rename_undo'
      || op.reason === 'folder_rename_undo'
      || op.reason === 'undo';
    const kindClass = isFailed ? 'failed'
      : (isUndo ? 'undo'
        : (op.kind === 'folder_rename' ? 'rename' : (op.kind === 'move' ? 'move' : 'other')));
    return `<div class="operation-entry ${kindClass}"><div class="operation-entry-head">`
      + `<b>${escHtml(operationLogKindLabel(op))}</b>`
      + `<span class="${isFailed ? 'is-failed' : ''}">`
      + `${escHtml(OP_STATUS_LABELS[op.status] || op.status || '已记录')}</span>`
      + `<em>${escHtml(formatHealthTime(op.at))}</em></div><div class="operation-entry-meta">`
      + `<span${op.artist_name ? ' data-i18n-skip' : ''}>`
      + `${escHtml(op.artist_name || '未知画师')}</span>`
      + `<span>${t('{operation} 项', { operation: op.updated_items || 0 })}</span>`
      + `<span>${escHtml(OP_REASON_LABELS[op.reason] || op.reason || '')}</span></div>`
      + (op.message ? `<div class="operation-entry-message">${escHtml(op.message)}</div>` : '')
      + opPathHtml('原', op.source, source)
      + opPathHtml('新', op.target, target)
      + `${renderEmptyFolderCleanup(op.empty_folders || [])}</div>`;
  }).join('');
}

export function setOperationHistoryFilter(filter = 'all') {
  const grid = $('#operationLogGrid');
  if (grid) grid.dataset.filter = filter;
  document.querySelectorAll('#operationHistoryPanel [data-operation-filter]').forEach(btn => {
    setPressed(btn, btn.dataset.operationFilter === filter, 'aria-selected');
  });
}

export const OPERATION_HISTORY_FOLD_THRESHOLD = 5;

const operationHistoryFold = createFoldableList({
  stateKey: 'operationHistoryExpanded',
  threshold: OPERATION_HISTORY_FOLD_THRESHOLD,
  wrapSel: '#operationSuccessFoldWrap',
  btnSel: '#operationSuccessFoldBtn',
  render: renderOperationLog,
});
const operationErrorsFold = createFoldableList({
  stateKey: 'operationErrorsExpanded',
  threshold: OPERATION_HISTORY_FOLD_THRESHOLD,
  wrapSel: '#operationErrorsFoldWrap',
  btnSel: '#operationErrorsFoldBtn',
  render: renderOperationLog,
});

export const toggleOperationHistoryFold = () => operationHistoryFold.toggle();
export const toggleOperationErrorsFold = () => operationErrorsFold.toggle();

export function renderOperationLog() {
  const summary = $('#operationLogSummary');
  const runtimeSummary = $('#operationRuntimeLogSummary');
  const successList = $('#operationSuccessList');
  const failureList = $('#operationFailureList');
  const errorList = $('#operationErrorList');
  if (!summary || !runtimeSummary || !successList || !failureList || !errorList) return;

  const log = state.operationLog;
  if (!log || log.error) {
    summary.textContent = log ? t('读取历史失败') : t('历史读取中');
    runtimeSummary.textContent = log ? t('读取日志失败') : t('日志读取中');
    setHtmlIfChanged(successList, log ? `<div class="operation-error">${escHtml(log.error)}</div>` : htmlEmpty(t('成功记录读取中')));
    setHtmlIfChanged(failureList, htmlEmpty(log ? t('暂无失败记录') : t('失败记录读取中')));
    setHtmlIfChanged(errorList, htmlEmpty(log ? t('暂无运行错误') : t('运行日志读取中')));
    operationErrorsFold.hide();
    return;
  }
  const history = log.history || [];
  const errors = log.errors || [];
  const isFail = op => ['failed', 'error'].includes(String(op.status || '').toLowerCase());
  const failed = history.filter(isFail);
  const succeeded = history.filter(op => !isFail(op));
  summary.textContent = joinUiMeta([
    t('成功 {successfulHistory} 条', { successfulHistory: succeeded.length }),
    t('失败 {failedHistory} 条', { failedHistory: failed.length }),
  ]);
  runtimeSummary.textContent = t('{errors} 条最近运行错误', { errors: errors.length });
  const { visible: visibleSuccess } = operationHistoryFold.apply(succeeded, {
    collapseText: () => t('收起'),
    expandText: hiddenCount => t('展开剩余 {hiddenCount} 条记录', { hiddenCount }),
  });
  const { visible: visibleErrors } = operationErrorsFold.apply(errors, {
    collapseText: () => t('收起'),
    expandText: hiddenCount => t('展开剩余 {hiddenCount} 条错误', { hiddenCount }),
  });
  setHtmlIfChanged(successList, renderOperationEntries(visibleSuccess, t('暂无成功记录')));
  setHtmlIfChanged(failureList, renderOperationEntries(failed, t('暂无失败记录')));
  setHtmlIfChanged(errorList, visibleErrors.length
    ? visibleErrors.map(r => `<div class="operation-error"><b>${escHtml(r.source || 'log')}</b><code>${escHtml(r.line || '')}</code></div>`).join('')
    : htmlEmpty(t('最近没有运行错误')));
  setElText('#operationFilterAll', t('全部（{total}）', { total: history.length }));
  setElText('#operationFilterFailed', t('仅失败（{failed}）', { failed: failed.length }));
  setElText('#operationFilterSuccess', t('仅成功（{success}）', { success: succeeded.length }));
}
