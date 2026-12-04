//! Ontology module loader / serialiser (SPECIFICATION-DESIGN§4).
//!
//! TOML is the human-edited distribution format; the on-disk form is CBOR
//! (SPECIFICATION-DESIGN§4 + ONTOLOGY-DESIGN§1). At install time TOML is parsed into
//! [`OntologyModule`]; the engine then converts to CBOR before writing.

use std::collections::BTreeMap;

use mimisbrunnr_types::{
    ChunkParams, ChunkingAlgo, Collection, CompressionAlgo, EncryptionMode, KeyOptions, ModuleId,
    StoragePolicy, TagDefinition, TagId, TagRelation, TagSemantics, ValueType,
};
use serde::{Deserialize, Serialize};

use crate::error::OntologyError;

/// In-memory representation of a parsed ontology module.
///
/// Tag IDs in `tags` are placeholders set to `TagId::new(0)` until install
/// time, when [`crate::OntologyState::install`] allocates real IDs from the
/// ontology's tag counter.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OntologyModule {
    pub id: ModuleId,
    pub version: String,
    pub name: String,
    pub tags: Vec<TagDefinition>,
    /// `Implies { from, to }` rules by name. Names are resolved to IDs at
    /// install time; this avoids the TOML having to spell out numeric IDs.
    pub implications: Vec<(String, RuleTarget)>,
    /// `(from_name, kind, to_name)` triples for the non-implication relations
    /// (`Requires` / `Alias`). `ImpliedBy` belongs in `implications`; install
    /// rejects it here.
    #[serde(default)]
    pub relations: Vec<(String, TagRelation, String)>,
}

/// What a rule derives, by name: a tag, or an attribute value `Attr(key, value)`
/// (ONTOLOGY-DESIGN "Rules and constraints"); the value parses as the key's type at install.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RuleTarget {
    Tag(String),
    Value { key: String, value: String },
}

impl From<&str> for RuleTarget {
    fn from(name: &str) -> Self {
        Self::Tag(name.into())
    }
}

impl From<String> for RuleTarget {
    fn from(name: String) -> Self {
        Self::Tag(name)
    }
}

/// Result of installing an [`OntologyModule`] into an
/// [`crate::OntologyState`].
#[derive(Debug, Clone, PartialEq)]
pub struct InstallResult {
    pub tags_registered: usize,
    pub tags_skipped: usize,
    pub implications_added: usize,
    pub module_id: ModuleId,
    pub module_name: String,
}


// -------------------------------------------------------------------------
// TOML schema (serde-shaped wire types).
// -------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TomlModule {
    module: TomlHeader,
    #[serde(default)]
    tags: Vec<TomlTag>,
    #[serde(default)]
    implications: Vec<TomlImplication>,
    #[serde(default)]
    relations: Vec<TomlRelation>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TomlHeader {
    id: String,
    version: String,
    name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TomlTag {
    name: String,
    /// `label` or `attribute`.
    kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    value_type: Option<String>,
    /// `plain` (default), `grouping`, `ordered` or `ranked`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    collection: Option<String>,
    /// Attribute keys: the path separator of a hierarchical key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    hierarchy: Option<char>,
    /// Attribute keys: the n-gram length for `Contains`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ngram: Option<u8>,
    /// Attribute keys: at most one value per object.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    single: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    element_constraint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    storage: Option<TomlStoragePolicy>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct TomlStoragePolicy {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    chunking: Option<TomlChunkParams>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    compression: Option<TomlCompression>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    encryption: Option<TomlEncryption>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TomlChunkParams {
    algo: String,
    min_size: u32,
    avg_size: u32,
    max_size: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
enum TomlCompression {
    Plain(String),
    Levelled { algo: String, level: i32 },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
enum TomlEncryption {
    Plain(String),
    Hctr2 { algo: String, object_id: u64 },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TomlImplication {
    from: String,
    /// A tag name, or `{ key = "…", value = "…" }`.
    to: RuleTarget,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TomlRelation {
    from: String,
    /// One of: `requires`, `alias`. `implied-by` is rejected here — use
    /// `[[implications]]` instead — and mutual exclusion is a single-valued key.
    kind: String,
    to: String,
}

// -------------------------------------------------------------------------
// TOML <-> OntologyModule conversions.
// -------------------------------------------------------------------------

impl OntologyModule {
    /// Parse from a TOML string. Tag IDs are left as placeholder zeros.
    pub fn from_toml(s: &str) -> Result<Self, OntologyError> {
        let parsed: TomlModule =
            toml::from_str(s).map_err(|e| OntologyError::ModuleParse(e.to_string()))?;

        // Optional pre-pass: collect a name → placeholder map so an
        // `element_constraint` referenced by name can be turned into a TagId
        // *within the module*. We use sentinel `TagId(0)` placeholders and
        // resolve by name lookup at install time using the names list.
        let name_index: BTreeMap<&str, ()> =
            parsed.tags.iter().map(|t| (t.name.as_str(), ())).collect();

        let mut tags = Vec::with_capacity(parsed.tags.len());
        for t in &parsed.tags {
            let semantics = parse_kind(&t.kind, t.value_type.as_deref())?;
            // A member constraint becomes a `Requires` rule on the collection below.
            if let Some(name) = &t.element_constraint
                && !name_index.contains_key(name.as_str())
            {
                return Err(OntologyError::UnknownTag(name.clone()));
            }
            let storage = parse_storage(t.storage.as_ref())?;
            tags.push(TagDefinition {
                id: TagId::new(0),
                name: t.name.clone(),
                semantics,
                collection: parse_collection(t.collection.as_deref())?,
                key_options: KeyOptions { hierarchy_sep: t.hierarchy, ngram: t.ngram.unwrap_or(0), single: t.single },
                implies: Vec::new(),
                storage,
            });
        }

        let implications: Vec<(String, RuleTarget)> = parsed
            .implications
            .into_iter()
            .map(|i| (i.from, i.to))
            .collect();

        // A member constraint is a `Requires` rule on the collection
        // (ONTOLOGY-DESIGN "Rejected alternatives").
        let mut relations: Vec<(String, TagRelation, String)> = parsed
            .tags
            .iter()
            .filter_map(|t| {
                let constraint = t.element_constraint.clone()?;
                Some((t.name.clone(), TagRelation::Requires, constraint))
            })
            .collect();
        for r in parsed.relations {
            if matches!(r.kind.as_str(), "mutex" | "mutually-exclusive") {
                return Err(OntologyError::MutuallyExclusive { from: r.from, to: r.to });
            }
            let kind = parse_relation_kind(&r.kind)?;
            relations.push((r.from, kind, r.to));
        }

        Ok(OntologyModule {
            id: parsed.module.id,
            version: parsed.module.version,
            name: parsed.module.name,
            tags,
            implications,
            relations,
        })
    }

    /// Serialise back to TOML. The `id` field on each [`TagDefinition`] is
    /// dropped (TOML uses names, not IDs).
    pub fn to_toml(&self) -> Result<String, OntologyError> {
        let header = TomlHeader {
            id: self.id.clone(),
            version: self.version.clone(),
            name: self.name.clone(),
        };
        let tags: Vec<TomlTag> = self
            .tags
            .iter()
            .map(|t| {
                let (kind, value_type) = encode_kind(&t.semantics);
                TomlTag {
                    name: t.name.clone(),
                    kind,
                    value_type,
                    collection: (t.collection != Collection::Plain).then(|| collection_name(t.collection).into()),
                    hierarchy: t.key_options.hierarchy_sep,
                    ngram: (t.key_options.ngram != 0).then_some(t.key_options.ngram),
                    single: t.key_options.single,
                    element_constraint: None,
                    storage: encode_storage(t.storage.as_ref()),
                }
            })
            .collect();
        let implications = self
            .implications
            .iter()
            .map(|(f, t)| TomlImplication {
                from: f.clone(),
                to: t.clone(),
            })
            .collect();

        let relations = self
            .relations
            .iter()
            .map(|(f, kind, t)| TomlRelation {
                from: f.clone(),
                kind: relation_kind_to_str(*kind).into(),
                to: t.clone(),
            })
            .collect();

        let module = TomlModule {
            module: header,
            tags,
            implications,
            relations,
        };
        toml::to_string_pretty(&module).map_err(|e| OntologyError::ModuleSerialise(e.to_string()))
    }
}

fn parse_kind(s: &str, value_type: Option<&str>) -> Result<TagSemantics, OntologyError> {
    match s {
        "label" => Ok(TagSemantics::Label),
        "attribute" => {
            let vt = match value_type.unwrap_or("text") {
                "text" => ValueType::Text,
                "int" => ValueType::Int,
                "float" => ValueType::Float,
                "timestamp" => ValueType::Timestamp,
                "blob" => ValueType::Blob,
                other => {
                    return Err(OntologyError::ModuleParse(format!(
                        "unknown value type `{other}`"
                    )));
                }
            };
            Ok(TagSemantics::Attribute { value_type: vt })
        }
        other => Err(OntologyError::ModuleParse(format!("unknown tag kind `{other}`"))),
    }
}

fn encode_kind(sem: &TagSemantics) -> (String, Option<String>) {
    match sem {
        TagSemantics::Label => ("label".into(), None),
        TagSemantics::Attribute { value_type } => {
            let vt = match value_type {
                ValueType::Text => "text",
                ValueType::Int => "int",
                ValueType::Float => "float",
                ValueType::Timestamp => "timestamp",
                ValueType::Blob => "blob",
            };
            ("attribute".into(), Some(vt.into()))
        }
    }
}

fn parse_collection(s: Option<&str>) -> Result<Collection, OntologyError> {
    match s.unwrap_or("plain") {
        "plain" => Ok(Collection::Plain),
        "grouping" => Ok(Collection::Grouping),
        "ordered" => Ok(Collection::Ordered),
        "ranked" => Ok(Collection::Ranked),
        other => Err(OntologyError::ModuleParse(format!("unknown collection flavour `{other}`"))),
    }
}

fn collection_name(collection: Collection) -> &'static str {
    match collection {
        Collection::Plain => "plain",
        Collection::Grouping => "grouping",
        Collection::Ordered => "ordered",
        Collection::Ranked => "ranked",
    }
}

fn parse_relation_kind(s: &str) -> Result<TagRelation, OntologyError> {
    match s {
        "requires" => Ok(TagRelation::Requires),
        "alias" => Ok(TagRelation::Alias),
        "implies" | "implied-by" | "is-a" => Err(OntologyError::ModuleParse(format!(
            "use [[implications]] for relation kind `{s}`"
        ))),
        other => Err(OntologyError::ModuleParse(format!(
            "unknown relation kind `{other}`"
        ))),
    }
}

fn relation_kind_to_str(kind: TagRelation) -> &'static str {
    match kind {
        TagRelation::Requires => "requires",
        TagRelation::Alias => "alias",
        // ImpliedBy doesn't appear in the TOML relations list (it lives in
        // [[implications]]), but be defensive: emit the most common spelling
        // so a round-trip via `to_toml` followed by `from_toml` surfaces a
        // clear "use [[implications]]" error rather than a silent drop.
        TagRelation::ImpliedBy => "implied-by",
    }
}

fn parse_storage(s: Option<&TomlStoragePolicy>) -> Result<Option<StoragePolicy>, OntologyError> {
    let Some(s) = s else {
        return Ok(None);
    };
    let chunking = match &s.chunking {
        None => None,
        Some(c) => {
            let algo = match c.algo.as_str() {
                "none" => ChunkingAlgo::None,
                "fixed" | "fixed-size" => ChunkingAlgo::FixedSize,
                "fastcdc" | "cdc" => ChunkingAlgo::FastCDC,
                other => {
                    return Err(OntologyError::ModuleParse(format!(
                        "unknown chunking algo `{other}`"
                    )));
                }
            };
            Some(ChunkParams {
                algo,
                min_size: c.min_size,
                avg_size: c.avg_size,
                max_size: c.max_size,
            })
        }
    };
    let compression = match &s.compression {
        None => None,
        Some(TomlCompression::Plain(name)) => Some(match name.as_str() {
            "none" => CompressionAlgo::None,
            "lz4" => CompressionAlgo::Lz4,
            "zstd" => CompressionAlgo::Zstd(3),
            other => {
                return Err(OntologyError::ModuleParse(format!(
                    "unknown compression algo `{other}`"
                )));
            }
        }),
        Some(TomlCompression::Levelled { algo, level }) => Some(match algo.as_str() {
            "zstd" => CompressionAlgo::Zstd(*level),
            other => {
                return Err(OntologyError::ModuleParse(format!(
                    "compression algo `{other}` does not take a level"
                )));
            }
        }),
    };
    let encryption = match &s.encryption {
        None => None,
        Some(TomlEncryption::Plain(name)) => Some(match name.as_str() {
            "none" => EncryptionMode::None,
            "xts" => EncryptionMode::Xts,
            "aes-gcm" | "gcm" => EncryptionMode::AesGcm,
            "chacha20" | "chacha20-poly1305" => EncryptionMode::ChaCha20Poly1305,
            other => {
                return Err(OntologyError::ModuleParse(format!(
                    "unknown encryption mode `{other}`"
                )));
            }
        }),
        Some(TomlEncryption::Hctr2 { algo, object_id }) => Some(match algo.as_str() {
            "hctr2" => EncryptionMode::Hctr2 {
                object_id: *object_id,
            },
            other => {
                return Err(OntologyError::ModuleParse(format!(
                    "encryption mode `{other}` does not take an object_id"
                )));
            }
        }),
    };
    Ok(Some(StoragePolicy {
        chunking,
        compression,
        encryption,
    }))
}

fn encode_storage(p: Option<&StoragePolicy>) -> Option<TomlStoragePolicy> {
    let p = p?;
    let chunking = p.chunking.map(|c| TomlChunkParams {
        algo: match c.algo {
            ChunkingAlgo::None => "none".into(),
            ChunkingAlgo::FixedSize => "fixed".into(),
            ChunkingAlgo::FastCDC => "fastcdc".into(),
        },
        min_size: c.min_size,
        avg_size: c.avg_size,
        max_size: c.max_size,
    });
    let compression = p.compression.map(|c| match c {
        CompressionAlgo::None => TomlCompression::Plain("none".into()),
        CompressionAlgo::Lz4 => TomlCompression::Plain("lz4".into()),
        CompressionAlgo::Zstd(level) => TomlCompression::Levelled {
            algo: "zstd".into(),
            level,
        },
    });
    let encryption = p.encryption.map(|e| match e {
        EncryptionMode::None => TomlEncryption::Plain("none".into()),
        EncryptionMode::Xts => TomlEncryption::Plain("xts".into()),
        EncryptionMode::AesGcm => TomlEncryption::Plain("aes-gcm".into()),
        EncryptionMode::ChaCha20Poly1305 => TomlEncryption::Plain("chacha20-poly1305".into()),
        EncryptionMode::Hctr2 { object_id } => TomlEncryption::Hctr2 {
            algo: "hctr2".into(),
            object_id,
        },
    });
    Some(TomlStoragePolicy {
        chunking,
        compression,
        encryption,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_design_42_example() {
        let src = r#"
[module]
id = "systems.metta.music"
version = "2.1.0"
name = "Music Ontology"

[[tags]]
name = "artist"
kind = "attribute"
value_type = "text"

[[tags]]
name = "playlist"
kind = "attribute"
collection = "ordered"

[[tags]]
name = "genre"
kind = "label"
collection = "grouping"

[[implications]]
from = "rock"
to = "genre"

[[implications]]
from = "flac"
to = "audio"
"#;
        let m = OntologyModule::from_toml(src).unwrap();
        assert_eq!(m.id, "systems.metta.music");
        assert_eq!(m.version, "2.1.0");
        assert_eq!(m.tags.len(), 3);
        assert_eq!(m.implications.len(), 2);
        assert_eq!(m.tags[0].name, "artist");
        assert!(matches!(
            m.tags[0].semantics,
            TagSemantics::Attribute {
                value_type: ValueType::Text
            }
        ));
        assert_eq!(m.tags[1].collection, Collection::Ordered);
        assert_eq!((m.tags[2].semantics.clone(), m.tags[2].collection), (TagSemantics::Label, Collection::Grouping));
    }

    #[test]
    fn round_trip_via_toml() {
        let module = OntologyModule {
            id: "test.example".into(),
            version: "0.1.0".into(),
            name: "Test".into(),
            tags: vec![
                TagDefinition {
                    id: TagId::new(0),
                    name: "file".into(),
                    semantics: TagSemantics::Label,
                    collection: Collection::Plain,
                    key_options: KeyOptions::default(),
                    implies: vec![],
                    storage: Some(StoragePolicy {
                        chunking: Some(ChunkParams {
                            algo: ChunkingAlgo::FastCDC,
                            min_size: 1024,
                            avg_size: 4096,
                            max_size: 16384,
                        }),
                        compression: Some(CompressionAlgo::Zstd(9)),
                        encryption: Some(EncryptionMode::Xts),
                    }),
                },
                TagDefinition {
                    id: TagId::new(0),
                    name: "binary".into(),
                    semantics: TagSemantics::Label,
                    collection: Collection::Plain,
                    key_options: KeyOptions::default(),
                    implies: vec![],
                    storage: None,
                },
            ],
            implications: vec![("binary".into(), "file".into())],
            relations: Vec::new(),
        };
        let s = module.to_toml().unwrap();
        let back = OntologyModule::from_toml(&s).unwrap();
        assert_eq!(module, back);
    }

    #[test]
    fn parse_relations_section() {
        let src = r#"
[module]
id = "x"
version = "0.0.1"
name = "x"

[[tags]]
name = "usb-c"
kind = "label"

[[tags]]
name = "electronics"
kind = "label"

[[tags]]
name = "notebook"
kind = "label"

[[relations]]
from = "usb-c"
kind = "requires"
to = "electronics"

[[relations]]
from = "laptop"
kind = "alias"
to = "notebook"
"#;
        let m = OntologyModule::from_toml(src).unwrap();
        assert_eq!(m.relations.len(), 2);
        assert_eq!(m.relations[0].1, TagRelation::Requires);
        assert_eq!(m.relations[1].1, TagRelation::Alias);
    }

    #[test]
    fn parse_relation_kind_implies_redirects() {
        let src = r#"
[module]
id = "x"
version = "0.0.1"
name = "x"

[[tags]]
name = "a"
kind = "label"

[[relations]]
from = "a"
kind = "implies"
to = "a"
"#;
        let err = OntologyModule::from_toml(src).unwrap_err();
        let msg = format!("{err:?}");
        assert!(msg.contains("[[implications]]"), "got {msg}");
    }

    #[test]
    fn round_trip_via_toml_with_relations() {
        let module = OntologyModule {
            id: "rel.example".into(),
            version: "0.1.0".into(),
            name: "Rel".into(),
            tags: vec![
                TagDefinition {
                    id: TagId::new(0),
                    name: "active".into(),
                    semantics: TagSemantics::Label,
                    collection: Collection::Plain,
                    key_options: KeyOptions::default(),
                    implies: vec![],
                    storage: None,
                },
                TagDefinition {
                    id: TagId::new(0),
                    name: "discontinued".into(),
                    semantics: TagSemantics::Label,
                    collection: Collection::Plain,
                    key_options: KeyOptions::default(),
                    implies: vec![],
                    storage: None,
                },
            ],
            implications: vec![],
            relations: vec![(
                "active".into(),
                TagRelation::Requires,
                "discontinued".into(),
            )],
        };
        let s = module.to_toml().unwrap();
        let back = OntologyModule::from_toml(&s).unwrap();
        assert_eq!(module, back);
    }

    #[test]
    fn unknown_kind_errors() {
        let src = r#"
[module]
id = "x"
version = "0.0.1"
name = "x"

[[tags]]
name = "x"
kind = "quantum"
"#;
        assert!(OntologyModule::from_toml(src).is_err());
    }

    #[test]
    fn missing_module_header_errors() {
        let src = r#"
[[tags]]
name = "x"
kind = "label"
"#;
        assert!(OntologyModule::from_toml(src).is_err());
    }
}
