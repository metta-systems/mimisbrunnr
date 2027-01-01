//! The journal: an ordered list of buckets (JOURNAL-DESIGN§1.1) holding write-once journal
//! sets (JOURNAL-DESIGN§1.2), recovered by walking valid consecutive sets (JOURNAL-DESIGN§1.5)
//! and trimmed by `last_seq` (JOURNAL-DESIGN§1.4).
//!
//! Entries gather in the open jset; a `Sync` append, [`Wal::flush`], a deadline passed to
//! [`Wal::flush_due`] or the size cap writes it with one write-through write, or one write and
//! one flush (JOURNAL-DESIGN§1.5). One append runs at a time.

use {
    log::trace,
    mimisbrunnr_storage::{BLOCK_SIZE, BlockDevice, JournalPin, read_aligned},
    mimisbrunnr_types::HybridTimestamp,
};

use crate::{
    entry::WalOp,
    error::WalError,
    jset::{self, JsetHeader, NewEntry, WalEntry},
};

/// Largest `seq` whose LSNs fit in 64 bits.
const MAX_SEQ: u64 = (1 << 48) - 1;

/// One bucket of the journal list.
#[derive(Clone, Copy, Debug)]
struct JournalBucket {
    bucket_no: u32,
    /// First and newest `seq` written in the bucket since it was last taken; `None` when it
    /// holds nothing replay could need.
    seqs: Option<(u64, u64)>,
}

/// The journal of one disk.
pub struct Wal {
    bucket_size_log2: u8,
    buckets: Vec<JournalBucket>,
    /// Index into `buckets` of the bucket being written.
    current: usize,
    /// Next unwritten sector of the current bucket.
    next_sector: u32,
    next_seq: u64,
    /// Seq of the jset holding the newest committed checkpoint.
    checkpoint_seq: u64,
    /// Seq of the lowest live pin's `lsn_min`, if any node holds one.
    pinned_seq: Option<u64>,
    /// `last_seq` of the newest jset written; buckets wholly older than it are free.
    durable_last_seq: u64,
    read_only: bool,
    /// Entries of the open jset (seq `next_seq`), not yet written.
    open: Vec<NewEntry>,
    /// Timestamp of the open jset's first entry, its base.
    open_timestamp: Option<HybridTimestamp>,
    /// Physical time (ns) by which the open jset's `Buffered` entries must be durable.
    open_deadline_ns: Option<i64>,
    /// Entry bytes journaled since the newest checkpoint: what the trees hold unflushed.
    bytes_since_checkpoint: u64,
    /// Physical time (ns) of the first entry journaled since the newest checkpoint.
    first_entry_since_checkpoint_ns: Option<i64>,
    /// Where the newest jset written or recovered (seq `next_seq - 1`) starts: bucket index
    /// and sector.
    last_written: Option<(usize, u32)>,
}

/// A journal opened at the jset a checkpoint hint names (ENGINE-DESIGN§1.1), with every entry
/// from that jset on.
pub struct HintedJournal {
    pub wal: Wal,
    /// The entries of the hinted jset and of every valid consecutive one after it.
    pub entries: Vec<WalEntry>,
    /// Valid jsets read: 1 after a clean unmount.
    pub jsets_read: usize,
}

/// How durable a mutation is when its call returns (JOURNAL-DESIGN§1.5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Durability {
    /// Durable, with every earlier entry, before the call returns.
    Sync,
    /// Durable no later than `max_delay` after the call, through a `Sync`,
    /// a commit, a full jset or the embedder's `flush_due` calls.
    Buffered { max_delay: core::time::Duration },
}

impl Wal {
    fn new(bucket_size_log2: u8, bucket_numbers: &[u32], read_only: bool) -> Result<Self, WalError> {
        if bucket_numbers.is_empty() {
            return Err(WalError::InvalidGeometry("no journal buckets"));
        }
        if !(12..=63).contains(&bucket_size_log2) {
            return Err(WalError::InvalidGeometry("bucket size"));
        }
        Ok(Self {
            bucket_size_log2,
            buckets: bucket_numbers
                .iter()
                .map(|&bucket_no| JournalBucket { bucket_no, seqs: None })
                .collect(),
            current: 0,
            next_sector: 0,
            next_seq: 1,
            checkpoint_seq: 0,
            pinned_seq: None,
            durable_last_seq: 0,
            read_only,
            open: Vec::new(),
            open_timestamp: None,
            open_deadline_ns: None,
            bytes_since_checkpoint: 0,
            first_entry_since_checkpoint_ns: None,
            last_written: None,
        })
    }

    fn sectors_per_bucket(&self) -> u32 {
        ((1u64 << self.bucket_size_log2) / BLOCK_SIZE as u64).min(u32::MAX as u64) as u32
    }

    fn offset(&self, index: usize, sector: u32) -> u64 {
        ((self.buckets[index].bucket_no as u64) << self.bucket_size_log2)
            + sector as u64 * BLOCK_SIZE as u64
    }

    /// Start an empty journal in `bucket_numbers`, zeroing them so no earlier data reads as
    /// a jset.
    pub fn format(
        device: &dyn BlockDevice,
        bucket_size_log2: u8,
        bucket_numbers: &[u32],
    ) -> Result<Self, WalError> {
        trace!("journal::format buckets={bucket_numbers:?}");
        let wal = Self::new(bucket_size_log2, bucket_numbers, false)?;
        let zeros = vec![0u8; 1 << bucket_size_log2];
        for index in 0..wal.buckets.len() {
            device.write_at(wal.offset(index, 0), &zeros)?;
        }
        device.sync()?;
        Ok(wal)
    }

    /// Recover the journal in `bucket_numbers` (JOURNAL-DESIGN§1.5): read the first jset of
    /// every bucket, start at the bucket holding the newest one's `last_seq` and walk valid
    /// consecutive sets to the tail.
    pub fn open(
        device: &dyn BlockDevice,
        bucket_size_log2: u8,
        bucket_numbers: &[u32],
    ) -> Result<Self, WalError> {
        Self::recover(device, bucket_size_log2, bucket_numbers, false)
    }

    /// [`Wal::open`] for inspection: every mutating call fails with [`WalError::ReadOnly`].
    pub fn open_read_only(
        device: &dyn BlockDevice,
        bucket_size_log2: u8,
        bucket_numbers: &[u32],
    ) -> Result<Self, WalError> {
        Self::recover(device, bucket_size_log2, bucket_numbers, true)
    }

    fn recover(
        device: &dyn BlockDevice,
        bucket_size_log2: u8,
        bucket_numbers: &[u32],
        read_only: bool,
    ) -> Result<Self, WalError> {
        let mut wal = Self::new(bucket_size_log2, bucket_numbers, read_only)?;
        let mut firsts = Vec::with_capacity(wal.buckets.len());
        for index in 0..wal.buckets.len() {
            firsts.push(wal.read_jset(device, index, 0)?.map(|(header, _)| header));
        }
        let valid = || firsts.iter().enumerate().filter_map(|(index, first)| Some((index, first.as_ref()?)));
        let Some((_, newest)) = valid().max_by_key(|(_, header)| header.seq) else {
            return Ok(wal);
        };
        let needed = newest.last_seq;
        let start = valid()
            .filter(|(_, header)| header.seq <= needed)
            .max_by_key(|(_, header)| header.seq)
            .or_else(|| valid().min_by_key(|(_, header)| header.seq))
            .map(|(index, _)| index)
            .expect("a valid first jset exists");

        let mut chain = Vec::new();
        let (tail_bucket, tail_sector, next_seq) = wal.walk(device, start, 0, |index, sector, header, _| {
            chain.push((index, sector, *header));
            Ok(())
        })?;
        for &(index, sector, header) in &chain {
            let seqs = &mut wal.buckets[index].seqs;
            let first = if sector == 0 { header.seq } else { seqs.map_or(header.seq, |(first, _)| first) };
            *seqs = Some((first, header.seq));
        }
        let (last_index, last_sector, last_header) = *chain.last().expect("the start jset is valid");
        wal.last_written = Some((last_index, last_sector));
        wal.current = tail_bucket;
        wal.next_sector = tail_sector;
        wal.next_seq = next_seq;
        wal.checkpoint_seq = last_header.last_seq;
        wal.durable_last_seq = last_header.last_seq;
        trace!(
            "journal::open start={start} tail=({tail_bucket}, {tail_sector}) next_seq={next_seq} last_seq={}",
            last_header.last_seq
        );
        Ok(wal)
    }

    /// Open the journal at the jset `hint` names — `journal_index`, `sector` and the LSN of
    /// the checkpoint entry in it — and walk the valid consecutive jsets after it (ENGINE-DESIGN
    /// §1.2). `None` when no jset with that seq is there any longer: recover with
    /// [`Self::open`]. Nothing before the hinted jset is read or kept live.
    pub fn open_at(
        device: &dyn BlockDevice,
        bucket_size_log2: u8,
        bucket_numbers: &[u32],
        hint: (u16, u16, u64),
        read_only: bool,
    ) -> Result<Option<HintedJournal>, WalError> {
        let (journal_index, sector, lsn) = hint;
        let mut wal = Self::new(bucket_size_log2, bucket_numbers, read_only)?;
        let (index, sector, seq) = (usize::from(journal_index), u32::from(sector), lsn >> 16);
        if index >= wal.buckets.len()
            || wal.read_jset(device, index, sector)?.is_none_or(|(header, _)| header.seq != seq)
        {
            return Ok(None);
        }
        let mut chain = Vec::new();
        let mut entries = Vec::new();
        let (tail_bucket, tail_sector, next_seq) = wal.walk(device, index, sector, |index, sector, header, bytes| {
            chain.push((index, sector, header.seq));
            entries.extend(jset::decode_entries(header, bytes)?);
            Ok(())
        })?;
        for &(index, _, jset_seq) in &chain {
            let seqs = &mut wal.buckets[index].seqs;
            *seqs = Some((seqs.map_or(jset_seq, |(first, _)| first), jset_seq));
        }
        let (last_index, last_sector, _) = *chain.last().expect("the hinted jset is valid");
        wal.last_written = Some((last_index, last_sector));
        wal.current = tail_bucket;
        wal.next_sector = tail_sector;
        wal.next_seq = next_seq;
        wal.checkpoint_seq = seq;
        wal.durable_last_seq = seq;
        trace!("journal::open_at hint=({journal_index}, {sector}) seq={seq} jsets={}", chain.len());
        Ok(Some(HintedJournal { wal, entries, jsets_read: chain.len() }))
    }

    /// Where the jset holding `lsn` starts — journal index and sector — when it is the newest
    /// written: what a checkpoint hint names (ENGINE-DESIGN§1.1).
    pub fn jset_position(&self, lsn: u64) -> Option<(u16, u16)> {
        let (index, sector) = self.last_written?;
        (self.next_seq.checked_sub(1) == Some(lsn >> 16))
            .then(|| Some((u16::try_from(index).ok()?, u16::try_from(sector).ok()?)))
            .flatten()
    }

    /// Walk valid consecutive jsets from `start_sector` of bucket `start`, calling `visit` for
    /// each, and return the position after the last one and the seq the next would carry. A
    /// set that does not fit the rest of a bucket begins the next bucket in list order.
    fn walk(
        &self,
        device: &dyn BlockDevice,
        start: usize,
        start_sector: u32,
        mut visit: impl FnMut(usize, u32, &JsetHeader, &[u8]) -> Result<(), WalError>,
    ) -> Result<(usize, u32, u64), WalError> {
        let (mut index, mut sector) = (start, start_sector);
        let Some((first, _)) = self.read_jset(device, start, start_sector)? else {
            return Ok((start, start_sector, self.next_seq));
        };
        let mut expected = first.seq;
        loop {
            let found = match self.read_jset(device, index, sector)?.filter(|(header, _)| header.seq == expected) {
                Some(found) => Some(found),
                None => {
                    let next = (index + 1) % self.buckets.len();
                    let found = self.read_jset(device, next, 0)?.filter(|(header, _)| header.seq == expected);
                    if found.is_some() {
                        (index, sector) = (next, 0);
                    }
                    found
                }
            };
            let Some((header, words)) = found else {
                return Ok((index, sector, expected));
            };
            let bytes: &[u8] = bytemuck::cast_slice(&words);
            visit(index, sector, &header, bytes)?;
            sector += (bytes.len() / BLOCK_SIZE) as u32;
            expected = header.seq + 1;
        }
    }

    /// The valid jset at `sector` of bucket `index` with its bytes in an 8-aligned buffer, or
    /// `None`.
    fn read_jset(
        &self,
        device: &dyn BlockDevice,
        index: usize,
        sector: u32,
    ) -> Result<Option<(JsetHeader, Vec<u64>)>, WalError> {
        let room = self.sectors_per_bucket().saturating_sub(sector) as usize * BLOCK_SIZE;
        if room == 0 {
            return Ok(None);
        }
        let offset = self.offset(index, sector);
        let mut words = read_aligned(device, offset, BLOCK_SIZE)?;
        let Some((header, size)) = jset::header_and_size(bytemuck::cast_slice(&words)) else {
            return Ok(None);
        };
        if size > room {
            return Ok(None);
        }
        if size > BLOCK_SIZE {
            words = read_aligned(device, offset, size)?;
        }
        Ok(jset::checksum_holds(bytemuck::cast_slice(&words)).then_some((header, words)))
    }

    /// Whether bucket `index` may take new jsets: it is not being written and holds nothing
    /// as new as the durable `last_seq`.
    fn is_free(&self, index: usize) -> bool {
        index != self.current
            && self.buckets[index].seqs.is_none_or(|(_, newest)| newest < self.durable_last_seq)
    }

    // ---------- State ----------

    /// Whether this journal was opened read-only.
    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// LSN the next appended entry gets.
    pub fn next_lsn(&self) -> u64 {
        jset::lsn(self.next_seq, self.open.len() as u16)
    }

    /// LSN of the first entry of the jset holding the newest committed checkpoint.
    pub fn last_checkpoint_lsn(&self) -> u64 {
        jset::lsn(self.checkpoint_seq, 0)
    }

    /// `last_seq` the next jset records (JOURNAL-DESIGN§1.4): the newest checkpoint's seq,
    /// or the lowest live pin's if that is older.
    // TODO(JOURNAL13): or the oldest retained history's.
    fn trim_seq(&self) -> u64 {
        self.pinned_seq.map_or(self.checkpoint_seq, |pinned| pinned.min(self.checkpoint_seq))
    }

    /// Hold back the journal for the nodes' pins: no jset at or after the lowest live
    /// `lsn_min` is freed until the pins move past it. Pins live in memory; the next jset
    /// written records the trim point they set.
    pub fn set_pins<'pin>(&mut self, pins: impl IntoIterator<Item = &'pin JournalPin>) {
        self.pinned_seq = pins.into_iter().filter(|pin| pin.is_active()).map(|pin| pin.lsn_min >> 16).min();
    }

    /// Buckets in the journal list.
    pub fn bucket_count(&self) -> usize {
        self.buckets.len()
    }

    /// Buckets holding jsets replay may still need.
    pub fn live_bucket_count(&self) -> usize {
        (0..self.buckets.len())
            .filter(|&index| self.buckets[index].seqs.is_some() && !self.is_free(index))
            .count()
    }

    /// Journal fill (JOURNAL-DESIGN§1.4), in percent of the journal's sectors: every bucket
    /// replay still needs counts whole, the bucket being written up to its next sector.
    /// Buckets the next jset frees, by naming the newest checkpoint or pin, count as free.
    pub fn fill_percent(&self) -> u8 {
        let trim_seq = self.trim_seq().max(self.durable_last_seq);
        let spb = u64::from(self.sectors_per_bucket());
        let full_buckets = (0..self.buckets.len())
            .filter(|&index| index != self.current)
            .filter(|&index| self.buckets[index].seqs.is_some_and(|(_, newest)| newest >= trim_seq))
            .count() as u64;
        let used = full_buckets * spb + u64::from(self.next_sector);
        (used * 100 / (self.buckets.len() as u64 * spb)) as u8
    }

    /// Count `entry`, replayed from after the committed root, as journaled since the newest
    /// checkpoint: replay puts it back into the trees unflushed.
    pub fn note_replayed(&mut self, entry: &WalEntry) {
        self.bytes_since_checkpoint += jset::entries_len([entry.payload.len()]) as u64;
        self.first_entry_since_checkpoint_ns.get_or_insert(entry.timestamp.physical_ns);
    }

    /// Entry bytes journaled since the newest checkpoint, replayed ones included.
    pub fn bytes_since_checkpoint(&self) -> u64 {
        self.bytes_since_checkpoint
    }

    /// Physical time (ns) of the first entry journaled since the newest checkpoint, if any.
    pub fn first_entry_since_checkpoint_ns(&self) -> Option<i64> {
        self.first_entry_since_checkpoint_ns
    }

    /// Physical time (ns) by which the open jset must be written for its `Buffered` entries.
    pub fn flush_deadline_ns(&self) -> Option<i64> {
        self.open_deadline_ns
    }

    // ---------- Append ----------

    /// Append `op` and make it durable, with every entry before it, before
    /// returning its LSN.
    pub fn append(
        &mut self,
        device: &dyn BlockDevice,
        op: &WalOp,
        timestamp: HybridTimestamp,
    ) -> Result<u64, WalError> {
        Ok(self.append_batch(device, std::slice::from_ref(op), timestamp, Durability::Sync)?[0])
    }

    /// Append `ops` to the open jset, all in one jset so replay applies all
    /// of them or none, and return their LSNs in order. `Sync` writes the
    /// open jset before returning; `Buffered` leaves it open until a `Sync`,
    /// [`Self::flush`], [`Self::flush_due`] past the deadline, or a batch that
    /// would not fit beside it, by size or by its time's distance from the set's first.
    pub fn append_batch(
        &mut self,
        device: &dyn BlockDevice,
        ops: &[WalOp],
        timestamp: HybridTimestamp,
        durability: Durability,
    ) -> Result<Vec<u64>, WalError> {
        if self.read_only {
            return Err(WalError::ReadOnly);
        }
        if ops.is_empty() {
            return match durability {
                Durability::Sync => self.flush(device).map(|()| Vec::new()),
                Durability::Buffered { .. } => Ok(Vec::new()),
            };
        }
        let encoded = ops.iter().map(WalOp::encode).collect::<Result<Vec<_>, _>>()?;
        let batch_len = jset::entries_len(encoded.iter().map(|(_, payload)| payload.len()));
        if !jset::fits(encoded.len(), batch_len) {
            return Err(WalError::PayloadTooLarge { size: batch_len, max: jset::JSET_MAX_SIZE });
        }
        let open_len = jset::entries_len(self.open.iter().map(|entry| entry.payload.len()));
        let out_of_range = self.open_timestamp.is_some_and(|base| jset::hlc_delta(base, timestamp.physical_ns).is_none());
        if out_of_range || !jset::fits(self.open.len() + encoded.len(), open_len + batch_len) {
            self.flush(device)?;
        }
        let first_index = self.open.len();
        let lsns = (0..encoded.len()).map(|index| jset::lsn(self.next_seq, (first_index + index) as u16)).collect();
        let physical_ns = timestamp.physical_ns;
        self.open.extend(encoded.into_iter().map(|(op_kind, payload)| NewEntry { op_kind, physical_ns, payload }));
        self.open_timestamp.get_or_insert(timestamp);
        self.bytes_since_checkpoint += batch_len as u64;
        self.first_entry_since_checkpoint_ns.get_or_insert(timestamp.physical_ns);
        match durability {
            Durability::Sync => self.flush(device)?,
            Durability::Buffered { max_delay } => {
                let deadline = timestamp.physical_ns.saturating_add(i64::try_from(max_delay.as_nanos()).unwrap_or(i64::MAX));
                self.open_deadline_ns = Some(self.open_deadline_ns.map_or(deadline, |earlier| earlier.min(deadline)));
            }
        }
        Ok(lsns)
    }

    /// Write the open jset, if it holds entries, and wait for it to be durable.
    pub fn flush(&mut self, device: &dyn BlockDevice) -> Result<(), WalError> {
        let Some(timestamp) = self.open_timestamp else {
            return Ok(());
        };
        let open = std::mem::take(&mut self.open);
        if let Err(error) = self.append_raw(device, &open, timestamp) {
            self.open = open; // still open: a later flush retries
            return Err(error);
        }
        self.open_timestamp = None;
        self.open_deadline_ns = None;
        Ok(())
    }

    /// Write the open jset if a `Buffered` entry's deadline is at or before
    /// `now_ns` (physical time from the caller's clock). Never blocks on
    /// anything else; returns whether it wrote.
    pub fn flush_due(&mut self, device: &dyn BlockDevice, now_ns: i64) -> Result<bool, WalError> {
        match self.open_deadline_ns {
            Some(deadline) if deadline <= now_ns => self.flush(device).map(|()| true),
            _ => Ok(false),
        }
    }

    /// Whether the open jset holds entries not yet written.
    pub fn has_open_entries(&self) -> bool {
        !self.open.is_empty()
    }

    /// Write one jset of `entries`; returns its sequence number.
    fn append_raw(
        &mut self,
        device: &dyn BlockDevice,
        entries: &[NewEntry],
        base: HybridTimestamp,
    ) -> Result<u64, WalError> {
        if self.read_only {
            return Err(WalError::ReadOnly);
        }
        let seq = self.next_seq;
        if seq > MAX_SEQ {
            return Err(WalError::LsnOverflow);
        }
        let trim_seq = self.trim_seq();
        let words = jset::encode(seq, trim_seq, entries, base)?;
        let bytes: &[u8] = bytemuck::cast_slice(&words);
        let sectors = (bytes.len() / BLOCK_SIZE) as u32;
        if sectors > self.sectors_per_bucket() {
            return Err(WalError::InvalidGeometry("jset larger than a bucket"));
        }
        if self.next_sector + sectors > self.sectors_per_bucket() {
            let next = (self.current + 1) % self.buckets.len();
            if !self.is_free(next) {
                return Err(WalError::JournalFull { buckets: self.buckets.len() });
            }
            self.current = next;
            self.next_sector = 0;
            self.buckets[next].seqs = None;
        }
        let offset = self.offset(self.current, self.next_sector);
        if !device.write_through(offset, bytes)? {
            device.write_at(offset, bytes)?;
            device.sync()?;
        }

        let bucket = &mut self.buckets[self.current];
        bucket.seqs = Some((bucket.seqs.map_or(seq, |(first, _)| first), seq));
        self.last_written = Some((self.current, self.next_sector));
        self.next_sector += sectors;
        self.next_seq = seq + 1;
        self.durable_last_seq = trim_seq;
        trace!("journal::append seq={seq} entries={}", entries.len());
        Ok(seq)
    }

    // ---------- Checkpoint and replay ----------

    /// Record that the checkpoint entry at `lsn` is committed: later jsets name its jset as
    /// the oldest replay needs, and buckets wholly older than it are freed once one of them is
    /// durable.
    pub fn checkpoint(&mut self, lsn: u64) -> Result<(), WalError> {
        if self.read_only {
            return Err(WalError::ReadOnly);
        }
        self.checkpoint_seq = self.checkpoint_seq.max(lsn >> 16);
        self.bytes_since_checkpoint = 0;
        self.first_entry_since_checkpoint_ns = None;
        Ok(())
    }

    /// Every entry from `start_lsn` on that the journal still holds, in LSN order.
    pub fn entries_from(&self, device: &dyn BlockDevice, start_lsn: u64) -> Result<Vec<WalEntry>, WalError> {
        let oldest = (0..self.buckets.len())
            .filter(|&index| !self.is_free(index))
            .filter_map(|index| Some((index, self.buckets[index].seqs?.0)))
            .min_by_key(|&(_, first)| first);
        let Some((start, _)) = oldest else {
            return Ok(Vec::new());
        };
        let mut entries = Vec::new();
        self.walk(device, start, 0, |_, _, header, bytes| {
            if jset::lsn(header.seq, u16::MAX) >= start_lsn {
                entries.extend(jset::decode_entries(header, bytes)?.into_iter().filter(|entry| entry.lsn >= start_lsn));
            }
            Ok(())
        })?;
        Ok(entries)
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::entry::{AddTag, AppendChunks, CreateObject, WalOpKind},
        mimisbrunnr_storage::{FileBlockDevice, StorageError},
        std::sync::Mutex,
        tempfile::NamedTempFile,
    };

    const BUCKET_LOG2: u8 = 16; // 64 KiB buckets: 16 sectors
    const BUCKETS: [u32; 4] = [3, 4, 5, 6];

    /// Records every write after it is armed.
    /// Counts barriers (`sync`, write-through writes) always.
    struct TrackingDevice {
        inner: FileBlockDevice,
        writes: Mutex<Option<Vec<(u64, usize)>>>,
        syncs: Mutex<usize>,
        /// Offers write-through writes, counted here.
        write_through: Option<Mutex<usize>>,
    }

    impl BlockDevice for TrackingDevice {
        fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), StorageError> {
            self.inner.read_at(offset, buf)
        }
        fn write_at(&self, offset: u64, buf: &[u8]) -> Result<(), StorageError> {
            if let Some(writes) = self.writes.lock().unwrap().as_mut() {
                writes.push((offset, buf.len()));
            }
            self.inner.write_at(offset, buf)
        }
        fn capacity(&self) -> u64 {
            self.inner.capacity()
        }
        fn sync(&self) -> Result<(), StorageError> {
            *self.syncs.lock().unwrap() += 1;
            self.inner.sync()
        }
        fn write_through(&self, offset: u64, buf: &[u8]) -> Result<bool, StorageError> {
            let Some(count) = &self.write_through else {
                return Ok(false);
            };
            *count.lock().unwrap() += 1;
            self.inner.write_at(offset, buf)?;
            Ok(true)
        }
    }

    impl TrackingDevice {
        fn arm(&self) {
            *self.writes.lock().unwrap() = Some(Vec::new());
            *self.syncs.lock().unwrap() = 0;
        }

        /// Writes and barriers since [`Self::arm`].
        fn writes_and_barriers(&self) -> (usize, usize) {
            (self.writes.lock().unwrap().as_ref().map_or(0, Vec::len), *self.syncs.lock().unwrap())
        }
    }

    fn device() -> (NamedTempFile, TrackingDevice) {
        let file = NamedTempFile::new().unwrap();
        let inner = FileBlockDevice::open(file.path(), 8 << BUCKET_LOG2).unwrap();
        (file, TrackingDevice { inner, writes: Mutex::new(None), syncs: Mutex::new(0), write_through: None })
    }

    const SOON: Durability = Durability::Buffered { max_delay: core::time::Duration::from_millis(100) };

    #[test]
    fn one_sync_append_on_an_idle_journal_is_one_write_and_one_barrier() {
        let (_file, device) = device();
        let mut wal = format(&device);
        device.arm();
        wal.append(&device, &create_object(1), timestamp()).unwrap();
        assert_eq!(device.writes_and_barriers(), (1, 1));
    }

    #[test]
    fn a_hundred_buffered_appends_and_one_sync_are_one_write_and_one_barrier() {
        let (_file, device) = device();
        let mut wal = format(&device);
        device.arm();
        let mut lsns = Vec::new();
        for oid in 0..100 {
            lsns.extend(wal.append_batch(&device, &[create_object(oid)], timestamp(), SOON).unwrap());
        }
        assert_eq!(device.writes_and_barriers(), (0, 0), "buffered entries wait in the open jset");
        assert!(wal.has_open_entries());
        lsns.extend(wal.append_batch(&device, &[create_object(100)], timestamp(), Durability::Sync).unwrap());
        assert_eq!(device.writes_and_barriers(), (1, 1));
        assert!(!wal.has_open_entries());
        assert_eq!(lsns, (0..=100).map(|index| jset::lsn(1, index)).collect::<Vec<_>>());
        assert_eq!(oids(&reopen(&device), &device), (0..=100).collect::<Vec<_>>());
    }

    #[test]
    fn flush_due_writes_the_open_jset_only_once_its_deadline_passes() {
        let (_file, device) = device();
        let mut wal = format(&device);
        device.arm();
        let written_at = timestamp().physical_ns;
        wal.append_batch(&device, &[create_object(7)], timestamp(), SOON).unwrap();
        assert!(!wal.flush_due(&device, written_at + 99_000_000).unwrap());
        assert_eq!(device.writes_and_barriers(), (0, 0));
        assert!(oids(&reopen(&device), &device).is_empty(), "not yet durable: lost by a crash now");
        assert!(wal.flush_due(&device, written_at + 100_000_000).unwrap());
        assert_eq!(device.writes_and_barriers(), (1, 1));
        assert!(!wal.flush_due(&device, written_at + 200_000_000).unwrap(), "nothing left open");
        assert_eq!(oids(&reopen(&device), &device), [7]);
    }

    #[test]
    fn a_write_through_device_takes_no_separate_flush() {
        let (_file, mut device) = device();
        device.write_through = Some(Mutex::new(0));
        let mut wal = format(&device);
        device.arm();
        wal.append(&device, &create_object(1), timestamp()).unwrap();
        assert_eq!(device.writes_and_barriers(), (0, 0));
        assert_eq!(*device.write_through.as_ref().unwrap().lock().unwrap(), 1);
        assert_eq!(oids(&reopen(&device), &device), [1]);
    }

    #[test]
    fn buffered_entries_past_the_size_cap_seal_the_open_jset() {
        let file = NamedTempFile::new().unwrap();
        let device = FileBlockDevice::open(file.path(), 8 << 20).unwrap();
        let mut wal = Wal::format(&device, 20, &[1, 2]).unwrap();
        let op = WalOp::AppendChunks(AppendChunks {
            oid: 7,
            start_offset: 0,
            new_length: 0,
            // 1 100 × 128 bytes: one fits a 256 KiB jset, two do not.
            chunks: (0..1100).map(crate::entry::tests::chunk_spec).collect(),
        });
        let first = wal.append_batch(&device, std::slice::from_ref(&op), timestamp(), SOON).unwrap()[0];
        let second = wal.append_batch(&device, std::slice::from_ref(&op), timestamp(), SOON).unwrap()[0];
        assert_eq!(first >> 16, 1);
        assert_eq!(second >> 16, 2, "the second batch did not fit beside the first");
        assert_eq!(wal.entries_from(&device, 0).unwrap().len(), 1, "the first jset was written");
    }

    fn timestamp() -> HybridTimestamp {
        HybridTimestamp::new(1_700_000_000_000_000_000, 0, 1)
    }

    fn create_object(oid: u64) -> WalOp {
        WalOp::CreateObject(CreateObject { oid, created_ns: 12345, state: 0 })
    }

    fn format(device: &dyn BlockDevice) -> Wal {
        Wal::format(device, BUCKET_LOG2, &BUCKETS).unwrap()
    }

    fn reopen(device: &dyn BlockDevice) -> Wal {
        Wal::open(device, BUCKET_LOG2, &BUCKETS).unwrap()
    }

    fn oids(wal: &Wal, device: &dyn BlockDevice) -> Vec<u64> {
        wal.entries_from(device, 0)
            .unwrap()
            .iter()
            .map(|entry| match WalOp::decode(WalOpKind::from_u8(entry.op_kind).unwrap(), &entry.payload).unwrap() {
                WalOp::CreateObject(create) => create.oid,
                other => panic!("unexpected {other:?}"),
            })
            .collect()
    }

    #[test]
    fn opening_at_a_hint_reads_its_jset_and_what_follows_and_a_stale_hint_falls_back() {
        let (_file, device) = device();
        let mut wal = format(&device);
        for oid in 0..5 {
            wal.append(&device, &create_object(oid), timestamp()).unwrap();
        }
        let hinted = wal.append(&device, &create_object(5), timestamp()).unwrap();
        let (journal_index, sector) = wal.jset_position(hinted).unwrap();
        let hint = (journal_index, sector, hinted);

        // Nothing after the hinted jset: one jset read, the rest of the journal untouched.
        let clean = Wal::open_at(&device, BUCKET_LOG2, &BUCKETS, hint, false).unwrap().unwrap();
        assert_eq!(clean.jsets_read, 1);
        assert_eq!(clean.entries.iter().map(|entry| entry.lsn).collect::<Vec<_>>(), [hinted]);
        assert_eq!(clean.wal.next_lsn(), wal.next_lsn());

        // Entries after it are walked; a journal opened there appends after them.
        wal.append(&device, &create_object(6), timestamp()).unwrap();
        let mut after = Wal::open_at(&device, BUCKET_LOG2, &BUCKETS, hint, false).unwrap().unwrap();
        assert_eq!(after.jsets_read, 2);
        assert_eq!(after.entries.len(), 2);
        let next = after.wal.append(&device, &create_object(7), timestamp()).unwrap();
        assert_eq!(next >> 16, (hinted >> 16) + 2);
        assert_eq!(oids(&reopen(&device), &device), (0..=7).collect::<Vec<_>>());

        // A hint naming a seq no longer there opens nothing.
        let stale = (journal_index, sector, hinted - (1 << 16));
        assert!(Wal::open_at(&device, BUCKET_LOG2, &BUCKETS, stale, false).unwrap().is_none());
    }

    #[test]
    fn format_then_open_is_empty() {
        let (_file, device) = device();
        format(&device);
        let wal = reopen(&device);
        assert_eq!(wal.next_lsn(), jset::lsn(1, 0));
        assert_eq!(wal.live_bucket_count(), 0);
        assert!(wal.entries_from(&device, 0).unwrap().is_empty());
    }

    #[test]
    fn lsns_are_seq_shifted_and_survive_reopen() {
        let (_file, device) = device();
        let mut wal = format(&device);
        for oid in 0..5 {
            assert_eq!(wal.append(&device, &create_object(oid), timestamp()).unwrap(), jset::lsn(oid + 1, 0));
        }
        let reopened = reopen(&device);
        assert_eq!(reopened.next_lsn(), jset::lsn(6, 0));
        assert_eq!(oids(&reopened, &device), [0, 1, 2, 3, 4]);
        let entry = &reopened.entries_from(&device, jset::lsn(3, 0)).unwrap()[0];
        assert_eq!((entry.lsn, entry.timestamp), (jset::lsn(3, 0), timestamp()));
    }

    #[test]
    fn entries_of_one_jset_keep_their_own_times_and_one_out_of_its_range_starts_the_next() {
        let (_file, device) = device();
        let mut wal = format(&device);
        let base_ns = timestamp().physical_ns;
        let largest_delta = i64::from(u32::MAX);
        // Offsets from the first entry's time, and the jset each lands in.
        let expected = [(0, 1), (10, 1), (largest_delta, 1), (largest_delta + 1, 2), (5, 3)];
        for (offset_ns, seq) in expected {
            let at = HybridTimestamp { physical_ns: base_ns + offset_ns, ..timestamp() };
            let lsn = wal.append_batch(&device, &[create_object(1)], at, SOON).unwrap()[0];
            assert_eq!(lsn >> 16, seq, "{offset_ns} ns");
        }
        wal.flush(&device).unwrap();
        let entries = reopen(&device).entries_from(&device, 0).unwrap();
        let read: Vec<(i64, u64)> =
            entries.iter().map(|entry| (entry.timestamp.physical_ns - base_ns, entry.lsn >> 16)).collect();
        assert_eq!(read, expected);
    }

    #[test]
    fn a_batch_is_one_jset_with_consecutive_lsns_that_survives_reopen() {
        let (_file, device) = device();
        let mut wal = format(&device);
        wal.append(&device, &create_object(0), timestamp()).unwrap();
        let ops: Vec<WalOp> = (1..4).map(create_object).collect();
        let lsns = wal.append_batch(&device, &ops, timestamp(), Durability::Sync).unwrap();
        assert_eq!(lsns, [jset::lsn(2, 0), jset::lsn(2, 1), jset::lsn(2, 2)]);
        assert_eq!(wal.next_lsn(), jset::lsn(3, 0));
        let reopened = reopen(&device);
        assert_eq!(oids(&reopened, &device), [0, 1, 2, 3]);
        let entries = reopened.entries_from(&device, 0).unwrap();
        assert_eq!(entries.iter().map(|entry| entry.lsn).collect::<Vec<_>>()[1..], lsns);
    }

    #[test]
    fn an_add_tag_entry_occupies_24_bytes() {
        let (_file, device) = device();
        let mut wal = format(&device);
        wal.append(&device, &WalOp::AddTag(AddTag { oid: 1, tag: 2 }), timestamp()).unwrap();
        let block = read_aligned(&device, wal.offset(0, 0), BLOCK_SIZE).unwrap();
        let (header, _) = jset::header_and_size(bytemuck::cast_slice(&block)).unwrap();
        assert_eq!((header.payload_len, header.entry_count), (24, 1));
    }

    #[test]
    fn a_torn_last_jset_loses_only_its_entries() {
        let (_file, device) = device();
        let mut wal = format(&device);
        for oid in 0..3 {
            wal.append(&device, &create_object(oid), timestamp()).unwrap();
        }
        // The third set's write tore: its block reached the device half written.
        device.write_at(wal.offset(0, 2) + 2048, &[0x5a; 2048]).unwrap();
        let mut reopened = reopen(&device);
        assert_eq!(oids(&reopened, &device), [0, 1]);
        assert_eq!(reopened.next_lsn(), jset::lsn(3, 0));
        // The next set takes the torn one's place and seq.
        assert_eq!(reopened.append(&device, &create_object(9), timestamp()).unwrap(), jset::lsn(3, 0));
        assert_eq!(oids(&reopen(&device), &device), [0, 1, 9]);
    }

    #[test]
    fn a_jset_is_never_rewritten_and_a_full_journal_refuses() {
        let (_file, device) = device();
        let mut wal = format(&device);
        *device.writes.lock().unwrap() = Some(Vec::new());
        let capacity = BUCKETS.len() as u64 * 16;
        for oid in 0..capacity {
            wal.append(&device, &create_object(oid), timestamp()).unwrap();
        }
        assert!(matches!(
            wal.append(&device, &create_object(capacity), timestamp()),
            Err(WalError::JournalFull { buckets: 4 })
        ));
        let mut writes = device.writes.lock().unwrap().take().unwrap();
        assert_eq!(writes.len() as u64, capacity);
        writes.sort();
        for pair in writes.windows(2) {
            assert!(pair[0].0 + pair[0].1 as u64 <= pair[1].0, "overlapping writes {pair:?}");
        }
        assert_eq!(oids(&reopen(&device), &device), (0..capacity).collect::<Vec<_>>());
    }

    #[test]
    fn checkpoints_free_buckets_for_reuse_across_reopen() {
        let (_file, device) = device();
        let mut wal = format(&device);
        // Three times round the four buckets, checkpointing every 8 sets.
        for oid in 0..200u64 {
            let lsn = wal.append(&device, &create_object(oid), timestamp()).unwrap();
            if oid % 8 == 7 {
                wal.checkpoint(lsn).unwrap();
            }
        }
        let mut reopened = reopen(&device);
        assert_eq!(reopened.next_lsn(), jset::lsn(201, 0));
        // The checkpoint at seq 200 is recorded by the next jset; seq 200 carries 192's.
        assert_eq!(reopened.last_checkpoint_lsn(), jset::lsn(192, 0));
        let held = oids(&reopened, &device);
        // Replay starts at the bucket holding seq 192: seqs 177..=200.
        assert_eq!(held, (176..200).collect::<Vec<_>>());
        let from_checkpoint = reopened.entries_from(&device, jset::lsn(200, 0)).unwrap();
        assert_eq!(from_checkpoint.len(), 1);
        // The reopened journal keeps going round.
        for oid in 200..300u64 {
            let lsn = reopened.append(&device, &create_object(oid), timestamp()).unwrap();
            reopened.checkpoint(lsn).unwrap();
        }
        assert_eq!(oids(&reopen(&device), &device).last(), Some(&299));
    }

    #[test]
    fn a_pinned_entry_keeps_its_jset_past_later_checkpoints() {
        let (_file, device) = device();
        let mut wal = format(&device);
        // An entry whose node is not flushed: its pin holds it.
        let pinned_lsn = wal.append(&device, &create_object(0), timestamp()).unwrap();
        let mut pin = JournalPin::default();
        pin.record(pinned_lsn);
        wal.set_pins([&pin]);
        // 20 more sets, each checkpointed, run into the second bucket.
        for oid in 1..=20u64 {
            let lsn = wal.append(&device, &create_object(oid), timestamp()).unwrap();
            wal.checkpoint(lsn).unwrap();
        }
        assert_eq!(wal.live_bucket_count(), 2, "the pinned set's bucket is not freed");
        assert_eq!(wal.entries_from(&device, pinned_lsn).unwrap()[0].lsn, pinned_lsn);
        // Replay after a crash still starts at the pinned set.
        assert_eq!(oids(&reopen(&device), &device), (0..=20).collect::<Vec<_>>());

        // Once the node is flushed its pin clears, and the next set frees the bucket.
        wal.set_pins([&JournalPin::default()]);
        wal.append(&device, &create_object(21), timestamp()).unwrap();
        assert_eq!(wal.live_bucket_count(), 1);
        // Replay starts at the bucket holding the checkpoint, seqs 17 on.
        assert_eq!(oids(&reopen(&device), &device), (16..=21).collect::<Vec<_>>());
    }

    #[test]
    fn a_2000_chunk_append_is_one_entry_that_survives_reopen() {
        let file = NamedTempFile::new().unwrap();
        let device = FileBlockDevice::open(file.path(), 8 << 20).unwrap();
        let mut wal = Wal::format(&device, 20, &[1, 2]).unwrap();
        let op = WalOp::AppendChunks(AppendChunks {
            oid: 7,
            start_offset: 0,
            new_length: 2000 * 65536,
            chunks: (0..2000).map(crate::entry::tests::chunk_spec).collect(),
        });
        let lsn = wal.append(&device, &op, timestamp()).unwrap();
        let entries = Wal::open(&device, 20, &[1, 2]).unwrap().entries_from(&device, 0).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].lsn, lsn);
        assert_eq!(WalOp::decode(WalOpKind::AppendChunks, &entries[0].payload).unwrap(), op);
    }

    #[test]
    fn open_read_only_rejects_mutations() {
        let (_file, device) = device();
        format(&device);
        let mut wal = Wal::open_read_only(&device, BUCKET_LOG2, &BUCKETS).unwrap();
        assert!(wal.is_read_only());
        assert!(matches!(wal.append(&device, &create_object(1), timestamp()), Err(WalError::ReadOnly)));
        assert!(matches!(wal.checkpoint(1), Err(WalError::ReadOnly)));
    }

    #[test]
    fn invalid_geometry_is_refused() {
        let (_file, device) = device();
        assert!(matches!(Wal::format(&device, BUCKET_LOG2, &[]), Err(WalError::InvalidGeometry(_))));
        assert!(matches!(Wal::format(&device, 11, &BUCKETS), Err(WalError::InvalidGeometry(_))));
    }
}
