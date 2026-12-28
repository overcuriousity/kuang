//! The loop that does what nobody waits for: it keeps the search index up to date. A loop of its own beside the keeper,
//! because a request to a model can take minutes.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use futures_util::future::BoxFuture;
use time::OffsetDateTime;
use tokio::time::Instant;

use super::embed::{Embedder, sentence};
use crate::background::looping::{Looping, guarded};
use crate::config::Settings;
use crate::error::Error;
use crate::llm::LlmError;
use crate::store::Store;
use crate::store::index::Indexed;

/// How often each job is asked when nothing wakes the loop.
const LONGEST: Duration = Duration::from_secs(60);
/// A job that names a time in the past must not keep the loop busy.
const SHORTEST: Duration = Duration::from_secs(1);
const LONGEST_PAUSE_MINUTES: u64 = 60;
/// How many messages are indexed in one transaction.
const MESSAGES: u32 = 500;
/// A text that every embeddings model takes.
const PROBE: &str = "test";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Did {
    /// It is asked again after the others have had their turn.
    Something,
    /// It is asked again when something wakes the loop, and after a minute at the latest.
    Nothing,
    /// As `Nothing`, but not later than at this time.
    NotBefore(OffsetDateTime),
}

/// Work in steps that are each saved in one transaction, because it can be dropped anywhere when the server stops. What
/// there is to do is found out from the tables. No transaction may be open while a model is asked.
pub trait Job: Send + Sync {
    /// For the log.
    fn name(&self) -> &'static str;

    /// Does the next step. After an error the job pauses, 1 minute at first and up to an hour.
    fn next(&self, now: OffsetDateTime) -> impl Future<Output = Result<Did, Error>> + Send;

    /// Forgets what is only in memory, because the index is rebuilt.
    fn start_over(&self) {}
}

/// A [`Job`] that can stand in a list with others.
pub trait AnyJob: Send + Sync {
    fn name(&self) -> &'static str;
    fn next(&self, now: OffsetDateTime) -> BoxFuture<'_, Result<Did, Error>>;
    fn start_over(&self);
}

impl<J: Job> AnyJob for J {
    fn name(&self) -> &'static str {
        Job::name(self)
    }

    fn next(&self, now: OffsetDateTime) -> BoxFuture<'_, Result<Did, Error>> {
        Box::pin(Job::next(self, now))
    }

    fn start_over(&self) {
        Job::start_over(self);
    }
}

pub fn boxed(job: impl Job + 'static) -> Box<dyn AnyJob> {
    Box::new(job)
}

/// What is to be found by a search with these settings.
pub(crate) fn kinds(settings: &Settings) -> Vec<Indexed> {
    let memory = settings.memory.enabled.then_some([Indexed::Memory, Indexed::Message]);
    memory.into_iter().flatten().chain(settings.skills.enabled.then_some(Indexed::Skill)).collect()
}

/// The jobs that these settings ask for. A new one is added here.
pub(crate) fn jobs(store: &Store, settings: &Settings, embedder: Option<&Arc<Embedder>>) -> Vec<Box<dyn AnyJob>> {
    let kinds = kinds(settings);
    let mut jobs = Vec::new();
    if kinds.contains(&Indexed::Message) {
        jobs.push(boxed(Messages::new(store.clone(), &settings.owner)));
    }
    if let Some(embedder) = embedder {
        jobs.push(boxed(Vectors::new(store.clone(), embedder.clone(), kinds)));
    }
    jobs
}

pub struct LibrarianParts {
    /// A clone of the one through which everything else is changed, or its nudges do not arrive.
    pub store: Store,
    pub jobs: Vec<Box<dyn AnyJob>>,
}

pub struct Librarian {
    looping: Looping,
    store: Store,
    starts_over: Arc<AtomicBool>,
}

impl Librarian {
    pub fn start(LibrarianParts { store, jobs }: LibrarianParts) -> Self {
        let starts_over = Arc::new(AtomicBool::new(false));
        let jobs = jobs.into_iter().map(|job| Turn { job, failures: 0, not_before: None }).collect();
        let rounds = Rounds { store: store.clone(), jobs, starts_over: starts_over.clone() };
        Self { looping: Looping::start("librarian", rounds.go_on()), store, starts_over }
    }

    /// To be called after `Store::reset_index`. Ends the pauses, and has the jobs try again what they had given up.
    pub fn start_over(&self) {
        self.starts_over.store(true, Ordering::Release);
        self.store.nudge_librarian();
    }

    /// Once this returns, nothing new is started. A request that is under way is given up.
    pub async fn shutdown(&self) {
        self.looping.shutdown().await;
    }
}

struct Rounds {
    store: Store,
    jobs: Vec<Turn>,
    starts_over: Arc<AtomicBool>,
}

struct Turn {
    job: Box<dyn AnyJob>,
    /// Since it last ended well.
    failures: u32,
    not_before: Option<Instant>,
}

impl Rounds {
    async fn go_on(mut self) {
        loop {
            let wait = self.round().await;
            tokio::select! {
                () = tokio::time::sleep(wait) => {}
                () = self.store.librarian_nudged() => {}
            }
        }
    }

    /// Gives each job one turn, and the time until one of them wants another.
    async fn round(&mut self) -> Duration {
        if self.starts_over.swap(false, Ordering::Acquire) {
            for turn in &mut self.jobs {
                turn.job.start_over();
                (turn.failures, turn.not_before) = (0, None);
            }
        }
        let mut wait = LONGEST;
        for turn in &mut self.jobs {
            wait = wait.min(turn.take().await);
        }
        wait
    }
}

impl Turn {
    async fn take(&mut self) -> Duration {
        if let Some(left) = self.not_before.map(|time| time.saturating_duration_since(Instant::now()))
            && !left.is_zero()
        {
            return left;
        }
        match guarded(async { self.job.next(OffsetDateTime::now_utc()).await }).await {
            Ok(did) => {
                (self.failures, self.not_before) = (0, None);
                match did {
                    Did::Something => Duration::ZERO,
                    Did::Nothing => LONGEST,
                    Did::NotBefore(time) => {
                        Duration::try_from(time - OffsetDateTime::now_utc()).unwrap_or_default().max(SHORTEST)
                    }
                }
            }
            Err(error) => {
                let minutes = 1_u64.checked_shl(self.failures).unwrap_or(u64::MAX).min(LONGEST_PAUSE_MINUTES);
                self.failures += 1;
                let pause = Duration::from_secs(minutes * 60);
                self.not_before = Some(Instant::now() + pause);
                tracing::warn!(job = self.job.name(), minutes, ?error, "a job of the librarian failed and pauses");
                pause
            }
        }
    }
}

/// Makes the earlier messages of the owner ones that can be found.
pub struct Messages {
    store: Store,
    owner: String,
}

impl Messages {
    /// `owner` is the username in `app.owner`.
    pub fn new(store: Store, owner: &str) -> Self {
        Self { store, owner: owner.trim().to_owned() }
    }
}

impl Job for Messages {
    fn name(&self) -> &'static str {
        "messages"
    }

    async fn next(&self, _now: OffsetDateTime) -> Result<Did, Error> {
        Ok(if self.store.index_messages(&self.owner, MESSAGES).await? { Did::Something } else { Did::Nothing })
    }
}

/// Has the vectors made that are missing.
pub struct Vectors {
    store: Store,
    embedder: Arc<Embedder>,
    kinds: Vec<Indexed>,
    /// The texts that the endpoint does not take. Only in memory, so that a restart, perhaps with other settings, tries
    /// them once more. With the text, because that of a skill changes.
    refused: Mutex<HashMap<(Indexed, i64), String>>,
}

impl Vectors {
    pub fn new(store: Store, embedder: Arc<Embedder>, kinds: Vec<Indexed>) -> Self {
        Self { store, embedder, kinds, refused: Mutex::default() }
    }

    fn refused(&self) -> MutexGuard<'_, HashMap<(Indexed, i64), String>> {
        self.refused.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// One batch of those that were not refused.
    async fn missing(&self, kind: Indexed) -> Result<Vec<(i64, String)>, Error> {
        let batch = self.embedder.batch();
        // The refused ones are among the oldest that are missing, so without room for them they would hide the others.
        let most = u32::try_from(batch + self.refused().len()).unwrap_or(u32::MAX);
        let mut missing = self.store.missing_vectors(kind, self.embedder.model(), most).await?;
        let refused = self.refused();
        missing.retain(|(item, text)| refused.get(&(kind, *item)) != Some(text));
        missing.truncate(batch);
        Ok(missing)
    }

    async fn make(&self, kind: Indexed, batch: Vec<(i64, String)>) -> Result<(), Error> {
        let (items, texts): (Vec<i64>, Vec<String>) = batch.into_iter().unzip();
        match self.embedder.documents(&texts).await {
            Ok(vectors) => {
                for (item, vector) in items.into_iter().zip(vectors) {
                    self.store.set_vector(kind, item, self.embedder.model(), &vector).await?;
                }
                Ok(())
            }
            Err(error) if can_be_the_text(&error) => self.make_one_by_one(kind, items, texts).await,
            Err(error) => Err(failure(&error)),
        }
    }

    /// Finds out which of the texts is refused.
    async fn make_one_by_one(&self, kind: Indexed, items: Vec<i64>, texts: Vec<String>) -> Result<(), Error> {
        // An endpoint that takes nothing at all, such as one with another model, says nothing about these texts.
        self.embedder.documents(&[PROBE.to_owned()]).await.map_err(|error| failure(&error))?;
        for (item, text) in items.into_iter().zip(texts) {
            match self.embedder.documents(std::slice::from_ref(&text)).await {
                Ok(vectors) => {
                    for vector in vectors {
                        self.store.set_vector(kind, item, self.embedder.model(), &vector).await?;
                    }
                }
                Err(error) if can_be_the_text(&error) => {
                    let error = sentence(&error);
                    tracing::warn!(?kind, item, error, "has no vector until the next start or /rebuild-index");
                    self.refused().insert((kind, item), text);
                }
                Err(error) => return Err(failure(&error)),
            }
        }
        Ok(())
    }
}

impl Job for Vectors {
    fn name(&self) -> &'static str {
        "vectors"
    }

    async fn next(&self, _now: OffsetDateTime) -> Result<Did, Error> {
        for kind in &self.kinds {
            let batch = self.missing(*kind).await?;
            if !batch.is_empty() {
                self.make(*kind, batch).await?;
                return Ok(Did::Something);
            }
        }
        Ok(Did::Nothing)
    }

    fn start_over(&self) {
        self.refused().clear();
    }
}

/// Whether another text could have an answer. Some servers say 500 to one that is too long, or give a vector that is
/// not one; and many long texts can take too long together.
fn can_be_the_text(error: &LlmError) -> bool {
    match error {
        LlmError::ContextTooLarge | LlmError::BadResponse(_) | LlmError::TimedOut => true,
        LlmError::Status(status) => matches!(status, 400 | 413 | 422 | 500),
        LlmError::RateLimited { .. } | LlmError::Unauthorized | LlmError::Unreachable => false,
    }
}

fn failure(error: &LlmError) -> Error {
    Error::Endpoint(sentence(error))
}
