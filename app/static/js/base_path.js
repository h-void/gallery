// Gateway base-path helper for fnOS unified reverse-proxy deployments.
// Reads `<meta name="gallery-base-path" content="">` (injected by the backend
// when GALLERY_BASE_PATH is configured, empty at root `/`), normalizes to ""
// or "/app/gallery", and provides idempotent path prefixing, stripping, and
// WebSocket URL construction.

const PROTOCOL_OR_SCHEME_RE = /^(?:[a-z][a-z0-9+.-]*:|\/\/)/i;

export function normalizeBasePath(raw) {
  if (raw == null) return '';
  const text = String(raw).trim();
  if (!text || text === '/') return '';
  if (PROTOCOL_OR_SCHEME_RE.test(text)) return '';
  if (/[?#\r\n\0\\]/.test(text)) return '';
  const segments = text.split('/').filter(Boolean);
  if (!segments.length) return '';
  for (let i = 0; i < segments.length; i += 1) {
    const seg = segments[i];
    if (seg === '.' || seg === '..') return '';
  }
  return '/' + segments.join('/');
}

export function getBasePath(doc = null) {
  const targetDoc = doc || (typeof document !== 'undefined' ? document : null);
  if (!targetDoc || typeof targetDoc.querySelector !== 'function') return '';
  const meta = targetDoc.querySelector('meta[name="gallery-base-path"]');
  if (!meta) return '';
  const raw = typeof meta.getAttribute === 'function'
    ? (meta.getAttribute('content') ?? meta.content ?? '')
    : (meta.content ?? '');
  return normalizeBasePath(raw);
}

function hasPrefixAtBoundary(pathname, base) {
  if (!base) return false;
  if (pathname === base) return true;
  if (!pathname.startsWith(base)) return false;
  const nextChar = pathname.charAt(base.length);
  return nextChar === '/' || nextChar === '?' || nextChar === '#';
}

export function withBasePath(path, baseOverride = undefined) {
  const raw = String(path ?? '');
  if (!raw) return '';
  if (PROTOCOL_OR_SCHEME_RE.test(raw)) return raw;
  const base = baseOverride !== undefined ? normalizeBasePath(baseOverride) : getBasePath();
  if (!base) return raw;
  if (!raw.startsWith('/')) return raw;
  if (hasPrefixAtBoundary(raw, base)) return raw;
  return base + raw;
}

export function stripBasePath(pathname, baseOverride = undefined) {
  const raw = String(pathname ?? '');
  const base = baseOverride !== undefined ? normalizeBasePath(baseOverride) : getBasePath();
  if (!base) return raw || '/';
  if (!raw) return '/';
  if (raw === base) return '/';
  if (raw.startsWith(base + '/')) {
    return raw.slice(base.length) || '/';
  }
  if (raw.startsWith(base + '?') || raw.startsWith(base + '#')) {
    return '/' + raw.slice(base.length);
  }
  return raw;
}

export function wsUrlWithBasePath(path, locOverride = null, baseOverride = undefined) {
  const loc = locOverride || (typeof location !== 'undefined' ? location : null);
  const proto = loc?.protocol === 'https:' ? 'wss:' : 'ws:';
  const host = loc?.host || 'localhost';
  const raw = String(path ?? '').trim();
  const normalizedPath = raw
    ? (raw.startsWith('/') ? raw : '/' + raw)
    : '/';
  const fullPath = withBasePath(normalizedPath, baseOverride);
  return `${proto}//${host}${fullPath}`;
}
