# Indices — implementation plan

Design: [index-design.md](index-design.md) · Decisions: [index-decisions.md](index-decisions.md) · Order: [operations-plan.md](operations-plan.md)

## Postings and order

- [ ] **INDEX20 — Edge annotations.** `ForwardHead.annotation_count` and the `AnnotationSlot` array after the order slots, inline up to 96 bytes and out of line through a `BlobRef` above (INDEX-DESIGN§2.1); `SetRelationAnnotation` sets, replaces and clears a slot, `RemoveRelation` drops it (JOURNAL-DESIGN§1.3). Acceptance: a 32-byte hash annotation round-trips through flush and reopen; a 200-byte annotation goes out of line and round-trips; an annotation of the wrong value type and one on an absent edge fail with defined errors; clearing and edge removal leave no slot; the INDEX-DESIGN§2.1 example object without annotations still encodes in 64 bytes.

- [ ] **INDEX21 — Generation check on overflow chains.** Reading a forward entry's overflow chain compares each region reference with its bucket's resident generation (ALLOCATION-DESIGN§1.3), at the directory's `NodePtr` and at every `previous`. Acceptance: a chain whose bucket's generation moved on fails the read with `StaleBlockRef`, for its newest region and for an earlier one.

## Hierarchies and n-grams


## Evaluation over containers


## Maintenance

- [ ] **INDEX17 — Term reclamation.** A background scan reclaims terms with zero cardinality in every live snapshot whose `last_modify_lsn` is older than the oldest retained journal entry, journaled as `ReclaimTerms` (INDEX-DESIGN§1.2), a hierarchy node only after its last child, and a roll-up dropped once its node's subtree falls below half of `ROLLUP_THRESHOLD`, and a reclaimed value term taken out of its grams through `TermIndex::remove_from_grams` (INDEX-DESIGN§4.2); dictionary entries record the LSN of their last postings change in `last_modify_lsn`. Prerequisites: [JOURNAL13](journal-implementation-plan.md), [RECONCILE1](reconcile-implementation-plan.md). Acceptance: a value a rule derives (`lang = rust → kind = source`) survives every scan while the rule exists, even with no object asserting it, and is reclaimed after the rule is removed; a value set then removed from every object disappears from both trees after the scan; reclaiming the term with the largest `TermId`, then reopening and writing a new value, yields a larger `TermId`; a crash after the `ReclaimTerms` entry and before the next checkpoint replays to the same trees and counter; a term still referenced by retained history is not reclaimed; with only `europe/france/paris` set on one object, `europe` and `france` survive every scan, and after the value is removed the three nodes are reclaimed leaf first.

## Verification

- [ ] **INDEX6 — Footprint benchmark.** 100 K objects with 5–20 tags each, 10 K tags, one unique `name` per object: index footprint per object matches the INDEX-DESIGN "Footprint at scale" estimate within 25 %.
Query operators over the term index: [query-implementation-plan.md](query-implementation-plan.md).
