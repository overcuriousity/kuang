//! `kuang file`: saves a file of a conversation on this computer.

use std::fs::OpenOptions;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use super::Error;
use super::config::Login;
use super::http::{File, Server};
use super::terminal::{Screen, one_line};
use crate::files::{safe_name, size};

pub(super) async fn file(id: i64, output: Option<PathBuf>) -> Result<(), Error> {
    let (name, content) = Server::new(&Login::load()?)?.file(id).await?;
    // The server is not trusted with where the file goes.
    let name = safe_name(&name);
    let place = match output {
        Some(folder) if folder.is_dir() => folder.join(&name),
        Some(place) => place,
        None => PathBuf::from(&name),
    };
    write(&place, &content)?;
    Screen::new().print(&format!("Saved {} ({}).\n", shown(&place), size(content.len() as u64)))
}

/// A file or a link that is there already stays as it is.
fn write(place: &Path, content: &[u8]) -> Result<(), Error> {
    let shown = shown(place);
    let failed = |error: std::io::Error| match error.kind() {
        ErrorKind::AlreadyExists => Error::Failed(format!(
            "{shown} is already there, and nothing is written over it; name another place with --output."
        )),
        _ => Error::Failed(format!("{shown} cannot be written: {error}.")),
    };
    let mut file = OpenOptions::new().write(true).create_new(true).open(place).map_err(failed)?;
    file.write_all(content).map_err(|error| {
        // Half of it would keep the next try from its place.
        let _ = std::fs::remove_file(place);
        failed(error)
    })
}

fn shown(place: &Path) -> String {
    one_line(&place.to_string_lossy())
}

/// What a run has sent, with the way to save it.
pub(super) fn tell(screen: &mut Screen, files: &[File]) {
    for File { id, name, bytes, .. } in files.iter().filter(|file| file.step.is_some()) {
        let name = one_line(name);
        screen.notice(&format!("File {id}: {name} ({}). Save it with: kuang file {id}", size(*bytes)));
    }
}
