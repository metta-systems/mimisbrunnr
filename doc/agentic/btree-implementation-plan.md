# B+ tree regions — implementation plan

Design: [btree-design.md](btree-design.md) · Decisions: [btree-decisions.md](btree-decisions.md) · Order: [operations-plan.md](operations-plan.md)

## Live tree machinery

- [ ] **BTREE13 — Journaled trees over split trees.** The journaled trees on `LiveTree` (chunk index, term dictionary and table, forward index, sequences, subscriptions) compact through `LoadedNode::compact` when a run does not fit, and read and write split trees; the checkpoint writes each tree's changed inner nodes (`rewrite_path`), the root list names each tree's root, and every region left behind is freed after the commit. Acceptance: a key inserted below a tree's smallest key is found; a crash between compaction and checkpoint reopens on the old regions with no data lost; the engine reads a split tree through resolvers that run the dereference check on each copy (`BucketAllocTable::check`, ALLOCATION-DESIGN§1.3), so a tampered child-pointer generation fails the mount with `StaleBlockRef`.
