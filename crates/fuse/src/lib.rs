//! `mimisbrunnr-fuse` — FUSE bridge for Mímisbrunnr (SPECIFICATION-DESIGN§12.6, SPECIFICATION-DESIGN§12.7).
//!
//! This crate is a *thin reader* over the in-memory mirrors that the engine
//! holds (tag / kv / forward indices, ontology state).
//! It does **not** depend on the engine — the engine is expected to
//! own a [`TagVfs`] and pass references into [`MimisbrunnrFs`] when mounting.
//!
//! # Mount layout
//!
//! ```text
//! mimisbrunnr/
//! ├── tags/                       # TMSU/tagsistant-style tag navigation
//! │   ├── electronic/
//! │   │   ├── portable/
//! │   │   │   ├── 4242            # virtual file → ObjectId 4242
//! │   │   │   └── 4789
//! │   │   └── stationary/
//! │   └── archive/
//! └── paths/                      # the Unix view: objects' unix-path values
//!     ├── boot/
//!     │   └── vesper              # → ObjectId via the unix-path key
//!     └── …
//! ```
//!
//! Under `/tags/`, each path component is a tag name; the listing of a
//! directory is the **faceted refinement** (SPECIFICATION-DESIGN§5.6) of the current tag
//! set — only tags that have non-empty intersection with the current matched
//! bitmap are shown. Files in a tags-directory are the matched objects, named
//! by `ObjectId` in decimal.
//!
//! Under `/paths/`, directories are the inner nodes of the hierarchical
//! `unix-path` key and files the objects at its values, read from the index.
//!
//! # Inode identity
//!
//! Per ENGINE-DESIGN§2.2, inodes are **session-local** and allocated
//! lazily as paths are traversed. They are *never persisted* — the TagVfs is
//! a derived projection.
//!
//! # Read-only
//!
//! The mount is read-only. Write operations return `EROFS` and are
//! marked with `TODO(UNIX2): writable mount`.

#![forbid(unsafe_code)]

mod attr;
mod entry;
mod error;
mod inode;
mod tag_vfs;

#[cfg(feature = "fuse")]
mod mimisbrunnr_fs;

pub use attr::{VfsAttr, VfsAttrKind};
pub use entry::{VfsEntry, VfsEntryKind};
pub use error::FuseError;
pub use inode::{INODE_PATHS_ROOT, INODE_ROOT, INODE_TAGS_ROOT, InodeId};
pub use tag_vfs::TagVfs;

#[cfg(feature = "fuse")]
pub use mimisbrunnr_fs::{ContentProvider, MimisbrunnrFs, MountRoot};
