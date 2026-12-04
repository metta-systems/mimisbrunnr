# Journal (WAL) — open decisions

Design: [journal-design.md](journal-design.md) · Plan: [journal-implementation-plan.md](journal-implementation-plan.md)

## JOURNAL-D1 — Journal mirroring across hot disks

JOURNAL-DESIGN§1.7 defines the mechanism — the same jset written to a journal bucket on each hot disk, merged by `seq` at recovery. Decide the policy: synchronous mirroring with an acknowledgement count (and its default), a primary plus an asynchronous mirror, or no mirroring at all, leaving redundancy to cluster replication. Blocks [JOURNAL6](journal-implementation-plan.md).

## JOURNAL-D2 — Checkpoint triggers: spec and engine disagree

JOURNAL-DESIGN§1.5 lists checkpoint triggers as 30 s of mutation activity or 256 MiB of flushed tree bytes, and journal fill reaching the aggressive band. The engine, which flushes every dirty tree at each checkpoint (the JOURNAL-DESIGN§1.4 "simplest correct policy"), checkpoints at 30 s of activity, 8 MiB journaled since the last checkpoint, and journal fill in the background band (`crates/engine/src/cadence.rs`). Under that policy a background flush is a checkpoint, and 256 MiB of unflushed state would outgrow a 4-bucket journal long before. Options: (a) amend §1.5 to state the triggers per flush policy — whole-tree checkpoints at the background band and 8 MiB journaled, per-node flushing at the aggressive band and 256 MiB flushed; (b) keep §1.5 as written and change the engine to it; (c) amend §1.5 to the engine's numbers alone. Recommendation: (a). Affects [ENGINE13](engine-implementation-plan.md), which brings per-node flushing.

## Future work

- **Group commit across concurrent callers.** When `Sync` callers can wait concurrently, those arriving while a jset is in flight join the next one and are released together once it is durable, so set size grows with load; several jsets may be in flight, acknowledged in sequence (JOURNAL-DESIGN§1.5). Needs callers that overlap in time, for example through the JOURNAL-DESIGN§1.4 locking model.
