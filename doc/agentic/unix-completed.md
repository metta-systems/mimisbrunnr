# Unix interoperability and FUSE — completed

- Read-only FUSE mount with `/tags/` faceted navigation and the `/paths/` Unix view; writes return `EROFS` — `crates/fuse/src/mimisbrunnr_fs.rs`.
- Selectable mount root `MountRoot` and re-exported `ContentProvider` — `crates/fuse/src/lib.rs`.
- Importer — `crates/unix`.
- UNIX7: `brunnr mount-unix` roots the mount at the Unix view — `bin/brunnr/src/commands.rs`, test `new_with_root_paths_only_redirects_root_to_paths`.
- UNIX1: `/paths/` and `mimir project tree` walk the hierarchical, n-grammed `unix-path` key of the `systems.metta.unix-interop` module, which `mimir project set-path` and `import` install where missing; no path map in memory or in the legacy blob — `crates/unix/systems.metta.unix-interop.toml`, `crates/fuse/src/tag_vfs.rs`, `TermIndex::{node_id, subtree_has_objects}`, tests `an_imported_tree_is_listed_the_same_after_a_reopen_and_after_a_replay` (`bin/mimir/tests/commands.rs`), `resolving_a_path_reads_no_more_blocks_in_a_pool_of_many_paths` (`crates/engine/tests/integration.rs`), `a_path_whose_objects_are_gone_is_neither_listed_nor_found`.
- UNIX11: no path contexts, `Value::Scoped` or export; `unix-path` is a text attribute, `mimir project set-path <oid> <path> | tree [<path>] | import <dir>` — `crates/unix`, `bin/mimir/src/commands.rs`, tests `project_set_path_and_tree`, `project_import_records_paths_without_a_context`, `paths_root_readdir_lists_first_level_entries`, `decode_rejects_unknown_variant`.
