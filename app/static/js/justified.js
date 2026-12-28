// Justified row layout (design-refresh-plan §3.3): equal-height, variable-width
// rows that preserve each item's original aspect ratio.
//
// Pure math only — no DOM access — so node --test can drive it directly.
// The caller supplies item aspect ratios; this module never measures images.

export const JUSTIFIED_GAP_PX = 4;
export const JUSTIFIED_ROW_GAP_PX = 16;
export const JUSTIFIED_FALLBACK_ASPECT = 1.33;
// File-type cards without intrinsic dimensions (ZIP/TXT/source) fall back to a
// squarer cell: a 4:3 placeholder read as the row's visual center next to
// portrait artwork, doubling its width for one small icon (fix plan I).
export const JUSTIFIED_FILE_FALLBACK_ASPECT = 1;
export const JUSTIFIED_MIN_ASPECT = 0.52;
// Row-level windowing defaults for 755k-scale justified browsing:
// activate virtualization once enough rows are loaded and keep ±1200px overscan.
export const VIRTUAL_ROW_THRESHOLD = 40;
export const VIRTUAL_ROW_OVERSCAN_PX = 1200;
export const JUSTIFIED_ROW_CHROME_ESTIMATE_PX = 52;

export function justifiedAspect(item) {
  const width = Number(item && item.width);
  const height = Number(item && item.height);
  if (Number.isFinite(width) && Number.isFinite(height) && width > 0 && height > 0) {
    const raw = width / height;
    return raw < JUSTIFIED_MIN_ASPECT ? JUSTIFIED_MIN_ASPECT : raw;
  }
  const mediaType = item && (item.media_type || (item.is_archive ? 'archive' : 'image'));
  if (mediaType === 'archive' || mediaType === 'text' || mediaType === 'source') {
    return JUSTIFIED_FILE_FALLBACK_ASPECT;
  }
  return JUSTIFIED_FALLBACK_ASPECT;
}

// Row height tiers (§3.3): gallery 200px / compact 140px on desktop, mobile 120px.
// The mobile column-count toggle is NOT a row-height contract: on mobile only
// 1 column uses this justified engine (full-width natural-aspect rows); 2/3
// columns render the fixed CSS grid in views.css, which repeats
// var(--mobile-grid-columns) so the chosen count is the real slot count.
export const JUSTIFIED_ROW_HEIGHTS = {
  desktop: {grid: 200, compact: 140},
  mobile: {grid: 120, compact: 84},
};

export function justifiedRowHeight(view, options = {}) {
  const breakpoint = options.mobile ? 'mobile' : 'desktop';
  const tiers = JUSTIFIED_ROW_HEIGHTS[breakpoint] || JUSTIFIED_ROW_HEIGHTS.desktop;
  return tiers[view] || tiers.grid;
}

// Build equal-height rows from items. A row closes once the accumulated aspect
// sum reaches containerWidth/targetRowHeight (§3.3 step 2); each member then
// renders at width = usable × aspect_i / Σaspect (usable = container width minus
// the gaps taken out first, step 3). The trailing row keeps the target height and
// natural widths — left-aligned, never stretched (step 4). mobileColumns=1 lays
// every item out as its own full-width row at natural aspect; that branch must
// run before the targetRowHeight guard so valid content can never be dropped
// just because the caller's row-height tier is unused (or 0) in single-column
// mode.
export function computeJustifiedRows(items, containerWidth, targetRowHeight, options = {}) {
  const source = Array.isArray(items) ? items : [];
  const len = source.length;
  if (options.mobileColumns === 1) {
    if (containerWidth <= 0 || len === 0) return [];
    const rows = [];
    for (let i = 0; i < len; i += 1) {
      const item = source[i];
      if (!item) continue;
      const aspect = justifiedAspect(item);
      const height = containerWidth / aspect;
      rows.push({
        items: [{item, width: containerWidth, height}],
        height,
        single: true,
      });
    }
    return rows;
  }
  if (containerWidth <= 0 || targetRowHeight <= 0 || len === 0) return [];
  const gap = options.gap === undefined ? JUSTIFIED_GAP_PX : options.gap;
  const rows = [];
  const rowItems = [];
  const rowAspects = [];
  let aspectSum = 0;
  const threshold = containerWidth / targetRowHeight;
  for (let i = 0; i < len; i += 1) {
    const item = source[i];
    if (!item) continue;
    const aspect = justifiedAspect(item);
    rowItems.push(item);
    rowAspects.push(aspect);
    aspectSum += aspect;
    if (aspectSum >= threshold) {
      const count = rowItems.length;
      const usable = containerWidth - gap * (count - 1);
      const height = usable / aspectSum;
      const cells = new Array(count);
      for (let j = 0; j < count; j += 1) {
        cells[j] = {
          item: rowItems[j],
          width: rowAspects[j] * height,
          height,
        };
      }
      rows.push({items: cells, height});
      rowItems.length = 0;
      rowAspects.length = 0;
      aspectSum = 0;
    }
  }
  const rem = rowItems.length;
  if (rem > 0) {
    const cells = new Array(rem);
    for (let j = 0; j < rem; j += 1) {
      cells[j] = {
        item: rowItems[j],
        width: rowAspects[j] * targetRowHeight,
        height: targetRowHeight,
      };
    }
    rows.push({items: cells, height: targetRowHeight, trailing: true});
  }
  return rows;
}

export function estimateRowHeightPx(row, chromePx = JUSTIFIED_ROW_CHROME_ESTIMATE_PX) {
  if (!row || typeof row !== 'object') return Math.max(40, Math.round(chromePx));
  const measured = Number(row.measuredHeight);
  if (Number.isFinite(measured) && measured > 0) return Math.round(measured);
  const direct = Number(row.height);
  if (Number.isFinite(direct) && direct > 0) {
    return Math.max(40, Math.round(direct) + Math.max(0, Math.round(chromePx)));
  }
  return Math.max(40, Math.round(chromePx));
}

// Compute cumulative vertical geometry for every justified row so O(log R)
// windowing can locate the visible band without touching offscreen DOM rects.
export function computeRowOffsets(rows, options = {}) {
  const source = Array.isArray(rows) ? rows : [];
  const rowGap = Number.isFinite(Number(options.rowGap)) ? Math.max(0, Number(options.rowGap)) : JUSTIFIED_ROW_GAP_PX;
  const chromePx = Number.isFinite(Number(options.chromePx))
    ? Math.max(0, Number(options.chromePx))
    : JUSTIFIED_ROW_CHROME_ESTIMATE_PX;
  const offsets = new Array(source.length);
  let y = 0;
  for (let i = 0; i < source.length; i += 1) {
    const height = estimateRowHeightPx(source[i], chromePx);
    const top = y;
    const bottom = top + height;
    offsets[i] = {index: i, top, bottom, height};
    y = bottom + (i + 1 < source.length ? rowGap : 0);
  }
  return {offsets, totalHeight: y};
}

// Binary-search the inclusive [start, end] row range overlapping
// [viewportTop - overscanPx, viewportBottom + overscanPx].
export function computeVisibleRowWindow(offsets, viewportTop, viewportBottom, overscanPx = VIRTUAL_ROW_OVERSCAN_PX) {
  const list = Array.isArray(offsets) ? offsets : [];
  const len = list.length;
  if (len === 0) return {start: 0, end: -1};
  const pad = Math.max(0, Number(overscanPx) || 0);
  const minY = Math.max(0, (Number(viewportTop) || 0) - pad);
  const maxY = Math.max(minY, (Number(viewportBottom) || 0) + pad);

  let lo = 0;
  let hi = len - 1;
  let start = len;
  while (lo <= hi) {
    const mid = (lo + hi) >>> 1;
    if (list[mid].bottom >= minY) {
      start = mid;
      hi = mid - 1;
    } else {
      lo = mid + 1;
    }
  }
  if (start >= len) return {start: len, end: len - 1};

  lo = start;
  hi = len - 1;
  let end = start - 1;
  while (lo <= hi) {
    const mid = (lo + hi) >>> 1;
    if (list[mid].top <= maxY) {
      end = mid;
      lo = mid + 1;
    } else {
      hi = mid - 1;
    }
  }
  return {start, end};
}

function sameJustifiedLayoutItem(a, b) {
  if (!a || !b) return false;
  if (String(a.id) !== String(b.id)) return false;
  return Math.abs(justifiedAspect(a) - justifiedAspect(b)) < 1e-9;
}

// Incremental justified relayout for single/local deletions and tail edits:
// Closed rows strictly preceding the first removed/changed item are mathematically
// invariant, so only the affected row and subsequent rows are recomputed.
export function recomputeJustifiedRowsIncremental(prevRows, nextItems, containerWidth, targetRowHeight, options = {}) {
  const nextSource = Array.isArray(nextItems) ? nextItems : [];
  if (nextSource.length === 0) {
    return {rows: [], preservedRowCount: 0, recomputedRowCount: 0, startItemIndex: 0};
  }
  if (!Array.isArray(prevRows) || prevRows.length === 0) {
    const full = computeJustifiedRows(nextSource, containerWidth, targetRowHeight, options);
    return {rows: full, preservedRowCount: 0, recomputedRowCount: full.length, startItemIndex: 0};
  }
  const maxPreserve = Number.isInteger(options.maxPreserveItemIndex)
    ? Math.max(0, options.maxPreserveItemIndex)
    : nextSource.length;

  let preservedRowCount = 0;
  let itemCursor = 0;
  for (let r = 0; r < prevRows.length; r += 1) {
    const row = prevRows[r];
    const cells = Array.isArray(row?.items) ? row.items : [];
    const count = cells.length;
    if (count === 0) break;
    if (itemCursor + count > nextSource.length || itemCursor + count > maxPreserve) break;
    // A trailing row can absorb following items if the list grew after it.
    if (row.trailing && itemCursor + count < nextSource.length) break;
    let matches = true;
    for (let c = 0; c < count; c += 1) {
      if (!sameJustifiedLayoutItem(cells[c]?.item, nextSource[itemCursor + c])) {
        matches = false;
        break;
      }
    }
    if (!matches) break;
    preservedRowCount += 1;
    itemCursor += count;
  }

  if (itemCursor === nextSource.length && preservedRowCount === prevRows.length) {
    return {
      rows: prevRows.slice(),
      preservedRowCount,
      recomputedRowCount: 0,
      startItemIndex: itemCursor,
    };
  }

  const kept = preservedRowCount > 0 ? prevRows.slice(0, preservedRowCount) : [];
  const suffixItems = itemCursor > 0 ? nextSource.slice(itemCursor) : nextSource;
  const suffixRows = computeJustifiedRows(suffixItems, containerWidth, targetRowHeight, options);
  return {
    rows: kept.concat(suffixRows),
    preservedRowCount,
    recomputedRowCount: suffixRows.length,
    startItemIndex: itemCursor,
  };
}
