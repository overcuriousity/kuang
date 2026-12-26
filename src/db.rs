use std::path::Path;

use oc_kit::OcError;
use sqlx::SqlitePool;

use crate::error::Error;

pub async fn open(data_dir: &Path) -> Result<SqlitePool, Error> {
    let pool = oc_kit::db::connect(data_dir, "kuang.sqlite").await?;
    oc_kit::db::migrate_kit(&pool).await?;
    let mut app = sqlx::migrate!("./migrations");
    app.set_ignore_missing(true);
    app.run(&pool).await.map_err(OcError::internal)?;
    Ok(pool)
}
