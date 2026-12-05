//! Engine-level error type.
//!
//! Wraps the per-crate errors of every dependency the engine talks to, plus a
//! few engine-internal cases.

use mimisbrunnr_index::IndexError;
use mimisbrunnr_meta::MetaError;
use mimisbrunnr_ontology::OntologyError;
use mimisbrunnr_pool::PoolError;
use mimisbrunnr_query::QueryError;
use mimisbrunnr_storage::StorageError;
use mimisbrunnr_transform::TransformError;
use mimisbrunnr_types::{ObjectId, TagId, ValueType};
use mimisbrunnr_unix::UnixError;
use mimisbrunnr_journal::WalError;
use mimisbrunnr_watch::WatchError;
use thiserror::Error;

/// A change an upgrade blocks (ONTOLOGY-DESIGN "Upgrade"), with what forcing it does to the
/// objects and its migration plan.
#[derive(Debug, Clone, PartialEq)]
pub struct BlockedReport {
    pub change: mimisbrunnr_ontology::BlockedChange,
    /// The objects carrying the tag.
    pub objects: u64,
    /// For a value-type change: the values that convert to the new type, and those that go.
    pub converted: u64,
    pub dropped: u64,
    /// The command that moves the objects to another tag first.
    pub plan: String,
}

/// All errors emitted by the engine layer.
#[derive(Debug, Error)]
pub enum EngineError {
    #[error("storage: {0}")]
    Storage(#[from] StorageError),

    #[error("wal: {0}")]
    Wal(#[from] WalError),

    #[error("meta: {0}")]
    Meta(#[from] MetaError),

    #[error("index: {0}")]
    Index(#[from] IndexError),

    #[error("ontology: {0}")]
    Ontology(#[from] OntologyError),

    #[error("pool: {0}")]
    Pool(#[from] PoolError),

    #[error("transform: {0}")]
    Transform(#[from] TransformError),

    #[error("query: {0}")]
    Query(#[from] QueryError),

    #[error("watch: {0}")]
    Watch(#[from] WatchError),

    #[error("unix: {0}")]
    Unix(#[from] UnixError),

    #[error("cbor: {0}")]
    Cbor(String),

    #[error("not implemented: {0}")]
    NotImplemented(&'static str),

    #[error("object not found: {0}")]
    ObjectNotFound(ObjectId),

    /// An object can take an order slot only for a term it carries directly.
    #[error("{oid} does not carry collection term {term_id:#x}")]
    NotInCollection { oid: ObjectId, term_id: u64 },

    /// Content larger than a record's locator cannot be stored inline.
    #[error("{0} bytes do not fit inline in a record")]
    InlineTooLarge(usize),

    /// Order slots exist only in ordered and ranked collections.
    #[error("term {term_id:#x} is not an ordered or ranked collection")]
    NotSequenced { term_id: u64 },

    /// An attribute value must be of its key's declared type.
    #[error("a value of key {key} must be {expected:?}")]
    ValueType { key: TagId, expected: ValueType },

    /// A key becomes single-valued only while no object holds several of its values.
    #[error("key {key} cannot become single-valued: {} objects hold several values", objects.len())]
    SeveralValues { key: TagId, objects: Vec<ObjectId> },

    /// A local write would leave `oid` carrying a `Requires` constraint's `tag` without its
    /// `needs`; nothing changed.
    #[error("{oid} would carry {tag} without {needs}, which it requires")]
    Requires { oid: ObjectId, tag: String, needs: String },

    /// A local write would add a `predicate` edge to a target without what the predicate's
    /// `RelationTarget` needs; nothing changed.
    #[error("{oid} cannot take a {predicate} edge to {target}: the target lacks {needs}")]
    RelationTarget { oid: ObjectId, predicate: String, target: ObjectId, needs: String },

    /// `migrate` moves objects only between tags of one kind, and values that convert.
    #[error("cannot migrate {from} to {to}: different kinds, or a value that does not convert")]
    Migrate { from: String, to: String },

    /// A failed change whose restore failed too.
    #[error("{cause}; restoring after it failed: {restoring}")]
    Restore { cause: Box<EngineError>, restoring: Box<EngineError> },

    /// An upgrade with blocked changes, each with what forcing it would do to objects.
    #[error("upgrade blocked by {} changes; apply them with --force", .0.len())]
    UpgradeBlocked(Vec<BlockedReport>),

    #[error("LSN {0} already applied")]
    LsnAlreadyApplied(u64),

    #[error("engine is read-only")]
    ReadOnly,

    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

impl<T> From<ciborium::ser::Error<T>> for EngineError
where
    T: std::fmt::Debug,
{
    fn from(value: ciborium::ser::Error<T>) -> Self {
        EngineError::Cbor(format!("encode: {value:?}"))
    }
}

impl<T> From<ciborium::de::Error<T>> for EngineError
where
    T: std::fmt::Debug,
{
    fn from(value: ciborium::de::Error<T>) -> Self {
        EngineError::Cbor(format!("decode: {value:?}"))
    }
}
