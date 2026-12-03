# Indices — implementation plan

Design: [index-design.md](index-design.md) · Decisions: [index-decisions.md](index-decisions.md) · Order: [operations-plan.md](operations-plan.md)

## Postings and order

- [ ] **INDEX20 — Edge annotations.** `ForwardHead.annotation_count` and the `AnnotationSlot` array after the order slots, inline up to 96 bytes and out of line through a `BlobRef` above (INDEX-DESIGN§2.1); `SetRelationAnnotation` sets, replaces and clears a slot, `RemoveRelation` drops it (JOURNAL-DESIGN§1.3). Prerequisite: [ONTOLOGY21](ontology-implementation-plan.md). Acceptance: a 32-byte hash annotation round-trips through flush and reopen; a 200-byte annotation goes out of line and round-trips; an annotation of the wrong value type and one on an absent edge fail with defined errors; clearing and edge removal leave no slot; the INDEX-DESIGN§2.1 example object without annotations still encodes in 64 bytes.

## Hierarchies and n-grams

- [ ] **INDEX18 — Hierarchical keys as tries with roll-ups.** Interning a value of a key with `hierarchy_sep` interns one node term per component keyed `(1, key, parent, component)`; forward entries hold the leaf; roll-up terms (kind 4) appear above `ROLLUP_THRESHOLD` subtree terms and go below half of it, maintained through the derived closure; node terms never change once interned (INDEX-DESIGN§4.1–4.2). Prerequisite: [ONTOLOGY16](ontology-implementation-plan.md). Acceptance: 100 000 paths under a shared prefix store each shared component once; listing one level reads one dictionary range; a subtree query over a node with roll-ups reads at most the threshold's worth of postings below each roll-up (counted in the test); changing one object's value from `/a/b` to `/c/b` changes only that object's leaf term.
- [ ] **INDEX19 — N-gram postings over distinct values.** For keys with `ngram = n`, interning a value term adds its `TermId` to each of its n-grams' term-set postings (kind 3, `DICT_FLAG_TERM_SET`), and reclaiming removes it; for a hierarchical key, grams are of components (INDEX-DESIGN§4.2). Object writes never touch n-gram postings. Prerequisite: [ONTOLOGY16](ontology-implementation-plan.md). Acceptance: tagging 1 000 objects with the same name changes no n-gram postings after the first; a reclaimed value disappears from every gram; gram postings round-trip through reopen.

## Evaluation over containers

- [ ] **INDEX16 — Queries, faceting, FUSE and watch over containers.** `QueryExecutor` evaluates `And` / `Or` / `Not` window by window over container scans, `FacetedExplorer` counts candidate terms against the result, the FUSE tag view and subscription membership use full-width ids, results as `RoaringTreemap` (subscription membership persists as one until [SUBSCRIPTION1](subscriptions-implementation-plan.md)). Acceptance: objects with `local ≥ 2³²` from two nodes appear correctly in a query, a faceted refinement and a subscription; intersecting two 1 M-object terms holds a bounded number of containers in memory (asserted in the test).

## Maintenance

- [ ] **INDEX17 — Term reclamation.** A background scan reclaims terms with zero cardinality in every live snapshot whose `last_modify_lsn` is older than the oldest retained journal entry, journaled as `ReclaimTerms` (INDEX-DESIGN§1.2); dictionary entries record the LSN of their last postings change in `last_modify_lsn`. Prerequisites: [JOURNAL13](journal-implementation-plan.md), [RECONCILE1](reconcile-implementation-plan.md). Acceptance: a value a rule derives (`lang = rust → kind = source`) survives every scan while the rule exists, even with no object asserting it, and is reclaimed after the rule is removed; a value set then removed from every object disappears from both trees after the scan; reclaiming the term with the largest `TermId`, then reopening and writing a new value, yields a larger `TermId`; a crash after the `ReclaimTerms` entry and before the next checkpoint replays to the same trees and counter; a term still referenced by retained history is not reclaimed; with only `europe/france/paris` set on one object, `europe` and `france` survive every scan, and after the value is removed the three nodes are reclaimed leaf first.

## Verification

- [ ] **INDEX6 — Footprint benchmark.** 100 K objects with 5–20 tags each, 10 K tags, one unique `name` per object: index footprint per object matches the INDEX-DESIGN "Footprint at scale" estimate within 25 %.
Query operators over the term index: [query-implementation-plan.md](query-implementation-plan.md).
