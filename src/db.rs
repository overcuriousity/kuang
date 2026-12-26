use std::fs::Permissions;
use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use oc_kit::OcError;
use sqlx::SqlitePool;

use crate::error::Error;

/// Commands in the sandbox cannot open these files, but they can change who else may.
pub fn keep_private(data_dir: &Path) -> Result<(), Error> {
    let private = |path: &Path, mode| {
        std::fs::set_permissions(path, Permissions::from_mode(mode)).or_else(|e| match e.kind() {
            ErrorKind::NotFound => Ok(()),
            _ => Err(Error::Config(format!("Make sure {} belongs to the user who runs Kuang: {e}.", path.display()))),
        })
    };
    std::fs::create_dir_all(data_dir)
        .map_err(|e| Error::Config(format!("The data directory {} cannot be created: {e}.", data_dir.display())))?;
    private(data_dir, 0o700)?;
    for name in ["kuang.sqlite", "kuang.sqlite-wal", "kuang.sqlite-shm"] {
        private(&data_dir.join(name), 0o600)?;
    }
    Ok(())
}

pub async fn open(data_dir: &Path) -> Result<SqlitePool, Error> {
    let pool = oc_kit::db::connect(data_dir, "kuang.sqlite").await?;
    oc_kit::db::migrate_kit(&pool).await?;
    let mut app = sqlx::migrate!("./migrations");
    app.set_ignore_missing(true);
    app.run(&pool).await.map_err(OcError::internal)?;
    Ok(pool)
}
