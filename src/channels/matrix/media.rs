//! Files, images and recordings, from and to the media repository of the homeserver.

use std::io::{self, Cursor, Read};
use std::time::Duration;

use axum::http;
use matrix_sdk::config::RequestConfig;
use matrix_sdk::reqwest::Response;
use matrix_sdk::ruma::api::client::authenticated_media::get_content;
use matrix_sdk::ruma::api::client::media::create_content;
use matrix_sdk::ruma::api::error::Error as Said;
use matrix_sdk::ruma::api::{EndpointError, Metadata};
use matrix_sdk::ruma::events::Mentions;
use matrix_sdk::ruma::events::room::message::{
    AudioInfo, AudioMessageEventContent, FileInfo, FileMessageEventContent, FormattedBody, ImageMessageEventContent,
    MessageType, RoomMessageEventContent, VideoInfo, VideoMessageEventContent,
};
use matrix_sdk::ruma::events::room::{EncryptedFile, ImageInfo, MediaSource};
use matrix_sdk::ruma::{OwnedMxcUri, UInt};
use matrix_sdk::{Client, Error, HttpError};
use matrix_sdk_crypto::{AttachmentDecryptor, AttachmentEncryptor};
use tokio::time::timeout;
use url::Url;

use super::session::REQUEST;
use super::{Inner, Trouble, UNREACHABLE, lock, transaction};
use crate::channels::format::to_html;
use crate::channels::{Media, MediaKind, SendError};
use crate::files::IMAGES;
use crate::store::Chat;
use crate::tools::sha256;

/// As long as the courier waits.
const UPLOAD: Duration = Duration::from_secs(10 * 60);
/// More than the chats that wait to be sent the same file again, as a rule.
const MOST_UPLOADED: usize = 32;
const ANYTHING: &str = "application/octet-stream";
/// What says why there is no file is shorter.
const MOST_OF_AN_ERROR: u64 = 64 * 1024;

fn never(reason: &str) -> SendError {
    SendError::Never(reason.to_owned())
}

/// What has come with a message. All of it is only what its sender says.
pub(super) fn media(content: &MessageType) -> Option<Media> {
    let mut length = None;
    let (name, source, mime, bytes) = match content {
        MessageType::Image(it) => {
            let info = it.info.as_deref();
            (it.filename(), &it.source, info.and_then(|i| i.mimetype.clone()), info.and_then(|i| i.size))
        }
        MessageType::File(it) => {
            let info = it.info.as_deref();
            (it.filename(), &it.source, info.and_then(|i| i.mimetype.clone()), info.and_then(|i| i.size))
        }
        MessageType::Video(it) => {
            let info = it.info.as_deref();
            (it.filename(), &it.source, info.and_then(|i| i.mimetype.clone()), info.and_then(|i| i.size))
        }
        MessageType::Audio(it) => {
            let info = it.info.as_deref();
            length = info.and_then(|i| i.duration).or_else(|| it.audio.as_ref().map(|audio| audio.duration));
            (it.filename(), &it.source, info.and_then(|i| i.mimetype.clone()), info.and_then(|i| i.size))
        }
        _ => return None,
    };
    let mime = mime.unwrap_or_else(|| ANYTHING.to_owned());
    let kind = match content {
        MessageType::Audio(it) if it.voice.is_some() => MediaKind::Voice,
        MessageType::Image(_) => MediaKind::Image,
        _ if mime.starts_with("image/") => MediaKind::Image,
        _ => MediaKind::File,
    };
    Some(Media {
        kind,
        name: name.to_owned(),
        mime,
        bytes: bytes.map(u64::from).unwrap_or_default(),
        seconds: length.filter(|_| kind == MediaKind::Voice).map(|length| length.as_secs()),
        source: serde_json::to_value(source).unwrap_or_default(),
    })
}

/// The whole body, or nothing if it has more than `most` bytes, whatever its headers say.
async fn read(mut response: Response, most: u64) -> Result<Option<Vec<u8>>, SendError> {
    if response.content_length().is_some_and(|length| length > most) {
        return Ok(None);
    }
    let unreachable = || SendError::Later { after: None, reason: UNREACHABLE.to_owned() };
    let mut bytes = Vec::new();
    // Each piece has its own time, because a large file may take long.
    while let Some(piece) =
        timeout(REQUEST, response.chunk()).await.map_err(|_| unreachable())?.map_err(|_| unreachable())?
    {
        if (bytes.len() + piece.len()) as u64 > most {
            return Ok(None);
        }
        bytes.extend_from_slice(&piece);
    }
    Ok(Some(bytes))
}

/// Fails also if the bytes are not those that the sender has encrypted.
fn decrypted(bytes: Vec<u8>, file: EncryptedFile) -> io::Result<Vec<u8>> {
    let mut plain = Vec::with_capacity(bytes.len());
    let mut bytes = Cursor::new(bytes);
    AttachmentDecryptor::new(&mut bytes, file.into()).map_err(io::Error::other)?.read_to_end(&mut plain)?;
    Ok(plain)
}

/// Where the homeserver has the file.
async fn address(client: &Client, uri: &OwnedMxcUri) -> Result<Url, SendError> {
    let nowhere = || never("The message does not say in a readable way where its file is.");
    let (server, id) = uri.parts().map_err(|_| nowhere())?;
    let known = client.supported_versions().await.map_err(|error| Trouble::of_http(&error))?;
    let folder: &[&str] = if get_content::v1::Request::PATH_BUILDER.is_supported(&known) {
        &["_matrix", "client", "v1", "media", "download"]
    } else {
        &["_matrix", "media", "v3", "download"]
    };
    let mut address = client.homeserver();
    let mut path = address.path_segments_mut().map_err(|()| nowhere())?;
    path.pop_if_empty().extend(folder).push(server.as_str()).push(id);
    drop(path);
    Ok(address)
}

/// Encrypts it if there is a need to, and gives where it is.
async fn upload(client: &Client, bytes: &[u8], mime: &str, is_encrypted: bool) -> Result<MediaSource, SendError> {
    let too_large = || never("The file is too large for the homeserver.");
    match client.load_or_fetch_max_upload_size().await {
        Ok(most) if bytes.len() as u64 > u64::from(most) => return Err(too_large()),
        Ok(_) | Err(Error::Media(_)) => {}
        // It need not say how much it takes, and refuses the file itself then.
        Err(error) => match Trouble::of(&error) {
            Trouble::Never(_) => {}
            trouble => return Err(trouble.into()),
        },
    }
    let bytes = bytes.to_vec();
    let (bytes, keys) = if is_encrypted {
        let work = tokio::task::spawn_blocking(move || {
            let (mut bytes, mut locked) = (Cursor::new(bytes), Vec::new());
            let mut encryptor = AttachmentEncryptor::new(&mut bytes);
            encryptor.read_to_end(&mut locked).map(|_| (locked, encryptor.finish()))
        });
        let (locked, keys) = work.await.map_err(io::Error::other).flatten().map_err(|error| {
            tracing::error!(%error, "a file for Matrix could not be encrypted");
            never("The file could not be encrypted.")
        })?;
        (locked, Some(keys))
    } else {
        (bytes, None)
    };
    let mut request = create_content::v3::Request::new(bytes);
    request.content_type = Some(if is_encrypted { ANYTHING } else { mime }.to_owned());
    let config = RequestConfig::new().disable_retry().timeout(UPLOAD);
    let sent = client.send(request).with_request_config(config).await;
    let uri = sent.map_err(|error| if is_too_large(&error) { too_large() } else { Trouble::of_http(&error).into() })?;
    Ok(match keys {
        None => MediaSource::Plain(uri.content_uri),
        Some(keys) => {
            MediaSource::Encrypted(Box::new(EncryptedFile::new(uri.content_uri, keys.encryption_info, keys.hashes)))
        }
    })
}

/// Also from a proxy, whose limit is its own and does not go away.
fn is_too_large(error: &HttpError) -> bool {
    error.as_client_api_error().is_some_and(|said| said.status_code == http::StatusCode::PAYLOAD_TOO_LARGE)
}

fn message(name: &str, mime: &str, size: usize, caption: &str, source: MediaSource) -> RoomMessageEventContent {
    let has_caption = !caption.trim().is_empty();
    let body = if has_caption { caption } else { name }.to_owned();
    let filename = Some(name.to_owned());
    let formatted = has_caption.then(|| FormattedBody::html(to_html(caption)));
    let (mimetype, size) = (Some(mime.to_owned()), UInt::try_from(size).ok());
    let kind = match mime.split('/').next() {
        // Not every client shows the others, and those show nothing then.
        Some("image") if IMAGES.contains(&mime) => {
            let mut info = ImageInfo::new();
            (info.mimetype, info.size) = (mimetype, size);
            let mut image = ImageMessageEventContent::new(body, source).info(Box::new(info));
            (image.filename, image.formatted) = (filename, formatted);
            MessageType::Image(image)
        }
        Some("audio") => {
            let mut info = AudioInfo::new();
            (info.mimetype, info.size) = (mimetype, size);
            let mut audio = AudioMessageEventContent::new(body, source).info(Box::new(info));
            (audio.filename, audio.formatted) = (filename, formatted);
            MessageType::Audio(audio)
        }
        Some("video") => {
            let mut info = VideoInfo::new();
            (info.mimetype, info.size) = (mimetype, size);
            let mut video = VideoMessageEventContent::new(body, source).info(Box::new(info));
            (video.filename, video.formatted) = (filename, formatted);
            MessageType::Video(video)
        }
        _ => {
            let mut info = FileInfo::new();
            (info.mimetype, info.size) = (mimetype, size);
            let mut file = FileMessageEventContent::new(body, source).info(Box::new(info));
            (file.filename, file.formatted) = (filename, formatted);
            MessageType::File(file)
        }
    };
    let mut content = RoomMessageEventContent::new(kind);
    content.mentions = Some(Mentions::new());
    content
}

impl Inner {
    /// Not by the SDK, which reads as much as the server gives.
    pub(super) async fn fetch(&self, media: &Media, most: u64) -> Result<Vec<u8>, SendError> {
        let source: MediaSource = serde_json::from_value(media.source.clone())
            .map_err(|_| never("The message does not say in a readable way where its file is."))?;
        let (uri, file) = match source {
            MediaSource::Plain(uri) => (uri, None),
            MediaSource::Encrypted(file) => (file.url.clone(), Some(*file)),
        };
        let client = self.client()?;
        let mut request = self
            .http()
            .map_err(|broken| SendError::Later { after: None, reason: broken.sentence })?
            .get(address(&client, &uri).await?);
        if let Some(token) = client.access_token() {
            request = request.bearer_auth(token);
        }
        let unreachable = || SendError::Later { after: None, reason: UNREACHABLE.to_owned() };
        let response = timeout(REQUEST, request.send()).await.map_err(|_| unreachable())?.map_err(|error| {
            tracing::debug!(error = %error.without_url(), "a file could not be fetched from Matrix");
            unreachable()
        })?;
        let status = response.status();
        if status.is_redirection() {
            return Err(never(
                "The homeserver has the file at another address, and Kuang asks only the homeserver itself.",
            ));
        }
        if !status.is_success() {
            let headers = response.headers().clone();
            let body = read(response, MOST_OF_AN_ERROR).await?.unwrap_or_default();
            let mut said = http::Response::new(body.as_slice());
            (*said.status_mut(), *said.headers_mut()) = (status, headers);
            return Err(Trouble::of_answer(&Said::from_http_response(said)).into());
        }
        // Before it is decrypted, which leaves it as long as it was.
        let bytes = read(response, most).await?.ok_or_else(|| never("It is too large."))?;
        let Some(file) = file else { return Ok(bytes) };
        let plain = tokio::task::spawn_blocking(move || decrypted(bytes, file)).await;
        plain.map_err(io::Error::other).flatten().map_err(|error| {
            tracing::debug!(%error, "a file from Matrix could not be decrypted");
            never("The file is damaged, or it is not the one that was sent.")
        })
    }

    /// A file that was uploaded before a stop is uploaded again, but the server knows the transaction and shows the
    /// message once.
    pub(super) async fn send_file(
        &self,
        chat: &Chat,
        key: &str,
        (name, mime): (&str, &str),
        bytes: &[u8],
        caption: &str,
    ) -> Result<Option<String>, SendError> {
        let (client, room) = (self.client()?, self.room(chat)?);
        let state = room.latest_encryption_state().await.map_err(|error| Trouble::of(&error))?;
        let transaction = transaction(key, &format!("{name}\n{caption}\n{}", sha256(bytes)));
        let is_same = |(of, source): &&(String, MediaSource)| {
            *of == transaction && matches!(source, MediaSource::Encrypted(_)) == state.is_encrypted()
        };
        let known = lock(&self.uploaded).iter().find(is_same).map(|(_, source)| source.clone());
        let source = match known {
            Some(source) => source,
            None => {
                let source = upload(&client, bytes, mime, state.is_encrypted()).await?;
                let mut uploaded = lock(&self.uploaded);
                uploaded.push_back((transaction.clone(), source.clone()));
                if uploaded.len() > MOST_UPLOADED {
                    uploaded.pop_front();
                }
                source
            }
        };
        self.post(&room, transaction, message(name, mime, bytes.len(), caption, source)).await
    }
}
