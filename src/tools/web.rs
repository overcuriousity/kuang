use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use encoding_rs::{Encoding, UTF_8};
use ipnet::{IpNet, Ipv4Net, Ipv6Net};
use regex::Regex;
use reqwest::Client;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::header::{ACCEPT, CONTENT_TYPE, LOCATION};
use serde_json::{Map, Value};
use tokio_util::sync::CancellationToken;
use url::{Host, Url};

use super::redact::Redactor;
use super::{CANCELLED, MAX_CHARS, ToolOutput, html, number_arg, sha256, shorten, text_arg};
use crate::config::Settings;
use crate::store::origins::page_address;

const TOTAL: Duration = Duration::from_secs(20);
const MAX_BYTES: usize = 8 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;
const MAX_RESULTS: u64 = 20;
const USER_AGENT: &str = concat!("Mozilla/5.0 (compatible; kuang/", env!("CARGO_PKG_VERSION"), ")");
const DUCKDUCKGO: &str = "https://api.duckduckgo.com/";

/// The tools that use the network. A failure is a sentence for the model.
pub(super) struct Web {
    owner: Reach,
    /// Without the networks in `allow_private`, which may hold what only the owner should see.
    guest: Reach,
    /// For the search server, which the owner chose.
    trusted: Client,
    searxng: Option<Url>,
    duckduckgo: Option<Url>,
    redactor: Redactor,
}

/// Connects only to addresses that are public or allowed.
struct Reach {
    client: Client,
    allowed: Arc<[IpNet]>,
    /// What to do about an address on a private network, as the second half of a sentence.
    advice: &'static str,
}

struct Page {
    url: Url,
    /// Each address on the way to it, with its own.
    passed: Vec<Url>,
    kind: String,
    body: Vec<u8>,
}

/// What is kept of a page, so that what came of it can be taken back.
pub(super) struct Fetched {
    pub(super) addresses: Vec<String>,
    /// Of all of its text.
    pub(super) sha256: String,
}

struct Hit {
    title: String,
    url: String,
    snippet: String,
}

impl Web {
    pub(super) fn new(settings: &Settings, redactor: Redactor) -> Result<Self, reqwest::Error> {
        let client = || {
            // Redirects are followed by hand, because each new address needs its own check.
            Client::builder().no_proxy().redirect(reqwest::redirect::Policy::none()).user_agent(USER_AGENT)
        };
        let reach = |allowed: &[IpNet], advice| {
            let allowed: Arc<[IpNet]> = allowed.into();
            let names = CheckedNames { allowed: allowed.clone() };
            Ok::<_, reqwest::Error>(Reach { client: client().dns_resolver(Arc::new(names)).build()?, allowed, advice })
        };
        Ok(Self {
            owner: reach(&settings.fetch.allow_private, FOR_OWNER)?,
            guest: reach(&[], FOR_GUEST)?,
            trusted: client().build()?,
            searxng: settings.search.searxng_url.clone(),
            duckduckgo: DUCKDUCKGO.parse().ok().filter(|_| settings.search.duckduckgo),
            redactor,
        })
    }

    pub(super) fn can_search(&self) -> bool {
        self.searxng.is_some() || self.duckduckgo.is_some()
    }

    fn reach(&self, owner: bool) -> &Reach {
        if owner { &self.owner } else { &self.guest }
    }

    pub(super) async fn fetch_url(
        &self,
        args: &Map<String, Value>,
        owner: bool,
        cancel: &CancellationToken,
    ) -> (ToolOutput, Option<Fetched>) {
        let max_chars = number_arg(args, "max_chars", MAX_CHARS as u64, MAX_CHARS as u64) as usize;
        let work = async {
            let url: Url = text_arg(args, "url")
                .trim()
                .parse()
                .map_err(|_| "This is not a full address; call fetch_url again with one that starts with https://.")?;
            let page =
                self.get(url, self.reach(owner), None, "text/html,application/xhtml+xml,text/plain,*/*;q=0.8").await?;
            let clean = |url: &Url| page_address(url.as_str()).map(|address| self.redactor.clean(&address));
            let addresses = page.passed.iter().filter_map(clean).collect();
            // Converting a large page keeps a processor busy for a moment.
            let text = tokio::task::spawn_blocking(move || page.into_text())
                .await
                .map_err(|_| "This page could not be read; try another address.")??;
            let text = self.redactor.clean(&text);
            Ok((shorten(&text, max_chars), Fetched { addresses, sha256: sha256(text.as_bytes()) }))
        };
        match within_limits(work, FETCH_TOO_SLOW, cancel).await {
            Ok((text, fetched)) => (outcome(Ok(text)), Some(fetched)),
            Err(sentence) => (outcome(Err(sentence)), None),
        }
    }

    pub(super) async fn search_web(
        &self,
        args: &Map<String, Value>,
        owner: bool,
        cancel: &CancellationToken,
    ) -> (ToolOutput, Vec<Fetched>) {
        let reach = self.reach(owner);
        let query = text_arg(args, "query");
        let max = number_arg(args, "max_results", 5, MAX_RESULTS) as usize;
        let mut found = Err("Search is not set up; continue without it.".to_owned());
        if let Some(server) = &self.searxng {
            found = within_limits(self.ask_searxng(server, query, reach), SEARCH_TOO_SLOW, cancel).await;
        }
        if let (Err(reason), Some(server), false) = (&found, &self.duckduckgo, cancel.is_cancelled()) {
            if self.searxng.is_some() {
                tracing::warn!(%reason, "the search server failed, so DuckDuckGo is asked");
            }
            found = within_limits(self.ask_duckduckgo(server, query, reach), SEARCH_TOO_SLOW, cancel).await;
        }
        let hits = found.as_deref().unwrap_or_default().iter().take(max);
        // Each for itself, because whoever means one of them does not mean the others.
        let read = hits.filter_map(|hit| {
            let text = self.redactor.clean(&format!("{}\n{}", hit.title, hit.snippet));
            let address = self.redactor.clean(&page_address(&hit.url)?);
            Some(Fetched { addresses: vec![address], sha256: sha256(text.as_bytes()) })
        });
        let read = read.collect();
        (outcome(found.map(|hits| listed(&hits, max, &self.redactor))), read)
    }

    async fn ask_searxng(&self, server: &Url, query: &str, reach: &Reach) -> Result<Vec<Hit>, String> {
        let mut url = server.clone();
        if let Ok(mut path) = url.path_segments_mut() {
            path.pop_if_empty().push("search");
        }
        url.query_pairs_mut().extend_pairs([("q", query), ("format", "json"), ("categories", "general")]);
        let data = self.json(url, reach, Some(server)).await?;
        let results = data["results"].as_array().ok_or(NOT_JSON)?;
        Ok(results.iter().map(|r| Hit::new(&r["title"], &r["url"], &r["content"])).collect())
    }

    /// The instant answer service, which needs no key; it knows topics rather than pages.
    async fn ask_duckduckgo(&self, server: &Url, query: &str, reach: &Reach) -> Result<Vec<Hit>, String> {
        let mut url = server.clone();
        url.query_pairs_mut().extend_pairs([
            ("q", query),
            ("format", "json"),
            ("no_html", "1"),
            ("skip_disambig", "1"),
        ]);
        let data = self.json(url, reach, None).await?;
        if !data.is_object() {
            return Err(NOT_JSON.into());
        }
        let topics = data["RelatedTopics"].as_array().into_iter().flatten();
        // Some entries are groups of topics.
        let topics = topics.flat_map(|t| t["Topics"].as_array().map_or(std::slice::from_ref(t), Vec::as_slice));
        let answer = Hit::new(&data["Heading"], &data["AbstractURL"], &data["AbstractText"]);
        let hits = std::iter::once(answer).chain(topics.map(|t| Hit::new(&Value::Null, &t["FirstURL"], &t["Text"])));
        Ok(hits.filter(|hit| !hit.url.is_empty() && !hit.snippet.is_empty()).collect())
    }

    async fn json(&self, url: Url, reach: &Reach, trusted: Option<&Url>) -> Result<Value, String> {
        let page = self.get(url, reach, trusted, "application/json").await.map_err(|reason| {
            let reason = reason.split(';').next().unwrap_or_default();
            format!("Search failed: {reason}; try again later or continue without it.")
        })?;
        serde_json::from_slice(&page.body).map_err(|_| NOT_JSON.into())
    }

    /// `trusted` is a server whose address is not checked, as long as the request stays on it.
    async fn get(&self, mut url: Url, reach: &Reach, trusted: Option<&Url>, accept: &str) -> Result<Page, String> {
        let mut passed = Vec::new();
        for _ in 0..=MAX_REDIRECTS {
            passed.push(url.clone());
            let client = if trusted.is_some_and(|server| server.origin() == url.origin()) {
                &self.trusted
            } else {
                reach.check(&url)?;
                &reach.client
            };
            let host = url.host_str().unwrap_or_default().to_owned();
            let failed = |error: reqwest::Error| failure(&host, reach.advice, &error);
            let mut response = client.get(url.clone()).header(ACCEPT, accept).send().await.map_err(failed)?;
            let status = response.status();
            if matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308)
                && let Some(target) = response.headers().get(LOCATION)
            {
                url = std::str::from_utf8(target.as_bytes())
                    .ok()
                    .and_then(|target| url.join(target).ok())
                    .ok_or_else(|| format!("{host} redirects to an address that cannot be read; try another one."))?;
                continue;
            }
            if !status.is_success() {
                return Err(format!("{host} answered with status {status}; try another address."));
            }
            let kind = response.headers().get(CONTENT_TYPE).and_then(|kind| kind.to_str().ok());
            let kind = kind.unwrap_or_default().to_ascii_lowercase();
            let mut body = Vec::new();
            while let Some(chunk) = response.chunk().await.map_err(failed)? {
                // The chunks are already unpacked, so a small response cannot grow beyond the limit.
                if body.len() + chunk.len() > MAX_BYTES {
                    return Err("This page is larger than 8 MiB; try a smaller one.".into());
                }
                body.extend_from_slice(&chunk);
            }
            return Ok(Page { url, passed, kind, body });
        }
        Err(format!("This address redirects more than {MAX_REDIRECTS} times; try another one."))
    }
}

impl Reach {
    /// A literal address never reaches the resolver, so it is checked here.
    fn check(&self, url: &Url) -> Result<(), String> {
        if !matches!(url.scheme(), "http" | "https") {
            return Err("Only http and https addresses can be fetched; try another one.".into());
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err("Addresses with a user name or password are not fetched; leave that part out.".into());
        }
        let ip = match url.host() {
            Some(Host::Ipv4(ip)) => IpAddr::V4(ip),
            Some(Host::Ipv6(ip)) => IpAddr::V6(ip),
            _ => return Ok(()),
        };
        if may_connect(ip, &self.allowed) { Ok(()) } else { Err(private(&ip.to_string(), self.advice)) }
    }
}

const FETCH_TOO_SLOW: &str = "No complete answer came within 20 seconds; try another address.";
const SEARCH_TOO_SLOW: &str = "Search did not answer within 20 seconds; try again later or continue without it.";
const NOT_JSON: &str = "The search server did not answer with JSON; continue without search and tell the user.";

/// The check happens where the connection gets its addresses, so there is no second lookup with another answer.
struct CheckedNames {
    allowed: Arc<[IpNet]>,
}

#[derive(Debug, thiserror::Error)]
#[error("the name leads to a private address only")]
struct PrivateName;

impl Resolve for CheckedNames {
    fn resolve(&self, name: Name) -> Resolving {
        let allowed = self.allowed.clone();
        Box::pin(async move {
            let found = tokio::net::lookup_host((name.as_str(), 0)).await?;
            let usable: Vec<SocketAddr> = found.filter(|address| may_connect(address.ip(), &allowed)).collect();
            if usable.is_empty() {
                return Err(PrivateName.into());
            }
            Ok(Box::new(usable.into_iter()) as Addrs)
        })
    }
}

fn may_connect(ip: IpAddr, allowed: &[IpNet]) -> bool {
    is_public(ip) || allowed.iter().any(|net| net.contains(&ip) || net.contains(&ip.to_canonical()))
}

/// What the IANA special-purpose registry does not call globally reachable, and what is reserved or multicast.
const NOT_PUBLIC_V4: [Ipv4Net; 15] = [
    Ipv4Net::new_assert(Ipv4Addr::new(0, 0, 0, 0), 8),
    Ipv4Net::new_assert(Ipv4Addr::new(10, 0, 0, 0), 8),
    Ipv4Net::new_assert(Ipv4Addr::new(100, 64, 0, 0), 10),
    Ipv4Net::new_assert(Ipv4Addr::new(127, 0, 0, 0), 8),
    Ipv4Net::new_assert(Ipv4Addr::new(169, 254, 0, 0), 16),
    Ipv4Net::new_assert(Ipv4Addr::new(172, 16, 0, 0), 12),
    Ipv4Net::new_assert(Ipv4Addr::new(192, 0, 0, 0), 24),
    Ipv4Net::new_assert(Ipv4Addr::new(192, 0, 2, 0), 24),
    Ipv4Net::new_assert(Ipv4Addr::new(192, 88, 99, 0), 24),
    Ipv4Net::new_assert(Ipv4Addr::new(192, 168, 0, 0), 16),
    Ipv4Net::new_assert(Ipv4Addr::new(198, 18, 0, 0), 15),
    Ipv4Net::new_assert(Ipv4Addr::new(198, 51, 100, 0), 24),
    Ipv4Net::new_assert(Ipv4Addr::new(203, 0, 113, 0), 24),
    Ipv4Net::new_assert(Ipv4Addr::new(224, 0, 0, 0), 4),
    Ipv4Net::new_assert(Ipv4Addr::new(240, 0, 0, 0), 4),
];

/// Only this part of IPv6 is given out for the public internet. That leaves out ::, ::1, 64:ff9b:1::/48, 100::/64,
/// 5f00::/16, fc00::/7, fe80::/10, fec0::/10, ff00::/8 and everything not assigned yet.
const GLOBAL_V6: Ipv6Net = Ipv6Net::new_assert(Ipv6Addr::new(0x2000, 0, 0, 0, 0, 0, 0, 0), 3);

const NOT_PUBLIC_V6: [Ipv6Net; 3] = [
    Ipv6Net::new_assert(Ipv6Addr::new(0x2001, 0, 0, 0, 0, 0, 0, 0), 23),
    Ipv6Net::new_assert(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 0), 32),
    Ipv6Net::new_assert(Ipv6Addr::new(0x3fff, 0, 0, 0, 0, 0, 0, 0), 20),
];

/// The parts of 2001::/23 that the registry calls globally reachable.
const PUBLIC_AFTER_ALL: [Ipv6Net; 7] = [
    Ipv6Net::new_assert(Ipv6Addr::new(0x2001, 1, 0, 0, 0, 0, 0, 1), 128),
    Ipv6Net::new_assert(Ipv6Addr::new(0x2001, 1, 0, 0, 0, 0, 0, 2), 128),
    Ipv6Net::new_assert(Ipv6Addr::new(0x2001, 1, 0, 0, 0, 0, 0, 3), 128),
    Ipv6Net::new_assert(Ipv6Addr::new(0x2001, 3, 0, 0, 0, 0, 0, 0), 32),
    Ipv6Net::new_assert(Ipv6Addr::new(0x2001, 4, 0x112, 0, 0, 0, 0, 0), 48),
    Ipv6Net::new_assert(Ipv6Addr::new(0x2001, 0x20, 0, 0, 0, 0, 0, 0), 28),
    Ipv6Net::new_assert(Ipv6Addr::new(0x2001, 0x30, 0, 0, 0, 0, 0, 0), 28),
];

pub fn is_public(ip: IpAddr) -> bool {
    let ip = match ip {
        IpAddr::V4(ip) => return !NOT_PUBLIC_V4.iter().any(|net| net.contains(&ip)),
        IpAddr::V6(ip) => ip,
    };
    if let Some(inner) = embedded(ip) {
        return is_public(inner.into());
    }
    let among = |nets: &[Ipv6Net]| nets.iter().any(|net| net.contains(&ip));
    GLOBAL_V6.contains(&ip) && (!among(&NOT_PUBLIC_V6) || among(&PUBLIC_AFTER_ALL))
}

/// The IPv4 address that a mapped, NAT64 or 6to4 address leads to.
fn embedded(ip: Ipv6Addr) -> Option<Ipv4Addr> {
    let (high, low) = match ip.segments() {
        [0, 0, 0, 0, 0, 0xffff, high, low] | [0x64, 0xff9b, 0, 0, 0, 0, high, low] => (high, low),
        [0x2002, high, low, ..] => (high, low),
        _ => return None,
    };
    let ([a, b], [c, d]) = (high.to_be_bytes(), low.to_be_bytes());
    Some(Ipv4Addr::new(a, b, c, d))
}

const FOR_OWNER: &str = "which is not allowed; use a public address, or ask the user to add the network to \
                         app.fetch.allow_private.";
const FOR_GUEST: &str = "which is not allowed; use a public address.";

fn private(host: &str, advice: &str) -> String {
    format!("{host} is on a private network, {advice}")
}

fn failure(host: &str, advice: &str, error: &reqwest::Error) -> String {
    let mut cause: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(inner) = cause {
        if inner.is::<PrivateName>() {
            return private(host, advice);
        }
        cause = inner.source();
    }
    if error.is_connect() {
        format!("{host} cannot be reached; check the address or try another one.")
    } else {
        format!("{host} did not send a complete answer; try again or use another address.")
    }
}

async fn within_limits<T>(
    work: impl Future<Output = Result<T, String>>,
    too_slow: &str,
    cancel: &CancellationToken,
) -> Result<T, String> {
    tokio::select! {
        done = tokio::time::timeout(TOTAL, work) => {
            done.unwrap_or_else(|_| Err(too_slow.into()))
        }
        () = cancel.cancelled() => Err(CANCELLED.into()),
    }
}

fn outcome(done: Result<String, String>) -> ToolOutput {
    let ok = done.is_ok();
    ToolOutput { text: done.unwrap_or_else(|sentence| sentence), ok, outside: true, file: None }
}

impl Hit {
    fn new(title: &Value, url: &Value, snippet: &Value) -> Self {
        let line = |value: &Value| value.as_str().unwrap_or_default().split_whitespace().collect::<Vec<_>>().join(" ");
        Self { title: line(title), url: line(url), snippet: line(snippet) }
    }
}

fn listed(hits: &[Hit], max: usize, redactor: &Redactor) -> String {
    let lines = hits.iter().take(max).enumerate().map(|(i, hit)| {
        let parts = [&hit.title, &hit.url, &hit.snippet].into_iter().filter(|part| !part.is_empty());
        format!("{}. {}", i + 1, parts.map(String::as_str).collect::<Vec<_>>().join("\n   "))
    });
    let text = lines.collect::<Vec<_>>().join("\n");
    if text.is_empty() {
        "Nothing was found; try other words.".into()
    } else {
        shorten(&redactor.clean(&text), MAX_CHARS)
    }
}

impl Page {
    fn into_text(self) -> Result<String, String> {
        let start = String::from_utf8_lossy(&self.body[..self.body.len().min(1024)]).to_ascii_lowercase();
        let is_html = self.kind.contains("html")
            || (self.kind.is_empty() && ["<!doctype html", "<html"].iter().any(|s| start.trim_start().starts_with(s)));
        let named = charset(&self.kind).or_else(|| charset(&start).filter(|_| is_html));
        let (text, _, broken) = named.unwrap_or(UTF_8).decode(&self.body);
        let says_text = ["text/", "html", "json", "xml", "javascript"].iter().any(|kind| self.kind.contains(kind));
        if text.contains('\0') || (broken && !says_text) {
            let kind = self.kind.split(';').next().unwrap_or_default().trim();
            let kind = if kind.is_empty() { String::new() } else { format!("{kind}, ") };
            return Err(format!("This is not a text page ({kind}{} bytes); try another address.", self.body.len()));
        }
        let text = if is_html { html::to_text(&text, &self.url) } else { text.into_owned() };
        if text.trim().is_empty() {
            return Err("This page has no text, perhaps because it needs a browser; try another address.".into());
        }
        Ok(text)
    }
}

/// Works for a `Content-Type` header and for a `<meta>` tag, both in lower case.
fn charset(text: &str) -> Option<&'static Encoding> {
    #[expect(clippy::expect_used, reason = "the pattern is a constant, and the tests of this module compile it")]
    static CHARSET: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"charset\s*=\s*["']?([\w:.-]+)"#).expect("the pattern is valid"));
    Encoding::for_label(CHARSET.captures(text)?.get(1)?.as_str().as_bytes())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use axum::Router;
    use axum::http::StatusCode;
    use serde_json::json;

    use super::*;

    async fn server(status: StatusCode, body: Value) -> Url {
        let pages = Router::new().fallback(move || async move { (status, body.to_string()) });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, pages).await.unwrap() });
        format!("http://{address}/").parse().unwrap()
    }

    async fn search(searxng: Option<Url>, duckduckgo: Url) -> ToolOutput {
        let mut settings = Settings::default();
        settings.search.searxng_url = searxng;
        settings.fetch.allow_private = vec!["127.0.0.0/8".parse().unwrap()];
        let web = Web { duckduckgo: Some(duckduckgo), ..Web::new(&settings, Redactor::new([])).unwrap() };
        let args = json!({"query": "tea", "max_results": 3});
        web.search_web(args.as_object().unwrap(), true, &CancellationToken::new()).await.0
    }

    fn instant_answer() -> Value {
        json!({
            "Heading": "Tea", "AbstractURL": "https://a.example/", "AbstractText": "A drink.",
            "RelatedTopics": [
                {"FirstURL": "https://b.example/", "Text": "Green tea"},
                {"Name": "See also", "Topics": [
                    {"FirstURL": "https://c.example/", "Text": "Cup"}, {"FirstURL": "https://d.example/", "Text": "Pot"},
                ]},
            ],
        })
    }

    #[tokio::test]
    async fn duckduckgo_answers_when_the_search_server_fails() {
        let broken = server(StatusCode::FORBIDDEN, Value::Null).await;
        for searxng in [None, Some(broken)] {
            let done = search(searxng, server(StatusCode::OK, instant_answer()).await).await;
            let expected = "1. Tea\n   https://a.example/\n   A drink.\n2. https://b.example/\n   Green tea\n\
                3. https://c.example/\n   Cup";
            assert_eq!((done.text.as_str(), done.ok, done.outside), (expected, true, true));
        }
    }

    #[tokio::test]
    async fn duckduckgo_is_not_asked_when_the_search_server_answers() {
        let results = json!({"results": [{"title": "T", "url": "https://t.example/", "content": "c"}]});
        let done = search(Some(server(StatusCode::OK, results).await), server(StatusCode::OK, instant_answer()).await);
        assert_eq!(done.await.text, "1. T\n   https://t.example/\n   c");
    }
}
