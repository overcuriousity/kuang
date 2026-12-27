use std::fs::{DirBuilder, File, OpenOptions, Permissions, TryLockError};
use std::io::ErrorKind;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;

use oc_kit::OcError;
use rustix::fs::{Access, access};
use sqlx::SqlitePool;

use crate::error::Error;

const FILE: &str = "kuang.sqlite";
const LOCK: &str = "kuang.lock";

/// Commands in the sandbox cannot open these files, but they can change who else may, or lock Kuang out.
/// A folder that was there before Kuang may be shared, so its mode stays.
pub fn keep_private(data_dir: &Path) -> Result<(), Error> {
    if !data_dir.exists() {
        return create_folder(data_dir);
    }
    let database = data_dir.join(FILE);
    let meta = data_dir.metadata().map_err(|e| not_ours(data_dir, &e))?;
    let mode = meta.permissions().mode() & 0o7777;
    let closed = mode & 0o700 != 0o700 && meta.uid() == rustix::process::geteuid().as_raw();
    if closed {
        // Only an open folder shows whether the database is in it.
        set_mode(data_dir, mode | 0o700)?;
    }
    if database.exists() {
        set_mode(data_dir, 0o700)?;
    } else if closed {
        set_mode(data_dir, mode)?;
        return Err(closed_to_its_owner(data_dir));
    }
    for suffix in ["", "-wal", "-shm"] {
        set_mode(&data_dir.join(format!("{FILE}{suffix}")), 0o600)?;
    }
    Ok(())
}

/// Keeps other servers off the data for as long as the file is held, also when this process is killed.
pub fn lock(data_dir: &Path) -> Result<File, Error> {
    let path = data_dir.join(LOCK);
    let unusable = |e: std::io::Error| Error::Config(format!("The file {} cannot be locked: {e}.", path.display()));
    let file = OpenOptions::new().write(true).create(true).truncate(false).mode(0o600).open(&path).map_err(unusable)?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => Err(Error::Config(format!(
            "Another Kuang server uses the data directory {}; stop it first.",
            data_dir.display()
        ))),
        Err(TryLockError::Error(e)) => Err(unusable(e)),
    }
}

fn set_mode(path: &Path, mode: u32) -> Result<(), Error> {
    match std::fs::set_permissions(path, Permissions::from_mode(mode)) {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(not_ours(path, &e)),
        _ => Ok(()),
    }
}

fn not_ours(path: &Path, error: &std::io::Error) -> Error {
    Error::Config(format!("Make sure {} belongs to the user who runs Kuang: {error}.", path.display()))
}

fn closed_to_its_owner(data_dir: &Path) -> Error {
    Error::Config(format!(
        "Kuang may not use the data directory {}; give its owner all permissions with chmod u+rwx.",
        data_dir.display()
    ))
}

/// A folder that this user may not enter would look like one without a database.
fn enterable(data_dir: &Path) -> Result<(), Error> {
    let owner = match data_dir.metadata() {
        Ok(meta) => Some(meta.uid()),
        Err(e) if e.kind() == ErrorKind::PermissionDenied => None,
        Err(_) => return Ok(()),
    };
    if owner.is_some() && access(data_dir, Access::READ_OK | Access::WRITE_OK | Access::EXEC_OK).is_ok() {
        Ok(())
    } else if owner == Some(rustix::process::geteuid().as_raw()) {
        Err(closed_to_its_owner(data_dir))
    } else {
        Err(Error::Config(format!(
            "This user may not open the data directory {}; run the command as the user who runs the Kuang server.",
            data_dir.display()
        )))
    }
}

/// Whether Kuang has been here before.
pub fn exists(data_dir: &Path) -> Result<bool, Error> {
    enterable(data_dir)?;
    Ok(data_dir.join(FILE).exists())
}

fn create_folder(data_dir: &Path) -> Result<(), Error> {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(data_dir)
        .map_err(|e| Error::Config(format!("The data directory {} cannot be created: {e}.", data_dir.display())))
}

/// SQLite would create the file with the usual mode, and gives its other files the mode of this one.
fn create_database(data_dir: &Path) -> Result<(), Error> {
    enterable(data_dir)?;
    create_folder(data_dir)?;
    let file = data_dir.join(FILE);
    match OpenOptions::new().write(true).create_new(true).mode(0o600).open(&file) {
        Err(e) if e.kind() != ErrorKind::AlreadyExists => {
            Err(Error::Config(format!("The database {} cannot be created: {e}.", file.display())))
        }
        _ => Ok(()),
    }
}

pub async fn open(data_dir: &Path) -> Result<SqlitePool, Error> {
    create_database(data_dir)?;
    let pool = oc_kit::db::connect(data_dir, FILE).await?;
    oc_kit::db::migrate_kit(&pool).await?;
    let mut app = sqlx::migrate!("./migrations");
    app.set_ignore_missing(true);
    app.run(&pool).await.map_err(OcError::internal)?;
    Ok(pool)
}
