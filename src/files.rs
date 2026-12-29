//! The files of conversations: how they are named, and where their bytes are kept. What is known of them besides is in
//! the table `files`.

use std::fs::{DirBuilder, File, OpenOptions};
use std::io::{Cursor, ErrorKind, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::metadata::Orientation;
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits, Rgb, RgbImage};
use oc_kit::OcError;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use time::OffsetDateTime;
use tokio_util::sync::CancellationToken;

use crate::engine::prompt::zoned;
use crate::error::Error;
use crate::sandbox::{Op, Sandbox};
use crate::store::{Message, NewFile, Picture, View};
use crate::tools::path::{HIDDEN, readable};
use crate::tools::sha256;

/// The most that one file may have, in bytes.
pub const MAX_FILE: u64 = 25_000_000;
/// Those that a browser shows. Every other file is only given as a download, because it could bring a script along.
pub const IMAGES: [&str; 4] = ["image/png", "image/jpeg", "image/gif", "image/webp"];
/// The folder of the data directory with all that is kept.
pub(crate) const FOLDER: &str = "files";
/// The folder of the workspace for what a user has sent.
const INBOX: &str = "inbox";
const NAME_CHARS: usize = 100;
/// A file system takes 255, and a date and a number are put to the name.
const NAME_BYTES: usize = 200;
/// A longer one is part of the name.
const ENDING_BYTES: usize = 16;
/// The longest side of an image that a model is given.
const MOST_PIXELS: u32 = 1568;
/// The longest side of one that is read at all, and the memory for its pixels.
const READABLE_PIXELS: u32 = 12_000;
const READABLE_BYTES: u64 = 256_000_000;
/// One that is larger as PNG than this is a photo more than a drawing.
const LARGEST_PNG: usize = 1_500_000;
const JPEG_QUALITY: u8 = 85;
const TIMEOUT: Duration = Duration::from_secs(30);

/// What is known of a file once it is kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Saved {
    pub name: String,
    pub mime: String,
    pub bytes: u64,
    pub sha256: String,
}

impl Saved {
    /// `workspace_path` is that of its copy, if there is one.
    pub fn at(self, workspace_path: Option<String>) -> NewFile {
        let Self { name, mime, bytes, sha256 } = self;
        NewFile { name, mime, bytes, sha256, workspace_path }
    }
}

/// Keeps the bytes of files under their hash, out of reach of the sandbox.
#[derive(Debug, Clone)]
pub struct Files {
    folder: PathBuf,
    /// Held while a file is written, so that two calls with the same content do not write into the same one.
    writing: Arc<Mutex<()>>,
    /// Held while an image is scaled, because each can take much memory.
    scaling: Arc<tokio::sync::Mutex<()>>,
}

/// Why a model is not given an image, in words that go on after its name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ImageError {
    #[error("the file is not a PNG, JPEG, GIF or WebP image")]
    NoImage,
    #[error("the image has too many pixels")]
    TooLarge,
    #[error("the image is damaged or was cut off")]
    Damaged,
    #[error("the file is no longer there")]
    Gone,
}

impl Files {
    pub fn new(data: &Path) -> Self {
        Self { folder: data.join(FOLDER), writing: Arc::default(), scaling: Arc::default() }
    }

    /// Once this returns, the bytes are on the disk.
    pub async fn save(&self, name: &str, bytes: Vec<u8>) -> Result<Saved, Error> {
        let name = safe_name(name);
        let length = bytes.len() as u64;
        if length > MAX_FILE {
            return Err(OcError::Unprocessable(format!("{}.", too_large(&name))).into());
        }
        let files = self.clone();
        let work = tokio::task::spawn_blocking(move || {
            let (mime, sha256) = (mime_of(&bytes, &name), sha256(&bytes));
            files.write(&sha256, &bytes)?;
            Ok(Saved { name, mime, bytes: length, sha256 })
        });
        work.await.map_err(OcError::internal)?.map_err(|error: std::io::Error| OcError::internal(error).into())
    }

    /// Always anew, because the file that is there may be damaged.
    fn write(&self, sha256: &str, bytes: &[u8]) -> std::io::Result<()> {
        let _writing = self.writing.lock().unwrap_or_else(PoisonError::into_inner);
        if !self.folder.exists() {
            DirBuilder::new().recursive(true).mode(0o700).create(&self.folder)?;
            // Or the folder itself could be gone after a power cut.
            if let Some(data) = self.folder.parent() {
                File::open(data)?.sync_all()?;
            }
        }
        let part = self.folder.join(format!(".{sha256}.part"));
        let mut file = OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&part)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        std::fs::rename(&part, self.folder.join(sha256))?;
        File::open(&self.folder)?.sync_all()
    }

    pub async fn read(&self, sha256: &str) -> Result<Vec<u8>, Error> {
        if sha256.len() != 64 || !sha256.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(OcError::NotFound.into());
        }
        tokio::fs::read(self.folder.join(sha256)).await.map_err(|error| match error.kind() {
            ErrorKind::NotFound => {
                tracing::warn!(sha256, "the content of a file is missing from the data directory");
                OcError::NotFound.into()
            }
            _ => OcError::internal(error).into(),
        })
    }
}

impl Files {
    /// Reads the images that a model is to be given. One that cannot be read is only named, with the reason.
    pub(crate) async fn show(&self, messages: &mut [Message]) {
        for image in messages.iter_mut().flat_map(|message| &mut message.images) {
            if matches!(image.view, View::Unread) {
                image.view = match self.picture(&image.sha256).await {
                    Ok(picture) => View::Picture(Arc::new(picture)),
                    Err(error) => View::Left(error.to_string().into()),
                };
            }
        }
    }

    async fn picture(&self, sha256: &str) -> Result<Picture, ImageError> {
        let _scaling = self.scaling.lock().await;
        let (files, sha256) = (self.clone(), sha256.to_owned());
        let work = tokio::task::spawn_blocking(move || files.scaled_once(&sha256));
        // It only fails if the decoder has panicked.
        work.await.unwrap_or(Err(ImageError::Damaged))
    }

    /// The scaled image stays beside the original, because each request of the conversation needs it again.
    fn scaled_once(&self, sha256: &str) -> Result<Picture, ImageError> {
        let original = self.folder.join(sha256);
        if !original.is_file() {
            return Err(ImageError::Gone);
        }
        let name = format!("{sha256}.scaled");
        let kept = std::fs::read(self.folder.join(&name)).unwrap_or_default();
        if let Some(mime) = image_type(&kept) {
            return Ok(Picture::new(mime, &kept));
        }
        let bytes = std::fs::read(original).map_err(|error| {
            tracing::warn!(sha256, %error, "an image cannot be read");
            ImageError::Gone
        })?;
        let (small, mime) = scaled(&bytes)?;
        if let Err(error) = self.write(&name, &small) {
            tracing::warn!(sha256, %error, "a scaled image could not be kept");
        }
        Ok(Picture::new(mime, &small))
    }
}

/// An image as a model is given it, and its type: upright, no larger than it can use, and made anew from the pixels
/// alone, because the metadata of a photo says where it was taken. It takes long, so not on a thread that others wait
/// for.
pub fn scaled(bytes: &[u8]) -> Result<(Vec<u8>, &'static str), ImageError> {
    let mime = image_type(bytes).ok_or(ImageError::NoImage)?;
    let is_jpeg = mime == "image/jpeg";
    // The decoder would fill what is missing with grey.
    if is_jpeg && !is_whole_jpeg(bytes) {
        return Err(ImageError::Damaged);
    }
    let refused = |error| match error {
        image::ImageError::Limits(_) => ImageError::TooLarge,
        _ => ImageError::Damaged,
    };
    let format = ImageFormat::from_mime_type(mime).ok_or(ImageError::NoImage)?;
    let mut limits = Limits::default();
    (limits.max_image_width, limits.max_image_height) = (Some(READABLE_PIXELS), Some(READABLE_PIXELS));
    limits.max_alloc = Some(READABLE_BYTES);
    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
    reader.limits(limits);
    let mut decoder = reader.into_decoder().map_err(refused)?;
    // The limits of the decoder leave out the pixels that it gives.
    if decoder.total_bytes() > READABLE_BYTES {
        return Err(ImageError::TooLarge);
    }
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let mut image = DynamicImage::from_decoder(decoder).map_err(refused)?;
    if image.width().max(image.height()) > 2 * MOST_PIXELS {
        // Much faster, and with far less memory. What it does worse is not seen after the second step.
        image = image.thumbnail(2 * MOST_PIXELS, 2 * MOST_PIXELS);
    }
    if image.width().max(image.height()) > MOST_PIXELS {
        image = image.resize(MOST_PIXELS, MOST_PIXELS, FilterType::CatmullRom);
    }
    image.apply_orientation(orientation);
    encoded(&image, is_jpeg).map_err(refused)
}

fn encoded(image: &DynamicImage, is_photo: bool) -> image::ImageResult<(Vec<u8>, &'static str)> {
    let has_alpha = image.color().has_alpha();
    if !is_photo {
        let plain: DynamicImage = if has_alpha { image.to_rgba8().into() } else { image.to_rgb8().into() };
        let mut png = Cursor::new(Vec::new());
        plain.write_to(&mut png, ImageFormat::Png)?;
        let png = png.into_inner();
        if png.len() <= LARGEST_PNG {
            return Ok((png, "image/png"));
        }
    }
    let pixels = if has_alpha { on_white(image) } else { image.to_rgb8() };
    let mut jpeg = Vec::new();
    JpegEncoder::new_with_quality(&mut jpeg, JPEG_QUALITY).encode_image(&pixels)?;
    Ok((jpeg, "image/jpeg"))
}

fn on_white(image: &DynamicImage) -> RgbImage {
    let image = image.to_rgba8();
    RgbImage::from_fn(image.width(), image.height(), |x, y| {
        let [red, green, blue, alpha] = image.get_pixel(x, y).0.map(u32::from);
        // Never more than 255.
        Rgb([red, green, blue].map(|color| ((color * alpha + 255 * (255 - alpha)) / 255) as u8))
    })
}

/// Whether the end is there. It is looked for behind the metadata, which can have a whole small image in it, and not
/// only in the last bytes, because some phones put a film behind the photo.
fn is_whole_jpeg(bytes: &[u8]) -> bool {
    const FILL: u8 = 0xff;
    const PIXELS: u8 = 0xda;
    let mut rest = bytes.get(2..).unwrap_or_default();
    while let [0xff, marker, high, low, ..] = rest {
        rest = match *marker {
            FILL => &rest[1..],
            PIXELS => break,
            _ => rest.get(2 + usize::from(u16::from_be_bytes([*high, *low]))..).unwrap_or_default(),
        };
    }
    rest.windows(2).any(|pair| pair == [0xff, 0xd9])
}

fn image_type(bytes: &[u8]) -> Option<&'static str> {
    by_content(bytes, "").filter(|mime| IMAGES.contains(mime))
}

/// Without the point at the end, so that more can follow.
pub(crate) fn too_large(name: &str) -> String {
    format!("{name} is larger than 25 MB, which is the most that a file may have")
}

/// Puts a copy where tools find it and gives its path in the workspace. It replaces no other file, and the same content
/// under the same name on the same day is there only once. It is written by the sandbox, because a command may have put
/// a link in the place of the folder.
pub async fn put_into_inbox(
    sandbox: &Sandbox,
    name: &str,
    bytes: &[u8],
    at: OffsetDateTime,
    timezone: &str,
    cancel: &CancellationToken,
) -> Result<String, Error> {
    let name = format!("{}-{}", zoned(at, timezone).0.strftime("%Y-%m-%d"), safe_name(name));
    let done = sandbox.run(Op::Add { folder: INBOX.into(), name }, bytes, TIMEOUT, cancel).await?;
    let text = |output: &[u8]| String::from_utf8_lossy(output).trim().to_owned();
    if done.code == Some(0) {
        return Ok(format!("{INBOX}/{}", text(&done.stdout)));
    }
    let sentence = match text(&done.stderr) {
        sentence if !sentence.is_empty() => sentence,
        _ => "The file could not be put into the workspace in time.".to_owned(),
    };
    Err(Error::Sandbox { sentence, started: true })
}

/// A name that is one file in one folder, whatever was given: without folders, with nothing in it that is not seen, and
/// not hidden.
pub fn safe_name(name: &str) -> String {
    let clean = |part: &str| {
        let part = HIDDEN.replace_all(&readable(part), "").into_owned();
        part.trim_start_matches(['.', ' ']).trim_end().to_owned()
    };
    let name = name.rsplit(['/', '\\']).map(clean).find(|part| !part.is_empty()).unwrap_or_else(|| "file".to_owned());
    if name.chars().count() <= NAME_CHARS && name.len() <= NAME_BYTES {
        return name;
    }
    let (stem, ending) = split(&name);
    let room = NAME_BYTES - ending.len();
    let kept = stem.char_indices().take(NAME_CHARS - ending.chars().count()).map(|(at, c)| at + c.len_utf8());
    let end = kept.take_while(|end| *end <= room).last().unwrap_or_default();
    format!("{}{ending}", stem[..end].trim_end())
}

/// The name before its ending, and the ending with its point if there is one.
fn split(name: &str) -> (&str, &str) {
    let at = name.rfind('.').filter(|at| *at > 0 && name.len() - at <= ENDING_BYTES);
    name.split_at(at.unwrap_or(name.len()))
}

/// The name for another file beside the ones before it, counted from 1.
pub(crate) fn numbered(name: &str, number: u32) -> String {
    let (stem, ending) = split(name);
    if number == 1 { name.to_owned() } else { format!("{stem}-{number}{ending}") }
}

/// What the bytes are. The name only says more about what cannot be told from them, and never makes an image of
/// something.
pub fn mime_of(bytes: &[u8], name: &str) -> String {
    let ending = split(name).1.to_lowercase();
    let mime = by_content(bytes, &ending).unwrap_or_else(|| match std::str::from_utf8(bytes) {
        Ok(text) if !text.contains('\0') => match ending.as_str() {
            ".csv" => "text/csv",
            ".html" | ".htm" => "text/html",
            ".ics" => "text/calendar",
            ".json" => "application/json",
            ".md" => "text/markdown",
            _ => "text/plain",
        },
        _ => "application/octet-stream",
    });
    mime.to_owned()
}

fn by_content(bytes: &[u8], ending: &str) -> Option<&'static str> {
    let of_container = bytes.get(8..12).unwrap_or_default();
    Some(match bytes {
        [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n', ..] => "image/png",
        [0xff, 0xd8, 0xff, ..] => "image/jpeg",
        [b'G', b'I', b'F', b'8', b'7' | b'9', b'a', ..] => "image/gif",
        [b'R', b'I', b'F', b'F', ..] if of_container == b"WEBP" => "image/webp",
        [b'R', b'I', b'F', b'F', ..] if of_container == b"WAVE" => "audio/wav",
        [_, _, _, _, b'f', b't', b'y', b'p', ..] => match of_container {
            b"M4A " | b"M4B " => "audio/mp4",
            b"heic" | b"heix" | b"mif1" => "image/heic",
            b"avif" => "image/avif",
            _ => "video/mp4",
        },
        [b'%', b'P', b'D', b'F', b'-', ..] => "application/pdf",
        [b'O', b'g', b'g', b'S', ..] => "audio/ogg",
        [b'I', b'D', b'3', ..] | [0xff, 0xfb | 0xf3 | 0xf2, ..] => "audio/mpeg",
        [0x1a, 0x45, 0xdf, 0xa3, ..] => "video/webm",
        [0x1f, 0x8b, ..] => "application/gzip",
        [b'P', b'K', 3 | 5, 4 | 6, ..] => match ending {
            ".docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
            ".xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
            ".pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
            ".odt" => "application/vnd.oasis.opendocument.text",
            ".ods" => "application/vnd.oasis.opendocument.spreadsheet",
            ".epub" => "application/epub+zip",
            _ => "application/zip",
        },
        _ => return of_markup(bytes),
    })
}

fn of_markup(bytes: &[u8]) -> Option<&'static str> {
    let start = String::from_utf8_lossy(&bytes[..bytes.len().min(1024)]).to_ascii_lowercase();
    let start = start.trim_start_matches('\u{feff}').trim_start();
    let begins = |marks: &[&str]| marks.iter().any(|mark| start.starts_with(mark));
    if begins(&["<!doctype html", "<html", "<head", "<body", "<script"]) {
        Some("text/html")
    } else if begins(&["<svg"]) || begins(&["<?xml", "<!--", "<!doctype svg"]) && start.contains("<svg") {
        Some("image/svg+xml")
    } else {
        None
    }
}

/// `3 bytes`, `12 kB`, `1.2 MB`
pub fn size(bytes: u64) -> String {
    match bytes {
        1 => "1 byte".to_owned(),
        0..1_000 => format!("{bytes} bytes"),
        1_000..999_500 => format!("{} kB", (bytes + 500) / 1_000),
        _ => {
            let tenths = (bytes + 50_000) / 100_000;
            let rest = if tenths.is_multiple_of(10) { String::new() } else { format!(".{}", tenths % 10) };
            format!("{}{rest} MB", tenths / 10)
        }
    }
}

/// The value of `Content-Disposition` for a file with this name.
pub(crate) fn disposition(name: &str, shown: bool) -> String {
    const PLAIN: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'.').remove(b'_').remove(b'~');
    let how = if shown { "inline" } else { "attachment" };
    format!("{how}; filename*=UTF-8''{}", utf8_percent_encode(name, PLAIN))
}
