# Metadata tables — completed

- Byte-exact 256 KiB object-table and location-table leaf layouts used by `flush_to_region` / `load_from_region` (single leaf) — `crates/meta/src/object_leaf.rs`, `crates/meta/src/location_leaf.rs`.
- Backpointer table persisted in a B+ tree region — `crates/meta/src/backpointer.rs`.
- `ObjectLocation::serialize` returning `Vec<u8>` — `crates/meta/src/location.rs`.
- METADATA3: 32-byte `BackpointerKey` carrying the owner, ordered `(disk_id, bucket_no, sector_offset, owner_kind, owner_key)` through the packed-key codec (owner key as two big-endian fields, so byte-wise); 8-byte `BackpointerValue` with a u24 `length_sectors`; `OwnerKind` Chunk 0, BtreeNode 1, PackedBlock 2, Staging 3; `owners_of` per location — `crates/meta/src/backpointer.rs` (tests `layout_matches_the_spec`, `a_bucket_prefix_scan_returns_exactly_that_buckets_backpointers_one_per_owner`, `a_location_named_by_three_objects_has_three_backpointers_until_the_last_goes`, `a_256_mib_extent_round_trips_its_length_and_longer_ones_are_refused`, `owner_keys_compare_byte_wise`), layout in `validation/src/lib.rs`.
