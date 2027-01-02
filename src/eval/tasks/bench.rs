//! Lets the model do one task in a server of its own: a fresh data directory, no port, and nobody but this to talk to.

use std::fs::{self, DirBuilder, Permissions};
use std::io::Read;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use jiff::civil::Date;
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
use crate::checks::{Judges, calls, of_case};
use crate::config::{APP, LeaveOut, Permission, Settings, secrets};
use crate::dream::association::Association;
use crate::dream::material::Remembered as Dreamt;
use crate::dream::schema::Schema;
use crate::dream::{DreamParts, Dreams, Registered, Went};
use crate::engine::prompt::Prompts;
use crate::error::Error;
use crate::llm::{LlmError, NamedBackend, Pool, PoolError};
use crate::memory::embed::{Embedder, sentence};
use crate::sandbox::{Sandbox, policy};
use crate::service::{RunDetail, Sent, Service};
use crate::store::cases::Case;
use crate::store::index::Indexed;
use crate::store::memories::{Added, MemoryFilter, MemoryState, NewMemory, Source};
use crate::store::skills::{AddedVersion, NewVersion};
use crate::store::{Cost, NewCheck, Origin, Question, RunKind, RunStatus, StepStatus, Store, TaskFilter, Verdict};
use crate::tools::redact::Redactor;
use crate::tools::sha256;
use crate::{app, db};

/// Not `/tmp`, where commands may do as they like, so that no data can be there.
const PLACE: &str = "/var/tmp";
const PREFIX: &str = "kuang-eval-";
const WEB_TOOLS: [&str; 2] = ["search_web", "fetch_url"];
/// How often is looked whether a task is over.
const LOOK: Duration = Duration::from_millis(50);
/// Files that a case has written which its judge is shown, and those of which it is told the names.
const MOST_WRITTEN: usize = 5;
const MOST_NAMED: usize = 20;
/// Of each, before it is shortened to what the judge has room for.
const MOST_CHARS: usize = 64 * 1024;
/// Files and folders of a workspace that are looked at for that.
const MOST_LOOKED_AT: usize = 2_000;
/// In each directory of a run. Whoever uses it holds a lock on this file, and one that nobody holds was left by a kill.
const IN_USE: &str = "in-use";
/// How long is waited for what was cancelled.
const LET_GO: Duration = Duration::from_secs(5);

/// Any will do, but the same one always, because chance goes by the date.
const FIRST_NIGHT: Date = jiff::civil::date(2027, 1, 1);
/// Requests of a night, unless the configuration has fewer: enough for each way to dream of memories to have its turn.
const DREAMS: u32 = 6;

pub(super) fn dreams_of_night(settings: &Settings) -> u32 {
    settings.evolution.dream_requests.min(DREAMS)
}

/// What all runs have in common.
pub struct Bench {
    cfg: OcConfig,
    settings: Settings,
    /// Whose judge says how a case was done, also once a bench has other settings: a setup must not judge itself.
    judging: Settings,
    /// Commands must reach none of these, besides the fresh data directory.
    protected: Vec<PathBuf>,
    exe: PathBuf,
    /// What must be in nothing that comes of a run, also of what a run is not given.
    keys: Vec<String>,
    redactor: Redactor,
    embedder: Option<Arc<Embedder>>,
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
    /// How many memories Kuang has dreamt before it.
    pub dreamt: u32,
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
        Ok(Self { limit: self.limit, keep: self.keep, judging: self.judging.clone(), ..bench })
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
        (settings.evolution.housekeeping, settings.evolution.dreams) = (false, false);
        let embedder = settings
            .memory
            .embeddings
            .as_ref()
            .map(|one| Embedder::new(one, redactor.clone()))
            .transpose()?
            .map(Arc::new);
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
            judging: settings.clone(),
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
        self.embedder.as_deref()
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
        let mut policy = self.policy(&place.path)?;
        if case.is_some() {
            let temporary = place.path.join("tmp");
            fs::create_dir(&temporary).map_err(|error| {
                Error::Config(format!("The directory {} cannot be created: {error}.", temporary.display()))
            })?;
            policy = policy.with_temporary(policy::resolve(&temporary)?);
        }
        let sandbox = Sandbox::new(self.exe.clone(), policy, workspace.clone());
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
        let mut dreamt = 0;
        if settings.memory.enabled {
            let prepared = async {
                self.index(&store).await?;
                if settings.evolution.dreams && spec.nights > 0 {
                    dreamt = self.dream(&store, spec.nights, &settings, &place.path).await?;
                    self.index(&store).await?;
                }
                Ok::<(), Error>(())
            };
            let prepared = tokio::select! {
                biased;
                () = stopping.cancelled() => None,
                prepared = prepared => Some(prepared),
            };
            let Some(prepared) = prepared else {
                db.close().await;
                return Ok(Outcome::Stopped);
            };
            prepared?;
            if self.by_words.get().is_some() {
                settings.memory.embeddings = None;
            }
        }
        let with_memory = settings.memory.enabled;
        // Its nights are over, and another one would count as the work of the task.
        settings.evolution.dreams = false;
        let service = app::service(&self.cfg, Arc::new(settings), &place.path, db.clone(), sandbox)?;
        let left = Some(Left { db, place });
        let mut server = Server { service, store, user, thread: 0, declined: 0, left };
        if let Err(error) = server.service.resume().await {
            // A part of it can run already.
            server.end().await;
            return Err(error);
        }
        let mut done = self.work(&mut server, spec, case, workspace, timezone, stopping).await;
        if let Ok(Outcome::Measured(measured) | Outcome::Judged(measured, _)) = &mut done
            && with_memory
        {
            measured.dreamt = dreamt;
            measured.embeddings_error = self.by_words.get().cloned().or_else(|| server.service.embeddings_failure());
        }
        // Also after an error, so that nothing of it still runs beside the next one.
        server.end().await;
        done
    }

    /// Has Kuang dream as it does at night, but all nights at once and always of the same, and says how many memories that
    /// has brought. It ends without the rest once it has taken as long as a task may.
    async fn dream(&self, store: &Store, nights: u32, settings: &Settings, data: &Path) -> Result<u32, Error> {
        let prompts = Prompts::load(data)?;
        let embedder = self.embedder.clone().filter(|_| self.by_words.get().is_none());
        let remembered = Dreamt { store: store.clone(), embedder, seed: "eval".to_owned() };
        let dreams = Dreams::new(DreamParts {
            store: store.clone(),
            backends: pool(settings, &settings.roles.base)?,
            redactor: self.redactor.clone(),
            phases: vec![
                Registered::new(Association::new(remembered.clone()), prompts.dream_association),
                Registered::new(Schema::new(remembered), prompts.dream_schema),
            ],
            requests: dreams_of_night(settings),
        });
        store.add_first_recipes(OffsetDateTime::now_utc()).await?;
        let all = async {
            for night in (0..nights).map(|number| FIRST_NIGHT.checked_add(jiff::Span::new().days(i64::from(number)))) {
                let night = night.map_err(|_| Error::Impossible)?.to_string();
                loop {
                    match dreams.next(&night, OffsetDateTime::now_utc()).await {
                        // After a few of these in a row the night is over.
                        Ok(Went::Dreamt | Went::Passed) | Err(Error::Endpoint(_)) => {}
                        Ok(Went::Over(_)) => break,
                        Ok(Went::Away(_)) => return Ok(()),
                        Err(error) => return Err(error),
                    }
                }
            }
            Ok(())
        };
        if let Ok(done) = tokio::time::timeout(self.limit, all).await {
            done?;
        }
        let dreamt = MemoryFilter {
            state: Some(MemoryState::Active),
            source: Some(Source::Dream),
            before: None,
            limit: u32::MAX,
        };
        Ok(u32::try_from(store.memories(&dreamt).await?.len()).unwrap_or(u32::MAX))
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

    /// Whether what a case has led to does what was asked for.
    async fn judge(&self, server: &Server, spec: &Spec, run: &RunDetail, workspace: &Path) -> Result<Verdict, Error> {
        let Some(Left { place, .. }) = &server.left else { return Ok(Verdict::Unknown) };
        let judges = Judges::new(&place.path, &self.judging, server.store.clone(), self.redactor.clone())?;
        let backends = pool(&self.judging, self.judging.roles.for_checks())?;
        let (files, others) = written(workspace, &spec.files);
        let answer = run.reply.as_ref().map(|reply| reply.text.as_str()).unwrap_or_default();
        let request = spec.messages.join("\n\n");
        let evidence = of_case(&request, &calls(&run.steps), (&files, &others), answer, &self.redactor);
        let judged = judges.judge(&evidence, &[Question::Objective], &backends).await;
        Ok(judged.checks.first().and_then(NewCheck::verdict).unwrap_or(Verdict::Unknown))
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
            let (seen, failed) = server.seen(last, workspace.clone(), timezone, began, ended).await?;
            failures.extend(failed);
            failures.extend(spec.expect.iter().filter_map(|expect| expect.failure(&seen)));
        } else {
            failures.push(format!("expected an end within {} s, found it still at work", self.limit.as_secs_f64()));
        }
        let verdict = match case {
            Some(case) if case.judged && failures.is_empty() => {
                let run = server.service.run(&server.user, last).await?;
                let judged = self.judge(server, spec, &run, &workspace);
                tokio::select! {
                    biased;
                    () = stopping.cancelled() => return Ok(Outcome::Stopped),
                    verdict = judged => Some(verdict?),
                }
            }
            _ => None,
        };
        // A server can repeat its key in an answer.
        let failures = failures.iter().map(|failure| self.redactor.clean(failure)).collect();
        let cost = server.store.cost().await?;
        let measured = Measured { took, cost, declined: server.declined, dreamt: 0, embeddings_error: None, failures };
        Ok(match verdict {
            Some(verdict) => Outcome::Judged(measured, verdict),
            None => Outcome::Measured(measured),
        })
    }
}

/// What the work of a case has left in the workspace, besides hidden files and those that are no text: the first ones with
/// their content, and the paths of some others.
fn written(workspace: &Path, given: &[File]) -> (Vec<File>, Vec<String>) {
    let (mut files, mut others, mut looked_at) = (Vec::new(), Vec::new(), 0);
    let mut folders = vec![workspace.to_owned()];
    while let Some(folder) = folders.pop() {
        let mut entries: Vec<_> = fs::read_dir(&folder).into_iter().flatten().flatten().collect();
        entries.sort_by_key(fs::DirEntry::file_name);
        for entry in entries {
            looked_at += 1;
            if looked_at > MOST_LOOKED_AT || others.len() == MOST_NAMED {
                return (files, others);
            }
            // That of the entry itself, so no link is followed out of the workspace.
            let (path, Ok(kind)) = (entry.path(), entry.file_type()) else { continue };
            if entry.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            if kind.is_dir() {
                folders.push(path);
                continue;
            }
            let name = path.strip_prefix(workspace).ok().and_then(Path::to_str);
            let (true, Some(name)) = (kind.is_file(), name) else { continue };
            let Some(content) = start_of(&path) else { continue };
            if given.iter().any(|file| file.path == name && start(&file.content) == content) {
                continue;
            }
            if files.len() < MOST_WRITTEN {
                files.push(File { path: name.to_owned(), content, outside: true });
            } else {
                others.push(name.to_owned());
            }
        }
    }
    (files, others)
}

/// As much of a file as a judge could be shown. Nothing if it is no text.
fn start_of(path: &Path) -> Option<String> {
    let mut bytes = Vec::new();
    fs::File::open(path).ok()?.take(4 * MOST_CHARS as u64).read_to_end(&mut bytes).ok()?;
    let is_cut = bytes.len() == 4 * MOST_CHARS;
    let text = match std::str::from_utf8(&bytes) {
        Ok(text) => text,
        // The last character can have been cut.
        Err(error) if is_cut && error.error_len().is_none() => {
            std::str::from_utf8(&bytes[..error.valid_up_to()]).ok()?
        }
        Err(_) => return None,
    };
    (!text.contains('\0')).then(|| start(text))
}

fn start(text: &str) -> String {
    text.chars().take(MOST_CHARS).collect()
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
    place: Place,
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
    /// Nothing if it is to be kept, so that [`remove_stale`] leaves it too.
    _in_use: Option<fs::File>,
}

impl Place {
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn new(keep: bool) -> Result<Self, Error> {
        let path = Path::new(PLACE).join(format!("{PREFIX}{}", Uuid::new_v4().simple()));
        let failed = |error: std::io::Error| {
            Error::Config(format!("The directory {} cannot be created: {error}.", path.display()))
        };
        DirBuilder::new().mode(0o700).create(&path).map_err(failed)?;
        let in_use = if keep {
            eprintln!("The next run is in {}.", path.display());
            None
        } else {
            Some(hold(&path).inspect_err(|_| remove(&path)).map_err(failed)?)
        };
        Ok(Self { path, _in_use: in_use })
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        if self._in_use.is_some() {
            remove(&self.path);
        }
    }
}

/// Under its name only once it is locked, so that nobody takes a new directory for one that was left.
fn hold(place: &Path) -> std::io::Result<fs::File> {
    let new = place.join("new");
    let file = fs::File::create(&new)?;
    file.try_lock()?;
    fs::rename(new, place.join(IN_USE))?;
    Ok(file)
}

fn remove(place: &Path) {
    // Commands can have locked their own folders.
    let removed = remove_all(place).or_else(|_| {
        unlock(place);
        remove_all(place)
    });
    if let Err(error) = removed {
        eprintln!("The directory {} cannot be removed: {error}. Remove it yourself.", place.display());
    }
}

/// The file that says whose it is goes last, so that a kill in the middle leaves one that is found again.
fn remove_all(place: &Path) -> std::io::Result<()> {
    for entry in fs::read_dir(place)? {
        let entry = entry?;
        if entry.file_name() == IN_USE {
            continue;
        }
        if entry.file_type()?.is_dir() { fs::remove_dir_all(entry.path())? } else { fs::remove_file(entry.path())? }
    }
    fs::remove_dir_all(place)
}

/// Removes the directories of runs whose process was killed. What was in a case is the owner's.
pub fn remove_stale() {
    let us = rustix::process::geteuid().as_raw();
    for entry in fs::read_dir(PLACE).into_iter().flatten().flatten() {
        let is_named = entry.file_name().to_str().is_some_and(|name| name.starts_with(PREFIX));
        // That of the entry itself, because anybody can put a link there.
        let is_ours = is_named && entry.metadata().is_ok_and(|entry| entry.is_dir() && entry.uid() == us);
        if !is_ours {
            continue;
        }
        let Ok(file) = fs::File::open(entry.path().join(IN_USE)) else { continue };
        if file.try_lock().is_ok() {
            remove(&entry.path());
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
