//! Reads the configuration through the kit, whose errors quote what was given. That can hold a password.

use std::path::Path;
use std::sync::LazyLock;

use oc_kit::OcError;
use oc_kit::config::{Deployment, OcConfig, load, load_for_check};
use regex::{Captures, Regex};
use url::Url;

use crate::config::{APP, Settings, has_login};
use crate::error::Error;

/// With `check`, a secret file that cannot be read is no error.
pub fn read(file: Option<&Path>, check: bool) -> Result<OcConfig, Error> {
    if let Some(text) = file.and_then(|file| std::fs::read_to_string(file).ok()) {
        syntax(&text)?;
    }
    let cfg: OcConfig = if check { load_for_check(APP, file) } else { load(APP, file) }.map_err(without_values)?;
    if let Some(oidc) = &cfg.auth.oidc {
        let issuer = Url::parse(&oidc.issuer)
            .map_err(|e| Error::Config(format!("auth.oidc.issuer is not a valid address ({e}).")))?;
        no_login("auth.oidc.issuer", &issuer)?;
    }
    if let Some(url) = &cfg.public_url {
        no_login("public_url", url)?;
    }
    Ok(cfg)
}

pub fn settings(cfg: &OcConfig) -> Result<Settings, Error> {
    let settings: Settings = cfg.app().map_err(without_values)?;
    settings.validate()?;
    Ok(settings)
}

pub fn deployment(cfg: &OcConfig) -> Result<Deployment, Error> {
    cfg.deployment().map_err(without_values)
}

fn no_login(name: &str, url: &Url) -> Result<(), Error> {
    if has_login(url) {
        return Err(Error::Config(format!("{name} must not have a user name or password in it; leave that part out.")));
    }
    Ok(())
}

/// The message of the parser alone; in full, its error shows the whole line.
fn syntax(text: &str) -> Result<(), Error> {
    let Err(error) = text.parse::<toml::Table>() else { return Ok(()) };
    let before = error.span().and_then(|span| text.get(..span.start)).unwrap_or_default();
    let line = before.matches('\n').count() + 1;
    let reason = error.message().split_whitespace().collect::<Vec<_>>().join(" ");
    Err(Error::Config(format!("The config file is not valid TOML at line {line}: {reason}.")))
}

fn without_values(error: OcError) -> Error {
    match error {
        OcError::Config(text) => Error::Config(hidden(&text)),
        other => other.into(),
    }
}

/// Without the values in an error of the kit. The names of keys stay, or nobody could find the mistake.
fn hidden(text: &str) -> String {
    #[expect(clippy::expect_used, reason = "the pattern is a constant that the tests of `check-config` use")]
    static VALUE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?s)(for key |unknown field: found )?("(?:[^"\\]|\\.)*"|`.*?`, expected)"#)
            .expect("the pattern is valid")
    });
    let shown = |found: &Captures<'_>| {
        if found.get(1).is_some() {
            found[0].to_owned()
        } else if found[2].starts_with('`') {
            "(not shown), expected".to_owned()
        } else {
            "(not shown)".to_owned()
        }
    };
    VALUE.replace_all(text, shown).into_owned()
}
