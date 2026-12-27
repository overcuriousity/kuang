//! Requests to the JSON API, as a script with a token makes them.

use axum::body::{Body, BodyDataStream};
use axum::http::{Request, Response, StatusCode, header};
use futures_util::StreamExt;
use kuang::config::APP;
use oc_kit::config::OcConfig;
use serde_json::Value;

use super::model_server::ModelServer;
use super::{App, app_with, body, now};

/// An app whose model is a stand-in server, and a token of the owner.
pub async fn api_app() -> (App, ModelServer, String) {
    let server = ModelServer::start().await;
    let url = server.url();
    let a = app_with(OcConfig::default(), |s| s.backends[0].base_url = Some(url)).await;
    let token = token(&a, "alice").await;
    (a, server, token)
}

/// The user is created if there is none of this name.
pub async fn token(a: &App, name: &str) -> String {
    let pool = &a.st.pool;
    if oc_kit::identity::users::by_username(pool, name).await.unwrap().is_none() {
        super::add_user(pool, name).await;
    }
    let user = oc_kit::identity::users::by_username(pool, name).await.unwrap().unwrap();
    oc_kit::identity::tokens::mint(pool, user.id, "test", APP, now()).await.unwrap().1
}

pub fn request(method: &str, uri: &str, token: &str) -> axum::http::request::Builder {
    let builder = Request::builder().method(method).uri(uri).header(header::HOST, "localhost:8080");
    if token.is_empty() { builder } else { builder.header(header::AUTHORIZATION, format!("Bearer {token}")) }
}

pub async fn get(a: &App, uri: &str, token: &str) -> Response<Body> {
    a.send(request("GET", uri, token).body(Body::empty()).unwrap()).await
}

pub async fn post(a: &App, uri: &str, token: &str, json: &Value) -> Response<Body> {
    let r = request("POST", uri, token).header(header::CONTENT_TYPE, "application/json");
    a.send(r.body(Body::from(json.to_string())).unwrap()).await
}

/// With a body as JSON, or with none.
pub async fn call(a: &App, method: &str, uri: &str, token: &str, json: Option<&Value>) -> Response<Body> {
    let r = request(method, uri, token);
    let r = match json {
        Some(json) => r.header(header::CONTENT_TYPE, "application/json").body(Body::from(json.to_string())),
        None => r.body(Body::empty()),
    };
    a.send(r.unwrap()).await
}

pub async fn json(res: Response<Body>) -> Value {
    assert_eq!(res.headers()[header::CONTENT_TYPE], "application/json");
    serde_json::from_str(&body(res).await).unwrap()
}

/// The status and the sentence of a refusal.
pub async fn refusal(res: Response<Body>) -> (StatusCode, String) {
    let status = res.status();
    let mut value = json(res).await;
    let object = value.as_object_mut().unwrap();
    let sentence = object.remove("error").unwrap().as_str().unwrap().to_owned();
    assert!(object.is_empty(), "{object:?}");
    (status, sentence)
}

pub async fn thread(a: &App, token: &str, name: &str) -> i64 {
    let res = post(a, "/api/v1/threads", token, &serde_json::json!({"name": name, "origin": "terminal"})).await;
    assert_eq!(res.status(), StatusCode::OK);
    json(res).await["id"].as_i64().unwrap()
}

/// The events of an open stream, one at a time.
pub struct Stream {
    body: BodyDataStream,
    buffer: String,
}

impl Stream {
    pub async fn open(a: &App, token: &str, thread: i64) -> Self {
        Self::read(get(a, &format!("/api/v1/threads/{thread}/events"), token).await)
    }

    /// Of an answer that opened a stream.
    pub fn read(res: Response<Body>) -> Self {
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(res.headers()[header::CONTENT_TYPE], "text/event-stream");
        Self { body: res.into_body().into_data_stream(), buffer: String::new() }
    }

    /// The name and data of the next event, or nothing once the stream has ended.
    pub async fn next(&mut self) -> Option<(String, String)> {
        loop {
            if let Some((block, rest)) = self.buffer.split_once("\n\n") {
                let name = block.lines().find_map(|line| line.strip_prefix("event: ")).map(str::to_owned);
                let data: Vec<&str> = block.lines().filter_map(|line| line.strip_prefix("data: ")).collect();
                let event = name.filter(|_| !data.is_empty()).map(|name| (name, data.join("\n")));
                self.buffer = rest.to_owned();
                match event {
                    Some(event) => return Some(event),
                    None => continue,
                }
            }
            let wait = std::time::Duration::from_secs(20);
            let chunk = tokio::time::timeout(wait, self.body.next()).await.expect("the stream says nothing")?;
            self.buffer.push_str(std::str::from_utf8(&chunk.unwrap()).unwrap());
        }
    }

    /// Every event up to and with the one that ends a run.
    pub async fn until_ended(&mut self) -> Vec<(String, Value)> {
        let mut events = Vec::new();
        while let Some((name, data)) = self.next().await {
            let ended = name == "ended";
            events.push((name, serde_json::from_str(&data).unwrap()));
            if ended {
                return events;
            }
        }
        panic!("the stream ended first: {events:?}");
    }
}
