//! Checked byte sizes and human durations for budgets and limits.

use std::fmt;

use jiff::{SignedDuration, Span, SpanRelativeTo};
use serde::{Deserialize, Deserializer};

/// A positive byte count written as an integer or `"10GiB"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct ByteSize(pub u64);

impl ByteSize {
    pub fn parse(text: &str) -> Result<Self, &'static str> {
        let text = text.trim();
        let split = text.find(|c: char| !c.is_ascii_digit()).unwrap_or(text.len());
        let count: u64 = text[..split].parse().map_err(|_| "require a positive integer byte size")?;
        let multiplier: u64 = match text[split..].trim() {
            "" | "B" => 1,
            "kB" => 1_000,
            "MB" => 1_000_000,
            "GB" => 1_000_000_000,
            "TB" => 1_000_000_000_000,
            "KiB" => 1 << 10,
            "MiB" => 1 << 20,
            "GiB" => 1 << 30,
            "TiB" => 1 << 40,
            _ => return Err("unknown byte unit; use B, kB, MB, GB, TB, KiB, MiB, GiB or TiB"),
        };
        match count.checked_mul(multiplier) {
            None => Err("byte size overflows u64"),
            Some(0) => Err("byte size must be positive"),
            Some(bytes) => Ok(Self(bytes)),
        }
    }
}

impl<'de> Deserialize<'de> for ByteSize {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Input {
            Integer(u64),
            Text(String),
        }
        match Input::deserialize(deserializer)? {
            Input::Integer(value) if value > 0 => Ok(Self(value)),
            Input::Integer(_) => Err(serde::de::Error::custom("byte size must be positive")),
            Input::Text(value) => Self::parse(&value).map_err(serde::de::Error::custom),
        }
    }
}

/// A positive duration written as `6h`, `1h 30m`, `2d` (24-hour days) or `PT6H`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Duration {
    raw: String,
    value: SignedDuration,
}

impl Duration {
    pub fn parse(raw: &str) -> Result<Self, String> {
        let value = match raw.parse::<SignedDuration>() {
            Ok(value) => value,
            Err(_) => raw
                .parse::<Span>()
                .and_then(|span| span.to_duration(SpanRelativeTo::days_are_24_hours()))
                .map_err(|_| format!("invalid duration `{raw}`"))?,
        };
        if value.is_zero() || value.is_negative() {
            return Err(format!("invalid duration `{raw}`: must be positive"));
        }
        Ok(Self { raw: raw.into(), value })
    }

    pub fn signed(&self) -> SignedDuration {
        self.value
    }

    pub fn to_std(&self) -> std::time::Duration {
        self.value.unsigned_abs()
    }
}

impl fmt::Display for Duration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.raw)
    }
}

impl<'de> Deserialize<'de> for Duration {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::parse(&String::deserialize(deserializer)?).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests;
