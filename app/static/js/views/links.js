// Artist link dialogs: scanned cloud-drive/text links and profile links.

import { API } from '../api.js';
import { state, isCurrentRequestSeq, isActionBusy, setActionBusy } from '../store.js';
import {
  $, $$, escHtml, searchableTextMatches, UI_FIELD_SEPARATOR, copyText, folderTreeHasPath, debounce, isAbortError,
} from '../utils.js';
import { toast } from '../logging.js';
import { t } from '../i18n.js';
import { bindModalDialog } from '../overlays.js';
import { selectFolder } from './sidebar.js';
import { ensureNetdiskDispatchReady } from './maintenance/lazy.js';

const artistLinksDialogOpeners = new WeakMap();
let artistLinksDialogChromeBound = false;
let artistLinksDialogArtistId = null;
let artistProfileLinksDialogArtistId = null;
let renderedVisibleArtistLinks = [];
let cancelPendingArtistLinksSearch = null;

function artistLinksDialogElement(dialog) {
  if (typeof dialog === 'string') return document.getElementById(dialog);
  return dialog;
}

export function openArtistLinksDialog(dialogId, opener) {
  const dialog = artistLinksDialogElement(dialogId);
  if (!dialog || typeof dialog.showModal !== 'function') return;
  $$('.artist-links-dialog[open]').forEach(other => {
    if (other !== dialog) closeArtistLinksDialog(other);
  });
  if (dialog.open) return;
  artistLinksDialogOpeners.set(dialog, opener && document.contains(opener) ? opener : null);
  dialog.showModal();
}

export function closeArtistLinksDialog(dialog) {
  const element = artistLinksDialogElement(dialog);
  if (element && element.open) element.close();
}

function restoreArtistLinksDialogFocus(event) {
  const dialog = event.currentTarget;
  const opener = artistLinksDialogOpeners.get(dialog);
  artistLinksDialogOpeners.delete(dialog);
  if (!opener || !document.contains(opener) || opener.hidden || opener.offsetParent === null) return;
  opener.focus({preventScroll: true});
}

function bindArtistLinksDialog(dialog) {
  if (!dialog || dialog.dataset.artistLinksDialogBound) return;
  dialog.dataset.artistLinksDialogBound = '1';
  dialog.addEventListener('close', restoreArtistLinksDialogFocus);
  bindModalDialog(dialog, {
    onClose: () => closeArtistLinksDialog(dialog),
  });
}

function bindArtistLinksDialogChrome() {
  if (artistLinksDialogChromeBound) return;
  artistLinksDialogChromeBound = true;
  $$('[data-artist-links-dialog-close]').forEach(button => {
    button.addEventListener('click', () => {
      closeArtistLinksDialog(button.dataset.artistLinksDialogClose);
    });
  });
}

export function resetArtistLinks() {
  if (cancelPendingArtistLinksSearch) cancelPendingArtistLinksSearch();
  renderedVisibleArtistLinks = [];
  state.artistLinks = null;
  state.artistLinksLoading = false;
  state.artistLinksCategory = 'all';
  state.artistLinksProvider = 'all';
  state.artistLinksAvailability = 'all';
  state.artistLinksQuery = '';
  const input = $('#artistLinksSearch');
  if (input) input.value = '';
  closeArtistLinksDialog($('#artistLinksDialog'));
  renderArtistLinks();
}

function isCurrentArtistLinkRequest(artistId, artistSeq) {
  return state.currentArtist
    && Number(state.currentArtist.id) === Number(artistId)
    && isCurrentRequestSeq('artistLoadSeq', artistSeq);
}

let currentArtistLinksAbortSignal = undefined;

export function setArtistLinksAbortSignal(signal = undefined) {
  currentArtistLinksAbortSignal = signal || undefined;
}

function resolveArtistLinksSignal(signal) {
  if (signal !== undefined) return signal || undefined;
  return currentArtistLinksAbortSignal && !currentArtistLinksAbortSignal.aborted
    ? currentArtistLinksAbortSignal
    : undefined;
}

export async function loadArtistLinks(artistId = state.currentArtist?.id, artistSeq = null, signal = undefined) {
  if (!artistId || !state.currentArtist || Number(state.currentArtist.id) !== Number(artistId)) return;
  state.artistLinksLoading = true;
  renderArtistLinks();
  try {
    const activeSignal = resolveArtistLinksSignal(signal);
    const fetchOpts = activeSignal ? {signal: activeSignal, priority: 'low'} : {priority: 'low'};
    const links = await API.get(API.artistLinksUrl(artistId), fetchOpts);
    if (!state.currentArtist || Number(state.currentArtist.id) !== Number(artistId)) return;
    if (artistSeq != null && !isCurrentRequestSeq('artistLoadSeq', artistSeq)) return;
    state.artistLinks = links && typeof links === 'object' ? links : {links: [], documents: [], summary: {}};
  } catch (error) {
    if (isAbortError(error)) return;
    if (!state.currentArtist || Number(state.currentArtist.id) !== Number(artistId)) return;
    if (artistSeq != null && !isCurrentRequestSeq('artistLoadSeq', artistSeq)) return;
    state.artistLinks = {links: [], documents: [], summary: {}, error: error.message || String(error)};
  } finally {
    const currentArtistMatches = state.currentArtist && Number(state.currentArtist.id) === Number(artistId);
    const currentRequestMatches = artistSeq == null || isCurrentRequestSeq('artistLoadSeq', artistSeq);
    if (currentArtistMatches && currentRequestMatches) {
      state.artistLinksLoading = false;
      renderArtistLinks();
    }
  }
}

function artistLinkCategoryLabel(category) {
  return category === 'cloud_drive' ? '网盘' : '其他链接';
}

function artistLinkProviderKey(link) {
  return link.provider_name || link.host || 'unknown';
}

function artistLinkAvailability(link) {
  return link.availability || 'unverified';
}

function updateArtistLinkFilters(links) {
  const category = $('#artistLinksCategory');
  const provider = $('#artistLinksProvider');
  const availability = $('#artistLinksAvailability');
  if (!category || !provider || !availability) return;
  const categories = [...new Set(links.map(link => link.category || 'other'))].sort();
  const providers = [...new Set(links.map(artistLinkProviderKey))].sort((a, b) => a.localeCompare(b));
  if (state.artistLinksCategory !== 'all' && !categories.includes(state.artistLinksCategory)) {
    state.artistLinksCategory = 'all';
  }
  if (state.artistLinksProvider !== 'all' && !providers.includes(state.artistLinksProvider)) {
    state.artistLinksProvider = 'all';
  }
  const availabilityStates = [...new Set(links.map(artistLinkAvailability))].sort();
  if (state.artistLinksAvailability !== 'all' && !availabilityStates.includes(state.artistLinksAvailability)) {
    state.artistLinksAvailability = 'all';
  }
  category.innerHTML = `<option value="all">全部链接</option>${categories.map(value =>
    `<option value="${escHtml(value)}"${value === state.artistLinksCategory ? ' selected' : ''}>${escHtml(artistLinkCategoryLabel(value))}</option>`
  ).join('')}`;
  provider.innerHTML = `<option value="all">全部服务</option>${providers.map(value =>
    `<option value="${escHtml(value)}"${value === state.artistLinksProvider ? ' selected' : ''}>${escHtml(value)}</option>`
  ).join('')}`;
  availability.innerHTML = `<option value="all">全部状态</option>${availabilityStates.map(value =>
    `<option value="${escHtml(value)}"${value === state.artistLinksAvailability ? ' selected' : ''}>${value === 'unverified' ? '未校验' : escHtml(value)}</option>`
  ).join('')}`;
}

function filteredArtistLinks(links) {
  const query = String(state.artistLinksQuery || '').trim();
  return links.filter(link => {
    if (state.artistLinksCategory !== 'all' && link.category !== state.artistLinksCategory) return false;
    if (state.artistLinksProvider !== 'all' && artistLinkProviderKey(link) !== state.artistLinksProvider) return false;
    if (state.artistLinksAvailability !== 'all' && artistLinkAvailability(link) !== state.artistLinksAvailability) return false;
    if (!query) return true;
    return searchableTextMatches(
      query,
      link.host,
      link.provider_name,
      link.display_url,
      ...(link.sources || []).flatMap(source => [source.file_name, source.folder_name, source.label, source.context])
    );
  });
}

function artistLinkSourceFolder(source) {
  const path = String(source.file_path || '').replace(/\\/g, '/');
  const artistPath = String(state.currentArtist?.path || '').replace(/\\/g, '/').replace(/\/$/, '');
  const parent = path.includes('/') ? path.slice(0, path.lastIndexOf('/')) : '';
  if (!artistPath || parent === artistPath) return '';
  if (parent.startsWith(`${artistPath}/`)) return parent.slice(artistPath.length + 1);
  return '';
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
    const date = `${dateMatch[1]}-${dateMatch[2]}-${dateMatch[3]}`;
    const rest = (dateMatch[4] || '').trim();
    return {date, title: rest || leaf};
  }
  return {title: leaf};
}

function isCurrentFolderCloudLink(link) {
  const folder = String(state.activeFolder || '');
  return Boolean(folder && link.category === 'cloud_drive'
    && (link.sources || []).some(source => artistLinkSourceFolder(source) === folder));
}

function artistLinkSourceMarkup(source) {
  const file = source.file_name || '来源文件';
  const path = String(source.file_path || '').replace(/\\/g, '/');
  const parentDir = path.includes('/') ? path.slice(0, path.lastIndexOf('/')) : path;
  const location = source.line_number > 0 ? `第 ${source.line_number} 行` : '';
  const meta = [location, source.label].filter(Boolean).join(UI_FIELD_SEPARATOR);
  const passcode = source.passcode ? `<code>${t('提取码 {code}', {code: escHtml(source.passcode)})}</code>` : '';
  const folder = artistLinkSourceFolder(source);
  const artistId = state.currentArtist ? String(state.currentArtist.id) : '';
  const context = source.context ? `<small class="artist-link-context">${escHtml(source.context)}</small>` : '';
  return `
    <li title="${escHtml(path)}">
      <span class="artist-link-source-file">${t('文件：{name}', {name: escHtml(file)})}</span>
      <span class="artist-link-source-path">${t('路径：{name}', {name: escHtml(parentDir || path)})}</span>
      ${meta ? `<em>${escHtml(meta)}</em>` : ''}
      ${passcode}
      <button class="btn btn-ghost btn-sm" type="button" data-artist-link-source-folder="${escHtml(folder)}" data-artist-link-source-artist="${escHtml(artistId)}">定位文件夹</button>
      ${context}
    </li>
  `;
}

function artistLinkMarkup(link, index = 0) {
  const provider = artistLinkProviderKey(link);
  const passcodes = Array.isArray(link.passcodes) ? link.passcodes.filter(Boolean) : [];
  const copyWithCode = passcodes.length
    ? `<button class="btn btn-ghost btn-sm" type="button" data-artist-link-copy-code="${escHtml(`${link.url}\n提取码: ${passcodes[0]}`)}">复制链接和提取码</button>`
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
        ${passcodes.length ? `<code class="artist-link-passcode">${t('提取码 {code}', {code: escHtml(passcodes.join(' / '))})}</code>` : ''}
        <button class="btn btn-ghost btn-sm" type="button" data-artist-link-copy="${escHtml(link.url)}">复制链接</button>
        ${copyWithCode}
        <button class="btn btn-ghost btn-sm" type="button" data-artist-link-deliver="${index}">投递网盘</button>
      </div>
      <details class="artist-link-sources">
        <summary>${t('来自 {count} 个位置', {count: sourceCount})}</summary>
        <ul>${sources}</ul>
      </details>
    </article>
  `;
}

// Presentation-only state sync: the toolbar hairline in front of the link
// entries is drawn by CSS when at least one entry is visible. Mirror the two
// `hidden` flags onto the launcher so every early return stays in step.
export function syncArtistLinksLauncher() {
  const launcher = $('.artist-links-launcher');
  if (!launcher) return;
  const profile = $('#artistProfileLinksOpenBtn');
  const links = $('#artistLinksOpenBtn');
  const visible = Boolean((profile && !profile.hidden) || (links && !links.hidden));
  launcher.classList.toggle('has-visible-entry', visible);
}

function bindArtistLinksList(list) {
  if (!list || list.dataset.linksDelegated === '1') return;
  list.dataset.linksDelegated = '1';
  list.addEventListener('click', async e => {
    const target = e.target instanceof Element ? e.target : null;
    if (!target) return;

    const copyBtn = target.closest('[data-artist-link-copy]');
    if (copyBtn && (typeof list.contains !== 'function' || list.contains(copyBtn))) {
      const ok = await copyText(copyBtn.dataset.artistLinkCopy || '');
      toast(ok ? '链接已复制' : '复制失败', ok ? 'success' : 'error');
      return;
    }

    const copyCodeBtn = target.closest('[data-artist-link-copy-code]');
    if (copyCodeBtn && (typeof list.contains !== 'function' || list.contains(copyCodeBtn))) {
      const ok = await copyText(copyCodeBtn.dataset.artistLinkCopyCode || '');
      toast(ok ? '链接和提取码已复制' : '复制失败', ok ? 'success' : 'error');
      return;
    }

    const deliverBtn = target.closest('[data-artist-link-deliver]');
    if (deliverBtn && (typeof list.contains !== 'function' || list.contains(deliverBtn))) {
      if (deliverBtn.disabled) return;
      const idx = Number(deliverBtn.dataset.artistLinkDeliver);
      const link = renderedVisibleArtistLinks[idx];
      if (!link) return;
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
              ...(Number.isFinite(artistId) && artistId > 0 ? {artist_id: artistId} : {}),
              ...extra,
            };
            const res = await API.postJson('/api/netdisk/jobs', payload);
            if (res.auto_start) {
              toast('已投递到 JDownloader，任务将自动开始', 'info');
            } else {
              toast('已投递到 JDownloader 收集器，请在网盘面板或链接收集器中确认开始', 'info');
            }
            return res;
          } catch (err) {
            const alreadyForced = Boolean(extra.force);
            if (!alreadyForced && err?.status === 409 && err?.body?.existing_task_id) {
              const retry = window.confirm(t('该链接已有投递任务正在进行中，是否重新投递？'));
              if (retry) {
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
      return;
    }

    const folderBtn = target.closest('[data-artist-link-source-folder]');
    if (folderBtn && (typeof list.contains !== 'function' || list.contains(folderBtn))) {
      const artist = state.currentArtist;
      const dialog = $('#artistLinksDialog');
      if (!artist || state.mode === 'moves') return;
      if (folderBtn.dataset.artistLinkSourceArtist && Number(folderBtn.dataset.artistLinkSourceArtist) !== Number(artist.id)) return;
      const folder = folderBtn.dataset.artistLinkSourceFolder || '';
      if (!folderTreeHasPath(state.folders, folder)) {
        toast('未找到目标文件夹，无法定位', 'error');
        return;
      }
      closeArtistLinksDialog(dialog);
      selectFolder(folder);
    }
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
  const data = state.artistLinks || {links: [], documents: [], summary: {}};
  const links = Array.isArray(data.links) ? data.links : [];
  const documents = Array.isArray(data.documents) ? data.documents : [];
  const counts = data.summary || {};
  // Entry stays hidden while loading, on error, and when the artist has no
  // indexed content: the list is derived from scanned documents, so there is
  // nothing to open and no manual add path behind this dialog. When the dialog
  // is already open for this artist (e.g. reindexing in place), keep rendering
  // its loading/error/empty state so it never stays frozen on "读取中".
  const hasContent = !data.error
    && (Number(counts.cloud_drives || 0) > 0 || Number(counts.links || 0) > 0 || links.length > 0);
  opener.hidden = !hasContent;
  syncArtistLinksLauncher();
  if (!hasContent && !dialog.open) {
    renderedVisibleArtistLinks = [];
    artistLinksDialogArtistId = null;
    return;
  }
  const reindex = $('#artistLinksReindexBtn');
  const reindexBusy = isActionBusy('artist-links-reindex', state.currentArtist.id);
  if (reindex) {
    reindex.disabled = reindexBusy;
    reindex.textContent = reindexBusy ? '提取中' : '重新提取链接';
  }
  artistLinksDialogArtistId = currentArtistId;
  updateArtistLinkFilters(links);
  if (state.artistLinksLoading) {
    renderedVisibleArtistLinks = [];
    summary.textContent = '读取中';
    status.textContent = '正在读取画师说明文件与提取网盘链接';
    list.replaceChildren();
    return;
  }
  if (data.error) {
    renderedVisibleArtistLinks = [];
    summary.textContent = '读取失败';
    status.textContent = data.error;
    list.replaceChildren();
    return;
  }
  summary.textContent = t('{drives} 个网盘 \u00b7 {links} 条链接', {drives: counts.cloud_drives || 0, links: counts.links || 0});
  const errors = Number(counts.errors || 0);
  status.textContent = documents.length
    ? (errors ? t('已扫描 {count} 个文本文件（{errors} 个文件未能解析）', {count: documents.length, errors}) : t('已扫描 {count} 个文本文件', {count: documents.length}))
    : t('未找到已扫描的 .txt、.html 或 .htm 说明文件');
  const visible = filteredArtistLinks(links);
  if (!visible.length) {
    renderedVisibleArtistLinks = [];
    list.innerHTML = `<div class="artist-links-empty">${links.length ? t('没有符合当前筛选条件的链接') : t('暂无已索引链接')}</div>`;
    return;
  }
  visible.sort((left, right) => {
    const leftCurrent = isCurrentFolderCloudLink(left) ? 0 : 1;
    const rightCurrent = isCurrentFolderCloudLink(right) ? 0 : 1;
    const leftCloud = left.category === 'cloud_drive' ? 0 : 1;
    const rightCloud = right.category === 'cloud_drive' ? 0 : 1;
    return leftCurrent - rightCurrent || leftCloud - rightCloud
      || artistLinkProviderKey(left).localeCompare(artistLinkProviderKey(right));
  });
  renderedVisibleArtistLinks = visible;
  const currentFolderCount = visible.filter(isCurrentFolderCloudLink).length;
  list.innerHTML = visible.map((link, index) => {
    const heading = index === 0 && currentFolderCount
      ? `<h3 class="artist-links-group-title">${t('当前文件夹网盘 {count}', {count: currentFolderCount})}</h3>`
      : index === currentFolderCount && currentFolderCount
        ? '<h3 class="artist-links-group-title">其他链接</h3>' : '';
    return heading + artistLinkMarkup(link, index);
  }).join('');
  bindArtistLinksList(list);
}

export function bindArtistLinks() {
  bindArtistLinksDialogChrome();
  const openBtn = $('#artistLinksOpenBtn');
  const dialog = $('#artistLinksDialog');
  if (openBtn && dialog) {
    openBtn.addEventListener('click', () => {
      renderArtistLinks();
      openArtistLinksDialog(dialog.id, openBtn);
    });
    bindArtistLinksDialog(dialog);
  }
  bindArtistLinksList($('#artistLinksList'));
  const search = $('#artistLinksSearch');
  const category = $('#artistLinksCategory');
  const provider = $('#artistLinksProvider');
  const availability = $('#artistLinksAvailability');
  const reindex = $('#artistLinksReindexBtn');
  if (search) {
    const applyArtistLinksSearch = debounce(() => {
      state.artistLinksQuery = search.value;
      renderArtistLinks();
    }, 150);
    cancelPendingArtistLinksSearch = () => applyArtistLinksSearch.cancel();
    search.addEventListener('input', applyArtistLinksSearch);
  }
  if (category) {
    category.addEventListener('change', () => {
      state.artistLinksCategory = category.value;
      renderArtistLinks();
    });
  }
  if (provider) {
    provider.addEventListener('change', () => {
      state.artistLinksProvider = provider.value;
      renderArtistLinks();
    });
  }
  if (availability) {
    availability.addEventListener('change', () => {
      state.artistLinksAvailability = availability.value;
      renderArtistLinks();
    });
  }
  if (reindex) {
    reindex.addEventListener('click', async () => {
      const artist = state.currentArtist;
      if (!artist || isActionBusy('artist-links-reindex', artist.id)) return;
      const artistId = artist.id;
      const artistSeq = state.artistLoadSeq;
      setActionBusy('artist-links-reindex', artistId, true);
      renderArtistLinks();
      try {
        const result = await API.post(API.artistLinksReindexUrl(artistId));
        if (!isCurrentArtistLinkRequest(artistId, artistSeq)) return;
        await loadArtistLinks(artistId, artistSeq);
        if (!isCurrentArtistLinkRequest(artistId, artistSeq)) return;
        toast(t('链接索引完成：{count} 条', {count: result.links || 0}), 'success');
      } catch (error) {
        if (isCurrentArtistLinkRequest(artistId, artistSeq)) {
          toast(t('链接索引失败：{error}', {error: error.message || error}), 'error');
        }
      } finally {
        setActionBusy('artist-links-reindex', artistId, false);
        if (isCurrentArtistLinkRequest(artistId, artistSeq)) renderArtistLinks();
      }
    });
  }
}

export function resetArtistProfileLinks() {
  state.artistProfileLinks = null;
  state.artistProfileLinksLoading = false;
  state.artistArchivePasswords = [];
  const kind = $('#artistProfileLinkKind');
  const platform = $('#artistProfileLinkPlatform');
  const url = $('#artistProfileLinkUrl');
  const pwdInput = $('#artistArchivePasswordInput');
  if (kind) kind.value = 'social';
  if (platform) platform.value = '';
  if (url) url.value = '';
  if (pwdInput) pwdInput.value = '';
  closeArtistLinksDialog($('#artistProfileLinksDialog'));
  renderArtistProfileLinks();
}

export async function loadArtistArchivePasswords(artistId = state.currentArtist?.id) {
  if (!artistId) return [];
  try {
    const res = await API.get(`/api/artists/${encodeURIComponent(artistId)}/archive-passwords`);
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

export function renderArtistArchivePasswords() {
  const listEl = $('#artistArchivePasswordsList');
  if (!listEl) return;
  const rows = Array.isArray(state.artistArchivePasswords) ? state.artistArchivePasswords : [];
  if (!rows.length) {
    listEl.innerHTML = `<span class="health-subtitle">${escHtml(t('暂无保存的常用解压密码'))}</span>`;
    return;
  }
  listEl.innerHTML = rows.map(row => {
    const pwd = String(row?.password || '');
    const hits = Number(row?.hit_count || 0);
    return `
      <span class="artist-archive-pwd-item">
        <button type="button" class="btn btn-ghost btn-sm" data-artist-pwd-copy="${escHtml(pwd)}" title="${escHtml(t('点击复制密码'))}" data-i18n-skip>${escHtml(pwd)}${hits > 0 ? ` \u00b7 ${hits}` : ''}</button>
        <button type="button" class="btn btn-ghost btn-sm artist-archive-pwd-del" data-artist-pwd-delete="${escHtml(pwd)}" title="${escHtml(t('删除密码'))}" aria-label="${escHtml(t('删除密码'))}" data-i18n-skip>\u00d7</button>
      </span>
    `;
  }).join('');
  listEl.querySelectorAll('[data-artist-pwd-copy]')?.forEach?.(btn => {
    btn.addEventListener('click', async () => {
      const ok = await copyText(btn.dataset.artistPwdCopy || '');
      toast(ok ? t('密码已复制') : t('复制失败'), ok ? 'success' : 'error');
    });
  });
  listEl.querySelectorAll('[data-artist-pwd-delete]')?.forEach?.(btn => {
    btn.addEventListener('click', async () => {
      const artistId = state.currentArtist?.id;
      const pwd = btn.dataset.artistPwdDelete || '';
      if (!artistId || !pwd) return;
      const busyKey = `${artistId}:${pwd}`;
      if (isActionBusy('artist-archive-password-delete', busyKey)) return;
      const artistSeq = state.artistLoadSeq;
      setActionBusy('artist-archive-password-delete', busyKey, true);
      btn.disabled = true;
      try {
        const res = await API.del(`/api/artists/${encodeURIComponent(artistId)}/archive-passwords?password=${encodeURIComponent(pwd)}`);
        if (!isCurrentArtistLinkRequest(artistId, artistSeq)) return;
        state.artistArchivePasswords = Array.isArray(res?.passwords) ? res.passwords : [];
        renderArtistArchivePasswords();
        toast(t('密码已移除'), 'success');
      } catch (err) {
        if (isCurrentArtistLinkRequest(artistId, artistSeq)) {
          toast(err?.message || String(err), 'error');
        }
      } finally {
        setActionBusy('artist-archive-password-delete', busyKey, false);
        btn.disabled = false;
      }
    });
  });
}

export async function loadArtistProfileLinks(artistId = state.currentArtist?.id, artistSeq = null, signal = undefined) {
  if (!artistId || !state.currentArtist || Number(state.currentArtist.id) !== Number(artistId)) return;
  state.artistProfileLinksLoading = true;
  renderArtistProfileLinks();
  try {
    const activeSignal = resolveArtistLinksSignal(signal);
    const fetchOpts = activeSignal ? {signal: activeSignal, priority: 'low'} : {priority: 'low'};
    const profileLinks = await API.get(API.artistProfileLinksUrl(artistId), fetchOpts);
    if (!state.currentArtist || Number(state.currentArtist.id) !== Number(artistId)) return;
    if (artistSeq != null && !isCurrentRequestSeq('artistLoadSeq', artistSeq)) return;
    state.artistProfileLinks = profileLinks && typeof profileLinks === 'object'
      ? profileLinks
      : {links: [], summary: {social: 0, subscription: 0}};
  } catch (error) {
    if (isAbortError(error)) return;
    if (!state.currentArtist || Number(state.currentArtist.id) !== Number(artistId)) return;
    if (artistSeq != null && !isCurrentRequestSeq('artistLoadSeq', artistSeq)) return;
    state.artistProfileLinks = {links: [], summary: {}, error: error.message || String(error)};
  } finally {
    const currentArtistMatches = state.currentArtist && Number(state.currentArtist.id) === Number(artistId);
    const currentRequestMatches = artistSeq == null || isCurrentRequestSeq('artistLoadSeq', artistSeq);
    if (currentArtistMatches && currentRequestMatches) {
      state.artistProfileLinksLoading = false;
      renderArtistProfileLinks();
    }
  }
}

function artistProfileLinkKindLabel(kind) {
  return kind === 'subscription' ? '赞助订阅' : '社交媒体';
}

function artistProfileLinkRowMarkup(link) {
  const id = Number(link.id);
  const platform = link.platform || link.host || '未命名平台';
  return `
    <article class="artist-profile-link-row">
      <strong title="${escHtml(platform)}">${escHtml(platform)}</strong>
      <a href="${escHtml(link.url)}" target="_blank" rel="noopener noreferrer" title="${escHtml(link.url)}">${escHtml(link.url)}</a>
      <button class="btn btn-ghost btn-sm" type="button" data-artist-profile-link-delete="${id}">删除</button>
    </article>
  `;
}

function artistProfileLinkGroupMarkup(kind, links) {
  if (!links.length) return '';
  return `
    <section class="artist-profile-link-group">
      <h3>${artistProfileLinkKindLabel(kind)}</h3>
      ${links.map(artistProfileLinkRowMarkup).join('')}
    </section>
  `;
}

function bindArtistProfileLinkDeletes() {
  $$('[data-artist-profile-link-delete]').forEach(button => {
    button.addEventListener('click', async () => {
      const artist = state.currentArtist;
      const linkId = Number(button.dataset.artistProfileLinkDelete);
      if (!artist || !Number.isSafeInteger(linkId) || isActionBusy('artist-profile-link-delete', linkId)) return;
      const artistId = artist.id;
      const artistSeq = state.artistLoadSeq;
      if (!window.confirm(t('确定删除该链接？'))) return;
      if (!isCurrentArtistLinkRequest(artistId, artistSeq)) return;
      setActionBusy('artist-profile-link-delete', linkId, true);
      button.disabled = true;
      try {
        await API.del(API.artistProfileLinkUrl(artistId, linkId));
        if (!isCurrentArtistLinkRequest(artistId, artistSeq)) return;
        await loadArtistProfileLinks(artistId, artistSeq);
        if (!isCurrentArtistLinkRequest(artistId, artistSeq)) return;
        toast('主页链接已删除', 'success');
      } catch (error) {
        if (isCurrentArtistLinkRequest(artistId, artistSeq)) {
          toast(t('删除失败：{error}', {error: error.message || error}), 'error');
        }
      } finally {
        setActionBusy('artist-profile-link-delete', linkId, false);
        if (isCurrentArtistLinkRequest(artistId, artistSeq)) renderArtistProfileLinks();
      }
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
  const submit = $('#artistProfileLinksForm button[type="submit"]');
  const addBusy = isActionBusy('artist-profile-link-add', state.currentArtist.id);
  if (submit) {
    submit.disabled = addBusy;
    submit.textContent = addBusy ? '保存中' : '添加主页链接';
  }
  if (dialog.open && artistProfileLinksDialogArtistId !== Number(state.currentArtist.id)) {
    closeArtistLinksDialog(dialog);
  }
  artistProfileLinksDialogArtistId = Number(state.currentArtist.id);
  const data = state.artistProfileLinks || {links: [], summary: {social: 0, subscription: 0}};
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
  // Entry title stays fixed at the dialog name; the link count lives in the summary row.
  summary.hidden = !totalLinks;
  if (totalLinks) summary.textContent = t('{social} 个社交主页 \u00b7 {sub} 个赞助订阅', {social: counts.social || 0, sub: counts.subscription || 0});
  status.textContent = links.length ? '' : '尚未添加任何主页或订阅链接';
  const social = links.filter(link => link.kind === 'social');
  const subscription = links.filter(link => link.kind === 'subscription');
  list.innerHTML = social.length || subscription.length
    ? `${artistProfileLinkGroupMarkup('social', social)}${artistProfileLinkGroupMarkup('subscription', subscription)}`
    : '';
  bindArtistProfileLinkDeletes();
  renderArtistArchivePasswords();
}

export function bindArtistProfileLinks() {
  bindArtistLinksDialogChrome();
  const openBtn = $('#artistProfileLinksOpenBtn');
  const dialog = $('#artistProfileLinksDialog');
  if (openBtn && dialog) {
    openBtn.addEventListener('click', () => {
      openArtistLinksDialog(dialog.id, openBtn);
      if (state.currentArtist?.id) loadArtistArchivePasswords(state.currentArtist.id);
    });
    bindArtistLinksDialog(dialog);
  }
  const addPwdBtn = $('#artistArchivePasswordAddBtn');
  const addPwdInput = $('#artistArchivePasswordInput');
  const submitArtistPassword = async () => {
    const artistId = state.currentArtist?.id;
    const pwd = String(addPwdInput?.value || '').trim();
    if (!artistId) return;
    if (!pwd) {
      toast(t('请先输入解压密码'), 'warn');
      return;
    }
    if (isActionBusy('artist-archive-password-add', artistId)) return;
    const artistSeq = state.artistLoadSeq;
    setActionBusy('artist-archive-password-add', artistId, true);
    if (addPwdBtn) addPwdBtn.disabled = true;
    try {
      const res = await API.postJson(`/api/artists/${encodeURIComponent(artistId)}/archive-passwords`, { password: pwd });
      if (!isCurrentArtistLinkRequest(artistId, artistSeq)) return;
      if (addPwdInput) addPwdInput.value = '';
      state.artistArchivePasswords = Array.isArray(res?.passwords) ? res.passwords : [];
      renderArtistArchivePasswords();
      toast(t('已存入画师密码库'), 'success');
    } catch (err) {
      if (isCurrentArtistLinkRequest(artistId, artistSeq)) {
        toast(err?.message || String(err), 'error');
      }
    } finally {
      setActionBusy('artist-archive-password-add', artistId, false);
      if (addPwdBtn) addPwdBtn.disabled = false;
    }
  };
  if (addPwdBtn) addPwdBtn.addEventListener('click', submitArtistPassword);
  if (addPwdInput) {
    addPwdInput.addEventListener('keydown', e => {
      if (e.key === 'Enter') {
        e.preventDefault();
        if (e.isComposing || e.keyCode === 229) return;
        submitArtistPassword();
      }
    });
  }
  const form = $('#artistProfileLinksForm');
  if (!form) return;
  form.addEventListener('submit', async event => {
    event.preventDefault();
    const artist = state.currentArtist;
    const kind = $('#artistProfileLinkKind')?.value || 'social';
    const platform = $('#artistProfileLinkPlatform');
    const url = $('#artistProfileLinkUrl');
    if (!artist || !url || isActionBusy('artist-profile-link-add', artist.id)) return;
    const artistId = artist.id;
    const artistSeq = state.artistLoadSeq;
    setActionBusy('artist-profile-link-add', artistId, true);
    renderArtistProfileLinks();
    try {
      await API.post(API.artistProfileLinksUrl(artistId), {
        kind,
        platform: platform?.value || '',
        url: url.value,
      });
      if (!isCurrentArtistLinkRequest(artistId, artistSeq)) return;
      if (platform) platform.value = '';
      url.value = '';
      await loadArtistProfileLinks(artistId, artistSeq);
      if (!isCurrentArtistLinkRequest(artistId, artistSeq)) return;
      toast('主页链接已保存', 'success');
    } catch (error) {
      if (isCurrentArtistLinkRequest(artistId, artistSeq)) {
        toast(t('保存失败：{error}', {error: error.message || error}), 'error');
      }
    } finally {
      setActionBusy('artist-profile-link-add', artistId, false);
      if (isCurrentArtistLinkRequest(artistId, artistSeq)) renderArtistProfileLinks();
    }
  });
}
