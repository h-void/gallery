//! Encrypted off-site SQLite database backup to WebDAV or S3-compatible object storage.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Read;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use chrono::Utc;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, AUTHORIZATION, CONTENT_TYPE};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::archive_ops::find_7z_binary;
use crate::db::{env_bool, load_json_setting, save_json_setting, utc_now_iso, DbPool};
use crate::db_ops_analytics::OpsClientError;
use crate::notifications::{
    apply_secret_patch, build_pinned_http_client, system_dns_resolver,
    validate_outbound_url_with_resolver,
};

pub const KEY_REMOTE_BACKUP_SETTINGS: &str = "remote_backup_settings_v1";
pub const KEY_REMOTE_BACKUP_STATUS: &str = "remote_backup_status_v1";
pub const ENV_ALLOW_PRIVATE_BACKUPS: &str = "GALLERY_ALLOW_PRIVATE_BACKUPS";

const MASKED_PLACEHOLDER: &str = "********";
const DEFAULT_RETENTION_COUNT: usize = 7;
const MAX_RETENTION_COUNT: usize = 365;
const MAX_FIELD_LENGTH: usize = 512;
const BACKUP_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const BACKUP_UPLOAD_TIMEOUT: Duration = Duration::from_secs(300);
const BACKUP_MAX_REDIRECTS: usize = 3;
const SEVENZ_ENCRYPT_TIMEOUT: Duration = Duration::from_secs(300);
const SEVENZ_MAX_STDIO_BYTES: u64 = 1024 * 1024;
const SEVENZ_MAGIC: &[u8; 6] = &[0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C];
const ONLINE_BACKUP_PAGES_PER_STEP: i32 = 500;
const ONLINE_BACKUP_STEP_PAUSE: Duration = Duration::from_millis(2);

pub type DnsResolver = dyn Fn(&str, u16) -> Vec<IpAddr>;
pub type ArcDnsResolver = Arc<dyn Fn(&str, u16) -> Vec<IpAddr> + Send + Sync>;

pub fn allow_private_backups_from_env() -> bool {
    env_bool(ENV_ALLOW_PRIVATE_BACKUPS, false)
}

fn default_provider() -> String {
    "webdav".to_string()
}
fn default_region() -> String {
    "auto".to_string()
}
fn default_auth_mode() -> String {
    "basic".to_string()
}
fn default_require_encryption() -> bool {
    true
}
fn default_retention_count() -> usize {
    DEFAULT_RETENTION_COUNT
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RemoteBackupSettings {
    pub enabled: bool,
    #[serde(default = "default_provider")]
    pub provider: String,
    pub endpoint: String,
    pub bucket: String,
    pub prefix: String,
    #[serde(default = "default_region")]
    pub region: String,
    pub username: String,
    #[serde(default = "default_auth_mode")]
    pub auth_mode: String,
    pub password: String,
    pub access_key: String,
    pub secret_key: String,
    pub encryption_passphrase: String,
    #[serde(default = "default_require_encryption")]
    pub require_encryption: bool,
    #[serde(default = "default_retention_count")]
    pub retention_count: usize,
    pub allow_private_endpoint: bool,
}

impl Default for RemoteBackupSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            provider: default_provider(),
            endpoint: String::new(),
            bucket: String::new(),
            prefix: "gallery-db".to_string(),
            region: default_region(),
            username: String::new(),
            auth_mode: default_auth_mode(),
            password: String::new(),
            access_key: String::new(),
            secret_key: String::new(),
            encryption_passphrase: String::new(),
            require_encryption: true,
            retention_count: DEFAULT_RETENTION_COUNT,
            allow_private_endpoint: false,
        }
    }
}

impl RemoteBackupSettings {
    pub fn effective_allow_private(&self) -> bool {
        self.allow_private_endpoint || allow_private_backups_from_env()
    }

    fn secret_values(&self) -> Vec<&str> {
        [
            self.password.as_str(),
            self.access_key.as_str(),
            self.secret_key.as_str(),
            self.encryption_passphrase.as_str(),
        ]
        .into_iter()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RemoteBackupStatus {
    pub last_run_at: Option<String>,
    pub last_success_at: Option<String>,
    pub last_status: String,
    pub provider: String,
    pub remote_object: Option<String>,
    pub encrypted_size_bytes: Option<u64>,
    pub encrypted_sha256: Option<String>,
    pub snapshot_size_bytes: Option<u64>,
    pub duration_ms: Option<u64>,
    pub last_error: Option<String>,
}

impl Default for RemoteBackupStatus {
    fn default() -> Self {
        Self {
            last_run_at: None,
            last_success_at: None,
            last_status: "never".to_string(),
            provider: String::new(),
            remote_object: None,
            encrypted_size_bytes: None,
            encrypted_sha256: None,
            snapshot_size_bytes: None,
            duration_ms: None,
            last_error: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteBackupRunResult {
    pub ok: bool,
    pub provider: String,
    pub remote_object: String,
    pub snapshot_size_bytes: u64,
    pub encrypted_size_bytes: u64,
    pub encrypted_sha256: String,
    pub http_status: u16,
    pub duration_ms: u64,
    pub completed_at: String,
}

fn mask_strict(secret: &str) -> &'static str {
    if secret.trim().is_empty() {
        ""
    } else {
        MASKED_PLACEHOLDER
    }
}

pub fn redact_secrets_from_text(text: &str, secrets: &[&str]) -> String {
    let mut scrubbed = text.to_string();
    for &secret in secrets {
        let trimmed = secret.trim();
        if trimmed.len() >= 2 {
            scrubbed = scrubbed.replace(trimmed, "[REDACTED]");
        }
    }
    scrubbed
}

pub fn redacted_remote_backup_settings_value(settings: &RemoteBackupSettings) -> Value {
    let env_allow_private = allow_private_backups_from_env();
    json!({
        "ok": true,
        "enabled": settings.enabled,
        "provider": settings.provider,
        "endpoint": settings.endpoint,
        "bucket": settings.bucket,
        "prefix": settings.prefix,
        "region": settings.region,
        "username": settings.username,
        "auth_mode": settings.auth_mode,
        "password": mask_strict(&settings.password),
        "password_configured": !settings.password.trim().is_empty(),
        "access_key": mask_strict(&settings.access_key),
        "access_key_configured": !settings.access_key.trim().is_empty(),
        "secret_key": mask_strict(&settings.secret_key),
        "secret_key_configured": !settings.secret_key.trim().is_empty(),
        "encryption_passphrase": mask_strict(&settings.encryption_passphrase),
        "encryption_passphrase_configured": !settings.encryption_passphrase.trim().is_empty(),
        "require_encryption": settings.require_encryption,
        "retention_count": settings.retention_count,
        "allow_private_endpoint": settings.allow_private_endpoint,
        "allow_private_backups_env": env_allow_private,
        "effective_allow_private": settings.allow_private_endpoint || env_allow_private,
    })
}

pub fn validate_remote_backup_endpoint_with_resolver(
    raw_url: &str,
    allow_private: bool,
    dns_checker: Option<&DnsResolver>,
) -> std::result::Result<url::Url, String> {
    let parsed = validate_outbound_url_with_resolver(
        raw_url,
        allow_private,
        dns_checker,
        "remote backup endpoint",
        ENV_ALLOW_PRIVATE_BACKUPS,
    )?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(
            "endpoint URL must not contain embedded credentials; use dedicated credential fields"
                .to_string(),
        );
    }
    Ok(parsed)
}

pub fn validate_remote_backup_endpoint(
    raw_url: &str,
    allow_private: bool,
) -> std::result::Result<url::Url, String> {
    validate_remote_backup_endpoint_with_resolver(
        raw_url,
        allow_private,
        Some(&system_dns_resolver),
    )
}

fn sanitize_prefix(raw: &str) -> std::result::Result<String, String> {
    let trimmed = raw.trim().replace('\\', "/");
    let trimmed = trimmed.trim_matches('/');
    if trimmed.len() > MAX_FIELD_LENGTH {
        return Err("prefix is too long".to_string());
    }
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if trimmed
        .split('/')
        .any(|seg| seg.is_empty() || matches!(seg, "." | "..") || seg.chars().any(char::is_control))
    {
        return Err("prefix contains invalid path segment".to_string());
    }
    Ok(trimmed.to_string())
}

fn validate_passphrase(passphrase: &str) -> std::result::Result<(), String> {
    if passphrase.contains(['\0', '\r', '\n']) {
        return Err("encryption_passphrase must not contain NUL or newline characters".to_string());
    }
    if passphrase.len() > MAX_FIELD_LENGTH {
        return Err("encryption_passphrase is too long".to_string());
    }
    Ok(())
}

pub fn validate_remote_backup_settings_for_save(
    settings: &RemoteBackupSettings,
) -> std::result::Result<(), String> {
    let provider = settings.provider.trim().to_ascii_lowercase();
    if !matches!(provider.as_str(), "webdav" | "s3") {
        return Err("provider must be 'webdav' or 's3'".to_string());
    }
    if !matches!(
        settings.auth_mode.trim().to_ascii_lowercase().as_str(),
        "basic" | "bearer"
    ) {
        return Err("auth_mode must be 'basic' or 'bearer'".to_string());
    }
    sanitize_prefix(&settings.prefix)?;
    validate_passphrase(&settings.encryption_passphrase)?;
    if settings.bucket.trim().len() > MAX_FIELD_LENGTH
        || settings.bucket.contains(['/', '\\'])
        || settings.bucket.contains("..")
    {
        return Err("invalid bucket name".to_string());
    }
    if settings.region.trim().len() > 128 {
        return Err("region is too long".to_string());
    }
    let endpoint = settings.endpoint.trim();
    if !endpoint.is_empty() {
        validate_remote_backup_endpoint(endpoint, settings.effective_allow_private())?;
    } else if settings.enabled {
        return Err("endpoint is required when remote backup is enabled".to_string());
    }
    if settings.enabled {
        if settings.require_encryption && settings.encryption_passphrase.trim().is_empty() {
            return Err(
                "encryption_passphrase is required when remote backup is enabled".to_string(),
            );
        }
        if provider == "s3" {
            if settings.bucket.trim().is_empty() {
                return Err("bucket is required for s3 provider".to_string());
            }
            if settings.access_key.trim().is_empty() || settings.secret_key.trim().is_empty() {
                return Err("access_key and secret_key are required for s3 provider".to_string());
            }
        }
    }
    Ok(())
}

pub fn merge_remote_backup_settings_update(
    existing: &RemoteBackupSettings,
    patch: &Value,
) -> std::result::Result<RemoteBackupSettings, String> {
    let obj = patch
        .as_object()
        .ok_or_else(|| "remote backup settings payload must be a JSON object".to_string())?;
    let mut next = existing.clone();
    if let Some(v) = obj.get("enabled").and_then(Value::as_bool) {
        next.enabled = v;
    }
    if let Some(v) = obj.get("provider").and_then(Value::as_str) {
        next.provider = v.trim().to_ascii_lowercase();
    }
    if let Some(v) = obj.get("endpoint").and_then(Value::as_str) {
        next.endpoint = v.trim().to_string();
    }
    if let Some(v) = obj.get("bucket").and_then(Value::as_str) {
        next.bucket = v.trim().to_string();
    }
    if let Some(v) = obj.get("prefix").and_then(Value::as_str) {
        next.prefix = sanitize_prefix(v)?;
    }
    if let Some(v) = obj.get("region").and_then(Value::as_str) {
        let trimmed = v.trim();
        next.region = if trimmed.is_empty() {
            default_region()
        } else {
            trimmed.to_string()
        };
    }
    if let Some(v) = obj.get("username").and_then(Value::as_str) {
        next.username = v.trim().to_string();
    }
    if let Some(v) = obj.get("auth_mode").and_then(Value::as_str) {
        next.auth_mode = v.trim().to_ascii_lowercase();
    }
    if let Some(v) = obj.get("require_encryption").and_then(Value::as_bool) {
        next.require_encryption = v;
    }
    if let Some(v) = obj.get("retention_count").and_then(Value::as_u64) {
        next.retention_count = (v as usize).clamp(1, MAX_RETENTION_COUNT);
    }
    if let Some(v) = obj.get("allow_private_endpoint").and_then(Value::as_bool) {
        next.allow_private_endpoint = v;
    }
    apply_secret_patch(obj, "password", "clear_password", &mut next.password);
    apply_secret_patch(obj, "access_key", "clear_access_key", &mut next.access_key);
    apply_secret_patch(obj, "secret_key", "clear_secret_key", &mut next.secret_key);
    apply_secret_patch(
        obj,
        "encryption_passphrase",
        "clear_encryption_passphrase",
        &mut next.encryption_passphrase,
    );
    validate_remote_backup_settings_for_save(&next)?;
    Ok(next)
}

pub fn load_remote_backup_settings(conn: &Connection) -> Result<RemoteBackupSettings> {
    let mut parsed: RemoteBackupSettings = load_json_setting(conn, KEY_REMOTE_BACKUP_SETTINGS)?;
    parsed.retention_count = parsed.retention_count.clamp(1, MAX_RETENTION_COUNT);
    Ok(parsed)
}

pub fn save_remote_backup_settings(
    conn: &Connection,
    settings: &RemoteBackupSettings,
) -> Result<()> {
    save_json_setting(conn, KEY_REMOTE_BACKUP_SETTINGS, settings)
}

pub fn load_remote_backup_status(conn: &Connection) -> Result<RemoteBackupStatus> {
    load_json_setting(conn, KEY_REMOTE_BACKUP_STATUS)
}

pub fn save_remote_backup_status(conn: &Connection, status: &RemoteBackupStatus) -> Result<()> {
    save_json_setting(conn, KEY_REMOTE_BACKUP_STATUS, status)
}

pub fn sha256_hex_bytes(data: &[u8]) -> String {
    hex_lower(&Sha256::digest(data))
}

pub fn hmac_sha256_bytes(key: &[u8], data: &[u8]) -> [u8; 32] {
    const BLOCK_SIZE: usize = 64;
    let mut k = [0u8; BLOCK_SIZE];
    if key.len() > BLOCK_SIZE {
        k[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let (mut ipad, mut opad) = ([0x36u8; BLOCK_SIZE], [0x5cu8; BLOCK_SIZE]);
    for i in 0..BLOCK_SIZE {
        ipad[i] ^= k[i];
        opad[i] ^= k[i];
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(data);
    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner.finalize());
    outer.finalize().into()
}

fn hex_lower(bytes: &[u8]) -> String {
    const LUT: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(LUT[(b >> 4) as usize] as char);
        out.push(LUT[(b & 0x0f) as usize] as char);
    }
    out
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((triple >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(triple & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn percent_decode_bytes(input: &str) -> Vec<u8> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (
                (bytes[i + 1] as char).to_digit(16),
                (bytes[i + 2] as char).to_digit(16),
            ) {
                out.push(((h << 4) | l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

pub fn aws_uri_encode_bytes(bytes: &[u8], encode_slash: bool) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(bytes.len());
    for &b in bytes {
        if b.is_ascii_alphanumeric()
            || matches!(b, b'-' | b'_' | b'.' | b'~')
            || (!encode_slash && b == b'/')
        {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    out
}

fn normalize_header_value(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[derive(Debug, Clone)]
pub struct SigV4Output {
    pub authorization: String,
    pub x_amz_date: String,
    pub x_amz_content_sha256: String,
    pub canonical_request: String,
    pub string_to_sign: String,
    pub signed_headers: String,
    pub signature: String,
}

#[allow(clippy::too_many_arguments)]
pub fn sign_aws_sigv4(
    method: &str,
    url: &url::Url,
    region: &str,
    service: &str,
    access_key: &str,
    secret_key: &str,
    amz_date: &str,
    payload_sha256_hex: &str,
    extra_headers: &[(&str, &str)],
) -> Result<SigV4Output> {
    if amz_date.len() < 8 {
        bail!("amz_date must be formatted as YYYYMMDDTHHMMSSZ");
    }
    let date_stamp = &amz_date[..8];
    let raw_path = url.path();
    let canonical_uri = if raw_path.is_empty() || raw_path == "/" {
        "/".to_string()
    } else {
        raw_path
            .split('/')
            .map(|seg| aws_uri_encode_bytes(&percent_decode_bytes(seg), true))
            .collect::<Vec<_>>()
            .join("/")
    };
    let canonical_query = match url.query() {
        None | Some("") => String::new(),
        Some(q) => {
            let mut pairs: Vec<(String, String)> = q
                .split('&')
                .filter(|p| !p.is_empty())
                .map(|part| {
                    let (k, v) = part.split_once('=').unwrap_or((part, ""));
                    (
                        aws_uri_encode_bytes(&percent_decode_bytes(k), true),
                        aws_uri_encode_bytes(&percent_decode_bytes(v), true),
                    )
                })
                .collect();
            pairs.sort();
            pairs
                .into_iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join("&")
        }
    };
    let host_str = url
        .host_str()
        .ok_or_else(|| anyhow!("URL missing host for AWS SigV4 signing"))?
        .to_ascii_lowercase();
    let default_port = match url.scheme() {
        "http" => Some(80),
        "https" => Some(443),
        _ => None,
    };
    let host_header = match url.port() {
        Some(port) if Some(port) != default_port => format!("{host_str}:{port}"),
        _ => host_str,
    };

    let mut headers = BTreeMap::from([
        ("host".to_string(), host_header),
        (
            "x-amz-content-sha256".to_string(),
            payload_sha256_hex.to_string(),
        ),
        ("x-amz-date".to_string(), amz_date.to_string()),
    ]);
    for (k, v) in extra_headers {
        let key = k.trim().to_ascii_lowercase();
        if !key.is_empty() {
            headers.insert(key, normalize_header_value(v));
        }
    }
    let canonical_headers: String = headers.iter().map(|(k, v)| format!("{k}:{v}\n")).collect();
    let signed_headers = headers.keys().cloned().collect::<Vec<_>>().join(";");
    let canonical_request = format!(
        "{}\n{canonical_uri}\n{canonical_query}\n{canonical_headers}\n{signed_headers}\n{payload_sha256_hex}",
        method.to_ascii_uppercase(),
    );
    let credential_scope = format!("{date_stamp}/{region}/{service}/aws4_request");
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{credential_scope}\n{}",
        sha256_hex_bytes(canonical_request.as_bytes())
    );
    let secret_key_material = [b"AWS4", secret_key.as_bytes()].concat();
    let k_date = hmac_sha256_bytes(&secret_key_material, date_stamp.as_bytes());
    let k_region = hmac_sha256_bytes(&k_date, region.as_bytes());
    let k_service = hmac_sha256_bytes(&k_region, service.as_bytes());
    let k_signing = hmac_sha256_bytes(&k_service, b"aws4_request");
    let signature = hex_lower(&hmac_sha256_bytes(&k_signing, string_to_sign.as_bytes()));
    let authorization = format!(
        "AWS4-HMAC-SHA256 Credential={access_key}/{credential_scope}, SignedHeaders={signed_headers}, Signature={signature}"
    );
    Ok(SigV4Output {
        authorization,
        x_amz_date: amz_date.to_string(),
        x_amz_content_sha256: payload_sha256_hex.to_string(),
        canonical_request,
        string_to_sign,
        signed_headers,
        signature,
    })
}

fn read_bounded_and_drain<R: Read>(mut reader: R, max_bytes: u64) -> std::io::Result<Vec<u8>> {
    let mut buf = Vec::new();
    reader.by_ref().take(max_bytes).read_to_end(&mut buf)?;
    let _ = std::io::copy(&mut reader, &mut std::io::sink());
    Ok(buf)
}

fn run_7z_with_timeout(cmd: &mut Command, timeout: Duration) -> Result<Output> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("spawn 7-Zip process for encrypted remote backup")?;
    let (Some(stdout_pipe), Some(stderr_pipe)) = (child.stdout.take(), child.stderr.take()) else {
        let _ = child.kill();
        let _ = child.wait();
        bail!("missing stdio pipes for 7-Zip process");
    };
    let stdout_t =
        std::thread::spawn(move || read_bounded_and_drain(stdout_pipe, SEVENZ_MAX_STDIO_BYTES));
    let stderr_t =
        std::thread::spawn(move || read_bounded_and_drain(stderr_pipe, SEVENZ_MAX_STDIO_BYTES));
    let deadline = Instant::now() + timeout;
    let mut polls = 0u32;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        let now = Instant::now();
        if now >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            let _ = stdout_t.join();
            let _ = stderr_t.join();
            bail!("7-Zip encryption timed out after {}s", timeout.as_secs());
        }
        let step = if polls < 20 {
            Duration::from_millis(5)
        } else {
            Duration::from_millis(25)
        };
        polls = polls.saturating_add(1);
        std::thread::sleep(step.min(deadline - now));
    };
    Ok(Output {
        status,
        stdout: stdout_t
            .join()
            .ok()
            .and_then(|r| r.ok())
            .unwrap_or_default(),
        stderr: stderr_t
            .join()
            .ok()
            .and_then(|r| r.ok())
            .unwrap_or_default(),
    })
}

pub fn encrypt_snapshot_to_7z_with_bin(
    sevenz_bin: &Path,
    source_db: &Path,
    output_7z: &Path,
    passphrase: &str,
) -> Result<u64> {
    let pass = passphrase.trim();
    if pass.is_empty() {
        return Err(anyhow!(OpsClientError::bad_request(
            "encryption passphrase is required; refusing to upload unencrypted database"
        )));
    }
    if let Err(msg) = validate_passphrase(pass) {
        return Err(anyhow!(OpsClientError::bad_request(msg)));
    }
    if !source_db.is_file() {
        bail!("snapshot source file does not exist");
    }
    if output_7z.exists() {
        let _ = fs::remove_file(output_7z);
    }
    let mut cmd = Command::new(sevenz_bin);
    cmd.args(["a", "-t7z", "-mx=3", "-mhe=on", "-y", "-bd", "-bsp0"])
        .arg(format!("-p{pass}"))
        .arg("--")
        .arg(output_7z)
        .arg(source_db);
    let out = run_7z_with_timeout(&mut cmd, SEVENZ_ENCRYPT_TIMEOUT)
        .map_err(|err| anyhow!("{}", redact_secrets_from_text(&err.to_string(), &[pass])))?;
    if !out.status.success() {
        let scrubbed =
            redact_secrets_from_text(String::from_utf8_lossy(&out.stderr).trim(), &[pass]);
        let _ = fs::remove_file(output_7z);
        bail!(
            "7-Zip encrypted packaging failed (exit={:?}): {}",
            out.status.code(),
            if scrubbed.is_empty() {
                "unknown 7z error"
            } else {
                &scrubbed
            }
        );
    }
    let meta = fs::metadata(output_7z).context("stat encrypted 7z backup")?;
    if meta.len() < SEVENZ_MAGIC.len() as u64 {
        let _ = fs::remove_file(output_7z);
        bail!("encrypted 7z archive is unexpectedly empty");
    }
    let mut magic = [0u8; 6];
    File::open(output_7z)?.read_exact(&mut magic)?;
    if &magic != SEVENZ_MAGIC {
        let _ = fs::remove_file(output_7z);
        bail!("encrypted backup output does not have valid 7z header signature");
    }
    Ok(meta.len())
}

fn build_backup_http_client(parsed_url: &url::Url, allow_private: bool) -> Result<reqwest::Client> {
    let redirect_policy = reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() >= BACKUP_MAX_REDIRECTS {
            return attempt.error(anyhow!(
                "too many remote backup redirects (max {BACKUP_MAX_REDIRECTS})"
            ));
        }
        match validate_remote_backup_endpoint(attempt.url().as_str(), allow_private) {
            Ok(_) => attempt.follow(),
            Err(message) => attempt.error(anyhow!("remote backup redirect refused: {message}")),
        }
    });
    build_pinned_http_client(
        parsed_url,
        allow_private,
        BACKUP_CONNECT_TIMEOUT,
        BACKUP_UPLOAD_TIMEOUT,
        redirect_policy,
    )
}

fn build_object_key(prefix: &str, object_name: &str) -> String {
    let clean = prefix.trim().trim_matches('/');
    if clean.is_empty() {
        object_name.to_string()
    } else {
        format!("{clean}/{object_name}")
    }
}

fn append_encoded_segments(base: &url::Url, segments: &[&str]) -> Result<url::Url> {
    let mut out = base.clone();
    {
        let mut path_segs = out
            .path_segments_mut()
            .map_err(|_| anyhow!("endpoint URL cannot be a base URL"))?;
        path_segs.pop_if_empty();
        for &seg in segments {
            for part in seg.split('/').filter(|s| !s.is_empty()) {
                path_segs.push(part);
            }
        }
    }
    Ok(out)
}

async fn send_backup_put(
    label: &str,
    target_url: url::Url,
    allow_private: bool,
    headers: HeaderMap,
    payload: Vec<u8>,
) -> Result<u16> {
    let client = build_backup_http_client(&target_url, allow_private)?;
    let resp = client
        .put(target_url)
        .headers(headers)
        .body(payload)
        .send()
        .await
        .with_context(|| format!("{label} PUT request failed"))?;
    let status = resp.status().as_u16();
    if !resp.status().is_success() {
        let snippet: String = resp
            .text()
            .await
            .unwrap_or_default()
            .chars()
            .take(200)
            .collect();
        bail!("{label} upload rejected with HTTP {status}: {snippet}");
    }
    Ok(status)
}

async fn upload_via_webdav(
    settings: &RemoteBackupSettings,
    base_url: &url::Url,
    object_key: &str,
    payload: Vec<u8>,
) -> Result<u16> {
    let target_url = append_encoded_segments(base_url, &[object_key])?;
    let mut headers = HeaderMap::new();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    let (user, pass) = (settings.username.trim(), settings.password.trim());
    if settings.auth_mode.trim().eq_ignore_ascii_case("bearer")
        || (user.is_empty() && !pass.is_empty())
    {
        if !pass.is_empty() {
            headers.insert(
                AUTHORIZATION,
                HeaderValue::from_str(&format!("Bearer {pass}"))
                    .map_err(|_| anyhow!("invalid bearer token header value"))?,
            );
        }
    } else if !user.is_empty() || !pass.is_empty() {
        let encoded = base64_encode(format!("{user}:{pass}").as_bytes());
        headers.insert(
            AUTHORIZATION,
            HeaderValue::from_str(&format!("Basic {encoded}"))
                .map_err(|_| anyhow!("invalid basic auth header value"))?,
        );
    }
    send_backup_put(
        "WebDAV",
        target_url,
        settings.effective_allow_private(),
        headers,
        payload,
    )
    .await
}

async fn upload_via_s3_sigv4(
    settings: &RemoteBackupSettings,
    base_url: &url::Url,
    object_key: &str,
    payload: Vec<u8>,
    payload_sha256: &str,
) -> Result<u16> {
    let bucket = settings.bucket.trim();
    if bucket.is_empty() {
        return Err(anyhow!(OpsClientError::bad_request(
            "bucket is required for s3 upload"
        )));
    }
    let (access_key, secret_key) = (settings.access_key.trim(), settings.secret_key.trim());
    if access_key.is_empty() || secret_key.is_empty() {
        return Err(anyhow!(OpsClientError::bad_request(
            "access_key and secret_key are required for s3 upload"
        )));
    }
    let region = match settings.region.trim() {
        "" => "us-east-1",
        r => r,
    };
    let target_url = append_encoded_segments(base_url, &[bucket, object_key])?;
    let amz_date = Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
    let sig = sign_aws_sigv4(
        "PUT",
        &target_url,
        region,
        "s3",
        access_key,
        secret_key,
        &amz_date,
        payload_sha256,
        &[("content-type", "application/octet-stream")],
    )?;
    let mut headers = HeaderMap::new();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    headers.insert(
        HeaderName::from_static("x-amz-date"),
        HeaderValue::from_str(&sig.x_amz_date)?,
    );
    headers.insert(
        HeaderName::from_static("x-amz-content-sha256"),
        HeaderValue::from_str(&sig.x_amz_content_sha256)?,
    );
    headers.insert(AUTHORIZATION, HeaderValue::from_str(&sig.authorization)?);
    send_backup_put(
        "S3",
        target_url,
        settings.effective_allow_private(),
        headers,
        payload,
    )
    .await
}

pub async fn run_encrypted_remote_backup(
    pool: Arc<DbPool>,
    settings: RemoteBackupSettings,
) -> Result<RemoteBackupRunResult> {
    run_encrypted_remote_backup_with_7z(pool, settings, None).await
}

pub async fn run_encrypted_remote_backup_with_7z(
    pool: Arc<DbPool>,
    settings: RemoteBackupSettings,
    sevenz_bin_override: Option<PathBuf>,
) -> Result<RemoteBackupRunResult> {
    let started = Instant::now();
    let started_iso = utc_now_iso();
    let secrets_owned: Vec<String> = settings
        .secret_values()
        .into_iter()
        .map(str::to_string)
        .collect();
    let scrub = |msg: &str| {
        let refs: Vec<&str> = secrets_owned.iter().map(String::as_str).collect();
        redact_secrets_from_text(msg, &refs)
    };
    if settings.encryption_passphrase.trim().is_empty() {
        let msg = if settings.require_encryption {
            "encryption_passphrase is required; refusing to upload unencrypted database"
        } else {
            "encryption_passphrase must not be empty; plaintext remote DB upload is disallowed"
        };
        return Err(anyhow!(OpsClientError::bad_request(msg)));
    }
    let provider = settings.provider.trim().to_ascii_lowercase();
    if !matches!(provider.as_str(), "webdav" | "s3") {
        return Err(anyhow!(OpsClientError::bad_request(
            "provider must be 'webdav' or 's3'"
        )));
    }
    let prefix = sanitize_prefix(&settings.prefix)
        .map_err(|msg| anyhow!(OpsClientError::bad_request(msg)))?;
    let base_url =
        validate_remote_backup_endpoint(&settings.endpoint, settings.effective_allow_private())
            .map_err(|msg| anyhow!(OpsClientError::bad_request(msg)))?;
    let object_name = format!("gallery-db-{}.7z", Utc::now().format("%Y%m%dT%H%M%SZ"));
    let object_key = build_object_key(&prefix, &object_name);

    let pipeline_result: Result<(u64, u64, String, u16)> = async {
        let pool_for_pack = Arc::clone(&pool);
        let passphrase = settings.encryption_passphrase.clone();
        let obj_name_clone = object_name.clone();
        let (snapshot_size_bytes, encrypted_bytes, encrypted_sha256) =
            tokio::task::spawn_blocking(move || -> Result<(u64, Vec<u8>, String)> {
                let sevenz_bin = match sevenz_bin_override {
                    Some(p) => p,
                    None => find_7z_binary()?,
                };
                let work_dir = tempfile::tempdir()
                    .context("create temporary directory for encrypted backup")?;
                let snapshot_path = work_dir.path().join("gallery.db");
                {
                    let src_conn = pool_for_pack.get()?;
                    let mut dst_conn = Connection::open(&snapshot_path)?;
                    let backup = rusqlite::backup::Backup::new(&src_conn, &mut dst_conn)?;
                    backup.run_to_completion(
                        ONLINE_BACKUP_PAGES_PER_STEP,
                        ONLINE_BACKUP_STEP_PAUSE,
                        None,
                    )?;
                    drop(backup);
                    dst_conn.close().map_err(|(_, err)| err)?;
                }
                let snapshot_size = fs::metadata(&snapshot_path)?.len();
                let encrypted_path = work_dir.path().join(&obj_name_clone);
                encrypt_snapshot_to_7z_with_bin(
                    &sevenz_bin,
                    &snapshot_path,
                    &encrypted_path,
                    &passphrase,
                )?;
                let encrypted_bytes = fs::read(&encrypted_path)?;
                let encrypted_sha256 = sha256_hex_bytes(&encrypted_bytes);
                Ok((snapshot_size, encrypted_bytes, encrypted_sha256))
            })
            .await
            .map_err(|err| anyhow!("backup packaging task failed: {err}"))??;

        let encrypted_size_bytes = encrypted_bytes.len() as u64;
        let http_status = match provider.as_str() {
            "webdav" => {
                upload_via_webdav(&settings, &base_url, &object_key, encrypted_bytes).await?
            }
            "s3" => {
                upload_via_s3_sigv4(
                    &settings,
                    &base_url,
                    &object_key,
                    encrypted_bytes,
                    &encrypted_sha256,
                )
                .await?
            }
            _ => unreachable!(),
        };
        Ok((
            snapshot_size_bytes,
            encrypted_size_bytes,
            encrypted_sha256,
            http_status,
        ))
    }
    .await;

    let duration_ms = started.elapsed().as_millis() as u64;
    let completed_at = utc_now_iso();
    match pipeline_result {
        Ok((snapshot_size_bytes, encrypted_size_bytes, encrypted_sha256, http_status)) => {
            if let Ok(conn) = pool.get() {
                let _ = save_remote_backup_status(
                    &conn,
                    &RemoteBackupStatus {
                        last_run_at: Some(started_iso),
                        last_success_at: Some(completed_at.clone()),
                        last_status: "ok".to_string(),
                        provider: provider.clone(),
                        remote_object: Some(object_key.clone()),
                        encrypted_size_bytes: Some(encrypted_size_bytes),
                        encrypted_sha256: Some(encrypted_sha256.clone()),
                        snapshot_size_bytes: Some(snapshot_size_bytes),
                        duration_ms: Some(duration_ms),
                        last_error: None,
                    },
                );
            }
            Ok(RemoteBackupRunResult {
                ok: true,
                provider,
                remote_object: object_key,
                snapshot_size_bytes,
                encrypted_size_bytes,
                encrypted_sha256,
                http_status,
                duration_ms,
                completed_at,
            })
        }
        Err(err) => {
            let safe_error = scrub(&err.to_string());
            let prev_success = pool
                .get()
                .ok()
                .and_then(|c| load_remote_backup_status(&c).ok())
                .and_then(|s| s.last_success_at);
            if let Ok(conn) = pool.get() {
                let _ = save_remote_backup_status(
                    &conn,
                    &RemoteBackupStatus {
                        last_run_at: Some(started_iso),
                        last_success_at: prev_success,
                        last_status: "error".to_string(),
                        provider,
                        remote_object: Some(object_key),
                        duration_ms: Some(duration_ms),
                        last_error: Some(safe_error.clone()),
                        ..Default::default()
                    },
                );
            }
            if let Some(client_err) = err.downcast_ref::<OpsClientError>() {
                return Err(anyhow!(OpsClientError::new(
                    client_err.status,
                    scrub(&client_err.message),
                )));
            }
            Err(anyhow!("{safe_error}"))
        }
    }
}
