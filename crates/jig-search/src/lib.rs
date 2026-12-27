#![forbid(unsafe_code)]
//! Search by meaning (contract F10): text chunks and change cards become vectors, kept in an index on
//! disk that is updated by content hash, and queries are answered by brute force over the stored
//! vectors, read a piece at a time.
//!
//! The vectors come from an [`Embedder`]. Two exist: [`HashEmbedder`] (deterministic, no model: hashed
//! words, sub-words and character trigrams; it is also the lexical fallback) and [`ProcessEmbedder`]
//! (a helper process that runs a real model, installed separately). Nothing here knows about the server,
//! the store or Git: the caller hands over file paths, content hashes and card texts.

// lang:file

mod chunk;
mod embed;
mod index;
mod process;

pub use chunk::{Chunk, chunk_text, is_indexable_path};
pub use embed::{Embedder, HashEmbedder, Role};
pub use index::{
    Ask, Card, Hit, Index, Item, ItemKind, Loaded, Progress, SourceFile, UpdateStats, is_outdated,
    load, remove, update,
};
use jig_types::tr;
pub use process::ProcessEmbedder;

/// Why a search operation failed; the message is Spanish and ready to show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchError(pub String);

impl std::fmt::Display for SearchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SearchError {}

impl From<std::io::Error> for SearchError {
    fn from(e: std::io::Error) -> Self {
        SearchError(
            tr!(es: "error de disco en el índice de búsqueda: {e}", en: "disk error in the search index: {e}"),
        )
    }
}

/// Result alias of this crate.
pub type Result<T> = std::result::Result<T, SearchError>;
