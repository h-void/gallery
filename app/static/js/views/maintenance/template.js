// Demand-loaded maintenance workbench and maintenance dialog markup.
// Hydrated once on first entry to maintenance mode (or `?` quick guide) by
// views/maintenance/lazy.js so cold browse boot never parses ~1,000 idle DOM nodes.

const SVG_ATTR = 'viewBox="0 0 24 24" width="16" height="16" fill="none"'
  + ' stroke="currentColor" stroke-width="2" stroke-linecap="round"';
const CLOSE_GLYPH = `<span class="btn-glyph" aria-hidden="true">`
  + `<svg ${SVG_ATTR}><path d="M6 6l12 12"></path><path d="M18 6 6 18"></path></svg></span>`;

const attr = (k, v) => (v == null || v === false ? '' : v === true ? ` ${k}` : ` ${k}="${v}"`);
const btn = (id, label, cls = 'btn-ghost', extra = '') => (
  `<button${attr('id', id)} class="btn ${cls}" type="button"${extra}>${label}</button>`
);
const toggle = (id, label, { title = '', checked = false } = {}) => (
  `<label class="maintenance-auto-toggle"${attr('title', title || null)}>`
  + `<input id="${id}" type="checkbox"${checked ? ' checked' : ''}><span>${label}</span></label>`
);
const field = (label, ctrl, cls = '') => (
  `<label class="archive-field${cls ? ` ${cls}` : ''}"><span>${label}</span>${ctrl}</label>`
);
const inp = (id, type = 'text', extra = '') => (
  `<input id="${id}" type="${type}"${extra}>`
);
const textField = (id, label, placeholder = '', { max = 500, cls = '', extra = '', type = 'text' } = {}) => (
  field(
    label,
    inp(id, type, `${attr('maxlength', max)} autocomplete="off"${attr('placeholder', placeholder || null)}${extra}`),
    cls,
  )
);
const numField = (id, label, extra = '', cls = '') => field(label, inp(id, 'number', extra), cls);
const selectOpts = items => items.map(([v, label, sel]) => (
  `<option value="${v}"${sel ? ' selected' : ''}>${label}</option>`
)).join('');
const selCtrl = (id, ariaLabel, opts, extra = '') => (
  `<select id="${id}" aria-label="${ariaLabel}"${extra}>${selectOpts(opts)}</select>`
);
const secHead = (title, sub = '', actions = '', subId = '') => (
  `<div class="maintenance-section-head"><div><div class="move-section-title">${title}</div>`
  + (sub || subId ? `<div class="health-subtitle"${attr('id', subId || null)}>${sub}</div>` : '')
  + `</div>${actions ? `<div class="maintenance-section-actions">${actions}</div>` : ''}</div>`
);
const secPanel = (cls, idAttr, body) => (
  `<section class="maintenance-section ${cls}"${idAttr ? ` ${idAttr}` : ''}>${body}</section>`
);
const detPanel = (cls, idAttr, sum, body, open = false) => (
  `<details class="maintenance-section ${cls} maintenance-advanced-detail" ${idAttr}${open ? ' open' : ''}>`
  + `<summary>${sum}</summary>${body}</details>`
);
const foldWrap = (cls, wrapId, btnId) => (
  `<div class="${cls}" id="${wrapId}" hidden>${btn(btnId, '', 'btn-ghost btn-sm')}</div>`
);
const segButtons = (dataAttr, items, { tab = false, isSwitch = false } = {}) => items.map(item => {
  const [val, label, opts = {}] = item;
  const active = opts.active ? ' active' : '';
  const roleAttr = tab ? ' role="tab"' : (isSwitch ? ' role="switch"' : '');
  const stateAttr = tab
    ? ` aria-selected="${opts.active ? 'true' : 'false'}"`
    : (isSwitch ? ' aria-checked="false"'
      : (opts.pressed !== undefined ? ` aria-pressed="${opts.pressed ? 'true' : 'false'}"` : ''));
  const badge = opts.countId ? `<span id="${opts.countId}" class="filter-count"></span>` : '';
  return `<button class="btn btn-segment${active}" type="button"${attr('id', opts.id || null)}`
    + ` ${dataAttr}="${val}"${roleAttr}${stateAttr}${attr('title', opts.title || null)}>${label}${badge}</button>`;
}).join('');

const artistCombo = ({
  cls = '', comboId = '', inputId, selectId, listboxId, labelAttr, placeholder, empty, hiddenInput = false,
}) => (
  `<div class="download-artist-combo${cls ? ` ${cls}` : ''}"${attr('id', comboId || null)}>`
  + `<input id="${inputId}" type="text" maxlength="200" autocomplete="off" role="combobox"`
  + ` aria-expanded="false" aria-controls="${listboxId}" ${labelAttr} placeholder="${placeholder}">`
  + (hiddenInput
    ? `<input id="${selectId}" type="hidden" value="">`
    : `<select id="${selectId}"${cls === 'organize-artist-combo' ? ' class="organize-artist-select"' : ''}`
      + `${labelAttr.startsWith('aria-label=') ? ` ${labelAttr}` : ''} hidden>`
      + `<option value="">${empty}</option></select>`)
  + `<ul class="download-artist-listbox" id="${listboxId}" role="listbox" ${labelAttr} hidden></ul></div>`
);

const tokenStrip = (cls, dataAttr, items) => (
  `<div class="${cls}" aria-label="可用命名变量">`
  + items.map(([tok, tip]) => (
    `<code role="button" tabindex="0" title="${tip}" ${dataAttr}="${tok}">${tok}</code>`
  )).join('') + `</div>`
);

const varsTable = (summary, rows) => (
  `<details class="template-vars-detail"><summary>${summary}</summary><div class="template-vars-table-wrap">`
  + `<table class="template-vars-table"><thead><tr><th>变量</th><th>对应含义</th><th>详细行为</th></tr></thead><tbody>`
  + rows.map(([v, m, d]) => `<tr><td><code>${v}</code></td><td><b>${m}</b></td><td>${d}</td></tr>`).join('')
  + `</tbody></table></div></details>`
);

const overviewCardsHtml = [
  ['paths', '<path d="M22 19a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h5l2 3h9a2 2 0 0 1 2 2z"></path>',
    '待确认的移动与改名', '仅歧义或冲突时需确认', 'overviewPathsHint'],
  ['organize', '<polyline points="16 3 21 3 21 8"></polyline><line x1="4" y1="20" x2="21" y2="3"></line>'
    + '<polyline points="21 16 21 21 16 21"></polyline><line x1="15" y1="15" x2="21" y2="21"></line>'
    + '<line x1="4" y1="4" x2="9" y2="9"></line>',
    '文件整理', '按画师批量改名与路径归档'],
  ['history', '<circle cx="12" cy="12" r="10"></circle><polyline points="12 6 12 12 16 14"></polyline>',
    '文件整理记录', '查看重命名与整理历史'],
  ['characters', '<path d="M20 21v-2a4 4 0 0 0-4-4H8a4 4 0 0 0-4 4v2"></path><circle cx="12" cy="7" r="4"></circle>',
    '角色特征库', '管理单角色参考图，提升智能识别准确率'],
  ['downloads', '<path d="M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4"></path>'
    + '<polyline points="7 10 12 15 17 10"></polyline><line x1="12" y1="15" x2="12" y2="3"></line>',
    '订阅下载', '按画师订阅自动下载新作品，设置命名规则'],
].map(([jump, svg, title, desc, descId]) => (
  `<button type="button" class="maintenance-overview-card" data-maintenance-jump="${jump}">`
  + `<span class="maintenance-overview-card-icon" aria-hidden="true">`
  + `<svg ${SVG_ATTR} stroke-linejoin="round">${svg}</svg></span>`
  + `<b>${title}</b><span${attr('id', descId || null)}>${desc}</span></button>`
)).join('');

const ARCHIVE_TOKENS = [
  ['{year}', '四位年份，如 2024'],
  ['{month}', '两位月份，如 03'],
  ['{date}', '日期：有具体日期为 2024-03-15，只有年月为 2024-03'],
  ['{tags}', '标签，多个用 &amp; 连接'],
  ['{artist}', '画师名'],
  ['{user}', '画师名，同 {artist}'],
  ['{userID}', '画师在来源站点的 ID'],
  ['{user_id}', '同 {userID}'],
  ['{title}', '原文件夹标题'],
  ['{folder}', '原文件夹名'],
  ['{index}', '同批顺序编号'],
  ['{id}', '条目 ID，没有则用编号'],
  ['{name}', '同 {folder}'],
  ['{ext}', '文件扩展名，如 png'],
  ['{site}', '来源站点'],
  ['{service}', '来源服务'],
  ['{task_date}', '下载任务日期'],
];

const ARCHIVE_VAR_ROWS = [
  ['{year}', '发布年份', '四位年份数字（如 2024），常用于按年建立顶层归档目录'],
  ['{month}', '发布月份', '两位月份数字（如 03、12），可与年份组合使用'],
  ['{date}', '作品日期', '作品发布时间。有具体日期为 <code>YYYY-MM-DD</code>，仅有年月自动为 <code>YYYY-MM</code>'],
  ['{tags}', '作品标签', '作品打上的分类标签（多个标签以 &amp; 连接），未打标则为空'],
  ['{folder}', '原文件夹名', '整理前的原始子文件夹名称，用于在重命名中保留旧目录名'],
  ['{user}', '画师名称', '画师在库中的展示名称（等同于 <code>{artist}</code>）'],
  ['{title}', '作品标题', '作品标题文本，包含的非法路径字符会自动替换为安全下划线'],
  ['{userID}', '画师 ID', '画师在源站或本地库中的作者标识（等同于 <code>{user_id}</code>）'],
  ['{id}', '记录 ID', '作品或整理条目在数据库中的唯一识别编号'],
  ['{service}', '来源服务', '作品关联的发布平台名称（如 fanbox、patreon、fantia）'],
  ['{site}', '来源站点', '数据来源镜像或源站名称（如 kemono、coomer）'],
];

const DOWNLOAD_TOKENS = [
  ['{user}', '画师名称，如 阿戈魔AGM'],
  ['{userID}', '画师在源站的用户 ID，如 123456'],
  ['{user_id}', '画师在源站的用户 ID（同 {userID}）'],
  ['{date}', '作品发布日期：有具体日期为 2024-03-15，只有年月为 2024-03'],
  ['{title}', '作品或帖子标题'],
  ['{id}', '作品在源站的帖子 ID，如 98765432'],
  ['{name}', '附件原始文件名（含后缀则保持原名）'],
  ['{index}', '同篇作品内图片顺序编号，从 0 开始递增'],
  ['{ext}', '文件扩展名，如 png、jpg、zip'],
  ['{service}', '来源服务平台，如 fanbox、patreon、fantia'],
  ['{site}', '来源站点域名，如 kemono、coomer'],
];

const DOWNLOAD_VAR_ROWS = [
  ['{user}', '画师名', '画师在源站的展示名称（等同于 <code>{artist}</code>）'],
  ['{userID}', '画师源站 ID', '画师在源平台的唯一数字或文本 ID（等同于 <code>{user_id}</code>）'],
  ['{date}', '作品发布日期', '源站发布时间。有具体日期为 <code>YYYY-MM-DD</code>，仅有年月自动为 <code>YYYY-MM</code>'],
  ['{year}', '发布年份', '作品发布的四位年份数字（例如 2024）'],
  ['{month}', '发布月份', '作品发布的两位月份数字（例如 03、12）'],
  ['{title}', '帖子标题', '作品在源站的标题内容。非法文件名符号会自动替换为安全下划线'],
  ['{id}', '帖子 ID', '本篇作品在源站的唯一帖子 ID'],
  ['{index}', '图片序号', '同篇作品内多张插画的递增顺序编号，从 <code>0</code> 开始递增（避免多图同名覆盖）'],
  ['{name}', '附件原名', '创作者上传压缩包、PSD、视频等附件时的原始文件名（若自带后缀会保留）'],
  ['{ext}', '文件扩展名', '文件的格式后缀（如 png、jpg、zip 等，不带点）'],
  ['{service}', '平台服务名', '作品原始赞助平台名称（如 fanbox、patreon、fantia、afdian）'],
  ['{site}', '抓取源站名', '数据抓取镜像源站点（如 kemono、coomer）'],
];

const OVERVIEW_VIEW = secPanel(
  'health-panel',
  'id="healthPanel"',
  secHead(
    '状态总览',
    '数据库健康 &#183; 备份 &#183; 扫描 &#183; 查重',
    btn('manualBackupBtn', '立即备份数据库', 'btn-ops')
      + '<span id="backupResult"></span>'
      + btn('dimensionBackfillBtn', '补全媒体尺寸', 'btn-ops', ' title="补全图片和视频的显示尺寸"')
      + '<span id="dimensionBackfillResult" aria-live="polite"></span>',
  )
  + '<div class="health-grid" id="healthGrid">'
  + '<div class="maintenance-card status-card status-muted move-empty small">等待读取健康状态</div></div>',
) + secPanel(
  'maintenance-advanced-collapsible ml-runtime-detail',
  'id="mlRuntimePanel"',
  '<details><summary><span class="ml-runtime-summary-title">模型与推理</span>'
  + '<span class="ml-runtime-summary-status" id="mlRuntimeSummaryStatus">等待读取</span></summary>'
  + '<div class="maintenance-advanced-body">'
  + '<div class="maintenance-advanced-form-row"><label for="mlDownloadSourceSelect">下载源</label>'
  + `<select id="mlDownloadSourceSelect">${selectOpts([['official', '官方源'], ['china', '国内镜像']])}</select>`
  + '<span class="maintenance-advanced-hint">切换后仅影响下一次下载/重试</span></div>'
  + '<div class="maintenance-advanced-form-row">'
  + btn('mlRuntimeRetryBtn', '重试准备', 'btn-ops', ' disabled')
  + '<span class="ml-runtime-inline-status" id="mlRuntimeInlineStatus" role="status"></span></div>'
  + '<details class="maintenance-advanced-detail"><summary>高级信息</summary>'
  + '<span class="maintenance-advanced-hint">字符识别模型与 NVIDIA CUDA 运行时会在服务启动后后台自动准备</span>'
  + '<div class="ml-runtime-status" id="mlRuntimeStatus">'
  + '<div class="status-muted small">等待读取运行状态</div></div></details></div></details>',
) + secPanel(
  'maintenance-overview-actions',
  'id="overviewActionsPanel"',
  secHead('快捷操作指引') + `<div class="maintenance-overview-cards" id="overviewActionCards">${overviewCardsHtml}</div>`,
) + secPanel(
  'display-preference-panel',
  'id="displayPreferencePanel"',
  secHead(
    '显示偏好',
    '外观主题与卡片显示比例，仅保存在当前浏览器',
    selCtrl('themeModeSelect', '外观主题', [
      ['light', '浅色（暖米纸）'], ['dark', '深色（乌木夜色）'], ['auto', '跟随系统'],
    ], ' title="外观主题：浅色 / 深色 / 跟随系统"')
    + selCtrl('cardRatioSelect', '卡片比例', [
      ['4x3', '4:3 完整'], ['3x4', '3:4 竖版'],
    ], ' title="4:3 完整显示不裁切；3:4 竖版裁切填满"'),
  ),
);

const PATHS_VIEW = secPanel(
  'maintenance-actions',
  '',
  secHead('待处理事项', '仅需确认歧义或冲突的路径')
  + '<div class="move-summary">'
  + [
      ['', 'movePendingCount', '待确认'],
      [' metric-info', 'moveWaitingHashCount', '系统处理中'],
      [' metric-ok', 'movePreviewCount', '已自动确认'],
    ].map(([c, id, label]) => (
      `<div class="maintenance-card action-card metric-card${c}"><strong id="${id}">0</strong><span>${label}</span></div>`
    )).join('')
  + '</div>',
) + secPanel(
  'maintenance-workbench',
  '',
  secHead('路径核对', '仅展示需手动确认的歧义项', btn('moveAutoResolveBtn', '一键自动确认安全项', 'btn-ops'))
  + '<div class="paths-quick-legend" id="pathsQuickLegend">'
  + '<span class="paths-legend-item"><i class="paths-legend-dot ok"></i><b>同画师相同文件</b> 系统已归类，可一键确认或按画师批量确认</span>'
  + '<span class="paths-legend-item"><i class="paths-legend-dot warn"></i><b>跨画师相同文件</b> 需人工核对，可「确认同一文件」或「保留为独立文件」</span>'
  + '</div><div class="hash-status maintenance-command-strip"><div><span class="hash-label">相同文件检查</span>'
  + '<span id="hashStatusText">等待检查</span></div></div>'
  + '<div class="move-group-list" id="moveCandidateGroupList"></div>'
  + foldWrap('move-groups-fold-wrap', 'moveCandidateGroupsFoldWrap', 'moveCandidateGroupsFoldBtn')
  + '<div class="move-list" id="moveCandidateList"></div>',
) + secPanel(
  'move-history-panel',
  'id="moveHistoryPanel"',
  secHead('历史自动确认记录', '系统此前已自动确认并迁移的路径记录')
  + '<div class="move-history"><div class="move-history-list" id="moveHistoryList"></div>'
  + '<div class="move-history-more" id="moveHistoryMore"></div></div>',
) + detPanel(
  'stack-manage-panel',
  'id="stackManagePanel"',
  '相似与差分管理',
  secHead(
    '相似查重与差分堆栈',
    '展开面板或点击操作以检测视觉相似与差分作品',
    btn('phashBackfillBtn', '感知哈希回填', 'btn-ops', ' title="为图片补算感知哈希索引"')
      + btn('stacksAutoGroupBtn', '自动发现相似族', 'btn-ops', ' title="按当前画师自动发现相似图与差分族"')
      + btn('stacksRefreshBtn', '刷新列表'),
    'stacksPhashSummary',
  ) + '<div class="stacks-manage-list" id="stacksManageList"><div class="move-empty small">点击刷新或自动发现以查看分组</div></div>',
);

const chevSvg = d => `<span class="btn-glyph" aria-hidden="true"><svg viewBox="0 0 24 24" width="14" height="14"`
  + ` fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round"><path d="${d}"/></svg></span>`;

const ORGANIZE_VIEW = '<div class="maintenance-tools-dock"><div class="organize-scope organize-scope-artist">'
  + '<div class="organize-scope-head">'
  + '<div class="organize-scope-title">当前画师<span class="organize-scope-artist" id="organizeScopeArtist">未选择画师</span></div>'
  + '<div class="organize-artist-switcher">'
  + btn('organizeArtistPrevBtn', chevSvg('M15 18l-6-6 6-6'), 'btn-ghost btn-icon', ' title="上一个画师" aria-label="上一个画师"')
  + artistCombo({
    cls: 'organize-artist-combo', comboId: 'organizeArtistCombo', inputId: 'organizeArtistInput',
    selectId: 'organizeArtistSelect', listboxId: 'organizeArtistListbox', labelAttr: 'aria-label="切换画师"',
    placeholder: '搜索或切换画师', empty: '选择画师...',
  })
  + btn('organizeArtistNextBtn', chevSvg('M9 18l6-6-6-6'), 'btn-ghost btn-icon', ' title="下一个画师" aria-label="下一个画师"')
  + '</div></div>'
  + detPanel(
    'artist-folder-move-panel',
    'id="artistFolderMovePanel"',
    '移动画师文件夹',
    '<form class="artist-folder-move-form" id="artistFolderMoveForm">'
    + '<label class="artist-folder-move-source"><span>当前位置</span><output id="artistFolderMoveSource">选择画师</output></label>'
    + '<label><span>移到</span><select id="artistFolderMoveRoot" aria-label="目标媒体目录"></select></label>'
    + '<label><span>父目录</span><div class="artist-folder-move-destination"><output id="artistFolderMoveParent">根目录</output>'
    + btn('artistFolderMoveBrowseBtn', '选择目录') + '</div></label>'
    + '<label><span>文件夹名</span>' + inp('artistFolderMoveDestination', 'text', ' maxlength="500" autocomplete="off" placeholder="画师文件夹名"') + '</label>'
    + '<label><span>移动后的位置</span><output id="artistFolderMoveTarget"></output></label>'
    + '<div class="artist-folder-move-actions">'
    + btn('artistFolderMovePreviewBtn', '预览')
    + btn('artistFolderMoveExecuteBtn', '移动文件夹', 'btn-danger', ' disabled')
    + '</div></form><div class="artist-folder-move-result" id="artistFolderMoveResult"></div>',
  )
  + detPanel(
    'archive-workbench-panel',
    'id="archiveWorkbenchPanel"',
    '文件夹整理',
    '<div class="archive-plan-head"><div><div class="operation-log-title">待整理的文件夹</div>'
    + '<div class="archive-plan-summary" id="archivePlanSummary" aria-live="polite">选择画师后读取整理项</div></div>'
    + '<div class="archive-plan-actions">'
    + btn('archivePlansRefreshBtn', '刷新整理项', 'btn-ghost', ' title="重新读取子文件夹并生成预览"')
    + btn('archivePlansConfirmAllBtn', '全部确认', 'btn-ghost', ' title="一键确认所有待整理项"')
    + btn('archivePlansDryRunBtn', '检查是否可执行', 'btn-ghost', ' title="模拟运行，不修改磁盘"')
    + btn('archivePlansExecuteBtn', '开始整理', 'btn-danger', ' title="执行【已确认】项的改名与移动"')
    + '</div></div>'
    + '<div class="archive-preview-summary" id="archivePreviewSummary" aria-live="polite"></div>'
    + '<div class="archive-plan-tools" id="archivePlanTools" hidden>'
    + '<div class="segment-group" id="archivePlanFilterTags" role="group" aria-label="整理项筛选">'
    + segButtons('data-archive-plan-filter', [
      ['all', '全部', { active: true, pressed: true, countId: 'archivePlanCountAll' }],
      ['ready', '待确认', { pressed: false, countId: 'archivePlanCountReady' }],
      ['attention', '需处理', { pressed: false, countId: 'archivePlanCountAttention' }],
      ['confirmed', '已确认', { pressed: false, countId: 'archivePlanCountConfirmed' }],
    ])
    + '</div>' + inp('archivePlanSearch', 'search', ' placeholder="筛选待整理文件夹" autocomplete="off" aria-label="筛选待整理文件夹"')
    + '</div><div class="archive-plan-list" id="archivePlanList"></div>'
    + foldWrap('archive-plans-fold-wrap', 'archivePlansFoldWrap', 'archivePlansFoldBtn')
    + '<details class="archive-advanced-tools maintenance-advanced-detail" id="archiveAdvancedTools">'
    + '<summary>高级选项与规则设置</summary><div class="archive-advanced-body">'
    + '<div class="archive-advanced-runall"><div class="maintenance-runall-scope"><b>全库整理</b>'
    + '<span class="health-subtitle">跨所有画师重新检查并执行安全整理项</span></div>'
    + btn('folderRenameRunAllBtn', '立即整理全部', 'btn-danger', ' title="重新检查并执行所有画师的安全整理项"') + '</div>'
    + '<div class="archive-rule-editor">'
    + textField('archiveTemplateInput', '命名规则', '{year}/{date} {tags}', { cls: 'archive-template-field' })
    + field('冲突处理', selCtrl('archiveCollisionSelect', '目标冲突处理', [
      ['suffix', '自动编号'], ['merge', '合并同名文件夹'], ['reject', '跳过冲突'],
    ]))
    + '<div class="archive-rule-actions">'
    + btn('archiveProfileSaveBtn', '保存规则', 'btn-primary')
    + btn('archivePlansApplyBtn', '更新整理项', 'btn-soft-primary', ' title="应用 Default 规则到未锁定项"')
    + btn('archivePlansPreviewBtn', '预览目标', 'btn-ghost', ' title="预览目标路径及冲突"')
    + '</div></div>'
    + '<p class="archive-rule-hint">规则在画师目录下生成目标文件夹：{year}/{date} 会先建年份子目录。{date} 有具体日期时为「年-月-日」，只有年月时为「年-月」。变量可点击插入，悬停查看含义。</p>'
    + '<div class="archive-rule-status" id="archiveRuleStatus"></div>'
    + tokenStrip('archive-token-strip', 'data-insert-token', ARCHIVE_TOKENS)
    + '<div class="archive-template-guide">'
    + '<div><b>规则作用</b>：在画师目录下自动创建规范的归档子文件夹（如 <code>{year}/{date} {tags}/</code>），并移动未冲突的已打标文件。</div>'
    + '<div class="archive-template-guide-desc">常用分类变量：<code>{year}</code> 发布年份 &#183; <code>{month}</code> 发布月份 &#183; <code>{date}</code> 发布日期 &#183; <code>{tags}</code> 作品标签 &#183; <code>{folder}</code> 原文件夹名 &#183; <code>{user}</code> 画师名 &#183; <code>{title}</code> 作品标题</div>'
    + varsTable('查看文件夹整理变量详细说明', ARCHIVE_VAR_ROWS)
    + '</div></div></details>',
  )
  + '</div></div><div class="organize-safety-primitives-root" id="organizeSafetyPrimitivesRoot"></div>';

const CHARACTERS_VIEW = detPanel(
  'character-library-panel',
  'id="characterLibraryPanel"',
  '角色库',
  secHead(
    '角色特征库',
    '管理角色与参考图，提升识别准确率',
    selCtrl('characterImportScopeSelect', '导入范围', [['artist', '当前画师'], ['all', '全库']])
      + btn('characterImportBtn', '导入角色', 'btn-ops', ' title="把单角色作品导入为参考图"')
      + btn('characterRebuildIndexBtn', '刷新角色参考', 'btn-ops'),
  )
  + '<div class="character-library-summary" id="characterLibrarySummary">角色库读取中</div>'
  + '<div class="character-import-job-container" id="characterImportJobContainer"></div>'
  + '<div class="character-library-toolbar"><div class="character-library-search">'
  + inp('characterLibrarySearchInput', 'search', ' placeholder="搜索角色" autocomplete="off" aria-label="搜索角色库"')
  + btn('characterLibrarySearchClearBtn', CLOSE_GLYPH, 'btn-ghost btn-icon', ' aria-label="清空搜索" title="清空搜索" hidden')
  + '</div><select id="characterLibrarySeriesFilter" aria-label="所属作品筛选"><option value="">全部作品</option></select></div>'
  + '<div class="character-library-views" id="characterLibraryViews" role="tablist" aria-label="角色库视图">'
  + segButtons('data-character-library-view', [['characters', '已建角色', { active: true }], ['references', '参考图']], { tab: true })
  + '</div><div class="character-library-grid" id="characterLibraryGrid">'
  + '<div class="character-library-column" data-character-library-panel="characters">'
  + '<div class="character-library-column-head"><div class="operation-log-title">已建角色</div>'
  + '<div class="character-library-column-head-actions">'
  + btn('characterUnverifiedFilterBtn', '待复核', 'btn-ghost', ' aria-pressed="false" title="仅显示有待复核参考图的角色"')
  + btn('characterCreateBtn', '新建角色') + '</div></div>'
  + '<div class="character-create-box" id="characterCreateBox" hidden>'
  + inp('characterCreateInput', 'text', ' placeholder="输入角色名称" maxlength="100" autocomplete="off" aria-label="新建角色名称"')
  + inp('characterCreateSeriesInput', 'text', ' placeholder="所属作品（可选）" maxlength="120" autocomplete="off" aria-label="新建角色所属作品"')
  + btn('characterCreateConfirmBtn', '确定', 'btn-ops') + btn('characterCreateCancelBtn', '取消') + '</div>'
  + '<div class="character-list" id="characterList"></div></div>'
  + '<div class="character-library-column" data-character-library-panel="references">'
  + '<div class="character-library-column-head"><div><div class="operation-log-title">参考图</div>'
  + '<div class="character-card-created" id="characterLibrarySelectedMeta"></div></div>'
  + '<div class="character-library-column-head-actions">'
  + btn('characterEditBtn', '编辑信息', 'btn-ghost', ' title="修改角色名称或所属作品"')
  + btn('characterDiscoverCandidatesBtn', '发现候选图', 'btn-ghost', ' title="从该角色的作品与相似未标图中发现候选参考图"')
  + btn('characterReferenceUploadBtn', '添加照片', 'btn-ghost', ' title="从本机选一张照片作为该角色的参考图"')
  + btn('characterLibraryBackBtn', '返回角色', 'btn-ghost character-library-back') + '</div></div>'
  + '<div class="character-create-box character-edit-box" id="characterEditBox" hidden>'
  + inp('characterEditNameInput', 'text', ' placeholder="角色名称" maxlength="100" autocomplete="off" aria-label="编辑角色名称"')
  + inp('characterEditSeriesInput', 'text', ' placeholder="所属作品（可选）" maxlength="120" autocomplete="off" aria-label="编辑所属作品"')
  + btn('characterEditSaveBtn', '保存', 'btn-ops') + btn('characterEditCancelBtn', '取消') + '</div>'
  + '<input type="file" id="characterReferenceUploadInput" accept="image/*" hidden>'
  + '<div class="character-reference-list" id="characterReferenceList"></div></div></div>',
  true,
) + detPanel(
  'character-cluster-panel',
  'id="characterClusterPanel"',
  '角色聚类发现',
  secHead(
    '未整理作品聚类复核',
    '按视觉特征归拢未打标角色并批量入库',
    artistCombo({
      cls: 'character-cluster-artist-combo', comboId: 'characterClusterArtistCombo',
      inputId: 'characterClusterArtistInput', selectId: 'characterClusterArtistSelect',
      listboxId: 'characterClusterArtistListbox', labelAttr: 'aria-label="聚类画师"',
      placeholder: '搜索或选择画师', empty: '选择画师',
    })
    + btn('characterClusterDiscoverBtn', '发现角色簇', 'btn-ops')
    + btn('characterClusterNextBatchBtn', '下一批', 'btn-ghost', ' hidden')
    + btn('characterClusterCommitAllBtn', '提交已填簇', 'btn-primary', ' hidden'),
  )
  + '<div class="character-cluster-summary" id="characterClusterSummary">选择画师后点击「发现角色簇」开始分析</div>'
  + '<div class="character-cluster-prefilter" id="characterClusterPrefilter" hidden></div>'
  + '<div class="character-cluster-list" id="characterClusterList"></div>'
  + foldWrap('character-clusters-fold-wrap', 'characterClustersFoldWrap', 'characterClustersFoldBtn'),
  true,
) + detPanel(
  'ai-pipeline-panel',
  'id="aiPipelinePanel"',
  'AI 预嵌入、冷却与 WD14 标注',
  secHead('AI 推理与缓存控制', 'CCIP 独立缓存库预嵌入、UNKNOWN 冷却记忆与单槽互斥 WD14 自动标注', btn('aiPipelineRefreshBtn', '刷新状态'))
  + '<div class="ai-pipeline-grid">'
  + '<div class="maintenance-card ai-pipeline-card"><div class="ai-pipeline-card-head"><b>CCIP 向量预嵌入</b>'
  + btn('ccipPreembedBtn', '预嵌入一批', 'btn-ops btn-sm') + '</div>'
  + '<div class="health-subtitle" id="ccipEmbeddingsSummary">展开以读取预嵌入进度</div>'
  + '<div class="ai-progress-track"><div class="ai-progress-fill" id="ccipEmbeddingsFill"></div></div></div>'
  + '<div class="maintenance-card ai-pipeline-card"><div class="ai-pipeline-card-head"><b>UNKNOWN 聚类冷却</b>'
  + btn('clusterCooldownClearBtn', '清空冷却', 'btn-ghost btn-sm') + '</div>'
  + '<div class="health-subtitle" id="clusterCooldownsSummary">展开以读取冷却计数</div></div>'
  + '<div class="maintenance-card ai-pipeline-card ai-pipeline-wd14-card"><div class="ai-pipeline-card-head"><b>WD14 单槽通用标注</b>'
  + '<div class="ai-pipeline-wd14-actions">'
  + btn('wd14SaveSettingsBtn', '保存设置', 'btn-primary btn-sm')
  + btn('wd14TagBatchBtn', '批量打标', 'btn-ops btn-sm')
  + '</div></div><div class="health-subtitle" id="wd14StatusSummary">展开以读取 WD14 状态</div>'
  + '<div class="ai-wd14-form-row">'
  + toggle('wd14EnabledToggle', '启用 WD14 标注', { title: '开启后允许使用单槽互斥 WD14 模型写入只读自动标签与分级' })
  + numField('wd14GeneralThreshold', '通用阈值', ' min="0.05" max="0.99" step="0.05" value="0.35"', 'ai-threshold-field')
  + numField('wd14CharacterThreshold', '角色阈值', ' min="0.05" max="0.99" step="0.05" value="0.85"', 'ai-threshold-field')
  + '</div></div></div>',
);

const DOWNLOADS_VIEW = secPanel(
  'download-action-panel',
  'id="downloadActionPanel"',
  secHead(
    '立即操作',
    '检查只更新缺失列表，同步还会下载新作品',
    btn('downloadCheckBtn', '检查缺失', 'btn-ghost', ' title="只发现新作品并重算每天的缺失，不下载文件"')
      + btn('downloadReconcileBtn', '核对本地', 'btn-ghost', ' title="只读取本地目录与账本，重算每篇作品的状态，不访问源站也不下载"')
      + btn('downloadSyncBtn', '立即同步全部', 'btn-ops')
      + '<span id="downloadSyncStatus" role="status"></span>',
  ),
) + detPanel(
  'download-subscription-panel',
  'id="downloadSubscriptionPanel"',
  '画师订阅',
  secHead('画师订阅', '粘贴画师主页链接，绑定画师目录后开始下载', '<span id="downloadSubscriptionCount" class="health-subtitle"></span>')
  + '<form class="download-subscription-form" id="downloadSubscriptionForm">'
  + textField('downloadSubscriptionUrl', '作者主页链接', '', { cls: 'download-subscription-url' })
  + '<div class="archive-field download-subscription-artist"><span id="downloadSubscriptionArtistLabel">绑定画师文件夹</span>'
  + artistCombo({
    inputId: 'downloadSubscriptionArtistInput', selectId: 'downloadSubscriptionArtistSelect',
    listboxId: 'downloadSubscriptionArtistListbox', labelAttr: 'aria-labelledby="downloadSubscriptionArtistLabel"',
    placeholder: '输入名字搜索画师，没有匹配时按该名字新建目录', hiddenInput: true,
  })
  + '</div><div class="archive-field download-subscription-folder" id="downloadSubscriptionFolderField">'
  + '<span id="downloadSubscriptionFolderLabel">新建位置</span><div class="download-subscription-folder-row">'
  + '<select id="downloadSubscriptionRoot" aria-label="媒体根目录"></select>'
  + btn('downloadSubscriptionFolderBrowseBtn', '选择目录')
  + '<output id="downloadSubscriptionFolderParent">根目录</output></div></div>'
  + field('起始日期', inp('downloadSubscriptionSince', 'date'))
  + '<div class="download-subscription-actions"><button class="btn btn-primary" type="submit">添加订阅</button>'
  + '<div class="download-subscription-status" id="downloadSubscriptionStatus" role="status"></div></div></form>'
  + '<div class="download-subscription-head" id="downloadSubscriptionHead">'
  + '<div class="download-subscription-tags segment-group" id="downloadSubscriptionTags" role="group" aria-label="订阅状态">'
  + segButtons('data-download-subscription-filter', [
    ['all', '全部', { active: true, pressed: true, countId: 'downloadSubscriptionCountAll' }],
    ['missing', '有缺失', { pressed: false, countId: 'downloadSubscriptionCountMissing' }],
    ['complete', '已下齐', { pressed: false, countId: 'downloadSubscriptionCountComplete' }],
    ['disabled', '已停用', { pressed: false, countId: 'downloadSubscriptionCountDisabled' }],
  ])
  + '</div><div class="download-subscription-head-tools">'
  + inp('downloadSubscriptionSearch', 'search', ' placeholder="搜索已订阅画师或作者 ID" autocomplete="off" aria-label="搜索已订阅画师"')
  + btn('downloadSubscriptionCalendarsBtn', '展开日历', 'btn-ghost btn-sm', ' aria-expanded="false" hidden')
  + '</div></div><div class="download-subscription-list" id="downloadSubscriptionList"></div>'
  + foldWrap('download-subscriptions-fold-wrap', 'downloadSubscriptionsFoldWrap', 'downloadSubscriptionsFoldBtn'),
  true,
) + detPanel(
  'download-works-panel',
  'id="downloadWorksPanel"',
  '全部作品',
  secHead('全部作品', '跨订阅列出所有已发现的作品，勾选后手动下载', '<span id="downloadWorksCount" class="health-subtitle"></span>')
  + '<div class="download-works-filters">'
  + textField('downloadWorksSearch', '搜索', '标题或作品 ID', { max: 200 })
  + '<div class="archive-field download-works-artist-field"><span id="downloadWorksArtistLabel">画师</span>'
  + artistCombo({
    comboId: 'downloadWorksArtistCombo', inputId: 'downloadWorksArtistInput',
    selectId: 'downloadWorksArtist', listboxId: 'downloadWorksArtistListbox',
    labelAttr: 'aria-labelledby="downloadWorksArtistLabel"', placeholder: '全部画师（输入搜索）', hiddenInput: true,
  })
  + '</div>' + field('日期', inp('downloadWorksDay', 'date', ' aria-label="日期"'))
  + field('状态', selCtrl('downloadWorksState', '状态', [
    ['missing', '只看缺失'], ['', '全部作品', true], ['external', '有网盘'], ['completed', '已下齐'],
  ]))
  + '</div><div class="download-works-actions">'
  + toggle('downloadWorksSelectAll', '全选当前筛选', { title: '当前筛选下的全部作品，不只是这一屏' })
  + btn('downloadWorksClearBtn', '清空选择') + btn('downloadWorksDownloadBtn', '下载所选', 'btn-ops')
  + btn('downloadWorksNetdiskBtn', '投递网盘', 'btn-ops', ' title="将所选作品的网盘链接批量投递至下载器"')
  + '<span id="downloadWorksSelection" class="health-subtitle" role="status"></span></div>'
  + '<div class="download-works-list" id="downloadWorksList"></div>',
  true,
) + detPanel(
  'download-settings-panel',
  'id="downloadSettingsPanel"',
  '订阅下载设置',
  secHead(
    '订阅下载设置',
    '按画师订阅发现新作品并下载到画师目录',
    btn('downloadSettingsSaveBtn', '保存设置', 'btn-primary') + '<span id="downloadSettingsStatus" role="status"></span>',
  )
  + '<div class="download-toggle-row">'
  + toggle('downloadEnabledToggle', '启用订阅下载', { title: '开启后按检查间隔自动检查订阅并下载新作品' })
  + toggle('downloadJdownloaderToggle', '自动投递网盘至 JDownloader', { title: '新发现的网盘链接自动创建下载任务；旧链接需手动投递' })
  + toggle('downloadAutoIngestToggle', '下载后自动入库', { title: '开启后下载完成的文件会自动登记入库' })
  + '</div><div class="download-option-row">'
  + field('检查间隔', selCtrl('downloadIntervalSelect', '检查间隔', [
    ['1', '1 小时'], ['3', '3 小时'], ['6', '6 小时'], ['12', '12 小时'], ['24', '24 小时'],
  ]), 'download-interval-field')
  + '<div class="archive-field download-type-field"><span id="downloadTypeLabel">下载文件类型</span>'
  + '<div class="download-type-segments segment-group" role="group" aria-labelledby="downloadTypeLabel">'
  + segButtons('data-download-type', [
    ['images', '图片'], ['videos', '视频'], ['audio', '音频'],
    ['archives', '压缩包', { title: '压缩包按原样下载，不解压' }],
    ['others', '其他文件', { title: '源文件与文档等其他附件，如 psd、clip、pdf、txt' }],
    ['content', '正文', { title: '保存帖子正文为文本文件' }],
    ['links', '外链', { title: '提取帖子外链为链接文本文件' }],
  ], { isSwitch: true })
  + '</div></div></div>',
) + detPanel(
  'netdisk-panel',
  'id="netdiskPanel"',
  '网盘下载',
  secHead(
    '网盘下载',
    '通过本地连接脚本把作品里的网盘链接交给 JDownloader；Gallery 不接管任何网盘账号',
    '<span id="netdiskStatusText" class="health-subtitle netdisk-status" role="status" data-netdisk-state="unconfigured">未配置</span>'
    + '<span id="netdiskDirtyBadge" class="health-subtitle" hidden>未保存</span>',
  )
  + '<div class="download-toggle-row">'
  + toggle('netdiskEnabledToggle', '网盘下载', { title: '开启后接受新任务；关闭后不新建、解析或启动任务，也不执行自动入库。已投递的任务会继续下载' })
  + toggle('netdiskAutoStartToggle', '自动开始', { title: '新任务完成解析和 Gallery 校验后自动提交到下载列表；关闭则停在待开始，不受 JDownloader 自己的全局自动确认策略绕过' })
  + toggle('netdiskAutoImportToggle', '下载后入库', { title: '能力检查通过后允许开启；仅导入该任务已验证清单，部分失败或清单不完整则等用户处理' })
  + toggle('netdiskCleanupAfterImportToggle', '入库后清理', { title: '能力检查通过后允许开启；入库成功后删除暂存文件并从下载器移除已完成任务' })
  + '</div><div class="netdisk-field-row">'
  + textField('netdiskStagingDirInput', '暂存目录', '留空自动使用根目录下的 .staging 目录', { extra: ' spellcheck="false"' })
  + textField('netdiskImportDirInput', '入库目录', '留空则使用任务自己的目标目录', { extra: ' spellcheck="false"' })
  + '</div><div class="netdisk-field-row">'
  + numField('netdiskIntervalInput', '检查间隔（秒）', ' min="5" max="300" step="1" inputmode="numeric"', 'netdisk-number-field')
  + numField('netdiskReserveInput', '保留空间（GiB）', ' min="1" step="1" inputmode="numeric"', 'netdisk-number-field')
  + '</div><div class="netdisk-actions">'
  + btn('netdiskSaveBtn', '保存', 'btn-primary') + btn('netdiskTestBtn', '测试连接')
  + btn('netdiskPathCheckBtn', '检查目录') + btn('netdiskScriptBtn', '连接脚本')
  + btn('netdiskResetPairingBtn', '重置配对') + btn('netdiskConnectBtn', '重新连接', 'btn-primary', ' hidden')
  + btn('netdiskDisconnectBtn', '断开连接', 'btn-ghost', ' title="彻底断开连接；已投递的任务会继续下载"')
  + '</div><div class="netdisk-script-box" id="netdiskScriptBox" hidden><div class="netdisk-script-header">'
  + '<div class="health-subtitle" id="netdiskScriptHint"></div>' + btn('netdiskScriptCopyBtn', '复制脚本', 'btn-ghost btn-sm')
  + '</div><pre class="netdisk-script-text" id="netdiskScriptText"></pre></div>'
  + '<div class="netdisk-dispatch-section" id="netdiskDispatchSection"><div class="netdisk-dispatch-bar" id="netdiskDispatchBar">'
  + textField('netdiskDispatchInput', '手动投递作品', '输入作品 ID 或 Kemono 链接', { cls: 'netdisk-dispatch-input-wrap', extra: ' spellcheck="false"' })
  + btn('netdiskDispatchResolveBtn', '解析作品') + btn('netdiskDispatchSubmitBtn', '投递到下载器', 'btn-primary', ' disabled')
  + '</div><div class="netdisk-dispatch-adhoc" id="netdiskDispatchAdhocFields" hidden>'
  + '<div class="archive-field netdisk-dispatch-artist-wrap"><span id="netdiskDispatchArtistLabel">归属画师</span>'
  + artistCombo({
    comboId: 'netdiskDispatchArtistCombo', inputId: 'netdiskDispatchArtistInput',
    selectId: 'netdiskDispatchArtistSelect', listboxId: 'netdiskDispatchArtistListbox',
    labelAttr: 'aria-labelledby="netdiskDispatchArtistLabel"', placeholder: '自动匹配作品（输入搜索画师）', empty: '自动匹配作品',
  })
  + '</div>'
  + textField('netdiskDispatchPasswordInput', '提取码', '可选', { max: 64, cls: 'netdisk-dispatch-pwd-wrap', extra: ' spellcheck="false"' })
  + textField('netdiskDispatchTitleInput', '入库目录名', '可选', { max: 200, cls: 'netdisk-dispatch-title-wrap' })
  + '</div><div class="netdisk-dispatch-preview" id="netdiskDispatchPreview" hidden></div></div>'
  + '<div class="netdisk-job-head" id="netdiskJobHead">'
  + '<div class="netdisk-job-tags segment-group" id="netdiskJobTags" role="group" aria-label="任务状态">'
  + segButtons('data-netdisk-filter', [
    ['all', '全部', { active: true, countId: 'netdiskJobCountAll' }],
    ['pending', '未完成', { countId: 'netdiskJobCountPending' }],
    ['completed', '已完成', { countId: 'netdiskJobCountCompleted' }],
  ])
  + '</div><div class="netdisk-job-head-tools">'
  + inp('netdiskJobSearch', 'search', ' placeholder="搜索网盘任务" autocomplete="off" aria-label="搜索网盘任务"')
  + '<span id="netdiskJobCount" class="health-subtitle"></span></div></div>'
  + '<div class="netdisk-job-list" id="netdiskJobList"></div>'
  + foldWrap('netdisk-jobs-fold-wrap', 'netdiskJobsFoldWrap', 'netdiskJobsFoldBtn'),
) + detPanel(
  'download-template-panel',
  'id="downloadTemplatePanel"',
  '命名模板',
  secHead('命名模板', '点击下方变量插入到最近编辑的输入框', btn('downloadTemplateResetBtn', '恢复默认'))
  + '<div class="download-template-fields">'
  + textField('downloadFolderTemplateInput', '文件夹命名模板', '{user}/{date} {title}/', { cls: 'archive-template-field' })
  + textField('downloadImageTemplateInput', '图片文件名模板', '{date} {index}.{ext}', { cls: 'archive-template-field' })
  + textField('downloadAttachmentTemplateInput', '附件文件名模板', '{date} {name}', { cls: 'archive-template-field' })
  + '</div>' + tokenStrip('download-token-strip', 'data-download-token', DOWNLOAD_TOKENS)
  + '<div class="download-template-guide">'
  + '<div><b>文件夹模板</b>：定义画师目录下的子目录路径结构，如 <code>{date} {title}/</code> 或 <code>{user}/{date} {title}/</code></div>'
  + '<div><b>图片模板</b>：定义多张图片的编号与命名规则，如 <code>{date} {index}.{ext}</code>（必须包含 <code>{index}</code> 序号以防多图覆盖）</div>'
  + '<div><b>附件模板</b>：定义压缩包、PSD、文档等非图片附件命名，如 <code>{date} {name}</code>（<code>{name}</code> 为创作者上传的原始文件名）</div>'
  + '<div class="download-template-guide-desc">常用变量：<code>{user}</code> 画师名 &#183; <code>{userID}</code> 作者ID &#183; <code>{date}</code> 发布日期 &#183; <code>{title}</code> 帖子标题 &#183; <code>{id}</code> 帖子ID &#183; <code>{name}</code> 原文件名 &#183; <code>{index}</code> 图片序号 &#183; <code>{ext}</code> 后缀名 &#183; <code>{service}</code> 平台</div>'
  + varsTable('查看下载命名变量详细说明', DOWNLOAD_VAR_ROWS) + '</div>',
) + detPanel(
  'download-log-panel',
  'id="downloadLogPanel"',
  '下载日志',
  secHead('下载日志', '检查、同步与下载的最近 50 条记录', btn('downloadLogRefreshBtn', '刷新日志'))
  + '<div class="download-log-list" id="downloadLogList"></div>'
  + foldWrap('download-log-fold-wrap', 'downloadLogFoldWrap', 'downloadLogFoldBtn'),
);

const RECORDS_VIEW = detPanel(
  'recycle-bin-panel',
  'id="recycleBinPanel"',
  '回收站',
  '<div class="maintenance-section-head"><div><div class="move-section-title">已删除作品</div>'
  + '<div class="health-subtitle" id="recycleStrategySubtitle">当前策略：飞牛系统回收站</div></div>'
  + '<div class="maintenance-section-actions recycle-toolbar">'
  + '<div class="segment-group" role="group" aria-label="回收策略">'
  + btn('recycleStrategySystemBtn', '系统回收站', 'btn-segment active', ' title="文件移入飞牛系统回收站" aria-pressed="true"')
  + btn('recycleStrategyAppBtn', '应用回收站', 'btn-segment', ' title="文件移入画廊应用回收站" aria-pressed="false"')
  + '</div><div class="view-toggle" role="group" aria-label="视图模式">'
  + btn('recycleViewGridBtn', '网格', 'btn-segment active', ' title="网格视图" aria-pressed="true"')
  + btn('recycleViewTableBtn', '列表', 'btn-segment', ' title="列表视图" aria-pressed="false"')
  + '</div>' + btn('recycleRefreshBtn', '刷新列表')
  + '<div class="recycle-danger-zone">' + btn('recycleClearBtn', '清空回收站', 'btn-danger', ' title="清空回收站"')
  + '</div></div></div>'
  + '<div class="recycle-strategy-card" id="recycleStrategyCard">'
  + '<div class="recycle-strategy-card-title" id="recycleStrategyCardTitle">当前回收策略说明</div>'
  + '<div class="recycle-strategy-card-body" id="recycleStrategyCardBody"></div></div>'
  + '<div class="recycle-batch-bar" id="recycleBatchBar" hidden><div class="recycle-batch-info">'
  + '<label class="recycle-select-all-label"><input type="checkbox" id="recycleSelectAll">'
  + '<span id="recycleSelectedCount">已选 0 项</span></label></div><div class="recycle-batch-actions">'
  + btn('recycleBatchRestoreBtn', '批量还原', 'btn-ops', ' title="还原所选作品"')
  + btn('recycleBatchPurgeBtn', '彻底删除', 'btn-ghost btn-danger', ' title="从磁盘彻底删除所选作品"')
  + btn('recycleBatchCancelBtn', '取消选择') + '</div></div>'
  + '<div class="recycle-bin-head-bar"><div class="recycle-bin-summary" id="recycleBinSummary">回收站读取中</div>'
  + '<div class="recycle-search-wrap" id="recycleSearchWrap" hidden>'
  + inp('recycleSearchInput', 'search', ' placeholder="筛选已删除文件名或原路径" autocomplete="off" aria-label="筛选已删除文件"')
  + '</div></div><div class="recycle-bin-list" id="recycleBinList"></div>'
  + '<div class="recycle-bin-more" id="recycleBinMore"></div>',
  true,
) + detPanel(
  'operation-log-panel',
  'id="operationHistoryPanel"',
  '操作历史',
  secHead(
    '文件移动与重命名',
    '支持按成功 / 失败筛选',
    '<div class="operation-log-filter" id="operationLogFilter" role="tablist" aria-label="操作历史筛选">'
      + segButtons('data-operation-filter', [
        ['all', '全部', { id: 'operationFilterAll', active: true }],
        ['failed', '仅失败', { id: 'operationFilterFailed' }],
        ['success', '仅成功', { id: 'operationFilterSuccess' }],
      ], { tab: true }) + '</div>',
  )
  + '<div class="operation-log-summary" id="operationLogSummary">历史读取中</div>'
  + '<div class="operation-log-grid" id="operationLogGrid" data-filter="all">'
  + '<div class="operation-log-column" data-column="success"><div class="operation-log-title">成功</div>'
  + '<div class="operation-history-list" id="operationSuccessList"></div>'
  + foldWrap('operation-log-fold-wrap', 'operationSuccessFoldWrap', 'operationSuccessFoldBtn')
  + '</div><div class="operation-log-column" data-column="failure"><div class="operation-log-title">失败</div>'
  + '<div class="operation-history-list" id="operationFailureList"></div></div></div>',
) + detPanel(
  'operation-log-panel',
  'id="operationRuntimeLogPanel"',
  '运行日志',
  secHead('最近错误与异常', '仅显示运行错误')
  + '<div class="operation-log-summary" id="operationRuntimeLogSummary">日志读取中</div>'
  + '<div class="operation-error-list" id="operationErrorList"></div>'
  + foldWrap('operation-log-fold-wrap', 'operationErrorsFoldWrap', 'operationErrorsFoldBtn'),
);

const AUTOMATION_VIEW = secPanel(
  'mcp-automation-panel',
  'id="mcpAutomationPanel"',
  secHead(
    'Agent 审批队列（MCP）',
    '等待读取 MCP 服务与待审队列',
    '<div class="segment-group" id="mcpApprovalsFilterGroup" role="group" aria-label="审批状态筛选">'
      + segButtons('data-mcp-filter', [
        ['pending', '待审批', { active: true, pressed: true }],
        ['executed', '已执行', { pressed: false }],
        ['rejected', '已驳回', { pressed: false }],
        ['all', '全部', { pressed: false }],
      ]) + '</div>' + btn('mcpApprovalsRefreshBtn', '刷新队列'),
    'mcpStatusSummary',
  )
  + '<div class="automation-policy-bar">'
  + [
      ['mcpEnabledToggle', '启用 MCP'],
      ['mcpApproveTagsToggle', '标签需审批'],
      ['mcpApproveMovesToggle', '改日期需审批'],
      ['mcpApproveRecycleToggle', '回收站需审批'],
      ['mcpApproveArchiveToggle', '归档需审批'],
    ].map(([id, label]) => toggle(id, label, { checked: true })).join('')
  + btn('mcpSettingsSaveBtn', '保存策略', 'btn-primary')
  + '</div><div class="mcp-approvals-list" id="mcpApprovalsList"><div class="move-empty small">等待读取审批队列</div></div>',
) + secPanel(
  'notification-center-panel',
  'id="notificationCenterPanel"',
  secHead(
    '系统通知中心',
    '配置 Webhook / Bark / Telegram 事件推送',
    '<span id="notifDirtyBadge" class="health-subtitle" hidden>未保存</span>'
      + btn('notifTestBtn', '发送测试通知') + btn('notifSaveBtn', '保存通知设置', 'btn-primary'),
    'notifStatusSummary',
  )
  + '<div class="automation-form-body" id="notificationSettingsForm"><div class="automation-inline-row">'
  + toggle('notifEnabledToggle', '启用系统通知')
  + numField('notifCooldownInput', '冷却间隔（秒）', ' min="0" max="86400" step="1" value="300"', 'automation-num-field')
  + '</div><div class="automation-channel-grid">'
  + '<div class="maintenance-card automation-channel-card">' + toggle('notifWebhookEnabled', 'Webhook 推送')
  + textField('notifWebhookUrl', '推送地址', 'https://example.com/webhook', { max: 2048, type: 'url' })
  + textField('notifWebhookSecret', '签名密钥（可选）', '留空或保留掩码不变', { max: 256, type: 'password' }) + '</div>'
  + '<div class="maintenance-card automation-channel-card">' + toggle('notifBarkEnabled', 'Bark 推送')
  + textField('notifBarkUrl', 'Bark 地址', 'https://api.day.app/your-key', { max: 2048, type: 'url' }) + '</div>'
  + '<div class="maintenance-card automation-channel-card">' + toggle('notifTelegramEnabled', 'Telegram 机器人')
  + textField('notifTelegramToken', 'Bot Token', '留空或保留掩码不变', { max: 256, type: 'password' })
  + textField('notifTelegramChatId', 'Chat ID', '会话或频道 ID', { max: 128 }) + '</div>'
  + '</div><div class="automation-events-row"><span class="automation-events-label">事件订阅</span>'
  + [
      ['notifEventScanDone', '扫描完成'],
      ['notifEventBackupFailed', '备份失败'],
      ['notifEventSubscriptionNew', '订阅新作品'],
      ['notifEventManualReview', '需人工复核'],
      ['notifEventHealthDegraded', '健康告警'],
    ].map(([id, label]) => toggle(id, label, { checked: true })).join('')
  + '</div></div>',
) + secPanel(
  'worker-schedule-panel',
  'id="workerSchedulePanel"',
  secHead(
    '后台调度与 NAS IO 限速',
    '配置维护时间窗与哈希限速，避免抢占 NAS IO',
    '<span id="workerScheduleDirtyBadge" class="health-subtitle" hidden>未保存</span>'
      + btn('workerSchedulePauseBtn', '暂停后台任务', 'btn-ghost', ' aria-pressed="false"')
      + btn('workerScheduleSaveBtn', '保存调度策略', 'btn-primary'),
    'workerScheduleSummary',
  )
  + '<div class="automation-form-body" id="workerScheduleForm"><div class="automation-schedule-grid">'
  + textField('workerQuietHoursInput', '维护时间窗（HH:MM-HH:MM）', '如 02:00-06:00，留空为全天', { max: 16 })
  + field('时间窗策略', selCtrl('workerQuietHoursMode', '时间窗策略', [
    ['only_in_window', '仅在时间窗内执行重型任务'],
    ['pause_in_window', '在时间窗内暂停重型任务'],
  ]))
  + numField('workerHashMaxMbpsInput', '哈希 IO 限速（MB/s，0 为不限）', ' min="0" max="10000" step="1" value="0"', 'automation-num-field')
  + '</div></div>',
) + '<div class="bridges-workbench-root" id="bridgesWorkbenchRoot"></div>';

const INSIGHTS_VIEW = '<div class="insights-workbench-root" id="insightsWorkbenchRoot">'
  + '<div class="maintenance-card status-card status-muted move-empty small">正在加载洞察与迁移面板</div></div>';

const MAINTENANCE_TABS = [
  ['overview', '状态', { active: true }],
  ['paths', '路径核对'],
  ['organize', '文件整理'],
  ['characters', '角色库'],
  ['downloads', '下载'],
  ['records', '记录'],
  ['automation', '自动化'],
  ['insights', '洞察与迁移'],
];

const VIEW_PANELS = [
  ['overview', OVERVIEW_VIEW, true],
  ['paths', PATHS_VIEW],
  ['organize', ORGANIZE_VIEW],
  ['characters', CHARACTERS_VIEW],
  ['downloads', DOWNLOADS_VIEW],
  ['records', RECORDS_VIEW],
  ['automation', AUTOMATION_VIEW],
  ['insights', INSIGHTS_VIEW],
];

const GUIDE_ICON = `<span class="btn-glyph" aria-hidden="true"><svg ${SVG_ATTR}>`
  + `<circle cx="12" cy="12" r="10"></circle><path d="M9.09 9a3 3 0 0 1 5.83 1c0 2-3 3-3 3"></path>`
  + `<line x1="12" y1="17" x2="12.01" y2="17"></line></svg></span>`;

export const MAINTENANCE_PANEL_HTML = '<div class="maintenance-dashboard">'
  + '<section class="maintenance-hero">'
  + '<div class="maintenance-hero-copy"><div class="move-title">维护</div><div class="move-subtitle">状态与高级工具</div></div>'
  + '<div class="maintenance-hero-actions"><div class="maintenance-hero-secondary">'
  + toggle('folderRenameAutoExecuteToggle', '自动整理', {
    title: '开启后，仅全库扫描成功结束时自动执行无冲突整理项；默认关闭，需手动确认后点「开始整理」。【不可撤销】',
  })
  + btn('moveRefreshBtn', '刷新')
  + btn('maintenanceGuideOpenBtn', GUIDE_ICON, 'btn-ghost btn-icon', ' aria-label="快速指南" title="快速指南"')
  + '</div></div></section>'
  + '<div class="maintenance-view-tabs" role="tablist" aria-label="维护视图">'
  + segButtons('data-maintenance-view', MAINTENANCE_TABS, { tab: true }) + '</div>'
  + VIEW_PANELS.map(([name, html, active]) => (
    `<div class="maintenance-view-panel${active ? ' active' : ''}"`
    + ` data-maintenance-view-panel="${name}"${active ? '' : ' hidden'}>${html}</div>`
  )).join('\n') + '</div>';

const dialogShell = ({ cls, id, titleId, title, closeId, closeLabel, bodyCls = '', extra = '', body }) => (
  `<dialog class="${cls}" id="${id}"${extra} aria-labelledby="${titleId}">`
  + `<div class="artist-links-dialog-head"><h2 id="${titleId}">${title}</h2>`
  + btn(closeId, CLOSE_GLYPH, 'btn-ghost btn-icon', ` aria-label="${closeLabel}" title="${closeLabel}"`)
  + `</div><div class="${bodyCls}">${body}</div></dialog>`
);

const GUIDE_SECTIONS = [
  ['第一次使用', [
    ['首次建库或批量导入', '点击顶部「扫描全库」，等待扫描完成即可。'],
    ['新增单画师或单文件夹', '选定对应画师或文件夹后，点击「扫描画师」或「扫描文件夹」，无需扫描全库。'],
  ]],
  ['找图、看图', [
    '按画师、文件夹、角色多维度筛选，或搜索角色与文件名。',
    '画师支持全名、拼音及关键字模糊搜索。',
    '图片支持大图浏览，视频即点即播，文本（.txt/.md/.html）直接阅读；ZIP/RAR/7Z 压缩包支持免解压目录树预览与直接解压。',
    '支持 4:3 完整展示与 3:4 竖版裁切卡片比例切换；缩略图按需生成并自动缓存。',
  ]],
  ['整理与角色', [
    ['添加角色', '勾选作品或选定文件夹后批量添加角色；在侧栏选择角色可筛选作品。'],
    ['角色识别', '依赖同一角色下积累的一定数量单角色参考图片；样本不足可能影响准确度。系统生成的推荐候选确认后才会成为角色。'],
  ]],
  ['角色库', [
    ['导入角色', '把库里已有的单角色作品导入角色库，建立参考图。'],
    ['已建角色', '已导入的角色；参考图越多，识别越稳。'],
    ['参考图', '识别角色时比对的图片，来自单角色作品或手动添加；在「参考图」页签点「添加照片」可从本机补充。'],
  ]],
  ['状态与记录', [
    ['运行状态', '查看数据库健康、扫描进度、自动备份与相同文件检查。'],
    ['操作记录', '在「记录」页查看近期文件整理、路径变更与错误摘要。'],
    ['备份', '点击「立即备份数据库」创建快照，保存角色/路径等元数据，不含图片与视频。'],
    ['订阅与转存', '在「订阅下载」管理画师自动抓取与命名模板；在「网盘转存」对接下载器与转存任务。'],
  ], '维护页集中显示运行状态、备份和最近操作：'],
  ['快捷操作', [
    ['检索与删除', '按 Ctrl+K 聚焦搜索框；选定文件后按 Delete 可移入回收站。'],
    ['灯箱操作', '按 ← / → 切换前后项，Esc 退出；S 收藏，C 复制路径，I 切换信息面板。'],
    ['语言切换', '顶栏右侧支持 EN / 中 一键切换界面语言。'],
  ]],
  ['文件夹整理在做什么', [
    ['整理目标', '规范为「年 / 日期 角色」结构；已符合规则者保持不动。'],
    ['命名规则', '默认「{year}/{date} {tags}」在画师目录下生成目标文件夹；{year}/{date} 会先建年份子目录。{date} 有具体日期时为年-月-日，只有年月时为年-月。可在「高级选项与规则设置」自定义，变量悬停可看含义。'],
    ['移动规则', '日期与角色明确的文件夹移至规范路径；同一文件夹内不一致时，文件会按各自的有效月份和角色分开整理；未加角色的文件保留原处。尚未归入画师文件夹、但已有角色的图片和视频也会归入对应路径。'],
    ['安全机制', '整理前自动备份数据库；歧义、目标冲突或校验不通过项自动跳过。空文件夹自动清理，但不会删除画师根目录。整理成功后自动删除对应记录，不能撤销；整理历史仅保留失败记录。'],
    ['手动整理', '自动整理关闭时，在「文件整理」中选画师、刷新整理项、确认项目，再点「开始整理」；未确认项保持原位。'],
    ['自动整理', '开关位于维护页右上角，默认关闭。开启后无需手动确认，也无需点击「开始整理」；只有全库扫描成功结束时，系统才会自动执行日期、角色明确且无冲突的整理项。需要马上处理所有画师时，可点击旁边的「立即整理全部」。'],
  ]],
  ['常见疑问', [
    ['什么时候需要手动扫描？', '新增作品、调整目录结构或列表缺文件时手动触发；平时由系统约每 6 小时自动扫描。'],
    ['为什么有的文件夹没被整理？', '常见原因：缺角色、日期无法识别、目标冲突或安全检查未通过；手动模式还可能未确认。自动整理无需确认，但同样会跳过不明确或有冲突项。'],
    ['自动整理和扫描有什么区别？', '扫描只更新列表和路径信息，不会改动文件；自动整理会移动并规范文件夹。开启后也只有全库扫描成功结束才执行自动整理。'],
    ['「找不到」是什么意思？', '文件已被移走、删除，或当前路径无法对应。记录会保留 90 天用于找回路径和角色；超过 90 天且没有待判断路径时，系统会自动从数据库清理，不会删除任何磁盘文件。'],
    ['识别模型什么时候能用？', '服务启动后自动在后台准备识别模型，进度在「模型与推理」查看；准备完成前角色识别不可用。'],
  ]],
];

const GUIDE_BODY = '<div class="maintenance-section maintenance-guide" id="maintenanceGuide"><div class="maintenance-guide-body">'
  + GUIDE_SECTIONS.map(([heading, items, lead]) => {
    const content = typeof items[0] === 'string'
      ? `<ul class="maintenance-guide-list">${items.map(x => `<li>${x}</li>`).join('')}</ul>`
      : items.map(([b, s]) => `<div class="maintenance-guide-item"><b>${b}</b><span>${s}</span></div>`).join('');
    return `<section class="maintenance-guide-block"><h3>${heading}</h3>`
      + (lead ? `<p class="maintenance-guide-lead">${lead}</p>` : '') + content + '</section>';
  }).join('') + '</div></div>';

export const MAINTENANCE_DIALOG_MARKUP = {
  artistFolderMoveDirectoryDialog: dialogShell({
    cls: 'artist-folder-picker-dialog',
    id: 'artistFolderMoveDirectoryDialog',
    titleId: 'artistFolderMoveDirectoryDialogTitle',
    title: '选择目标存储目录',
    closeId: 'artistFolderMoveDirectoryCloseBtn',
    closeLabel: '关闭目录选择',
    bodyCls: 'artist-folder-picker-body',
    body: '<div class="artist-folder-picker-search-bar">'
      + '<input type="search" id="artistFolderMoveDirectorySearch" class="artist-folder-picker-search"'
      + ' aria-label="快速过滤目录" placeholder="快速过滤目录" autocomplete="off"></div>'
      + '<div class="artist-folder-picker-nav"><div class="artist-folder-picker-path" id="artistFolderMoveDirectoryPath"></div>'
      + btn('artistFolderMoveDirectoryUpBtn', '上一级', 'btn-ghost btn-sm') + '</div>'
      + '<div class="artist-folder-picker-list" id="artistFolderMoveDirectoryList"></div>'
      + '<div class="artist-folder-picker-footer">' + btn('artistFolderMoveDirectorySelectBtn', '确定选择此目录', 'btn-primary') + '</div>',
  }),
  errorArtistsDialog: dialogShell({
    cls: 'artist-links-dialog error-artists-dialog',
    id: 'errorArtistsDialog',
    titleId: 'errorArtistsDialogTitle',
    title: '出错画师',
    closeId: 'errorArtistsCloseBtn',
    closeLabel: '关闭出错画师',
    bodyCls: 'artist-links-dialog-body',
    body: '<div class="artist-links-controls error-artists-controls">'
      + inp('errorArtistsSearch', 'search', ' placeholder="搜索画师名或 ID" maxlength="120" autocomplete="off" aria-label="搜索出错画师"')
      + selCtrl('errorArtistsSort', '出错画师排序', [['recent', '最近出错'], ['count', '错误数量']]) + '</div>'
      + '<div class="error-artists-list" id="errorArtistsList"></div>'
      + '<div class="move-empty small" id="errorArtistsEmpty" hidden>暂无出错画师</div>'
      + btn('errorArtistsMore', '加载更多', 'btn-ghost', ' hidden'),
  }),
  maintenanceGuideDialog: dialogShell({
    cls: 'artist-links-dialog maintenance-guide-dialog',
    id: 'maintenanceGuideDialog',
    titleId: 'maintenanceGuideDialogTitle',
    title: '快速指南',
    closeId: 'maintenanceGuideCloseBtn',
    closeLabel: '关闭快速指南',
    bodyCls: 'artist-links-dialog-body maintenance-guide-dialog-body',
    extra: ' closedby="any"',
    body: GUIDE_BODY,
  }),
};
