//! The loop that compares what is saved with the clock and does what is due.

use std::collections::{BTreeSet, HashSet};
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use futures_util::FutureExt;
use oc_kit::OcError;
use time::OffsetDateTime;
use tokio::sync::Notify;
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::config::Settings;
use crate::engine::prompt::WorkerTexts;
use crate::engine::{Engine, Runner};
use crate::error::Error;
use crate::store::{Changes, Standing, Store};

/// How often it looks when nothing is due, so that a changed clock is noticed, and for runs left behind.
const LONGEST: Duration = Duration::from_secs(60);
const AFTER_AN_ERROR: Duration = Duration::from_secs(5);

/// Wakes the keeper. One that comes while it is busy is not lost.
#[derive(Debug, Clone, Default)]
pub struct Nudge(Arc<Notify>);

impl Nudge {
    /// To be called after anything the keeper has to look at.
    pub fn nudge(&self) {
        self.0.notify_one();
    }

    pub(crate) async fn nudged(&self) {
        self.0.notified().await;
    }
}

pub struct KeeperParts {
    pub store: Store,
    pub engine: Arc<Engine>,
    pub settings: Arc<Settings>,
    pub runner: Runner,
    /// Those that `recover` gave. The keeper wakes them.
    pub open_threads: Vec<i64>,
}

/// The only caller of `Store::settle` and `Store::fire_due`.
pub struct Keeper {
    stopping: CancellationToken,
    task: Mutex<Option<JoinHandle<()>>>,
}

impl Keeper {
    /// Must come after `recover`.
    pub fn start(parts: KeeperParts) -> Self {
        let stopping = CancellationToken::new();
        let rounds = Rounds {
            parts,
            stops: JoinSet::new(),
            stopping: HashSet::new(),
            standings: Vec::new(),
            next_look: Instant::now() + LONGEST,
            aligned: false,
        };
        let task = tokio::spawn({
            let stopping = stopping.clone();
            // It can be dropped anywhere: what is saved is found again at the next start.
            async move {
                stopping.run_until_cancelled_owned(rounds.go_on()).await;
            }
        });
        Self { stopping, task: Mutex::new(Some(task)) }
    }

    /// Once this returns, nothing new is started.
    pub async fn shutdown(&self) {
        self.stopping.cancel();
        let task = self.task.lock().unwrap_or_else(PoisonError::into_inner).take();
        if let Some(task) = task
            && let Err(error) = task.await
        {
            tracing::error!(%error, "the keeper had stopped before");
        }
    }
}

struct Rounds {
    parts: KeeperParts,
    /// Beside the loop, because a run can take ten seconds to let go.
    stops: JoinSet<(i64, Result<(), Error>)>,
    /// The runs in `stops`.
    stopping: HashSet<i64>,
    /// What the chats were last told of.
    standings: Vec<Standing>,
    /// For workers left behind.
    next_look: Instant,
    /// The times of the tasks are those of the present time zone.
    aligned: bool,
}

/// With a panic as an error, so that it does not end the loop.
async fn guarded<T>(work: impl Future<Output = Result<T, Error>>) -> Result<T, Error> {
    let done = AssertUnwindSafe(work).catch_unwind().await;
    done.unwrap_or_else(|_| Err(OcError::internal("a round of the keeper panicked").into()))
}

impl Rounds {
    async fn go_on(mut self) {
        if let Err(error) = guarded(self.stop_first()).await {
            tracing::error!(?error, "workers that were cancelled before the start may go on for a moment");
        }
        for thread in std::mem::take(&mut self.parts.open_threads) {
            self.parts.runner.wake(thread);
        }
        loop {
            let wait = match guarded(self.round()).await {
                Ok(wait) => wait,
                Err(error) => {
                    tracing::error!(?error, "the workers are looked at again in a moment");
                    AFTER_AN_ERROR
                }
            };
            self.rest(wait).await;
        }
    }

    /// Ends the workers whose end was asked for before the server stopped, while nothing works on any run yet. Those
    /// that they have started are found once they have ended. One that cannot be ended yet leaves none of the list out.
    async fn stop_first(&self) -> Result<(), Error> {
        loop {
            let stop = self.parts.store.to_stop().await?;
            if stop.is_empty() {
                return Ok(());
            }
            let mut failed = None;
            for run in stop {
                if let Err(error) = self.parts.runner.cancel(run).await {
                    failed = failed.or(Some(error));
                }
            }
            if let Some(error) = failed {
                return Err(error);
            }
        }
    }

    /// Returns after this time, or as soon as there may be something to do.
    async fn rest(&mut self, wait: Duration) {
        let over = tokio::time::sleep(wait);
        tokio::pin!(over);
        loop {
            tokio::select! {
                () = &mut over => return,
                () = self.parts.store.nudged() => return,
                Some(Ok((run, stopped))) = self.stops.join_next() => {
                    self.stopping.remove(&run);
                    if let Err(error) = stopped {
                        tracing::error!(run, %error, "a worker cannot be stopped yet");
                        let again = Instant::now() + AFTER_AN_ERROR;
                        if again < over.deadline() {
                            over.as_mut().reset(again);
                        }
                    }
                }
            }
        }
    }

    /// Does what is due and gives the time until something else is.
    async fn round(&mut self) -> Result<Duration, Error> {
        if Instant::now() >= self.next_look {
            self.take_up_again().await?;
            self.next_look = Instant::now() + LONGEST;
        }
        let done = self.do_what_is_due(OffsetDateTime::now_utc()).await;
        // Also after an error, because runs change without `settle` too.
        self.tell(done.as_ref().map_or(&[], |changes| &changes.touched)).await?;
        if done?.unfinished {
            return Ok(AFTER_AN_ERROR);
        }
        let look = self.next_look.saturating_duration_since(Instant::now());
        let Some(due) = self.next_time().await? else { return Ok(look) };
        // Nothing is left of a time that has passed since, so that the next round comes at once.
        Ok(Duration::try_from(due - OffsetDateTime::now_utc()).unwrap_or_default().min(look))
    }

    /// A thread rests when the database fails. Nobody writes to the thread of a worker who would wake it, and to a chat
    /// with a report or a reminder perhaps for days.
    async fn take_up_again(&self) -> Result<(), Error> {
        for thread in self.parts.store.busy_threads().await? {
            self.parts.runner.wake(thread);
        }
        Ok(())
    }

    /// Whatever has a time of its own is done here, and `next_time` has to know that time.
    async fn do_what_is_due(&mut self, now: OffsetDateTime) -> Result<Changes, Error> {
        let KeeperParts { store, settings, .. } = &self.parts;
        // First, because a task is left out as long as its last workflow is open. The workers of those that fire are
        // released in the next round, which `fire_due` asks for.
        let settled = store.settle(now, &WorkerTexts::new(&settings.checks)).await;
        let aligned = if self.aligned { Ok(()) } else { store.realign_tasks(now, &settings.timezone).await };
        self.aligned = aligned.is_ok();
        let fired = store.fire_due(now, settings).await;
        let (mut changes, mut failed) = (Changes::default(), aligned.err());
        for done in [settled, fired] {
            match done {
                Ok(more) => changes.add(more),
                Err(error) => failed = failed.or(Some(error)),
            }
        }
        self.carry_out(&changes);
        changes.despite(failed)
    }

    /// The earliest time at which something becomes due by itself.
    async fn next_time(&self) -> Result<Option<OffsetDateTime>, Error> {
        let times = [self.parts.store.next_start().await?, self.parts.store.next_due().await?];
        Ok(times.into_iter().flatten().min())
    }

    fn carry_out(&mut self, changes: &Changes) {
        for notice in &changes.notices {
            self.parts.engine.send_notice(notice);
        }
        for run in &changes.queued {
            self.parts.engine.send_queued(run);
        }
        for thread in &changes.wake {
            self.parts.runner.wake(*thread);
        }
        for run in &changes.stop {
            // They are given again until they have ended.
            if self.stopping.insert(*run) {
                let (runner, run) = (self.parts.runner.clone(), *run);
                self.stops.spawn(async move { (run, runner.cancel(run).await) });
            }
        }
    }

    /// Tells the chats whose workers are not as they were the last time, and those of `touched`.
    async fn tell(&mut self, touched: &[i64]) -> Result<(), Error> {
        let standings = self.parts.store.standings().await;
        let mut chats: BTreeSet<i64> = touched.iter().copied().collect();
        if let Ok(standings) = &standings {
            let changed = |a: &[Standing], b: &[Standing]| -> Vec<i64> {
                a.iter().filter(|standing| !b.contains(standing)).map(|standing| standing.thread).collect()
            };
            chats.extend(changed(standings, &self.standings));
            chats.extend(changed(&self.standings, standings));
        }
        for chat in chats {
            self.parts.engine.send_background(chat);
        }
        self.standings = standings?;
        Ok(())
    }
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
