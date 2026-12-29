//! Memories, skills and the index of both.

use super::{Service, ServiceParts, counted};
use crate::error::Error;
use crate::memory::{embed, librarian};
use crate::store::index::IndexStatus;

const NO_MEMORY: &str = "Memory and skills are off in the configuration.";

impl Service {
    /// Nothing when memory and skills are off.
    pub(super) async fn index_status(&self) -> Result<Option<IndexStatus>, Error> {
        let ServiceParts { store, settings, embedder, .. } = &*self.parts;
        let kinds = librarian::kinds(settings);
        if kinds.is_empty() {
            return Ok(None);
        }
        let model = embedder.as_ref().map(|embedder| embedder.model());
        store.index_status(settings.owner.trim(), &kinds, model).await.map(Some)
    }

    pub(super) async fn memory_command(&self) -> Result<String, Error> {
        let embedder = &self.parts.embedder;
        let Some(status) = self.index_status().await? else { return Ok(NO_MEMORY.to_owned()) };
        let count = |count: Option<u32>| count.map_or_else(|| "off".to_owned(), |count| count.to_string());
        let by_meaning = match embedder {
            None => "off, because app.memory.embeddings is not set".to_owned(),
            Some(embedder) => match embedder.query("test").await {
                Ok(_) => "works".to_owned(),
                Err(error) => format!("does not work. {}", embed::sentence(&error)),
            },
        };
        let mut lines = vec![
            format!("Memories: {}", count(status.memories)),
            format!("Skills: {}", count(status.skills)),
            format!("Waiting for your approval: {}", status.waiting),
            format!("Search by meaning: {by_meaning}"),
        ];
        if status.missing_vectors > 0 {
            lines.push(format!("Without a vector yet: {}", status.missing_vectors));
        }
        if status.messages > 0 {
            lines.push(format!("Messages still to be indexed: {}", status.messages));
        }
        Ok(lines.join("\n"))
    }

    pub(super) async fn rebuild_index(&self) -> Result<String, Error> {
        if librarian::kinds(&self.parts.settings).is_empty() {
            return Ok(NO_MEMORY.to_owned());
        }
        self.parts.store.reset_index().await?;
        let status = self.index_status().await;
        // Also when that has failed, because the index is empty by now.
        if let Some(librarian) = self.librarian.get() {
            librarian.start_over();
        }
        let to_do: Vec<String> = status?
            .into_iter()
            .flat_map(|status| [(status.messages, "message", "to read"), (status.missing_vectors, "vector", "to make")])
            .filter(|(count, ..)| *count > 0)
            .map(|(count, what, to_do)| format!("{} {to_do}", counted(count, what)))
            .collect();
        Ok(if to_do.is_empty() {
            "The index is rebuilt.".to_owned()
        } else {
            format!("The index is being rebuilt, with {}. Until then searches find less.", to_do.join(" and "))
        })
    }
}
