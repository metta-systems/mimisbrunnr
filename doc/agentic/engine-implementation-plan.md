# Engine — implementation plan

Design: [engine-design.md](engine-design.md) · Decisions: [engine-decisions.md](engine-decisions.md) · Order: [operations-plan.md](operations-plan.md)

## Copy-on-write commit

- [ ] **ENGINE15 — Replicated tree nodes.** Each node is written to its `metadata_replicas` copies on different disks through `NodePtr::write_all` before any pointer to it is committed, and read through `NodePtr::read_first_verified`, failed copies handed to reconcile (ENGINE-DESIGN§1.2); trees reach their copies through the root list's `NodePtr`s. Acceptance: a two-disk pool with R = 2 writes every node to both disks and reopens after the first copy of each is corrupted; each `ObjectRootEntry.root` names two copies and the object radix is reachable with either disk missing.
- [ ] **ENGINE5 — Wire `BackpointerTable` into the engine.** Engine field, flush and load through `RootPointer`; backpointers derived from the content, reference, reconcile and checkpoint ops with no ops of their own (METADATA-DESIGN§2.2 "Lifecycle"), on the mutation path and in replay alike. Prerequisite: [BLOB1](blob-implementation-plan.md) (first producer of backpointers). Acceptance: write, extend, pack, chunk, deduplicate, move, replicate and delete a set of objects, crash before checkpoint, reopen: the backpointer tree equals one rebuilt by scanning every locator, content-map key and reachable region, with one backpointer per owner of each location, and every bucket's `live_sectors` equals the sectors its backpointers cover, each location counted once.

## Retire the legacy blob

- [ ] **ENGINE6 — Oplog out of the legacy blob.** The in-memory `OpLog` and its CBOR copy in the legacy blob go, with the operation list `bin/analyze` shows and the entry count in `brunnr status`; mutation history, where a pool keeps any, comes from the retained journal ([JOURNAL13](journal-implementation-plan.md); none by default), and subscriptions use their pending events.
- [ ] **ENGINE8 — Delete the legacy blob.** Remove `IndexBlob`, `INDEX_BLOB_MAGIC`, `read_index_blob`, `apply_index_blob`, `build_index_blob` and the blob's fixed area, buckets 5–9 of the journal disk, whose buckets the allocator then hands out like any other. Prerequisites: ENGINE6, [UNIX1](unix-implementation-plan.md), [BLOB6](blob-implementation-plan.md). Acceptance: format, insert tags, objects and `unix-path` values, commit, reopen: all state survives with no `MIXI` blob on disk.

## Embedding


## Device target

- [ ] **ENGINE10 — `no_std` engine.** The engine and the crates below it build for `aarch64-unknown-none-softfloat` with default features off: `#![no_std]` + `alloc`, `hashbrown` or `BTreeMap` for `HashMap`, dependencies with `default-features = false`, `FileBlockDevice`, the module TOML loader and `petgraph` behind `std`. The pool opens from the device set the caller supplies. A `just` recipe builds the `no_std` set. Prerequisite: ENGINE8. Acceptance: a host test builds a partitioned SD-card image, writes `doom1.wad` into the pool partition with the `std` tools, opens it through the `no_std` API over a 512-byte-sector `BlockDevice` and reads the exact bytes by query.