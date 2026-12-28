//! Pawchive URL normalization, redirect SSRF policy, link/password extraction, and post naming.

use super::*;
pub(crate) use crate::notifications::is_ip_private_or_restricted;

const PAWCHIVE_ALLOWED_HOSTS: [&str; 2] = ["pawchive.pw", "file.pawchive.pw"];
pub const MAX_RENDERED_NAME_BYTES: usize = 255;

pub type DnsResolverFn = dyn Fn(&str) -> Vec<std::net::IpAddr>;
pub type ArcDnsResolver = std::sync::Arc<dyn Fn(&str) -> Vec<std::net::IpAddr> + Send + Sync>;

pub fn parse_creator_url(input: &str) -> Result<(String, String)> {
    let trimmed = input.trim();
    let url_str = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        trimmed.to_string()
    } else {
        format!("https://{trimmed}")
    };
    let parsed = url::Url::parse(&url_str).context("invalid creator url format")?;
    let host = parsed.host_str().unwrap_or("").to_lowercase();
    if !["pawchive", "kemono", "coomer"]
        .iter()
        .any(|d| host.contains(d))
    {
        return Err(anyhow!("unrecognized archive domain: {host}"));
    }
    let segments: Vec<&str> = parsed
        .path_segments()
        .map(|s| s.filter(|p| !p.is_empty()).collect())
        .unwrap_or_default();
    if segments.len() >= 3 && segments[1] == "user" {
        return Ok((segments[0].to_lowercase(), segments[2].to_string()));
    }
    Err(anyhow!(
        "expected URL pattern /{{service}}/user/{{userId}}, got: {url_str}"
    ))
}

pub fn build_profile_url(service: &str, user_id: &str) -> String {
    format!("{PAWCHIVE_API_BASE}/{service}/user/{user_id}/profile")
}

pub fn build_posts_url(service: &str, user_id: &str, offset: u64) -> String {
    format!("{PAWCHIVE_API_BASE}/{service}/user/{user_id}?o={offset}")
}

pub fn build_announcements_url(service: &str, user_id: &str) -> String {
    format!("{PAWCHIVE_API_BASE}/{service}/user/{user_id}/announcements")
}

/// Strip query/fragment decoration while keeping the remote path itself verbatim.
pub fn normalize_remote_path(path: &str) -> String {
    let trimmed = path.trim();
    trimmed
        .split('#')
        .next()
        .unwrap_or(trimmed)
        .split('?')
        .next()
        .unwrap_or(trimmed)
        .to_string()
}

pub fn build_file_url(path: &str, filename: Option<&str>) -> String {
    let clean = path.strip_prefix('/').unwrap_or(path);
    match filename {
        Some(name) => {
            let encoded: String = url::form_urlencoded::byte_serialize(name.as_bytes()).collect();
            format!("{PAWCHIVE_FILE_BASE}/{clean}?f={encoded}")
        }
        None => format!("{PAWCHIVE_FILE_BASE}/{clean}"),
    }
}

pub(crate) fn system_dns_resolver(host: &str, port: u16) -> Vec<std::net::IpAddr> {
    use std::net::ToSocketAddrs;
    (host, port)
        .to_socket_addrs()
        .map(|addrs| addrs.map(|a| a.ip()).collect())
        .unwrap_or_default()
}

pub fn validate_redirect_url(
    url: &url::Url,
    hop_count: usize,
    dns_checker: Option<&DnsResolverFn>,
) -> Result<(), String> {
    if hop_count >= 5 {
        return Err(format!(
            "too many redirects: exceeded maximum hop limit of 5 ({url})"
        ));
    }
    if url.scheme() != "https" {
        return Err(format!(
            "redirect to non-HTTPS scheme '{}' is refused: {url}",
            url.scheme()
        ));
    }
    if url.port_or_known_default() != Some(443) {
        return Err(format!(
            "redirect to non-standard port {:?} is refused: {url}",
            url.port()
        ));
    }
    let host = url
        .host_str()
        .ok_or_else(|| format!("redirect URL missing host: {url}"))?
        .to_ascii_lowercase();
    if host.parse::<std::net::IpAddr>().is_ok() {
        return Err(format!("redirect to IP literal host is refused: {url}"));
    }
    let allowed = PAWCHIVE_ALLOWED_HOSTS
        .iter()
        .any(|a| host == *a || host.ends_with(&format!(".{a}")));
    if !allowed {
        return Err(format!("redirect to an unlisted host is refused: {url}"));
    }
    if let Some(checker) = dns_checker {
        for ip in checker(&host) {
            if is_ip_private_or_restricted(ip) {
                return Err(format!(
                    "redirect target host '{host}' resolves to restricted IP {ip}"
                ));
            }
        }
    }
    Ok(())
}

pub fn redirected_host_is_allowed(url: &url::Url) -> bool {
    validate_redirect_url(url, 0, None).is_ok()
}

pub fn pawchive_redirect_policy() -> reqwest::redirect::Policy {
    pawchive_redirect_policy_with_resolver(Some(std::sync::Arc::new(|host| {
        system_dns_resolver(host, 443)
    })))
}

pub fn pawchive_redirect_policy_with_resolver(
    custom_dns: Option<ArcDnsResolver>,
) -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(move |attempt| {
        let checker = custom_dns.as_ref().map(|f| f.as_ref() as &DnsResolverFn);
        match validate_redirect_url(attempt.url(), attempt.previous().len(), checker) {
            Ok(()) => attempt.follow(),
            Err(message) => attempt.error(anyhow!(message)),
        }
    })
}

pub fn extract_external_links(content: &str) -> Vec<String> {
    static URL_RE: OnceLock<Regex> = OnceLock::new();
    const DOMAINS: &[&str] = &[
        "drive.google.com",
        "mega.nz",
        "pan.baidu.com",
        "dropbox.com",
        "mediafire.com",
        "1drv.ms",
        "onedrive.live.com",
        "gofile.io",
        "pixeldrain.com",
        "terabox.com",
        "qiwi.gg",
        "catbox.moe",
    ];
    let re = URL_RE
        .get_or_init(|| Regex::new(r#"https?://[^\s"'<>\(\)\[\]{}|\\^`]+"#).expect("valid regex"));
    let mut found = Vec::new();
    let mut seen = HashSet::new();

    for mat in re.find_iter(content) {
        let raw_url = mat
            .as_str()
            .trim_end_matches(&['.', ',', ';', ':', '!', '?'][..])
            .to_string();
        // Reattach `#KEY`/`?pwd=...` split outside `</a>` (common on MEGA links).
        let mut candidate = raw_url.clone();
        if let Some(suffix) = fragment_split_after_closing_tags(content, mat.end()) {
            let reattached = format!("{raw_url}{suffix}");
            if url::Url::parse(&reattached).is_ok() {
                found.retain(|existing| existing != &raw_url);
                candidate = reattached;
            }
        }
        if let Ok(parsed) = url::Url::parse(&candidate) {
            if let Some(host) = parsed.host_str().map(str::to_lowercase) {
                if DOMAINS
                    .iter()
                    .any(|d| host == *d || host.ends_with(&format!(".{d}")))
                    && seen.insert(candidate.clone())
                {
                    found.push(candidate);
                }
            }
        }
    }
    found
}

fn fragment_split_after_closing_tags(content: &str, from: usize) -> Option<String> {
    let rest = content.get(from..)?;
    let mut cursor = 0usize;
    for _ in 0..2 {
        let trimmed = rest[cursor..].trim_start();
        cursor += rest[cursor..].len() - trimmed.len();
        if !trimmed.starts_with("</") {
            break;
        }
        cursor += trimmed.find('>')? + 1;
    }
    let tail = &rest[cursor..];
    if !tail.starts_with('#') && !tail.starts_with('?') {
        return None;
    }
    let stop = tail
        .find(|ch: char| ch.is_whitespace() || matches!(ch, '"' | '\'' | '<' | '>'))
        .unwrap_or(tail.len());
    let suffix = tail[..stop].trim_end_matches(&['.', ',', ';', ':', '!', '?'][..]);
    (suffix.len() > 1).then(|| suffix.to_string())
}

pub fn extract_archive_passwords(content: &str) -> Vec<String> {
    static PASS_RE: OnceLock<Regex> = OnceLock::new();
    let re = PASS_RE.get_or_init(|| {
        Regex::new(r#"(?i)(?:pass(?:word)?|pwd|pw|解压密码|解压码|提取码|密码)\s*[:：]\s*([^\s\r\n,，;；]+)"#)
            .expect("valid regex")
    });
    let mut found = Vec::new();
    let mut seen = HashSet::new();
    for caps in re.captures_iter(content) {
        if let Some(mat) = caps.get(1) {
            let pass = mat
                .as_str()
                .trim()
                .trim_matches('"')
                .trim_matches('\'')
                .trim();
            if !pass.is_empty() && !pass.starts_with("http") && seen.insert(pass.to_string()) {
                found.push(pass.to_string());
            }
        }
    }
    found
}

enum ParsedPostDatetime {
    ExplicitOffset {
        local: DateTime<FixedOffset>,
        orig: DateTime<FixedOffset>,
    },
    Naive {
        local: Option<NaiveDateTime>,
        orig: NaiveDateTime,
        tz_label: &'static str,
    },
}

fn parse_post_datetime(raw: &str, service: Option<&str>) -> Option<ParsedPostDatetime> {
    let target_tz = FixedOffset::east_opt(8 * 3600)?;
    if let Ok(dt) = DateTime::parse_from_rfc3339(raw)
        .or_else(|_| DateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M:%S%z"))
    {
        return Some(ParsedPostDatetime::ExplicitOffset {
            local: dt.with_timezone(&target_tz),
            orig: dt,
        });
    }
    let s = raw.replace(' ', "T");
    let ndt = NaiveDateTime::parse_from_str(&s, "%Y-%m-%dT%H:%M:%S")
        .or_else(|_| NaiveDateTime::parse_from_str(&s, "%Y-%m-%dT%H:%M:%S%.f"))
        .or_else(|_| NaiveDateTime::parse_from_str(&s, "%Y-%m-%dT%H:%M"))
        .ok()?;
    let service_norm = service.map(|srv| srv.trim().to_lowercase());
    let (local, tz_label) = match service_norm.as_deref() {
        Some("fanbox" | "fantia") => (
            Some(ndt.checked_sub_signed(Duration::hours(1)).unwrap_or(ndt)),
            "JST / UTC+9",
        ),
        Some("patreon" | "boosty" | "subscribestar" | "gumroad") => (
            Some(ndt.checked_add_signed(Duration::hours(8)).unwrap_or(ndt)),
            "UTC",
        ),
        _ => (None, "Original"),
    };
    Some(ParsedPostDatetime::Naive {
        local,
        orig: ndt,
        tz_label,
    })
}

pub fn normalize_post_datetime_format(
    published_at: Option<&str>,
    service: Option<&str>,
    format_str: &str,
) -> String {
    let Some(raw) = published_at.map(str::trim).filter(|s| !s.is_empty()) else {
        return String::new();
    };
    match parse_post_datetime(raw, service) {
        Some(ParsedPostDatetime::ExplicitOffset { local, .. }) => {
            local.format(format_str).to_string()
        }
        Some(ParsedPostDatetime::Naive {
            local: Some(ndt), ..
        }) => ndt.format(format_str).to_string(),
        _ => raw.split(['T', ' ']).next().unwrap_or("").to_string(),
    }
}

pub fn normalize_post_date(published_at: Option<&str>, service: Option<&str>) -> String {
    normalize_post_datetime_format(published_at, service, "%Y-%m-%d")
}

pub fn format_post_datetime_display(
    published_at: Option<&str>,
    service: Option<&str>,
) -> (Option<String>, Option<String>) {
    let Some(raw) = published_at.map(str::trim).filter(|s| !s.is_empty()) else {
        return (None, None);
    };
    match parse_post_datetime(raw, service) {
        Some(ParsedPostDatetime::ExplicitOffset { local, orig }) => {
            let offset_secs = orig.offset().local_minus_utc();
            let tz_label = match offset_secs {
                32400 => "JST / UTC+9".to_string(),
                0 => "UTC".to_string(),
                28800 => "UTC+8".to_string(),
                secs => {
                    let sign = if secs < 0 { '-' } else { '+' };
                    let abs = secs.abs();
                    format!("UTC{sign}{:02}:{:02}", abs / 3600, (abs % 3600) / 60)
                }
            };
            (
                Some(format!("{} (UTC+8)", local.format("%Y-%m-%d %H:%M:%S"))),
                Some(format!("{} ({tz_label})", orig.format("%Y-%m-%d %H:%M:%S"))),
            )
        }
        Some(ParsedPostDatetime::Naive {
            local,
            orig,
            tz_label,
        }) => {
            let orig_str = format!("{} ({tz_label})", orig.format("%Y-%m-%d %H:%M:%S"));
            let local_str = local
                .map(|ndt| format!("{} (UTC+8)", ndt.format("%Y-%m-%d %H:%M:%S")))
                .unwrap_or_else(|| orig_str.clone());
            (Some(local_str), Some(orig_str))
        }
        None => {
            let date_part = raw.split(['T', ' ']).next().unwrap_or(raw);
            (
                Some(format!("{date_part} (UTC+8)")),
                Some(format!("{date_part} (Original)")),
            )
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostNamingContext<'a> {
    pub user: &'a str,
    pub date: String,
    pub title: &'a str,
    pub post_id: &'a str,
    pub user_id: &'a str,
    pub service: &'a str,
}

impl<'a> PostNamingContext<'a> {
    pub fn new(
        user: &'a str,
        published_at: Option<&'a str>,
        title: Option<&'a str>,
        post_id: &'a str,
        service: Option<&'a str>,
    ) -> Self {
        Self::with_date_format(user, published_at, title, post_id, service, "%Y-%m-%d")
    }

    pub fn with_date_format(
        user: &'a str,
        published_at: Option<&'a str>,
        title: Option<&'a str>,
        post_id: &'a str,
        service: Option<&'a str>,
        date_format: &str,
    ) -> Self {
        Self {
            user: user.trim(),
            date: normalize_post_datetime_format(published_at, service, date_format),
            title: title.unwrap_or("").trim(),
            post_id: post_id.trim(),
            user_id: "",
            service: "",
        }
    }

    pub fn with_identity(mut self, user_id: &'a str, service: &'a str) -> Self {
        self.user_id = user_id.trim();
        self.service = service.trim();
        self
    }

    fn iso_date_slice(&self, range: std::ops::Range<usize>) -> &str {
        chrono::NaiveDate::parse_from_str(&self.date, "%Y-%m-%d")
            .ok()
            .and_then(|_| self.date.get(range))
            .unwrap_or("")
    }

    pub fn format_folder_path(&self) -> String {
        let safe_user = sanitize_path_component(self.user);
        let user_part = if safe_user.is_empty() {
            "unknown_user"
        } else {
            &safe_user
        };
        let safe_title = sanitize_path_component(self.title);
        let folder_sub = match (self.date.is_empty(), safe_title.is_empty()) {
            (false, false) => format!("{} {safe_title}", self.date),
            (false, true) => format!("{} {}", self.date, self.post_id),
            (true, false) => safe_title,
            (true, true) => self.post_id.to_string(),
        };
        format!(
            "{user_part}/{}",
            safe_download_name(&folder_sub, "unknown_post")
        )
    }

    pub fn format_image_filename(&self, index: usize, ext: &str) -> String {
        let clean_ext = ext.trim_start_matches('.').trim();
        let ext_suffix = if clean_ext.is_empty() {
            String::new()
        } else {
            format!(".{clean_ext}")
        };
        if self.date.is_empty() {
            format!("{index}{ext_suffix}")
        } else {
            format!("{} {index}{ext_suffix}", self.date)
        }
    }

    pub fn format_attachment_filename(&self, raw_name: &str) -> String {
        let safe_name = sanitize_path_component(raw_name);
        let final_name = if safe_name.is_empty() {
            "unnamed_attachment"
        } else {
            &safe_name
        };
        let rendered = if self.date.is_empty() {
            final_name.to_string()
        } else {
            format!("{} {final_name}", self.date)
        };
        clamp_name_bytes(&rendered, MAX_RENDERED_NAME_BYTES)
    }

    fn safe_post_id_for_filename(&self) -> String {
        let safe = sanitize_path_component(self.post_id);
        if safe.is_empty() {
            "unknown".to_string()
        } else {
            safe
        }
    }

    pub fn format_links_filename(&self) -> String {
        let safe_title = sanitize_path_component(self.title);
        let safe_id = self.safe_post_id_for_filename();
        let rendered = if safe_title.is_empty() {
            format!("links {safe_id}.txt")
        } else {
            format!("links {safe_title} {safe_id}.txt")
        };
        clamp_name_bytes(&rendered, MAX_RENDERED_NAME_BYTES)
    }

    pub fn format_content_filename(&self) -> String {
        clamp_name_bytes(
            &format!("content {}.txt", self.safe_post_id_for_filename()),
            MAX_RENDERED_NAME_BYTES,
        )
    }

    fn user_id_value(&self) -> String {
        sanitize_path_component(if self.user_id.is_empty() {
            self.user
        } else {
            self.user_id
        })
    }

    fn service_value(&self) -> String {
        if self.service.is_empty() {
            "pawchive".to_string()
        } else {
            sanitize_path_component(self.service)
        }
    }

    pub fn format_folder_path_with_template(&self, template: &str) -> String {
        let trimmed = template.trim().trim_matches('/');
        if trimmed.is_empty() {
            return self.format_folder_path();
        }
        let user_val = fallback_str(sanitize_path_component(self.user), "unknown_user");
        let title_val = fallback_str(sanitize_path_component(self.title), self.post_id);
        let date_val = if self.date.is_empty() {
            "unknown_date"
        } else {
            &self.date
        };
        let rendered = self
            .fill_template(
                trimmed,
                [&user_val, date_val, &title_val, &title_val, "", ""],
            )
            .split('/')
            .map(collapse_whitespace)
            .map(|s| sanitize_path_component(&s))
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("/");
        if rendered.is_empty() {
            self.format_folder_path()
        } else {
            rendered
        }
    }

    pub fn format_image_filename_with_template(
        &self,
        index: usize,
        ext: &str,
        template: &str,
    ) -> String {
        self.format_image_filename_with_name(index, ext, self.title, template)
    }

    pub fn format_image_filename_with_name(
        &self,
        index: usize,
        ext: &str,
        name: &str,
        template: &str,
    ) -> String {
        let clean_ext = sanitize_path_component(ext.trim_start_matches('.').trim());
        let trimmed = template.trim();
        if trimmed.is_empty() {
            return safe_download_name(&self.format_image_filename(index, &clean_ext), "image");
        }
        let rendered = sanitize_path_component(&collapse_whitespace(&self.fill_template(
            trimmed,
            [
                &sanitize_path_component(self.user),
                &self.date,
                &sanitize_path_component(self.title),
                &sanitize_path_component(name),
                &index.to_string(),
                &clean_ext,
            ],
        )));
        if rendered.is_empty() {
            return self.format_image_filename(index, &clean_ext);
        }
        let with_ext = ensure_ext_suffix(rendered, &clean_ext);
        safe_download_name(&with_ext, &self.format_image_filename(index, &clean_ext))
    }

    pub fn format_attachment_filename_with_template(
        &self,
        raw_name: &str,
        template: &str,
    ) -> String {
        self.format_attachment_filename_with_index(raw_name, 0, template)
    }

    pub fn format_attachment_filename_with_index(
        &self,
        raw_name: &str,
        index: usize,
        template: &str,
    ) -> String {
        let safe_name = sanitize_path_component(raw_name);
        let trimmed = template.trim();
        if trimmed.is_empty() {
            return safe_download_name(
                &self.format_attachment_filename(raw_name),
                "unnamed_attachment",
            );
        }
        let (_, compound_ext) = crate::media_type::split_filename_stem_and_ext(&safe_name);
        let ext = compound_ext.strip_prefix('.').unwrap_or(compound_ext);
        let rendered = collapse_whitespace(&self.fill_template(
            trimmed,
            [
                &sanitize_path_component(self.user),
                &self.date,
                &sanitize_path_component(self.title),
                &safe_name,
                &index.to_string(),
                ext,
            ],
        ));
        let trimmed_out = rendered.trim().trim_matches(|c| c == '.' || c == ' ');
        let base = if trimmed_out.is_empty() {
            safe_download_name(&safe_name, "unnamed_attachment")
        } else {
            trimmed_out.to_string()
        };
        let with_ext = ensure_ext_suffix(base, ext);
        sanitize_path_component(&safe_download_name(
            &with_ext,
            &safe_download_name(&safe_name, "unnamed_attachment"),
        ))
    }

    fn fill_template(&self, template: &str, values: [&str; 6]) -> String {
        let [user, date, title, name, index, ext] = values;
        let creator = self.user_id_value();
        let service = self.service_value();
        let id = sanitize_path_component(self.post_id);
        let mut out = String::with_capacity(template.len());
        let mut rest = template;
        while let Some(start) = rest.find('{') {
            out.push_str(&rest[..start]);
            let Some(end) = rest[start + 1..].find('}') else {
                out.push_str(&rest[start..]);
                return out;
            };
            let close = start + end + 2;
            let value = match &rest[start + 1..close - 1] {
                "user" | "artist" => user,
                "userID" | "user_id" | "creator_id" | "creator" => &creator,
                "date" => date,
                "year" => self.iso_date_slice(0..4),
                "month" => self.iso_date_slice(5..7),
                "title" => title,
                "id" => &id,
                "name" => name,
                "index" => index,
                "ext" => ext,
                "site" => "pawchive",
                "service" => &service,
                _ => &rest[start..close],
            };
            out.push_str(value);
            rest = &rest[close..];
        }
        out.push_str(rest);
        out
    }
}

fn fallback_str(value: String, fallback: &str) -> String {
    if value.is_empty() {
        fallback.to_string()
    } else {
        value
    }
}

fn collapse_whitespace(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn ensure_ext_suffix(mut name: String, ext: &str) -> String {
    if !ext.is_empty()
        && !name
            .to_lowercase()
            .ends_with(&format!(".{}", ext.to_lowercase()))
    {
        name.push('.');
        name.push_str(ext);
    }
    name
}

fn safe_download_name(raw: &str, fallback: &str) -> String {
    let name = sanitize_path_component(raw);
    if name.is_empty() {
        sanitize_path_component(fallback)
    } else {
        name
    }
}

pub(crate) fn split_bounded_ext(name: &str, max_bytes: usize) -> (&str, &str) {
    let (stem, ext) = crate::media_type::split_filename_stem_and_ext(name);
    if !ext.is_empty() && ext.len() <= max_bytes / 4 {
        (stem, ext)
    } else {
        (name, "")
    }
}

pub(crate) fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    let mut end = max_bytes.min(s.len());
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

pub(super) fn clamp_name_bytes(name: &str, max_bytes: usize) -> String {
    if name.len() <= max_bytes {
        return name.to_string();
    }
    let (stem, ext) = split_bounded_ext(name, max_bytes);
    let prefix = truncate_utf8_bytes(stem, max_bytes.saturating_sub(ext.len()));
    format!("{prefix}{ext}")
}

pub fn sanitize_path_component(raw: &str) -> String {
    let out: String = raw
        .chars()
        .map(|ch| match ch {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    let trimmed = out.trim_matches(|c: char| c.is_whitespace() || c == '.');
    let basename = trimmed.split('.').next().unwrap_or("").to_ascii_uppercase();
    let reserved = matches!(basename.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (basename.len() == 4
            && (basename.starts_with("COM") || basename.starts_with("LPT"))
            && matches!(basename.as_bytes()[3], b'1'..=b'9'));
    let portable = if reserved {
        format!("_{trimmed}")
    } else {
        trimmed.to_string()
    };
    clamp_name_bytes(&portable, MAX_RENDERED_NAME_BYTES)
}
