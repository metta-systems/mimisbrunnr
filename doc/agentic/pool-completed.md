# Pool management — completed

- Placement rules persisted in a B+ tree region — `crates/pool/src/placement.rs`.
- Disk descriptors persisted per disk in the `disks_overflow` region — `crates/pool/src/pool.rs`.
- `StorageTier::name` / `as_str` (and the other disk enums) — `crates/types/src/disk.rs`.
- `PoolManager::add_disk` records the new disk in `PoolConfig` — `crates/pool/src/tier.rs`.
- `brunnr create`, `status`, `add-disk`, `remove-disk` — `bin/brunnr`.
- POOL5: placement rules as one positional `PlacementRuleRecord` per rule keyed `(rule_id, snapshot)`, queries in the stored form, a flush writing only changed records; persisted with the engine checkpoint at a fixed index-zone slot and loaded at open; `DiskEngine::add_placement_rule` / `remove_placement_rule` commit by checkpoint; rule ids from the highest id + 1 until ENGINE7; presence kinds refused until POOL9 — `crates/pool/src/placement.rs` (tests `every_rule_kind_has_fixed_bytes_and_round_trips`, `malformed_records_are_defined_errors`, `adding_one_rule_appends_one_record_and_removals_survive_reopen`), `crates/engine/tests/integration.rs` (`placement_rules_commit_with_a_checkpoint_and_survive_reopen`).
