# Indices — design

Scope: `crates/index` (term dictionary, term table, postings, forward index, sequences, chunk index and chunk-boundary parameters), and the posting-container representation shared with `crates/query`, `crates/fuse`, `crates/watch`.
Governing spec: INDEX-DESIGN§1 (values and terms), INDEX-DESIGN§2 (forward), INDEX-DESIGN§3 (postings and sequences), INDEX-DESIGN§4 (dictionary, range scans, chunks), SPECIFICATION-DESIGN§5.

Plan: [index-implementation-plan.md](index-implementation-plan.md) · Open decisions: [index-decisions.md](index-decisions.md) · Completed: [index-completed.md](index-completed.md) · Order: [operations-plan.md](operations-plan.md)

## Goal

Every assertion an object makes is a **term**; the index is an inverted index over terms — a sorted term dictionary and per-term posting lists — plus a forward list per object, all in one B+ tree format, read in place from mapped sectors with memory bounded independently of pool size.

## Selected design

- **Terms.** A tag, an attribute value under its key, and a relation to a target are terms. Tags keep their `TagId` as `TermId`; attribute and relation terms get dense `TermId`s when first written. A term is identified exactly by its dictionary key and value: there is no value hash, no hash secret and no collision case.
- **Seven trees**, all BTREE-DESIGN§1 large-node trees:

  | Tree | Key → value | Section |
  |---|---|---|
  | Term dictionary | `(kind, key, parent, NormalisedValue, term_id, snapshot)` → statistics + inline postings | INDEX-DESIGN§4.1 |
  | Term table | `term_id` → kind, key and full value | INDEX-DESIGN§4.1 |
  | Postings | `(term_id, id >> 16, snapshot)` → one roaring container | INDEX-DESIGN§3.1–3.2 |
  | Forward | `(oid, snapshot)` → the object's term ids | INDEX-DESIGN§2 |
  | Sequences | `(term_id, position, snapshot)` → oid | INDEX-DESIGN§3.3 |
  | Chunk index | chunk hash → one entry holding those bytes (dedup lookup); chunk boundaries | INDEX-DESIGN§4.3 |

- **Equality, range and prefix** queries are all dictionary lookups or scans: one ordered structure replaces a hash index and a separate range tree.
- **Posting lists** are roaring containers keyed by the high 48 bits of the object id, so ids carry full node and local identity, a small update rewrites one container, and local snapshot diffs work per container. Lists of up to four objects live inline in their dictionary entry.
- **Derived terms** — tags implied by rules, values bucketed by rules, hierarchy roll-ups — live in postings only, computed from direct terms by the ontology's rules (INDEX-DESIGN§2.4). Hierarchical keys store their values as tries of path components (INDEX-DESIGN§4.2); n-grammed keys index the n-grams of their distinct values, not of objects (INDEX-DESIGN§4.2).
- **Bounded memory.** Readers walk trees through a page cache; no index is mirrored whole in memory.
- **TermIds are local to their pool.** Sync carries values, never term ids ([cluster-design.md](cluster-design.md)).

## Invariants

- Every posting of a term is in exactly one place: its dictionary entry's inline list or the postings tree, never both.
- Postings and forward lists agree: at each snapshot, an object is in a term's postings iff the term is in the object's forward list or in the derived closure of its direct terms and object record under that snapshot's ontology (INDEX-DESIGN§2.4).
- A term's `TermId` is never reused, and two dictionary entries never denote the same term.
- Posting ids are full `ObjectId`s (16-bit node, 48-bit local).

## Format specification

The numbered sections below are the normative on-disk and algorithmic specification for this scope; [format-design.md](format-design.md) lists every scope's sections in format order.

## 1. Values and terms

### 1.1 Value encoding

`Value` (the contents of attributes) is the only data type whose shape varies enough that fixed
binary layout is wasteful. It is encoded as positional **CBOR** (FORMAT-DESIGN§1.6): a
two-element array of an integer type tag and the payload:

```
Value ::= [0, text]                      // Text(string)      payload: CBOR major type 3
        | [1, int]                       // Int(i64)          payload: CBOR major type 0/1
        | [2, float]                     // Float(f64)        payload: CBOR major type 7, 64-bit
        | [3, int]                       // Timestamp(i64)    payload: CBOR major type 0/1
        | [4, bytes]                     // Blob(bytes)       payload: CBOR major type 2
                                         // tag 5 unassigned
```

Integers use the shortest CBOR form; a float is always written as a 64-bit CBOR float, so one
`Value` has exactly one encoding. Floats are canonicalised before encoding: `-0.0` becomes
`0.0`, and NaN is rejected as an attribute value.

### 1.2 Terms and TermIds

A **term** is one thing an object can assert:

| Kind | Term | `TermId` |
|---|---|---|
| `0` Tag | tag `t` | `t` (the `TagId`, `< 2³²`) |
| `1` Attr | `(key: TagId, value: Value)`; for a hierarchical key, one path node `(key, parent, component)` (INDEX-DESIGN§4.2) | allocated, `≥ 2³²` |
| `2` Relation | `(predicate: TagId, target: ObjectId)` | allocated, `≥ 2³²` |
| `3` NGram | `(key: TagId, gram)` — derived; its postings are a set of attribute `TermId`s, not objects (INDEX-DESIGN§4.2) | allocated |
| `4` RollUp | `(key: TagId, node: TermId)` — derived; its postings are every object in the node's subtree (INDEX-DESIGN§4.2) | allocated |
| `5`–`255` | reserved | allocated |

Derived terms (kinds 3 and 4, and the tags and bucketed values the ontology's rules derive) are
never in forward entries (INDEX-DESIGN§2.4).

**Allocation.** Attribute and relation terms take `TermId`s from a per-pool counter starting at
2³², assigned in write order and never reused; the counter is the `Term` entry of the root
list head's id counters (ENGINE-DESIGN§1.2), so no deletion or snapshot cleanup can lower it. Journal replay
re-interns values in LSN order from the committed checkpoint's counter, so it assigns the same
`TermId`s.

**Interning.** Writing an assertion looks its term up in the term dictionary (INDEX-DESIGN§4.1).
If present, the existing `TermId` is used; otherwise a `TermId` is allocated and a dictionary
entry and a term-table entry are inserted. Identity is exact — the dictionary compares full
values — so two different values are never the same term. A newly interned term is offered to
the subscriptions and cached queries waiting for its value (SUBSCRIPTIONS-DESIGN "Evaluation").

**Locality.** `TermId`s are meaningful only within their pool. Nothing that leaves the node
carries a `TermId`; sync carries values and receivers intern them.

**Reclamation.** A background scan reclaims a term when all hold:

- its cardinality is zero in every live snapshot, so no object refers to it;
- no rule names it as an input or a `to` (ONTOLOGY-DESIGN "Rules and constraints"), since a rule
  interns its target value at install and keeps it for its lifetime;
- it has no child terms: for a hierarchy node, the dictionary holds no entry with
  `parent` = its `TermId` in any live snapshot (INDEX-DESIGN§4.2). Interior nodes such as
  `europe` in `europe/france/paris` have no objects of their own and live as long as a value
  below them does. A node's children sit directly after the `(kind, key, parent)` prefix, so
  this is one dictionary seek per candidate; a node is reclaimed only after its last child is;
  and
- its dictionary entry's `last_modify_lsn` is older than the oldest retained journal entry
  (JOURNAL-DESIGN§1.6), so no retained history refers to it either.

Reclaiming removes the term's dictionary entries and its term-table record, journaled as one
`ReclaimTerms` entry (JOURNAL-DESIGN§1.3) so replay removes exactly the same terms. Its `TermId`
is never reused, since the counter does not depend on the table's contents. Subscriptions
naming a reclaimed term wait for its value again (SUBSCRIPTIONS-DESIGN "Evaluation").

---

## 2. Forward index

The forward index maps each object to the `TermId`s it asserts **directly**. It answers
"everything about object X" (projection, inspection) and drives cleanup on deletion
(METADATA-DESIGN "Object deletion"). Implied tags are never stored per object: they are the
closure of the direct tags under the ontology (INDEX-DESIGN§2.4).

### 2.1 Entry layout

A BTREE-DESIGN§1 tree of `BtreeKind::Forward`, keyed by `(oid: u64, snapshot: u32)` through the
packed-key codec (BTREE-DESIGN§1.6), with variable-size values. Each value is a `ForwardEntry`:
the object's direct terms in ascending `TermId` order, split into tag terms (`< 2³²`) and other terms,
each run stored as a frame of reference — a base plus fixed-width offsets — so the arrays are
aligned, binary-searchable in place and compact.

```rust
#[repr(C)]
struct ForwardHead {                         // 32 bytes
    tag_count:   u16,                        //  [0..2]   tag terms
    other_count: u16,                        //  [2..4]   attribute and relation terms
    tag_width:   u8,                         //  [4..5]   bytes per tag offset: 1, 2 or 4
    other_width: u8,                         //  [5..6]   bytes per other offset: 1, 2, 4 or 8
    flags:       u8,                         //  [6..7]   FORWARD_FLAG_*
    _pad0:       u8,                         //  [7..8]
    tag_base:    u32,                        //  [8..12]  smallest tag TermId
    order_count: u16,                        // [12..14]  collection terms with an order slot
    annotation_count: u16,                   // [14..16]  relation terms with an annotation slot
    other_base:  u64,                        // [16..24]  smallest other TermId
    modified_ns: i64,                        // [24..32]  last change to the object's direct terms
}
// followed by, each zero-padded to a multiple of 8 bytes:
//   tag_offsets:   [u{8·tag_width};   tag_count]     TermId = tag_base + offset
//   other_offsets: [u{8·other_width}; other_count]   TermId = other_base + offset
//   order_slots:   [(term_id: u64, order: u64); order_count]   ascending term_id
//   annotation_slots: annotation_count × AnnotationSlot, ascending term_id

#[repr(C)]
struct AnnotationSlot {                      // 16-byte head
    term_id: u64,                            //  [0..8]   the relation term
    len:     u32,                            //  [8..12]  bytes of the value encoding that follow
    flags:   u8,                             // [12..13]  ANNOTATION_FLAG_OUT_OF_LINE
    _pad:    [u8; 3],                        // [13..16]
}
// followed by the value's INDEX-DESIGN§1.1 encoding (≤ 96 bytes), zero-padded to 8, or with
// ANNOTATION_FLAG_OUT_OF_LINE a BlobRef (16 B) to a data-bucket extent holding it (len = 16)

const ANNOTATION_FLAG_OUT_OF_LINE: u8 = 1 << 0;

const FORWARD_FLAG_OVERFLOW:  u8 = 1 << 0;   // arrays live in a ForwardOverflow chain
const FORWARD_FLAG_WHITEOUT:  u8 = 1 << 7;   // snapshot whiteout (SNAPSHOTS-DESIGN§1.3)
```

**Order slots.** For each direct term with the ordered or ranked collection flavour, the entry
holds the object's place in that collection: its position for an ordered term, its encoded score
(zero-extended) for a ranked one (INDEX-DESIGN§3.3). The place is stated by the user, so it is
direct state and lives with the term; an object in no collection has `order_count = 0` and no
array.

**Annotation slots.** A relation edge may carry one annotation, a value of the type its
predicate declares (ONTOLOGY-DESIGN "Relation predicates") — an input's content hash, a label, a
range of the target the application encodes. It is direct state stated by the writer, so it lives
with the edge in the subject's entry; it is not indexed and has no postings. Forward traversal
reads it in place; reverse traversal reads it from each subject's entry. Slots vary in size, so
finding one is a scan of the slots; removing the edge removes its slot.

Each width is the smallest of the allowed widths that holds `max − base` for its run. A typical
object with 12 tags (ids within a few thousand of each other) and 3 attributes costs
32 + 24 (12 × u16) + 8 (3 × u16, padded) = **64 bytes**, however many tags those 12 imply.

`modified_ns` is the time of the last mutation that changed the entry — a tag, attribute or
relation added or removed — and is written with it. It times the object's description, while
`ObjectRecord.modified_ns` times its payload (METADATA-DESIGN§1.1). Derived terms changing
through a rule change do not move it: they are not part of the entry.

### 2.2 Overflow

An entry whose arrays exceed 4 KiB (around 2 000 terms) sets `FORWARD_FLAG_OVERFLOW`: the value
holds only the `ForwardHead` followed by a `NodePtr` (ENGINE-DESIGN§1.2), and the arrays — laid
out exactly as above — fill a backward-linked chain of `ForwardOverflow` positional regions
(BTREE-DESIGN§1.7), the `NodePtr` naming the newest. The record array of each region is bytes:
its pages hold the arrays in order, and each region's kind header holds `bytes_used: u32`, the
array bytes it holds, and — in every region but the first — the previous region's `NodePtr`.

The arrays are the concatenation of each region's first `bytes_used` page bytes, oldest region
first; a chain whose total length disagrees with the counts in the head is a format error.

### 2.3 Behaviour

- **Append on flush.** A flush writes only a new sorted run holding the changed entries
  (BTREE-DESIGN§1.2); full compaction (BTREE-DESIGN§1.4) folds runs.
- **Lookup** is one tree descent; listing an object's values goes through the term table
  (INDEX-DESIGN§4.1) for each non-tag term.
- **Diffing** between two local snapshots reads only the blocks whose snapshot range includes
  the changed snapshots (BTREE-DESIGN§1.2); sync ships forward-entry changes from such a diff
  (CLUSTER-DESIGN§1).

### 2.4 Derived terms

An object's **derived terms** are what the ontology's rules (ONTOLOGY-DESIGN "Rules and
constraints") produce from its direct terms: tags from `Implies` and `ValueImplies`, attribute
values from `Bucket`, and the roll-up terms of hierarchical keys (INDEX-DESIGN§4.2). N-gram terms
are not per object; their postings list value terms and change only when a value term is
interned or reclaimed (INDEX-DESIGN§4.2).

**Invariant.** Under the ontology of snapshot *S* (ONTOLOGY-DESIGN§1), an object is in
`postings(t)` at *S* exactly when `t` is one of its direct terms or `t ∈ closure(direct terms)`.
Postings hold direct and derived members alike, so `HasTag` (whether the tag is direct or
implied) and queries on bucketed or rolled-up terms remain single posting reads. System labels
(`_object`, `_presence:remote`, `_writing`, ONTOLOGY-DESIGN "Tags and attribute keys") are
derived from the object record, never held in the forward entry: the record is their only
source, forward entries hold only asserted terms, and `HasTag { direct: true }` never matches
them.

**Closure tables.** At mount, and whenever `rules_epoch` advances, the engine builds from the rules,
for every tag `t`:

- `ancestors[t]` — every tag `t` implies, transitively, as an ascending `u32` array;
- `descendants[t]` — every tag that implies `t`, likewise;
- `value_rules[key]` — the `ValueImplies` and `Bucket` rules on attribute key `key`.

They are derived state, never persisted (about 2 MB each at 100 000 tags with an average depth of
5). For an object with direct terms `D`:

```text
B(D)       = Attr(out_key, bucket(v))      for each Attr(k, v) ∈ D and each Bucket rule on k
           ∪ Attr(out_key, bucket(record.f)) for each record field f with a Bucket rule
                                             (size, created, modified, changed)
V(D)       = the tags named by the ValueImplies rules matching any Attr in D ∪ B(D)
T(D)       = tags(D) ∪ V(D)
G(D)       = T(D) ∪ ⋃ ancestors[t] for t ∈ T(D)                     // every tag the object has
A(D)       = the attribute values named by the ValueImplies rules matching any Attr in D ∪ B(D)
           ∪ the attribute values named by the Implies rules from any tag in G(D)
closure(D) = B(D) ∪ G(D) ∪ A(D)
           ∪ labels(record): _object when the record is live, _presence:remote when its content
                             locator is Remote, _writing while its stream is open
           ∪ for each hierarchical value node in D: the roll-up terms of its ancestors (INDEX-DESIGN§4.2)
```

The order is fixed and single-pass (ONTOLOGY-DESIGN "Rules and constraints"): a `Bucket` reads
only direct attributes and record fields, so `B` never feeds itself, and the attribute values in
`A` are terminal — no rule reads them. The closure tables carry, per tag, the attribute values
its `Implies` rules (with those of its ancestors) produce, beside `ancestors[t]`.

An implementation may cache tag closures by the hash of the direct tag set, since many objects
share one.

**Maintenance:**

| Change | Postings work |
|---|---|
| Add direct term `a` | add the object to `postings(t)` for each `t ∈ closure(D ∪ {a}) − closure(D)` |
| Remove direct term `a` | `before = closure(D)`, `after = closure(D − {a})`; remove the object from `postings(t)` for each `t ∈ before − after` |
| Delete the object | remove it from `postings(t)` for each `t ∈ closure(D)` |
| Any mutation of the object, for `Bucket` rules on `changed` | `changed` becomes the mutation time; when `bucket(now)` differs from `bucket(old changed)`, move the object between the two bucket terms and the tags `ValueImplies` derives from them; tag writes read the record for this and to reject a missing or tombstoned object, and never rewrite it |
| A record field changes (content write) | `before` and `after` are `closure(D)` with the old and new record; only the field's bucket terms and the tags `ValueImplies` derives from them can differ; remove the object from `before − after`, add it to `after − before` |
| The record's state, locator kind or stream state changes | add the object to the labels in `labels(after) − labels(before)`, remove it from those in `labels(before) − labels(after)`; a tombstone removes it from `_object` |
| New `Implies` `a → b` | for each `t ∈ {b} ∪ ancestors[b]`: `postings(t) |= postings(a)` |
| New `ValueImplies` or `Bucket` on key `k` | for every term of key `k` the rule matches: OR that term's postings into the derived term's postings; for `Bucket`, one dictionary scan of `k` groups its value terms by bucket |
| Removed rule | see below |

**Removing a rule.** For an `Implies` rule `a → b`, with the new ontology's tables:

```text
keep     = ⋃ postings(d)  for every d ∈ descendants_new[b]     // still reach b another way
suspects = postings(a) − keep
for each object o in suspects:
    if b ∉ direct(o):                                            // one forward-entry read
        for each t ∈ closure_old(direct(o)) − closure_new(direct(o)):
            remove o from postings(t)
```

`keep` is sound because any object holding some `d` with `d → … → b` reaches `b` from its direct
tags. Forward entries are read only for `suspects` — the objects that may lose tags, whose
postings change anyway — so the work is proportional to the change, not to `postings(a)`.
`ValueImplies` and `Bucket` removals follow the same pattern with the rule's matching value terms
in place of `a`.

**When the rework runs.** Before committing a rule change (ONTOLOGY-DESIGN "Install",
"Upgrade", ONTOLOGY-DESIGN§1), the engine estimates its postings work: the containers to OR, the
value terms to scan, the suspects whose forward entries to read, and the objects a new
constraint must check.

- **At most `rule_rework_inline_max`** (POOL-DESIGN§1.2): the rework runs in the same commit as
  the rule records, the rule is `active` at once, and the invariant holds at every committed
  root.
- **Above it:** the rule records commit with the rule in state `installing` (or `removing`), and
  a reconcile scan (RECONCILE-DESIGN§1.3) reworks postings one 65 536-id window per step, each
  step its own commit. Writes meanwhile compute closures with the rule set as it will be —
  pending rules applied — so an object written during the scan is already right and the scan,
  reaching it, changes nothing. When the scan completes, one commit sets the rule `active` (or
  deletes it) and advances `rules_epoch`.
- **While a rule is pending,** queries on the terms it derives see a result between the old
  rules' and the new rules': it grows window by window for an added rule and shrinks for a
  removed one. That is the contract until the rule is active; `mimir ontology status` lists
  pending rules and their progress. The invariant holds again, for every term, at the commit
  that ends the scan.
- **No snapshot is created while a rule is pending:** `SnapshotCreate` fails with a defined
  error until the scan completes (SNAPSHOTS-DESIGN§1.4), so every snapshot's postings match its
  rules exactly.
- **Constraints** installed this way check existing objects as part of the scan and report
  violators when it completes (ONTOLOGY-DESIGN "Install").

**Reads of an older snapshot** need no closure tables: its postings already hold every derived
member, and `HasTag { direct }` reads forward entries. Only the head keeps closure tables, since
only writes post derived terms. Where one object's closure at a snapshot is needed — listing its
implied tags, or evaluating `matches` there — it is computed lazily by walking that snapshot's
rule records from the object's direct terms, and cached for that snapshot under a memory bound.

---

## 3. Postings

### 3.1 Postings tree

A term's **posting list** is the set of objects asserting it. Lists of up to
`INLINE_POSTINGS_MAX = 4` objects live inline in the term's dictionary entry (INDEX-DESIGN§4.1).
Longer lists live in the postings tree, a BTREE-DESIGN§1 tree of `BtreeKind::Postings` keyed by

```
(term_id: u64, high: u64, snapshot: u32)     // high = ObjectId >> 16  (48 significant bits)
```

through the packed-key codec, one entry per non-empty 65 536-id window of the list. The value is
the window's **container** (INDEX-DESIGN§3.2).

- A list moves from inline to the tree when it gains its fifth object, and back to inline when
  it falls to two; the dictionary entry's `INLINE` flag says which holds it.
- Adding or removing one object rewrites one container entry. An empty container is removed.
- All entries of one term are contiguous in key order, so a query reads a term's containers in
  id order with one range scan, and two terms intersect by walking both scans in step and
  skipping windows absent from either.
- Local snapshot diffs compare containers per `(term_id, high)`; the dictionary entry's
  `generation` and `last_modify_lsn` say whether a term changed at all. Postings never travel
  in sync; each node derives its own (CLUSTER-DESIGN "Selected design").

### 3.2 Containers

A container holds the low 16 bits of each object id in its window, in the smallest of three
forms (the roaring container rules):

```rust
#[repr(C)]
struct ContainerHead {                       // 8 bytes
    kind:          u8,                       // [0..1]  CONTAINER_ARRAY | _BITMAP | _RUN
    _pad:          u8,                       // [1..2]
    entries_m1:    u16,                      // [2..4]  entries − 1 (array: ids; run: runs; bitmap: 1023)
    cardinality:   u32,                      // [4..8]  ids in this container, 1..=65 536
}
// followed by the payload, starting 8-byte aligned:
//   CONTAINER_ARRAY  = 0:  [u16; entries]                  ascending ids, padded to 8 bytes
//   CONTAINER_BITMAP = 1:  [u64; 1024]                     bit i of word w = id 64·w + i
//   CONTAINER_RUN    = 2:  [(start: u16, len_m1: u16); entries]  ascending, non-overlapping
//   CONTAINER_WHITEOUT = 0xFF: no payload — snapshot whiteout (SNAPSHOTS-DESIGN§1.3)
```

| Form | Used when | Cost |
|---|---|---|
| array | cardinality ≤ 4 096 and smaller than the run form | 2 B per id |
| run | 4 × runs < the array or bitmap size | 4 B per run |
| bitmap | otherwise | 8 KiB |

The writer picks the smallest form after every change, so one set has one encoding. Every
payload is an aligned array of `u16` or `u64`: readers borrow it in place from the mapped node
(FORMAT-DESIGN goal 1) and evaluate set operations with integer loads only. This requires the
postings tree's values to start 8-byte aligned within their node.

### 3.3 Ordered and ranked collections

Terms whose declaration has the ordered or ranked collection flavour (ONTOLOGY-DESIGN "Tags and
attribute keys") — a label, or each value of an attribute key such as `playlist = workout` — keep
their membership in postings like any term, and their order in the sequences tree, a
BTREE-DESIGN§1 tree of `BtreeKind::Sequences`:

- **Ordered:** key `(term_id: u64, position: u64, snapshot: u32)` → `oid: u64`. Positions are
  sparse: appending takes the last position plus 2²⁰; inserting between two members takes the
  midpoint; when neighbours are adjacent, the term's positions are renumbered at 2²⁰ spacing in
  one rewrite.
- **Ranked:** key `(term_id: u64, score: u32, oid: u64, snapshot: u32)` → the byte `0x00`, where `score` is
  the order-preserving encoding of an `f32` (sign bit flipped for positives, all bits flipped for
  negatives), so a scan yields members by score.

Each member's position or score is also its forward entry's order slot (INDEX-DESIGN§2.1), the
direct state the sequences tree is maintained from, as postings are. Removing a member, moving it,
re-scoring it or deleting the object reads the slot to find the sequence key, so none of them
scans the sequence. A renumber rewrites the order slot of every member it moves. Placing a
member is `SetOrder` and a renumber `RenumberSequence` (JOURNAL-DESIGN§1.3); the position
encoding is CLUSTER-D6.

---

## 4. Dictionary, range scans and chunks

### 4.1 Term dictionary and term table

**Term dictionary.** A BTREE-DESIGN§1 tree of `BtreeKind::TermDictionary`, keyed by

```
(kind: u8, key: u32, parent: u64, value: NormalisedValue, term_id: u64, snapshot: u32)
```

through the packed-key codec; zero fields pack to almost nothing.

- Tag terms: `kind = 0`, `key` = the tag, `parent = 0`, `value` all zero, `term_id` = the tag.
- Attribute terms: `kind = 1`, `key` = the attribute's key tag, `parent = 0`, `value` =
  `NormalisedValue` of the value (INDEX-DESIGN§4.2). For a hierarchical key each term is one path node: `parent` = the parent
  node's `TermId` (`0` at the root) and `value` = the normalised component (INDEX-DESIGN§4.2).
- Relation terms: `kind = 2`, `key` = the predicate, `value` = the target's `ObjectId`
  big-endian in bytes `[0..8]`, zero elsewhere.
- N-gram terms: `kind = 3`, `key` = the n-grammed attribute key, `value` = the gram's bytes
  (n ≤ 14, exact).
- Roll-up terms: `kind = 4`, `key` = the hierarchical key, `parent` = the node whose subtree it
  covers, `value` zero.
- `term_id` ends the key so that distinct values sharing a normalised prefix stay distinct
  entries, adjacent in key order.

Each value is a `DictEntry`:

```rust
#[repr(C)]
struct DictEntry {                           // 56 bytes
    cardinality:     u64,                    //  [0..8]   objects asserting the term
    last_modify_lsn: u64,                    //  [8..16]  LSN of the last change to its postings
    generation:      u32,                    // [16..20]  bumped on every change to its postings
    flags:           u8,                     // [20..21]  DICT_FLAG_*
    inline_count:    u8,                     // [21..22]  0..=INLINE_POSTINGS_MAX when INLINE
    _pad:            u16,                    // [22..24]
    inline:          [u64; 4],               // [24..56]  ObjectIds when INLINE, ascending; else zero
}

const DICT_FLAG_EXACT:  u8 = 1 << 0;         // NormalisedValue holds the whole value
const DICT_FLAG_INLINE: u8 = 1 << 1;         // postings are `inline`, not in the postings tree
const DICT_FLAG_TERM_SET: u8 = 1 << 2;       // postings are TermIds, not ObjectIds (n-gram terms)
const DICT_FLAG_HAS_ROLLUP: u8 = 1 << 3;     // hierarchy node with a roll-up term (INDEX-DESIGN§4.2)
const DICT_FLAG_WHITEOUT: u8 = 1 << 7;       // snapshot whiteout (SNAPSHOTS-DESIGN§1.3)
```

`(cardinality, generation, last_modify_lsn)` let the query planner order intersections and let a
local diff see which terms changed without reading postings.

**Term table.** A BTREE-DESIGN§1 tree of `BtreeKind::TermTable`, keyed by `term_id: u64`
(snapshot-agnostic: a term never changes once created), holding what the dictionary key cannot:

```rust
#[repr(C)]
struct TermRecord {                          // 8-byte head
    kind:  u8,                               // [0..1]  as in the dictionary key
    flags: u8,                               // [1..2]  TERM_FLAG_*
    _pad:  u16,                              // [2..4]
    key:   u32,                              // [4..8]  attribute key or predicate
}
// followed by:
//   Attr, inline:       the value's INDEX-DESIGN§1.1 encoding (≤ 96 bytes), padded to 8
//   Attr, out of line:  BlobRef (16 B) to a data-bucket extent holding the encoding
//   Relation:           target: u64
//   Attr, hierarchy node (TERM_FLAG_PATH_NODE): parent: u64, then the component's encoding
//                       as for inline Attr
//   NGram, RollUp:      nothing (the dictionary key holds everything)

const TERM_FLAG_OUT_OF_LINE: u8 = 1 << 0;    // the value is in a data-bucket extent
const TERM_FLAG_PATH_NODE:   u8 = 1 << 1;    // a hierarchy node: parent, then component
```

Tag terms have no term-table entry; the ontology defines tags.

The key `u64::MAX` is never a term: it holds `next_term_id` (8 bytes, little-endian) as of the
table's latest flush. A flush apart from a checkpoint (JOURNAL-DESIGN§1.4) holds ids the
committed root's counter does not cover yet, so mount takes the higher of the two counters.

**Equality lookup** of `(key, v)`: normalise `v`; seek to `(1, key, 0, norm, 0)`; for every
entry with that prefix, an `EXACT` entry matches outright, otherwise the term table's full value
is compared. The matching entry's postings are its inline list or its postings-tree range. Most
values (integers, floats, timestamps, text up to 14 bytes) are exact and take one descent.

**Interning** (INDEX-DESIGN§1.2) is the same lookup on the write path; a miss inserts the
dictionary entry and the term record.

### 4.2 Normalised values, range and prefix scans

`NormalisedValue` is a 16-byte order-preserving encoding: comparing two as unsigned byte strings
orders the values they encode.

| ValueType | Encoding (16 bytes) | Exact when |
|---|---|---|
| Int / Timestamp | big-endian `i64` with the sign bit flipped, then zeros | always |
| Float | big-endian IEEE 754 bits — positives with the sign bit flipped, negatives with all bits flipped — then zeros | always |
| Text | first 14 bytes of UTF-8, then `min(length, 255)`, then `1` if longer than 14 bytes else `0` | length ≤ 14 |
| Blob | first 14 bytes, then `min(length, 255)`, then a continuation byte as for Text | length ≤ 14 |

A **range** query `lo ≤ key < hi` scans the dictionary from `(1, key, 0, norm(lo))` to
`(1, key, 0, norm(hi))` and unions the postings of the entries it passes; entries whose
normalised value equals a bound's and are not `EXACT` are compared against the term table's full
value. A **prefix** query on text is the range from the prefix to its successor. Blob values are
equality-only: a range over Blob values is rejected by the query layer.

**Hierarchical keys** (ONTOLOGY-DESIGN "Tags and attribute keys", `hierarchy = sep`) store each value
as a trie of path components: interning `europe/france/paris` interns `europe` under the root,
`france` under `europe` and `paris` under `france`, each a term keyed by `(parent, component)`, and
the object's forward entry holds only the leaf's `TermId`. A value splits at every separator,
empty components included, so its components joined by the separator give back the value
exactly: `/a/b` is the component `""` under the root, then `a`, then `b`, and differs from
`a/b`. Shared prefixes are stored once, and
every component fits the 16-byte `NormalisedValue` far more often than a whole path would. The
children of a node are contiguous in the dictionary, so listing one level is one range scan.
Node terms never change once interned: there is no operation that renames a prefix, and an
object whose value changes simply drops the old leaf term and gains the new one, as for any
attribute.

- **Roll-ups.** A node whose subtree holds more than `ROLLUP_THRESHOLD` distinct node terms
  (64 by default, set per pool) has a roll-up term (kind 4) whose postings are every object in the
  subtree, maintained through the derived closure (INDEX-DESIGN§2.4); the node's dictionary entry
  sets `DICT_FLAG_HAS_ROLLUP`. A roll-up is created when its subtree first crosses the threshold
  and dropped when it falls below half of it, each a rework of that node's postings only.
- **Subtree query** (`key under p`): walk down from `p` to the nearest nodes with roll-ups, read
  their roll-up postings, and union the postings of the remaining nodes of the subtree — at most
  about `ROLLUP_THRESHOLD` of them below each roll-up.
- **Ordering.** Siblings are ordered by normalised component; a range over full paths walks the
  trie in that order.

**N-grammed keys** (`ngram = n`) post the n-grams of their **distinct values**: when an attribute
term of the key is interned, each n-gram of its text (for a hierarchical key, of its component)
gets the term's `TermId` added to the postings of the n-gram term `(3, key, gram)`, flagged
`DICT_FLAG_TERM_SET`; reclaiming the term removes it again. Object writes never touch n-gram
postings.

- **`Contains(s)`** on such a key: intersect the postings of `s`'s n-grams, giving candidate value
  terms; confirm each against its full value in the term table; the result is the union of the
  confirmed terms' object postings. For a hierarchical key, a confirmed node contributes its whole
  subtree (through its roll-ups), since every path through it contains `s`; a pattern spanning
  separators is split on them — interior parts must equal whole components, the first part must
  end a component and the last start one — and matched by walking parent links from the last
  part's candidates. A basename-only search restricts matches to leaf nodes.
- Patterns shorter than `n`, and keys without n-grams, fall back to a scan of the key's dictionary
  entries.

### 4.3 Chunk index and chunk boundaries

An object's content is an ordered list of chunks in the content map (METADATA-DESIGN§1.3); every
entry names its chunk's replicas, so a read needs nothing else. The chunk index is the lookup a
writer uses to find bytes that already exist:

| Structure    | Keyed by             | Role                                                   | Snapshot? |
| ------------ | -------------------- | ------------------------------------------------------ | --------- |
| `ChunkIndex` | chunk hash           | **Dedup lookup.** "Is there already a chunk with hash X, and which entry names it?" → one live holder `(oid, end_offset)`. Never read on the read path. | snapshot-agnostic |
| `ContentMap` | `(oid, end_offset)`  | **Per-object content** (METADATA-DESIGN§1.3): the object's chunks in order, each entry with its replicas. | snapshot-aware |

- **Write with deduplication** (the default, SPECIFICATION-DESIGN§3.5): cut the plaintext into
  chunks (below) → for each, hash it and probe `ChunkIndex` → on a hit, read the holder's entry
  and put a new entry naming the same replicas; on a miss, write the bytes, encrypted with the
  hash tweak, and insert the hash with this entry as holder.
- **Write without deduplication** (streams, and writes the policy marks): chunks are stored as
  written, encrypted with the owner tweak; background deduplication (RECONCILE-DESIGN§1.10)
  later folds them onto existing copies or makes them the copy others find.
- **Reference tracking** is the backpointers' job: every owner of a location has its own
  backpointer (METADATA-DESIGN§2.2), a location is freed when the last goes, and a move updates
  every owner they list. `ChunkIndex` holds no count.
- **Holder upkeep.** When the holder's key is physically removed, the entry moves to another
  owner of the same location, found through its backpointers, or is deleted when none remain.

#### `ChunkIndex`

A **B+ tree of large nodes** (BTREE-DESIGN§1) keyed by `chunk_hash: [u8; 32]`, snapshot-agnostic:

```rust
#[repr(C)]
struct ChunkHolder {                         // 16 bytes — the value
    oid: u64,                                //  [0..8]    an object whose entry names the bytes
    end_offset: u64,                         //  [8..16]   that entry's key in the content map
}
```

A 4 KiB data block (BTREE-DESIGN§1.2) holds about 80 entries — a 32 B key, 1 flag byte and 16 B of
value — so a 256 KiB leaf of 60 data blocks holds about **4 800**. Random-looking BLAKE3 hashes do
not compress (each 32 B hash is four 8-byte `MSB_FIRST` fields with base 0, BTREE-DESIGN§1.6).
Chunk hashes are BLAKE3 of plaintext (pre-compression), so dedup is content-defined.

#### Chunk boundaries

How an object's content is cut into chunks is the chunking axis of its storage policy
(SPECIFICATION-DESIGN§3.5, §9.6), recorded in a `Chunks` object's locator
(METADATA-DESIGN§1.2):

```rust
#[repr(C)]
struct ChunkParamsRecord {                   // 16 bytes — in the Chunks locator (METADATA-DESIGN§1.2)
    algo: u8,                                //  [0..1]   ChunkingAlgo discriminant
    flags: u8,                               //  [1..2]   reserved
    _pad: [u8; 2],                           //  [2..4]
    min_size: u32,                           //  [4..8]   plaintext bytes; ignored when algo == None
    avg_size: u32,                           //  [8..12]
    max_size: u32,                           // [12..16]
}

#[repr(u8)]
enum ChunkingAlgo {
    None      = 0,                           // chunks as written, each at most one bucket (a stream
                                             //   appends one per durable append); the pool default
    FixedSize = 1,                           // fixed-size chunks: resumability and small rewrites
    FastCDC   = 2,                           // content-defined: dedup across edits
    // 3+ reserved for future algorithms
}
```

With compression, a chunk is decoded whole, so the cutter also ends a chunk at
`encoded_extent_max` plaintext bytes (POOL-DESIGN§1.2). At about 43 entries per 4 KiB block (88-byte entries
under ~5-byte keys), a 256 KiB leaf of 62 data blocks holds about 2 650 chunks: ≈ 10 MiB of
plaintext at 4 KiB chunks, ≈ 665 MiB at 256 KiB.

**Re-cutting after policy change.** When the resolved storage policy (SPECIFICATION-DESIGN§3.5) for an
object changes — typically because the operator updated a `PlacementRule::Chunk` or because
an ontology install bumped a tag's `storage.chunking` — reconcile (RECONCILE-DESIGN§1.1) detects the
mismatch by comparing the locator's `ChunkParamsRecord` to the resolved policy and
queues a `WorkKind::OptionUpdate` entry, or, for a policy change affecting many objects, the policy change's scan handles them (RECONCILE-DESIGN§1.3). The pass is a
content rewrite, not a move: it walks the object in windows that end on old chunk boundaries,
re-cuts each window with the new parameters and replaces its keys with one `ReplaceChunks`
(JOURNAL-DESIGN§1.3), so every intermediate recipe reads the same bytes; a final
`FinalizeObject` records the new parameters in the locator. A location is freed when the last
owner naming it goes; keys a snapshot still holds keep theirs (SNAPSHOTS-DESIGN§1.6). Window size is
BLOB-D6 (how large each re-cut window is: a pool-state value, a multiple of the new `max_size`, or
left to the implementation).

- **Concurrent writes.** Reading a window, writing its new chunks and emitting its
  `ReplaceChunks` are not one step, so an application may write into the window meanwhile.
  Before journalling the replace, the engine checks that the object's keys in the window are
  the ones it read; under the engine's single writer the check and the entry are atomic. If they
  changed, the window is redone from the new keys.
- **An `Extent` object becoming `Chunks`, or back,** ends with one `FinalizeObject` that switches
  `content_kind` and range-deletes the old keys `(oid, *)` at the current snapshot in the same
  commit. A snapshot keeps its own version.

**Snapshots.** An edit after a snapshot puts the new keys and whiteouts at the current snapshot
and leaves the snapshot's keys in place, so both versions read their own recipe. Unchanged
ranges are the same keys, visible from both; changed ranges that happen to hold content the
other version has are deduplicated like any other chunk.

---

## Footprint at scale

For 10 M objects with 5–20 tags each (125–200 M tag postings) and one unique `name` attribute
per object:

| Structure | Estimate |
|---|---|
| Postings | 150–400 MB for direct tags (2 B per id in arrays, ~1.25 B in dense bitmaps, far less in runs); × (1 + k) when each tag implies k ancestors |
| Forward | direct terms only: ~40–70 B per object → ~0.4–0.7 GB, independent of implications |
| Dictionary + term table | ~10 M attribute terms × ~100 B (key, entry with inline posting, term record) → ~1 GB; tags negligible |

Roughly 100–250 B per object in all. These are estimates from the layouts above and assumed tag
distributions.
