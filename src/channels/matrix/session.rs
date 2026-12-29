//! The sign-in, what is kept of it, and the keys of Kuang.

use std::convert::Infallible;
use std::fs::{DirBuilder, OpenOptions, Permissions};
use std::io::{self, ErrorKind, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use matrix_sdk::authentication::matrix::MatrixSession;
use matrix_sdk::config::RequestConfig;
use matrix_sdk::encryption::recovery::{RecoveryError, RecoveryState};
use matrix_sdk::encryption::secret_storage::{ImportError, SecretStorageError};
use matrix_sdk::encryption::{BackupDownloadStrategy, CrossSigningResetAuthType, EncryptionSettings};
use matrix_sdk::reqwest::{self, redirect};
use matrix_sdk::ruma::OwnedDeviceId;
use matrix_sdk::ruma::api::client::keys::get_keys;
use matrix_sdk::ruma::api::client::session::login::v3::{LoginInfo, Password, Request};
use matrix_sdk::ruma::api::client::uiaa::{MatrixUserIdentifier, UserIdentifier};
use matrix_sdk::store::{RoomLoadSettings, StateStoreDataKey};
use matrix_sdk::{Client, ClientBuilder, SqliteCryptoStore};
use tokio::time::{sleep, timeout};

use super::{Broken, Inner, LONG_REST, Refused, Trouble, lock, pause};

const SESSION: &str = "session.json";
const RECOVERY_KEY: &str = "recovery-key";
/// The databases of the SDK. They belong to the device of the session.
const STORE: &str = "store";
const CRYPTO: &str = "matrix-sdk-crypto.sqlite3";
/// How others see the device of Kuang in their list.
const DEVICE: &str = "Kuang";
const CONNECT: Duration = Duration::from_secs(10);
/// For everything but the sync, which waits as long again.
pub(super) const REQUEST: Duration = Duration::from_secs(30);
/// How long a new device waits for its keys before it reads what has come.
const KEYS_FIRST: Duration = Duration::from_secs(60);
/// How often it is asked whether the owner has confirmed.
const CONFIRMED: Duration = Duration::from_secs(10);

pub(super) struct Opened {
    pub client: Client,
    /// The SDK has not synced with this store yet, so it needs the state of all rooms.
    pub is_new: bool,
}

/// Why the keys are not complete yet.
enum Missing {
    /// The owner has to confirm it at this address.
    Confirmation(String),
    Else(String),
}

impl From<Trouble> for Missing {
    fn from(trouble: Trouble) -> Self {
        let reason = match trouble {
            Trouble::Later { reason, .. } | Trouble::Never(reason) => reason,
            Trouble::Refused(_) => "The homeserver no longer takes the session of Kuang.".to_owned(),
        };
        Self::Else(format!("Kuang works in Matrix, but its keys are not set up completely. {reason}"))
    }
}

impl From<matrix_sdk::Error> for Missing {
    fn from(error: matrix_sdk::Error) -> Self {
        Trouble::of(&error).into()
    }
}

impl From<RecoveryError> for Missing {
    fn from(error: RecoveryError) -> Self {
        let of_sdk = match &error {
            RecoveryError::Sdk(error)
            | RecoveryError::SecretStorage(
                SecretStorageError::Sdk(error) | SecretStorageError::ImportError { error: ImportError::Sdk(error), .. },
            ) => Some(error),
            _ => None,
        };
        tracing::debug!(%error, "the keys of Kuang could not be set up");
        let unknown = || Trouble::Never("With RUST_LOG=debug the log has why.".to_owned());
        of_sdk.map_or_else(unknown, Trouble::of).into()
    }
}

/// Whether the recovery key itself is of no use, and not only the attempt has failed.
fn is_useless(error: &RecoveryError) -> bool {
    let RecoveryError::SecretStorage(error) = error else { return false };
    match error {
        SecretStorageError::SecretStorageKey(_)
        | SecretStorageError::MissingKeyInfo { .. }
        | SecretStorageError::Decryption(_) => true,
        SecretStorageError::ImportError { error, .. } => !matches!(error, ImportError::Sdk(_)),
        _ => false,
    }
}

fn keep_private(folder: &Path) -> io::Result<()> {
    match DirBuilder::new().recursive(true).mode(0o700).create(folder) {
        Err(error) if error.kind() != ErrorKind::AlreadyExists => Err(error),
        _ => std::fs::set_permissions(folder, Permissions::from_mode(0o700)),
    }
}

/// Whole or not at all, also after a loss of power.
fn save_private(file: &Path, content: &[u8]) -> io::Result<()> {
    let new = file.with_extension("new");
    let mut out = OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&new)?;
    out.write_all(content)?;
    out.sync_all()?;
    std::fs::rename(&new, file)
}

fn read_if_there(file: &Path) -> io::Result<Option<String>> {
    match std::fs::read_to_string(file) {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        read => read.map(Some),
    }
}

impl Inner {
    fn file(&self, name: &str) -> PathBuf {
        self.folder.join(name)
    }

    fn password(&self) -> Option<String> {
        let password = self.config.password.as_ref()?.expose().trim().to_owned();
        (!password.is_empty()).then_some(password)
    }

    fn user(&self) -> UserIdentifier {
        UserIdentifier::Matrix(MatrixUserIdentifier::new(self.config.user_id.clone()))
    }

    fn unusable(&self, error: &dyn std::fmt::Display) -> Broken {
        tracing::debug!(%error, "the data of Kuang for Matrix cannot be used");
        let folder = self.folder.display();
        Broken {
            sentence: format!(
                "The data of Kuang for Matrix in {folder} cannot be used; check its permissions and the free space of \
                 the disk. If it is damaged, delete {folder}/{STORE}, set app.matrix.password and start Kuang again; the \
                 recovery key there brings the keys back."
            ),
            rest: Duration::ZERO,
            refused: None,
        }
    }

    fn builder(&self) -> Result<ClientBuilder, Broken> {
        // The one of the SDK takes a proxy from the environment and follows the server to other addresses.
        let http = reqwest::Client::builder().no_proxy().redirect(redirect::Policy::none()).connect_timeout(CONNECT);
        Ok(Client::builder()
            .homeserver_url(self.config.homeserver.as_str())
            .http_client(http.build().map_err(|error| self.unusable(&error))?)
            .request_config(RequestConfig::new().disable_retry().timeout(REQUEST))
            .respect_login_well_known(false)
            .disable_well_known_lookup(true)
            .with_event_cache(false)
            .with_enable_share_history_on_invite(false)
            .with_encryption_settings(EncryptionSettings {
                auto_enable_cross_signing: true,
                auto_enable_backups: true,
                backup_download_strategy: BackupDownloadStrategy::AfterDecryptionFailure,
            }))
    }

    /// With the saved session, or by a new sign-in if there is none or the server has refused it.
    pub(super) async fn open(&self, refused: Option<Refused>) -> Result<Opened, Broken> {
        keep_private(&self.folder).map_err(|error| self.unusable(&error))?;
        let saved = read_if_there(&self.file(SESSION)).map_err(|error| self.unusable(&error))?;
        let saved: Option<MatrixSession> = saved.and_then(|saved| serde_json::from_str(&saved).ok());
        if let Some(saved) = &saved
            && !saved.meta.user_id.as_str().eq_ignore_ascii_case(&self.config.user_id)
        {
            return Err(Broken {
                sentence: format!(
                    "{} has the keys of {}, and app.matrix.user_id is another account; move that folder away and start \
                     Kuang again.",
                    self.folder.display(),
                    saved.meta.user_id
                ),
                rest: LONG_REST,
                refused: None,
            });
        }
        // A session without its keys would go on with a device that others encrypt for in vain.
        let has_keys = self.file(STORE).join(CRYPTO).is_file();
        let session = match (saved.filter(|_| has_keys), refused) {
            (Some(saved), None) => saved,
            (saved, refused) => self.sign_in(saved, refused).await?,
        };
        self.restore(session).await
    }

    async fn sign_in(&self, saved: Option<MatrixSession>, refused: Option<Refused>) -> Result<MatrixSession, Broken> {
        let broken = |sentence: String, rest| Broken { sentence, rest, refused: None };
        let Some(password) = self.password() else {
            let sentence = if refused.is_some() {
                "The homeserver no longer takes the session of Kuang; set app.matrix.password and start Kuang again."
            } else {
                "Kuang has to sign in to Matrix; set app.matrix.password and start Kuang again. Later the saved session \
                 is enough."
            };
            return Err(broken(sentence.to_owned(), LONG_REST));
        };
        let device = saved.filter(|_| refused.is_some_and(|refused| refused.keeps_device)).map(|s| s.meta.device_id);
        // A client without a store asks, because signing in with one would already make keys for the device.
        let client = self.builder()?.build().await.map_err(|error| self.unusable(&error))?;
        let mut request = Request::new(LoginInfo::Password(Password::new(self.user(), password)));
        request.device_id.clone_from(&device);
        request.initial_device_display_name = Some(DEVICE.to_owned());
        let answer = client.send(request).await.map_err(|error| match Trouble::of_http(&error) {
            Trouble::Never(reason) => broken(
                format!(
                    "Kuang cannot sign in to Matrix. {reason} Check app.matrix.user_id and app.matrix.password, and \
                     start Kuang again."
                ),
                LONG_REST,
            ),
            Trouble::Later { after, reason } => broken(reason, after.unwrap_or_default()),
            Trouble::Refused(_) => broken("The homeserver does not let Kuang sign in.".to_owned(), LONG_REST),
        })?;
        let session = MatrixSession::from(&answer);
        self.keep(&session, device.as_ref()).map_err(|error| self.unusable(&error))?;
        tracing::info!("Kuang has signed in to Matrix");
        Ok(session)
    }

    /// The keys of another device go before its session is replaced, so that no session ever stands beside the keys of
    /// another one.
    fn keep(&self, session: &MatrixSession, kept: Option<&OwnedDeviceId>) -> io::Result<()> {
        if kept != Some(&session.meta.device_id) {
            match std::fs::remove_dir_all(self.file(STORE)) {
                Err(error) if error.kind() != ErrorKind::NotFound => return Err(error),
                _ => {}
            }
        }
        save_private(&self.file(SESSION), &serde_json::to_vec(session)?)
    }

    async fn restore(&self, session: MatrixSession) -> Result<Opened, Broken> {
        let store = self.file(STORE);
        keep_private(&store).map_err(|error| self.unusable(&error))?;
        // Made by itself first, because a session counts as one with keys as soon as this file is there.
        drop(SqliteCryptoStore::open(&store, None).await.map_err(|error| self.unusable(&error))?);
        let client = self.builder()?.sqlite_store(&store, None).build().await.map_err(|error| self.unusable(&error))?;
        // What the databases have beside them gets the permissions of the database.
        for entry in std::fs::read_dir(&store).map_err(|error| self.unusable(&error))? {
            let done = entry.and_then(|entry| std::fs::set_permissions(entry.path(), Permissions::from_mode(0o600)));
            match done {
                Err(error) if error.kind() != ErrorKind::NotFound => return Err(self.unusable(&error)),
                _ => {}
            }
        }
        // The SDK leaves out a response whose position it has noted before. After a kill, that can be one from which
        // nothing was saved here.
        let noted = client.state_store().get_kv_data(StateStoreDataKey::SyncToken).await;
        let is_new = noted.map_err(|error| self.unusable(&error))?.is_none();
        let forgotten = client.state_store().remove_kv_data(StateStoreDataKey::SyncToken).await;
        forgotten.map_err(|error| self.unusable(&error))?;
        let restored = client.matrix_auth().restore_session(session, RoomLoadSettings::default()).await;
        restored.map_err(|error| self.unusable(&error))?;
        if is_new && timeout(KEYS_FIRST, self.set_up_keys(&client)).await.is_err() {
            tracing::warn!("the keys of Kuang in Matrix take long to set up, so messages are read before");
        }
        Ok(Opened { client, is_new })
    }

    /// Goes on until cross-signing, the backup and the recovery key are there.
    pub(super) async fn keep_keys(&self, client: &Client) -> Infallible {
        let mut failures = 0;
        loop {
            let missing = self.set_up_keys(client).await;
            let (rest, sentence, confirm_at) = match missing {
                Ok(()) => (None, None, None),
                Err(Missing::Confirmation(address)) => {
                    let sentence = format!(
                        "Kuang needs new keys for cross-signing. Confirm it at {address}, signed in as Kuang; it goes on \
                         by itself then."
                    );
                    (Some(CONFIRMED), Some(sentence), Some(address))
                }
                Err(Missing::Else(sentence)) => {
                    failures += 1;
                    (Some(pause(failures + 1, LONG_REST)), Some(sentence), None)
                }
            };
            {
                let mut health = lock(&self.health);
                (health.keys, health.confirm_at) = (sentence, confirm_at);
            }
            match rest {
                Some(rest) => sleep(rest).await,
                None => std::future::pending().await,
            }
        }
    }

    /// Each step finds out what is there, so that it can be broken off anywhere.
    async fn set_up_keys(&self, client: &Client) -> Result<(), Missing> {
        let encryption = client.encryption();
        let recovery = encryption.recovery();
        encryption.wait_for_e2ee_initialization_tasks().await;
        // The SDK saves the keys that it makes before the server has them, and takes them for known from then on.
        let is_published = self.is_published(client).await?;
        let is_complete =
            async || is_published && encryption.cross_signing_status().await.is_some_and(|status| status.is_complete());
        let file = self.file(RECOVERY_KEY);
        let unreadable = |error: io::Error| {
            tracing::debug!(%error, "the recovery key cannot be read or saved");
            Missing::Else(format!("The recovery key in {} cannot be read or saved.", file.display()))
        };
        let mut key = read_if_there(&file).map_err(unreadable)?;
        if let Some(saved) = &key {
            if is_complete().await && encryption.backups().are_enabled().await {
                return Ok(());
            }
            match recovery.recover_and_fix_backup(saved.trim()).await {
                Ok(()) if is_complete().await => {
                    tracing::info!("the keys of Kuang in Matrix were restored with the recovery key");
                    return Ok(());
                }
                Ok(()) => key = None,
                Err(error) if is_useless(&error) => key = None,
                Err(error) => return Err(error.into()),
            }
        }
        if !is_complete().await {
            self.make_identity(client).await?;
            if is_published {
                tracing::warn!("Kuang has new keys for cross-signing, so whoever has verified it has to do it again");
            }
            key = None;
        }
        if key.is_none() {
            let made = if recovery.state() == RecoveryState::Disabled {
                match recovery.enable().await {
                    // It was begun before a kill, and nobody has its key.
                    Err(RecoveryError::BackupExistsOnServer) => {
                        encryption.backups().disable_and_delete().await?;
                        recovery.enable().await
                    }
                    made => made,
                }
            } else {
                recovery.reset_key().await
            }?;
            save_private(&file, made.as_bytes()).map_err(unreadable)?;
            tracing::info!("the recovery key of Kuang for Matrix is saved");
        }
        Ok(())
    }

    /// Whether the server knows any keys for cross-signing of this account.
    async fn is_published(&self, client: &Client) -> Result<bool, Missing> {
        let Some(kuang) = client.user_id() else { return Ok(false) };
        let mut request = get_keys::v3::Request::new();
        request.device_keys.insert(kuang.to_owned(), Vec::new());
        let answer = client.send(request).await.map_err(|error| Trouble::of_http(&error))?;
        Ok(answer.master_keys.contains_key(kuang))
    }

    /// When the account has keys for cross-signing that Kuang does not have, or none.
    async fn make_identity(&self, client: &Client) -> Result<(), Missing> {
        let recovery = client.encryption().recovery();
        let Some(wanted) = recovery.reset_identity().await? else { return Ok(()) };
        let by_password = match wanted.auth_type() {
            CrossSigningResetAuthType::OAuth(wanted) => {
                return Err(Missing::Confirmation(wanted.approval_url.to_string()));
            }
            CrossSigningResetAuthType::Uiaa(by_password) => by_password,
        };
        let Some(password) = self.password() else {
            return Err(Missing::Else(
                "Kuang works in Matrix, but needs its password for new keys for cross-signing; set app.matrix.password \
                 and start Kuang again."
                    .to_owned(),
            ));
        };
        wanted.reset(by_password.as_password_auth_data(self.user(), password)).await?;
        Ok(())
    }
}
