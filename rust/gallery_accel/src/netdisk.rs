use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::media_roots::{path_under_authorized_roots, MediaRoots};
use crate::pawchive::{record_external_receipt, ExternalBridge, ExternalReceipt, ReceiptOutcome};

pub const KEY_NETDISK_ENABLED: &str = "netdisk_enabled";
pub const KEY_NETDISK_AUTO_START: &str = "netdisk_auto_start";
pub const KEY_NETDISK_AUTO_IMPORT: &str = "netdisk_auto_import";
pub const KEY_NETDISK_CLEANUP_AFTER_IMPORT: &str = "netdisk_cleanup_after_import";
pub const KEY_NETDISK_STAGING_DIR: &str = "netdisk_staging_dir";
pub const KEY_NETDISK_IMPORT_DIR: &str = "netdisk_import_dir";
pub const KEY_NETDISK_CHECK_INTERVAL_SECS: &str = "netdisk_check_interval_secs";
pub const KEY_NETDISK_RESERVE_SPACE_GIB: &str = "netdisk_reserve_space_gib";
pub const KEY_NETDISK_BRIDGE_TOKEN_HASH: &str = "netdisk_bridge_token_hash";
// Private pairing material, never included in settings/status responses.
const KEY_NETDISK_BRIDGE_TOKEN: &str = "netdisk_bridge_token";
/// Set by the explicit "断开连接" action. While it is set the bridge exchange is
/// refused, so a disconnected install cannot keep reporting progress it is no
/// longer tracking.
pub const KEY_NETDISK_DISCONNECTED: &str = "netdisk_disconnected";

/// The bridge protocol this build speaks. The generated script carries the same
/// value, and a script that reports a different one is not trusted for the
/// capabilities this version relies on.
pub const NETDISK_PROTOCOL_VERSION: &str = "2";
pub const NETDISK_SCRIPT_VERSION: &str = "2.6";
pub const NETDISK_LOADER_VERSION: &str = "2";
/// Allow several missed ten-second ticks before declaring the script offline.
pub const NETDISK_HEARTBEAT_TIMEOUT_SECS: i64 = 60;

/// How many answered requests are kept per session for verbatim replay.
const BRIDGE_RESPONSE_WINDOW: i64 = 64;

/// How many times one command may be handed to the bridge before it is left
/// alone for a human. A side-effect command that keeps being re-sent without a
/// result is exactly the case the plan refuses to resolve by guessing.
const BRIDGE_COMMAND_ATTEMPT_CAP: i64 = 5;

/// Command states. `queued` has never been sent, `issued` is in flight,
/// `confirmed` has a result, and `uncertain` has been re-sent enough times that
/// Gallery must stop assuming anything about its effect.
pub const BRIDGE_COMMAND_QUEUED: &str = "queued";
pub const BRIDGE_COMMAND_ISSUED: &str = "issued";
pub const BRIDGE_COMMAND_CONFIRMED: &str = "confirmed";
pub const BRIDGE_COMMAND_UNCERTAIN: &str = "uncertain";

/// Actions whose effect cannot be undone by sending them again, so a retransmit
/// has to be recorded as uncertainty rather than as a fresh attempt.
const SIDE_EFFECT_ACTIONS: [&str; 2] = ["add_links", "remove"];

/// A request whose sequence number was already answered with different content,
/// or that contradicts the protocol. Maps to HTTP 409.
#[derive(Debug)]
pub struct BridgeConflict(pub String);

impl std::fmt::Display for BridgeConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for BridgeConflict {}

/// A malformed request. Maps to HTTP 400.
#[derive(Debug)]
pub struct BridgeInvalid(pub String);

impl std::fmt::Display for BridgeInvalid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for BridgeInvalid {}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct NetdiskSettings {
    pub enabled: bool,
    /// Submit a new task to the download list as soon as it is registered.
    /// Turning it off leaves the task at 待开始 until an explicit `start`.
    pub auto_start: bool,
    /// Allow a settled task to be imported without a manual confirmation. Only
    /// selectable once the installed script has passed the capability
    /// handshake, so it is refused at save time otherwise.
    pub auto_import: bool,
    /// Clean up staging files and issue remove command to the bridge after a task is fully imported.
    pub cleanup_after_import: bool,
    pub staging_dir: String,
    /// Where verified outputs are handed to the library. Optional: when empty
    /// the task's own target directory is used.
    pub import_dir: String,
    pub check_interval_secs: u64,
    pub reserve_space_gib: u64,
    pub bridge_configured: bool,
}

impl Default for NetdiskSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            auto_start: true,
            auto_import: false,
            cleanup_after_import: false,
            staging_dir: String::new(),
            import_dir: String::new(),
            check_interval_secs: 10,
            reserve_space_gib: 10,
            bridge_configured: false,
        }
    }
}

/// Largest decoded bridge payload Gallery accepts.
///
/// The HTTP body limit in the route is separate and larger, because form
/// encoding inflates the payload; this one is checked after decoding so a
/// request cannot spend the parse on a body that will be refused anyway.
pub const NETDISK_BRIDGE_PAYLOAD_MAX_BYTES: usize = 256 * 1024;

/// Whether the operator explicitly disconnected the bridge.
///
/// A missing key means "connected": installs that never used the action must
/// not start out refusing their own bridge.
pub fn netdisk_is_disconnected(conn: &Connection) -> Result<bool> {
    let value: Option<String> = conn
        .query_row(
            "SELECT value FROM app_settings WHERE key = ?1",
            params![KEY_NETDISK_DISCONNECTED],
            |row| row.get(0),
        )
        .optional()?;
    Ok(value
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false))
}

/// Record the explicit disconnect/connect decision.
pub fn set_netdisk_disconnected(conn: &Connection, disconnected: bool) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS app_settings (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL,
            updated_at INTEGER NOT NULL
        );",
    )?;
    conn.execute(
        "INSERT INTO app_settings (key, value, updated_at) VALUES (?1, ?2, strftime('%s','now'))
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
        params![
            KEY_NETDISK_DISCONNECTED,
            if disconnected { "1" } else { "0" }
        ],
    )?;
    Ok(())
}

pub fn load_netdisk_settings(conn: &Connection) -> Result<NetdiskSettings> {
    const QUERY: &str = "SELECT key, value FROM app_settings
         WHERE key IN (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)";
    let mut stmt = match conn.prepare_cached(QUERY) {
        Ok(stmt) => stmt,
        Err(rusqlite::Error::SqliteFailure(_, Some(ref msg))) if msg.contains("no such table") => {
            return Ok(NetdiskSettings::default());
        }
        Err(err) => return Err(err.into()),
    };

    let mut values: HashMap<String, String> = HashMap::with_capacity(9);
    let rows = stmt.query_map(
        params![
            KEY_NETDISK_ENABLED,
            KEY_NETDISK_AUTO_START,
            KEY_NETDISK_AUTO_IMPORT,
            KEY_NETDISK_CLEANUP_AFTER_IMPORT,
            KEY_NETDISK_STAGING_DIR,
            KEY_NETDISK_IMPORT_DIR,
            KEY_NETDISK_CHECK_INTERVAL_SECS,
            KEY_NETDISK_RESERVE_SPACE_GIB,
            KEY_NETDISK_BRIDGE_TOKEN_HASH,
        ],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
    )?;
    for row in rows {
        let (key, value) = row?;
        values.insert(key, value);
    }

    let parse_bool = |key: &str, default: bool| -> bool {
        values
            .get(key)
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(default)
    };

    let enabled = parse_bool(KEY_NETDISK_ENABLED, false);
    // 自动开始 defaults to on and 下载后入库 to off; an absent key is the
    // default, not "false", because the plan's default for the first is 开启.
    let auto_start = parse_bool(KEY_NETDISK_AUTO_START, true);
    let auto_import = parse_bool(KEY_NETDISK_AUTO_IMPORT, false);
    let cleanup_after_import = parse_bool(KEY_NETDISK_CLEANUP_AFTER_IMPORT, false);

    let staging_dir = values.remove(KEY_NETDISK_STAGING_DIR).unwrap_or_default();

    let import_dir = values.remove(KEY_NETDISK_IMPORT_DIR).unwrap_or_default();

    let check_interval_secs = values
        .get(KEY_NETDISK_CHECK_INTERVAL_SECS)
        .and_then(|v| v.parse().ok())
        .unwrap_or(10)
        .clamp(5, 300);

    let reserve_space_gib = values
        .get(KEY_NETDISK_RESERVE_SPACE_GIB)
        .and_then(|v| v.parse().ok())
        .unwrap_or(10)
        .max(1);

    let bridge_configured = values
        .get(KEY_NETDISK_BRIDGE_TOKEN_HASH)
        .map(|v| !v.trim().is_empty())
        .unwrap_or(false);

    Ok(NetdiskSettings {
        enabled,
        auto_start,
        auto_import,
        cleanup_after_import,
        staging_dir,
        import_dir,
        check_interval_secs,
        reserve_space_gib,
        bridge_configured,
    })
}

/// Resolve the default netdisk staging directory under the primary authorized media root.
/// Defaults to `<first_media_root>/.staging`.
pub fn resolve_netdisk_staging_directory(roots: &MediaRoots) -> Option<PathBuf> {
    for real in &roots.real_paths {
        let trimmed = real.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed).join(".staging"));
        }
    }
    for root in &roots.roots {
        let trimmed = root.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed).join(".staging"));
        }
    }
    None
}

/// Ensure the default `.staging` directory exists, creating it if needed.
pub fn ensure_netdisk_staging_directory(roots: &MediaRoots) -> Result<Option<PathBuf>> {
    let Some(staging_dir) = resolve_netdisk_staging_directory(roots) else {
        return Ok(None);
    };
    if !staging_dir.exists() {
        std::fs::create_dir_all(&staging_dir)?;
    }
    Ok(Some(staging_dir))
}

pub fn save_netdisk_settings(conn: &Connection, settings: &NetdiskSettings) -> Result<()> {
    for (name, path) in [
        ("暂存目录", &settings.staging_dir),
        ("入库目录", &settings.import_dir),
    ] {
        if !path.trim().is_empty() {
            validate_download_directory(path, name)?;
        }
    }
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS app_settings (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL,
            updated_at INTEGER NOT NULL
        );",
    )?;

    // 下载后入库 and 入库后清理 are only meaningful once the installed script has proved it can
    // report real download paths and complete snapshots. Accepting the switch
    // before that would let an import or cleanup be enabled on a bridge that cannot
    // support it.
    if settings.auto_import || settings.cleanup_after_import {
        ensure_netdisk_bridge_schema(conn)?;
        if !bridge_capabilities_trusted(conn, default_bridge_identity())? {
            let label = if settings.auto_import {
                "下载后入库"
            } else {
                "入库后清理"
            };
            return Err(anyhow!(
                "{label}需要本地下载器桥先通过能力握手，当前尚未验证"
            ));
        }
    }

    let entries = [
        (
            KEY_NETDISK_ENABLED,
            if settings.enabled { "1" } else { "0" },
        ),
        (
            KEY_NETDISK_AUTO_START,
            if settings.auto_start { "1" } else { "0" },
        ),
        (
            KEY_NETDISK_AUTO_IMPORT,
            if settings.auto_import { "1" } else { "0" },
        ),
        (
            KEY_NETDISK_CLEANUP_AFTER_IMPORT,
            if settings.cleanup_after_import {
                "1"
            } else {
                "0"
            },
        ),
        (KEY_NETDISK_STAGING_DIR, settings.staging_dir.trim()),
        (KEY_NETDISK_IMPORT_DIR, settings.import_dir.trim()),
        (
            KEY_NETDISK_CHECK_INTERVAL_SECS,
            &settings.check_interval_secs.clamp(5, 300).to_string(),
        ),
        (
            KEY_NETDISK_RESERVE_SPACE_GIB,
            &settings.reserve_space_gib.max(1).to_string(),
        ),
    ];

    for (k, v) in entries {
        conn.execute(
            "INSERT INTO app_settings (key, value, updated_at) VALUES (?1, ?2, strftime('%s','now'))
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
            params![k, v],
        )?;
    }

    Ok(())
}

fn normalize_path_for_system_check(raw: &str) -> String {
    let mut normalized = raw.trim().replace('\\', "/");
    if let Some(rest) = normalized.strip_prefix("//?/") {
        normalized = rest.to_string();
    }
    while normalized.len() > 1 && normalized.ends_with('/') {
        normalized.pop();
    }
    normalized
}

fn is_root_directory_normalized(normalized: &str) -> bool {
    if normalized.is_empty() || normalized == "/" {
        return true;
    }
    let bytes = normalized.as_bytes();
    bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

fn is_system_directory_normalized(normalized: &str) -> bool {
    let bytes = normalized.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let rest = normalized[2..].trim_start_matches('/');
        if rest.is_empty() {
            return false;
        }
        let first = rest.split('/').next().unwrap_or("").to_ascii_lowercase();
        return matches!(
            first.as_str(),
            "windows"
                | "program files"
                | "program files (x86)"
                | "programdata"
                | "system volume information"
                | "$recycle.bin"
                | "recovery"
                | "boot"
        );
    }
    if let Some(rest) = normalized.strip_prefix('/') {
        let mut parts = rest.split('/').filter(|part| !part.is_empty());
        let Some(first) = parts.next() else {
            return false;
        };
        if first == "var" {
            return !matches!(parts.next(), Some("tmp" | "folders"));
        }
        return matches!(
            first,
            "bin"
                | "boot"
                | "dev"
                | "etc"
                | "lib"
                | "lib32"
                | "lib64"
                | "libx32"
                | "proc"
                | "root"
                | "run"
                | "sbin"
                | "sys"
        );
    }
    false
}

fn is_root_or_system_directory(raw: &str, path: &Path) -> bool {
    let normalized = normalize_path_for_system_check(raw);
    if is_root_directory_normalized(&normalized) || is_system_directory_normalized(&normalized) {
        return true;
    }
    // Also inspect the canonical target of the deepest existing ancestor so a
    // symlink pointing into a system directory cannot bypass the logical check.
    // Do not reject solely because a non-existent path walks up to `/` or `C:`.
    let mut existing = path.to_path_buf();
    let mut walked_up = false;
    while !existing.exists() {
        walked_up = true;
        if !existing.pop() {
            return false;
        }
    }
    let Ok(canonical) = crate::fs_util::safe_canonicalize(&existing) else {
        return false;
    };
    let canon_norm = normalize_path_for_system_check(&canonical.to_string_lossy());
    if !walked_up && is_root_directory_normalized(&canon_norm) {
        return true;
    }
    is_system_directory_normalized(&canon_norm)
}

pub fn validate_download_directory(raw: &str, label: &str) -> Result<()> {
    let raw = raw.trim();
    let path = Path::new(raw);
    if raw.is_empty()
        || (!path.is_absolute() && !raw.starts_with('/'))
        || raw.chars().any(char::is_control)
        || raw.split(['/', '\\']).any(|part| part == "..")
    {
        return Err(anyhow!(
            "{label}必须是绝对路径，且不能包含上级目录或控制字符"
        ));
    }
    if crate::media_roots::is_persistent_data_path(path) {
        return Err(anyhow!("{label}不能在程序数据目录内"));
    }
    if is_root_or_system_directory(raw, path) {
        return Err(anyhow!("{label}不能在系统目录内"));
    }
    Ok(())
}

/// Generate and save a new 32-byte hex pairing token for the Event Scripter bridge.
/// Keeps the pairing material for repeatable script retrieval and its verification hash.
pub fn rotate_bridge_token(conn: &Connection) -> Result<String> {
    ensure_netdisk_bridge_schema(conn)?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS app_settings (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL,
            updated_at INTEGER NOT NULL
        );",
    )?;

    use std::fmt::Write;
    let mut raw_bytes = [0u8; 32];
    for b in &mut raw_bytes {
        *b = (uuid::Uuid::new_v4().as_u128() & 0xFF) as u8;
    }
    let mut token = String::with_capacity(64);
    for b in raw_bytes {
        write!(&mut token, "{:02x}", b)?;
    }

    let mut hasher = Sha256::new();
    hasher.update(token.as_bytes());
    let token_hash = format!("{:x}", hasher.finalize());

    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "INSERT INTO app_settings (key, value, updated_at) VALUES (?1, ?2, strftime('%s','now'))
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
        params![KEY_NETDISK_BRIDGE_TOKEN_HASH, token_hash],
    )?;
    tx.execute(
        "INSERT INTO app_settings (key, value, updated_at) VALUES (?1, ?2, strftime('%s','now'))
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
        params![KEY_NETDISK_BRIDGE_TOKEN, token],
    )?;
    // A previous handshake cannot authenticate a newly generated script.
    tx.execute("UPDATE netdisk_bridge_sessions SET handshaked = 0", [])?;
    tx.commit()?;

    Ok(token)
}

/// Return the existing pairing material without changing sessions or credentials.
pub fn saved_bridge_token(conn: &Connection) -> Result<Option<String>> {
    let token: Option<String> = conn
        .query_row(
            "SELECT value FROM app_settings WHERE key = ?1",
            [KEY_NETDISK_BRIDGE_TOKEN],
            |row| row.get(0),
        )
        .optional()?;
    match token {
        Some(token) if verify_bridge_token(conn, &token)? => Ok(Some(token)),
        _ => Ok(None),
    }
}

/// Recover hash-only installations from an authenticated heartbeat, without re-pairing.
pub fn remember_bridge_token(conn: &Connection, token: &str) -> Result<()> {
    if !verify_bridge_token(conn, token)? {
        return Err(anyhow!("invalid bridge pairing token"));
    }
    conn.execute(
        "INSERT INTO app_settings (key, value, updated_at) VALUES (?1, ?2, strftime('%s','now'))
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at
         WHERE app_settings.value <> excluded.value",
        params![KEY_NETDISK_BRIDGE_TOKEN, token.trim()],
    )?;
    Ok(())
}

/// Verify whether the provided token matches the configured bridge token hash.
pub fn verify_bridge_token(conn: &Connection, provided_token: &str) -> Result<bool> {
    let token_trimmed = provided_token.trim();
    if token_trimmed.is_empty() {
        return Ok(false);
    }

    let stored_hash: Option<String> = conn
        .query_row(
            "SELECT value FROM app_settings WHERE key = ?1",
            params![KEY_NETDISK_BRIDGE_TOKEN_HASH],
            |r| r.get(0),
        )
        .optional()?;

    let Some(stored_hash) = stored_hash else {
        return Ok(false);
    };

    let mut hasher = Sha256::new();
    hasher.update(token_trimmed.as_bytes());
    let provided_hash = format!("{:x}", hasher.finalize());

    // Constant time comparison to prevent timing attacks
    let matches = stored_hash.len() == provided_hash.len()
        && stored_hash
            .bytes()
            .zip(provided_hash.bytes())
            .fold(0, |acc, (a, b)| acc | (a ^ b))
            == 0;

    Ok(matches)
}

/// The Event Scripter body. Kept as a separate source file so the JavaScript can
/// be executed by a real engine in tests instead of only pattern-matched here.
const SCRIPT_TEMPLATE: &str = include_str!("netdisk_bridge_template.js");
/// The small auto-updating Event Scripter loader pasted once into JDownloader.
const LOADER_TEMPLATE: &str = include_str!("netdisk_bridge_loader_template.js");

static BRIDGE_SCRIPT_REVISION: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Compute the lowercase hex SHA-256 digest of `data`.
pub fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    format!("{:x}", hasher.finalize())
}

/// Pure-Rust RFC 2104 HMAC-SHA256 returning a 64-character lowercase hex string.
pub fn hmac_sha256_hex(key: &[u8], msg: &[u8]) -> String {
    const BLOCK_SIZE: usize = 64;
    let mut key_block = [0u8; BLOCK_SIZE];
    if key.len() > BLOCK_SIZE {
        let hashed = Sha256::digest(key);
        key_block[..hashed.len()].copy_from_slice(&hashed);
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; BLOCK_SIZE];
    let mut opad = [0x5cu8; BLOCK_SIZE];
    for i in 0..BLOCK_SIZE {
        ipad[i] ^= key_block[i];
        opad[i] ^= key_block[i];
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(msg);
    let inner_digest = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_digest);
    format!("{:x}", outer.finalize())
}

/// Deterministic SHA-256 revision fingerprint of the shipped bridge template.
pub fn bridge_script_revision() -> &'static str {
    BRIDGE_SCRIPT_REVISION
        .get_or_init(|| {
            let material =
                format!("{NETDISK_PROTOCOL_VERSION}\n{NETDISK_SCRIPT_VERSION}\n{SCRIPT_TEMPLATE}");
            sha256_hex(material.as_bytes())
        })
        .as_str()
}

/// Escape a value for use inside a double-quoted JavaScript string literal.
///
/// The JSON string encoding is a subset of the JavaScript one, so reusing it
/// keeps a token or a URL from ending the literal and starting new code. The
/// surrounding quotes come from the template, so they are stripped here.
fn js_string_body(value: &str) -> String {
    let encoded = serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_string());
    encoded
        .strip_prefix('"')
        .and_then(|inner| inner.strip_suffix('"'))
        .unwrap_or("")
        .to_string()
}

/// Strictly validate and normalize a loopback `http://` base URL.
///
/// Only `http://127.0.0.1[:port]`, `http://localhost[:port]`, and
/// `http://[::1][:port]` with no userinfo, path (other than empty/`/`), query,
/// or fragment are accepted.
pub fn normalize_loopback_base_url(raw: &str) -> Result<String> {
    if raw.chars().any(|c| c.is_control()) {
        return Err(anyhow::Error::new(BridgeInvalid(
            "base_url must not contain control characters".to_string(),
        )));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_whitespace()) {
        return Err(anyhow::Error::new(BridgeInvalid(
            "base_url must be a loopback http:// URL".to_string(),
        )));
    }
    if trimmed.contains('@')
        || trimmed.contains('?')
        || trimmed.contains('#')
        || trimmed.contains('\\')
    {
        return Err(anyhow::Error::new(BridgeInvalid(
            "base_url must not contain userinfo, query, fragment, or backslashes".to_string(),
        )));
    }
    let rest = if let Some(after) = trimmed.strip_prefix("http://") {
        after
    } else if trimmed
        .as_bytes()
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"http://"))
    {
        &trimmed[7..]
    } else {
        return Err(anyhow::Error::new(BridgeInvalid(
            "base_url must use http:// on loopback".to_string(),
        )));
    };
    let authority = rest.strip_suffix('/').unwrap_or(rest);
    if authority.is_empty() || authority.contains('/') {
        return Err(anyhow::Error::new(BridgeInvalid(
            "base_url must not include a path".to_string(),
        )));
    }
    let (host, port_str) = if let Some(after_bracket) = authority.strip_prefix("[::1]") {
        if after_bracket.is_empty() {
            ("[::1]", None)
        } else if let Some(port) = after_bracket.strip_prefix(':') {
            ("[::1]", Some(port))
        } else {
            return Err(anyhow::Error::new(BridgeInvalid(
                "base_url host must be 127.0.0.1, localhost, or [::1]".to_string(),
            )));
        }
    } else {
        let (raw_host, port_opt) = match authority.split_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (authority, None),
        };
        let canonical_host = if raw_host == "127.0.0.1" {
            "127.0.0.1"
        } else if raw_host.eq_ignore_ascii_case("localhost") {
            "localhost"
        } else {
            return Err(anyhow::Error::new(BridgeInvalid(
                "base_url host must be 127.0.0.1, localhost, or [::1]".to_string(),
            )));
        };
        (canonical_host, port_opt)
    };

    let normalized = if let Some(port_raw) = port_str {
        if port_raw.is_empty()
            || port_raw.starts_with('0')
            || !port_raw.bytes().all(|b| b.is_ascii_digit())
        {
            return Err(anyhow::Error::new(BridgeInvalid(
                "base_url port must be a valid TCP port (1-65535)".to_string(),
            )));
        }
        let port: u16 = port_raw.parse().map_err(|_| {
            anyhow::Error::new(BridgeInvalid(
                "base_url port must be a valid TCP port (1-65535)".to_string(),
            ))
        })?;
        if port == 0 {
            return Err(anyhow::Error::new(BridgeInvalid(
                "base_url port must be between 1 and 65535".to_string(),
            )));
        }
        format!("http://{host}:{port}")
    } else {
        format!("http://{host}")
    };

    let parsed = url::Url::parse(&normalized)
        .map_err(|_| anyhow::Error::new(BridgeInvalid("invalid loopback base_url".to_string())))?;
    if parsed.scheme() != "http"
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || (parsed.path() != "" && parsed.path() != "/")
    {
        return Err(anyhow::Error::new(BridgeInvalid(
            "invalid loopback base_url".to_string(),
        )));
    }
    Ok(normalized)
}

/// Generate the JDownloader Event Scripter JavaScript to synchronize with Gallery.
pub fn generate_event_scripter_script(token: &str, base_url: &str) -> String {
    let clean_base = base_url.trim_end_matches('/');
    SCRIPT_TEMPLATE
        .replace("__GALLERY_BRIDGE_TOKEN__", &js_string_body(token))
        .replace(
            "__GALLERY_BRIDGE_URL__",
            &js_string_body(&format!("{clean_base}/api/netdisk/bridge/exchange")),
        )
        .replace("__GALLERY_BRIDGE_PROTOCOL__", NETDISK_PROTOCOL_VERSION)
        .replace("__GALLERY_BRIDGE_SCRIPT_VERSION__", NETDISK_SCRIPT_VERSION)
}

/// Generate the small auto-updating Event Scripter loader pasted once into JDownloader.
pub fn generate_event_scripter_loader(token: &str, base_url: &str) -> String {
    let clean_base = base_url.trim_end_matches('/');
    LOADER_TEMPLATE
        .replace("__GALLERY_BRIDGE_TOKEN__", &js_string_body(token))
        .replace("__GALLERY_BRIDGE_BASE_URL__", &js_string_body(clean_base))
        .replace(
            "__GALLERY_BRIDGE_PROTOCOL__",
            &js_string_body(NETDISK_PROTOCOL_VERSION),
        )
        .replace(
            "__GALLERY_BRIDGE_LOADER_VERSION__",
            &js_string_body(NETDISK_LOADER_VERSION),
        )
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SignedBridgeScriptBundle {
    pub ok: bool,
    pub protocol_version: String,
    pub script_version: String,
    pub script_revision: String,
    pub script_sha256: String,
    pub hmac_sha256: String,
    pub script: String,
}

/// Build an HMAC-SHA256 + SHA-256 signed bridge script bundle for a loopback base URL.
pub fn signed_bridge_script_bundle(
    token: &str,
    base_url: &str,
) -> Result<SignedBridgeScriptBundle> {
    if token.trim().is_empty() {
        return Err(anyhow::Error::new(BridgeInvalid(
            "bridge pairing token is required".to_string(),
        )));
    }
    let clean_base = normalize_loopback_base_url(base_url)?;
    let script = generate_event_scripter_script(token, &clean_base);
    let revision = bridge_script_revision();
    let script_sha256 = sha256_hex(script.as_bytes());
    let signing_input = format!(
        "gallery-bridge-script-v1\n{NETDISK_PROTOCOL_VERSION}\n{NETDISK_SCRIPT_VERSION}\n{revision}\n{script_sha256}\n{script}"
    );
    let hmac_sha256 = hmac_sha256_hex(token.as_bytes(), signing_input.as_bytes());
    Ok(SignedBridgeScriptBundle {
        ok: true,
        protocol_version: NETDISK_PROTOCOL_VERSION.to_string(),
        script_version: NETDISK_SCRIPT_VERSION.to_string(),
        script_revision: revision.to_string(),
        script_sha256,
        hmac_sha256,
        script,
    })
}

/// What the running script says it can do.
///
/// Reported on the handshake and stored, so Gallery never enables a capability
/// the installed script never had. A script that cannot report download paths,
/// for example, must not be allowed to settle an import.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct BridgeCapabilities {
    pub script_version: String,
    pub protocol_version: String,
    pub supports_commands: bool,
    pub supports_pagination: bool,
    pub supports_download_path: bool,
    pub supports_snapshot: bool,
    pub max_page_size: u32,
    /// The request budget the script reports for one exchange, in
    /// milliseconds. 0 means "no hard timeout", not "bounded". Script 2.5
    /// reports 5000 when JD's Java runtime backs the request, and 0 when it
    /// cannot. Gallery records what the handshake said instead of assuming a
    /// budget it never saw.
    pub request_timeout_ms: u32,
    /// JD's own `LINKGRABBER_AUTO_START_ENABLED`, as the script read it.
    ///
    /// `None` is "the script could not read it", which is not the same as
    /// "it is off". `moveToDownloadlist` consults that global setting, so a move
    /// performed while it is on (or while its value is unknown) starts whatever
    /// else is queued in the user's JD. The plan therefore requires a verifiable
    /// pre-check before every move, and this field is the only evidence Gallery
    /// can get: it never reads or writes JD's configuration itself.
    pub linkgrabber_auto_start_enabled: Option<bool>,
}

impl BridgeCapabilities {
    /// Whether this handshake is good enough to settle anything. An unknown or
    /// mismatched protocol version keeps the bridge in report-only mode.
    pub fn is_trusted(&self) -> bool {
        self.protocol_version == NETDISK_PROTOCOL_VERSION
            && self.supports_commands
            && self.supports_pagination
            && self.supports_download_path
            && self.supports_snapshot
    }

    /// Whether moving links in is safe with respect to JD's global auto-start.
    ///
    /// Only a reported `false` passes. Unknown counts as unsafe: the whole point
    /// of the pre-check is that a move which cannot be shown to be isolated does
    /// not happen, and a move that starts the user's other downloads is not
    /// something to discover afterwards.
    pub fn move_is_isolated(&self) -> bool {
        self.linkgrabber_auto_start_enabled == Some(false)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BridgeExchangePayload {
    #[serde(default = "default_version")]
    pub version: String,
    #[serde(default = "default_bridge_id")]
    pub bridge_id: String,
    #[serde(default)]
    pub session_id: String,
    #[serde(default)]
    pub seq: u64,
    #[serde(default)]
    pub ack: u64,
    /// Command identities acknowledged by the bridge. This is deliberately
    /// separate from `ack`, which acknowledges the transport sequence.
    #[serde(default)]
    pub command_acks: Vec<String>,
    #[serde(default)]
    pub command_results: Vec<BridgeCommandResult>,
    #[serde(default)]
    pub capabilities: Option<BridgeCapabilities>,
    #[serde(default)]
    pub pages: Vec<BridgeSnapshotPage>,
}

impl Default for BridgeExchangePayload {
    fn default() -> Self {
        Self {
            version: default_version(),
            bridge_id: default_bridge_id(),
            session_id: String::new(),
            seq: 0,
            ack: 0,
            command_acks: Vec::new(),
            command_results: Vec::new(),
            capabilities: None,
            pages: Vec::new(),
        }
    }
}

fn default_version() -> String {
    NETDISK_PROTOCOL_VERSION.to_string()
}

fn default_bridge_id() -> String {
    "jd-local".to_string()
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct BridgeLinkStatus {
    /// JD's link UUID. Opaque text: it is never parsed as a number and never
    /// used to look up a local row.
    pub link_id: String,
    pub name: String,
    pub status: String,
    pub finished: bool,
    pub running: bool,
    pub skipped: bool,
    pub extraction_status: String,
    /// The file the transfer actually produced. Empty means unknown, and an
    /// unknown path never settles anything.
    pub download_path: String,
    pub bytes_loaded: u64,
    pub bytes_total: u64,
    pub bytes_total_verified: u64,
    /// Set by the script when JD handed back an id that JavaScript could not
    /// hold exactly. Such a record is reported, never acted on.
    pub unsafe_id: bool,
    pub error: Option<String>,
}

impl BridgeLinkStatus {
    fn is_failed(&self) -> bool {
        if self.error.as_deref().is_some_and(|e| !e.trim().is_empty()) {
            return true;
        }
        let status = self.status.to_ascii_uppercase();
        status.contains("FAIL")
            || status.contains("ERROR")
            || status.contains("OFFLINE")
            || status == "INVALID"
    }

    /// An acceptable terminal state. Deliberately not "the status text says
    /// finished": FINISHED_MIRROR means another mirror delivered the bytes, and
    /// this path may hold nothing, so it is reported but not trusted here.
    fn is_completed(&self) -> bool {
        if !self.finished {
            return false;
        }
        if self.skipped || self.running {
            return false;
        }
        let status = self.status.to_ascii_uppercase();
        if status.contains("MIRROR") {
            return false;
        }
        if status.is_empty() {
            return true;
        }
        matches!(
            status.as_str(),
            "FINISHED"
                | "FINISHED_CRC32"
                | "FINISHED_MD5"
                | "FINISHED_SHA1"
                | "FINISHED_SHA224"
                | "FINISHED_SHA256"
                | "FINISHED_SHA384"
                | "FINISHED_SHA512"
                | "FINISHED_WHIRLPOOL"
                | "SUCCESS"
                | "COMPLETED"
        )
    }

    /// JD can retain archive-specific extraction settings from previous tasks.
    /// A completed extraction does not invalidate the verified source archive;
    /// running, failed, or unknown states still block settlement.
    fn extraction_blocks_import(&self) -> bool {
        let state = self.extraction_status.to_ascii_uppercase();
        if state.is_empty() {
            return false;
        }
        !matches!(
            state.as_str(),
            "NONE" | "NOT_EXTRACTED" | "FALSE" | "0" | "SUCCESSFUL"
        )
    }

    /// Structural shape of a JDownloader synthetic empty-folder placeholder
    /// before checking final status (zero bytes, not finished/running/unsafe,
    /// and a recognized empty-folder placeholder name prefix).
    fn is_empty_folder_placeholder_candidate(&self) -> bool {
        if self.finished || self.running || self.unsafe_id || self.link_id.trim().is_empty() {
            return false;
        }
        if self.bytes_loaded != 0 || self.bytes_total != 0 || self.bytes_total_verified != 0 {
            return false;
        }
        let name = self.name.trim();
        let candidate = if !name.is_empty() {
            name
        } else {
            Path::new(self.download_path.trim())
                .file_name()
                .and_then(|v| v.to_str())
                .unwrap_or("")
                .trim()
        };
        is_empty_folder_placeholder_name(candidate)
    }

    /// Synthetic empty-folder placeholder emitted by JDownloader cloud-folder
    /// crawlers (e.g. Google Drive `空文件夹!<id>_...` reported as `OFFLINE`
    /// with zero bytes). Narrow and fail-closed: real missing files never match.
    pub fn is_empty_folder_placeholder(&self) -> bool {
        self.is_empty_folder_placeholder_candidate()
            && self.status.to_ascii_uppercase().contains("OFFLINE")
    }

    /// True when this observation proves the link is a real file (or non-empty /
    /// non-OFFLINE / unsafe link) rather than a synthetic empty-folder dummy.
    /// An unprobed zero-byte placeholder candidate with an empty status is not
    /// marked as a real file so its transition from `""` -> `"OFFLINE"` stays
    /// valid, whereas any real filename, non-zero byte count, or non-OFFLINE
    /// status permanently disqualifies that `link_id` from placeholder exemption.
    fn is_confirmed_non_placeholder(&self) -> bool {
        if !self.is_empty_folder_placeholder_candidate() {
            return true;
        }
        let status = self.status.trim();
        !status.is_empty() && !status.to_ascii_uppercase().contains("OFFLINE")
    }
}

fn is_empty_folder_placeholder_name(name: &str) -> bool {
    name.starts_with("空文件夹!")
        || name.starts_with("空文件夹！")
        || name.starts_with("空資料夾!")
        || name.starts_with("空資料夾！")
        || (name.len() >= 13 && name.as_bytes()[..13].eq_ignore_ascii_case(b"empty folder!"))
}

/// One page of one job's manifest snapshot.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct BridgeSnapshotPage {
    /// The Gallery task this page belongs to. The only identity accepted: a
    /// numeric id that happens to match a local row is not a match.
    pub job_id: String,
    /// Echoed back from the command that created the task. Zero means the
    /// script did not carry it; the frozen version on the task is then the only
    /// authority.
    pub manifest_version: i64,
    pub snapshot_id: String,
    pub page_index: u32,
    pub total_count: u32,
    pub complete: bool,
    /// The full identity set, sent once on page 0. Gallery freezes it, so a
    /// later tick that sees a different set is a changed manifest.
    pub expected: Vec<String>,
    pub records: Vec<BridgeLinkStatus>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct BridgeCommandResult {
    pub command_id: String,
    pub ok: bool,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BridgeCommand {
    pub command_id: String,
    pub job_id: String,
    pub action: String,
    #[serde(default)]
    pub params: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BridgeExchangeResponse {
    pub ok: bool,
    pub ack: u64,
    pub settled_receipts: usize,
    #[serde(default)]
    pub errors: usize,
    #[serde(default)]
    pub rejected: usize,
    /// True when this response is the stored answer to an earlier request with
    /// the same session and sequence number.
    #[serde(default)]
    pub replayed: bool,
    #[serde(default)]
    pub script_revision: String,
    pub commands: Vec<BridgeCommand>,
    #[serde(default)]
    pub tasks: Vec<serde_json::Value>,
}

/// A Gallery task handed to the bridge.
///
/// The task is the only thing that ties a report to a work: its identity, the
/// manifest version frozen when it was issued, and the output identity set the
/// bridge resolved. Nothing in a report is allowed to name a work directly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BridgeTask {
    pub task_id: String,
    pub bridge_id: String,
    pub session_id: String,
    pub work_id: String,
    pub post_id: i64,
    pub manifest_version: i64,
    pub expected: Vec<String>,
    /// The share links this task was registered with. Frozen with the task, so
    /// an explicit `start` submits exactly what was reviewed rather than
    /// re-reading the artist's link list.
    pub links: Vec<String>,
    pub password: Option<String>,
    pub state: String,
}

impl BridgeTask {
    pub fn package_name(&self) -> String {
        format!("gallery-{}", self.task_id)
    }
}

/// A registered task that has not been handed to the download list yet. It is
/// the state 自动开始 off leaves a task in ("待开始").
pub const BRIDGE_TASK_REGISTERED: &str = "issued";
/// The `add_links` command for this task has been queued.
pub const BRIDGE_TASK_SUBMITTED: &str = "submitted";
/// A settled task: its receipt was accepted against the frozen manifest.
pub const BRIDGE_TASK_SETTLED: &str = "confirmed";
/// A task explicitly removed before settlement. Excluded from active listings,
/// start directives, session adoption, and exchange settlement, while keeping
/// the row (and any queued JD `remove` command) intact.
pub const BRIDGE_TASK_REMOVED: &str = "removed";

/// The merged state of one job's snapshot.
#[derive(Debug, Clone, Default)]
struct SnapshotState {
    complete: bool,
    records: Vec<BridgeLinkStatus>,
    /// Records whose status changed on this exchange, so a failure is reported
    /// once rather than on every tick.
    changed: Vec<BridgeLinkStatus>,
}

static NETDISK_SCHEMA_INITIALIZED_DBS: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashSet<String>>,
> = std::sync::OnceLock::new();

/// Initialize the durable tables the local bridge needs.
pub fn ensure_netdisk_bridge_schema(conn: &Connection) -> Result<()> {
    let db_key = conn
        .path()
        .filter(|path| !path.is_empty())
        .map(|path| path.replace('\\', "/"));
    if let Some(ref key) = db_key {
        let already = NETDISK_SCHEMA_INITIALIZED_DBS
            .get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()))
            .lock()
            .ok()
            .is_some_and(|guard| guard.contains(key));
        if already {
            return Ok(());
        }
    }
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS netdisk_bridge_commands (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            command_id TEXT UNIQUE NOT NULL,
            bridge_id TEXT NOT NULL,
            job_id TEXT NOT NULL,
            action TEXT NOT NULL,
            params TEXT NOT NULL DEFAULT '{}',
            status TEXT NOT NULL DEFAULT 'queued',
            attempts INTEGER NOT NULL DEFAULT 0,
            last_error TEXT NOT NULL DEFAULT '',
            created_at REAL NOT NULL,
            dispatched_at REAL,
            completed_at REAL
        );
        CREATE INDEX IF NOT EXISTS idx_netdisk_bridge_commands_bridge_status
            ON netdisk_bridge_commands(bridge_id, status);
        CREATE INDEX IF NOT EXISTS idx_netdisk_bridge_commands_job_id
            ON netdisk_bridge_commands(job_id, id DESC);

        CREATE TABLE IF NOT EXISTS netdisk_bridge_tasks (
            task_id TEXT PRIMARY KEY,
            bridge_id TEXT NOT NULL,
            session_id TEXT NOT NULL,
            work_id TEXT NOT NULL,
            post_id INTEGER NOT NULL,
            manifest_version INTEGER NOT NULL,
            expected TEXT NOT NULL DEFAULT '[]',
            links TEXT NOT NULL DEFAULT '[]',
            password TEXT NOT NULL DEFAULT '',
            state TEXT NOT NULL DEFAULT 'issued',
            created_at REAL NOT NULL,
            updated_at REAL NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_netdisk_bridge_tasks_bridge
            ON netdisk_bridge_tasks(bridge_id, state);
        CREATE INDEX IF NOT EXISTS idx_netdisk_bridge_tasks_post_state
            ON netdisk_bridge_tasks(post_id, state);
        -- SQLite appends `rowid ASC` to every secondary index; scanning this
        -- index backwards serves `ORDER BY created_at DESC, rowid DESC` with
        -- zero temp B-tree sort (while `created_at DESC` would force one).
        CREATE INDEX IF NOT EXISTS idx_netdisk_bridge_tasks_created
            ON netdisk_bridge_tasks(created_at);

        CREATE TABLE IF NOT EXISTS netdisk_bridge_snapshots (
            bridge_id TEXT NOT NULL,
            task_id TEXT NOT NULL,
            snapshot_id TEXT NOT NULL,
            pages_seen TEXT NOT NULL DEFAULT '[]',
            records TEXT NOT NULL DEFAULT '[]',
            complete INTEGER NOT NULL DEFAULT 0,
            settled INTEGER NOT NULL DEFAULT 0,
            updated_at REAL NOT NULL,
            PRIMARY KEY (bridge_id, task_id, snapshot_id)
        );
        CREATE INDEX IF NOT EXISTS idx_netdisk_bridge_snapshots_recent
            ON netdisk_bridge_snapshots(bridge_id, task_id, updated_at DESC);

        CREATE TABLE IF NOT EXISTS netdisk_bridge_sessions (
            bridge_id TEXT NOT NULL,
            session_id TEXT NOT NULL,
            last_seq INTEGER NOT NULL DEFAULT 0,
            last_ack INTEGER NOT NULL DEFAULT 0,
            handshaked INTEGER NOT NULL DEFAULT 0,
            capabilities TEXT NOT NULL DEFAULT '',
            created_at REAL NOT NULL,
            updated_at REAL NOT NULL,
            PRIMARY KEY (bridge_id, session_id)
        );

        CREATE TABLE IF NOT EXISTS netdisk_bridge_responses (
            bridge_id TEXT NOT NULL,
            session_id TEXT NOT NULL,
            seq INTEGER NOT NULL,
            request_digest TEXT NOT NULL,
            response_json TEXT NOT NULL,
            created_at REAL NOT NULL,
            PRIMARY KEY (bridge_id, session_id, seq)
        );

        CREATE TABLE IF NOT EXISTS netdisk_bridge_event_state (
            dedup_key TEXT PRIMARY KEY,
            last_kind TEXT NOT NULL,
            last_message TEXT NOT NULL,
            last_detail TEXT NOT NULL,
            updated_at REAL NOT NULL
        );
        "#,
    )?;
    ensure_bridge_task_columns(conn)?;
    crate::netdisk_import::ensure_schema(conn)?;
    let _ = crate::netdisk_import::clear_stale_imported_errors(conn)?;
    normalize_bridge_command_states(conn)?;
    if let Some(key) = db_key {
        if let Ok(mut guard) = NETDISK_SCHEMA_INITIALIZED_DBS
            .get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()))
            .lock()
        {
            guard.insert(key);
        }
    }
    Ok(())
}

/// Additive column migrations for `netdisk_bridge_tasks`.
///
/// The share links were added after the table shipped, so an existing install
/// has the row without the column. `CREATE TABLE IF NOT EXISTS` cannot add it,
/// and a fresh database already has it, so this checks the table info first and
/// writes nothing when the column is present.
fn ensure_bridge_task_columns(conn: &Connection) -> Result<()> {
    let mut stmt = conn.prepare("PRAGMA table_info(netdisk_bridge_tasks)")?;
    let columns = stmt
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    drop(stmt);
    if !columns.iter().any(|name| name == "links") {
        conn.execute(
            "ALTER TABLE netdisk_bridge_tasks ADD COLUMN links TEXT NOT NULL DEFAULT '[]'",
            [],
        )?;
    }
    if !columns.iter().any(|name| name == "password") {
        conn.execute(
            "ALTER TABLE netdisk_bridge_tasks ADD COLUMN password TEXT NOT NULL DEFAULT ''",
            [],
        )?;
    }
    Ok(())
}

/// Map the state names this table used before the protocol gained an
/// `uncertain` state onto the current vocabulary.
///
/// Only rows that still carry an old name are touched, so a startup against an
/// already-migrated database writes nothing.
fn normalize_bridge_command_states(conn: &Connection) -> Result<()> {
    conn.execute(
        "UPDATE netdisk_bridge_commands
         SET status = CASE status
             WHEN 'pending' THEN ?1
             WHEN 'dispatched' THEN ?2
             WHEN 'completed' THEN ?3
         END
         WHERE status IN ('pending', 'dispatched', 'completed')",
        params![
            BRIDGE_COMMAND_QUEUED,
            BRIDGE_COMMAND_ISSUED,
            BRIDGE_COMMAND_CONFIRMED
        ],
    )?;
    Ok(())
}

/// Enqueue a bridge command for JDownloader.
pub fn queue_bridge_command(
    conn: &Connection,
    bridge_id: &str,
    job_id: &str,
    action: &str,
    params: &serde_json::Value,
) -> Result<String> {
    ensure_netdisk_bridge_schema(conn)?;
    let command_id = format!("cmd_{}_{}", action, uuid::Uuid::new_v4().simple());
    let params_str = serde_json::to_string(params).unwrap_or_else(|_| "{}".to_string());
    conn.execute(
        "INSERT INTO netdisk_bridge_commands
         (command_id, bridge_id, job_id, action, params, status, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, 'queued', strftime('%s','now'))",
        params![command_id, bridge_id, job_id, action, params_str],
    )?;
    clear_bridge_event_dedup(conn, job_id);
    Ok(command_id)
}

/// Seconds since the epoch, as the `REAL` the bridge tables store.
///
/// Taken from the process clock rather than from `strftime('%s','now')`: that
/// expression returns text, and reading it back into a numeric column would
/// depend on the SQLite build's affinity rules.
fn now_secs() -> f64 {
    chrono::Utc::now().timestamp_millis() as f64 / 1000.0
}

/// Register a Gallery task with the bridge.
///
/// The manifest version is frozen here, at issue time. A report is later
/// compared against this number, so a post whose manifest moved on cannot have
/// its current version stamped onto an older delivery.
pub fn create_bridge_task(
    conn: &Connection,
    bridge_id: &str,
    session_id: &str,
    post_id: i64,
    links: &[String],
    password: Option<&str>,
) -> Result<BridgeTask> {
    ensure_netdisk_bridge_schema(conn)?;
    if bridge_id.trim().is_empty() {
        return Err(anyhow!("a bridge task needs a bridge id"));
    }
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let Some((work_id, manifest_version)) =
        crate::pawchive_pairing_write::work_of_post(&tx, post_id)?
    else {
        return Err(anyhow!("post {post_id} has no subscription identity"));
    };
    let raw_links: Option<String> = tx.query_row(
        "SELECT external_links FROM kemono_posts WHERE id=?1",
        [post_id],
        |row| row.get(0),
    )?;
    let post_links: Vec<String> = serde_json::from_str(raw_links.as_deref().unwrap_or("[]"))?;
    let effective_links: Vec<String> = if links.is_empty() {
        post_links.clone()
    } else {
        links.to_vec()
    };
    let frozen: Vec<String> = effective_links
        .iter()
        .map(|link| link.trim().to_string())
        .filter(|link| !link.is_empty())
        .collect();
    if frozen.is_empty() {
        return Err(anyhow!("作品没有可用的网盘链接"));
    }
    for link in &frozen {
        if !link.starts_with("http://") && !link.starts_with("https://") {
            return Err(anyhow!("分享链接仅支持 http:// 或 https:// 协议: {link}"));
        }
    }
    if !links.is_empty()
        && frozen
            .iter()
            .any(|link| !post_links.iter().any(|known| known.trim() == link))
    {
        return Err(anyhow!("分享链接必须属于所选作品；不同作品请分别创建任务"));
    }
    let mut seen = std::collections::HashSet::new();
    let frozen: Vec<_> = frozen
        .into_iter()
        .filter(|link| seen.insert(link.clone()))
        .collect();

    // If new links were provided that were not in kemono_posts.external_links, record them
    let mut updated_links = post_links.clone();
    let mut changed = false;
    for l in &frozen {
        if !updated_links.contains(l) {
            updated_links.push(l.clone());
            changed = true;
        }
    }
    if changed {
        tx.execute(
            "UPDATE kemono_posts SET external_links=?1, updated_at=strftime('%s','now') WHERE id=?2",
            params![serde_json::to_string(&updated_links)?, post_id],
        )?;
    }

    let effective_password = match password {
        Some(p) if !p.trim().is_empty() => Some(p.trim().to_string()),
        _ => {
            let content: Option<String> = tx
                .query_row(
                    "SELECT content FROM kemono_posts WHERE id=?1",
                    [post_id],
                    |row| row.get(0),
                )
                .optional()?
                .flatten();
            content.as_deref().and_then(|c| {
                crate::pawchive::extract_archive_passwords(c)
                    .into_iter()
                    .next()
            })
        }
    };

    let task_id = format!("job_{}", uuid::Uuid::new_v4().simple());
    let now = now_secs();
    tx.execute(
        "INSERT INTO netdisk_bridge_tasks
             (task_id, bridge_id, session_id, work_id, post_id, manifest_version,
              expected, links, password, state, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, '[]', ?7, ?8, 'issued', ?9, ?9)",
        params![
            task_id,
            bridge_id,
            session_id,
            work_id,
            post_id,
            manifest_version,
            serde_json::to_string(&frozen)?,
            effective_password.as_deref().unwrap_or(""),
            now
        ],
    )?;
    crate::netdisk_import::freeze_task_naming(&tx, &task_id, post_id)?;
    tx.commit()?;
    Ok(BridgeTask {
        task_id,
        bridge_id: bridge_id.to_string(),
        session_id: session_id.to_string(),
        work_id,
        post_id,
        manifest_version,
        expected: Vec::new(),
        links: frozen,
        password: effective_password,
        state: BRIDGE_TASK_REGISTERED.to_string(),
    })
}

/// Register an ad-hoc share-link task bound directly to an artist (`post_id = 0`).
#[allow(clippy::too_many_arguments)]
pub fn create_adhoc_bridge_task(
    conn: &Connection,
    bridge_id: &str,
    session_id: &str,
    artist_id: i64,
    title: Option<&str>,
    date: Option<&str>,
    links: &[String],
    password: Option<&str>,
) -> Result<BridgeTask> {
    ensure_netdisk_bridge_schema(conn)?;
    if bridge_id.trim().is_empty() {
        return Err(anyhow!("a bridge task needs a bridge id"));
    }
    let mut seen = std::collections::HashSet::new();
    let frozen: Vec<String> = links
        .iter()
        .map(|link| link.trim().to_string())
        .filter(|link| !link.is_empty() && seen.insert(link.clone()))
        .collect();
    if frozen.is_empty() {
        return Err(anyhow!("缺少可用的网盘分享链接"));
    }
    for link in &frozen {
        if !link.starts_with("http://") && !link.starts_with("https://") {
            return Err(anyhow!("分享链接仅支持 http:// 或 https:// 协议: {link}"));
        }
    }
    let effective_password = password
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(ToString::to_string);
    let task_id = format!("job_{}", uuid::Uuid::new_v4().simple());
    let work_id = format!("adhoc:{artist_id}:{task_id}");
    let manifest_version = 1_i64;
    let now = now_secs();
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "INSERT INTO netdisk_bridge_tasks
             (task_id, bridge_id, session_id, work_id, post_id, manifest_version,
              expected, links, password, state, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, 0, ?5, '[]', ?6, ?7, 'issued', ?8, ?8)",
        params![
            task_id,
            bridge_id,
            session_id,
            work_id,
            manifest_version,
            serde_json::to_string(&frozen)?,
            effective_password.as_deref().unwrap_or(""),
            now
        ],
    )?;
    crate::netdisk_import::freeze_adhoc_task_naming(&tx, &task_id, artist_id, title, date)?;
    tx.commit()?;
    Ok(BridgeTask {
        task_id,
        bridge_id: bridge_id.to_string(),
        session_id: session_id.to_string(),
        work_id,
        post_id: 0,
        manifest_version,
        expected: Vec::new(),
        links: frozen,
        password: effective_password,
        state: BRIDGE_TASK_REGISTERED.to_string(),
    })
}

/// Read one Gallery task by its identity.
pub fn load_bridge_task(conn: &Connection, task_id: &str) -> Result<Option<BridgeTask>> {
    conn.query_row(
        "SELECT task_id, bridge_id, session_id, work_id, post_id, manifest_version,
                expected, links, password, state
         FROM netdisk_bridge_tasks WHERE task_id = ?1",
        params![task_id],
        |row| {
            let expected_str: String = row.get(6)?;
            let links_str: String = row.get(7)?;
            let password_opt: Option<String> = row.get(8)?;
            Ok(BridgeTask {
                task_id: row.get(0)?,
                bridge_id: row.get(1)?,
                session_id: row.get(2)?,
                work_id: row.get(3)?,
                post_id: row.get(4)?,
                manifest_version: row.get(5)?,
                expected: serde_json::from_str(&expected_str).unwrap_or_default(),
                links: serde_json::from_str(&links_str).unwrap_or_default(),
                password: password_opt.filter(|p| !p.is_empty()),
                state: row.get(9)?,
            })
        },
    )
    .optional()
    .map_err(Into::into)
}

/// Queue the `add_links` command that submits a registered task to the download
/// list, and mark the task as submitted.
///
/// The parameters are built from the task's own frozen fields, so the explicit
/// action submits exactly what was reviewed. `autostart` stays false; the
/// script subsequently moves and force-starts only this task's resolved links.
pub fn submit_bridge_task(
    conn: &Connection,
    task: &BridgeTask,
    staging_dir: &str,
) -> Result<String> {
    validate_download_directory(staging_dir, "暂存目录")?;
    if task.state == BRIDGE_TASK_REMOVED {
        return Err(anyhow!("任务已移除，无法投递"));
    }
    if task.state == BRIDGE_TASK_SETTLED {
        return Err(anyhow!("任务已结算，不能重复投递"));
    }
    if task.state == BRIDGE_TASK_SUBMITTED {
        return Err(anyhow!("任务已投递，等待下载器执行"));
    }
    if task.links.is_empty() {
        return Err(anyhow!("任务没有可投递的分享链接"));
    }
    // §6.6: the move consults JD's global auto-start, so it only happens once
    // the script has reported that setting as off. Refusing here rather than
    // after queueing keeps the task at 待开始, where 开始 can be pressed again
    // once the user has changed the setting in JD.
    if !bridge_move_is_isolated(conn, &task.bridge_id)? {
        return Err(anyhow!(
            "无法确认 JDownloader 的全局自动启动已关闭，已停止移入。请在 JDownloader 的\
             链接收集设置中关闭自动开始后重试；Gallery 不会替你修改该全局设置"
        ));
    }
    let mut params = serde_json::json!({
        "links": task.links.join("\n"),
        "packageName": task.package_name(),
        "destinationFolder": format!("{}/{}", staging_dir.trim().trim_end_matches(['/', '\\']), task.package_name()),
        "assignJobID": true,
        "autostart": false,
        "autoExtract": false,
        "deepDecrypt": false,
        "overwritePackagizerRules": true,
    });
    if let Some(pwd) = &task.password {
        if !pwd.trim().is_empty() {
            params["packagePassword"] = serde_json::json!(pwd.trim());
        }
    }
    // The guarded UPDATE is the gate, and it runs before the command is queued.
    // Two concurrent 开始 requests both pass the in-memory state checks above
    // (each route loads the task before either writes), and the old order —
    // queue first, update second, ignore the affected count — delivered two
    // `add_links` commands for one package name, which JDownloader turns into
    // two packages: either the frozen identity set never matches the snapshot
    // again, or both settle and the files are imported twice.
    let tx = conn
        .unchecked_transaction()
        .context("begin netdisk task submission")?;
    let changed = tx.execute(
        "UPDATE netdisk_bridge_tasks SET state = ?1, updated_at = strftime('%s','now')
         WHERE task_id = ?2 AND state = ?3",
        params![BRIDGE_TASK_SUBMITTED, task.task_id, BRIDGE_TASK_REGISTERED],
    )?;
    if changed != 1 {
        return Err(anyhow!("任务状态已变化，请刷新后重试"));
    }
    let command_id =
        queue_bridge_command(&tx, &task.bridge_id, &task.task_id, "add_links", &params)?;
    tx.commit().context("commit netdisk task submission")?;
    Ok(command_id)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoveBridgeTaskOutcome {
    pub state: String,
    pub command_id: Option<String>,
}

/// Remove a task from the active queue and, when JDownloader may already hold
/// a package for it, enqueue a `remove` command for the bridge.
///
/// - `issued` (never submitted to JD): transitions immediately to `removed`,
///   supersedes any pending non-remove commands, and queues no JD command.
/// - `submitted` (dead/in-flight in JD): transitions immediately to `removed`
///   so the task leaves 未完成 and stops blocking new dispatches, supersedes
///   pending non-remove commands so an older `add_links`/`resume` cannot race
///   ahead of `remove`, and queues a `remove` command so JD deletes its package.
/// - `confirmed` (settled history): keeps `state = confirmed` so imported
///   history stays visible, clears stale import status, and queues `remove`.
/// - `removed`: idempotent no-op returning `state = removed` and no command.
pub fn remove_bridge_task(
    conn: &Connection,
    task_id: &str,
    link_ids: &[String],
) -> Result<Option<RemoveBridgeTaskOutcome>> {
    ensure_netdisk_bridge_schema(conn)?;
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let Some(task) = load_bridge_task(&tx, task_id)? else {
        return Ok(None);
    };
    let _ = tx.execute(
        "DELETE FROM netdisk_import_status WHERE task_id = ?1",
        params![task.task_id],
    );
    clear_bridge_event_dedup(&tx, &task.task_id);

    let outcome = match task.state.as_str() {
        BRIDGE_TASK_REMOVED => RemoveBridgeTaskOutcome {
            state: BRIDGE_TASK_REMOVED.to_string(),
            command_id: None,
        },
        BRIDGE_TASK_REGISTERED => {
            tx.execute(
                "UPDATE netdisk_bridge_tasks SET state = ?1, updated_at = strftime('%s','now')
                 WHERE task_id = ?2",
                params![BRIDGE_TASK_REMOVED, task.task_id],
            )?;
            tx.execute(
                "UPDATE netdisk_bridge_commands
                 SET status = ?1, last_error = 'superseded by remove',
                     completed_at = COALESCE(completed_at, strftime('%s','now'))
                 WHERE job_id = ?2 AND action != 'remove' AND status IN (?3, ?4, ?5)",
                params![
                    BRIDGE_COMMAND_CONFIRMED,
                    task.task_id,
                    BRIDGE_COMMAND_QUEUED,
                    BRIDGE_COMMAND_ISSUED,
                    BRIDGE_COMMAND_UNCERTAIN
                ],
            )?;
            RemoveBridgeTaskOutcome {
                state: BRIDGE_TASK_REMOVED.to_string(),
                command_id: None,
            }
        }
        BRIDGE_TASK_SETTLED => {
            let command_id = queue_bridge_command(
                &tx,
                &task.bridge_id,
                &task.task_id,
                "remove",
                &serde_json::json!({ "link_ids": link_ids }),
            )?;
            RemoveBridgeTaskOutcome {
                state: BRIDGE_TASK_SETTLED.to_string(),
                command_id: Some(command_id),
            }
        }
        _ => {
            tx.execute(
                "UPDATE netdisk_bridge_tasks SET state = ?1, updated_at = strftime('%s','now')
                 WHERE task_id = ?2",
                params![BRIDGE_TASK_REMOVED, task.task_id],
            )?;
            tx.execute(
                "UPDATE netdisk_bridge_commands
                 SET status = ?1, last_error = 'superseded by remove',
                     completed_at = COALESCE(completed_at, strftime('%s','now'))
                 WHERE job_id = ?2 AND action != 'remove' AND status IN (?3, ?4, ?5)",
                params![
                    BRIDGE_COMMAND_CONFIRMED,
                    task.task_id,
                    BRIDGE_COMMAND_QUEUED,
                    BRIDGE_COMMAND_ISSUED,
                    BRIDGE_COMMAND_UNCERTAIN
                ],
            )?;
            let command_id = queue_bridge_command(
                &tx,
                &task.bridge_id,
                &task.task_id,
                "remove",
                &serde_json::json!({ "link_ids": link_ids }),
            )?;
            RemoveBridgeTaskOutcome {
                state: BRIDGE_TASK_REMOVED.to_string(),
                command_id: Some(command_id),
            }
        }
    };
    tx.commit().context("commit netdisk task removal")?;
    Ok(Some(outcome))
}

/// How many of a post's delivered resources have been linked to a library item.
///
/// `(linked, total)`. Used to decide whether a retry is an engine retry or an
/// import retry, and to report honestly how much of a task is in the library.
pub fn post_evidence_state(conn: &Connection, post_id: i64) -> Result<(i64, i64)> {
    const FULL_QUERY: &str = "SELECT COALESCE(SUM(CASE
            WHEN f.evidence_item_id IS NOT NULL
              OR (
                f.publish_job_id IS NOT NULL
                AND EXISTS (
                  SELECT 1 FROM download_publish_jobs j
                  WHERE j.id = f.publish_job_id AND j.engine = 'pawchive' AND j.stage = 'ingested'
                )
              )
            THEN 1 ELSE 0 END), 0),
                COUNT(*)
         FROM kemono_files f WHERE f.post_id = ?1";

    if let Ok(mut stmt) = conn.prepare_cached(FULL_QUERY) {
        if let Ok(pair) = stmt.query_row(params![post_id], |row| Ok((row.get(0)?, row.get(1)?))) {
            return Ok(pair);
        }
    }

    let has_evidence_column: bool = conn
        .query_row(
            "SELECT COUNT(*) FROM pragma_table_info('kemono_files')
             WHERE name = 'evidence_item_id'",
            [],
            |row| Ok(row.get::<_, i64>(0)? > 0),
        )
        .unwrap_or(false);
    if !has_evidence_column {
        return Ok((0, 0));
    }
    conn.query_row(
        "SELECT COALESCE(SUM(CASE WHEN evidence_item_id IS NOT NULL THEN 1 ELSE 0 END), 0),
                COUNT(*)
         FROM kemono_files WHERE post_id = ?1",
        params![post_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .map_err(Into::into)
}

/// One task as the settings panel has to show it.
fn start_directives(conn: &Connection, bridge_id: &str) -> Result<Vec<serde_json::Value>> {
    if !load_netdisk_settings(conn)?.enabled {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare(
        "SELECT t.task_id FROM netdisk_bridge_tasks t
         WHERE t.bridge_id = ?1 AND t.state = 'submitted'
           AND COALESCE((SELECT action FROM netdisk_bridge_commands c
                         WHERE c.job_id = t.task_id ORDER BY c.id DESC LIMIT 1), '')
               IN ('add_links', 'resume')
         ORDER BY t.created_at LIMIT 100",
    )?;
    let ids = stmt
        .query_map(params![bridge_id], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(ids
        .into_iter()
        .map(|id| serde_json::json!({"task_id": id, "start": true}))
        .collect())
}

/// One task as the settings panel has to show it.
///
/// The stored state is a protocol value (`issued` / `submitted` / `confirmed`);
/// the plan's §6.2 wording is what the user is allowed to read, so the
/// translation happens here, next to the facts it is derived from, rather than
/// in the browser where a missing fact would have to be guessed at.
///
/// The two states the plan lists that this does not produce are deliberate:
/// 已暂停 and 失败 are things the downloader has to report back, and Gallery
/// cannot claim them from a queued command. Anything it cannot substantiate
/// falls through to 待核对 instead of picking the closest-looking label.
pub fn bridge_task_view(conn: &Connection, task: &BridgeTask) -> Result<serde_json::Value> {
    let mut views = bridge_task_views(conn, std::slice::from_ref(task))?;
    Ok(views.pop().expect("one view per task"))
}

struct SnapshotViewState {
    running: bool,
    attention: Option<String>,
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_string();
    }
    let keep = max_chars.saturating_sub(1);
    let mut out: String = trimmed.chars().take(keep).collect();
    out.push('…');
    out
}

fn summarize_snapshot_attention(records: &[BridgeLinkStatus], is_running: bool) -> Option<String> {
    let total = records.len();
    if total == 0 {
        return None;
    }
    let has_real_link = records.iter().any(|r| !r.is_empty_folder_placeholder());

    let mut failed_count = 0usize;
    let mut failed_reason = String::new();
    let mut failed_sample = String::new();

    let mut skipped_count = 0usize;
    let mut skipped_sample = String::new();

    let mut unsafe_count = 0usize;

    let mut extract_count = 0usize;
    let mut extract_status = String::new();

    let mut unverified_count = 0usize;
    let mut unverified_status = String::new();
    let mut unverified_sample = String::new();

    for record in records {
        if is_running && has_real_link && record.is_empty_folder_placeholder() {
            continue;
        }
        if record.is_failed() {
            failed_count += 1;
            if failed_reason.is_empty() {
                let reason = record
                    .error
                    .as_deref()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .or_else(|| {
                        let s = record.status.trim();
                        (!s.is_empty()).then_some(s)
                    })
                    .unwrap_or("FAILED");
                failed_reason = truncate_chars(reason, 24);
                failed_sample = truncate_chars(&record.name, 28);
            }
            continue;
        }
        if record.skipped {
            skipped_count += 1;
            if skipped_sample.is_empty() {
                skipped_sample = truncate_chars(&record.name, 28);
            }
            continue;
        }
        if record.unsafe_id {
            unsafe_count += 1;
            continue;
        }
        if record.extraction_blocks_import() {
            extract_count += 1;
            if extract_status.is_empty() {
                extract_status = truncate_chars(&record.extraction_status, 24);
            }
            continue;
        }
        if record.finished && !record.running && !record.is_completed() {
            unverified_count += 1;
            if unverified_status.is_empty() {
                let status = record.status.trim();
                unverified_status = truncate_chars(
                    if status.is_empty() {
                        "UNVERIFIED"
                    } else {
                        status
                    },
                    24,
                );
                unverified_sample = truncate_chars(&record.name, 28);
            }
        }
    }

    let mut parts = Vec::new();
    if failed_count > 0 {
        if failed_sample.is_empty() {
            parts.push(format!("{failed_count}/{total} 项失败：{failed_reason}"));
        } else {
            parts.push(format!(
                "{failed_count}/{total} 项失败：{failed_reason}（{failed_sample}）"
            ));
        }
    }
    if skipped_count > 0 {
        if skipped_sample.is_empty() {
            parts.push(format!("{skipped_count}/{total} 项已跳过"));
        } else {
            parts.push(format!(
                "{skipped_count}/{total} 项已跳过（{skipped_sample}）"
            ));
        }
    }
    if unsafe_count > 0 {
        parts.push(format!("{unsafe_count}/{total} 项标识超出安全范围"));
    }
    if extract_count > 0 {
        parts.push(format!(
            "{extract_count}/{total} 项解压状态未终结：{extract_status}"
        ));
    }
    if unverified_count > 0 {
        if unverified_sample.is_empty() {
            parts.push(format!(
                "{unverified_count}/{total} 项状态未核验：{unverified_status}"
            ));
        } else {
            parts.push(format!(
                "{unverified_count}/{total} 项状态未核验：{unverified_status}（{unverified_sample}）"
            ));
        }
    }

    if parts.is_empty() {
        None
    } else {
        Some(parts.join("；"))
    }
}

/// Batched version of [`bridge_task_view`] that resolves commands, ingested
/// counts, import errors, and latest snapshot state in O(1) SQL queries per
/// chunk instead of 3–4 queries per task.
pub fn bridge_task_views(
    conn: &Connection,
    tasks: &[BridgeTask],
) -> Result<Vec<serde_json::Value>> {
    const CHUNK_SIZE: usize = 250;
    if tasks.is_empty() {
        return Ok(Vec::new());
    }

    let placeholders = |count: usize, start_index: usize| -> String {
        (0..count)
            .map(|i| format!("?{}", start_index + i))
            .collect::<Vec<_>>()
            .join(", ")
    };

    let mut last_commands: HashMap<String, (String, String, String)> =
        HashMap::with_capacity(tasks.len());
    let mut ingested_counts: HashMap<(String, i64), i64> = HashMap::with_capacity(tasks.len());
    let mut import_errors: HashMap<String, String> = HashMap::new();
    let mut snapshot_states: HashMap<(String, String), SnapshotViewState> = HashMap::new();

    for chunk in tasks.chunks(CHUNK_SIZE) {
        let task_ids: Vec<&str> = chunk
            .iter()
            .map(|task| task.task_id.as_str())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let ph = placeholders(task_ids.len(), 1);

        // 1. Latest command per task (uses idx_netdisk_bridge_commands_job_id).
        {
            let sql = format!(
                "SELECT c.job_id, c.action, c.status, c.last_error
                 FROM netdisk_bridge_commands c
                 INNER JOIN (
                     SELECT job_id, MAX(id) AS max_id
                     FROM netdisk_bridge_commands
                     WHERE job_id IN ({ph})
                     GROUP BY job_id
                 ) latest ON c.id = latest.max_id"
            );
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(task_ids.iter()), |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            })?;
            for row in rows {
                let (job_id, action, status, last_error) = row?;
                last_commands.insert(job_id, (action, status, last_error));
            }
        }

        // 2. Delivered/ingested counts per (task_id, manifest_version).
        {
            let sql = format!(
                "SELECT source_job_id, manifest_version, COUNT(*)
                 FROM download_publish_jobs
                 WHERE engine = 'netdisk'
                   AND stage = 'ingested'
                   AND source_job_id IN ({ph})
                 GROUP BY source_job_id, manifest_version"
            );
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(task_ids.iter()), |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })?;
            for row in rows {
                let (job_id, manifest_version, count) = row?;
                ingested_counts.insert((job_id, manifest_version), count);
            }
        }

        // 3. Import errors per task.
        {
            let sql = format!(
                "SELECT task_id, error
                 FROM netdisk_import_status
                 WHERE task_id IN ({ph}) AND error != ''"
            );
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(task_ids.iter()), |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            for row in rows {
                let (task_id, error) = row?;
                import_errors.insert(task_id, error);
            }
        }

        // 4. Latest snapshot per submitted task (active running requires <60s
        // freshness; link-level failures/skips remain visible even after ticks stop).
        let mut submitted_by_bridge: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
        for task in chunk {
            if task.state == BRIDGE_TASK_SUBMITTED {
                submitted_by_bridge
                    .entry(task.bridge_id.as_str())
                    .or_default()
                    .insert(task.task_id.as_str());
            }
        }
        for (bridge_id, sub_ids_set) in submitted_by_bridge {
            let sub_ids: Vec<&str> = sub_ids_set.into_iter().collect();
            let sub_ph = placeholders(sub_ids.len(), 2);
            let sql = format!(
                "SELECT task_id, records,
                        CASE WHEN updated_at >= CAST(strftime('%s','now') AS REAL) - 60 THEN 1 ELSE 0 END AS is_recent
                 FROM (
                     SELECT task_id, records, updated_at,
                            ROW_NUMBER() OVER (PARTITION BY task_id ORDER BY updated_at DESC) AS rn
                     FROM netdisk_bridge_snapshots
                     WHERE bridge_id = ?1
                       AND task_id IN ({sub_ph})
                 ) WHERE rn = 1"
            );
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(
                rusqlite::params_from_iter(
                    std::iter::once(bridge_id).chain(sub_ids.iter().copied()),
                ),
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                    ))
                },
            )?;
            for row in rows {
                let (task_id, raw, is_recent) = row?;
                let records: Vec<BridgeLinkStatus> = serde_json::from_str(&raw).unwrap_or_default();
                let running = is_recent != 0 && records.iter().any(|record| record.running);
                let attention = summarize_snapshot_attention(&records, running);
                snapshot_states.insert(
                    (bridge_id.to_string(), task_id),
                    SnapshotViewState { running, attention },
                );
            }
        }
    }

    let mut views = Vec::with_capacity(tasks.len());
    for task in tasks {
        let last_command = last_commands.get(&task.task_id);
        let linked = ingested_counts
            .get(&(task.task_id.clone(), task.manifest_version))
            .copied()
            .unwrap_or(0);
        let total = task.expected.len() as i64;
        let fully_imported = task.state == BRIDGE_TASK_SETTLED && total > 0 && linked >= total;
        let snapshot_state = snapshot_states.get(&(task.bridge_id.clone(), task.task_id.clone()));
        let label = if task.state == BRIDGE_TASK_REMOVED {
            "已移除"
        } else if task.state == BRIDGE_TASK_SETTLED {
            // 下载完成 is not 已入库: a settled receipt whose resources are not all
            // bound to a library item still owes the user an import.
            if total == 0 || linked < total {
                "待入库"
            } else {
                "已入库"
            }
        } else if last_command
            .map(|(_, status, _)| status == BRIDGE_COMMAND_UNCERTAIN)
            .unwrap_or(false)
        {
            "需处理"
        } else {
            match task.state.as_str() {
                state if state == BRIDGE_TASK_REGISTERED => "待开始",
                state if state == BRIDGE_TASK_SUBMITTED => {
                    // A queued/accepted addLinks command is not download progress.
                    if snapshot_state.is_some_and(|s| s.running) {
                        "下载中"
                    } else if snapshot_state.is_some_and(|s| s.attention.is_some()) {
                        "需处理"
                    } else {
                        "待核对"
                    }
                }
                _ => "待核对",
            }
        };
        let attention = if fully_imported || task.state == BRIDGE_TASK_REMOVED {
            None
        } else {
            import_errors
                .get(&task.task_id)
                .cloned()
                .or_else(|| {
                    last_command
                        .map(|(_, status, error)| {
                            (status == BRIDGE_COMMAND_UNCERTAIN, error.clone())
                        })
                        .filter(|(uncertain, error)| *uncertain && !error.trim().is_empty())
                        .map(|(_, error)| error)
                })
                .or_else(|| snapshot_state.and_then(|s| s.attention.clone()))
        };
        views.push(serde_json::json!({
            "task_id": task.task_id,
            "package_name": task.package_name(),
            "bridge_id": task.bridge_id,
            "work_id": task.work_id,
            "manifest_version": task.manifest_version,
            "expected_outputs": task.expected.len(),
            "link_count": task.links.len(),
            "state": task.state,
            "state_label": label,
            "linked": linked,
            "total": total,
            "last_command": last_command.map(|(action, status, _)| serde_json::json!({
                "action": action,
                "status": status,
            })),
            "attention": attention,
        }));
    }
    Ok(views)
}

/// Every active or settled task Gallery tracks (excluding `removed`), newest first.
pub fn list_bridge_tasks(conn: &Connection, limit: i64) -> Result<Vec<BridgeTask>> {
    const QUERY: &str = "SELECT task_id, bridge_id, session_id, work_id, post_id, manifest_version,
                expected, links, password, state
         FROM netdisk_bridge_tasks
         WHERE state != ?1
         ORDER BY created_at DESC, rowid DESC
         LIMIT ?2";
    let clamped = limit.clamp(1, 500);
    let parse_row = |row: &rusqlite::Row<'_>| -> rusqlite::Result<BridgeTask> {
        let expected_str: String = row.get(6)?;
        let links_str: String = row.get(7)?;
        let password_opt: Option<String> = row.get(8)?;
        Ok(BridgeTask {
            task_id: row.get(0)?,
            bridge_id: row.get(1)?,
            session_id: row.get(2)?,
            work_id: row.get(3)?,
            post_id: row.get(4)?,
            manifest_version: row.get(5)?,
            expected: serde_json::from_str(&expected_str).unwrap_or_default(),
            links: serde_json::from_str(&links_str).unwrap_or_default(),
            password: password_opt.filter(|p| !p.is_empty()),
            state: row.get(9)?,
        })
    };

    let mut stmt = match conn.prepare_cached(QUERY) {
        Ok(stmt) => stmt,
        Err(_) => {
            ensure_netdisk_bridge_schema(conn)?;
            conn.prepare_cached(QUERY)?
        }
    };
    let tasks = stmt
        .query_map(params![BRIDGE_TASK_REMOVED, clamped], parse_row)?
        .collect::<rusqlite::Result<Vec<BridgeTask>>>()?;
    Ok(tasks)
}

fn clean_expected_ids(expected: &[String]) -> Vec<String> {
    let mut clean: Vec<String> = expected
        .iter()
        .map(|id| id.trim().to_string())
        .filter(|id| !id.is_empty())
        .collect();
    clean.sort();
    clean.dedup();
    clean
}

/// History-vetted placeholder classification for one task.
///
/// Any `link_id` ever observed as a real file (`is_confirmed_non_placeholder`)
/// is recorded in `non_placeholders` and can never enter `placeholders`, even
/// if a later snapshot re-reports the same `link_id` as an `OFFLINE` zero-byte
/// `空文件夹!...` entry.
#[derive(Debug, Clone, Default)]
struct TaskPlaceholderState {
    placeholders: BTreeSet<String>,
    non_placeholders: BTreeSet<String>,
}

impl TaskPlaceholderState {
    fn observe_records<'a>(&mut self, records: impl IntoIterator<Item = &'a BridgeLinkStatus>) {
        for record in records {
            let id = record.link_id.trim();
            if id.is_empty() {
                continue;
            }
            if record.is_confirmed_non_placeholder() {
                self.placeholders.remove(id);
                self.non_placeholders.insert(id.to_string());
            } else if record.is_empty_folder_placeholder() && !self.non_placeholders.contains(id) {
                self.placeholders.insert(id.to_string());
            }
        }
    }

    fn is_placeholder_id(&self, id: &str) -> bool {
        let trimmed = id.trim();
        !trimmed.is_empty()
            && self.placeholders.contains(trimmed)
            && !self.non_placeholders.contains(trimmed)
    }

    fn is_vetted_placeholder(&self, record: &BridgeLinkStatus) -> bool {
        record.is_empty_folder_placeholder() && self.is_placeholder_id(&record.link_id)
    }
}

fn load_task_placeholder_state(
    conn: &Connection,
    bridge_id: &str,
    task_id: &str,
) -> Result<TaskPlaceholderState> {
    let mut stmt = conn.prepare(
        "SELECT records FROM netdisk_bridge_snapshots
         WHERE bridge_id = ?1 AND task_id = ?2",
    )?;
    let rows = stmt.query_map(params![bridge_id, task_id], |row| row.get::<_, String>(0))?;
    let mut state = TaskPlaceholderState::default();
    for row in rows {
        let raw = row?;
        if let Ok(records) = serde_json::from_str::<Vec<BridgeLinkStatus>>(&raw) {
            state.observe_records(records.iter());
        }
    }
    Ok(state)
}

/// Remove proven empty-folder placeholder IDs from an expected ID set only when
/// at least one real (non-placeholder) output remains. A task whose only links
/// are placeholders preserves its set so settlement still fails closed.
fn effective_expected_ids(ids: &[String], placeholders: &TaskPlaceholderState) -> Vec<String> {
    let clean = clean_expected_ids(ids);
    if placeholders.placeholders.is_empty() || clean.is_empty() {
        return clean;
    }
    let filtered: Vec<String> = clean
        .iter()
        .filter(|id| !placeholders.is_placeholder_id(id))
        .cloned()
        .collect();
    if filtered.is_empty() {
        clean
    } else {
        filtered
    }
}

/// Freeze the identity set a task is expected to deliver.
///
/// The first report wins. A later report naming a different set describes a
/// changed manifest, which is not something this code may silently adopt: the
/// caller gets `false` and refuses to settle. Proven synthetic empty-folder
/// placeholders are excluded when at least one real output exists so they do
/// not deadlock the real files.
fn freeze_task_expectations(
    conn: &Connection,
    task: &BridgeTask,
    expected: &[String],
    placeholders: &TaskPlaceholderState,
) -> Result<bool> {
    let clean_incoming = clean_expected_ids(expected);
    if clean_incoming.is_empty() {
        return Ok(task.expected.is_empty());
    }
    let effective_incoming = effective_expected_ids(&clean_incoming, placeholders);
    if !task.expected.is_empty() {
        let effective_frozen = effective_expected_ids(&task.expected, placeholders);
        return Ok(effective_frozen == effective_incoming);
    }
    conn.execute(
        "UPDATE netdisk_bridge_tasks SET expected = ?1, updated_at = strftime('%s','now')
         WHERE task_id = ?2 AND expected = '[]'",
        params![serde_json::to_string(&effective_incoming)?, task.task_id],
    )?;
    Ok(true)
}

#[derive(Debug, Clone)]
struct SnapshotStateOverlay {
    pages_seen: BTreeSet<u32>,
    by_link: BTreeMap<String, BridgeLinkStatus>,
    complete_persisted: bool,
    settled: i64,
}

impl SnapshotStateOverlay {
    fn from_existing(existing: Option<(String, String, i64, i64)>) -> Self {
        let pages_seen = existing
            .as_ref()
            .and_then(|row| serde_json::from_str(&row.0).ok())
            .unwrap_or_default();
        let by_link = existing
            .as_ref()
            .and_then(|row| serde_json::from_str::<Vec<BridgeLinkStatus>>(&row.1).ok())
            .unwrap_or_default()
            .into_iter()
            .map(|record| (record_key(&record), record))
            .collect();
        let complete_persisted = existing.as_ref().is_some_and(|row| row.2 == 1);
        let settled = existing.as_ref().map(|row| row.3).unwrap_or(0);
        Self {
            pages_seen,
            by_link,
            complete_persisted,
            settled,
        }
    }

    fn apply_page(
        &mut self,
        page: &BridgeSnapshotPage,
        placeholders: &mut TaskPlaceholderState,
    ) -> SnapshotState {
        placeholders.observe_records(self.by_link.values());
        self.pages_seen.insert(page.page_index);
        // Bound the cursor memory by the page count the snapshot's current
        // `total_count` implies. The script recomputes its pagination from the
        // links the package holds *now*; when links are removed mid-download the
        // page count shrinks, and page indices the new layout can never re-send
        // would otherwise stay in `pages_seen` forever — `contiguous`, which
        // needs every index up to the maximum ever seen, could then never return
        // to true and an otherwise-delivered task would never settle.
        //
        // The constant mirrors `GALLERY_PAGE_SIZE` in `netdisk_bridge_template.js`.
        // If the script's page size ever grows past this bound, pruning a seen
        // page only delays settlement until it re-arrives — it cannot complete a
        // snapshot that is not actually whole.
        const BRIDGE_SNAPSHOT_PAGE_SIZE: u64 = 100;
        let highest_needed = (page.total_count as u64).div_ceil(BRIDGE_SNAPSHOT_PAGE_SIZE);
        self.pages_seen
            .retain(|index| (*index as u64) < highest_needed.max(1));

        let mut changed = Vec::new();
        for record in &page.records {
            let key = record_key(record);
            match self.by_link.get(&key) {
                Some(previous) => {
                    if previous.is_completed() && !record.is_completed() {
                        continue;
                    }
                    // A link previously observed as a real file must never be
                    // downgraded into a synthetic empty-folder placeholder in
                    // the stored snapshot.
                    if (previous.is_confirmed_non_placeholder()
                        || placeholders
                            .non_placeholders
                            .contains(record.link_id.trim()))
                        && record.is_empty_folder_placeholder()
                    {
                        continue;
                    }
                    if record_status_changed(previous, record) {
                        changed.push(record.clone());
                    }
                    self.by_link.insert(key, record.clone());
                }
                None => {
                    changed.push(record.clone());
                    self.by_link.insert(key, record.clone());
                }
            }
        }

        let records: Vec<BridgeLinkStatus> = self.by_link.values().cloned().collect();
        placeholders.observe_records(records.iter());
        // The bridge is the only party that can say "this is the whole set", and it
        // may only do so once every page it announced has arrived. `pages_seen` is
        // therefore a real precondition, not decoration: a page that never arrives
        // keeps the snapshot incomplete instead of letting the last page's word
        // stand for the whole manifest.
        let contiguous = match self.pages_seen.iter().copied().max() {
            None => false,
            Some(highest) => (0..=highest).all(|index| self.pages_seen.contains(&index)),
        };
        let all_pages_present = page.total_count > 0
            && records.len() >= page.total_count as usize
            && (0..highest_needed.max(1) as u32).all(|index| self.pages_seen.contains(&index));
        // Older Event Scripter installs (<=2.5) leave `page.complete = false`
        // whenever a package contains a synthetic OFFLINE empty-folder dummy
        // link alongside finished real files. Only unlock completion when:
        //   1. every announced page and record count has arrived,
        //   2. at least one history-vetted synthetic empty-folder placeholder is
        //      present (so normal incomplete snapshots without placeholders still
        //      strictly require `page.complete == true`),
        //   3. at least one real record is completed, and
        //   4. every non-placeholder record is completed, safe, and not
        //      blocked by extraction.
        let placeholder_blocked_complete = all_pages_present
            && records
                .iter()
                .any(|r| placeholders.is_vetted_placeholder(r))
            && records
                .iter()
                .any(|r| !placeholders.is_vetted_placeholder(r) && r.is_completed())
            && records.iter().all(|r| {
                placeholders.is_vetted_placeholder(r)
                    || (r.is_completed() && !r.unsafe_id && !r.extraction_blocks_import())
            });
        let complete = (page.complete
            && contiguous
            && (page.total_count == 0 || records.len() >= page.total_count as usize))
            || placeholder_blocked_complete;
        if complete {
            self.complete_persisted = true;
        }

        SnapshotState {
            complete,
            records,
            changed,
        }
    }
}

fn load_snapshot_row(
    conn: &Connection,
    bridge_id: &str,
    task_id: &str,
    snapshot_id: &str,
) -> Result<Option<(String, String, i64, i64)>> {
    conn.query_row(
        "SELECT pages_seen, records, complete, settled FROM netdisk_bridge_snapshots
         WHERE bridge_id = ?1 AND task_id = ?2 AND snapshot_id = ?3",
        params![bridge_id, task_id, snapshot_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )
    .optional()
    .map_err(Into::into)
}

/// Merge one page into its snapshot and report the merged state.
///
/// Records are merged by link identity, and a terminal observation is never
/// replaced by a non-terminal one: pages may arrive in any order, and an older
/// page must not be able to un-finish a link that has already completed.
fn merge_snapshot_page(
    conn: &Connection,
    bridge_id: &str,
    page: &BridgeSnapshotPage,
    placeholders: &mut TaskPlaceholderState,
) -> Result<SnapshotState> {
    let existing = load_snapshot_row(conn, bridge_id, &page.job_id, &page.snapshot_id)?;
    let mut overlay = SnapshotStateOverlay::from_existing(existing);
    let state = overlay.apply_page(page, placeholders);

    conn.execute(
        "INSERT INTO netdisk_bridge_snapshots
             (bridge_id, task_id, snapshot_id, pages_seen, records, complete, settled, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, strftime('%s','now'))
         ON CONFLICT(bridge_id, task_id, snapshot_id) DO UPDATE SET
             pages_seen = excluded.pages_seen,
             records = excluded.records,
             -- The page cursor rotates, so a non-final page arriving after the
             -- final one must not flip a complete snapshot back to incomplete.
             complete = CASE WHEN excluded.complete = 1 THEN 1
                             ELSE netdisk_bridge_snapshots.complete END,
             updated_at = excluded.updated_at",
        params![
            bridge_id,
            page.job_id,
            page.snapshot_id,
            serde_json::to_string(&overlay.pages_seen)?,
            serde_json::to_string(&state.records)?,
            state.complete as i64,
            overlay.settled
        ],
    )?;

    Ok(state)
}

/// The identity of one record within a snapshot. JD's link UUID when it is
/// usable, otherwise the record's own name so an unusable id is still tracked
/// instead of colliding with every other unusable record.
fn record_key(record: &BridgeLinkStatus) -> String {
    let id = record.link_id.trim();
    if !id.is_empty() {
        return id.to_string();
    }
    format!("unsafe:{}:{}", record.name, record.status)
}

fn record_status_changed(previous: &BridgeLinkStatus, current: &BridgeLinkStatus) -> bool {
    previous.status != current.status
        || previous.finished != current.finished
        || previous.skipped != current.skipped
        || previous.download_path != current.download_path
        // A failure that only adds an error (or an extraction verdict) is a
        // change worth an event: without these the transition was silent and
        // the panel never learned why a link stopped.
        || previous.error != current.error
        || previous.extraction_status != current.extraction_status
}

/// The manifest members a post still requires, as `(file name, length, digest)`.
fn manifest_file_expectations(
    conn: &Connection,
    post_id: i64,
) -> Result<Vec<(String, Option<u64>, String)>> {
    let mut stmt = conn.prepare(
        "SELECT target_path, expected_length, COALESCE(expected_blake3, '')
         FROM kemono_files
         WHERE post_id = ?1 AND present_in_manifest = 1 AND target_path != ''",
    )?;
    let rows = stmt.query_map(params![post_id], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Option<i64>>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (target_path, length, digest) = row?;
        let name = PathBuf::from(&target_path)
            .file_name()
            .map(|value| value.to_string_lossy().to_string())
            .unwrap_or_default();
        out.push((name, length.map(|value| value.max(0) as u64), digest));
    }
    Ok(out)
}

/// What a completed snapshot proves about one task.
#[derive(Debug, Clone)]
struct SettlementVerdict {
    settle: bool,
    reason: String,
    outputs: Vec<String>,
    settled_expected: Vec<String>,
}

fn bridge_table_exists(conn: &Connection, table: &str) -> Result<bool> {
    let exists: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
        params![table],
        |row| row.get(0),
    )?;
    Ok(exists > 0)
}

fn is_regular_non_symlink_under_dir(candidate: &Path, dir: &Path) -> bool {
    if candidate
        .components()
        .any(|component| component == std::path::Component::ParentDir)
    {
        return false;
    }
    let Ok(meta) = std::fs::symlink_metadata(candidate) else {
        return false;
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return false;
    }
    let Ok((canon_candidate, canon_dir)) = crate::fs_util::safe_canonicalize(candidate)
        .and_then(|cand| crate::fs_util::safe_canonicalize(dir).map(|base| (cand, base)))
    else {
        return false;
    };
    canon_candidate != canon_dir && canon_candidate.starts_with(&canon_dir)
}

pub(crate) fn task_submitted_staging_dir(
    conn: &Connection,
    task_id: &str,
) -> Result<Option<PathBuf>> {
    if !bridge_table_exists(conn, "netdisk_bridge_commands")? {
        return Ok(None);
    }
    let submitted: Option<String> = conn
        .query_row(
            "SELECT params FROM netdisk_bridge_commands WHERE job_id=?1 AND action='add_links' ORDER BY id DESC LIMIT 1",
            [task_id],
            |r| r.get(0),
        )
        .optional()?;
    submitted
        .map(|raw| -> Result<Option<PathBuf>> {
            let value: serde_json::Value = serde_json::from_str(&raw)?;
            Ok(value
                .get("destinationFolder")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|v| !v.is_empty() && validate_download_directory(v, "暂存目录").is_ok())
                .map(PathBuf::from))
        })
        .transpose()
        .map(|opt| opt.flatten())
}

fn configured_netdisk_staging_dir(conn: &Connection) -> Result<Option<PathBuf>> {
    let settings = load_netdisk_settings(conn)?;
    let trimmed = settings.staging_dir.trim();
    if trimmed.is_empty() || validate_download_directory(trimmed, "暂存目录").is_err() {
        return Ok(None);
    }
    Ok(Some(PathBuf::from(trimmed)))
}

/// Check whether `candidate` is a regular non-symlink file inside the authorized
/// staging folder of a known Netdisk bridge task (`destinationFolder` when
/// submitted, otherwise configured `netdisk_staging_dir`).
pub(crate) fn path_in_task_staging_dir(
    conn: &Connection,
    task_id: &str,
    bridge_id: Option<&str>,
    candidate: &Path,
) -> Result<bool> {
    let trimmed_task = task_id.trim();
    if trimmed_task.is_empty() || !bridge_table_exists(conn, "netdisk_bridge_tasks")? {
        return Ok(false);
    }
    let task_bridge: Option<String> = conn
        .query_row(
            "SELECT bridge_id FROM netdisk_bridge_tasks WHERE task_id = ?1",
            params![trimmed_task],
            |row| row.get(0),
        )
        .optional()?;
    let Some(task_bridge) = task_bridge else {
        return Ok(false);
    };
    if let Some(expected_bridge) = bridge_id {
        if task_bridge != expected_bridge {
            return Ok(false);
        }
    }
    if let Some(submitted_dir) = task_submitted_staging_dir(conn, trimmed_task)? {
        return Ok(is_regular_non_symlink_under_dir(candidate, &submitted_dir));
    }
    if let Some(configured_dir) = configured_netdisk_staging_dir(conn)? {
        return Ok(is_regular_non_symlink_under_dir(candidate, &configured_dir));
    }
    Ok(false)
}

/// Decide whether a completed snapshot may settle its task.
///
/// Every condition here exists because the opposite answer was reachable in the
/// previous implementation: a task identified by a guessed row, a version read
/// from the post's *current* manifest, and a single output treated as proof of a
/// whole delivery.
#[allow(clippy::too_many_arguments)]
fn evaluate_settlement(
    conn: &Connection,
    bridge_id: &str,
    session_id: &str,
    task: &BridgeTask,
    page: &BridgeSnapshotPage,
    state: &SnapshotState,
    known_placeholders: &TaskPlaceholderState,
    roots: &MediaRoots,
) -> Result<SettlementVerdict> {
    let refuse = |reason: &str| SettlementVerdict {
        settle: false,
        reason: reason.to_string(),
        outputs: Vec::new(),
        settled_expected: Vec::new(),
    };

    if task.bridge_id != bridge_id {
        return Ok(refuse("任务属于另一台下载器"));
    }
    if task.session_id != session_id {
        return Ok(refuse("任务属于另一次桥接会话，尚未对账"));
    }
    if page.manifest_version != 0 && page.manifest_version != task.manifest_version {
        return Ok(refuse("回执携带的清单版本与冻结版本不一致"));
    }
    if !state.complete {
        return Ok(refuse("清单快照尚未完整"));
    }
    if task.expected.is_empty() {
        return Ok(refuse("桥接尚未回报解析出的输出身份集合"));
    }
    let mut placeholders = known_placeholders.clone();
    placeholders.observe_records(state.records.iter());
    let expected_real: Vec<String> = task
        .expected
        .iter()
        .filter(|id| !placeholders.is_placeholder_id(id))
        .cloned()
        .collect();
    if expected_real.is_empty() {
        return Ok(refuse("回执未证明任何输出"));
    }
    let mut reported: Vec<String> = state
        .records
        .iter()
        .filter(|record| !placeholders.is_vetted_placeholder(record))
        .map(|record| record.link_id.trim().to_string())
        .filter(|id| !id.is_empty())
        .collect();
    reported.sort();
    reported.dedup();
    if reported != expected_real {
        return Ok(refuse("快照的输出身份集合与冻结集合不一致"));
    }

    let expectations = if task.post_id > 0 {
        let current_version: Option<i64> = conn
            .query_row(
                "SELECT manifest_version FROM kemono_posts WHERE id = ?1",
                params![task.post_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(current_version) = current_version else {
            return Ok(refuse("任务对应的作品已不存在"));
        };
        if current_version != task.manifest_version {
            return Ok(refuse("回执针对的清单版本已过期"));
        }
        manifest_file_expectations(conn, task.post_id)?
    } else {
        Vec::new()
    };
    let staging = task_submitted_staging_dir(conn, &task.task_id)?;
    let configured_staging = if staging.is_none() {
        configured_netdisk_staging_dir(conn)?
    } else {
        None
    };
    let by_link: BTreeMap<String, &BridgeLinkStatus> = state
        .records
        .iter()
        .map(|record| (record_key(record), record))
        .collect();

    let mut outputs = Vec::new();
    for expected_id in &expected_real {
        let Some(record) = by_link.get(expected_id) else {
            return Ok(refuse("冻结清单中仍有未回报的输出"));
        };
        if record.unsafe_id || record.link_id.trim().is_empty() {
            return Ok(refuse("回执包含超出安全整数范围的身份"));
        }
        if record.is_failed() {
            return Ok(refuse("冻结清单中存在失败的输出"));
        }
        if record.extraction_blocks_import() {
            return Ok(refuse("解压状态尚未终结"));
        }
        if !record.is_completed() {
            return Ok(refuse("冻结清单中仍有未完成的输出"));
        }
        let path = record.download_path.trim();
        if path.is_empty() {
            return Ok(refuse("已完成输出没有可确定的实际路径"));
        }
        let candidate = PathBuf::from(path);
        if let Some(staging) = staging.as_ref() {
            if !is_regular_non_symlink_under_dir(&candidate, staging) {
                return Ok(refuse("输出不在本任务的暂存目录内"));
            }
        } else if configured_staging
            .as_ref()
            .is_none_or(|dir| !is_regular_non_symlink_under_dir(&candidate, dir))
            && !path_under_authorized_roots(&candidate, roots)
        {
            return Ok(refuse("输出路径不在授权媒体根内"));
        }
        let metadata = match std::fs::symlink_metadata(&candidate) {
            Ok(metadata) => metadata,
            Err(_) => return Ok(refuse("输出文件无法读取")),
        };
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Ok(refuse("输出不是普通文件"));
        }
        if metadata.len() == 0 {
            return Ok(refuse("输出是空文件"));
        }
        if record.bytes_total_verified > 0 && metadata.len() != record.bytes_total_verified {
            return Ok(refuse("输出长度与下载器报告不符"));
        }
        // A manifest can carry the same basename under two remote paths
        // (`a/cover.png` and `b/cover.png`). The record names the downloaded
        // file by basename only, so it cannot be attributed to one entry;
        // comparing it against the first one refused a correct download on
        // every tick and the task could never settle. Only an unambiguous name
        // is checked.
        let mut same_name = expectations
            .iter()
            .filter(|(name, _, _)| !name.is_empty() && name == &record.name);
        if let (Some(entry), None) = (same_name.next(), same_name.next()) {
            let (_, expected_length, digest) = entry;
            if let Some(expected_length) = expected_length {
                if *expected_length > 0 && metadata.len() != *expected_length {
                    return Ok(refuse("输出长度与清单不符"));
                }
            }
            if !digest.is_empty() {
                let actual = match blake3_file(&candidate) {
                    Ok(actual) => actual,
                    Err(_) => return Ok(refuse("输出摘要无法计算")),
                };
                if !actual.eq_ignore_ascii_case(digest) {
                    return Ok(refuse("输出摘要与清单不符"));
                }
            }
        }
        outputs.push(path.to_string());
    }
    if outputs.is_empty() {
        return Ok(refuse("回执未证明任何输出"));
    }
    Ok(SettlementVerdict {
        settle: true,
        reason: String::new(),
        outputs,
        settled_expected: expected_real,
    })
}

fn blake3_file(path: &PathBuf) -> Result<String> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher.finalize().to_hex().to_string())
}

fn request_digest(payload: &BridgeExchangePayload) -> Result<String> {
    let encoded = serde_json::to_vec(payload)?;
    let mut hasher = Sha256::new();
    hasher.update(&encoded);
    Ok(format!("{:x}", hasher.finalize()))
}

fn load_bridge_response(
    conn: &Connection,
    bridge_id: &str,
    session_id: &str,
    seq: u64,
) -> Result<Option<(String, String)>> {
    conn.query_row(
        "SELECT request_digest, response_json FROM netdisk_bridge_responses
         WHERE bridge_id = ?1 AND session_id = ?2 AND seq = ?3",
        params![bridge_id, session_id, seq as i64],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .optional()
    .map_err(Into::into)
}

fn store_bridge_response(
    conn: &Connection,
    payload: &BridgeExchangePayload,
    digest: &str,
    response: &BridgeExchangeResponse,
) -> Result<()> {
    let encoded = serde_json::to_string(response)?;
    conn.execute(
        "INSERT INTO netdisk_bridge_responses
             (bridge_id, session_id, seq, request_digest, response_json, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, strftime('%s','now'))
         ON CONFLICT(bridge_id, session_id, seq) DO UPDATE SET
             request_digest = excluded.request_digest,
             response_json = excluded.response_json,
             created_at = excluded.created_at",
        params![
            payload.bridge_id,
            payload.session_id,
            payload.seq as i64,
            digest,
            encoded
        ],
    )?;
    conn.execute(
        "DELETE FROM netdisk_bridge_responses
         WHERE bridge_id = ?1 AND session_id = ?2 AND seq NOT IN (
             SELECT seq FROM netdisk_bridge_responses
             WHERE bridge_id = ?1 AND session_id = ?2
             ORDER BY seq DESC LIMIT ?3
         )",
        params![
            payload.bridge_id,
            payload.session_id,
            BRIDGE_RESPONSE_WINDOW
        ],
    )?;
    Ok(())
}

fn record_bridge_session(conn: &Connection, payload: &BridgeExchangePayload) -> Result<()> {
    let capabilities = payload
        .capabilities
        .as_ref()
        .map(|value| serde_json::to_string(value).unwrap_or_default())
        .unwrap_or_default();
    let handshaked = payload.capabilities.is_some() as i64;
    conn.execute(
        "INSERT INTO netdisk_bridge_sessions
             (bridge_id, session_id, last_seq, last_ack, handshaked, capabilities,
              created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, strftime('%s','now'), strftime('%s','now'))
         ON CONFLICT(bridge_id, session_id) DO UPDATE SET
             last_seq = MAX(last_seq, excluded.last_seq),
             last_ack = MAX(last_ack, excluded.last_ack),
             handshaked = MAX(handshaked, excluded.handshaked),
             capabilities = CASE WHEN excluded.capabilities != '' THEN excluded.capabilities
                                 ELSE capabilities END,
             updated_at = excluded.updated_at",
        params![
            payload.bridge_id,
            payload.session_id,
            payload.seq as i64,
            payload.ack as i64,
            handshaked,
            capabilities
        ],
    )?;
    Ok(())
}

/// Whether the newest handshake for a bridge trusts the running script enough
/// to settle anything.
fn bridge_capabilities_trusted(conn: &Connection, bridge_id: &str) -> Result<bool> {
    Ok(bridge_capabilities(conn, bridge_id)?
        .map(|parsed| parsed.is_trusted())
        .unwrap_or(false))
}

/// The newest handshake a bridge reported, if it reported one.
fn bridge_capabilities(conn: &Connection, bridge_id: &str) -> Result<Option<BridgeCapabilities>> {
    let row: Option<(String, i64)> = conn
        .query_row(
            "SELECT capabilities, handshaked FROM netdisk_bridge_sessions
             WHERE bridge_id = ?1
             AND updated_at >= CAST(strftime('%s','now') AS INTEGER) - ?2
             ORDER BY updated_at DESC, rowid DESC LIMIT 1",
            params![bridge_id, NETDISK_HEARTBEAT_TIMEOUT_SECS],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((capabilities, handshaked)) = row else {
        return Ok(None);
    };
    if handshaked != 1 || capabilities.trim().is_empty() {
        return Ok(None);
    }
    Ok(Some(
        serde_json::from_str(&capabilities).unwrap_or_default(),
    ))
}

/// The pre-check `PLAN_NETDISK_JDOWNLOADER_2026-09-14.md` §6.6 requires before
/// any link is moved into JD's download list.
///
/// `moveToDownloadlist` reads JD's global `LINKGRABBER_AUTO_START_ENABLED` and
/// uses it as the final auto-start decision, so a move is only isolated when the
/// installed script has reported that setting as off. Gallery never reads or
/// writes JD's configuration itself; when the answer is missing or positive the
/// move stops and the user is told to change it in JD.
pub fn bridge_move_is_isolated(conn: &Connection, bridge_id: &str) -> Result<bool> {
    ensure_netdisk_bridge_schema(conn)?;
    Ok(bridge_capabilities(conn, bridge_id)?
        .map(|capabilities| capabilities.move_is_isolated())
        .unwrap_or(false))
}

/// The session a newly issued task should be bound to.
///
/// A task names the session that created it, so a report from a different run
/// is refused until that run handshakes and adopts the task. Issuing a task
/// before any handshake would bind it to nothing, so the caller is told to
/// pair the bridge first.
pub fn latest_bridge_session(conn: &Connection, bridge_id: &str) -> Result<Option<String>> {
    ensure_netdisk_bridge_schema(conn)?;
    let row: Option<(String, i64)> = conn
        .query_row(
            "SELECT session_id, handshaked FROM netdisk_bridge_sessions
             WHERE bridge_id = ?1
             AND updated_at >= CAST(strftime('%s','now') AS INTEGER) - ?2
             ORDER BY updated_at DESC, rowid DESC LIMIT 1",
            params![bridge_id, NETDISK_HEARTBEAT_TIMEOUT_SECS],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    if !bridge_capabilities_trusted(conn, bridge_id)? {
        return Ok(None);
    }
    Ok(row
        .filter(|(_, handshaked)| *handshaked == 1)
        .map(|(id, _)| id))
}

/// The bridge identity a task is issued under.
pub fn default_bridge_identity() -> &'static str {
    "jd-local"
}

/// Hand a restarted bridge the tasks its previous session owned.
///
/// Both `issued` (never submitted) and `submitted` (delivered to the
/// downloader) tasks move across: JDownloader persists its link list across
/// restarts — only the script's session property is volatile — so a
/// `submitted` task's package survives and the new session's snapshots must be
/// allowed to settle it. Leaving it on the old session refused every later
/// report with "尚未对账" and the task could never confirm.
///
/// A `submitted` task also has its outstanding `add_links` command superseded
/// here: re-sending it to the fresh session would bypass the script's dedup
/// memory (also volatile) and download the whole package a second time. The
/// package itself is the reconciliation — if it truly is gone, the panel's
/// retry path queues a fresh command.
///
/// Only commands the old session may have actually received are superseded.
/// A command still `queued` was never dispatched to anyone (dispatch stamps
/// `issued` the moment it is sent), so the fresh session's empty dedup memory
/// is exactly right for it: confirming it here would silently drop the only
/// copy of the delivery and strand the task at 待核对 forever.
fn adopt_bridge_tasks(conn: &Connection, bridge_id: &str, session_id: &str) -> Result<usize> {
    let submitted_tasks: Vec<String> = {
        let mut stmt = conn.prepare(
            "SELECT task_id FROM netdisk_bridge_tasks
             WHERE bridge_id = ?1 AND session_id != ?2 AND state = ?3",
        )?;
        let rows = stmt
            .query_map(
                params![bridge_id, session_id, BRIDGE_TASK_SUBMITTED],
                |row| row.get(0),
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };
    let changed = conn.execute(
        "UPDATE netdisk_bridge_tasks SET session_id = ?1, updated_at = strftime('%s','now')
         WHERE bridge_id = ?2 AND session_id != ?1 AND state IN (?3, ?4)",
        params![
            session_id,
            bridge_id,
            BRIDGE_TASK_REGISTERED,
            BRIDGE_TASK_SUBMITTED
        ],
    )?;
    for task_id in submitted_tasks {
        conn.execute(
            "UPDATE netdisk_bridge_commands
             SET status = ?1, dispatched_at = strftime('%s','now')
             WHERE bridge_id = ?2 AND job_id = ?3 AND action = 'add_links'
               AND status IN (?4, ?5)",
            params![
                BRIDGE_COMMAND_CONFIRMED,
                bridge_id,
                task_id,
                BRIDGE_COMMAND_ISSUED,
                BRIDGE_COMMAND_UNCERTAIN
            ],
        )?;
    }
    Ok(changed)
}

/// Answer the commands this bridge should act on.
///
/// A command already `issued` is re-sent with the same identity so the bridge
/// can de-duplicate it. For a side-effecting action that retransmit also moves
/// the command to `uncertain`: Gallery no longer knows whether the first copy
/// landed, and pretending otherwise is how a link gets added twice.
fn dispatch_bridge_commands(conn: &Connection, bridge_id: &str) -> Result<Vec<BridgeCommand>> {
    // The attempt cap belongs in the query, not only in the loop below: an
    // exhausted command was rewritten to `uncertain` and left in the window,
    // and nothing ever deletes `netdisk_bridge_commands` rows. Fifty such
    // commands (oldest first, ordered by id) filled the LIMIT forever, so every
    // later command — including a plain `remove` — was never dispatched while
    // the panel kept answering 202. Filtering here lets exhausted rows age out
    // of the window instead of starving live ones.
    let mut stmt = conn.prepare(
        "SELECT id, command_id, job_id, action, params, status, attempts
         FROM netdisk_bridge_commands
         WHERE bridge_id = ?1 AND status IN (?2, ?3, ?4)
           AND attempts < ?5
         ORDER BY id ASC
         LIMIT 50",
    )?;
    let rows = stmt
        .query_map(
            params![
                bridge_id,
                BRIDGE_COMMAND_QUEUED,
                BRIDGE_COMMAND_ISSUED,
                BRIDGE_COMMAND_UNCERTAIN,
                BRIDGE_COMMAND_ATTEMPT_CAP
            ],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, i64>(6)?,
                ))
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(stmt);

    let mut commands = Vec::new();
    let mut max_id = 0i64;
    for (id, command_id, job_id, action, params_str, status, attempts) in rows {
        let next_attempts = attempts + 1;
        if next_attempts > BRIDGE_COMMAND_ATTEMPT_CAP {
            conn.execute(
                "UPDATE netdisk_bridge_commands SET status = ?1 WHERE id = ?2",
                params![BRIDGE_COMMAND_UNCERTAIN, id],
            )?;
            continue;
        }
        let next_status = if status == BRIDGE_COMMAND_QUEUED {
            BRIDGE_COMMAND_ISSUED
        } else if SIDE_EFFECT_ACTIONS.contains(&action.as_str()) {
            BRIDGE_COMMAND_UNCERTAIN
        } else {
            BRIDGE_COMMAND_ISSUED
        };
        conn.execute(
            "UPDATE netdisk_bridge_commands
             SET status = ?1, attempts = ?2, dispatched_at = strftime('%s','now')
             WHERE id = ?3",
            params![next_status, next_attempts, id],
        )?;
        let params_val: serde_json::Value =
            serde_json::from_str(&params_str).unwrap_or(serde_json::Value::Null);
        commands.push(BridgeCommand {
            command_id,
            job_id,
            action,
            params: params_val,
        });
        if id > max_id {
            max_id = id;
        }
    }
    let _ = max_id;
    Ok(commands)
}

/// Apply the bridge's acknowledgement of a command.
///
/// An acknowledgement is the only thing that completes a command. A transport
/// sequence number is not one, and neither is a later heartbeat: `uncertain`
/// stays until the bridge actually reports the outcome.
///
/// Two shapes of completion arrive, and they carry different authority:
/// `command_results` speak for an execution, while a bare `command_acks`
/// entry only says "I saw this command" — the template sends both for every
/// result. An ack may therefore never overwrite a recorded failure: when the
/// results loop has already re-queued the command with its error, the ack
/// that travels with the same report must not confirm it. A `duplicate`
/// result answers from the script's executed memory instead of running
/// anything; when that memory's last execution is known to have failed, the
/// command goes `uncertain` with the original error instead of being
/// confirmed with the real reason overwritten by the word "duplicate".
fn settle_bridge_command(
    conn: &Connection,
    bridge_id: &str,
    command_id: &str,
    ok: bool,
    detail: &str,
    from_ack: bool,
) -> Result<()> {
    let trimmed = command_id.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    let previous: Option<(String, i64, String, String)> = conn
        .query_row(
            "SELECT status, attempts, COALESCE(last_error, ''), action FROM netdisk_bridge_commands
             WHERE bridge_id = ?1 AND command_id = ?2",
            params![bridge_id, trimmed],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;
    let Some((status, attempts, last_error, action)) = previous else {
        return Ok(());
    };
    // Confirmed is terminal: a late failure or duplicate ack (for instance an
    // in-flight `add_links` reply after `remove_bridge_task` superseded it)
    // must never resurrect or downgrade a confirmed command.
    if status == BRIDGE_COMMAND_CONFIRMED {
        return Ok(());
    }
    let recorded_failure = !last_error.trim().is_empty();
    if from_ack && recorded_failure {
        return Ok(());
    }
    let remove_already_absent =
        !ok && action == "remove" && detail.trim() == "task has no download links";
    let (next, error_to_store) = if ok || remove_already_absent {
        if detail == "duplicate" && recorded_failure {
            (BRIDGE_COMMAND_UNCERTAIN, last_error)
        } else {
            // Never store non-empty success details (JD job id, "already absent")
            // in `last_error`, so later duplicate checks cannot misclassify them
            // as prior failures.
            (BRIDGE_COMMAND_CONFIRMED, String::new())
        }
    } else if attempts >= BRIDGE_COMMAND_ATTEMPT_CAP {
        (BRIDGE_COMMAND_UNCERTAIN, detail.to_string())
    } else {
        (BRIDGE_COMMAND_QUEUED, detail.to_string())
    };
    conn.execute(
        "UPDATE netdisk_bridge_commands
         SET status = ?1, last_error = ?2,
             completed_at = CASE WHEN ?1 = ?3 THEN strftime('%s','now') ELSE completed_at END
         WHERE bridge_id = ?4 AND command_id = ?5 AND status != ?3",
        params![
            next,
            error_to_store,
            BRIDGE_COMMAND_CONFIRMED,
            bridge_id,
            trimmed
        ],
    )?;
    Ok(())
}

fn log_bridge_event(conn: &Connection, level: &str, kind: &str, message: &str, detail: &str) {
    let _ = conn.execute(
        "INSERT INTO pawchive_events (created_at, level, kind, message, detail)
         VALUES (strftime('%Y-%m-%dT%H:%M:%fZ','now'), ?1, ?2, ?3, ?4)",
        params![level, kind, message, detail],
    );
}

fn bridge_event_dedup_key(task_id: Option<&str>) -> String {
    match task_id.map(str::trim).filter(|id| !id.is_empty()) {
        Some(id) => format!("task:{id}"),
        None => "bridge:unidentified".to_string(),
    }
}

fn clear_bridge_event_dedup(conn: &Connection, task_id: &str) {
    let key = bridge_event_dedup_key(Some(task_id));
    let _ = conn.execute(
        "DELETE FROM netdisk_bridge_event_state WHERE dedup_key = ?1",
        params![key],
    );
}

/// Record a bridge event only when `(kind, message, detail)` differs from the
/// last recorded warning for `dedup_key` (O(1) PK lookup on
/// `netdisk_bridge_event_state`, never scanning `pawchive_events`).
fn log_bridge_event_deduped(
    conn: &Connection,
    dedup_key: &str,
    level: &str,
    kind: &str,
    message: &str,
    detail: &str,
) {
    let unchanged = conn
        .query_row(
            "SELECT last_kind = ?2 AND last_message = ?3 AND last_detail = ?4
             FROM netdisk_bridge_event_state
             WHERE dedup_key = ?1",
            params![dedup_key, kind, message, detail],
            |row| row.get::<_, i64>(0),
        )
        .optional()
        .ok()
        .flatten()
        .is_some_and(|matched| matched == 1);
    if unchanged {
        return;
    }
    log_bridge_event(conn, level, kind, message, detail);
    let _ = conn.execute(
        "INSERT INTO netdisk_bridge_event_state
             (dedup_key, last_kind, last_message, last_detail, updated_at)
         VALUES (?1, ?2, ?3, ?4, strftime('%s','now'))
         ON CONFLICT(dedup_key) DO UPDATE SET
             last_kind = excluded.last_kind,
             last_message = excluded.last_message,
             last_detail = excluded.last_detail,
             updated_at = excluded.updated_at",
        params![dedup_key, kind, message, detail],
    );
}

/// Process an incoming bridge exchange payload from the local JDownloader instance.
///
/// The order matters and is the contract:
///   1. a request whose sequence number was already answered is answered again
///      from the stored response, so a lost reply cannot lose a command;
///   2. every side effect and every bookkeeping write lands before the response
///      is returned;
///   3. a task is settled only from a complete snapshot whose identity set,
///      frozen manifest version and on-disk outputs all check out.
pub fn process_bridge_exchange(
    conn: &Connection,
    payload: &BridgeExchangePayload,
    roots: &MediaRoots,
) -> Result<BridgeExchangeResponse> {
    ensure_netdisk_bridge_schema(conn)?;

    if payload.bridge_id.trim().is_empty() {
        return Err(anyhow::Error::new(BridgeInvalid(
            "bridge_id is required".to_string(),
        )));
    }
    if payload.session_id.trim().is_empty() {
        return Err(anyhow::Error::new(BridgeInvalid(
            "session_id is required".to_string(),
        )));
    }
    if payload.seq == 0 {
        return Err(anyhow::Error::new(BridgeInvalid(
            "seq starts at 1".to_string(),
        )));
    }
    // The envelope names the protocol it speaks; trusting a payload of an
    // unknown version means guessing at fields that may not mean what this
    // reader assumes. The capabilities check below is about what the bridge
    // can do — this one is about what the payload is.
    if payload.version != NETDISK_PROTOCOL_VERSION {
        return Err(anyhow::Error::new(BridgeInvalid(format!(
            "unsupported bridge payload version {} (this build speaks {})",
            payload.version, NETDISK_PROTOCOL_VERSION
        ))));
    }

    let digest = request_digest(payload)?;
    if let Some((stored_digest, stored_response)) =
        load_bridge_response(conn, &payload.bridge_id, &payload.session_id, payload.seq)?
    {
        if stored_digest != digest {
            return Err(anyhow::Error::new(BridgeConflict(format!(
                "seq {} was already answered for a different request",
                payload.seq
            ))));
        }
        let mut response: BridgeExchangeResponse = serde_json::from_str(&stored_response)?;
        response.replayed = true;
        response.script_revision = bridge_script_revision().to_string();
        return Ok(response);
    }

    let trusted = {
        let tx =
            rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
        record_bridge_session(&tx, payload)?;
        if payload.capabilities.is_some() {
            adopt_bridge_tasks(&tx, &payload.bridge_id, &payload.session_id)?;
        }
        tx.commit()?;
        bridge_capabilities_trusted(conn, &payload.bridge_id)?
    };

    // Phase A: perform read-only snapshot projection and filesystem settlement
    // verification (stat / safe_canonicalize / BLAKE3) BEFORE opening the
    // single IMMEDIATE transaction so disk I/O never stalls SQLite writers or
    // leaves dispatched commands committed ahead of settlement/response storage.
    let mut preview_tasks: HashMap<String, BridgeTask> = HashMap::new();
    let mut preview_snapshots: HashMap<(String, String), SnapshotStateOverlay> = HashMap::new();
    let mut preview_placeholders: HashMap<String, TaskPlaceholderState> = HashMap::new();
    let mut phase_a_verdicts: HashMap<usize, SettlementVerdict> = HashMap::new();
    for (page_idx, page) in payload.pages.iter().enumerate() {
        let job_id = page.job_id.trim();
        let snapshot_id = page.snapshot_id.trim();
        if job_id.is_empty() || snapshot_id.is_empty() {
            continue;
        }
        let task = if let Some(cached) = preview_tasks.get(job_id) {
            Some(cached.clone())
        } else {
            let loaded = load_bridge_task(conn, job_id)?;
            if let Some(ref t) = loaded {
                preview_tasks.insert(job_id.to_string(), t.clone());
            }
            loaded
        };
        let Some(task) = task else {
            continue;
        };
        if task.bridge_id != payload.bridge_id
            || task.state == BRIDGE_TASK_SETTLED
            || task.state == BRIDGE_TASK_REMOVED
        {
            continue;
        }
        let placeholders = match preview_placeholders.entry(job_id.to_string()) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => entry.insert(
                load_task_placeholder_state(conn, &payload.bridge_id, job_id)?,
            ),
        };
        let key = (job_id.to_string(), snapshot_id.to_string());
        let overlay = match preview_snapshots.entry(key) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                let existing = load_snapshot_row(conn, &payload.bridge_id, job_id, snapshot_id)?;
                entry.insert(SnapshotStateOverlay::from_existing(existing))
            }
        };
        placeholders.observe_records(overlay.by_link.values());
        placeholders.observe_records(page.records.iter());
        if !page.expected.is_empty() {
            let clean = clean_expected_ids(&page.expected);
            if !clean.is_empty() {
                let effective_incoming = effective_expected_ids(&clean, placeholders);
                if task.expected.is_empty() {
                    if let Some(cached) = preview_tasks.get_mut(job_id) {
                        cached.expected = effective_incoming;
                    }
                } else {
                    let effective_frozen = effective_expected_ids(&task.expected, placeholders);
                    if effective_frozen != effective_incoming {
                        continue;
                    }
                }
            }
        }
        let state = overlay.apply_page(page, placeholders);
        if !state.complete || !trusted {
            continue;
        }
        let refreshed_task = preview_tasks.get(job_id).unwrap_or(&task);
        let verdict = evaluate_settlement(
            conn,
            &payload.bridge_id,
            &payload.session_id,
            refreshed_task,
            page,
            &state,
            placeholders,
            roots,
        )?;
        phase_a_verdicts.insert(page_idx, verdict);
    }

    let mut settled_receipts = 0usize;
    let mut errors = 0usize;
    let mut rejected = 0usize;
    let mut settlements: Vec<(BridgeTask, Vec<String>, Vec<String>)> = Vec::new();

    {
        // Phase B: atomically persist command outcomes, frozen expectations,
        // snapshot merges, settled receipts/task states, newly dispatched
        // commands, start directives, and cached exchange response in one
        // IMMEDIATE transaction.
        let tx =
            rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;

        // Outcomes before receipts: the results loop is the only writer that
        // may record a failure, and the acks loop must see it so the ack that
        // travels with the same report cannot confirm over it.
        for result in &payload.command_results {
            settle_bridge_command(
                &tx,
                &payload.bridge_id,
                &result.command_id,
                result.ok,
                &result.detail,
                false,
            )?;
        }
        for command_id in &payload.command_acks {
            settle_bridge_command(&tx, &payload.bridge_id, command_id, true, "", true)?;
        }

        for (page_idx, page) in payload.pages.iter().enumerate() {
            if page.job_id.trim().is_empty() || page.snapshot_id.trim().is_empty() {
                rejected += 1;
                let dedup_key = bridge_event_dedup_key(None);
                log_bridge_event_deduped(
                    &tx,
                    &dedup_key,
                    "warn",
                    "bridge_report_unidentified",
                    "本地桥回报了没有任务身份或快照身份的清单页",
                    "",
                );
                continue;
            }
            let job_id = page.job_id.trim();
            let dedup_key = bridge_event_dedup_key(Some(job_id));
            let Some(task) = load_bridge_task(&tx, job_id)? else {
                // A report for a task Gallery never issued is refused, not
                // guessed at. This is the path a numeric UUID used to take.
                rejected += 1;
                log_bridge_event_deduped(
                    &tx,
                    &dedup_key,
                    "warn",
                    "bridge_report_unpaired",
                    &format!("本地桥回报了未登记的任务 {job_id}"),
                    &page.snapshot_id,
                );
                continue;
            };
            if task.bridge_id != payload.bridge_id {
                rejected += 1;
                log_bridge_event_deduped(
                    &tx,
                    &dedup_key,
                    "warn",
                    "bridge_report_foreign_bridge",
                    &format!("任务 {} 属于另一台下载器", task.task_id),
                    &payload.bridge_id,
                );
                continue;
            }
            if task.state == BRIDGE_TASK_REMOVED {
                continue;
            }
            let mut placeholders =
                load_task_placeholder_state(&tx, &payload.bridge_id, &task.task_id)?;
            placeholders.observe_records(page.records.iter());
            if !page.expected.is_empty() {
                let frozen = freeze_task_expectations(&tx, &task, &page.expected, &placeholders)?;
                if !frozen {
                    rejected += 1;
                    log_bridge_event_deduped(
                        &tx,
                        &dedup_key,
                        "warn",
                        "bridge_report_manifest_changed",
                        &format!("任务 {} 的输出身份集合已变化，保持冻结集合", task.task_id),
                        &page.snapshot_id,
                    );
                    continue;
                }
            }
            if task.state == BRIDGE_TASK_SETTLED {
                continue;
            }
            let state = merge_snapshot_page(&tx, &payload.bridge_id, page, &mut placeholders)?;
            if !state.changed.is_empty() {
                clear_bridge_event_dedup(&tx, &task.task_id);
            }
            let has_real_record = state
                .records
                .iter()
                .any(|record| !placeholders.is_vetted_placeholder(record));
            for record in &state.changed {
                if record.is_failed()
                    && !(has_real_record && placeholders.is_vetted_placeholder(record))
                {
                    errors += 1;
                    let detail = record
                        .error
                        .as_deref()
                        .filter(|value| !value.trim().is_empty())
                        .unwrap_or(record.status.as_str());
                    log_bridge_event(
                        &tx,
                        "warn",
                        "bridge_receipt_failed",
                        &format!("本地桥任务 {} 报告输出失败：{detail}", task.task_id),
                        &record.download_path,
                    );
                }
            }
            if !state.complete {
                continue;
            }
            let task = load_bridge_task(&tx, job_id)?.unwrap_or(task);
            if !trusted {
                rejected += 1;
                log_bridge_event_deduped(
                    &tx,
                    &dedup_key,
                    "warn",
                    "bridge_capability_unverified",
                    &format!("本地桥脚本能力未通过握手校验，任务 {} 不结算", task.task_id),
                    &payload.bridge_id,
                );
                continue;
            }

            let Some(verdict) = phase_a_verdicts.remove(&page_idx) else {
                rejected += 1;
                log_bridge_event_deduped(
                    &tx,
                    &dedup_key,
                    "warn",
                    "bridge_receipt_rejected",
                    &format!(
                        "本地桥任务 {} 的回执未结算：任务状态在并发事务间发生变化，等待重试",
                        task.task_id
                    ),
                    &page.snapshot_id,
                );
                continue;
            };
            if !verdict.settle {
                rejected += 1;
                log_bridge_event_deduped(
                    &tx,
                    &dedup_key,
                    "warn",
                    "bridge_receipt_rejected",
                    &format!(
                        "本地桥任务 {} 的回执未结算：{}",
                        task.task_id, verdict.reason
                    ),
                    &page.snapshot_id,
                );
                continue;
            }

            // Re-verify invariants inside the IMMEDIATE write transaction so a
            // concurrent session adoption, manifest change, or snapshot edit
            // between Phase A and Phase B cannot bypass verification.
            let expected_real: Vec<String> = task
                .expected
                .iter()
                .filter(|id| !placeholders.is_placeholder_id(id))
                .cloned()
                .collect();
            let mut reported: Vec<String> = state
                .records
                .iter()
                .filter(|record| !placeholders.is_vetted_placeholder(record))
                .map(|record| record.link_id.trim().to_string())
                .filter(|id| !id.is_empty())
                .collect();
            reported.sort();
            reported.dedup();
            let post_version_ok = if task.post_id > 0 {
                tx.query_row(
                    "SELECT manifest_version FROM kemono_posts WHERE id = ?1",
                    params![task.post_id],
                    |row| row.get::<_, i64>(0),
                )
                .optional()?
                .is_some_and(|v| v == task.manifest_version)
            } else {
                true
            };
            let current_completed_paths: BTreeSet<&str> = state
                .records
                .iter()
                .filter(|r| r.is_completed())
                .map(|r| r.download_path.trim())
                .filter(|p| !p.is_empty())
                .collect();
            let outputs_still_present = !verdict.outputs.is_empty()
                && verdict
                    .outputs
                    .iter()
                    .all(|p| current_completed_paths.contains(p.as_str()));
            if task.bridge_id != payload.bridge_id
                || task.session_id != payload.session_id
                || (page.manifest_version != 0 && page.manifest_version != task.manifest_version)
                || task.expected.is_empty()
                || expected_real.is_empty()
                || reported != expected_real
                || verdict.settled_expected != expected_real
                || !post_version_ok
                || !outputs_still_present
            {
                rejected += 1;
                log_bridge_event_deduped(
                    &tx,
                    &dedup_key,
                    "warn",
                    "bridge_receipt_rejected",
                    &format!(
                        "本地桥任务 {} 的回执未结算：事务核验期间任务状态或清单已变化",
                        task.task_id
                    ),
                    &page.snapshot_id,
                );
                continue;
            }

            settlements.push((task, verdict.outputs, verdict.settled_expected));
        }

        for (task, outputs, settled_expected) in &settlements {
            let receipt = ExternalReceipt {
                post_id: task.post_id,
                manifest_version: task.manifest_version,
                task_id: task.task_id.clone(),
                result: "completed".to_string(),
                output_paths: outputs.clone(),
                note: String::new(),
                bridge_id: payload.bridge_id.clone(),
            };
            let bridge = ExternalBridge {
                bridge_id: payload.bridge_id.clone(),
            };
            let dedup_key = bridge_event_dedup_key(Some(&task.task_id));
            match record_external_receipt(&tx, &receipt, roots, Some(&bridge))? {
                ReceiptOutcome::Recorded => {
                    settled_receipts += 1;
                    let settled_expected_json = serde_json::to_string(settled_expected)?;
                    tx.execute(
                        "UPDATE netdisk_bridge_tasks
                         SET state = ?1, expected = ?2, updated_at = strftime('%s','now')
                         WHERE task_id = ?3",
                        params![BRIDGE_TASK_SETTLED, settled_expected_json, task.task_id],
                    )?;
                    clear_bridge_event_dedup(&tx, &task.task_id);
                }
                ReceiptOutcome::Duplicate => {
                    let settled_expected_json = serde_json::to_string(settled_expected)?;
                    tx.execute(
                        "UPDATE netdisk_bridge_tasks
                         SET state = ?1, expected = ?2, updated_at = strftime('%s','now')
                         WHERE task_id = ?3",
                        params![BRIDGE_TASK_SETTLED, settled_expected_json, task.task_id],
                    )?;
                    clear_bridge_event_dedup(&tx, &task.task_id);
                }
                ReceiptOutcome::Stale => {
                    log_bridge_event_deduped(
                        &tx,
                        &dedup_key,
                        "warn",
                        "bridge_receipt_stale",
                        &format!("本地桥任务 {} 的回执版本已过期，仅留作历史", task.task_id),
                        "",
                    );
                }
                ReceiptOutcome::Rejected(reason) => {
                    errors += 1;
                    log_bridge_event_deduped(
                        &tx,
                        &dedup_key,
                        "warn",
                        "bridge_receipt_rejected",
                        &format!("本地桥任务 {} 的回执被拒：{reason}", task.task_id),
                        "",
                    );
                }
                ReceiptOutcome::NotFound => {
                    errors += 1;
                    log_bridge_event_deduped(
                        &tx,
                        &dedup_key,
                        "warn",
                        "bridge_receipt_not_found",
                        &format!("本地桥任务 {} 的目标作品不存在", task.task_id),
                        "",
                    );
                }
            }
        }
        tx.execute(
            "UPDATE netdisk_bridge_snapshots SET settled = 1
             WHERE bridge_id = ?1 AND settled = 0 AND complete = 1
               AND task_id IN (SELECT task_id FROM netdisk_bridge_tasks WHERE state = ?2)",
            params![payload.bridge_id, BRIDGE_TASK_SETTLED],
        )?;

        let commands = dispatch_bridge_commands(&tx, &payload.bridge_id)?;
        let response = BridgeExchangeResponse {
            // `ok` answers the exchange, not the report content: the script
            // drops every pending command for a tick it reads as rejected, so
            // coupling it to `errors` (routine failed-link reports, refused
            // receipts) made command delivery hostage to unrelated download
            // noise while each refusal still burned an attempt. The counts
            // below carry the diagnostics; `errors` stays for that reason.
            ok: true,
            ack: payload.seq,
            settled_receipts,
            errors,
            rejected,
            replayed: false,
            script_revision: bridge_script_revision().to_string(),
            commands,
            tasks: start_directives(&tx, &payload.bridge_id)?,
        };
        store_bridge_response(&tx, payload, &digest, &response)?;
        tx.commit()?;
        Ok(response)
    }
}
