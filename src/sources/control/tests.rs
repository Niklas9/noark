use super::*;

#[tokio::test]
async fn blocking_cancellation_waits_for_scratch_cleanup() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_owned();
    let control = Control::default();
    assert!(format!("{control:?}").contains("cancelled: false"));
    let worker = control.clone();
    let (started, ready) = oneshot::channel();
    let mut future = Box::pin(control.blocking(move || {
        let file = tempfile::NamedTempFile::new_in(path)?;
        started.send(()).unwrap();
        loop {
            if worker.check(0).is_err() {
                return Ok(file);
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }));
    tokio::select! { _ = ready => {}, _ = &mut future => panic!("ended before cancellation") }
    control.cancel();
    drop(future);
    control.wait().await;
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    assert!(matches!(control.check(0), Err(SourceError::Cancelled)));
}

#[tokio::test]
async fn panics_release_completion_and_children_are_drained() {
    let control = Control::new(None);
    let result = control.blocking(|| -> Result<(), SourceError> { panic!("worker panic") }).await;
    assert!(matches!(result, Err(SourceError::Other(_))));
    let child = control.clone();
    control.spawn(async move {
        let result = child.spawn(async { Ok::<_, SourceError>(7) });
        assert_eq!(receive(result).await.unwrap(), 7);
    });
    control.wait().await;
    assert!(control.activities.lock().unwrap().is_empty());
}
