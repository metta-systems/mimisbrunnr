//! Postings tree and roaring containers (INDEX-DESIGN§3.1–3.2).
//!
//! A term's objects beyond its dictionary entry's inline list live in the
//! `Postings` tree, keyed `(term_id, high, snapshot)` with `high = id >> 16`,
//! one entry per non-empty 65 536-id window, each holding the window's low
//! 16 bits as an array, bitmap or run container.

use std::collections::BTreeMap;

use {
    bytemuck::{Pod, Zeroable},
    mimisbrunnr_storage::{
        StorageError,
        region::{FieldKind, RegionKey},
    },
    roaring::RoaringTreemap,
    static_assertions::const_assert_eq,
};

use crate::{error::IndexError, live_tree::LiveTree};

pub const CONTAINER_ARRAY: u8 = 0;
pub const CONTAINER_BITMAP: u8 = 1;
pub const CONTAINER_RUN: u8 = 2;
pub const CONTAINER_WHITEOUT: u8 = 0xFF;

/// Largest array container.
const ARRAY_MAX: usize = 4096;
/// Bytes of a bitmap container's payload.
const BITMAP_BYTES: usize = 8192;

/// Size of [`ContainerHead`].
pub const CONTAINER_HEAD_SIZE: usize = 8;

/// Head of a container (INDEX-DESIGN§3.2), followed by its payload.
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable, Debug, Default, PartialEq, Eq)]
pub struct ContainerHead {
    pub kind: u8,         // [0..1]
    pub _pad: u8,         // [1..2]
    pub entries_m1: u16,  // [2..4]
    pub cardinality: u32, // [4..8]
}

const_assert_eq!(core::mem::size_of::<ContainerHead>(), CONTAINER_HEAD_SIZE);
const_assert_eq!(core::mem::offset_of!(ContainerHead, entries_m1), 2);
const_assert_eq!(core::mem::offset_of!(ContainerHead, cardinality), 4);

/// Encode the ascending low halves `ids` of one window in the smallest form:
/// array when it holds at most 4 096 ids and is no larger than the run form,
/// run when smaller than the alternative, bitmap otherwise.
pub fn encode_container(ids: &[u16]) -> Vec<u8> {
    debug_assert!(!ids.is_empty() && ids.windows(2).all(|pair| pair[0] < pair[1]));
    let runs = runs_of(ids);
    let array_bytes = 2 * ids.len();
    let run_bytes = 4 * runs.len();
    let (kind, entries) = if ids.len() <= ARRAY_MAX && array_bytes <= run_bytes {
        (CONTAINER_ARRAY, ids.len())
    } else if run_bytes < BITMAP_BYTES {
        (CONTAINER_RUN, runs.len())
    } else {
        (CONTAINER_BITMAP, 1024)
    };
    let head = ContainerHead { kind, _pad: 0, entries_m1: (entries - 1) as u16, cardinality: ids.len() as u32 };
    let mut bytes = bytemuck::bytes_of(&head).to_vec();
    match kind {
        CONTAINER_ARRAY => ids.iter().for_each(|id| bytes.extend_from_slice(&id.to_le_bytes())),
        CONTAINER_RUN => runs.iter().for_each(|(start, length_m1)| {
            bytes.extend_from_slice(&start.to_le_bytes());
            bytes.extend_from_slice(&length_m1.to_le_bytes());
        }),
        _ => {
            let mut words = [0u64; 1024];
            ids.iter().for_each(|&id| words[id as usize / 64] |= 1 << (id % 64));
            words.iter().for_each(|word| bytes.extend_from_slice(&word.to_le_bytes()));
        }
    }
    bytes.resize(bytes.len().next_multiple_of(8), 0);
    bytes
}

/// `(start, length − 1)` of each maximal run of consecutive ids.
fn runs_of(ids: &[u16]) -> Vec<(u16, u16)> {
    let mut runs: Vec<(u16, u16)> = Vec::new();
    for &id in ids {
        match runs.last_mut() {
            Some((start, length_m1)) if u32::from(*start) + u32::from(*length_m1) + 1 == u32::from(id) => *length_m1 += 1,
            _ => runs.push((id, 0)),
        }
    }
    runs
}

/// The ascending low halves a container holds.
pub fn decode_container(bytes: &[u8]) -> Result<Vec<u16>, IndexError> {
    let corrupt = IndexError::CorruptContainer;
    if bytes.len() < CONTAINER_HEAD_SIZE {
        return Err(IndexError::BufferTooSmall { need: CONTAINER_HEAD_SIZE, have: bytes.len() });
    }
    let head: ContainerHead = bytemuck::pod_read_unaligned(&bytes[..CONTAINER_HEAD_SIZE]);
    let payload = &bytes[CONTAINER_HEAD_SIZE..];
    let entries = usize::from(head.entries_m1) + 1;
    let u16_at = |index: usize| u16::from_le_bytes([payload[2 * index], payload[2 * index + 1]]);
    let ids: Vec<u16> = match head.kind {
        CONTAINER_ARRAY if entries <= ARRAY_MAX && payload.len() >= 2 * entries => (0..entries).map(u16_at).collect(),
        CONTAINER_RUN if payload.len() >= 4 * entries => {
            let mut ids = Vec::new();
            for run in 0..entries {
                let (start, length_m1) = (u16_at(2 * run), u16_at(2 * run + 1));
                let end = u32::from(start) + u32::from(length_m1);
                if end > u32::from(u16::MAX) || ids.last().is_some_and(|&last: &u16| u32::from(last) + 1 >= u32::from(start)) {
                    return Err(corrupt("runs overlap, touch or overflow the window"));
                }
                ids.extend(start..=end as u16);
            }
            ids
        }
        CONTAINER_BITMAP if entries == 1024 && payload.len() >= BITMAP_BYTES => (0..1024)
            .flat_map(|word| {
                let bits = u64::from_le_bytes(payload[8 * word..8 * word + 8].try_into().expect("8 bytes"));
                (0..64).filter(move |bit| bits & (1 << bit) != 0).map(move |bit| (64 * word + bit) as u16)
            })
            .collect(),
        CONTAINER_ARRAY | CONTAINER_RUN | CONTAINER_BITMAP => return Err(corrupt("payload shorter than its entries")),
        _ => return Err(corrupt("unknown container kind")),
    };
    if ids.len() != head.cardinality as usize || ids.is_empty() || !ids.windows(2).all(|pair| pair[0] < pair[1]) {
        return Err(corrupt("cardinality or order disagrees with the payload"));
    }
    Ok(ids)
}

/// Postings tree key (INDEX-DESIGN§3.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct PostingsKey {
    pub term_id: u64,
    pub high: u64,
    pub snapshot: u32,
}

impl RegionKey for PostingsKey {
    const FIELDS: &'static [FieldKind] = &[FieldKind::Unsigned, FieldKind::Unsigned, FieldKind::Unsigned];
    fn field_values(&self, out: &mut [u64]) {
        out.copy_from_slice(&[self.term_id, self.high, u64::from(self.snapshot)]);
    }
    fn from_field_values(fields: &[u64]) -> Result<Self, StorageError> {
        let snapshot = u32::try_from(fields[2]).map_err(|_| StorageError::RegionCorrupt("snapshot out of range"))?;
        Ok(Self { term_id: fields[0], high: fields[1], snapshot })
    }
}

/// The containers of `objects`, one per non-empty window, by `high`.
pub fn containers_of(objects: &RoaringTreemap) -> BTreeMap<u64, Vec<u8>> {
    let mut windows: BTreeMap<u64, Vec<u16>> = BTreeMap::new();
    for id in objects.iter() {
        windows.entry(id >> 16).or_default().push(id as u16);
    }
    windows.into_iter().map(|(high, ids)| (high, encode_container(&ids))).collect()
}

/// `term_id`'s objects as `tree` last flushed or read them, and the windows it holds them in.
pub fn tree_members(tree: &LiveTree<PostingsKey>, term_id: u64) -> Result<(RoaringTreemap, Vec<u64>), IndexError> {
    let mut objects = RoaringTreemap::new();
    let mut highs = Vec::new();
    let first = PostingsKey { term_id, high: 0, snapshot: 0 };
    for (key, image) in tree.read_range(&first, &PostingsKey { term_id, high: u64::MAX, snapshot: u32::MAX })? {
        highs.push(key.high);
        objects.extend(decode_container(&image)?.into_iter().map(|low| key.high << 16 | u64::from(low)));
    }
    Ok((objects, highs))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_container_form_has_fixed_bytes() {
        assert_eq!(encode_container(&[1, 5, 9]), [0, 0, 2, 0, 3, 0, 0, 0, 1, 0, 5, 0, 9, 0, 0, 0]);
        let run: Vec<u16> = (100..=399).collect();
        assert_eq!(encode_container(&run), [2, 0, 0, 0, 44, 1, 0, 0, 100, 0, 43, 1, 0, 0, 0, 0]);
        let every_other: Vec<u16> = (0..10_000u16).map(|index| index * 2).collect();
        let bitmap = encode_container(&every_other);
        assert_eq!(bitmap.len(), 8 + 8192);
        assert_eq!(&bitmap[..8], &[1, 0, 0xFF, 0x03, 0x10, 0x27, 0, 0]);
        assert_eq!(&bitmap[8..16], &0x5555_5555_5555_5555u64.to_le_bytes());
        for ids in [vec![1, 5, 9], run, every_other, vec![u16::MAX], (0..=u16::MAX).collect()] {
            assert_eq!(decode_container(&encode_container(&ids)).unwrap(), ids);
        }
    }

    #[test]
    fn the_smallest_form_is_chosen() {
        let kind = |ids: &[u16]| encode_container(ids)[0];
        assert_eq!(kind(&[7]), CONTAINER_ARRAY);
        assert_eq!(kind(&[1, 2]), CONTAINER_ARRAY, "ties go to the array");
        assert_eq!(kind(&(0..3).collect::<Vec<_>>()), CONTAINER_RUN);
        let sparse: Vec<u16> = (0..4096u16).map(|index| index * 16).collect();
        assert_eq!(kind(&sparse), CONTAINER_ARRAY);
        let denser: Vec<u16> = (0..4097u16).map(|index| index * 15).collect();
        assert_eq!(kind(&denser), CONTAINER_BITMAP);
    }

    #[test]
    fn malformed_containers_are_defined_errors() {
        let mut wrong_count = encode_container(&[1, 2, 9]);
        wrong_count[4] = 4;
        assert!(matches!(decode_container(&wrong_count), Err(IndexError::CorruptContainer(_))));
        assert!(matches!(decode_container(&[9, 0, 0, 0, 1, 0, 0, 0]), Err(IndexError::CorruptContainer(_))));
        assert!(matches!(decode_container(&[0, 0, 5, 0, 6, 0, 0, 0]), Err(IndexError::CorruptContainer(_))));
        let overlapping = [2, 0, 1, 0, 6, 0, 0, 0, 0, 0, 2, 0, 2, 0, 2, 0];
        assert!(matches!(decode_container(&overlapping), Err(IndexError::CorruptContainer(_))));
    }
}
