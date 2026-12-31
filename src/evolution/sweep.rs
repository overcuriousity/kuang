//! Finds the files in the workspace that Kuang has put there and nobody needs any more.
//!
//! Every step starts from the opened folder, so a command that puts a link in its place meanwhile changes nothing.

use std::fs::File;
use std::io::Read;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};

use oc_kit::OcError;
use rustix::fs::{AtFlags, FileType, Mode, OFlags, Stat};
use time::OffsetDateTime;

use crate::error::Error;
use crate::files::{Files, INBOX, MAX_FILE};
use crate::store::Store;
use crate::tools::sha256;

/// Where workers write what others may read.
const NOTES: &str = "scratch";

#[derive(Clone)]
pub(super) struct Workspace(PathBuf);

impl Workspace {
    pub(super) fn new(path: PathBuf) -> Self {
        Self(path)
    }

    /// The names in the inbox that begin with a date, as Kuang gives them.
    pub(super) async fn inbox(&self) -> Vec<String> {
        self.names(INBOX, is_dated).await
    }

    pub(super) async fn notes(&self) -> Vec<String> {
        self.names(NOTES, |name| worker_of(name).is_some()).await
    }

    async fn names(&self, folder: &'static str, is_ours: fn(&str) -> bool) -> Vec<String> {
        let workspace = self.clone();
        let names = tokio::task::spawn_blocking(move || {
            let entries = rustix::fs::Dir::read_from(workspace.open(folder)?)?;
            let names = entries.flatten().filter_map(|entry| Some(entry.file_name().to_str().ok()?.to_owned()));
            Ok::<_, rustix::io::Errno>(names.filter(|name| is_ours(name)).collect())
        });
        // Most often because nothing was ever put there.
        names.await.ok().and_then(Result::ok).unwrap_or_default()
    }

    fn open(&self, folder: &str) -> rustix::io::Result<OwnedFd> {
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
        let workspace = rustix::fs::open(&self.0, flags, Mode::empty())?;
        rustix::fs::openat(&workspace, folder, flags | OFlags::NOFOLLOW, Mode::empty())
    }

    /// Deletes this copy of a file from a conversation if no conversation has that file any more. By its bytes it is known
    /// that Kuang has put it there and that nobody has changed it since.
    pub(super) async fn sweep_inbox(
        &self,
        store: &Store,
        files: &Files,
        name: &str,
        before: OffsetDateTime,
    ) -> Result<bool, Error> {
        let path = format!("{INBOX}/{name}");
        if store.has_copy(&path).await? {
            return Ok(false);
        }
        let (workspace, of) = (self.clone(), name.to_owned());
        let hash = tokio::task::spawn_blocking(move || workspace.hash(&of, before)).await.map_err(OcError::internal)?;
        let Some(hash) = hash else { return Ok(false) };
        if !files.has(&hash) || store.has_content(&hash).await? {
            return Ok(false);
        }
        self.remove(store, INBOX, name, before).await
    }

    /// Of a file that was last changed before this.
    fn hash(&self, name: &str, before: OffsetDateTime) -> Option<String> {
        let folder = self.open(INBOX).ok()?;
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC;
        let file = rustix::fs::openat(&folder, name, flags, Mode::empty()).ok()?;
        let stat = rustix::fs::fstat(&file).ok()?;
        if !is_old(&stat, before) || u64::try_from(stat.st_size).ok()? > MAX_FILE {
            return None;
        }
        let mut bytes = Vec::new();
        File::from(file).take(MAX_FILE + 1).read_to_end(&mut bytes).ok()?;
        Some(sha256(&bytes))
    }

    /// Deletes the notes of a worker whose conversation is deleted, unless somebody has written in them since.
    pub(super) async fn sweep_notes(&self, store: &Store, name: &str, before: OffsetDateTime) -> Result<bool, Error> {
        match worker_of(name) {
            Some(worker) if store.is_emptied(worker).await? => self.remove(store, NOTES, name, before).await,
            _ => Ok(false),
        }
    }

    async fn remove(
        &self,
        store: &Store,
        folder: &'static str,
        name: &str,
        before: OffsetDateTime,
    ) -> Result<bool, Error> {
        let (workspace, of) = (self.clone(), name.to_owned());
        let removed = tokio::task::spawn_blocking(move || {
            let folder = workspace.open(folder)?;
            let stat = rustix::fs::statat(&folder, &of, AtFlags::SYMLINK_NOFOLLOW)?;
            let is_old = is_old(&stat, before);
            if is_old {
                rustix::fs::unlinkat(&folder, &of, AtFlags::empty())?;
            }
            Ok::<_, rustix::io::Errno>(is_old)
        });
        let is_gone = match removed.await.map_err(OcError::internal)? {
            Ok(is_gone) => is_gone,
            Err(error) => {
                // One that cannot be deleted must not keep the others.
                tracing::warn!(folder, name, %error, "an old file in the workspace could not be deleted");
                return Ok(false);
            }
        };
        let root = std::fs::canonicalize(&self.0).unwrap_or_else(|_| self.0.clone());
        if let Some(path) = root.join(folder).join(name).to_str() {
            store.unmark_clean(path).await?;
        }
        Ok(is_gone)
    }
}

fn is_old(stat: &Stat, before: OffsetDateTime) -> bool {
    FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile && stat.st_mtime <= before.unix_timestamp()
}

/// `2026-12-31-report.pdf`
fn is_dated(name: &str) -> bool {
    let date = name.as_bytes().get(..11);
    date.is_some_and(|date| {
        date.iter()
            .enumerate()
            .all(|(at, byte)| if matches!(at, 4 | 7 | 10) { *byte == b'-' } else { byte.is_ascii_digit() })
    })
}

/// `worker-3.md` is that of the run 3.
fn worker_of(name: &str) -> Option<i64> {
    let number = Path::new(name).file_name()?.to_str()?.strip_prefix("worker-")?.strip_suffix(".md")?;
    number.parse().ok().filter(|worker: &i64| worker.to_string() == number)
}
