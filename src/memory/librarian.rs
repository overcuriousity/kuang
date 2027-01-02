//! The loop that does what nobody waits for: it keeps the search index up to date, and asks a model what is to be
//! learned from what was said and done. A loop of its own beside the keeper,
//! because a request to a model can take minutes.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use futures_util::future::BoxFuture;
use oc_kit::OcError;
use time::OffsetDateTime;
use tokio::time::Instant;

use super::draft::{DraftParts, Drafts};
use super::embed::{Embedder, sentence};
use super::harvest::{Harvest, HarvestParts};
use super::merge::{MergeParts, Merges};
use super::pairs::{PairParts, Pairs};
use super::unjudged::{Unjudged, UnjudgedParts};
use crate::background::looping::{Looping, guarded};
use crate::config::Settings;
use crate::dream::association::Association;
use crate::dream::forecasts::{self, ForecastParts, Forecasts, IsBehind};
use crate::dream::material::Remembered;
use crate::dream::prediction::Prediction;
use crate::dream::schema::Schema;
use crate::dream::{DreamParts, Dreams, Registered};
use crate::error::Error;
use crate::evolution::cases::{CaseParts, Cases};
use crate::evolution::causes::{CauseParts, Causes};
use crate::evolution::effects::{EffectParts, Effects};
use crate::evolution::loops::dreams::{Dreaming, DreamingParts};
use crate::evolution::loops::judges::{AFTER_START, Judges, JudgesParts};
use crate::evolution::loops::memories::{Memories, Sources};
use crate::evolution::loops::skills::{Skills, SkillsParts};
use crate::evolution::loops::tasks::{Tasks, TasksParts};
use crate::evolution::loops::telling::{Telling, TellingParts};
use crate::evolution::night::{Housekeeping, HousekeepingParts};
use crate::evolution::verdicts::{VerdictParts, Verdicts};
use crate::llm::LlmError;
use crate::service::ServiceParts;
use crate::store::Store;
use crate::store::index::{Indexed, NewVector};

/// How often each job is asked when nothing wakes the loop.
const LONGEST: Duration = Duration::from_secs(60);
/// A job that names a time in the past must not keep the loop busy.
const SHORTEST: Duration = Duration::from_secs(1);
/// How long runs can hold up a job that wants a model. On a server that always has something to do, it would otherwise
/// never have its turn.
const LONGEST_WAIT: Duration = Duration::from_secs(60 * 60);
/// How often a request to a model looks whether a run wants to have that.
const LOOK: Duration = Duration::from_millis(250);
const LONGEST_PAUSE_MINUTES: u64 = 60;
/// How many messages are indexed in one transaction.
const MESSAGES: u32 = 500;
/// The same for runs.
const RUNS: u32 = 500;
/// How often in a row a job may say that it did something. That much work done at once is followed by a pause too.
const MOST_IN_A_ROW: u32 = 1000;
/// How often a text may fail alone, each time after a pause, before it is left out.
const MOST_FAILURES: u32 = 3;
/// A text that every embeddings model takes.
const PROBE: &str = "test";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Did {
    /// It is asked again at once, after the others have had their turn. So it must have come closer to its end, by what
    /// it has saved or by what it has given up. Said a thousand times in a row, it counts as an error.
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

    /// Of a job that asks a language model, or that has much to do which nobody waits for: whether it has something to do
    /// now. Then the librarian calls `next` only in a quiet moment, and drops it when a run begins. The job needs nothing
    /// of its own for that.
    fn wants_model(&self, _now: OffsetDateTime) -> impl Future<Output = Result<bool, Error>> + Send {
        async { Ok(false) }
    }

    /// Forgets what is only in memory, because the index is rebuilt.
    fn start_over(&self) {}

    /// Whether somebody has asked for the job since this was last called. That ends its pause.
    fn is_asked_for(&self) -> bool {
        false
    }
}

/// The step that [`Job::wants_model`] has found, for the call of [`Job::next`] with the same time, so that it is looked
/// for once in each turn.
pub(crate) struct Planned<S>(Mutex<Option<(OffsetDateTime, Option<S>)>>);

impl<S> Default for Planned<S> {
    fn default() -> Self {
        Self(Mutex::new(None))
    }
}

impl<S> Planned<S> {
    fn kept(&self) -> MutexGuard<'_, Option<(OffsetDateTime, Option<S>)>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn keep(&self, now: OffsetDateTime, step: Option<S>) {
        *self.kept() = Some((now, step));
    }

    /// Nothing if none was looked for at this time. What is kept can be had once.
    pub(crate) fn take(&self, now: OffsetDateTime) -> Option<Option<S>> {
        self.kept().take().filter(|(at, _)| *at == now).map(|(_, step)| step)
    }
}

/// A [`Job`] that can stand in a list with others.
pub trait AnyJob: Send + Sync {
    fn name(&self) -> &'static str;
    fn next(&self, now: OffsetDateTime) -> BoxFuture<'_, Result<Did, Error>>;
    fn wants_model(&self, now: OffsetDateTime) -> BoxFuture<'_, Result<bool, Error>>;
    fn start_over(&self);
    fn is_asked_for(&self) -> bool;
}

impl<J: Job> AnyJob for J {
    fn name(&self) -> &'static str {
        Job::name(self)
    }

    fn next(&self, now: OffsetDateTime) -> BoxFuture<'_, Result<Did, Error>> {
        Box::pin(Job::next(self, now))
    }

    fn wants_model(&self, now: OffsetDateTime) -> BoxFuture<'_, Result<bool, Error>> {
        Box::pin(Job::wants_model(self, now))
    }

    fn start_over(&self) {
        Job::start_over(self);
    }

    fn is_asked_for(&self) -> bool {
        Job::is_asked_for(self)
    }
}

pub fn boxed(job: impl Job + 'static) -> Box<dyn AnyJob> {
    Box::new(job)
}

/// What is to be found by a search with these settings.
pub(crate) fn kinds(settings: &Settings) -> Vec<Indexed> {
    let memory = settings.memory.enabled.then_some([Indexed::Memory, Indexed::Message]);
    let skills = settings.skills.enabled.then_some(Indexed::Skill);
    // Only the drafts look for runs. Switched on later, they find all from before.
    let runs = (settings.skills.enabled && settings.skills.draft).then_some(Indexed::Run);
    memory.into_iter().flatten().chain(skills).chain(runs).collect()
}

/// The jobs that these settings ask for. A new one is added here.
pub(crate) fn jobs(parts: &ServiceParts, is_behind: IsBehind) -> Vec<Box<dyn AnyJob>> {
    let ServiceParts { store, settings, embedder, .. } = parts;
    let kinds = kinds(settings);
    // First, so that the others find all of it in its place.
    let mut jobs = vec![boxed(LeftWaiting::new(store.clone()))];
    if settings.checks.learned {
        jobs.push(boxed(Unjudged::new(UnjudgedParts {
            store: store.clone(),
            decider: parts.decider.clone(),
            redactor: parts.redactor.clone(),
            engine: parts.engine.clone(),
            timezone: settings.timezone.clone(),
            memories: settings.memory.enabled,
            skills: settings.skills.enabled,
        })));
    }
    if settings.looks_back() {
        let (engine, owner) = (parts.engine.clone(), settings.owner.trim().to_owned());
        jobs.push(boxed(Verdicts::new(VerdictParts { store: store.clone(), engine, owner: owner.clone() })));
        if settings.memory.enabled {
            let (decider, redactor) = (parts.decider.clone(), parts.redactor.clone());
            jobs.push(boxed(Effects::new(EffectParts { store: store.clone(), decider, redactor, owner })));
        }
    }
    // Before the other loops, which count by what is known of the judges.
    if settings.measures_judges() {
        let judges = JudgesParts {
            store: store.clone(),
            engine: parts.engine.clone(),
            decider: parts.decider.clone(),
            remembering: parts.remembering.clone(),
            settings: settings.clone(),
            after_start: AFTER_START,
        };
        match Judges::new(judges, OffsetDateTime::now_utc()) {
            Ok(judges) => jobs.push(boxed(judges)),
            // Only if an example that comes with Kuang is broken, which a test looks at.
            Err(error) => tracing::error!(%error, "the judges are not measured"),
        }
    }
    if settings.evolution.enabled && settings.memory.enabled {
        jobs.push(boxed(Memories::new(store.clone())));
        if settings.weighs_sources() {
            jobs.push(boxed(Sources::new(store.clone())));
        }
    }
    if settings.evolution.enabled && settings.skills.enabled {
        let (store, decider, redactor) = (store.clone(), parts.decider.clone(), parts.redactor.clone());
        let owner = settings.owner.trim().to_owned();
        if settings.checks.afterwards {
            let (store, decider, redactor) = (store.clone(), decider.clone(), redactor.clone());
            jobs.push(boxed(Causes::new(CauseParts { store, decider, redactor, owner: owner.clone() })));
        }
        let (backends, prompt) = (parts.remembering.clone(), parts.prompts.revise.clone());
        jobs.push(boxed(Skills::new(SkillsParts { store, owner, decider, backends, prompt, redactor })));
    }
    if settings.evolution.cases && settings.looks_back() {
        jobs.push(boxed(Cases::new(CaseParts {
            store: store.clone(),
            owner: settings.owner.trim().to_owned(),
            workspace: parts.engine.toolbox().sandbox().workspace().to_owned(),
            backends: parts.remembering.clone(),
            prompt: parts.prompts.case.clone(),
            redactor: parts.redactor.clone(),
        })));
    }
    if settings.evolution.enabled {
        jobs.push(boxed(Tasks::new(TasksParts {
            store: store.clone(),
            owner: settings.owner.trim().to_owned(),
            decider: parts.decider.clone(),
            backends: parts.remembering.clone(),
            prompt: parts.prompts.task_rewrite.clone(),
            redactor: parts.redactor.clone(),
            engine: parts.engine.clone(),
            timezone: settings.timezone.clone(),
        })));
    }
    if kinds.contains(&Indexed::Message) {
        jobs.push(boxed(Messages::new(store.clone(), &settings.owner)));
    }
    let drafts = kinds.contains(&Indexed::Run);
    if drafts {
        jobs.push(boxed(Runs::new(store.clone(), &settings.owner)));
    }
    let doubts = Doubts::default();
    if let Some(embedder) = embedder {
        jobs.push(boxed(Vectors::new(store.clone(), embedder.clone(), kinds, doubts.clone())));
    }
    if settings.memory.enabled && settings.memory.harvest {
        jobs.push(boxed(Harvest::new(HarvestParts {
            store: store.clone(),
            owner: settings.owner.trim().to_owned(),
            backends: parts.remembering.clone(),
            decider: parts.decider.clone(),
            prompt: parts.prompts.harvest.clone(),
            redactor: parts.redactor.clone(),
        })));
    }
    if let Some(embedder) = embedder.as_ref().filter(|_| settings.memory.enabled && settings.memory.merge) {
        jobs.push(boxed(Merges::new(MergeParts {
            store: store.clone(),
            embedder: embedder.clone(),
            backends: parts.remembering.clone(),
            decider: parts.decider.clone(),
            prompt: parts.prompts.merge.clone(),
            redactor: parts.redactor.clone(),
        })));
    }
    if drafts {
        jobs.push(boxed(Drafts::new(DraftParts {
            store: store.clone(),
            owner: settings.owner.trim().to_owned(),
            embedder: embedder.clone(),
            doubts,
            backends: parts.remembering.clone(),
            decider: parts.decider.clone(),
            prompt: parts.prompts.draft.clone(),
            redactor: parts.redactor.clone(),
        })));
    }
    // After the loops, so that it has what they have just done.
    if settings.evolution.enabled {
        jobs.push(boxed(Telling::new(TellingParts {
            store: store.clone(),
            owner: settings.owner.trim().to_owned(),
            engine: parts.engine.clone(),
            night: settings.evolution.night,
            timezone: settings.timezone.clone(),
        })));
    }
    if settings.dreams() {
        let dreaming = DreamingParts {
            store: store.clone(),
            backends: parts.remembering.clone(),
            prompt: parts.prompts.dream_rewrite.clone(),
            redactor: parts.redactor.clone(),
            phases: phases(parts).iter().map(Registered::prompt).collect(),
            timezone: settings.timezone.clone(),
            seed: String::new(),
        };
        let parts = ForecastParts {
            store: store.clone(),
            owner: settings.owner.trim().to_owned(),
            timezone: settings.timezone.clone(),
            after_start: forecasts::AFTER_START,
            is_behind,
        };
        jobs.push(boxed(Forecasts::new(parts, OffsetDateTime::now_utc())));
        // Before the night, so that it draws by what is known.
        jobs.push(boxed(Dreaming::new(dreaming)));
    }
    // Last, so that nothing goes that one of the others was still about to take up.
    if settings.evolution.housekeeping {
        jobs.push(boxed(Housekeeping::new(HousekeepingParts {
            store: store.clone(),
            files: parts.files.clone(),
            workspace: parts.engine.toolbox().sandbox().workspace().to_owned(),
            window: settings.evolution.night,
            timezone: settings.timezone.clone(),
            asks: settings.looks_back(),
            asks_causes: settings.evolution.enabled && settings.skills.enabled && settings.checks.afterwards,
            nights: parts.nights.clone(),
            retires: settings.evolution.enabled && settings.memory.enabled,
            pairs: (settings.evolution.enabled && settings.memory.enabled && settings.memory.merge).then(|| {
                Pairs::new(PairParts {
                    store: store.clone(),
                    embedder: embedder.clone(),
                    backends: parts.remembering.clone(),
                    decider: parts.decider.clone(),
                    prompt: parts.prompts.merge.clone(),
                    redactor: parts.redactor.clone(),
                })
            }),
            dreams: settings.dreams().then(|| {
                Dreams::new(DreamParts {
                    store: store.clone(),
                    backends: parts.remembering.clone(),
                    redactor: parts.redactor.clone(),
                    phases: phases(parts),
                    requests: settings.evolution.dream_requests,
                })
            }),
        })));
    }
    jobs
}

/// The ways in which Kuang dreams. A new one is added here.
fn phases(ServiceParts { store, settings, embedder, prompts, .. }: &ServiceParts) -> Vec<Registered> {
    let (owner, timezone) = (settings.owner.trim().to_owned(), settings.timezone.clone());
    let language = settings.language.clone();
    let prediction = Prediction { store: store.clone(), owner, timezone, language };
    let mut phases = vec![Registered::new(prediction, prompts.dream_prediction.clone())];
    // Each of these makes memories of memories.
    if settings.dreams_of_memories() {
        let remembered = Remembered { store: store.clone(), embedder: embedder.clone(), seed: String::new() };
        phases.push(Registered::new(Association::new(remembered.clone()), prompts.dream_association.clone()));
        phases.push(Registered::new(Schema::new(remembered), prompts.dream_schema.clone()));
    }
    phases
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
    pub fn start(parts: LibrarianParts) -> Self {
        Self::with_longest_wait(parts, LONGEST_WAIT)
    }

    /// For tests, which cannot wait for an hour.
    pub fn with_longest_wait(LibrarianParts { store, jobs }: LibrarianParts, longest_wait: Duration) -> Self {
        let starts_over = Arc::new(AtomicBool::new(false));
        let jobs = jobs.into_iter().map(Turn::new).collect();
        let rounds = Rounds { store: store.clone(), jobs, longest_wait, starts_over: starts_over.clone() };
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
    longest_wait: Duration,
    starts_over: Arc<AtomicBool>,
}

struct Turn {
    job: Box<dyn AnyJob>,
    /// Since it last ended well.
    failures: u32,
    /// How often it did something since it last did not.
    in_a_row: u32,
    not_before: Option<Instant>,
    /// Since when it wants a model without having had its answer.
    due_since: Option<Instant>,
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
                let job = &turn.job;
                let done = guarded(async {
                    job.start_over();
                    Ok(())
                });
                if let Err(error) = done.await {
                    tracing::error!(job = job.name(), ?error, "a job of the librarian could not start over");
                }
                (turn.failures, turn.not_before) = (0, None);
            }
        }
        let mut wait = LONGEST;
        for turn in &mut self.jobs {
            wait = wait.min(turn.take(&self.store, self.longest_wait).await);
        }
        wait
    }
}

impl Turn {
    fn new(job: Box<dyn AnyJob>) -> Self {
        Self { job, failures: 0, in_a_row: 0, not_before: None, due_since: None }
    }

    /// Nothing if it gave way to a run. A model may be on the same hardware as that of the chats, and nobody should wait
    /// for an answer because of what nobody waits for.
    async fn step(&mut self, store: &Store, longest_wait: Duration) -> Result<Option<Did>, Error> {
        let now = OffsetDateTime::now_utc();
        if !self.job.wants_model(now).await? {
            self.due_since = None;
            return self.job.next(now).await.map(Some);
        }
        let until = *self.due_since.get_or_insert_with(Instant::now) + longest_wait;
        let can_wait = || Instant::now() < until;
        if can_wait() && store.is_working().await? {
            return Ok(None);
        }
        let run_wants_it = async {
            while can_wait() {
                tokio::time::sleep(LOOK).await;
                if can_wait() && matches!(store.is_working().await, Ok(true)) {
                    return;
                }
            }
            std::future::pending().await
        };
        let did = tokio::select! {
            biased;
            did = self.job.next(now) => did,
            // If the job had just saved its answer, `due_since` is that of work that is done, and what it has to ask
            // next waits less than the longest wait. Only the job could tell, and it is not worth asking it.
            () = run_wants_it => return Ok(None),
        };
        self.due_since = None;
        did.map(Some)
    }

    async fn take(&mut self, store: &Store, longest_wait: Duration) -> Duration {
        if self.job.is_asked_for() {
            (self.failures, self.not_before) = (0, None);
        }
        if let Some(left) = self.not_before.map(|time| time.saturating_duration_since(Instant::now()))
            && !left.is_zero()
        {
            return left;
        }
        let did = match guarded(self.step(store, longest_wait)).await {
            Ok(Some(did)) => Ok(did),
            // The end of the run wakes the loop.
            Ok(None) => {
                let waited = self.due_since.map_or(Duration::ZERO, |since| since.elapsed());
                return longest_wait.saturating_sub(waited).min(LONGEST);
            }
            Err(error) => Err(error),
        };
        self.in_a_row = if matches!(did, Ok(Did::Something)) { self.in_a_row + 1 } else { 0 };
        let did = if self.in_a_row < MOST_IN_A_ROW {
            did
        } else {
            self.in_a_row = 0;
            Err(OcError::internal("it was busy for too long without a pause").into())
        };
        match did {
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

/// Puts in use what still waits for the owner's approval from before an update. Nothing is made like that any more, and
/// undoing does not make it wait again, so each is taken up once.
pub struct LeftWaiting {
    store: Store,
}

impl LeftWaiting {
    pub fn new(store: Store) -> Self {
        Self { store }
    }
}

impl Job for LeftWaiting {
    fn name(&self) -> &'static str {
        "left waiting"
    }

    /// All in one turn, because the other jobs are to come after it.
    async fn next(&self, now: OffsetDateTime) -> Result<Did, Error> {
        while self.store.use_waiting_memory(now).await? || self.store.use_waiting_version(now).await? {}
        Ok(Did::Nothing)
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

/// Makes the runs of the owner that were confirmed ones that can be found, by what they were for.
pub struct Runs {
    store: Store,
    owner: String,
}

impl Runs {
    /// `owner` is the username in `app.owner`.
    pub fn new(store: Store, owner: &str) -> Self {
        Self { store, owner: owner.trim().to_owned() }
    }
}

impl Job for Runs {
    fn name(&self) -> &'static str {
        "runs"
    }

    async fn next(&self, _now: OffsetDateTime) -> Result<Did, Error> {
        Ok(if self.store.index_runs(&self.owner, RUNS).await? { Did::Something } else { Did::Nothing })
    }
}

/// Has the vectors made that are missing.
///
/// When a batch fails, any of its texts can be the reason, and some even end the endpoint. So each of them is doubtful
/// from then on and is sent alone, after all others. One that is refused is left out at once. Any other failure can
/// pass, so it is followed by a pause, and only the third one of the same text leaves it out.
pub struct Vectors {
    store: Store,
    embedder: Arc<Embedder>,
    kinds: Vec<Indexed>,
    doubts: Doubts,
    too_large: Mutex<TooLarge>,
}

/// The texts that a failed batch has made doubtful. The drafts look here for which runs there will be no vector.
///
/// Only in memory, so that a restart, perhaps with other settings, tries all of them once more.
#[derive(Clone, Default)]
pub struct Doubts {
    texts: Arc<Mutex<HashMap<(Indexed, i64), Doubt>>>,
    is_endpoint_gone: Arc<AtomicBool>,
}

impl Doubts {
    fn all(&self) -> MutexGuard<'_, HashMap<(Indexed, i64), Doubt>> {
        self.texts.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether the endpoint gave no answer the last time. Otherwise each vector that is missing is made before long, or
    /// its text is left out.
    pub(crate) fn is_endpoint_gone(&self) -> bool {
        self.is_endpoint_gone.load(Ordering::Relaxed)
    }

    fn note_endpoint(&self, is_gone: bool) {
        self.is_endpoint_gone.store(is_gone, Ordering::Relaxed);
    }

    /// Those of this kind that get no vector until the next start or `/rebuild-index`.
    pub(crate) fn left_out(&self, kind: Indexed) -> HashSet<i64> {
        let doubts = self.all();
        let left_out = doubts.iter().filter(|((of, _), doubt)| *of == kind && doubt.failures >= MOST_FAILURES);
        left_out.map(|((_, item), _)| *item).collect()
    }
}

/// Batches that were refused as too large. Only once the endpoint has taken each text of one alone is it known that
/// none of them is too long.
#[derive(Default)]
struct TooLarge {
    /// Of each batch the texts that have not been taken yet.
    batches: Vec<HashSet<(Indexed, i64)>>,
    /// It was logged, so that it is not logged again with each batch.
    told: bool,
}

struct Doubt {
    /// That of a skill changes, and then the doubt is over.
    text: String,
    /// Alone, while the endpoint took another text. From [`MOST_FAILURES`] on it is left out.
    failures: u32,
}

/// What has no vector.
struct Missing {
    kind: Indexed,
    item: i64,
    text: String,
}

impl Vectors {
    pub fn new(store: Store, embedder: Arc<Embedder>, kinds: Vec<Indexed>, doubts: Doubts) -> Self {
        Self { store, embedder, kinds, doubts, too_large: Mutex::default() }
    }

    fn doubtful(&self) -> MutexGuard<'_, HashMap<(Indexed, i64), Doubt>> {
        self.doubts.all()
    }

    fn too_large(&self) -> MutexGuard<'_, TooLarge> {
        self.too_large.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Says what to do when a batch was too large and none of its texts is.
    fn note_taken(&self, text: (Indexed, i64)) {
        let mut too_large = self.too_large();
        for batch in &mut too_large.batches {
            batch.remove(&text);
        }
        let before = too_large.batches.len();
        too_large.batches.retain(|batch| !batch.is_empty());
        if too_large.batches.len() < before && !too_large.told {
            too_large.told = true;
            let error = sentence(&LlmError::ContextTooLarge);
            tracing::warn!(error, "a batch of texts was refused, so they are sent one by one");
        }
    }

    /// How often this text has failed, or nothing if there is no doubt about it.
    fn failures(&self, missing: &Missing) -> Option<u32> {
        let doubtful = self.doubtful();
        let doubt = doubtful.get(&(missing.kind, missing.item)).filter(|doubt| doubt.text == missing.text)?;
        Some(doubt.failures)
    }

    fn doubt(&self, Missing { kind, item, text }: Missing, failures: u32) {
        self.doubtful().insert((kind, item), Doubt { text, failures });
    }

    /// The oldest of this kind, enough for one batch besides those that are doubtful.
    async fn missing(&self, kind: Indexed) -> Result<Vec<Missing>, Error> {
        let most = u32::try_from(self.embedder.batch() + self.doubtful().len()).unwrap_or(u32::MAX);
        let missing = self.store.missing_vectors(kind, self.embedder.model(), most).await?;
        Ok(missing.into_iter().map(|(item, text)| Missing { kind, item, text }).collect())
    }

    /// They are all of one kind.
    async fn ask(&self, texts: &[Missing]) -> Result<Result<(), LlmError>, Error> {
        let asked: Vec<String> = texts.iter().map(|missing| missing.text.clone()).collect();
        let vectors = match self.embedder.documents(&asked).await {
            Ok(vectors) => vectors,
            Err(error) => return Ok(Err(error)),
        };
        self.doubts.note_endpoint(false);
        let vectors: Vec<_> = texts
            .iter()
            .zip(vectors)
            .map(|(Missing { kind, item, text }, vector)| NewVector { kind: *kind, item: *item, text, vector })
            .collect();
        self.store.set_vectors(self.embedder.model(), &vectors).await?;
        Ok(Ok(()))
    }

    /// An endpoint that takes nothing at all, such as one with another model, says nothing about a text.
    async fn probe(&self) -> Result<(), LlmError> {
        let answer = self.embedder.documents(&[PROBE.to_owned()]).await.map(|_| ());
        self.doubts.note_endpoint(answer.is_err());
        answer
    }

    async fn blame(&self, error: &LlmError) -> Blame {
        let blame = self.who_is_to_blame(error).await;
        match blame {
            Blame::Text => self.doubts.note_endpoint(false),
            Blame::Endpoint => self.doubts.note_endpoint(true),
            // The next request says it.
            Blame::Unclear => {}
        }
        blame
    }

    async fn who_is_to_blame(&self, error: &LlmError) -> Blame {
        match error {
            LlmError::ContextTooLarge | LlmError::Status(400 | 413 | 422) => Blame::Text,
            LlmError::Unreachable => Blame::Endpoint,
            // Most often about the key, but a filter in front of the endpoint can say it about a text.
            LlmError::Unauthorized | LlmError::RateLimited { .. } => {
                if self.probe().await.is_ok() {
                    Blame::Unclear
                } else {
                    Blame::Endpoint
                }
            }
            LlmError::TimedOut | LlmError::BadResponse(_) | LlmError::Status(_) => Blame::Unclear,
        }
    }

    /// The batch is not empty.
    async fn make(&self, mut batch: Vec<Missing>) -> Result<(), Error> {
        let Err(error) = self.ask(&batch).await? else { return Ok(()) };
        let blame = self.blame(&error).await;
        if blame == Blame::Endpoint {
            return Err(failure(&error));
        }
        if error == LlmError::ContextTooLarge && batch.len() > 1 {
            let texts = batch.iter().map(|missing| (missing.kind, missing.item)).collect();
            self.too_large().batches.push(texts);
        }
        let first = batch.remove(0);
        for missing in batch {
            self.doubt(missing, 0);
        }
        if blame == Blame::Text {
            return self.make_alone(first, 0).await;
        }
        self.doubt(first, 0);
        Err(failure(&error))
    }

    async fn make_alone(&self, missing: Missing, failures: u32) -> Result<(), Error> {
        let (kind, item) = (missing.kind, missing.item);
        // Before the text, because that may end the endpoint.
        if let Err(error) = self.probe().await {
            self.doubt(missing, failures);
            return Err(failure(&error));
        }
        let Err(error) = self.ask(std::slice::from_ref(&missing)).await? else {
            self.doubtful().remove(&(kind, item));
            self.note_taken((kind, item));
            return Ok(());
        };
        let blame = self.blame(&error).await;
        let failures = match blame {
            Blame::Text => MOST_FAILURES,
            Blame::Unclear => failures + 1,
            Blame::Endpoint => failures,
        };
        self.doubt(missing, failures);
        if failures >= MOST_FAILURES {
            self.too_large().batches.retain(|batch| !batch.contains(&(kind, item)));
            let error = sentence(&error);
            tracing::warn!(?kind, item, error, "has no vector until the next start or /rebuild-index");
        }
        if blame == Blame::Text { Ok(()) } else { Err(failure(&error)) }
    }
}

impl Job for Vectors {
    fn name(&self) -> &'static str {
        "vectors"
    }

    /// Sends one batch, or one text alone, so that the other jobs wait for one slow answer at most.
    async fn next(&self, _now: OffsetDateTime) -> Result<Did, Error> {
        let mut doubtful = Vec::new();
        for kind in &self.kinds {
            let mut batch = Vec::new();
            for missing in self.missing(*kind).await? {
                match self.failures(&missing) {
                    None => batch.push(missing),
                    Some(failures) if failures < MOST_FAILURES => doubtful.push((failures, missing)),
                    Some(_) => {}
                }
            }
            if !batch.is_empty() {
                batch.truncate(self.embedder.batch());
                self.make(batch).await?;
                return Ok(Did::Something);
            }
        }
        let Some((failures, missing)) = doubtful.into_iter().min_by_key(|(failures, _)| *failures) else {
            return Ok(Did::Nothing);
        };
        self.make_alone(missing, failures).await?;
        Ok(Did::Something)
    }

    fn start_over(&self) {
        self.doubtful().clear();
        *self.too_large() = TooLarge::default();
    }
}

/// What a failed request says about the texts in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Blame {
    /// One of them is refused.
    Text,
    /// The endpoint has not looked at any.
    Endpoint,
    /// It can be a bad moment of the endpoint, or a text that it cannot cope with.
    Unclear,
}

fn failure(error: &LlmError) -> Error {
    Error::Endpoint(sentence(error))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_step_is_taken_once_and_only_in_its_own_turn() {
        let (now, later) = (OffsetDateTime::UNIX_EPOCH, OffsetDateTime::UNIX_EPOCH + time::Duration::NANOSECOND);
        let planned = Planned::default();
        assert_eq!(planned.take(now), None);
        planned.keep(now, Some("ask"));
        assert_eq!((planned.take(now), planned.take(now)), (Some(Some("ask")), None));
        planned.keep(now, Some("ask"));
        assert_eq!((planned.take(later), planned.take(now)), (None, None));
        planned.keep(now, None);
        assert_eq!(planned.take(now), Some(None), "that there is nothing to do is an answer too");
    }
}
