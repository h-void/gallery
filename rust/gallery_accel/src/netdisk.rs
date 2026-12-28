use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::media_roots::{path_under_authorized_roots, MediaRoots};
use crate::pawchive::{
    column_present, ensure_app_settings_table, ensure_columns, get_app_setting, query_opt,
    query_vec, record_external_receipt, set_app_setting, sql_placeholders, table_exists,
    truncate_chars, ExternalBridge, ExternalReceipt, ReceiptOutcome,
};

pub const KEY_NETDISK_ENABLED: &str = "netdisk_enabled";
pub const KEY_NETDISK_AUTO_START: &str = "netdisk_auto_start";
pub const KEY_NETDISK_AUTO_IMPORT: &str = "netdisk_auto_import";
pub const KEY_NETDISK_CLEANUP_AFTER_IMPORT: &str = "netdisk_cleanup_after_import";
pub const KEY_NETDISK_STAGING_DIR: &str = "netdisk_staging_dir";
pub const KEY_NETDISK_IMPORT_DIR: &str = "netdisk_import_dir";
pub const KEY_NETDISK_CHECK_INTERVAL_SECS: &str = "netdisk_check_interval_secs";
pub const KEY_NETDISK_RESERVE_SPACE_GIB: &str = "netdisk_reserve_space_gib";
pub const KEY_NETDISK_BRIDGE_TOKEN_HASH: &str = "netdisk_bridge_token_hash";
// Private pairing material, never returned in settings/status responses.
const KEY_NETDISK_BRIDGE_TOKEN: &str = "netdisk_bridge_token";
pub const KEY_NETDISK_DISCONNECTED: &str = "netdisk_disconnected";

pub const NETDISK_PROTOCOL_VERSION: &str = "2";
pub const NETDISK_SCRIPT_VERSION: &str = "2.6";
pub const NETDISK_LOADER_VERSION: &str = "2";
pub const NETDISK_HEARTBEAT_TIMEOUT_SECS: i64 = 60;
const BRIDGE_RESPONSE_WINDOW: i64 = 64;
const BRIDGE_COMMAND_ATTEMPT_CAP: i64 = 5;

pub const BRIDGE_COMMAND_QUEUED: &str = "queued";
pub const BRIDGE_COMMAND_ISSUED: &str = "issued";
pub const BRIDGE_COMMAND_CONFIRMED: &str = "confirmed";
pub const BRIDGE_COMMAND_UNCERTAIN: &str = "uncertain";
const SIDE_EFFECT_ACTIONS: [&str; 2] = ["add_links", "remove"];

macro_rules! define_str_error {
    ($name:ident) => {
        #[derive(Debug)]
        pub struct $name(pub String);
        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(&self.0)
            }
        }
        impl std::error::Error for $name {}
    };
}
define_str_error!(BridgeConflict);
define_str_error!(BridgeInvalid);

fn bridge_invalid(msg: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(BridgeInvalid(msg.into()))
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct NetdiskSettings {
    pub enabled: bool,
    pub auto_start: bool,
    pub auto_import: bool,
    pub cleanup_after_import: bool,
    pub staging_dir: String,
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

pub const NETDISK_BRIDGE_PAYLOAD_MAX_BYTES: usize = 256 * 1024;

pub fn netdisk_is_disconnected(conn: &Connection) -> Result<bool> {
    Ok(get_app_setting(conn, KEY_NETDISK_DISCONNECTED)?
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true")))
}

pub fn set_netdisk_disconnected(conn: &Connection, disconnected: bool) -> Result<()> {
    ensure_app_settings_table(conn)?;
    set_app_setting(
        conn,
        KEY_NETDISK_DISCONNECTED,
        if disconnected { "1" } else { "0" },
    )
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
    let mut values: HashMap<String, String> = stmt
        .query_map(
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
        )?
        .collect::<rusqlite::Result<_>>()?;

    let parse_bool = |key: &str, default: bool| {
        values
            .get(key)
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(default)
    };
    Ok(NetdiskSettings {
        enabled: parse_bool(KEY_NETDISK_ENABLED, false),
        auto_start: parse_bool(KEY_NETDISK_AUTO_START, true),
        auto_import: parse_bool(KEY_NETDISK_AUTO_IMPORT, false),
        cleanup_after_import: parse_bool(KEY_NETDISK_CLEANUP_AFTER_IMPORT, false),
        staging_dir: values.remove(KEY_NETDISK_STAGING_DIR).unwrap_or_default(),
        import_dir: values.remove(KEY_NETDISK_IMPORT_DIR).unwrap_or_default(),
        check_interval_secs: values
            .get(KEY_NETDISK_CHECK_INTERVAL_SECS)
            .and_then(|v| v.parse().ok())
            .unwrap_or(10)
            .clamp(5, 300),
        reserve_space_gib: values
            .get(KEY_NETDISK_RESERVE_SPACE_GIB)
            .and_then(|v| v.parse().ok())
            .unwrap_or(10)
            .max(1),
        bridge_configured: values
            .get(KEY_NETDISK_BRIDGE_TOKEN_HASH)
            .is_some_and(|v| !v.trim().is_empty()),
    })
}

pub fn resolve_netdisk_staging_directory(roots: &MediaRoots) -> Option<PathBuf> {
    roots
        .real_paths
        .iter()
        .chain(roots.roots.iter())
        .map(|s| s.trim())
        .find(|s| !s.is_empty())
        .map(|base| PathBuf::from(base).join(".staging"))
}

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
    ensure_app_settings_table(conn)?;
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
    let check_interval = settings.check_interval_secs.clamp(5, 300).to_string();
    let reserve_space = settings.reserve_space_gib.max(1).to_string();
    let bool_str = |b: bool| if b { "1" } else { "0" };
    for (k, v) in [
        (KEY_NETDISK_ENABLED, bool_str(settings.enabled)),
        (KEY_NETDISK_AUTO_START, bool_str(settings.auto_start)),
        (KEY_NETDISK_AUTO_IMPORT, bool_str(settings.auto_import)),
        (
            KEY_NETDISK_CLEANUP_AFTER_IMPORT,
            bool_str(settings.cleanup_after_import),
        ),
        (KEY_NETDISK_STAGING_DIR, settings.staging_dir.trim()),
        (KEY_NETDISK_IMPORT_DIR, settings.import_dir.trim()),
        (KEY_NETDISK_CHECK_INTERVAL_SECS, check_interval.as_str()),
        (KEY_NETDISK_RESERVE_SPACE_GIB, reserve_space.as_str()),
    ] {
        set_app_setting(conn, k, v)?;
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
    let bytes = normalized.as_bytes();
    normalized.is_empty()
        || normalized == "/"
        || (bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
}

fn is_system_directory_normalized(normalized: &str) -> bool {
    const WIN_SYS: &[&str] = &[
        "windows",
        "program files",
        "program files (x86)",
        "programdata",
        "system volume information",
        "$recycle.bin",
        "recovery",
        "boot",
    ];
    const UNIX_SYS: &[&str] = &[
        "bin", "boot", "dev", "etc", "lib", "lib32", "lib64", "libx32", "proc", "root", "run",
        "sbin", "sys",
    ];
    let bytes = normalized.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let rest = normalized[2..].trim_start_matches('/');
        let first = rest.split('/').next().unwrap_or("").to_ascii_lowercase();
        return !rest.is_empty() && WIN_SYS.contains(&first.as_str());
    }
    if let Some(rest) = normalized.strip_prefix('/') {
        let mut parts = rest.split('/').filter(|p| !p.is_empty());
        let Some(first) = parts.next() else {
            return false;
        };
        return if first == "var" {
            !matches!(parts.next(), Some("tmp" | "folders"))
        } else {
            UNIX_SYS.contains(&first)
        };
    }
    false
}

fn is_root_or_system_directory(raw: &str, path: &Path) -> bool {
    let normalized = normalize_path_for_system_check(raw);
    if is_root_directory_normalized(&normalized) || is_system_directory_normalized(&normalized) {
        return true;
    }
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
    (!walked_up && is_root_directory_normalized(&canon_norm))
        || is_system_directory_normalized(&canon_norm)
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
pub fn rotate_bridge_token(conn: &Connection) -> Result<String> {
    use std::fmt::Write;
    ensure_netdisk_bridge_schema(conn)?;
    ensure_app_settings_table(conn)?;

    let mut token = String::with_capacity(64);
    for _ in 0..32 {
        write!(
            &mut token,
            "{:02x}",
            (uuid::Uuid::new_v4().as_u128() & 0xFF) as u8
        )?;
    }
    let token_hash = sha256_hex(token.as_bytes());
    let tx = crate::db::begin_immediate_tx(conn)?;
    set_app_setting(&tx, KEY_NETDISK_BRIDGE_TOKEN_HASH, &token_hash)?;
    set_app_setting(&tx, KEY_NETDISK_BRIDGE_TOKEN, &token)?;
    tx.execute("UPDATE netdisk_bridge_sessions SET handshaked = 0", [])?;
    tx.commit()?;
    Ok(token)
}

pub fn saved_bridge_token(conn: &Connection) -> Result<Option<String>> {
    match get_app_setting(conn, KEY_NETDISK_BRIDGE_TOKEN)? {
        Some(token) if verify_bridge_token(conn, &token)? => Ok(Some(token)),
        _ => Ok(None),
    }
}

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

pub fn verify_bridge_token(conn: &Connection, provided_token: &str) -> Result<bool> {
    let token_trimmed = provided_token.trim();
    if token_trimmed.is_empty() {
        return Ok(false);
    }
    let Some(stored_hash) = get_app_setting(conn, KEY_NETDISK_BRIDGE_TOKEN_HASH)? else {
        return Ok(false);
    };
    let provided_hash = sha256_hex(token_trimmed.as_bytes());
    // Constant-time comparison.
    Ok(stored_hash.len() == provided_hash.len()
        && stored_hash
            .bytes()
            .zip(provided_hash.bytes())
            .fold(0, |acc, (a, b)| acc | (a ^ b))
            == 0)
}

const SCRIPT_TEMPLATE: &str = include_str!("netdisk_bridge_template.js");
const LOADER_TEMPLATE: &str = include_str!("netdisk_bridge_loader_template.js");
static BRIDGE_SCRIPT_REVISION: std::sync::OnceLock<String> = std::sync::OnceLock::new();

pub fn sha256_hex(data: &[u8]) -> String {
    format!("{:x}", Sha256::digest(data))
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
    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner.finalize());
    format!("{:x}", outer.finalize())
}

pub fn bridge_script_revision() -> &'static str {
    BRIDGE_SCRIPT_REVISION
        .get_or_init(|| {
            sha256_hex(
                format!("{NETDISK_PROTOCOL_VERSION}\n{NETDISK_SCRIPT_VERSION}\n{SCRIPT_TEMPLATE}")
                    .as_bytes(),
            )
        })
        .as_str()
}

fn js_string_body(value: &str) -> String {
    let encoded = serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_string());
    encoded
        .strip_prefix('"')
        .and_then(|inner| inner.strip_suffix('"'))
        .unwrap_or("")
        .to_string()
}

/// Strictly validate and normalize a loopback `http://` base URL (`127.0.0.1`, `localhost`, or `[::1]`).
pub fn normalize_loopback_base_url(raw: &str) -> Result<String> {
    if raw.chars().any(char::is_control) {
        return Err(bridge_invalid(
            "base_url must not contain control characters",
        ));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
        return Err(bridge_invalid("base_url must be a loopback http:// URL"));
    }
    if trimmed.contains(['@', '?', '#', '\\']) {
        return Err(bridge_invalid(
            "base_url must not contain userinfo, query, fragment, or backslashes",
        ));
    }
    let rest = if trimmed
        .as_bytes()
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"http://"))
    {
        &trimmed[7..]
    } else {
        return Err(bridge_invalid("base_url must use http:// on loopback"));
    };
    let authority = rest.strip_suffix('/').unwrap_or(rest);
    if authority.is_empty() || authority.contains('/') {
        return Err(bridge_invalid("base_url must not include a path"));
    }
    let (host, port_str) = if let Some(after_bracket) = authority.strip_prefix("[::1]") {
        match after_bracket {
            "" => ("[::1]", None),
            _ if after_bracket.starts_with(':') => ("[::1]", Some(&after_bracket[1..])),
            _ => {
                return Err(bridge_invalid(
                    "base_url host must be 127.0.0.1, localhost, or [::1]",
                ))
            }
        }
    } else {
        let (raw_host, port_opt) = match authority.split_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (authority, None),
        };
        let canonical = if raw_host == "127.0.0.1" {
            "127.0.0.1"
        } else if raw_host.eq_ignore_ascii_case("localhost") {
            "localhost"
        } else {
            return Err(bridge_invalid(
                "base_url host must be 127.0.0.1, localhost, or [::1]",
            ));
        };
        (canonical, port_opt)
    };

    let normalized = if let Some(port_raw) = port_str {
        if port_raw.is_empty()
            || port_raw.starts_with('0')
            || !port_raw.bytes().all(|b| b.is_ascii_digit())
        {
            return Err(bridge_invalid(
                "base_url port must be a valid TCP port (1-65535)",
            ));
        }
        let port: u16 = port_raw
            .parse()
            .map_err(|_| bridge_invalid("base_url port must be a valid TCP port (1-65535)"))?;
        if port == 0 {
            return Err(bridge_invalid("base_url port must be between 1 and 65535"));
        }
        format!("http://{host}:{port}")
    } else {
        format!("http://{host}")
    };

    let parsed =
        url::Url::parse(&normalized).map_err(|_| bridge_invalid("invalid loopback base_url"))?;
    if parsed.scheme() != "http"
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || !matches!(parsed.path(), "" | "/")
    {
        return Err(bridge_invalid("invalid loopback base_url"));
    }
    Ok(normalized)
}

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

pub fn signed_bridge_script_bundle(
    token: &str,
    base_url: &str,
) -> Result<SignedBridgeScriptBundle> {
    if token.trim().is_empty() {
        return Err(bridge_invalid("bridge pairing token is required"));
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
    pub request_timeout_ms: u32,
    pub linkgrabber_auto_start_enabled: Option<bool>,
}

impl BridgeCapabilities {
    pub fn is_trusted(&self) -> bool {
        self.protocol_version == NETDISK_PROTOCOL_VERSION
            && self.supports_commands
            && self.supports_pagination
            && self.supports_download_path
            && self.supports_snapshot
    }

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
    pub link_id: String,
    pub name: String,
    pub status: String,
    pub finished: bool,
    pub running: bool,
    pub skipped: bool,
    pub extraction_status: String,
    pub download_path: String,
    pub bytes_loaded: u64,
    pub bytes_total: u64,
    pub bytes_total_verified: u64,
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

    fn is_completed(&self) -> bool {
        if !self.finished || self.skipped || self.running {
            return false;
        }
        let status = self.status.to_ascii_uppercase();
        if status.contains("MIRROR") {
            return false;
        }
        status.is_empty()
            || matches!(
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

    fn extraction_blocks_import(&self) -> bool {
        let state = self.extraction_status.to_ascii_uppercase();
        !state.is_empty()
            && !matches!(
                state.as_str(),
                "NONE" | "NOT_EXTRACTED" | "FALSE" | "0" | "SUCCESSFUL"
            )
    }

    fn is_empty_folder_placeholder_candidate(&self) -> bool {
        if self.finished
            || self.running
            || self.unsafe_id
            || self.link_id.trim().is_empty()
            || self.bytes_loaded != 0
            || self.bytes_total != 0
            || self.bytes_total_verified != 0
        {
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

    pub fn is_empty_folder_placeholder(&self) -> bool {
        self.is_empty_folder_placeholder_candidate()
            && self.status.to_ascii_uppercase().contains("OFFLINE")
    }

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

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct BridgeSnapshotPage {
    pub job_id: String,
    pub manifest_version: i64,
    pub snapshot_id: String,
    pub page_index: u32,
    pub total_count: u32,
    pub complete: bool,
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
    #[serde(default)]
    pub replayed: bool,
    #[serde(default)]
    pub script_revision: String,
    pub commands: Vec<BridgeCommand>,
    #[serde(default)]
    pub tasks: Vec<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BridgeTask {
    pub task_id: String,
    pub bridge_id: String,
    pub session_id: String,
    pub work_id: String,
    pub post_id: i64,
    pub manifest_version: i64,
    pub expected: Vec<String>,
    pub links: Vec<String>,
    pub password: Option<String>,
    pub state: String,
}

impl BridgeTask {
    pub fn package_name(&self) -> String {
        format!("gallery-{}", self.task_id)
    }
}

pub const BRIDGE_TASK_REGISTERED: &str = "issued";
pub const BRIDGE_TASK_SUBMITTED: &str = "submitted";
pub const BRIDGE_TASK_SETTLED: &str = "confirmed";
pub const BRIDGE_TASK_REMOVED: &str = "removed";

#[derive(Debug, Clone, Default)]
struct SnapshotState {
    complete: bool,
    records: Vec<BridgeLinkStatus>,
    changed: Vec<BridgeLinkStatus>,
}

static NETDISK_SCHEMA_INITIALIZED_DBS: std::sync::OnceLock<std::sync::Mutex<HashSet<String>>> =
    std::sync::OnceLock::new();

pub fn ensure_netdisk_bridge_schema(conn: &Connection) -> Result<()> {
    let db_key = conn
        .path()
        .filter(|path| !path.is_empty())
        .map(|path| path.replace('\\', "/"));
    if let Some(ref key) = db_key {
        if NETDISK_SCHEMA_INITIALIZED_DBS
            .get_or_init(|| std::sync::Mutex::new(HashSet::new()))
            .lock()
            .ok()
            .is_some_and(|guard| guard.contains(key))
        {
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
        -- Ascending index lets `ORDER BY created_at DESC, rowid DESC` scan backwards without a temp B-tree.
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
    ensure_columns(
        conn,
        "netdisk_bridge_tasks",
        &[
            ("links", "TEXT NOT NULL DEFAULT '[]'"),
            ("password", "TEXT NOT NULL DEFAULT ''"),
        ],
    )?;
    crate::netdisk_import::ensure_schema(conn)?;
    let _ = crate::netdisk_import::clear_stale_imported_errors(conn)?;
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
    if let Some(key) = db_key {
        if let Ok(mut guard) = NETDISK_SCHEMA_INITIALIZED_DBS
            .get_or_init(|| std::sync::Mutex::new(HashSet::new()))
            .lock()
        {
            guard.insert(key);
        }
    }
    Ok(())
}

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

fn now_secs() -> f64 {
    chrono::Utc::now().timestamp_millis() as f64 / 1000.0
}

fn normalize_share_links(links: &[String], empty_msg: &str) -> Result<Vec<String>> {
    let mut seen = HashSet::new();
    let mut frozen = Vec::new();
    for raw in links {
        let link = raw.trim();
        if link.is_empty() {
            continue;
        }
        if !link.starts_with("http://") && !link.starts_with("https://") {
            return Err(anyhow!("分享链接仅支持 http:// 或 https:// 协议: {link}"));
        }
        if seen.insert(link.to_string()) {
            frozen.push(link.to_string());
        }
    }
    if frozen.is_empty() {
        return Err(anyhow!("{empty_msg}"));
    }
    Ok(frozen)
}

#[allow(clippy::too_many_arguments)]
fn insert_bridge_task_row(
    tx: &Connection,
    task_id: String,
    bridge_id: &str,
    session_id: &str,
    work_id: String,
    post_id: i64,
    manifest_version: i64,
    links: Vec<String>,
    password: Option<String>,
) -> Result<BridgeTask> {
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
            serde_json::to_string(&links)?,
            password.as_deref().unwrap_or(""),
            now
        ],
    )?;
    Ok(BridgeTask {
        task_id,
        bridge_id: bridge_id.to_string(),
        session_id: session_id.to_string(),
        work_id,
        post_id,
        manifest_version,
        expected: Vec::new(),
        links,
        password,
        state: BRIDGE_TASK_REGISTERED.to_string(),
    })
}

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
    let source_links = if links.is_empty() {
        post_links.as_slice()
    } else {
        links
    };
    let frozen = normalize_share_links(source_links, "作品没有可用的网盘链接")?;
    if !links.is_empty()
        && frozen
            .iter()
            .any(|link| !post_links.iter().any(|known| known.trim() == link))
    {
        return Err(anyhow!("分享链接必须属于所选作品；不同作品请分别创建任务"));
    }

    let mut updated_links = post_links;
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

    let effective_password = match password.map(str::trim).filter(|p| !p.is_empty()) {
        Some(p) => Some(p.to_string()),
        None => query_opt(
            &tx,
            "SELECT content FROM kemono_posts WHERE id=?1",
            [post_id],
            |r| r.get::<_, Option<String>>(0),
        )?
        .flatten()
        .and_then(|c| {
            crate::pawchive::extract_archive_passwords(&c)
                .into_iter()
                .next()
        }),
    };

    let task_id = format!("job_{}", uuid::Uuid::new_v4().simple());
    let task = insert_bridge_task_row(
        &tx,
        task_id.clone(),
        bridge_id,
        session_id,
        work_id,
        post_id,
        manifest_version,
        frozen,
        effective_password,
    )?;
    crate::netdisk_import::freeze_task_naming(&tx, &task_id, post_id)?;
    tx.commit()?;
    Ok(task)
}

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
    let frozen = normalize_share_links(links, "缺少可用的网盘分享链接")?;
    let effective_password = password
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(ToString::to_string);
    let task_id = format!("job_{}", uuid::Uuid::new_v4().simple());
    let work_id = format!("adhoc:{artist_id}:{task_id}");
    let tx = crate::db::begin_immediate_tx(conn)?;
    let task = insert_bridge_task_row(
        &tx,
        task_id.clone(),
        bridge_id,
        session_id,
        work_id,
        0,
        1,
        frozen,
        effective_password,
    )?;
    crate::netdisk_import::freeze_adhoc_task_naming(&tx, &task_id, artist_id, title, date)?;
    tx.commit()?;
    Ok(task)
}

const BRIDGE_TASK_SELECT_COLS: &str = "task_id, bridge_id, session_id, work_id, post_id, \
     manifest_version, expected, links, password, state";

fn map_bridge_task_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<BridgeTask> {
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
}

pub fn load_bridge_task(conn: &Connection, task_id: &str) -> Result<Option<BridgeTask>> {
    conn.query_row(
        &format!("SELECT {BRIDGE_TASK_SELECT_COLS} FROM netdisk_bridge_tasks WHERE task_id = ?1"),
        params![task_id],
        map_bridge_task_row,
    )
    .optional()
    .map_err(Into::into)
}

pub fn submit_bridge_task(
    conn: &Connection,
    task: &BridgeTask,
    staging_dir: &str,
) -> Result<String> {
    validate_download_directory(staging_dir, "暂存目录")?;
    match task.state.as_str() {
        s if s == BRIDGE_TASK_REMOVED => return Err(anyhow!("任务已移除，无法投递")),
        s if s == BRIDGE_TASK_SETTLED => return Err(anyhow!("任务已结算，不能重复投递")),
        s if s == BRIDGE_TASK_SUBMITTED => return Err(anyhow!("任务已投递，等待下载器执行")),
        _ => {}
    }
    if task.links.is_empty() {
        return Err(anyhow!("任务没有可投递的分享链接"));
    }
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
    if let Some(pwd) = task
        .password
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
    {
        params["packagePassword"] = serde_json::json!(pwd);
    }
    let tx = crate::db::begin_immediate_tx(conn).context("begin netdisk task submission")?;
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

fn mark_task_removed(tx: &Connection, task_id: &str) -> Result<()> {
    tx.execute(
        "UPDATE netdisk_bridge_tasks SET state = ?1, updated_at = strftime('%s','now')
         WHERE task_id = ?2",
        params![BRIDGE_TASK_REMOVED, task_id],
    )?;
    tx.execute(
        "UPDATE netdisk_bridge_commands
         SET status = ?1, last_error = 'superseded by remove',
             completed_at = COALESCE(completed_at, strftime('%s','now'))
         WHERE job_id = ?2 AND action != 'remove' AND status IN (?3, ?4, ?5)",
        params![
            BRIDGE_COMMAND_CONFIRMED,
            task_id,
            BRIDGE_COMMAND_QUEUED,
            BRIDGE_COMMAND_ISSUED,
            BRIDGE_COMMAND_UNCERTAIN
        ],
    )?;
    Ok(())
}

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

    let (state, queue_remove) = match task.state.as_str() {
        BRIDGE_TASK_REMOVED => (BRIDGE_TASK_REMOVED, false),
        BRIDGE_TASK_REGISTERED => {
            mark_task_removed(&tx, &task.task_id)?;
            (BRIDGE_TASK_REMOVED, false)
        }
        BRIDGE_TASK_SETTLED => (BRIDGE_TASK_SETTLED, true),
        _ => {
            mark_task_removed(&tx, &task.task_id)?;
            (BRIDGE_TASK_REMOVED, true)
        }
    };
    let command_id = if queue_remove {
        Some(queue_bridge_command(
            &tx,
            &task.bridge_id,
            &task.task_id,
            "remove",
            &serde_json::json!({ "link_ids": link_ids }),
        )?)
    } else {
        None
    };
    tx.commit().context("commit netdisk task removal")?;
    Ok(Some(RemoveBridgeTaskOutcome {
        state: state.to_string(),
        command_id,
    }))
}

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
            THEN 1 ELSE 0 END), 0), COUNT(*)
         FROM kemono_files f WHERE f.post_id = ?1";
    if let Ok(mut stmt) = conn.prepare_cached(FULL_QUERY) {
        if let Ok(pair) = stmt.query_row(params![post_id], |row| Ok((row.get(0)?, row.get(1)?))) {
            return Ok(pair);
        }
    }
    if !column_present(conn, "kemono_files", "evidence_item_id") {
        return Ok((0, 0));
    }
    conn.query_row(
        "SELECT COALESCE(SUM(CASE WHEN evidence_item_id IS NOT NULL THEN 1 ELSE 0 END), 0), COUNT(*)
         FROM kemono_files WHERE post_id = ?1",
        params![post_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .map_err(Into::into)
}

fn start_directives(conn: &Connection, bridge_id: &str) -> Result<Vec<serde_json::Value>> {
    if !load_netdisk_settings(conn)?.enabled {
        return Ok(Vec::new());
    }
    let ids = query_vec(
        conn,
        "SELECT t.task_id FROM netdisk_bridge_tasks t
         WHERE t.bridge_id = ?1 AND t.state = 'submitted'
           AND COALESCE((SELECT action FROM netdisk_bridge_commands c
                         WHERE c.job_id = t.task_id ORDER BY c.id DESC LIMIT 1), '')
               IN ('add_links', 'resume')
         ORDER BY t.created_at LIMIT 100",
        params![bridge_id],
        |r| r.get::<_, String>(0),
    )?;
    Ok(ids
        .into_iter()
        .map(|id| serde_json::json!({"task_id": id, "start": true}))
        .collect())
}

pub fn bridge_task_view(conn: &Connection, task: &BridgeTask) -> Result<serde_json::Value> {
    Ok(bridge_task_views(conn, std::slice::from_ref(task))?
        .pop()
        .expect("one view per task"))
}

struct SnapshotViewState {
    running: bool,
    attention: Option<String>,
}

fn format_sample_part(prefix: String, sample: &str) -> String {
    if sample.is_empty() {
        prefix
    } else {
        format!("{prefix}（{sample}）")
    }
}

fn summarize_snapshot_attention(records: &[BridgeLinkStatus], is_running: bool) -> Option<String> {
    let total = records.len();
    if total == 0 {
        return None;
    }
    let has_real_link = records.iter().any(|r| !r.is_empty_folder_placeholder());
    let (mut failed_count, mut failed_reason, mut failed_sample) =
        (0usize, String::new(), String::new());
    let (mut skipped_count, mut skipped_sample) = (0usize, String::new());
    let mut unsafe_count = 0usize;
    let (mut extract_count, mut extract_status) = (0usize, String::new());
    let (mut unverified_count, mut unverified_status, mut unverified_sample) =
        (0usize, String::new(), String::new());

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
                    .or_else(|| (!record.status.trim().is_empty()).then_some(record.status.trim()))
                    .unwrap_or("FAILED");
                failed_reason = truncate_chars(reason, 24);
                failed_sample = truncate_chars(&record.name, 28);
            }
        } else if record.skipped {
            skipped_count += 1;
            if skipped_sample.is_empty() {
                skipped_sample = truncate_chars(&record.name, 28);
            }
        } else if record.unsafe_id {
            unsafe_count += 1;
        } else if record.extraction_blocks_import() {
            extract_count += 1;
            if extract_status.is_empty() {
                extract_status = truncate_chars(&record.extraction_status, 24);
            }
        } else if record.finished && !record.running && !record.is_completed() {
            unverified_count += 1;
            if unverified_status.is_empty() {
                let s = record.status.trim();
                unverified_status = truncate_chars(if s.is_empty() { "UNVERIFIED" } else { s }, 24);
                unverified_sample = truncate_chars(&record.name, 28);
            }
        }
    }

    let mut parts = Vec::new();
    if failed_count > 0 {
        parts.push(format_sample_part(
            format!("{failed_count}/{total} 项失败：{failed_reason}"),
            &failed_sample,
        ));
    }
    if skipped_count > 0 {
        parts.push(format_sample_part(
            format!("{skipped_count}/{total} 项已跳过"),
            &skipped_sample,
        ));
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
        parts.push(format_sample_part(
            format!("{unverified_count}/{total} 项状态未核验：{unverified_status}"),
            &unverified_sample,
        ));
    }
    (!parts.is_empty()).then(|| parts.join("；"))
}

pub fn bridge_task_views(
    conn: &Connection,
    tasks: &[BridgeTask],
) -> Result<Vec<serde_json::Value>> {
    const CHUNK_SIZE: usize = 250;
    if tasks.is_empty() {
        return Ok(Vec::new());
    }

    let mut last_commands: HashMap<String, (String, String, String)> =
        HashMap::with_capacity(tasks.len());
    let mut ingested_counts: HashMap<(String, i64), i64> = HashMap::with_capacity(tasks.len());
    let mut import_errors: HashMap<String, String> = HashMap::new();
    let mut snapshot_states: HashMap<(String, String), SnapshotViewState> = HashMap::new();

    for chunk in tasks.chunks(CHUNK_SIZE) {
        let task_ids: Vec<&str> = chunk
            .iter()
            .map(|t| t.task_id.as_str())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let ph = sql_placeholders(task_ids.len(), 1);

        for (job_id, action, status, last_error) in query_vec(
            conn,
            &format!(
                "SELECT c.job_id, c.action, c.status, c.last_error
                 FROM netdisk_bridge_commands c
                 INNER JOIN (
                     SELECT job_id, MAX(id) AS max_id FROM netdisk_bridge_commands
                     WHERE job_id IN ({ph}) GROUP BY job_id
                 ) latest ON c.id = latest.max_id"
            ),
            rusqlite::params_from_iter(task_ids.iter()),
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )? {
            last_commands.insert(job_id, (action, status, last_error));
        }

        for (job_id, manifest_version, count) in query_vec(
            conn,
            &format!(
                "SELECT source_job_id, manifest_version, COUNT(*)
                 FROM download_publish_jobs
                 WHERE engine = 'netdisk' AND stage = 'ingested' AND source_job_id IN ({ph})
                 GROUP BY source_job_id, manifest_version"
            ),
            rusqlite::params_from_iter(task_ids.iter()),
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )? {
            ingested_counts.insert((job_id, manifest_version), count);
        }

        for (task_id, error) in query_vec(
            conn,
            &format!(
                "SELECT task_id, error FROM netdisk_import_status
                 WHERE task_id IN ({ph}) AND error != ''"
            ),
            rusqlite::params_from_iter(task_ids.iter()),
            |r| Ok((r.get(0)?, r.get(1)?)),
        )? {
            import_errors.insert(task_id, error);
        }

        let mut submitted_by_bridge: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
        for task in chunk.iter().filter(|t| t.state == BRIDGE_TASK_SUBMITTED) {
            submitted_by_bridge
                .entry(task.bridge_id.as_str())
                .or_default()
                .insert(task.task_id.as_str());
        }
        for (bridge_id, sub_ids_set) in submitted_by_bridge {
            let sub_ids: Vec<&str> = sub_ids_set.into_iter().collect();
            let sub_ph = sql_placeholders(sub_ids.len(), 2);
            for (task_id, raw, is_recent) in query_vec(
                conn,
                &format!(
                    "SELECT task_id, records,
                            CASE WHEN updated_at >= CAST(strftime('%s','now') AS REAL) - 60 THEN 1 ELSE 0 END AS is_recent
                     FROM (
                         SELECT task_id, records, updated_at,
                                ROW_NUMBER() OVER (PARTITION BY task_id ORDER BY updated_at DESC) AS rn
                         FROM netdisk_bridge_snapshots
                         WHERE bridge_id = ?1 AND task_id IN ({sub_ph})
                     ) WHERE rn = 1"
                ),
                rusqlite::params_from_iter(
                    std::iter::once(bridge_id).chain(sub_ids.iter().copied()),
                ),
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?)),
            )? {
                let records: Vec<BridgeLinkStatus> = serde_json::from_str(&raw).unwrap_or_default();
                let running = is_recent != 0 && records.iter().any(|r| r.running);
                let attention = summarize_snapshot_attention(&records, running);
                snapshot_states.insert(
                    (bridge_id.to_string(), task_id),
                    SnapshotViewState { running, attention },
                );
            }
        }
    }

    Ok(tasks
        .iter()
        .map(|task| {
            let last_command = last_commands.get(&task.task_id);
            let linked = ingested_counts
                .get(&(task.task_id.clone(), task.manifest_version))
                .copied()
                .unwrap_or(0);
            let total = task.expected.len() as i64;
            let fully_imported = task.state == BRIDGE_TASK_SETTLED && total > 0 && linked >= total;
            let snapshot_state =
                snapshot_states.get(&(task.bridge_id.clone(), task.task_id.clone()));
            let uncertain =
                last_command.is_some_and(|(_, status, _)| status == BRIDGE_COMMAND_UNCERTAIN);
            let label = match task.state.as_str() {
                BRIDGE_TASK_REMOVED => "已移除",
                BRIDGE_TASK_SETTLED if total == 0 || linked < total => "待入库",
                BRIDGE_TASK_SETTLED => "已入库",
                _ if uncertain => "需处理",
                BRIDGE_TASK_REGISTERED => "待开始",
                BRIDGE_TASK_SUBMITTED if snapshot_state.is_some_and(|s| s.running) => "下载中",
                BRIDGE_TASK_SUBMITTED if snapshot_state.is_some_and(|s| s.attention.is_some()) => {
                    "需处理"
                }
                _ => "待核对",
            };
            let attention = if fully_imported || task.state == BRIDGE_TASK_REMOVED {
                None
            } else {
                import_errors
                    .get(&task.task_id)
                    .cloned()
                    .or_else(|| {
                        last_command
                            .filter(|(_, s, e)| {
                                s == BRIDGE_COMMAND_UNCERTAIN && !e.trim().is_empty()
                            })
                            .map(|(_, _, e)| e.clone())
                    })
                    .or_else(|| snapshot_state.and_then(|s| s.attention.clone()))
            };
            serde_json::json!({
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
            })
        })
        .collect())
}

pub fn list_bridge_tasks(conn: &Connection, limit: i64) -> Result<Vec<BridgeTask>> {
    const QUERY: &str = "SELECT task_id, bridge_id, session_id, work_id, post_id, manifest_version,
                expected, links, password, state
         FROM netdisk_bridge_tasks
         WHERE state != ?1
         ORDER BY created_at DESC, rowid DESC
         LIMIT ?2";
    let clamped = limit.clamp(1, 500);
    let mut stmt = match conn.prepare_cached(QUERY) {
        Ok(stmt) => stmt,
        Err(_) => {
            ensure_netdisk_bridge_schema(conn)?;
            conn.prepare_cached(QUERY)?
        }
    };
    let tasks = stmt
        .query_map(params![BRIDGE_TASK_REMOVED, clamped], map_bridge_task_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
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

/// History-vetted placeholder classification: any link ever seen as a real file can never become a placeholder.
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
        "SELECT records FROM netdisk_bridge_snapshots WHERE bridge_id = ?1 AND task_id = ?2",
    )?;
    let mut state = TaskPlaceholderState::default();
    for row in stmt.query_map(params![bridge_id, task_id], |r| r.get::<_, String>(0))? {
        if let Ok(records) = serde_json::from_str::<Vec<BridgeLinkStatus>>(&row?) {
            state.observe_records(records.iter());
        }
    }
    Ok(state)
}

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
        return Ok(effective_expected_ids(&task.expected, placeholders) == effective_incoming);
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
        Self {
            pages_seen,
            by_link,
            complete_persisted: existing.as_ref().is_some_and(|row| row.2 == 1),
            settled: existing.as_ref().map_or(0, |row| row.3),
        }
    }

    fn apply_page(
        &mut self,
        page: &BridgeSnapshotPage,
        placeholders: &mut TaskPlaceholderState,
    ) -> SnapshotState {
        const BRIDGE_SNAPSHOT_PAGE_SIZE: u64 = 100;
        placeholders.observe_records(self.by_link.values());
        self.pages_seen.insert(page.page_index);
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
        let contiguous = self
            .pages_seen
            .iter()
            .copied()
            .max()
            .is_some_and(|hi| (0..=hi).all(|i| self.pages_seen.contains(&i)));
        let all_pages_present = page.total_count > 0
            && records.len() >= page.total_count as usize
            && (0..highest_needed.max(1) as u32).all(|i| self.pages_seen.contains(&i));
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
        || previous.error != current.error
        || previous.extraction_status != current.extraction_status
}

fn manifest_file_expectations(
    conn: &Connection,
    post_id: i64,
) -> Result<Vec<(String, Option<u64>, String)>> {
    let mut stmt = conn.prepare(
        "SELECT target_path, expected_length, COALESCE(expected_blake3, '')
         FROM kemono_files
         WHERE post_id = ?1 AND present_in_manifest = 1 AND target_path != ''",
    )?;
    let rows = stmt
        .query_map(params![post_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<i64>>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows
        .into_iter()
        .map(|(target_path, length, digest)| {
            let name = Path::new(&target_path)
                .file_name()
                .map(|v| v.to_string_lossy().to_string())
                .unwrap_or_default();
            (name, length.map(|v| v.max(0) as u64), digest)
        })
        .collect())
}

#[derive(Debug, Clone)]
struct SettlementVerdict {
    settle: bool,
    reason: String,
    outputs: Vec<String>,
    settled_expected: Vec<String>,
}

fn is_regular_non_symlink_under_dir(candidate: &Path, dir: &Path) -> bool {
    if candidate
        .components()
        .any(|c| c == std::path::Component::ParentDir)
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
    if !table_exists(conn, "netdisk_bridge_commands")? {
        return Ok(None);
    }
    let submitted: Option<String> = query_opt(
        conn,
        "SELECT params FROM netdisk_bridge_commands
             WHERE job_id=?1 AND action='add_links' ORDER BY id DESC LIMIT 1",
        [task_id],
        |r| r.get(0),
    )?;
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
        .map(Option::flatten)
}

fn configured_netdisk_staging_dir(conn: &Connection) -> Result<Option<PathBuf>> {
    let settings = load_netdisk_settings(conn)?;
    let trimmed = settings.staging_dir.trim();
    Ok(
        (!trimmed.is_empty() && validate_download_directory(trimmed, "暂存目录").is_ok())
            .then(|| PathBuf::from(trimmed)),
    )
}

pub(crate) fn path_in_task_staging_dir(
    conn: &Connection,
    task_id: &str,
    bridge_id: Option<&str>,
    candidate: &Path,
) -> Result<bool> {
    let trimmed_task = task_id.trim();
    if trimmed_task.is_empty() || !table_exists(conn, "netdisk_bridge_tasks")? {
        return Ok(false);
    }
    let Some(task_bridge): Option<String> = query_opt(
        conn,
        "SELECT bridge_id FROM netdisk_bridge_tasks WHERE task_id = ?1",
        params![trimmed_task],
        |row| row.get(0),
    )?
    else {
        return Ok(false);
    };
    if bridge_id.is_some_and(|expected| task_bridge != expected) {
        return Ok(false);
    }
    if let Some(dir) =
        task_submitted_staging_dir(conn, trimmed_task)?.or(configured_netdisk_staging_dir(conn)?)
    {
        return Ok(is_regular_non_symlink_under_dir(candidate, &dir));
    }
    Ok(false)
}

fn expected_and_reported_ids(
    task: &BridgeTask,
    state: &SnapshotState,
    placeholders: &TaskPlaceholderState,
) -> (Vec<String>, Vec<String>) {
    let expected_real: Vec<String> = task
        .expected
        .iter()
        .filter(|id| !placeholders.is_placeholder_id(id))
        .cloned()
        .collect();
    let mut reported: Vec<String> = state
        .records
        .iter()
        .filter(|r| !placeholders.is_vetted_placeholder(r))
        .map(|r| r.link_id.trim().to_string())
        .filter(|id| !id.is_empty())
        .collect();
    reported.sort();
    reported.dedup();
    (expected_real, reported)
}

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
    let (expected_real, reported) = expected_and_reported_ids(task, state, &placeholders);
    if expected_real.is_empty() {
        return Ok(refuse("回执未证明任何输出"));
    }
    if reported != expected_real {
        return Ok(refuse("快照的输出身份集合与冻结集合不一致"));
    }

    let expectations = if task.post_id > 0 {
        let Some(current_version): Option<i64> = query_opt(
            conn,
            "SELECT manifest_version FROM kemono_posts WHERE id = ?1",
            params![task.post_id],
            |row| row.get(0),
        )?
        else {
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
    let by_link: BTreeMap<String, &BridgeLinkStatus> =
        state.records.iter().map(|r| (record_key(r), r)).collect();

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
        let Ok(metadata) = std::fs::symlink_metadata(&candidate) else {
            return Ok(refuse("输出文件无法读取"));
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
        // Only check manifest length/digest when the basename is unambiguous.
        let mut same_name = expectations
            .iter()
            .filter(|(name, _, _)| !name.is_empty() && name == &record.name);
        if let (Some((_, expected_length, digest)), None) = (same_name.next(), same_name.next()) {
            if expected_length.is_some_and(|len| len > 0 && metadata.len() != len) {
                return Ok(refuse("输出长度与清单不符"));
            }
            if !digest.is_empty() {
                let Ok(actual) = blake3_file(&candidate) else {
                    return Ok(refuse("输出摘要无法计算"));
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

pub(crate) fn blake3_file(path: &Path) -> Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    hasher.update_reader(&mut file)?;
    Ok(hasher.finalize().to_hex().to_string())
}

fn request_digest(payload: &BridgeExchangePayload) -> Result<String> {
    Ok(sha256_hex(&serde_json::to_vec(payload)?))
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
            serde_json::to_string(response)?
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
        .map(|v| serde_json::to_string(v).unwrap_or_default())
        .unwrap_or_default();
    conn.execute(
        "INSERT INTO netdisk_bridge_sessions
             (bridge_id, session_id, last_seq, last_ack, handshaked, capabilities, created_at, updated_at)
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
            i64::from(payload.capabilities.is_some()),
            capabilities
        ],
    )?;
    Ok(())
}

fn latest_active_session(
    conn: &Connection,
    bridge_id: &str,
) -> Result<Option<(String, BridgeCapabilities)>> {
    let row: Option<(String, String, i64)> = query_opt(
        conn,
        "SELECT session_id, capabilities, handshaked FROM netdisk_bridge_sessions
         WHERE bridge_id = ?1 AND updated_at >= CAST(strftime('%s','now') AS INTEGER) - ?2
         ORDER BY updated_at DESC, rowid DESC LIMIT 1",
        params![bridge_id, NETDISK_HEARTBEAT_TIMEOUT_SECS],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    Ok(row
        .filter(|(_, caps, hs)| *hs == 1 && !caps.trim().is_empty())
        .map(|(sid, caps, _)| (sid, serde_json::from_str(&caps).unwrap_or_default())))
}

fn bridge_capabilities_trusted(conn: &Connection, bridge_id: &str) -> Result<bool> {
    Ok(latest_active_session(conn, bridge_id)?.is_some_and(|(_, c)| c.is_trusted()))
}

pub fn bridge_move_is_isolated(conn: &Connection, bridge_id: &str) -> Result<bool> {
    ensure_netdisk_bridge_schema(conn)?;
    Ok(latest_active_session(conn, bridge_id)?.is_some_and(|(_, c)| c.move_is_isolated()))
}

pub fn latest_bridge_session(conn: &Connection, bridge_id: &str) -> Result<Option<String>> {
    ensure_netdisk_bridge_schema(conn)?;
    Ok(latest_active_session(conn, bridge_id)?
        .filter(|(_, c)| c.is_trusted())
        .map(|(id, _)| id))
}

pub fn default_bridge_identity() -> &'static str {
    "jd-local"
}

fn adopt_bridge_tasks(conn: &Connection, bridge_id: &str, session_id: &str) -> Result<usize> {
    let submitted_tasks: Vec<String> = query_vec(
        conn,
        "SELECT task_id FROM netdisk_bridge_tasks
             WHERE bridge_id = ?1 AND session_id != ?2 AND state = ?3",
        params![bridge_id, session_id, BRIDGE_TASK_SUBMITTED],
        |row| row.get(0),
    )?;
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
        // Supersede already-issued `add_links` (never `queued`) so a restarted JD session doesn't duplicate packages.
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

fn dispatch_bridge_commands(conn: &Connection, bridge_id: &str) -> Result<Vec<BridgeCommand>> {
    let rows = query_vec(
        conn,
        "SELECT id, command_id, job_id, action, params, status, attempts
             FROM netdisk_bridge_commands
             WHERE bridge_id = ?1 AND status IN (?2, ?3, ?4) AND attempts < ?5
             ORDER BY id ASC LIMIT 50",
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
    )?;

    let mut commands = Vec::new();
    for (id, command_id, job_id, action, params_str, status, attempts) in rows {
        let next_attempts = attempts + 1;
        if next_attempts > BRIDGE_COMMAND_ATTEMPT_CAP {
            conn.execute(
                "UPDATE netdisk_bridge_commands SET status = ?1 WHERE id = ?2",
                params![BRIDGE_COMMAND_UNCERTAIN, id],
            )?;
            continue;
        }
        let next_status =
            if status != BRIDGE_COMMAND_QUEUED && SIDE_EFFECT_ACTIONS.contains(&action.as_str()) {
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
        commands.push(BridgeCommand {
            command_id,
            job_id,
            action,
            params: serde_json::from_str(&params_str).unwrap_or(serde_json::Value::Null),
        });
    }
    Ok(commands)
}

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
    let Some((status, attempts, last_error, action)): Option<(String, i64, String, String)> =
        query_opt(
            conn,
            "SELECT status, attempts, COALESCE(last_error, ''), action FROM netdisk_bridge_commands
             WHERE bridge_id = ?1 AND command_id = ?2",
            params![bridge_id, trimmed],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )?
    else {
        return Ok(());
    };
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
    let _ = conn.execute(
        "DELETE FROM netdisk_bridge_event_state WHERE dedup_key = ?1",
        params![bridge_event_dedup_key(Some(task_id))],
    );
}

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
             FROM netdisk_bridge_event_state WHERE dedup_key = ?1",
            params![dedup_key, kind, message, detail],
            |row| row.get::<_, i64>(0),
        )
        .optional()
        .ok()
        .flatten()
        .is_some_and(|m| m == 1);
    if unchanged {
        return;
    }
    log_bridge_event(conn, level, kind, message, detail);
    let _ = conn.execute(
        "INSERT INTO netdisk_bridge_event_state
             (dedup_key, last_kind, last_message, last_detail, updated_at)
         VALUES (?1, ?2, ?3, ?4, strftime('%s','now'))
         ON CONFLICT(dedup_key) DO UPDATE SET
             last_kind = excluded.last_kind, last_message = excluded.last_message,
             last_detail = excluded.last_detail, updated_at = excluded.updated_at",
        params![dedup_key, kind, message, detail],
    );
}

fn settle_task_row(tx: &Connection, task_id: &str, settled_expected: &[String]) -> Result<()> {
    tx.execute(
        "UPDATE netdisk_bridge_tasks
         SET state = ?1, expected = ?2, updated_at = strftime('%s','now')
         WHERE task_id = ?3",
        params![
            BRIDGE_TASK_SETTLED,
            serde_json::to_string(settled_expected)?,
            task_id
        ],
    )?;
    clear_bridge_event_dedup(tx, task_id);
    Ok(())
}

/// Process an incoming bridge exchange payload: replay check, read-only Phase A fs verification,
/// then atomic Phase B IMMEDIATE write transaction.
pub fn process_bridge_exchange(
    conn: &Connection,
    payload: &BridgeExchangePayload,
    roots: &MediaRoots,
) -> Result<BridgeExchangeResponse> {
    ensure_netdisk_bridge_schema(conn)?;
    if payload.bridge_id.trim().is_empty() {
        return Err(bridge_invalid("bridge_id is required"));
    }
    if payload.session_id.trim().is_empty() {
        return Err(bridge_invalid("session_id is required"));
    }
    if payload.seq == 0 {
        return Err(bridge_invalid("seq starts at 1"));
    }
    if payload.version != NETDISK_PROTOCOL_VERSION {
        return Err(bridge_invalid(format!(
            "unsupported bridge payload version {} (this build speaks {})",
            payload.version, NETDISK_PROTOCOL_VERSION
        )));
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

    // Phase A: read-only snapshot projection + filesystem verification before taking the write lock.
    let mut preview_tasks: HashMap<String, BridgeTask> = HashMap::new();
    let mut preview_snapshots: HashMap<(String, String), SnapshotStateOverlay> = HashMap::new();
    let mut preview_placeholders: HashMap<String, TaskPlaceholderState> = HashMap::new();
    let mut phase_a_verdicts: HashMap<usize, SettlementVerdict> = HashMap::new();
    for (page_idx, page) in payload.pages.iter().enumerate() {
        let (job_id, snapshot_id) = (page.job_id.trim(), page.snapshot_id.trim());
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
        let Some(task) = task.filter(|t| {
            t.bridge_id == payload.bridge_id
                && t.state != BRIDGE_TASK_SETTLED
                && t.state != BRIDGE_TASK_REMOVED
        }) else {
            continue;
        };
        let placeholders =
            match preview_placeholders.entry(job_id.to_string()) {
                std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                std::collections::hash_map::Entry::Vacant(e) => e.insert(
                    load_task_placeholder_state(conn, &payload.bridge_id, job_id)?,
                ),
            };
        let overlay = match preview_snapshots.entry((job_id.to_string(), snapshot_id.to_string())) {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(e) => {
                e.insert(SnapshotStateOverlay::from_existing(load_snapshot_row(
                    conn,
                    &payload.bridge_id,
                    job_id,
                    snapshot_id,
                )?))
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
                } else if effective_expected_ids(&task.expected, placeholders) != effective_incoming
                {
                    continue;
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

    // Phase B: atomically persist outcomes, snapshots, settlements, dispatched commands, and cached reply.
    let (mut settled_receipts, mut errors, mut rejected) = (0usize, 0usize, 0usize);
    let mut settlements: Vec<(BridgeTask, Vec<String>, Vec<String>)> = Vec::new();
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;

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

    let mut reject_page = |dedup_key: &str, kind: &str, msg: &str, detail: &str| {
        rejected += 1;
        log_bridge_event_deduped(&tx, dedup_key, "warn", kind, msg, detail);
    };

    for (page_idx, page) in payload.pages.iter().enumerate() {
        let job_id = page.job_id.trim();
        if job_id.is_empty() || page.snapshot_id.trim().is_empty() {
            reject_page(
                &bridge_event_dedup_key(None),
                "bridge_report_unidentified",
                "本地桥回报了没有任务身份或快照身份的清单页",
                "",
            );
            continue;
        }
        let dedup_key = bridge_event_dedup_key(Some(job_id));
        let Some(task) = load_bridge_task(&tx, job_id)? else {
            reject_page(
                &dedup_key,
                "bridge_report_unpaired",
                &format!("本地桥回报了未登记的任务 {job_id}"),
                &page.snapshot_id,
            );
            continue;
        };
        if task.bridge_id != payload.bridge_id {
            reject_page(
                &dedup_key,
                "bridge_report_foreign_bridge",
                &format!("任务 {} 属于另一台下载器", task.task_id),
                &payload.bridge_id,
            );
            continue;
        }
        if task.state == BRIDGE_TASK_REMOVED {
            continue;
        }
        let mut placeholders = load_task_placeholder_state(&tx, &payload.bridge_id, &task.task_id)?;
        placeholders.observe_records(page.records.iter());
        if !page.expected.is_empty()
            && !freeze_task_expectations(&tx, &task, &page.expected, &placeholders)?
        {
            reject_page(
                &dedup_key,
                "bridge_report_manifest_changed",
                &format!("任务 {} 的输出身份集合已变化，保持冻结集合", task.task_id),
                &page.snapshot_id,
            );
            continue;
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
            .any(|r| !placeholders.is_vetted_placeholder(r));
        for record in &state.changed {
            if record.is_failed()
                && !(has_real_record && placeholders.is_vetted_placeholder(record))
            {
                errors += 1;
                let detail = record
                    .error
                    .as_deref()
                    .filter(|v| !v.trim().is_empty())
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
            reject_page(
                &dedup_key,
                "bridge_capability_unverified",
                &format!("本地桥脚本能力未通过握手校验，任务 {} 不结算", task.task_id),
                &payload.bridge_id,
            );
            continue;
        }
        let Some(verdict) = phase_a_verdicts.remove(&page_idx) else {
            reject_page(
                &dedup_key,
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
            reject_page(
                &dedup_key,
                "bridge_receipt_rejected",
                &format!(
                    "本地桥任务 {} 的回执未结算：{}",
                    task.task_id, verdict.reason
                ),
                &page.snapshot_id,
            );
            continue;
        }

        // Re-verify invariants inside the write transaction against concurrent mutations.
        let (expected_real, reported) = expected_and_reported_ids(&task, &state, &placeholders);
        let post_version_ok = task.post_id <= 0
            || query_opt(
                &tx,
                "SELECT manifest_version FROM kemono_posts WHERE id = ?1",
                params![task.post_id],
                |row| row.get::<_, i64>(0),
            )?
            .is_some_and(|v| v == task.manifest_version);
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
            reject_page(
                &dedup_key,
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

    let bridge = ExternalBridge {
        bridge_id: payload.bridge_id.clone(),
    };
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
        let dedup_key = bridge_event_dedup_key(Some(&task.task_id));
        let warn = match record_external_receipt(&tx, &receipt, roots, Some(&bridge))? {
            ReceiptOutcome::Recorded => {
                settled_receipts += 1;
                settle_task_row(&tx, &task.task_id, settled_expected)?;
                None
            }
            ReceiptOutcome::Duplicate => {
                settle_task_row(&tx, &task.task_id, settled_expected)?;
                None
            }
            ReceiptOutcome::Stale => Some((
                "bridge_receipt_stale",
                format!("本地桥任务 {} 的回执版本已过期，仅留作历史", task.task_id),
            )),
            ReceiptOutcome::Rejected(reason) => {
                errors += 1;
                Some((
                    "bridge_receipt_rejected",
                    format!("本地桥任务 {} 的回执被拒：{reason}", task.task_id),
                ))
            }
            ReceiptOutcome::NotFound => {
                errors += 1;
                Some((
                    "bridge_receipt_not_found",
                    format!("本地桥任务 {} 的目标作品不存在", task.task_id),
                ))
            }
        };
        if let Some((kind, msg)) = warn {
            log_bridge_event_deduped(&tx, &dedup_key, "warn", kind, &msg, "");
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
