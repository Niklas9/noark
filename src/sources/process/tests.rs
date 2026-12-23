use super::*;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

#[tokio::test]
async fn drains_verbose_stderr_and_stdout_without_growing_buffers() {
    let control = Control::default();
    let output = run(Command::new("sh").args(["-c", "(dd if=/dev/zero bs=65536 count=20 2>/dev/null) >&2; dd if=/dev/zero bs=65536 count=20 2>/dev/null"]), "sh", &control).await.unwrap();
    assert_eq!(output.stdout.len(), DIAGNOSTIC_LIMIT);
    assert_eq!(output.stderr.len(), DIAGNOSTIC_LIMIT);
    control.wait().await;
}

#[tokio::test]
async fn cancellation_and_dropped_consumer_reap_the_direct_child() {
    for cancel in [false, true] {
        let control = Control::default();
        let mut process =
            start(Command::new("sh").args(["-c", "echo $$; sleep 30 & wait"]), "sh", &control).unwrap();
        let mut pid = Vec::new();
        loop {
            let byte = process.stdout.read_u8().await.unwrap();
            if byte == b'\n' {
                break;
            }
            pid.push(byte);
        }
        let pid =
            rustix::process::Pid::from_raw(std::str::from_utf8(&pid).unwrap().parse().unwrap()).unwrap();
        if cancel {
            control.cancel();
            assert!(matches!(receive(process.completion).await, Err(SourceError::Cancelled)));
        } else {
            drop(process);
        }
        tokio::time::timeout(Duration::from_secs(2), control.wait()).await.unwrap();
        assert!(rustix::process::test_kill_process(pid).is_err(), "direct child was reaped");
    }
}

struct Available(AtomicU64);
impl crate::disk::DiskProbe for Available {
    fn sample(&self, _: &std::path::Path) -> std::io::Result<crate::disk::DiskSample> {
        Ok(crate::disk::DiskSample {
            available_bytes: self.0.load(Ordering::SeqCst),
            filesystem_id: 1,
            available_inodes: None,
        })
    }
}

#[tokio::test]
async fn raw_disk_poll_stops_a_running_tool_and_preserves_disk_reason() {
    let available = Arc::new(Available(AtomicU64::new(1000)));
    let control = Control::new(Some(crate::disk::RawWatch {
        probe: available.clone(),
        path: "/unused".into(),
        floor: 100,
    }));
    let process = start(Command::new("sh").args(["-c", "sleep 30"]), "sh", &control).unwrap();
    available.0.store(99, Ordering::SeqCst);
    let error = receive(process.completion).await.unwrap_err();
    assert!(
        matches!(error, SourceError::Io(ref error) if error.get_ref().unwrap().downcast_ref::<crate::disk::DiskError>().unwrap().reason == crate::disk::DiskReason::FreeSpace)
    );
    control.wait().await;
    assert!(start(&mut Command::new("true"), "true", &control).is_err());
}

#[tokio::test]
async fn bounded_output_propagates_read_failure() {
    struct Broken;
    impl AsyncRead for Broken {
        fn poll_read(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            _: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Err(std::io::Error::other("read failure")))
        }
    }
    assert!(bounded_output(Broken).await.is_err());
}

#[tokio::test(start_paused = true)]
async fn auxiliary_commands_have_a_bounded_lifetime() {
    let error =
        crate::sources::run_command(Command::new("sh").args(["-c", "sleep 300"]), "sh").await.unwrap_err();
    assert!(matches!(error, SourceError::Cancelled));
}
