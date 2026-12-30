# B+ tree regions — implementation plan

Design: [btree-design.md](btree-design.md) · Decisions: [btree-decisions.md](btree-decisions.md) · Order: [operations-plan.md](operations-plan.md)

## Live tree machinery

- [ ] **BTREE7 — Compaction.** Compaction (more than 4 runs, more than 75 % of blocks, or no room for the next run) merges into a fresh region, splitting when needed, and the parent's pointer follows at the next checkpoint (BTREE-DESIGN§1.4). Engine hook: [ENGINE2](engine-implementation-plan.md). Acceptance: after compaction the node has one run; a crash between compaction and checkpoint reopens on the old region with no data lost; the engine reads a split tree through resolvers that run the dereference check on each copy (`BucketAllocTable::check`, ALLOCATION-DESIGN§1.3), so a tampered child-pointer generation fails the read with `StaleBlockRef`.

