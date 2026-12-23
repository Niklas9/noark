//! Cooperative cancellation and completion tracking for source work.

use std::future::Future;
use std::sync::{Arc, Mutex};

use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use super::SourceError;

#[derive(Clone, Default)]
pub struct Control {
    pub(crate) token: CancellationToken,
    activities: Arc<Mutex<Vec<oneshot::Receiver<()>>>>,
    pub raw: Option<crate::disk::RawWatch>,
}

impl std::fmt::Debug for Control {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Control").field("cancelled", &self.token.is_cancelled()).finish_non_exhaustive()
    }
}

struct Activity(Option<oneshot::Sender<()>>);
impl Drop for Activity {
    fn drop(&mut self) {
        let _ = self.0.take().expect("activity owns completion").send(());
    }
}

impl Control {
    pub fn new(raw: Option<crate::disk::RawWatch>) -> Self {
        Self { raw, ..Self::default() }
    }
    pub fn cancel(&self) {
        self.token.cancel();
    }

    pub fn check(&self, additional: u64) -> Result<(), SourceError> {
        if self.token.is_cancelled() {
            return Err(SourceError::Cancelled);
        }
        if let Some(raw) = &self.raw {
            raw.check(additional).map_err(|e| SourceError::Io(e.into_io()))?;
        }
        Ok(())
    }

    fn register(&self) -> Activity {
        let (tx, rx) = oneshot::channel();
        self.activities.lock().expect("activity lock").push(rx);
        Activity(Some(tx))
    }

    /// Call after dropping the owned production future. Parents can register
    /// children while completing, so drain again after each batch.
    pub async fn wait(&self) {
        loop {
            let batch = std::mem::take(&mut *self.activities.lock().expect("activity lock"));
            if batch.is_empty() {
                return;
            }
            for done in batch {
                let _ = done.await;
            }
        }
    }

    pub fn spawn<T: Send + 'static>(
        &self,
        future: impl Future<Output = T> + Send + 'static,
    ) -> oneshot::Receiver<T> {
        let activity = self.register();
        let (tx, rx) = oneshot::channel();
        tokio::spawn(async move {
            let value = future.await;
            // A dropped consumer must release temp guards before completion.
            drop(tx.send(value));
            drop(activity);
        });
        rx
    }

    pub async fn blocking<T: Send + 'static>(
        &self,
        job: impl FnOnce() -> Result<T, SourceError> + Send + 'static,
    ) -> Result<T, SourceError> {
        let activity = self.register();
        let (tx, rx) = oneshot::channel();
        tokio::task::spawn_blocking(move || {
            drop(tx.send(job()));
            drop(activity);
        });
        receive(rx).await
    }
}

pub(crate) async fn receive<T>(rx: oneshot::Receiver<Result<T, SourceError>>) -> Result<T, SourceError> {
    rx.await.map_err(|_| SourceError::Other("source worker stopped".into()))?
}

#[cfg(test)]
mod tests;
