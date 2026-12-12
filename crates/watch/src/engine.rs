//! [`SubscriptionEngine`] — SPECIFICATION-DESIGN§11.3.
//!
//! Maintains an inverted `tag → [subscription_id]` index and dispatches
//! [`WatchEvent`]s to per-subscription pending queues. The engine layer
//! wires the executor and the WAL replay logic; this crate is
//! purely the in-memory bookkeeping.
//!
//! ## Persistence
//!
//! On disk the engine occupies one 256 KiB BTREE-DESIGN§1 B+ tree region of
//! [`BtreeKind::Subscriptions`]. The directory holds one entry per
//! subscription in an ordinary [`Region`] run, keyed by
//! [`SubscriptionsKey`] `(SubscriptionId, snapshot)` (BTREE-DESIGN§1.6) with
//! the value bytes being the CBOR-serialised [`PersistedSub`] (the spec's
//! `SubscriptionRecord`). `next_id` is not persisted — it's
//! re-derived at load time from `max(loaded_ids) + 1`.
//!
//! `cached_result`, the full-id membership as a serialised roaring treemap,
//! rides inline in the record's CBOR.
//!
//! TODO(SUBSCRIPTION1): membership in the `SubscriptionMembers` tree of
//! posting containers, so per-sub cursor mutations don't rewrite it whole.

use std::{
    collections::{BTreeSet, HashMap, VecDeque},
    sync::Arc,
};

use mimisbrunnr_index::{LiveTree, RoaringTreemap};
use mimisbrunnr_ontology::OntologyState;
use mimisbrunnr_storage::{
    BlockDevice, BtreeKind, JournalPin, StorageError,
    region::{FieldKind, Placer, Region, RegionKey, RegionParams},
};
use mimisbrunnr_types::{
    ChangeInterest, HybridTimestamp, NodeId, ObjectId, Query, SubscriptionId, SubscriptionState,
    TagId, WatchEvent,
};
use serde::{Deserialize, Serialize};

use crate::{
    error::WatchError,
    event::EventKind,
    subscription::{Retention, Subscription},
};

/// 256 KiB region size in bytes (matches the spec's 18-bit
/// `region_size_log2`). Engine code sizes the on-disk slot from this.
#[allow(dead_code)] // not yet consumed by the engine layout.
pub const SUBSCRIPTIONS_REGION_SIZE: u64 = 256 * 1024;
const REGION_SIZE_LOG2: u8 = 18;

/// An object's membership key: its full id.
#[inline]
fn member_key(oid: ObjectId) -> u64 {
    oid.to_u64()
}

/// Build a `HybridTimestamp` from a wall-clock nanosecond reading. The
/// engine layer can override `node_id` later if it needs to attribute
/// events to a specific cluster node — for this crate's mutation hooks the
/// node id is `0` (matches the `HybridTimestamp::zero()` sentinel).
#[inline]
fn hlc(ts_ns: i64) -> HybridTimestamp {
    HybridTimestamp::new(ts_ns, 0, 0 as NodeId)
}

/// Recursive tag extractor over a [`Query`] (SPECIFICATION-DESIGN§11.3 inverted index
/// maintenance). Pulls every `TagId` that appears anywhere in the query
/// tree — `HasTag`, `HasKey`, `HasAttr.key`, `Related.predicate`, plus all
/// children of `And` / `Or` / `Not`.
pub fn extract_tags(query: &Query) -> Vec<TagId> {
    let mut out: BTreeSet<TagId> = BTreeSet::new();
    walk(query, &mut out);
    out.into_iter().collect()
}

fn walk(query: &Query, out: &mut BTreeSet<TagId>) {
    match query {
        Query::HasTag { tag, .. } => {
            out.insert(*tag);
        }
        Query::HasKey(key) | Query::HasAttr { key, .. } | Query::Under { key, .. } => {
            out.insert(*key);
        }
        Query::Related { predicate, .. } => {
            out.insert(*predicate);
        }
        Query::And(qs) | Query::Or(qs) => {
            for q in qs {
                walk(q, out);
            }
        }
        Query::Not(inner) => walk(inner, out),
    }
}

/// Inverted-index-driven dispatcher. SPECIFICATION-DESIGN§11.3.
#[derive(Debug, Default)]
pub struct SubscriptionEngine {
    pub subscriptions: HashMap<SubscriptionId, Subscription>,
    pub tag_to_subs: HashMap<TagId, Vec<SubscriptionId>>,
    pub pending_events: HashMap<SubscriptionId, VecDeque<WatchEvent>>,
    pub next_id: SubscriptionId,
    /// The subscriptions tree's long-lived node and the records changed since its flush.
    tree: LiveTree<SubscriptionsKey>,
}

/// The tree key of subscription `id`'s record.
fn record_key(id: SubscriptionId) -> SubscriptionsKey {
    SubscriptionsKey { id, snapshot: 0 }
}

impl SubscriptionEngine {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a new subscription. SPECIFICATION-DESIGN§11.4 atomic subscribe + snapshot.
    ///
    /// `initial_result` is the result of evaluating `query` *at the same LSN
    /// that the engine layer sampled `current_lsn` from*. Any mutation
    /// recorded after `current_lsn` will be delivered as an event.
    pub fn register(
        &mut self,
        name: String,
        query: Query,
        interest: ChangeInterest,
        retention: Retention,
        initial_result: RoaringTreemap,
        current_lsn: u64,
    ) -> SubscriptionId {
        self.next_id = self.next_id.wrapping_add(1);
        let id = self.next_id;

        // Inverted index: every tag mentioned in the query points at this sub.
        for tag in extract_tags(&query) {
            self.tag_to_subs.entry(tag).or_default().push(id);
        }

        let sub = Subscription::new(
            id,
            name,
            query,
            interest,
            retention,
            current_lsn,
            initial_result,
        );
        self.subscriptions.insert(id, sub);
        self.pending_events.insert(id, VecDeque::new());
        self.tree.touch(record_key(id));
        id
    }

    /// Unregister a subscription. Cleans the inverted index and the pending
    /// queue.
    pub fn unregister(&mut self, id: SubscriptionId) -> Result<(), WatchError> {
        let sub = self
            .subscriptions
            .remove(&id)
            .ok_or(WatchError::UnknownSubscription(id))?;
        for tag in extract_tags(&sub.query) {
            if let Some(list) = self.tag_to_subs.get_mut(&tag) {
                list.retain(|sid| *sid != id);
                if list.is_empty() {
                    self.tag_to_subs.remove(&tag);
                }
            }
        }
        self.pending_events.remove(&id);
        self.tree.touch(record_key(id));
        Ok(())
    }

    /// Pause a live subscription (SPECIFICATION-DESIGN§11.7 Active → Dormant).
    pub fn pause(&mut self, id: SubscriptionId) {
        if let Some(sub) = self.subscriptions.get_mut(&id) {
            sub.state = SubscriptionState::Dormant;
            self.tree.touch(record_key(id));
        }
    }

    /// Resume a dormant subscription. Live events flow again from the
    /// current cursor position.
    pub fn resume(&mut self, id: SubscriptionId) {
        if let Some(sub) = self.subscriptions.get_mut(&id) {
            sub.state = SubscriptionState::Active;
            self.tree.touch(record_key(id));
        }
    }

    /// Pull-style consumer API: drain and clear the pending queue.
    pub fn drain(&mut self, id: SubscriptionId) -> Vec<WatchEvent> {
        match self.pending_events.get_mut(&id) {
            Some(q) => q.drain(..).collect(),
            None => Vec::new(),
        }
    }

    /// Set the cursor (LSN of last delivered event). Used by the engine
    /// layer when it has finished replaying the WAL during catch-up.
    // TODO(SUBSCRIPTION6): wire WAL scan in engine.
    pub fn set_cursor(&mut self, id: SubscriptionId, lsn: u64) -> Result<(), WatchError> {
        let sub = self
            .subscriptions
            .get_mut(&id)
            .ok_or(WatchError::UnknownSubscription(id))?;
        sub.cursor = lsn;
        self.tree.touch(record_key(id));
        Ok(())
    }

    /// Refresh the inverted index against a new ontology snapshot
    /// (SPECIFICATION-DESIGN§11.8 ontology-aware subscriptions). Re-derives every
    /// subscription's tag set — picking up any newly-installed implications
    /// for `HasTag { direct: false }` clauses.
    pub fn refresh_ontology_links(&mut self, ontology: &OntologyState) {
        self.tag_to_subs.clear();
        // Snapshot ids — we mutate `tag_to_subs` while iterating subs.
        let ids: Vec<SubscriptionId> = self.subscriptions.keys().copied().collect();
        for id in ids {
            let query = self.subscriptions[&id].query.clone();
            for tag in tags_for_indexing(&query, ontology) {
                self.tag_to_subs.entry(tag).or_default().push(id);
            }
        }
    }

    // ------------------------------------------------------------------
    // Mutation hooks. Called by the engine layer as objects mutate.
    // ------------------------------------------------------------------

    /// Tag added to `oid`. For each subscription whose query references
    /// `tag`, recompute membership and emit the appropriate event.
    pub fn on_tag_added(&mut self, oid: ObjectId, tag: TagId, lsn: u64, ts_ns: i64) {
        let sub_ids = self.tag_to_subs.get(&tag).cloned().unwrap_or_default();
        let timestamp = hlc(ts_ns);
        for sid in sub_ids {
            self.handle_tag_added(sid, oid, tag, lsn, timestamp);
        }
    }

    fn handle_tag_added(
        &mut self,
        sid: SubscriptionId,
        oid: ObjectId,
        tag: TagId,
        lsn: u64,
        timestamp: HybridTimestamp,
    ) {
        let Some(sub) = self.subscriptions.get_mut(&sid) else {
            return;
        };
        if !sub.is_active() {
            return;
        }
        let key = member_key(oid);
        let was_member = sub.cached_result.contains(key);
        // For `HasTag(t)` (and queries like `Related`
        // where this single tag is sufficient), adding the tag transitions
        // the object into the matching set. For arbitrary boolean queries,
        // the engine layer is expected to call `set_membership` directly.
        // TODO(SUBSCRIPTION3): full query re-evaluation in this hook.
        let emitted = if !was_member {
            sub.cached_result.insert(key);
            emit(
                sub,
                self.pending_events.entry(sid).or_default(),
                lsn,
                ChangeInterest::ENTERED,
                WatchEvent::Entered { oid, timestamp },
            )
        } else {
            emit(
                sub,
                self.pending_events.entry(sid).or_default(),
                lsn,
                ChangeInterest::TAG_ADDED,
                WatchEvent::TagAdded { oid, tag, timestamp },
            )
        };
        if !was_member || emitted {
            self.tree.touch(record_key(sid));
        }
    }

    /// Tag removed from `oid`. Mirrors [`Self::on_tag_added`].
    pub fn on_tag_removed(&mut self, oid: ObjectId, tag: TagId, lsn: u64, ts_ns: i64) {
        let sub_ids = self.tag_to_subs.get(&tag).cloned().unwrap_or_default();
        let timestamp = hlc(ts_ns);
        for sid in sub_ids {
            self.handle_tag_removed(sid, oid, tag, lsn, timestamp);
        }
    }

    fn handle_tag_removed(
        &mut self,
        sid: SubscriptionId,
        oid: ObjectId,
        tag: TagId,
        lsn: u64,
        timestamp: HybridTimestamp,
    ) {
        let Some(sub) = self.subscriptions.get_mut(&sid) else {
            return;
        };
        if !sub.is_active() {
            return;
        }
        let key = member_key(oid);
        let was_member = sub.cached_result.contains(key);
        if was_member {
            // Conservative for `HasTag(t)`: removing the watched tag means
            // the object no longer matches. Boolean queries must be
            // re-evaluated by the engine layer.
            // TODO(SUBSCRIPTION3): full query re-evaluation in this hook.
            sub.cached_result.remove(key);
            // Emit TagRemoved first (the spec lets a sub care about both),
            // then Exited, but masked individually by `interest`.
            let queue = self.pending_events.entry(sid).or_default();
            if sub.interest.contains(ChangeInterest::TAG_REMOVED) {
                queue.push_back(WatchEvent::TagRemoved { oid, tag, timestamp });
                apply_retention(sub, queue);
                sub.cursor = lsn;
            }
            if sub.interest.contains(ChangeInterest::EXITED) {
                queue.push_back(WatchEvent::Exited { oid, timestamp });
                apply_retention(sub, queue);
                sub.cursor = lsn;
            }
            self.tree.touch(record_key(sid));
        }
    }

    /// New object created. Visible to every subscription whose query is
    /// already satisfied by this object — but with no per-object tag info
    /// available, we emit `Created` to every subscription that requested
    /// it. (The engine layer disambiguates with the proper executor.)
    pub fn on_object_created(&mut self, oid: ObjectId, lsn: u64, ts_ns: i64) {
        let timestamp = hlc(ts_ns);
        let ids: Vec<SubscriptionId> = self.subscriptions.keys().copied().collect();
        for sid in ids {
            let Some(sub) = self.subscriptions.get_mut(&sid) else {
                continue;
            };
            if !sub.is_active() {
                continue;
            }
            if emit(
                sub,
                self.pending_events.entry(sid).or_default(),
                lsn,
                ChangeInterest::CREATED,
                WatchEvent::Created { oid, timestamp },
            ) {
                self.tree.touch(record_key(sid));
            }
        }
    }

    /// Object deleted. Emits `Deleted` to every active subscription that
    /// currently lists `oid` as a member, and removes it from each
    /// `cached_result`.
    pub fn on_object_deleted(&mut self, oid: ObjectId, lsn: u64, ts_ns: i64) {
        let timestamp = hlc(ts_ns);
        let key = member_key(oid);
        let ids: Vec<SubscriptionId> = self.subscriptions.keys().copied().collect();
        for sid in ids {
            let Some(sub) = self.subscriptions.get_mut(&sid) else {
                continue;
            };
            if !sub.is_active() {
                continue;
            }
            if sub.cached_result.contains(key) {
                sub.cached_result.remove(key);
                emit(
                    sub,
                    self.pending_events.entry(sid).or_default(),
                    lsn,
                    ChangeInterest::DELETED,
                    WatchEvent::Deleted { oid, timestamp },
                );
                self.tree.touch(record_key(sid));
            }
        }
    }

    /// Object content changed. Visible only to subscriptions where `oid` is
    /// already in the matching set.
    pub fn on_content_changed(&mut self, oid: ObjectId, lsn: u64, ts_ns: i64) {
        let timestamp = hlc(ts_ns);
        let key = member_key(oid);
        let ids: Vec<SubscriptionId> = self.subscriptions.keys().copied().collect();
        for sid in ids {
            let Some(sub) = self.subscriptions.get_mut(&sid) else {
                continue;
            };
            if !sub.is_active() {
                continue;
            }
            if sub.cached_result.contains(key)
                && emit(
                    sub,
                    self.pending_events.entry(sid).or_default(),
                    lsn,
                    ChangeInterest::CONTENT_CHANGED,
                    WatchEvent::ContentChanged { oid, timestamp },
                )
            {
                self.tree.touch(record_key(sid));
            }
        }
    }

    /// Override the membership bitmap for a subscription. The engine layer
    /// uses this when it has re-evaluated a complex boolean query against a
    /// fresh state and wants the watch crate's cached_result to match.
    pub fn set_membership(
        &mut self,
        id: SubscriptionId,
        new_members: RoaringTreemap,
    ) -> Result<(), WatchError> {
        let sub = self
            .subscriptions
            .get_mut(&id)
            .ok_or(WatchError::UnknownSubscription(id))?;
        sub.cached_result = new_members;
        self.tree.touch(record_key(id));
        Ok(())
    }

    /// Advance per-subscription debounce timers. A no-op shim for now;
    /// debouncing flushes are SUBSCRIPTION4. Provided so that callers can
    /// wire it without reaching into private state later.
    // TODO(SUBSCRIPTION4): implement per-sub debounce flush here.
    pub fn tick(&mut self, _now_ns: i64) {}

    // ------------------------------------------------------------------
    // Persistence (SUBSCRIPTIONS-DESIGN§1).
    // ------------------------------------------------------------------

    /// Serialise the durable engine state as a single CBOR blob. Kept
    /// for callers / tests that want a single-buffer image of the
    /// engine (e.g. snapshot transport). The on-disk persistence path
    /// goes through [`Self::flush_to_region`].
    ///
    /// Skips the in-memory `pending_events` queue (SPECIFICATION-DESIGN§11.5:
    /// pending events are recovered by WAL replay, not by replaying a
    /// snapshot).
    pub fn serialise(&self) -> Result<Vec<u8>, WatchError> {
        let records = self.snapshot_records()?;
        let mut buf = Vec::new();
        ciborium::ser::into_writer(&records, &mut buf)
            .map_err(|e| WatchError::CborEncode(e.to_string()))?;
        Ok(buf)
    }

    /// Restore from a CBOR list-of-records produced by
    /// [`Self::serialise`]. `next_id` is rederived from the maximum
    /// loaded id + 1.
    pub fn deserialise(bytes: &[u8]) -> Result<Self, WatchError> {
        let records: Vec<PersistedSub> = ciborium::de::from_reader(bytes)
            .map_err(|e| WatchError::CborDecode(e.to_string()))?;
        Self::from_records(records)
    }

    /// Persist the subscriptions to the 256 KiB [`Region`] of
    /// [`BtreeKind::Subscriptions`] at byte `offset` on `device`: one entry per
    /// subscription, keyed by [`SubscriptionsKey`] `(SubscriptionId, snapshot)`,
    /// the value the CBOR byte image of its [`PersistedSub`]. The region stays
    /// open across flushes; each appends one run of the records changed since
    /// the last, a removed subscription as a whiteout. Returns the entries written.
    pub fn flush_to_region(&mut self, device: &Arc<dyn BlockDevice>, place: &mut Placer<'_>) -> Result<usize, WatchError> {
        let subscriptions = &self.subscriptions;
        let current = |key: &SubscriptionsKey| subscriptions.get(&key.id).map(encode_record).transpose();
        let all = |_: &LiveTree<SubscriptionsKey>| {
            let mut ids: Vec<SubscriptionId> = subscriptions.keys().copied().collect();
            ids.sort_unstable();
            ids.into_iter().map(|id| Ok((record_key(id), encode_record(&subscriptions[&id])?))).collect()
        };
        self.tree.flush(device, place, region_params(), current, all)
    }

    /// The subscription changes not yet flushed are journaled at or before `lsn`.
    pub fn note_journaled(&mut self, lsn: u64) {
        self.tree.note(lsn);
    }

    /// The journal pin over the subscription changes not yet flushed.
    pub fn pin(&self) -> &JournalPin {
        self.tree.pin()
    }

    /// The subscriptions tree's region, once read or written.
    pub fn region(&self) -> Option<&Region> {
        self.tree.region()
    }

    /// Read the in-memory state from the 256 KiB region at byte
    /// `offset` on `device`. An all-zero (never-written) region returns
    /// [`Self::default`].
    // TODO(SUBSCRIPTION1): subscription records are few and resident; membership
    // containers are what reads through the cache.
    pub fn load_from_region(device: &Arc<dyn BlockDevice>, offset: u64) -> Result<Self, WatchError> {
        let mut probe = [0u8; 8];
        device.read_at(offset, &mut probe)?;
        if probe.iter().all(|&b| b == 0) {
            return Ok(Self::default());
        }
        let region = Region::open(device, offset, BtreeKind::Subscriptions)?;
        let mut records: Vec<PersistedSub> = Vec::new();
        for (_key, record_bytes) in region.entries::<_, SubscriptionsKey>(device)? {
            let record: PersistedSub = ciborium::de::from_reader(record_bytes.as_bytes())
                .map_err(|e| WatchError::CborDecode(e.to_string()))?;
            records.push(record);
        }
        let mut engine = Self::from_records(records)?;
        engine.tree = LiveTree::opened(region, Arc::clone(device));
        Ok(engine)
    }

    /// Build the sorted list of per-subscription records; sorting is by id
    /// (deterministic order, irrespective of `HashMap` iteration).
    fn snapshot_records(&self) -> Result<Vec<PersistedSub>, WatchError> {
        let mut subs = self.subscriptions.values().map(persisted).collect::<Result<Vec<_>, _>>()?;
        subs.sort_by_key(|s| s.id);
        Ok(subs)
    }

    /// Reconstruct an engine from a record list. `next_id` is rederived
    /// as `max(ids)` (or `0` on an empty list); [`Self::register`]
    /// pre-bumps before use, so `next_id` ends up equal to the
    /// **last assigned id** rather than the next unused one. See
    /// SUBSCRIPTIONS-DESIGN§1.
    fn from_records(records: Vec<PersistedSub>) -> Result<Self, WatchError> {
        let next_id = records.iter().map(|r| r.id).max().unwrap_or(0);
        let mut engine = SubscriptionEngine {
            next_id,
            ..SubscriptionEngine::default()
        };
        for rec in records {
            let cached_result = RoaringTreemap::deserialize_from(rec.cached_result.as_slice())
                .map_err(|e| WatchError::Bitmap(e.to_string()))?;
            for tag in extract_tags(&rec.query) {
                engine.tag_to_subs.entry(tag).or_default().push(rec.id);
            }
            let sub = Subscription {
                id: rec.id,
                name: rec.name,
                query: rec.query,
                interest: rec.interest,
                cursor: rec.cursor,
                state: rec.state,
                retention: rec.retention,
                debounce_ms: rec.debounce_ms,
                cached_result,
            };
            engine.subscriptions.insert(rec.id, sub);
            engine.pending_events.insert(rec.id, VecDeque::new());
        }
        Ok(engine)
    }
}

// -------------------------------------------------------------------------
// Helpers.
// -------------------------------------------------------------------------

/// Push `event` onto `queue` if `interest` includes `kind`. Applies the
/// subscription's retention policy and bumps the cursor.
/// The on-disk record of `sub`.
fn persisted(sub: &Subscription) -> Result<PersistedSub, WatchError> {
    let mut bitmap_bytes = Vec::with_capacity(sub.cached_result.serialized_size());
    sub.cached_result.serialize_into(&mut bitmap_bytes).map_err(|e| WatchError::Bitmap(e.to_string()))?;
    Ok(PersistedSub {
        id: sub.id,
        name: sub.name.clone(),
        query: sub.query.clone(),
        interest: sub.interest,
        cursor: sub.cursor,
        state: sub.state,
        retention: sub.retention,
        debounce_ms: sub.debounce_ms,
        cached_result: bitmap_bytes,
    })
}

/// The CBOR value bytes of `sub`'s record.
fn encode_record(sub: &Subscription) -> Result<Vec<u8>, WatchError> {
    let mut record_bytes = Vec::new();
    ciborium::ser::into_writer(&persisted(sub)?, &mut record_bytes).map_err(|e| WatchError::CborEncode(e.to_string()))?;
    Ok(record_bytes)
}

fn emit(
    sub: &mut Subscription,
    queue: &mut VecDeque<WatchEvent>,
    lsn: u64,
    kind: ChangeInterest,
    event: WatchEvent,
) -> bool {
    if !sub.interest.contains(kind) {
        return false;
    }
    queue.push_back(event);
    apply_retention(sub, queue);
    sub.cursor = lsn;
    true
}

fn apply_retention(sub: &Subscription, queue: &mut VecDeque<WatchEvent>) {
    match sub.retention {
        Retention::Unlimited => {}
        Retention::AtMostOnce => {
            // Drop the *oldest* if anything would queue beyond 1.
            while queue.len() > 1 {
                queue.pop_front();
            }
        }
        Retention::Bounded { max_events } => {
            let cap = max_events as usize;
            while queue.len() > cap {
                queue.pop_front();
            }
        }
    }
}

/// Tags to index a subscription against, taking ontology closures into
/// account for `HasTag { direct: false }` clauses (SPECIFICATION-DESIGN§11.8): a
/// tag implying the clause's tag brings its members. Otherwise identical to
/// [`extract_tags`].
fn tags_for_indexing(query: &Query, ontology: &OntologyState) -> Vec<TagId> {
    let mut out: BTreeSet<TagId> = BTreeSet::new();
    walk_with_ontology(query, ontology, &mut out);
    out.into_iter().collect()
}

fn walk_with_ontology(query: &Query, ontology: &OntologyState, out: &mut BTreeSet<TagId>) {
    match query {
        Query::HasTag { tag, direct: true } => {
            out.insert(*tag);
        }
        Query::HasTag { tag, direct: false } => {
            // `tag` itself plus every tag whose implication chain ends at it
            // ("car implies vehicle": a `vehicle` clause watches `car` too).
            out.insert(*tag);
            for other in ontology.dag.tags() {
                if other != *tag && ontology.dag.is_a(other, *tag) {
                    out.insert(other);
                }
            }
        }
        Query::HasKey(key) | Query::HasAttr { key, .. } | Query::Under { key, .. } => {
            out.insert(*key);
        }
        Query::Related { predicate, .. } => {
            out.insert(*predicate);
        }
        Query::And(qs) | Query::Or(qs) => {
            for q in qs {
                walk_with_ontology(q, ontology, out);
            }
        }
        Query::Not(inner) => walk_with_ontology(inner, ontology, out),
    }
}

// -------------------------------------------------------------------------
// On-disk wire types (SUBSCRIPTIONS-DESIGN§1).
// -------------------------------------------------------------------------

/// B+ tree key for the subscriptions directory: `(SubscriptionId,
/// snapshot)` per SUBSCRIPTIONS-DESIGN§1.
///
/// Snapshots are deferred to SNAPSHOT2; every key written today carries
/// `snapshot = 0`. The field is on-disk now so SNAPSHOT2 won't need a layout
/// break.
/// The derived `Ord` compares `id` then `snapshot`, matching the
/// [`RegionKey`] field order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SubscriptionsKey {
    pub id: u64,
    pub snapshot: u32,
}

impl RegionKey for SubscriptionsKey {
    const FIELDS: &'static [FieldKind] = &[FieldKind::Unsigned, FieldKind::Unsigned];

    fn field_values(&self, out: &mut [u64]) {
        out[0] = self.id;
        out[1] = self.snapshot as u64;
    }

    fn from_field_values(fields: &[u64]) -> Result<Self, StorageError> {
        let snapshot = u32::try_from(fields[1])
            .map_err(|_| StorageError::RegionCorrupt("subscriptions key snapshot out of range"))?;
        Ok(Self {
            id: fields[0],
            snapshot,
        })
    }
}

fn region_params() -> RegionParams {
    RegionParams {
        kind: BtreeKind::Subscriptions,
        level: 0,
        region_size_log2: REGION_SIZE_LOG2,
        node_seq: 0,
        created_lsn: 0,
    }
}

/// Per-subscription on-disk record (the spec's
/// `SubscriptionRecord`). Serialised via CBOR into the value bytes of
/// its [`SubscriptionsKey`] entry. Mirrors [`Subscription`] modulo
/// the roaring-bitmap proxy (`cached_result` carries the
/// `RoaringTreemap::serialize_into` byte image; externalization to a
/// INDEX-DESIGN§3.2 `TagBitmap` is SUBSCRIPTION1).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PersistedSub {
    /// Subscription id.
    pub id: SubscriptionId,
    /// Human-readable name.
    pub name: String,
    /// Query AST.
    pub query: Query,
    /// Subscribed change kinds.
    pub interest: ChangeInterest,
    /// Last delivered LSN.
    pub cursor: u64,
    /// Subscription state.
    pub state: SubscriptionState,
    /// Retention policy.
    pub retention: Retention,
    /// Debounce window in milliseconds (`None` = no debounce).
    pub debounce_ms: Option<u32>,
    /// Raw roaring-bitmap bytes (its built-in serializer handles
    /// run-length containers etc. — CBOR's array-of-u32 would balloon
    /// the size).
    pub cached_result: Vec<u8>,
}

// -------------------------------------------------------------------------
// Re-export for tests / consumers that build events manually.
// -------------------------------------------------------------------------

#[allow(dead_code)]
#[doc(hidden)]
pub fn _event_kind_for(ev: &WatchEvent) -> EventKind {
    EventKind::from(ev)
}

#[cfg(test)]
mod tests {
    use mimisbrunnr_ontology::{OntologyModule, TagDefinition, TagSemantics};

    use super::*;

    fn t(id: u32) -> TagId {
        TagId::new(id)
    }

    fn oid(local: u64) -> ObjectId {
        ObjectId::from_parts(0, local)
    }

    fn fresh() -> SubscriptionEngine {
        SubscriptionEngine::new()
    }

    fn label(name: &str) -> TagDefinition {
        TagDefinition {
            id: TagId::new(0),
            name: name.into(),
            semantics: TagSemantics::Label,
            collection: Default::default(),
            key_options: Default::default(),
            implies: vec![],
            storage: None,
        }
    }

    #[test]
    fn extract_tags_complex_query() {
        let q = Query::And(vec![
            Query::has_tag(t(1)),
            Query::Or(vec![
                Query::has_tag(t(2)),
                Query::Not(Box::new(Query::has_tag(t(3)))),
            ]),
        ]);
        assert_eq!(extract_tags(&q), vec![t(1), t(2), t(3)]);
    }

    #[test]
    fn extract_tags_covers_all_variants() {
        let q = Query::And(vec![
            Query::has_tag(t(10)),
            Query::HasAttr {
                key: t(20),
                op: mimisbrunnr_types::CmpOp::Eq,
                value: mimisbrunnr_types::Value::Int(1),
            },
            Query::Related {
                predicate: t(30),
                target: oid(99),
            },
            Query::HasKey(t(40)),
        ]);
        assert_eq!(extract_tags(&q), vec![t(10), t(20), t(30), t(40)]);
    }

    #[test]
    fn register_populates_inverted_index() {
        let mut e = fresh();
        let id = e.register(
            "all-a".into(),
            Query::has_tag(t(1)),
            ChangeInterest::ALL,
            Retention::default(),
            RoaringTreemap::new(),
            0,
        );
        assert_eq!(e.tag_to_subs.get(&t(1)), Some(&vec![id]));
    }

    #[test]
    fn tag_added_emits_entered_with_correct_payload() {
        let mut e = fresh();
        let id = e.register(
            "watch-a".into(),
            Query::has_tag(t(1)),
            ChangeInterest::ALL,
            Retention::default(),
            RoaringTreemap::new(),
            0,
        );
        e.on_tag_added(oid(7), t(1), 100, 1_700_000_000_000);
        let events = e.drain(id);
        assert_eq!(events.len(), 1);
        match &events[0] {
            WatchEvent::Entered { oid: o, timestamp } => {
                assert_eq!(*o, oid(7));
                assert_eq!(timestamp.physical_ns, 1_700_000_000_000);
            }
            other => panic!("expected Entered, got {other:?}"),
        }
        // Cursor advanced to the LSN of the delivered event.
        assert_eq!(e.subscriptions[&id].cursor, 100);
    }

    #[test]
    fn tag_removed_emits_exited() {
        let mut e = fresh();
        let mut initial = RoaringTreemap::new();
        initial.insert(member_key(oid(7)));
        let id = e.register(
            "watch-a".into(),
            Query::has_tag(t(1)),
            ChangeInterest::ALL,
            Retention::default(),
            initial,
            0,
        );
        e.on_tag_removed(oid(7), t(1), 200, 0);
        let events = e.drain(id);
        // ALL covers TAG_REMOVED + EXITED → both delivered.
        assert!(events.iter().any(|ev| matches!(ev, WatchEvent::TagRemoved { .. })));
        assert!(events.iter().any(|ev| matches!(ev, WatchEvent::Exited { .. })));
    }

    #[test]
    fn change_interest_masks_exited() {
        let mut e = fresh();
        let mut initial = RoaringTreemap::new();
        initial.insert(member_key(oid(7)));
        let id = e.register(
            "entered-only".into(),
            Query::has_tag(t(1)),
            ChangeInterest::ENTERED, // explicitly NOT EXITED / TAG_REMOVED
            Retention::default(),
            initial,
            0,
        );
        e.on_tag_removed(oid(7), t(1), 200, 0);
        let events = e.drain(id);
        assert!(events.is_empty(), "got unexpected events: {events:?}");
    }

    #[test]
    fn drain_clears_queue() {
        let mut e = fresh();
        let id = e.register(
            "x".into(),
            Query::has_tag(t(1)),
            ChangeInterest::ALL,
            Retention::default(),
            RoaringTreemap::new(),
            0,
        );
        e.on_tag_added(oid(1), t(1), 1, 0);
        e.on_tag_added(oid(2), t(1), 2, 0);
        assert_eq!(e.drain(id).len(), 2);
        assert!(e.drain(id).is_empty());
    }

    #[test]
    fn pause_blocks_events_resume_unblocks() {
        let mut e = fresh();
        let id = e.register(
            "x".into(),
            Query::has_tag(t(1)),
            ChangeInterest::ALL,
            Retention::default(),
            RoaringTreemap::new(),
            0,
        );
        e.pause(id);
        e.on_tag_added(oid(1), t(1), 5, 0);
        assert!(e.drain(id).is_empty());
        e.resume(id);
        e.on_tag_added(oid(2), t(1), 6, 0);
        let events = e.drain(id);
        assert_eq!(events.len(), 1);
    }

    #[test]
    fn unregister_cleans_inverted_index() {
        let mut e = fresh();
        let id = e.register(
            "x".into(),
            Query::has_tag(t(1)),
            ChangeInterest::ALL,
            Retention::default(),
            RoaringTreemap::new(),
            0,
        );
        e.unregister(id).unwrap();
        assert!(!e.tag_to_subs.contains_key(&t(1)));
        // Future events for that tag don't reference the dead id.
        e.on_tag_added(oid(1), t(1), 1, 0);
        assert!(!e.pending_events.contains_key(&id));
    }

    #[test]
    fn unregister_unknown_errors() {
        let mut e = fresh();
        let err = e.unregister(999).unwrap_err();
        assert!(matches!(err, WatchError::UnknownSubscription(999)));
    }

    #[test]
    fn object_created_delivers_to_active_subs() {
        let mut e = fresh();
        let id = e.register(
            "x".into(),
            Query::has_tag(t(1)),
            ChangeInterest::CREATED,
            Retention::default(),
            RoaringTreemap::new(),
            0,
        );
        e.on_object_created(oid(99), 1, 0);
        let events = e.drain(id);
        assert_eq!(events.len(), 1);
        assert!(matches!(events[0], WatchEvent::Created { .. }));
    }

    #[test]
    fn content_changed_only_for_members() {
        let mut e = fresh();
        let mut initial = RoaringTreemap::new();
        initial.insert(member_key(oid(1)));
        let id = e.register(
            "x".into(),
            Query::has_tag(t(1)),
            ChangeInterest::CONTENT_CHANGED,
            Retention::default(),
            initial,
            0,
        );
        e.on_content_changed(oid(1), 5, 0);
        e.on_content_changed(oid(2), 6, 0); // not a member
        let events = e.drain(id);
        assert_eq!(events.len(), 1);
        assert_eq!(
            match &events[0] {
                WatchEvent::ContentChanged { oid, .. } => *oid,
                _ => unreachable!(),
            },
            oid(1)
        );
    }

    #[test]
    fn object_deleted_clears_membership() {
        let mut e = fresh();
        let mut initial = RoaringTreemap::new();
        initial.insert(member_key(oid(1)));
        let id = e.register(
            "x".into(),
            Query::has_tag(t(1)),
            ChangeInterest::DELETED,
            Retention::default(),
            initial,
            0,
        );
        e.on_object_deleted(oid(1), 7, 0);
        let events = e.drain(id);
        assert_eq!(events.len(), 1);
        assert!(!e.subscriptions[&id]
            .cached_result
            .contains(member_key(oid(1))));
    }

    #[test]
    fn cursor_setter() {
        let mut e = fresh();
        let id = e.register(
            "x".into(),
            Query::has_tag(t(1)),
            ChangeInterest::ALL,
            Retention::default(),
            RoaringTreemap::new(),
            0,
        );
        e.set_cursor(id, 9_999).unwrap();
        assert_eq!(e.subscriptions[&id].cursor, 9_999);
        assert!(matches!(
            e.set_cursor(404, 1),
            Err(WatchError::UnknownSubscription(404))
        ));
    }

    #[test]
    fn retention_bounded_drops_oldest() {
        let mut e = fresh();
        let id = e.register(
            "x".into(),
            Query::has_tag(t(1)),
            ChangeInterest::ALL,
            Retention::Bounded { max_events: 2 },
            RoaringTreemap::new(),
            0,
        );
        for i in 1..=5u64 {
            e.on_tag_added(oid(i), t(1), i, 0);
        }
        let events = e.drain(id);
        assert_eq!(events.len(), 2);
    }

    #[test]
    fn cbor_round_trip() {
        let mut e = fresh();
        let mut bm = RoaringTreemap::new();
        bm.insert(1);
        bm.insert(2);
        bm.insert(3);
        let id = e.register(
            "persisted".into(),
            Query::And(vec![Query::has_tag(t(1)), Query::has_tag(t(2))]),
            ChangeInterest::ALL,
            Retention::Bounded { max_events: 8 },
            bm,
            42,
        );
        let bytes = e.serialise().unwrap();
        let back = SubscriptionEngine::deserialise(&bytes).unwrap();
        assert_eq!(back.subscriptions.len(), 1);
        let s = &back.subscriptions[&id];
        assert_eq!(s.cursor, 42);
        assert_eq!(s.cached_result.len(), 3);
        // Inverted index reconstructed.
        assert!(back.tag_to_subs.contains_key(&t(1)));
        assert!(back.tag_to_subs.contains_key(&t(2)));
    }

    #[test]
    fn ontology_aware_indexes_via_the_tag_s_closure() {
        // ontology: car implies vehicle; subscription on HasTag(vehicle).
        let mut state = OntologyState::new();
        let module = OntologyModule {
            id: "core".into(),
            version: "0.1".into(),
            name: "core".into(),
            tags: vec![label("vehicle"), label("car")],
            implications: vec![("car".into(), "vehicle".into())],
            relations: vec![],
            value_rules: vec![],
        };
        state.install(module).unwrap();
        let vehicle = state.names["vehicle"];
        let car = state.names["car"];

        let mut e = fresh();
        let id = e.register(
            "vehicles".into(),
            Query::has_tag(vehicle),
            ChangeInterest::ALL,
            Retention::default(),
            RoaringTreemap::new(),
            0,
        );
        e.refresh_ontology_links(&state);
        // Subscription is now indexed against both `car` and `vehicle`.
        assert!(e.tag_to_subs.get(&vehicle).unwrap().contains(&id));
        assert!(e.tag_to_subs.get(&car).unwrap().contains(&id));
    }

    // ----- B+ tree region round-trip (native path) -----

    use mimisbrunnr_storage::{FileBlockDevice, region::RunEntry};
    use tempfile::TempDir;

    fn fresh_device() -> (TempDir, Arc<dyn BlockDevice>) {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("subscriptions.bin");
        let dev: Arc<dyn BlockDevice> = Arc::new(FileBlockDevice::open(&path, 1 << 20).unwrap());
        (dir, dev)
    }

    #[test]
    fn mutating_one_of_a_thousand_subscriptions_appends_a_one_entry_run() {
        let (_dir, dev) = fresh_device();
        let mut e = fresh();
        let ids: Vec<SubscriptionId> = (0..1000u32)
            .map(|index| {
                let query = Query::has_tag(t(index % 7 + 1));
                e.register(format!("sub-{index}"), query, ChangeInterest::ALL, Retention::Unlimited, RoaringTreemap::new(), 0)
            })
            .collect();
        assert_eq!(e.flush_to_region(&dev, &mut mimisbrunnr_storage::region::placer_at(0)).unwrap(), 1000);
        let runs = e.region().unwrap().run_count();
        assert_eq!(e.flush_to_region(&dev, &mut mimisbrunnr_storage::region::placer_at(0)).unwrap(), 0, "nothing changed, nothing written");

        e.pause(ids[500]);
        assert_eq!(e.flush_to_region(&dev, &mut mimisbrunnr_storage::region::placer_at(0)).unwrap(), 1, "only the paused subscription's record");
        assert_eq!(e.region().unwrap().run_count(), runs + 1);
        e.unregister(ids[7]).unwrap();
        assert_eq!(e.flush_to_region(&dev, &mut mimisbrunnr_storage::region::placer_at(0)).unwrap(), 1, "a whiteout for the removed one");

        let back = SubscriptionEngine::load_from_region(&dev, 0).unwrap();
        assert_eq!(back.subscriptions.len(), 999);
        assert!(!back.subscriptions.contains_key(&ids[7]));
        assert_eq!(back.subscriptions[&ids[500]].state, SubscriptionState::Dormant);
        assert!(ids.iter().filter(|id| ![ids[7], ids[500]].contains(id)).all(|id| back.subscriptions[id].state == SubscriptionState::Active));
    }

    #[test]
    fn watch_region_round_trip_empty_returns_default() {
        let (_dir, dev) = fresh_device();
        let e = SubscriptionEngine::load_from_region(&dev, 0).unwrap();
        assert!(e.subscriptions.is_empty());
    }

    #[test]
    fn watch_region_round_trip_preserves_subscriptions() {
        let (_dir, dev) = fresh_device();
        let mut e = fresh();
        let mut bm1 = RoaringTreemap::new();
        bm1.insert(10);
        bm1.insert(11);
        let id1 = e.register(
            "alpha".into(),
            Query::And(vec![Query::has_tag(t(1)), Query::has_tag(t(2))]),
            ChangeInterest::ALL,
            Retention::Bounded { max_events: 8 },
            bm1,
            42,
        );
        let id2 = e.register(
            "beta".into(),
            Query::has_tag(t(3)),
            ChangeInterest::TAG_ADDED,
            Retention::AtMostOnce,
            RoaringTreemap::new(),
            7,
        );
        let next_before = e.next_id;

        e.flush_to_region(&dev, &mut mimisbrunnr_storage::region::placer_at(0)).unwrap();
        let back = SubscriptionEngine::load_from_region(&dev, 0).unwrap();

        assert_eq!(back.subscriptions.len(), 2);
        assert_eq!(back.next_id, next_before);
        let s1 = &back.subscriptions[&id1];
        assert_eq!(s1.cursor, 42);
        assert_eq!(s1.cached_result.len(), 2);
        let s2 = &back.subscriptions[&id2];
        assert_eq!(s2.cursor, 7);
        // Inverted tag index reconstructed.
        assert!(back.tag_to_subs.get(&t(1)).unwrap().contains(&id1));
        assert!(back.tag_to_subs.get(&t(3)).unwrap().contains(&id2));
    }

    #[test]
    fn watch_region_round_trip_single_subscription() {
        let (_dir, dev) = fresh_device();
        let mut e = fresh();
        let id = e.register(
            "solo".into(),
            Query::has_tag(t(99)),
            ChangeInterest::ALL,
            Retention::default(),
            RoaringTreemap::new(),
            0,
        );
        e.flush_to_region(&dev, &mut mimisbrunnr_storage::region::placer_at(0)).unwrap();
        let back = SubscriptionEngine::load_from_region(&dev, 0).unwrap();
        assert_eq!(back.subscriptions.len(), 1);
        assert!(back.subscriptions.contains_key(&id));
    }

    #[test]
    fn watch_region_overwrite_replaces_state() {
        let (_dir, dev) = fresh_device();
        let mut first = fresh();
        first.register(
            "old".into(),
            Query::has_tag(t(1)),
            ChangeInterest::ALL,
            Retention::default(),
            RoaringTreemap::new(),
            0,
        );
        first.flush_to_region(&dev, &mut mimisbrunnr_storage::region::placer_at(0)).unwrap();

        let mut second = fresh();
        let id = second.register(
            "fresh".into(),
            Query::has_tag(t(99)),
            ChangeInterest::ALL,
            Retention::default(),
            RoaringTreemap::new(),
            0,
        );
        second.flush_to_region(&dev, &mut mimisbrunnr_storage::region::placer_at(0)).unwrap();

        let back = SubscriptionEngine::load_from_region(&dev, 0).unwrap();
        assert_eq!(back.subscriptions.len(), 1);
        assert_eq!(back.subscriptions[&id].name, "fresh");
    }

    #[test]
    fn watch_region_round_trip_many_subs() {
        let (_dir, dev) = fresh_device();
        let mut e = fresh();
        for i in 1..=50u32 {
            e.register(
                format!("sub-{i}"),
                Query::has_tag(t(i)),
                ChangeInterest::ALL,
                Retention::default(),
                RoaringTreemap::new(),
                i as u64,
            );
        }
        e.flush_to_region(&dev, &mut mimisbrunnr_storage::region::placer_at(0)).unwrap();
        let back = SubscriptionEngine::load_from_region(&dev, 0).unwrap();
        assert_eq!(back.subscriptions.len(), 50);
        // next_id should equal the last assigned id (50; pre-bump
        // allocator semantics).
        assert_eq!(back.next_id, 50);
        // Inverted tag index reconstructed for every sub.
        for i in 1..=50u32 {
            assert!(
                back.tag_to_subs.get(&t(i)).is_some_and(|v| v.contains(&(i as u64))),
                "sub-{i} missing from inverted index",
            );
        }
    }

    #[test]
    fn watch_region_next_id_derived_from_max() {
        // Pre-bump allocator semantics: next_id == last assigned id,
        // not last + 1. After load, the next register() bumps to
        // max + 1.
        let (_dir, dev) = fresh_device();
        let mut e = fresh();
        e.register(
            "a".into(),
            Query::has_tag(t(1)),
            ChangeInterest::ALL,
            Retention::default(),
            RoaringTreemap::new(),
            0,
        );
        e.register(
            "b".into(),
            Query::has_tag(t(2)),
            ChangeInterest::ALL,
            Retention::default(),
            RoaringTreemap::new(),
            0,
        );
        assert_eq!(e.next_id, 2);
        e.flush_to_region(&dev, &mut mimisbrunnr_storage::region::placer_at(0)).unwrap();
        let mut back = SubscriptionEngine::load_from_region(&dev, 0).unwrap();
        assert_eq!(back.next_id, 2, "derived from max(ids)");
        let id3 = back.register(
            "c".into(),
            Query::has_tag(t(3)),
            ChangeInterest::ALL,
            Retention::default(),
            RoaringTreemap::new(),
            0,
        );
        assert_eq!(id3, 3, "next register allocates max+1");
    }

    #[test]
    fn watch_region_empty_pool_next_id_zero() {
        let (_dir, dev) = fresh_device();
        let e = SubscriptionEngine::load_from_region(&dev, 0).unwrap();
        assert_eq!(e.next_id, 0);
        let mut e = e;
        let first_id = e.register(
            "first".into(),
            Query::has_tag(t(1)),
            ChangeInterest::ALL,
            Retention::default(),
            RoaringTreemap::new(),
            0,
        );
        assert_eq!(first_id, 1);
    }

    #[test]
    fn watch_region_stores_cbor_records_in_one_ordinary_run() {
        let (_dir, dev) = fresh_device();
        let mut e = fresh();
        // A single subscription: one variable-length CBOR value.
        let id = e.register(
            "only".into(),
            Query::has_tag(t(7)),
            ChangeInterest::ALL,
            Retention::default(),
            RoaringTreemap::new(),
            0,
        );
        e.flush_to_region(&dev, &mut mimisbrunnr_storage::region::placer_at(0)).unwrap();

        let region = Region::open(&dev, 0, BtreeKind::Subscriptions).unwrap();
        assert_eq!(region.run_count(), 1);
        let record_bytes = region
            .lookup(&dev, &SubscriptionsKey { id, snapshot: 0 })
            .unwrap()
            .expect("subscription entry missing");
        let record: PersistedSub = ciborium::de::from_reader(record_bytes.as_bytes()).unwrap();
        assert_eq!(record.id, id);
        assert_eq!(record.name, "only");
    }

    #[test]
    fn watch_region_kind_mismatch_detected() {
        // Writing as Subscriptions then trying to read as a different
        // BtreeKind must fail.
        let (_dir, dev) = fresh_device();
        let mut e = fresh();
        e.register(
            "x".into(),
            Query::has_tag(t(1)),
            ChangeInterest::ALL,
            Retention::default(),
            RoaringTreemap::new(),
            0,
        );
        e.flush_to_region(&dev, &mut mimisbrunnr_storage::region::placer_at(0)).unwrap();
        let err = Region::open(&dev, 0, BtreeKind::TermTable).unwrap_err();
        assert!(
            matches!(
                err,
                StorageError::RegionKindMismatch { expected, actual }
                    if expected == BtreeKind::TermTable as u16
                        && actual == BtreeKind::Subscriptions as u16
            ),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn watch_region_load_rejects_other_kind() {
        let (_dir, dev) = fresh_device();
        let params = RegionParams {
            kind: BtreeKind::Ontology,
            ..region_params()
        };
        let mut region = Region::create_in_place(&dev, 0, params, &[]).unwrap();
        region
            .append_entries(&dev, 0, &[(0u32, RunEntry::Value(b"not a subscription"))])
            .unwrap();
        let err = SubscriptionEngine::load_from_region(&dev, 0).err();
        assert!(
            matches!(
                err,
                Some(WatchError::Storage(StorageError::RegionKindMismatch { expected, actual }))
                    if expected == BtreeKind::Subscriptions as u16
                        && actual == BtreeKind::Ontology as u16
            ),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn subscriptions_key_region_key_round_trip() {
        let k = SubscriptionsKey {
            id: 0xDEAD_BEEF_CAFE_BABE,
            snapshot: 7,
        };
        let mut fields = [0u64; 2];
        k.field_values(&mut fields);
        assert_eq!(fields, [0xDEAD_BEEF_CAFE_BABE, 7]);
        let recovered = SubscriptionsKey::from_field_values(&fields).unwrap();
        assert_eq!(recovered, k);
        assert!(SubscriptionsKey::from_field_values(&[1, u64::from(u32::MAX) + 1]).is_err());
    }
}
