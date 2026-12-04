//! Ontology tree keys and records (ONTOLOGY-DESIGN§1): positional, versioned
//! CBOR through the `mimisbrunnr_types::cbor` helpers (FORMAT-DESIGN§1.6).

use mimisbrunnr_storage::{StorageError, region::{FieldKind, RegionKey}};
use mimisbrunnr_types::{
    TypesError, Value,
    cbor::{CborReader, CborWriter, RecordFields},
};

/// Schema version of every ontology record.
pub const ONTOLOGY_RECORD_VERSION: u16 = 1;

/// A 128-bit tag or module uid.
pub type Uid = [u8; 16];

/// `record_kind` of a tag record.
pub const RECORD_KIND_TAG: u8 = 0;
/// `record_kind` of a rule or constraint record.
pub const RECORD_KIND_RULE: u8 = 1;
/// `record_kind` of a module record.
pub const RECORD_KIND_MODULE: u8 = 2;

/// Key of one ontology record: `(record_kind, a, b, snapshot)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct OntologyKey {
    pub record_kind: u8,
    pub a: u64,
    pub b: u64,
    pub snapshot: u32,
}

impl OntologyKey {
    /// The same record without its snapshot.
    pub fn identity(&self) -> (u8, u64, u64) {
        (self.record_kind, self.a, self.b)
    }
}

impl RegionKey for OntologyKey {
    const FIELDS: &'static [FieldKind] = &[
        FieldKind::Unsigned,
        FieldKind::Unsigned,
        FieldKind::Unsigned,
        FieldKind::Unsigned,
    ];

    fn field_values(&self, out: &mut [u64]) {
        out[0] = u64::from(self.record_kind);
        out[1] = self.a;
        out[2] = self.b;
        out[3] = u64::from(self.snapshot);
    }

    fn from_field_values(fields: &[u64]) -> Result<Self, StorageError> {
        let out_of_range = || StorageError::RegionCorrupt("ontology key field out of range");
        Ok(Self {
            record_kind: u8::try_from(fields[0]).map_err(|_| out_of_range())?,
            a: fields[1],
            b: fields[2],
            snapshot: u32::try_from(fields[3]).map_err(|_| out_of_range())?,
        })
    }
}

/// `TagRecord` — every field as ONTOLOGY-DESIGN§1 pins it.
#[derive(Clone, Debug, PartialEq)]
pub struct TagRecord {
    pub uid: Uid,
    pub name: String,
    pub aliases: Vec<String>,
    pub kind: u64,
    pub value_type: u64,
    pub collection: u64,
    pub hierarchy_sep: u64,
    pub ngram: u64,
    pub storage: Option<StoragePolicyRecord>,
    pub provenance: Vec<Uid>,
    pub record_field: u64,
    pub inverse: Option<String>,
    pub flags: u64,
}

/// `StoragePolicy` inside a tag record; `None` = the axis is not declared.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct StoragePolicyRecord {
    /// `ChunkParamsRecord` image (INDEX-DESIGN§4.3).
    pub chunking: Option<[u8; 16]>,
    /// 0 on, 1 off.
    pub deduplication: Option<u64>,
    pub compression: Option<CompressionRecord>,
}

/// `Compression = [0] / [1, level] / [2]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompressionRecord {
    None,
    Zstd(i64),
    Lz4,
}

/// How a record names a tag: by local `TagId` (a `u32`) in the ontology tree, by its
/// `TagUid` (a [`Uid`]) in a compiled module (ONTOLOGY-DESIGN§1).
pub trait TagRef: Copy + PartialEq + core::fmt::Debug {
    fn write(&self, writer: &mut CborWriter);
    fn read(reader: &mut CborReader<'_>) -> Result<Self, TypesError>;
}

impl TagRef for u32 {
    fn write(&self, writer: &mut CborWriter) {
        writer.uint(u64::from(*self));
    }

    fn read(reader: &mut CborReader<'_>) -> Result<Self, TypesError> {
        u32::try_from(reader.uint()?).map_err(|_| TypesError::CborIntegerRange)
    }
}

impl TagRef for Uid {
    fn write(&self, writer: &mut CborWriter) {
        writer.bytes(self);
    }

    fn read(reader: &mut CborReader<'_>) -> Result<Self, TypesError> {
        read_uid(reader)
    }
}

/// What a rule derives or constrains: `[0, tag] / [1, key, value]`.
#[derive(Clone, Debug, PartialEq)]
pub enum Target<T = u32> {
    Tag(T),
    Value(T, Value),
}

/// A rule kind with its params.
#[derive(Clone, Debug, PartialEq)]
pub enum RuleParams<T = u32> {
    Implies { from: T, to: Target<T> },
    ValueImplies { key: T, value: Value, to: Target<T> },
    Bucket { key: T, out_key: T, granularity: u64 },
    Requires { tag: Target<T>, needs: Target<T> },
    RelationTarget { predicate: T, needs: Target<T> },
}

/// `RuleRecord`; with [`Uid`] tags, a compiled module's `CompiledRule`.
#[derive(Clone, Debug, PartialEq)]
pub struct RuleRecord<T = u32> {
    pub params: RuleParams<T>,
    pub provenance: Vec<Uid>,
    /// 0 active, 1 installing, 2 removing.
    pub state: u64,
}

/// A rule of a compiled module, naming tags by uid.
pub type CompiledRule = RuleRecord<Uid>;

/// `ModuleRecord`.
#[derive(Clone, Debug, PartialEq)]
pub struct ModuleRecord {
    pub uid: Uid,
    pub id: String,
    pub module_version: String,
    pub name: String,
    pub installers: Vec<String>,
    pub core: bool,
    pub digest: [u8; 32],
    /// `(module_id, version_req)` pairs.
    pub requires: Vec<(String, String)>,
}

// ---------- Encoding ----------

impl TagRecord {
    pub fn encode(&self) -> Vec<u8> {
        let mut writer = CborWriter::new();
        writer.record(ONTOLOGY_RECORD_VERSION, 13);
        writer.bytes(&self.uid);
        writer.text(&self.name);
        write_texts(&mut writer, &self.aliases);
        writer.uint(self.kind);
        writer.uint(self.value_type);
        writer.uint(self.collection);
        writer.uint(self.hierarchy_sep);
        writer.uint(self.ngram);
        match &self.storage {
            Some(storage) => storage.encode(&mut writer),
            None => writer.null(),
        }
        write_uids(&mut writer, &self.provenance);
        writer.uint(self.record_field);
        match &self.inverse {
            Some(inverse) => writer.text(inverse),
            None => writer.null(),
        }
        writer.uint(self.flags);
        writer.into_bytes()
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, TypesError> {
        let mut reader = CborReader::new(bytes);
        let mut fields = reader.record(ONTOLOGY_RECORD_VERSION)?;
        let record = Self {
            uid: required(&mut fields, &mut reader, read_uid)?,
            name: required(&mut fields, &mut reader, read_text)?,
            aliases: required(&mut fields, &mut reader, read_texts)?,
            kind: required(&mut fields, &mut reader, CborReader::uint)?,
            value_type: required(&mut fields, &mut reader, CborReader::uint)?,
            collection: required(&mut fields, &mut reader, CborReader::uint)?,
            hierarchy_sep: required(&mut fields, &mut reader, CborReader::uint)?,
            ngram: required(&mut fields, &mut reader, CborReader::uint)?,
            storage: required(&mut fields, &mut reader, |reader| {
                if reader.null()? { Ok(None) } else { StoragePolicyRecord::decode(reader).map(Some) }
            })?,
            provenance: required(&mut fields, &mut reader, read_uids)?,
            record_field: required(&mut fields, &mut reader, CborReader::uint)?,
            inverse: required(&mut fields, &mut reader, |reader| {
                if reader.null()? { Ok(None) } else { read_text(reader).map(Some) }
            })?,
            flags: required(&mut fields, &mut reader, CborReader::uint)?,
        };
        fields.finish()?;
        reader.finish()?;
        Ok(record)
    }
}

impl StoragePolicyRecord {
    fn encode(&self, writer: &mut CborWriter) {
        writer.array(4);
        match &self.chunking {
            Some(image) => writer.bytes(image),
            None => writer.null(),
        }
        match self.deduplication {
            Some(mode) => writer.uint(mode),
            None => writer.null(),
        }
        match self.compression {
            Some(CompressionRecord::None) => writer.variant(0, 0),
            Some(CompressionRecord::Zstd(level)) => {
                writer.variant(1, 1);
                writer.int(level);
            }
            Some(CompressionRecord::Lz4) => writer.variant(2, 0),
            None => writer.null(),
        }
        writer.null(); // encryption: reserved
    }

    fn decode(reader: &mut CborReader<'_>) -> Result<Self, TypesError> {
        expect_elements(reader, "StoragePolicy", 4)?;
        let chunking = if reader.null()? {
            None
        } else {
            let image = reader.bytes()?;
            Some(image.try_into().map_err(|_| TypesError::WrongElementCount {
                type_name: "ChunkParamsRecord",
                expected: 16,
                found: image.len(),
            })?)
        };
        let deduplication = if reader.null()? { None } else { Some(reader.uint()?) };
        let compression = if reader.null()? {
            None
        } else {
            Some(match reader.variant()? {
                (0, 0) => CompressionRecord::None,
                (1, 1) => CompressionRecord::Zstd(reader.int()?),
                (2, 0) => CompressionRecord::Lz4,
                (index, _) => return Err(TypesError::UnknownVariant { type_name: "Compression", index }),
            })
        };
        if !reader.null()? {
            return Err(TypesError::CborUnexpected { expected: "null encryption policy", found: None });
        }
        Ok(Self { chunking, deduplication, compression })
    }
}

impl<T: TagRef> Target<T> {
    fn encode(&self, writer: &mut CborWriter) -> Result<(), TypesError> {
        match self {
            Target::Tag(tag) => {
                writer.variant(0, 1);
                tag.write(writer);
            }
            Target::Value(key, value) => {
                writer.variant(1, 2);
                key.write(writer);
                value.encode(writer)?;
            }
        }
        Ok(())
    }

    fn decode(reader: &mut CborReader<'_>) -> Result<Self, TypesError> {
        match reader.variant()? {
            (0, 1) => Ok(Target::Tag(T::read(reader)?)),
            (1, 2) => Ok(Target::Value(T::read(reader)?, Value::decode(reader)?)),
            (index, _) => Err(TypesError::UnknownVariant { type_name: "Target", index }),
        }
    }
}

impl<T: TagRef> RuleRecord<T> {
    pub fn encode(&self) -> Result<Vec<u8>, TypesError> {
        let mut writer = CborWriter::new();
        writer.record(ONTOLOGY_RECORD_VERSION, 4);
        match &self.params {
            RuleParams::Implies { from, to } => {
                writer.uint(0);
                writer.array(2);
                from.write(&mut writer);
                to.encode(&mut writer)?;
            }
            RuleParams::ValueImplies { key, value, to } => {
                writer.uint(1);
                writer.array(3);
                key.write(&mut writer);
                value.encode(&mut writer)?;
                to.encode(&mut writer)?;
            }
            RuleParams::Bucket { key, out_key, granularity } => {
                writer.uint(2);
                writer.array(3);
                key.write(&mut writer);
                out_key.write(&mut writer);
                writer.uint(*granularity);
            }
            RuleParams::Requires { tag, needs } => {
                writer.uint(3);
                writer.array(2);
                tag.encode(&mut writer)?;
                needs.encode(&mut writer)?;
            }
            RuleParams::RelationTarget { predicate, needs } => {
                writer.uint(4);
                writer.array(2);
                predicate.write(&mut writer);
                needs.encode(&mut writer)?;
            }
        }
        write_uids(&mut writer, &self.provenance);
        writer.uint(self.state);
        Ok(writer.into_bytes())
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, TypesError> {
        let mut reader = CborReader::new(bytes);
        let mut fields = reader.record(ONTOLOGY_RECORD_VERSION)?;
        let kind = required(&mut fields, &mut reader, CborReader::uint)?;
        let params = required(&mut fields, &mut reader, |reader| {
            Ok(match kind {
                0 => {
                    expect_elements(reader, "Implies", 2)?;
                    RuleParams::Implies { from: T::read(reader)?, to: Target::decode(reader)? }
                }
                1 => {
                    expect_elements(reader, "ValueImplies", 3)?;
                    RuleParams::ValueImplies {
                        key: T::read(reader)?,
                        value: Value::decode(reader)?,
                        to: Target::decode(reader)?,
                    }
                }
                2 => {
                    expect_elements(reader, "Bucket", 3)?;
                    RuleParams::Bucket {
                        key: T::read(reader)?,
                        out_key: T::read(reader)?,
                        granularity: reader.uint()?,
                    }
                }
                3 => {
                    expect_elements(reader, "Requires", 2)?;
                    RuleParams::Requires { tag: Target::decode(reader)?, needs: Target::decode(reader)? }
                }
                4 => {
                    expect_elements(reader, "RelationTarget", 2)?;
                    RuleParams::RelationTarget { predicate: T::read(reader)?, needs: Target::decode(reader)? }
                }
                index => return Err(TypesError::UnknownVariant { type_name: "RuleRecord kind", index }),
            })
        })?;
        let provenance = required(&mut fields, &mut reader, read_uids)?;
        let state = required(&mut fields, &mut reader, CborReader::uint)?;
        fields.finish()?;
        reader.finish()?;
        Ok(Self { params, provenance, state })
    }
}

impl ModuleRecord {
    pub fn encode(&self) -> Vec<u8> {
        let mut writer = CborWriter::new();
        writer.record(ONTOLOGY_RECORD_VERSION, 8);
        writer.bytes(&self.uid);
        writer.text(&self.id);
        writer.text(&self.module_version);
        writer.text(&self.name);
        write_texts(&mut writer, &self.installers);
        writer.bool(self.core);
        writer.bytes(&self.digest);
        writer.array(self.requires.len());
        for (module_id, version_req) in &self.requires {
            writer.array(2);
            writer.text(module_id);
            writer.text(version_req);
        }
        writer.into_bytes()
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, TypesError> {
        let mut reader = CborReader::new(bytes);
        let mut fields = reader.record(ONTOLOGY_RECORD_VERSION)?;
        let record = Self {
            uid: required(&mut fields, &mut reader, read_uid)?,
            id: required(&mut fields, &mut reader, read_text)?,
            module_version: required(&mut fields, &mut reader, read_text)?,
            name: required(&mut fields, &mut reader, read_text)?,
            installers: required(&mut fields, &mut reader, read_texts)?,
            core: required(&mut fields, &mut reader, CborReader::bool)?,
            digest: required(&mut fields, &mut reader, |reader| {
                let bytes = reader.bytes()?;
                bytes.try_into().map_err(|_| TypesError::WrongElementCount {
                    type_name: "module digest",
                    expected: 32,
                    found: bytes.len(),
                })
            })?,
            requires: required(&mut fields, &mut reader, |reader| {
                let count = reader.array()?;
                (0..count)
                    .map(|_| {
                        expect_elements(reader, "module requirement", 2)?;
                        Ok((read_text(reader)?, read_text(reader)?))
                    })
                    .collect()
            })?,
        };
        fields.finish()?;
        reader.finish()?;
        Ok(record)
    }
}

// ---------- Helpers ----------

/// A version-1 field: every field of version 1 must be present.
fn required<'a, T>(
    fields: &mut RecordFields,
    reader: &mut CborReader<'a>,
    decode: impl FnOnce(&mut CborReader<'a>) -> Result<T, TypesError>,
) -> Result<T, TypesError> {
    fields
        .field(reader, decode)?
        .ok_or(TypesError::CborUnexpected { expected: "ontology record field", found: None })
}

fn expect_elements(reader: &mut CborReader<'_>, type_name: &'static str, expected: usize) -> Result<(), TypesError> {
    let found = reader.array()?;
    if found == expected {
        Ok(())
    } else {
        Err(TypesError::WrongElementCount { type_name, expected, found })
    }
}

fn read_text(reader: &mut CborReader<'_>) -> Result<String, TypesError> {
    reader.text().map(str::to_owned)
}

fn read_uid(reader: &mut CborReader<'_>) -> Result<Uid, TypesError> {
    let bytes = reader.bytes()?;
    bytes.try_into().map_err(|_| TypesError::WrongElementCount { type_name: "uid", expected: 16, found: bytes.len() })
}

fn write_texts(writer: &mut CborWriter, texts: &[String]) {
    writer.array(texts.len());
    for text in texts {
        writer.text(text);
    }
}

fn read_texts(reader: &mut CborReader<'_>) -> Result<Vec<String>, TypesError> {
    let count = reader.array()?;
    (0..count).map(|_| read_text(reader)).collect()
}

fn write_uids(writer: &mut CborWriter, uids: &[Uid]) {
    writer.array(uids.len());
    for uid in uids {
        writer.bytes(uid);
    }
}

fn read_uids(reader: &mut CborReader<'_>) -> Result<Vec<Uid>, TypesError> {
    let count = reader.array()?;
    (0..count).map(|_| read_uid(reader)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tag_record() -> TagRecord {
        TagRecord {
            uid: [0x11; 16],
            name: "file".into(),
            aliases: vec!["f".into()],
            kind: 1,
            value_type: 0,
            collection: 2,
            hierarchy_sep: 0,
            ngram: 0,
            storage: Some(StoragePolicyRecord {
                chunking: Some([2; 16]),
                deduplication: None,
                compression: Some(CompressionRecord::Zstd(-1)),
            }),
            provenance: vec![[0x22; 16]],
            record_field: 0,
            inverse: None,
            flags: 8,
        }
    }

    #[test]
    fn tag_record_has_fixed_bytes_and_round_trips() {
        let record = tag_record();
        let mut expected = vec![0x8e, 0x01, 0x50];
        expected.extend([0x11; 16]);
        expected.extend([0x64, b'f', b'i', b'l', b'e']);
        expected.extend([0x81, 0x61, b'f']);
        expected.extend([0x01, 0x00, 0x02, 0x00, 0x00]);
        expected.extend([0x84, 0x50]);
        expected.extend([2; 16]);
        expected.extend([0xf6, 0x82, 0x01, 0x20, 0xf6]);
        expected.extend([0x81, 0x50]);
        expected.extend([0x22; 16]);
        expected.extend([0x00, 0xf6, 0x08]);
        assert_eq!(record.encode(), expected);
        assert_eq!(TagRecord::decode(&expected).unwrap(), record);
    }

    #[test]
    fn every_rule_kind_has_fixed_bytes_and_round_trips() {
        let provenance = vec![[0x33; 16]];
        let cases: [(RuleParams, Vec<u8>); 5] = [
            (RuleParams::Implies { from: 2, to: Target::Tag(1) }, vec![0x00, 0x82, 0x02, 0x82, 0x00, 0x01]),
            (
                RuleParams::ValueImplies { key: 3, value: Value::Int(7), to: Target::Tag(4) },
                vec![0x01, 0x83, 0x03, 0x82, 0x01, 0x07, 0x82, 0x00, 0x04],
            ),
            (RuleParams::Bucket { key: 5, out_key: 6, granularity: 3 }, vec![0x02, 0x83, 0x05, 0x06, 0x03]),
            (
                RuleParams::Requires { tag: Target::Tag(7), needs: Target::Value(8, Value::Text("x".into())) },
                vec![0x03, 0x82, 0x82, 0x00, 0x07, 0x83, 0x01, 0x08, 0x82, 0x00, 0x61, b'x'],
            ),
            (
                RuleParams::RelationTarget { predicate: 9, needs: Target::Tag(10) },
                vec![0x04, 0x82, 0x09, 0x82, 0x00, 0x0a],
            ),
        ];
        for (params, params_bytes) in cases {
            let record = RuleRecord { params, provenance: provenance.clone(), state: 0 };
            let mut expected = vec![0x85, 0x01];
            expected.extend(params_bytes);
            expected.extend([0x81, 0x50]);
            expected.extend([0x33; 16]);
            expected.push(0x00);
            assert_eq!(record.encode().unwrap(), expected, "{:?}", record.params);
            assert_eq!(RuleRecord::decode(&expected).unwrap(), record);
        }
    }

    #[test]
    fn module_record_has_fixed_bytes_and_round_trips() {
        let record = ModuleRecord {
            uid: [0x44; 16],
            id: "m".into(),
            module_version: "1".into(),
            name: "n".into(),
            installers: vec!["m".into()],
            core: false,
            digest: [0x55; 32],
            requires: vec![],
        };
        let mut expected = vec![0x89, 0x01, 0x50];
        expected.extend([0x44; 16]);
        expected.extend([0x61, b'm', 0x61, b'1', 0x61, b'n', 0x81, 0x61, b'm', 0xf4, 0x58, 0x20]);
        expected.extend([0x55; 32]);
        expected.push(0x80);
        assert_eq!(record.encode(), expected);
        assert_eq!(ModuleRecord::decode(&expected).unwrap(), record);
    }

    #[test]
    fn a_newer_schema_version_or_unknown_rule_kind_is_rejected() {
        let mut bytes = tag_record().encode();
        bytes[1] = 0x02;
        assert!(matches!(
            TagRecord::decode(&bytes),
            Err(TypesError::RecordVersionTooNew { found: 2, supported: 1 })
        ));
        let mut rule = RuleRecord { params: RuleParams::Implies { from: 1, to: Target::Tag(2) }, provenance: vec![], state: 0 }
            .encode()
            .unwrap();
        rule[2] = 0x05;
        assert!(matches!(RuleRecord::<u32>::decode(&rule), Err(TypesError::UnknownVariant { index: 5, .. })));
    }

    #[test]
    fn a_non_null_encryption_policy_is_a_decode_error() {
        let mut bytes = tag_record().encode();
        // The storage policy's last element (encryption) sits right before the provenance array.
        let encryption = bytes.len() - 3 - 16 - 2 - 1;
        assert_eq!(bytes[encryption], 0xf6);
        bytes[encryption] = 0x00;
        assert!(TagRecord::decode(&bytes).is_err());
    }
}
