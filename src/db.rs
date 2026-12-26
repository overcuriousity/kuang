use std::fs::Permissions;
use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use oc_kit::OcError;
use sqlx::SqlitePool;

use crate::error::Error;

const FILE: &str = "kuang.sqlite";

/// Commands in the sandbox cannot open these files, but they can change who else may.
/// A folder that was there before Kuang may be shared, so its mode stays.
pub fn keep_private(data_dir: &Path) -> Result<(), Error> {
    let private = |path: &Path, mode| {
        std::fs::set_permissions(path, Permissions::from_mode(mode)).or_else(|e| match e.kind() {
            ErrorKind::NotFound => Ok(()),
            _ => Err(Error::Config(format!("Make sure {} belongs to the user who runs Kuang: {e}.", path.display()))),
        })
    };
    let ours = !data_dir.exists() || data_dir.join(FILE).exists();
    std::fs::create_dir_all(data_dir)
        .map_err(|e| Error::Config(format!("The data directory {} cannot be created: {e}.", data_dir.display())))?;
    if ours {
        private(data_dir, 0o700)?;
    }
    for suffix in ["", "-wal", "-shm"] {
        private(&data_dir.join(format!("{FILE}{suffix}")), 0o600)?;
    }
    Ok(())
}

pub async fn open(data_dir: &Path) -> Result<SqlitePool, Error> {
    let pool = oc_kit::db::connect(data_dir, FILE).await?;
    oc_kit::db::migrate_kit(&pool).await?;
    let mut app = sqlx::migrate!("./migrations");
    app.set_ignore_missing(true);
    app.run(&pool).await.map_err(OcError::internal)?;
    Ok(pool)
}
