# Metadata tables — implementation plan

Design: [metadata-design.md](metadata-design.md) · Decisions: [metadata-decisions.md](metadata-decisions.md) · Order: [operations-plan.md](operations-plan.md)

## Radix trees

- [ ] **METADATA8 — Content map.** The shared snapshot-aware `BtreeKind::ContentMap` tree keyed `(oid, end_offset, snapshot)` with one 88-byte `ChunkEntry` shape for every chunk — hash, lengths, flags, replicas and generation tags (METADATA-DESIGN§1.3); a record moves from `Extent` to `Chunks` on its second chunk or first partial overwrite; `AppendChunks`, `ReplaceChunks` and `TruncateChunks` replay; overwrites rewrite the chunks they touch and whiteout ancestor-snapshot keys; holes read as zeros; plain chunks capped at one bucket and compressed chunks at `encoded_extent_max`. Prerequisite: [BLOB1](blob-implementation-plan.md). Acceptance: a 100-chunk object round-trips through reopen and reads back byte-exact; a read at offset `x` seeks one key and no `ChunkIndex` entry; every chunk read verifies against its hash; every chunk carries its replicas — raising `Replicate` to 2 gives every chunk of an object two copies; two objects deduplicating a chunk name the same replicas, and moving that location updates both entries; overwriting 4 KiB in the middle of an object rewrites only the chunks that range touches and reads back byte-exact; after a snapshot, overwriting a range leaves the snapshot's read unchanged and frees no location the snapshot still names, and deleting the snapshot frees exactly the locations no owner names; a read through an `ExtentLocator` or `ChunkEntry` whose bucket was freed and reused after the write fails with `StaleBlockRef` (METADATA-DESIGN§2.1); a random 4 KiB read of a compressed object decodes at most 128 KiB.

## Wire-form cleanup

- [ ] **METADATA4 — Remove CBOR proxies.** Drop `Serialize` / `Deserialize` on `ObjectRecord`, and `crates/meta/src/serde_pod_bytes.rs`. Acceptance: no `serialize_bytes(bytemuck::bytes_of` remains in `crates/`.

## Deletion

- [ ] **METADATA6 — Blob reclaim and tombstone expiry.** Deletion keeps the locator until reclaim; reclaim moves the record to `BlobReclaim`, frees what the locator names (extents, extent-list regions, packed slot) or decrements chunk references, and clears the locator in one commit; expiry moves it to `Cleared` and zeroes the rest (METADATA-DESIGN "Object deletion"). On a single node the peer-watermark condition is vacuous and only the grace period applies. Prerequisites: [BLOB1](blob-implementation-plan.md), [ENGINE5](engine-implementation-plan.md), METADATA8, METADATA-D3. Acceptance: delete an object, reopen: it is `Tombstoned` with its extents still allocated; after the grace period reclaim frees them and expiry clears the record; the id is never handed out again.

Backpointer engine wiring: [ENGINE5](engine-implementation-plan.md). Replica population: [BLOB5](blob-implementation-plan.md).
