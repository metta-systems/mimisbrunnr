# Workspace conventions — design

Cross-cutting rules every scope follows. Scope-specific design lives in each `<scope>-design.md`; the working method lives in the `operations` skill (`.claude/skills/operations/SKILL.md`).

Order: [operations-plan.md](operations-plan.md) · Open decisions: [operations-decisions.md](operations-decisions.md)

## Target system

Mímisbrunnr is the associative filesystem of the Mettā operating system. Once a pool exists on a node and Mímir answers queries against it, three things differ from a hierarchical filesystem:

1. **Retrieval is associative.** A caller obtains an `ObjectId` set by submitting a `Query` over assertions (`Tag`, `Attr`, `Relation`), direct or derived through the ontology. No path is supplied and none exists.
2. **Metadata is answerable locally.** The metadata plane (object records, forward entries, ontology; each node derives its own term index from them) is replicated to every participating node. Once converged, a query needs no network round-trip and its latency does not grow with cluster size. Bytes cross the wire only for convergence traffic and when an application opens a blob the node does not hold.
3. **Storage policy follows ontology.** Direct assertions combine with ontology rules into derived terms; placement, tier, compression and encryption follow from rules over the resulting set. One tagging operation re-classifies an object; no separate relocation call exists.

### Role

- **A filesystem, not a raw object store.** Objects are located by id or query, then operated on as files through Mettā's typed interfaces, with tags, attributes and relations as first-class fields of those interfaces.
- **Default but not mandatory.** Every Mettā install ships Mímisbrunnr as the default storage for user-mode code. The nanokernel does not depend on it; an application may mount another filesystem (for example ext4) on the same node.
- **User-mode scope.** System services and end-user applications both use it by default.
- **Per node.** Each node runs its own instance, is authoritative for its own writes, and converges with peers by exchanging metadata. There is no single cluster-level instance.

### Deployment targets

- **Host** (macOS, Linux): `std`. The `mimir` / `brunnr` tools create pools, write content and inspect them, including pools inside a partition of an SD-card image or device.
- **Vesper userspace** (Mettā on Raspberry Pi; `aarch64` soft-float, `+strict-align`, `no_std` + `alloc` over an `rlsf` heap): Mímisbrunnr is a library the Vesper filesystem server links. It opens a pool on an SD-card partition through a sector-level `BlockDevice` the server supplies, answers queries and reads content; writing on the device (for example game saves) follows. The server's IPC interface belongs to Vesper.
- The same library code serves both targets: the engine and the crates below it are `no_std` + `alloc`, with host-only parts (file devices, TOML, CLI, FUSE) behind a default `std` feature.

### Boundary

**In scope:**

- Object lifecycle: create, tag, untag, set attributes and relations, derived terms from ontology rules, ontology constraints, tombstone deletion.
- Query evaluation: bitmap algebra over `HasTag`, `HasKey`, `HasAttr`, `Under`, `Related`, `And` / `Or` / `Not`; faceted exploration; optional `snapshot_id`.
- Pool management: multiple block devices, attach and detach, bucket allocation, ontology-driven placement and tiering.
- Metadata replication with eventual convergence, each node authoritative for its own writes.
- Subscriptions over `ChangeInterest`.
- Access surfaces: the Mímir API and the FUSE adapter (tag navigation, the `unix-path` view under `/paths/`); ontology authors through modules; operators through `brunnr`.
- Persistence formats: superblock, journal, object table, indices, ontology; little-endian, checksum-protected, positional CBOR for heterogeneous payloads.
- Per-node snapshots capturing the assertion graph and the blob contents it references.

**Out of scope:**

- Nanokernel integration.
- POSIX path semantics: `open(path, …)`, `mkdir`, hard links, symlink-as-path resolution.
- Strongly consistent cluster consensus and linearisable cross-node writes.
- Networking for cluster sync: transport, wire format, peer discovery and scheduling belong to a separate cluster manager, which drives the filesystem through the cluster-support interface ([cluster-design.md](cluster-design.md)).
- Authentication and identity (provided by the Mettā security model). What a caller may discover and touch once it reaches the filesystem is in scope: [access-design.md](access-design.md).
- Full-text search over blob contents, media transcoding, near-duplicate deduplication. Exact-content dedup by BLAKE3 hash is in scope.

**Duties:** maintainers preserve assertions across node-local writes, deliver eventual convergence and never recycle ObjectIds; operators keep replicas reachable and back up pools; application authors use `Query` and assume no path structure.

### Acceptance scenarios

End-to-end checks that show the target system exists. Each is owned by the plan item named.

| Scenario | Item |
|---|---|
| `brunnr create`, `mimir tag`, `mimir query` round-trip returns the expected ObjectId set with no path argument | `bin/mimir/tests/end_to_end.rs` |
| An ontology rule on a tag (for example `archive` implies cold tier) re-places matching objects without a separate user action | [POOL2](pool-implementation-plan.md) |
| A pool written on the host into a partition of an SD-card image is opened by the `no_std` build of the engine over a sector-reading `BlockDevice`, and a query for `doom1.wad` returns its exact bytes | [ENGINE10](engine-implementation-plan.md) |
| Snapshot create, then a query with that `snapshot_id`, returns the old assertion graph and resolves blob reads from the snapshot | [SNAPSHOT6](snapshots-implementation-plan.md) |
| Two nodes converge on a shared assertion graph, each authoritative for its own writes, with no global snapshot coordination | [CLUSTER6](cluster-implementation-plan.md) |
| A node answers a tag query for an object it did not write using only local metadata | [CLUSTER6](cluster-implementation-plan.md) |
| The public API exposes no out-of-scope operation (POSIX path lookup, consensus, authentication, full-text search, near-duplicate dedup) | manual review at each release |

### Evidence kinds

| Kind | Meaning | Produced by |
|---|---|---|
| `type` | The type system rules out the failure | `cargo check --workspace` |
| `L1` | Unit and property tests in the crate under test | `cargo test -p <crate>` |
| `L2` | Integration tests across crates | `cargo test --workspace` |
| `L3` | End-to-end runs of `brunnr` / `mimir` on `FileBlockDevice` pools | `cargo test -p mimir --test end_to_end` |
| `L4` | Multi-node convergence | [CLUSTER6](cluster-implementation-plan.md) |
| `DB` | On-disk invariant check of a pool | [TOOLING4](tooling-implementation-plan.md) |
| `manual` | An operator procedure and its recorded outcome | operator |

Workspace-level evidence (`just test`, `just clippy`) backs every claim: a regression there invalidates the whole boundary.

### Glossary

| Term | Meaning |
|---|---|
| Object | An entity in a pool, identified by an `ObjectId` (16-bit node id, 48-bit local sequence). It has no intrinsic name or path and carries a bag of assertions. |
| Assertion | A statement about an object: `Tag` (the object is X), `Attr` (key K has value V) or `Relation` (predicate P targets object T); either direct (set by a caller) or derived (added by an ontology rule; held in postings only). |
| Tag | A label, attribute key or relation predicate, named across nodes by its 128-bit `TagUid` and locally by its `u32` `TagId`. |
| Query | A predicate over assertions evaluated by bitmap algebra (`HasTag`, `HasKey`, `HasAttr` with comparisons, `Under`, `Related`, `And` / `Or` / `Not`), resolving to an ObjectId set. |
| Ontology | The tags, rules and constraints of a pool, installed as modules; it determines derived terms and the placement, tier, compression and encryption of matching objects. |
| Pool | One or more block devices formed by `brunnr create`, each holding superblock copies and buckets for the journal, tree nodes and data. A Mímir instance operates on exactly one pool. |

## Workspace

- Cargo edition 2024. Crates live under `crates/<short-name>`, named `mimisbrunnr-<short-name>`; binaries under `bin/`.
- `version`, `edition`, `license` come from the workspace. Dependencies are declared once in the root `[workspace.dependencies]` and used as `{ workspace = true }`; a new dependency is a decision.

## Cross-cutting choices

| Concern | Choice |
|---|---|
| Concurrency | Sync only: blocking I/O, no async runtime; `std::thread` only in `std`-gated code. |
| `std` | Library crates are `#![no_std]` + `alloc`; host-only parts sit behind a default `std` feature. Dependencies are taken with `default-features = false` where they offer it. |
| Structured on-disk data | Binary records where the shape is known from the kind (journal payloads included); positional, versioned CBOR via `ciborium` only for heterogeneous data (FORMAT-DESIGN§1.6). |
| JSON | Never on disk; allowed in CLI output, logs and test fixtures. |
| TOML | Human-edited sources only (ontology module sources, compiled on the host). Never on disk. |
| Content hash | BLAKE3. |
| Block and run checksums | XXH3-64 in every 64-bit checksum slot, journal included (FORMAT-DESIGN§1.4), through the `no_std` `xxhash-rust` crate: fast in software on cores without SIMD, and the full 64 bits are used. |
| Fixed-size on-disk structs | `bytemuck::{Pod, Zeroable}`, `#[repr(C)]`, naturally aligned. |
| Bitfields | `bitbybit` + `arbitrary-int`. |
| Endianness | Little-endian on disk; big-endian hosts are out of scope. |
| Strings on disk | UTF-8, `u16` length prefix, never NUL-terminated. |
| Errors | One `thiserror` enum per crate, `<CrateRoot>Error`; `anyhow` only in `bin/`. |
| Logging | `log`; `println!` only in `bin/`. |
| Time | `i64` nanoseconds since the Unix epoch for `*_ns`; `HybridTimestamp` where ordering is cluster-wide. |
| `unsafe` | Only through `bytemuck`; any other block carries a one-line invariant comment. |
| `unwrap` / `expect` in libraries | Only for documented invariants; tests may unwrap freely. |

## Type ownership

Logical types live in `mimisbrunnr-types`; each on-disk wire struct lives in the crate that owns its byte layout. A type appears in exactly one crate; if two crates need it, it moves to the dependency below both.

| Concept | Crate |
|---|---|
| IDs (`ObjectId`, `TagId`, `NodeId`, `DiskId`, `SubscriptionId`, `ModuleId`), `Assertion`, `Value`, `Query`, tag definitions and storage policy types, disk and tier types, watch event types, `HybridTimestamp`, `ContentPresence`, object state enums, value CBOR codec | types |
| Block headers and kinds, `BtreeNodeHeader`, run and page-run headers, key formats, superblock, root list, `BlockRef`, `BlobRef`, `NodePtr`, bucket allocation, `LoadedNode`, `JournalPin`, `BlockDevice` and the in-memory `MemoryDevice` | storage |
| `BlockCache`: the bounded cache of 4 KiB device blocks, itself a `BlockDevice` | cache |
| Journal set header, entry header and flags, ops | wal |
| `ObjectRecord`, content locator, object table and `ObjectRoots`, content map and chunk entries, replica and backpointer types | meta |
| Term dictionary, term table, postings, forward index, sequences, chunk index | index |
| `OntologyState` (records, name and uid maps, closure tables), module records, `CompiledModule` and its install | ontology |
| Module source syntax (TOML) and its compilation to a `CompiledModule`, host only | ontology-compiler |
| `QueryExecutor`, `FacetedExplorer`, `QueryParser`, `ObjectView` and the per-object `matches` | query |
| Hasher, compressor, encryptor, pipeline | transform |
| `Engine`, `DiskEngine` | engine |
| `SubscriptionEngine`, runtime `Subscription`, `MatchIndex` (subscriptions and placement and hydration rules) | watch |
| `PoolManager`, pool state record, disk descriptors | pool |
| `PathProjection`, `Importer` | unix |
| `VfsTree`, `TagVfs`, `MimisbrunnrFs` | fuse |
| SQL parser, planner, executor | sql |

## On-disk struct discipline

1. `#[repr(C)]`, never `packed`; every field at its natural alignment (FORMAT-DESIGN§1.1).
2. Derive `bytemuck::Pod` and `Zeroable`.
3. Compile-time size assertion matching the spec (`const _: () = assert!(size_of::<T>() == N);`), mirrored in `validation/`.
4. Total size a multiple of 8 bytes; tail padding is an explicit `_pad` field.
5. Field offsets commented inline as `// [a..b]`.
6. No `transmute`; use `bytemuck::cast`, `cast_slice`, `from_bytes`.
7. Borrow fields in place; no `read_unaligned`, no copying fields out to dodge alignment.
8. Zero-copy and compact (FORMAT-DESIGN goal 1): a reader can borrow the struct, or a slice of them, in place from a mapped or read sector with `bytemuck::try_from_bytes` / `try_cast_slice`; no fixed-shape data on a read hot path goes through CBOR.

Records with a variable part (journal payloads) are a fixed head plus one array or byte string, encoded by hand (FORMAT-DESIGN§1.6). Heterogeneous data (`Value`, query ASTs, ontology records, subscription records, placement-rule values) is positional CBOR with a leading schema version, through the `crates/types` helpers; derived `serde` field-name encodings never reach the disk.

## CRC and magic

- Checksums: 64-bit slots holding XXH3-64 over each structure with its checksum slot zeroed — superblock, node header block, run index and data blocks, page runs (BTREE-DESIGN§1.1–1.2, BTREE-DESIGN§1.7), journal sets (JOURNAL-DESIGN§1.2) (FORMAT-DESIGN§1.4).
- Magic: every header starts with the 8-byte `Preamble` (FORMAT-DESIGN§1.3) — `b"MIMR"` superblock (which also carries `b"MIMISBRUNNR\0\0\0\0\0"` for device probing), `b"BREG"` region, `b"BIDX"` run index block, `b"BPGS"` page-run index block, `b"JRNL"` journal set.
- `BtreeKind` discriminants are pinned by the spec.

## Tests

- Struct sizes and offsets asserted both at runtime and at compile time.
- Round-trip tests for every persistent structure with a parser; CRC tests that a flipped payload byte changes the CRC; garbage-input tests expecting the defined error.
- Unit tests beside the code (`#[cfg(test)] mod tests`); cross-module flows in `crates/<name>/tests/`.
- Disk-touching tests use `tempfile::TempDir`.
