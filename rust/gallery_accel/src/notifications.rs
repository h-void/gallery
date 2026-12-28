//! System event notification center (Webhook, Bark, Telegram Bot) and shared SSRF URL guards.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::db::{env_bool, load_json_setting, now_unix_secs, save_json_setting};
use crate::event_bus::EventBus;

pub const KEY_NOTIFICATION_SETTINGS: &str = "notification_settings_v1";
pub const ENV_ALLOW_PRIVATE_WEBHOOKS: &str = "GALLERY_ALLOW_PRIVATE_WEBHOOKS";

pub const DEFAULT_COOLDOWN_SECONDS: u64 = 300;
pub const MAX_COOLDOWN_SECONDS: u64 = 86_400;
const COOLDOWN_MAP_MAX_ENTRIES: usize = 1024;
const NOTIFICATION_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const NOTIFICATION_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const NOTIFICATION_MAX_REDIRECTS: usize = 3;
const MAX_URL_LENGTH: usize = 2048;
const MAX_TOKEN_LENGTH: usize = 256;
const MAX_CHAT_ID_LENGTH: usize = 128;

pub type DnsResolver = dyn Fn(&str, u16) -> Vec<IpAddr>;
pub type ArcDnsResolver = Arc<dyn Fn(&str, u16) -> Vec<IpAddr> + Send + Sync>;

pub fn allow_private_webhooks_from_env() -> bool {
    env_bool(ENV_ALLOW_PRIVATE_WEBHOOKS, false)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationEventKind {
    ScanDone,
    BackupFailed,
    SubscriptionNew,
    ManualReview,
    HealthDegraded,
    Test,
}

impl NotificationEventKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ScanDone => "scan_done",
            Self::BackupFailed => "backup_failed",
            Self::SubscriptionNew => "subscription_new",
            Self::ManualReview => "manual_review",
            Self::HealthDegraded => "health_degraded",
            Self::Test => "test",
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct WebhookChannelConfig {
    pub enabled: bool,
    pub url: String,
    pub secret: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct BarkChannelConfig {
    pub enabled: bool,
    pub url: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct TelegramChannelConfig {
    pub enabled: bool,
    pub bot_token: String,
    pub chat_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct NotificationEventsConfig {
    pub scan_done: bool,
    pub backup_failed: bool,
    pub subscription_new: bool,
    pub manual_review: bool,
    pub health_degraded: bool,
}

impl Default for NotificationEventsConfig {
    fn default() -> Self {
        Self {
            scan_done: true,
            backup_failed: true,
            subscription_new: true,
            manual_review: true,
            health_degraded: true,
        }
    }
}

impl NotificationEventsConfig {
    pub fn is_enabled(&self, kind: NotificationEventKind) -> bool {
        match kind {
            NotificationEventKind::ScanDone => self.scan_done,
            NotificationEventKind::BackupFailed => self.backup_failed,
            NotificationEventKind::SubscriptionNew => self.subscription_new,
            NotificationEventKind::ManualReview => self.manual_review,
            NotificationEventKind::HealthDegraded => self.health_degraded,
            NotificationEventKind::Test => true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct NotificationSettings {
    pub enabled: bool,
    pub cooldown_seconds: u64,
    pub webhook: WebhookChannelConfig,
    pub bark: BarkChannelConfig,
    pub telegram: TelegramChannelConfig,
    pub events: NotificationEventsConfig,
}

impl Default for NotificationSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            cooldown_seconds: DEFAULT_COOLDOWN_SECONDS,
            webhook: WebhookChannelConfig::default(),
            bark: BarkChannelConfig::default(),
            telegram: TelegramChannelConfig::default(),
            events: NotificationEventsConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct NotificationStats {
    pub sent_total: u64,
    pub failed_total: u64,
    pub suppressed_total: u64,
}

pub fn mask_secret(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() >= 8 {
        format!(
            "****{}",
            chars[chars.len() - 4..].iter().collect::<String>()
        )
    } else {
        "****".to_string()
    }
}

pub fn is_masked_secret_placeholder(value: &str) -> bool {
    value.trim().starts_with("****")
}

pub fn redacted_settings_value(
    settings: &NotificationSettings,
    allow_private: bool,
    stats: NotificationStats,
) -> Value {
    json!({
        "ok": true,
        "enabled": settings.enabled,
        "cooldown_seconds": settings.cooldown_seconds,
        "allow_private_webhooks": allow_private,
        "webhook": {
            "enabled": settings.webhook.enabled,
            "url": settings.webhook.url,
            "secret": mask_secret(&settings.webhook.secret),
            "secret_configured": !settings.webhook.secret.trim().is_empty(),
        },
        "bark": { "enabled": settings.bark.enabled, "url": settings.bark.url },
        "telegram": {
            "enabled": settings.telegram.enabled,
            "bot_token": mask_secret(&settings.telegram.bot_token),
            "bot_token_configured": !settings.telegram.bot_token.trim().is_empty(),
            "chat_id": settings.telegram.chat_id,
        },
        "events": settings.events,
        "stats": stats,
    })
}

pub fn is_ip_private_or_restricted(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let oct = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_unspecified()
                || v4.is_multicast()
                || oct[0] == 0
                || (oct[0] == 100 && (oct[1] & 0xc0) == 64)
        }
        IpAddr::V6(v6) => {
            if v6.is_loopback() || v6.is_unspecified() || v6.is_multicast() {
                return true;
            }
            #[allow(deprecated)]
            if let Some(v4) = v6.to_ipv4_mapped().or_else(|| v6.to_ipv4()) {
                return is_ip_private_or_restricted(IpAddr::V4(v4));
            }
            (v6.segments()[0] & 0xffc0) == 0xfe80 || (v6.segments()[0] & 0xfe00) == 0xfc00
        }
    }
}

pub(crate) fn system_dns_resolver(host: &str, port: u16) -> Vec<IpAddr> {
    (host, port)
        .to_socket_addrs()
        .map(|addrs| addrs.map(|a| a.ip()).collect())
        .unwrap_or_default()
}

pub(crate) fn is_blocked_private_hostname(host_lower: &str) -> bool {
    let bare = host_lower.trim_end_matches('.');
    bare == "localhost"
        || bare.ends_with(".localhost")
        || bare.ends_with(".local")
        || bare.ends_with(".internal")
        || bare == "metadata.google.internal"
}

pub(crate) fn validate_outbound_url_with_resolver(
    raw_url: &str,
    allow_private: bool,
    dns_checker: Option<&DnsResolver>,
    label: &str,
    opt_in_env: &str,
) -> std::result::Result<url::Url, String> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return Err(format!("{label} must not be empty"));
    }
    if trimmed.len() > MAX_URL_LENGTH {
        return Err(format!(
            "{label} exceeds maximum length of {MAX_URL_LENGTH} bytes"
        ));
    }
    let parsed = url::Url::parse(trimmed).map_err(|err| format!("invalid URL: {err}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(format!(
            "URL scheme '{}' is not allowed; only http and https are permitted",
            parsed.scheme()
        ));
    }
    let Some(host) = parsed.host() else {
        return Err(format!("{label} is missing a host"));
    };
    let port = parsed.port_or_known_default().unwrap_or(80);
    if !allow_private {
        match host {
            url::Host::Ipv4(v4) if is_ip_private_or_restricted(IpAddr::V4(v4)) => {
                return Err(format!(
                    "private or restricted IP address '{v4}' is refused (set {opt_in_env}=1 to opt in)"
                ));
            }
            url::Host::Ipv6(v6) if is_ip_private_or_restricted(IpAddr::V6(v6)) => {
                return Err(format!(
                    "private or restricted IPv6 address '{v6}' is refused (set {opt_in_env}=1 to opt in)"
                ));
            }
            url::Host::Domain(domain) => {
                let lower = domain.to_ascii_lowercase();
                if lower.is_empty() {
                    return Err(format!("{label} is missing a host"));
                }
                if is_blocked_private_hostname(&lower) {
                    return Err(format!(
                        "local or internal host '{domain}' is refused (set {opt_in_env}=1 to opt in)"
                    ));
                }
                if let Ok(ip) = lower.trim_matches(['[', ']']).parse::<IpAddr>() {
                    if is_ip_private_or_restricted(ip) {
                        return Err(format!(
                            "private or restricted IP address '{ip}' is refused (set {opt_in_env}=1 to opt in)"
                        ));
                    }
                }
                if let Some(checker) = dns_checker {
                    for ip in checker(&lower, port) {
                        if is_ip_private_or_restricted(ip) {
                            return Err(format!(
                                "host '{domain}' resolves to private or restricted IP {ip} (set {opt_in_env}=1 to opt in)"
                            ));
                        }
                    }
                }
            }
            _ => {}
        }
    }
    Ok(parsed)
}

pub fn validate_notification_url_with_resolver(
    raw_url: &str,
    allow_private: bool,
    dns_checker: Option<&DnsResolver>,
) -> std::result::Result<url::Url, String> {
    validate_outbound_url_with_resolver(
        raw_url,
        allow_private,
        dns_checker,
        "notification URL",
        ENV_ALLOW_PRIVATE_WEBHOOKS,
    )
}

pub fn validate_notification_url(
    raw_url: &str,
    allow_private: bool,
) -> std::result::Result<url::Url, String> {
    validate_notification_url_with_resolver(raw_url, allow_private, Some(&system_dns_resolver))
}

pub fn validate_telegram_bot_token(token: &str) -> std::result::Result<(), String> {
    let trimmed = token.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    if trimmed.len() > MAX_TOKEN_LENGTH {
        return Err("telegram bot_token is too long".to_string());
    }
    if !trimmed.chars().all(|c| {
        c.is_ascii_graphic() && !matches!(c, '/' | '?' | '#' | '@' | '\\' | '"' | '\'' | '<' | '>')
    }) {
        return Err("telegram bot_token contains invalid characters".to_string());
    }
    Ok(())
}

pub fn validate_settings_for_save(
    settings: &NotificationSettings,
    allow_private: bool,
) -> std::result::Result<(), String> {
    for (name, enabled, raw_url) in [
        (
            "webhook.url",
            settings.webhook.enabled,
            settings.webhook.url.trim(),
        ),
        ("bark.url", settings.bark.enabled, settings.bark.url.trim()),
    ] {
        if enabled && raw_url.is_empty() {
            let chan = name.split('.').next().unwrap_or(name);
            return Err(format!("{name} is required when {chan} channel is enabled"));
        }
        if !raw_url.is_empty() {
            validate_notification_url(raw_url, allow_private)
                .map_err(|err| format!("invalid {name}: {err}"))?;
        }
    }
    validate_telegram_bot_token(&settings.telegram.bot_token)?;
    if settings.telegram.chat_id.trim().len() > MAX_CHAT_ID_LENGTH {
        return Err("telegram.chat_id is too long".to_string());
    }
    if settings.telegram.enabled {
        if settings.telegram.bot_token.trim().is_empty() {
            return Err("telegram.bot_token is required when telegram is enabled".to_string());
        }
        if settings.telegram.chat_id.trim().is_empty() {
            return Err("telegram.chat_id is required when telegram is enabled".to_string());
        }
    }
    Ok(())
}

pub(crate) fn apply_secret_patch(
    obj: &serde_json::Map<String, Value>,
    key: &str,
    clear_key: &str,
    dst: &mut String,
) {
    if obj.get(clear_key).and_then(Value::as_bool).unwrap_or(false) {
        dst.clear();
    } else if let Some(val) = obj.get(key).and_then(Value::as_str).map(str::trim) {
        if !val.is_empty() && !is_masked_secret_placeholder(val) {
            *dst = val.to_string();
        }
    }
}

pub fn merge_notification_settings_update(
    existing: &NotificationSettings,
    patch: &Value,
    allow_private: bool,
) -> std::result::Result<NotificationSettings, String> {
    let obj = patch
        .as_object()
        .ok_or_else(|| "notification settings payload must be a JSON object".to_string())?;
    let mut next = existing.clone();
    if let Some(v) = obj.get("enabled").and_then(Value::as_bool) {
        next.enabled = v;
    }
    if let Some(v) = obj.get("cooldown_seconds").and_then(Value::as_u64) {
        next.cooldown_seconds = v.min(MAX_COOLDOWN_SECONDS);
    }
    if let Some(w) = obj.get("webhook").and_then(Value::as_object) {
        if let Some(v) = w.get("enabled").and_then(Value::as_bool) {
            next.webhook.enabled = v;
        }
        if let Some(v) = w.get("url").and_then(Value::as_str) {
            next.webhook.url = v.trim().to_string();
        }
        apply_secret_patch(w, "secret", "clear_secret", &mut next.webhook.secret);
    }
    if let Some(b) = obj.get("bark").and_then(Value::as_object) {
        if let Some(v) = b.get("enabled").and_then(Value::as_bool) {
            next.bark.enabled = v;
        }
        if let Some(v) = b.get("url").and_then(Value::as_str) {
            next.bark.url = v.trim().to_string();
        }
    }
    if let Some(t) = obj.get("telegram").and_then(Value::as_object) {
        if let Some(v) = t.get("enabled").and_then(Value::as_bool) {
            next.telegram.enabled = v;
        }
        if let Some(v) = t.get("chat_id").and_then(Value::as_str) {
            next.telegram.chat_id = v.trim().to_string();
        }
        apply_secret_patch(
            t,
            "bot_token",
            "clear_bot_token",
            &mut next.telegram.bot_token,
        );
    }
    if let Some(ev) = obj.get("events").and_then(Value::as_object) {
        for (k, slot) in [
            ("scan_done", &mut next.events.scan_done),
            ("backup_failed", &mut next.events.backup_failed),
            ("subscription_new", &mut next.events.subscription_new),
            ("manual_review", &mut next.events.manual_review),
            ("health_degraded", &mut next.events.health_degraded),
        ] {
            if let Some(v) = ev.get(k).and_then(Value::as_bool) {
                *slot = v;
            }
        }
    }
    validate_settings_for_save(&next, allow_private)?;
    Ok(next)
}

pub fn load_notification_settings(conn: &Connection) -> Result<NotificationSettings> {
    let mut parsed: NotificationSettings = load_json_setting(conn, KEY_NOTIFICATION_SETTINGS)?;
    parsed.cooldown_seconds = parsed.cooldown_seconds.min(MAX_COOLDOWN_SECONDS);
    Ok(parsed)
}

pub fn save_notification_settings(
    conn: &Connection,
    settings: &NotificationSettings,
) -> Result<()> {
    save_json_setting(conn, KEY_NOTIFICATION_SETTINGS, settings)
}

pub fn notification_redirect_policy(allow_private: bool) -> reqwest::redirect::Policy {
    notification_redirect_policy_with_resolver(allow_private, Some(Arc::new(system_dns_resolver)))
}

pub fn notification_redirect_policy_with_resolver(
    allow_private: bool,
    custom_dns: Option<ArcDnsResolver>,
) -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() >= NOTIFICATION_MAX_REDIRECTS {
            return attempt.error(anyhow!(
                "too many notification redirects (max {NOTIFICATION_MAX_REDIRECTS})"
            ));
        }
        let checker = custom_dns
            .as_ref()
            .map(|f| f.as_ref() as &dyn Fn(&str, u16) -> Vec<IpAddr>);
        match validate_notification_url_with_resolver(
            attempt.url().as_str(),
            allow_private,
            checker,
        ) {
            Ok(_) => attempt.follow(),
            Err(message) => attempt.error(anyhow!("notification redirect refused: {message}")),
        }
    })
}

/// Connect-time DNS resolver for `reqwest` that validates every hostname and resolved
/// IP (for both initial requests and redirect hops) against SSRF private-network rules,
/// eliminating DNS-rebinding TOCTOU windows and unpinned fallbacks.
pub(crate) struct SsrfDnsResolver {
    allow_private: bool,
    resolver: ArcDnsResolver,
}

impl SsrfDnsResolver {
    pub(crate) fn new(allow_private: bool) -> Self {
        Self {
            allow_private,
            resolver: Arc::new(system_dns_resolver),
        }
    }

    pub(crate) fn resolve_host_blocking(&self, host: &str) -> std::io::Result<Vec<SocketAddr>> {
        let lower = host.to_ascii_lowercase();
        if lower.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "outbound host is empty",
            ));
        }
        if !self.allow_private && is_blocked_private_hostname(&lower) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("local or internal host '{host}' is refused"),
            ));
        }
        if let Ok(ip) = lower.trim_matches(['[', ']']).parse::<IpAddr>() {
            if !self.allow_private && is_ip_private_or_restricted(ip) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!("private or restricted IP address '{ip}' is refused"),
                ));
            }
            return Ok(vec![SocketAddr::new(ip, 0)]);
        }
        let ips = (self.resolver)(&lower, 80);
        if ips.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AddrNotAvailable,
                format!("host '{host}' did not resolve to any IP address"),
            ));
        }
        if !self.allow_private {
            if let Some(bad) = ips
                .iter()
                .copied()
                .find(|ip| is_ip_private_or_restricted(*ip))
            {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!("host '{host}' resolves to private or restricted IP {bad}"),
                ));
            }
        }
        Ok(ips.into_iter().map(|ip| SocketAddr::new(ip, 0)).collect())
    }
}

impl reqwest::dns::Resolve for SsrfDnsResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_string();
        let allow_private = self.allow_private;
        let resolver = Arc::clone(&self.resolver);
        Box::pin(async move {
            let worker = SsrfDnsResolver {
                allow_private,
                resolver,
            };
            let addrs = tokio::task::spawn_blocking(move || worker.resolve_host_blocking(&host))
                .await
                .map_err(|err| -> Box<dyn std::error::Error + Send + Sync> { Box::new(err) })?
                .map_err(|err| -> Box<dyn std::error::Error + Send + Sync> { Box::new(err) })?;
            let iter: reqwest::dns::Addrs = Box::new(addrs.into_iter());
            Ok(iter)
        })
    }
}

pub(crate) fn build_pinned_http_client(
    parsed: &url::Url,
    allow_private: bool,
    connect_timeout: Duration,
    request_timeout: Duration,
    redirect_policy: reqwest::redirect::Policy,
) -> Result<reqwest::Client> {
    validate_outbound_url_with_resolver(
        parsed.as_str(),
        allow_private,
        None,
        "outbound URL",
        ENV_ALLOW_PRIVATE_WEBHOOKS,
    )
    .map_err(|err| anyhow!(err))?;
    Ok(reqwest::Client::builder()
        .connect_timeout(connect_timeout)
        .timeout(request_timeout)
        .redirect(redirect_policy)
        .dns_resolver(Arc::new(SsrfDnsResolver::new(allow_private)))
        .build()?)
}

async fn prepare_validated_client(
    raw_url: &str,
    allow_private: bool,
    channel: &str,
) -> Result<(url::Url, reqwest::Client)> {
    let url_str = raw_url.trim().to_string();
    let ch = channel.to_string();
    tokio::task::spawn_blocking(move || -> Result<(url::Url, reqwest::Client)> {
        let parsed =
            validate_notification_url(&url_str, allow_private).map_err(|err| anyhow!(err))?;
        let client = build_pinned_http_client(
            &parsed,
            allow_private,
            NOTIFICATION_CONNECT_TIMEOUT,
            NOTIFICATION_REQUEST_TIMEOUT,
            notification_redirect_policy(allow_private),
        )?;
        Ok((parsed, client))
    })
    .await
    .map_err(|err| anyhow!("{ch} client preparation failed: {err}"))?
}

#[derive(Clone, Default)]
pub struct NotificationDispatcher {
    cooldowns: Arc<Mutex<HashMap<String, Instant>>>,
    sent_total: Arc<AtomicU64>,
    failed_total: Arc<AtomicU64>,
    suppressed_total: Arc<AtomicU64>,
}

impl NotificationDispatcher {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn stats(&self) -> NotificationStats {
        NotificationStats {
            sent_total: self.sent_total.load(Ordering::Relaxed),
            failed_total: self.failed_total.load(Ordering::Relaxed),
            suppressed_total: self.suppressed_total.load(Ordering::Relaxed),
        }
    }

    pub fn allow_and_record_at(&self, dedup_key: &str, cooldown: Duration, now: Instant) -> bool {
        if cooldown.is_zero() {
            return true;
        }
        let mut map = self.cooldowns.lock().unwrap_or_else(|e| e.into_inner());
        if map
            .get(dedup_key)
            .is_some_and(|prev| now.saturating_duration_since(*prev) < cooldown)
        {
            self.suppressed_total.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        if map.len() >= COOLDOWN_MAP_MAX_ENTRIES {
            map.retain(|_, ts| now.saturating_duration_since(*ts) < cooldown);
            if map.len() >= COOLDOWN_MAP_MAX_ENTRIES {
                if let Some(oldest) = map.iter().min_by_key(|(_, ts)| *ts).map(|(k, _)| k.clone()) {
                    map.remove(&oldest);
                }
            }
        }
        map.insert(dedup_key.to_string(), now);
        true
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn dispatch_event(
        &self,
        settings: &NotificationSettings,
        event_bus: Option<&EventBus>,
        kind: NotificationEventKind,
        dedup_key: &str,
        title: &str,
        message: &str,
        details: Value,
    ) -> Value {
        if kind != NotificationEventKind::Test {
            if !settings.enabled || !settings.events.is_enabled(kind) {
                return json!({"ok": true, "skipped": "disabled", "event": kind.as_str()});
            }
            let key = format!("{}:{dedup_key}", kind.as_str());
            if !self.allow_and_record_at(
                &key,
                Duration::from_secs(settings.cooldown_seconds),
                Instant::now(),
            ) {
                return json!({"ok": true, "skipped": "cooldown", "event": kind.as_str()});
            }
        }
        let results = self
            .deliver_to_channels(
                settings,
                allow_private_webhooks_from_env(),
                None,
                kind,
                title,
                message,
                &details,
            )
            .await;
        let any_ok = results.iter().any(|r| r["ok"] == json!(true));
        let all_ok = !results.is_empty() && results.iter().all(|r| r["ok"] == json!(true));
        let summary = json!({
            "ok": all_ok || (results.is_empty() && kind != NotificationEventKind::Test),
            "delivered": any_ok,
            "event": kind.as_str(),
            "title": title,
            "message": message,
            "timestamp": now_unix_secs(),
            "results": results,
        });
        if let Some(bus) = event_bus {
            bus.publish_notification(summary.clone());
        }
        summary
    }

    pub async fn send_test(
        &self,
        settings: &NotificationSettings,
        event_bus: Option<&EventBus>,
        channel_filter: Option<&str>,
        title: &str,
        message: &str,
    ) -> Value {
        let results = self
            .deliver_to_channels(
                settings,
                allow_private_webhooks_from_env(),
                channel_filter,
                NotificationEventKind::Test,
                title,
                message,
                &json!({"test": true}),
            )
            .await;
        let all_ok = !results.is_empty() && results.iter().all(|r| r["ok"] == json!(true));
        let summary = json!({
            "ok": all_ok,
            "event": NotificationEventKind::Test.as_str(),
            "title": title,
            "message": message,
            "timestamp": now_unix_secs(),
            "results": results,
        });
        if let Some(bus) = event_bus {
            bus.publish_notification(summary.clone());
        }
        summary
    }

    #[allow(clippy::too_many_arguments)]
    async fn deliver_to_channels(
        &self,
        settings: &NotificationSettings,
        allow_private: bool,
        channel_filter: Option<&str>,
        kind: NotificationEventKind,
        title: &str,
        message: &str,
        details: &Value,
    ) -> Vec<Value> {
        let mut results = Vec::new();
        let filter = channel_filter
            .map(str::trim)
            .filter(|v| !v.is_empty() && !v.eq_ignore_ascii_case("all"));
        let want = |name: &str, enabled: bool| match filter {
            Some(target) => target.eq_ignore_ascii_case(name),
            None => enabled,
        };
        if want("webhook", settings.webhook.enabled) {
            let res = self
                .send_webhook(
                    &settings.webhook,
                    allow_private,
                    kind,
                    title,
                    message,
                    details,
                )
                .await;
            results.push(self.record_delivery("webhook", res));
        }
        if want("bark", settings.bark.enabled) {
            let res = self
                .send_bark(&settings.bark, allow_private, title, message)
                .await;
            results.push(self.record_delivery("bark", res));
        }
        if want("telegram", settings.telegram.enabled) {
            let res = self.send_telegram(&settings.telegram, title, message).await;
            results.push(self.record_delivery("telegram", res));
        }
        results
    }

    fn record_delivery(&self, channel: &str, outcome: Result<u16>) -> Value {
        match outcome {
            Ok(status) => {
                self.sent_total.fetch_add(1, Ordering::Relaxed);
                json!({"channel": channel, "ok": true, "status": status})
            }
            Err(err) => {
                self.failed_total.fetch_add(1, Ordering::Relaxed);
                json!({"channel": channel, "ok": false, "error": err.to_string()})
            }
        }
    }

    async fn send_webhook(
        &self,
        cfg: &WebhookChannelConfig,
        allow_private: bool,
        kind: NotificationEventKind,
        title: &str,
        message: &str,
        details: &Value,
    ) -> Result<u16> {
        let (parsed, client) = prepare_validated_client(&cfg.url, allow_private, "webhook").await?;
        let payload = serde_json::to_vec(&json!({
            "event": kind.as_str(),
            "title": title,
            "message": message,
            "timestamp": now_unix_secs(),
            "details": details,
        }))?;
        let mut req = client
            .post(parsed)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(reqwest::header::USER_AGENT, "gallery-notifications/1.0");
        let secret = cfg.secret.trim();
        if !secret.is_empty() {
            let sig = crate::netdisk::hmac_sha256_hex(secret.as_bytes(), &payload);
            req = req.header("x-gallery-signature-256", format!("sha256={sig}"));
        }
        let status = req.body(payload).send().await?.status();
        if !status.is_success() {
            return Err(anyhow!("webhook returned HTTP {}", status.as_u16()));
        }
        Ok(status.as_u16())
    }

    async fn send_bark(
        &self,
        cfg: &BarkChannelConfig,
        allow_private: bool,
        title: &str,
        message: &str,
    ) -> Result<u16> {
        let (parsed, client) = prepare_validated_client(&cfg.url, allow_private, "bark").await?;
        let payload =
            serde_json::to_vec(&json!({"title": title, "body": message, "group": "Gallery"}))?;
        let status = client
            .post(parsed)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(reqwest::header::USER_AGENT, "gallery-notifications/1.0")
            .body(payload)
            .send()
            .await?
            .status();
        if !status.is_success() {
            return Err(anyhow!("bark returned HTTP {}", status.as_u16()));
        }
        Ok(status.as_u16())
    }

    async fn send_telegram(
        &self,
        cfg: &TelegramChannelConfig,
        title: &str,
        message: &str,
    ) -> Result<u16> {
        let (token, chat_id) = (cfg.bot_token.trim(), cfg.chat_id.trim());
        if token.is_empty() || chat_id.is_empty() {
            return Err(anyhow!("telegram bot_token and chat_id must be configured"));
        }
        validate_telegram_bot_token(token).map_err(|err| anyhow!(err))?;
        let client = reqwest::Client::builder()
            .connect_timeout(NOTIFICATION_CONNECT_TIMEOUT)
            .timeout(NOTIFICATION_REQUEST_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let text = if title.trim().is_empty() {
            message.to_string()
        } else {
            format!("{title}\n{message}")
        };
        let payload = serde_json::to_vec(
            &json!({"chat_id": chat_id, "text": text, "disable_web_page_preview": true}),
        )?;
        let status = client
            .post(format!("https://api.telegram.org/bot{token}/sendMessage"))
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(payload)
            .send()
            .await
            .map_err(|_| anyhow!("telegram API request failed"))?
            .status();
        if !status.is_success() {
            return Err(anyhow!("telegram API returned HTTP {}", status.as_u16()));
        }
        Ok(status.as_u16())
    }
}

#[allow(clippy::too_many_arguments)]
pub fn spawn_background_notification(
    pool: Arc<crate::DbPool>,
    dispatcher: NotificationDispatcher,
    event_bus: EventBus,
    kind: NotificationEventKind,
    dedup_key: impl Into<String>,
    title: impl Into<String>,
    message: impl Into<String>,
    details: Value,
) {
    let (dedup_key, title, message) = (dedup_key.into(), title.into(), message.into());
    tokio::spawn(async move {
        let settings = tokio::task::spawn_blocking(move || -> Option<NotificationSettings> {
            let conn = pool.get().ok()?;
            load_notification_settings(&conn).ok()
        })
        .await
        .ok()
        .flatten();
        let Some(settings) = settings else { return };
        if !settings.enabled || !settings.events.is_enabled(kind) {
            return;
        }
        let _ = dispatcher
            .dispatch_event(
                &settings,
                Some(&event_bus),
                kind,
                &dedup_key,
                &title,
                &message,
                details,
            )
            .await;
    });
}
