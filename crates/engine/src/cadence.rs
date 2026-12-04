//! Checkpoint cadence (JOURNAL-DESIGN§1.4, JOURNAL-DESIGN§1.5): what background work is due,
//! asked without blocking against the caller's clock, and running it. The engine starts no
//! thread; the embedder calls [`DiskEngine::run_due`], on the host through [`crate::Driver`].

use core::time::Duration;

use crate::{DiskEngine, EngineError};

/// Mutation activity after which a checkpoint is due, counted from the first entry journaled
/// since the last one.
pub const CHECKPOINT_AFTER: Duration = Duration::from_secs(30);

/// Entry bytes journaled since the last checkpoint past which one is due: the trees' dirty
/// state, which a checkpoint writes in full.
pub const CHECKPOINT_DIRTY_BYTES: u64 = 8 << 20;

/// Reclaim behaviour by journal fill (JOURNAL-DESIGN§1.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ReclaimBand {
    /// Below 25 %.
    Idle,
    /// 25 – 60 %.
    Background,
    /// 60 – 85 %: the driver is woken at once.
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

/// Why a checkpoint is due.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckpointReason {
    /// Journal fill is in the background band or above.
    JournalFill,
    /// More than [`CHECKPOINT_DIRTY_BYTES`] journaled since the last checkpoint.
    DirtyBytes,
    /// [`CHECKPOINT_AFTER`] since the first entry journaled after the last checkpoint.
    Elapsed,
}

/// Background work due at a moment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Due {
    /// A `Buffered` entry's deadline has passed: the open journal set must be written.
    pub journal_flush: bool,
    /// A checkpoint is due, and why.
    pub checkpoint: Option<CheckpointReason>,
    /// The band journal fill is in.
    pub band: ReclaimBand,
}

impl Due {
    /// Whether nothing is due.
    pub fn is_idle(&self) -> bool {
        !self.journal_flush && self.checkpoint.is_none()
    }
}

impl DiskEngine {
    /// What is due at `now_ns` (physical time from the caller's clock). Never blocks and writes
    /// nothing. A checkpoint is due only when something was journaled since the last one.
    pub fn due(&self, now_ns: i64) -> Due {
        let wal = &self.wal;
        let band = ReclaimBand::of(wal.fill_percent());
        let journal_flush = wal.flush_deadline_ns().is_some_and(|deadline| deadline <= now_ns);
        let checkpoint = wal.first_entry_since_checkpoint_ns().and_then(|first_ns| {
            let elapsed_ns = now_ns.saturating_sub(first_ns);
            if band >= ReclaimBand::Background {
                Some(CheckpointReason::JournalFill)
            } else if wal.bytes_since_checkpoint() > CHECKPOINT_DIRTY_BYTES {
                Some(CheckpointReason::DirtyBytes)
            } else if elapsed_ns >= CHECKPOINT_AFTER.as_nanos() as i64 {
                Some(CheckpointReason::Elapsed)
            } else {
                None
            }
        });
        Due { journal_flush: journal_flush && !self.is_read_only(), checkpoint: checkpoint.filter(|_| !self.is_read_only()), band }
    }

    /// Run what is due at `now_ns`: a checkpoint (which writes the open journal set first), or
    /// else the open journal set alone. Returns what was due.
    pub fn run_due(&mut self, now_ns: i64) -> Result<Due, EngineError> {
        let due = self.due(now_ns);
        if due.checkpoint.is_some() {
            self.checkpoint()?;
        } else if due.journal_flush {
            self.flush_due(now_ns)?;
        }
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
