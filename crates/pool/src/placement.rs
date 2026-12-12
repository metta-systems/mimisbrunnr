//! Placement rules (POOL-DESIGN§1.3): one positional, versioned
//! `PlacementRuleRecord` per rule in a [`BtreeKind::PlacementRules`] region,
//! keyed `(rule_id, snapshot)`, with each rule's query in the stored form
//! (QUERY-DESIGN§1.2).

use std::collections::BTreeMap;

use mimisbrunnr_storage::{
    BlockDevice, BtreeKind, StorageError,
    region::{Placer, Region, RegionParams, RunEntry},
};
use mimisbrunnr_types::{
    ChunkParams, PlacementRule, Query, StorageTier, TagId, TagUid, TypesError,
    cbor::{CborReader, CborWriter},
};

use crate::error::PoolError;

/// 256 KiB region size in bytes (the spec's 18-bit `region_size_log2`).
pub const PLACEMENT_RULES_REGION_SIZE: u64 = 256 * 1024;
const REGION_SIZE_LOG2: u8 = 18;

/// Schema version of `PlacementRuleRecord`.
pub const PLACEMENT_RULE_RECORD_VERSION: u16 = 1;

/// Encode one rule as its `PlacementRuleRecord`, naming tags by the uid
/// `uid_of` gives.
pub fn encode_rule(
    rule: &PlacementRule,
    uid_of: &dyn Fn(TagId) -> Option<TagUid>,
) -> Result<Vec<u8>, PoolError> {
    let mut writer = CborWriter::new();
    match rule {
        PlacementRule::Pin { query, tier } => {
            writer.record(PLACEMENT_RULE_RECORD_VERSION, 3);
            writer.uint(0x00);
            query.encode_stored(&mut writer, uid_of)?;
            writer.uint(*tier as u64);
        }
        PlacementRule::Prefer { query, tier, priority } => {
            writer.record(PLACEMENT_RULE_RECORD_VERSION, 4);
            writer.uint(0x01);
            query.encode_stored(&mut writer, uid_of)?;
            writer.uint(*tier as u64);
            writer.uint(u64::from(*priority));
        }
        PlacementRule::Replicate { query, min_replicas, across_disks } => {
            if *min_replicas == 0 {
                return Err(PoolError::InvalidPlacementRule("min_replicas is 1..=255"));
            }
            writer.record(PLACEMENT_RULE_RECORD_VERSION, 4);
            writer.uint(0x02);
            query.encode_stored(&mut writer, uid_of)?;
            writer.uint(u64::from(*min_replicas));
            writer.bool(*across_disks);
        }
        PlacementRule::Colocate { query } => {
            writer.record(PLACEMENT_RULE_RECORD_VERSION, 2);
            writer.uint(0x03);
            query.encode_stored(&mut writer, uid_of)?;
        }
        PlacementRule::AutoTier { hot_threshold_days, warm_threshold_days, cold_after } => {
            writer.record(PLACEMENT_RULE_RECORD_VERSION, 4);
            writer.uint(0x04);
            writer.uint(u64::from(*hot_threshold_days));
            writer.uint(u64::from(*warm_threshold_days));
            writer.uint(u64::from(*cold_after));
        }
        PlacementRule::Chunk { query, params } => {
            writer.record(PLACEMENT_RULE_RECORD_VERSION, 3);
            writer.uint(0x05);
            query.encode_stored(&mut writer, uid_of)?;
            writer.bytes(&params.to_record());
        }
    }
    Ok(writer.into_bytes())
}

/// Decode one `PlacementRuleRecord`, resolving uids through `tag_of`.
pub fn decode_rule(
    bytes: &[u8],
    tag_of: &dyn Fn(TagUid) -> Option<TagId>,
) -> Result<PlacementRule, PoolError> {
    let mut reader = CborReader::new(bytes);
    let mut fields = reader.record(PLACEMENT_RULE_RECORD_VERSION)?;
    let mut next = |reader: &mut CborReader<'_>| -> Result<(), PoolError> {
        fields
            .field(reader, |_| Ok(()))?
            .ok_or(PoolError::InvalidPlacementRule("missing field"))
    };
    // Each `next` call claims one field; the decoder then reads it.
    next(&mut reader)?;
    let kind = reader.uint()?;
    let query = |reader: &mut CborReader<'_>| Query::decode_stored(reader, tag_of);
    let tier = |reader: &mut CborReader<'_>| -> Result<StorageTier, PoolError> {
        let raw = reader.uint()?;
        u8::try_from(raw)
            .ok()
            .and_then(StorageTier::from_u8)
            .ok_or(PoolError::InvalidPlacementRule("tier"))
    };
    let small = |reader: &mut CborReader<'_>, min: u64, what: &'static str| -> Result<u8, PoolError> {
        let raw = reader.uint()?;
        u8::try_from(raw).ok().filter(|value| u64::from(*value) >= min).ok_or(PoolError::InvalidPlacementRule(what))
    };
    let days = |reader: &mut CborReader<'_>| -> Result<u32, PoolError> {
        u32::try_from(reader.uint()?).map_err(|_| PoolError::InvalidPlacementRule("days"))
    };
    let rule = match kind {
        0x00 => {
            next(&mut reader)?;
            let query = query(&mut reader)?;
            next(&mut reader)?;
            PlacementRule::Pin { query, tier: tier(&mut reader)? }
        }
        0x01 => {
            next(&mut reader)?;
            let query = query(&mut reader)?;
            next(&mut reader)?;
            let tier = tier(&mut reader)?;
            next(&mut reader)?;
            PlacementRule::Prefer { query, tier, priority: small(&mut reader, 0, "priority")? }
        }
        0x02 => {
            next(&mut reader)?;
            let query = query(&mut reader)?;
            next(&mut reader)?;
            let min_replicas = small(&mut reader, 1, "min_replicas")?;
            next(&mut reader)?;
            PlacementRule::Replicate { query, min_replicas, across_disks: reader.bool()? }
        }
        0x03 => {
            next(&mut reader)?;
            PlacementRule::Colocate { query: query(&mut reader)? }
        }
        0x04 => {
            next(&mut reader)?;
            let hot_threshold_days = days(&mut reader)?;
            next(&mut reader)?;
            let warm_threshold_days = days(&mut reader)?;
            next(&mut reader)?;
            PlacementRule::AutoTier { hot_threshold_days, warm_threshold_days, cold_after: days(&mut reader)? }
        }
        0x05 => {
            next(&mut reader)?;
            let query = query(&mut reader)?;
            next(&mut reader)?;
            let image = reader.bytes()?;
            let image: &[u8; 16] =
                image.try_into().map_err(|_| PoolError::InvalidPlacementRule("chunking is 16 bytes"))?;
            let params = ChunkParams::from_record(image).ok_or(PoolError::InvalidPlacementRule("chunking algorithm"))?;
            PlacementRule::Chunk { query, params }
        }
        // TODO(POOL9): presence rules (KeepLocal, Stub, Prefetch, Evict).
        0x80..=0x83 => return Err(PoolError::UnsupportedPlacementRule(kind)),
        _ => return Err(TypesError::UnknownVariant { type_name: "PlacementRuleRecord kind", index: kind }.into()),
    };
    fields.finish()?;
    reader.finish()?;
    Ok(rule)
}

/// Record images by `(rule_id, snapshot)`.
type RecordImages = BTreeMap<(u64, u32), Vec<u8>>;

/// The pool's placement rules by rule id, with the record images the
/// region holds so a flush writes only what changed.
#[derive(Debug, Clone, Default)]
pub struct PlacementRuleSet {
    rules: BTreeMap<u64, PlacementRule>,
    /// TODO(ENGINE7): the `PlacementRule` id counter of the root list head.
    next_rule_id: u64,
    /// Region offset and the images it holds, as last flushed or loaded.
    persisted: Option<(u64, RecordImages)>,
}

impl PlacementRuleSet {
    /// The byte offset of the region the set was last written to or read from.
    pub fn region_offset(&self) -> Option<u64> {
        self.persisted.as_ref().map(|(offset, _)| *offset)
    }
}

impl PlacementRuleSet {
    /// Add `rule` under the next rule id and return the id.
    pub fn add(&mut self, rule: PlacementRule) -> u64 {
        let id = self.next_rule_id.max(1);
        self.next_rule_id = id + 1;
        self.rules.insert(id, rule);
        id
    }

    /// Remove the rule with `id`.
    pub fn remove(&mut self, id: u64) -> Option<PlacementRule> {
        self.rules.remove(&id)
    }

    /// The rules in id order.
    pub fn iter(&self) -> impl Iterator<Item = (u64, &PlacementRule)> {
        self.rules.iter().map(|(id, rule)| (*id, rule))
    }

    /// Number of rules.
    pub fn len(&self) -> usize {
        self.rules.len()
    }

    /// Whether there are no rules.
    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// Write the records changed since the last flush or load of its region as one run
    /// (whiteouts for removed rules) and return how many it wrote; a set not yet written to a
    /// region, or one too full for the run, writes every rule to a fresh region `place`
    /// allocates.
    pub fn flush_to_region<D: BlockDevice>(
        &mut self,
        device: &D,
        place: &mut Placer<'_>,
        uid_of: &dyn Fn(TagId) -> Option<TagUid>,
    ) -> Result<usize, PoolError> {
        let records = self
            .rules
            .iter()
            .map(|(id, rule)| Ok(((*id, 0u32), encode_rule(rule, uid_of)?)))
            .collect::<Result<BTreeMap<_, _>, PoolError>>()?;
        if self.persisted.is_none() && records.is_empty() {
            // Never written and nothing to write: the set stays without a region.
            return Ok(0);
        }
        if let Some((offset, persisted)) = &self.persisted {
            let offset = *offset;
            let mut changes: Vec<((u64, u32), RunEntry<'_>)> = records
                .iter()
                .filter(|(key, bytes)| persisted.get(*key) != Some(*bytes))
                .map(|(key, bytes)| (*key, RunEntry::Value(bytes)))
                .collect();
            changes.extend(persisted.keys().filter(|key| !records.contains_key(*key)).map(|key| (*key, RunEntry::Whiteout)));
            changes.sort_by_key(|(key, _)| *key);
            let written = changes.len();
            if written == 0 {
                return Ok(0);
            }
            let mut region = Region::open(device, offset, BtreeKind::PlacementRules)?;
            match region.append_entries(device, 0, &changes) {
                Ok(()) => {
                    drop(changes);
                    self.persisted = Some((offset, records));
                    return Ok(written);
                }
                Err(StorageError::RegionFull { .. }) => {}
                Err(error) => return Err(error.into()),
            }
        }
        let entries: Vec<((u64, u32), RunEntry<'_>)> =
            records.iter().map(|(key, bytes)| (*key, RunEntry::Value(bytes))).collect();
        let mut params = region_params();
        let (offset, created_lsn) = place(&params)?;
        params.created_lsn = created_lsn;
        let mut region = Region::create(device, offset, params, &[])?;
        region.append_entries(device, 0, &entries)?;
        let written = entries.len();
        drop(entries);
        self.persisted = Some((offset, records));
        Ok(written)
    }

    /// Load the rules of the region at `offset`, the newest snapshot of
    /// each; an all-zero (never-written) region is an empty set.
    pub fn load_from_region<D: BlockDevice>(
        device: &D,
        offset: u64,
        tag_of: &dyn Fn(TagUid) -> Option<TagId>,
    ) -> Result<Self, PoolError> {
        let mut probe = [0u8; 8];
        device.read_at(offset, &mut probe)?;
        if probe.iter().all(|&b| b == 0) {
            return Ok(Self::default());
        }
        let region = Region::open(device, offset, BtreeKind::PlacementRules)?;
        let entries = region.entries::<D, (u64, u32)>(device)?;
        let mut rules = BTreeMap::new();
        // Key order puts a rule's newest snapshot last.
        for ((id, _snapshot), bytes) in &entries {
            rules.insert(*id, decode_rule(bytes, tag_of)?);
        }
        let next_rule_id = rules.keys().max().map_or(1, |highest| highest + 1);
        let persisted = entries.iter().map(|(key, bytes)| (*key, bytes.to_vec())).collect();
        Ok(Self { rules, next_rule_id, persisted: Some((offset, persisted)) })
    }
}

fn region_params() -> RegionParams {
    RegionParams {
        kind: BtreeKind::PlacementRules,
        level: 0,
        region_size_log2: REGION_SIZE_LOG2,
        node_seq: 0,
        created_lsn: 0,
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        mimisbrunnr_storage::FileBlockDevice,
        mimisbrunnr_types::{ChunkingAlgo, Value},
        tempfile::TempDir,
    };

    fn uid_of(tag: TagId) -> Option<TagUid> {
        Some(TagUid([tag.raw() as u8; 16]))
    }

    fn tag_of(uid: TagUid) -> Option<TagId> {
        Some(TagId::new(u32::from(uid.0[0])))
    }

    fn fresh_device() -> (TempDir, FileBlockDevice) {
        let dir = TempDir::new().unwrap();
        let dev = FileBlockDevice::open(&dir.path().join("placement_rules.bin"), 1 << 20).unwrap();
        (dir, dev)
    }

    fn uid_bytes(tag: u8) -> Vec<u8> {
        let mut bytes = vec![0x50];
        bytes.extend([tag; 16]);
        bytes
    }

    fn has_tag(tag: u8) -> Vec<u8> {
        [vec![0x83, 0x00], uid_bytes(tag), vec![0xf4]].concat()
    }

    fn every_kind() -> Vec<(PlacementRule, Vec<u8>)> {
        let params = ChunkParams { algo: ChunkingAlgo::FastCDC, min_size: 1, avg_size: 2, max_size: 3 };
        vec![
            (
                PlacementRule::Pin { query: Query::has_tag(TagId::new(1)), tier: StorageTier::Cold },
                [vec![0x84, 0x01, 0x00], has_tag(1), vec![0x02]].concat(),
            ),
            (
                PlacementRule::Prefer { query: Query::has_tag(TagId::new(2)), tier: StorageTier::Hot, priority: 200 },
                [vec![0x85, 0x01, 0x01], has_tag(2), vec![0x00, 0x18, 200]].concat(),
            ),
            (
                PlacementRule::Replicate { query: Query::has_tag(TagId::new(3)), min_replicas: 2, across_disks: true },
                [vec![0x85, 0x01, 0x02], has_tag(3), vec![0x02, 0xf5]].concat(),
            ),
            (
                PlacementRule::Colocate { query: Query::has_tag(TagId::new(4)) },
                [vec![0x83, 0x01, 0x03], has_tag(4)].concat(),
            ),
            (
                PlacementRule::AutoTier { hot_threshold_days: 7, warm_threshold_days: 30, cold_after: 90 },
                vec![0x85, 0x01, 0x04, 0x07, 0x18, 30, 0x18, 90],
            ),
            (
                PlacementRule::Chunk { query: Query::has_tag(TagId::new(5)), params },
                [vec![0x84, 0x01, 0x05], has_tag(5), vec![0x50], params.to_record().to_vec()].concat(),
            ),
        ]
    }

    #[test]
    fn every_rule_kind_has_fixed_bytes_and_round_trips() {
        for (rule, expected) in every_kind() {
            assert_eq!(encode_rule(&rule, &uid_of).unwrap(), expected, "{rule:?}");
            assert_eq!(decode_rule(&expected, &tag_of).unwrap(), rule);
        }
        let attr = PlacementRule::Colocate {
            query: Query::HasAttr { key: TagId::new(9), op: mimisbrunnr_types::CmpOp::Eq, value: Value::Text("x".into()) },
        };
        assert_eq!(decode_rule(&encode_rule(&attr, &uid_of).unwrap(), &tag_of).unwrap(), attr);
    }

    #[test]
    fn malformed_records_are_defined_errors() {
        let (_, mut pin) = every_kind().remove(0);
        pin[1] = 0x02; // schema version 2
        assert!(matches!(
            decode_rule(&pin, &tag_of),
            Err(PoolError::Record(TypesError::RecordVersionTooNew { found: 2, supported: 1 }))
        ));
        let (_, mut pin) = every_kind().remove(0);
        *pin.last_mut().unwrap() = 0x04; // tier 4
        assert!(matches!(decode_rule(&pin, &tag_of), Err(PoolError::InvalidPlacementRule("tier"))));
        let (_, mut replicate) = every_kind().remove(2);
        let at = replicate.len() - 2;
        replicate[at] = 0x00; // min_replicas 0
        assert!(matches!(decode_rule(&replicate, &tag_of), Err(PoolError::InvalidPlacementRule("min_replicas"))));
        assert!(matches!(decode_rule(&[0x82, 0x01, 0x18, 0x80], &tag_of), Err(PoolError::UnsupportedPlacementRule(0x80))));
        assert!(matches!(
            decode_rule(&[0x82, 0x01, 0x06], &tag_of),
            Err(PoolError::Record(TypesError::UnknownVariant { index: 6, .. }))
        ));
        // AutoTier with a missing field.
        assert!(matches!(
            decode_rule(&[0x83, 0x01, 0x04, 0x07], &tag_of),
            Err(PoolError::InvalidPlacementRule("missing field"))
        ));
    }

    #[test]
    fn adding_one_rule_appends_one_record_and_removals_survive_reopen() {
        let (_dir, dev) = fresh_device();
        assert!(PlacementRuleSet::load_from_region(&dev, 0, &tag_of).unwrap().is_empty());
        let mut set = PlacementRuleSet::default();
        let ids: Vec<u64> = every_kind().into_iter().map(|(rule, _)| set.add(rule)).collect();
        assert_eq!(ids, [1, 2, 3, 4, 5, 6]);
        assert_eq!(set.flush_to_region(&dev, &mut mimisbrunnr_storage::region::placer_at(0), &uid_of).unwrap(), 6);
        assert_eq!(set.flush_to_region(&dev, &mut mimisbrunnr_storage::region::placer_at(0), &uid_of).unwrap(), 0);

        let mut reopened = PlacementRuleSet::load_from_region(&dev, 0, &tag_of).unwrap();
        let rules: Vec<PlacementRule> = reopened.iter().map(|(_, rule)| rule.clone()).collect();
        assert_eq!(rules, every_kind().into_iter().map(|(rule, _)| rule).collect::<Vec<_>>());
        let added = reopened.add(PlacementRule::Colocate { query: Query::has_tag(TagId::new(7)) });
        assert_eq!(added, 7);
        assert_eq!(reopened.flush_to_region(&dev, &mut mimisbrunnr_storage::region::placer_at(0), &uid_of).unwrap(), 1);

        // Removing the newest rule whites it out; its id is not handed out
        // again in this session.
        reopened.remove(added).unwrap();
        assert_eq!(reopened.flush_to_region(&dev, &mut mimisbrunnr_storage::region::placer_at(0), &uid_of).unwrap(), 1);
        assert_eq!(reopened.add(PlacementRule::Colocate { query: Query::has_tag(TagId::new(8)) }), 8);
        let back = PlacementRuleSet::load_from_region(&dev, 0, &tag_of).unwrap();
        assert_eq!(back.len(), 6);
    }

    #[test]
    fn a_region_of_another_kind_is_refused() {
        let (_dir, dev) = fresh_device();
        let params = RegionParams { kind: BtreeKind::Ontology, ..region_params() };
        let mut region = Region::create_in_place(&dev, 0, params, &[]).unwrap();
        region.append_entries(&dev, 0, &[((1u64, 0u32), RunEntry::Value(b"not rules"))]).unwrap();
        assert!(matches!(
            PlacementRuleSet::load_from_region(&dev, 0, &tag_of),
            Err(PoolError::Storage(StorageError::RegionKindMismatch { .. }))
        ));
    }
}
