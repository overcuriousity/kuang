//! An engine with a stand-in model server, its own workspace and database, and one thread.

use std::sync::Arc;
use std::time::{Duration, Instant};

use kuang::checks::Judges;
use kuang::config::Settings;
use kuang::engine::prompt::Prompts;
use kuang::engine::{Advance, Engine, EngineParts, Runner, recover};
use kuang::files::Files;
use kuang::llm::transcribe::Transcriber;
use kuang::llm::{NamedBackend, Pool};
use kuang::memory::embed::Embedder;
use kuang::memory::search::Search;
use kuang::service::{Sent, Service, ServiceParts};
use kuang::store::{Message, NewMessage, Origin, Role, Run, RunStatus};
use kuang::tools::Toolbox;
use kuang::tools::defs::defs;
use kuang::tools::path::{Envelope, Event, Events, ToolPath};
use kuang::tools::redact::Redactor;
use oc_kit::config::Secret;
use oc_kit::identity::users::{self, User};
use serde_json::{Map, Value, json};
use tokio::sync::broadcast::Receiver;
use tokio_util::sync::CancellationToken;

use super::TestStore;
use super::model_server::{ModelServer, Reply};
use super::path::KEY;
use super::sandbox::{Place, place};
use super::tools::allowing;

pub struct Fixture {
    pub engine: Arc<Engine>,
    pub server: ModelServer,
    pub store: TestStore,
    pub place: Place,
    pub settings: Settings,
    pub thread: i64,
    /// Whether the services take themselves for started by systemd.
    pub supervised: bool,
    /// What makes a WAV of recordings. Nothing does unless a test sets it.
    pub converter: &'static str,
    /// How long a server for recordings may take besides their length, if not as long as usual.
    pub patience: Option<Duration>,
    sender: Events,
    events: Receiver<Envelope>,
}

pub async fn engine() -> Fixture {
    engine_with(|_| {}).await
}

pub async fn engine_with(change: impl FnOnce(&mut Settings)) -> Fixture {
    let (place, store, server) = (place(), super::store().await, ModelServer::start().await);
    let mut settings = allowing(&["127.0.0.0/8"]);
    settings.backends[0].base_url = Some(server.url());
    settings.backends[0].api_key = Some(Secret::new(KEY));
    change(&mut settings);
    let sender = Events::new(4096);
    let events = sender.subscribe();
    let thread = store.store.thread(store.user, Some("a"), Origin::Web).await.unwrap().id;
    let engine = Arc::new(build(&store, &place, &settings, &sender, None));
    Fixture {
        engine,
        server,
        store,
        place,
        settings,
        thread,
        supervised: false,
        converter: "no-ffmpeg",
        patience: None,
        sender,
        events,
    }
}

/// `limit` is how long a check may take, if it is another time than that of the server.
fn build(store: &TestStore, place: &Place, settings: &Settings, events: &Events, limit: Option<Duration>) -> Engine {
    let store = store.store.clone();
    let redactor = Redactor::new([KEY.to_owned()]);
    let search = Arc::new(Search::new(store.clone(), &settings.owner, embedder(settings)));
    let backends: Vec<_> = settings.backends.iter().map(|b| Arc::new(NamedBackend::new(b).unwrap())).collect();
    let pool = |names: &[String]| {
        let named = |name: &String| backends.iter().find(|b| b.config.name == *name).unwrap().clone();
        Pool::new(names.iter().map(named).collect())
    };
    let data = place.workspace.parent().unwrap();
    let decider = super::decider(settings, pool(settings.roles.for_checks()), data, &store);
    let sandbox = place.sandbox.clone();
    let tools = Toolbox::new(store.clone(), search.clone(), sandbox, files(place), settings, redactor.clone(), decider);
    let path = ToolPath::new(store.clone(), tools, settings.clone().into(), redactor.clone(), events.clone());
    let judges = match limit {
        Some(limit) => Judges::with_limits(limit, limit, data, settings, store.clone(), redactor.clone()),
        None => Judges::new(data, settings, store.clone(), redactor.clone()),
    };
    Engine::new(EngineParts {
        judges: judges.unwrap(),
        judging: pool(&settings.roles.checks),
        checks: settings.checks.clone(),
        store,
        base: pool(&settings.roles.base),
        compaction: pool(&settings.roles.compaction),
        translation: pool(&settings.roles.translation),
        backends: backends.clone(),
        plain_calls: settings.plain_calls.enabled,
        path,
        prompts: Prompts::load(data).unwrap(),
        limits: settings.limits.clone(),
        workers: settings.workers.clone(),
        context: settings.context.clone(),
        memory: settings.memory.clone(),
        skills: settings.skills.clone(),
        evolution: settings.evolution.clone(),
        leave_out: settings.left_out(),
        search,
        events: events.clone(),
        redactor,
        timezone: settings.timezone.clone(),
    })
}

fn files(place: &Place) -> Files {
    Files::new(place.workspace.parent().unwrap())
}

fn embedder(settings: &Settings) -> Option<Arc<Embedder>> {
    let redactor = Redactor::new([KEY.to_owned()]);
    settings.memory.embeddings.as_ref().map(|settings| Arc::new(Embedder::new(settings, redactor).unwrap()))
}

impl Fixture {
    /// What a restart does, with other settings if wanted.
    pub fn restart(&mut self, change: impl FnOnce(&mut Settings)) {
        change(&mut self.settings);
        self.engine = Arc::new(build(&self.store, &self.place, &self.settings, &self.sender, None));
    }

    /// The same, with less time for each check.
    pub fn restart_with_limit(&mut self, limit: Duration) {
        self.engine = Arc::new(build(&self.store, &self.place, &self.settings, &self.sender, Some(limit)));
    }

    /// What the interfaces use, with a runner that has not been given any thread yet.
    pub fn service(&self) -> Service {
        self.service_for(Vec::new())
    }

    pub fn service_for(&self, open_threads: Vec<i64>) -> Service {
        let backends: Vec<_> = self.settings.backends.iter().map(|b| Arc::new(NamedBackend::new(b).unwrap())).collect();
        let asked = self.settings.roles.for_memory();
        let remembering = backends.iter().filter(|backend| asked.contains(&backend.config.name)).cloned().collect();
        let remembering = Pool::new(remembering);
        let data = self.place.workspace.parent().unwrap();
        Service::new(ServiceParts {
            store: self.store.store.clone(),
            files: files(&self.place),
            engine: self.engine.clone(),
            runner: Runner::start(self.engine.clone(), open_threads),
            settings: Arc::new(self.settings.clone()),
            prompts: Prompts::load(self.place.workspace.parent().unwrap()).unwrap(),
            backends,
            embedder: embedder(&self.settings),
            transcriber: self.transcriber(),
            decider: super::decider(&self.settings, remembering.clone(), data, &self.store.store),
            remembering,
            redactor: Redactor::new([KEY.to_owned()]),
            nights: kuang::evolution::night::Nights::default(),
            shell: self.place.sandbox.shell_available().map_err(|reason| reason.to_string()),
            supervised: self.supervised,
        })
    }

    fn transcriber(&self) -> Option<Transcriber> {
        let made = Transcriber::new(self.settings.transcription.as_ref()?).unwrap().with_converter(self.converter);
        Some(match self.patience {
            Some(patience) => made.with_patience(patience),
            None => made,
        })
    }

    pub async fn user(&self) -> User {
        self.user_named("alice").await
    }

    /// Created if there is none of this name.
    pub async fn user_named(&self, name: &str) -> User {
        let pool = &self.store.pool;
        if users::by_username(pool, name).await.unwrap().is_none() {
            super::add_user(pool, name).await;
        }
        users::by_username(pool, name).await.unwrap().unwrap()
    }

    /// The run once a runner has ended it.
    pub async fn ended(&self, run: i64) -> Run {
        self.once(run, RunStatus::has_ended).await
    }

    pub async fn once(&self, run: i64, reached: impl Fn(RunStatus) -> bool) -> Run {
        let start = Instant::now();
        loop {
            let run = self.store.store.run(run).await.unwrap();
            if reached(run.status) {
                return run;
            }
            assert!(start.elapsed() < Duration::from_secs(20), "it did not happen: {run:?}");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// The step that a run waits with.
    pub async fn waiting_step(&self, run: i64) -> i64 {
        self.once(run, |status| status == RunStatus::Waiting).await;
        self.store.store.open_steps(run).await.unwrap()[0].id
    }

    /// The server stops and starts again: new connections, a new engine, then `recover`.
    pub async fn reboot(&mut self) -> Vec<i64> {
        self.store.reopen().await;
        self.restart(|_| {});
        recover(&self.store.store, &defs()).await.unwrap()
    }

    /// The server stops and starts again, up to where it goes on by itself.
    pub async fn restarted(&mut self) -> Service {
        self.store.reopen().await;
        self.restart(|_| {});
        let service = self.service();
        service.resume().await.unwrap();
        service
    }

    /// The hidden messages of the chat, which are the reports it was given.
    pub async fn reports(&self) -> Vec<String> {
        let query = "SELECT content FROM messages WHERE thread_id = ? AND hidden ORDER BY id";
        sqlx::query_scalar(query).bind(self.thread).fetch_all(&self.store.pool).await.unwrap()
    }

    /// The run that was given the first report of the chat, once it has ended.
    pub async fn reported(&self) -> Run {
        let query =
            "SELECT r.id FROM workflows w JOIN runs r ON r.id = w.report_run WHERE r.thread_id = ? ORDER BY r.id";
        let start = Instant::now();
        loop {
            let found: Option<i64> =
                sqlx::query_scalar(query).bind(self.thread).fetch_optional(&self.store.pool).await.unwrap();
            if let Some(run) = found {
                return self.ended(run).await;
            }
            assert!(start.elapsed() < Duration::from_secs(20), "there is no report");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// Advances until `reached`, then drops the call, as if the server had stopped at that moment.
    pub async fn stop_during(&self, run: &Run, reached: impl Future<Output = ()>) {
        let token = CancellationToken::new();
        tokio::select! {
            done = self.engine.advance(run.id, &token) => panic!("the step ended first: {done:?}"),
            () = reached => {}
        }
    }

    pub async fn send(&self, text: &str) -> Run {
        self.store.store.enqueue(self.thread, self.first(text)).await.unwrap()
    }

    /// The message of the user that a run begins with.
    pub fn first(&self, text: &str) -> NewMessage {
        NewMessage {
            role: Role::User,
            content: text.into(),
            tool_calls: Vec::new(),
            call_id: None,
            hidden: false,
            outside: false,
        }
    }

    pub async fn advance(&self, run: &Run) -> Advance {
        self.engine.advance(run.id, &CancellationToken::new()).await.unwrap()
    }

    /// Advances until the run ends or waits, and gives it as it is then.
    pub async fn drive(&self, run: &Run) -> Run {
        for _ in 0..200 {
            if self.advance(run).await != Advance::Again {
                return self.run(run).await;
            }
        }
        panic!("the run does not end");
    }

    pub async fn ask(&self, text: &str) -> Run {
        let run = self.send(text).await;
        self.drive(&run).await
    }

    pub async fn run(&self, run: &Run) -> Run {
        self.store.store.run(run.id).await.unwrap()
    }

    /// The steps of the run as `kind status`.
    pub async fn steps(&self, run: &Run) -> Vec<String> {
        let query = "SELECT kind || ' ' || status FROM steps WHERE run_id = ? ORDER BY seq";
        sqlx::query_scalar(query).bind(run.id).fetch_all(&self.store.pool).await.unwrap()
    }

    /// The messages of this run only.
    pub async fn messages(&self, run: &Run) -> Vec<Message> {
        let mut messages = self.store.store.context(run).await.unwrap().messages;
        messages.retain(|message| message.run_id == run.id);
        messages
    }

    pub async fn last(&self, run: &Run) -> Message {
        self.messages(run).await.pop().unwrap()
    }

    pub fn events(&mut self) -> Vec<Event> {
        self.envelopes().into_iter().map(|envelope| envelope.event).collect()
    }

    pub fn envelopes(&mut self) -> Vec<Envelope> {
        std::iter::from_fn(|| self.events.try_recv().ok()).collect()
    }
}

pub async fn until(reached: impl Fn() -> bool) {
    let start = Instant::now();
    while !reached() {
        assert!(start.elapsed() < Duration::from_secs(10), "it did not happen");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A text with a call after it that ends in its arguments because the token limit was reached.
pub fn cut_off_call(text: &str) -> Reply {
    let call = json!({"id": "c1", "type": "function", "function": {"name": "write_file", "arguments": "{\"pa"}});
    let message = json!({"role": "assistant", "content": text, "tool_calls": [call]});
    let choice = json!({"index": 0, "finish_reason": "length", "message": message});
    Reply::Status(200, json!({"choices": [choice]}).to_string())
}

pub fn calls(calls: &[(&str, Value)]) -> Reply {
    Reply::Calls(None, calls.iter().map(|(name, args)| ((*name).to_owned(), args.to_string())).collect())
}

/// The run that a message started.
pub fn run_id(sent: Sent) -> i64 {
    match sent {
        Sent::Run(run) => run,
        Sent::Reply(reply) => panic!("no run but a reply: {reply}"),
    }
}

/// The answer to a command.
pub fn reply(sent: Sent) -> String {
    match sent {
        Sent::Reply(reply) => reply,
        Sent::Run(run) => panic!("no reply but the run {run}"),
    }
}

pub fn failed(run: &Run) -> &str {
    assert_eq!(run.status, RunStatus::Failed);
    run.error.as_deref().unwrap()
}

/// Has a server of its own as the judge, which answers every question with this. Nothing is an answer that nobody can use.
pub async fn judged_by(answer: Option<&'static str>) -> (Fixture, ModelServer) {
    let judge = ModelServer::start().await;
    judge.follow_with(move |request| {
        let answers = request["response_format"]["json_schema"]["schema"]["properties"].as_object().unwrap();
        let answers: Value = answers.keys().map(|name| (name.clone(), answer.into())).collect::<Map<_, _>>().into();
        (Duration::ZERO, Reply::Text(answers.to_string()))
    });
    let url = judge.url();
    let f = engine_with(|settings| {
        let mut backend = settings.backends[0].clone();
        (backend.name, backend.model, backend.base_url) = ("judge".into(), "small".into(), Some(url));
        settings.backends.push(backend);
        settings.roles.checks = vec!["judge".into()];
    })
    .await;
    (f, judge)
}
