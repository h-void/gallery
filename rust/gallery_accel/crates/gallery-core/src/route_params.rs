use std::fmt;
use std::marker::PhantomData;

use serde::de::{Error as DeError, Visitor};
use serde::{Deserialize, Deserializer};

type U64Parser<T> = fn(u64) -> Result<Option<T>, &'static str>;

struct LenientOptVisitor<T, F> {
    expecting: &'static str,
    parse_str: F,
    from_bool: Option<fn(bool) -> Option<T>>,
    from_i64: Option<fn(i64) -> Option<T>>,
    from_u64: Option<U64Parser<T>>,
    _marker: PhantomData<T>,
}

impl<'de, T, F> Visitor<'de> for LenientOptVisitor<T, F>
where
    F: FnOnce(&str) -> Result<Option<T>, String>,
{
    type Value = Option<T>;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(self.expecting)
    }

    fn visit_none<E>(self) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_bool<E: DeError>(self, v: bool) -> Result<Self::Value, E> {
        self.from_bool
            .map(|f| Ok(f(v)))
            .unwrap_or_else(|| Err(E::invalid_type(serde::de::Unexpected::Bool(v), &self)))
    }

    fn visit_i64<E: DeError>(self, v: i64) -> Result<Self::Value, E> {
        self.from_i64
            .map(|f| Ok(f(v)))
            .unwrap_or_else(|| Err(E::invalid_type(serde::de::Unexpected::Signed(v), &self)))
    }

    fn visit_u64<E: DeError>(self, v: u64) -> Result<Self::Value, E> {
        self.from_u64
            .map(|f| f(v).map_err(E::custom))
            .unwrap_or_else(|| Err(E::invalid_type(serde::de::Unexpected::Unsigned(v), &self)))
    }

    fn visit_str<E: DeError>(self, v: &str) -> Result<Self::Value, E> {
        (self.parse_str)(v).map_err(E::custom)
    }
}

/// Query-string booleans as sent by the frontend (`1`/`0`, `yes`/`no`, `true`/`false`, empty -> None).
pub fn deserialize_bool_lenient<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<bool>, D::Error> {
    deserializer.deserialize_any(LenientOptVisitor {
        expecting: "a boolean or string representation of a boolean",
        from_bool: Some(Some),
        from_i64: Some(|v| Some(v != 0)),
        from_u64: Some(|v| Ok(Some(v != 0))),
        parse_str: |v: &str| match v.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "t" | "yes" | "y" | "on" => Ok(Some(true)),
            "0" | "false" | "f" | "no" | "n" | "off" => Ok(Some(false)),
            "" => Ok(None),
            _ => Err(format!("invalid boolean string: {v}")),
        },
        _marker: PhantomData,
    })
}

/// Permissive boolean query param (unrecognized string -> None, used by OPDS/Reader).
pub fn deserialize_opt_bool_permissive<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<bool>, D::Error> {
    deserializer.deserialize_any(LenientOptVisitor {
        expecting: "an optional boolean",
        from_bool: Some(Some),
        from_i64: None,
        from_u64: None,
        parse_str: |v: &str| {
            Ok(match v.trim().to_ascii_lowercase().as_str() {
                "1" | "true" | "yes" | "on" => Some(true),
                "0" | "false" | "no" | "off" => Some(false),
                _ => None,
            })
        },
        _marker: PhantomData,
    })
}

/// Optional `i64` query param that treats empty string as `None` and rejects invalid strings.
pub fn deserialize_opt_i64_lenient<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<i64>, D::Error> {
    deserializer.deserialize_any(LenientOptVisitor {
        expecting: "an optional integer or empty string",
        from_bool: None,
        from_i64: Some(Some),
        from_u64: Some(|v| {
            i64::try_from(v)
                .map(Some)
                .map_err(|_| "integer out of range")
        }),
        parse_str: |v: &str| {
            let trimmed = v.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                trimmed
                    .parse::<i64>()
                    .map(Some)
                    .map_err(|_| format!("invalid integer: {v}"))
            }
        },
        _marker: PhantomData,
    })
}

/// Optional positive `u32` query param (empty / 0 / invalid -> `None`).
pub fn deserialize_opt_u32_lenient<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<u32>, D::Error> {
    deserializer.deserialize_any(LenientOptVisitor {
        expecting: "an optional positive integer",
        from_bool: None,
        from_i64: Some(|v| u32::try_from(v).ok().filter(|&n| n > 0)),
        from_u64: Some(|v| Ok(u32::try_from(v).ok().filter(|&n| n > 0))),
        parse_str: |v: &str| Ok(v.trim().parse::<u32>().ok().filter(|&n| n > 0)),
        _marker: PhantomData,
    })
}

/// Optional `usize` query param (empty / invalid -> `None`).
pub fn deserialize_opt_usize_lenient<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<usize>, D::Error> {
    deserializer.deserialize_any(LenientOptVisitor {
        expecting: "an optional integer",
        from_bool: None,
        from_i64: Some(|v| usize::try_from(v).ok()),
        from_u64: Some(|v| Ok(usize::try_from(v).ok())),
        parse_str: |v: &str| Ok(v.trim().parse::<usize>().ok()),
        _marker: PhantomData,
    })
}

#[derive(Deserialize)]
pub struct CandidateQuery {
    pub status: Option<String>,
    #[serde(default, deserialize_with = "deserialize_bool_lenient")]
    pub hide_grouped: Option<bool>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

#[derive(Deserialize)]
pub struct StatusPageQuery {
    pub status: Option<String>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

#[derive(Deserialize)]
pub struct GroupQuery {
    pub status: Option<String>,
    pub sample_limit: Option<i64>,
}

#[derive(Deserialize)]
pub struct LimitQuery {
    pub limit: Option<i64>,
}

#[derive(Deserialize)]
pub struct ArtistIdRequiredQuery {
    pub artist_id: i64,
}

#[derive(Deserialize)]
pub struct ItemsQuery {
    pub artist_id: Option<i64>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
    pub cursor: Option<String>,
    pub sort: Option<String>,
    pub media_type: Option<String>,
    pub tag_id: Option<i64>,
    pub tags: Option<String>,
    pub folder: Option<String>,
    pub date_from: Option<String>,
    pub date_to: Option<String>,
    #[serde(default, deserialize_with = "deserialize_bool_lenient")]
    pub image_only: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_bool_lenient")]
    pub untagged: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_bool_lenient")]
    pub duplicates_only: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_bool_lenient")]
    pub favorite_only: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_bool_lenient")]
    pub inbox: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_bool_lenient")]
    pub undated: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_bool_lenient")]
    pub missing_date: Option<bool>,
    pub search: Option<String>,
    #[serde(default, deserialize_with = "deserialize_bool_lenient")]
    pub search_tags_only: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_bool_lenient")]
    pub archive_only: Option<bool>,
    pub exclude_tags: Option<String>,
    pub tags_mode: Option<String>,
    pub min_width: Option<i64>,
    pub max_width: Option<i64>,
    pub min_height: Option<i64>,
    pub max_height: Option<i64>,
    pub aspect: Option<String>,
    pub min_stars: Option<i64>,
    pub pool_id: Option<i64>,
    pub seed: Option<String>,
}

#[derive(Deserialize)]
pub struct TagSearchQuery {
    pub artist_id: Option<i64>,
    pub search: Option<String>,
    pub limit: Option<usize>,
}

#[derive(Deserialize)]
pub struct CharactersQuery {
    pub search: Option<String>,
}

#[derive(Deserialize)]
pub struct CharacterSummaryQuery {
    pub artist_id: Option<i64>,
    pub model_repo_id: Option<String>,
    pub model_variant: Option<String>,
    pub model_file: Option<String>,
}

#[derive(Deserialize)]
pub struct ArtistReferenceScoreRequest {
    pub dino_embedding: Vec<f32>,
    pub wd14_embedding: Vec<f32>,
    pub dino_weight: Option<f64>,
    pub wd14_weight: Option<f64>,
    pub limit: Option<i64>,
}
