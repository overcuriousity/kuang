//! Lets the model do one task in a server of its own: a fresh data directory, no port, and nobody but this to talk to.

use std::fs::{self, DirBuilder, Permissions};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use oc_kit::OcError;
use oc_kit::config::OcConfig;
use oc_kit::identity::users::{self, User};
use sqlx::SqlitePool;
use time::OffsetDateTime;
use tokio::runtime::Handle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::Switch;
use super::expect::{File, Procedure, Remembered, Seen, Spec, escaped};
use crate::config::{APP, LeaveOut, Permission, Settings, secrets};
use crate::error::Error;
use crate::llm::{LlmError, NamedBackend, Pool, PoolError};
use crate::memory::embed::{Embedder, sentence};
use crate::sandbox::{Sandbox, policy};
use crate::service::{Sent, Service};
use crate::store::cases::Case;
use crate::store::index::Indexed;
use crate::store::memories::{Added, MemoryFilter, NewMemory, Source};
use crate::store::skills::{AddedVersion, NewVersion};
use crate::store::{Cost, Origin, RunKind, RunStatus, StepStatus, Store, TaskFilter, Verdict};
use crate::tools::redact::Redactor;
use crate::tools::sha256;
use crate::{app, db};

/// Not `/tmp`, where commands may do as they like, so that no data can be there.
const PLACE: &str = "/var/tmp";
const WEB_TOOLS: [&str; 2] = ["search_web", "fetch_url"];
/// How often is looked whether a task is over.
const LOOK: Duration = Duration::from_millis(50);
/// How long is waited for what was cancelled.
const LET_GO: Duration = Duration::from_secs(5);

/// What all runs have in common.
pub struct Bench {
    cfg: OcConfig,
    settings: Settings,
    /// Commands must reach none of these, besides the fresh data directory.
    protected: Vec<PathBuf>,
    exe: PathBuf,
    /// What must be in nothing that comes of a run, also of what a run is not given.
    keys: Vec<String>,
    redactor: Redactor,
    embedder: Option<Embedder>,
    /// Why the vectors of what is known could not be made. From then on words alone have to do, so that an endpoint that
    /// does not answer holds up one run only.
    by_words: OnceLock<String>,
    /// What a run says that has failed because a backend may answer none of the others either, and the name of that
    /// backend if it has refused the key.
    hopeless: Vec<(String, Option<String>)>,
    /// How long a task may take.
    pub limit: Duration,
    /// Leave the directories where they are.
    pub keep: bool,
}

#[derive(Debug, Clone)]
pub struct Measured {
    pub took: Duration,
    pub cost: Cost,
    /// How many calls the owner would have been asked about. They were declined.
    pub declined: u32,
    /// Why words alone had to do in a search for what is known, or in all of them.
    pub embeddings_error: Option<String>,
    /// Nothing if the task was done as expected.
    pub failures: Vec<String>,
}

#[derive(Debug)]
pub enum Outcome {
    Measured(Measured),
    /// Of a case of which no text can be expected: what a judge says of the result. `Unknown` if none has given an answer
    /// that can be used. A run that has failed or took too long is a failure without a judge.
    Judged(Measured, Verdict),
    /// No model answers. This is why.
    Hopeless(String),
    Stopped,
}

impl Bench {
    /// `exe` is the program of Kuang, which confines the commands. Nothing in the configured data directory is opened.
    pub fn new(cfg: OcConfig, settings: Settings, config: Option<&Path>, exe: PathBuf) -> Result<Self, Error> {
        let mut protected = policy::protected(&cfg.data_dir(APP), config);
        protected.extend(policy::secret_files(config)?);
        let keys = secrets(&cfg, &settings);
        Self::confined(cfg, settings, protected, exe, keys)
    }

    /// Another one that measures these settings, and works in the same way otherwise.
    pub fn with_settings(&self, settings: Settings) -> Result<Self, Error> {
        let keys = [self.keys.clone(), secrets(&self.cfg, &settings)].concat();
        let bench = Self::confined(self.cfg.clone(), settings, self.protected.clone(), self.exe.clone(), keys)?;
        Ok(Self { limit: self.limit, keep: self.keep, ..bench })
    }

    /// With nothing of these settings that could reach out of a run or into one, besides the models.
    fn confined(
        cfg: OcConfig,
        mut settings: Settings,
        protected: Vec<PathBuf>,
        exe: PathBuf,
        keys: Vec<String>,
    ) -> Result<Self, Error> {
        let redactor = Redactor::new(keys.iter().cloned());
        for tool in WEB_TOOLS {
            settings.tools.insert(tool.to_owned(), Permission::Deny);
        }
        // Commands that could reach the web would be another way there.
        settings.sandbox.network = false;
        // Those are folders of the owner, and no task needs them.
        settings.sandbox.read_paths.clear();
        settings.sandbox.write_paths.clear();
        (settings.matrix, settings.signal, settings.transcription) = (None, None, None);
        // Its thresholds are in the configured database, so it would decide otherwise than there.
        settings.decision = None;
        // Work beside the tasks would count as theirs, and nothing of them is worth keeping.
        (settings.memory.harvest, settings.memory.merge, settings.skills.draft) = (false, false, false);
        (settings.checks.learned, settings.checks.afterwards) = (false, false);
        (settings.evolution.leave_out, settings.evolution.cases) = (LeaveOut::NOTHING, false);
        let embedder =
            settings.memory.embeddings.as_ref().map(|one| Embedder::new(one, redactor.clone())).transpose()?;
        let hopeless = pool(&settings, &settings.roles.base)?
            .hosts()
            .flat_map(|(name, host)| {
                [(LlmError::Unreachable, None), (LlmError::Unauthorized, Some(name.to_owned()))].map(
                    |(error, refused)| {
                        let error = PoolError { error, backend: name.to_owned(), host: host.clone() };
                        (error.to_string(), refused)
                    },
                )
            })
            .collect();
        let limit = Duration::from_secs(super::SECONDS.into());
        Ok(Self {
            cfg,
            settings,
            protected,
            exe,
            keys,
            redactor,
            embedder,
            by_words: OnceLock::new(),
            hopeless,
            limit,
            keep: false,
        })
    }

    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    pub fn embedder(&self) -> Option<&Embedder> {
        self.embedder.as_ref()
    }

    /// An error if no backend of a role answers, or if commands cannot be run here.
    pub async fn check(&self, roles: &[&[String]]) -> Result<(), Error> {
        let place = Path::new(PLACE).join(APP);
        let sandbox = Sandbox::new(self.exe.clone(), self.policy(&place)?, place.clone());
        sandbox.shell_available().map_err(|reason| Error::Config(reason.to_string()))?;
        for role in roles {
            if !self.answers(role, &[]).await?
                && let Some((name, host)) = pool(&self.settings, role)?.hosts().last()
            {
                let failure = PoolError { error: LlmError::Unreachable, backend: name.to_owned(), host };
                return Err(Error::Config(failure.to_string()));
            }
        }
        Ok(())
    }

    /// Whether a backend of the role can be reached, besides those that have refused the key.
    async fn answers(&self, role: &[String], refused: &[&str]) -> Result<bool, Error> {
        for named in backends(&self.settings, role)? {
            if !refused.contains(&named.config.name.as_str()) && named.backend.reachable().await {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The rules of the server, with this data directory.
    fn policy(&self, data: &Path) -> Result<policy::Policy, Error> {
        let mut protected = self.protected.clone();
        protected.push(data.to_owned());
        policy::build(&self.settings.sandbox, &data.join("workspace"), &protected)
    }

    pub async fn measure(
        &self,
        spec: &Spec,
        switches: &[(&Switch, bool)],
        stopping: &CancellationToken,
    ) -> Result<Outcome, Error> {
        let mut settings = self.settings.clone();
        for (switch, on) in switches {
            (switch.set)(&mut settings, *on);
        }
        self.run(spec, None, settings, stopping).await
    }

    /// Does the work of a case once, with the settings of this bench. Dropping it ends the work too.
    pub async fn run_case(&self, case: &Case) -> Result<Outcome, Error> {
        self.run(&case.spec, Some(case), self.settings.clone(), &CancellationToken::new()).await
    }

    async fn run(
        &self,
        spec: &Spec,
        case: Option<&Case>,
        mut settings: Settings,
        stopping: &CancellationToken,
    ) -> Result<Outcome, Error> {
        let place = Place::new(self.keep)?;
        let workspace = place.path.join("workspace");
        put_files(&spec.files, &workspace).map_err(|error| {
            Error::Config(format!("The files of the task {} cannot be written: {error}.", spec.name))
        })?;
        let db = db::open(&place.path).await?;
        let owner = settings.owner.trim();
        let user = users::create(&db, owner, owner, true, None, OffsetDateTime::now_utc()).await?;
        let sandbox = Sandbox::new(self.exe.clone(), self.policy(&place.path)?, workspace.clone());
        let timezone = settings.timezone.clone();
        let store = Store::new(db.clone());
        if case.is_some() {
            store.is_for_cases().await?;
        }
        teach(&store, spec).await?;
        for file in spec.files.iter().filter(|file| !file.outside) {
            let path = policy::resolve(&workspace.join(&file.path))?;
            store.mark_clean(&path.to_string_lossy(), &sha256(file.content.as_bytes())).await?;
        }
        if settings.memory.enabled {
            let indexed = tokio::select! {
                biased;
                () = stopping.cancelled() => None,
                indexed = self.index(&store) => Some(indexed),
            };
            let Some(indexed) = indexed else {
                db.close().await;
                return Ok(Outcome::Stopped);
            };
            indexed?;
            if self.by_words.get().is_some() {
                settings.memory.embeddings = None;
            }
        }
        let with_memory = settings.memory.enabled;
        let service = app::service(&self.cfg, Arc::new(settings), &place.path, db.clone(), sandbox)?;
        service.resume().await?;
        let left = Some(Left { db, _place: place });
        let mut server = Server { service, store, user, thread: 0, declined: 0, left };
        let mut done = self.work(&mut server, spec, case, workspace, timezone, stopping).await;
        if let Ok(Outcome::Measured(measured) | Outcome::Judged(measured, _)) = &mut done
            && with_memory
        {
            measured.embeddings_error = self.by_words.get().cloned().or_else(|| server.service.embeddings_failure());
        }
        // Also after an error, so that nothing of it still runs beside the next one.
        server.end().await;
        done
    }

    /// Makes the vectors of what is known, which the librarian would do beside the first message. An endpoint that fails
    /// is not asked again.
    async fn index(&self, store: &Store) -> Result<(), Error> {
        let Some(embedder) = self.embedder.as_ref().filter(|_| self.by_words.get().is_none()) else { return Ok(()) };
        for kind in [Indexed::Memory, Indexed::Skill] {
            let missing = store.missing_vectors(kind, embedder.model(), u32::MAX).await?;
            let (items, texts): (Vec<i64>, Vec<String>) = missing.into_iter().unzip();
            let vectors = match embedder.documents(&texts).await {
                Ok(vectors) => vectors,
                Err(error) => {
                    let why = self.by_words.get_or_init(|| sentence(&error));
                    eprintln!("{why} From here on, memories and skills are searched for by words alone.");
                    return Ok(());
                }
            };
            for (item, vector) in items.into_iter().zip(vectors) {
                store.set_vector(kind, item, embedder.model(), &vector).await?;
            }
        }
        Ok(())
    }

    async fn work(
        &self,
        server: &mut Server,
        spec: &Spec,
        case: Option<&Case>,
        workspace: PathBuf,
        timezone: String,
        stopping: &CancellationToken,
    ) -> Result<Outcome, Error> {
        server.thread = server.service.open_thread(&server.user, None, Origin::Terminal).await?.id;
        let (began, start) = (OffsetDateTime::now_utc(), Instant::now());
        let deadline = start + self.limit;
        let mut last = 0;
        let mut in_time = true;
        for message in &spec.messages {
            last = if case.is_some() {
                server.service.queue(server.thread, message.clone(), spec.outside).await?
            } else {
                match server.service.send(&server.user, server.thread, message, None).await? {
                    Sent::Run(run) => run,
                    Sent::Reply(reply) => {
                        return Err(Error::Config(format!("The task {} sends a command: {reply}", spec.name)));
                    }
                }
            };
            tokio::select! {
                biased;
                () = stopping.cancelled() => return Ok(Outcome::Stopped),
                over = tokio::time::timeout_at(deadline, server.until_over()) => match over {
                    Ok(over) => over?,
                    Err(_) => in_time = false,
                },
            }
            if !in_time {
                break;
            }
        }
        let (took, ended) = (start.elapsed(), OffsetDateTime::now_utc());
        // Before anything is read: a command that still runs could change it.
        server.stop_all().await?;
        let errors = server.store.run_errors().await?;
        let hopeless: Vec<_> = self.hopeless.iter().filter(|(error, _)| errors.contains(error)).collect();
        if let Some((error, _)) = hopeless.first() {
            let refused: Vec<&str> = hopeless.iter().filter_map(|(_, refused)| refused.as_deref()).collect();
            // It can have been one failure of one backend while another one is off.
            if !self.answers(&self.settings.roles.base, &refused).await? {
                return Ok(Outcome::Hopeless(error.clone()));
            }
        }
        let mut failures = Vec::new();
        if in_time {
            let (seen, failed) = server.seen(last, workspace, timezone, began, ended).await?;
            failures.extend(failed);
            failures.extend(spec.expect.iter().filter_map(|expect| expect.failure(&seen)));
        } else {
            failures.push(format!("expected an end within {} s, found it still at work", self.limit.as_secs_f64()));
        }
        let verdict = match case {
            Some(case) if case.judged && failures.is_empty() => {
                let run = server.service.run(&server.user, last).await?;
                let request = spec.messages.join("\n\n");
                let judged = server.service.judge_case(&request, &run);
                tokio::select! {
                    biased;
                    () = stopping.cancelled() => return Ok(Outcome::Stopped),
                    verdict = judged => Some(verdict),
                }
            }
            _ => None,
        };
        // A server can repeat its key in an answer.
        let failures = failures.iter().map(|failure| self.redactor.clean(failure)).collect();
        let cost = server.store.cost().await?;
        let measured = Measured { took, cost, declined: server.declined, embeddings_error: None, failures };
        Ok(match verdict {
            Some(verdict) => Outcome::Judged(measured, verdict),
            None => Outcome::Measured(measured),
        })
    }
}

struct Server {
    service: Service,
    /// For reading only, because the server does not notice what another one than its own changes.
    store: Store,
    user: User,
    thread: i64,
    declined: u32,
    /// Nothing once it has ended.
    left: Option<Left>,
}

/// What a server needs until it has ended. The directory goes last.
struct Left {
    db: SqlitePool,
    _place: Place,
}

/// A run that is given up in the middle would otherwise go on.
impl Drop for Server {
    fn drop(&mut self) {
        let (Some(left), Ok(runtime)) = (self.left.take(), Handle::try_current()) else { return };
        let service = self.service.clone();
        runtime.spawn(async move {
            service.shutdown().await;
            left.db.close().await;
        });
    }
}

impl Server {
    async fn until_over(&mut self) -> Result<(), Error> {
        while self.store.is_busy(OffsetDateTime::now_utc()).await? {
            self.decline().await?;
            tokio::time::sleep(LOOK).await;
        }
        Ok(())
    }

    /// Says no to every call that waits for the owner.
    async fn decline(&mut self) -> Result<(), Error> {
        let mut waiting = Vec::new();
        for run in self.service.runs(&self.user, self.thread, None).await? {
            if run.status == RunStatus::Waiting {
                waiting.extend(self.store.open_steps(run.id).await?);
            }
        }
        let workers = self.service.open_workers(&self.user, self.thread).await?;
        waiting.extend(workers.into_iter().filter_map(|worker| worker.approval));
        for step in waiting.into_iter().filter(|step| step.status == StepStatus::Waiting) {
            match self.service.decide(&self.user, step.id, false).await {
                Ok(()) => self.declined += 1,
                Err(Error::RunEnded | Error::Kit(OcError::Conflict(_))) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    /// Cancels what is under way, and waits for a while until it is.
    async fn stop_all(&self) -> Result<(), Error> {
        let start = Instant::now();
        while self.store.is_busy(OffsetDateTime::now_utc()).await? && start.elapsed() < LET_GO {
            for worker in self.service.open_workers(&self.user, self.thread).await? {
                self.service.cancel(&self.user, worker.worker.run.id).await?;
            }
            if let Some(run) = self.service.open_run(&self.user, self.thread).await? {
                self.service.cancel(&self.user, run).await?;
            }
            tokio::time::sleep(LOOK).await;
        }
        Ok(())
    }

    async fn end(mut self) {
        if let Err(error) = self.stop_all().await {
            tracing::warn!(%error, "not everything could be cancelled");
        }
        self.service.shutdown().await;
        if let Some(left) = self.left.take() {
            left.db.close().await;
        }
    }

    /// What there is, and why runs of the chat have failed.
    async fn seen(
        &self,
        last: i64,
        workspace: PathBuf,
        timezone: String,
        began: OffsetDateTime,
        ended: OffsetDateTime,
    ) -> Result<(Seen, Vec<String>), Error> {
        let (mut answers, mut flags, mut failed) = (Vec::new(), Vec::new(), Vec::new());
        for run in self.service.runs(&self.user, self.thread, Some(0)).await? {
            if run.kind != RunKind::Chat {
                continue;
            }
            let detail = self.service.run(&self.user, run.id).await?;
            flags.extend(detail.flags.iter().map(|flag| flag.question.as_str().to_owned()));
            answers.extend(detail.reply.filter(|_| run.id >= last).map(|reply| reply.text));
            if run.status == RunStatus::Failed {
                let why = run.error.unwrap_or_default();
                failed.push(format!("expected an answer, found a run that failed: {}", escaped(&why)));
            }
        }
        let all = MemoryFilter { state: None, source: None, before: None, limit: u32::MAX };
        let mut saved = self.store.memories(&all).await?;
        // Those of the task itself come from no run.
        saved.retain(|memory| memory.run_id.is_some());
        let seen = Seen {
            answers,
            workspace,
            calls: self.store.all_calls().await?,
            tasks: self.store.tasks_in(self.thread, TaskFilter::All).await?,
            workers: self.store.workers_in(self.thread, false).await?,
            saved,
            flags,
            timezone,
            began,
            ended,
        };
        Ok((seen, failed))
    }
}

/// A new data directory, which is removed when this is dropped.
pub(crate) struct Place {
    path: PathBuf,
    keep: bool,
}

impl Place {
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn new(keep: bool) -> Result<Self, Error> {
        let path = Path::new(PLACE).join(format!("{APP}-eval-{}", Uuid::new_v4().simple()));
        DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .map_err(|error| Error::Config(format!("The directory {} cannot be created: {error}.", path.display())))?;
        if keep {
            eprintln!("The next run is in {}.", path.display());
        }
        Ok(Self { path, keep })
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        if self.keep {
            return;
        }
        // Commands can have locked their own folders.
        let removed = fs::remove_dir_all(&self.path).or_else(|_| {
            unlock(&self.path);
            fs::remove_dir_all(&self.path)
        });
        if let Err(error) = removed {
            eprintln!("The directory {} cannot be removed: {error}. Remove it yourself.", self.path.display());
        }
    }
}

/// Lets the owner into every folder below this one, but follows no link.
fn unlock(folder: &Path) {
    let mut folders = vec![folder.to_owned()];
    while let Some(folder) = folders.pop() {
        // What does not work here shows when the folder is removed.
        let _ = fs::set_permissions(&folder, Permissions::from_mode(0o700));
        let entries = fs::read_dir(&folder).into_iter().flatten().flatten();
        folders.extend(
            entries.filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir())).map(|entry| entry.path()),
        );
    }
}

/// Saves what is known before the first message.
async fn teach(store: &Store, spec: &Spec) -> Result<(), Error> {
    let now = OffsetDateTime::now_utc();
    let there = |what: &str| Error::Config(format!("The task {} has {what} twice.", spec.name));
    for memory in &spec.memories {
        let stated = match memory {
            Remembered::Stated(_) => true,
            Remembered::Other(noted) => noted.stated,
        };
        let memory = NewMemory {
            content: memory.content().to_owned(),
            source: if stated { Source::Owner } else { Source::Harvest },
            stated,
            outside: false,
            quote: None,
            asked: None,
        };
        if let Added::Known(memory) = store.add_memory(memory, now).await? {
            return Err(there(&format!("the memory {:?}", memory.content)));
        }
    }
    for Procedure { name, summary, documentation } in &spec.skills {
        let version = NewVersion {
            name: name.clone(),
            summary: Some(summary.clone()),
            documentation: documentation.trim().to_owned(),
            source: Source::Owner,
            outside: false,
            asked: None,
        };
        if let AddedVersion::Known(_) = store.add_version(version, now).await? {
            return Err(there(&format!("the skill {name}")));
        }
    }
    Ok(())
}

pub(crate) fn put_files(files: &[File], workspace: &Path) -> std::io::Result<()> {
    fs::create_dir_all(workspace)?;
    for file in files {
        let path = workspace.join(&file.path);
        if let Some(folder) = path.parent() {
            fs::create_dir_all(folder)?;
        }
        fs::write(path, &file.content)?;
    }
    Ok(())
}

fn backends(settings: &Settings, role: &[String]) -> Result<Vec<Arc<NamedBackend>>, Error> {
    let configs = role.iter().filter_map(|name| settings.backends.iter().find(|config| config.name == *name));
    configs.map(|config| NamedBackend::new(config).map(Arc::new)).collect()
}

/// To say whom a role asks.
pub(super) fn pool(settings: &Settings, role: &[String]) -> Result<Pool, Error> {
    Ok(Pool::new(backends(settings, role)?))
}
