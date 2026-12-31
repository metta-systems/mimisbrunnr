//! `MetaError` — public error type for the `mimisbrunnr-meta` crate.

use {mimisbrunnr_storage::StorageError, thiserror::Error};

/// Errors produced by `mimisbrunnr-meta`.
#[derive(Debug, Error)]
pub enum MetaError {
    /// Underlying storage-layer failure (B+ tree region read/write, bucket
    /// allocator, raw block device).
    #[error("storage error: {0}")]
    Storage(#[from] StorageError),

    /// An on-disk `u8` field carried a discriminant that does not map to a
    /// known [`mimisbrunnr_types::ObjectState`] variant.
    #[error("invalid ObjectState discriminant: {0}")]
    InvalidObjectState(u8),

    /// An on-disk `u8` field carried a discriminant that does not map to a
    /// known [`mimisbrunnr_types::CompressionState`] variant.
    #[error("invalid CompressionState discriminant: {0}")]
    InvalidCompressionState(u8),

    /// An on-disk `u8` field carried a discriminant that does not map to a
    /// known [`mimisbrunnr_types::EncryptionState`] variant.
    #[error("invalid EncryptionState discriminant: {0}")]
    InvalidEncryptionState(u8),

    /// A record's `content_kind` names no [`crate::ContentKind`].
    #[error("invalid ContentKind discriminant: {0}")]
    InvalidContentKind(u8),

    /// A record written in a layout version this build does not read (FORMAT-DESIGN§15).
    #[error("unknown ObjectRecord record_version {0}")]
    UnknownRecordVersion(u16),

    /// An on-disk `u8` field carried a discriminant that does not map to a
    /// known [`crate::backpointer::OwnerKind`] variant.
    #[error("invalid OwnerKind discriminant: {0}")]
    InvalidOwnerKind(u8),

    /// A backpointer's extent longer than its 24-bit length field holds.
    #[error("extent of {0} sectors exceeds a backpointer's 24-bit length")]
    ExtentTooLong(u32),

    /// A stored value shorter or longer than the structure it holds.
    #[error("buffer too small: needed {needed} bytes, got {got}")]
    BufferTooSmall {
        /// Bytes required by the parser.
        needed: usize,
        /// Bytes actually supplied.
        got: usize,
    },
}
