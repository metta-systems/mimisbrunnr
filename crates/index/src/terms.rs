//! Term dictionary and term table (INDEX-DESIGN§1.2, INDEX-DESIGN§4.1).
//!
//! Attribute values are interned as terms: the dictionary, keyed by
//! `(kind, key, parent, NormalisedValue, term_id, snapshot)`, holds each
//! term's statistics and postings; the term table, keyed by `term_id`, holds
//! its full value. Equality, range and prefix queries are dictionary lookups
//! and scans (INDEX-DESIGN§4.2).

use std::{collections::BTreeMap, ops::Bound};

use {
    bytemuck::{Pod, Zeroable},
    mimisbrunnr_storage::{
        BlockDevice, BtreeKind, StorageError,
        region::{FieldKind, Region, RegionKey, RegionParams, RunEntry},
    },
    mimisbrunnr_types::{
        ObjectId, TagId, Value,
        cbor::{CborReader, CborWriter},
    },
    roaring::{RoaringBitmap, RoaringTreemap},
    static_assertions::const_assert_eq,
};

use crate::{error::IndexError, normalised_value::NormalisedValue};

/// The first `TermId` the counter hands out; tags keep their `TagId`s below it.
pub const FIRST_ALLOCATED_TERM_ID: u64 = 1 << 32;

/// Term kinds (INDEX-DESIGN§1.2).
pub const TERM_KIND_TAG: u8 = 0;
pub const TERM_KIND_ATTR: u8 = 1;
pub const TERM_KIND_RELATION: u8 = 2;
pub const TERM_KIND_NGRAM: u8 = 3;
pub const TERM_KIND_ROLLUP: u8 = 4;

/// Objects a dictionary entry holds inline before its postings move out.
pub const INLINE_POSTINGS_MAX: usize = 4;

pub const DICT_FLAG_EXACT: u8 = 1 << 0;
pub const DICT_FLAG_INLINE: u8 = 1 << 1;
pub const DICT_FLAG_TERM_SET: u8 = 1 << 2;
pub const DICT_FLAG_HAS_ROLLUP: u8 = 1 << 3;
pub const DICT_FLAG_WHITEOUT: u8 = 1 << 7;

/// Size of [`DictEntry`].
pub const DICT_ENTRY_SIZE: usize = 56;

/// A term dictionary value (INDEX-DESIGN§4.1).
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable, Debug, Default, PartialEq, Eq)]
pub struct DictEntry {
    pub cardinality: u64,     //  [0..8]
    pub last_modify_lsn: u64, //  [8..16]
    pub generation: u32,      // [16..20]
    pub flags: u8,            // [20..21]
    pub inline_count: u8,     // [21..22]
    pub _pad: u16,            // [22..24]
    pub inline: [u64; 4],     // [24..56]
}

const_assert_eq!(core::mem::size_of::<DictEntry>(), DICT_ENTRY_SIZE);
const_assert_eq!(core::mem::offset_of!(DictEntry, last_modify_lsn), 8);
const_assert_eq!(core::mem::offset_of!(DictEntry, generation), 16);
const_assert_eq!(core::mem::offset_of!(DictEntry, flags), 20);
const_assert_eq!(core::mem::offset_of!(DictEntry, inline_count), 21);
const_assert_eq!(core::mem::offset_of!(DictEntry, inline), 24);

/// Size of [`TermRecordHead`].
pub const TERM_RECORD_HEAD_SIZE: usize = 8;

/// The value lives in a data-bucket extent named by a `BlobRef`.
pub const TERM_FLAG_OUT_OF_LINE: u8 = 1 << 0;

/// Head of a term table record (INDEX-DESIGN§4.1), followed by the value.
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable, Debug, Default, PartialEq, Eq)]
pub struct TermRecordHead {
    pub kind: u8,  // [0..1]
    pub flags: u8, // [1..2]
    pub _pad: u16, // [2..4]
    pub key: u32,  // [4..8]
}

const_assert_eq!(core::mem::size_of::<TermRecordHead>(), TERM_RECORD_HEAD_SIZE);
const_assert_eq!(core::mem::offset_of!(TermRecordHead, key), 4);

/// Term dictionary key (INDEX-DESIGN§4.1). Declaration order is key order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct DictKey {
    pub kind: u8,
    pub key: u32,
    pub parent: u64,
    pub value: NormalisedValue,
    pub term_id: u64,
    pub snapshot: u32,
}

impl DictKey {
    fn attr(key: TagId, value: NormalisedValue, term_id: u64) -> Self {
        Self { kind: TERM_KIND_ATTR, key: key.raw(), parent: 0, value, term_id, snapshot: 0 }
    }
}

impl RegionKey for DictKey {
    const FIELDS: &'static [FieldKind] = &[
        FieldKind::Unsigned,
        FieldKind::Unsigned,
        FieldKind::Unsigned,
        FieldKind::BigEndianBytes,
        FieldKind::BigEndianBytes,
        FieldKind::Unsigned,
        FieldKind::Unsigned,
    ];

    fn field_values(&self, out: &mut [u64]) {
        let (high_half, low_half) = self.value.0.split_at(8);
        out[0] = u64::from(self.kind);
        out[1] = u64::from(self.key);
        out[2] = self.parent;
        out[3] = u64::from_be_bytes(high_half.try_into().expect("8-byte half"));
        out[4] = u64::from_be_bytes(low_half.try_into().expect("8-byte half"));
        out[5] = self.term_id;
        out[6] = u64::from(self.snapshot);
    }

    fn from_field_values(fields: &[u64]) -> Result<Self, StorageError> {
        let out_of_range = |_| StorageError::RegionCorrupt("term dictionary key field out of range");
        let mut value = NormalisedValue::default();
        value.0[..8].copy_from_slice(&fields[3].to_be_bytes());
        value.0[8..].copy_from_slice(&fields[4].to_be_bytes());
        Ok(Self {
            kind: u8::try_from(fields[0]).map_err(out_of_range)?,
            key: u32::try_from(fields[1]).map_err(out_of_range)?,
            parent: fields[2],
            value,
            term_id: fields[5],
            snapshot: u32::try_from(fields[6]).map_err(out_of_range)?,
        })
    }
}

/// One attribute term's postings and statistics.
#[derive(Debug, Clone, Default, PartialEq)]
struct TermPostings {
    objects: RoaringTreemap,
    generation: u32,
}

/// An attribute term's identity: its key and full value.
#[derive(Debug, Clone, PartialEq)]
struct AttrTerm {
    key: TagId,
    value: Value,
}

/// The term dictionary and term table of attribute terms.
#[derive(Debug, Clone, PartialEq)]
pub struct TermIndex {
    dictionary: BTreeMap<DictKey, TermPostings>,
    table: BTreeMap<u64, AttrTerm>,
    next_term_id: u64,
}

impl Default for TermIndex {
    fn default() -> Self {
        Self::new()
    }
}

impl TermIndex {
    /// An empty index whose counter starts at [`FIRST_ALLOCATED_TERM_ID`].
    pub fn new() -> Self {
        Self { dictionary: BTreeMap::new(), table: BTreeMap::new(), next_term_id: FIRST_ALLOCATED_TERM_ID }
    }

    /// The next `TermId` interning will hand out.
    pub fn next_term_id(&self) -> u64 {
        self.next_term_id
    }

    /// Restore the counter from a checkpoint; never below the first id.
    pub fn set_next_term_id(&mut self, next_term_id: u64) {
        self.next_term_id = next_term_id.max(FIRST_ALLOCATED_TERM_ID);
    }

    /// Number of attribute terms.
    pub fn term_count(&self) -> usize {
        self.table.len()
    }

    /// The `TermId` of `(key, value)`, if interned.
    pub fn term_id_of(&self, key: TagId, value: &Value) -> Option<u64> {
        let (normalised, _) = NormalisedValue::of(value);
        let start = DictKey::attr(key, normalised, 0);
        let end = DictKey::attr(key, normalised, u64::MAX);
        // Full values are compared even for exact entries: a key may hold
        // values of several types whose encodings coincide (`Int(5)`, `Timestamp(5)`).
        self.dictionary
            .range(start..=end)
            .map(|(dict_key, _)| dict_key.term_id)
            .find(|term_id| self.table.get(term_id).is_some_and(|term| term.value == *value))
    }

    /// The key and value of attribute term `term_id`.
    pub fn term(&self, term_id: u64) -> Option<(TagId, &Value)> {
        self.table.get(&term_id).map(|term| (term.key, &term.value))
    }

    /// The `TermId` of `(key, value)`, allocating one on first sight.
    pub fn intern(&mut self, key: TagId, value: &Value) -> Result<u64, IndexError> {
        if let Value::Float(number) = value
            && number.is_nan()
        {
            return Err(IndexError::NanValue);
        }
        if let Some(term_id) = self.term_id_of(key, value) {
            return Ok(term_id);
        }
        let term_id = self.next_term_id;
        self.next_term_id += 1;
        let value = match value {
            Value::Float(number) if *number == 0.0 => Value::Float(0.0),
            other => other.clone(),
        };
        let (normalised, _) = NormalisedValue::of(&value);
        self.dictionary.insert(DictKey::attr(key, normalised, term_id), TermPostings::default());
        self.table.insert(term_id, AttrTerm { key, value });
        Ok(term_id)
    }

    fn postings_mut(&mut self, term_id: u64) -> Option<&mut TermPostings> {
        let term = self.table.get(&term_id)?;
        let (normalised, _) = NormalisedValue::of(&term.value);
        self.dictionary.get_mut(&DictKey::attr(term.key, normalised, term_id))
    }

    /// Add `object` to the postings of `term_id`. Returns whether it was new.
    pub fn add_posting(&mut self, term_id: u64, object: ObjectId) -> Result<bool, IndexError> {
        let postings = self.postings_mut(term_id).ok_or(IndexError::UnknownTerm(term_id))?;
        let added = postings.objects.insert(object.to_u64());
        if added {
            postings.generation = postings.generation.wrapping_add(1);
        }
        Ok(added)
    }

    /// Remove `object` from the postings of `term_id`. Returns whether it was there.
    /// The term stays until reclamation (INDEX-DESIGN§1.2).
    pub fn remove_posting(&mut self, term_id: u64, object: ObjectId) -> bool {
        let Some(postings) = self.postings_mut(term_id) else {
            return false;
        };
        let removed = postings.objects.remove(object.to_u64());
        if removed {
            postings.generation = postings.generation.wrapping_add(1);
        }
        removed
    }

    /// Objects asserting `(key, value)`, as the low 32 bits of their ids.
    pub fn lookup(&self, key: TagId, value: &Value) -> RoaringBitmap {
        let mut result = RoaringBitmap::new();
        if let Some(term_id) = self.term_id_of(key, value)
            && let Some(term) = self.table.get(&term_id)
        {
            let (normalised, _) = NormalisedValue::of(&term.value);
            if let Some(postings) = self.dictionary.get(&DictKey::attr(key, normalised, term_id)) {
                add_low_ids(&mut result, &postings.objects);
            }
        }
        result
    }

    /// Objects whose `key` value lies within the bounds, as low 32-bit ids.
    /// Values of another type than a bound's never match.
    pub fn range(&self, key: TagId, lower: Bound<&Value>, upper: Bound<&Value>) -> RoaringBitmap {
        let floor = match lower {
            Bound::Included(value) | Bound::Excluded(value) => NormalisedValue::of(value).0.prefix_floor(),
            Bound::Unbounded => NormalisedValue([0; 16]),
        };
        let ceiling = match upper {
            Bound::Included(value) | Bound::Excluded(value) => NormalisedValue::of(value).0.prefix_ceiling(),
            Bound::Unbounded => NormalisedValue([0xFF; 16]),
        };
        self.union_where(key, floor, ceiling, |value| {
            let above = match lower {
                Bound::Included(bound) => value.partial_cmp(bound).is_some_and(|order| order.is_ge()),
                Bound::Excluded(bound) => value.partial_cmp(bound).is_some_and(|order| order.is_gt()),
                Bound::Unbounded => true,
            };
            let below = match upper {
                Bound::Included(bound) => value.partial_cmp(bound).is_some_and(|order| order.is_le()),
                Bound::Excluded(bound) => value.partial_cmp(bound).is_some_and(|order| order.is_lt()),
                Bound::Unbounded => true,
            };
            above && below
        })
    }

    /// Objects whose `key` holds a text starting with `prefix`, as low 32-bit ids.
    pub fn prefix(&self, key: TagId, prefix: &str) -> RoaringBitmap {
        let (floor, ceiling) = NormalisedValue::text_prefix_bounds(prefix);
        self.union_where(key, floor, ceiling, |value| {
            matches!(value, Value::Text(text) if text.starts_with(prefix))
        })
    }

    /// Union of the postings of `key`'s terms whose encodings lie in
    /// `floor..=ceiling` and whose full values pass `matches`.
    fn union_where(
        &self,
        key: TagId,
        floor: NormalisedValue,
        ceiling: NormalisedValue,
        matches: impl Fn(&Value) -> bool,
    ) -> RoaringBitmap {
        let mut result = RoaringBitmap::new();
        if floor > ceiling {
            return result;
        }
        let start = DictKey::attr(key, floor, 0);
        let end = DictKey::attr(key, ceiling, u64::MAX);
        for (dict_key, postings) in self.dictionary.range(start..=end) {
            if self.table.get(&dict_key.term_id).is_some_and(|term| matches(&term.value)) {
                add_low_ids(&mut result, &postings.objects);
            }
        }
        result
    }

    /// The values `key` takes, in dictionary order, with their cardinalities.
    pub fn values_of(&self, key: TagId) -> impl Iterator<Item = (&Value, u64)> {
        let start = DictKey::attr(key, NormalisedValue([0; 16]), 0);
        let end = DictKey::attr(key, NormalisedValue([0xFF; 16]), u64::MAX);
        self.dictionary.range(start..=end).filter_map(|(dict_key, postings)| {
            self.table.get(&dict_key.term_id).map(|term| (&term.value, postings.objects.len()))
        })
    }

    // ---------- Persistence ----------

    /// Write the dictionary and the table as the regions at `dictionary_offset`
    /// and `table_offset`, replacing what was there. The counter is the
    /// caller's to persist.
    pub fn flush_to_regions<D: BlockDevice>(
        &self,
        device: &D,
        dictionary_offset: u64,
        table_offset: u64,
    ) -> Result<(), IndexError> {
        let mut dictionary_values = Vec::with_capacity(self.dictionary.len());
        for (dict_key, postings) in &self.dictionary {
            let term = self.table.get(&dict_key.term_id).ok_or(IndexError::UnknownTerm(dict_key.term_id))?;
            dictionary_values.push((*dict_key, encode_dict_entry(&term.value, postings)?));
        }
        let entries: Vec<(DictKey, RunEntry<'_>)> =
            dictionary_values.iter().map(|(key, bytes)| (*key, RunEntry::Value(bytes))).collect();
        let mut region = Region::create_in_place(device, dictionary_offset, region_params(BtreeKind::TermDictionary), &[])?;
        region.append_entries(device, 0, &entries)?;

        let mut table_values = Vec::with_capacity(self.table.len());
        for (term_id, term) in &self.table {
            table_values.push((*term_id, encode_term_record(term)?));
        }
        let entries: Vec<(u64, RunEntry<'_>)> =
            table_values.iter().map(|(key, bytes)| (*key, RunEntry::Value(bytes))).collect();
        let mut region = Region::create_in_place(device, table_offset, region_params(BtreeKind::TermTable), &[])?;
        region.append_entries(device, 0, &entries)?;
        Ok(())
    }

    /// Read the regions written by [`Self::flush_to_regions`] and restore the
    /// counter to `next_term_id`. Never-written regions are empty.
    pub fn load_from_regions<D: BlockDevice>(
        device: &D,
        dictionary_offset: u64,
        table_offset: u64,
        next_term_id: u64,
    ) -> Result<Self, IndexError> {
        let mut index = Self::new();
        index.set_next_term_id(next_term_id);
        if region_is_blank(device, table_offset)? {
            return Ok(index);
        }
        let table = Region::open(device, table_offset, BtreeKind::TermTable)?;
        for (term_id, bytes) in table.entries::<D, u64>(device)? {
            if term_id >= index.next_term_id {
                return Err(IndexError::TermIdAboveCounter { term_id, next_term_id: index.next_term_id });
            }
            index.table.insert(term_id, decode_term_record(&bytes)?);
        }
        let dictionary = Region::open(device, dictionary_offset, BtreeKind::TermDictionary)?;
        for (dict_key, bytes) in dictionary.entries::<D, DictKey>(device)? {
            if !index.table.contains_key(&dict_key.term_id) {
                return Err(IndexError::UnknownTerm(dict_key.term_id));
            }
            index.dictionary.insert(dict_key, decode_dict_entry(&bytes)?);
        }
        Ok(index)
    }
}

fn add_low_ids(result: &mut RoaringBitmap, objects: &RoaringTreemap) {
    // TODO(INDEX16): query results carry full 64-bit ids.
    result.extend(objects.iter().map(|id| id as u32));
}

fn region_params(kind: BtreeKind) -> RegionParams {
    RegionParams { kind, level: 0, region_size_log2: 18, node_seq: 0, created_lsn: 0 }
}

fn region_is_blank<D: BlockDevice>(device: &D, offset: u64) -> Result<bool, IndexError> {
    let mut probe = [0u8; 8];
    device.read_at(offset, &mut probe)?;
    Ok(probe.iter().all(|&byte| byte == 0))
}

/// A `DictEntry`, followed — when its postings are not inline — by them in
/// roaring treemap form.
fn encode_dict_entry(value: &Value, postings: &TermPostings) -> Result<Vec<u8>, IndexError> {
    let (_, exact) = NormalisedValue::of(value);
    let mut entry = DictEntry {
        cardinality: postings.objects.len(),
        // TODO(INDEX17): the LSN of the last change, which reclamation reads.
        last_modify_lsn: 0,
        generation: postings.generation,
        flags: if exact { DICT_FLAG_EXACT } else { 0 },
        ..DictEntry::default()
    };
    let inline = postings.objects.len() as usize <= INLINE_POSTINGS_MAX;
    if inline {
        entry.flags |= DICT_FLAG_INLINE;
        entry.inline_count = postings.objects.len() as u8;
        for (slot, id) in entry.inline.iter_mut().zip(postings.objects.iter()) {
            *slot = id;
        }
    }
    let mut bytes = bytemuck::bytes_of(&entry).to_vec();
    if !inline {
        // TODO(INDEX13): postings move to the postings tree.
        postings.objects.serialize_into(&mut bytes).map_err(|error| IndexError::Roaring(error.to_string()))?;
    }
    Ok(bytes)
}

fn decode_dict_entry(bytes: &[u8]) -> Result<TermPostings, IndexError> {
    if bytes.len() < DICT_ENTRY_SIZE {
        return Err(IndexError::BufferTooSmall { need: DICT_ENTRY_SIZE, have: bytes.len() });
    }
    let entry: DictEntry = bytemuck::pod_read_unaligned(&bytes[..DICT_ENTRY_SIZE]);
    let objects = if entry.flags & DICT_FLAG_INLINE != 0 {
        let count = usize::from(entry.inline_count);
        if count > INLINE_POSTINGS_MAX {
            return Err(IndexError::CorruptDictEntry("inline count above four"));
        }
        entry.inline[..count].iter().copied().collect()
    } else {
        RoaringTreemap::deserialize_from(&bytes[DICT_ENTRY_SIZE..])
            .map_err(|error| IndexError::Roaring(error.to_string()))?
    };
    if objects.len() != entry.cardinality {
        return Err(IndexError::CorruptDictEntry("cardinality disagrees with postings"));
    }
    Ok(TermPostings { objects, generation: entry.generation })
}

/// The head, then the value's INDEX-DESIGN§1.1 encoding padded to 8 bytes.
fn encode_term_record(term: &AttrTerm) -> Result<Vec<u8>, IndexError> {
    let head = TermRecordHead { kind: TERM_KIND_ATTR, flags: 0, _pad: 0, key: term.key.raw() };
    let mut writer = CborWriter::new();
    term.value.encode(&mut writer)?;
    // TODO(BLOB1): values over 96 bytes go out of line (TERM_FLAG_OUT_OF_LINE).
    let mut bytes = bytemuck::bytes_of(&head).to_vec();
    bytes.extend_from_slice(&writer.into_bytes());
    bytes.resize(bytes.len().next_multiple_of(8), 0);
    Ok(bytes)
}

fn decode_term_record(bytes: &[u8]) -> Result<AttrTerm, IndexError> {
    if bytes.len() < TERM_RECORD_HEAD_SIZE {
        return Err(IndexError::BufferTooSmall { need: TERM_RECORD_HEAD_SIZE, have: bytes.len() });
    }
    let head: TermRecordHead = bytemuck::pod_read_unaligned(&bytes[..TERM_RECORD_HEAD_SIZE]);
    if head.kind != TERM_KIND_ATTR || head.flags != 0 {
        return Err(IndexError::CorruptTermRecord("not an inline attribute term"));
    }
    let mut reader = CborReader::new(&bytes[TERM_RECORD_HEAD_SIZE..]);
    let value = Value::decode(&mut reader)?;
    Ok(AttrTerm { key: TagId::new(head.key), value })
}

#[cfg(test)]
mod tests {
    use mimisbrunnr_storage::FileBlockDevice;
    use tempfile::TempDir;

    use super::*;

    const KEY: TagId = TagId::new(7);
    const TABLE_OFFSET: u64 = 256 * 1024;

    fn object(local: u64) -> ObjectId {
        ObjectId::from_parts(0, local)
    }

    fn device(dir: &TempDir) -> FileBlockDevice {
        FileBlockDevice::open(&dir.path().join("terms.img"), 512 * 1024).unwrap()
    }

    fn set(index: &mut TermIndex, key: TagId, value: Value, local: u64) -> u64 {
        let term_id = index.intern(key, &value).unwrap();
        index.add_posting(term_id, object(local)).unwrap();
        term_id
    }

    fn locals(bitmap: RoaringBitmap) -> Vec<u32> {
        bitmap.iter().collect()
    }

    #[test]
    fn layouts_match_the_spec() {
        let entry = DictEntry {
            cardinality: 2,
            last_modify_lsn: 3,
            generation: 4,
            flags: DICT_FLAG_EXACT | DICT_FLAG_INLINE,
            inline_count: 2,
            _pad: 0,
            inline: [10, 11, 0, 0],
        };
        let bytes = bytemuck::bytes_of(&entry);
        assert_eq!(bytes[0], 2);
        assert_eq!(bytes[8], 3);
        assert_eq!(bytes[16], 4);
        assert_eq!(bytes[20], 0b11);
        assert_eq!(bytes[21], 2);
        assert_eq!(bytes[24], 10);
        assert_eq!(bytes[32], 11);

        let record = encode_term_record(&AttrTerm { key: KEY, value: Value::Int(42) }).unwrap();
        assert_eq!(record, [1, 0, 0, 0, 7, 0, 0, 0, 0x82, 0x01, 0x18, 0x2a, 0, 0, 0, 0]);
    }

    #[test]
    fn equality_lookups_find_every_value_type() {
        let mut index = TermIndex::new();
        let values = [
            Value::Text("Aphex".into()),
            Value::Int(-42),
            Value::Float(2.5),
            Value::Timestamp(1_700_000_000),
            Value::Blob(vec![1, 2, 3]),
        ];
        for (local, value) in values.iter().enumerate() {
            set(&mut index, KEY, value.clone(), local as u64 + 1);
        }
        for (local, value) in values.iter().enumerate() {
            assert_eq!(locals(index.lookup(KEY, value)), [local as u32 + 1], "{value:?}");
        }
        assert!(index.lookup(KEY, &Value::Int(42)).is_empty());
        assert!(index.lookup(TagId::new(8), &Value::Int(-42)).is_empty());
    }

    #[test]
    fn long_texts_sharing_fourteen_bytes_are_distinct_terms() {
        let mut index = TermIndex::new();
        let first = Value::Text("abcdefghijklmn-first".into());
        let second = Value::Text("abcdefghijklmn-second".into());
        let first_id = set(&mut index, KEY, first.clone(), 1);
        let second_id = set(&mut index, KEY, second.clone(), 2);
        assert_ne!(first_id, second_id);
        assert_eq!(locals(index.lookup(KEY, &first)), [1]);
        assert_eq!(locals(index.lookup(KEY, &second)), [2]);
    }

    #[test]
    fn values_of_one_encoding_but_different_types_are_distinct_terms() {
        let mut index = TermIndex::new();
        let int_id = set(&mut index, KEY, Value::Int(5), 1);
        let timestamp_id = set(&mut index, KEY, Value::Timestamp(5), 2);
        assert_ne!(int_id, timestamp_id);
        assert_eq!(locals(index.lookup(KEY, &Value::Timestamp(5))), [2]);
    }

    #[test]
    fn term_ids_count_up_from_two_to_the_thirty_two_and_interning_is_idempotent() {
        let mut index = TermIndex::new();
        assert_eq!(index.intern(KEY, &Value::Int(1)).unwrap(), FIRST_ALLOCATED_TERM_ID);
        assert_eq!(index.intern(KEY, &Value::Int(2)).unwrap(), FIRST_ALLOCATED_TERM_ID + 1);
        assert_eq!(index.intern(KEY, &Value::Int(1)).unwrap(), FIRST_ALLOCATED_TERM_ID);
        assert_eq!(index.intern(KEY, &Value::Float(-0.0)).unwrap(), index.intern(KEY, &Value::Float(0.0)).unwrap());
        assert!(matches!(index.intern(KEY, &Value::Float(f64::NAN)), Err(IndexError::NanValue)));
    }

    #[test]
    fn ranges_and_prefixes_match_a_full_scan() {
        let mut index = TermIndex::new();
        let ints = [-10i64, -1, 0, 3, 7, 100];
        for (local, number) in ints.iter().enumerate() {
            set(&mut index, KEY, Value::Int(*number), local as u64);
        }
        let floats = [-2.5f64, 0.0, 1.5, 9.25];
        for (offset, number) in floats.iter().enumerate() {
            set(&mut index, KEY, Value::Float(*number), 100 + offset as u64);
        }
        let stamps = [10i64, 20, 30];
        for (offset, stamp) in stamps.iter().enumerate() {
            set(&mut index, KEY, Value::Timestamp(*stamp), 200 + offset as u64);
        }
        let texts = [
            "apple", "apricot", "banana", "abcdefghijklmnZ", "abcdefghijklmnAA", "abcdefghijklmnBBBB",
            "abcdefghijklmn",
        ];
        for (offset, text) in texts.iter().enumerate() {
            set(&mut index, KEY, Value::Text((*text).into()), 300 + offset as u64);
        }
        let everything: Vec<(Value, u32)> = index
            .table
            .iter()
            .map(|(term_id, term)| {
                let postings = index.postings_of(*term_id);
                (term.value.clone(), postings[0])
            })
            .collect();
        let scan = |predicate: &dyn Fn(&Value) -> bool| -> Vec<u32> {
            let mut out: Vec<u32> =
                everything.iter().filter(|(value, _)| predicate(value)).map(|(_, local)| *local).collect();
            out.sort();
            out
        };
        let bounds = [
            Value::Int(0),
            Value::Int(7),
            Value::Float(0.0),
            Value::Timestamp(20),
            Value::Text("apricot".into()),
            Value::Text("abcdefghijklmnB".into()),
            Value::Text("abcdefghijklmn".into()),
        ];
        for low in &bounds {
            for high in bounds.iter().filter(|high| high.partial_cmp(&low).is_some()) {
                let got = locals(index.range(KEY, Bound::Included(low), Bound::Excluded(high)));
                let expected = scan(&|value| {
                    value.partial_cmp(low).is_some_and(|order| order.is_ge())
                        && value.partial_cmp(high).is_some_and(|order| order.is_lt())
                });
                assert_eq!(got, expected, "{low:?}..{high:?}");
            }
            let got = locals(index.range(KEY, Bound::Excluded(low), Bound::Unbounded));
            let expected = scan(&|value| value.partial_cmp(low).is_some_and(|order| order.is_gt()));
            assert_eq!(got, expected, "> {low:?}");
            let got = locals(index.range(KEY, Bound::Unbounded, Bound::Included(low)));
            let expected = scan(&|value| value.partial_cmp(low).is_some_and(|order| order.is_le()));
            assert_eq!(got, expected, "<= {low:?}");
        }
        for prefix in ["ap", "a", "abcdefghijklmn", "abcdefghijklmnB", "", "z"] {
            let got = locals(index.prefix(KEY, prefix));
            let expected = scan(&|value| matches!(value, Value::Text(text) if text.starts_with(prefix)));
            assert_eq!(got, expected, "prefix {prefix:?}");
        }
    }

    impl TermIndex {
        fn postings_of(&self, term_id: u64) -> Vec<u32> {
            let (key, value) = self.term(term_id).unwrap();
            locals(self.lookup(key, value))
        }
    }

    #[test]
    fn regions_round_trip_with_inline_and_out_of_line_postings() {
        let dir = TempDir::new().unwrap();
        let device = device(&dir);
        let mut index = TermIndex::new();
        set(&mut index, KEY, Value::Text("few".into()), 1);
        let many = index.intern(KEY, &Value::Text("many".into())).unwrap();
        for local in 0..20 {
            index.add_posting(many, ObjectId::from_parts(local % 2, (1 << 40) + local as u64)).unwrap();
        }
        set(&mut index, KEY, Value::Blob(vec![9; 200]), 3);
        index.intern(KEY, &Value::Int(0)).unwrap();
        index.flush_to_regions(&device, 0, TABLE_OFFSET).unwrap();

        let back = TermIndex::load_from_regions(&device, 0, TABLE_OFFSET, index.next_term_id()).unwrap();
        assert_eq!(back, index);
    }

    #[test]
    fn blank_regions_load_empty_and_the_counter_never_drops_below_the_first_id() {
        let dir = TempDir::new().unwrap();
        let device = device(&dir);
        let index = TermIndex::load_from_regions(&device, 0, TABLE_OFFSET, 0).unwrap();
        assert_eq!(index, TermIndex::new());
    }

    #[test]
    fn a_term_at_or_above_the_restored_counter_is_corruption() {
        let dir = TempDir::new().unwrap();
        let device = device(&dir);
        let mut index = TermIndex::new();
        set(&mut index, KEY, Value::Int(1), 1);
        index.flush_to_regions(&device, 0, TABLE_OFFSET).unwrap();
        assert!(matches!(
            TermIndex::load_from_regions(&device, 0, TABLE_OFFSET, FIRST_ALLOCATED_TERM_ID),
            Err(IndexError::TermIdAboveCounter { .. })
        ));
    }

    #[test]
    fn removing_the_last_posting_keeps_the_term_and_its_id() {
        let mut index = TermIndex::new();
        let term_id = set(&mut index, KEY, Value::Int(1), 1);
        assert!(index.remove_posting(term_id, object(1)));
        assert!(index.lookup(KEY, &Value::Int(1)).is_empty());
        assert_eq!(index.intern(KEY, &Value::Int(1)).unwrap(), term_id);
        assert_eq!(index.intern(KEY, &Value::Int(2)).unwrap(), term_id + 1);
    }
}
