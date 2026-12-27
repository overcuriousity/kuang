use super::Store;
use crate::error::Error;

/// Files that hold exactly what the agent wrote before it had seen outside content, by their resolved path.
impl Store {
    pub async fn clean_hash(&self, path: &str) -> Result<Option<String>, Error> {
        Ok(sqlx::query_scalar!("SELECT sha256 FROM clean_files WHERE path = ?", path)
            .fetch_optional(&self.pool)
            .await?)
    }

    pub async fn mark_clean(&self, path: &str, sha256: &str) -> Result<(), Error> {
        sqlx::query!(
            "INSERT INTO clean_files (path, sha256) VALUES (?, ?)
             ON CONFLICT (path) DO UPDATE SET sha256 = excluded.sha256",
            path,
            sha256
        )
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn unmark_clean(&self, path: &str) -> Result<(), Error> {
        sqlx::query!("DELETE FROM clean_files WHERE path = ?", path).execute(&self.pool).await?;
        Ok(())
    }
}
