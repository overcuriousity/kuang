//! Images that a user has sent: how they are made ready for a model, and what of them a request has.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::io::Cursor;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use image::codecs::gif::GifEncoder;
use image::codecs::jpeg::JpegEncoder;
use image::{DynamicImage, Frame, GenericImageView, ImageFormat, Rgb, RgbImage, Rgba, RgbaImage};
use kuang::channels::{Arrived, ChannelName, ChatKind};
use kuang::config::{BackendConfig, Settings};
use kuang::engine::Compacted;
use kuang::files::{Files, scaled};
use kuang::store::memories::{NewMemory, Source};
use kuang::store::{NewMessage, Role, Run, RunStatus};
use serde_json::Value;
use support::engine::{Fixture, engine_with};
use support::model_server::{ModelServer, Reply, Script};

const ANSWER: Script = |_| (Duration::ZERO, Reply::Text("I see.".into()));
const PLACE: &[u8] = b"52.5163N 13.3777E";
const DAMAGED: &str = "the image is damaged or was cut off";
const TOO_LARGE: &str = "the image has too many pixels";
const NO_IMAGE: &str = "the file is not a PNG, JPEG, GIF or WebP image";

/// Red on the left and blue on the right.
fn halves(width: u32, height: u32) -> DynamicImage {
    let color = |x, _| if x < width / 2 { Rgb([250, 0, 0]) } else { Rgb([0, 0, 250]) };
    RgbImage::from_fn(width, height, color).into()
}

/// Nothing in it is like what is beside it, so it stays large.
fn noise(width: u32, height: u32) -> DynamicImage {
    let mut state = 7_u32;
    let mut next = || {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (state >> 24) as u8
    };
    RgbImage::from_fn(width, height, |_, _| Rgb([next(), next(), next()])).into()
}

fn encoded(image: &DynamicImage, format: ImageFormat) -> Vec<u8> {
    let mut bytes = Cursor::new(Vec::new());
    image.write_to(&mut bytes, format).unwrap();
    bytes.into_inner()
}

fn jpeg(width: u32, height: u32) -> Vec<u8> {
    encoded(&halves(width, height), ImageFormat::Jpeg)
}

/// As a phone writes it: the pixels lie on their side, and the metadata says so and where it was taken.
fn from_a_phone(width: u32, height: u32, orientation: u8) -> Vec<u8> {
    let mut exif = b"Exif\0\0II*\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0".to_vec();
    exif.extend([orientation, 0, 0, 0, 0, 0, 0, 0]);
    exif.extend(PLACE);
    let photo = jpeg(width, height);
    let length = u16::try_from(exif.len() + 2).unwrap().to_be_bytes();
    [&photo[..2], &[0xff, 0xe1], &length, &exif, &photo[2..]].concat()
}

/// A PNG that says it has this size, and has nothing of it.
fn claiming(width: u32, height: u32) -> Vec<u8> {
    let mut bytes = encoded(&halves(1, 1), ImageFormat::Png);
    bytes[16..20].copy_from_slice(&width.to_be_bytes());
    bytes[20..24].copy_from_slice(&height.to_be_bytes());
    let mut crc = flate2::Crc::new();
    crc.update(&bytes[12..29]);
    bytes[29..33].copy_from_slice(&crc.sum().to_be_bytes());
    bytes
}

fn holds(bytes: &[u8], part: &[u8]) -> bool {
    bytes.windows(part.len()).any(|window| window == part)
}

fn opened(bytes: &[u8]) -> DynamicImage {
    image::load_from_memory(bytes).unwrap()
}

fn refusal(bytes: &[u8]) -> String {
    scaled(bytes).unwrap_err().to_string()
}

// Scaling

#[test]
fn a_large_image_is_scaled_and_a_small_one_keeps_its_size() {
    for (given, wanted) in [((4000, 2000), (1568, 784)), ((900, 3136), (450, 1568)), ((640, 480), (640, 480))] {
        for format in [ImageFormat::Jpeg, ImageFormat::Png, ImageFormat::WebP, ImageFormat::Gif] {
            let (bytes, mime) = scaled(&encoded(&halves(given.0, given.1), format)).unwrap();
            assert_eq!(opened(&bytes).dimensions(), wanted, "{format:?}");
            assert_eq!(image::guess_format(&bytes).unwrap().to_mime_type(), mime);
        }
    }
}

#[test]
fn a_very_narrow_image_keeps_a_pixel() {
    assert_eq!(opened(&scaled(&encoded(&halves(9000, 2), ImageFormat::Png)).unwrap().0).dimensions(), (1568, 1));
}

#[test]
fn an_image_that_is_not_small_as_png_becomes_a_jpeg() {
    let (bytes, mime) = scaled(&encoded(&noise(1500, 1500), ImageFormat::Png)).unwrap();
    assert_eq!(mime, "image/jpeg");
    assert!(bytes.len() < 4_000_000, "{}", bytes.len());
}

#[test]
fn what_is_transparent_stays_so_or_becomes_white() {
    let clear = |image: RgbaImage| scaled(&encoded(&image.into(), ImageFormat::Png)).unwrap();
    let (bytes, mime) = clear(RgbaImage::from_pixel(20, 20, Rgba([0, 0, 0, 0])));
    assert_eq!((mime, opened(&bytes).get_pixel(3, 3)[3]), ("image/png", 0));
    let mut large = noise(1500, 1500).to_rgba8();
    (0..100).for_each(|x| (0..100).for_each(|y| large.put_pixel(x, y, Rgba([0, 0, 0, 0]))));
    let (bytes, mime) = clear(large);
    assert_eq!(mime, "image/jpeg");
    assert!(opened(&bytes).get_pixel(30, 30)[0] > 240);
}

#[test]
fn a_photo_of_a_phone_stands_upright_and_does_not_say_where_it_was_taken() {
    for (width, height) in [(40, 20), (4000, 2000)] {
        let photo = from_a_phone(width, height, 6);
        assert!(holds(&photo, PLACE));
        let (bytes, _) = scaled(&photo).unwrap();
        let image = opened(&bytes);
        assert!(image.width() < image.height(), "{:?}", image.dimensions());
        // What was on the left is at the top once it is turned clockwise.
        let (top, bottom) = (image.get_pixel(5, 2), image.get_pixel(5, image.height() - 3));
        assert!(top[0] > 200 && bottom[2] > 200, "{top:?} {bottom:?}");
        assert!(!holds(&bytes, PLACE) && !holds(&bytes, b"Exif"));
    }
}

#[test]
fn only_the_first_picture_of_an_animation_is_taken() {
    let mut bytes = Vec::new();
    let mut gif = GifEncoder::new(&mut bytes);
    for color in [[250, 0, 0, 255], [0, 0, 250, 255]] {
        gif.encode_frame(Frame::new(RgbaImage::from_pixel(8, 8, Rgba(color)))).unwrap();
    }
    drop(gif);
    let image = opened(&scaled(&bytes).unwrap().0);
    assert!(image.get_pixel(4, 4)[0] > 200);
}

#[test]
fn what_cannot_be_shown_gives_a_sentence() {
    assert_eq!(refusal(&claiming(50_000, 50_000)), TOO_LARGE);
    assert_eq!(refusal(&claiming(12_001, 1)), TOO_LARGE);
    // Each side is short enough, but not all of it together.
    assert_eq!(refusal(&claiming(12_000, 12_000)), TOO_LARGE);
    let photo = encoded(&noise(300, 300), ImageFormat::Jpeg);
    for length in [3, 200, photo.len() / 2, photo.len() - 2] {
        assert_eq!(refusal(&photo[..length]), DAMAGED, "{length}");
    }
    let drawing = encoded(&noise(300, 300), ImageFormat::Png);
    assert_eq!(refusal(&drawing[..drawing.len() / 2]), DAMAGED);
    for text in [&b"Not an image."[..], b"", b"BM\0\0\0\0\0\0\0\0"] {
        assert_eq!(refusal(text), NO_IMAGE);
    }
}

#[test]
fn a_cut_off_photo_is_known_also_with_a_preview_in_its_metadata() {
    let preview = encoded(&halves(8, 8), ImageFormat::Jpeg);
    let photo = encoded(&noise(300, 300), ImageFormat::Jpeg);
    let length = u16::try_from(preview.len() + 2).unwrap().to_be_bytes();
    let whole = [&photo[..2], &[0xff, 0xe1], &length, &preview, &photo[2..]].concat();
    scaled(&whole).unwrap();
    // Some phones put a film behind the photo.
    scaled(&[&whole[..], b"ftypmp42"].concat()).unwrap();
    assert_eq!(refusal(&whole[..whole.len() - 500]), DAMAGED);
}

#[test]
fn a_grey_photo_is_taken() {
    let mut bytes = Vec::new();
    JpegEncoder::new_with_quality(&mut bytes, 90).encode_image(&halves(64, 64).to_luma8()).unwrap();
    assert_eq!(opened(&scaled(&bytes).unwrap().0).dimensions(), (64, 64));
}

/// A small JPEG that says it has this size, with another kind of frame. `scan` is how many components its first scan has.
fn frame(kind: u8, side: u16, scan: u8) -> Vec<u8> {
    let mut bytes = jpeg(16, 16);
    let at = |bytes: &[u8], marker| bytes.windows(2).position(|pair| pair == [0xff, marker]).unwrap();
    let sof = at(&bytes, 0xc0);
    bytes[sof + 1] = kind;
    bytes[sof + 5..sof + 7].copy_from_slice(&side.to_be_bytes());
    bytes[sof + 7..sof + 9].copy_from_slice(&side.to_be_bytes());
    let sos = at(&bytes, 0xda);
    let selectors: Vec<u8> = bytes[sos + 5..sos + 5 + usize::from(scan) * 2].to_vec();
    let head = [&[0xff, 0xda, 0, 6 + scan * 2, scan][..], &selectors, &[0, 63, 0]].concat();
    bytes.splice(sos..sos + 14, head);
    bytes
}

#[test]
fn a_small_file_cannot_make_the_decoder_take_much_memory() {
    // The pixels alone are within the limit; the coefficients that the decoder keeps of the whole image are not.
    assert_eq!(refusal(&frame(0xc2, 9000, 3)), TOO_LARGE);
    assert_eq!(refusal(&frame(0xc0, 9000, 1)), TOO_LARGE);
    for (kind, scan) in [(0xc2, 3), (0xc0, 1)] {
        let small = scaled(&frame(kind, 16, scan)).map_err(|error| error.to_string());
        assert_ne!(small, Err(TOO_LARGE.to_owned()));
    }
    // The height would only be known at the end.
    let mut open = jpeg(16, 16);
    let sof = open.windows(2).position(|pair| pair == [0xff, 0xc0]).unwrap();
    open[sof + 5..sof + 7].copy_from_slice(&[0, 0]);
    assert_eq!(refusal(&open), DAMAGED);
}

/// The segment at the marker, with the marker.
fn segment(bytes: &[u8], marker: u8) -> &[u8] {
    let at = bytes.windows(2).position(|pair| pair == [0xff, marker]).unwrap();
    &bytes[at..at + 2 + usize::from(u16::from_be_bytes([bytes[at + 2], bytes[at + 3]]))]
}

fn comment(body: &[u8]) -> Vec<u8> {
    [&[0xff, 0xfe], &u16::try_from(body.len() + 2).unwrap().to_be_bytes()[..], body].concat()
}

#[test]
fn a_filling_byte_does_not_hide_the_frame_that_counts() {
    let real = frame(0xc2, 9000, 3);
    let harmless = frame(0xc0, 9000, 3);
    let sof = segment(&real, 0xc2);
    // Whoever takes `ff 00` for a marker takes the `ff c2` after it for its length, and goes on here.
    let jump = 2 + 2 + 0xffc2;
    let mut start = [&[0xff, 0xd8, 0xff, 0x00][..], sof, &comment(&[0; 64_000])].concat();
    let before = jump - start.len() - 4;
    start.extend(comment(&[&vec![0; before][..], segment(&harmless, 0xc0), segment(&harmless, 0xda)].concat()));
    assert_eq!(start[jump..jump + 2], [0xff, 0xc0]);
    let after = real.windows(sof.len()).position(|part| part == sof).unwrap() + sof.len();
    assert_eq!(refusal(&[&start[..], &real[after..]].concat()), TOO_LARGE);
}

#[test]
fn a_jpeg_that_is_not_plain_counts_as_the_dearest() {
    // Without them this one is within the limit.
    let odd: [&[u8]; 10] = [
        &[0xff, 0x00],
        &[0xff, 0xff],
        &[0xff],
        &[1, 1],
        &[0],
        &[0xff, 0x02, 0, 2],
        &[0xff, 0xbf, 0, 2],
        &[0xff, 0xd0, 0, 2],
        &[0xff, 0xd8, 0, 2],
        &[0xff, 0xdc, 0, 4, 0, 16],
    ];
    for between in odd {
        for marker in [0xdb, 0xc0, 0xc4, 0xda] {
            let with = |side| {
                let whole = frame(0xc0, side, 3);
                let at = whole.windows(2).position(|pair| pair == [0xff, marker]).unwrap();
                [&whole[..at], between, &whole[at..]].concat()
            };
            assert_eq!(refusal(&with(9000)), TOO_LARGE, "{between:x?} {marker:x}");
            scaled(&with(16)).unwrap_or_else(|error| panic!("{between:x?} {marker:x}: {error}"));
        }
    }
    let whole = frame(0xc0, 9000, 3);
    let sof = segment(&whole, 0xc0);
    let at = whole.windows(2).position(|pair| pair == [0xff, 0xda]).unwrap();
    assert!(scaled(&[&whole[..at], sof, &whole[at..]].concat()).is_err());
}

// Requests

async fn seeing() -> Fixture {
    fixture(|s| s.backends[0].images = true).await
}

async fn fixture(change: impl FnOnce(&mut Settings)) -> Fixture {
    let f = engine_with(change).await;
    f.server.follow(ANSWER);
    f
}

fn files(f: &Fixture) -> Files {
    Files::new(f.place.workspace.parent().unwrap())
}

/// A message with these images, as a messenger brings it. Those of the owner are in the workspace too.
async fn send(f: &Fixture, kind: ChatKind, text: &str, images: &[(&str, Vec<u8>)]) -> Run {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let store = f.store.store.clone().owned_by("alice");
    let arrived = Arrived {
        event: NEXT.fetch_add(1, Ordering::Relaxed).to_string(),
        address: format!("!{kind:?}:example.org"),
        chat_name: "A chat".into(),
        sender: "@someone:example.org".into(),
        kind,
        text: text.into(),
        quoted: None,
        forwarded: false,
        media: Vec::new(),
        reaction: None,
        sent_at: support::now(),
    };
    store.receive(ChannelName::Matrix, &[arrived], None).await.unwrap();
    let chat = support::chats_with_received(&store, support::now()).await[0];
    let received = store.next_received(chat, support::now()).await.unwrap().unwrap();
    let mut kept = Vec::new();
    for (name, bytes) in images {
        let path = (kind == ChatKind::Owner).then(|| format!("inbox/2026-12-29-{name}"));
        kept.push(files(f).save(name, bytes.clone()).await.unwrap().at(path));
    }
    let message = NewMessage {
        role: Role::User,
        content: text.into(),
        tool_calls: Vec::new(),
        call_id: None,
        hidden: false,
        outside: false,
    };
    store.accept(received.id, message, kept, None).await.unwrap().unwrap()
}

/// As `send`, up to the end of the run.
async fn ask(f: &Fixture, kind: ChatKind, text: &str, images: &[(&str, Vec<u8>)]) -> Run {
    let run = send(f, kind, text, images).await;
    let run = f.drive(&run).await;
    assert_eq!(run.status, RunStatus::Done, "{run:?}");
    run
}

/// The texts and the images of the messages of the user in the last request.
fn last_sent(server: &ModelServer) -> (Vec<String>, Vec<String>) {
    let request = server.requests().pop().unwrap();
    let (mut texts, mut images) = (Vec::new(), Vec::new());
    for message in request["messages"].as_array().unwrap().iter().filter(|message| message["role"] == "user") {
        match &message["content"] {
            Value::String(text) => texts.push(text.clone()),
            parts => {
                for part in parts.as_array().unwrap() {
                    let text = |value: &Value| value.as_str().map(str::to_owned);
                    texts.extend(text(&part["text"]));
                    images.extend(text(&part["image_url"]["url"]));
                }
            }
        }
    }
    (texts, images)
}

#[tokio::test]
async fn a_model_that_sees_images_is_given_them() {
    let f = seeing().await;
    let run = ask(&f, ChatKind::Owner, "What is this?", &[("photo.jpg", from_a_phone(4000, 2000, 6))]).await;
    let (texts, images) = last_sent(&f.server);
    assert_eq!(texts, ["What is this?\n\n[image photo.jpg, saved as inbox/2026-12-29-photo.jpg]"]);
    assert_eq!(images.len(), 1);
    assert!(images[0].starts_with("data:image/jpeg;base64,/9j/"));
    // Whatever is written in an image was not written by the owner.
    assert!(run.outside && f.messages(&run).await[0].outside);
}

#[tokio::test]
async fn a_model_that_sees_none_is_told_so_and_where_they_are() {
    let f = fixture(|_| {}).await;
    ask(&f, ChatKind::Owner, "What is this?", &[("photo.jpg", jpeg(40, 20))]).await;
    let note = "[image photo.jpg, saved as inbox/2026-12-29-photo.jpg; this model cannot see images]";
    assert_eq!(last_sent(&f.server), (vec![format!("What is this?\n\n{note}")], vec![]));
    // An image alone is a message as well.
    let f = fixture(|_| {}).await;
    ask(&f, ChatKind::Owner, "", &[("photo.jpg", jpeg(40, 20))]).await;
    assert_eq!(last_sent(&f.server).0, [note]);
}

#[tokio::test]
async fn an_image_of_a_guest_is_seen_and_has_no_path() {
    let f = seeing().await;
    ask(&f, ChatKind::Guest, "Look.", &[("photo.jpg", jpeg(40, 20))]).await;
    let (texts, images) = last_sent(&f.server);
    assert_eq!((texts, images.len()), (vec!["Look.\n\n[image photo.jpg]".to_owned()], 1));
}

#[tokio::test]
async fn in_a_group_nobody_is_shown_the_images_of_another() {
    let f = seeing().await;
    ask(&f, ChatKind::Group, "Look.", &[("first.jpg", jpeg(40, 20))]).await;
    ask(&f, ChatKind::Group, "And this?", &[("second.jpg", jpeg(20, 40))]).await;
    let (texts, images) = last_sent(&f.server);
    assert_eq!((texts, images.len()), (vec!["And this?\n\n[image second.jpg]".to_owned()], 1));
}

#[tokio::test]
async fn only_the_last_four_images_are_sent() {
    let f = seeing().await;
    ask(&f, ChatKind::Guest, "Old.", &[("1.jpg", jpeg(10, 20)), ("2.jpg", jpeg(20, 20)), ("3.jpg", jpeg(30, 20))])
        .await;
    ask(&f, ChatKind::Guest, "New.", &[("4.jpg", jpeg(40, 20)), ("5.jpg", jpeg(50, 20)), ("6.jpg", jpeg(60, 20))])
        .await;
    let (texts, images) = last_sent(&f.server);
    let old = "Old.\n\n[image 1.jpg; no longer shown]\n[image 2.jpg; no longer shown]\n[image 3.jpg]";
    assert_eq!(texts, [old, "New.\n\n[image 4.jpg]\n[image 5.jpg]\n[image 6.jpg]"]);
    let mut widths = Vec::new();
    for image in images {
        let bytes = base64::Engine::decode(
            &base64::engine::general_purpose::STANDARD,
            image.strip_prefix("data:image/jpeg;base64,").unwrap(),
        );
        widths.push(opened(&bytes.unwrap()).width());
    }
    assert_eq!(widths, [30, 40, 50, 60]);
}

#[tokio::test]
async fn an_image_that_cannot_be_shown_is_named_and_the_run_goes_on() {
    let f = seeing().await;
    let photo = encoded(&noise(100, 100), ImageFormat::Jpeg);
    let images = [("cut.jpg", photo[..photo.len() / 2].to_vec()), ("vast.png", claiming(50_000, 50_000))];
    let lost = ("lost.jpg", jpeg(41, 20));
    let run = send(&f, ChatKind::Guest, "Look.", &[&images[..], std::slice::from_ref(&lost)].concat()).await;
    let lost = files(&f).save("lost.jpg", lost.1).await.unwrap().sha256;
    std::fs::remove_file(f.place.workspace.parent().unwrap().join("files").join(lost)).unwrap();
    assert_eq!(f.drive(&run).await.status, RunStatus::Done);
    let gone = "the file is no longer there";
    let named = format!("Look.\n\n[image cut.jpg; {DAMAGED}]\n[image vast.png; {TOO_LARGE}]\n[image lost.jpg; {gone}]");
    assert_eq!(last_sent(&f.server), (vec![named], vec![]));
}

#[tokio::test]
async fn the_scaled_image_is_kept_and_goes_with_the_original() {
    let f = seeing().await;
    let photo = from_a_phone(3000, 1500, 1);
    ask(&f, ChatKind::Guest, "Look.", &[("photo.jpg", photo.clone())]).await;
    let folder = f.place.workspace.parent().unwrap().join("files");
    let original = files(&f).save("photo.jpg", photo.clone()).await.unwrap().sha256;
    let small = folder.join(format!("{original}.scaled"));
    assert_eq!(std::fs::read(folder.join(&original)).unwrap(), photo);
    assert_eq!(opened(&std::fs::read(&small).unwrap()).dimensions(), (1568, 784));

    // It is what the next request has.
    std::fs::write(&small, encoded(&halves(8, 8), ImageFormat::Png)).unwrap();
    ask(&f, ChatKind::Guest, "Again.", &[]).await;
    assert!(last_sent(&f.server).1[0].starts_with("data:image/png;base64,"));
    // One that was damaged is made anew.
    std::fs::write(&small, b"").unwrap();
    ask(&f, ChatKind::Guest, "Again.", &[]).await;
    assert!(last_sent(&f.server).1[0].starts_with("data:image/jpeg;base64,"));

    std::fs::remove_file(folder.join(&original)).unwrap();
    ask(&f, ChatKind::Guest, "Again.", &[]).await;
    assert_eq!(last_sent(&f.server).1.len(), 0);
}

#[tokio::test]
async fn an_image_counts_as_many_tokens_as_the_plan_says() {
    let f = seeing().await;
    let used = async |f: &Fixture, run: &Run| {
        let conversation = f.store.store.thread_context(run.thread_id).await.unwrap();
        f.engine.context_used(run.thread_id, &conversation).await.unwrap()
    };
    let run = ask(&f, ChatKind::Guest, "Look.", &[]).await;
    let before = used(&f, &run).await;
    ask(&f, ChatKind::Guest, "Look.", &[("1.jpg", jpeg(40, 20))]).await;
    let one = used(&f, &run).await - before;
    assert!((1600..1650).contains(&one), "{one}");
    let more: Vec<_> = (2..=7).map(|width| ("n.jpg", jpeg(width * 8, 20))).collect();
    ask(&f, ChatKind::Guest, "Look.", &more).await;
    let four = used(&f, &run).await - before;
    assert!((6400..6600).contains(&four), "{four}");

    // Nor do they count where they are not sent.
    let f = fixture(|_| {}).await;
    let run = ask(&f, ChatKind::Guest, "Look.", &more).await;
    assert!(used(&f, &run).await < before + 300);
}

#[tokio::test]
async fn images_give_way_when_there_is_no_room_the_oldest_first() {
    let f = seeing().await;
    let run = ask(&f, ChatKind::Guest, "Hello.", &[]).await;
    let conversation = f.store.store.thread_context(run.thread_id).await.unwrap();
    let fixed = f.engine.context_used(run.thread_id, &conversation).await.unwrap();

    let mut f = seeing().await;
    // For one image and some text beside what every request has.
    f.restart(|s| (s.backends[0].context_size, s.backends[0].max_tokens) = (fixed + 2500, 300));
    let two = [("old.jpg", jpeg(40, 20)), ("new.jpg", jpeg(50, 20))];
    ask(&f, ChatKind::Guest, "Look.", &two).await;
    let (texts, images) = last_sent(&f.server);
    assert_eq!(texts, ["Look.\n\n[image old.jpg; left out to save space]\n[image new.jpg]"]);
    assert_eq!(images.len(), 1);
}

#[tokio::test]
async fn a_summary_is_made_from_the_names_of_the_images() {
    let mut f = seeing().await;
    f.restart(|s| s.context.keep_recent = 1);
    let run = ask(&f, ChatKind::Guest, "Look.", &[("photo.jpg", jpeg(40, 20))]).await;
    ask(&f, ChatKind::Guest, "Thanks.", &[]).await;
    f.server.reply(Reply::Text("- A photo".into()));
    let compacted = f.engine.compact(run.thread_id).await.unwrap();
    assert!(matches!(compacted, Compacted::Done { .. }), "{compacted:?}");
    let (texts, images) = last_sent(&f.server);
    assert!(texts[0].contains("USER: Look.\n\n[image photo.jpg]\n"), "{}", texts[0]);
    assert_eq!(images.len(), 0);
}

#[tokio::test]
async fn a_backend_that_sees_images_answers_where_there_are_some() {
    let other = ModelServer::start().await;
    other.follow(ANSWER);
    let url = other.url();
    let f = fixture(|s| {
        let second =
            BackendConfig { name: "second".into(), base_url: Some(url), images: true, ..s.backends[0].clone() };
        s.backends.push(second);
        s.roles.base.push("second".into());
    })
    .await;
    ask(&f, ChatKind::Guest, "Hello.", &[]).await;
    assert_eq!((f.server.requests().len(), other.requests().len()), (1, 0));
    ask(&f, ChatKind::Guest, "Look.", &[("photo.jpg", jpeg(40, 20))]).await;
    assert_eq!((f.server.requests().len(), other.requests().len()), (1, 1));
    assert_eq!(last_sent(&other).1.len(), 1);
}

#[tokio::test]
async fn an_image_that_cannot_be_read_takes_no_place_and_no_tokens() {
    let f = seeing().await;
    let photo = encoded(&noise(100, 100), ImageFormat::Jpeg);
    let mut images: Vec<_> = (1..=5).map(|width| ("n.jpg", jpeg(width * 8, 20))).collect();
    images.push(("cut.jpg", photo[..photo.len() / 2].to_vec()));
    ask(&f, ChatKind::Guest, "Look.", &images).await;
    let (texts, sent) = last_sent(&f.server);
    assert_eq!(sent.len(), 4);
    assert!(texts[0].starts_with("Look.\n\n[image n.jpg; no longer shown]\n[image n.jpg]\n"), "{}", texts[0]);
    assert!(texts[0].ends_with(&format!("[image cut.jpg; {DAMAGED}]")), "{}", texts[0]);

    let f = seeing().await;
    let used = async |thread| {
        let conversation = f.store.store.thread_context(thread).await.unwrap();
        f.engine.context_used(thread, &conversation).await.unwrap()
    };
    let before = {
        let run = ask(&f, ChatKind::Group, "Look.", &[]).await;
        used(run.thread_id).await
    };
    let broken = ask(&f, ChatKind::Guest, "Look.", &images[5..]).await;
    assert!(used(broken.thread_id).await < before + 200);
}

#[tokio::test]
async fn an_image_that_was_refused_is_not_read_again_until_it_is_saved_again() {
    let mut f = seeing().await;
    let photo = encoded(&noise(100, 100), ImageFormat::Jpeg);
    let cut = photo[..photo.len() / 2].to_vec();
    ask(&f, ChatKind::Guest, "Look.", &[("cut.jpg", cut.clone())]).await;
    // Nobody does that. It shows whether the file is read.
    let path = f.place.workspace.parent().unwrap().join("files").join(files(&f).save("x", cut).await.unwrap().sha256);
    std::fs::write(path, photo).unwrap();
    ask(&f, ChatKind::Guest, "Again.", &[]).await;
    assert_eq!(last_sent(&f.server).1.len(), 0);
    f.restart(|_| {});
    ask(&f, ChatKind::Guest, "Again.", &[]).await;
    assert_eq!(last_sent(&f.server).1.len(), 1);
}

#[tokio::test]
async fn the_size_of_the_context_is_that_of_the_backend_that_sees_the_images() {
    let f = fixture(|s| {
        let large = BackendConfig { name: "large".into(), images: true, context_size: 99_000, ..s.backends[0].clone() };
        s.backends.push(large);
        s.roles.base.push("large".into());
    })
    .await;
    let (service, user) = (f.service(), f.user().await);
    let size = async |thread| service.status(&user, Some(thread)).await.unwrap().context_size;
    let run = ask(&f, ChatKind::Owner, "Hello.", &[]).await;
    assert_eq!(size(run.thread_id).await, 32_768);
    let before = service.context_percent(&user, run.thread_id).await.unwrap();
    ask(&f, ChatKind::Owner, "Look.", &[("photo.jpg", jpeg(40, 20))]).await;
    assert_eq!(size(run.thread_id).await, 99_000);
    assert!(service.context_percent(&user, run.thread_id).await.unwrap() <= before);
}

#[tokio::test]
async fn the_memories_in_a_prompt_have_room_by_the_backend_that_sees_the_images() {
    let f = fixture(|s| {
        let small = BackendConfig { name: "small".into(), images: true, context_size: 9000, ..s.backends[0].clone() };
        s.backends.push(small);
        s.roles.base.push("small".into());
    })
    .await;
    for number in 0..10 {
        let memory = NewMemory {
            content: format!("{number} {}", "The owner likes long walks. ".repeat(12)),
            source: Source::Owner,
            stated: true,
            outside: false,
            quote: None,
            asked: None,
        };
        f.store.store.add_memory(memory, support::now()).await.unwrap();
    }
    let given = |f: &Fixture| {
        let request = f.server.requests().pop().unwrap();
        request["messages"][0]["content"].as_str().unwrap().matches("The owner likes long walks. The").count()
    };
    ask(&f, ChatKind::Owner, "Hello.", &[]).await;
    let of_large = given(&f);
    ask(&f, ChatKind::Owner, "Look.", &[("photo.jpg", jpeg(40, 20))]).await;
    assert!(given(&f) < of_large, "{} {of_large}", given(&f));
}
