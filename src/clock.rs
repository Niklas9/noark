//! A tiny clock abstraction so tier decisions and object keys are testable.

use jiff::Timestamp;

/// Source of "now". Commands take `&dyn Clock` so tests can inject a fixed time.
pub trait Clock: Send + Sync {
    /// Current instant in UTC.
    fn now(&self) -> Timestamp;
}

/// The real wall clock.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Timestamp {
        Timestamp::now()
    }
}

/// A clock frozen at one instant. Used by tests and by the `test-clock` feature.
#[derive(Debug, Clone, Copy)]
pub struct FixedClock(pub Timestamp);

impl Clock for FixedClock {
    fn now(&self) -> Timestamp {
        self.0
    }
}

/// Build a clock from an optional override string (RFC 3339 / ISO 8601).
///
/// `None` yields the system clock. `Some` yields a [`FixedClock`] or an error
/// if the string does not parse.
pub fn from_override(fake_now: Option<&str>) -> Result<Box<dyn Clock>, jiff::Error> {
    match fake_now {
        None => Ok(Box::new(SystemClock)),
        Some(raw) => Ok(Box::new(FixedClock(raw.parse::<Timestamp>()?))),
    }
}

/// The clock used by commands.
///
/// Only when built with the `test-clock` feature is the `NOARK_FAKE_NOW`
/// environment variable honoured; release builds always use the system clock.
pub fn default_clock() -> Result<Box<dyn Clock>, jiff::Error> {
    let fake = if cfg!(feature = "test-clock") { std::env::var("NOARK_FAKE_NOW").ok() } else { None };
    from_override(fake.as_deref())
}

/// Format a timestamp the way object keys embed it: `YYYY-MM-DDTHHMMSSZ`.
///
/// No colons, so the key is safe on every filesystem after a download.
pub fn key_timestamp(ts: Timestamp) -> String {
    ts.strftime("%Y-%m-%dT%H%M%SZ").to_string()
}

/// One identity per invocation, allocated after taking the writer lock.
pub fn run_id(ts: Timestamp) -> std::io::Result<String> {
    run_id_with(ts, |bytes| getrandom::fill(bytes).map_err(std::io::Error::other))
}

fn run_id_with(
    ts: Timestamp,
    random: impl FnOnce(&mut [u8]) -> std::io::Result<()>,
) -> std::io::Result<String> {
    let mut suffix = [0u8; 16];
    random(&mut suffix)?;
    Ok(format!("{}-{}", key_timestamp(ts), hex::encode(suffix)))
}

#[cfg(test)]
mod tests;
