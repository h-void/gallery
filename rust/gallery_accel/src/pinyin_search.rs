//! Search text / pinyin helpers (mirrors `app/sort_utils.py` search_text).
//!
//! Matching is candidate-aware: every Han character may consume the query
//! through ANY of its readings (full syllable or initial), evaluated per
//! character with backtracking instead of materializing an exponential
//! cartesian product. Non-Han characters stay in the compact concatenation so
//! mixed queries like `泳装01` keep matching.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock, RwLock};

use pinyin::{Pinyin, ToPinyinMulti};

/// One value character with its match candidates.
enum CharCandidates {
    /// Han character: every candidate reading (full syllables, lowercase,
    /// tone-free, deduplicated).
    Han(Vec<String>),
    /// Non-Han character matches literally (case-insensitive).
    Literal(char),
}

fn char_candidates(ch: char) -> CharCandidates {
    let mut readings: Vec<String> = match ch.to_pinyin_multi() {
        Some(multi) => multi
            .into_iter()
            .map(|p: Pinyin| p.plain().to_lowercase())
            .collect(),
        None => Vec::new(),
    };
    readings.sort_unstable();
    readings.dedup();
    if readings.is_empty() {
        CharCandidates::Literal(ch.to_lowercase().next().unwrap_or(ch))
    } else {
        CharCandidates::Han(readings)
    }
}

/// Compact the value into match candidates, dropping whitespace (compact
/// matching semantics).
fn value_candidates(value: &str) -> Vec<CharCandidates> {
    value
        .chars()
        .filter(|ch| !ch.is_whitespace())
        .map(char_candidates)
        .collect()
}

/// True when `query[i..]` can be consumed through `chars[j..]`. Memoized on
/// `(i, j)` in a flat 1D table; the answer does not depend on where the
/// substring started, so every start position shares one table.
fn match_from(
    query: &[char],
    chars: &[CharCandidates],
    i: usize,
    j: usize,
    stride: usize,
    memo: &mut [Option<bool>],
) -> bool {
    if i == query.len() {
        return true;
    }
    if j == chars.len() {
        return false;
    }
    let cell = i * stride + j;
    if let Some(cached) = memo[cell] {
        return cached;
    }
    let matched = match &chars[j] {
        CharCandidates::Literal(ch) => {
            query[i] == *ch && match_from(query, chars, i + 1, j + 1, stride, memo)
        }
        CharCandidates::Han(readings) => readings.iter().any(|reading| {
            let syl_len = if reading.is_ascii() {
                reading.len()
            } else {
                reading.chars().count()
            };
            if query[i..].len() >= syl_len
                && query[i..i + syl_len].iter().copied().eq(reading.chars())
                && match_from(query, chars, i + syl_len, j + 1, stride, memo)
            {
                return true;
            }
            // Initial: first character of any candidate reading.
            let initial = reading.chars().next();
            initial == Some(query[i]) && match_from(query, chars, i + 1, j + 1, stride, memo)
        }),
    };
    memo[cell] = Some(matched);
    matched
}

/// The longest query this matcher analyzes.
///
/// The search box is a name field; a query longer than a real name is not a
/// search, it is a way to make the matcher allocate. [`query_matches_value`]
/// sizes a memo table `(query + 1) x (value + 1)` per candidate value, and
/// `GET /api/tags/search` runs it over every tag, so an unbounded query is an
/// allocation and CPU cost controlled entirely by the caller. A name longer
/// than this still matches on the exact-substring path in
/// [`text_matches_search`]; only the per-character fallback ignores the tail.
const MAX_SEARCH_QUERY_CHARS: usize = 64;
const MAX_VALUE_SEARCH_CACHE: usize = 16_384;

struct CachedValueSearch {
    search_text: String,
    candidates: Vec<CharCandidates>,
    first_char_mask: u32,
}

static VALUE_SEARCH_CACHE: OnceLock<RwLock<HashMap<String, Arc<CachedValueSearch>>>> =
    OnceLock::new();

fn char_first_bit(ch: char) -> u32 {
    match ch {
        'a'..='z' => 1u32 << (ch as u8 - b'a'),
        '0'..='9' => 1u32 << 26,
        'ü' => 1u32 << 27,
        _ => 1u32 << 28,
    }
}

fn search_text_from_candidates(trimmed: &str, candidates: &[CharCandidates]) -> String {
    let mut parts: Vec<String> = Vec::with_capacity(6);
    parts.push(trimmed.to_lowercase());
    let mut primary: Vec<String> = Vec::with_capacity(candidates.len());
    let mut primary_initials: Vec<String> = Vec::with_capacity(candidates.len());
    let mut multi: Vec<String> = Vec::with_capacity(candidates.len());
    let mut multi_initials: Vec<String> = Vec::with_capacity(candidates.len());
    for cand in candidates {
        match cand {
            CharCandidates::Han(readings) => {
                let first = &readings[0];
                primary.push(first.clone());
                primary_initials.push(first.chars().next().map(String::from).unwrap_or_default());
                let mut reading_initials: Vec<String> = readings
                    .iter()
                    .filter_map(|reading| reading.chars().next().map(String::from))
                    .collect();
                reading_initials.dedup();
                for reading in readings {
                    multi.push(reading.clone());
                }
                multi_initials.extend(reading_initials);
            }
            CharCandidates::Literal(literal) => {
                let literal = literal.to_lowercase().to_string();
                primary.push(literal.clone());
                primary_initials.push(literal.clone());
                multi.push(literal.clone());
                multi_initials.push(literal);
            }
        }
    }
    if !primary.is_empty() {
        parts.push(primary.join(""));
        parts.push(primary.join(" "));
        parts.push(primary_initials.concat());
        parts.push(multi.join(""));
        parts.push(multi_initials.concat());
    }
    let mut seen = std::collections::BTreeSet::new();
    let mut out = Vec::with_capacity(parts.len());
    for p in parts {
        if seen.insert(p.clone()) {
            out.push(p);
        }
    }
    out.join(" ")
}

fn build_cached_value_search(trimmed: &str) -> CachedValueSearch {
    let candidates = value_candidates(trimmed);
    let search_text = search_text_from_candidates(trimmed, &candidates);
    let mut first_char_mask = 0u32;
    for ch in search_text.chars() {
        if !ch.is_whitespace() {
            first_char_mask |= char_first_bit(ch);
        }
    }
    for cand in &candidates {
        match cand {
            CharCandidates::Literal(ch) => first_char_mask |= char_first_bit(*ch),
            CharCandidates::Han(readings) => {
                for reading in readings {
                    if let Some(first) = reading.chars().next() {
                        first_char_mask |= char_first_bit(first);
                    }
                }
            }
        }
    }
    CachedValueSearch {
        search_text,
        candidates,
        first_char_mask,
    }
}

fn cached_value_search(trimmed: &str) -> Arc<CachedValueSearch> {
    let lock = VALUE_SEARCH_CACHE.get_or_init(|| RwLock::new(HashMap::with_capacity(2048)));
    if let Ok(guard) = lock.read() {
        if let Some(existing) = guard.get(trimmed) {
            return Arc::clone(existing);
        }
    }
    let computed = Arc::new(build_cached_value_search(trimmed));
    if let Ok(mut guard) = lock.write() {
        if guard.len() >= MAX_VALUE_SEARCH_CACHE {
            // Partial eviction (keep ~half) avoids a full cold-cache cliff.
            let drop_target = guard.len() / 2;
            let keys: Vec<String> = guard.keys().take(drop_target).cloned().collect();
            for key in keys {
                guard.remove(&key);
            }
        }
        guard.insert(trimmed.to_string(), Arc::clone(&computed));
    }
    computed
}

fn candidate_matches_char(cand: &CharCandidates, target: char) -> bool {
    match cand {
        CharCandidates::Literal(ch) => *ch == target,
        CharCandidates::Han(readings) => readings.iter().any(|r| r.starts_with(target)),
    }
}

fn query_matches_candidates(query: &[char], chars: &[CharCandidates]) -> bool {
    let query = &query[..query.len().min(MAX_SEARCH_QUERY_CHARS)];
    let Some(&first_q) = query.first() else {
        return true;
    };
    if !chars.iter().any(|c| candidate_matches_char(c, first_q)) {
        return false;
    }
    let stride = chars.len() + 1;
    let mut memo = vec![None; (query.len() + 1) * stride];
    (0..chars.len()).any(|start| {
        candidate_matches_char(&chars[start], first_q)
            && match_from(query, chars, 0, start, stride, &mut memo)
    })
}

/// Candidate-aware compact match of `query` against one value: the query may
/// start anywhere, and every Han character may use any of its readings.
fn query_matches_value(query: &[char], value: &str) -> bool {
    let chars = value_candidates(value);
    query_matches_candidates(query, &chars)
}

pub fn search_text_for_values(values: &[&str]) -> String {
    let mut parts: Vec<String> = Vec::new();
    for value in values {
        let text = value.trim();
        if text.is_empty() {
            continue;
        }
        parts.push(text.to_lowercase());
        // Primary chain: first reading per Han character, non-Han characters
        // kept as-is (`泳装01` -> `yongzhuang01` / `yz01`).
        let mut primary: Vec<String> = Vec::new();
        let mut primary_initials: Vec<String> = Vec::new();
        // Multi chain: every candidate reading interleaved (no cartesian
        // product), non-Han characters kept as-is.
        let mut multi: Vec<String> = Vec::new();
        let mut multi_initials: Vec<String> = Vec::new();
        for ch in text.chars().filter(|ch| !ch.is_whitespace()) {
            match char_candidates(ch) {
                CharCandidates::Han(readings) => {
                    let first = readings[0].clone();
                    primary.push(first.clone());
                    primary_initials
                        .push(first.chars().next().map(String::from).unwrap_or_default());
                    let mut reading_initials: Vec<String> = readings
                        .iter()
                        .filter_map(|reading| reading.chars().next().map(String::from))
                        .collect();
                    reading_initials.dedup();
                    for reading in &readings {
                        multi.push(reading.clone());
                    }
                    multi_initials.extend(reading_initials);
                }
                CharCandidates::Literal(literal) => {
                    let literal = literal.to_lowercase().to_string();
                    primary.push(literal.clone());
                    primary_initials.push(literal.clone());
                    multi.push(literal.clone());
                    multi_initials.push(literal);
                }
            }
        }
        if !primary.is_empty() {
            parts.push(primary.join(""));
            parts.push(primary.join(" "));
            parts.push(primary_initials.concat());
            parts.push(multi.join(""));
            parts.push(multi_initials.concat());
        }
    }
    let mut seen = std::collections::BTreeSet::new();
    let mut out = Vec::new();
    for p in parts {
        if seen.insert(p.clone()) {
            out.push(p);
        }
    }
    out.join(" ")
}

/// Returns cached lowercase + pinyin + initial search text when `value` contains
/// at least one Han character, or an empty string otherwise so ASCII/non-Han
/// payloads avoid serialization overhead.
pub fn cached_pinyin_search_text(value: &str) -> String {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.is_ascii() {
        return String::new();
    }
    if !trimmed.chars().any(|ch| ch.to_pinyin_multi().is_some()) {
        return String::new();
    }
    cached_value_search(trimmed).search_text.clone()
}

/// Precompiled search query shared across loops of candidate strings so
/// `needle` and `compact_query` are normalized once per request instead of per
/// row.
pub(crate) struct PreparedSearchQuery {
    empty: bool,
    needle: String,
    needle_is_ascii: bool,
    compact_query: Vec<char>,
    compact_ascii_needle: Option<String>,
    first_char_bit: u32,
}

impl PreparedSearchQuery {
    pub(crate) fn new(query: &str) -> Self {
        let trimmed_query = query.trim();
        if trimmed_query.is_empty() {
            return Self {
                empty: true,
                needle: String::new(),
                needle_is_ascii: true,
                compact_query: Vec::new(),
                compact_ascii_needle: None,
                first_char_bit: 0,
            };
        }
        let needle =
            if trimmed_query.bytes().any(|b| b.is_ascii_uppercase()) || !trimmed_query.is_ascii() {
                trimmed_query.to_lowercase()
            } else {
                trimmed_query.to_string()
            };
        let needle_is_ascii = needle.is_ascii();
        let compact_query: Vec<char> = needle.chars().filter(|ch| !ch.is_whitespace()).collect();
        let compact_ascii_needle = if needle_is_ascii && !compact_query.is_empty() {
            Some(compact_query.iter().collect())
        } else {
            None
        };
        let first_char_bit = compact_query
            .first()
            .copied()
            .map(char_first_bit)
            .unwrap_or(0);
        Self {
            empty: false,
            needle,
            needle_is_ascii,
            compact_query,
            compact_ascii_needle,
            first_char_bit,
        }
    }

    fn contains_direct(&self, trimmed: &str) -> bool {
        if self.needle_is_ascii && trimmed.is_ascii() {
            return ascii_contains_ignore_case(trimmed.as_bytes(), self.needle.as_bytes());
        }
        if !trimmed.chars().any(char::is_uppercase) {
            trimmed.contains(&self.needle)
        } else {
            trimmed.to_lowercase().contains(&self.needle)
        }
    }

    pub(crate) fn matches_single(&self, value: &str) -> bool {
        if self.empty {
            return true;
        }
        let trimmed = value.trim();
        if trimmed.is_empty() {
            return false;
        }
        if self.contains_direct(trimmed) {
            return true;
        }
        if self.compact_query.is_empty() {
            return false;
        }
        // Pure-ASCII values have no Han readings; short-circuit without
        // touching or polluting `VALUE_SEARCH_CACHE`.
        if trimmed.is_ascii() {
            if !self.needle_is_ascii {
                return false;
            }
            let Some(compact_needle) = self.compact_ascii_needle.as_deref() else {
                return false;
            };
            if !trimmed.bytes().any(|b| b.is_ascii_whitespace())
                && !self.needle.bytes().any(|b| b.is_ascii_whitespace())
            {
                return false;
            }
            let compact_val: String = trimmed
                .bytes()
                .filter(|b| !b.is_ascii_whitespace())
                .map(|b| b.to_ascii_lowercase() as char)
                .collect();
            return compact_val.contains(compact_needle);
        }
        let cached = cached_value_search(trimmed);
        if (cached.first_char_mask & self.first_char_bit) == 0 {
            return false;
        }
        cached.search_text.contains(&self.needle)
            || query_matches_candidates(&self.compact_query, &cached.candidates)
    }
}

fn ascii_contains_ignore_case(haystack: &[u8], lower_needle: &[u8]) -> bool {
    let n = lower_needle.len();
    if n == 0 {
        return true;
    }
    if n > haystack.len() {
        return false;
    }
    let first = lower_needle[0];
    let last_start = haystack.len() - n;
    for i in 0..=last_start {
        if haystack[i].to_ascii_lowercase() == first
            && haystack[i + 1..i + n]
                .iter()
                .zip(&lower_needle[1..])
                .all(|(h, &c)| h.to_ascii_lowercase() == c)
        {
            return true;
        }
    }
    false
}

pub fn text_matches_search(query: &str, values: &[&str]) -> bool {
    let prepared = PreparedSearchQuery::new(query);
    if prepared.empty {
        return true;
    }
    if let [single] = values {
        return prepared.matches_single(single);
    }
    if values.iter().any(|v| prepared.contains_direct(v.trim())) {
        return true;
    }
    let haystack = search_text_for_values(values);
    if haystack.contains(&prepared.needle) {
        return true;
    }
    if prepared.compact_query.is_empty() {
        return false;
    }
    values
        .iter()
        .any(|value| query_matches_value(&prepared.compact_query, value))
}
