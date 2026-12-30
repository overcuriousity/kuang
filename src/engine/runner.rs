//! Keeps the runs of every thread going, one after the other, while different threads run side by side.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use oc_kit::OcError;
use tokio::sync::{Semaphore, SemaphorePermit};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::engine::{Advance, Engine};
use crate::error::Error;
use crate::store::{Run, RunKind, RunStatus};

/// How long a stop of a run waits for its step. A command is killed after five seconds, and what it gave still has to be
/// saved.
const LET_GO: Duration = Duration::from_secs(10);
/// How long a stop of the server waits for the steps under way.
const GRACE: Duration = Duration::from_secs(10);
const STOPPED: &str = "An error in Kuang stopped this answer; send the message again.";
/// Read by whoever started it, who may be a model.
const WORKER_STOPPED: &str = "An error in Kuang stopped this worker; start another one if its result is still needed.";

/// The only caller of `Engine::advance`. Clones share the same tasks.
#[derive(Clone)]
pub struct Runner {
    inner: Arc<Inner>,
}

struct Inner {
    engine: Arc<Engine>,
    state: Mutex<State>,
    /// For the workers that run at the same time.
    places: Semaphore,
    stopping: CancellationToken,
}

#[derive(Default)]
struct State {
    /// The threads that have a task, which is what keeps it to one for each.
    busy: HashMap<i64, Busy>,
    tasks: JoinSet<()>,
}

struct Busy {
    /// Woken since the task last looked for work, so that it looks again before it ends.
    woken: bool,
    current: Option<Current>,
}

/// The run that the task of a thread is working on.
struct Current {
    run: i64,
    /// Only cancelled after the run was ended.
    cancel: CancellationToken,
    /// How it was ended with that. The task then sends `Ended`, as its last word on the run.
    stopped: Option<RunStatus>,
    let_go: CancellationToken,
}

impl Runner {
    /// Must come after `recover`, which gives the threads.
    pub fn start(engine: Arc<Engine>, open_threads: Vec<i64>) -> Self {
        let places = Semaphore::new(engine.parts.workers.parallel as usize);
        let inner = Inner { engine, state: Mutex::default(), places, stopping: CancellationToken::new() };
        let runner = Self { inner: Arc::new(inner) };
        for thread in open_threads {
            runner.wake(thread);
        }
        runner
    }

    /// To be called after every change that gives the thread something to do.
    pub fn wake(&self, thread: i64) {
        self.inner.wake(thread);
    }

    /// Ends the run as [`crate::store::Store::stop_run`] does, if it has not ended, and waits until nothing works on it
    /// any more.
    pub async fn cancel(&self, run: i64) -> Result<(), Error> {
        self.stop(run).await.map(drop)
    }

    /// As [`Runner::cancel`]. False when a task still works on the run after all, which can no longer save anything.
    pub(crate) async fn stop(&self, run: i64) -> Result<bool, Error> {
        let inner = self.inner.clone();
        to_the_end(async move { inner.stop(run).await }).await
    }

    /// Lets every step under way end, for a while. What is left then is dealt with by `recover` at the next start.
    pub async fn shutdown(&self) {
        self.inner.stopping.cancel();
        let mut tasks = std::mem::take(&mut self.inner.state().tasks);
        let ended = async { while tasks.join_next().await.is_some() {} };
        if tokio::time::timeout(GRACE, ended).await.is_err() {
            tracing::info!(threads = tasks.len(), "steps that take too long are dropped");
            tasks.shutdown().await;
        }
    }
}

/// Does the work in a task of its own, so that it is done in full also when the caller goes away. A web server drops
/// what it is doing for a request once the browser has gone.
pub(crate) async fn to_the_end<T: Send + 'static>(
    work: impl Future<Output = Result<T, Error>> + Send + 'static,
) -> Result<T, Error> {
    tokio::spawn(work).await.map_err(OcError::internal)?
}

impl Inner {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn wake(self: &Arc<Self>, thread: i64) {
        let mut state = self.state();
        if self.stopping.is_cancelled() {
            return;
        }
        while state.tasks.try_join_next().is_some() {}
        match state.busy.entry(thread) {
            Entry::Occupied(mut busy) => busy.get_mut().woken = true,
            Entry::Vacant(free) => {
                free.insert(Busy { woken: true, current: None });
                state.tasks.spawn(self.clone().tend(thread));
            }
        }
    }

    async fn tend(self: Arc<Self>, thread: i64) {
        while self.has_work(thread) {
            self.work(thread).await;
        }
    }

    /// Looks and gives the thread free in one, so that a `wake` either is seen here or starts a new task.
    fn has_work(&self, thread: i64) -> bool {
        let mut state = self.state();
        let woken = state.busy.get_mut(&thread).is_some_and(|busy| std::mem::take(&mut busy.woken));
        if !woken {
            state.busy.remove(&thread);
        }
        woken
    }

    /// Takes run after run until there is none, one waits, or the database fails.
    async fn work(&self, thread: i64) {
        while !self.stopping.is_cancelled() {
            let run = match self.engine.store().next_run(thread).await {
                Ok(Some(run)) => run,
                Ok(None) => return,
                Err(error) => {
                    tracing::error!(thread, %error, "the next run cannot be read; the thread rests until it is woken");
                    return;
                }
            };
            let (cancel, let_go) = (CancellationToken::new(), CancellationToken::new());
            if let Some(busy) = self.state().busy.get_mut(&thread) {
                busy.current =
                    Some(Current { run: run.id, cancel: cancel.clone(), stopped: None, let_go: let_go.clone() });
            }
            let ended = tokio::select! {
                biased;
                () = cancel.cancelled() => false,
                // Given back when the run ends or waits, so that a worker does not keep out those it waits for.
                _place = self.place(&run) => self.drive(&run, &cancel).await,
            };
            let current = self.state().busy.get_mut(&thread).and_then(|busy| busy.current.take());
            let stopped = current.and_then(|current| current.stopped);
            if let Some(status) = stopped {
                self.engine.send_ended(&run, status, None);
            }
            let_go.cancel();
            if !ended && stopped.is_none() {
                return;
            }
        }
    }

    /// Nothing for a run that needs none.
    async fn place(&self, run: &Run) -> Option<SemaphorePermit<'_>> {
        if run.kind != RunKind::Worker {
            return None;
        }
        // Somebody may have ended it before `current` named it, whose cancellation has not come here then.
        if self.engine.store().run(run.id).await.is_ok_and(|run| run.status.has_ended()) {
            return None;
        }
        self.places.acquire().await.ok()
    }

    /// True when the run has ended.
    async fn drive(&self, run: &Run, cancel: &CancellationToken) -> bool {
        while !self.stopping.is_cancelled() {
            match self.step(run.id, cancel).await {
                Ok(Advance::Again) if cancel.is_cancelled() => return true,
                Ok(Advance::Again) => {}
                Ok(Advance::Waiting) => return false,
                Ok(Advance::Ended(_)) => return true,
                Err(error) => return self.fail(run, &error).await,
            }
        }
        false
    }

    /// In a task of its own, so that a panic costs only this run. The set stops the task when it is dropped.
    async fn step(&self, run: i64, cancel: &CancellationToken) -> Result<Advance, Error> {
        let (engine, cancel) = (self.engine.clone(), cancel.clone());
        let mut task = JoinSet::new();
        task.spawn(async move { engine.advance(run, &cancel).await });
        match task.join_next().await {
            Some(Ok(advanced)) => advanced,
            Some(Err(panic)) => Err(OcError::internal(panic).into()),
            None => Err(Error::Impossible),
        }
    }

    async fn fail(&self, run: &Run, error: &Error) -> bool {
        tracing::error!(run = run.id, ?error, "a run was stopped by an error");
        // Nobody else can do what the text says, or needs to know it.
        let is_owners = async {
            let username = self.engine.store().username(run).await;
            username.is_ok_and(|username| self.engine.parts.path.is_owner(&username))
        };
        let sentence = match (error, run.kind) {
            (Error::Database(_), _) if is_owners.await => &error.to_string(),
            (_, RunKind::Worker) => WORKER_STOPPED,
            (_, RunKind::Chat | RunKind::Notice | RunKind::Nightly) => STOPPED,
        };
        let ended = self.engine.end_run(run, RunStatus::Failed, Some(sentence)).await;
        if let Err(error) = &ended {
            tracing::error!(run = run.id, %error, "the run cannot be ended; its thread rests until it is woken");
        }
        ended.is_ok()
    }

    async fn stop(self: Arc<Self>, run: i64) -> Result<bool, Error> {
        let run = self.engine.store().run(run).await?;
        // First, so that it counts also when the server stops now.
        let ended = self.engine.store().stop_run(run.id).await?;
        let let_go = {
            let mut state = self.state();
            let current = state.busy.get_mut(&run.thread_id).and_then(|busy| busy.current.as_mut());
            current.filter(|current| current.run == run.id).map(|current| {
                if ended.is_some() {
                    current.stopped = ended;
                    current.cancel.cancel();
                }
                current.let_go.clone()
            })
        };
        let gone = match let_go {
            Some(let_go) => tokio::time::timeout(LET_GO, let_go.cancelled()).await.is_ok(),
            None => {
                if let Some(status) = ended {
                    self.engine.send_ended(&run, status, None);
                }
                true
            }
        };
        if !gone {
            tracing::warn!(run = run.id, "a cancelled run is still being worked on");
        }
        // It may have been waiting for a decision, with others behind it.
        self.wake(run.thread_id);
        Ok(gone)
    }
}
