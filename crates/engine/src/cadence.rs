//! Background work (JOURNAL-DESIGN§1.4, JOURNAL-DESIGN§1.5): what is due, asked without
//! blocking against the caller's clock, and running it in [`DiskEngine::step`] calls bounded
//! by a caller-supplied budget. The engine starts no thread; the embedder calls `step`, on the
//! host through [`crate::Driver`] (feature `std`).

use core::time::Duration;

use crate::{DiskEngine, EngineError};

/// Mutation activity after which a checkpoint is due, counted from the first entry journaled
/// since the last one.
pub const CHECKPOINT_AFTER: Duration = Duration::from_secs(30);

/// Tree bytes flushed by node flushes since the last checkpoint past which one is due:
/// committing a root then advances the trim point meaningfully.
pub const CHECKPOINT_FLUSHED_BYTES: u64 = 256 << 20;

/// Reclaim behaviour by journal fill (JOURNAL-DESIGN§1.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ReclaimBand {
    /// Below 25 %: no node flushes.
    Idle,
    /// 25 – 60 %: the node with the highest pin pressure is flushed.
    Background,
    /// 60 – 85 %: the top half of the pinned nodes by pressure are flushed, a checkpoint is
    /// due, and the driver is woken at once.
    Aggressive,
    /// Above 85 %: the next mutation checkpoints inline.
    Stall,
}

impl ReclaimBand {
    /// The band journal fill `percent` falls in.
    pub fn of(percent: u8) -> Self {
        match percent {
            0..25 => Self::Idle,
            25..60 => Self::Background,
            60..=85 => Self::Aggressive,
            _ => Self::Stall,
        }
    }
}

/// An index tree whose pending changes are flushed apart from checkpoints
/// (JOURNAL-DESIGN§1.4): in today's layout each tree is one region, so one node.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum IndexNode {
    /// The term dictionary, term table and postings.
    Terms,
    /// The forward index directory.
    Forward,
    /// The sequences of ordered and ranked collections.
    Sequences,
    /// The chunk index.
    Chunks,
}

impl IndexNode {
    pub const ALL: [Self; 4] = [Self::Chunks, Self::Terms, Self::Forward, Self::Sequences];
}

/// Why a checkpoint is due.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckpointReason {
    /// Journal fill is in the aggressive band or above.
    JournalFill,
    /// More than [`CHECKPOINT_FLUSHED_BYTES`] flushed since the last checkpoint.
    FlushedBytes,
    /// [`CHECKPOINT_AFTER`] since the first entry journaled after the last checkpoint.
    Elapsed,
}

/// Background work due at a moment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Due {
    /// A `Buffered` entry's deadline has passed: the open journal set must be written.
    pub journal_flush: bool,
    /// The nodes to flush, highest pin pressure `(lsn_max − lsn_min) × count` first.
    pub node_flushes: Vec<IndexNode>,
    /// A checkpoint is due, and why.
    pub checkpoint: Option<CheckpointReason>,
    /// The band journal fill is in.
    pub band: ReclaimBand,
}

impl Due {
    /// Whether nothing is due.
    pub fn is_idle(&self) -> bool {
        !self.journal_flush && self.node_flushes.is_empty() && self.checkpoint.is_none()
    }

    /// The units of work due: a journal flush, a node flush, a checkpoint each count one.
    pub fn units(&self) -> usize {
        usize::from(self.journal_flush) + self.node_flushes.len() + usize::from(self.checkpoint.is_some())
    }
}

/// One unit of background work [`DiskEngine::step`] ran.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Work {
    JournalFlush,
    NodeFlush(IndexNode),
    Checkpoint(CheckpointReason),
}

impl DiskEngine {
    /// What is due at `now_ns` (physical time from the caller's clock). Never blocks and writes
    /// nothing. A checkpoint is due only when something was journaled since the last one.
    pub fn due(&self, now_ns: i64) -> Due {
        let wal = &self.wal;
        let band = ReclaimBand::of(wal.fill_percent());
        if self.is_read_only() {
            return Due { journal_flush: false, node_flushes: Vec::new(), checkpoint: None, band };
        }
        let journal_flush = wal.flush_deadline_ns().is_some_and(|deadline| deadline <= now_ns);
        let mut pinned: Vec<(u128, IndexNode)> = IndexNode::ALL
            .into_iter()
            .map(|node| (node, self.engine.node_pin(node)))
            .filter(|(_, pin)| pin.is_active())
            .map(|(node, pin)| (u128::from(pin.lsn_max - pin.lsn_min + 1) * u128::from(pin.count), node))
            .collect();
        pinned.sort_by(|left, right| right.cmp(left));
        let flushes = match band {
            ReclaimBand::Idle => 0,
            ReclaimBand::Background => 1,
            ReclaimBand::Aggressive | ReclaimBand::Stall => pinned.len().div_ceil(2),
        };
        let node_flushes = pinned.into_iter().take(flushes).map(|(_, node)| node).collect();
        let checkpoint = wal.first_entry_since_checkpoint_ns().and_then(|first_ns| {
            if band >= ReclaimBand::Aggressive {
                Some(CheckpointReason::JournalFill)
            } else if self.flushed_bytes_since_checkpoint > CHECKPOINT_FLUSHED_BYTES {
                Some(CheckpointReason::FlushedBytes)
            } else if now_ns.saturating_sub(first_ns) >= CHECKPOINT_AFTER.as_nanos() as i64 {
                Some(CheckpointReason::Elapsed)
            } else {
                None
            }
        });
        Due { journal_flush, node_flushes, checkpoint, band }
    }

    /// Run at most `budget` units of what is due at `now_ns`, in order: the open journal set,
    /// the node flushes by pressure, then a checkpoint (which writes every node and the
    /// journal itself, so it makes the units before it moot). Returns the work run.
    pub fn step(&mut self, now_ns: i64, budget: usize) -> Result<Vec<Work>, EngineError> {
        let due = self.due(now_ns);
        let mut ran = Vec::new();
        if ran.len() < budget && due.checkpoint.is_none() && due.journal_flush {
            self.flush_due(now_ns)?;
            ran.push(Work::JournalFlush);
        }
        for node in due.node_flushes {
            if ran.len() >= budget {
                return Ok(ran);
            }
            self.flush_node(node)?;
            ran.push(Work::NodeFlush(node));
        }
        if let Some(reason) = due.checkpoint
            && ran.len() < budget
        {
            self.checkpoint()?;
            ran.push(Work::Checkpoint(reason));
        }
        Ok(ran)
    }

    /// Run everything due at `now_ns` ([`Self::step`] without a bound). Returns what was due.
    pub fn run_due(&mut self, now_ns: i64) -> Result<Due, EngineError> {
        let due = self.due(now_ns);
        self.step(now_ns, usize::MAX)?;
        Ok(due)
    }

    /// Call `hook` whenever a journaled mutation leaves the journal in the aggressive band
    /// (JOURNAL-DESIGN§1.4), so the embedder's driver wakes at once; `None` removes it.
    pub fn set_pressure_hook(&mut self, hook: Option<Box<dyn Fn() + Send + Sync>>) {
        self.pressure_hook = hook;
    }

    /// After each journaled mutation: wake the driver in the aggressive band, checkpoint
    /// inline in the stall band rather than wait on a thread the engine does not own.
    pub(crate) fn relieve_journal_pressure(&mut self) -> Result<(), EngineError> {
        match ReclaimBand::of(self.wal.fill_percent()) {
            ReclaimBand::Stall => self.checkpoint(),
            ReclaimBand::Aggressive => {
                if let Some(hook) = &self.pressure_hook {
                    hook();
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }
}
