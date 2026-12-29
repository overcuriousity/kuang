//! What the loops beside the conversations have in common.

use std::collections::{HashMap, HashSet};
use std::panic::AssertUnwindSafe;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use futures_util::FutureExt;
use oc_kit::OcError;
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::error::Error;

const SHORTEST_PAUSE: Duration = Duration::from_secs(5);
const LONGEST_PAUSE: Duration = Duration::from_secs(10 * 60);

/// A loop that runs until it is told to stop.
pub(crate) struct Looping {
    name: &'static str,
    stopping: CancellationToken,
    task: Mutex<Option<JoinHandle<()>>>,
}

impl Looping {
    /// `work` is dropped wherever it is when it has to stop, so what it has saved must be enough to go on from.
    pub(crate) fn start(name: &'static str, work: impl Future<Output = ()> + Send + 'static) -> Self {
        Self::start_until(name, |stopping| async move {
            stopping.run_until_cancelled_owned(work).await;
        })
    }

    /// For work that ends by itself soon after the token is cancelled.
    pub(crate) fn start_until<F>(name: &'static str, work: impl FnOnce(CancellationToken) -> F) -> Self
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let stopping = CancellationToken::new();
        let task = tokio::spawn(work(stopping.clone()));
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

/// How long to wait after this many failures and one more.
pub(crate) fn pause(failures: u32) -> Duration {
    SHORTEST_PAUSE.saturating_mul(2_u32.saturating_pow(failures)).min(LONGEST_PAUSE)
}

/// Work for several chats side by side, never twice at once for the same one. A chat whose work has failed rests for a
/// while, longer each time.
pub(crate) struct Lanes {
    most: usize,
    tasks: JoinSet<(i64, Result<(), Error>)>,
    busy: HashSet<i64>,
    /// The failures in a row, and when the rest after the last one is over.
    failed: HashMap<i64, (u32, Instant)>,
}

impl Lanes {
    pub(crate) fn new(most: usize) -> Self {
        Self { most, tasks: JoinSet::new(), busy: HashSet::new(), failed: HashMap::new() }
    }

    /// Does nothing when the chat is busy or rests, or when no lane is free. All of these end with [`Lanes::ended`] or
    /// at [`Lanes::next`], so whoever looks again then misses nothing.
    pub(crate) fn start(&mut self, chat: i64, work: impl Future<Output = Result<(), Error>> + Send + 'static) {
        let rests = self.failed.get(&chat).is_some_and(|(_, over)| *over > Instant::now());
        if rests || self.busy.len() >= self.most || !self.busy.insert(chat) {
            return;
        }
        self.tasks.spawn(async move { (chat, guarded(work).await) });
    }

    /// Returns once some work has ended, and never while there is none.
    pub(crate) async fn ended(&mut self) {
        match self.tasks.join_next().await {
            Some(Ok((chat, done))) => self.note(chat, done),
            Some(Err(error)) => tracing::error!(%error, "the work for a chat was broken off"),
            None => std::future::pending().await,
        }
    }

    fn note(&mut self, chat: i64, done: Result<(), Error>) {
        self.busy.remove(&chat);
        let Err(error) = done else {
            self.failed.remove(&chat);
            return;
        };
        let failures = self.failed.get(&chat).map_or(0, |(failures, _)| *failures);
        let pause = pause(failures);
        tracing::error!(chat, %error, "the work for this chat has failed and is tried again in {} s", pause.as_secs());
        self.failed.insert(chat, (failures.saturating_add(1), Instant::now() + pause));
    }

    /// When the next rest is over.
    pub(crate) fn next(&self) -> Option<Instant> {
        let now = Instant::now();
        self.failed.values().map(|(_, over)| *over).filter(|over| *over > now).min()
    }

    /// Breaks off what has not ended after this time.
    pub(crate) async fn finish(mut self, patience: Duration) {
        let all = async {
            while !self.tasks.is_empty() {
                self.ended().await;
            }
        };
        if tokio::time::timeout(patience, all).await.is_err() {
            self.tasks.shutdown().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[test]
    fn pauses_grow_up_to_ten_minutes() {
        let seconds: Vec<u64> = [0, 1, 2, 6, 7, 40, u32::MAX].map(|n| pause(n).as_secs()).into();
        assert_eq!(seconds, [5, 10, 20, 320, 600, 600, 600]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_chat_is_worked_for_once_at_a_time_and_rests_after_a_failure() {
        let runs = Arc::new(AtomicUsize::new(0));
        let work = |fails: bool| {
            let runs = runs.clone();
            async move {
                runs.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_secs(1)).await;
                if fails { Err(Error::Impossible) } else { Ok(()) }
            }
        };
        let mut lanes = Lanes::new(2);
        for chat in [1, 1, 2, 3] {
            lanes.start(chat, work(chat == 1));
        }
        lanes.ended().await;
        lanes.ended().await;
        assert_eq!(runs.load(Ordering::SeqCst), 2);

        lanes.start(1, work(true));
        assert!(lanes.tasks.is_empty());
        assert_eq!(lanes.next(), Some(Instant::now() + Duration::from_secs(5)));
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(lanes.next(), None);
        lanes.start(1, work(true));
        lanes.ended().await;
        assert_eq!(lanes.next(), Some(Instant::now() + Duration::from_secs(10)));
        tokio::time::sleep(Duration::from_secs(10)).await;
        lanes.start(1, work(false));
        lanes.ended().await;
        assert_eq!((lanes.next(), lanes.failed.len()), (None, 0));
    }

    #[tokio::test(start_paused = true)]
    async fn the_end_waits_for_what_is_under_way_but_not_for_long() {
        for (takes, ends) in [(4, 1), (6, 0)] {
            let ended = Arc::new(AtomicUsize::new(0));
            let mut lanes = Lanes::new(1);
            let counted = ended.clone();
            lanes.start(1, async move {
                tokio::time::sleep(Duration::from_secs(takes)).await;
                counted.fetch_add(1, Ordering::SeqCst);
                Ok(())
            });
            lanes.finish(Duration::from_secs(5)).await;
            assert_eq!(ended.load(Ordering::SeqCst), ends);
        }
    }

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
