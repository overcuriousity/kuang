//! A toolbox with its own workspace and database, and a web server for it to fetch from.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Router;
use axum::extract::Request;
use axum::middleware::{Next, from_fn};
use kuang::config::{Limits, Settings};
use kuang::engine::scope::Scope;
use kuang::files::Files;
use kuang::llm::Pool;
use kuang::memory::search::Search;
use kuang::store::Origin;
use kuang::tools::redact::Redactor;
use kuang::tools::{Caller, ToolOutput, Toolbox};
use serde_json::Value;
use time::OffsetDateTime;
use tokio_util::sync::CancellationToken;

use super::TestStore;
use super::sandbox::{Place, place};

pub struct Tools {
    pub toolbox: Toolbox,
    pub place: Place,
    pub store: TestStore,
    scope: Scope,
}

pub async fn tools() -> Tools {
    tools_with(&super::settings()).await
}

pub async fn tools_with(settings: &Settings) -> Tools {
    let (place, store) = (place(), super::store().await);
    let search = Arc::new(Search::new(store.store.clone(), &settings.owner, None));
    let files = Files::new(place.workspace.parent().unwrap());
    // Nobody that could be asked is there.
    let decider = super::decider(settings, Pool::new(Vec::new()), place.workspace.parent().unwrap(), &store.store);
    let (sandbox, redactor) = (place.sandbox.clone(), Redactor::new([]));
    let toolbox = Toolbox::new(store.store.clone(), search, sandbox, files, settings, redactor, decider);
    Tools { toolbox, place, store, scope: Scope::chat(true, Limits::default()) }
}

/// Settings that let `fetch_url` reach these networks.
pub fn allowing(networks: &[&str]) -> Settings {
    let mut settings = super::settings();
    settings.fetch.allow_private = networks.iter().map(|n| n.parse().unwrap()).collect();
    settings
}

impl Tools {
    pub async fn run(&self, name: &str, args: Value) -> ToolOutput {
        self.run_after(false, name, args).await
    }

    /// `outside`: whether the run has seen outside content before this call.
    pub async fn run_after(&self, outside: bool, name: &str, args: Value) -> ToolOutput {
        let caller = Caller { outside, ..self.owner() };
        if matches!(name, "read_file" | "fetch_url" | "search_web") {
            self.has_run(caller.run).await;
        }
        self.toolbox.run(name, args.as_object().unwrap(), caller, &CancellationToken::new()).await
    }

    /// What is read is saved with the run.
    async fn has_run(&self, run: i64) {
        let thread = self.store.store.thread(self.store.user, Some("tools"), Origin::Web).await.unwrap().id;
        let sql =
            "INSERT OR IGNORE INTO runs (id, thread_id, kind, status, created_at) VALUES (?, ?, 'chat', 'running', ?)";
        let now = OffsetDateTime::now_utc();
        sqlx::query(sql).bind(run).bind(thread).bind(now).execute(&self.store.pool).await.unwrap();
    }

    /// A call of the owner's chat.
    pub fn owner(&self) -> Caller<'_> {
        Caller {
            scope: &self.scope,
            outside: false,
            is_approved: false,
            said_at: OffsetDateTime::now_utc(),
            run: 1,
            message: 1,
            call: "c",
            context_size: 32768,
        }
    }

    pub fn names(&self) -> Vec<&str> {
        self.toolbox.defs().iter().map(|d| d.name.as_str()).collect()
    }
}

pub struct Site {
    pub address: SocketAddr,
    hits: Arc<AtomicUsize>,
}

impl Site {
    pub async fn start(pages: Router) -> Self {
        Self::on("127.0.0.1", pages).await
    }

    pub async fn on(ip: &str, pages: Router) -> Self {
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = hits.clone();
        let count = from_fn(move |request: Request, next: Next| {
            counter.fetch_add(1, Ordering::SeqCst);
            next.run(request)
        });
        let listener = tokio::net::TcpListener::bind((ip, 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, pages.layer(count)).await.unwrap() });
        Self { address, hits }
    }

    pub fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.address)
    }

    pub fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }
}
