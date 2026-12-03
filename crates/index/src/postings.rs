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
        BlockDevice, BlockRef, BtreeKind, DiskAddressing, NodePtr, StorageError,
        region::{FieldKind, Region, RegionKey, RegionParams, RunEntry},
    },
    roaring::RoaringTreemap,
    static_assertions::const_assert_eq,
};

use crate::error::IndexError;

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

/// Where the postings tree lives until regions are allocated (TODO(ENGINE3)):
/// its root, an inner node, at `root_offset`; its leaves in the
/// `leaf_area_regions` regions from `leaf_area_offset`.
#[derive(Debug, Clone, Copy)]
pub struct PostingsArea {
    pub addressing: DiskAddressing,
    pub root_offset: u64,
    pub leaf_area_offset: u64,
    pub leaf_area_regions: usize,
}

const REGION_SIZE_LOG2: u8 = 18;
const REGION_SIZE: u64 = 1 << REGION_SIZE_LOG2;
/// Payload bytes a rebuilt leaf is filled to, leaving the rest for appended runs.
const LEAF_FILL: usize = 96 * 1024;

/// The tree as last written: every container image and the leaves'
/// separators and offsets, so a flush appends only what changed.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PersistedPostings {
    images: BTreeMap<PostingsKey, Vec<u8>>,
    /// `(separator, leaf offset)`, ascending; the first separator is the smallest key.
    leaves: Vec<(PostingsKey, u64)>,
}

impl PersistedPostings {
    /// Apply `changes` — a container's new image, `None` for a removed one —
    /// to the tree. When the tree is already there, each container that
    /// differs from its image and each removed one's whiteout is appended to
    /// the leaf that routes it and nothing else is written; when a leaf has
    /// no room, or the area moved, the tree is rebuilt from every image.
    /// Returns the number of entries written.
    pub fn flush<D: BlockDevice>(
        &mut self,
        device: &D,
        area: PostingsArea,
        changes: BTreeMap<PostingsKey, Option<Vec<u8>>>,
    ) -> Result<usize, IndexError> {
        let changes: Vec<(PostingsKey, Option<Vec<u8>>)> =
            changes.into_iter().filter(|(key, image)| self.images.get(key) != image.as_ref()).collect();
        let built = !self.leaves.is_empty() && self.leaves.iter().all(|(_, offset)| in_area(area, *offset));
        let mut written = 0;
        let mut full = false;
        if built {
            // By leaf, in key order.
            let mut by_leaf: BTreeMap<usize, Vec<LeafChange<'_>>> = BTreeMap::new();
            for (key, image) in &changes {
                by_leaf.entry(self.leaf_for(key)).or_default().push((*key, image.as_deref()));
            }
            for (leaf, entries) in by_leaf {
                let run: Vec<(PostingsKey, RunEntry<'_>)> =
                    entries.iter().map(|(key, image)| (*key, image.map_or(RunEntry::Whiteout, RunEntry::Value))).collect();
                let mut region = Region::open(device, self.leaves[leaf].1, BtreeKind::Postings)?;
                match region.append_entries(device, 0, &run) {
                    Ok(()) => written += run.len(),
                    Err(StorageError::RegionFull { .. }) => {
                        full = true;
                        break;
                    }
                    Err(error) => return Err(error.into()),
                }
            }
        }
        let rebuild = !built || full;
        for (key, image) in changes {
            match image {
                Some(image) => self.images.insert(key, image),
                None => self.images.remove(&key),
            };
        }
        if rebuild {
            let images = std::mem::take(&mut self.images);
            return self.rebuild(device, area, images);
        }
        Ok(written)
    }

    /// The keys of `term_id`'s containers as last written or read.
    pub fn keys_of(&self, term_id: u64) -> Vec<PostingsKey> {
        let start = PostingsKey { term_id, high: 0, snapshot: 0 };
        let end = PostingsKey { term_id, high: u64::MAX, snapshot: u32::MAX };
        self.images.range(start..=end).map(|(key, _)| *key).collect()
    }

    /// The leaf whose separator is the largest not above `key`.
    fn leaf_for(&self, key: &PostingsKey) -> usize {
        self.leaves.partition_point(|(separator, _)| separator <= key).saturating_sub(1)
    }

    fn rebuild<D: BlockDevice>(
        &mut self,
        device: &D,
        area: PostingsArea,
        containers: BTreeMap<PostingsKey, Vec<u8>>,
    ) -> Result<usize, IndexError> {
        let mut groups: Vec<Vec<(&PostingsKey, &Vec<u8>)>> = vec![Vec::new()];
        let mut filled = 0;
        for entry in &containers {
            let cost = entry.1.len() + 24;
            if filled + cost > LEAF_FILL && !groups.last().expect("one group").is_empty() {
                groups.push(Vec::new());
                filled = 0;
            }
            groups.last_mut().expect("one group").push(entry);
            filled += cost;
        }
        if groups.len() > area.leaf_area_regions {
            return Err(IndexError::PostingsAreaExhausted { needed: groups.len(), cap: area.leaf_area_regions });
        }
        let mut leaves = Vec::with_capacity(groups.len());
        let mut root_entries = Vec::with_capacity(groups.len());
        for (index, group) in groups.iter().enumerate() {
            let offset = area.leaf_area_offset + index as u64 * REGION_SIZE;
            let mut region = Region::create_in_place(device, offset, params(0), &[])?;
            let run: Vec<(PostingsKey, RunEntry<'_>)> =
                group.iter().map(|(key, image)| (**key, RunEntry::Value(image))).collect();
            region.append_entries(device, 0, &run)?;
            // The first leaf routes everything below the second separator.
            let separator = if index == 0 {
                PostingsKey { term_id: 0, high: 0, snapshot: 0 }
            } else {
                *group[0].0
            };
            let pointer = NodePtr::new(&[BlockRef::from_byte_offset(
                area.addressing.disk_id,
                offset,
                area.addressing.bucket_size_log2,
                1,
            )?])?;
            leaves.push((separator, offset));
            root_entries.push((separator, pointer.to_bytes()));
        }
        let mut root = Region::create_in_place(device, area.root_offset, params(1), &[])?;
        let run: Vec<(PostingsKey, RunEntry<'_>)> =
            root_entries.iter().map(|(key, pointer)| (*key, RunEntry::Value(pointer))).collect();
        root.append_entries(device, 0, &run)?;
        self.leaves = leaves;
        self.images = containers;
        Ok(self.images.len())
    }

    /// Read the tree at `area`; a never-written root is an empty tree.
    pub fn load<D: BlockDevice>(device: &D, area: PostingsArea) -> Result<Self, IndexError> {
        let mut probe = [0u8; 8];
        device.read_at(area.root_offset, &mut probe)?;
        if probe.iter().all(|&byte| byte == 0) {
            return Ok(Self::default());
        }
        let root = Region::open(device, area.root_offset, BtreeKind::Postings)?;
        if root.header().level != 1 {
            return Err(StorageError::RegionCorrupt("postings root is not an inner node").into());
        }
        let mut persisted = Self::default();
        for (separator, pointer) in root.entries::<D, PostingsKey>(device)? {
            let pointer = NodePtr::decode(&pointer, 1)?;
            let offset = pointer.copies()[0].byte_offset(area.addressing.bucket_size_log2);
            if !in_area(area, offset) {
                return Err(StorageError::RegionCorrupt("postings leaf outside its area").into());
            }
            let leaf = Region::open(device, offset, BtreeKind::Postings)?;
            if leaf.header().level != 0 || leaf.first_key::<PostingsKey>()?.is_some_and(|first| first < separator) {
                return Err(StorageError::RegionCorrupt("postings leaf disagrees with its separator").into());
            }
            for (key, image) in leaf.entries::<D, PostingsKey>(device)? {
                persisted.images.insert(key, image.to_vec());
            }
            persisted.leaves.push((separator, offset));
        }
        Ok(persisted)
    }

    /// Every container, by key.
    pub fn images(&self) -> &BTreeMap<PostingsKey, Vec<u8>> {
        &self.images
    }
}

/// A container to append to a leaf, or `None` for its whiteout.
type LeafChange<'image> = (PostingsKey, Option<&'image [u8]>);

fn in_area(area: PostingsArea, offset: u64) -> bool {
    offset >= area.leaf_area_offset && offset < area.leaf_area_offset + area.leaf_area_regions as u64 * REGION_SIZE
}

fn params(level: u8) -> RegionParams {
    RegionParams { kind: BtreeKind::Postings, level, region_size_log2: REGION_SIZE_LOG2, node_seq: 0, created_lsn: 0 }
}

#[cfg(test)]
mod tests {
    use mimisbrunnr_storage::{FileBlockDevice, tree_lookup};
    use tempfile::TempDir;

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

    fn area() -> PostingsArea {
        PostingsArea {
            addressing: DiskAddressing { disk_id: 0, bucket_size_log2: 20 },
            root_offset: 0,
            leaf_area_offset: 1 << 20,
            leaf_area_regions: 16,
        }
    }

    fn device(dir: &TempDir) -> FileBlockDevice {
        FileBlockDevice::open(&dir.path().join("postings.img"), 8 << 20).unwrap()
    }

    /// `term_id`'s containers over `objects`, with whiteouts for the ones `tree` holds and they lack.
    fn containers(tree: &PersistedPostings, term_id: u64, objects: &RoaringTreemap) -> BTreeMap<PostingsKey, Option<Vec<u8>>> {
        let mut changes: BTreeMap<PostingsKey, Option<Vec<u8>>> = tree.keys_of(term_id).into_iter().map(|key| (key, None)).collect();
        for (high, image) in containers_of(objects) {
            changes.insert(PostingsKey { term_id, high, snapshot: 0 }, Some(image));
        }
        changes
    }

    /// 20 000 scattered ids, half of them from node 1 with local ids above 2³².
    fn scattered() -> RoaringTreemap {
        (0..20_000u64)
            .map(|index| {
                let local = index.wrapping_mul(0x9E37_79B9) % (1 << 40);
                if index % 2 == 0 { local } else { (1 << 48) | (1 << 32) | local }
            })
            .collect()
    }

    #[test]
    fn a_term_on_20000_scattered_objects_round_trips_and_descends() {
        let dir = TempDir::new().unwrap();
        let device = device(&dir);
        let objects = scattered();
        let mut tree = PersistedPostings::default();
        let written = tree.flush(&device, area(), containers(&tree, 1 << 32, &objects)).unwrap();
        assert!(tree.leaves.len() > 1, "spans several leaves");
        assert_eq!(written, containers_of(&objects).len());

        let loaded = PersistedPostings::load(&device, area()).unwrap();
        assert_eq!(loaded, tree);
        let back: RoaringTreemap = loaded
            .images()
            .iter()
            .flat_map(|(key, image)| decode_container(image).unwrap().into_iter().map(move |low| key.high << 16 | u64::from(low)))
            .collect();
        assert_eq!(back, objects);

        let root = NodePtr::new(&[BlockRef::from_byte_offset(0, 0, 20, 1).unwrap()]).unwrap();
        for id in objects.iter().step_by(997) {
            let key = PostingsKey { term_id: 1 << 32, high: id >> 16, snapshot: 0 };
            let found = tree_lookup(|_| Ok((&device, 20)), &root, BtreeKind::Postings, 1, &key).unwrap().unwrap();
            assert!(decode_container(&found).unwrap().contains(&(id as u16)));
        }
    }

    #[test]
    fn adding_one_object_rewrites_one_container_entry() {
        let dir = TempDir::new().unwrap();
        let device = device(&dir);
        let mut objects = scattered();
        let mut tree = PersistedPostings::default();
        tree.flush(&device, area(), containers(&tree, 7, &objects)).unwrap();
        objects.insert(123_456_789);
        assert_eq!(tree.flush(&device, area(), containers(&tree, 7, &objects)).unwrap(), 1);
        objects.remove(123_456_789);
        assert_eq!(tree.flush(&device, area(), containers(&tree, 7, &objects)).unwrap(), 1, "a whiteout or a rewrite");
        assert_eq!(tree.flush(&device, area(), containers(&tree, 7, &objects)).unwrap(), 0);
        assert_eq!(PersistedPostings::load(&device, area()).unwrap(), tree);
    }
}
