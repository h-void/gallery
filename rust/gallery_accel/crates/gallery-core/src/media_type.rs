//! Media type classification and folder date extraction.

use regex::Regex;
use std::sync::OnceLock;

const IMAGE: &[&str] = &[
    "png", "jpg", "jpeg", "jpe", "jfif", "gif", "webp", "bmp", "tiff", "tif", "avif", "heic",
    "heif",
];
const VIDEO: &[&str] = &[
    "mp4", "mkv", "mov", "webm", "avi", "wmv", "m4v", "mpg", "mpeg", "ts", "m2ts", "flv", "3gp",
];
const SOURCE: &[&str] = &["psd", "psb", "clip", "kra", "tga", "dds"];
const ARCHIVE: &[&str] = &["rar", "zip", "7z", "cbz", "cbr", "tar", "gz", "bz2", "xz"];
const TEXT: &[&str] = &["txt", "md", "html", "htm"];
const PART_ARCHIVE_EXTS: &[&str] = &["rar", "zip", "7z"];

fn ext_in(list: &[&str], ext: &str) -> bool {
    list.iter().any(|&e| e.eq_ignore_ascii_case(ext))
}

pub fn media_type_for_file(filename: &str) -> Option<&'static str> {
    let (_, ext) = filename.rsplit_once('.').unwrap_or(("", filename));
    for (list, kind) in [
        (IMAGE, "image"),
        (VIDEO, "video"),
        (SOURCE, "source"),
        (TEXT, "text"),
    ] {
        if ext_in(list, ext) {
            return Some(kind);
        }
    }
    if is_secondary_archive_volume(filename) {
        return None;
    }
    (is_primary_split_archive(filename) || ext_in(ARCHIVE, ext)).then_some("archive")
}

/// Parse `<stem>.<arch_ext>.<3-4 digits>` -> `(arch_ext, volume_number)`.
fn parse_numeric_split_volume(filename: &str) -> Option<(&str, u32)> {
    let (before_num, digits) = filename.rsplit_once('.')?;
    if !(3..=4).contains(&digits.len()) || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let (stem, arch_ext) = before_num.rsplit_once('.')?;
    (!stem.is_empty() && ext_in(ARCHIVE, arch_ext))
        .then(|| digits.parse::<u32>().ok().map(|n| (arch_ext, n)))
        .flatten()
}

/// Parse `<stem>.part<digits>.<rar|zip|7z>` -> `volume_number`.
fn parse_part_archive_volume(filename: &str) -> Option<u32> {
    let (before_ext, ext) = filename.rsplit_once('.')?;
    if before_ext.is_empty() || !ext_in(PART_ARCHIVE_EXTS, ext) {
        return None;
    }
    let (stem, part_seg) = before_ext.rsplit_once('.')?;
    if stem.is_empty()
        || part_seg.len() <= 4
        || !part_seg
            .get(..4)
            .is_some_and(|p| p.eq_ignore_ascii_case("part"))
    {
        return None;
    }
    let digits = &part_seg[4..];
    digits
        .bytes()
        .all(|b| b.is_ascii_digit())
        .then(|| digits.parse::<u32>().ok())
        .flatten()
}

/// True for first volume of a numeric split archive (`*.7z.001`, `*.zip.001`, etc.).
pub fn is_primary_split_archive(filename: &str) -> bool {
    parse_numeric_split_volume(filename).is_some_and(|(_, n)| n == 1)
}

/// True for primary `.7z` archives (`*.7z`, `*.part1.7z`, `*.7z.001`, `*.7z.0001`).
pub fn is_7z_archive_filename(filename: &str) -> bool {
    if is_secondary_archive_volume(filename) {
        return false;
    }
    let Some((before_ext, ext)) = filename.rsplit_once('.') else {
        return false;
    };
    if before_ext.is_empty() {
        return false;
    }
    ext.eq_ignore_ascii_case("7z")
        || parse_numeric_split_volume(filename)
            .is_some_and(|(arch_ext, n)| n == 1 && arch_ext.eq_ignore_ascii_case("7z"))
}

/// True for non-primary multi-volume archive parts (`.part02.rar`, `.7z.002`, `.z01`, `.r00`, etc.).
pub fn is_secondary_archive_volume(filename: &str) -> bool {
    if let Some(n) = parse_part_archive_volume(filename) {
        return n != 1;
    }
    if let Some((_, n)) = parse_numeric_split_volume(filename) {
        return n != 1;
    }
    let Some((before_ext, ext)) = filename.rsplit_once('.') else {
        return false;
    };
    let eb = ext.as_bytes();
    !before_ext.is_empty()
        && eb.len() >= 3
        && ((eb[0].eq_ignore_ascii_case(&b'z') && eb[1..].iter().all(|b| b.is_ascii_digit()))
            || (eb.len() == 3
                && matches!(eb[0].to_ascii_lowercase(), b'r' | b's' | b't')
                && eb[1].is_ascii_digit()
                && eb[2].is_ascii_digit()))
}

/// True for `.part1.{rar,zip,7z}` (or `.part01.*`).
pub fn is_primary_part_archive(filename: &str) -> bool {
    parse_part_archive_volume(filename) == Some(1)
}

/// True for any multi-volume archive filename (primary or secondary).
pub fn is_archive_volume_filename(filename: &str) -> bool {
    is_primary_split_archive(filename)
        || is_primary_part_archive(filename)
        || is_secondary_archive_volume(filename)
}

/// Split `filename` into `(stem, ext_with_dot)`, preserving compound archive suffixes.
pub fn split_filename_stem_and_ext(filename: &str) -> (&str, &str) {
    static COMPOUND_RE: OnceLock<Regex> = OnceLock::new();
    let re = COMPOUND_RE.get_or_init(|| {
        Regex::new(
            r"(?i)^(.+?)(\.(?:part\d+\.(?:rar|zip|7z)|tar\.(?:gz|bz2|xz|zst|lz4)\.\d{3,4}|(?:7z|zip|rar|tar|gz|bz2|xz)\.\d{3,4}|tar\.(?:gz|bz2|xz|zst|lz4)))$",
        )
        .unwrap()
    });
    if let Some(caps) = re.captures(filename) {
        if let (Some(stem), Some(ext)) = (caps.get(1), caps.get(2)) {
            return (stem.as_str(), ext.as_str());
        }
    }
    match filename.rfind('.') {
        Some(idx) if idx > 0 => (&filename[..idx], &filename[idx..]),
        _ => (filename, ""),
    }
}

pub fn strip_archive_volume_suffix(filename: &str) -> &str {
    split_filename_stem_and_ext(filename).0
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DateValue {
    pub raw: String,
    pub canonical: String,
}

impl DateValue {
    pub fn month_key(&self) -> String {
        self.raw.get(..7).unwrap_or_default().to_string()
    }

    fn full(year: u32, month: u32, day: u32) -> Option<Self> {
        let raw = normalized_full(year, month, day)?;
        Some(Self {
            canonical: raw.clone(),
            raw,
        })
    }

    fn month(year: u32, month: u32) -> Option<Self> {
        let raw = normalized_month(year, month)?;
        Some(Self {
            canonical: format!("{raw}-01"),
            raw,
        })
    }
}

fn days_in_month(year: u32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

fn normalized_full(year: u32, month: u32, day: u32) -> Option<String> {
    ((1..=12).contains(&month) && day >= 1 && day <= days_in_month(year, month))
        .then(|| format!("{year:04}-{month:02}-{day:02}"))
}

fn normalized_month(year: u32, month: u32) -> Option<String> {
    (1..=12)
        .contains(&month)
        .then(|| format!("{year:04}-{month:02}"))
}

fn cap_u32(c: &regex::Captures<'_>, name: &str) -> Option<u32> {
    c.name(name)?.as_str().parse().ok()
}

/// Extract a precision-preserving date from a folder name.
pub fn extract_date_value_from_folder(folder: &str) -> Option<DateValue> {
    if !folder.bytes().any(|b| b.is_ascii_digit()) {
        return None;
    }
    static FULL_PATTERNS: OnceLock<[Regex; 3]> = OnceLock::new();
    static YEAR_MONTH: OnceLock<Regex> = OnceLock::new();
    static SHORT_YEAR: OnceLock<Regex> = OnceLock::new();
    static SNOWFLAKE_ID: OnceLock<Regex> = OnceLock::new();

    let full_patterns = FULL_PATTERNS.get_or_init(|| {
        [
            Regex::new(r"(?:^|\D)(?P<y>(?:19|20)\d{2})[-._](?P<m>1[0-2]|0?[1-9])[-._](?P<d>3[01]|[12]\d|0?[1-9])(?:\D|$)").unwrap(),
            Regex::new(r"(?:^|\D)(?P<y>(?:19|20)\d{2})(?P<m>0[1-9]|1[0-2])(?P<d>[0-2]\d|3[01])(?:\D|$)").unwrap(),
            Regex::new(r"(?:^|[/\\])(?P<y>(?:19|20)\d{2})(?P<m>0[1-9]|1[0-2])[/\\](?P<d>0[1-9]|[12]\d|3[01])(?:[-._\s/\\]|$)").unwrap(),
        ]
    });
    for (idx, re) in full_patterns.iter().enumerate() {
        if let Some(c) = re.captures(folder) {
            let parsed = cap_u32(&c, "y")
                .zip(cap_u32(&c, "m"))
                .zip(cap_u32(&c, "d"))
                .and_then(|((y, m), d)| DateValue::full(y, m, d));
            if parsed.is_some() || idx < 2 {
                return parsed;
            }
        }
    }

    let year_month = YEAR_MONTH.get_or_init(|| {
        Regex::new(r"(?:^|\D)(?P<y>(?:19|20)\d{2})(?P<s>[-/_.])?(?P<m>0?[1-9]|1[0-2])(?:\D|$)")
            .unwrap()
    });
    if let Some(c) = year_month.captures(folder) {
        let matched = c.get(0)?;
        let is_path_boundary = matches!(matched.as_str().chars().last(), Some('/' | '\\'));
        let next = folder
            .get(matched.end()..)
            .and_then(|s| s.chars().next())
            .unwrap_or(' ');
        if !is_path_boundary && next.is_ascii_digit() {
            return None;
        }
        return DateValue::month(cap_u32(&c, "y")?, cap_u32(&c, "m")?);
    }

    let short_year = SHORT_YEAR.get_or_init(|| {
        Regex::new(r"(?:^|[^0-9A-Za-z])(?P<y>2[0-9])(?P<s>[-/_.])(?P<m>0?[1-9]|1[0-2])(?:(?P<s2>[-/_.])(?P<d>0?[1-9]|[12]\d|3[01]))?(?:[^0-9A-Za-z]|$)").unwrap()
    });
    if let Some(c) = short_year.captures(folder) {
        if let (Some(y_short), Some(m)) = (cap_u32(&c, "y"), cap_u32(&c, "m")) {
            let y = 2000 + y_short;
            if let Some(val) = match cap_u32(&c, "d") {
                Some(d) => DateValue::full(y, m, d),
                None if c.name("d").is_none() => DateValue::month(y, m),
                None => None,
            } {
                return Some(val);
            }
        }
    }

    let snowflake_id = SNOWFLAKE_ID.get_or_init(|| Regex::new(r"^[1-9]\d{17,18}$").unwrap());
    for segment in folder.split(['/', '\\']) {
        if !snowflake_id.is_match(segment) {
            continue;
        }
        let Ok(id) = segment.parse::<u64>() else {
            continue;
        };
        let secs = (((id >> 22) + 1288834974657u64) / 1000) as i64;
        if (1288834975..=2082758400).contains(&secs) {
            if let Some(dt) = chrono::DateTime::from_timestamp(secs, 0) {
                let raw = dt.format("%Y-%m-%d").to_string();
                return Some(DateValue {
                    canonical: raw.clone(),
                    raw,
                });
            }
        }
    }
    None
}

pub fn extract_date_from_folder(folder: &str) -> String {
    extract_date_value_from_folder(folder)
        .map(|value| value.canonical)
        .unwrap_or_default()
}

pub fn parse_manual_date_input(input: &str) -> Option<String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(
            r"^(?P<y>(?:19|20)\d{2})-(?P<m>1[0-2]|0?[1-9])(?:-(?P<d>3[01]|[12]\d|0?[1-9]))?$",
        )
        .unwrap()
    });
    let c = re.captures(input.trim())?;
    let (y, m) = (cap_u32(&c, "y")?, cap_u32(&c, "m")?);
    match c.name("d") {
        Some(_) => normalized_full(y, m, cap_u32(&c, "d")?),
        None => normalized_month(y, m),
    }
}
