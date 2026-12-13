//! Error type for the pool crate.

use mimisbrunnr_types::DiskId;

/// All errors emitted by the pool layer.
#[derive(Debug, thiserror::Error)]
pub enum PoolError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("storage error: {0}")]
    Storage(#[from] mimisbrunnr_storage::StorageError),

    #[error("CBOR encode error: {0}")]
    CborEncode(String),

    #[error("CBOR decode error: {0}")]
    CborDecode(String),

    /// A positional record failed to encode or decode.
    #[error("record: {0}")]
    Record(#[from] mimisbrunnr_types::TypesError),

    /// A placement rule with a field outside its range.
    #[error("invalid placement rule: {0}")]
    InvalidPlacementRule(&'static str),

    /// A placement-rule kind the pool cannot hold in memory yet.
    #[error("placement rule kind {0:#04x} is not supported yet")]
    UnsupportedPlacementRule(u64),

    #[error("invalid media type discriminant: {0}")]
    InvalidMediaType(u8),

    #[error("invalid tier discriminant: {0}")]
    InvalidStorageTier(u8),

    #[error("invalid disk state discriminant: {0}")]
    InvalidDiskState(u8),

    #[error("pool config has no disks")]
    EmptyPool,

    #[error("disk id {0} not found in pool")]
    DiskNotFound(DiskId),

    #[error("disk id {0} already present in pool")]
    DuplicateDiskId(DiskId),

    /// No supplied device's superblock lists the journal: the pool cannot open without it.
    #[error("no supplied device holds the pool's journal")]
    JournalDiskMissing,

    /// A device of another pool, or one whose `disk_uuid` differs from its descriptor's.
    #[error("device {device} is not this pool's")]
    ForeignDevice { device: String },

    /// A device of the pool that no disk descriptor names (POOL-DESIGN§1.1).
    #[error("device {device} carries the pool's superblock but no descriptor names it")]
    UndescribedDevice { device: String },

    /// The pool already holds every disk id there is.
    #[error("the pool has no disk id left")]
    TooManyDisks,

    /// A device named on the command line that does not parse.
    #[error("invalid device '{spec}': {reason}")]
    InvalidDeviceSpec { spec: String, reason: String },

    /// A partition number the image's table does not have.
    #[error("{path}: no partition {number}: {reason}")]
    NoSuchPartition { path: std::path::PathBuf, number: u32, reason: String },

    #[error("invalid pool record payload: {0}")]
    InvalidPayload(String),
}
