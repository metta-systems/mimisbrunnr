# Ontology — implementation plan

Design: [ontology-design.md](ontology-design.md) · Decisions: [ontology-decisions.md](ontology-decisions.md) · Order: [operations-plan.md](operations-plan.md)

## Records and identity


## Kinds, rules and constraints

- [ ] **ONTOLOGY22 — Resumable rule rework.** A rule change whose estimated postings work exceeds `rule_rework_inline_max` commits with the rule `installing` (or `removing`) and a reconcile scan reworks postings one window per step; writes meanwhile apply the pending rule, the last step activates it (or deletes it) and advances `rules_epoch`; `SnapshotCreate` fails while any rule is pending; `mimir ontology status` lists pending rules (INDEX-DESIGN§2.4 "When the rework runs"). Prerequisite: [RECONCILE9](reconcile-implementation-plan.md). Acceptance: with the limit forced to zero, installing `flac → audio` over 200 000 `flac` objects completes over many steps, a query of `audio` mid-way returns a subset that only grows, an object tagged `flac` mid-way is in `audio` at once, a snapshot request mid-way fails with the defined error, and the final result and a reopen both equal the one-commit install; a crash mid-rework resumes from the scan cursor to the same result.

## Modules

- [ ] **ONTOLOGY18 — Rework cost measurements.** A benchmark of rule-change rework on pools of 1 M and 10 M objects: a new `Implies` from a tag on most objects, a `Bucket` on a key with one distinct value per object, an `Implies` removal with many suspects, and a `single` declaration on a key many objects hold several values of; reports the work estimate, wall time on NVMe and HDD, steps and commits for each. Feeds the default of `rule_rework_inline_max` and [SNAPSHOT-D1](snapshots-decisions.md). Acceptance: the report lists all four cases on both pool sizes.
- [ ] **ONTOLOGY8 — Upgrade with blocked changes.** Blocked upgrade changes report object counts and migration plans and apply only with `--force`; a forced change of a key's `hierarchy` or `ngram` rebuilds its trie or gram postings. `mimir ontology upgrade <file> [--force]` and `migrate <tag> --to <tag>` (ONTOLOGY-DESIGN "CLI", "Upgrade"). Acceptance: an upgrade turning text key `bpm` into an int key over objects holding `"120"` and `"fast"` is blocked, reports one convertible and one dropped value, and changes nothing; with `--force` the first object holds `120` and the second no `bpm`, also after reopen; a forced removal of a carried label takes it off its objects; after `migrate old --to new` the removal of `old` applies without `--force` and `new` holds its objects; a forced `ngram` change keeps `Contains` finding the key's values.- [ ] **ONTOLOGY4 — Module syntax migration.** Prerequisite: ONTOLOGY-D2 selecting a change.
