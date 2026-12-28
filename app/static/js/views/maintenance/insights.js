// Lazy-loaded Maintenance Insights, DB Ops, Encrypted Remote Backup & Migration.
// Pure inline SVG + CSS Flex visualizations using locked Studio Folio tokens.

import { API, isEndpointUnavailableError } from '../../api.js';
import { withBasePath } from '../../base_path.js';
import { state } from '../../store.js';
import {
  escHtml, formatSize, formatServerTime, joinUiMeta, isAbortError, buttonIcon,
} from '../../utils.js';
import { toast, logUiAction } from '../../logging.js';
import { t } from '../../i18n.js';
import {
  runBusyAction, bindOnceDelegated, isValidHttpUrl,
  errMsg, htmlSection, htmlEmpty, htmlBtn,
} from './shared.js';

export const INSIGHTS_CHART_COLORS = [
  'var(--vermilion)',
  'var(--indigo)',
  'var(--ochre)',
  'var(--moss)',
  'var(--ink-3)',
];

export const MIGRATE_SOURCES = ['jsonl', 'eagle', 'billfish', 'hydrus'];

const REMOTE_DOM_FIELDS = [
  ['#rbEnabled', 'enabled', 'bool'],
  ['#rbAllowPrivate', 'allow_private_endpoint', 'bool'],
  ['#rbProvider', 'provider', 'provider'],
  ['#rbEndpoint', 'endpoint', 'str'],
  ['#rbBucket', 'bucket', 'str'],
  ['#rbRegion', 'region', 'str'],
  ['#rbPrefix', 'prefix', 'str'],
  ['#rbRetention', 'retention_count', 'num14'],
  ['#rbUsername', 'username', 'str'],
  ['#rbPassword', 'password', 'str'],
  ['#rbAccessKey', 'access_key', 'str'],
  ['#rbSecretKey', 'secret_key', 'str'],
  ['#rbPassphrase', 'encryption_passphrase', 'str'],
];

const MIGRATE_TABS = [
  ['jsonl', 'JSONL'],
  ['eagle', 'Eagle (.library)'],
  ['billfish', 'Billfish'],
  ['hydrus', 'Hydrus (.txt)'],
];

const DEFAULT_REMOTE_DRAFT = {
  enabled: false,
  provider: 'webdav',
  endpoint: '',
  bucket: '',
  prefix: 'gallery-backups',
  region: 'auto',
  username: '',
  password: '',
  access_key: '',
  secret_key: '',
  encryption_passphrase: '',
  retention_count: 14,
  allow_private_endpoint: false,
  password_configured: false,
  secret_key_configured: false,
  passphrase_configured: false,
};

let activeContainer = null;
let insightsState = createInitialInsightsState();
let insightsAbortController = null;
let insightsRequestSeq = 0;

export function createInitialInsightsState() {
  return {
    loading: false,
    overview: null,
    overviewUnavailable: false,
    artistMetric: 'bytes',
    dbCheck: null,
    dbCheckBusy: false,
    dbCheckUnavailable: false,
    backups: [],
    backupsUnavailable: false,
    remoteSettings: null,
    remoteStatus: null,
    remoteUnavailable: false,
    remoteDraft: { ...DEFAULT_REMOTE_DRAFT },
    migrateSource: 'jsonl',
    migratePath: '',
    migrateJsonlContent: '',
    migrateJsonlFileName: '',
    migratePreview: null,
    migratePreviewKey: '',
    migrateBusy: false,
    migrateUnavailable: false,
  };
}

// ---- Pure normalizers, validators & SVG / Flex builders ----

const posNum = raw => Math.max(0, Number(raw || 0) || 0);

function normalizePercent(raw) {
  const num = Number(raw);
  if (!Number.isFinite(num) || num <= 0) return 0;
  return Math.min(100, Number((num <= 1 ? num * 100 : num).toFixed(1)));
}

export function normalizeLibraryOverview(raw) {
  if (!raw || typeof raw !== 'object') {
    return {
      total_items: 0,
      missing_items: 0,
      total_bytes: 0,
      artist_count: 0,
      top_artists: [],
      media_breakdown: [],
      year_timeline: [],
      completeness: { tagged_pct: 0, dated_pct: 0, organized_pct: 0 },
      storage: { total_bytes: 0, items: [] },
    };
  }
  const totals = raw.totals && typeof raw.totals === 'object' ? raw.totals : raw;
  const topArtists = (Array.isArray(raw.top_artists) ? raw.top_artists : [])
    .filter(a => a && typeof a === 'object')
    .map(a => ({
      artist_id: Number(a.artist_id ?? a.id ?? 0),
      name: String(a.name || `#${a.artist_id ?? a.id ?? '?'}`).trim(),
      item_count: posNum(a.item_count ?? a.count),
      total_bytes: posNum(a.total_bytes ?? a.size_bytes),
      tagged_pct: normalizePercent(a.tagged_pct ?? a.tagged_ratio ?? 0),
      latest_date: String(a.latest_date || '').trim(),
    }));
  const rawMedia = raw.media_breakdown || raw.by_extension || raw.by_media_type || [];
  const mediaBreakdown = (Array.isArray(rawMedia) ? rawMedia : [])
    .filter(m => m && typeof m === 'object')
    .map(m => ({
      label: String(m.label || m.ext || m.media_type || m.name || t('其他')).toUpperCase(),
      count: posNum(m.count ?? m.item_count),
      bytes: posNum(m.total_bytes ?? m.bytes ?? m.size_bytes),
    }))
    .filter(m => m.count > 0 || m.bytes > 0);
  const rawYears = raw.year_timeline || raw.by_year || raw.timeline || [];
  const yearTimeline = (Array.isArray(rawYears) ? rawYears : [])
    .filter(y => y && typeof y === 'object' && String(y.year || '').trim())
    .map(y => ({
      year: String(y.year).trim(),
      count: posNum(y.count ?? y.item_count),
    }))
    .sort((a, b) => a.year.localeCompare(b.year));
  const comp = raw.completeness && typeof raw.completeness === 'object' ? raw.completeness : raw;
  const st = (raw.storage && typeof raw.storage === 'object' && raw.storage)
    || (raw.disk_usage && typeof raw.disk_usage === 'object' && raw.disk_usage)
    || {};
  let storageItems = [];
  if (Array.isArray(st.items)) {
    storageItems = st.items
      .filter(r => r && typeof r === 'object')
      .map(r => ({
        label: String(r.label || r.name || t('其他')),
        bytes: posNum(r.bytes ?? r.size_bytes),
      }))
      .filter(r => r.bytes > 0);
  } else {
    const storageFields = [
      ['db_bytes', t('主数据库')],
      ['backups_bytes', t('数据库快照')],
      ['recycle_bytes', t('回收站')],
      ['exports_bytes', t('导出目录')],
      ['cache_dir_bytes', t('预览与模型缓存')],
      ['preview_cache_bytes', t('预览缓存')],
      ['ml_cache_bytes', t('模型缓存')],
    ];
    for (const [f, label] of storageFields) {
      const val = Number(st[f] || 0);
      if (Number.isFinite(val) && val > 0) storageItems.push({ label, bytes: val });
    }
    if (!storageItems.length && Number(st.data_dir_bytes) > 0) {
      storageItems.push({ label: t('数据目录'), bytes: Number(st.data_dir_bytes) });
    }
  }
  const storageTotal = Number(st.total_bytes) > 0
    ? Number(st.total_bytes)
    : storageItems.reduce((sum, item) => sum + item.bytes, 0);
  const rawTotalBytes = totals.total_bytes ?? totals.total_media_bytes
    ?? raw.total_bytes ?? raw.total_media_bytes;
  return {
    total_items: posNum(totals.total_items ?? raw.total_items),
    missing_items: posNum(totals.missing_items ?? raw.missing_items),
    total_bytes: posNum(rawTotalBytes),
    artist_count: posNum(totals.artist_count ?? raw.artist_count) || topArtists.length,
    top_artists: topArtists,
    media_breakdown: mediaBreakdown,
    year_timeline: yearTimeline,
    completeness: {
      tagged_pct: normalizePercent(comp.tagged_pct ?? comp.tagged_ratio ?? 0),
      dated_pct: normalizePercent(comp.dated_pct ?? comp.dated_ratio ?? 0),
      organized_pct: normalizePercent(
        comp.organized_pct ?? comp.archived_pct ?? comp.archived_ratio ?? 0,
      ),
    },
    storage: { total_bytes: storageTotal, items: storageItems },
  };
}

function truncateSvgLabel(text, max = 18) {
  const s = String(text || '');
  return s.length > max ? `${s.slice(0, max - 1)}…` : s;
}

const svgRect = (x, y, w, h, fill) => (
  `<rect x="${x}" y="${y}" width="${w}" height="${h}" rx="4" fill="${fill}"></rect>`
);

function svgText(x, y, anchor, fill, size, text, extra = '') {
  return `<text x="${x}" y="${y}" text-anchor="${anchor}" fill="${fill}"`
    + ` font-size="${size}"${extra}>${escHtml(text)}</text>`;
}

export function buildHorizontalBarChartSvg(rows, {
  width = 560,
  barHeight = 18,
  gap = 10,
  labelWidth = 148,
  valueWidth = 82,
  valueFormatter = v => String(v),
  emptyLabel = '',
} = {}) {
  const list = (Array.isArray(rows) ? rows : [])
    .filter(r => r && typeof r === 'object' && Number(r.value) > 0)
    .slice(0, 12);
  if (!list.length) {
    return htmlEmpty(emptyLabel || t('暂无统计数据'), 'insights-chart-empty');
  }
  const maxVal = Math.max(...list.map(r => Number(r.value) || 0), 1);
  const padY = 8;
  const rowStep = barHeight + gap;
  const height = padY * 2 + list.length * rowStep - gap;
  const barAreaW = Math.max(80, width - labelWidth - valueWidth - 16);
  const monoAttr = ' font-family="var(--font-mono)"';
  const barsSvg = list.map((row, idx) => {
    const val = Math.max(0, Number(row.value) || 0);
    const barW = Math.round(Math.max(0.02, Math.min(1, val / maxVal)) * barAreaW);
    const y = padY + idx * rowStep;
    const ty = y + barHeight - 4;
    const color = INSIGHTS_CHART_COLORS[idx % INSIGHTS_CHART_COLORS.length];
    const formattedVal = valueFormatter(val, row);
    return `<g class="insights-svg-row">`
      + `<title>${escHtml(`${row.label}: ${formattedVal}`)}</title>`
      + svgText(
        labelWidth - 8, ty, 'end', 'var(--text-1)', 12,
        truncateSvgLabel(row.label, 16), ' data-i18n-skip',
      )
      + svgRect(labelWidth, y, barAreaW, barHeight, 'var(--bg-overlay)')
      + svgRect(labelWidth, y, barW, barHeight, color)
      + svgText(labelWidth + barAreaW + 8, ty, 'start', 'var(--text-3)', 12, formattedVal, monoAttr)
      + `</g>`;
  }).join('');
  return `<svg class="insights-svg-chart" viewBox="0 0 ${width} ${height}" role="img"`
    + ` aria-label="${escHtml(t('画师占用统计条形图'))}">${barsSvg}</svg>`;
}

export function buildYearTimelineSvg(rows, { width = 560, height = 176, emptyLabel = '' } = {}) {
  const list = (Array.isArray(rows) ? rows : [])
    .filter(r => r && typeof r === 'object' && String(r.year || '').trim() && Number(r.count) >= 0)
    .slice(-16);
  if (!list.length || list.every(r => Number(r.count) <= 0)) {
    return htmlEmpty(emptyLabel || t('暂无年份时间线数据'), 'insights-chart-empty');
  }
  const maxCount = Math.max(...list.map(r => Number(r.count) || 0), 1);
  const padTop = 22;
  const padX = 16;
  const plotH = Math.max(40, height - padTop - 26);
  const slotW = Math.max(80, width - padX * 2) / list.length;
  const colW = Math.max(10, Math.min(34, Math.floor(slotW * 0.62)));
  const monoAttr = ' font-family="var(--font-mono)"';
  const colsSvg = list.map((row, idx) => {
    const val = Math.max(0, Number(row.count) || 0);
    const barH = val > 0 ? Math.max(4, Math.round((val / maxCount) * plotH)) : 0;
    const cx = Math.round(padX + slotW * idx + slotW / 2);
    const y = padTop + plotH - barH;
    const color = idx === list.length - 1 ? INSIGHTS_CHART_COLORS[0] : INSIGHTS_CHART_COLORS[1];
    return `<g class="insights-svg-col"><title>${escHtml(`${row.year}: ${val}`)}</title>`
      + svgRect(Math.round(cx - colW / 2), y, colW, barH, color)
      + svgText(cx, Math.max(12, y - 5), 'middle', 'var(--text-3)', 11, String(val), monoAttr)
      + svgText(cx, height - 8, 'middle', 'var(--text-2)', 11, String(row.year), monoAttr)
      + `</g>`;
  }).join('');
  const axisY = padTop + plotH;
  return `<svg class="insights-svg-chart" viewBox="0 0 ${width} ${height}" role="img"`
    + ` aria-label="${escHtml(t('年份时间线分布柱状图'))}">`
    + `<line x1="${padX}" y1="${axisY}" x2="${width - padX}" y2="${axisY}"`
    + ` stroke="var(--border-subtle)" stroke-width="1"></line>${colsSvg}</svg>`;
}

export function buildProportionBarHtml(segments, {
  valueFormatter = v => String(v),
  emptyLabel = '',
} = {}) {
  const list = (Array.isArray(segments) ? segments : [])
    .filter(seg => seg && typeof seg === 'object' && Number(seg.value) > 0);
  const total = list.reduce((sum, seg) => sum + Number(seg.value), 0);
  if (!list.length || total <= 0) {
    return htmlEmpty(emptyLabel || t('暂无分布数据'), 'insights-chart-empty');
  }
  const display = list.length <= 5 ? list : [
    ...list.slice(0, 4),
    {
      label: t('其他'),
      value: list.slice(4).reduce((s, seg) => s + Number(seg.value), 0),
    },
  ];
  const barHtml = display.map((seg, idx) => {
    const pct = Math.max(1, Number(((seg.value / total) * 100).toFixed(1)));
    const color = INSIGHTS_CHART_COLORS[idx % INSIGHTS_CHART_COLORS.length];
    return `<span class="insights-prop-seg" style="flex:${pct} 1 0;background:${color}"`
      + ` title="${escHtml(`${seg.label} (${pct}%)`)}"></span>`;
  }).join('');
  const legendHtml = display.map((seg, idx) => {
    const pct = ((seg.value / total) * 100).toFixed(1).replace(/\.0$/, '');
    const color = INSIGHTS_CHART_COLORS[idx % INSIGHTS_CHART_COLORS.length];
    return `<span class="insights-legend-item">`
      + `<span class="insights-legend-dot" style="background:${color}" aria-hidden="true"></span>`
      + `<span class="insights-legend-name" data-i18n-skip>${escHtml(seg.label)}</span>`
      + `<span class="insights-legend-val">${escHtml(`${valueFormatter(seg.value)} (${pct}%)`)}</span>`
      + `</span>`;
  }).join('');
  return `<div class="insights-prop-wrap"><div class="insights-prop-bar">${barHtml}</div>`
    + `<div class="insights-legend">${legendHtml}</div></div>`;
}

export function validateRemoteBackupDraft(draft = {}) {
  const errors = [];
  const enabled = Boolean(draft.enabled);
  const provider = String(draft.provider || 'webdav').toLowerCase() === 's3' ? 's3' : 'webdav';
  const endpoint = String(draft.endpoint || '').trim();
  const bucket = String(draft.bucket || '').trim();
  const password = String(draft.password || '');
  const secretKey = String(draft.secret_key || '');
  const passphrase = String(draft.encryption_passphrase || '');
  const retention = Number(draft.retention_count ?? 14);
  if (!Number.isInteger(retention) || retention < 1 || retention > 365) {
    errors.push(t('远端保留份数须为 1 至 365 之间的整数'));
  }
  if (enabled) {
    if (!isValidHttpUrl(endpoint)) {
      errors.push(t('请填写有效的异地备份服务地址（仅支持 http/https）'));
    }
    if (provider === 's3' && !bucket) {
      errors.push(t('使用 S3 兼容备份时请填写存储桶名称'));
    }
    if (!passphrase && !draft.passphrase_configured) {
      errors.push(t('异地备份必须设置 AES-256 加密口令，禁止明文上传数据库'));
    }
  }
  const clampedRetention = Number.isFinite(retention)
    ? Math.max(1, Math.min(365, Math.round(retention)))
    : 14;
  const payload = {
    enabled,
    provider,
    endpoint,
    bucket,
    prefix: String(draft.prefix || '').trim(),
    region: String(draft.region || 'auto').trim() || 'auto',
    username: String(draft.username || '').trim(),
    access_key: String(draft.access_key || '').trim(),
    retention_count: clampedRetention,
    allow_private_endpoint: Boolean(draft.allow_private_endpoint),
  };
  if (password) payload.password = password;
  if (secretKey) payload.secret_key = secretKey;
  if (passphrase) payload.encryption_passphrase = passphrase;
  return { valid: errors.length === 0, errors, payload };
}

export function normalizeMigratePreview(raw, sourceKind = 'jsonl') {
  const src = raw && typeof raw === 'object' ? raw : {};
  const s = src.summary && typeof src.summary === 'object' ? { ...src, ...src.summary } : src;
  const matched = posNum(s.matched ?? s.matched_items);
  const updated = posNum(s.updated ?? s.would_update ?? s.applied ?? matched);
  const tagsAdded = posNum(s.tags_added ?? s.added_tags);
  const samples = Array.isArray(s.samples)
    ? s.samples.slice(0, 8)
    : (Array.isArray(s.preview_items) ? s.preview_items.slice(0, 8) : []);
  return {
    source: MIGRATE_SOURCES.includes(sourceKind) ? sourceKind : 'jsonl',
    dry_run: s.dry_run !== false,
    matched,
    updated,
    skipped: posNum(s.skipped),
    unmatched: posNum(s.unmatched ?? s.not_found),
    tags_added: tagsAdded,
    warnings: Array.isArray(s.warnings) ? s.warnings.map(String) : [],
    samples,
    readyToConfirm: matched > 0 || updated > 0 || tagsAdded > 0,
  };
}

// ---- Section renderers ----

function insightsSec(title, note, actions = '', body = '') {
  return htmlSection('insights-section', '', title, note, actions, body, {
    headingTag: 'h3',
    subCls: 'maintenance-section-note',
  });
}

function rbField(id, label, type, value, extra = '', wide = false) {
  const cls = wide ? 'insights-field insights-field-wide' : 'insights-field';
  return `<div class="${cls}"><label for="${id}">${escHtml(label)}</label>`
    + `<input type="${type}" id="${id}" value="${escHtml(value)}"${extra}></div>`;
}

function rbSecretField(id, label, value, configured, setHint, unsetHint, dis, wide = false) {
  const hint = escHtml(configured ? setHint : unsetHint);
  return rbField(
    id, label, 'password', value,
    ` placeholder="${hint}" autocomplete="new-password"${dis}`, wide,
  );
}

function rbCheck(id, label, checked, dis) {
  return `<label class="insights-check-field">`
    + `<input type="checkbox" id="${id}"${checked ? ' checked' : ''}${dis}>`
    + `<span>${escHtml(label)}</span></label>`;
}

function chartCard(title, inner) {
  return `<div class="insights-chart-card">`
    + `<h4 class="insights-chart-title">${escHtml(title)}</h4>${inner}</div>`;
}

function renderOverviewSectionHtml() {
  const title = t('库洞察与空间分析');
  const refreshBtn = htmlBtn('btn-ghost btn-sm', escHtml(t('刷新')), 'id="insightsRefreshBtn"');
  if (insightsState.overviewUnavailable) {
    return insightsSec(title, t('当前后端暂未启用库洞察统计接口'), refreshBtn);
  }
  const ov = normalizeLibraryOverview(insightsState.overview);
  const metric = insightsState.artistMetric === 'count' ? 'count' : 'bytes';
  const artistRows = [...ov.top_artists]
    .sort((a, b) => (
      metric === 'count' ? b.item_count - a.item_count : b.total_bytes - a.total_bytes
    ))
    .map(a => ({
      label: a.name,
      value: metric === 'count' ? a.item_count : a.total_bytes,
    }));
  const meterRows = [
    [t('角色标签完整度'), ov.completeness.tagged_pct, INSIGHTS_CHART_COLORS[0]],
    [t('作品日期完整度'), ov.completeness.dated_pct, INSIGHTS_CHART_COLORS[1]],
    [t('目录归档完整度'), ov.completeness.organized_pct, INSIGHTS_CHART_COLORS[3]],
  ];
  const completenessHtml = meterRows.map(([label, pct, color]) => (
    `<div class="insights-meter-row"><div class="insights-meter-head">`
    + `<span>${escHtml(label)}</span><strong class="insights-mono">${escHtml(`${pct}%`)}</strong>`
    + `</div><div class="insights-meter-track">`
    + `<div class="insights-meter-fill" style="width:${pct}%;background:${color}"></div>`
    + `</div></div>`
  )).join('');
  const kpiRows = [
    [t('总作品数'), String(ov.total_items), ''],
    [t('缺失文件'), String(ov.missing_items), ov.missing_items > 0 ? ' is-warn' : ''],
    [t('媒体总占用'), formatSize(ov.total_bytes), ''],
    [t('数据与缓存占用'), formatSize(ov.storage.total_bytes), ''],
  ];
  const kpis = kpiRows.map(([label, val, cls]) => (
    `<div class="insights-kpi-card"><span class="insights-kpi-label">${escHtml(label)}</span>`
    + `<strong class="insights-kpi-val${cls}">${escHtml(val)}</strong></div>`
  )).join('');
  const segBtn = (val, label) => htmlBtn(
    `btn-segment btn-sm${metric === val ? ' active' : ''}`,
    escHtml(label),
    `data-insights-artist-metric="${val}"`,
  );
  const actions = `<div class="insights-head-actions">`
    + `<div class="segment-group" role="group" aria-label="${escHtml(t('画师图表指标'))}">`
    + segBtn('bytes', t('按体积'))
    + segBtn('count', t('按作品数'))
    + `</div>${refreshBtn}</div>`;
  const body = `<div class="insights-kpi-grid">${kpis}</div><div class="insights-charts-grid">`
    + chartCard(t('Top 画师占用排行'), buildHorizontalBarChartSvg(artistRows, {
      valueFormatter: val => (metric === 'count' ? `${val}` : formatSize(val)),
      emptyLabel: t('暂无画师统计数据'),
    }))
    + chartCard(t('年份时间线分布'), buildYearTimelineSvg(ov.year_timeline, {
      emptyLabel: t('暂无年份时间线数据'),
    }))
    + chartCard(t('媒体格式占比'), buildProportionBarHtml(
      ov.media_breakdown.map(m => ({ label: m.label, value: m.count || m.bytes })),
      { valueFormatter: val => `${val}`, emptyLabel: t('暂无媒体格式分布') },
    ))
    + chartCard(
      t('完整度与缓存分解'),
      `<div class="insights-meters">${completenessHtml}</div>`
      + `<div class="insights-sub-divider"></div>`
      + buildProportionBarHtml(
        ov.storage.items.map(s => ({ label: s.label, value: s.bytes })),
        { valueFormatter: formatSize, emptyLabel: t('暂无数据与缓存空间分解') },
      ),
    )
    + `</div>`;
  return insightsSec(
    title, t('聚合全库画师空间占用、媒体格式、年份分布与元信息完整度'), actions, body,
  );
}

function renderDbOpsSectionHtml() {
  const readOnly = Boolean(state.readOnlyMode);
  let checkHtml = `<p class="insights-muted">`
    + `${escHtml(t('点击「运行快速体检」可执行 PRAGMA quick_check 并查看数据库页数与 WAL 状态'))}</p>`;
  if (insightsState.dbCheckUnavailable) {
    checkHtml = `<p class="insights-muted">${escHtml(t('当前后端暂未启用数据库体检接口'))}</p>`;
  } else if (insightsState.dbCheck) {
    const ck = insightsState.dbCheck;
    const isOk = ck.ok !== false && String(ck.status || 'ok').toLowerCase() === 'ok';
    const line = joinUiMeta([
      ck.page_count != null ? t('总页数 {count}', { count: ck.page_count }) : '',
      ck.freelist_count != null ? t('空闲页 {count}', { count: ck.freelist_count }) : '',
      ck.page_size != null ? t('页大小 {size}', { size: formatSize(ck.page_size) }) : '',
      ck.db_bytes != null ? formatSize(ck.db_bytes) : '',
    ]);
    checkHtml = `<div class="insights-db-check-result">`
      + `<span class="insights-status-pill ${isOk ? 'is-ok' : 'is-danger'}">`
      + `${escHtml(isOk ? t('quick_check 正常') : t('检测到异常'))}</span>`
      + `<span class="insights-muted">${escHtml(line)}</span></div>`;
  }
  let backupsHtml;
  if (insightsState.backupsUnavailable) {
    backupsHtml = htmlEmpty(t('当前后端暂未启用快照列表接口'), 'insights-chart-empty');
  } else if (!insightsState.backups.length) {
    backupsHtml = htmlEmpty(t('暂无在线数据库快照'), 'insights-chart-empty');
  } else {
    backupsHtml = `<div class="insights-backup-list">${insightsState.backups.map(b => {
      const name = String(b.filename || b.name || '');
      const relPath = String(b.rel_path || b.snapshot_path || name);
      const meta = joinUiMeta([
        formatSize(b.size_bytes ?? b.size),
        b.modified_at ? formatServerTime(b.modified_at) : '',
        b.kind || '',
      ]);
      const dlUrl = withBasePath(`/api/ops/db/backups/${encodeURIComponent(name)}/download`);
      const stageBtn = readOnly ? '' : htmlBtn(
        'btn-ghost btn-sm',
        escHtml(t('暂存恢复')),
        `data-db-stage-restore="${escHtml(relPath)}" data-db-stage-name="${escHtml(name)}"`,
      );
      return `<div class="insights-backup-row"><div class="insights-backup-info">`
        + `<strong data-i18n-skip>${escHtml(name)}</strong>`
        + `<span class="insights-muted">${escHtml(meta)}</span>`
        + `</div><div class="insights-backup-actions">`
        + `<a class="btn btn-ghost btn-sm" href="${escHtml(dlUrl)}" download>`
        + `${escHtml(t('下载快照'))}</a>${stageBtn}</div></div>`;
    }).join('')}</div>`;
  }
  const action = htmlBtn(
    'btn-primary btn-sm',
    escHtml(insightsState.dbCheckBusy ? t('体检中') : t('运行快速体检')),
    `id="insightsDbCheckBtn"${insightsState.dbCheckBusy ? ' disabled' : ''}`,
  );
  return insightsSec(
    t('数据库体检与快照恢复'),
    t('恢复快照会先自动备份当前数据库，并暂存至重启切换，绝不破坏运行中的数据库文件'),
    action,
    `<div class="insights-section-body">${checkHtml}${backupsHtml}</div>`,
  );
}

function renderRemoteBackupSectionHtml() {
  const title = t('加密异地备份');
  if (insightsState.remoteUnavailable) {
    return insightsSec(title, t('当前后端暂未启用加密异地备份接口'));
  }
  const d = insightsState.remoteDraft;
  const st = insightsState.remoteStatus;
  const dis = state.readOnlyMode ? ' disabled' : '';
  const isS3 = d.provider === 's3';
  let statusLine = t('尚未执行过异地备份');
  let statusCls = '';
  if (st && (st.last_run_at || st.remote_object || st.error || st.last_error)) {
    const errText = st.error || st.last_error || '';
    if (errText) {
      statusLine = t('上次备份失败：{detail}', { detail: errText });
      statusCls = 'is-danger';
    } else {
      const sizeBytes = st.size_bytes ?? st.cipher_bytes;
      statusLine = joinUiMeta([
        st.last_run_at ? formatServerTime(st.last_run_at) : '',
        st.remote_object || st.object_key || '',
        sizeBytes != null ? formatSize(sizeBytes) : '',
      ]);
      statusCls = 'is-ok';
    }
  }
  const actions = `<div class="insights-head-actions">`
    + htmlBtn('btn-ghost btn-sm', escHtml(t('立即备份')), `id="remoteBackupRunBtn"${dis}`)
    + htmlBtn('btn-primary btn-sm', escHtml(t('保存备份配置')), `id="remoteBackupSaveBtn"${dis}`)
    + `</div>`;
  const s3Meta = isS3
    ? rbField('rbBucket', t('存储桶 (Bucket)'), 'text', d.bucket, ` placeholder="gallery-backups"${dis}`)
      + rbField('rbRegion', t('区域 (Region)'), 'text', d.region, ` placeholder="auto"${dis}`)
    : '';
  const keptHint = t('已配置，留空保持不变');
  const auth = isS3
    ? rbField('rbAccessKey', 'Access Key', 'text', d.access_key, ` autocomplete="off"${dis}`)
      + rbSecretField(
        'rbSecretKey', 'Secret Key', d.secret_key,
        d.secret_key_configured, keptHint, t('输入 Secret Key'), dis,
      )
    : rbField('rbUsername', t('用户名'), 'text', d.username, ` autocomplete="off"${dis}`)
      + rbSecretField(
        'rbPassword', t('密码 / Token'), d.password,
        d.password_configured, keptHint, t('输入密码或令牌'), dis,
      );
  const body = `<div class="insights-section-body">`
    + `<div class="insights-remote-status ${statusCls}" id="remoteBackupStatusBanner">`
    + `${escHtml(statusLine)}</div><div class="insights-remote-grid">`
    + rbCheck('rbEnabled', t('启用加密异地备份'), d.enabled, dis)
    + rbCheck(
      'rbAllowPrivate', t('允许局域网地址（自建 WebDAV / MinIO）'),
      d.allow_private_endpoint, dis,
    )
    + `<div class="insights-field"><label for="rbProvider">${escHtml(t('远端存储类型'))}</label>`
    + `<select id="rbProvider"${dis}>`
    + `<option value="webdav"${!isS3 ? ' selected' : ''}>WebDAV</option>`
    + `<option value="s3"${isS3 ? ' selected' : ''}>${escHtml(t('S3 兼容（R2 / OSS / MinIO）'))}</option>`
    + `</select></div>`
    + rbField(
      'rbEndpoint', t('服务地址 (Endpoint)'), 'url', d.endpoint,
      ` placeholder="https://example.com/dav/"${dis}`,
    )
    + s3Meta
    + rbField(
      'rbPrefix', t('远端目录前缀'), 'text', d.prefix,
      ` placeholder="gallery-backups"${dis}`,
    )
    + rbField(
      'rbRetention', t('保留份数'), 'number', String(d.retention_count),
      ` min="1" max="365"${dis}`,
    )
    + auth
    + rbSecretField(
      'rbPassphrase', t('AES-256 加密口令（必填）'), d.encryption_passphrase,
      d.passphrase_configured,
      t('已设置加密口令，留空保持不变'),
      t('设置归档加密口令（空口令将拒绝上传）'),
      dis, true,
    )
    + `</div></div>`;
  return insightsSec(
    title,
    t('本地 AES-256 加密归档后再推送至 WebDAV 或 S3 兼容存储，密钥与口令全程脱敏'),
    actions,
    body,
  );
}

function buildMigrateKey() {
  return `${insightsState.migrateSource}::${insightsState.migratePath.trim()}`
    + `::${insightsState.migrateJsonlContent.length}`;
}

function renderMigrateSectionHtml() {
  const readOnly = Boolean(state.readOnlyMode);
  const dis = readOnly ? ' disabled' : '';
  const src = insightsState.migrateSource;
  const preview = insightsState.migratePreview;
  const keyMatches = insightsState.migratePreviewKey === buildMigrateKey();
  const canConfirm = Boolean(
    !readOnly && preview?.readyToConfirm && keyMatches && !insightsState.migrateBusy,
  );
  const tabsHtml = MIGRATE_TABS.map(([id, label]) => htmlBtn(
    `btn-segment btn-sm${src === id ? ' active' : ''}`,
    escHtml(label),
    `data-migrate-source="${id}"`,
  )).join('');
  const pathHint = src === 'eagle'
    ? t('例如 /vol1/data/MyArt.library')
    : (src === 'billfish'
      ? t('例如 /vol1/data/billfish-export.json')
      : t('例如 /vol1/data/hydrus-tags/'));
  const fileNameHtml = insightsState.migrateJsonlFileName
    ? `<span class="insights-muted" data-i18n-skip>${escHtml(insightsState.migrateJsonlFileName)}</span>`
    : '';
  const inputHtml = src === 'jsonl'
    ? `<div class="insights-migrate-inputs"><div class="insights-field">`
      + `<label for="migrateJsonlFile">${escHtml(t('选择本地 JSONL 导出文件'))}</label>`
      + `<input type="file" id="migrateJsonlFile" accept=".jsonl,.ndjson,.txt"${dis}>`
      + fileNameHtml
      + `</div><div class="insights-field insights-field-wide">`
      + `<label for="migrateJsonlText">${escHtml(t('或直接粘贴 JSONL 内容'))}</label>`
      + `<textarea id="migrateJsonlText" rows="4" placeholder='{"schema_version":1,...}'${dis}>`
      + `${escHtml(insightsState.migrateJsonlContent)}</textarea></div></div>`
    : `<div class="insights-migrate-inputs">`
      + rbField(
        'migrateExternalPath', t('外部资料库只读路径'), 'text', insightsState.migratePath,
        ` placeholder="${escHtml(pathHint)}"${dis}`, true,
      )
      + `</div>`;

  let previewHtml = '';
  if (insightsState.migrateUnavailable) {
    previewHtml = htmlEmpty(t('当前后端暂未启用元数据迁移导入接口'), 'insights-chart-empty');
  } else if (preview) {
    const summary = joinUiMeta([
      t('匹配 {count} 项', { count: preview.matched }),
      t('待更新 {count} 项', { count: preview.updated }),
      t('新增标签 {count} 条', { count: preview.tags_added }),
      t('跳过 {count} 项', { count: preview.skipped }),
      preview.unmatched > 0 ? t('未匹配 {count} 项', { count: preview.unmatched }) : '',
    ]);
    const warnHtml = preview.warnings.length
      ? `<ul class="insights-migrate-warnings">`
        + preview.warnings.slice(0, 5).map(w => `<li data-i18n-skip>${escHtml(w)}</li>`).join('')
        + `</ul>`
      : '';
    previewHtml = `<div class="insights-migrate-preview">`
      + `<div class="insights-migrate-preview-head">`
      + `<strong>${escHtml(t('预演结果（尚未写入数据库）'))}</strong>`
      + `<span>${escHtml(summary)}</span></div>${warnHtml}</div>`;
  }
  const exportBtn = htmlBtn(
    'btn-ghost btn-sm',
    `${buttonIcon('download')}<span>${escHtml(t('导出 JSONL'))}</span>`,
    'id="insightsExportJsonlBtn"',
  );
  const body = `<div class="insights-section-body">`
    + `<div class="segment-group insights-migrate-tabs" role="tablist">${tabsHtml}</div>`
    + inputHtml
    + `<div class="insights-migrate-actions">`
    + htmlBtn(
      'btn-ghost btn-sm',
      escHtml(insightsState.migrateBusy ? t('处理中') : t('预览匹配结果')),
      `id="migratePreviewBtn"${insightsState.migrateBusy ? ' disabled' : ''}`,
    )
    + htmlBtn(
      'btn-primary btn-sm',
      escHtml(t('确认执行导入')),
      `id="migrateConfirmBtn"${canConfirm ? '' : ' disabled'}`,
    )
    + `</div>${previewHtml}</div>`;
  return insightsSec(
    t('元数据导出与外部库迁移'),
    t('严格只读外部目录，导入前会先预演匹配并自动备份主库，绝不触碰媒体文件'),
    exportBtn,
    body,
  );
}

function paintInsightsPanel() {
  if (!activeContainer) return;
  activeContainer.innerHTML = `<div class="insights-workbench">`
    + renderOverviewSectionHtml()
    + renderDbOpsSectionHtml()
    + renderRemoteBackupSectionHtml()
    + renderMigrateSectionHtml()
    + `</div>`;
}

// ---- Network actions ----

function syncRemoteDraftFromDom() {
  if (!activeContainer) return;
  const d = insightsState.remoteDraft;
  for (const [sel, key, kind] of REMOTE_DOM_FIELDS) {
    const el = activeContainer.querySelector(sel);
    if (!el) continue;
    if (kind === 'bool') d[key] = Boolean(el.checked);
    else if (kind === 'provider') d[key] = el.value === 's3' ? 's3' : 'webdav';
    else if (kind === 'num14') d[key] = Number(el.value || 14);
    else d[key] = el.value;
  }
}

function applyRemoteSettingsToDraft(raw) {
  if (!raw || typeof raw !== 'object') return;
  const hasPass = raw.passphrase_configured
    ?? raw.has_passphrase
    ?? raw.encryption_passphrase_configured;
  Object.assign(insightsState.remoteDraft, {
    ...DEFAULT_REMOTE_DRAFT,
    enabled: Boolean(raw.enabled),
    provider: String(raw.provider || 'webdav').toLowerCase() === 's3' ? 's3' : 'webdav',
    endpoint: String(raw.endpoint || ''),
    bucket: String(raw.bucket || ''),
    prefix: String(raw.prefix || 'gallery-backups'),
    region: String(raw.region || 'auto'),
    username: String(raw.username || ''),
    access_key: String(raw.access_key || ''),
    retention_count: Number(raw.retention_count || 14) || 14,
    allow_private_endpoint: Boolean(raw.allow_private_endpoint),
    password_configured: Boolean(raw.password_configured ?? raw.has_password),
    secret_key_configured: Boolean(raw.secret_key_configured ?? raw.has_secret_key),
    passphrase_configured: Boolean(hasPass),
  });
}

async function hydrateInsightsData() {
  if (insightsAbortController) {
    try { insightsAbortController.abort(); } catch {}
  }
  insightsAbortController = typeof AbortController === 'function' ? new AbortController() : null;
  const reqSeq = ++insightsRequestSeq;
  const opts = insightsAbortController?.signal ? { signal: insightsAbortController.signal } : {};
  insightsState.loading = true;
  const [ovRes, bkRes, rbSetRes, rbStatRes] = await Promise.allSettled([
    API.get('/api/stats/library-overview', opts),
    API.get('/api/ops/db/backups', opts),
    API.get('/api/ops/remote-backup/settings', opts),
    API.get('/api/ops/remote-backup/status', opts),
  ]);
  if (reqSeq !== insightsRequestSeq) return;
  insightsState.loading = false;

  const applySettled = (res, unavailKey, onOk) => {
    if (res.status === 'fulfilled') {
      if (unavailKey) insightsState[unavailKey] = false;
      onOk(res.value);
    } else if (unavailKey && !isAbortError(res.reason)) {
      insightsState[unavailKey] = isEndpointUnavailableError(res.reason);
    }
  };
  applySettled(ovRes, 'overviewUnavailable', val => {
    insightsState.overview = val;
  });
  applySettled(bkRes, 'backupsUnavailable', val => {
    insightsState.backups = Array.isArray(val)
      ? val
      : (Array.isArray(val?.backups) ? val.backups : []);
  });
  applySettled(rbSetRes, 'remoteUnavailable', val => {
    insightsState.remoteSettings = val;
    applyRemoteSettingsToDraft(val);
  });
  applySettled(rbStatRes, '', val => {
    insightsState.remoteStatus = val;
  });
  paintInsightsPanel();
}

async function runQuickCheck() {
  if (insightsState.dbCheckBusy) return;
  await runBusyAction('ops-db-quick-check', async () => {
    insightsState.dbCheckBusy = true;
    paintInsightsPanel();
    const res = await API.post('/api/ops/db/quick-check', undefined, { timeoutMs: 60000 });
    insightsState.dbCheck = res;
    insightsState.dbCheckUnavailable = false;
    toast(t('数据库快速体检已完成'), 'success');
    logUiAction('ops_db_quick_check', { ok: res?.ok !== false });
  }, {
    unavailable: {
      onHit: () => { insightsState.dbCheckUnavailable = true; },
    },
    errorToast: err => t('数据库体检失败：{detail}', { detail: errMsg(err) }),
    onFinally: () => {
      insightsState.dbCheckBusy = false;
      paintInsightsPanel();
    },
  });
}

async function stageDbRestore(snapshotPath, displayName) {
  await runBusyAction('ops-db-restore-stage', async () => {
    await API.postJson(
      '/api/ops/db/restore-stage',
      { filename: displayName, snapshot_path: snapshotPath },
      { timeoutMs: 60000 },
    );
    toast(t('已暂存恢复快照，重启服务后将自动切换'), 'success');
    logUiAction('ops_db_restore_stage', { filename: displayName });
  }, {
    readOnly: true,
    confirm: t(
      '确定暂存恢复快照「{name}」？系统将先保护备份当前数据库，并于下次重启时安全切库。',
      { name: displayName },
    ),
    unavailable: { msg: t('当前后端暂未启用快照恢复接口') },
    errorToast: err => t('暂存快照恢复失败：{detail}', { detail: errMsg(err) }),
  });
}

async function saveRemoteBackupSettings() {
  if (state.readOnlyMode) {
    toast(t('只读模式下不可修改'), 'warn');
    return;
  }
  syncRemoteDraftFromDom();
  const check = validateRemoteBackupDraft(insightsState.remoteDraft);
  if (!check.valid) {
    toast(check.errors[0], 'warn');
    return;
  }
  await runBusyAction('ops-remote-backup-save', async () => {
    const saved = await API.putJson('/api/ops/remote-backup/settings', check.payload);
    applyRemoteSettingsToDraft(saved);
    toast(t('加密异地备份配置已保存'), 'success');
    logUiAction('ops_remote_backup_save', {
      provider: check.payload.provider,
      enabled: check.payload.enabled,
    });
    paintInsightsPanel();
  }, {
    unavailable: { msg: t('当前后端暂未启用加密异地备份接口') },
    errorToast: err => t('保存异地备份配置失败：{detail}', { detail: errMsg(err) }),
  });
}

async function triggerRemoteBackupRun() {
  await runBusyAction('ops-remote-backup-run', async () => {
    toast(t('正在执行加密异地备份'), 'info');
    insightsState.remoteStatus = await API.post(
      '/api/ops/remote-backup/run', undefined, { timeoutMs: 180000 },
    );
    toast(t('加密异地备份已完成'), 'success');
    logUiAction('ops_remote_backup_run', {});
    paintInsightsPanel();
  }, {
    readOnly: true,
    unavailable: { msg: t('当前后端暂未启用加密异地备份接口') },
    errorToast: err => t('执行异地备份失败：{detail}', { detail: errMsg(err) }),
  });
}

async function downloadJsonlExport() {
  if (typeof fetch !== 'function') return;
  try {
    const resp = await fetch(withBasePath('/api/ops/export/jsonl'));
    if ([404, 405, 501].includes(resp.status)) {
      toast(t('当前后端暂未启用 JSONL 导出接口'), 'info');
      return;
    }
    if (!resp.ok) throw new Error(`HTTP ${resp.status}`);
    const blob = await resp.blob();
    if (typeof URL?.createObjectURL === 'function' && typeof document !== 'undefined') {
      const url = URL.createObjectURL(blob);
      const a = Object.assign(document.createElement('a'), {
        href: url,
        download: 'gallery-metadata.jsonl',
      });
      document.body.appendChild(a);
      a.click();
      a.remove();
      setTimeout(() => { try { URL.revokeObjectURL(url); } catch {} }, 1500);
    }
    toast(t('已开始下载 JSONL 元数据导出'), 'success');
    logUiAction('ops_export_jsonl', {});
  } catch (err) {
    toast(t('导出 JSONL 失败：{detail}', { detail: errMsg(err) }), 'error');
  }
}

async function runMigrateRequest(dryRun) {
  if (!dryRun && state.readOnlyMode) {
    toast(t('只读模式下不可修改'), 'warn');
    return;
  }
  const src = insightsState.migrateSource;
  const textEl = activeContainer?.querySelector('#migrateJsonlText');
  const pathEl = activeContainer?.querySelector('#migrateExternalPath');
  if (textEl) insightsState.migrateJsonlContent = textEl.value;
  if (pathEl) insightsState.migratePath = pathEl.value;
  if (src === 'jsonl' && !insightsState.migrateJsonlContent.trim()) {
    toast(t('请先选择或粘贴 JSONL 内容'), 'warn');
    return;
  }
  if (src !== 'jsonl' && !insightsState.migratePath.trim()) {
    toast(t('请先填写外部资料库路径'), 'warn');
    return;
  }
  if (insightsState.migrateBusy) return;
  await runBusyAction('ops-migrate-run', async () => {
    insightsState.migrateBusy = true;
    insightsState.migrateUnavailable = false;
    paintInsightsPanel();
    const url = src === 'jsonl' ? '/api/ops/import/jsonl' : '/api/ops/import/external';
    const body = src === 'jsonl'
      ? { dry_run: Boolean(dryRun), content: insightsState.migrateJsonlContent }
      : { source: src, path: insightsState.migratePath.trim(), dry_run: Boolean(dryRun) };
    const res = await API.postJson(url, body, { timeoutMs: 120000 });
    const normalized = normalizeMigratePreview(res, src);
    if (dryRun) {
      insightsState.migratePreview = normalized;
      insightsState.migratePreviewKey = buildMigrateKey();
      toast(t('预演完成，可核对匹配统计后确认导入'), 'success');
    } else {
      insightsState.migratePreview = null;
      insightsState.migratePreviewKey = '';
      toast(t('导入已完成，更新 {count} 项作品', { count: normalized.updated }), 'success');
      logUiAction('ops_migrate_commit', { source: src, updated: normalized.updated });
      hydrateInsightsData();
    }
  }, {
    unavailable: {
      msg: t('当前后端暂未启用元数据迁移导入接口'),
      onHit: () => { insightsState.migrateUnavailable = true; },
    },
    errorToast: err => t('迁移操作失败：{detail}', { detail: errMsg(err) }),
    onFinally: () => {
      insightsState.migrateBusy = false;
      paintInsightsPanel();
    },
  });
}

// ---- Delegated container binding & public entrypoint ----

function bindInsightsContainer(container) {
  if (!bindOnceDelegated(container, 'insightsBound', [
    ['#insightsRefreshBtn', () => hydrateInsightsData()],
    ['[data-insights-artist-metric]', btn => {
      insightsState.artistMetric = btn.dataset.insightsArtistMetric === 'count' ? 'count' : 'bytes';
      paintInsightsPanel();
    }],
    ['#insightsDbCheckBtn', () => runQuickCheck()],
    ['[data-db-stage-restore]', b => stageDbRestore(
      b.dataset.dbStageRestore,
      b.dataset.dbStageName || b.dataset.dbStageRestore,
    )],
    ['#remoteBackupSaveBtn', () => saveRemoteBackupSettings()],
    ['#remoteBackupRunBtn', () => triggerRemoteBackupRun()],
    ['#insightsExportJsonlBtn', () => downloadJsonlExport()],
    ['[data-migrate-source]', tab => {
      const next = tab.dataset.migrateSource;
      if (MIGRATE_SOURCES.includes(next) && next !== insightsState.migrateSource) {
        Object.assign(insightsState, {
          migrateSource: next,
          migratePreview: null,
          migratePreviewKey: '',
        });
        paintInsightsPanel();
      }
    }],
    ['#migratePreviewBtn', () => runMigrateRequest(true)],
    ['#migrateConfirmBtn', () => runMigrateRequest(false)],
  ])) return;
  container.addEventListener('change', e => {
    const el = e.target;
    if (!el) return;
    if (el.id === 'rbProvider') {
      syncRemoteDraftFromDom();
      paintInsightsPanel();
      return;
    }
    if (el.id === 'migrateJsonlFile' && el.files?.[0]) {
      const file = el.files[0];
      insightsState.migrateJsonlFileName = file.name || '';
      file.text?.().then(text => {
        Object.assign(insightsState, {
          migrateJsonlContent: text,
          migratePreview: null,
          migratePreviewKey: '',
        });
        paintInsightsPanel();
      }).catch(() => toast(t('读取本地 JSONL 文件失败'), 'error'));
    }
  });
  container.addEventListener('input', e => {
    if (e.target?.id === 'migrateJsonlText') {
      insightsState.migrateJsonlContent = e.target.value;
    } else if (e.target?.id === 'migrateExternalPath') {
      insightsState.migratePath = e.target.value;
    }
  });
}

export function resetInsightsState() {
  if (insightsAbortController) {
    try { insightsAbortController.abort(); } catch {}
    insightsAbortController = null;
  }
  insightsRequestSeq += 1;
  activeContainer = null;
  insightsState = createInitialInsightsState();
}

export function renderInsightsPanel(container) {
  if (!container) return Promise.resolve(false);
  activeContainer = container;
  bindInsightsContainer(container);
  paintInsightsPanel();
  return hydrateInsightsData();
}
