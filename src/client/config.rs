//! The one file of the client: the server's address and the token.

use std::fs::{DirBuilder, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use url::{Host, Url};

use super::Error;

/// Without `Debug`, so that the token cannot be printed by accident.
#[derive(Serialize, Deserialize)]
pub(super) struct Login {
    pub(super) server: Url,
    pub(super) token: String,
    #[serde(default)]
    pub(super) allow_plain_http: bool,
}

impl Login {
    pub(super) fn load() -> Result<Self, Error> {
        let file = file()?;
        let text = std::fs::read_to_string(&file).map_err(|error| match error.kind() {
            ErrorKind::NotFound => {
                Error::Failed("Not signed in yet; run `kuang login` with the server's address.".into())
            }
            _ => trouble("read", &file, &error),
        })?;
        // The parser's own message would quote the line, which can be the one with the token.
        Self::parse(&text)
            .ok_or_else(|| Error::Failed(format!("{} cannot be used; run `kuang login` again.", file.display())))
    }

    /// Nothing also when the address is one that `kuang login` would refuse, because the file can have been edited.
    fn parse(text: &str) -> Option<Self> {
        let login: Self = toml::from_str(text).ok()?;
        address(login.server.as_str(), login.allow_plain_http).ok()?;
        Some(login)
    }

    pub(super) fn save(&self) -> Result<(), Error> {
        let file = file()?;
        let text = toml::to_string(self).map_err(|e| Error::Failed(format!("The login cannot be saved: {e}.")))?;
        write_private(&file, text.as_bytes()).map_err(|error| trouble("write", &file, &error))
    }
}

/// False when there was nothing to remove.
pub(super) fn remove() -> Result<bool, Error> {
    let file = file()?;
    match std::fs::remove_file(&file) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(trouble("remove", &file, &error)),
    }
}

/// The origin of a server that a token may be sent to.
pub(super) fn address(text: &str, allow_plain_http: bool) -> Result<Url, Error> {
    let usage = |sentence: &str| Err(Error::Usage(sentence.to_owned()));
    let url = match Url::parse(text) {
        Ok(url) if matches!(url.scheme(), "http" | "https") => url,
        _ => return usage("Give the full address of the server, such as https://kuang.example.org."),
    };
    let bare = url.path() == "/" && url.query().is_none() && url.fragment().is_none();
    if !bare || !url.username().is_empty() || url.password().is_some() {
        return usage("Give only the start of the address, such as https://kuang.example.org.");
    }
    let loopback = match url.host() {
        Some(Host::Domain(name)) => name == "localhost",
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    };
    if url.scheme() == "http" && !loopback && !allow_plain_http {
        return usage(
            "This address has no https, so others in the network could read the token; use https, or add \
             --allow-plain-http if you trust the network.",
        );
    }
    Ok(url)
}

fn file() -> Result<PathBuf, Error> {
    // The XDG specification says to ignore relative paths.
    let set = |name: &str| std::env::var_os(name).map(PathBuf::from).filter(|path| path.is_absolute());
    let base = set("XDG_CONFIG_HOME").or_else(|| Some(set("HOME")?.join(".config")));
    let base = base.ok_or_else(|| Error::Failed("Set HOME, so that Kuang knows where to keep the login.".into()))?;
    Ok(base.join("kuang/client.toml"))
}

/// A new file takes the place of the old one, whose mode may be another.
fn write_private(file: &Path, content: &[u8]) -> std::io::Result<()> {
    if let Some(folder) = file.parent() {
        DirBuilder::new().recursive(true).mode(0o700).create(folder)?;
    }
    let new = file.with_extension(format!("{}.new", std::process::id()));
    let mut out = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&new)?;
    let written = out.write_all(content).and_then(|()| out.sync_all()).and_then(|()| std::fs::rename(&new, file));
    if written.is_err() {
        let _ = std::fs::remove_file(&new);
    }
    written
}

fn trouble(what: &str, file: &Path, error: &std::io::Error) -> Error {
    Error::Failed(format!("Cannot {what} {}: {error}.", file.display()))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_saved_login_remembers_whether_plain_http_was_allowed() {
        for (server, allow_plain_http, usable) in [
            ("http://192.168.1.2", true, true),
            ("http://192.168.1.2", false, false),
            ("https://a:b@k.example.org", true, false),
        ] {
            let login = Login { server: server.parse().unwrap(), token: "t".into(), allow_plain_http };
            assert_eq!(Login::parse(&toml::to_string(&login).unwrap()).is_some(), usable, "{server}");
        }
        assert!(Login::parse("server = \"http://192.168.1.2\"\ntoken = \"t\"").is_none());
    }

    #[test]
    fn a_token_goes_only_to_the_start_of_an_https_or_local_address() {
        for good in ["https://k.example.org", "https://k.example.org:8443/", "http://127.0.0.1:8080", "http://[::1]:1"]
        {
            assert!(address(good, false).is_ok(), "{good}");
        }
        for bad in ["k.example.org", "localhost:8080", "ftp://k", "https://a@k", "https://k/account", "https://k?a", ""]
        {
            assert!(matches!(address(bad, true), Err(Error::Usage(_))), "{bad}");
        }
        for plain in ["http://k.example.org", "http://192.168.1.2", "http://localhost.example.org"] {
            assert!(address(plain, false).is_err() && address(plain, true).is_ok(), "{plain}");
        }
    }
}
