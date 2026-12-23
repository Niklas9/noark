//! One aggregate payload token bucket per storage client.

use std::num::NonZeroU64;
use std::sync::{Mutex, atomic::AtomicU64};
use std::time::Duration;

use tokio::sync::Semaphore;
use tokio::time::Instant;

/// The smallest credit capacity, and the largest unpaced chunk.
pub const BURST: u64 = 64 * 1024;
const SCALE: u128 = 1_000_000_000;
/// Credit also covers this many milliseconds of the rate. Timers wake late;
/// capacity of only one chunk would discard what was earned meanwhile and
/// leave fast links far below their configured rate.
const LATENESS_MS: u64 = 20;

/// Invocation-wide request payload counters for progress reporting.
#[derive(Debug, Default)]
pub struct Traffic {
    /// Handed to a connection, every retry included.
    pub attempted: AtomicU64,
    /// Remotely acknowledged single PUTs and multipart parts, each counted once.
    pub acknowledged: AtomicU64,
}

#[derive(Debug)]
struct Bucket {
    credit: u128,
    at: Instant,
}

#[derive(Debug)]
pub struct Limiter {
    rate: NonZeroU64,
    /// Byte-nanoseconds: the larger of [`BURST`] and [`LATENESS_MS`] of the rate.
    capacity: u128,
    bucket: Mutex<Bucket>,
    // FIFO arbitration is separate from the state mutex. Cancelling a waiter
    // releases its place; no mutex is held across the timed wait.
    turn: Semaphore,
}

impl Limiter {
    pub fn new(rate: NonZeroU64) -> Self {
        let capacity = u128::from(BURST.max(rate.get() / 1000 * LATENESS_MS)) * SCALE;
        Self {
            rate,
            capacity,
            bucket: Mutex::new(Bucket { credit: capacity, at: Instant::now() }),
            turn: Semaphore::new(1),
        }
    }

    /// The burst allowance in bytes: credit a quiet limiter can hold.
    pub fn capacity(&self) -> u64 {
        u64::try_from(self.capacity / SCALE).expect("capacity fits in bytes")
    }

    /// A tenth of a second of the rate, at most half the smallest capacity, so a
    /// waiter always leaves room for credit earned while it oversleeps.
    pub fn chunk_size(&self) -> usize {
        (self.rate.get() / 10).clamp(1, BURST / 2) as usize
    }

    pub fn minimum_time(&self, bytes: u64) -> Duration {
        let bytes = bytes.saturating_sub(self.capacity());
        let rate = self.rate.get();
        Duration::from_secs(bytes / rate)
            + Duration::from_nanos((u128::from(bytes % rate) * SCALE).div_ceil(u128::from(rate)) as u64)
    }

    pub async fn consume(&self, bytes: usize) {
        let needed = bytes as u128 * SCALE;
        debug_assert!(needed <= self.capacity, "a chunk larger than the capacity could never be sent");
        let _turn = self.turn.acquire().await.expect("limiter is never closed");
        loop {
            let wait = {
                let mut bucket = self.bucket.lock().expect("bucket lock");
                let now = Instant::now();
                let earned =
                    now.duration_since(bucket.at).as_nanos().saturating_mul(u128::from(self.rate.get()));
                bucket.credit = bucket.credit.saturating_add(earned).min(self.capacity);
                bucket.at = now;
                if bucket.credit >= needed {
                    bucket.credit -= needed;
                    return;
                }
                Duration::from_nanos((needed - bucket.credit).div_ceil(u128::from(self.rate.get())) as u64)
            };
            tokio::time::sleep(wait).await;
        }
    }
}

#[cfg(test)]
mod tests;
