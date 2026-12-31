//! `ObjectRecord` (128 B) and its content locator — METADATA-DESIGN§1.1, METADATA-DESIGN§1.2.
//!
//! `#[repr(C)]` (NOT `packed`): records are accessed field-at-a-time on the
//! hot path per FORMAT-DESIGN§1.1. Field offsets are byte-for-byte aligned with the
//! spec; see the inline `[a..b]` comments. The object's id is its slot, not a field.

use {
    bytemuck::{Pod, Zeroable},
    mimisbrunnr_storage::ChunkParamsRecord,
    mimisbrunnr_types::{CompressionState, EncryptionState, ObjectState},
    serde::{Deserialize, Serialize},
    static_assertions::const_assert_eq,
};

use crate::error::MetaError;

/// On-disk size of a single `ObjectRecord` in bytes.
pub const OBJECT_RECORD_SIZE: usize = 128;

/// `record_version` of every record this build writes (FORMAT-DESIGN§15).
pub const RECORD_VERSION: u16 = 1;

/// Size of the content locator, and the most bytes an `Inline` object holds.
pub const LOCATOR_SIZE: usize = 40;

/// `ObjectRecord.flags`: an `Extent`'s chunk is encrypted with its hash-derived tweak.
pub const RECORD_FLAG_HASH_TWEAK: u8 = 1 << 0;

/// How the record's `locator` is read (METADATA-DESIGN§1.2).
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContentKind {
    /// No content yet.
    None = 0,
    /// One chunk, located in the record ([`ExtentLocator`]).
    Extent = 1,
    /// Ordered chunks in the content map ([`ChunksLocator`]).
    Chunks = 2,
    /// A slot in a small-object block.
    Packed = 3,
    /// The content itself, at most [`LOCATOR_SIZE`] bytes.
    Inline = 4,
    /// Content held by other nodes only ([`RemoteLocator`]).
    Remote = 5,
}

impl ContentKind {
    fn from_u8(raw: u8) -> Option<Self> {
        Some(match raw {
            0 => Self::None,
            1 => Self::Extent,
            2 => Self::Chunks,
            3 => Self::Packed,
            4 => Self::Inline,
            5 => Self::Remote,
            _ => return None,
        })
    }
}

/// Fixed-size 128-byte object record (METADATA-DESIGN§1.1).
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable, Debug, PartialEq, Eq)]
pub struct ObjectRecord {
    pub state: u8,             //   [0..1]    ObjectState
    pub flags: u8,             //   [1..2]    RECORD_FLAG_*
    pub content_kind: u8,      //   [2..3]    ContentKind
    pub replica_count: u8,     //   [3..4]    copies named by the locator, 0..=4
    pub compression: u8,       //   [4..5]    CompressionState
    pub encryption: u8,        //   [5..6]    EncryptionState
    pub record_version: u16,   //   [6..8]
    pub length: u64,           //   [8..16]   plaintext length
    pub stored_length: u64,    //  [16..24]   bytes on disk after transforms, one replica
    pub content_hash: [u8; 32], // [24..56]   BLAKE3 of plaintext
    pub created_ns: i64,       //  [56..64]
    pub modified_ns: i64,      //  [64..72]   last payload change
    pub state_ns: i64,         //  [72..80]   last ObjectState change
    pub snapshot: u32,         //  [80..84]
    pub _reserved: [u8; 4],    //  [84..88]
    pub locator: [u8; LOCATOR_SIZE], // [88..128]  by content_kind
}

const_assert_eq!(core::mem::size_of::<ObjectRecord>(), OBJECT_RECORD_SIZE);
const_assert_eq!(core::mem::align_of::<ObjectRecord>(), 8);
const_assert_eq!(core::mem::offset_of!(ObjectRecord, length), 8);
const_assert_eq!(core::mem::offset_of!(ObjectRecord, content_hash), 24);
const_assert_eq!(core::mem::offset_of!(ObjectRecord, state_ns), 72);
const_assert_eq!(core::mem::offset_of!(ObjectRecord, locator), 88);

/// Bucket-relative reference to one physical replica of an extent (METADATA-DESIGN§2.1).
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplicaRef {
    pub disk_id: u16,       // [0..2]
    pub sector_offset: u16, // [2..4]  4 KiB sector within the bucket
    pub bucket_no: u32,     // [4..8]  bucket within the disk
}

const_assert_eq!(core::mem::size_of::<ReplicaRef>(), 8);

/// `content_kind = Extent`.
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable, Debug, Default, PartialEq, Eq)]
pub struct ExtentLocator {
    pub replicas: [ReplicaRef; 4], //  [0..32]  `[replica_count..4]` zero
    pub generations: [u16; 4],     // [32..40]  generation tag of each replica's bucket
}

/// `content_kind = Chunks`.
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable, Debug, Default, PartialEq, Eq)]
pub struct ChunksLocator {
    pub params: ChunkParamsRecord, //  [0..16]  boundaries the object was cut with
    pub _reserved: [u8; 24],       // [16..40]
}

/// `content_kind = Remote`.
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable, Debug, PartialEq, Eq)]
pub struct RemoteLocator {
    pub origin_node: u16,    // [0..2]
    pub _reserved: [u8; 38], // [2..40]
}

const_assert_eq!(core::mem::size_of::<ExtentLocator>(), LOCATOR_SIZE);
const_assert_eq!(core::mem::size_of::<ChunksLocator>(), LOCATOR_SIZE);
const_assert_eq!(core::mem::size_of::<RemoteLocator>(), LOCATOR_SIZE);

impl Default for ObjectRecord {
    fn default() -> Self {
        Self::new()
    }
}

impl ObjectRecord {
    /// A record with no content: all zero but `record_version`.
    pub fn new() -> Self {
        Self { record_version: RECORD_VERSION, ..Self::zeroed() }
    }

    /// The record of an object long deleted (METADATA-DESIGN "Phases"): `Cleared`, the rest zero.
    pub fn cleared() -> Self {
        Self { state: ObjectState::Cleared as u8, ..Self::new() }
    }

    /// Whether the record is `Cleared`: its id names no object any more.
    pub fn is_cleared(&self) -> bool {
        self.state == ObjectState::Cleared as u8
    }

    /// Decode a stored record, refusing a `record_version` this build does not know.
    pub fn decode(bytes: &[u8]) -> Result<Self, MetaError> {
        let record: Self = bytemuck::try_pod_read_unaligned(bytes)
            .map_err(|_| MetaError::BufferTooSmall { needed: OBJECT_RECORD_SIZE, got: bytes.len() })?;
        if record.record_version != RECORD_VERSION {
            return Err(MetaError::UnknownRecordVersion(record.record_version));
        }
        Ok(record)
    }

    /// Decode the `state` discriminant.
    pub fn state(&self) -> Result<ObjectState, MetaError> {
        ObjectState::from_u8(self.state).ok_or(MetaError::InvalidObjectState(self.state))
    }

    /// Encode an `ObjectState` into the raw byte field.
    pub fn set_state(&mut self, s: ObjectState) {
        self.state = s as u8;
    }

    /// Decode the `content_kind` discriminant.
    pub fn content_kind(&self) -> Result<ContentKind, MetaError> {
        ContentKind::from_u8(self.content_kind).ok_or(MetaError::InvalidContentKind(self.content_kind))
    }

    /// Decode the `compression` discriminant.
    pub fn compression(&self) -> Result<CompressionState, MetaError> {
        CompressionState::from_u8(self.compression)
            .ok_or(MetaError::InvalidCompressionState(self.compression))
    }

    /// Encode a `CompressionState` into the raw byte field.
    pub fn set_compression(&mut self, c: CompressionState) {
        self.compression = c as u8;
    }

    /// Decode the `encryption` discriminant.
    pub fn encryption(&self) -> Result<EncryptionState, MetaError> {
        EncryptionState::from_u8(self.encryption)
            .ok_or(MetaError::InvalidEncryptionState(self.encryption))
    }

    /// Encode an `EncryptionState` into the raw byte field.
    pub fn set_encryption(&mut self, e: EncryptionState) {
        self.encryption = e as u8;
    }

    /// The content of an `Inline` record.
    pub fn inline_content(&self) -> Option<&[u8]> {
        (self.content_kind == ContentKind::Inline as u8).then(|| &self.locator[..self.length as usize])
    }

    /// Hold `content` (at most [`LOCATOR_SIZE`] bytes) in the record: uncompressed, no
    /// replicas. Returns `false`, changing nothing, when it does not fit.
    pub fn set_inline(&mut self, content: &[u8], content_hash: [u8; 32]) -> bool {
        if content.len() > LOCATOR_SIZE {
            return false;
        }
        self.content_kind = ContentKind::Inline as u8;
        self.replica_count = 0;
        self.flags = 0;
        self.set_compression(CompressionState::None);
        self.length = content.len() as u64;
        self.stored_length = content.len() as u64;
        self.content_hash = content_hash;
        self.locator = [0; LOCATOR_SIZE];
        self.locator[..content.len()].copy_from_slice(content);
        true
    }

    /// Name one chunk of `length` plaintext bytes stored as `stored_length` in `extent`.
    pub fn set_extent(&mut self, extent: &ExtentLocator, replica_count: u8, length: u64, stored_length: u64, content_hash: [u8; 32]) {
        self.content_kind = ContentKind::Extent as u8;
        self.replica_count = replica_count;
        self.length = length;
        self.stored_length = stored_length;
        self.content_hash = content_hash;
        self.locator = bytemuck::cast(*extent);
    }

    /// The locator of an `Extent` record.
    pub fn extent(&self) -> Option<ExtentLocator> {
        (self.content_kind == ContentKind::Extent as u8).then(|| bytemuck::cast(self.locator))
    }

    /// The locator of a `Chunks` record.
    pub fn chunks(&self) -> Option<ChunksLocator> {
        (self.content_kind == ContentKind::Chunks as u8).then(|| bytemuck::cast(self.locator))
    }

    /// The locator of a `Remote` record.
    pub fn remote(&self) -> Option<RemoteLocator> {
        (self.content_kind == ContentKind::Remote as u8).then(|| bytemuck::cast(self.locator))
    }

    /// Borrow the canonical byte representation (zero-copy via `bytemuck`).
    pub fn as_bytes(&self) -> &[u8; OBJECT_RECORD_SIZE] {
        bytemuck::bytes_of(self)
            .try_into()
            .expect("ObjectRecord is exactly OBJECT_RECORD_SIZE bytes by const_assert_eq")
    }

    /// Materialise an owned 128-byte buffer.
    pub fn to_bytes(&self) -> [u8; OBJECT_RECORD_SIZE] {
        *self.as_bytes()
    }
}

// ---------- Serialize / Deserialize via bytemuck ----------
//
// The serde wire form is the record's byte image, matching the on-disk layout.

impl Serialize for ObjectRecord {
    fn serialize<S: serde::Serializer>(&self, ser: S) -> Result<S::Ok, S::Error> {
        ser.serialize_bytes(self.as_bytes())
    }
}

impl<'de> Deserialize<'de> for ObjectRecord {
    fn deserialize<D: serde::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        let bytes: Vec<u8> = crate::serde_pod_bytes::deserialize_bytes(de)?;
        Self::decode(&bytes).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn field_offsets_match_spec() {
        use core::mem::offset_of;
        let offsets = [
            (offset_of!(ObjectRecord, state), 0),
            (offset_of!(ObjectRecord, flags), 1),
            (offset_of!(ObjectRecord, content_kind), 2),
            (offset_of!(ObjectRecord, replica_count), 3),
            (offset_of!(ObjectRecord, compression), 4),
            (offset_of!(ObjectRecord, encryption), 5),
            (offset_of!(ObjectRecord, record_version), 6),
            (offset_of!(ObjectRecord, length), 8),
            (offset_of!(ObjectRecord, stored_length), 16),
            (offset_of!(ObjectRecord, content_hash), 24),
            (offset_of!(ObjectRecord, created_ns), 56),
            (offset_of!(ObjectRecord, modified_ns), 64),
            (offset_of!(ObjectRecord, state_ns), 72),
            (offset_of!(ObjectRecord, snapshot), 80),
            (offset_of!(ObjectRecord, _reserved), 84),
            (offset_of!(ObjectRecord, locator), 88),
            (offset_of!(ExtentLocator, generations), 32),
            (offset_of!(ChunksLocator, _reserved), 16),
            (offset_of!(RemoteLocator, _reserved), 2),
        ];
        for (actual, expected) in offsets {
            assert_eq!(actual, expected);
        }
    }

    #[test]
    fn a_record_round_trips_through_its_bytes() {
        let mut record = ObjectRecord::new();
        record.set_state(ObjectState::Tombstoned);
        record.set_compression(CompressionState::Zstd);
        record.set_encryption(EncryptionState::Hctr2Aes128);
        record.created_ns = 1_700_000_000_000_000_000;
        record.modified_ns = record.created_ns + 1;
        record.state_ns = record.created_ns + 2;
        let extent = ExtentLocator {
            replicas: [ReplicaRef { disk_id: 1, sector_offset: 2, bucket_no: 3 }, ReplicaRef::default(), ReplicaRef::default(), ReplicaRef::default()],
            generations: [7, 0, 0, 0],
        };
        record.set_extent(&extent, 1, 0x2000, 0x1800, [0xAB; 32]);
        let back = ObjectRecord::decode(&record.to_bytes()).unwrap();
        assert_eq!(back, record);
        assert_eq!(back.extent(), Some(extent));
        assert_eq!(back.content_kind().unwrap(), ContentKind::Extent);
        assert_eq!(back.inline_content(), None);
    }

    #[test]
    fn forty_bytes_fit_inline_and_forty_one_do_not() {
        let mut record = ObjectRecord::new();
        let content = [0x5A; LOCATOR_SIZE];
        assert!(record.set_inline(&content, [1; 32]));
        assert_eq!(record.inline_content(), Some(&content[..]));
        assert_eq!((record.length, record.stored_length, record.replica_count), (40, 40, 0));
        let before = record;
        assert!(!record.set_inline(&[0; LOCATOR_SIZE + 1], [2; 32]));
        assert_eq!(record, before, "a refused write changes nothing");
    }

    #[test]
    fn an_unknown_record_version_or_a_never_written_slot_fails_to_decode() {
        let mut record = ObjectRecord::new();
        record.record_version = 2;
        assert!(matches!(ObjectRecord::decode(&record.to_bytes()), Err(MetaError::UnknownRecordVersion(2))));
        assert!(matches!(ObjectRecord::decode(&[0; OBJECT_RECORD_SIZE]), Err(MetaError::UnknownRecordVersion(0))));
        assert!(matches!(ObjectRecord::decode(&[0; 64]), Err(MetaError::BufferTooSmall { .. })));
    }

    #[test]
    fn invalid_discriminants_error() {
        let mut record = ObjectRecord::new();
        record.state = 99;
        record.content_kind = 9;
        record.compression = 200;
        record.encryption = 201;
        assert!(matches!(record.state(), Err(MetaError::InvalidObjectState(99))));
        assert!(matches!(record.content_kind(), Err(MetaError::InvalidContentKind(9))));
        assert!(matches!(record.compression(), Err(MetaError::InvalidCompressionState(200))));
        assert!(matches!(record.encryption(), Err(MetaError::InvalidEncryptionState(201))));
    }
}
