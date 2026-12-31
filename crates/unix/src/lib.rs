//! Unix interoperability for Mímisbrunnr (SPECIFICATION-DESIGN§12).
//!
//! Unix paths are not the source of truth — they are *projections* of
//! Mímisbrunnr objects onto a Unix-style tree (SPECIFICATION-DESIGN§12.1). An
//! object's paths are stored as `Attr(unix-path, Value::Text(path))`
//! (UNIX-DESIGN§1) and answered from the index: `unix-path` is a hierarchical
//! key whose dictionary entries are the tree. Exports are built by applications
//! from queries (UNIX-DESIGN "Export").
//!
//! This crate is intentionally **side-effect-free where possible**:
//! the [`Importer`] only walks the host filesystem and produces
//! [`ImportEntry`]s.
//!
//! This crate does **not** depend on the engine.

#![forbid(unsafe_code)]

mod error;
mod import;
mod path;
mod storage;

pub use error::UnixError;
pub use import::{ImportEntry, ImportKind, Importer};
pub use storage::{UNIX_INTEROP_MODULE, UNIX_PATH_TAG_NAME, build_path_attr};
