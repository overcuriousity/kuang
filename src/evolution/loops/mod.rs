//! The loops that act by themselves. Each is a job of the librarian that takes up what is new in how runs went, asks its
//! rule in `rules.rs`, and saves what it does with what it has counted: a row in `acts`, and one in the log of changes,
//! where the owner can undo it. All of that is one transaction of the store (`src/store/acts.rs`).
//!
//! What was undone is not done again for the same runs, so each loop counts only those that are newer than its last act
//! about the same thing.

pub mod memories;
pub mod tasks;
