//! The pool state record (POOL-DESIGN§1.2): pool-wide tunables and the error log, one positional,
//! versioned CBOR record under key 0 of the `PoolState` tree the root list names.

use {
    mimisbrunnr_storage::{
        BlockDevice, BtreeKind, ChunkParamsRecord, StorageError,
        region::{Placer, Region, RegionParams, RunEntry},
    },
    mimisbrunnr_types::{
        TypesError,
        cbor::{CborReader, CborWriter},
    },
};

use crate::error::PoolError;

/// Schema version of `PoolStateRecord`.
pub const POOL_STATE_RECORD_VERSION: u16 = 1;

/// Entries the error log keeps: the newest.
pub const ERROR_LOG_CAPACITY: usize = 64;

/// Reconcile switches in `reconcile_flags` (RECONCILE-DESIGN§1.9).
pub const RECONCILE_COPYGC: u64 = 1 << 0;
pub const RECONCILE_TIERING: u64 = 1 << 1;
pub const RECONCILE_REPAIR: u64 = 1 << 2;
pub const RECONCILE_AC_ONLY: u64 = 1 << 3;

/// One entry of the error log (RECONCILE-DESIGN§1.7).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ErrorEntry {
    pub lsn: u64,
    pub time_ns: i64,
    pub kind: u64,
    pub detail: Vec<u8>,
}

/// The pool's tunables and error log (POOL-DESIGN§1.2).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PoolStateRecord {
    pub cluster_node_count: u64,
    /// Objects at most this size are one chunk, never cut.
    pub default_chunking_threshold: u64,
    /// Chunking when neither the ontology nor a placement rule resolves it
    /// (SPECIFICATION-DESIGN§3.5); the format-time default is none.
    pub default_chunking: ChunkParamsRecord,
    pub encoded_extent_max: u64,
    pub rule_rework_inline_max: u64,
    pub move_bytes_in_flight: u64,
    pub move_ios_in_flight: u64,
    pub reconcile_flags: u64,
    pub copygc_reserve_pct: u64,
    pub region_size_log2: u64,
    /// The newest [`ERROR_LOG_CAPACITY`] errors, oldest first.
    pub errors: Vec<ErrorEntry>,
    /// Distinct node terms below a hierarchy node past which it keeps a roll-up
    /// (INDEX-DESIGN§4.2).
    pub rollup_threshold: u64,
}

impl Default for PoolStateRecord {
    /// The format-time record (POOL-DESIGN§1.2).
    fn default() -> Self {
        Self {
            cluster_node_count: 1,
            default_chunking_threshold: 0,
            default_chunking: ChunkParamsRecord::none(),
            encoded_extent_max: 128 * 1024,
            rule_rework_inline_max: u64::MAX,
            move_bytes_in_flight: 64 * 1024 * 1024,
            move_ios_in_flight: 64,
            reconcile_flags: RECONCILE_COPYGC | RECONCILE_TIERING | RECONCILE_REPAIR,
            copygc_reserve_pct: 8,
            region_size_log2: 18,
            errors: Vec::new(),
            rollup_threshold: 64,
        }
    }
}

impl PoolStateRecord {
    /// Log `error`, dropping the oldest past [`ERROR_LOG_CAPACITY`].
    pub fn log_error(&mut self, error: ErrorEntry) {
        self.errors.push(error);
        let excess = self.errors.len().saturating_sub(ERROR_LOG_CAPACITY);
        self.errors.drain(..excess);
    }

    /// The record's positional CBOR.
    pub fn encode(&self) -> Vec<u8> {
        let mut writer = CborWriter::new();
        writer.record(POOL_STATE_RECORD_VERSION, 12);
        writer.uint(self.cluster_node_count);
        writer.uint(self.default_chunking_threshold);
        writer.bytes(&self.default_chunking.to_bytes());
        writer.uint(self.encoded_extent_max);
        writer.uint(self.rule_rework_inline_max);
        writer.uint(self.move_bytes_in_flight);
        writer.uint(self.move_ios_in_flight);
        writer.uint(self.reconcile_flags);
        writer.uint(self.copygc_reserve_pct);
        writer.uint(self.region_size_log2);
        writer.array(self.errors.len());
        for error in &self.errors {
            writer.array(4);
            writer.uint(error.lsn);
            writer.int(error.time_ns);
            writer.uint(error.kind);
            writer.bytes(&error.detail);
        }
        writer.uint(self.rollup_threshold);
        writer.into_bytes()
    }

    /// Read a record; a newer schema version is [`TypesError::RecordVersionTooNew`].
    pub fn decode(bytes: &[u8]) -> Result<Self, PoolError> {
        let mut reader = CborReader::new(bytes);
        let mut fields = reader.record(POOL_STATE_RECORD_VERSION)?;
        let missing = || TypesError::CborUnexpected { expected: "PoolStateRecord field", found: None };
        let mut uint = |reader: &mut CborReader<'_>| fields.field(reader, CborReader::uint)?.ok_or_else(missing);
        let cluster_node_count = uint(&mut reader)?;
        let default_chunking_threshold = uint(&mut reader)?;
        let image: [u8; 16] = fields
            .field(&mut reader, |reader| reader.bytes().map(<[u8]>::to_vec))?
            .ok_or_else(missing)?
            .try_into()
            .map_err(|_| PoolError::InvalidPayload("default_chunking is 16 bytes".into()))?;
        let default_chunking = ChunkParamsRecord::from_bytes(image);
        if default_chunking.params().is_none() {
            return Err(PoolError::InvalidPayload(format!("unknown chunking algorithm {}", default_chunking.algo)));
        }
        let mut uint = |reader: &mut CborReader<'_>| fields.field(reader, CborReader::uint)?.ok_or_else(missing);
        let encoded_extent_max = uint(&mut reader)?;
        let rule_rework_inline_max = uint(&mut reader)?;
        let move_bytes_in_flight = uint(&mut reader)?;
        let move_ios_in_flight = uint(&mut reader)?;
        let reconcile_flags = uint(&mut reader)?;
        let copygc_reserve_pct = uint(&mut reader)?;
        let region_size_log2 = uint(&mut reader)?;
        let errors = fields
            .field(&mut reader, |reader| {
                (0..reader.array()?)
                    .map(|_| {
                        if reader.array()? != 4 {
                            return Err(TypesError::CborUnexpected { expected: "ErrorEntry of 4 fields", found: None });
                        }
                        Ok(ErrorEntry {
                            lsn: reader.uint()?,
                            time_ns: reader.int()?,
                            kind: reader.uint()?,
                            detail: reader.bytes()?.to_vec(),
                        })
                    })
                    .collect::<Result<Vec<_>, _>>()
            })?
            .ok_or_else(missing)?;
        let rollup_threshold = fields.field(&mut reader, CborReader::uint)?.ok_or_else(missing)?;
        fields.finish()?;
        reader.finish()?;
        Ok(Self {
            rollup_threshold,
            cluster_node_count,
            default_chunking_threshold,
            default_chunking,
            encoded_extent_max,
            rule_rework_inline_max,
            move_bytes_in_flight,
            move_ios_in_flight,
            reconcile_flags,
            copygc_reserve_pct,
            region_size_log2,
            errors,
        })
    }
}

/// The record with the image its region holds, so a flush writes only when it changed.
#[derive(Clone, Debug, Default)]
pub struct PoolState {
    pub record: PoolStateRecord,
    /// Region offset and the image it holds, as last flushed or loaded.
    persisted: Option<(u64, Vec<u8>)>,
}

/// The record's key in the `PoolState` tree.
const RECORD_KEY: u64 = 0;

impl PoolState {
    /// Append the record as one run of its region when it changed; a state not yet written, or
    /// a region too full for the run, writes it to a fresh region `place` allocates. Returns
    /// whether it wrote.
    pub fn flush_to_region<D: BlockDevice>(&mut self, device: &D, place: &mut Placer<'_>) -> Result<bool, PoolError> {
        let image = self.record.encode();
        let entry = [(RECORD_KEY, RunEntry::Value(&image))];
        if let Some((offset, persisted)) = &self.persisted {
            if *persisted == image {
                return Ok(false);
            }
            let offset = *offset;
            match Region::open(device, offset, BtreeKind::PoolState)?.append_entries(device, 0, &entry) {
                Ok(()) => {
                    self.persisted = Some((offset, image));
                    return Ok(true);
                }
                Err(StorageError::RegionFull { .. }) => {}
                Err(error) => return Err(error.into()),
            }
        }
        let mut params = RegionParams { kind: BtreeKind::PoolState, level: 0, region_size_log2: 18, node_seq: 0, created_lsn: 0 };
        let (offset, created_lsn) = place(&params)?;
        params.created_lsn = created_lsn;
        Region::create(device, offset, params, &[])?.append_entries(device, 0, &entry)?;
        self.persisted = Some((offset, image));
        Ok(true)
    }

    /// Load the record of the region at `offset`.
    pub fn load_from_region<D: BlockDevice>(device: &D, offset: u64) -> Result<Self, PoolError> {
        let region = Region::open(device, offset, BtreeKind::PoolState)?;
        let image = region
            .lookup(device, &RECORD_KEY)?
            .ok_or(StorageError::RegionCorrupt("the pool state tree has no record"))?
            .as_bytes()
            .to_vec();
        Ok(Self { record: PoolStateRecord::decode(&image)?, persisted: Some((offset, image)) })
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        mimisbrunnr_storage::{FileBlockDevice, region::sequential_placer},
        tempfile::NamedTempFile,
    };

    #[test]
    fn the_format_time_record_has_fixed_bytes() {
        let bytes = PoolStateRecord::default().encode();
        let mut expected = vec![
            0x8d, // array(13): version and 12 fields
            0x01, // version 1
            0x01, // cluster_node_count 1
            0x00, // default_chunking_threshold 0
            0x50, // bytes(16): no chunking
        ];
        expected.extend([0; 16]);
        expected.extend([
            0x1a, 0x00, 0x02, 0x00, 0x00, // encoded_extent_max 131072
            0x1b, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, // rule_rework_inline_max 2⁶⁴ − 1
            0x1a, 0x04, 0x00, 0x00, 0x00, // move_bytes_in_flight 64 MiB
            0x18, 0x40, // move_ios_in_flight 64
            0x07, // reconcile_flags: copygc, tiering, repair
            0x08, // copygc_reserve_pct 8
            0x12, // region_size_log2 18
            0x80, // errors: []
            0x18, 0x40, // rollup_threshold 64
        ]);
        assert_eq!(bytes, expected);
        assert_eq!(PoolStateRecord::decode(&bytes).unwrap(), PoolStateRecord::default());
    }

    #[test]
    fn a_newer_schema_version_is_a_defined_error() {
        let mut bytes = PoolStateRecord::default().encode();
        bytes[1] = 0x02;
        assert!(matches!(
            PoolStateRecord::decode(&bytes),
            Err(PoolError::Record(TypesError::RecordVersionTooNew { found: 2, supported: 1 }))
        ));
    }

    #[test]
    fn the_error_log_keeps_the_newest_64_and_the_record_round_trips_through_its_region() {
        let file = NamedTempFile::new().unwrap();
        let device = FileBlockDevice::open(file.path(), 2 << 20).unwrap();
        let mut state = PoolState::default();
        for lsn in 0..70 {
            state.record.log_error(ErrorEntry { lsn, time_ns: -(lsn as i64), kind: 3, detail: vec![lsn as u8; 4] });
        }
        assert_eq!(state.record.errors.len(), 64);
        assert_eq!(state.record.errors[0].lsn, 6, "the oldest six went");
        state.record.move_ios_in_flight = 7;
        let mut place = sequential_placer(0);
        assert!(state.flush_to_region(&device, &mut place).unwrap());
        assert!(!state.flush_to_region(&device, &mut place).unwrap(), "unchanged: nothing written");
        state.record.copygc_reserve_pct = 12;
        assert!(state.flush_to_region(&device, &mut place).unwrap());
        let back = PoolState::load_from_region(&device, 0).unwrap();
        assert_eq!(back.record, state.record);
    }
}
