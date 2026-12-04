# Subscriptions — completed

- Per-record subscription tree: `SubscriptionsKey { id, snapshot }` packed key, CBOR `VARINT` value, `next_id` derived at boot — `crates/watch/src/engine.rs`.
- `WatchError::Storage(#[from] StorageError)` — `crates/watch/src/error.rs`.
- `Display` for `WatchEvent` — `crates/types/src/watch.rs`.
- SUBSCRIPTION2: the subscriptions tree keeps its region across commits through the index crate's `LiveTree`; registering, removing, pausing, resuming, moving the cursor and changing membership mark that subscription's record, a flush appends one run of the marked records (a whiteout for a removed one) and nothing when none changed, and the tree's pin reaches `Wal::set_pins` — `crates/watch/src/engine.rs` (test `mutating_one_of_a_thousand_subscriptions_appends_a_one_entry_run`), `crates/index/src/live_tree.rs`, `crates/engine/src/engine.rs`.
