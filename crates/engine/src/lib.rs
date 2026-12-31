//! `mimisbrunnr-engine` — the integration layer that ties every
//! crate together into a usable storage engine (SPECIFICATION-DESIGN§15).
//!
//! Public API (re-exports):
//!
//! - [`Engine`] — in-memory state holder (object table, every index,
//!   ontology, subscriptions, path contexts, HLC clock, transform
//!   pipeline).
//! - [`DiskEngine`] — persistent wrapper: pool manager + primary
//!   superblock + WAL; thin mutation methods that project to `WalOp` and
//!   append.
//! - [`OpKind`] — engine-level mutations
//!   (SPECIFICATION-DESIGN§15). Distinct from `mimisbrunnr_journal::WalOpKind`; mapping is in
//!   [`wal_proj`].
//! - [`HybridClock`] — HLC clock source.
//! - [`EngineError`] — public error type.
//!
//! ## Current limitations
//!
//! - **Index persistence**: indices and tables live in BTREE-DESIGN§1 B+ tree
//!   regions in allocated buckets; path contexts and the
//!   in-memory blob map still ride in a legacy CBOR blob at a fixed offset.
//!   `TODO(ENGINE8)`: retire the legacy blob.
//! - **Snapshots** are stubbed (`snapshot_create` returns
//!   `EngineError::NotImplemented`; SNAPSHOT6).
//! - **Reconcile** is a no-op (`reconcile_step` returns `Ok(0)`; RECONCILE2).
//! - **Subscription membership** for arbitrary boolean queries is updated
//!   only when the engine's mutation hook covers it (HasTag cases).
//!   `TODO(SUBSCRIPTION3)`: full re-evaluation on every mutation.

#![forbid(unsafe_code)]

mod cadence;
mod clock;
mod disk_engine;
#[cfg(feature = "std")]
mod driver;
mod engine;
mod error;
mod op_kind;
mod wal_proj;

pub use cadence::{CHECKPOINT_AFTER, CHECKPOINT_FLUSHED_BYTES, CheckpointReason, Due, IndexNode, ReclaimBand, Work};
pub use clock::HybridClock;
#[cfg(feature = "std")]
pub use driver::Driver;
pub use disk_engine::{DiskEngine, EngineStatus};
pub use engine::{BlobWriteResult, Engine};
pub use error::{BlockedReport, EngineError};
pub use mimisbrunnr_journal::Durability;
pub use op_kind::OpKind;
pub use wal_proj::{project_op, replay_wal_op};
