//! Shared, checked byte sizes for disk and transfer budgets.

use serde::{Deserialize, Deserializer, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct ByteSize(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct ByteRate(pub std::num::NonZeroU64);

impl<'de> Deserialize<'de> for ByteRate {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        let numerator =
            value.trim().strip_suffix("/s").ok_or_else(|| serde::de::Error::custom("rate must end in /s"))?;
        let bytes = ByteSize::parse(numerator).map_err(serde::de::Error::custom)?;
        Ok(Self(std::num::NonZeroU64::new(bytes.0).expect("positive byte size")))
    }
}

impl ByteSize {
    pub fn parse(text: &str) -> Result<Self, &'static str> {
        let text = text.trim();
        let split = text.find(|c: char| !c.is_ascii_digit()).unwrap_or(text.len());
        let count: u64 = text[..split].parse().map_err(|_| "require a positive integer byte size")?;
        let multiplier = match text[split..].trim() {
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
        let bytes = count.checked_mul(multiplier).ok_or("byte size overflows u64")?;
        if bytes == 0 {
            return Err("byte size must be positive");
        }
        Ok(Self(bytes))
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

#[cfg(test)]
mod tests;
