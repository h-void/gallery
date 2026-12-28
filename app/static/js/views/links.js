// Artist link dialogs: scanned cloud-drive/text links and profile links.

import { API } from '../api.js';
import { state, isCurrentRequestSeq, isActionBusy, setActionBusy } from '../store.js';
import {
  $, $$, escHtml, searchableTextMatches, UI_FIELD_SEPARATOR, copyText, folderTreeHasPath, debounce, isAbortError,
} from '../utils.js';
import { toast } from '../logging.js';
import { t } from '../i18n.js';
import { bindModalDialog, openModalDialog, closeModalDialog } from '../overlays.js';
import { selectFolder } from './sidebar.js';
import { ensureNetdiskDispatchReady } from './maintenance/lazy.js';
import { registerLinksImpl } from './links_lazy.js';

let artistLinksDialogChromeBound = false;
let artistLinksDialogArtistId = null;
let artistProfileLinksDialogArtistId = null;
let renderedVisibleArtistLinks = [];
let cancelPendingArtistLinksSearch = null;
let currentArtistLinksAbortSignal = undefined;

function artistLinksDialogElement(dialog) {
  return typeof dialog === 'string' ? document.getElementById(dialog) : dialog;
}

export function openArtistLinksDialog(dialogId, opener) {
  const dialog = artistLinksDialogElement(dialogId);
  if (!dialog || typeof dialog.showModal !== 'function') return;
  $$('.artist-links-dialog[open]').forEach(other => {
    if (other !== dialog) closeArtistLinksDialog(other);
  });
  if (dialog.open) return;
  openModalDialog(dialog, { opener: opener && document.contains(opener) ? opener : null });
}

export function closeArtistLinksDialog(dialog) {
  closeModalDialog(artistLinksDialogElement(dialog));
}

function bindArtistLinksDialog(dialog) {
  if (!dialog || dialog.dataset.artistLinksDialogBound) return;
  dialog.dataset.artistLinksDialogBound = '1';
  bindModalDialog(dialog, { onClose: () => closeArtistLinksDialog(dialog) });
}

function bindArtistLinksDialogChrome() {
  if (artistLinksDialogChromeBound) return;
  artistLinksDialogChromeBound = true;
  $$('[data-artist-links-dialog-close]').forEach(button => {
    button.addEventListener('click', () => closeArtistLinksDialog(button.dataset.artistLinksDialogClose));
  });
}

function bindDialogOpener(openSel, dialogSel, onOpen) {
  const openBtn = $(openSel);
  const dialog = $(dialogSel);
  if (!openBtn || !dialog) return;
  openBtn.addEventListener('click', () => onOpen(dialog, openBtn));
  bindArtistLinksDialog(dialog);
}

async function copyWithToast(text, okMsg) {
  const ok = await copyText(text || '');
  toast(ok ? okMsg : t('复制失败'), ok ? 'success' : 'error');
}

function syncBusyButton(sel, busy, busyLabel, idleLabel) {
  const btn = $(sel);
  if (!btn) return;
  btn.disabled = busy;
  btn.textContent = busy ? busyLabel : idleLabel;
}

function isCurrentArtistLinkRequest(artistId, artistSeq) {
  const sameArtist = Boolean(state.currentArtist && Number(state.currentArtist.id) === Number(artistId));
  return sameArtist && (artistSeq == null || isCurrentRequestSeq('artistLoadSeq', artistSeq));
}

export function setArtistLinksAbortSignal(signal = undefined) {
  currentArtistLinksAbortSignal = signal || undefined;
}

function resolveArtistLinksSignal(signal) {
  if (signal !== undefined) return signal || undefined;
  return currentArtistLinksAbortSignal && !currentArtistLinksAbortSignal.aborted
    ? currentArtistLinksAbortSignal
    : undefined;
}

async function loadArtistResource({ artistId, artistSeq, signal, loadingKey, dataKey, urlFn, emptyData, render }) {
  if (!artistId || !state.currentArtist || Number(state.currentArtist.id) !== Number(artistId)) return;
  state[loadingKey] = true;
  render();
  try {
    const activeSignal = resolveArtistLinksSignal(signal);
    const fetchOpts = activeSignal ? { signal: activeSignal, priority: 'low' } : { priority: 'low' };
    const result = await API.get(urlFn(artistId), fetchOpts);
    if (!isCurrentArtistLinkRequest(artistId, artistSeq)) return;
    state[dataKey] = result && typeof result === 'object' ? result : emptyData();
  } catch (error) {
    if (isAbortError(error) || !isCurrentArtistLinkRequest(artistId, artistSeq)) return;
    state[dataKey] = { ...emptyData(), error: error.message || String(error) };
  } finally {
    if (isCurrentArtistLinkRequest(artistId, artistSeq)) {
      state[loadingKey] = false;
      render();
    }
  }
}

async function runArtistScopedAction({
  busyName, busyId, artistId, button = null, renderBefore = null, renderAfter = null, errorFormat = null, task,
}) {
  if (isActionBusy(busyName, busyId)) return;
  const artistSeq = state.artistLoadSeq;
  setActionBusy(busyName, busyId, true);
  if (button) button.disabled = true;
  renderBefore?.();
  try {
    await task(artistSeq);
  } catch (error) {
    if (isCurrentArtistLinkRequest(artistId, artistSeq)) {
      const detail = error?.message || String(error);
      toast(errorFormat ? errorFormat(detail) : detail, 'error');
    }
  } finally {
    setActionBusy(busyName, busyId, false);
    if (button) button.disabled = false;
    if (renderAfter && isCurrentArtistLinkRequest(artistId, artistSeq)) renderAfter();
  }
}

export function resetArtistLinks() {
  cancelPendingArtistLinksSearch?.();
  renderedVisibleArtistLinks = [];
  Object.assign(state, {
    artistLinks: null,
    artistLinksLoading: false,
    artistLinksCategory: 'all',
    artistLinksProvider: 'all',
    artistLinksAvailability: 'all',
    artistLinksQuery: '',
  });
  const input = $('#artistLinksSearch');
  if (input) input.value = '';
  closeArtistLinksDialog($('#artistLinksDialog'));
  renderArtistLinks();
}

export function loadArtistLinks(artistId = state.currentArtist?.id, artistSeq = null, signal = undefined) {
  return loadArtistResource({
    artistId, artistSeq, signal,
    loadingKey: 'artistLinksLoading',
    dataKey: 'artistLinks',
    urlFn: API.artistLinksUrl,
    emptyData: () => ({ links: [], documents: [], summary: {} }),
    render: renderArtistLinks,
  });
}

function artistLinkProviderKey(link) {
  return link.provider_name || link.host || 'unknown';
}

function artistLinkAvailability(link) {
  return link.availability || 'unverified';
}

function renderSelectOptions(selectEl, allLabel, values, currentValue, labelFn) {
  selectEl.innerHTML = `<option value="all">${allLabel}</option>` + values.map(value => (
    `<option value="${escHtml(value)}"${value === currentValue ? ' selected' : ''}>${labelFn(value)}</option>`
  )).join('');
}

function updateArtistLinkFilters(links) {
  const category = $('#artistLinksCategory');
  const provider = $('#artistLinksProvider');
  const availability = $('#artistLinksAvailability');
  if (!category || !provider || !availability) return;
  const specs = [
    [category, 'artistLinksCategory', '全部链接',
      [...new Set(links.map(link => link.category || 'other'))].sort(),
      v => escHtml(v === 'cloud_drive' ? '网盘' : '其他链接')],
    [provider, 'artistLinksProvider', '全部服务',
      [...new Set(links.map(artistLinkProviderKey))].sort((a, b) => a.localeCompare(b)),
      v => escHtml(v)],
    [availability, 'artistLinksAvailability', '全部状态',
      [...new Set(links.map(artistLinkAvailability))].sort(),
      v => (v === 'unverified' ? '未校验' : escHtml(v))],
  ];
  for (const [el, key, allLabel, values, labelFn] of specs) {
    if (state[key] !== 'all' && !values.includes(state[key])) state[key] = 'all';
    renderSelectOptions(el, allLabel, values, state[key], labelFn);
  }
}

function filteredArtistLinks(links) {
  const query = String(state.artistLinksQuery || '').trim();
  return links.filter(link => {
    if (state.artistLinksCategory !== 'all' && link.category !== state.artistLinksCategory) return false;
    if (state.artistLinksProvider !== 'all' && artistLinkProviderKey(link) !== state.artistLinksProvider) return false;
    if (state.artistLinksAvailability !== 'all' && artistLinkAvailability(link) !== state.artistLinksAvailability) {
      return false;
    }
    if (!query) return true;
    return searchableTextMatches(
      query,
      link.host,
      link.provider_name,
      link.display_url,
      ...(link.sources || []).flatMap(source => [source.file_name, source.folder_name, source.label, source.context]),
    );
  });
}

function artistLinkSourceFolder(source) {
  const path = String(source.file_path || '').replace(/\\/g, '/');
  const artistPath = String(state.currentArtist?.path || '').replace(/\\/g, '/').replace(/\/$/, '');
  const parent = path.includes('/') ? path.slice(0, path.lastIndexOf('/')) : '';
  if (!artistPath || parent === artistPath) return '';
  return parent.startsWith(`${artistPath}/`) ? parent.slice(artistPath.length + 1) : '';
}

function inferArtistLinkDeliveryMeta(link) {
  const sources = Array.isArray(link?.sources) ? link.sources : [];
  if (!sources.length) return {};
  const activeFolder = String(state.activeFolder || '');
  const preferred = (activeFolder && sources.find(s => artistLinkSourceFolder(s) === activeFolder)) || sources[0];
  const relFolder = preferred ? artistLinkSourceFolder(preferred) : '';
  const leaf = relFolder.includes('/') ? relFolder.slice(relFolder.lastIndexOf('/') + 1).trim() : relFolder.trim();
  if (!leaf) return {};
  const dateMatch = leaf.match(/^(\d{4})[-._]?(\d{2})[-._]?(\d{2})(?:[\s_-]+(.*))?$/);
  if (dateMatch) {
    return {
      date: `${dateMatch[1]}-${dateMatch[2]}-${dateMatch[3]}`,
      title: (dateMatch[4] || '').trim() || leaf,
    };
  }
  return { title: leaf };
}

function isCurrentFolderCloudLink(link) {
  const folder = String(state.activeFolder || '');
  return Boolean(
    folder && link.category === 'cloud_drive'
    && (link.sources || []).some(source => artistLinkSourceFolder(source) === folder),
  );
}

function artistLinkSourceMarkup(source) {
  const file = source.file_name || '来源文件';
  const path = String(source.file_path || '').replace(/\\/g, '/');
  const parentDir = path.includes('/') ? path.slice(0, path.lastIndexOf('/')) : path;
  const location = source.line_number > 0 ? `第 ${source.line_number} 行` : '';
  const meta = [location, source.label].filter(Boolean).join(UI_FIELD_SEPARATOR);
  const passcode = source.passcode ? `<code>${t('提取码 {code}', { code: escHtml(source.passcode) })}</code>` : '';
  const folder = artistLinkSourceFolder(source);
  const artistId = state.currentArtist ? String(state.currentArtist.id) : '';
  const context = source.context ? `<small class="artist-link-context">${escHtml(source.context)}</small>` : '';
  return `
    <li title="${escHtml(path)}">
      <span class="artist-link-source-file">${t('文件：{name}', { name: escHtml(file) })}</span>
      <span class="artist-link-source-path">${t('路径：{name}', { name: escHtml(parentDir || path) })}</span>
      ${meta ? `<em>${escHtml(meta)}</em>` : ''}
      ${passcode}
      <button class="btn btn-ghost btn-sm" type="button" data-artist-link-source-folder="${escHtml(folder)}" data-artist-link-source-artist="${escHtml(artistId)}">定位文件夹</button>
      ${context}
    </li>`;
}

function artistLinkMarkup(link, index = 0) {
  const provider = artistLinkProviderKey(link);
  const passcodes = Array.isArray(link.passcodes) ? link.passcodes.filter(Boolean) : [];
  const copyWithCode = passcodes.length
    ? `<button class="btn btn-ghost btn-sm" type="button"`
      + ` data-artist-link-copy-code="${escHtml(`${link.url}\n提取码: ${passcodes[0]}`)}">复制链接和提取码</button>`
    : '';
  const sourceCount = Number(link.source_count || (link.sources || []).length || 0);
  const sources = (link.sources || []).map(artistLinkSourceMarkup).join('');
  return `
    <article class="artist-link-row">
      <div class="artist-link-main">
        <span class="artist-link-provider ${link.category === 'cloud_drive' ? 'cloud-drive' : ''}">${escHtml(provider)}</span>
        <a href="${escHtml(link.url)}" target="_blank" rel="noopener noreferrer" title="${escHtml(link.display_url || link.url)}">${escHtml(link.display_url || link.url)}</a>
      </div>
      <div class="artist-link-actions">
        ${passcodes.length ? `<code class="artist-link-passcode">${t('提取码 {code}', { code: escHtml(passcodes.join(' / ')) })}</code>` : ''}
        <button class="btn btn-ghost btn-sm" type="button" data-artist-link-copy="${escHtml(link.url)}">复制链接</button>
        ${copyWithCode}
        <button class="btn btn-ghost btn-sm" type="button" data-artist-link-deliver="${index}">投递网盘</button>
      </div>
      <details class="artist-link-sources">
        <summary>${t('来自 {count} 个位置', { count: sourceCount })}</summary>
        <ul>${sources}</ul>
      </details>
    </article>`;
}

export function syncArtistLinksLauncher() {
  const launcher = $('.artist-links-launcher');
  if (!launcher) return;
  const profile = $('#artistProfileLinksOpenBtn');
  const links = $('#artistLinksOpenBtn');
  launcher.classList.toggle('has-visible-entry', Boolean((profile && !profile.hidden) || (links && !links.hidden)));
}

async function deliverArtistLinkToNetdisk(link, deliverBtn) {
  const passcodes = Array.isArray(link.passcodes) ? link.passcodes.filter(Boolean) : [];
  deliverBtn.disabled = true;
  const originalText = deliverBtn.textContent;
  deliverBtn.textContent = '投递中';
  try {
    if (!(await ensureNetdiskDispatchReady())) return;
    const artistId = state.currentArtist ? Number(state.currentArtist.id) : null;
    const inferredMeta = inferArtistLinkDeliveryMeta(link);
    async function doDeliver(extra = {}) {
      try {
        const payload = {
          link: link.url,
          password: passcodes[0] || '',
          ...inferredMeta,
          ...(Number.isFinite(artistId) && artistId > 0 ? { artist_id: artistId } : {}),
          ...extra,
        };
        const res = await API.postJson('/api/netdisk/jobs', payload);
        toast(
          res.auto_start
            ? '已投递到 JDownloader，任务将自动开始'
            : '已投递到 JDownloader 收集器，请在网盘面板或链接收集器中确认开始',
          'info',
        );
        return res;
      } catch (err) {
        if (!extra.force && err?.status === 409 && err?.body?.existing_task_id) {
          if (window.confirm(t('该链接已有投递任务正在进行中，是否重新投递？'))) {
            return doDeliver({ force: true });
          }
          return null;
        }
        if (err.status === 400 || err.message?.includes('无法确定归属') || err.message?.includes('未在画库中找到')) {
          await copyText(link.url);
          toast('未在画库中找到该链接对应的作品记录，已复制链接至剪贴板', 'warn');
          return null;
        }
        toast('投递失败：' + (err.message || err), 'error');
        return null;
      }
    }
    await doDeliver();
  } finally {
    deliverBtn.disabled = false;
    deliverBtn.textContent = originalText;
  }
}

function bindArtistLinksList(list) {
  if (!list || list.dataset.linksDelegated === '1') return;
  list.dataset.linksDelegated = '1';
  const ownMatch = (target, sel) => {
    const el = target.closest(sel);
    return el && (typeof list.contains !== 'function' || list.contains(el)) ? el : null;
  };
  list.addEventListener('click', async e => {
    const target = e.target instanceof Element ? e.target : null;
    if (!target) return;

    const copyBtn = ownMatch(target, '[data-artist-link-copy]');
    if (copyBtn) return copyWithToast(copyBtn.dataset.artistLinkCopy, '链接已复制');
    const copyCodeBtn = ownMatch(target, '[data-artist-link-copy-code]');
    if (copyCodeBtn) return copyWithToast(copyCodeBtn.dataset.artistLinkCopyCode, '链接和提取码已复制');
    const deliverBtn = ownMatch(target, '[data-artist-link-deliver]');
    if (deliverBtn && !deliverBtn.disabled) {
      const link = renderedVisibleArtistLinks[Number(deliverBtn.dataset.artistLinkDeliver)];
      if (link) await deliverArtistLinkToNetdisk(link, deliverBtn);
      return;
    }
    const folderBtn = ownMatch(target, '[data-artist-link-source-folder]');
    if (!folderBtn) return;
    const artist = state.currentArtist;
    if (!artist || state.mode === 'moves') return;
    if (
      folderBtn.dataset.artistLinkSourceArtist
      && Number(folderBtn.dataset.artistLinkSourceArtist) !== Number(artist.id)
    ) {
      return;
    }
    const folder = folderBtn.dataset.artistLinkSourceFolder || '';
    if (!folderTreeHasPath(state.folders, folder)) {
      toast('未找到目标文件夹，无法定位', 'error');
      return;
    }
    closeArtistLinksDialog($('#artistLinksDialog'));
    selectFolder(folder);
  });
}

export function renderArtistLinks() {
  const opener = $('#artistLinksOpenBtn');
  const dialog = $('#artistLinksDialog');
  const summary = $('#artistLinksSummary');
  const status = $('#artistLinksStatus');
  const list = $('#artistLinksList');
  if (!opener || !dialog || !summary || !status || !list) return;
  if (!state.currentArtist || state.mode === 'moves') {
    renderedVisibleArtistLinks = [];
    opener.hidden = true;
    closeArtistLinksDialog(dialog);
    artistLinksDialogArtistId = null;
    syncArtistLinksLauncher();
    return;
  }
  const currentArtistId = Number(state.currentArtist.id);
  if (dialog.open && artistLinksDialogArtistId !== null && artistLinksDialogArtistId !== currentArtistId) {
    closeArtistLinksDialog(dialog);
  }
  const data = state.artistLinks || { links: [], documents: [], summary: {} };
  const links = Array.isArray(data.links) ? data.links : [];
  const documents = Array.isArray(data.documents) ? data.documents : [];
  const counts = data.summary || {};
  const hasContent = !data.error
    && (Number(counts.cloud_drives || 0) > 0 || Number(counts.links || 0) > 0 || links.length > 0);
  opener.hidden = !hasContent;
  syncArtistLinksLauncher();
  if (!hasContent && !dialog.open) {
    renderedVisibleArtistLinks = [];
    artistLinksDialogArtistId = null;
    return;
  }
  syncBusyButton('#artistLinksReindexBtn', isActionBusy('artist-links-reindex', state.currentArtist.id), '提取中', '重新提取链接');
  artistLinksDialogArtistId = currentArtistId;
  updateArtistLinkFilters(links);
  if (state.artistLinksLoading || data.error) {
    renderedVisibleArtistLinks = [];
    summary.textContent = state.artistLinksLoading ? '读取中' : '读取失败';
    status.textContent = state.artistLinksLoading ? '正在读取画师说明文件与提取网盘链接' : data.error;
    list.replaceChildren();
    return;
  }
  summary.textContent = t('{drives} 个网盘 \u00b7 {links} 条链接', {
    drives: counts.cloud_drives || 0,
    links: counts.links || 0,
  });
  const errors = Number(counts.errors || 0);
  status.textContent = documents.length
    ? (errors
      ? t('已扫描 {count} 个文本文件（{errors} 个文件未能解析）', { count: documents.length, errors })
      : t('已扫描 {count} 个文本文件', { count: documents.length }))
    : t('未找到已扫描的 .txt、.html 或 .htm 说明文件');
  const visible = filteredArtistLinks(links);
  if (!visible.length) {
    renderedVisibleArtistLinks = [];
    list.innerHTML = `<div class="artist-links-empty">`
      + `${links.length ? t('没有符合当前筛选条件的链接') : t('暂无已索引链接')}</div>`;
    return;
  }
  visible.sort((left, right) => (
    (isCurrentFolderCloudLink(left) ? 0 : 1) - (isCurrentFolderCloudLink(right) ? 0 : 1)
    || (left.category === 'cloud_drive' ? 0 : 1) - (right.category === 'cloud_drive' ? 0 : 1)
    || artistLinkProviderKey(left).localeCompare(artistLinkProviderKey(right))
  ));
  renderedVisibleArtistLinks = visible;
  const currentFolderCount = visible.filter(isCurrentFolderCloudLink).length;
  list.innerHTML = visible.map((link, index) => {
    const heading = index === 0 && currentFolderCount
      ? `<h3 class="artist-links-group-title">${t('当前文件夹网盘 {count}', { count: currentFolderCount })}</h3>`
      : index === currentFolderCount && currentFolderCount
        ? '<h3 class="artist-links-group-title">其他链接</h3>'
        : '';
    return heading + artistLinkMarkup(link, index);
  }).join('');
  bindArtistLinksList(list);
}

export function bindArtistLinks() {
  bindArtistLinksDialogChrome();
  bindDialogOpener('#artistLinksOpenBtn', '#artistLinksDialog', (dialog, openBtn) => {
    renderArtistLinks();
    openArtistLinksDialog(dialog.id, openBtn);
  });
  bindArtistLinksList($('#artistLinksList'));
  const search = $('#artistLinksSearch');
  if (search) {
    const applySearch = debounce(() => {
      state.artistLinksQuery = search.value;
      renderArtistLinks();
    }, 150);
    cancelPendingArtistLinksSearch = () => applySearch.cancel();
    search.addEventListener('input', applySearch);
  }
  for (const [sel, key] of [
    ['#artistLinksCategory', 'artistLinksCategory'],
    ['#artistLinksProvider', 'artistLinksProvider'],
    ['#artistLinksAvailability', 'artistLinksAvailability'],
  ]) {
    const selectEl = $(sel);
    selectEl?.addEventListener('change', () => {
      state[key] = selectEl.value;
      renderArtistLinks();
    });
  }
  $('#artistLinksReindexBtn')?.addEventListener('click', () => {
    const artist = state.currentArtist;
    if (!artist) return;
    runArtistScopedAction({
      busyName: 'artist-links-reindex', busyId: artist.id, artistId: artist.id,
      renderBefore: renderArtistLinks, renderAfter: renderArtistLinks,
      errorFormat: error => t('链接索引失败：{error}', { error }),
      async task(artistSeq) {
        const result = await API.post(API.artistLinksReindexUrl(artist.id));
        if (!isCurrentArtistLinkRequest(artist.id, artistSeq)) return;
        await loadArtistLinks(artist.id, artistSeq);
        if (!isCurrentArtistLinkRequest(artist.id, artistSeq)) return;
        toast(t('链接索引完成：{count} 条', { count: result.links || 0 }), 'success');
      },
    });
  });
}

export function resetArtistProfileLinks() {
  Object.assign(state, { artistProfileLinks: null, artistProfileLinksLoading: false, artistArchivePasswords: [] });
  const kind = $('#artistProfileLinkKind');
  if (kind) kind.value = 'social';
  for (const sel of ['#artistProfileLinkPlatform', '#artistProfileLinkUrl', '#artistArchivePasswordInput']) {
    const el = $(sel);
    if (el) el.value = '';
  }
  closeArtistLinksDialog($('#artistProfileLinksDialog'));
  renderArtistProfileLinks();
}

export async function loadArtistArchivePasswords(artistId = state.currentArtist?.id) {
  if (!artistId) return [];
  try {
    const res = await API.get(API.artistArchivePasswordsUrl(artistId));
    const rows = Array.isArray(res?.passwords) ? res.passwords : [];
    if (state.currentArtist && Number(state.currentArtist.id) === Number(artistId)) {
      state.artistArchivePasswords = rows;
      renderArtistArchivePasswords();
    }
    return rows;
  } catch (_) {
    return [];
  }
}

function bindArtistArchivePasswordsList(listEl) {
  if (!listEl || listEl.dataset.pwdDelegated === '1') return;
  listEl.dataset.pwdDelegated = '1';
  listEl.addEventListener('click', async e => {
    const target = e.target instanceof Element ? e.target : null;
    if (!target) return;
    const copyBtn = target.closest('[data-artist-pwd-copy]');
    if (copyBtn) return copyWithToast(copyBtn.dataset.artistPwdCopy, t('密码已复制'));
    const delBtn = target.closest('[data-artist-pwd-delete]');
    if (!delBtn) return;
    const artistId = state.currentArtist?.id;
    const pwd = delBtn.dataset.artistPwdDelete || '';
    if (!artistId || !pwd) return;
    runArtistScopedAction({
      busyName: 'artist-archive-password-delete', busyId: `${artistId}:${pwd}`, artistId, button: delBtn,
      async task(artistSeq) {
        const res = await API.del(`${API.artistArchivePasswordsUrl(artistId)}?password=${encodeURIComponent(pwd)}`);
        if (!isCurrentArtistLinkRequest(artistId, artistSeq)) return;
        state.artistArchivePasswords = Array.isArray(res?.passwords) ? res.passwords : [];
        renderArtistArchivePasswords();
        toast(t('密码已移除'), 'success');
      },
    });
  });
}

export function renderArtistArchivePasswords() {
  const listEl = $('#artistArchivePasswordsList');
  if (!listEl) return;
  bindArtistArchivePasswordsList(listEl);
  const rows = Array.isArray(state.artistArchivePasswords) ? state.artistArchivePasswords : [];
  if (!rows.length) {
    listEl.innerHTML = `<span class="health-subtitle">${escHtml(t('暂无保存的常用解压密码'))}</span>`;
    return;
  }
  listEl.innerHTML = rows.map(row => {
    const pwd = String(row?.password || '');
    const hits = Number(row?.hit_count || 0);
    return `<span class="artist-archive-pwd-item">`
      + `<button type="button" class="btn btn-ghost btn-sm" data-artist-pwd-copy="${escHtml(pwd)}" title="${escHtml(t('点击复制密码'))}" data-i18n-skip>${escHtml(pwd)}${hits > 0 ? ` \u00b7 ${hits}` : ''}</button>`
      + `<button type="button" class="btn btn-ghost btn-sm artist-archive-pwd-del" data-artist-pwd-delete="${escHtml(pwd)}" title="${escHtml(t('删除密码'))}" aria-label="${escHtml(t('删除密码'))}" data-i18n-skip>\u00d7</button>`
      + `</span>`;
  }).join('');
}

export function loadArtistProfileLinks(artistId = state.currentArtist?.id, artistSeq = null, signal = undefined) {
  return loadArtistResource({
    artistId, artistSeq, signal,
    loadingKey: 'artistProfileLinksLoading',
    dataKey: 'artistProfileLinks',
    urlFn: API.artistProfileLinksUrl,
    emptyData: () => ({ links: [], summary: { social: 0, subscription: 0 } }),
    render: renderArtistProfileLinks,
  });
}

function artistProfileLinkRowMarkup(link) {
  const platform = link.platform || link.host || '未命名平台';
  return `<article class="artist-profile-link-row">`
    + `<strong title="${escHtml(platform)}">${escHtml(platform)}</strong>`
    + `<a href="${escHtml(link.url)}" target="_blank" rel="noopener noreferrer" title="${escHtml(link.url)}">${escHtml(link.url)}</a>`
    + `<button class="btn btn-ghost btn-sm" type="button" data-artist-profile-link-delete="${Number(link.id)}">删除</button>`
    + `</article>`;
}

function artistProfileLinkGroupMarkup(kind, links) {
  if (!links.length) return '';
  return `<section class="artist-profile-link-group"><h3>${kind === 'subscription' ? '赞助订阅' : '社交媒体'}</h3>`
    + `${links.map(artistProfileLinkRowMarkup).join('')}</section>`;
}

function bindArtistProfileLinksList(listEl) {
  if (!listEl || listEl.dataset.profileDelegated === '1') return;
  listEl.dataset.profileDelegated = '1';
  listEl.addEventListener('click', e => {
    const button = e.target instanceof Element ? e.target.closest('[data-artist-profile-link-delete]') : null;
    if (!button) return;
    const artist = state.currentArtist;
    const linkId = Number(button.dataset.artistProfileLinkDelete);
    if (!artist || !Number.isSafeInteger(linkId) || isActionBusy('artist-profile-link-delete', linkId)) return;
    const artistId = artist.id;
    const artistSeq = state.artistLoadSeq;
    if (!window.confirm(t('确定删除该链接？')) || !isCurrentArtistLinkRequest(artistId, artistSeq)) return;
    runArtistScopedAction({
      busyName: 'artist-profile-link-delete', busyId: linkId, artistId, button,
      renderAfter: renderArtistProfileLinks,
      errorFormat: error => t('删除失败：{error}', { error }),
      async task(seq) {
        await API.del(API.artistProfileLinkUrl(artistId, linkId));
        if (!isCurrentArtistLinkRequest(artistId, seq)) return;
        await loadArtistProfileLinks(artistId, seq);
        if (!isCurrentArtistLinkRequest(artistId, seq)) return;
        toast('主页链接已删除', 'success');
      },
    });
  });
}

export function renderArtistProfileLinks() {
  const opener = $('#artistProfileLinksOpenBtn');
  const dialog = $('#artistProfileLinksDialog');
  const summary = $('#artistProfileLinksSummary');
  const status = $('#artistProfileLinksStatus');
  const list = $('#artistProfileLinksList');
  if (!opener || !dialog || !summary || !status || !list) return;
  if (!state.currentArtist || state.mode === 'moves') {
    opener.hidden = true;
    closeArtistLinksDialog(dialog);
    artistProfileLinksDialogArtistId = null;
    syncArtistLinksLauncher();
    return;
  }
  opener.hidden = false;
  syncArtistLinksLauncher();
  syncBusyButton('#artistProfileLinksForm button[type="submit"]', isActionBusy('artist-profile-link-add', state.currentArtist.id), '保存中', '添加主页链接');
  if (dialog.open && artistProfileLinksDialogArtistId !== Number(state.currentArtist.id)) {
    closeArtistLinksDialog(dialog);
  }
  artistProfileLinksDialogArtistId = Number(state.currentArtist.id);
  const data = state.artistProfileLinks || { links: [], summary: { social: 0, subscription: 0 } };
  const links = Array.isArray(data.links) ? data.links : [];
  const counts = data.summary || {};
  if (state.artistProfileLinksLoading) {
    summary.hidden = false;
    summary.textContent = '读取中';
    status.textContent = '正在读取社交主页与订阅链接';
    list.replaceChildren();
    return;
  }
  if (data.error) {
    summary.hidden = false;
    summary.textContent = '读取失败';
    status.textContent = data.error;
    list.replaceChildren();
    return;
  }
  const totalLinks = Math.max(links.length, Number(counts.social || 0) + Number(counts.subscription || 0));
  summary.hidden = !totalLinks;
  if (totalLinks) {
    summary.textContent = t('{social} 个社交主页 \u00b7 {sub} 个赞助订阅', {
      social: counts.social || 0, sub: counts.subscription || 0,
    });
  }
  status.textContent = links.length ? '' : '尚未添加任何主页或订阅链接';
  const social = links.filter(link => link.kind === 'social');
  const subscription = links.filter(link => link.kind === 'subscription');
  list.innerHTML = social.length || subscription.length
    ? `${artistProfileLinkGroupMarkup('social', social)}${artistProfileLinkGroupMarkup('subscription', subscription)}`
    : '';
  bindArtistProfileLinksList(list);
  renderArtistArchivePasswords();
}

export function bindArtistProfileLinks() {
  bindArtistLinksDialogChrome();
  bindDialogOpener('#artistProfileLinksOpenBtn', '#artistProfileLinksDialog', (dialog, openBtn) => {
    openArtistLinksDialog(dialog.id, openBtn);
    if (state.currentArtist?.id) loadArtistArchivePasswords(state.currentArtist.id);
  });
  bindArtistProfileLinksList($('#artistProfileLinksList'));
  const addPwdBtn = $('#artistArchivePasswordAddBtn');
  const addPwdInput = $('#artistArchivePasswordInput');
  const submitArtistPassword = () => {
    const artistId = state.currentArtist?.id;
    const pwd = String(addPwdInput?.value || '').trim();
    if (!artistId) return;
    if (!pwd) return toast(t('请先输入解压密码'), 'warn');
    runArtistScopedAction({
      busyName: 'artist-archive-password-add', busyId: artistId, artistId, button: addPwdBtn,
      async task(artistSeq) {
        const res = await API.postJson(API.artistArchivePasswordsUrl(artistId), { password: pwd });
        if (!isCurrentArtistLinkRequest(artistId, artistSeq)) return;
        if (addPwdInput) addPwdInput.value = '';
        state.artistArchivePasswords = Array.isArray(res?.passwords) ? res.passwords : [];
        renderArtistArchivePasswords();
        toast(t('已存入画师密码库'), 'success');
      },
    });
  };
  addPwdBtn?.addEventListener('click', submitArtistPassword);
  addPwdInput?.addEventListener('keydown', e => {
    if (e.key === 'Enter') {
      e.preventDefault();
      if (!e.isComposing && e.keyCode !== 229) submitArtistPassword();
    }
  });
  $('#artistProfileLinksForm')?.addEventListener('submit', event => {
    event.preventDefault();
    const artist = state.currentArtist;
    const kind = $('#artistProfileLinkKind')?.value || 'social';
    const platform = $('#artistProfileLinkPlatform');
    const url = $('#artistProfileLinkUrl');
    if (!artist || !url) return;
    runArtistScopedAction({
      busyName: 'artist-profile-link-add', busyId: artist.id, artistId: artist.id,
      renderBefore: renderArtistProfileLinks, renderAfter: renderArtistProfileLinks,
      errorFormat: error => t('保存失败：{error}', { error }),
      async task(artistSeq) {
        await API.post(API.artistProfileLinksUrl(artist.id), {
          kind, platform: platform?.value || '', url: url.value,
        });
        if (!isCurrentArtistLinkRequest(artist.id, artistSeq)) return;
        if (platform) platform.value = '';
        url.value = '';
        await loadArtistProfileLinks(artist.id, artistSeq);
        if (!isCurrentArtistLinkRequest(artist.id, artistSeq)) return;
        toast('主页链接已保存', 'success');
      },
    });
  });
}

registerLinksImpl({
  bindArtistLinks, bindArtistProfileLinks, setArtistLinksAbortSignal, closeArtistLinksDialog,
  renderArtistLinks, renderArtistProfileLinks, resetArtistLinks, resetArtistProfileLinks,
  loadArtistLinks, loadArtistProfileLinks,
});
