//! How files are named, kept, put into the workspace and given to those they belong to.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::fs::File;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use axum::body::{Body, to_bytes};
use axum::http::{Response, StatusCode, header};
use kuang::files::{self, Files, MAX_FILE, Saved, mime_of, put_into_inbox, safe_name};
use kuang::sandbox::Op;
use kuang::store::{Origin, Role, Store};
use serde_json::Value;
use support::sandbox::{Place, place};
use support::{App, body, sent_file, signed_in};
use time::macros::datetime;
use tokio_util::sync::CancellationToken;

const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";
const JPEG: &[u8] = b"\xff\xd8\xff\xe0\0\x10JFIF\0";
const GIF: &[u8] = b"GIF89a\x01\0\x01\0";
const WEBP: &[u8] = b"RIFF\x24\0\0\0WEBPVP8 ";
const SVG: &[u8] = b"<?xml version=\"1.0\"?>\n<svg xmlns=\"http://www.w3.org/2000/svg\"><script>1</script></svg>";
const HTML: &[u8] = b"<!doctype html><script>alert(1)</script>";

fn listed(folder: &Path) -> Vec<String> {
    let mut names: Vec<String> =
        std::fs::read_dir(folder).unwrap().map(|entry| entry.unwrap().file_name().into_string().unwrap()).collect();
    names.sort();
    names
}

// Names

#[test]
fn a_name_from_elsewhere_becomes_one_that_stays_in_its_folder() {
    for (given, safe) in [
        ("report.pdf", "report.pdf"),
        ("../../x", "x"),
        ("/etc/passwd", "passwd"),
        ("C:\\Users\\me\\plan.txt", "plan.txt"),
        ("folder/", "folder"),
        (".bashrc", "bashrc"),
        ("...", "file"),
        ("..", "file"),
        ("", "file"),
        (" \u{200b}\u{2800} ", "file"),
        ("/\\/", "file"),
        ("a\0b\nc\u{7}d", "a b c d"),
        ("photo\u{202e}gpj.exe", "photogpj.exe"),
        ("in\u{a0}voice\u{ad}.pdf", "in voice.pdf"),
        ("\u{feff}. .hidden", "hidden"),
        ("Straßenbäume 2026.odt", "Straßenbäume 2026.odt"),
        ("写真.jpg", "写真.jpg"),
        ("-rf", "-rf"),
    ] {
        assert_eq!(safe_name(given), safe, "{given:?}");
    }
}

#[test]
fn a_long_name_keeps_its_ending_and_fits_every_file_system() {
    let long = safe_name(&format!("{}.pdf", "a".repeat(300)));
    assert_eq!(long.chars().count(), 100);
    assert!(long.ends_with("a.pdf"));
    // A name may have 255 bytes, and the date and a number are put to it.
    let wide = safe_name(&format!("{}.jpg", "写".repeat(300)));
    assert!(wide.len() <= 200 && wide.ends_with("写.jpg"), "{wide}");
    let without_ending = safe_name(&format!("a.{}", "b".repeat(300)));
    assert_eq!(without_ending.chars().count(), 100);
    for odd in [" ".repeat(300), format!("{}.x", ".".repeat(300)), format!("{} .pdf", "a ".repeat(200))] {
        let safe = safe_name(&odd);
        assert_eq!(safe_name(&safe), safe, "{odd:?}");
        assert!(!safe.is_empty() && !safe.starts_with('.') && safe.trim() == safe, "{odd:?}");
    }
}

#[test]
fn the_kind_of_a_file_is_what_is_in_it() {
    for (bytes, name, mime) in [
        (PNG, "notes.txt", "image/png"),
        (JPEG, "a", "image/jpeg"),
        (GIF, "a.html", "image/gif"),
        (WEBP, "a.jpg", "image/webp"),
        (b"%PDF-1.7\n", "a.png", "application/pdf"),
        (SVG, "a.png", "image/svg+xml"),
        (HTML, "a.png", "text/html"),
        (b"\n <HTML><body>", "a.txt", "text/html"),
        (b"<h1>Hello</h1>", "page.html", "text/html"),
        (b"PK\x03\x04", "a.zip", "application/zip"),
        (b"PK\x03\x04", "a.docx", "application/vnd.openxmlformats-officedocument.wordprocessingml.document"),
        (b"OggS\0", "voice.bin", "audio/ogg"),
        (b"Two eggs.", "a.txt", "text/plain"),
        ("Zwei Äpfel".as_bytes(), "a", "text/plain"),
        (b"a,b\n1,2\n", "a.csv", "text/csv"),
        (b"{}", "a.json", "application/json"),
        // Its name alone makes nothing an image.
        (b"Two eggs.", "a.png", "text/plain"),
        (b"\x00\x01\x02", "a.jpeg", "application/octet-stream"),
        (b"\x00\x01\x02", "a.txt", "application/octet-stream"),
        (b"", "a.txt", "text/plain"),
    ] {
        assert_eq!(mime_of(bytes, name), mime, "{name}: {bytes:?}");
    }
}

#[test]
fn a_size_is_told_in_the_unit_that_fits() {
    for (bytes, text) in [
        (0, "0 bytes"),
        (1, "1 byte"),
        (999, "999 bytes"),
        (1_000, "1 kB"),
        (999_499, "999 kB"),
        (999_500, "1 MB"),
        (1_240_000, "1.2 MB"),
        (25_000_000, "25 MB"),
    ] {
        assert_eq!(files::size(bytes), text);
    }
}

// Where they are kept

#[tokio::test]
async fn a_file_is_kept_once_under_its_hash_and_only_for_its_owner() {
    let data = tempfile::tempdir().unwrap();
    let files = Files::new(data.path());
    let saved = files.save("../../moss.png", PNG.to_vec()).await.unwrap();
    let hash = saved.sha256.clone();
    let expected = Saved { name: "moss.png".into(), mime: "image/png".into(), bytes: 16, sha256: hash.clone() };
    assert_eq!(saved, expected);
    assert!(hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()));
    // The same content under another name.
    assert_eq!(files.save("b.txt", PNG.to_vec()).await.unwrap().sha256, hash);

    let folder = data.path().join("files");
    assert_eq!(listed(&folder), [hash.as_str()]);
    assert_eq!(listed(data.path()), ["files"]);
    let mode = |path: &Path| path.metadata().unwrap().permissions().mode() & 0o777;
    assert_eq!((mode(&folder), mode(&folder.join(&hash))), (0o700, 0o600));
    assert_eq!(files.read(&hash).await.unwrap(), PNG);
}

#[tokio::test]
async fn a_file_that_is_too_large_is_refused_and_leaves_nothing() {
    let data = tempfile::tempdir().unwrap();
    let files = Files::new(data.path());
    let most = usize::try_from(MAX_FILE).unwrap();
    let error = files.save("film.mp4", vec![0; most + 1]).await.unwrap_err();
    assert_eq!(error.to_string(), "film.mp4 is larger than 25 MB, which is the most that a file may have.");
    assert!(!data.path().join("files").exists());
    assert_eq!(files.save("film.mp4", vec![0; most]).await.unwrap().bytes, MAX_FILE);
}

#[tokio::test]
async fn only_what_is_there_can_be_read_and_nothing_outside_the_folder() {
    let data = tempfile::tempdir().unwrap();
    std::fs::write(data.path().join("kuang.sqlite"), "secret").unwrap();
    let files = Files::new(data.path());
    files.save("a", PNG.to_vec()).await.unwrap();
    for hash in ["../kuang.sqlite", "", ".", &"0".repeat(64), &format!("{}/../../kuang.sqlite", "0".repeat(64))] {
        assert!(files.read(hash).await.is_err(), "{hash}");
    }
}

#[tokio::test]
async fn a_damaged_file_is_replaced_when_it_is_saved_again() {
    let data = tempfile::tempdir().unwrap();
    let files = Files::new(data.path());
    let hash = files.save("a", PNG.to_vec()).await.unwrap().sha256;
    std::fs::write(data.path().join("files").join(&hash), "half").unwrap();
    files.save("a", PNG.to_vec()).await.unwrap();
    assert_eq!(files.read(&hash).await.unwrap(), PNG);
}

// The copy in the workspace

async fn put(place: &Place, name: &str, bytes: &[u8]) -> Result<String, kuang::Error> {
    // Already the next day in Berlin.
    let at = datetime!(2026-12-30 23:30 UTC);
    put_into_inbox(&place.sandbox, name, bytes, at, "Europe/Berlin", &CancellationToken::new()).await
}

#[tokio::test]
async fn a_copy_is_put_into_the_inbox_with_the_date_of_the_user() {
    let place = place();
    assert_eq!(put(&place, "../../moss.png", PNG).await.unwrap(), "inbox/2026-12-31-moss.png");
    assert_eq!(std::fs::read(place.workspace.join("inbox/2026-12-31-moss.png")).unwrap(), PNG);
    assert_eq!(listed(&place.workspace), ["inbox"]);
    assert_eq!(listed(&place.workspace.join("inbox")), ["2026-12-31-moss.png"]);
}

#[tokio::test]
async fn a_copy_replaces_no_other_file_and_the_same_one_is_there_once() {
    let place = place();
    assert_eq!(put(&place, "list.txt", b"one").await.unwrap(), "inbox/2026-12-31-list.txt");
    assert_eq!(put(&place, "list.txt", b"two").await.unwrap(), "inbox/2026-12-31-list-2.txt");
    assert_eq!(put(&place, "list.txt", b"one").await.unwrap(), "inbox/2026-12-31-list.txt");
    assert_eq!(put(&place, "list.txt", b"two").await.unwrap(), "inbox/2026-12-31-list-2.txt");
    assert_eq!(put(&place, "list", b"one").await.unwrap(), "inbox/2026-12-31-list");
    assert_eq!(put(&place, "list", b"two").await.unwrap(), "inbox/2026-12-31-list-2");
    let inbox = place.workspace.join("inbox");
    assert_eq!(std::fs::read(inbox.join("2026-12-31-list.txt")).unwrap(), b"one");
    // A link at the place of the file is no file either, and what it leads to stays as it is.
    let other = place.workspace.join("other");
    std::fs::write(&other, "mine").unwrap();
    symlink(&other, inbox.join("2026-12-31-a.txt")).unwrap();
    assert_eq!(put(&place, "a.txt", b"mine").await.unwrap(), "inbox/2026-12-31-a-2.txt");
    assert_eq!(std::fs::read(&other).unwrap(), b"mine");
}

#[tokio::test]
async fn an_inbox_that_leads_elsewhere_gets_nothing() {
    let outside = tempfile::tempdir().unwrap();
    for target in [outside.path().to_owned(), std::path::PathBuf::from("/var/tmp")] {
        let place = place();
        symlink(&target, place.workspace.join("inbox")).unwrap();
        let error = put(&place, "moss.png", PNG).await.unwrap_err().to_string();
        assert_eq!(error, "inbox in the workspace is not a folder; move it away so that files can be put there.");
    }
    assert_eq!(listed(outside.path()), [""; 0]);
    assert!(!Path::new("/var/tmp/2026-12-31-moss.png").exists());

    let place = place();
    std::fs::write(place.workspace.join("inbox"), "a file").unwrap();
    put(&place, "moss.png", PNG).await.unwrap_err();
    assert_eq!(std::fs::read(place.workspace.join("inbox")).unwrap(), b"a file");
}

#[tokio::test]
async fn a_large_file_gets_into_the_workspace_whole() {
    let place = place();
    let bytes: Vec<u8> = (0..MAX_FILE).map(|at| u8::try_from(at % 251).unwrap()).collect();
    let path = put(&place, "film.mp4", &bytes).await.unwrap();
    assert!(std::fs::read(place.workspace.join(path)).unwrap() == bytes);
}

/// A write that is killed cannot remove the file that it began.
#[tokio::test]
async fn what_a_killed_write_has_left_is_removed_later_and_disturbs_nothing() {
    let place = place();
    let inbox = place.workspace.join("inbox");
    std::fs::create_dir(&inbox).unwrap();
    let other = place.workspace.join("other");
    std::fs::write(&other, "mine").unwrap();
    let long_ago = SystemTime::now() - Duration::from_secs(2 * 60 * 60);
    let make = |path: PathBuf, at: SystemTime| {
        std::fs::write(&path, "half").unwrap();
        File::options().write(true).open(&path).unwrap().set_modified(at).unwrap();
    };
    for folder in [&inbox, &place.workspace] {
        make(folder.join(".kuang-4711.part"), long_ago);
        make(folder.join(".kuang-0123456789abcdef0123456789abcdef.part"), long_ago);
        // Another call can be writing this one.
        make(folder.join(".kuang-77.part"), SystemTime::now());
        make(folder.join(".kuang-notes.part"), long_ago);
        std::fs::create_dir(folder.join(".kuang-78.part")).unwrap();
        symlink(&other, folder.join(".kuang-79.part")).unwrap();
    }
    File::options().write(true).open(&other).unwrap().set_modified(long_ago).unwrap();

    put(&place, "moss.png", PNG).await.unwrap();
    let kept = [".kuang-77.part", ".kuang-78.part", ".kuang-79.part", ".kuang-notes.part"];
    assert_eq!(listed(&inbox), [&kept[..], &["2026-12-31-moss.png"]].concat());
    let done = place.op(Op::Write { path: "list.txt".into() }, b"Two eggs.").await.unwrap();
    assert_eq!(done.code, Some(0));
    assert_eq!(listed(&place.workspace), [&kept[..], &["inbox", "list.txt", "other"]].concat());
    assert_eq!(std::fs::read(&other).unwrap(), b"mine");
}

// Who gets them, and how

async fn given(app: &App, user: &str, name: &str, bytes: &[u8]) -> i64 {
    let (store, pool) = (Store::new(app.st.pool.clone()), &app.st.pool);
    let user = oc_kit::identity::users::by_username(pool, user).await.unwrap().unwrap().id;
    let thread = store.thread(user, Some("a"), Origin::Web).await.unwrap().id;
    let run = store.enqueue(thread, support::message(Role::User, "go")).await.unwrap();
    let saved = app.files().save(name, bytes.to_vec()).await.unwrap();
    sent_file(&store, run.id, "c1", "a file", saved.at(None)).await
}

async fn bytes(res: Response<Body>) -> Vec<u8> {
    to_bytes(res.into_body(), 30_000_000).await.unwrap().to_vec()
}

fn head<'a>(res: &'a Response<Body>, name: &str) -> &'a str {
    res.headers().get(name).map_or("", |value| value.to_str().unwrap())
}

#[tokio::test]
async fn a_file_is_there_for_the_owner_of_its_thread_only() {
    let mut app = signed_in().await;
    let id = given(&app, "alice", "moss.png", PNG).await;
    for address in [format!("/files/{id}"), format!("/api/v1/files/{id}")] {
        let res = app.get(&address).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(head(&res, "content-type"), "image/png");
        assert_eq!(head(&res, "content-length"), "16");
        assert_eq!(bytes(res).await, PNG);
    }
    for id in ["99", "0", "-1"] {
        assert_eq!(app.get(&format!("/files/{id}")).await.status(), StatusCode::NOT_FOUND);
    }
    oc_kit::identity::users::create(&app.st.pool, "bob", "Bob", false, Some("pw-bob-12345"), support::now())
        .await
        .unwrap();
    app.sign_in("bob").await;
    for address in [format!("/files/{id}"), format!("/api/v1/files/{id}")] {
        assert_eq!(app.get(&address).await.status(), StatusCode::NOT_FOUND, "{address}");
    }
    app.cookie.clear();
    let res = app.get(&format!("/files/{id}")).await;
    assert!(res.status() != StatusCode::OK && head(&res, "content-type") != "image/png");
    let res = app.get(&format!("/api/v1/files/{id}")).await;
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_page_or_a_drawing_is_only_ever_a_download() {
    let app = signed_in().await;
    for (name, content) in [
        ("page.html", HTML),
        ("drawing.svg", SVG),
        ("moss.png", SVG),
        ("moss.png", HTML),
        ("notes.txt", b"Two eggs." as &[u8]),
        ("report.pdf", b"%PDF-1.7\n"),
    ] {
        let id = given(&app, "alice", name, content).await;
        for address in [format!("/files/{id}"), format!("/api/v1/files/{id}")] {
            let res = app.get(&address).await;
            assert_eq!(res.status(), StatusCode::OK);
            // The kit gives every page its own policy, so a file must not be sent as one.
            assert_eq!(head(&res, "content-type"), "application/octet-stream", "{name}");
            assert_eq!(head(&res, "content-disposition"), format!("attachment; filename*=UTF-8''{name}"));
            assert_eq!(head(&res, "x-content-type-options"), "nosniff");
            assert_eq!(head(&res, "content-security-policy"), "default-src 'none'; sandbox");
            assert_eq!(bytes(res).await, content);
        }
    }
}

#[tokio::test]
async fn images_of_four_types_are_shown() {
    let app = signed_in().await;
    for (content, mime) in [(PNG, "image/png"), (JPEG, "image/jpeg"), (GIF, "image/gif"), (WEBP, "image/webp")] {
        let id = given(&app, "alice", "Moos \"im\" Wald;1.txt", content).await;
        let res = app.get(&format!("/files/{id}")).await;
        assert_eq!(head(&res, "content-type"), mime);
        let disposition = "inline; filename*=UTF-8''Moos%20%22im%22%20Wald%3B1.txt";
        assert_eq!(head(&res, "content-disposition"), disposition);
        assert_eq!(head(&res, "x-content-type-options"), "nosniff");
        assert_eq!(head(&res, "content-security-policy"), "default-src 'none'; sandbox");
    }
}

/// The page draws the answer anew with every event, and an image must not be fetched each time.
#[tokio::test]
async fn a_browser_that_has_a_file_need_not_fetch_it_again() {
    let app = signed_in().await;
    let id = given(&app, "alice", "moss.png", PNG).await;
    let res = app.get(&format!("/files/{id}")).await;
    let tag = head(&res, "etag").to_owned();
    assert!(tag.starts_with('"') && head(&res, "cache-control") == "private, no-cache", "{tag}");
    let ask = |tag: &str| {
        let ask = app.req("GET", &format!("/files/{id}")).header(header::IF_NONE_MATCH, tag);
        app.send(ask.body(Body::empty()).unwrap())
    };
    let known = ask(&tag).await;
    assert_eq!((known.status(), head(&known, "etag")), (StatusCode::NOT_MODIFIED, tag.as_str()));
    assert_eq!(bytes(known).await, b"");
    // A proxy that compresses makes it a weak one, and a browser may name several.
    for known in [format!("W/{tag}"), format!("\"other\", W/{tag}"), "*".to_owned()] {
        assert_eq!(ask(&known).await.status(), StatusCode::NOT_MODIFIED, "{known}");
    }
    for other in ["\"other\"", "W/\"other\"", tag.trim_matches('"'), ""] {
        assert_eq!(ask(other).await.status(), StatusCode::OK, "{other}");
    }
}

#[tokio::test]
async fn a_file_whose_content_is_gone_is_not_found() {
    let app = signed_in().await;
    let id = given(&app, "alice", "moss.png", PNG).await;
    std::fs::remove_dir_all(app.data.join("files")).unwrap();
    assert_eq!(app.get(&format!("/files/{id}")).await.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn the_page_shows_an_image_and_links_every_other_file() {
    let app = signed_in().await;
    let image = given(&app, "alice", "moss<b>.png", PNG).await;
    let other = given(&app, "alice", "page.html", HTML).await;
    let page = body(app.get("/threads/1").await).await;
    let tag = format!("<img src=\"/files/{image}\" alt=\"a file\" loading=\"lazy\">");
    assert!(page.contains(&tag), "{page}");
    assert!(page.contains(&format!("href=\"/files/{image}\"")));
    assert!(page.contains("moss&#60;b&#62;.png") || page.contains("moss&lt;b&gt;.png"), "{page}");
    assert!(page.contains(&format!("href=\"/files/{other}\"")) && page.contains("page.html"));
    assert!(!page.contains(&format!("src=\"/files/{other}\"")));
    assert!(page.contains("16 bytes") && page.contains("40 bytes"));
}

#[tokio::test]
async fn a_run_tells_of_its_files() {
    let app = signed_in().await;
    let id = given(&app, "alice", "moss.png", PNG).await;
    let run: Value = serde_json::from_str(&body(app.get("/api/v1/runs/1").await).await).unwrap();
    let step = run["steps"][1]["id"].clone();
    let expected = serde_json::json!([{
        "id": id, "message": null, "step": step, "name": "moss.png", "mime": "image/png", "bytes": 16,
        "caption": "a file",
    }]);
    assert_eq!(run["files"], expected);
}

#[tokio::test]
async fn a_file_that_came_with_a_message_stands_below_its_text() {
    let app = signed_in().await;
    let sent = given(&app, "alice", "moss.png", PNG).await;
    sqlx::query("UPDATE files SET step_id = NULL, message_id = 1 WHERE id = ?")
        .bind(sent)
        .execute(&app.st.pool)
        .await
        .unwrap();
    let page = body(app.get("/threads/1").await).await;
    let of_user = page.split("<h2 class=\"kg-who\">Kuang</h2>").next().unwrap();
    assert!(of_user.contains(&format!("<img src=\"/files/{sent}\" alt=\"moss.png\" loading=\"lazy\">")), "{page}");
    let run: Value = serde_json::from_str(&body(app.get("/api/v1/runs/1").await).await).unwrap();
    assert_eq!((&run["files"][0]["message"], &run["files"][0]["step"]), (&1.into(), &Value::Null));
}
