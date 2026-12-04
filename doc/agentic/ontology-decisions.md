# Ontology — open decisions

Design: [ontology-design.md](ontology-design.md) · Plan: [ontology-implementation-plan.md](ontology-implementation-plan.md)

## ONTOLOGY-D2 — Module syntax: TOML or KDL

SPECIFICATION-DESIGN§4.2 uses TOML `[[tags]]` tables. A KDL form (`module`, `tags { "artist" text attribute }`, `implications { from "rock" to "genre" }`) reads more compactly. Decide the source format; a change rewrites the host-side compiler and the shipped modules (the compiled record form is unaffected).

## ONTOLOGY-D5 — Storage policy priority

SPECIFICATION-DESIGN§8.3 calls the chunking policy an admin override but ranks it below the ontology setting; SPECIFICATION-DESIGN§9.6 adds further chunking rules. Decide the precedence order of admin, ontology and default policies for each storage axis. Blocks [SPEC4](specification-implementation-plan.md).

## ONTOLOGY-D10 — Storage policies and single-valued keys

A storage policy (chunking, deduplication, compression, encryption; SPECIFICATION-DESIGN§3.5) attaches to a tag. Mutually exclusive states are values of a single-valued key (ONTOLOGY-DESIGN "Tags and attribute keys"), and a value carries no policy, so a state that should change how a file is stored (`tier = archive | active`, `sensitivity = public | secret`) cannot drive storage directly. The resolver also loses a way to know that two policy tags never meet on one object: two sibling tags with conflicting policies fail install, and declaring them mutually exclusive is no longer one of the fixes. Options:

- (a) **States that drive storage stay labels.** Single-valued keys are for states without storage meaning; two conflicting policy tags need an implication or a common ancestor (SPECIFICATION-DESIGN§3.5 case 2), and nothing marks them as never coexisting.
- (b) **Policies on attribute values.** A key declaration carries a policy per value (`storage` per value of a single-valued key, a `TagRecord` field or a value-policy record); the resolver treats values of one single-valued key as never coexisting, so conflicting policies on them are no conflict. Adds a policy source beside tags to every resolution and to ONTOLOGY-D5's precedence.
- (c) **Through `ValueImplies` into policy labels.** `build-state = stale → cold-storage`, the label carrying the policy — expressible today; the resolver treats labels whose only sources are `ValueImplies` from distinct values of one single-valued key as never coexisting. No new record, but the exclusivity is inferred from the rule graph and breaks as soon as the label is also asserted directly or implied from elsewhere.

Affects SPECIFICATION-DESIGN§3.5 and its sibling-tag case, [ONTOLOGY-D5](#ontology-d5--storage-policy-priority) (precedence of policy sources) and the single-valued keys of `TagRecord` (ONTOLOGY-DESIGN§1).

## ONTOLOGY-D13 — How the core ontology reaches a pool

The core ontology declares the record fields (`size`, `created`, `modified`, `changed`; `TagRecord` kind 2) and the system labels (`_object`, `_presence:remote`, `_writing`; flags bit 0), and a module that declares either fails to install. Nothing says how the core itself gets into a pool, nor under which module id. Options:

- (a) **Built by the engine at pool creation.** `DiskEngine::create` (and `brunnr create`) installs a compiled `systems.metta.core` module (`core = true`) that code builds directly, not from source syntax; module syntax never accepts record fields or system labels. Every new pool starts with the seven tags.
- (b) **A shipped source file with privileged syntax.** Module syntax accepts `kind = "record-field"` and `system = true` only in a module with `core = true`; the core ships as a TOML file compiled at build time and installed at pool creation. Any module marked `core` could then declare them.
- (c) **Installed on first use.** No core at creation; the engine registers the record fields and system labels the first time a rule or query names them. Pools stay empty until then, but their tag ids then depend on usage order.

Affects [ONTOLOGY17](ontology-implementation-plan.md), [QUERY13](query-implementation-plan.md) (record fields in SQL) and the tests that count a fresh pool's tags.

## ONTOLOGY-D14 — What a forced upgrade does to carried data

ONTOLOGY-DESIGN "Upgrade" blocks removing a carried tag and changing a kept tag's kind, value type, collection flavour, `hierarchy` or `ngram`, and applies them with `--force`, the report carrying "object counts and migration plans". It does not say what `--force` does to the objects carrying such a tag, nor what a migration plan is. Options:

- (a) **Forcing drops what no longer fits.** A forced removal takes the tag off every object, as `Purge` does; a forced kind or value-type change takes the tag's old assertions (the label, or every value of the key) off every object before the new declaration applies; leaving the ordered or ranked flavour drops the key's sequences and order slots, entering it starts them empty; a forced `hierarchy` or `ngram` change rebuilds the key's trie or gram postings and loses nothing. The migration plan is, per blocked change, the object count and the `mimir ontology migrate <tag> --to <tag>` command that moves those objects first.
- (b) **As (a), but a value-type change converts values** that parse as the new type (`"42"` → 42, an integer → its text) and drops only the rest; the report counts both.
- (c) **No data-losing force.** `--force` applies only the `hierarchy`/`ngram` rebuilds; removals and kind changes stay blocked until `migrate` has emptied the tag.

Affects [ONTOLOGY8](ontology-implementation-plan.md) and ONTOLOGY-DESIGN "Upgrade".

## ONTOLOGY-D15 — Order of a compiled module's tags and rules

ONTOLOGY-DESIGN§1's `CompiledModule` lists its tags and rules in source order, and the digest covers that order. An installed module keeps neither order exactly: after a reopen its tags come back by `TagId` and its implications by rule id, and an `implies` into a value sits apart from tag-to-tag ones. So `mimir ontology export` reproduces the digest when the source declared its own tags first and its rules in that same order (as the commands that build sources do), and otherwise compiles to an equal module under another digest; reordering a source likewise changes its digest. Options:

- (a) **Canonical order:** the compiler sorts tags by uid and rules by their encoding before sealing, so the digest depends only on the content; every export, and every reordering of a source, compiles to the same digest. Changes the digest of every compiled module once.
- (b) **Source order** as now; the digest identifies one source text, and export matches it only for sources in installed order.

Affects ONTOLOGY-DESIGN§1 (`CompiledModule`), `mimir ontology export`, and upgrades that compare digests to detect an unchanged module.

## Future work

- `extensible` tags: whether other modules may add rules under a tag (SPECIFICATION-DESIGN§4.1).
- General rule chaining: any rule reading any derived term, computed to a fixpoint, in place of the fixed single-pass order (ONTOLOGY-DESIGN "Rules and constraints"); needs a cycle check across all rule kinds and a general recompute on rule removal.
- If maintaining `Bucket` rules on `changed` (INDEX-DESIGN§2.4) proves too costly under real loads: remove the `changed` record field and expose the forward entry's `modified_ns` as its own column (e.g. `retagged`), leaving "either changed" to SQL.
- A module repository so `mimir ontology install <module-id>` fetches by id.
- Installers as records of their own: a module record's `installers` entries linking to an installer provisioning record (the application, how it was provisioned) instead of a bare name.
- Extend the example ontologies with text, email and photo/film album categories to exercise the category model.
