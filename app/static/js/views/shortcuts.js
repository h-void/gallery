// Grouped keyboard shortcuts cheat-sheet modal (lazy-loaded on demand).

import { escHtml } from '../utils.js';
import { t } from '../i18n.js';
import {
  createDialogShell, openModalDialog, closeModalDialog, dialogFrameHtml,
} from '../overlays.js';

let shortcutsDialogEl = null;

export function getShortcutGroups() {
  return [
    {
      id: 'browse',
      title: t('浏览与导航'),
      items: [
        { keys: ['T'], label: t('切换浅色与墨色主题') },
        { keys: ['?'], label: t('打开快捷键速查') },
        { keys: ['Esc'], label: t('关闭当前弹层或退出编辑') },
      ],
    },
    {
      id: 'filter',
      title: t('筛选与搜索'),
      items: [
        { keys: ['/'], label: t('聚焦搜索框') },
        { keys: ['Ctrl', 'K'], label: t('快速搜索画师、角色或文件') },
        { keys: ['Ctrl', t('点击角色')], label: t('多标签组合筛选') },
      ],
    },
    {
      id: 'edit',
      title: t('多选与编辑'),
      items: [
        { keys: ['E'], label: t('进入或退出编辑多选模式') },
        { keys: ['Ctrl', 'A'], label: t('全选当前已加载作品') },
        { keys: ['Shift', t('点击')], label: t('连续范围选择') },
        { keys: ['F'], label: t('移动所选作品到文件夹') },
        { keys: ['Shift', 'D'], label: t('重复上次打包整理') },
        { keys: ['Delete'], label: t('将所选作品移入回收站') },
      ],
    },
    {
      id: 'lightbox',
      title: t('灯箱看图与视频'),
      items: [
        { keys: ['←', '→'], label: t('上一张 / 下一张（支持滚轮）') },
        { keys: ['Home', 'End'], label: t('跳到首张 / 末张') },
        { keys: ['1'], label: t('切换 1:1 原始像素') },
        { keys: ['0', '+', '-'], label: t('重置 / 放大 / 缩小') },
        { keys: ['R'], label: t('顺时针旋转 90°') },
        { keys: ['Shift', 'R'], label: t('逆时针旋转 90°') },
        { keys: ['H'], label: t('水平镜像翻转') },
        { keys: ['I', 'F'], label: t('显隐信息栏 / 切换全屏') },
        { keys: ['M'], label: t('开关详情与元数据抽屉') },
        { keys: ['T', 'D', 'S', 'C'], label: t('加角色 / 改日期 / 收藏 / 复制路径') },
        { keys: ['Space'], label: t('视频播放或暂停') },
        { keys: [',', '.'], label: t('视频暂停时逐帧步进') },
        { keys: ['Delete'], label: t('移入回收站') },
      ],
    },
    {
      id: 'compare',
      title: t('对比模式'),
      items: [
        { keys: ['1', '2', '3'], label: t('切换并排 / 卷帘 / 闪烁模式') },
        { keys: ['Space'], label: t('闪烁模式切换 A / B') },
        { keys: ['0', '+', '-'], label: t('同步缩放与重置') },
        { keys: ['←', '→'], label: t('微调卷帘分割线或切换 A / B') },
        { keys: ['Esc'], label: t('关闭对比') },
      ],
    },
  ];
}

function renderKeyCapsHtml(keys) {
  return (keys || [])
    .map(key => `<kbd class="shortcut-kbd">${escHtml(key)}</kbd>`)
    .join('<span class="sc-sep" aria-hidden="true">+</span>');
}

function renderShortcutsContent(dialog) {
  const bodyHtml = getShortcutGroups().map(group => `<section class="sc-grp" data-shortcut-group="${escHtml(group.id)}">`
    + `<h3 class="sc-title">${escHtml(group.title)}</h3><ul class="sc-list">`
    + group.items.map(item => `<li class="sc-row"><span class="sc-lbl">${escHtml(item.label)}</span>`
      + `<span class="sc-keys">${renderKeyCapsHtml(item.keys)}</span></li>`).join('')
    + `</ul></section>`).join('');

  dialog.innerHTML = dialogFrameHtml({
    titleId: 'shortcutsDialogTitle',
    title: t('快捷键速查'),
    closeId: 'shortcutsDialogCloseBtn',
    closeLabel: t('关闭快捷键速查'),
    bodyClass: 'sc-body',
    bodyHtml: `<div class="sc-grid">${bodyHtml}</div>`,
  });

  dialog.querySelector('#shortcutsDialogCloseBtn')?.addEventListener('click', closeShortcutsDialog);
}

function ensureShortcutsDialog() {
  if (shortcutsDialogEl && shortcutsDialogEl.isConnected) return shortcutsDialogEl;
  shortcutsDialogEl = createDialogShell({
    id: 'shortcutsDialog',
    className: 'artist-links-dialog shortcuts-dialog',
    titleId: 'shortcutsDialogTitle',
    onClose: () => closeModalDialog(shortcutsDialogEl),
    onInit: dialog => {
      dialog.addEventListener('keydown', e => {
        if (e.key === '?' && !e.ctrlKey && !e.metaKey && !e.altKey) {
          e.preventDefault();
          e.stopPropagation();
          closeShortcutsDialog();
        }
      });
    },
  });
  return shortcutsDialogEl;
}

export function closeShortcutsDialog() {
  closeModalDialog(shortcutsDialogEl);
}

export function openShortcutsDialog() {
  const dialog = ensureShortcutsDialog();
  if (!dialog) return null;
  if (dialog.open) {
    closeShortcutsDialog();
    return dialog;
  }
  renderShortcutsContent(dialog);
  return openModalDialog(dialog, { focusSelector: '#shortcutsDialogCloseBtn' });
}
