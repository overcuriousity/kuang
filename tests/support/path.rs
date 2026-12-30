//! A tool path with one run to make calls in.

use std::sync::Arc;

use kuang::config::Permission;
use kuang::engine::scope::Scope;
use kuang::files::Files;
use kuang::llm::Pool;
use kuang::memory::search::Search;
use kuang::store::{NewMessage, Origin, Role, Run, StepStatus, ToolCall};
use kuang::tools::Toolbox;
use kuang::tools::path::{Envelope, Event, Events, Outcome, ToolPath};
use kuang::tools::redact::Redactor;
use serde_json::Value;
use tokio::sync::broadcast::Receiver;
use tokio_util::sync::CancellationToken;

use super::TestStore;
use super::sandbox::{Place, place};
use super::tools::allowing;

pub const KEY: &str = "sk-test-0123456789abcdef";

pub struct Fixture {
    pub path: ToolPath,
    pub store: TestStore,
    pub place: Place,
    pub run: Run,
    /// Of the owner's chat.
    pub scope: Scope,
    events: Receiver<Envelope>,
}

pub async fn fixture(permissions: &[(&str, Permission)]) -> Fixture {
    let (place, store) = (place(), super::store().await);
    let mut settings = allowing(&["127.0.0.0/8"]);
    let redactor = Redactor::new([KEY.to_owned()]);
    let search = Arc::new(Search::new(store.store.clone(), &settings.owner, None));
    let files = Files::new(place.workspace.parent().unwrap());
    // Nobody that could be asked is there.
    let decider = super::decider(&settings, Pool::new(Vec::new()), place.workspace.parent().unwrap(), &store.store);
    let sandbox = place.sandbox.clone();
    let toolbox = Toolbox::new(store.store.clone(), search, sandbox, files, &settings, redactor.clone(), decider);
    // After the toolbox, so that a call of a denied tool gets this far.
    settings.tools = permissions.iter().map(|(name, permission)| ((*name).to_owned(), *permission)).collect();
    let scope = Scope::chat(true, settings.limits.clone());
    let events = Events::new(64);
    let receiver = events.subscribe();
    let path = ToolPath::new(store.store.clone(), toolbox, settings.into(), redactor, events);
    let thread = store.store.thread(store.user, Some("a"), Origin::Web).await.unwrap();
    let first = NewMessage {
        role: Role::User,
        content: "go".into(),
        tool_calls: Vec::new(),
        call_id: None,
        hidden: false,
        outside: false,
    };
    let run = store.store.enqueue(thread.id, first).await.unwrap();
    Fixture { path, store, place, run, scope, events: receiver }
}

pub fn call(id: &str, name: &str, args: Value) -> ToolCall {
    ToolCall { id: id.into(), name: name.into(), arguments: args.to_string() }
}

impl Fixture {
    pub async fn execute(&self, call: &ToolCall) -> Outcome {
        self.path.execute(&self.run, &self.scope, 1, call, &CancellationToken::new()).await.unwrap()
    }

    pub async fn statuses(&self) -> Vec<String> {
        let query = "SELECT status FROM steps WHERE kind = 'tool' OR status = 'unknown' ORDER BY seq";
        sqlx::query_scalar(query).fetch_all(&self.store.pool).await.unwrap()
    }

    pub async fn open(&self) -> Vec<(i64, StepStatus)> {
        let steps = self.store.store.open_steps(self.run.id).await.unwrap();
        steps.iter().map(|step| (step.id, step.status)).collect()
    }

    /// The tool messages, as call id and content.
    pub async fn results(&self) -> Vec<(String, String)> {
        let messages = self.store.store.context(&self.run).await.unwrap().messages;
        messages.into_iter().filter_map(|m| m.call_id.map(|id| (id, m.content))).collect()
    }

    pub fn events(&mut self) -> Vec<Event> {
        std::iter::from_fn(|| self.events.try_recv().ok()).map(|envelope| envelope.event).collect()
    }
}
