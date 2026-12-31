//! Session store: SQLite persistence and the typed data model (doc 09).

pub mod credential_settings;
pub mod db;
pub mod model;
pub mod tree;

pub use db::SessionStore;
