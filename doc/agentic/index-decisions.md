# Indices — open decisions

Design: [index-design.md](index-design.md) · Plan: [index-implementation-plan.md](index-implementation-plan.md)

## INDEX-D5 — Sequences key shape (spec discrepancy)

INDEX-DESIGN§3.3 gives the sequences tree two key shapes: ordered `(term_id, position, snapshot)` → `oid`, ranked `(term_id, score: u32, oid, snapshot)` → `0x00`. One BTREE-DESIGN§1 tree decodes all its runs with a single key type, so the two cannot share the tree as written. The code uses one shape for both, `(term_id, order: u64, oid, snapshot)` → `0x00`, with the ranked score's order-preserving `u32` in `order` (`crates/index/src/sequences.rs`).

- **(a)** One shape for both, as the code does; the spec text changes to match.
- **(b)** Two trees, `BtreeKind::Sequences` and a ranked one, each with its own key; one more root slot.
- **(c)** One tree with a flavour byte leading the key and both shapes packed to a common prefix.

Recommendation: (a) — `oid` in the key also gives ordered collections a tie-break, and the packed-key codec stores the unused width of a small score for nothing.

## INDEX-D6 — Long texts sharing a 14-byte prefix (spec discrepancy)

INDEX-DESIGN§4.2 calls `NormalisedValue` order-preserving, but for texts and blobs longer than 14 bytes with the same first 14 bytes the encoding orders by length, not by value: `"aaaaaaaaaaaaaab"` (15 bytes) sorts before `"aaaaaaaaaaaaaaa…"` (20 bytes). The range rule compares only entries whose normalised value equals a bound's against the full value, so an entry sharing a bound's prefix with a different length is included or excluded by length: with `lo = "aaaaaaaaaaaaaazz"`, `"aaaaaaaaaaaaaaaaaaa"` (19 bytes) falls inside the range. A dictionary walk in key order (QUERY9) has the same fault. The code follows the spec's encoding (`crates/index/src/normalised_value.rs`) but not its range rule: it compares the full value of every entry a range passes against the bounds (`TermIndex::range_postings`), so its results are right at the cost of a term-table read per entry, which ENGINE14 makes a block read.

- **(a)** Compare every entry sharing a bound's 14-byte prefix against the full value, whatever its length; the encoding stays and the spec stops calling it order-preserving beyond 14 bytes.
- **(b)** Drop the length byte: 15 bytes of prefix and a continuation byte, so entries sharing a prefix tie and rule (a)'s comparison is the existing equal-norm rule; key-order walks sort ties by full value.
- **(c)** Leave it; document long-text ranges and ordering as approximate.

Recommendation: (b) — ties are what the equal-norm rule already handles, and one more prefix byte is free.

## INDEX-D7 — `Int` and `Timestamp` share an encoding (spec discrepancy)

INDEX-DESIGN§4.2 encodes `Int` and `Timestamp` identically and marks both exact, so by the spec's rules on one key `Int(5)` and `Timestamp(5)` are told apart by nothing: interning one would find the other's term, and `Eq` or a range on either would match both. The code keeps them apart by comparing full values even for exact entries (`TermIndex::term_id_of`, `range_postings`; test `values_of_one_encoding_but_different_types_are_distinct_terms`), which the spec's `EXACT` flag exists to avoid.

- **(a)** Keys are single-typed: an assertion whose value type differs from the key's declared type is refused, and the shared encoding is harmless. `SetAttr` already refuses it on declared attribute keys; ad-hoc labels used as keys (`register_tag`) carry no type and still take any.
- **(b)** A type tag in the dictionary key between `parent` and `value`.
- **(c)** Distinct encodings for the two types inside the 16 bytes (a leading type byte, giving up a byte of range on both).

Recommendation: (a) — a key with mixed numeric types has no meaningful order anyway.

## INDEX-D8 — `ForwardOverflow` kind header layout (spec gap)

INDEX-DESIGN§2.2 names the kind header's fields — `bytes_used: u32` and the previous region's `NodePtr` — but no layout, size or offsets. The code uses a 24-byte `ForwardOverflowHeader { bytes_used: u32, _pad: u32, previous: BlockRef }` with `previous` zero in the first region (`crates/index/src/forward_index.rs`, asserted in `validation/`), a `BlockRef` rather than the `NodePtr` the text names.

A `NodePtr` is one to `metadata_replicas` `BlockRef` copies on different disks, so the two differ in replication: with one `BlockRef` a chain loses every older region when one copy of a region is lost.

- **(a)** Specify the code's layout, `BlockRef` included: one copy per link.
- **(b)** Specify `previous` as a `NodePtr` (a copy count and up to four `BlockRef`s, 72 bytes with `bytes_used` and padding) and change the code to match.

Recommendation: (b) — the chain is metadata and needs the replication every other `NodePtr` gives.

## Future work

- None recorded.
