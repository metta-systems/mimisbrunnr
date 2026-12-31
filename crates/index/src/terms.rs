//! Term dictionary and term table (INDEX-DESIGN§1.2, INDEX-DESIGN§4.1).
//!
//! Attribute values are interned as terms: the dictionary, keyed by
//! `(kind, key, parent, NormalisedValue, term_id, snapshot)`, holds each
//! term's statistics and postings; the term table, keyed by `term_id`, holds
//! its full value. Equality, range and prefix queries are dictionary lookups
//! and scans (INDEX-DESIGN§4.2).
//!
//! Both trees and the postings tree stay on the device and are read through it
//! (ENGINE-DESIGN§2.1); the index holds only what changed since the last flush.

use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    ops::Bound,
    sync::Arc,
};

use {
    bytemuck::{Pod, Zeroable},
    mimisbrunnr_storage::{
        BlockDevice, BtreeKind, JournalPin, NodePtr, StorageError, TreeRegions,
        region::{FieldKind, Placer, RefCheck, RegionKey, RegionParams},
    },
    mimisbrunnr_types::{
        KeyOptions, ObjectId, TagId, Value,
        cbor::{CborReader, CborWriter},
    },
    roaring::RoaringTreemap,
    static_assertions::const_assert_eq,
};

use crate::{
    error::IndexError,
    live_tree::LiveTree,
    normalised_value::NormalisedValue,
    postings::{PostingsKey, containers_of, tree_members},
};

/// The first `TermId` the counter hands out; tags keep their `TagId`s below it.
pub const FIRST_ALLOCATED_TERM_ID: u64 = 1 << 32;

/// The term table key holding the counter (`next_term_id`) the table was flushed with,
/// 8 bytes little-endian (INDEX-DESIGN§1.2): never a term id.
pub const TERM_COUNTER_KEY: u64 = u64::MAX;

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

/// A hierarchy node: the record holds its parent, then its component (INDEX-DESIGN§4.1).
pub const TERM_FLAG_PATH_NODE: u8 = 1 << 1;

/// Distinct node terms below a hierarchy node past which it keeps a roll-up term, by default
/// (INDEX-DESIGN§4.2); the pool sets its own ([`TermIndex::set_rollup_threshold`]).
pub const ROLLUP_THRESHOLD: u64 = 64;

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
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DictKey {
    pub kind: u8,
    pub key: u32,
    pub parent: u64,
    pub value: NormalisedValue,
    pub term_id: u64,
    pub snapshot: u32,
}

impl DictKey {
    /// A tag term: `key` and `term_id` are the tag, the value zero.
    fn tag(tag: TagId) -> Self {
        Self {
            kind: TERM_KIND_TAG,
            key: tag.raw(),
            parent: 0,
            value: NormalisedValue::default(),
            term_id: u64::from(tag.raw()),
            snapshot: 0,
        }
    }

    /// A relation term: the target's id big-endian in the value's first 8 bytes.
    fn relation(predicate: TagId, target: ObjectId, term_id: u64) -> Self {
        let mut value = NormalisedValue::default();
        value.0[..8].copy_from_slice(&target.to_u64().to_be_bytes());
        Self { kind: TERM_KIND_RELATION, key: predicate.raw(), parent: 0, value, term_id, snapshot: 0 }
    }

    /// An attribute term; `parent` is the parent node of a hierarchy node, else 0.
    fn attr(key: TagId, parent: u64, value: NormalisedValue, term_id: u64) -> Self {
        Self { kind: TERM_KIND_ATTR, key: key.raw(), parent, value, term_id, snapshot: 0 }
    }

    /// The roll-up term of hierarchy node `node`.
    fn rollup(key: TagId, node: u64, term_id: u64) -> Self {
        Self { kind: TERM_KIND_ROLLUP, key: key.raw(), parent: node, value: NormalisedValue::default(), term_id, snapshot: 0 }
    }

    /// The n-gram term of `gram` (its bytes, zero-padded) on `key`.
    fn ngram(key: TagId, gram: NormalisedValue, term_id: u64) -> Self {
        Self { kind: TERM_KIND_NGRAM, key: key.raw(), parent: 0, value: gram, term_id, snapshot: 0 }
    }
}

/// `gram` (at most 14 bytes) zero-padded to a dictionary value.
fn gram_value(gram: &[u8]) -> NormalisedValue {
    let mut value = NormalisedValue::default();
    value.0[..gram.len()].copy_from_slice(gram);
    value
}

/// The distinct `length`-byte windows of `text`, in order of first appearance.
fn grams(text: &str, length: u8) -> Vec<&[u8]> {
    let mut seen = std::collections::BTreeSet::new();
    text.as_bytes().windows(usize::from(length)).filter(|gram| seen.insert(*gram)).collect()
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

/// One term's postings and statistics.
#[derive(Debug, Clone, PartialEq)]
struct TermPostings {
    /// The members, held while inline or changed since the last flush; `None` while the
    /// postings tree alone holds them, read through the device on demand.
    objects: Option<RoaringTreemap>,
    cardinality: u64,
    generation: u32,
    /// Postings live in the dictionary entry, not the postings tree: from
    /// creation until the fifth object, and again once back down to two.
    inline: bool,
    /// The entry's `DICT_FLAG_EXACT`, `DICT_FLAG_TERM_SET` and `DICT_FLAG_HAS_ROLLUP`.
    flags: u8,
    /// The windows the postings tree held for this term when `objects` was read from it.
    tree_highs: BTreeSet<u64>,
    /// The windows changed since `objects` was read or created.
    changed_highs: BTreeSet<u64>,
}

impl TermPostings {
    /// A new term's empty postings, its entry carrying `flags`.
    fn new(flags: u8) -> Self {
        Self {
            objects: Some(RoaringTreemap::new()),
            cardinality: 0,
            generation: 0,
            inline: true,
            flags,
            tree_highs: BTreeSet::new(),
            changed_highs: BTreeSet::new(),
        }
    }

    fn add(&mut self, object: ObjectId) -> bool {
        self.add_id(object.to_u64())
    }

    /// Add a member by raw id: an `ObjectId`, or a `TermId` in a term set. The members
    /// must be held ([`TermIndex::held`]).
    fn add_id(&mut self, id: u64) -> bool {
        let objects = self.objects.as_mut().expect("members held before a change");
        let added = objects.insert(id);
        if added {
            self.cardinality = objects.len();
            self.generation = self.generation.wrapping_add(1);
            self.changed_highs.insert(id >> 16);
            if self.cardinality > INLINE_POSTINGS_MAX as u64 {
                self.inline = false;
            }
        }
        added
    }

    fn remove(&mut self, object: ObjectId) -> bool {
        self.remove_id(object.to_u64())
    }

    fn remove_id(&mut self, id: u64) -> bool {
        let objects = self.objects.as_mut().expect("members held before a change");
        let removed = objects.remove(id);
        if removed {
            self.cardinality = objects.len();
            self.generation = self.generation.wrapping_add(1);
            self.changed_highs.insert(id >> 16);
            if self.cardinality <= DEMOTE_AT {
                self.inline = true;
            }
        }
        removed
    }

    /// The postings-tree entries that bring the tree up to date with the members: every
    /// window of a term newly in the tree, the changed windows of one already there, a
    /// whiteout for each window the tree holds and the term no longer fills — all of them
    /// once the term is inline again. Nothing when the members were not read.
    fn tree_changes(&self, term_id: u64) -> BTreeMap<PostingsKey, Option<Vec<u8>>> {
        let Some(objects) = &self.objects else { return BTreeMap::new() };
        let key = |high| PostingsKey { term_id, high, snapshot: 0 };
        let mut changes: BTreeMap<PostingsKey, Option<Vec<u8>>> = BTreeMap::new();
        if self.inline {
            changes.extend(self.tree_highs.iter().map(|&high| (key(high), None)));
            return changes;
        }
        let mut containers = containers_of(objects);
        let rewrite: BTreeSet<u64> =
            if self.tree_highs.is_empty() { containers.keys().copied().collect() } else { self.changed_highs.clone() };
        for high in rewrite {
            match containers.remove(&high) {
                Some(image) => {
                    changes.insert(key(high), Some(image));
                }
                None if self.tree_highs.contains(&high) => {
                    changes.insert(key(high), None);
                }
                None => {}
            }
        }
        changes
    }
}

/// A tree-held list returns inline when it falls to this many objects.
const DEMOTE_AT: u64 = 2;

/// An attribute term's identity: its key and full value (for a hierarchy node, the
/// whole path down to it).
#[derive(Debug, Clone, PartialEq)]
struct AttrTerm {
    key: TagId,
    value: Value,
    node: Option<PathNode>,
}

impl AttrTerm {
    /// What the dictionary key normalises: a node's component, else the value.
    fn dictionary_value(&self) -> &Value {
        self.node.as_ref().map_or(&self.value, |node| &node.component)
    }

    fn parent(&self) -> u64 {
        self.node.as_ref().map_or(0, |node| node.parent)
    }
}

/// A hierarchy node's place in its key's trie (INDEX-DESIGN§4.2).
#[derive(Debug, Clone, PartialEq)]
struct PathNode {
    /// The parent node's `TermId`, 0 at the root.
    parent: u64,
    /// The component, a text.
    component: Value,
}

/// A relation term's identity: its predicate and target.
#[derive(Debug, Clone, Copy, PartialEq)]
struct RelationTerm {
    predicate: TagId,
    target: ObjectId,
}

/// A roll-up term: the derived term whose postings are every object in a hierarchy node's
/// subtree (INDEX-DESIGN§4.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Rollup {
    pub term_id: u64,
    dict_key: DictKey,
}

/// The term dictionary, term table and postings of tag, attribute and
/// relation terms: the trees on the device, and what changed since their last flush.
#[derive(Debug, Clone, PartialEq)]
pub struct TermIndex {
    /// Dictionary entries created, changed or held for a change since the last flush.
    dictionary: BTreeMap<DictKey, TermPostings>,
    /// Attribute terms interned since the last flush.
    table: BTreeMap<u64, AttrTerm>,
    /// Relation terms interned since the last flush.
    relations: BTreeMap<u64, RelationTerm>,
    next_term_id: u64,
    /// The containers of tree-held postings; what changed is worked out from the changed
    /// dictionary entries at each flush.
    postings_tree: LiveTree<PostingsKey>,
    /// Dictionary entries changed since the last flush; a changed entry's
    /// term also has its tree-held postings rewritten.
    dictionary_tree: LiveTree<DictKey>,
    table_tree: LiveTree<u64>,
    /// The separator of each hierarchical key, from the ontology.
    hierarchies: BTreeMap<TagId, char>,
    /// The gram length of each n-grammed key, from the ontology.
    ngrams: BTreeMap<TagId, u8>,
    /// Distinct node terms below a hierarchy node past which it keeps a roll-up.
    rollup_threshold: u64,
}

impl Default for TermIndex {
    fn default() -> Self {
        Self::new()
    }
}

/// The dictionary range of one prefix: every term id, snapshot 0.
fn term_range(first: DictKey) -> (DictKey, DictKey) {
    (DictKey { term_id: 0, ..first }, DictKey { term_id: u64::MAX, ..first })
}

impl TermIndex {
    /// An empty index whose counter starts at [`FIRST_ALLOCATED_TERM_ID`].
    pub fn new() -> Self {
        Self {
            dictionary: BTreeMap::new(),
            table: BTreeMap::new(),
            relations: BTreeMap::new(),
            next_term_id: FIRST_ALLOCATED_TERM_ID,
            postings_tree: LiveTree::default(),
            dictionary_tree: LiveTree::default(),
            table_tree: LiveTree::default(),
            hierarchies: BTreeMap::new(),
            ngrams: BTreeMap::new(),
            rollup_threshold: ROLLUP_THRESHOLD,
        }
    }

    /// The roll-up threshold in force.
    pub fn rollup_threshold(&self) -> u64 {
        self.rollup_threshold
    }

    /// Set the roll-up threshold to the pool's (INDEX-DESIGN§4.2) and rework every hierarchical
    /// key's roll-ups: a node whose subtree is now past it without one gets its roll-up.
    // TODO(INDEX17): drop a roll-up whose subtree falls below half the threshold.
    pub fn set_rollup_threshold(&mut self, threshold: u64) -> Result<(), IndexError> {
        if threshold == self.rollup_threshold {
            return Ok(());
        }
        self.rollup_threshold = threshold;
        let keys: Vec<TagId> = self.hierarchies.keys().copied().collect();
        for key in keys {
            // Top down: a node's roll-up is built from its subtree's postings as they stand.
            let mut pending: Vec<u64> = self.children(key, 0)?.into_iter().map(|(child, _)| child).collect();
            while let Some(node) = pending.pop() {
                if self.rollup_of(node)?.is_none() && self.subtree_size_above_threshold(key, node)? {
                    self.new_rollup(key, node)?;
                }
                pending.extend(self.children(key, node)?.into_iter().map(|(child, _)| child));
            }
        }
        Ok(())
    }

    /// The changes not yet flushed are journaled at or before `lsn`.
    pub fn note_journaled(&mut self, lsn: u64) {
        self.dictionary_tree.note(lsn);
        self.table_tree.note(lsn);
    }

    /// The journal pins over the changes not yet flushed: the dictionary's
    /// (which covers the postings tree) and the term table's.
    pub fn pins(&self) -> [&JournalPin; 2] {
        [self.dictionary_tree.pin(), self.table_tree.pin()]
    }

    /// Blocks the dictionary, term table and postings regions hold so far.
    pub fn region_blocks(&self) -> u64 {
        self.dictionary_tree.region_blocks() + self.table_tree.region_blocks() + self.postings_tree.region_blocks()
    }

    /// Where the postings tree lies, once read or written.
    pub fn postings_regions(&self) -> Option<TreeRegions> {
        self.postings_tree.regions()
    }

    /// Where the dictionary lies, once read or written.
    pub fn dictionary_regions(&self) -> Option<TreeRegions> {
        self.dictionary_tree.regions()
    }

    /// Where the term table lies, once read or written.
    pub fn table_regions(&self) -> Option<TreeRegions> {
        self.table_tree.regions()
    }

    /// Runs in the dictionary's leaves, once read or written.
    pub fn dictionary_run_count(&self) -> Option<usize> {
        self.dictionary_tree.run_count()
    }

    /// The next `TermId` interning will hand out.
    pub fn next_term_id(&self) -> u64 {
        self.next_term_id
    }

    /// Restore the counter from a checkpoint; never below the first id.
    pub fn set_next_term_id(&mut self, next_term_id: u64) {
        self.next_term_id = next_term_id.max(FIRST_ALLOCATED_TERM_ID);
    }

    // ---------- Reads through the trees ----------

    /// `dict_key`'s entry: changed since the flush, or read from the dictionary.
    fn entry(&self, dict_key: &DictKey) -> Result<Option<Cow<'_, TermPostings>>, IndexError> {
        if let Some(postings) = self.dictionary.get(dict_key) {
            return Ok(Some(Cow::Borrowed(postings)));
        }
        match self.dictionary_tree.read(dict_key)? {
            Some(bytes) => Ok(Some(Cow::Owned(decode_dict_entry(&bytes)?))),
            None => Ok(None),
        }
    }

    /// The dictionary keys in `start..=end`, ascending.
    fn keys_in(&self, start: DictKey, end: DictKey) -> Result<Vec<DictKey>, IndexError> {
        let mut keys: BTreeSet<DictKey> = self.dictionary_tree.read_range(&start, &end)?.into_iter().map(|(key, _)| key).collect();
        keys.extend(self.dictionary.range(start..=end).map(|(key, _)| *key));
        Ok(keys.into_iter().collect())
    }

    /// The dictionary entries in `start..=end`, ascending.
    fn entries_in(&self, start: DictKey, end: DictKey) -> Result<Vec<(DictKey, Cow<'_, TermPostings>)>, IndexError> {
        let mut entries: BTreeMap<DictKey, Cow<'_, TermPostings>> = BTreeMap::new();
        for (key, bytes) in self.dictionary_tree.read_range(&start, &end)? {
            entries.insert(key, Cow::Owned(decode_dict_entry(&bytes)?));
        }
        entries.extend(self.dictionary.range(start..=end).map(|(key, postings)| (*key, Cow::Borrowed(postings))));
        Ok(entries.into_iter().collect())
    }

    /// The term table record of `term_id` as the tree holds it.
    fn stored_term(&self, term_id: u64) -> Result<Option<StoredTerm>, IndexError> {
        match self.table_tree.read(&term_id)? {
            Some(bytes) => Ok(Some(decode_term_record(&bytes)?)),
            None => Ok(None),
        }
    }

    /// Attribute term `term_id`, a hierarchy node with its full path.
    fn attr(&self, term_id: u64) -> Result<Option<Cow<'_, AttrTerm>>, IndexError> {
        if let Some(term) = self.table.get(&term_id) {
            return Ok(Some(Cow::Borrowed(term)));
        }
        let Some(StoredTerm::Attr(mut term)) = self.stored_term(term_id)? else { return Ok(None) };
        if let Some(node) = &term.node
            && node.parent != 0
            && let Some(&separator) = self.hierarchies.get(&term.key)
            && let Some(parent) = self.attr(node.parent)?
            && let (Value::Text(parent_path), Value::Text(component)) = (&parent.value, &node.component)
        {
            term.value = Value::Text(format!("{parent_path}{separator}{component}"));
        }
        Ok(Some(Cow::Owned(term)))
    }

    /// Relation term `term_id`.
    fn relation_term(&self, term_id: u64) -> Result<Option<RelationTerm>, IndexError> {
        if let Some(term) = self.relations.get(&term_id) {
            return Ok(Some(*term));
        }
        match self.stored_term(term_id)? {
            Some(StoredTerm::Relation(term)) => Ok(Some(term)),
            _ => Ok(None),
        }
    }

    /// Number of attribute and relation terms.
    // shortcut: reads the whole term table; a count kept with the root would not.
    pub fn term_count(&self) -> Result<usize, IndexError> {
        let stored = self.table_tree.read_all()?.iter().filter(|(term_id, _)| *term_id != TERM_COUNTER_KEY).count();
        Ok(stored + self.table.len() + self.relations.len())
    }

    /// The `TermId` of the relation `(predicate, target)`, if interned.
    pub fn relation_term_id(&self, predicate: TagId, target: ObjectId) -> Result<Option<u64>, IndexError> {
        let (start, end) = term_range(DictKey::relation(predicate, target, 0));
        Ok(self.keys_in(start, end)?.first().map(|dict_key| dict_key.term_id))
    }

    /// The `TermId` of the relation `(predicate, target)`, allocating one on first sight.
    pub fn intern_relation(&mut self, predicate: TagId, target: ObjectId) -> Result<u64, IndexError> {
        if let Some(term_id) = self.relation_term_id(predicate, target)? {
            return Ok(term_id);
        }
        let term_id = self.next_term_id;
        self.next_term_id += 1;
        let dict_key = DictKey::relation(predicate, target, term_id);
        self.dictionary.insert(dict_key, TermPostings::new(DICT_FLAG_EXACT));
        self.relations.insert(term_id, RelationTerm { predicate, target });
        self.dictionary_tree.touch(dict_key);
        self.table_tree.touch(term_id);
        Ok(term_id)
    }

    /// The relation terms of `predicate`: each term id with its target, ascending by target.
    pub fn relations_of(&self, predicate: TagId) -> Result<Vec<(u64, ObjectId)>, IndexError> {
        let start = DictKey::relation(predicate, ObjectId::from_u64(0), 0);
        let end = DictKey { value: NormalisedValue([u8::MAX; crate::NORMALISED_VALUE_LEN]), term_id: u64::MAX, snapshot: u32::MAX, ..start };
        let mut relations = Vec::new();
        for dict_key in self.keys_in(start, end)? {
            if let Some(term) = self.relation_term(dict_key.term_id)? {
                relations.push((dict_key.term_id, term.target));
            }
        }
        Ok(relations)
    }

    /// The predicate and target of relation term `term_id`.
    pub fn relation(&self, term_id: u64) -> Result<Option<(TagId, ObjectId)>, IndexError> {
        Ok(self.relation_term(term_id)?.map(|term| (term.predicate, term.target)))
    }

    /// The `TermId` of `(key, value)`, if interned; for a hierarchical key, of the
    /// value's leaf node.
    pub fn term_id_of(&self, key: TagId, value: &Value) -> Result<Option<u64>, IndexError> {
        if let Some(components) = self.components(key, value) {
            let mut parent = 0;
            for component in components {
                match self.node_id(key, parent, component)? {
                    Some(node) => parent = node,
                    None => return Ok(None),
                }
            }
            return Ok(Some(parent));
        }
        self.entry_id(key, 0, value)
    }

    /// The term of `key` under `parent` whose dictionary value is `value`.
    fn entry_id(&self, key: TagId, parent: u64, value: &Value) -> Result<Option<u64>, IndexError> {
        let (normalised, _) = NormalisedValue::of(value);
        let (start, end) = term_range(DictKey::attr(key, parent, normalised, 0));
        // Full values are compared even for exact entries: a key may hold
        // values of several types whose encodings coincide (`Int(5)`, `Timestamp(5)`).
        for dict_key in self.keys_in(start, end)? {
            if self.attr(dict_key.term_id)?.is_some_and(|term| term.dictionary_value() == value) {
                return Ok(Some(dict_key.term_id));
            }
        }
        Ok(None)
    }

    /// The node of hierarchical key `key` holding `component` under `parent` (0: the root).
    pub fn node_id(&self, key: TagId, parent: u64, component: &str) -> Result<Option<u64>, IndexError> {
        self.entry_id(key, parent, &Value::Text(component.to_owned()))
    }

    /// The components of a text value of a hierarchical key, split at every separator
    /// (INDEX-DESIGN§4.2); `None` for any other key or value.
    fn components<'value>(&self, key: TagId, value: &'value Value) -> Option<Vec<&'value str>> {
        let separator = self.hierarchies.get(&key)?;
        match value {
            Value::Text(text) => Some(text.split(*separator).collect()),
            _ => None,
        }
    }

    /// Take the attribute key options from the ontology: each hierarchical key's
    /// separator, which gives every node read from the table its full path, and each
    /// n-grammed key's gram length.
    pub fn set_key_options(&mut self, options: &BTreeMap<TagId, KeyOptions>) {
        self.ngrams = options.iter().filter(|(_, key)| key.ngram > 0).map(|(tag, key)| (*tag, key.ngram)).collect();
        self.set_hierarchies(options.iter().filter_map(|(tag, key)| Some((*tag, key.hierarchy_sep?))).collect());
    }

    fn set_hierarchies(&mut self, hierarchies: BTreeMap<TagId, char>) {
        self.hierarchies = hierarchies;
    }

    /// The children of hierarchy node `parent` of `key` (0: the root), one dictionary
    /// range in component order, with their components.
    pub fn children(&self, key: TagId, parent: u64) -> Result<Vec<(u64, Value)>, IndexError> {
        let start = DictKey::attr(key, parent, NormalisedValue([0; 16]), 0);
        let end = DictKey::attr(key, parent, NormalisedValue([0xFF; 16]), u64::MAX);
        let mut children = Vec::new();
        for dict_key in self.keys_in(start, end)? {
            if let Some(term) = self.attr(dict_key.term_id)?
                && let Some(node) = &term.node
            {
                children.push((dict_key.term_id, node.component.clone()));
            }
        }
        Ok(children)
    }

    /// Whether an object holds a value at or below hierarchy node `node`, from the entries'
    /// cardinalities: no posting is read, and a node with a roll-up answers for its subtree.
    pub fn subtree_has_objects(&self, node: u64) -> Result<bool, IndexError> {
        let mut pending = vec![node];
        while let Some(node) = pending.pop() {
            let rollup = self.rollup_of(node)?;
            let answers_for_subtree = rollup.is_some();
            let Some(dict_key) = rollup.map(|rollup| rollup.dict_key).or(self.dict_key_of(node)?) else { continue };
            if self.entry(&dict_key)?.is_some_and(|entry| entry.cardinality > 0) {
                return Ok(true);
            }
            if !answers_for_subtree && let Some(term) = self.attr(node)? {
                pending.extend(self.children(term.key, node)?.into_iter().map(|(child, _)| child));
            }
        }
        Ok(false)
    }

    /// The postings that together hold every object in node `node`'s subtree: a
    /// node with a roll-up gives its roll-up's alone, any other its own and its
    /// children's in turn (INDEX-DESIGN§4.2 "Subtree query").
    pub fn subtree_postings(&self, node: u64) -> Result<Vec<Cow<'_, RoaringTreemap>>, IndexError> {
        let mut postings = Vec::new();
        let mut pending = vec![node];
        while let Some(node) = pending.pop() {
            if let Some(rollup) = self.rollup_of(node)?
                && let Some(objects) = self.members(&rollup.dict_key)?
            {
                postings.push(objects);
                continue;
            }
            let Some(term) = self.attr(node)? else { continue };
            postings.extend(self.term_objects(node)?);
            pending.extend(self.children(term.key, node)?.into_iter().map(|(child, _)| child));
        }
        Ok(postings)
    }

    /// `Under(key, path)`: the postings holding every object whose `key` value is `path` or
    /// lies below it, through the nearest roll-ups (INDEX-DESIGN§4.2 "Subtree query"); on a
    /// key that is not hierarchical, those of `path` alone.
    pub fn under_postings(&self, key: TagId, path: &Value) -> Result<Vec<Cow<'_, RoaringTreemap>>, IndexError> {
        let Some(node) = self.term_id_of(key, path)? else { return Ok(Vec::new()) };
        if self.hierarchies.contains_key(&key) {
            self.subtree_postings(node)
        } else {
            Ok(self.term_objects(node)?.into_iter().collect())
        }
    }

    /// The roll-up terms whose postings an object holding `term_id` belongs to:
    /// those of the node and its ancestors (INDEX-DESIGN§2.4).
    pub fn rollups_covering(&self, term_id: u64) -> Result<Vec<Rollup>, IndexError> {
        let mut rollups = Vec::new();
        for node in self.path_to_root(term_id)? {
            rollups.extend(self.rollup_of(node)?);
        }
        Ok(rollups)
    }

    /// `term_id` and its ancestors up to the root; empty for anything but a node.
    fn path_to_root(&self, term_id: u64) -> Result<Vec<u64>, IndexError> {
        let mut path = Vec::new();
        let mut node = term_id;
        while node != 0 {
            let Some(term) = self.attr(node)? else { break };
            if term.node.is_none() {
                break;
            }
            path.push(node);
            node = term.parent();
        }
        Ok(path)
    }

    /// Add attribute term `term_id` to the postings of each gram of `text` when `key` is
    /// n-grammed (INDEX-DESIGN§4.2); grams are byte windows of the UTF-8 text.
    fn post_grams(&mut self, key: TagId, term_id: u64, text: &Value) -> Result<(), IndexError> {
        let (Some(&length), Value::Text(text)) = (self.ngrams.get(&key), text) else {
            return Ok(());
        };
        for gram in grams(text, length) {
            let value = gram_value(gram);
            let gram_term = match self.gram_term(key, value)? {
                Some(gram_term) => gram_term,
                None => {
                    let gram_term = self.next_term_id;
                    self.next_term_id += 1;
                    self.dictionary.insert(DictKey::ngram(key, value, gram_term), TermPostings::new(DICT_FLAG_EXACT | DICT_FLAG_TERM_SET));
                    gram_term
                }
            };
            self.change_postings(DictKey::ngram(key, value, gram_term), |postings| postings.add_id(term_id))?;
        }
        Ok(())
    }

    /// Post every value of `key` under the grams of its current n-gram length, after the
    /// length changed (INDEX-DESIGN§4.2); grams of another length are never looked up.
    pub fn regram(&mut self, key: TagId) -> Result<(), IndexError> {
        for (value, _) in self.values_of(key)? {
            if let Some(term_id) = self.term_id_of(key, &value)? {
                self.post_grams(key, term_id, &value)?;
            }
        }
        Ok(())
    }

    /// The n-gram term of `gram` on `key`, if interned.
    fn gram_term(&self, key: TagId, gram: NormalisedValue) -> Result<Option<u64>, IndexError> {
        let (start, end) = term_range(DictKey::ngram(key, gram, 0));
        Ok(self.keys_in(start, end)?.first().map(|dict_key| dict_key.term_id))
    }

    /// Take attribute term `term_id` out of every gram of its value, as reclaiming it does
    /// (INDEX-DESIGN§4.2). TODO(INDEX17): called by the reclamation scan.
    pub fn remove_from_grams(&mut self, term_id: u64) -> Result<(), IndexError> {
        let Some(term) = self.attr(term_id)?.map(Cow::into_owned) else { return Ok(()) };
        let (Some(&length), Value::Text(text)) = (self.ngrams.get(&term.key), term.dictionary_value()) else {
            return Ok(());
        };
        let key = term.key;
        let values: Vec<NormalisedValue> = grams(text, length).into_iter().map(gram_value).collect();
        for value in values {
            if let Some(gram_term) = self.gram_term(key, value)? {
                self.change_postings(DictKey::ngram(key, value, gram_term), |postings| postings.remove_id(term_id))?;
            }
        }
        Ok(())
    }

    /// The value terms of n-grammed `key` holding every gram of `pattern` — candidates
    /// for `Contains(pattern)`, each to be confirmed against its full value (INDEX-DESIGN§4.2).
    /// `None` when `key` has no n-grams or `pattern` is shorter than a gram.
    pub fn gram_candidates(&self, key: TagId, pattern: &str) -> Result<Option<RoaringTreemap>, IndexError> {
        let Some(&length) = self.ngrams.get(&key) else { return Ok(None) };
        let mut candidates: Option<RoaringTreemap> = None;
        for gram in grams(pattern, length) {
            let terms = match self.gram_term(key, gram_value(gram))? {
                Some(gram_term) => {
                    self.members(&DictKey::ngram(key, gram_value(gram), gram_term))?.map(Cow::into_owned).unwrap_or_default()
                }
                None => RoaringTreemap::new(),
            };
            candidates = Some(match candidates {
                Some(found) => found & terms,
                None => terms,
            });
        }
        Ok(candidates)
    }

    /// The postings of `key`'s values containing `needle` (INDEX-DESIGN§4.2 `Contains`):
    /// candidates from the n-gram postings when the key has them and `needle` is at least a
    /// gram long, otherwise every value of the key, each confirmed against its full text.
    /// On a hierarchical key a confirmed node gives its whole subtree; a `needle` spanning
    /// separators matches by the split rule ([`Self::path_contains_postings`]).
    pub fn contains_postings(&self, key: TagId, needle: &str) -> Result<Vec<Cow<'_, RoaringTreemap>>, IndexError> {
        if let Some(&separator) = self.hierarchies.get(&key)
            && needle.contains(separator)
        {
            return self.path_contains_postings(key, separator, needle);
        }
        let matching = self.terms_containing(key, needle)?;
        let mut postings = Vec::new();
        for term_id in matching {
            if self.hierarchies.contains_key(&key) {
                postings.extend(self.subtree_postings(term_id)?);
            } else {
                postings.extend(self.term_objects(term_id)?);
            }
        }
        Ok(postings)
    }

    /// The attribute terms of `key` whose text — a node's component — contains `needle`.
    fn terms_containing(&self, key: TagId, needle: &str) -> Result<Vec<u64>, IndexError> {
        let candidates: Vec<u64> = match self.gram_candidates(key, needle)? {
            Some(candidates) => candidates.iter().collect(),
            None => self.key_terms(key)?,
        };
        let mut matching = Vec::new();
        for term_id in candidates {
            if self.attr(term_id)?.is_some_and(|term| term.key == key && matches!(term.dictionary_value(), Value::Text(text) if text.contains(needle)))
            {
                matching.push(term_id);
            }
        }
        Ok(matching)
    }

    /// Every attribute term of `key`, every node of a hierarchical one.
    fn key_terms(&self, key: TagId) -> Result<Vec<u64>, IndexError> {
        let start = DictKey::attr(key, 0, NormalisedValue([0; 16]), 0);
        let end = DictKey::attr(key, u64::MAX, NormalisedValue([0xFF; 16]), u64::MAX);
        Ok(self.keys_in(start, end)?.into_iter().map(|dict_key| dict_key.term_id).collect())
    }

    /// The component of hierarchy node `node`, if it is one.
    fn component(&self, node: u64) -> Result<Option<String>, IndexError> {
        Ok(self.attr(node)?.and_then(|term| match term.dictionary_value() {
            Value::Text(text) if term.node.is_some() => Some(text.clone()),
            _ => None,
        }))
    }

    /// `Contains` of a pattern spanning separators on a hierarchical key: split on the
    /// separator, the interior parts must equal whole components, the first part must end
    /// a component and the last start one, matched by walking parent links up from the
    /// last part's candidates (INDEX-DESIGN§4.2). Each match gives its subtree.
    pub fn path_contains_postings(&self, key: TagId, separator: char, needle: &str) -> Result<Vec<Cow<'_, RoaringTreemap>>, IndexError> {
        let parts: Vec<&str> = needle.split(separator).collect();
        let (first, rest) = parts.split_first().expect("split yields at least one part");
        let (last, interior) = rest.split_last().expect("the needle holds a separator");
        let parent_of = |node: u64| -> Result<u64, IndexError> { Ok(self.attr(node)?.map_or(0, |term| term.parent())) };
        let matches_upward = |leaf: u64| -> Result<bool, IndexError> {
            let mut node = parent_of(leaf)?;
            for part in interior.iter().rev() {
                if node == 0 || self.component(node)?.as_deref() != Some(*part) {
                    return Ok(false);
                }
                node = parent_of(node)?;
            }
            Ok(node != 0 && self.component(node)?.is_some_and(|text| text.ends_with(first)))
        };
        let last_candidates: Vec<u64> = if last.is_empty() { self.key_terms(key)? } else { self.terms_containing(key, last)? };
        let mut postings = Vec::new();
        for node in last_candidates {
            if self.component(node)?.is_some_and(|text| text.starts_with(last)) && matches_upward(node)? {
                postings.extend(self.subtree_postings(node)?);
            }
        }
        Ok(postings)
    }

    /// The roll-up term of hierarchy node `node`, if it has one.
    pub fn rollup_of(&self, node: u64) -> Result<Option<Rollup>, IndexError> {
        let Some(term) = self.attr(node)? else { return Ok(None) };
        let Some(node_key) = self.attr_dict_key(node, &term) else { return Ok(None) };
        if !self.entry(&node_key)?.is_some_and(|entry| entry.flags & DICT_FLAG_HAS_ROLLUP != 0) {
            return Ok(None);
        }
        let (start, end) = term_range(DictKey::rollup(term.key, node, 0));
        Ok(self.keys_in(start, end)?.first().map(|dict_key| Rollup { term_id: dict_key.term_id, dict_key: *dict_key }))
    }

    /// The objects in roll-up `rollup`'s subtree.
    pub fn rollup_objects(&self, rollup: &Rollup) -> Result<Option<Cow<'_, RoaringTreemap>>, IndexError> {
        self.members(&rollup.dict_key)
    }

    /// Add `object` to roll-up `rollup`'s postings. Returns whether it was new.
    pub fn add_rollup_posting(&mut self, rollup: &Rollup, object: ObjectId) -> Result<bool, IndexError> {
        Ok(self.change_postings(rollup.dict_key, |postings| postings.add(object))?.unwrap_or(false))
    }

    /// Remove `object` from roll-up `rollup`'s postings. Returns whether it was there.
    pub fn remove_rollup_posting(&mut self, rollup: &Rollup, object: ObjectId) -> Result<bool, IndexError> {
        Ok(self.change_postings(rollup.dict_key, |postings| postings.remove(object))?.unwrap_or(false))
    }

    /// A new node `component` under `parent`, whose path is `path`; ancestors whose
    /// subtrees cross the roll-up threshold get their roll-up term.
    fn new_node(&mut self, key: TagId, parent: u64, component: &str, path: String) -> Result<u64, IndexError> {
        let term_id = self.next_term_id;
        self.next_term_id += 1;
        let component = Value::Text(component.to_owned());
        let (normalised, exact) = NormalisedValue::of(&component);
        let dict_key = DictKey::attr(key, parent, normalised, term_id);
        self.dictionary.insert(dict_key, TermPostings::new(if exact { DICT_FLAG_EXACT } else { 0 }));
        self.post_grams(key, term_id, &component)?;
        self.table.insert(term_id, AttrTerm { key, value: Value::Text(path), node: Some(PathNode { parent, component }) });
        self.dictionary_tree.touch(dict_key);
        self.table_tree.touch(term_id);
        // An ancestor with a roll-up has every ancestor above it with one too: a larger
        // subtree crossed the threshold first.
        for ancestor in self.path_to_root(parent)? {
            if self.rollup_of(ancestor)?.is_some() {
                break;
            }
            if self.subtree_size_above_threshold(key, ancestor)? {
                self.new_rollup(key, ancestor)?;
            }
        }
        // TODO(INDEX17): drop a roll-up whose subtree falls below half the threshold.
        Ok(term_id)
    }

    /// Whether more than the roll-up threshold's distinct node terms lie below `node`, counted
    /// up to one past it.
    fn subtree_size_above_threshold(&self, key: TagId, node: u64) -> Result<bool, IndexError> {
        let mut below = 0u64;
        let mut pending = vec![node];
        while let Some(next) = pending.pop() {
            for (child, _) in self.children(key, next)? {
                below += 1;
                if below > self.rollup_threshold {
                    return Ok(true);
                }
                pending.push(child);
            }
        }
        Ok(false)
    }

    /// Node `node`'s roll-up term, its postings the union of the subtree's.
    fn new_rollup(&mut self, key: TagId, node: u64) -> Result<(), IndexError> {
        let objects = union(self.subtree_postings(node)?);
        let term_id = self.next_term_id;
        self.next_term_id += 1;
        let postings = TermPostings {
            inline: objects.len() <= INLINE_POSTINGS_MAX as u64,
            cardinality: objects.len(),
            objects: Some(objects),
            generation: 1,
            ..TermPostings::new(DICT_FLAG_EXACT)
        };
        let dict_key = DictKey::rollup(key, node, term_id);
        self.dictionary.insert(dict_key, postings);
        self.dictionary_tree.touch(dict_key);
        // The node's entry now carries `DICT_FLAG_HAS_ROLLUP`.
        if let Some(term) = self.attr(node)?.map(Cow::into_owned)
            && let Some(node_key) = self.attr_dict_key(node, &term)
            && let Some(entry) = self.held(&node_key)?
        {
            entry.flags |= DICT_FLAG_HAS_ROLLUP;
            self.dictionary_tree.touch(node_key);
        }
        Ok(())
    }

    /// The key and value of attribute term `term_id`.
    pub fn term(&self, term_id: u64) -> Result<Option<(TagId, Value)>, IndexError> {
        Ok(self.attr(term_id)?.map(|term| (term.key, term.value.clone())))
    }

    /// The `TermId` of `(key, value)`, allocating one on first sight.
    pub fn intern(&mut self, key: TagId, value: &Value) -> Result<u64, IndexError> {
        if let Value::Float(number) = value
            && number.is_nan()
        {
            return Err(IndexError::NanValue);
        }
        if let Some(term_id) = self.term_id_of(key, value)? {
            return Ok(term_id);
        }
        if let (Some(&separator), Value::Text(text)) = (self.hierarchies.get(&key), value) {
            let mut parent = 0;
            let mut path = String::new();
            for (index, component) in text.split(separator).enumerate() {
                if index > 0 {
                    path.push(separator);
                }
                path.push_str(component);
                parent = match self.node_id(key, parent, component)? {
                    Some(node) => node,
                    None => self.new_node(key, parent, component, path.clone())?,
                };
            }
            return Ok(parent);
        }
        let term_id = self.next_term_id;
        self.next_term_id += 1;
        let value = match value {
            Value::Float(number) if *number == 0.0 => Value::Float(0.0),
            other => other.clone(),
        };
        let (normalised, exact) = NormalisedValue::of(&value);
        let dict_key = DictKey::attr(key, 0, normalised, term_id);
        self.dictionary.insert(dict_key, TermPostings::new(if exact { DICT_FLAG_EXACT } else { 0 }));
        self.post_grams(key, term_id, &value)?;
        self.table.insert(term_id, AttrTerm { key, value, node: None });
        self.dictionary_tree.touch(dict_key);
        self.table_tree.touch(term_id);
        Ok(term_id)
    }

    /// `dict_key`'s postings held for a change, read from the dictionary and the postings
    /// tree when only they hold them; `None` for an unknown entry.
    fn held(&mut self, dict_key: &DictKey) -> Result<Option<&mut TermPostings>, IndexError> {
        if !self.dictionary.contains_key(dict_key) {
            let Some(bytes) = self.dictionary_tree.read(dict_key)? else { return Ok(None) };
            let postings = decode_dict_entry(&bytes)?;
            self.dictionary.insert(*dict_key, postings);
        }
        if self.dictionary.get(dict_key).is_some_and(|postings| postings.objects.is_none()) {
            let (objects, highs) = self.read_tree_held(dict_key)?;
            let postings = self.dictionary.get_mut(dict_key).expect("inserted above");
            postings.objects = Some(objects);
            postings.tree_highs = highs.into_iter().collect();
        }
        Ok(self.dictionary.get_mut(dict_key))
    }

    /// The members the postings tree holds for `dict_key`, checked against its
    /// cardinality, and the windows holding them.
    fn read_tree_held(&self, dict_key: &DictKey) -> Result<(RoaringTreemap, Vec<u64>), IndexError> {
        let (objects, highs) = tree_members(&self.postings_tree, dict_key.term_id)?;
        let cardinality = self.entry(dict_key)?.map_or(0, |postings| postings.cardinality);
        if objects.len() != cardinality {
            return Err(IndexError::CorruptDictEntry("cardinality disagrees with postings"));
        }
        Ok((objects, highs))
    }

    /// The members of `dict_key`'s postings: held, or read from the postings tree.
    fn members(&self, dict_key: &DictKey) -> Result<Option<Cow<'_, RoaringTreemap>>, IndexError> {
        match self.entry(dict_key)? {
            None => Ok(None),
            Some(Cow::Borrowed(TermPostings { objects: Some(objects), .. })) => Ok(Some(Cow::Borrowed(objects))),
            Some(Cow::Owned(TermPostings { objects: Some(objects), .. })) => Ok(Some(Cow::Owned(objects))),
            Some(_) => Ok(Some(Cow::Owned(self.read_tree_held(dict_key)?.0))),
        }
    }

    /// Apply `change` to `dict_key`'s postings, marking the entry changed when it reports
    /// a change; `None` for an unknown entry.
    fn change_postings(
        &mut self,
        dict_key: DictKey,
        change: impl FnOnce(&mut TermPostings) -> bool,
    ) -> Result<Option<bool>, IndexError> {
        let Some(postings) = self.held(&dict_key)? else { return Ok(None) };
        let changed = change(postings);
        if changed {
            self.dictionary_tree.touch(dict_key);
        }
        Ok(Some(changed))
    }

    /// The dictionary key of attribute term `term_id`, whose record is `term`.
    fn attr_dict_key(&self, term_id: u64, term: &AttrTerm) -> Option<DictKey> {
        Some(DictKey::attr(term.key, term.parent(), NormalisedValue::of(term.dictionary_value()).0, term_id))
    }

    /// The dictionary key of attribute or relation term `term_id`.
    fn dict_key_of(&self, term_id: u64) -> Result<Option<DictKey>, IndexError> {
        if let Some(term) = self.attr(term_id)? {
            return Ok(self.attr_dict_key(term_id, &term));
        }
        Ok(self.relation_term(term_id)?.map(|term| DictKey::relation(term.predicate, term.target, term_id)))
    }

    /// The objects asserting attribute or relation term `term_id`, as full ids.
    pub fn term_objects(&self, term_id: u64) -> Result<Option<Cow<'_, RoaringTreemap>>, IndexError> {
        match self.dict_key_of(term_id)? {
            Some(dict_key) => self.members(&dict_key),
            None => Ok(None),
        }
    }

    /// Add `object` to the postings of attribute or relation term `term_id`. Returns whether it was new.
    pub fn add_posting(&mut self, term_id: u64, object: ObjectId) -> Result<bool, IndexError> {
        let dict_key = self.dict_key_of(term_id)?.ok_or(IndexError::UnknownTerm(term_id))?;
        self.change_postings(dict_key, |postings| postings.add(object))?.ok_or(IndexError::UnknownTerm(term_id))
    }

    /// Remove `object` from the postings of attribute term `term_id`. Returns
    /// whether it was there. The term stays until reclamation (INDEX-DESIGN§1.2).
    pub fn remove_posting(&mut self, term_id: u64, object: ObjectId) -> Result<bool, IndexError> {
        let Some(dict_key) = self.dict_key_of(term_id)? else { return Ok(false) };
        Ok(self.change_postings(dict_key, |postings| postings.remove(object))?.unwrap_or(false))
    }

    // ---------- Tag terms ----------

    /// Add `object` to tag `tag`'s postings, creating its dictionary entry
    /// on first use. Returns whether it was new.
    pub fn add_tag_member(&mut self, tag: TagId, object: ObjectId) -> Result<bool, IndexError> {
        let dict_key = DictKey::tag(tag);
        if self.held(&dict_key)?.is_none() {
            self.dictionary.insert(dict_key, TermPostings::new(DICT_FLAG_EXACT));
        }
        Ok(self.change_postings(dict_key, |postings| postings.add(object))?.unwrap_or(false))
    }

    /// Remove `object` from tag `tag`'s postings. Returns whether it was there.
    pub fn remove_tag_member(&mut self, tag: TagId, object: ObjectId) -> Result<bool, IndexError> {
        Ok(self.change_postings(DictKey::tag(tag), |postings| postings.remove(object))?.unwrap_or(false))
    }

    /// Whether `object` bears tag `tag`.
    pub fn tag_contains(&self, tag: TagId, object: ObjectId) -> Result<bool, IndexError> {
        Ok(self.members(&DictKey::tag(tag))?.is_some_and(|objects| objects.contains(object.to_u64())))
    }

    /// The objects bearing tag `tag`, as full ids.
    pub fn tag_objects(&self, tag: TagId) -> Result<Option<Cow<'_, RoaringTreemap>>, IndexError> {
        self.members(&DictKey::tag(tag))
    }

    /// The objects bearing tag `tag`, copied.
    pub fn tag_members(&self, tag: TagId) -> Result<RoaringTreemap, IndexError> {
        Ok(self.tag_objects(tag)?.map(Cow::into_owned).unwrap_or_default())
    }

    /// Tags borne by at least one object, ascending.
    pub fn tags(&self) -> Result<Vec<TagId>, IndexError> {
        let (start, end) = (DictKey::tag(TagId::new(0)), DictKey::tag(TagId::new(u32::MAX)));
        Ok(self
            .entries_in(start, end)?
            .into_iter()
            .filter(|(_, postings)| postings.cardinality > 0)
            .map(|(dict_key, _)| TagId::new(dict_key.key))
            .collect())
    }

    /// How many objects bear tag `tag`, from its dictionary entry: no posting is read.
    pub fn tag_cardinality(&self, tag: TagId) -> Result<u64, IndexError> {
        Ok(self.entry(&DictKey::tag(tag))?.map_or(0, |postings| postings.cardinality))
    }

    /// Number of tags borne by at least one object.
    pub fn tag_count(&self) -> Result<usize, IndexError> {
        Ok(self.tags()?.len())
    }

    /// Dictionary and term table entries held in memory: those changed since the last
    /// flush, or read for a change.
    pub fn held_entries(&self) -> usize {
        self.dictionary.len() + self.table.len() + self.relations.len()
    }

    /// The postings of `(key, value)`.
    pub fn lookup_postings(&self, key: TagId, value: &Value) -> Result<Option<Cow<'_, RoaringTreemap>>, IndexError> {
        match self.term_id_of(key, value)? {
            Some(term_id) => self.term_objects(term_id),
            None => Ok(None),
        }
    }

    /// Objects asserting `(key, value)`.
    pub fn lookup(&self, key: TagId, value: &Value) -> Result<RoaringTreemap, IndexError> {
        Ok(self.lookup_postings(key, value)?.map(Cow::into_owned).unwrap_or_default())
    }

    /// Objects whose `key` value lies within the bounds. Values of another
    /// type than a bound's never match.
    pub fn range(&self, key: TagId, lower: Bound<&Value>, upper: Bound<&Value>) -> Result<RoaringTreemap, IndexError> {
        Ok(union(self.range_postings(key, lower, upper)?))
    }

    /// Objects whose `key` holds a text starting with `prefix`.
    pub fn prefix(&self, key: TagId, prefix: &str) -> Result<RoaringTreemap, IndexError> {
        Ok(union(self.prefix_postings(key, prefix)?))
    }

    /// The postings of each `key` term whose value lies within the bounds.
    pub fn range_postings(&self, key: TagId, lower: Bound<&Value>, upper: Bound<&Value>) -> Result<Vec<Cow<'_, RoaringTreemap>>, IndexError> {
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

    /// The postings of each `key` term holding a text starting with `prefix`.
    pub fn prefix_postings(&self, key: TagId, prefix: &str) -> Result<Vec<Cow<'_, RoaringTreemap>>, IndexError> {
        let (floor, ceiling) = NormalisedValue::text_prefix_bounds(prefix);
        self.union_where(key, floor, ceiling, |value| {
            matches!(value, Value::Text(text) if text.starts_with(prefix))
        })
    }

    /// The postings of `key`'s terms whose encodings lie in `floor..=ceiling`
    /// and whose full values pass `matches`.
    fn union_where(
        &self,
        key: TagId,
        floor: NormalisedValue,
        ceiling: NormalisedValue,
        matches: impl Fn(&Value) -> bool,
    ) -> Result<Vec<Cow<'_, RoaringTreemap>>, IndexError> {
        if floor > ceiling {
            return Ok(Vec::new());
        }
        let (start, end) = if self.hierarchies.contains_key(&key) {
            // shortcut: every node of the key, matched by full path; a walk of the trie in
            // component order would read only the nodes in range (INDEX-DESIGN§4.2 "Ordering").
            (DictKey::attr(key, 0, NormalisedValue([0; 16]), 0), DictKey::attr(key, u64::MAX, NormalisedValue([0xFF; 16]), u64::MAX))
        } else {
            (DictKey::attr(key, 0, floor, 0), DictKey::attr(key, 0, ceiling, u64::MAX))
        };
        let mut postings = Vec::new();
        for dict_key in self.keys_in(start, end)? {
            if self.attr(dict_key.term_id)?.is_some_and(|term| matches(&term.value)) {
                postings.extend(self.members(&dict_key)?);
            }
        }
        Ok(postings)
    }

    /// The values `key` takes, in dictionary order, with their cardinalities.
    /// For a hierarchical key, every node, interior ones included.
    pub fn values_of(&self, key: TagId) -> Result<Vec<(Value, u64)>, IndexError> {
        let last_parent = if self.hierarchies.contains_key(&key) { u64::MAX } else { 0 };
        let start = DictKey::attr(key, 0, NormalisedValue([0; 16]), 0);
        let end = DictKey::attr(key, last_parent, NormalisedValue([0xFF; 16]), u64::MAX);
        let mut values = Vec::new();
        for (dict_key, postings) in self.entries_in(start, end)? {
            if let Some(term) = self.attr(dict_key.term_id)? {
                values.push((term.value.clone(), postings.cardinality));
            }
        }
        Ok(values)
    }

    // ---------- Persistence ----------

    /// Record the changed terms' containers, then the dictionary entries and term records
    /// changed since the last flush in their trees, leaves without room moving to regions
    /// `place` allocates (LiveTree). The term table carries the counter. Returns the postings
    /// entries written. Afterwards the index holds nothing the trees do.
    pub fn flush_to_regions(&mut self, device: &Arc<dyn BlockDevice>, place: &mut Placer<'_>) -> Result<usize, IndexError> {
        let mut changes = BTreeMap::new();
        for dict_key in self.dictionary_tree.dirty() {
            if let Some(term_postings) = self.dictionary.get(dict_key) {
                changes.extend(term_postings.tree_changes(dict_key.term_id));
            }
        }
        for key in changes.keys() {
            self.postings_tree.touch(*key);
        }
        self.postings_tree.note(self.dictionary_tree.pin().lsn_max);
        let container = |key: &PostingsKey| Ok::<_, IndexError>(changes.get(key).cloned().flatten());
        let postings_written = self.postings_tree.flush(device, place, region_params(BtreeKind::Postings), container, |tree| {
            let mut all: BTreeMap<PostingsKey, Vec<u8>> = tree.read_all()?.into_iter().map(|(key, image)| (key, image.to_vec())).collect();
            for (key, image) in &changes {
                match image {
                    Some(image) => all.insert(*key, image.clone()),
                    None => all.remove(key),
                };
            }
            Ok(all.into_iter().collect())
        })?;

        let dictionary = &self.dictionary;
        let current = |dict_key: &DictKey| -> Result<Option<Vec<u8>>, IndexError> {
            Ok(dictionary.get(dict_key).map(encode_dict_entry))
        };
        self.dictionary_tree.flush(device, place, region_params(BtreeKind::TermDictionary), current, |tree| {
            let mut all: BTreeMap<DictKey, Vec<u8>> = tree.read_all()?.into_iter().map(|(key, value)| (key, value.to_vec())).collect();
            all.extend(dictionary.iter().map(|(dict_key, term_postings)| (*dict_key, encode_dict_entry(term_postings))));
            Ok::<_, IndexError>(all.into_iter().collect())
        })?;

        // The table carries the counter it was written with: a flush apart from a
        // checkpoint holds ids the committed root's counter does not cover yet.
        self.table_tree.touch(TERM_COUNTER_KEY);
        let (table, relations, next_term_id) = (&self.table, &self.relations, self.next_term_id);
        let record = |term_id: &u64| -> Result<Option<Vec<u8>>, IndexError> {
            if *term_id == TERM_COUNTER_KEY {
                return Ok(Some(next_term_id.to_le_bytes().to_vec()));
            }
            match (table.get(term_id), relations.get(term_id)) {
                (Some(term), _) => encode_term_record(term).map(Some),
                (None, Some(term)) => Ok(Some(encode_relation_record(term))),
                (None, None) => Ok(None),
            }
        };
        self.table_tree.flush(device, place, region_params(BtreeKind::TermTable), record, |tree| {
            let mut all: BTreeMap<u64, Vec<u8>> = tree.read_all()?.into_iter().map(|(key, value)| (key, value.to_vec())).collect();
            for term_id in table.keys().chain(relations.keys()).chain([&TERM_COUNTER_KEY]) {
                if let Some(bytes) = record(term_id)? {
                    all.insert(*term_id, bytes);
                }
            }
            Ok::<_, IndexError>(all.into_iter().collect())
        })?;
        self.dictionary.clear();
        self.table.clear();
        self.relations.clear();
        Ok(postings_written)
    }

    /// Open the trees whose roots `dictionary`, `table` and `postings` name on `device` (`None`
    /// a tree never written), their pointers passing `check`, as the root committed at
    /// `committed_lsn` left them, through which their entries are read,
    /// and restore the counter: the higher of `next_term_id` (the committed root's) and the
    /// one the table was last flushed with. Only the term table's keys from the counter up
    /// are read, which must be none.
    pub fn load_from_trees(
        device: &Arc<dyn BlockDevice>,
        check: &RefCheck<'_>,
        dictionary: Option<&NodePtr>,
        table: Option<&NodePtr>,
        postings: Option<&NodePtr>,
        next_term_id: u64,
        committed_lsn: u64,
    ) -> Result<Self, IndexError> {
        let mut index = Self::new();
        index.set_next_term_id(next_term_id);
        if let Some(root) = table {
            index.table_tree = LiveTree::open(device, check, root, BtreeKind::TermTable, committed_lsn)?;
        }
        if let Some(bytes) = index.table_tree.read(&TERM_COUNTER_KEY)? {
            let bytes = bytes.as_bytes();
            let flushed: [u8; 8] = bytes.try_into().map_err(|_| IndexError::BufferTooSmall { need: 8, have: bytes.len() })?;
            index.next_term_id = index.next_term_id.max(u64::from_le_bytes(flushed));
        }
        if let Some((term_id, _)) = index.table_tree.read_range(&index.next_term_id, &(TERM_COUNTER_KEY - 1))?.first() {
            return Err(IndexError::TermIdAboveCounter { term_id: *term_id, next_term_id: index.next_term_id });
        }
        if let Some(root) = postings {
            // A term's containers are read when its members are, and checked against its
            // cardinality then. TODO(RECONCILE9): dictionary entries of no term, containers of
            // no tree-held term, nodes whose parent is not an earlier node.
            index.postings_tree = LiveTree::open(device, check, root, BtreeKind::Postings, committed_lsn)?;
        }
        if let Some(root) = dictionary {
            index.dictionary_tree = LiveTree::open(device, check, root, BtreeKind::TermDictionary, committed_lsn)?;
        }
        Ok(index)
    }
}

fn union(postings: Vec<Cow<'_, RoaringTreemap>>) -> RoaringTreemap {
    postings.into_iter().fold(RoaringTreemap::new(), |acc, objects| acc | objects.as_ref())
}

fn region_params(kind: BtreeKind) -> RegionParams {
    RegionParams { kind, level: 0, region_size_log2: 18, node_seq: 0, created_lsn: 0 }
}

/// A term's `DictEntry`: its postings inline, or the `INLINE` flag clear
/// when they are in the postings tree.
fn encode_dict_entry(postings: &TermPostings) -> Vec<u8> {
    let mut entry = DictEntry {
        cardinality: postings.cardinality,
        // TODO(INDEX17): the LSN of the last change, which reclamation reads.
        last_modify_lsn: 0,
        generation: postings.generation,
        flags: postings.flags & !DICT_FLAG_INLINE,
        ..DictEntry::default()
    };
    if postings.inline
        && let Some(objects) = &postings.objects
    {
        entry.flags |= DICT_FLAG_INLINE;
        entry.inline_count = objects.len() as u8;
        for (slot, id) in entry.inline.iter_mut().zip(objects.iter()) {
            *slot = id;
        }
    }
    bytemuck::bytes_of(&entry).to_vec()
}

/// The postings a `DictEntry` holds: inline ones held, tree-held ones left on the device.
fn decode_dict_entry(bytes: &[u8]) -> Result<TermPostings, IndexError> {
    if bytes.len() != DICT_ENTRY_SIZE {
        return Err(IndexError::CorruptDictEntry("not a 56-byte entry"));
    }
    let entry: DictEntry = bytemuck::pod_read_unaligned(bytes);
    let inline = entry.flags & DICT_FLAG_INLINE != 0;
    let objects = if inline {
        let count = usize::from(entry.inline_count);
        if count > INLINE_POSTINGS_MAX {
            return Err(IndexError::CorruptDictEntry("inline count above four"));
        }
        let objects: RoaringTreemap = entry.inline[..count].iter().copied().collect();
        if objects.len() != entry.cardinality {
            return Err(IndexError::CorruptDictEntry("cardinality disagrees with postings"));
        }
        Some(objects)
    } else {
        None
    };
    Ok(TermPostings {
        objects,
        cardinality: entry.cardinality,
        generation: entry.generation,
        inline,
        ..TermPostings::new(entry.flags & !DICT_FLAG_INLINE)
    })
}

/// The head, then the value's INDEX-DESIGN§1.1 encoding padded to 8 bytes; a hierarchy
/// node's parent, then its component's encoding.
fn encode_term_record(term: &AttrTerm) -> Result<Vec<u8>, IndexError> {
    let flags = if term.node.is_some() { TERM_FLAG_PATH_NODE } else { 0 };
    let head = TermRecordHead { kind: TERM_KIND_ATTR, flags, _pad: 0, key: term.key.raw() };
    let mut writer = CborWriter::new();
    term.dictionary_value().encode(&mut writer)?;
    // TODO(BLOB10): values over 96 bytes go out of line (TERM_FLAG_OUT_OF_LINE).
    let mut bytes = bytemuck::bytes_of(&head).to_vec();
    if let Some(node) = &term.node {
        bytes.extend_from_slice(&node.parent.to_le_bytes());
    }
    bytes.extend_from_slice(&writer.into_bytes());
    bytes.resize(bytes.len().next_multiple_of(8), 0);
    Ok(bytes)
}

/// The head, then the relation's target.
fn encode_relation_record(term: &RelationTerm) -> Vec<u8> {
    let head = TermRecordHead { kind: TERM_KIND_RELATION, flags: 0, _pad: 0, key: term.predicate.raw() };
    let mut bytes = bytemuck::bytes_of(&head).to_vec();
    bytes.extend_from_slice(&term.target.to_u64().to_le_bytes());
    bytes
}

/// A decoded term table record.
enum StoredTerm {
    Attr(AttrTerm),
    Relation(RelationTerm),
}

fn decode_term_record(bytes: &[u8]) -> Result<StoredTerm, IndexError> {
    if bytes.len() < TERM_RECORD_HEAD_SIZE {
        return Err(IndexError::BufferTooSmall { need: TERM_RECORD_HEAD_SIZE, have: bytes.len() });
    }
    let head: TermRecordHead = bytemuck::pod_read_unaligned(&bytes[..TERM_RECORD_HEAD_SIZE]);
    let body = &bytes[TERM_RECORD_HEAD_SIZE..];
    match (head.kind, head.flags) {
        (TERM_KIND_ATTR, 0) => {
            let value = Value::decode(&mut CborReader::new(body))?;
            Ok(StoredTerm::Attr(AttrTerm { key: TagId::new(head.key), value, node: None }))
        }
        (TERM_KIND_ATTR, TERM_FLAG_PATH_NODE) if body.len() > 8 => {
            let parent = u64::from_le_bytes(body[..8].try_into().expect("8 bytes"));
            let component = Value::decode(&mut CborReader::new(&body[8..]))?;
            if !matches!(component, Value::Text(_)) {
                return Err(IndexError::CorruptTermRecord("a hierarchy node's component is not a text"));
            }
            // The full path is built from the parents when the key's separator is known.
            let node = PathNode { parent, component: component.clone() };
            Ok(StoredTerm::Attr(AttrTerm { key: TagId::new(head.key), value: component, node: Some(node) }))
        }
        (TERM_KIND_RELATION, 0) if body.len() == 8 => Ok(StoredTerm::Relation(RelationTerm {
            predicate: TagId::new(head.key),
            target: ObjectId::from_u64(u64::from_le_bytes(body.try_into().expect("8 bytes"))),
        })),
        _ => Err(IndexError::CorruptTermRecord("not an inline attribute or relation term")),
    }
}

#[cfg(test)]
mod tests {
    use mimisbrunnr_storage::{
        FileBlockDevice,
        region::{Region, bare_check, bare_pointer},
    };
    use tempfile::TempDir;

    use super::*;

    const KEY: TagId = TagId::new(7);
    const REGION_SIZE: u64 = 256 * 1024;

    fn object(local: u64) -> ObjectId {
        ObjectId::from_parts(0, local)
    }

    fn device(dir: &TempDir) -> Arc<dyn BlockDevice> {
        Arc::new(FileBlockDevice::open(&dir.path().join("terms.img"), 2 << 20).unwrap())
    }

    /// The n-gram candidates of `pattern`, read without error.
    fn candidates(index: &TermIndex, key: TagId, pattern: &str) -> Option<RoaringTreemap> {
        index.gram_candidates(key, pattern).unwrap()
    }

    /// The union of a read's posting lists.
    fn united(postings: Result<Vec<Cow<'_, RoaringTreemap>>, IndexError>) -> RoaringTreemap {
        union(postings.unwrap())
    }

    /// Assert `(key, value)` on object `local`, its roll-ups too, as the engine does.
    fn set(index: &mut TermIndex, key: TagId, value: Value, local: u64) -> u64 {
        let term_id = index.intern(key, &value).unwrap();
        index.add_posting(term_id, object(local)).unwrap();
        for rollup in index.rollups_covering(term_id).unwrap() {
            index.add_rollup_posting(&rollup, object(local)).unwrap();
        }
        term_id
    }

    fn locals(objects: Result<RoaringTreemap, IndexError>) -> Vec<u32> {
        objects.unwrap().iter().map(|id| id as u32).collect()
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

        let record = encode_term_record(&AttrTerm { key: KEY, value: Value::Int(42), node: None }).unwrap();
        assert_eq!(record, [1, 0, 0, 0, 7, 0, 0, 0, 0x82, 0x01, 0x18, 0x2a, 0, 0, 0, 0]);
        let node = PathNode { parent: 0x1_0000_0002, component: Value::Text("a".into()) };
        let record = encode_term_record(&AttrTerm { key: KEY, value: Value::Text("/a".into()), node: Some(node) }).unwrap();
        // Head with TERM_FLAG_PATH_NODE, the parent, then the component's encoding.
        assert_eq!(record[..16], [1, TERM_FLAG_PATH_NODE, 0, 0, 7, 0, 0, 0, 2, 0, 0, 0, 1, 0, 0, 0]);
        assert_eq!(record.len() % 8, 0);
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
        assert!(index.lookup(KEY, &Value::Int(42)).unwrap().is_empty());
        assert!(index.lookup(TagId::new(8), &Value::Int(-42)).unwrap().is_empty());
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

    /// Every value interned in `index` with the one object it was set on, checked
    /// against range and prefix queries — before and after a flush and reopen.
    fn ranges_and_prefixes_match(index: &TermIndex, everything: &[(Value, u32)]) {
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

    #[test]
    fn ranges_and_prefixes_match_a_full_scan_in_memory_and_through_the_trees() {
        let mut index = TermIndex::new();
        let mut everything: Vec<(Value, u32)> = Vec::new();
        let mut add = |index: &mut TermIndex, value: Value, local: u32| {
            set(index, KEY, value.clone(), u64::from(local));
            everything.push((value, local));
        };
        for (local, number) in [-10i64, -1, 0, 3, 7, 100].iter().enumerate() {
            add(&mut index, Value::Int(*number), local as u32);
        }
        for (offset, number) in [-2.5f64, 0.0, 1.5, 9.25].iter().enumerate() {
            add(&mut index, Value::Float(*number), 100 + offset as u32);
        }
        for (offset, stamp) in [10i64, 20, 30].iter().enumerate() {
            add(&mut index, Value::Timestamp(*stamp), 200 + offset as u32);
        }
        let texts = ["apple", "apricot", "banana", "abcdefghijklmnZ", "abcdefghijklmnAA", "abcdefghijklmnBBBB", "abcdefghijklmn"];
        for (offset, text) in texts.iter().enumerate() {
            add(&mut index, Value::Text((*text).into()), 300 + offset as u32);
        }
        ranges_and_prefixes_match(&index, &everything);
        let dir = TempDir::new().unwrap();
        let device = device(&dir);
        flush(&mut index, &device);
        assert_eq!(index.held_entries(), 0, "a flush leaves nothing held");
        ranges_and_prefixes_match(&index, &everything);
        let back = load(&device, index.next_term_id()).unwrap();
        ranges_and_prefixes_match(&back, &everything);
    }

    #[test]
    fn regions_round_trip_with_inline_and_tree_held_postings() {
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
        for local in 0..9 {
            index.add_tag_member(TagId::new(3), ObjectId::from_parts(1, (1 << 33) + local)).unwrap();
        }
        index.add_tag_member(TagId::new(4), object(5)).unwrap();
        let target = ObjectId::from_parts(1, 77);
        let relation = index.intern_relation(TagId::new(11), target).unwrap();
        assert_eq!(index.intern_relation(TagId::new(11), target).unwrap(), relation);
        index.add_posting(relation, object(2)).unwrap();
        flush(&mut index, &device);

        let back = load(&device, index.next_term_id()).unwrap();
        assert_eq!(back.held_entries(), 0, "nothing read at load");
        assert_eq!(back.relation(relation).unwrap(), Some((TagId::new(11), target)));
        assert_eq!(back.relation_term_id(TagId::new(11), target).unwrap(), Some(relation));
        assert!(back.term_objects(relation).unwrap().unwrap().contains(object(2).to_u64()));
        assert_eq!(back.tags().unwrap(), [TagId::new(3), TagId::new(4)]);
        assert!(back.tag_contains(TagId::new(3), ObjectId::from_parts(1, (1 << 33) + 8)).unwrap());
        assert_eq!(back.term_objects(many).unwrap().unwrap().len(), 20, "read from the tree on demand");
        assert_eq!(back.term(many).unwrap(), Some((KEY, Value::Text("many".into()))));
        assert_eq!(locals(back.lookup(KEY, &Value::Blob(vec![9; 200]))), [3]);
        assert_eq!(back.term_count().unwrap(), 5);
        assert_eq!(back.held_entries(), 0, "reads keep nothing");
    }

    #[test]
    fn promotion_at_the_fifth_object_and_demotion_at_two_move_postings() {
        let dir = TempDir::new().unwrap();
        let device = device(&dir);
        let mut index = TermIndex::new();
        let tag = TagId::new(9);
        let in_tree = |index: &TermIndex| !index.dictionary[&DictKey::tag(tag)].inline;
        for local in 1..=4 {
            index.add_tag_member(tag, object(local)).unwrap();
        }
        assert!(!in_tree(&index), "four objects stay inline");
        index.add_tag_member(tag, object(5)).unwrap();
        assert!(in_tree(&index), "the fifth promotes");
        flush(&mut index, &device);
        assert_eq!(tree_members(&index.postings_tree, u64::from(tag.raw())).unwrap().1.len(), 1);
        index.remove_tag_member(tag, object(5)).unwrap();
        index.remove_tag_member(tag, object(4)).unwrap();
        assert!(in_tree(&index), "three stay in the tree");
        index.remove_tag_member(tag, object(3)).unwrap();
        assert!(!in_tree(&index), "two demote");
        flush(&mut index, &device);
        assert!(tree_members(&index.postings_tree, u64::from(tag.raw())).unwrap().1.is_empty(), "the container is whited out");
        let back = load(&device, index.next_term_id()).unwrap();
        assert_eq!(back.tag_members(tag).unwrap().iter().collect::<Vec<_>>(), [1, 2]);
    }

    #[test]
    fn a_change_to_a_tree_held_list_rewrites_only_its_changed_window() {
        let dir = TempDir::new().unwrap();
        let device = device(&dir);
        let mut index = TermIndex::new();
        let tag = TagId::new(9);
        let spread = |window: u64| ObjectId::from_parts(0, window << 16);
        for window in 0..10 {
            index.add_tag_member(tag, spread(window)).unwrap();
        }
        assert_eq!(flush(&mut index, &device), 10, "a container per window");
        let mut back = load(&device, index.next_term_id()).unwrap();
        back.add_tag_member(tag, ObjectId::from_parts(0, (3 << 16) | 1)).unwrap();
        assert_eq!(flush(&mut back, &device), 1, "window 3 alone");
        back.remove_tag_member(tag, spread(7)).unwrap();
        assert_eq!(flush(&mut back, &device), 1, "window 7's whiteout");
        let reopened = load(&device, back.next_term_id()).unwrap();
        let members = reopened.tag_members(tag).unwrap();
        assert_eq!(members.len(), 10);
        assert!(members.contains(ObjectId::from_parts(0, (3 << 16) | 1).to_u64()) && !members.contains(spread(7).to_u64()));
    }

    #[test]
    fn a_term_on_20000_scattered_objects_splits_the_postings_tree_and_one_more_rewrites_one_container() {
        let dir = TempDir::new().unwrap();
        let device: Arc<dyn BlockDevice> = Arc::new(FileBlockDevice::open(&dir.path().join("scattered.img"), 64 << 20).unwrap());
        let mut place = mimisbrunnr_storage::region::sequential_placer(0);
        let mut index = TermIndex::new();
        let tag = TagId::new(9);
        // Half of them from node 1 with local ids above 2³².
        let scattered = |index: u64| {
            let local = index.wrapping_mul(0x9E37_79B9) % (1 << 40);
            ObjectId::from_u64(if index.is_multiple_of(2) { local } else { (1 << 48) | (1 << 32) | local })
        };
        for number in 0..20_000 {
            index.add_tag_member(tag, scattered(number)).unwrap();
        }
        let expected = index.tag_members(tag).unwrap();
        assert_eq!(index.flush_to_regions(&device, &mut place).unwrap(), containers_of(&expected).len());
        assert!(index.postings_regions().unwrap().nodes.len() > 2, "leaves under a root");
        assert_eq!(index.tag_members(tag).unwrap(), expected);

        let added = ObjectId::from_u64(1 << 40);
        index.add_tag_member(tag, added).unwrap();
        assert_eq!(index.flush_to_regions(&device, &mut place).unwrap(), 1);
        index.remove_tag_member(tag, added).unwrap();
        assert_eq!(index.flush_to_regions(&device, &mut place).unwrap(), 1, "a whiteout");
        assert_eq!(index.flush_to_regions(&device, &mut place).unwrap(), 0);
        let roots = [index.dictionary_regions(), index.table_regions(), index.postings_regions()].map(|tree| tree.unwrap().root);
        let [dictionary, table, postings] = roots.each_ref().map(Some);
        let back = TermIndex::load_from_trees(&device, &bare_check, dictionary, table, postings, 0, u64::MAX).unwrap();
        assert_eq!(back.tag_members(tag).unwrap(), expected);
    }

    /// Flush `index`; a first flush places the trees it writes in the first regions.
    fn flush(index: &mut TermIndex, device: &Arc<dyn BlockDevice>) -> usize {
        index.flush_to_regions(device, &mut mimisbrunnr_storage::region::sequential_placer(0)).unwrap()
    }

    /// The one-region tree of `kind` among the first regions.
    fn root_of(device: &Arc<dyn BlockDevice>, kind: BtreeKind) -> Option<NodePtr> {
        let offset = (0..3).map(|slot| slot * REGION_SIZE).find(|offset| Region::open(device, *offset, kind).is_ok())?;
        Some(bare_pointer(offset).unwrap())
    }

    fn load(device: &Arc<dyn BlockDevice>, next_term_id: u64) -> Result<TermIndex, IndexError> {
        let [dictionary, table, postings] =
            [BtreeKind::TermDictionary, BtreeKind::TermTable, BtreeKind::Postings].map(|kind| root_of(device, kind));
        TermIndex::load_from_trees(device, &bare_check, dictionary.as_ref(), table.as_ref(), postings.as_ref(), next_term_id, u64::MAX)
    }

    fn grammed(hierarchy_sep: Option<char>) -> TermIndex {
        let mut index = TermIndex::new();
        index.set_key_options(&BTreeMap::from([(KEY, KeyOptions { hierarchy_sep, ngram: 3, single: false })]));
        index
    }

    /// Whether any n-gram entry changed since the last flush.
    fn grams_dirty(index: &TermIndex) -> bool {
        index.dictionary_tree.dirty().iter().any(|dict_key| dict_key.kind == TERM_KIND_NGRAM)
    }

    #[test]
    fn a_thousand_objects_with_one_name_touch_the_grams_once() {
        let dir = TempDir::new().unwrap();
        let device = device(&dir);
        let mut index = grammed(None);
        let name = Value::Text("aphex twin".into());
        let term_id = set(&mut index, KEY, name.clone(), 0);
        assert!(grams_dirty(&index), "interning the value posts its grams");
        flush(&mut index, &device);
        for local in 1..1_000 {
            assert_eq!(set(&mut index, KEY, name.clone(), local), term_id);
        }
        assert!(!grams_dirty(&index), "object writes never touch n-gram postings");
        assert_eq!(candidates(&index, KEY, "x tw").unwrap().iter().collect::<Vec<_>>(), [term_id]);
        assert_eq!(candidates(&index, KEY, "tw"), None, "shorter than a gram");
        assert!(candidates(&index, KEY, "zzz").unwrap().is_empty());
        assert_eq!(candidates(&index, TagId::new(8), "aph"), None, "no n-grams on that key");
    }

    #[test]
    fn a_reclaimed_value_leaves_every_gram_and_grams_round_trip() {
        let dir = TempDir::new().unwrap();
        let device = device(&dir);
        let mut index = grammed(None);
        let twin = set(&mut index, KEY, Value::Text("aphex twin".into()), 1);
        let twins = set(&mut index, KEY, Value::Text("twin peaks".into()), 2);
        assert_eq!(candidates(&index, KEY, "twin").unwrap().iter().collect::<Vec<_>>(), [twin, twins]);
        index.remove_from_grams(twin).unwrap();
        assert_eq!(candidates(&index, KEY, "twin").unwrap().iter().collect::<Vec<_>>(), [twins]);
        assert!(candidates(&index, KEY, "aphex").unwrap().is_empty(), "gone from every gram");
        flush(&mut index, &device);

        let mut back = load(&device, index.next_term_id()).unwrap();
        back.set_key_options(&BTreeMap::from([(KEY, KeyOptions { hierarchy_sep: None, ngram: 3, single: false })]));
        assert_eq!(candidates(&back, KEY, "peak").unwrap().iter().collect::<Vec<_>>(), [twins]);
        assert_eq!(candidates(&back, KEY, "twin").unwrap().iter().collect::<Vec<_>>(), [twins]);
    }

    #[test]
    fn a_hierarchical_keys_grams_are_of_its_components() {
        let mut index = grammed(Some('/'));
        let leaf = set(&mut index, KEY, Value::Text("/usr/lib/libfoo.so".into()), 1);
        assert_eq!(candidates(&index, KEY, "libf").unwrap().iter().collect::<Vec<_>>(), [leaf]);
        let lib = node(&index, "/usr/lib");
        assert_eq!(candidates(&index, KEY, "lib").unwrap().iter().collect::<Vec<_>>(), [lib, leaf]);
        assert!(candidates(&index, KEY, "r/l").unwrap().is_empty(), "no gram spans a separator");
    }

    #[test]
    fn under_matches_a_full_scan_over_a_hundred_thousand_paths() {
        let mut index = paths();
        let mut values = Vec::new();
        for top in 0..10 {
            for middle in 0..100 {
                for leaf in 0..100 {
                    let path = format!("/d{top}/s{middle}/f{leaf}");
                    set(&mut index, KEY, Value::Text(path.clone()), values.len() as u64);
                    values.push(path);
                }
            }
        }
        for path in ["", "/d3", "/d3/s42", "/d3/s42/f7", "/d9/s99", "/nowhere"] {
            let expected: RoaringTreemap = values
                .iter()
                .enumerate()
                .filter(|(_, value)| *value == path || value.starts_with(&format!("{path}/")))
                .map(|(local, _)| object(local as u64).to_u64())
                .collect();
            let postings = index.under_postings(KEY, &Value::Text(path.into())).unwrap();
            assert!(postings.len() as u64 <= 1 + ROLLUP_THRESHOLD, "`{path}` reads {} posting lists", postings.len());
            assert_eq!(union(postings), expected, "`{path}`");
        }
    }

    #[test]
    fn contains_across_separators_follows_the_split_rule() {
        let mut index = paths();
        let values = [
            "/usr/lib/libc.so",     // `lib` then `libc…`
            "/usr/xlib/libcrypto",  // a component ending in `lib`
            "/lib/libc",            // at the top
            "/usr/lib/x/libc",      // not adjacent
            "/usr/libfoo/libc",     // `libfoo` does not end in `lib`
            "/usr/lib/blibc",       // `blibc` does not start with `libc`
            "/usr/lib/libc/deeper", // below a match
        ];
        for (local, value) in values.iter().enumerate() {
            set(&mut index, KEY, Value::Text((*value).into()), local as u64);
        }
        let matched = |pattern: &str| -> Vec<u32> { locals(Ok(united(index.contains_postings(KEY, pattern)))) };
        assert_eq!(matched("lib/libc"), [0, 1, 2, 6]);
        assert_eq!(matched("usr/lib/libc"), [0, 6], "an interior part is a whole component");
        assert_eq!(matched("b/x/l"), [3]);
        assert_eq!(matched("libc"), [0, 1, 2, 3, 4, 5, 6], "no separator: any component containing it");
    }

    fn paths() -> TermIndex {
        let mut index = TermIndex::new();
        index.set_hierarchies(BTreeMap::from([(KEY, '/')]));
        index
    }

    /// The node `path` names, walked component by component.
    fn node(index: &TermIndex, path: &str) -> u64 {
        index.term_id_of(KEY, &Value::Text(path.into())).unwrap().unwrap()
    }

    fn components(index: &TermIndex, parent: u64) -> Vec<String> {
        index.children(KEY, parent).unwrap().into_iter().map(|(_, component)| component.as_text().unwrap().to_owned()).collect()
    }

    #[test]
    fn a_hundred_thousand_paths_under_a_shared_prefix_store_each_shared_component_once() {
        let mut index = paths();
        for local in 0..100_000 {
            set(&mut index, KEY, Value::Text(format!("/data/set/file-{local}")), local);
        }
        assert_eq!(index.term_count().unwrap(), 100_003, "\"\", data and set once, then one leaf per path");
        assert_eq!(components(&index, 0), [""]);
        assert_eq!(components(&index, node(&index, "")), ["data"]);
        assert_eq!(components(&index, node(&index, "/data")), ["set"]);
        let set_node = node(&index, "/data/set");
        assert_eq!(index.children(KEY, set_node).unwrap().len(), 100_000, "one level, one dictionary range");
        let leaf = node(&index, "/data/set/file-7");
        assert_eq!(index.term(leaf).unwrap(), Some((KEY, Value::Text("/data/set/file-7".into()))));
        assert_eq!(locals(index.lookup(KEY, &Value::Text("/data/set/file-7".into()))), [7]);

        // Every node above the leaves has a roll-up; the subtree query reads one posting list.
        assert!(index.rollup_of(set_node).unwrap().is_some());
        assert_eq!(index.rollups_covering(leaf).unwrap().len(), 3);
        let subtree = index.subtree_postings(node(&index, "/data")).unwrap();
        assert_eq!(subtree.len(), 1);
        assert_eq!(subtree[0].len(), 100_000, "the roll-up was built from the postings below it");
    }

    #[test]
    fn a_subtree_query_reads_at_most_the_threshold_below_each_roll_up() {
        let mut index = paths();
        // Ten groups of twenty files: each group below the threshold, `/d` above it.
        for group in 0..10 {
            for file in 0..20 {
                set(&mut index, KEY, Value::Text(format!("/d/g{group}/f{file}")), group * 20 + file);
            }
        }
        let group = node(&index, "/d/g3");
        assert_eq!(index.rollup_of(group).unwrap(), None);
        assert_eq!(index.subtree_postings(group).unwrap().len(), 21, "the group and its twenty files");
        let d = node(&index, "/d");
        assert!(index.rollup_of(d).unwrap().is_some());
        let subtree = index.subtree_postings(d).unwrap();
        assert!(subtree.len() as u64 <= ROLLUP_THRESHOLD);
        assert_eq!(union(subtree).len(), 200);
    }

    #[test]
    fn lowering_the_roll_up_threshold_gives_the_nodes_now_past_it_their_roll_ups() {
        let mut index = paths();
        for file in 0..10 {
            set(&mut index, KEY, Value::Text(format!("/d/f{file}")), file);
        }
        let d = node(&index, "/d");
        assert_eq!(index.rollup_of(d).unwrap(), None, "10 nodes below: under the default 64");
        index.set_rollup_threshold(8).unwrap();
        let rollup = index.rollup_of(d).unwrap().expect("past 8 now");
        assert_eq!(index.rollup_objects(&rollup).unwrap().unwrap().len(), 10);
        set(&mut index, KEY, Value::Text("/e/a/b/c/d/e/f/g/h/i".into()), 50);
        assert!(index.rollup_of(node(&index, "/e")).unwrap().is_some(), "new paths follow the threshold in force");
    }

    #[test]
    fn hierarchy_nodes_and_roll_ups_round_trip_and_values_split_at_every_separator() {
        let dir = TempDir::new().unwrap();
        let device = device(&dir);
        let mut index = paths();
        for local in 0..70 {
            set(&mut index, KEY, Value::Text(format!("/r/x{local}")), local);
        }
        let relative = set(&mut index, KEY, Value::Text("r/x1".into()), 100);
        let doubled = set(&mut index, KEY, Value::Text("/r//x1/".into()), 101);
        assert_ne!(relative, node(&index, "/r/x1"), "a leading separator is a component");
        assert_eq!(index.term(doubled).unwrap().unwrap().1, Value::Text("/r//x1/".into()), "read back byte for byte");
        let rollup_before = index.rollup_of(node(&index, "/r")).unwrap();
        assert!(rollup_before.is_some());
        flush(&mut index, &device);

        let mut back = load(&device, index.next_term_id()).unwrap();
        back.set_hierarchies(BTreeMap::from([(KEY, '/')]));
        assert_eq!(back.term(doubled).unwrap(), Some((KEY, Value::Text("/r//x1/".into()))), "the path rebuilt from the parents");
        let r = node(&back, "/r");
        let rollup = back.rollup_of(r).unwrap();
        assert_eq!(rollup, rollup_before);
        assert_eq!(back.rollup_objects(&rollup.unwrap()).unwrap().unwrap().len(), 71);
        assert_eq!(components(&back, r).len(), 71, "x0..x69 and the empty component of //");
        let mut more = back.clone();
        assert_eq!(more.intern(KEY, &Value::Text("/r/x5".into())).unwrap(), node(&back, "/r/x5"));
    }

    #[test]
    fn trees_never_written_load_empty_and_the_counter_never_drops_below_the_first_id() {
        let dir = TempDir::new().unwrap();
        let device = device(&dir);
        let index = TermIndex::load_from_trees(&device, &bare_check, None, None, None, 0, 0).unwrap();
        assert_eq!(index, TermIndex::new());
    }

    #[test]
    fn a_flush_ahead_of_the_committed_counter_restores_the_flushed_one() {
        let dir = TempDir::new().unwrap();
        let device = device(&dir);
        let mut index = TermIndex::new();
        let first = set(&mut index, KEY, Value::Int(1), 1);
        flush(&mut index, &device);
        // The committed root still names the counter from before the flush.
        let mut back = load(&device, FIRST_ALLOCATED_TERM_ID).unwrap();
        assert_eq!(back.next_term_id(), index.next_term_id());
        assert_eq!(back.term_count().unwrap(), 1, "the counter entry is no term");
        assert_ne!(back.intern(KEY, &Value::Int(2)).unwrap(), first, "a new value never takes a flushed id");
    }

    #[test]
    fn removing_the_last_posting_keeps_the_term_and_its_id() {
        let mut index = TermIndex::new();
        let term_id = set(&mut index, KEY, Value::Int(1), 1);
        assert!(index.remove_posting(term_id, object(1)).unwrap());
        assert!(index.lookup(KEY, &Value::Int(1)).unwrap().is_empty());
        assert_eq!(index.intern(KEY, &Value::Int(1)).unwrap(), term_id);
        assert_eq!(index.intern(KEY, &Value::Int(2)).unwrap(), term_id + 1);
    }
}
