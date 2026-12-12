//! The 16-byte `ChunkParamsRecord` image (INDEX-DESIGN§4.3), held opaquely where storage-level
//! records carry it.

use {
    bytemuck::{Pod, Zeroable},
    static_assertions::const_assert_eq,
};

/// The chunk-boundary parameters as their 16-byte image; `mimisbrunnr-index` reads them.
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable, Debug, Default, Eq, PartialEq)]
pub struct ChunkParamsRecord {
    pub bytes: [u8; 16],
}

const_assert_eq!(core::mem::size_of::<ChunkParamsRecord>(), 16);
