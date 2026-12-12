# Engine — implementation plan

Design: [engine-design.md](engine-design.md) · Decisions: [engine-decisions.md](engine-decisions.md) · Order: [operations-plan.md](operations-plan.md)

## Live trees

- [ ] **ENGINE2 — Compaction hook in commit.** After appending, a tree that meets `should_compact` is compacted into a fresh region and the root slot (or parent inner node) is updated. Prerequisite: [BTREE7](btree-implementation-plan.md).

## Copy-on-write commit

- [ ] **ENGINE15 — Replicated tree nodes.** Each node is written to its `metadata_replicas` copies on different disks through `NodePtr::write_all` before any pointer to it is committed, and read through `NodePtr::read_first_verified`, failed copies handed to reconcile (ENGINE-DESIGN§1.2); trees reach their copies through the root list's `NodePtr`s. Prerequisite: [ALLOCATION4](allocation-implementation-plan.md). Acceptance: a two-disk pool with R = 2 writes every node to both disks and reopens after the first copy of each is corrupted.
- [ ] **ENGINE4 — Retire zones and fixed areas.** The index, metadata and blob zones, `ZoneExtent`, `ZoneMap`, the fixed forward-overflow area (8 MiB offset, 32 regions), postings root and leaf area (4 MiB, 15 regions), the fixed bucket-alloc, freespace and legacy-blob offsets give way to allocator placement in buckets (ENGINE-DESIGN§1), lifting their caps and the 32 MiB `FMT_INDEX_ZONE_SIZE` assumption; regions are allocated from every bucket past the bootstrap ones, and `Region::create_in_place`, `PageRegion::create_in_place` and their whole-region zeroing go. `BlockHeader`, `BlockKind`, `BlockPreamble` and the `MIMB` region magic go with their last users, every header beginning with the `Preamble` (FORMAT-DESIGN§1.3). Prerequisite: [POOL3](pool-implementation-plan.md).
- [ ] **ENGINE5 — Wire `BackpointerTable` into the engine.** Engine field, flush and load through `RootPointer`; backpointers derived from the content, reference, reconcile and checkpoint ops with no ops of their own (METADATA-DESIGN§2.2 "Lifecycle"), on the mutation path and in replay alike. Prerequisite: [BLOB1](blob-implementation-plan.md) (first producer of backpointers). Acceptance: write, extend, pack, chunk, deduplicate, move, replicate and delete a set of objects, crash before checkpoint, reopen: the backpointer tree equals one rebuilt by scanning every locator, content-map key and reachable region, with one backpointer per owner of each location, and every bucket's `live_sectors` equals the sectors its backpointers cover, each location counted once.

## Retire the legacy blob

- [ ] **ENGINE6 — Oplog out of the legacy blob.** The in-memory `OpLog` and its CBOR copy in the legacy blob go; mutation history, where a pool keeps any, comes from the retained journal (JOURNAL-DESIGN§1.6; none by default), and subscriptions use their pending events. Prerequisite: [JOURNAL13](journal-implementation-plan.md).
- [ ] **ENGINE7 — Counters from the checkpoint.** `next_oid_local` from the pool's own `ObjectRoots` entry (METADATA-DESIGN§1.4; until [METADATA1](metadata-implementation-plan.md), from the single object-table leaf); `last_applied_lsn` and the `id_counters` of every `IdKind` from the latest checkpoint's `RootListHead` (ENGINE-DESIGN§1.2), advanced by replay; every local id (term, tag, rule, subscription, snapshot, placement rule, disk, scan) allocated from its counter, the tag counter replacing `OntologyState.next_tag_id`'s persistence in the legacy index blob. Acceptance: a tag created on a branch the head is switched away from, followed by deleting the branch's snapshots and reopening, does not have its `TagId` reused; removing the newest subscription, snapshot and disk and reopening gives the next of each a larger id; a crash after allocating ids and before the next checkpoint replays to the same counters; allocating past 65 535 disk ids fails with a defined error.
- [ ] **ENGINE8 — Delete the legacy blob.** Remove `IndexBlob`, `INDEX_BLOB_MAGIC`, `LEGACY_CBOR_BLOB_OFFSET`, `read_index_blob`, `apply_index_blob`, `build_index_blob`. Prerequisites: ENGINE6, ENGINE7, [UNIX1](unix-implementation-plan.md), [BLOB6](blob-implementation-plan.md). Acceptance: format, insert tags, objects and `unix-path` values, commit, reopen: all state survives with no `MIXI` blob on disk.

## Superblock and root list

- [ ] **ENGINE11 — Typed chunking defaults in pool state.** The format-time default chunking (`ChunkParamsRecord`, INDEX-DESIGN§4.3) and threshold live in the pool state record (POOL-DESIGN§1) instead of 16 opaque superblock bytes; the struct lives in `crates/storage`, below both pool state and the content locator; `brunnr create` writes the default and the write path reads it. Prerequisite: [POOL3](pool-implementation-plan.md). Acceptance: a pool created with explicit chunking defaults reports them after reopen.

## Embedding


## Device target

- [ ] **ENGINE10 — `no_std` engine.** The engine and the crates below it build for `aarch64-unknown-none-softfloat` with default features off: `#![no_std]` + `alloc`, `hashbrown` or `BTreeMap` for `HashMap`, dependencies with `default-features = false`, `FileBlockDevice`, the module TOML loader and `petgraph` behind `std`. The pool opens from the device set the caller supplies ([POOL7](pool-implementation-plan.md)). A `just` recipe builds the `no_std` set. Prerequisites: [POOL7](pool-implementation-plan.md), ENGINE8. Acceptance: a host test builds a partitioned SD-card image, writes `doom1.wad` into the pool partition with the `std` tools, opens it through the `no_std` API over a 512-byte-sector `BlockDevice` and reads the exact bytes by query.