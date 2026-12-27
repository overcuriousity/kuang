//! The loop that compares what is saved with the clock and does what is due.

use std::collections::{BTreeSet, HashSet};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use time::OffsetDateTime;
use tokio::sync::Notify;
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::engine::prompt::WorkerTexts;
use crate::engine::{Engine, Runner};
use crate::error::Error;
use crate::store::{Changes, Standing, Store};

/// Until the next look when nothing is due, so that a changed clock is noticed.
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
    pub runner: Runner,
}

/// The only caller of `Store::settle`.
pub struct Keeper {
    stopping: CancellationToken,
    task: Mutex<Option<JoinHandle<()>>>,
}

impl Keeper {
    /// Must come after `recover`.
    pub fn start(parts: KeeperParts) -> Self {
        let stopping = CancellationToken::new();
        let rounds = Rounds { parts, stops: JoinSet::new(), stopping: HashSet::new(), standings: Vec::new() };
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
}

impl Rounds {
    async fn go_on(mut self) {
        loop {
            let wait = match self.round().await {
                Ok(wait) => wait,
                Err(error) => {
                    tracing::error!(%error, "the workers are looked at again in a moment");
                    AFTER_AN_ERROR
                }
            };
            self.rest(wait).await;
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
        let done = self.do_what_is_due(OffsetDateTime::now_utc()).await;
        // Also after an error, because runs change without `settle` too.
        self.tell(done.as_ref().map_or(&[], |changes| &changes.touched)).await?;
        if done?.unfinished {
            return Ok(AFTER_AN_ERROR);
        }
        let Some(due) = self.next_time().await? else { return Ok(LONGEST) };
        // Nothing is left of a time that has passed since, so that the next round comes at once.
        Ok(Duration::try_from(due - OffsetDateTime::now_utc()).unwrap_or_default().min(LONGEST))
    }

    /// Whatever has a time of its own is done here, and `next_time` has to know that time.
    async fn do_what_is_due(&mut self, now: OffsetDateTime) -> Result<Changes, Error> {
        let changes = self.parts.store.settle(now, &WorkerTexts).await?;
        self.carry_out(&changes);
        Ok(changes)
    }

    /// The earliest time at which something becomes due by itself.
    async fn next_time(&self) -> Result<Option<OffsetDateTime>, Error> {
        self.parts.store.next_start().await
    }

    fn carry_out(&mut self, changes: &Changes) {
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
