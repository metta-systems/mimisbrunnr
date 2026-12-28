# Allocation — implementation plan

Design: [allocation-design.md](allocation-design.md) · Decisions: [allocation-decisions.md](allocation-decisions.md) · Order: [operations-plan.md](operations-plan.md)

## Pointers and entries

- [ ] **ALLOCATION10 — Derived live sectors.** `live_sectors` maintained through `BucketAllocTable::add_live_sectors` / `remove_live_sectors` from the data entries and checkpoint node accounting, and replayed from them (ALLOCATION-DESIGN§1.2). Prerequisite: [ENGINE5](engine-implementation-plan.md). Acceptance: write, delete and move a set of extents, crash before checkpoint, reopen: every bucket's `live_sectors` equals a recount from backpointers.

## Region allocation

- [ ] **ALLOCATION2 — Seed the freelist at format time.** Format seeds every bucket from `first_usable_bucket` to the last bucket before the trailing superblock as `Free` with generation 1 through `seed_freelist`. Prerequisite: ALLOCATION4 (the fixed one-region table cannot hold a large disk's buckets). Acceptance: a freshly created pool's alloc table lists exactly those buckets as free.
## Per-disk trees

- [ ] **ALLOCATION4 — Per-disk bucket-alloc table.** Rooted in the disk descriptor, key `bucket_no: u32` in keyed runs; engine keeps one table per disk; `BucketAllocator::for_disk(disk_id)`. Written once, in the final region format, whole into a new region at each change, so a checkpoint cut short leaves the committed table intact. Acceptance: in a two-disk pool each disk's tree holds only its own buckets; a kill at any write of a checkpoint reopens on a table holding every bucket the committed root reaches.
- [ ] **ALLOCATION3 — Resident generations and the dereference check.** Per-disk generation arrays loaded at mount and maintained by replay; dereferencing a committed pointer with a mismatched generation fails with `StaleBlockRef`, a backpointer with one is skipped (ALLOCATION-DESIGN§1.3). Prerequisite: ALLOCATION4. Acceptance: a tampered child-pointer generation fails the read; a stale backpointer is skipped by a bucket scan.
- [ ] **ALLOCATION5 — Per-disk freespace LRU.** Rooted in the disk descriptor, key `(fragmentation_band: u8, bucket_no: u32)`, closed buckets only; allocator fast path takes band 0 (ALLOCATION-DESIGN§1.4). Prerequisite: ALLOCATION4.

## Completeness

- [ ] **ALLOCATION7 — Per-disk write points.** Writes are segregated by bucket kind and stream tag (ALLOCATION-DESIGN§1.5).
- [ ] **ALLOCATION8 — Discard.** `BlockDevice::discard(offset, length)` with `StorageError::DiscardUnsupported` from devices without it (`FileBlockDevice` punches a hole: `fallocate` on Linux, `F_PUNCHHOLE` on macOS); the mount option `discard = true | async | off`, default `async`; a discard pass issues TRIM for free buckets with `BUCKET_FLAG_NEEDS_DISCARD`, and no flag is set on a device without discard (ALLOCATION-DESIGN§1.7). Acceptance: with `async`, freeing a bucket on a file device sets the flag and the pass clears it and punches the hole (file allocated size drops); a device returning unsupported never gets the flag; allocating a flagged bucket clears it without a TRIM.

Copy GC: [RECONCILE3](reconcile-implementation-plan.md).
