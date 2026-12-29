//! Recordings as plain sound, which every server for speech understands. The decoders of `ffmpeg` read what anybody can
//! have made, so they run where there is nothing to take and nothing to change.

use std::time::Duration;

use tokio_util::sync::CancellationToken;

use super::{Finished, INPUT, NOT_FOUND, Op, Sandbox};
use crate::error::Error;

/// What models for speech work with: one channel of 16 bits.
const RATE: u32 = 16_000;
pub(crate) const BYTES_PER_SECOND: u64 = RATE as u64 * 2;
/// No playlists and the like, which only name other files.
const FORMATS: &str = "aac,amr,caf,flac,matroska,mov,mp3,ogg,wav,webm";
const TIMEOUT: Duration = Duration::from_secs(60);
/// It is far more than this many times faster than the recording.
const SPEED: u32 = 60;

#[derive(Debug, PartialEq, Eq)]
pub enum Sound {
    /// A WAV file.
    Wave(Vec<u8>),
    TooLong,
    /// Nothing that can be heard was found in it.
    Broken,
    /// The program was too slow, took too much memory or crashed, which says nothing of the recording.
    Failed,
    /// The program is not there.
    NoProgram,
}

impl Sandbox {
    /// `program` is `ffmpeg` or something that takes the same arguments.
    pub async fn sound(
        &self,
        program: &str,
        recording: &[u8],
        longest: Duration,
        cancel: &CancellationToken,
    ) -> Result<Sound, Error> {
        // A second more than is allowed tells that it goes on.
        let seconds = longest.as_secs() + 1;
        let (rate, length) = (RATE.to_string(), seconds.to_string());
        let args = [
            ["-nostdin", "-hide_banner"],
            ["-v", "error"],
            ["-threads", "1"],
            ["-format_whitelist", FORMATS],
            ["-protocol_whitelist", "file"],
            ["-i", INPUT],
            ["-map", "0:a:0"],
            ["-ac", "1"],
            ["-ar", &rate],
            ["-t", &length],
            ["-f", "s16le"],
            ["-y", "pipe:1"],
        ];
        let args = args.as_flattened().iter().map(|&arg| arg.to_owned()).collect();
        let op = Op::Filter { program: program.to_owned(), args, max_bytes: seconds * BYTES_PER_SECOND };
        let done = self.run(op, recording, limit(longest), cancel).await?;
        Ok(outcome(&done, longest))
    }
}

fn limit(longest: Duration) -> Duration {
    TIMEOUT + longest / SPEED
}

fn outcome(done: &Finished, longest: Duration) -> Sound {
    if done.code == Some(i32::from(NOT_FOUND)) {
        return Sound::NoProgram;
    }
    if done.code != Some(0) || done.stdout.is_empty() {
        let why = String::from_utf8_lossy(&done.stderr);
        tracing::info!(code = done.code, timed_out = done.timed_out, "a recording could not be converted");
        tracing::debug!(%why, "what the converter says");
        // A signal has no code. Without memory the program ends as with a recording that it cannot read.
        let has_failed = done.code.is_none() || why.contains("Cannot allocate memory");
        return if has_failed { Sound::Failed } else { Sound::Broken };
    }
    if done.stdout.len() as u64 > longest.as_secs() * BYTES_PER_SECOND {
        return Sound::TooLong;
    }
    Sound::Wave(wave(&done.stdout))
}

/// With a header of our own, because `ffmpeg` cannot know the length before it has written it to a pipe.
fn wave(samples: &[u8]) -> Vec<u8> {
    // Two hours, the most that `max_minutes` can be, fit many times.
    let length = u32::try_from(samples.len()).unwrap_or(u32::MAX - 36);
    let mut file = Vec::with_capacity(44 + samples.len());
    file.extend_from_slice(b"RIFF");
    file.extend_from_slice(&(36 + length).to_le_bytes());
    file.extend_from_slice(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
    file.extend_from_slice(&RATE.to_le_bytes());
    file.extend_from_slice(&(RATE * 2).to_le_bytes());
    file.extend_from_slice(b"\x02\0\x10\0data");
    file.extend_from_slice(&length.to_le_bytes());
    file.extend_from_slice(samples);
    file
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_conversion_has_a_minute_and_a_little_more_for_long_recordings() {
        assert_eq!(limit(Duration::from_secs(60)).as_secs(), 61);
        assert_eq!(limit(Duration::from_secs(120 * 60)).as_secs(), 180);
    }

    #[test]
    fn a_failure_of_the_program_is_not_one_of_the_recording() {
        let outcome = |code: Option<i32>, stdout: &[u8], stderr: &str| {
            let (stdout, stderr) = (stdout.to_vec(), stderr.as_bytes().to_vec());
            let done = Finished { code, stdout, stderr, cut: false, timed_out: code.is_none() };
            outcome(&done, Duration::from_secs(60))
        };
        assert_eq!(outcome(None, b"some", ""), Sound::Failed);
        assert_eq!(outcome(Some(1), b"", "a: Cannot allocate memory"), Sound::Failed);
        assert_eq!(outcome(Some(1), b"", "Invalid data found"), Sound::Broken);
        assert_eq!(outcome(Some(0), b"", ""), Sound::Broken);
        assert_eq!(outcome(Some(127), b"", ""), Sound::NoProgram);
        assert!(matches!(outcome(Some(0), b"some", ""), Sound::Wave(_)));
    }
}
