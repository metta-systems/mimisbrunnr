//! The 16-byte `ChunkParamsRecord` (INDEX-DESIGN§4.3): the chunk-boundary parameters, held by
//! a `Chunks` object's content locator (METADATA-DESIGN§1.2), the pool state record's default
//! (POOL-DESIGN§1.2) and the journal's chunk ops.

use {
    bytemuck::{Pod, Zeroable},
    mimisbrunnr_types::{ChunkParams, ChunkingAlgo},
    static_assertions::const_assert_eq,
};

/// Bytes of a [`ChunkParamsRecord`].
pub const CHUNK_PARAMS_RECORD_SIZE: usize = 16;

/// The chunk-boundary parameters (INDEX-DESIGN§4.3).
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable, Debug, Default, PartialEq, Eq)]
pub struct ChunkParamsRecord {
    pub algo: u8,      // [0..1]   ChunkingAlgo discriminant; 0 = no chunking
    pub flags: u8,     // [1..2]   reserved, zero
    pub _pad: [u8; 2], // [2..4]
    pub min_size: u32, // [4..8]   plaintext bytes; ignored when algo == None
    pub avg_size: u32, // [8..12]
    pub max_size: u32, // [12..16]
}

const_assert_eq!(core::mem::size_of::<ChunkParamsRecord>(), CHUNK_PARAMS_RECORD_SIZE);
const_assert_eq!(core::mem::offset_of!(ChunkParamsRecord, min_size), 4);

impl ChunkParamsRecord {
    /// No chunking: the object is one extent.
    pub fn none() -> Self {
        Self::default()
    }

    /// The record of `params`.
    pub fn of(params: &ChunkParams) -> Self {
        Self {
            algo: params.algo as u8,
            flags: 0,
            _pad: [0; 2],
            min_size: params.min_size,
            avg_size: params.avg_size,
            max_size: params.max_size,
        }
    }

    /// The parameters it records; `None` for an algorithm this reader does not know.
    pub fn params(&self) -> Option<ChunkParams> {
        Some(ChunkParams {
            algo: ChunkingAlgo::from_u8(self.algo)?,
            min_size: self.min_size,
            avg_size: self.avg_size,
            max_size: self.max_size,
        })
    }

    /// The record's 16 bytes.
    pub fn to_bytes(&self) -> [u8; CHUNK_PARAMS_RECORD_SIZE] {
        bytemuck::cast(*self)
    }

    /// The record of 16 bytes.
    pub fn from_bytes(bytes: [u8; CHUNK_PARAMS_RECORD_SIZE]) -> Self {
        bytemuck::cast(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_has_the_pinned_layout_and_round_trips_its_params() {
        let params = ChunkParams { algo: ChunkingAlgo::FastCDC, min_size: 16 << 10, avg_size: 64 << 10, max_size: 256 << 10 };
        let record = ChunkParamsRecord::of(&params);
        let bytes = record.to_bytes();
        assert_eq!(bytes[0], 2);
        assert_eq!(&bytes[4..8], &(16u32 << 10).to_le_bytes());
        assert_eq!(&bytes[12..16], &(256u32 << 10).to_le_bytes());
        assert_eq!(bytes, params.to_record());
        assert_eq!(ChunkParamsRecord::from_bytes(bytes).params(), Some(params));
        assert_eq!(ChunkParamsRecord::none().params().map(|params| params.algo), Some(ChunkingAlgo::None));
        assert_eq!(ChunkParamsRecord { algo: 9, ..ChunkParamsRecord::none() }.params(), None);
    }
}
