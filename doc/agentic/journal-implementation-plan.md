# Journal — implementation plan

Design: [journal-design.md](journal-design.md) · Decisions: [journal-decisions.md](journal-decisions.md) · Order: [operations-plan.md](operations-plan.md)

## Commits and checkpoints

- [ ] **JOURNAL16 — Entry times in a batched set.** Every entry of a jset is written with its own time as `hlc_delta`, and a set is sealed before the delta would overflow (JOURNAL-DESIGN§1.2); the writer gives them all the first entry's time. Acceptance: changes buffered in one set and replayed after a crash give each record's and forward entry's `modified_ns` the value it had live; a batch spanning more than 2³² ns becomes two sets.

- [ ] **JOURNAL11 — One barrier per commit with extent verification.** Entries referencing new extents carry `extent_sum`; a commit issues data writes, jset write and one barrier; recovery verifies the extents named by the tail's entries and drops a commit whose data failed (JOURNAL-DESIGN§1.5). Prerequisite: [BLOB1](blob-implementation-plan.md). Acceptance: with a test device that drops the data write but keeps the jset, recovery leaves the object at its previous state and the rest of the pool intact; a normal commit issues exactly one barrier.

- [ ] **JOURNAL14 — Object lifecycle ops.** The engine writes `CreateObject` with the initial `state` (`Active` or `Writing`) and replay applies it; replaying `FinalizeObject` closes streams, chunk writes and re-cuts (JOURNAL-DESIGN§1.3). Acceptance: fixed expected bytes for both payloads; replaying `CreateObject` with each state yields that state; an `Active` chunk write killed before `FinalizeObject` shows no content.

## History and mirroring

- [ ] **JOURNAL13 — Optional retained history.** Journal buckets are kept past the trim point within per-pool byte and age caps (default none); a reader iterates retained entries from an LSN (JOURNAL-DESIGN§1.6). Acceptance: with a cap set, entries within it are readable after reopen and buckets beyond it are freed; with the default, buckets are freed as soon as the trim point passes them; no subscription state changes the trim point.
- [ ] **JOURNAL6 — Journal mirroring across hot disks.** Prerequisite: JOURNAL-D1.

## Payload transforms

- [ ] **JOURNAL5 — Compressed journal sets.** `JSET_FLAG_COMPRESSED` on write and replay, compressing the set's entries as one unit before encryption, with the algorithm BLOB-D3 selects. Prerequisite: [BLOB-D3](blob-decisions.md). Acceptance: compressed sets round-trip through replay; a set that would not shrink is written uncompressed.

Encrypted journal sets: [ENCRYPTION3](encryption-implementation-plan.md).
