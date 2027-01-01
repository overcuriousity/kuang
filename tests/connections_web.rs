//! The page of the messengers: how they are, what was not sent, and the verification in Matrix.

#![cfg(feature = "matrix")]
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::sync::Arc;

use axum::http::StatusCode;
use kuang::channels::{Arrived, Channel, ChannelName, ChatKind, Checking, Emoji, Stage, State, Trust, Verification};
use serde_json::{Value, json};
use support::api::{call, get, json, token};
use support::body;
use support::fake_channel::FakeChannel;
use support::pages::{Garden, between, garden, garden_with, has, item, listed, notices, now};

const MATRIX: ChannelName = ChannelName::Matrix;
const SEVEN: [(&str, &str); 7] = [
    ("🐶", "Dog"),
    ("🔑", "Key"),
    ("☂️", "Umbrella"),
    ("🎂", "Cake"),
    ("🚀", "Rocket"),
    ("🎸", "Guitar"),
    ("📌", "Pin"),
];

fn matrix() -> kuang::config::Matrix {
    toml::from_str(
        "homeserver = 'https://example.org'\nuser_id = '@kuang:example.org'\npassword = 'x'\n\
         owners = ['@alice:example.org']\nguests = ['@bob:example.org']\ngroups = ['!all:example.org']",
    )
    .unwrap()
}

/// With Matrix, which runs.
async fn connected() -> (Garden, Arc<FakeChannel>) {
    let mut g = garden_with(|settings| settings.matrix = Some(matrix())).await;
    g.store = g.store.clone().owned_by("alice");
    let channel = FakeChannel::new(MATRIX);
    channel.is(State::Connected { since: now(), hint: None }, None);
    channel.verifies(verification(Trust::Unverified, None));
    g.a.st.service.attach(vec![channel.clone() as Arc<dyn Channel>]);
    (g, channel)
}

fn verification(trust: Trust, stage: Option<Stage>) -> Verification {
    let person = "@alice:example.org".to_owned();
    let latest = stage.map(|stage| Checking { id: 77, person: person.clone(), device: Some("PHONE<b>".into()), stage });
    Verification { people: vec![(person, trust)], latest: latest.into_iter().collect() }
}

fn comparing() -> Stage {
    Stage::Comparing(SEVEN.map(|(symbol, name)| Emoji { symbol, name }).to_vec())
}

/// A chat with one answer to a command in the outbox. Gives the number of that.
async fn told(g: &Garden, address: &str, kind: ChatKind, sender: &str, text: &str) -> i64 {
    let message = Arrived {
        event: format!("{address} {text}"),
        address: address.into(),
        chat_name: address.trim_matches('!').split(':').next().unwrap().into(),
        sender: sender.into(),
        kind,
        text: "/x".into(),
        quoted: None,
        forwarded: false,
        media: Vec::new(),
        reaction: None,
        sent_at: now(),
    };
    g.store.receive(MATRIX, &[message], None).await.unwrap();
    for chat in support::chats_with_received(&g.store, now()).await {
        let received = g.store.next_received(chat, now()).await.unwrap().unwrap();
        assert!(g.store.answer_command(received.id, text).await.unwrap());
    }
    sqlx::query_scalar("SELECT MAX(id) FROM outbox").fetch_one(&g.a.st.pool).await.unwrap()
}

async fn failed(g: &Garden, text: &str) -> i64 {
    let parcel = told(g, "!own:example.org", ChatKind::Owner, "@alice:example.org", text).await;
    assert!(g.store.fail(parcel, "The room is <gone>.").await.unwrap());
    parcel
}

async fn state(g: &Garden, parcel: i64) -> String {
    let sql = "SELECT state FROM outbox WHERE id = ?";
    sqlx::query_scalar(sql).bind(parcel).fetch_one(&g.a.st.pool).await.unwrap()
}

#[tokio::test]
async fn without_a_messenger_the_page_says_how_to_set_one_up() {
    let g = garden().await;
    let page = g.page("/connections").await;
    has(&page, &["<h1", "Connections", "[app.signal]", "Not set up"]);
    has(&page, &["[app.matrix]"]);
    for absent in ["Verification", "Chats", "Not sent"] {
        assert!(!page.contains(&format!(">{absent}")), "{absent}");
    }
}

#[tokio::test]
async fn the_chat_leads_to_the_page_only_if_there_is_something_on_it() {
    let link = "href=\"/connections\"";
    let mut g = garden().await;
    g.store = g.store.owned_by("alice");
    let chat = format!("/threads/{}", g.thread);
    assert!(!g.page(&chat).await.contains(link));
    // Of a messenger that is no longer configured.
    let waits = told(&g, "!own:example.org", ChatKind::Owner, "@alice:example.org", "one").await;
    has(&g.page(&chat).await, &[link]);
    g.store.fail(waits, "No.").await.unwrap();
    has(&g.page(&chat).await, &[link]);
    g.store.discard(waits).await.unwrap();
    assert!(!g.page(&chat).await.contains(link));

    let g = garden_with(|settings| settings.matrix = Some(matrix())).await;
    has(&g.page(&format!("/threads/{}", g.thread)).await, &[link]);
}

#[tokio::test]
async fn what_is_configured_and_does_not_run_yet_is_starting() {
    let g = garden_with(|settings| settings.matrix = Some(matrix())).await;
    has(&g.page("/connections").await, &["Starting"]);
}

#[tokio::test]
async fn each_state_is_shown_with_what_helps() {
    let (g, channel) = connected().await;
    has(&g.page("/connections").await, &["oc-status--success", "Connected since"]);

    channel.is(State::Connected { since: now(), hint: Some("Somebody <new> has `written`.".into()) }, None);
    let page = g.page("/connections").await;
    has(&page, &["oc-status--success", "Somebody &#60;new&#62; has <code>written</code>."]);
    assert!(!page.contains("oc-status--danger"));

    channel.is(State::Failing("The keys are missing.".into()), Some("https://example.org/confirm?a=1&b=2"));
    let page = g.page("/connections").await;
    has(&page, &["oc-status--danger", "Does not work", "The keys are missing."]);
    has(&page, &["href=\"https://example.org/confirm?a=1&#38;b=2\"", "rel=\"noopener noreferrer\""]);

    channel.is(State::Failing("Odd.".into()), Some("javascript:alert(1)"));
    let page = g.page("/connections").await;
    assert!(!page.contains("href=\"javascript"), "{page}");
}

#[tokio::test]
async fn chats_are_listed_and_only_those_of_the_owner_lead_to_their_thread() {
    let (g, channel) = connected().await;
    channel.is_open("!bob:example.org");
    told(&g, "!own:example.org", ChatKind::Owner, "@alice:example.org", "the secret of the owner").await;
    let waits = told(&g, "!bob:example.org", ChatKind::Guest, "@bob:example.org", "the secret of bob").await;
    g.store.send_later(waits, now() + time::Duration::hours(1), "Too many requests.").await.unwrap();
    told(&g, "!old:example.org", ChatKind::Guest, "@gone:example.org", "x").await;

    let page = g.page("/connections").await;
    let chats = listed(&page, "chat");
    assert_eq!(chats.len(), 3);
    let shown = |number: usize| item(&page, &format!("chat-{}", chats[number])).to_owned();
    has(&shown(0), &["Matrix: own", "href=\"/threads/", "1 message waits"]);
    assert!(!shown(0).contains("Not encrypted"));
    has(&shown(1), &["Matrix: bob", "Not encrypted", "Too many requests.", "Next attempt"]);
    assert!(!shown(1).contains("href="));
    has(&shown(2), &["in the lists of the configuration any more"]);
    assert!(!page.contains("the secret"), "what waits is only counted");
}

#[tokio::test]
async fn what_was_not_sent_can_be_sent_again_or_discarded_with_a_way_back() {
    let (g, _channel) = connected().await;
    let (first, second) = (failed(&g, "Moss & <b>fern</b>").await, failed(&g, "Lichen").await);
    let guest = told(&g, "!bob:example.org", ChatKind::Guest, "@bob:example.org", "for bob alone").await;
    g.store.fail(guest, "Refused.").await.unwrap();

    let page = g.page("/connections").await;
    assert_eq!(listed(&page, "failed"), [guest, second, first].map(|id| id.to_string()));
    let entry = item(&page, &format!("failed-{first}"));
    has(entry, &["The answer to a command", "The room is &#60;gone&#62;.", "Moss &amp; &lt;b&gt;fern&lt;/b&gt;"]);
    assert!(!page.contains("for bob alone"));

    let page = g.done(&format!("/connections/outbox/{first}/retry"), "").await;
    assert_eq!((state(&g, first).await.as_str(), listed(&page, "failed").len()), ("waiting", 2));

    let page = g.done(&format!("/connections/outbox/{second}/discard"), "").await;
    assert_eq!(state(&g, second).await, "discarded");
    assert_eq!(listed(&page, "failed"), [guest.to_string()]);
    has(notices(&page), &["Discarded", "Undo", &format!("action=\"/connections/outbox/{second}/restore\"")]);
    let page = g.done(&format!("/connections/outbox/{second}/restore"), "").await;
    assert_eq!((state(&g, second).await.as_str(), listed(&page, "failed").len()), ("failed", 2));
    has(item(&page, &format!("failed-{second}")), &["The room is &#60;gone&#62;."]);

    // Another page has done it before, or it never was.
    let gone = "no longer among those that were not sent";
    for uri in [format!("/connections/outbox/{first}/retry"), "/connections/outbox/9999/discard".into()] {
        has(&g.refused(&uri, "", StatusCode::CONFLICT).await, &["role=\"alert\"", gone]);
    }
    g.refused(&format!("/connections/outbox/{second}/restore"), "", StatusCode::CONFLICT).await;
    g.refused(&format!("/connections/outbox/{second}/burn"), "", StatusCode::NOT_FOUND).await;
}

#[tokio::test]
async fn the_emoji_are_shown_with_their_names_and_answered_by_a_click() {
    let (g, channel) = connected().await;
    has(&g.page("/connections").await, &["Not verified yet", "open the profile of Kuang", "about a minute"]);

    channel.verifies(verification(Trust::Unverified, Some(comparing())));
    let page = g.page("/connections").await;
    let shown = between(&page, "class=\"kg-emoji\"", "</ol>");
    let mut from = 0;
    for (symbol, name) in SEVEN {
        from += shown[from..].find(symbol).unwrap_or_else(|| panic!("{symbol}"));
        from += shown[from..].find(name).unwrap_or_else(|| panic!("{name}"));
    }
    assert!(!page.contains("name=\"matches\""), "htmx would find it in the place of a method of the form");
    has(&page, &["They match", "They differ", "PHONE&lt;b&gt;", "@alice:example.org"]);
    assert_eq!(channel.answers(), [], "a page alone confirms nothing");

    g.done("/connections/verification/77", "same=yes").await;
    g.done("/connections/verification/77", "same=no").await;
    assert_eq!(channel.answers(), [(77, true), (77, false)]);

    // One that nobody has seen here, and what is no answer.
    let refused = g.refused("/connections/verification/78", "same=yes", StatusCode::CONFLICT).await;
    has(&refused, &["no longer under way", "role=\"alert\""]);
    for form in ["", "same=maybe"] {
        g.refused("/connections/verification/77", form, StatusCode::UNPROCESSABLE_ENTITY).await;
    }
    assert_eq!(g.a.get("/connections/verification/77").await.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(channel.answers().len(), 2);

    for (stage, text) in [
        (Stage::Agreeing, "on their way"),
        (Stage::Confirmed, "Confirm it in your client too"),
        (Stage::Ended("It was cancelled.".into()), "It was cancelled."),
    ] {
        channel.verifies(verification(Trust::Unverified, Some(stage)));
        let page = g.page("/connections").await;
        has(&page, &[text]);
        assert!(!page.contains("They match"));
    }
    channel.verifies(verification(Trust::Verified, Some(Stage::Verified)));
    has(
        &g.page("/connections").await,
        &["Verified. Kuang only answers devices that you have signed, and only in encrypted chats."],
    );
    channel.verifies(verification(Trust::Changed, None));
    has(&g.page("/connections").await, &["keys of this account or of Kuang"]);
}

/// So that the page changes by itself, and only then.
#[tokio::test]
async fn the_live_part_comes_only_when_something_has_changed() {
    let (g, channel) = connected().await;
    channel.is(State::Starting, None);
    let page = g.page("/connections").await;
    let address = |page: &str| {
        let start = page.split("hx-get=\"").nth(1).unwrap();
        start.split_once('"').unwrap().0.replace("&#38;", "&")
    };
    let first = address(&page);
    assert_eq!(g.a.get(&first).await.status(), StatusCode::NO_CONTENT);

    channel.is(State::Connected { since: now(), hint: None }, None);
    let part = g.page(&first).await;
    has(&part, &["Connected since", "id=\"kg-messengers\""]);
    assert!(!part.contains("<html") && !part.contains("kg-verification"), "what is the same is not said again");
    let second = address(&part);
    assert_ne!(first, second);
    assert_eq!(g.a.get(&second).await.status(), StatusCode::NO_CONTENT);

    channel.verifies(verification(Trust::Unverified, Some(comparing())));
    let part = g.page(&second).await;
    has(&part, &["id=\"kg-messengers\"", "kg-verification", "hx-swap-oob", "They match"]);
}

#[tokio::test]
async fn for_a_guest_there_is_no_such_page() {
    let (mut g, channel) = connected().await;
    channel.verifies(verification(Trust::Unverified, Some(comparing())));
    let parcel = failed(&g, "Moss").await;
    g.as_guest().await;
    for uri in ["/connections", "/connections/live"] {
        assert_eq!(g.a.get(uri).await.status(), StatusCode::NOT_FOUND, "{uri}");
    }
    for (uri, form) in [
        ("/connections/verification/77".to_owned(), "same=yes"),
        (format!("/connections/outbox/{parcel}/retry"), ""),
        (format!("/connections/outbox/{parcel}/discard"), ""),
        (format!("/connections/outbox/{parcel}/restore"), ""),
    ] {
        g.refused(&uri, form, StatusCode::NOT_FOUND).await;
    }
    assert_eq!((channel.answers().len(), state(&g, parcel).await.as_str()), (0, "failed"));
    let page = g.a.get("/").await;
    assert!(!body(page).await.contains("/connections"));
}

#[tokio::test]
async fn the_api_gives_and_does_the_same_for_the_owner_alone() {
    let (g, channel) = connected().await;
    channel.is(State::Failing("The keys are missing.".into()), Some("https://example.org/confirm"));
    channel.verifies(verification(Trust::Unverified, Some(comparing())));
    let parcel = failed(&g, "Moss").await;
    let guest = told(&g, "!bob:example.org", ChatKind::Guest, "@bob:example.org", "for bob alone").await;
    g.store.fail(guest, "Refused.").await.unwrap();
    let (alice, eve) = (token(&g.a, "alice").await, token(&g.a, "eve").await);

    let all = json(get(&g.a, "/api/v1/connections", &alice).await).await;
    let matrix = &all["messengers"][0];
    assert_eq!((&matrix["name"], &matrix["state"]), (&json!("matrix"), &json!("failing")));
    assert_eq!((&matrix["about"], &matrix["confirm_at"]).0, "The keys are missing.");
    assert_eq!(matrix["people"], json!([{ "address": "@alice:example.org", "trust": "unverified" }]));
    let check = &matrix["verifications"][0];
    assert_eq!((&check["id"], &check["stage"]), (&json!(77), &json!("comparing")));
    assert_eq!(check["emoji"][1], json!({ "symbol": "🔑", "name": "Key" }));
    assert_eq!(matrix["chats"][0]["encrypted"], true);
    assert_eq!((&all["messengers"][1]["state"], &all["all_failed"]), (&json!("off"), &json!(2)));
    assert_eq!((&all["failed"][1]["text"], &all["failed"][1]["reason"]).0, "Moss");
    assert_eq!(all["failed"][0]["text"], Value::Null);
    assert_eq!(matrix["chats"][1]["thread"], Value::Null);

    let outbox = |action: &str| format!("/api/v1/connections/outbox/{parcel}/{action}");
    let confirm = "/api/v1/connections/verification/77".to_owned();
    let calls = [
        (outbox("discard"), None, "discarded"),
        (outbox("restore"), None, "failed"),
        (outbox("retry"), None, "waiting"),
        (confirm.clone(), Some(json!({ "matches": false })), "waiting"),
    ];
    for (uri, body, _) in &calls {
        assert_eq!(call(&g.a, "POST", uri, &eve, body.as_ref()).await.status(), StatusCode::FORBIDDEN, "{uri}");
    }
    assert_eq!(get(&g.a, "/api/v1/connections", &eve).await.status(), StatusCode::FORBIDDEN);
    assert_eq!((channel.answers().len(), state(&g, parcel).await.as_str()), (0, "failed"));
    for (uri, body, after) in &calls {
        let res = call(&g.a, "POST", uri, &alice, body.as_ref()).await;
        assert_eq!((res.status(), state(&g, parcel).await.as_str()), (StatusCode::OK, *after), "{uri}");
    }
    assert_eq!(channel.answers(), [(77, false)]);
    let again = call(&g.a, "POST", &outbox("retry"), &alice, None).await;
    assert_eq!(again.status(), StatusCode::CONFLICT);
    let empty = call(&g.a, "POST", &confirm, &alice, Some(&json!({}))).await;
    assert_eq!(empty.status(), StatusCode::UNPROCESSABLE_ENTITY);
}

/// The page asks for it every few seconds.
#[tokio::test]
async fn how_the_messengers_are_needs_no_database() {
    let (g, _channel) = connected().await;
    let alice = oc_kit::identity::users::by_username(&g.a.st.pool, "alice").await.unwrap().unwrap();
    g.a.st.pool.close().await;
    let messengers = g.a.st.service.messengers(&alice).unwrap();
    assert!(matches!(messengers[0].setup, kuang::service::channels::Setup::Running(State::Connected { .. })));
}

#[tokio::test]
async fn a_long_text_that_was_not_sent_is_cut_and_the_confirm_link_can_keep_the_focus() {
    let (g, channel) = connected().await;
    let parcel = failed(&g, &format!("{} the end", "moss ".repeat(400))).await;
    channel.is(State::Failing("The keys are missing.".into()), Some("https://example.org/confirm"));
    let page = g.page("/connections").await;
    let entry = item(&page, &format!("failed-{parcel}"));
    assert!(!entry.contains("the end") && entry.contains('…') && entry.len() < 3_000, "{entry}");
    has(entry, &["href=\"/threads/", "Open the chat"]);
    has(&page, &["id=\"confirm-matrix\""]);
}
