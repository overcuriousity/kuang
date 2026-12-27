use std::path::Path;

use matrix_sdk::{Client, reqwest};
use oc_kit::OcError;

use crate::error::Error;

pub async fn probe(dir: &Path) -> Result<(), Error> {
    // The SDK's own HTTP client would pick up HTTP_PROXY from the environment.
    let http = reqwest::Client::builder().no_proxy().build().map_err(OcError::internal)?;
    Client::builder()
        .homeserver_url("https://matrix.invalid")
        .http_client(http)
        // A fixed passphrase is enough: the probe stores no secrets, it only proves encryption links.
        .sqlite_store(dir, Some("probe"))
        .build()
        .await
        .map_err(OcError::internal)?;
    Ok(())
}
