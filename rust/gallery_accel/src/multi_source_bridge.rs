//! Multi-source external subscription bridges (`kemono_mirror`, RSS 2.0, Atom 1.0)
//! and native Rust `aria2` JSON-RPC 2.0 client.

use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::{anyhow, Result};
use chrono::Utc;
use regex::Regex;
use reqwest::header::CONTENT_TYPE;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use url::Url;

use crate::db::DbPool;
use crate::ingest_clipper::{ensure_bridge_tables, sha256_hex, table_exists, BridgeClientError};
use crate::notifications::{
    is_ip_private_or_restricted, is_masked_secret_placeholder, SsrfDnsResolver,
};
use crate::pawchive::{
    load_json_setting, query_vec, save_json_setting, system_dns_resolver, truncate_chars,
    with_pool_blocking,
};
use crate::remote_backup::redact_secrets_from_text;

pub const KEY_ARIA2_SETTINGS: &str = "aria2_settings_v1";
pub const ENV_ALLOW_PRIVATE_BRIDGES: &str = "GALLERY_ALLOW_PRIVATE_BRIDGES";

const MASKED_PLACEHOLDER: &str = "********";
const MAX_URL_LENGTH: usize = 2048;
const MAX_FEED_BODY_BYTES: usize = 8 * 1024 * 1024;
const MAX_FEED_ITEMS: usize = 200;
const MAX_AUTO_DISPATCH_PER_POLL: usize = 50;
const BRIDGE_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const BRIDGE_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const BRIDGE_MAX_REDIRECTS: usize = 3;
const BRIDGE_USER_AGENT: &str = "gallery-bridge/1.1 (https://github.com/h-void/gallery)";

pub type DnsResolver = dyn Fn(&str, u16) -> Vec<IpAddr>;

pub fn allow_private_bridges_from_env() -> bool {
    matches!(
        std::env::var(ENV_ALLOW_PRIVATE_BRIDGES)
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "1" | "true" | "yes" | "on"
    )
}

fn is_blocked_private_hostname(host_lower: &str) -> bool {
    let bare = host_lower.trim_end_matches('.');
    bare == "localhost"
        || bare.ends_with(".localhost")
        || bare.ends_with(".local")
        || bare.ends_with(".internal")
        || bare == "metadata.google.internal"
}

/// Validate an outbound bridge URL against SSRF policy (http/https only, no userinfo, no private/internal targets unless allowed).
pub fn validate_outbound_url_with_resolver(
    raw_url: &str,
    allow_private: bool,
    dns_checker: Option<&DnsResolver>,
) -> std::result::Result<Url, String> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return Err("URL must not be empty".to_string());
    }
    if trimmed.len() > MAX_URL_LENGTH {
        return Err(format!(
            "URL exceeds maximum length of {MAX_URL_LENGTH} bytes"
        ));
    }
    let parsed = Url::parse(trimmed).map_err(|err| format!("invalid URL: {err}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(format!(
            "URL scheme '{}' is not allowed; only http and https are permitted",
            parsed.scheme()
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("URL must not contain embedded credentials".to_string());
    }
    let Some(host) = parsed.host() else {
        return Err("URL is missing a host".to_string());
    };
    let port = parsed.port_or_known_default().unwrap_or(80);
    if !allow_private {
        match host {
            url::Host::Ipv4(v4) if is_ip_private_or_restricted(IpAddr::V4(v4)) => {
                return Err(format!(
                    "private or restricted IP address '{v4}' is refused"
                ));
            }
            url::Host::Ipv6(v6) if is_ip_private_or_restricted(IpAddr::V6(v6)) => {
                return Err(format!(
                    "private or restricted IPv6 address '{v6}' is refused"
                ));
            }
            url::Host::Domain(domain) => {
                let lower = domain.to_ascii_lowercase();
                if lower.is_empty() {
                    return Err("URL is missing a host".to_string());
                }
                if is_blocked_private_hostname(&lower) {
                    return Err(format!("local or internal host '{domain}' is refused"));
                }
                if let Ok(ip) = lower.trim_matches(['[', ']']).parse::<IpAddr>() {
                    if is_ip_private_or_restricted(ip) {
                        return Err(format!(
                            "private or restricted IP address '{ip}' is refused"
                        ));
                    }
                }
                if let Some(checker) = dns_checker {
                    for ip in checker(&lower, port) {
                        if is_ip_private_or_restricted(ip) {
                            return Err(format!(
                                "host '{domain}' resolves to private or restricted IP {ip}"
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

pub fn validate_outbound_url(
    raw_url: &str,
    allow_private: bool,
) -> std::result::Result<Url, String> {
    validate_outbound_url_with_resolver(raw_url, allow_private, Some(&system_dns_resolver))
}

/// Build an SSRF-hardened `reqwest::Client` with connect-time DNS validation/pinning
/// across both initial requests and redirect hops.
pub fn build_ssrf_http_client(
    parsed_url: &Url,
    allow_private: bool,
    timeout: Duration,
) -> Result<reqwest::Client> {
    validate_outbound_url_with_resolver(parsed_url.as_str(), allow_private, None)
        .map_err(|err| anyhow!(err))?;
    let redirect_policy = reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() >= BRIDGE_MAX_REDIRECTS {
            return attempt.error(anyhow!(
                "too many outbound redirects (max {BRIDGE_MAX_REDIRECTS})"
            ));
        }
        match validate_outbound_url_with_resolver(attempt.url().as_str(), allow_private, None) {
            Ok(_) => attempt.follow(),
            Err(message) => attempt.error(anyhow!("outbound redirect refused: {message}")),
        }
    });
    Ok(reqwest::Client::builder()
        .user_agent(BRIDGE_USER_AGENT)
        .connect_timeout(BRIDGE_CONNECT_TIMEOUT)
        .timeout(timeout)
        .redirect(redirect_policy)
        .dns_resolver(Arc::new(SsrfDnsResolver::new(allow_private)))
        .build()?)
}

async fn read_bounded_response_text(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> Result<String> {
    let mut buf = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(anyhow!(BridgeClientError::bad_gateway(format!(
                "upstream feed response exceeds {max_bytes} byte limit"
            ))));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

// ---------------------------------------------------------------------------
// Subscription Sources & Providers
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubscriptionKind {
    KemonoMirror,
    Rss,
    Atom,
}

impl SubscriptionKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::KemonoMirror => "kemono_mirror",
            Self::Rss => "rss",
            Self::Atom => "atom",
        }
    }

    pub fn parse(raw: &str) -> std::result::Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "kemono_mirror" | "kemono" => Ok(Self::KemonoMirror),
            "rss" | "rss2" => Ok(Self::Rss),
            "atom" | "atom1" => Ok(Self::Atom),
            other => Err(format!(
                "unsupported source kind '{other}'; expected one of kemono_mirror, rss, atom"
            )),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExternalSubscriptionSource {
    pub id: i64,
    pub kind: String,
    pub name: String,
    pub base_url: String,
    pub feed_url: String,
    pub artist_id: Option<i64>,
    pub enabled: bool,
    pub auto_dispatch_aria2: bool,
    pub last_checked_at: Option<String>,
    pub last_item_guid: Option<String>,
    pub last_error: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SubscriptionFeedItem {
    pub guid: String,
    pub title: String,
    pub link: String,
    pub published_at: String,
    pub author: String,
    pub summary: String,
    pub media_urls: Vec<String>,
    pub is_new: bool,
}

pub trait SubscriptionProvider: Send + Sync {
    fn kind(&self) -> SubscriptionKind;
    fn resolve_feed_url(&self, source: &ExternalSubscriptionSource) -> Result<String>;
    fn parse_feed(
        &self,
        source: &ExternalSubscriptionSource,
        body: &str,
    ) -> Result<Vec<SubscriptionFeedItem>>;
}

pub struct KemonoMirrorProvider;
pub struct RssProvider;
pub struct AtomProvider;

pub fn provider_for_kind(kind: SubscriptionKind) -> Box<dyn SubscriptionProvider> {
    match kind {
        SubscriptionKind::KemonoMirror => Box::new(KemonoMirrorProvider),
        SubscriptionKind::Rss => Box::new(RssProvider),
        SubscriptionKind::Atom => Box::new(AtomProvider),
    }
}

fn resolve_url_against_base(base_url: &str, target: &str) -> Option<String> {
    let trimmed = target.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        return Url::parse(trimmed).ok().map(|u| u.to_string());
    }
    Url::parse(base_url.trim())
        .ok()?
        .join(trimmed)
        .ok()
        .filter(|u| matches!(u.scheme(), "http" | "https"))
        .map(|u| u.to_string())
}

fn resolve_kemono_media_url(base_url: &str, path_or_url: &str) -> Option<String> {
    let trimmed = path_or_url.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        return Url::parse(trimmed).ok().map(|u| u.to_string());
    }
    let base = base_url.trim().trim_end_matches('/');
    if base.is_empty() {
        return None;
    }
    let candidate = if trimmed.starts_with("/data/") {
        format!("{base}{trimmed}")
    } else if trimmed.starts_with('/') {
        format!("{base}/data{trimmed}")
    } else {
        format!("{base}/data/{trimmed}")
    };
    Url::parse(&candidate)
        .ok()
        .filter(|u| matches!(u.scheme(), "http" | "https"))
        .map(|u| u.to_string())
}

impl SubscriptionProvider for KemonoMirrorProvider {
    fn kind(&self) -> SubscriptionKind {
        SubscriptionKind::KemonoMirror
    }

    fn resolve_feed_url(&self, source: &ExternalSubscriptionSource) -> Result<String> {
        let feed = source.feed_url.trim();
        if feed.starts_with("http://") || feed.starts_with("https://") {
            return Ok(feed.to_string());
        }
        let base = source.base_url.trim();
        if base.is_empty() {
            return Err(anyhow!(BridgeClientError::bad_request(
                "kemono_mirror requires either a full feed_url or a valid base_url"
            )));
        }
        resolve_url_against_base(base, feed).ok_or_else(|| {
            anyhow!(BridgeClientError::bad_request(
                "failed to resolve kemono_mirror feed_url against base_url"
            ))
        })
    }

    fn parse_feed(
        &self,
        source: &ExternalSubscriptionSource,
        body: &str,
    ) -> Result<Vec<SubscriptionFeedItem>> {
        let parsed: Value = serde_json::from_str(body).map_err(|e| {
            anyhow!(BridgeClientError::bad_gateway(format!(
                "invalid Kemono mirror JSON: {e}"
            )))
        })?;
        let posts = parsed
            .as_array()
            .or_else(|| parsed.get("posts").and_then(Value::as_array))
            .or_else(|| parsed.get("items").and_then(Value::as_array))
            .ok_or_else(|| {
                anyhow!(BridgeClientError::bad_gateway(
                    "Kemono mirror response did not contain a posts array"
                ))
            })?;

        let effective_base = if !source.base_url.trim().is_empty() {
            source.base_url.trim().trim_end_matches('/').to_string()
        } else if let Ok(url) = Url::parse(source.feed_url.trim()) {
            match url.port() {
                Some(port) => format!(
                    "{}://{}:{port}",
                    url.scheme(),
                    url.host_str().unwrap_or_default()
                ),
                None => format!("{}://{}", url.scheme(), url.host_str().unwrap_or_default()),
            }
        } else {
            String::new()
        };

        let mut items = Vec::with_capacity(posts.len().min(MAX_FEED_ITEMS));
        for post in posts.iter().take(MAX_FEED_ITEMS) {
            let Some(obj) = post.as_object() else {
                continue;
            };
            let id = json_scalar_string(obj.get("id"));
            let service = json_scalar_string(obj.get("service"));
            let user = json_scalar_string(obj.get("user"));
            let title = json_scalar_string(obj.get("title"));
            let published = obj
                .get("published")
                .or_else(|| obj.get("added"))
                .or_else(|| obj.get("edited"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let summary = obj
                .get("substring")
                .or_else(|| obj.get("content"))
                .and_then(Value::as_str)
                .map(|s| truncate_chars(&strip_html_tags(s), 280))
                .unwrap_or_default();
            let link = if !effective_base.is_empty()
                && !service.is_empty()
                && !user.is_empty()
                && !id.is_empty()
            {
                format!("{effective_base}/{service}/user/{user}/post/{id}")
            } else {
                json_scalar_string(obj.get("url"))
            };

            let mut media_urls = Vec::new();
            let mut seen_media = HashSet::new();
            let file_iter = obj.get("file").into_iter();
            let att_iter = obj
                .get("attachments")
                .and_then(Value::as_array)
                .into_iter()
                .flatten();
            for entry in file_iter.chain(att_iter) {
                if let Some(u) = entry
                    .get("path")
                    .and_then(Value::as_str)
                    .and_then(|p| resolve_kemono_media_url(&effective_base, p))
                {
                    if seen_media.insert(u.clone()) {
                        media_urls.push(u);
                    }
                }
            }

            let guid = if !id.is_empty() {
                if !service.is_empty() && !user.is_empty() {
                    format!("{service}:{user}:{id}")
                } else {
                    id
                }
            } else if !link.is_empty() {
                link.clone()
            } else {
                sha256_hex(format!("{title}|{published}").as_bytes())
            };

            items.push(SubscriptionFeedItem {
                guid,
                title,
                link,
                published_at: published,
                author: user,
                summary,
                media_urls,
                is_new: false,
            });
        }
        Ok(items)
    }
}

fn json_scalar_string(val: Option<&Value>) -> String {
    match val {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

// ---------------------------------------------------------------------------
// Safe RSS 2.0 / Atom 1.0 XML Parser (DTD/ENTITY stripped against XXE)
// ---------------------------------------------------------------------------

fn strip_doctype_and_comments(xml: &str) -> String {
    static COMMENT_RE: OnceLock<Regex> = OnceLock::new();
    static DOCTYPE_RE: OnceLock<Regex> = OnceLock::new();
    static ENTITY_RE: OnceLock<Regex> = OnceLock::new();
    let s1 = COMMENT_RE
        .get_or_init(|| Regex::new(r"(?s)<!--.*?-->").unwrap())
        .replace_all(xml, "");
    let s2 = DOCTYPE_RE
        .get_or_init(|| Regex::new(r"(?is)<!DOCTYPE\b[^>]*(\[.*?\])?\s*>").unwrap())
        .replace_all(&s1, "");
    ENTITY_RE
        .get_or_init(|| Regex::new(r"(?is)<!ENTITY\b[^>]*>").unwrap())
        .replace_all(&s2, "")
        .into_owned()
}

pub fn decode_xml_entities(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'&' {
            if let Some(rel_end) = raw[i..].find(';').filter(|&e| e > 1 && e <= 12) {
                let entity = &raw[i + 1..i + rel_end];
                let rep = match entity {
                    "amp" => Some("&".to_string()),
                    "lt" => Some("<".to_string()),
                    "gt" => Some(">".to_string()),
                    "quot" => Some("\"".to_string()),
                    "apos" => Some("'".to_string()),
                    _ if entity.starts_with('#') => {
                        let code = if let Some(hex) = entity
                            .strip_prefix("#x")
                            .or_else(|| entity.strip_prefix("#X"))
                        {
                            u32::from_str_radix(hex, 16).ok()
                        } else {
                            entity[1..].parse::<u32>().ok()
                        };
                        code.and_then(char::from_u32).map(|c| c.to_string())
                    }
                    _ => None,
                };
                if let Some(rep) = rep {
                    out.push_str(&rep);
                    i += rel_end + 1;
                    continue;
                }
            }
        }
        let Some(ch) = raw[i..].chars().next() else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn unwrap_cdata_and_decode(raw: &str) -> String {
    static CDATA_RE: OnceLock<Regex> = OnceLock::new();
    let re = CDATA_RE.get_or_init(|| Regex::new(r"(?s)<!\[CDATA\[(.*?)\]\]>").unwrap());
    let mut out = String::with_capacity(raw.len());
    let mut last = 0usize;
    for caps in re.captures_iter(raw) {
        let Some(m) = caps.get(0) else {
            continue;
        };
        out.push_str(&decode_xml_entities(&raw[last..m.start()]));
        if let Some(inner) = caps.get(1) {
            out.push_str(inner.as_str());
        }
        last = m.end();
    }
    out.push_str(&decode_xml_entities(&raw[last..]));
    out.trim().to_string()
}

fn strip_html_tags(input: &str) -> String {
    static TAG_RE: OnceLock<Regex> = OnceLock::new();
    let stripped = TAG_RE
        .get_or_init(|| Regex::new(r"(?s)<[^>]+>").unwrap())
        .replace_all(input, " ");
    stripped.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn find_open_tag_after_name(lower: &str, mut pos: usize, needle: &str) -> Option<usize> {
    while let Some(rel) = lower[pos..].find(needle) {
        let after_name = pos + rel + needle.len();
        if matches!(
            lower.as_bytes().get(after_name).copied(),
            Some(b'>' | b' ' | b'\t' | b'\r' | b'\n' | b'/')
        ) {
            return Some(after_name);
        }
        pos = after_name;
    }
    None
}

fn extract_tag_blocks<'a>(xml: &'a str, tag: &str) -> Vec<&'a str> {
    let mut blocks = Vec::new();
    let lower = xml.to_ascii_lowercase();
    let open_lower = format!("<{}", tag.to_ascii_lowercase());
    let close_lower = format!("</{}>", tag.to_ascii_lowercase());
    let mut pos = 0usize;
    while let Some(after_name) = find_open_tag_after_name(&lower, pos, &open_lower) {
        let Some(rel_open_end) = xml[after_name..].find('>') else {
            break;
        };
        let open_end = after_name + rel_open_end;
        if xml.as_bytes().get(open_end.saturating_sub(1)) == Some(&b'/') {
            pos = open_end + 1;
            continue;
        }
        let content_start = open_end + 1;
        let Some(rel_close) = lower[content_start..].find(&close_lower) else {
            break;
        };
        blocks.push(&xml[content_start..content_start + rel_close]);
        pos = content_start + rel_close + close_lower.len();
        if blocks.len() >= MAX_FEED_ITEMS {
            break;
        }
    }
    blocks
}

fn extract_first_tag_text(block: &str, tag_names: &[&str]) -> String {
    for tag in tag_names {
        if let Some(first) = extract_tag_blocks(block, tag).first() {
            let text = unwrap_cdata_and_decode(first);
            if !text.is_empty() {
                return text;
            }
        }
    }
    String::new()
}

fn parse_xml_attributes(tag_inner: &str) -> HashMap<String, String> {
    static ATTR_RE: OnceLock<Regex> = OnceLock::new();
    let re = ATTR_RE.get_or_init(|| {
        Regex::new(r#"([A-Za-z_][A-Za-z0-9_:\-]*)\s*=\s*(?:"([^"]*)"|'([^']*)')"#).unwrap()
    });
    re.captures_iter(tag_inner)
        .map(|caps| {
            let val = caps
                .get(2)
                .or_else(|| caps.get(3))
                .map(|m| decode_xml_entities(m.as_str()))
                .unwrap_or_default();
            (caps[1].to_ascii_lowercase(), val)
        })
        .collect()
}

fn extract_open_tags_with_attrs(block: &str, tag_name: &str) -> Vec<HashMap<String, String>> {
    let mut out = Vec::new();
    let lower = block.to_ascii_lowercase();
    let needle = format!("<{}", tag_name.to_ascii_lowercase());
    let mut pos = 0usize;
    while let Some(after_name) = find_open_tag_after_name(&lower, pos, &needle) {
        let Some(rel_end) = block[after_name..].find('>') else {
            break;
        };
        out.push(parse_xml_attributes(
            &block[after_name..after_name + rel_end],
        ));
        pos = after_name + rel_end + 1;
    }
    out
}

fn extract_img_srcs_from_html(html: &str, base_url: &str) -> Vec<String> {
    static IMG_RE: OnceLock<Regex> = OnceLock::new();
    let re = IMG_RE.get_or_init(|| {
        Regex::new(r#"(?i)<img\b[^>]*\bsrc\s*=\s*(?:"([^"]+)"|'([^']+)')"#).unwrap()
    });
    re.captures_iter(html)
        .filter_map(|caps| caps.get(1).or_else(|| caps.get(2)).map(|m| m.as_str()))
        .filter_map(|raw| resolve_url_against_base(base_url, &decode_xml_entities(raw)))
        .collect()
}

fn push_unique_http_url(out: &mut Vec<String>, seen: &mut HashSet<String>, base: &str, raw: &str) {
    if let Some(resolved) = resolve_url_against_base(base, raw) {
        if seen.insert(resolved.clone()) {
            out.push(resolved);
        }
    }
}

fn collect_xml_media_urls(
    block: &str,
    base_url: &str,
    url_tags: &[&str],
    html_sources: &[&str],
    media_urls: &mut Vec<String>,
    seen: &mut HashSet<String>,
) {
    for tag in url_tags {
        for attrs in extract_open_tags_with_attrs(block, tag) {
            if let Some(url) = attrs.get("url") {
                push_unique_http_url(media_urls, seen, base_url, url);
            }
        }
    }
    for html in html_sources {
        for img in extract_img_srcs_from_html(html, base_url) {
            if seen.insert(img.clone()) {
                media_urls.push(img);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn build_xml_feed_item(
    raw_id: String,
    title: String,
    link: String,
    published_at: String,
    author: String,
    primary_html: &str,
    fallback_html: &str,
    media_urls: Vec<String>,
) -> SubscriptionFeedItem {
    let guid = if !raw_id.is_empty() {
        raw_id
    } else if !link.is_empty() {
        link.clone()
    } else {
        sha256_hex(format!("{title}|{published_at}").as_bytes())
    };
    let summary = truncate_chars(
        &strip_html_tags(if !primary_html.is_empty() {
            primary_html
        } else {
            fallback_html
        }),
        280,
    );
    SubscriptionFeedItem {
        guid,
        title,
        link,
        published_at,
        author,
        summary,
        media_urls,
        is_new: false,
    }
}

pub fn parse_rss_xml(xml: &str, base_url: &str) -> Result<Vec<SubscriptionFeedItem>> {
    let clean = strip_doctype_and_comments(xml);
    let blocks = extract_tag_blocks(&clean, "item");
    if blocks.is_empty()
        && !clean.to_ascii_lowercase().contains("<rss")
        && !clean.to_ascii_lowercase().contains("<channel")
    {
        return Err(anyhow!(BridgeClientError::bad_gateway(
            "document does not appear to be a valid RSS 2.0 feed"
        )));
    }
    let mut items = Vec::with_capacity(blocks.len());
    for block in blocks {
        let title = extract_first_tag_text(block, &["title"]);
        let link = extract_first_tag_text(block, &["link"]);
        let raw_guid = extract_first_tag_text(block, &["guid"]);
        let published_at = extract_first_tag_text(block, &["pubDate", "dc:date", "date"]);
        let author = extract_first_tag_text(block, &["dc:creator", "author"]);
        let description_html = extract_first_tag_text(block, &["description"]);
        let content_html = extract_first_tag_text(block, &["content:encoded"]);

        let (mut media_urls, mut seen) = (Vec::new(), HashSet::new());
        collect_xml_media_urls(
            block,
            base_url,
            &["enclosure", "media:content", "media:thumbnail"],
            &[&content_html, &description_html],
            &mut media_urls,
            &mut seen,
        );
        let resolved_link = resolve_url_against_base(base_url, &link).unwrap_or(link);
        items.push(build_xml_feed_item(
            raw_guid,
            title,
            resolved_link,
            published_at,
            author,
            &description_html,
            &content_html,
            media_urls,
        ));
    }
    Ok(items)
}

pub fn parse_atom_xml(xml: &str, base_url: &str) -> Result<Vec<SubscriptionFeedItem>> {
    let clean = strip_doctype_and_comments(xml);
    let blocks = extract_tag_blocks(&clean, "entry");
    if blocks.is_empty() && !clean.to_ascii_lowercase().contains("<feed") {
        return Err(anyhow!(BridgeClientError::bad_gateway(
            "document does not appear to be a valid Atom 1.0 feed"
        )));
    }
    let mut items = Vec::with_capacity(blocks.len());
    for block in blocks {
        let title = extract_first_tag_text(block, &["title"]);
        let raw_id = extract_first_tag_text(block, &["id"]);
        let published_at = extract_first_tag_text(block, &["published", "updated"]);
        let author = extract_tag_blocks(block, "author")
            .first()
            .map(|a| extract_first_tag_text(a, &["name"]))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| extract_first_tag_text(block, &["author", "dc:creator"]));
        let summary_html = extract_first_tag_text(block, &["summary"]);
        let content_html = extract_first_tag_text(block, &["content"]);

        let (mut link, mut fallback_link) = (String::new(), String::new());
        let (mut media_urls, mut seen) = (Vec::new(), HashSet::new());
        for attrs in extract_open_tags_with_attrs(block, "link") {
            let href = attrs.get("href").map(String::as_str).unwrap_or("");
            if href.is_empty() {
                continue;
            }
            let rel = attrs
                .get("rel")
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_else(|| "alternate".to_string());
            if rel == "enclosure" {
                push_unique_http_url(&mut media_urls, &mut seen, base_url, href);
            } else if rel == "alternate" && link.is_empty() {
                link = resolve_url_against_base(base_url, href).unwrap_or_else(|| href.to_string());
            } else if fallback_link.is_empty() {
                fallback_link =
                    resolve_url_against_base(base_url, href).unwrap_or_else(|| href.to_string());
            }
        }
        if link.is_empty() {
            link = fallback_link;
        }
        collect_xml_media_urls(
            block,
            base_url,
            &["media:content", "media:thumbnail"],
            &[&content_html, &summary_html],
            &mut media_urls,
            &mut seen,
        );
        items.push(build_xml_feed_item(
            raw_id,
            title,
            link,
            published_at,
            author,
            &summary_html,
            &content_html,
            media_urls,
        ));
    }
    Ok(items)
}

fn feed_base_url(source: &ExternalSubscriptionSource) -> &str {
    if !source.base_url.trim().is_empty() {
        &source.base_url
    } else {
        &source.feed_url
    }
}

impl SubscriptionProvider for RssProvider {
    fn kind(&self) -> SubscriptionKind {
        SubscriptionKind::Rss
    }
    fn resolve_feed_url(&self, source: &ExternalSubscriptionSource) -> Result<String> {
        Ok(source.feed_url.trim().to_string())
    }
    fn parse_feed(
        &self,
        source: &ExternalSubscriptionSource,
        body: &str,
    ) -> Result<Vec<SubscriptionFeedItem>> {
        parse_rss_xml(body, feed_base_url(source))
    }
}

impl SubscriptionProvider for AtomProvider {
    fn kind(&self) -> SubscriptionKind {
        SubscriptionKind::Atom
    }
    fn resolve_feed_url(&self, source: &ExternalSubscriptionSource) -> Result<String> {
        Ok(source.feed_url.trim().to_string())
    }
    fn parse_feed(
        &self,
        source: &ExternalSubscriptionSource,
        body: &str,
    ) -> Result<Vec<SubscriptionFeedItem>> {
        parse_atom_xml(body, feed_base_url(source))
    }
}

pub fn mark_new_items(items: &mut [SubscriptionFeedItem], last_item_guid: Option<&str>) -> usize {
    let last_seen = last_item_guid.map(str::trim).filter(|s| !s.is_empty());
    let mut new_count = 0usize;
    let mut reached_seen = false;
    for item in items.iter_mut() {
        if last_seen.is_some_and(|prev| item.guid == prev) {
            reached_seen = true;
        }
        item.is_new = !reached_seen;
        if item.is_new {
            new_count += 1;
        }
    }
    new_count
}

// ---------------------------------------------------------------------------
// CRUD for `external_subscription_sources`
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
pub struct CreateSubscriptionSourceInput {
    pub kind: String,
    pub name: String,
    #[serde(default)]
    pub base_url: String,
    pub feed_url: String,
    #[serde(default)]
    pub artist_id: Option<i64>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub auto_dispatch_aria2: bool,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
pub struct UpdateSubscriptionSourceInput {
    pub kind: Option<String>,
    pub name: Option<String>,
    pub base_url: Option<String>,
    pub feed_url: Option<String>,
    pub artist_id: Option<Option<i64>>,
    pub enabled: Option<bool>,
    pub auto_dispatch_aria2: Option<bool>,
}

fn default_true() -> bool {
    true
}

const SOURCE_SELECT_SQL: &str = "SELECT id, kind, name, base_url, feed_url, artist_id, enabled, \
     auto_dispatch_aria2, last_checked_at, last_item_guid, last_error, created_at, updated_at \
     FROM external_subscription_sources";

fn row_to_source(row: &rusqlite::Row<'_>) -> rusqlite::Result<ExternalSubscriptionSource> {
    Ok(ExternalSubscriptionSource {
        id: row.get(0)?,
        kind: row.get(1)?,
        name: row.get(2)?,
        base_url: row.get(3)?,
        feed_url: row.get(4)?,
        artist_id: row.get(5)?,
        enabled: row.get::<_, i64>(6)? != 0,
        auto_dispatch_aria2: row.get::<_, i64>(7)? != 0,
        last_checked_at: row.get(8)?,
        last_item_guid: row.get(9)?,
        last_error: row.get(10)?,
        created_at: row.get(11)?,
        updated_at: row.get(12)?,
    })
}

fn validate_source_fields(
    conn: &Connection,
    kind_raw: &str,
    name_raw: &str,
    base_url_raw: &str,
    feed_url_raw: &str,
    artist_id: Option<i64>,
    allow_private: bool,
) -> Result<(SubscriptionKind, String, String, String)> {
    let kind = SubscriptionKind::parse(kind_raw).map_err(BridgeClientError::bad_request)?;
    let name = name_raw.trim();
    if name.is_empty() {
        return Err(anyhow!(BridgeClientError::bad_request(
            "source name must not be empty"
        )));
    }
    if name.chars().count() > 160 {
        return Err(anyhow!(BridgeClientError::bad_request(
            "source name exceeds 160 characters"
        )));
    }
    let base_url = base_url_raw.trim();
    if !base_url.is_empty() {
        validate_outbound_url(base_url, allow_private)
            .map_err(|e| BridgeClientError::bad_request(format!("invalid base_url: {e}")))?;
    }
    let feed_url = feed_url_raw.trim();
    if feed_url.is_empty() {
        return Err(anyhow!(BridgeClientError::bad_request(
            "feed_url must not be empty"
        )));
    }
    let effective_feed = if kind == SubscriptionKind::KemonoMirror
        && !feed_url.starts_with("http://")
        && !feed_url.starts_with("https://")
    {
        if base_url.is_empty() {
            return Err(anyhow!(BridgeClientError::bad_request(
                "relative feed_url for kemono_mirror requires base_url"
            )));
        }
        resolve_url_against_base(base_url, feed_url).ok_or_else(|| {
            anyhow!(BridgeClientError::bad_request(
                "invalid relative feed_url for kemono_mirror"
            ))
        })?
    } else {
        feed_url.to_string()
    };
    validate_outbound_url(&effective_feed, allow_private)
        .map_err(|e| BridgeClientError::bad_request(format!("invalid feed_url: {e}")))?;

    if let Some(aid) = artist_id {
        if aid <= 0 {
            return Err(anyhow!(BridgeClientError::bad_request(
                "artist_id must be positive"
            )));
        }
        if table_exists(conn, "artists") {
            let exists: i64 = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM artists WHERE id = ?1 AND missing = 0)",
                params![aid],
                |r| r.get(0),
            )?;
            if exists == 0 {
                return Err(anyhow!(BridgeClientError::not_found("artist not found")));
            }
        }
    }
    Ok((
        kind,
        name.to_string(),
        base_url.trim_end_matches('/').to_string(),
        feed_url.to_string(),
    ))
}

pub fn list_subscription_sources(conn: &Connection) -> Result<Vec<ExternalSubscriptionSource>> {
    if !table_exists(conn, "external_subscription_sources") {
        return Ok(Vec::new());
    }
    query_vec(
        conn,
        &format!("{SOURCE_SELECT_SQL} ORDER BY id ASC"),
        [],
        row_to_source,
    )
}

pub fn get_subscription_source(
    conn: &Connection,
    id: i64,
) -> Result<Option<ExternalSubscriptionSource>> {
    if !table_exists(conn, "external_subscription_sources") {
        return Ok(None);
    }
    conn.query_row(
        &format!("{SOURCE_SELECT_SQL} WHERE id = ?1"),
        params![id],
        row_to_source,
    )
    .optional()
    .map_err(Into::into)
}

pub fn create_subscription_source(
    conn: &Connection,
    input: &CreateSubscriptionSourceInput,
) -> Result<ExternalSubscriptionSource> {
    create_subscription_source_with_policy(conn, input, allow_private_bridges_from_env())
}

pub fn create_subscription_source_with_policy(
    conn: &Connection,
    input: &CreateSubscriptionSourceInput,
    allow_private: bool,
) -> Result<ExternalSubscriptionSource> {
    ensure_bridge_tables(conn)?;
    let (kind, name, base_url, feed_url) = validate_source_fields(
        conn,
        &input.kind,
        &input.name,
        &input.base_url,
        &input.feed_url,
        input.artist_id,
        allow_private,
    )?;
    let now = Utc::now().to_rfc3339();
    conn.execute(
        "INSERT INTO external_subscription_sources (
            kind, name, base_url, feed_url, artist_id, enabled, auto_dispatch_aria2, created_at, updated_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8)",
        params![
            kind.as_str(),
            name,
            base_url,
            feed_url,
            input.artist_id,
            i64::from(input.enabled),
            i64::from(input.auto_dispatch_aria2),
            now,
        ],
    )?;
    get_subscription_source(conn, conn.last_insert_rowid())?
        .ok_or_else(|| anyhow!("subscription source disappeared after insert"))
}

pub fn update_subscription_source(
    conn: &Connection,
    id: i64,
    patch: &UpdateSubscriptionSourceInput,
) -> Result<ExternalSubscriptionSource> {
    update_subscription_source_with_policy(conn, id, patch, allow_private_bridges_from_env())
}

pub fn update_subscription_source_with_policy(
    conn: &Connection,
    id: i64,
    patch: &UpdateSubscriptionSourceInput,
    allow_private: bool,
) -> Result<ExternalSubscriptionSource> {
    ensure_bridge_tables(conn)?;
    let Some(existing) = get_subscription_source(conn, id)? else {
        return Err(anyhow!(BridgeClientError::not_found(
            "subscription source not found"
        )));
    };
    let next_artist = patch.artist_id.unwrap_or(existing.artist_id);
    let next_enabled = patch.enabled.unwrap_or(existing.enabled);
    let next_auto = patch
        .auto_dispatch_aria2
        .unwrap_or(existing.auto_dispatch_aria2);
    let (kind, name, base_url, feed_url) = validate_source_fields(
        conn,
        patch.kind.as_deref().unwrap_or(&existing.kind),
        patch.name.as_deref().unwrap_or(&existing.name),
        patch.base_url.as_deref().unwrap_or(&existing.base_url),
        patch.feed_url.as_deref().unwrap_or(&existing.feed_url),
        next_artist,
        allow_private,
    )?;
    conn.execute(
        "UPDATE external_subscription_sources
         SET kind = ?1, name = ?2, base_url = ?3, feed_url = ?4, artist_id = ?5,
             enabled = ?6, auto_dispatch_aria2 = ?7, updated_at = ?8
         WHERE id = ?9",
        params![
            kind.as_str(),
            name,
            base_url,
            feed_url,
            next_artist,
            i64::from(next_enabled),
            i64::from(next_auto),
            Utc::now().to_rfc3339(),
            id,
        ],
    )?;
    get_subscription_source(conn, id)?
        .ok_or_else(|| anyhow!("subscription source disappeared after update"))
}

pub fn delete_subscription_source(conn: &Connection, id: i64) -> Result<bool> {
    if !table_exists(conn, "external_subscription_sources") {
        return Ok(false);
    }
    Ok(conn.execute(
        "DELETE FROM external_subscription_sources WHERE id = ?1",
        params![id],
    )? > 0)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PollSourceReport {
    pub ok: bool,
    pub source_id: i64,
    pub kind: String,
    pub feed_url: String,
    pub dry_run: bool,
    pub total_items: usize,
    pub new_items_count: usize,
    pub previous_guid: Option<String>,
    pub latest_guid: Option<String>,
    pub items: Vec<SubscriptionFeedItem>,
    pub dispatched_tasks: Vec<Aria2BridgeTask>,
    pub dispatch_errors: Vec<String>,
}

pub async fn poll_subscription_source_with_policy(
    pool: &Arc<DbPool>,
    source_id: i64,
    dry_run: bool,
    dispatch_aria2_override: Option<bool>,
    allow_private_feed: bool,
) -> Result<PollSourceReport> {
    let source = with_pool_blocking(pool, move |conn| {
        if !dry_run {
            ensure_bridge_tables(conn)?;
        }
        get_subscription_source(conn, source_id)?.ok_or_else(|| {
            anyhow!(BridgeClientError::not_found(
                "subscription source not found"
            ))
        })
    })
    .await?;

    let kind = SubscriptionKind::parse(&source.kind).map_err(BridgeClientError::bad_request)?;
    let provider = provider_for_kind(kind);
    let resolved_url = provider.resolve_feed_url(&source)?;
    let parsed_url = validate_outbound_url(&resolved_url, allow_private_feed).map_err(|e| {
        BridgeClientError::bad_request(format!("feed URL rejected by SSRF policy: {e}"))
    })?;

    let client = build_ssrf_http_client(&parsed_url, allow_private_feed, BRIDGE_REQUEST_TIMEOUT)?;
    let fetch_res = async {
        let resp = client.get(parsed_url.clone()).send().await.map_err(|e| {
            anyhow!(BridgeClientError::bad_gateway(format!(
                "feed fetch failed: {e}"
            )))
        })?;
        if !resp.status().is_success() {
            return Err(anyhow!(BridgeClientError::bad_gateway(format!(
                "upstream feed returned HTTP {}",
                resp.status().as_u16()
            ))));
        }
        let body = read_bounded_response_text(resp, MAX_FEED_BODY_BYTES).await?;
        provider.parse_feed(&source, &body)
    }
    .await;

    let now = Utc::now().to_rfc3339();
    let mut items = match fetch_res {
        Ok(parsed_items) => parsed_items,
        Err(err) => {
            if !dry_run {
                let err_text = truncate_chars(&err.to_string(), 500);
                let now_err = now.clone();
                let _ = with_pool_blocking(pool, move |conn| {
                    let _ = conn.execute(
                        "UPDATE external_subscription_sources
                         SET last_checked_at = ?1, last_error = ?2, updated_at = ?1 WHERE id = ?3",
                        params![now_err, err_text, source_id],
                    );
                    Ok(())
                })
                .await;
            }
            return Err(err);
        }
    };

    let new_items_count = mark_new_items(&mut items, source.last_item_guid.as_deref());
    let latest_guid = items.first().map(|i| i.guid.clone());

    if !dry_run {
        let next_guid = latest_guid
            .clone()
            .or_else(|| source.last_item_guid.clone());
        let now_save = now.clone();
        with_pool_blocking(pool, move |conn| {
            conn.execute(
                "UPDATE external_subscription_sources
                 SET last_checked_at = ?1, last_item_guid = ?2, last_error = NULL, updated_at = ?1
                 WHERE id = ?3",
                params![now_save, next_guid, source_id],
            )?;
            Ok(())
        })
        .await?;
    }

    let should_dispatch = !dry_run && dispatch_aria2_override.unwrap_or(source.auto_dispatch_aria2);
    let (mut dispatched_tasks, mut dispatch_errors) = (Vec::new(), Vec::new());
    if should_dispatch {
        let aria2_settings = with_pool_blocking(pool, load_aria2_settings).await?;
        if aria2_settings.enabled && !aria2_settings.rpc_url.trim().is_empty() {
            'outer: for item in items.iter().filter(|i| i.is_new) {
                for media_url in &item.media_urls {
                    if dispatched_tasks.len() >= MAX_AUTO_DISPATCH_PER_POLL {
                        break 'outer;
                    }
                    let req = Aria2DispatchRequest {
                        url: media_url.clone(),
                        artist_id: source.artist_id,
                        source_id: Some(source.id),
                        ..Default::default()
                    };
                    match dispatch_aria2_task(pool, &aria2_settings, &req).await {
                        Ok(task) => dispatched_tasks.push(task),
                        Err(err) => dispatch_errors.push(redact_secrets_from_text(
                            &err.to_string(),
                            &[&aria2_settings.rpc_secret],
                        )),
                    }
                }
            }
        }
    }

    Ok(PollSourceReport {
        ok: true,
        source_id: source.id,
        kind: source.kind,
        feed_url: resolved_url,
        dry_run,
        total_items: items.len(),
        new_items_count,
        previous_guid: source.last_item_guid,
        latest_guid,
        items,
        dispatched_tasks,
        dispatch_errors,
    })
}

// ---------------------------------------------------------------------------
// Native Rust `aria2` JSON-RPC 2.0 Settings, Client & Ledger
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Aria2Settings {
    pub enabled: bool,
    pub rpc_url: String,
    pub rpc_secret: String,
    pub default_dir: String,
    pub allow_private_endpoint: bool,
}

impl Aria2Settings {
    pub fn effective_allow_private(&self) -> bool {
        self.allow_private_endpoint || allow_private_bridges_from_env()
    }
}

pub fn redacted_aria2_settings_value(settings: &Aria2Settings) -> Value {
    let env_allow = allow_private_bridges_from_env();
    let has_secret = !settings.rpc_secret.trim().is_empty();
    json!({
        "ok": true,
        "enabled": settings.enabled,
        "rpc_url": settings.rpc_url,
        "rpc_secret": if has_secret { MASKED_PLACEHOLDER } else { "" },
        "rpc_secret_configured": has_secret,
        "default_dir": settings.default_dir,
        "allow_private_endpoint": settings.allow_private_endpoint,
        "allow_private_bridges_env": env_allow,
        "effective_allow_private": settings.allow_private_endpoint || env_allow,
    })
}

pub fn load_aria2_settings(conn: &Connection) -> Result<Aria2Settings> {
    load_json_setting(conn, KEY_ARIA2_SETTINGS)
}

pub fn save_aria2_settings(conn: &Connection, settings: &Aria2Settings) -> Result<Aria2Settings> {
    ensure_bridge_tables(conn)?;
    save_json_setting(conn, KEY_ARIA2_SETTINGS, settings)?;
    Ok(settings.clone())
}

fn validate_aria2_dir(raw: &str) -> std::result::Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if trimmed.len() > 512 {
        return Err("default_dir exceeds 512 bytes".to_string());
    }
    if trimmed.chars().any(char::is_control) {
        return Err("directory path must not contain control characters".to_string());
    }
    if trimmed.replace('\\', "/").split('/').any(|seg| seg == "..") {
        return Err("directory path must not contain '..' segments".to_string());
    }
    Ok(trimmed.to_string())
}

pub fn merge_aria2_settings_update(
    existing: &Aria2Settings,
    patch: &Value,
) -> std::result::Result<Aria2Settings, String> {
    let Some(obj) = patch.as_object() else {
        return Err("aria2 settings payload must be a JSON object".to_string());
    };
    let mut next = existing.clone();
    if let Some(v) = obj.get("enabled") {
        next.enabled = v.as_bool().ok_or("enabled must be a boolean")?;
    }
    if let Some(v) = obj.get("allow_private_endpoint") {
        next.allow_private_endpoint = v
            .as_bool()
            .ok_or("allow_private_endpoint must be a boolean")?;
    }
    if let Some(v) = obj.get("rpc_url") {
        next.rpc_url = v
            .as_str()
            .ok_or("rpc_url must be a string")?
            .trim()
            .to_string();
    }
    if let Some(v) = obj.get("rpc_secret") {
        let s = v.as_str().ok_or("rpc_secret must be a string")?;
        if !is_masked_secret_placeholder(s) {
            if s.len() > 512 || s.chars().any(char::is_control) {
                return Err("rpc_secret is invalid".to_string());
            }
            next.rpc_secret = s.trim().to_string();
        }
    }
    if let Some(v) = obj.get("default_dir") {
        next.default_dir = validate_aria2_dir(v.as_str().ok_or("default_dir must be a string")?)?;
    }
    let allow_private = next.effective_allow_private();
    if next.enabled && next.rpc_url.trim().is_empty() {
        return Err("rpc_url is required when aria2 is enabled".to_string());
    }
    if !next.rpc_url.trim().is_empty() {
        validate_outbound_url(&next.rpc_url, allow_private)
            .map_err(|e| format!("invalid rpc_url: {e}"))?;
    }
    Ok(next)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Aria2Version {
    pub version: String,
    pub enabled_features: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Aria2RpcTask {
    pub gid: String,
    pub status: String,
    pub total_length: u64,
    pub completed_length: u64,
    pub download_speed: u64,
    pub dir: String,
    pub error_message: Option<String>,
    pub files: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Aria2BridgeTask {
    pub id: i64,
    pub gid: String,
    pub artist_id: Option<i64>,
    pub source_id: Option<i64>,
    pub url: String,
    pub filename: String,
    pub status: String,
    pub error_message: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
pub struct Aria2DispatchRequest {
    pub url: String,
    pub urls: Vec<String>,
    pub filename: Option<String>,
    pub dir: Option<String>,
    pub artist_id: Option<i64>,
    pub source_id: Option<i64>,
}

pub struct Aria2Client {
    rpc_url: Url,
    rpc_secret: String,
    http: reqwest::Client,
}

impl Aria2Client {
    pub fn from_settings(settings: &Aria2Settings) -> Result<Self> {
        let allow_private = settings.effective_allow_private();
        let rpc_url = validate_outbound_url(&settings.rpc_url, allow_private)
            .map_err(|e| BridgeClientError::bad_request(format!("aria2 rpc_url refused: {e}")))?;
        let http = build_ssrf_http_client(&rpc_url, allow_private, BRIDGE_REQUEST_TIMEOUT)?;
        Ok(Self {
            rpc_url,
            rpc_secret: settings.rpc_secret.trim().to_string(),
            http,
        })
    }

    async fn call(&self, method: &str, mut params: Vec<Value>) -> Result<Value> {
        if !self.rpc_secret.is_empty() {
            params.insert(0, Value::String(format!("token:{}", self.rpc_secret)));
        }
        let body = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": format!("gallery-{}", uuid::Uuid::new_v4().simple()),
            "method": method,
            "params": params,
        }))?;
        let bad_gw = |msg: String| anyhow!(BridgeClientError::bad_gateway(msg));
        let scrub = |raw: &str| redact_secrets_from_text(raw, &[&self.rpc_secret]);
        let resp = self
            .http
            .post(self.rpc_url.clone())
            .header(CONTENT_TYPE, "application/json")
            .body(body)
            .send()
            .await
            .map_err(|e| {
                bad_gw(format!(
                    "aria2 RPC {method} transport error: {}",
                    scrub(&e.to_string())
                ))
            })?;
        let status = resp.status();
        let text = read_bounded_response_text(resp, 4 * 1024 * 1024).await?;
        let parsed: Value = serde_json::from_str(&text).map_err(|e| {
            bad_gw(format!(
                "aria2 RPC {method} returned invalid JSON (HTTP {}): {}",
                status.as_u16(),
                scrub(&e.to_string())
            ))
        })?;
        if let Some(rpc_err) = parsed.get("error").filter(|v| !v.is_null()) {
            let raw_msg = rpc_err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("unknown aria2 RPC error");
            return Err(bad_gw(format!(
                "aria2 RPC {method} failed: {}",
                scrub(raw_msg)
            )));
        }
        if !status.is_success() {
            return Err(bad_gw(format!(
                "aria2 RPC {method} returned HTTP {}",
                status.as_u16()
            )));
        }
        Ok(parsed.get("result").cloned().unwrap_or(Value::Null))
    }

    pub async fn get_version(&self) -> Result<Aria2Version> {
        let result = self.call("aria2.getVersion", Vec::new()).await?;
        Ok(Aria2Version {
            version: result
                .get("version")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_string(),
            enabled_features: result
                .get("enabledFeatures")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default(),
        })
    }

    pub async fn add_uri(
        &self,
        uris: &[String],
        dir: Option<&str>,
        out_filename: Option<&str>,
    ) -> Result<String> {
        let mut options = serde_json::Map::new();
        if let Some(d) = dir.map(str::trim).filter(|s| !s.is_empty()) {
            options.insert("dir".to_string(), Value::String(d.to_string()));
        }
        if let Some(out) = out_filename.map(str::trim).filter(|s| !s.is_empty()) {
            options.insert("out".to_string(), Value::String(out.to_string()));
        }
        let mut params = vec![json!(uris)];
        if !options.is_empty() {
            params.push(Value::Object(options));
        }
        let result = self.call("aria2.addUri", params).await?;
        result
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .ok_or_else(|| {
                anyhow!(BridgeClientError::bad_gateway(
                    "aria2.addUri returned empty gid"
                ))
            })
    }

    async fn tell_list(&self, method: &str, params: Vec<Value>) -> Result<Vec<Aria2RpcTask>> {
        Ok(parse_aria2_task_list(&self.call(method, params).await?))
    }

    pub async fn tell_active(&self) -> Result<Vec<Aria2RpcTask>> {
        self.tell_list("aria2.tellActive", Vec::new()).await
    }

    pub async fn tell_waiting(&self, offset: i64, num: i64) -> Result<Vec<Aria2RpcTask>> {
        self.tell_list("aria2.tellWaiting", vec![json!(offset), json!(num)])
            .await
    }

    pub async fn tell_stopped(&self, offset: i64, num: i64) -> Result<Vec<Aria2RpcTask>> {
        self.tell_list("aria2.tellStopped", vec![json!(offset), json!(num)])
            .await
    }
}

fn parse_u64_field(obj: &serde_json::Map<String, Value>, key: &str) -> u64 {
    match obj.get(key) {
        Some(Value::Number(n)) => n.as_u64().unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<u64>().unwrap_or(0),
        _ => 0,
    }
}

fn parse_aria2_task_list(val: &Value) -> Vec<Aria2RpcTask> {
    let Some(arr) = val.as_array() else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(Value::as_object)
        .filter_map(|obj| {
            let str_or = |k: &str, d: &'static str| obj.get(k).and_then(Value::as_str).unwrap_or(d);
            let gid = str_or("gid", "").to_string();
            if gid.is_empty() {
                return None;
            }
            Some(Aria2RpcTask {
                gid,
                status: str_or("status", "unknown").to_string(),
                total_length: parse_u64_field(obj, "totalLength"),
                completed_length: parse_u64_field(obj, "completedLength"),
                download_speed: parse_u64_field(obj, "downloadSpeed"),
                dir: str_or("dir", "").to_string(),
                error_message: obj
                    .get("errorMessage")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string),
                files: obj
                    .get("files")
                    .and_then(Value::as_array)
                    .map(|list| {
                        list.iter()
                            .filter_map(|f| f.get("path").and_then(Value::as_str))
                            .filter(|p| !p.is_empty())
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default(),
            })
        })
        .collect()
}

pub fn list_aria2_bridge_tasks(conn: &Connection, limit: usize) -> Result<Vec<Aria2BridgeTask>> {
    if !table_exists(conn, "aria2_bridge_tasks") {
        return Ok(Vec::new());
    }
    query_vec(
        conn,
        "SELECT id, gid, artist_id, source_id, url, filename, status, error_message, created_at, updated_at
         FROM aria2_bridge_tasks ORDER BY id DESC LIMIT ?1",
        params![limit.clamp(1, 200) as i64],
        |r| {
            Ok(Aria2BridgeTask {
                id: r.get(0)?,
                gid: r.get(1)?,
                artist_id: r.get(2)?,
                source_id: r.get(3)?,
                url: r.get(4)?,
                filename: r.get(5)?,
                status: r.get(6)?,
                error_message: r.get(7)?,
                created_at: r.get(8)?,
                updated_at: r.get(9)?,
            })
        },
    )
}

pub async fn dispatch_aria2_task(
    pool: &Arc<DbPool>,
    settings: &Aria2Settings,
    req: &Aria2DispatchRequest,
) -> Result<Aria2BridgeTask> {
    if !settings.enabled {
        return Err(anyhow!(BridgeClientError::bad_request(
            "aria2 bridge is disabled"
        )));
    }
    let mut uris = Vec::new();
    for raw in std::iter::once(req.url.as_str()).chain(req.urls.iter().map(String::as_str)) {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && !uris.iter().any(|u| u == trimmed) {
            uris.push(trimmed.to_string());
        }
    }
    if uris.is_empty() {
        return Err(anyhow!(BridgeClientError::bad_request(
            "url is required for aria2 dispatch"
        )));
    }
    let allow_private_dl = settings.effective_allow_private();
    for uri in &uris {
        validate_outbound_url(uri, allow_private_dl)
            .map_err(|e| BridgeClientError::bad_request(format!("download URL rejected: {e}")))?;
    }

    let filename = match req
        .filename
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(name) => {
            if name.contains(['/', '\\'])
                || name.contains("..")
                || name.chars().any(char::is_control)
            {
                return Err(anyhow!(BridgeClientError::bad_request(
                    "filename must not contain path separators or control characters"
                )));
            }
            name.to_string()
        }
        None => String::new(),
    };

    let resolved_dir =
        if let Some(raw_dir) = req.dir.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            validate_aria2_dir(raw_dir).map_err(BridgeClientError::bad_request)?
        } else if let Some(aid) = req.artist_id {
            let fallback_dir = settings.default_dir.clone();
            with_pool_blocking(pool, move |conn| {
                let artist_dir = if table_exists(conn, "artists") {
                    crate::pawchive::query_opt(
                        conn,
                        "SELECT path FROM artists WHERE id = ?1 AND missing = 0",
                        params![aid],
                        |r| r.get(0),
                    )?
                } else {
                    None
                };
                Ok(artist_dir.unwrap_or(fallback_dir))
            })
            .await?
        } else {
            settings.default_dir.clone()
        };

    let client = Aria2Client::from_settings(settings)?;
    let gid = client
        .add_uri(
            &uris,
            (!resolved_dir.is_empty()).then_some(resolved_dir.as_str()),
            (!filename.is_empty()).then_some(filename.as_str()),
        )
        .await?;

    let now = Utc::now().to_rfc3339();
    let (primary_url, artist_id, source_id) = (uris[0].clone(), req.artist_id, req.source_id);
    let (gid_c, filename_c, now_c) = (gid.clone(), filename.clone(), now.clone());
    let id = with_pool_blocking(pool, move |conn| {
        ensure_bridge_tables(conn)?;
        conn.execute(
            "INSERT INTO aria2_bridge_tasks (gid, artist_id, source_id, url, filename, status, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, 'queued', ?6, ?6)",
            params![gid_c, artist_id, source_id, primary_url, filename_c, now_c],
        )?;
        Ok(conn.last_insert_rowid())
    })
    .await?;

    Ok(Aria2BridgeTask {
        id,
        gid,
        artist_id: req.artist_id,
        source_id: req.source_id,
        url: uris[0].clone(),
        filename,
        status: "queued".to_string(),
        error_message: None,
        created_at: now.clone(),
        updated_at: now,
    })
}

pub async fn fetch_aria2_status(
    pool: &Arc<DbPool>,
    settings: &Aria2Settings,
    sync_db: bool,
) -> Result<Value> {
    let (connected, version, active, waiting, stopped, tasks) =
        if !settings.enabled || settings.rpc_url.trim().is_empty() {
            let tasks = with_pool_blocking(pool, |conn| list_aria2_bridge_tasks(conn, 100)).await?;
            (false, None, Vec::new(), Vec::new(), Vec::new(), tasks)
        } else {
            let client = Aria2Client::from_settings(settings)?;
            let version = Some(client.get_version().await?);
            let active = client.tell_active().await?;
            let waiting = client.tell_waiting(0, 50).await?;
            let stopped = client.tell_stopped(0, 50).await?;
            let status_updates: Vec<(String, String, Option<String>)> = active
                .iter()
                .chain(waiting.iter())
                .chain(stopped.iter())
                .map(|task| {
                    let scrubbed_err = task
                        .error_message
                        .as_deref()
                        .map(|m| redact_secrets_from_text(m, &[&settings.rpc_secret]));
                    (task.gid.clone(), task.status.clone(), scrubbed_err)
                })
                .collect();
            let tasks = with_pool_blocking(pool, move |conn| {
                if sync_db && table_exists(conn, "aria2_bridge_tasks") {
                    let now = Utc::now().to_rfc3339();
                    for (gid, status, scrubbed_err) in status_updates {
                        let _ = conn.execute(
                            "UPDATE aria2_bridge_tasks
                             SET status = ?1, error_message = ?2, updated_at = ?3 WHERE gid = ?4",
                            params![status, scrubbed_err, now, gid],
                        );
                    }
                }
                list_aria2_bridge_tasks(conn, 100)
            })
            .await?;
            (true, version, active, waiting, stopped, tasks)
        };
    Ok(json!({
        "ok": true,
        "enabled": settings.enabled,
        "connected": connected,
        "version": version,
        "active": active,
        "waiting": waiting,
        "stopped": stopped,
        "counts": { "active": active.len(), "waiting": waiting.len(), "stopped": stopped.len() },
        "tasks": tasks,
    }))
}
