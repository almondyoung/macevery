pub mod bench;
pub mod cli;
pub mod compact_index;
pub mod config;
pub mod db;
pub mod error;
mod json;
pub mod macos;
pub mod model;
pub mod process_lifetime;
pub mod scanner;
pub mod search;
mod serve_memory;
pub mod server;
pub mod sqlite;
pub mod unicode;
pub mod watch;

pub use error::{MacEveryError, Result};
