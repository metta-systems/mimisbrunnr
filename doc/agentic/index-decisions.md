# Indices — open decisions

Design: [index-design.md](index-design.md) · Plan: [index-implementation-plan.md](index-implementation-plan.md)

## INDEX-D5 — Sequences key shape (spec discrepancy)

INDEX-DESIGN§3.3 gives the sequences tree two key shapes: ordered `(term_id, position, snapshot)` → `oid`, ranked `(term_id, score: u32, oid, snapshot)` → `0x00`. One BTREE-DESIGN§1 tree decodes all its runs with a single key type, so the two cannot share the tree as written. The code uses one shape for both, `(term_id, order: u64, oid, snapshot)` → `0x00`, with the ranked score's order-preserving `u32` in `order` (`crates/index/src/sequences.rs`).

- **(a)** One shape for both, as the code does; the spec text changes to match.
- **(b)** Two trees, `BtreeKind::Sequences` and a ranked one, each with its own key; one more root slot.
- **(c)** One tree with a flavour byte leading the key and both shapes packed to a common prefix.

Recommendation: (a) — `oid` in the key also gives ordered collections a tie-break, and the packed-key codec stores the unused width of a small score for nothing.

## Future work

- None recorded.
