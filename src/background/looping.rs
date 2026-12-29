//! What the loops beside the conversations have in common.

use std::panic::AssertUnwindSafe;
use std::sync::{Mutex, PoisonError};

use futures_util::FutureExt;
use oc_kit::OcError;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::error::Error;

/// A loop that runs until it is told to stop.
pub(crate) struct Looping {
    name: &'static str,
    stopping: CancellationToken,
    task: Mutex<Option<JoinHandle<()>>>,
}

impl Looping {
    /// `work` is dropped wherever it is when it has to stop, so what it has saved must be enough to go on from.
    pub(crate) fn start(name: &'static str, work: impl Future<Output = ()> + Send + 'static) -> Self {
        let stopping = CancellationToken::new();
        let task = tokio::spawn({
            let stopping = stopping.clone();
            async move {
                stopping.run_until_cancelled_owned(work).await;
            }
        });
        Self { name, stopping, task: Mutex::new(Some(task)) }
    }

    /// Once this returns, nothing new is started.
    pub(crate) async fn shutdown(&self) {
        self.stopping.cancel();
        let task = self.task.lock().unwrap_or_else(PoisonError::into_inner).take();
        if let Some(task) = task
            && let Err(error) = task.await
        {
            tracing::error!(%error, "the {} had stopped before", self.name);
        }
    }
}

/// With a panic as an error, so that it does not end the loop.
pub(crate) async fn guarded<T>(work: impl Future<Output = Result<T, Error>>) -> Result<T, Error> {
    let done = AssertUnwindSafe(work).catch_unwind().await;
    done.unwrap_or_else(|_| Err(OcError::internal("a round of a loop panicked").into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_panic_counts_as_an_error() {
        let panics = async {
            assert!(std::hint::black_box(false), "this panic is part of the test");
            Ok(())
        };
        assert!(guarded(panics).await.is_err());
        assert!(matches!(guarded(async { Err::<(), _>(Error::Impossible) }).await, Err(Error::Impossible)));
        assert!(matches!(guarded(async { Ok(1) }).await, Ok(1)));
    }
}
