// Maintenance paths (paths): move-candidate cards, cross-artist groups,
// history, and the auto-resolve action.

import { API } from '../../api.js';
import { state } from '../../store.js';
import { $, escHtml, setHtmlIfChanged } from '../../utils.js';
import { toast, logUiAction } from '../../logging.js';
import { t } from '../../i18n.js';
import { refreshActiveMaintenanceView, syncMaintenanceTabBadges } from './index.js';
import { loadArtists } from '../../router.js';
import {
  bindOnceDelegated, createFoldableList, runBusyAction,
  errMsg, fetchOpts, htmlEmpty, htmlBtn,
} from './shared.js';

const MOVE_HISTORY_PAGE_SIZE = 80;
const MOJIBAKE_RE =
  /[ÃÂÐÑÕÖØÙÚÛÜÝÞßàáâãäåæçèéêëìíîïðñòóôõö÷øùúûüýþÿ]{2,}|[锟斤拷烫屯]{2,}|\uFFFD/;
export const MOVE_GROUPS_FOLD_THRESHOLD = 5;

const MOVE_REASON_LABELS = {
  inode_untrusted: '同一文件待确认',
  hash_duplicate_active: '重复文件',
  hash_multiple_missing: '多个旧路径',
  manual_needed: '手动确认',
  inode: '同一文件',
  hash_unique: '只找到一个旧文件',
  category_rename: '目录改名',
  target_occupied: '目标已存在',
  missing_hash_not_ready: '等待哈希结果',
  candidate_stale: '文件状态已变化，请刷新后核对',
  no_match: '未能确认，请查看详情',
};

const ACTION_TOASTS = {
  moved: '此项已处理，列表已更新',
  new: '已保留为独立文件',
  existing: '此路径已在库中，列表已更新',
  ignored: '已忽略此匹配',
};

const BLOCKED_MESSAGES = {
  cross_artist_manual_needed: '跨画师路径变化暂不能直接确认',
  duplicate_target_candidates: '多个旧记录指向同一个新文件，请手动选择',
};

const CONFIRM_MESSAGES = {
  new: '将此路径单独入库，不继承旧记录的角色。不会复制或删除原文件。',
  ignore: '忽略这组新旧路径的匹配，不会把新路径作为独立文件入库。',
};

const moveGroupsFold = createFoldableList({
  stateKey: 'moveCandidateGroupsExpanded',
  threshold: MOVE_GROUPS_FOLD_THRESHOLD,
  wrapSel: '#moveCandidateGroupsFoldWrap',
  btnSel: '#moveCandidateGroupsFoldBtn',
  render: renderMoveCandidateGroups,
});

const hasPathEncodingAnomaly = text => MOJIBAKE_RE.test(String(text || ''));
const shortHash = v => (!v ? '-' : v.length > 12 ? v.slice(0, 12) : v);
const codeEl = (raw, disp) => (
  `<code title="${escHtml(raw || disp)}">${escHtml(disp)}</code>`
);

function artistPathsHtml(row) {
  const oldDisp = row.display_item_artist_path || row.item_artist_path || '';
  const newDisp = row.display_candidate_artist_path || row.candidate_artist_path || '';
  return `<div class="move-artist-paths">`
    + `<div><span>旧画师</span>${codeEl(row.item_artist_path, oldDisp || '-')}</div>`
    + `<div><span>新画师</span>${codeEl(row.candidate_artist_path, newDisp || '-')}</div>`
    + `</div>`;
}

export function moveReasonLabel(reason) {
  return MOVE_REASON_LABELS[reason] || reason || '待确认';
}

export function renderMovePathSummary() {
  syncMaintenanceTabBadges();
  const pending = state.movePendingTotal ?? state.moveCandidates.length;
  $('#movePendingCount').textContent = pending;
  $('#movePendingCount')?.closest('.metric-card')
    ?.classList.toggle('metric-alert', Number(pending) > 0);
  $('#moveWaitingHashCount').textContent = Number(state.moveWaitingHashCount || 0)
    + Number(state.hashStatus?.scan_candidates?.remaining || 0);
  $('#movePreviewCount').textContent = Number(
    state.moveHistoryTotal ?? state.moveHistory.length,
  );
}

export const toggleMoveCandidateGroupsFold = () => moveGroupsFold.toggle();

export function renderMoveCandidateGroups() {
  const list = $('#moveCandidateGroupList');
  if (!list) return;
  const groups = (state.moveCandidateGroups || []).filter(g => (
    g.can_apply && Number(g.applicable_candidate_count ?? g.candidate_count ?? 0) > 0
  ));
  if (!groups.length) {
    list.replaceChildren();
    moveGroupsFold.hide();
    return;
  }
  const { visible } = moveGroupsFold.apply(groups, {
    expandText: n => t('展开剩余 {hiddenCount} 组画师路径', { hiddenCount: n }),
    collapseText: t('收起'),
  });
  list.innerHTML = visible.map(g => {
    const applicable = Number(g.applicable_candidate_count ?? g.candidate_count ?? 0);
    const blocked = Number(g.blocked_candidate_count || 0);
    const samples = (g.sample_candidates || []).slice(0, 4).map(s => {
      const spOld = s.display_old_path || s.old_path || '';
      const spNew = s.display_new_path || s.new_path || '';
      return `<div class="move-group-sample">${codeEl(s.old_path, spOld)}`
        + `<b>&rarr;</b>${codeEl(s.new_path, spNew)}</div>`;
    }).join('');
    const idAttrs = `data-old-artist-id="${g.item_artist_id}"`
      + ` data-new-artist-id="${g.candidate_artist_id}"`;
    const warnHtml = blocked > 0
      ? `<div class="move-warning">${t('{blockedCount} 项目标重复会保留为待处理', {
        blockedCount: blocked,
      })}</div>`
      : '';
    return `<div class="move-group-card" ${idAttrs}>`
      + `<div class="move-group-main"><div class="move-card-top">`
      + `<span class="move-reason">${escHtml(moveReasonLabel(g.reason))}</span>`
      + `<span class="move-id">${t('{applicableCount} 可批量 / {group} 项', {
        applicableCount: applicable,
        group: g.candidate_count,
      })}</span></div>`
      + artistPathsHtml(g)
      + warnHtml
      + `<div class="move-group-samples">${samples}</div></div>`
      + `<div class="move-actions">`
      + htmlBtn(
        'btn-primary',
        t('批量确认 {applicableCount} 项', { applicableCount: applicable }),
        `data-move-group-action="merge" ${idAttrs}`,
      )
      + `</div></div>`;
  }).join('');
  bindMoveGroupActions();
}

export function renderMoveCandidates() {
  const list = $('#moveCandidateList');
  const groupedIds = new Set();
  let groupedCount = 0;
  for (const g of state.moveCandidateGroups || []) {
    if (!g.can_apply) continue;
    const applicable = Number(g.applicable_candidate_count ?? g.candidate_count ?? 0);
    if (applicable > 0) groupedCount += applicable;
    const blocked = new Set((g.blocked_move_ids || []).map(Number));
    for (const id of (g.move_ids || []).map(Number)) {
      if (!blocked.has(id)) groupedIds.add(id);
    }
  }
  const candidates = (state.moveCandidates || []).filter(c => !groupedIds.has(Number(c.id)));
  if (!candidates.length) {
    list.innerHTML = groupedCount
      ? htmlEmpty(t('已在上方按画师路径分组 {count} 项', { count: groupedCount }), 'move-empty')
      : htmlEmpty('没有待确认的路径', 'move-empty');
    return;
  }
  const sameTargetCounts = new Map();
  for (const row of candidates) {
    const key = row.new_path || '';
    sameTargetCounts.set(key, (sameTargetCounts.get(key) || 0) + 1);
  }
  list.innerHTML = candidates.map(c => {
    const oldPath = c.display_old_path || c.old_path || '无旧路径';
    const newPath = c.display_new_path || c.new_path || '';
    const isCross = Boolean(c.is_cross_artist);
    const multiOld = (sameTargetCounts.get(c.new_path || '') || 1) > 1;
    const hashDetail = [
      c.content_hash ? t('新路径 {c}', { c: c.content_hash }) : '',
      c.item_hash ? t('旧记录 {c}', { c: c.item_hash }) : '',
    ].filter(Boolean).join(' / ') || '哈希未就绪';
    const warnText = isCross
      ? '内容相同，但画师不同，需要核对归属。跨画师移动需在上方画师分组中批量确认；单项请选择「保留为独立文件」或「忽略此匹配」。'
      : multiOld ? '内容相同，但有多个旧记录，尚不能确定对应关系。'
      : c.reason === 'manual_needed' ? '请人工核对旧/新路径；能确定同一文件时再确认。'
      : '';
    const warning = warnText ? `<div class="move-warning">${warnText}</div>` : '';
    const encodingBadge = (hasPathEncodingAnomaly(oldPath) || hasPathEncodingAnomaly(newPath))
      ? `<span class="path-encoding-badge" title="${t('检测到疑似乱码文件名，建议重命名修正')}">`
        + `${t('编码异常')}</span>`
      : '';
    const actBtn = (cls, action, label) => htmlBtn(
      cls, label, `data-move-action="${action}" data-id="${c.id}"`,
    );
    const confirmBtn = (c.can_confirm === false || isCross)
      ? '' : actBtn('btn-primary', 'confirm', '确认同一文件');
    return `<div class="move-card" data-id="${c.id}"><div class="move-card-main">`
      + `<div class="move-card-top">`
      + `<span class="move-reason">${escHtml(moveReasonLabel(c.reason))}${encodingBadge}</span>`
      + `<span class="move-id">#${c.id}</span></div>`
      + `<div class="move-path old"><span>旧</span>${codeEl(c.old_path, oldPath)}</div>`
      + `<div class="move-path new"><span>新</span>${codeEl(c.new_path, newPath)}</div>`
      + warning
      + (isCross ? artistPathsHtml(c) : '')
      + `<div class="move-meta">`
      + `<span>${t('记录 {c}', { c: c.item_id || '-' })}</span>`
      + `<span>${t('检查码 {shortHash}', { shortHash: shortHash(c.content_hash) })}</span>`
      + `<span title="${escHtml(hashDetail)}">${c.hash_match === true ? '内容相同' : '待核对内容'}</span>`
      + `</div></div><div class="move-actions">${confirmBtn}`
      + actBtn('btn-ghost', 'new', '保留为独立文件')
      + actBtn('btn-danger', 'ignore', '忽略此匹配')
      + `</div></div>`;
  }).join('');
  bindMoveActions();
}

function moveHistoryRowHtml(h) {
  const oldPath = h.display_old_path || h.old_path || '';
  const newPath = h.display_new_path || h.new_path || '';
  return `<div class="move-history-row" data-i18n-skip-subtree>`
    + `<span>${escHtml(moveReasonLabel(h.reason))}</span>`
    + `${codeEl(h.old_path, oldPath)}<b>&rarr;</b>${codeEl(h.new_path, newPath)}</div>`;
}

function renderMoveHistoryMoreControl(history) {
  const more = $('#moveHistoryMore');
  if (!more) return;
  const total = Number(state.moveHistoryTotal ?? history.length);
  const hasMore = history.length < total || state.moveHistoryHasMore === true;
  const busyAttr = state.moveHistoryLoading ? ' aria-busy="true"' : '';
  setHtmlIfChanged(more, hasMore
    ? htmlBtn(
      'btn-ghost',
      state.moveHistoryLoading ? t('读取中') : t('加载更多'),
      `data-move-history-load-more${busyAttr}`,
    )
    : '');
  bindMoveHistoryMore();
}

export function renderMoveHistory() {
  const list = $('#moveHistoryList');
  if (!list) return;
  const history = state.moveHistory || [];
  if (!history.length) {
    setHtmlIfChanged(list, htmlEmpty('暂无自动确认记录'));
    $('#moveHistoryMore')?.replaceChildren();
    return;
  }
  setHtmlIfChanged(list, history.map(moveHistoryRowHtml).join(''));
  renderMoveHistoryMoreControl(history);
}

export async function loadMoreMoveHistory(options = {}) {
  if (state.moveHistoryLoading) return null;
  state.moveHistoryLoading = true;
  renderMoveHistoryMoreControl(state.moveHistory || []);
  const limit = Number(state.moveHistoryLimit || MOVE_HISTORY_PAGE_SIZE);
  const offset = (state.moveHistory || []).length;
  let nextRows = null;
  try {
    const page = await API.get(
      `/api/move-history?status=applied&limit=${limit}&offset=${offset}`,
      fetchOpts(options),
    );
    nextRows = page.history || [];
    const merged = [...(state.moveHistory || []), ...nextRows];
    state.moveHistory = merged;
    state.moveHistoryTotal = Number(page.total ?? merged.length);
    state.moveHistoryHasMore = page.has_more === true;
    return page;
  } catch (e) {
    toast('加载更多历史记录失败：' + errMsg(e), 'error');
    return null;
  } finally {
    state.moveHistoryLoading = false;
    const list = $('#moveHistoryList');
    const canAppend = Array.isArray(nextRows) && offset > 0 && list
      && typeof list.insertAdjacentHTML === 'function'
      && (typeof list.querySelector !== 'function'
        || Boolean(list.querySelector('.move-history-row')));
    if (canAppend) {
      if (nextRows.length > 0) {
        const deltaHtml = nextRows.map(moveHistoryRowHtml).join('');
        list.insertAdjacentHTML('beforeend', deltaHtml);
        if (typeof list.__lastRenderedHtml === 'string') list.__lastRenderedHtml += deltaHtml;
      }
      renderMoveHistoryMoreControl(state.moveHistory || []);
    } else {
      renderMoveHistory();
    }
  }
}

export const bindMoveActions = () => bindOnceDelegated(
  '#moveCandidateList', 'moveActionsBound',
  [['[data-move-action]', btn => runMoveAction(btn.dataset.id, btn.dataset.moveAction)]],
);

export const bindMoveGroupActions = () => bindOnceDelegated(
  '#moveCandidateGroupList', 'moveGroupBound',
  [['[data-move-group-action]', btn => applyMoveCandidateGroup(
    btn.dataset.oldArtistId, btn.dataset.newArtistId,
  )]],
);

export const bindMoveHistoryMore = () => bindOnceDelegated(
  '#moveHistoryMore', 'moveHistoryMoreBound',
  [['[data-move-history-load-more]', () => {
    if (!state.moveHistoryLoading) loadMoreMoveHistory();
  }]],
);

async function refreshPathsAndArtists() {
  await refreshActiveMaintenanceView({ preserveScroll: true, view: 'paths' });
  await loadArtists();
}

export async function applyMoveCandidateGroup(oldArtistId, newArtistId) {
  if (!oldArtistId || !newArtistId) return;
  await runBusyAction('move-group-action', async () => {
    const res = await API.post(
      `/api/move-candidates/groups/${oldArtistId}/${newArtistId}/merge`,
      undefined,
      { timeoutMs: 300000 },
    );
    const applied = Number(res.applied || 0);
    const resolved = Number(res.resolved_existing || 0);
    const stale = Number(res.stale || 0);
    const skipped = Number(res.skipped || 0);
    toast(
      t('批量确认 {applied} 项，已在库中 {resolved} 项，清理陈旧 {stale} 项，跳过 {skipped} 项', {
        applied, resolved, stale, skipped,
      }),
      (applied || resolved || stale) ? 'success' : 'error',
    );
    await refreshPathsAndArtists();
  }, {
    id: `${oldArtistId}:${newArtistId}`,
    silentAbort: false,
    errorToast: e => '批量路径确认失败：' + e.message,
  });
}

export async function autoResolveMoveCandidates(options = {}) {
  const silent = options.silent === true;
  const btn = silent ? null : $('#moveAutoResolveBtn');
  const oldText = btn?.textContent || '';
  return runBusyAction('move-auto-resolve', async () => {
    const r = await API.post(
      '/api/move-candidates/auto-resolve', undefined, { timeoutMs: 300000 },
    );
    const resolved = Number(r.resolved_existing || 0);
    const applied = Number(r.applied || 0);
    const addedAsNew = Number(r.added_as_new || 0);
    const stale = Number(r.stale || 0);
    const skipped = Number(r.skipped || 0);
    const remaining = Number(r.remaining || 0);
    const handled = applied + resolved + addedAsNew + stale;
    if (!silent) {
      toast(
        t('安全处理 {applied} 项，新增独立文件 {addedAsNew} 项，已在库中 {resolved} 项，清理陈旧 {stale} 项，跳过 {skipped} 项，剩余 {remaining} 项', {
          applied: handled, addedAsNew, resolved, stale, skipped, remaining,
        }),
        handled ? 'success' : 'info',
      );
    }
    if (options.refresh !== false) {
      await refreshActiveMaintenanceView({ preserveScroll: true, view: 'paths' });
    }
    if (options.updateArtists !== false) await loadArtists();
    return r;
  }, {
    button: btn,
    busyText: btn ? '处理中' : null,
    idleText: oldText || '处理可自动确认的项',
    silentAbort: false,
    fallback: null,
    onError: e => { if (!silent) toast('自动确认处理失败：' + e.message, 'error'); },
  });
}

export async function runMoveAction(id, action) {
  const route = { confirm: 'confirm', new: 'new', ignore: 'ignore' }[action];
  if (!route) return;
  await runBusyAction('move-action', async () => {
    const result = await API.post(`/api/move-candidates/${id}/${route}`);
    if (result.action === 'blocked') {
      toast(BLOCKED_MESSAGES[result.reason] || result.reason || '路径候选暂不能确认', 'error');
    } else if (ACTION_TOASTS[result.action]) {
      toast(ACTION_TOASTS[result.action], 'success');
    } else if (result.reason === 'candidate_stale') {
      toast('文件状态已变化，请刷新后核对', 'error');
    } else {
      logUiAction('move_candidate_unconfirmed', {
        candidate_id: Number(id),
        action: String(action),
        reason: String(result?.reason || ''),
        status: String(result?.status || ''),
      });
      toast('未能确认，请查看详情', 'error');
    }
    await refreshPathsAndArtists();
  }, {
    id: `${action}:${id}`,
    confirm: CONFIRM_MESSAGES[action] ? () => t(CONFIRM_MESSAGES[action]) : null,
    silentAbort: false,
    errorToast: e => '路径候选操作失败：' + e.message,
  });
}
