use std::path::Path;

use sqlx::SqlitePool;

use crate::error::Error;

pub async fn open(data_dir: &Path) -> Result<SqlitePool, Error> {
    let pool = oc_kit::db::connect(data_dir, "kuang.sqlite").await?;
    oc_kit::db::migrate_kit(&pool).await?;
    Ok(pool)
}
