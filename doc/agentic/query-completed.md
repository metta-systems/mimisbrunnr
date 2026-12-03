# Query and SQL — completed

- Bitmap-algebra executor, query parser and faceted explorer — `crates/query`.
- Read-only SQL layer (parser, planner, executor) over the query executor — `crates/sql`.
- `mimir sql [<statement>]`: one-shot statement, or an interactive REPL (multi-line statements ending with `;`, `.help`, `.tables`, `.tags`, `.schema`, `.quit`) — `bin/mimir/src/commands.rs` `run_sql_repl`, test `sql_repl_runs_multiline_statements_and_survives_errors`.
- QUERY11: `Query::encode_stored` / `decode_stored`, the QUERY-DESIGN§1.2 stored form with tags by `TagUid` through caller-supplied lookups; `IsA` and today's `HasTag` write `HasTag { direct: false }`; an unknown uid loads as `UNKNOWN_TAG`; `HasKey`, `Under` and `direct: true` decode to `QueryVariantUnsupported` until QUERY13 — `crates/types/src/query.rs` (tests `every_variant_has_fixed_stored_bytes_and_round_trips`, `malformed_stored_queries_are_defined_errors`, `an_unknown_uid_loads_as_a_tag_that_matches_nothing`).
- QUERY2: `Lt`/`Le`/`Gt`/`Ge`/`Prefix` scan the term dictionary between normalised bounds (prefix floor and ceiling at a bound's first 14 bytes) and confirm full values; a range over Blob values is `UnsupportedCmpOp` — `crates/query/src/executor.rs`, `crates/index/src/terms.rs` (test `ranges_and_prefixes_match_a_full_scan`).
