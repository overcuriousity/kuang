//! An engine with a stand-in model server, its own workspace and database, and one thread.

use std::sync::Arc;
use std::time::{Duration, Instant};

use kuang::config::Settings;
use kuang::engine::prompt::Prompts;
use kuang::engine::{Advance, Engine, EngineParts, recover};
use kuang::llm::{NamedBackend, Pool};
use kuang::store::{Message, NewMessage, Origin, Role, Run, RunStatus};
use kuang::tools::Toolbox;
use kuang::tools::defs::defs;
use kuang::tools::path::{Envelope, Event, Events, ToolPath};
use kuang::tools::redact::Redactor;
use oc_kit::config::Secret;
use serde_json::Value;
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
    let engine = Arc::new(build(&store, &place, &settings, &sender));
    Fixture { engine, server, store, place, settings, thread, sender, events }
}

fn build(store: &TestStore, place: &Place, settings: &Settings, events: &Events) -> Engine {
    let store = store.store.clone();
    let redactor = Redactor::new([KEY.to_owned()]);
    let tools = Toolbox::new(store.clone(), place.sandbox.clone(), settings, redactor.clone());
    let path = ToolPath::new(store.clone(), tools, settings.tools.clone(), redactor.clone(), events.clone());
    let pool = |names: &[String]| {
        let named = |name: &String| settings.backends.iter().find(|b| b.name == *name).unwrap();
        Pool::new(names.iter().map(|name| Arc::new(NamedBackend::new(named(name)).unwrap())).collect())
    };
    Engine::new(EngineParts {
        store,
        base: pool(&settings.roles.base),
        compaction: pool(&settings.roles.compaction),
        path,
        prompts: Prompts::load(place.workspace.parent().unwrap()).unwrap(),
        limits: settings.limits.clone(),
        context: settings.context.clone(),
        events: events.clone(),
        redactor,
        timezone: settings.timezone.clone(),
    })
}

impl Fixture {
    /// What a restart does, with other settings if wanted.
    pub fn restart(&mut self, change: impl FnOnce(&mut Settings)) {
        change(&mut self.settings);
        self.engine = Arc::new(build(&self.store, &self.place, &self.settings, &self.sender));
    }

    /// The server stops and starts again: new connections, a new engine, then `recover`.
    pub async fn reboot(&mut self) -> Vec<i64> {
        self.store.reopen().await;
        self.restart(|_| {});
        recover(&self.store.store, &defs()).await.unwrap()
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
        let first = NewMessage {
            role: Role::User,
            content: text.into(),
            tool_calls: Vec::new(),
            call_id: None,
            hidden: false,
            outside: false,
        };
        self.store.store.enqueue(self.thread, first).await.unwrap()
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
        let mut messages = self.store.store.context(run).await.unwrap();
        messages.retain(|message| message.run_id == run.id);
        messages
    }

    pub async fn last(&self, run: &Run) -> Message {
        self.messages(run).await.pop().unwrap()
    }

    pub fn events(&mut self) -> Vec<Event> {
        std::iter::from_fn(|| self.events.try_recv().ok()).map(|envelope| envelope.event).collect()
    }
}

pub async fn until(reached: impl Fn() -> bool) {
    let start = Instant::now();
    while !reached() {
        assert!(start.elapsed() < Duration::from_secs(10), "it did not happen");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

pub fn calls(calls: &[(&str, Value)]) -> Reply {
    Reply::Calls(None, calls.iter().map(|(name, args)| ((*name).to_owned(), args.to_string())).collect())
}

pub fn failed(run: &Run) -> &str {
    assert_eq!(run.status, RunStatus::Failed);
    run.error.as_deref().unwrap()
}
