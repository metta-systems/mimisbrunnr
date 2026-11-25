# Specification documents — completed

- SPEC24: no `#[repr(C, packed)]` in `crates/` or `validation/`; the legacy structs whose numbers sit off their natural alignment (`BlockHeader` `generation`/`lsn`, `KvBucketEntry::value_hash`, `KvBucketBlock`/`KvHashBucketHeader` `entry_count`, `BackpointerKey::bucket_no`) hold them as little-endian byte arrays behind accessors, byte images and size assertions unchanged; readers borrow fields instead of `{ … }` copies. Reads still copy through `bytemuck::pod_read_unaligned` until SPEC26.
- BTREE-DESIGN§1.6 specifies inline prefix bytes and `FIXED` / `VARINT` value sizes in `SortedRunKeyFormat`.
- ONTOLOGY-DESIGN§1 specifies the ontology as one image per snapshot.
- SUBSCRIPTIONS-DESIGN§1 specifies the per-record subscription tree and boot-derived `next_id`.
- SPEC1: format sections carry no phase labels, item IDs, TODOs or history wording (SUBSCRIPTIONS-DESIGN§1, BTREE-DESIGN§1.1, INDEX-DESIGN chunk-list layout, ONTOLOGY-DESIGN§1).
- SPEC2: BTREE-DESIGN§1.3 specifies `min_key` / `max_key` maintenance per write kind, without naming code.
- SPEC3: SPECIFICATION-DESIGN§6.2–6.3 summarise the object record and its content locator (all content kinds, `modified_ns` / `state_ns`) and link METADATA-DESIGN§1.1–1.2.
- SPEC9: SPECIFICATION-DESIGN§9.3 states the owner-derived HCTR2 tweaks (object, chunk hash, packed block) and how chunk deduplication precedes encryption.
- SPEC25: every persisted CBOR record has a positional, versioned listing — `Query` (QUERY-DESIGN§1.2), ontology records and `StoragePolicy` (ONTOLOGY-DESIGN§1), `PlacementRuleRecord` with each kind's parameters (POOL-DESIGN§1.3), `SubscriptionRecord` (SUBSCRIPTIONS-DESIGN§1), `DowngradeLog` (FORMAT-DESIGN§15.5); FORMAT-DESIGN§1.6 states that first-version fields have no default. Still open with their owners: `Cursor` (CLUSTER-D7), `ScanRecord` kinds (RECONCILE9), `ErrorEntry.kind` (POOL-D5).
- SPEC26: on-disk structs are borrowed in place from 8-aligned buffers through `mimisbrunnr_storage::{view, view_slice, read_aligned}` (`crates/storage/src/pod.rs`, test `view_borrows_aligned_and_refuses_misaligned_or_short`); `region::Value` holds each value in its own 8-aligned buffer and `Region::entries` returns it; the only `pod_read_unaligned` left are the four misaligned legacy forward-leaf reads in `crates/index/src/forward_index.rs`, marked `TODO(INDEX14)`.
