//! Has what was said in a recording written down, by a server with OpenAI's `/v1/audio/transcriptions`.

use std::time::Duration;

use reqwest::header::HeaderMap;
use reqwest::multipart::{Form, Part};
use serde_json::Value;

use super::LlmError;
use super::http::{Http, TIMEOUTS, bad, bearer, broken_off, endpoint};
use crate::config::Transcription;
use crate::error::Error;
use crate::files::mime_of;
use crate::sandbox::sound;

/// Half an hour of speech is about 30,000 characters.
const ANSWER_BYTES: usize = 1024 * 1024;
/// A server may have to load its model first.
const PATIENCE: Duration = Duration::from_secs(2 * 60);
/// What a second of compressed speech takes at least, about.
const SPEECH_BYTES: u64 = 1_000;
/// What whisper.cpp writes for silence.
const SILENCE: &str = "[BLANK_AUDIO]";

pub struct Transcriber {
    http: Http,
    settings: Transcription,
    converter: String,
    /// Besides the time that the recording lasts.
    patience: Duration,
}

impl Transcriber {
    pub fn new(settings: &Transcription) -> Result<Self, Error> {
        const NAME: &str = "app.transcription";
        let url = endpoint(NAME, Some(settings.base_url.clone()), &["v1", "audio", "transcriptions"])?;
        let http = Http::new(NAME, settings.api_key.as_ref(), url, HeaderMap::new(), bearer, TIMEOUTS)?;
        // Its words about a refusal could be those of the recording.
        let (http, settings) = (http.without_reasons(), settings.clone());
        Ok(Self { http, settings, converter: "ffmpeg".to_owned(), patience: PATIENCE })
    }

    /// Another program in the place of `ffmpeg`, or none if it does not exist.
    #[must_use]
    pub fn with_converter(self, program: &str) -> Self {
        Self { converter: program.to_owned(), ..self }
    }

    #[must_use]
    pub fn with_patience(self, patience: Duration) -> Self {
        Self { patience, ..self }
    }

    pub(crate) fn converter(&self) -> &str {
        &self.converter
    }

    pub(crate) fn most_minutes(&self) -> u32 {
        self.settings.max_minutes
    }

    pub(crate) fn longest(&self) -> Duration {
        Duration::from_secs(u64::from(self.settings.max_minutes) * 60)
    }

    /// What is said in the recording, which is empty if that is nothing. Servers know the format by the ending of the
    /// name.
    pub async fn text(&self, name: &str, bytes: Vec<u8>) -> Result<String, LlmError> {
        let limit = self.limit(&bytes);
        let mime = mime_of(&bytes, name);
        let file = Part::bytes(bytes).file_name(name.to_owned()).mime_str(&mime).map_err(|_| bad("no type"))?;
        let mut form = Form::new().text("model", self.settings.model.clone()).text("response_format", "json");
        if let Some(language) = &self.settings.language {
            form = form.text("language", language.clone());
        }
        let mut reading = self.http.post_form(form.part("file", file), limit).await?;
        let mut answer = Vec::new();
        while reading.read_into(&mut answer, false).await? {
            if answer.len() > ANSWER_BYTES {
                return Err(bad("it is too long"));
            }
        }
        let answer: Value = serde_json::from_slice(&answer).map_err(|_| bad("broken JSON"))?;
        let text = answer["text"].as_str().ok_or_else(|| bad("no text"))?.replace(SILENCE, "");
        // Some servers put a blank before each line.
        Ok(text.lines().map(str::trim).filter(|line| !line.is_empty()).collect::<Vec<_>>().join("\n"))
    }

    /// A server that takes longer than the recording lasts is of no use, and the chat waits for it.
    fn limit(&self, bytes: &[u8]) -> Duration {
        let a_second = if bytes.starts_with(b"RIFF") { sound::BYTES_PER_SECOND } else { SPEECH_BYTES };
        self.patience + Duration::from_secs(bytes.len() as u64 / a_second).min(self.longest())
    }
}

/// Whether the same recording is worth another request after `tries` that have failed. Each can have cost money, and one
/// that was answered with nonsense certainly has.
pub(crate) fn is_worth_another(error: &LlmError, tries: u32) -> bool {
    match error {
        LlmError::Unauthorized | LlmError::ContextTooLarge => false,
        LlmError::Status(status) => *status >= 500,
        LlmError::BadResponse(_) => is_broken_off(error),
        // The server may still be at work on the first one.
        LlmError::TimedOut => tries == 0,
        LlmError::RateLimited { .. } | LlmError::Unreachable => true,
    }
}

pub(crate) fn is_broken_off(error: &LlmError) -> bool {
    *error == broken_off()
}

/// The sentences of the client are about the model server, which is another one, and about conversations.
pub(crate) fn sentence(error: &LlmError) -> String {
    match error {
        LlmError::ContextTooLarge => "The recording is too large for the transcription server.".to_owned(),
        other => other.to_string().replace("The model server", "The transcription server"),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn only_what_can_go_better_is_sent_again() {
        let again = |error: LlmError| [0, 1].map(|tries| is_worth_another(&error, tries));
        for error in [broken_off(), LlmError::Unreachable, LlmError::Status(503)] {
            assert_eq!(again(error.clone()), [true, true], "{error:?}");
        }
        assert_eq!(again(LlmError::TimedOut), [true, false]);
        for error in [bad("broken JSON"), LlmError::Unauthorized, LlmError::ContextTooLarge, LlmError::Status(415)] {
            assert_eq!(again(error.clone()), [false, false], "{error:?}");
        }
    }

    #[test]
    fn a_server_is_given_the_length_of_the_recording_and_two_minutes() {
        let settings = "base_url = \"http://127.0.0.1:1/v1\"\nmodel = \"m\"\nmax_minutes = 5";
        let transcriber = Transcriber::new(&toml::from_str(settings).unwrap()).unwrap();
        let seconds = |start: &[u8], length: usize| {
            let mut bytes = start.to_vec();
            bytes.resize(length, 0);
            transcriber.limit(&bytes).as_secs()
        };
        assert_eq!(seconds(b"RIFF", 32_000 * 60), 120 + 60);
        assert_eq!(seconds(b"OggS", 60_000), 120 + 60);
        // No more than the longest that is taken.
        assert_eq!(seconds(b"RIFF", 32_000 * 301), 120 + 300);
        assert_eq!(seconds(b"OggS", 25_000_000), 120 + 300);
        assert_eq!(seconds(b"", 0), 120);
    }
}
