//! echon-core: library scanning, tag reading and the SQLite index.
//! No UI, no audio output here, so it can be tested on its own.

pub mod albummatch;
pub mod art;
pub mod artists;
pub mod coverart;
pub mod db;
pub mod fixes;
pub mod dupes;
pub mod lang;
pub mod library;
pub mod lyrics;
pub mod mixes;
pub mod pack;
pub mod playlists;
pub mod scanner;
pub mod songs;
pub mod tempo;
pub mod tidy;
pub mod tags;

/// Re-exported so front ends use the exact same rusqlite version.
pub use rusqlite;

/// File extensions the scanner indexes (lowercase).
pub const SUPPORTED_EXTENSIONS: &[&str] = &["flac", "wav", "mp3"];
