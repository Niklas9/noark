use super::*;
use std::sync::Arc;

#[tokio::test(start_paused = true)]
async fn aggregate_credit_is_bounded_and_preserves_fractional_rates() {
    let limiter = Limiter::new(NonZeroU64::new(1000).unwrap());
    assert_eq!(limiter.chunk_size(), 100);
    let start = Instant::now();
    limiter.consume(BURST as usize).await;
    assert_eq!(start.elapsed(), Duration::ZERO);
    for _ in 0..10 {
        limiter.consume(100).await;
    }
    assert!(start.elapsed() >= Duration::from_secs(1));
    tokio::time::advance(Duration::from_secs(1000)).await;
    let restart = Instant::now();
    limiter.consume(BURST as usize).await;
    limiter.consume(1).await;
    assert!(restart.elapsed() >= Duration::from_millis(1));
    assert_eq!(limiter.minimum_time(BURST + 1), Duration::from_millis(1));
    assert_eq!(limiter.minimum_time(BURST), Duration::ZERO);
    let tiny = Limiter::new(NonZeroU64::new(1).unwrap());
    assert_eq!(tiny.chunk_size(), 1);
    assert_eq!(tiny.minimum_time(u64::MAX), Duration::from_secs(u64::MAX - BURST));
    let fast = Limiter::new(NonZeroU64::new(u64::MAX).unwrap());
    assert_eq!(fast.chunk_size(), BURST as usize / 2);
    assert_eq!(fast.capacity(), u64::MAX / 1000 * 20);
    // Capacity is the larger of the minimum burst and 20 ms of the rate.
    assert_eq!(limiter.capacity(), BURST);
    assert_eq!(Limiter::new(NonZeroU64::new(100_000_000).unwrap()).capacity(), 2_000_000);
}

#[tokio::test(start_paused = true)]
async fn late_wake_ups_keep_the_credit_they_earned() {
    // 100 MB/s: 32 KiB chunks need well under a timer tick; capacity is 2 MB.
    let limiter = Limiter::new(NonZeroU64::new(100_000_000).unwrap());
    let chunk = limiter.chunk_size();
    for _ in 0..limiter.capacity() as usize / chunk {
        limiter.consume(chunk).await;
    }
    // A waiter that oversleeps 10 ms finds 1 MB earned, not one chunk's worth.
    tokio::time::advance(Duration::from_millis(10)).await;
    let woke = Instant::now();
    for _ in 0..1_000_000 / chunk {
        limiter.consume(chunk).await;
    }
    assert_eq!(Instant::now(), woke, "no further wait was needed");
    assert_eq!(limiter.minimum_time(2_000_000 + 100_000_000), Duration::from_secs(1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fast_links_get_close_to_their_configured_rate_in_real_time() {
    // With a capacity of one chunk, real timer lateness cut 100 MB/s to about a quarter.
    let rate = 100_000_000u64;
    let limiter = Arc::new(Limiter::new(NonZeroU64::new(rate).unwrap()));
    let total = 40_000_000u64;
    let started = std::time::Instant::now();
    let workers: Vec<_> = (0..4)
        .map(|_| {
            let limiter = limiter.clone();
            tokio::spawn(async move {
                let chunk = limiter.chunk_size();
                for _ in 0..(total / 4) as usize / chunk {
                    limiter.consume(chunk).await;
                }
            })
        })
        .collect();
    for worker in workers {
        worker.await.unwrap();
    }
    let elapsed = started.elapsed().as_secs_f64();
    let ideal = (total - limiter.capacity()) as f64 / rate as f64;
    assert!(elapsed >= ideal * 0.95, "faster than the rate: {elapsed}s for {ideal}s");
    assert!(elapsed <= ideal * 1.5 + 0.05, "far below the configured rate: {elapsed}s for {ideal}s");
}

#[tokio::test(start_paused = true)]
async fn fifo_waiters_and_cancellation_do_not_lose_credit_or_starve_small_bodies() {
    let limiter = Arc::new(Limiter::new(NonZeroU64::new(10).unwrap()));
    limiter.consume(BURST as usize).await;
    let blocked = {
        let limiter = limiter.clone();
        tokio::spawn(async move { limiter.consume(10).await })
    };
    tokio::task::yield_now().await;
    blocked.abort();
    assert!(blocked.await.unwrap_err().is_cancelled());
    let start = Instant::now();
    let (send, mut receive) = tokio::sync::mpsc::unbounded_channel();
    let mut tasks = Vec::new();
    for id in 0..4 {
        let limiter = limiter.clone();
        let send = send.clone();
        tasks.push(tokio::spawn(async move {
            limiter.consume(1).await;
            send.send(id).unwrap();
        }));
        tokio::task::yield_now().await;
    }
    for id in 0..4 {
        assert_eq!(receive.recv().await, Some(id));
    }
    for task in tasks {
        task.await.unwrap();
    }
    assert!(start.elapsed() >= Duration::from_millis(400));
    assert!(start.elapsed() < Duration::from_secs(1));
}
