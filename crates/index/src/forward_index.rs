//! Forward index (INDEX-DESIGN§2): each object's **direct** terms by `TermId`.
//!
//! Keyed `(oid, snapshot)`; each value is a [`ForwardHead`] followed by the
//! tag terms (`< 2³²`) and the other terms as frame-of-reference arrays. An
//! entry whose arrays exceed 4 KiB keeps them in a backward-linked chain of
//! `ForwardOverflow` positional regions (INDEX-DESIGN§2.2). Implied tags are
//! never stored: they are the closure of the direct tags (INDEX-DESIGN§2.4).
//! Every key carries `snapshot = 0` until SNAPSHOT2.

use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet, HashSet},
    sync::Arc,
};

use {
    bytemuck::{Pod, Zeroable},
    mimisbrunnr_storage::{
        BlockDevice, BlockRef, BtreeKind, DiskAddressing, JournalPin, NodePtr, StorageError, TreeRegions,
        page_region::{PageRegion, zeroed_page},
        region::{FieldKind, Placer, RefCheck, RegionKey, RegionParams},
    },
    mimisbrunnr_types::{ObjectId, TagId},
    static_assertions::const_assert_eq,
};

use crate::{
    error::IndexError,
    live_tree::LiveTree,
};

/// Size of [`ForwardHead`].
pub const FORWARD_HEAD_SIZE: usize = 32;
/// The arrays live in a `ForwardOverflow` chain.
pub const FORWARD_FLAG_OVERFLOW: u8 = 1 << 0;
/// Snapshot whiteout (SNAPSHOTS-DESIGN§1.3).
pub const FORWARD_FLAG_WHITEOUT: u8 = 1 << 7;
/// An annotation's value lives out of line.
pub const ANNOTATION_FLAG_OUT_OF_LINE: u8 = 1 << 0;
/// Arrays longer than this go to an overflow chain.
pub const FORWARD_INLINE_MAX: usize = 4096;

/// Head of a forward entry (INDEX-DESIGN§2.1).
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable, Debug, Default, PartialEq, Eq)]
pub struct ForwardHead {
    pub tag_count: u16,        //  [0..2]
    pub other_count: u16,      //  [2..4]
    pub tag_width: u8,         //  [4..5]
    pub other_width: u8,       //  [5..6]
    pub flags: u8,             //  [6..7]
    pub _pad0: u8,             //  [7..8]
    pub tag_base: u32,         //  [8..12]
    pub order_count: u16,      // [12..14]
    pub annotation_count: u16, // [14..16]
    pub other_base: u64,       // [16..24]
    pub modified_ns: i64,      // [24..32]
}

const_assert_eq!(core::mem::size_of::<ForwardHead>(), FORWARD_HEAD_SIZE);
const_assert_eq!(core::mem::offset_of!(ForwardHead, tag_base), 8);
const_assert_eq!(core::mem::offset_of!(ForwardHead, order_count), 12);
const_assert_eq!(core::mem::offset_of!(ForwardHead, other_base), 16);
const_assert_eq!(core::mem::offset_of!(ForwardHead, modified_ns), 24);

/// Size of [`ForwardOverflowHeader`].
pub const FORWARD_OVERFLOW_HEADER_SIZE: usize = 24;

/// Kind header of a `ForwardOverflow` region (INDEX-DESIGN§2.2).
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable, Debug, Default, PartialEq, Eq)]
pub struct ForwardOverflowHeader {
    pub bytes_used: u32,     //  [0..4]   array bytes this region holds
    pub _pad: u32,           //  [4..8]
    pub previous: BlockRef,  //  [8..24]  the previous region; zero in the first
}

const_assert_eq!(core::mem::size_of::<ForwardOverflowHeader>(), FORWARD_OVERFLOW_HEADER_SIZE);

/// One object's direct terms and when they last changed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ForwardEntry {
    /// Direct tag terms.
    pub tags: BTreeSet<TagId>,
    /// Direct attribute and relation terms.
    pub terms: BTreeSet<u64>,
    /// Order slots: the object's place in each collection term it carries.
    pub orders: BTreeMap<u64, u64>,
    /// Last change to the direct terms.
    pub modified_ns: i64,
}

/// The forward index of every object with direct terms: the directory tree on the device,
/// read through it (ENGINE-DESIGN§2.1), and the entries changed since its last flush.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ForwardIndex {
    /// The entries changed since the last flush, or read for a change; `None` for a
    /// removed one.
    changed: BTreeMap<u64, Option<ForwardEntry>>,
    tree: LiveTree<ForwardIndexKey>,
    /// The overflow chains the tree names for entries in `changed`, which the next flush leaves.
    held_chains: BTreeMap<u64, Vec<BlockRef>>,
    /// Overflow regions written since the last checkpoint that the tree names.
    new_chain_regions: HashSet<BlockRef>,
    /// Overflow regions the tree no longer names and the committed root still reaches.
    left_chain_regions: HashSet<BlockRef>,
    /// Where overflow chains are, for reading them.
    addressing: Option<DiskAddressing>,
}

fn forward_key(oid: u64) -> ForwardIndexKey {
    ForwardIndexKey { oid, snapshot: 0 }
}

impl ForwardIndex {
    pub fn new() -> Self {
        Self::default()
    }

    /// Decode a stored directory value, reading its overflow chain if it has one; the chain's
    /// regions come back with it.
    // TODO(INDEX21): each region's reference checked against its bucket's generation.
    fn decode_stored(&self, value: &[u8]) -> Result<(ForwardEntry, Option<Vec<BlockRef>>), IndexError> {
        if value.len() < FORWARD_HEAD_SIZE {
            return Err(IndexError::BufferTooSmall { need: FORWARD_HEAD_SIZE, have: value.len() });
        }
        let head: ForwardHead = bytemuck::pod_read_unaligned(&value[..FORWARD_HEAD_SIZE]);
        let body = &value[FORWARD_HEAD_SIZE..];
        if head.flags & FORWARD_FLAG_OVERFLOW == 0 {
            return Ok((decode_arrays(&head, body)?, None));
        }
        let addressing = self.addressing.ok_or(IndexError::NoDevice)?;
        let device = self.tree.device().ok_or(IndexError::NoDevice)?;
        let (arrays, chain) = read_overflow_chain(device, addressing, &NodePtr::decode(body, 1)?)?;
        Ok((decode_arrays(&head, &arrays)?, Some(chain)))
    }

    /// `oid`'s entry as the tree holds it.
    fn stored(&self, oid: u64) -> Result<Option<ForwardEntry>, IndexError> {
        match self.tree.read(&forward_key(oid))? {
            Some(value) => Ok(Some(self.decode_stored(&value)?.0)),
            None => Ok(None),
        }
    }

    /// `oid`'s entry held for a change, read from the tree when only it holds the entry;
    /// `None` when `oid` has none.
    fn held(&mut self, oid: u64) -> Result<Option<&mut ForwardEntry>, IndexError> {
        if !self.changed.contains_key(&oid) {
            match self.stored_for_change(oid)? {
                Some(entry) => {
                    self.changed.insert(oid, Some(entry));
                }
                None => return Ok(None),
            }
        }
        Ok(self.changed.get_mut(&oid).and_then(Option::as_mut))
    }

    /// [`Self::stored`] for an entry about to change: notes the overflow chain it leaves.
    fn stored_for_change(&mut self, oid: u64) -> Result<Option<ForwardEntry>, IndexError> {
        let Some(value) = self.tree.read(&forward_key(oid))? else { return Ok(None) };
        let (entry, chain) = self.decode_stored(&value)?;
        self.held_chains.extend(chain.map(|chain| (oid, chain)));
        Ok(Some(entry))
    }

    /// The changes not yet flushed are journaled at or before `lsn`.
    pub fn note_journaled(&mut self, lsn: u64) {
        self.tree.note(lsn);
    }

    /// The journal pin over the changes not yet flushed.
    pub fn pin(&self) -> &JournalPin {
        self.tree.pin()
    }

    /// Blocks the directory's regions hold so far (overflow chains apart).
    pub fn region_blocks(&self) -> u64 {
        self.tree.region_blocks()
    }

    /// Where the directory lies, once read or written (overflow chains apart).
    pub fn regions(&self) -> Option<TreeRegions> {
        self.tree.regions()
    }

    /// Runs in the directory's leaves, once read or written.
    pub fn run_count(&self) -> Option<usize> {
        self.tree.run_count()
    }

    /// `oid`'s entry, created when it has none, marked changed.
    fn entry_mut(&mut self, oid: ObjectId) -> Result<&mut ForwardEntry, IndexError> {
        let raw = oid.to_u64();
        if self.held(raw)?.is_none() {
            self.changed.insert(raw, Some(ForwardEntry::default()));
        }
        self.tree.touch(forward_key(raw));
        Ok(self.changed.get_mut(&raw).and_then(Option::as_mut).expect("held or created above"))
    }

    /// `oid`'s entry if it has one, marked changed.
    fn existing_mut(&mut self, oid: ObjectId) -> Result<Option<&mut ForwardEntry>, IndexError> {
        let raw = oid.to_u64();
        if self.held(raw)?.is_none() {
            return Ok(None);
        }
        self.tree.touch(forward_key(raw));
        Ok(self.changed.get_mut(&raw).and_then(Option::as_mut))
    }

    /// Objects with an entry.
    // shortcut: reads every directory entry; a count kept with the root would not.
    pub fn object_count(&self) -> Result<usize, IndexError> {
        let mut oids: BTreeSet<u64> = self.tree.read_all()?.into_iter().map(|(key, _)| key.oid).collect();
        for (oid, entry) in &self.changed {
            match entry {
                Some(_) => oids.insert(*oid),
                None => oids.remove(oid),
            };
        }
        Ok(oids.len())
    }

    /// `oid`'s direct terms: held, or read through the device.
    pub fn entry(&self, oid: ObjectId) -> Result<Option<Cow<'_, ForwardEntry>>, IndexError> {
        match self.changed.get(&oid.to_u64()) {
            Some(entry) => Ok(entry.as_ref().map(Cow::Borrowed)),
            None => Ok(self.stored(oid.to_u64())?.map(Cow::Owned)),
        }
    }

    /// Every object's entry, ascending by id: a scan of the whole directory.
    pub fn entries(&self) -> Result<Vec<(ObjectId, ForwardEntry)>, IndexError> {
        let mut entries: BTreeMap<u64, ForwardEntry> = BTreeMap::new();
        for (key, value) in self.tree.read_all()? {
            entries.insert(key.oid, self.decode_stored(&value)?.0);
        }
        for (oid, entry) in &self.changed {
            match entry {
                Some(entry) => entries.insert(*oid, entry.clone()),
                None => entries.remove(oid),
            };
        }
        Ok(entries.into_iter().map(|(raw, entry)| (ObjectId::from_u64(raw), entry)).collect())
    }

    /// `oid`'s direct tags, ascending.
    pub fn direct_tags(&self, oid: ObjectId) -> Result<Vec<TagId>, IndexError> {
        Ok(self.entry(oid)?.map(|entry| entry.tags.iter().copied().collect()).unwrap_or_default())
    }

    /// Add direct tag `tag`. Returns whether it was new.
    pub fn add_tag(&mut self, oid: ObjectId, tag: TagId, modified_ns: i64) -> Result<bool, IndexError> {
        let entry = self.entry_mut(oid)?;
        let added = entry.tags.insert(tag);
        if added {
            entry.modified_ns = modified_ns;
        }
        Ok(added)
    }

    /// Remove direct tag `tag`. Returns whether it was there.
    pub fn remove_tag(&mut self, oid: ObjectId, tag: TagId, modified_ns: i64) -> Result<bool, IndexError> {
        Ok(self.existing_mut(oid)?.is_some_and(|entry| {
            let removed = entry.tags.remove(&tag);
            if removed {
                entry.modified_ns = modified_ns;
            }
            removed
        }))
    }

    /// Add direct attribute or relation term `term_id`. Returns whether it was new.
    pub fn add_term(&mut self, oid: ObjectId, term_id: u64, modified_ns: i64) -> Result<bool, IndexError> {
        let entry = self.entry_mut(oid)?;
        let added = entry.terms.insert(term_id);
        if added {
            entry.modified_ns = modified_ns;
        }
        Ok(added)
    }

    /// Remove direct attribute or relation term `term_id`. Returns whether it was there.
    pub fn remove_term(&mut self, oid: ObjectId, term_id: u64, modified_ns: i64) -> Result<bool, IndexError> {
        Ok(self.existing_mut(oid)?.is_some_and(|entry| {
            let removed = entry.terms.remove(&term_id);
            if removed {
                entry.modified_ns = modified_ns;
            }
            removed
        }))
    }

    /// `oid`'s order slot for collection term `term_id`.
    pub fn order_slot(&self, oid: ObjectId, term_id: u64) -> Result<Option<u64>, IndexError> {
        Ok(self.entry(oid)?.and_then(|entry| entry.orders.get(&term_id).copied()))
    }

    /// Set `oid`'s order slot for `term_id`, returning the previous one.
    pub fn set_order_slot(&mut self, oid: ObjectId, term_id: u64, order: u64) -> Result<Option<u64>, IndexError> {
        Ok(self.entry_mut(oid)?.orders.insert(term_id, order))
    }

    /// Clear `oid`'s order slot for `term_id`, returning it.
    pub fn remove_order_slot(&mut self, oid: ObjectId, term_id: u64) -> Result<Option<u64>, IndexError> {
        Ok(self.existing_mut(oid)?.and_then(|entry| entry.orders.remove(&term_id)))
    }

    /// Drop `oid`'s entry, returning it.
    pub fn remove_object(&mut self, oid: ObjectId) -> Result<Option<ForwardEntry>, IndexError> {
        let raw = oid.to_u64();
        let entry = match self.changed.remove(&raw) {
            Some(entry) => entry,
            None => self.stored_for_change(raw)?,
        };
        self.changed.insert(raw, None);
        self.tree.touch(forward_key(raw));
        Ok(entry)
    }

    // ---------- Persistence ----------

    /// The overflow regions the next checkpoint's root newly reaches, with their
    /// `region_size_log2`.
    pub fn new_chain_regions(&self) -> impl Iterator<Item = (BlockRef, u8)> {
        self.new_chain_regions.iter().map(|region| (*region, REGION_SIZE_LOG2))
    }

    /// The overflow regions the next checkpoint's root no longer reaches, with their
    /// `region_size_log2`.
    pub fn left_chain_regions(&self) -> impl Iterator<Item = (BlockRef, u8)> {
        self.left_chain_regions.iter().map(|region| (*region, REGION_SIZE_LOG2))
    }

    /// A checkpoint committed the directory as last flushed.
    pub fn checkpoint_committed(&mut self) {
        self.new_chain_regions.clear();
        self.left_chain_regions.clear();
    }

    /// Record the entries changed since the last flush in the directory, a leaf without room
    /// moving to regions `place` allocates (LiveTree). A changed entry over
    /// [`FORWARD_INLINE_MAX`] writes a new overflow chain into regions from `place`; its old
    /// chain's are left ([`Self::left_chain_regions`]). On error the changes stay held for the
    /// next flush.
    /// Returns the overflow regions written.
    pub fn flush_to_region(
        &mut self,
        device: &Arc<dyn BlockDevice>,
        addressing: DiskAddressing,
        place: &mut Placer<'_>,
    ) -> Result<usize, IndexError> {
        // A tree not read or written here rewrites every entry; otherwise only the changed ones.
        let writes: BTreeMap<u64, Option<ForwardEntry>> = if self.tree.is_on(device) {
            self.changed.clone()
        } else {
            let all = self.entries()?;
            self.held_chains.clear();
            all.into_iter().map(|(oid, entry)| (oid.to_u64(), Some(entry))).collect()
        };
        let mut encoded: BTreeMap<u64, Vec<u8>> = BTreeMap::new();
        let mut written: Vec<BlockRef> = Vec::new();
        for (oid, entry) in &writes {
            let Some(entry) = entry else { continue };
            let (mut head, arrays) = encode_arrays(entry)?;
            let mut value = Vec::new();
            if arrays.len() > FORWARD_INLINE_MAX {
                head.flags |= FORWARD_FLAG_OVERFLOW;
                let newest = write_overflow_chain(device, place, &arrays, &mut written)?;
                value.extend_from_slice(bytemuck::bytes_of(&head));
                value.extend_from_slice(&NodePtr::new(&[newest])?.to_bytes());
            } else {
                value.extend_from_slice(bytemuck::bytes_of(&head));
                value.extend_from_slice(&arrays);
            }
            encoded.insert(*oid, value);
        }
        self.addressing = Some(addressing);
        // Removed entries are whiteouts.
        self.tree.flush(
            device,
            place,
            region_params(BtreeKind::Forward),
            |key| Ok::<_, IndexError>(encoded.get(&key.oid).cloned()),
            |_| Ok(encoded.iter().map(|(oid, value)| (forward_key(*oid), value.clone())).collect()),
        )?;
        self.changed.clear();
        for region in std::mem::take(&mut self.held_chains).into_values().flatten() {
            // One written since the last checkpoint was never reached by a root.
            if !self.new_chain_regions.remove(&region) {
                self.left_chain_regions.insert(region);
            }
        }
        let regions_written = written.len();
        self.new_chain_regions.extend(written);
        Ok(regions_written)
    }

    /// Open the directory whose root `root` names on `device`, its pointers passing `check`,
    /// as the root committed at `committed_lsn` left it, through which its entries are read. No
    /// entry is read.
    pub fn load_from_tree(
        device: &Arc<dyn BlockDevice>,
        addressing: DiskAddressing,
        check: &RefCheck<'_>,
        root: &NodePtr,
        committed_lsn: u64,
    ) -> Result<Self, IndexError> {
        Ok(Self {
            tree: LiveTree::open(device, check, root, BtreeKind::Forward, committed_lsn)?,
            addressing: Some(addressing),
            ..Self::default()
        })
    }
}

/// The smallest of `widths` (bytes) whose offsets hold `span`.
fn width_for(span: u64, widths: &[u8]) -> u8 {
    widths.iter().copied().find(|&width| width == 8 || span < 1 << (8 * u32::from(width))).unwrap_or(8)
}

/// Append `offsets` as `width`-byte little-endian integers, zero-padded to 8 bytes.
fn push_offsets(out: &mut Vec<u8>, offsets: impl Iterator<Item = u64>, width: u8) {
    let start = out.len();
    offsets.for_each(|offset| out.extend_from_slice(&offset.to_le_bytes()[..usize::from(width)]));
    let used = out.len() - start;
    out.resize(start + used.next_multiple_of(8), 0);
}

/// The head (without `flags`) and the arrays of `entry`.
fn encode_arrays(entry: &ForwardEntry) -> Result<(ForwardHead, Vec<u8>), IndexError> {
    let tags: Vec<u64> = entry.tags.iter().map(|tag| u64::from(tag.raw())).collect();
    let terms: Vec<u64> = entry.terms.iter().copied().collect();
    let largest = tags.len().max(terms.len()).max(entry.orders.len());
    if largest > usize::from(u16::MAX) {
        return Err(IndexError::AssertionCountOverflow { count: largest });
    }
    let tag_base = tags.first().copied().unwrap_or(0);
    let other_base = terms.first().copied().unwrap_or(0);
    let tag_width = width_for(tags.last().map_or(0, |last| last - tag_base), &[1, 2, 4]);
    let other_width = width_for(terms.last().map_or(0, |last| last - other_base), &[1, 2, 4, 8]);
    let head = ForwardHead {
        tag_count: tags.len() as u16,
        other_count: terms.len() as u16,
        tag_width,
        other_width,
        tag_base: tag_base as u32,
        other_base,
        order_count: entry.orders.len() as u16,
        modified_ns: entry.modified_ns,
        ..ForwardHead::default()
    };
    let mut arrays = Vec::new();
    push_offsets(&mut arrays, tags.iter().map(|tag| tag - tag_base), tag_width);
    push_offsets(&mut arrays, terms.iter().map(|term| term - other_base), other_width);
    for (term_id, order) in &entry.orders {
        arrays.extend_from_slice(&term_id.to_le_bytes());
        arrays.extend_from_slice(&order.to_le_bytes());
    }
    Ok((head, arrays))
}

fn decode_arrays(head: &ForwardHead, arrays: &[u8]) -> Result<ForwardEntry, IndexError> {
    let corrupt = IndexError::CorruptForwardEntry;
    if ![1, 2, 4].contains(&head.tag_width) || ![1, 2, 4, 8].contains(&head.other_width) {
        return Err(corrupt("offset width not allowed"));
    }
    if head.annotation_count != 0 {
        // TODO(INDEX20): annotation slots.
        return Err(corrupt("annotation slots this build does not read"));
    }
    let tag_bytes = (usize::from(head.tag_count) * usize::from(head.tag_width)).next_multiple_of(8);
    let other_bytes = (usize::from(head.other_count) * usize::from(head.other_width)).next_multiple_of(8);
    let order_bytes = usize::from(head.order_count) * 16;
    if arrays.len() != tag_bytes + other_bytes + order_bytes {
        return Err(corrupt("array length disagrees with the counts"));
    }
    let read = |bytes: &[u8], index: usize, width: u8| {
        let width = usize::from(width);
        let mut word = [0u8; 8];
        word[..width].copy_from_slice(&bytes[index * width..(index + 1) * width]);
        u64::from_le_bytes(word)
    };
    let mut tags = BTreeSet::new();
    for index in 0..usize::from(head.tag_count) {
        let tag = u64::from(head.tag_base) + read(arrays, index, head.tag_width);
        let tag = u32::try_from(tag).map_err(|_| corrupt("tag term at or above 2³²"))?;
        tags.insert(TagId::new(tag));
    }
    let mut terms = BTreeSet::new();
    for index in 0..usize::from(head.other_count) {
        let term = head.other_base.checked_add(read(&arrays[tag_bytes..], index, head.other_width));
        terms.insert(term.ok_or(corrupt("term id overflows"))?);
    }
    if tags.len() != usize::from(head.tag_count) || terms.len() != usize::from(head.other_count) {
        return Err(corrupt("offsets repeat"));
    }
    let word = |offset: usize| u64::from_le_bytes(arrays[offset..offset + 8].try_into().expect("8 bytes"));
    let mut orders = BTreeMap::new();
    for slot in 0..usize::from(head.order_count) {
        let at = tag_bytes + other_bytes + slot * 16;
        let term_id = word(at);
        if orders.last_key_value().is_some_and(|(last, _)| *last >= term_id) {
            return Err(corrupt("order slots not ascending"));
        }
        orders.insert(term_id, word(at + 8));
    }
    Ok(ForwardEntry { tags, terms, orders, modified_ns: head.modified_ns })
}

const REGION_SIZE_LOG2: u8 = 18;
const PAGE_BYTES: usize = mimisbrunnr_storage::BLOCK_SIZE;

fn region_params(kind: BtreeKind) -> RegionParams {
    RegionParams { kind, level: 0, region_size_log2: REGION_SIZE_LOG2, node_seq: 0, created_lsn: 0 }
}

/// Array bytes one overflow region holds.
fn overflow_region_bytes() -> usize {
    usize::from(PageRegion::default_logical_pages(REGION_SIZE_LOG2)) * PAGE_BYTES
}

/// Write `arrays` as a chain of regions from `place`, oldest first, one per
/// [`overflow_region_bytes`], adding each to `written`; returns the newest.
fn write_overflow_chain<D: BlockDevice>(
    device: &D,
    place: &mut Placer<'_>,
    arrays: &[u8],
    written: &mut Vec<BlockRef>,
) -> Result<BlockRef, IndexError> {
    let logical_pages = PageRegion::default_logical_pages(REGION_SIZE_LOG2);
    let mut previous = BlockRef::default();
    for (index, chunk) in arrays.chunks(overflow_region_bytes()).enumerate() {
        let header = ForwardOverflowHeader { bytes_used: chunk.len() as u32, _pad: 0, previous };
        let params = region_params(BtreeKind::ForwardOverflow);
        let placed = place(&params)?;
        let mut region = PageRegion::create(
            device,
            placed.offset,
            RegionParams { created_lsn: placed.created_lsn, ..params },
            logical_pages,
            index == 0,
            bytemuck::bytes_of(&header),
        )?;
        let pages: Vec<(u16, mimisbrunnr_storage::page_region::Page)> = chunk
            .chunks(PAGE_BYTES)
            .enumerate()
            .map(|(page_no, bytes)| {
                let mut page = zeroed_page();
                bytemuck::cast_slice_mut::<u64, u8>(&mut page[..])[..bytes.len()].copy_from_slice(bytes);
                (page_no as u16, page)
            })
            .collect();
        let refs: Vec<(u16, &mimisbrunnr_storage::page_region::Page)> =
            pages.iter().map(|(page_no, page)| (*page_no, page)).collect();
        region.write_pages(device, 0, &refs)?;
        previous = placed.block_ref;
        written.push(previous);
    }
    Ok(previous)
}

/// The arrays of the chain whose newest region `newest` names, and the
/// chain's regions, newest first.
fn read_overflow_chain<D: BlockDevice>(
    device: &D,
    addressing: DiskAddressing,
    newest: &NodePtr,
) -> Result<(Vec<u8>, Vec<BlockRef>), IndexError> {
    let mut chunks = Vec::new();
    let mut regions = Vec::new();
    let mut next = Some(newest.copies()[0]);
    while let Some(block_ref) = next {
        if chunks.len() > 1 << 16 {
            return Err(IndexError::CorruptOverflowChain("chain does not end"));
        }
        regions.push(block_ref);
        let region = PageRegion::open(device, addressing.block_offset(&block_ref)?, BtreeKind::ForwardOverflow)?;
        if region.kind_header().len() != FORWARD_OVERFLOW_HEADER_SIZE {
            return Err(IndexError::CorruptOverflowChain("kind header size"));
        }
        let header: ForwardOverflowHeader = bytemuck::pod_read_unaligned(region.kind_header());
        let bytes_used = header.bytes_used as usize;
        if bytes_used > usize::from(region.logical_pages()) * PAGE_BYTES {
            return Err(IndexError::CorruptOverflowChain("bytes_used beyond the region's pages"));
        }
        let mut chunk = Vec::with_capacity(bytes_used);
        for page_no in 0..bytes_used.div_ceil(PAGE_BYTES) {
            let page = region.read_page(device, page_no as u16)?;
            let bytes: &[u8] = bytemuck::cast_slice(&page[..]);
            chunk.extend_from_slice(&bytes[..(bytes_used - chunk.len()).min(PAGE_BYTES)]);
        }
        chunks.push(chunk);
        next = match (region.is_head_of_chain(), header.previous == BlockRef::default()) {
            (true, true) => None,
            (false, false) => Some(header.previous),
            _ => return Err(IndexError::CorruptOverflowChain("head-of-chain flag disagrees with the link")),
        };
    }
    Ok((chunks.into_iter().rev().flatten().collect(), regions))
}

/// Forward index key: `(oid, snapshot)` (SNAPSHOTS-DESIGN§1.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ForwardIndexKey {
    pub oid: u64,
    pub snapshot: u32,
}

impl RegionKey for ForwardIndexKey {
    const FIELDS: &'static [FieldKind] = &[FieldKind::Unsigned, FieldKind::Unsigned];

    fn field_values(&self, out: &mut [u64]) {
        out[0] = self.oid;
        out[1] = self.snapshot as u64;
    }

    fn from_field_values(fields: &[u64]) -> Result<Self, StorageError> {
        let (oid, snapshot) = <(u64, u32)>::from_field_values(fields)?;
        Ok(Self { oid, snapshot })
    }
}

#[cfg(test)]
mod tests {
    use mimisbrunnr_storage::{
        FileBlockDevice,
        region::{PlacedNode, bare_check, bare_pointer, placer_at, sequential_placer},
    };
    use tempfile::TempDir;

    use super::*;

    impl ForwardIndex {
        /// Load the directory whose root is at byte `offset` of a bare device.
        fn load_from_region(device: &Arc<dyn BlockDevice>, addressing: DiskAddressing, offset: u64) -> Result<Self, IndexError> {
            Self::load_from_tree(device, addressing, &bare_check, &bare_pointer(offset)?, u64::MAX)
        }
    }

    const ADDRESSING: DiskAddressing = DiskAddressing { disk_id: 0, bucket_size_log2: 20 };
    const DIR_OFFSET: u64 = 0;

    /// Puts the directory at [`DIR_OFFSET`] and overflow regions one after another past it.
    fn placer() -> impl FnMut(&RegionParams) -> Result<PlacedNode, StorageError> {
        let mut directory = placer_at(DIR_OFFSET);
        let mut chains = sequential_placer(1 << 20);
        move |params| if params.kind == BtreeKind::ForwardOverflow { chains(params) } else { directory(params) }
    }

    fn oid(local: u64) -> ObjectId {
        ObjectId::from_parts(0, local)
    }

    fn device(dir: &TempDir) -> Arc<dyn BlockDevice> {
        Arc::new(FileBlockDevice::open(&dir.path().join("forward.img"), 8 << 20).unwrap())
    }

    /// Flush `index`, then compare every entry it holds with those a fresh load reads back.
    fn flush_and_load(index: &mut ForwardIndex) -> usize {
        let dir = TempDir::new().unwrap();
        let device = device(&dir);
        let before = index.entries().unwrap();
        let regions = index.flush_to_region(&device, ADDRESSING, &mut placer()).unwrap();
        let back = ForwardIndex::load_from_region(&device, ADDRESSING, DIR_OFFSET).unwrap();
        assert!(back.changed.is_empty(), "no entry read at load");
        assert_eq!(back.entries().unwrap(), before);
        assert_eq!(index.entries().unwrap(), before, "the flushed index reads the same through its tree");
        regions
    }

    #[test]
    fn the_example_object_encodes_in_64_bytes() {
        // 12 tags within a few thousand of each other, 3 attributes.
        let entry = ForwardEntry {
            tags: [17, 40, 41, 300, 512, 900, 1200, 1800, 2047, 2500, 3100, 3999].map(TagId::new).into(),
            terms: [(1 << 32) + 5, (1 << 32) + 6, (1 << 32) + 4000].into(),
            modified_ns: 1_700_000_000,
            ..ForwardEntry::default()
        };
        let (head, arrays) = encode_arrays(&entry).unwrap();
        assert_eq!(FORWARD_HEAD_SIZE + arrays.len(), 64);
        assert_eq!((head.tag_width, head.other_width), (2, 2));
        assert_eq!(decode_arrays(&head, &arrays).unwrap(), entry);
    }

    #[test]
    fn the_head_has_fixed_bytes() {
        let entry = ForwardEntry {
            tags: [TagId::new(7), TagId::new(9)].into(),
            terms: [(1 << 32) + 1].into(),
            modified_ns: 5,
            ..ForwardEntry::default()
        };
        let (head, arrays) = encode_arrays(&entry).unwrap();
        let mut expected = vec![2, 0, 1, 0, 1, 1, 0, 0, 7, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 5, 0, 0, 0, 0, 0, 0, 0];
        assert_eq!(bytemuck::bytes_of(&head), expected.as_slice());
        expected.clear();
        expected.extend_from_slice(&[0, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(arrays, expected);
    }

    #[test]
    fn entries_round_trip_and_a_3000_term_object_goes_through_overflow() {
        let mut index = ForwardIndex::new();
        index.add_tag(oid(1), TagId::new(3), 10).unwrap();
        index.add_term(oid(1), (1 << 32) + 9, 11).unwrap();
        index.add_tag(oid(2), TagId::new(u32::MAX), 12).unwrap();
        for term in 0..3_000u64 {
            index.add_term(oid(3), (1 << 32) + term * 1_000_003, 13).unwrap();
        }
        for tag in 0..100u32 {
            index.add_tag(oid(3), TagId::new(tag * 40_000), 14).unwrap();
        }
        index.set_order_slot(oid(1), 3, 1 << 20).unwrap();
        index.set_order_slot(oid(1), (1 << 32) + 9, 7).unwrap();
        assert_eq!(flush_and_load(&mut index), 1, "the 3 000-term object spills");
        assert_eq!(index.object_count().unwrap(), 3);
    }

    #[test]
    fn unchanged_chains_survive_flushes_and_rewritten_chains_release_their_regions() {
        let dir = TempDir::new().unwrap();
        let device = device(&dir);
        let mut index = ForwardIndex::new();
        for term in 0..3_000u64 {
            index.add_term(oid(1), (1 << 32) + term * 1_000_003, 1).unwrap();
        }
        index.add_tag(oid(2), TagId::new(5), 1).unwrap();
        let mut place = placer();
        assert_eq!(index.flush_to_region(&device, ADDRESSING, &mut place).unwrap(), 1);
        // Only the small entry changes: no chain is written, and the big one still reads back.
        index.add_tag(oid(2), TagId::new(6), 2).unwrap();
        assert_eq!(index.flush_to_region(&device, ADDRESSING, &mut place).unwrap(), 0);
        assert_eq!(index.run_count(), Some(2));
        let mut index = ForwardIndex::load_from_region(&device, ADDRESSING, DIR_OFFSET).unwrap();
        assert_eq!(index.entry(oid(1)).unwrap().unwrap().terms.len(), 3_000);
        // Each rewrite leaves the committed chain and names a new one; one replaced before the
        // next checkpoint was never reached and is neither.
        for round in 0..5u64 {
            for change in 0..2 {
                index.add_term(oid(1), (1 << 40) + round * 2 + change, 3).unwrap();
                assert_eq!(index.flush_to_region(&device, ADDRESSING, &mut place).unwrap(), 1);
                assert_eq!((index.new_chain_regions().count(), index.left_chain_regions().count()), (1, 1));
            }
            index.checkpoint_committed();
            assert_eq!((index.new_chain_regions().count(), index.left_chain_regions().count()), (0, 0));
        }
        let back = ForwardIndex::load_from_region(&device, ADDRESSING, DIR_OFFSET).unwrap();
        assert_eq!(back.entry(oid(1)).unwrap(), index.entry(oid(1)).unwrap());
        assert_eq!(back.entry(oid(2)).unwrap().unwrap().tags.len(), 2);
        let mut removed = back;
        assert!(removed.remove_object(oid(2)).unwrap().is_some());
        removed.flush_to_region(&device, ADDRESSING, &mut place).unwrap();
        let back = ForwardIndex::load_from_region(&device, ADDRESSING, DIR_OFFSET).unwrap();
        assert_eq!((back.entry(oid(2)).unwrap(), back.object_count().unwrap()), (None, 1), "a removed entry stays removed");
    }

    #[test]
    fn a_chain_the_committed_root_names_is_not_overwritten_before_the_next_checkpoint() {
        let dir = TempDir::new().unwrap();
        let device = device(&dir);
        let mut place = placer();
        let mut flush = |index: &mut ForwardIndex, lsn| {
            index.note_journaled(lsn);
            index.flush_to_region(&device, ADDRESSING, &mut place)
        };
        let committed = || {
            let root = bare_pointer(DIR_OFFSET).unwrap();
            ForwardIndex::load_from_tree(&device, ADDRESSING, &bare_check, &root, 10).unwrap()
        };
        let mut index = ForwardIndex::new();
        for term in 0..3_000u64 {
            index.add_term(oid(1), (1 << 32) + term * 1_000_003, 1).unwrap();
        }
        flush(&mut index, 5).unwrap();
        let entry = index.entry(oid(1)).unwrap().unwrap().into_owned();
        let chain: Vec<_> = index.new_chain_regions().collect();

        // Mounted at a root committed at 10, the chain not read yet: the object goes, and
        // another overflows.
        let mut index = committed();
        index.remove_object(oid(1)).unwrap();
        for term in &entry.terms {
            index.add_term(oid(2), *term, 1).unwrap();
        }
        assert_eq!(flush(&mut index, 11).unwrap(), 1);
        assert_eq!(index.left_chain_regions().collect::<Vec<_>>(), chain);
        assert_eq!(*committed().entry(oid(1)).unwrap().unwrap(), entry, "a crash here reads the committed chain");
    }

    #[test]
    fn an_overflow_spanning_two_regions_reads_back_in_order() {
        let mut index = ForwardIndex::new();
        // 30 000 terms × 8 bytes = 240 000 bytes, beyond one region's 196 608.
        for term in 0..30_000u64 {
            index.add_term(oid(1), (1 << 32) + term * (1 << 33), 1).unwrap();
        }
        assert_eq!(flush_and_load(&mut index), 2);
    }

    #[test]
    fn malformed_entries_are_defined_errors() {
        let entry = ForwardEntry { tags: [TagId::new(1)].into(), ..ForwardEntry::default() };
        let (mut head, arrays) = encode_arrays(&entry).unwrap();
        head.tag_width = 3;
        assert!(matches!(decode_arrays(&head, &arrays), Err(IndexError::CorruptForwardEntry(_))));
        head.tag_width = 1;
        head.tag_count = 2;
        let doubled = [1u8, 1, 0, 0, 0, 0, 0, 0];
        assert!(matches!(decode_arrays(&head, &doubled), Err(IndexError::CorruptForwardEntry("offsets repeat"))));
        head.tag_count = 9;
        assert!(matches!(decode_arrays(&head, &arrays), Err(IndexError::CorruptForwardEntry(_))));
    }

    #[test]
    fn modified_ns_moves_only_on_a_change() {
        let mut index = ForwardIndex::new();
        assert!(index.add_tag(oid(1), TagId::new(1), 10).unwrap());
        assert!(!index.add_tag(oid(1), TagId::new(1), 20).unwrap());
        assert_eq!(index.entry(oid(1)).unwrap().unwrap().modified_ns, 10);
        assert!(index.remove_tag(oid(1), TagId::new(1), 30).unwrap());
        assert_eq!(index.entry(oid(1)).unwrap().unwrap().modified_ns, 30);
    }
}
