//! `mimisbrunnr-ontology-compiler` — the host-side compiler of ontology module sources
//! (ONTOLOGY-DESIGN "Modules"). Parses the TOML source syntax into an [`OntologyModule`]
//! and compiles it to the [`CompiledModule`] a device installs; nothing here is needed to
//! install one.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;

use mimisbrunnr_ontology::{CompiledModule, OntologyError, OntologyModule, RuleTarget, ValueRuleSource};
use mimisbrunnr_types::{
    ChunkParams, ChunkingAlgo, Collection, CompressionAlgo, EncryptionMode, KeyOptions, PredicateOptions, StoragePolicy,
    TagDefinition, TagId, TagRelation, TagSemantics, ValueType,
};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Source {
    module: Header,
    #[serde(default)]
    requires: BTreeMap<String, String>,
    #[serde(default)]
    tags: Vec<SourceTag>,
    #[serde(default)]
    rules: Vec<SourceRule>,
    #[serde(default)]
    constraints: Vec<SourceConstraint>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    id: String,
    version: String,
    name: String,
    #[serde(default)]
    core: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SourceTag {
    name: String,
    #[serde(default = "label")]
    kind: String,
    value_type: Option<String>,
    collection: Option<String>,
    hierarchy: Option<char>,
    ngram: Option<u8>,
    #[serde(default)]
    single: bool,
    #[serde(default)]
    aliases: Vec<String>,
    /// Predicates: the name reading the edges backwards.
    inverse: Option<String>,
    #[serde(default)]
    symmetric: bool,
    #[serde(default)]
    transitive: bool,
    #[serde(default)]
    composite: bool,
    storage: Option<SourceStorage>,
}

fn label() -> String {
    "label".into()
}

/// A rule; its fields depend on its kind, checked when the kind is.
#[derive(Debug, Deserialize)]
struct SourceRule {
    kind: String,
    from: Option<String>,
    /// A tag name, or `{ key = "…", value = "…" }`.
    to: Option<RuleTarget>,
    /// The key a `value-implies` or `bucket` rule reads.
    key: Option<String>,
    /// The value a `value-implies` rule matches.
    value: Option<String>,
    /// The key a `bucket` rule writes.
    out_key: Option<String>,
    /// `year`, `month`, `week`, `day`, `hour`, or `pow2-<k>` for integer classes of width 2ᵏ.
    granularity: Option<String>,
}

/// The granularity code of a `bucket` rule's source name (ONTOLOGY-DESIGN§1).
fn granularity_code(name: &str) -> Result<u64, OntologyError> {
    use mimisbrunnr_ontology::{
        GRANULARITY_DAY, GRANULARITY_HOUR, GRANULARITY_MONTH, GRANULARITY_POW2_BASE, GRANULARITY_WEEK, GRANULARITY_YEAR,
    };
    Ok(match name {
        "year" => GRANULARITY_YEAR,
        "month" => GRANULARITY_MONTH,
        "week" => GRANULARITY_WEEK,
        "day" => GRANULARITY_DAY,
        "hour" => GRANULARITY_HOUR,
        other => match other.strip_prefix("pow2-").and_then(|bits| bits.parse::<u64>().ok()) {
            Some(bits) if bits < 63 => GRANULARITY_POW2_BASE + bits,
            _ => return Err(OntologyError::ModuleParse(format!("unknown bucket granularity `{other}`"))),
        },
    })
}

/// A constraint; its fields depend on its kind, checked when the kind is.
#[derive(Debug, Deserialize)]
struct SourceConstraint {
    kind: String,
    tag: Option<RuleTarget>,
    /// A `relation-target` constraint's predicate.
    predicate: Option<String>,
    needs: Option<RuleTarget>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct SourceStorage {
    chunking: Option<SourceChunking>,
    compression: Option<SourceCompression>,
    encryption: Option<SourceEncryption>,
}

#[derive(Debug, Deserialize)]
struct SourceChunking {
    algo: String,
    min_size: u32,
    avg_size: u32,
    max_size: u32,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum SourceCompression {
    Plain(String),
    Levelled { algo: String, level: i32 },
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum SourceEncryption {
    Plain(String),
    Hctr2 { algo: String, object_id: u64 },
}

/// A parsed module source: the module by name, and what only the compiled form carries.
struct Parsed {
    module: OntologyModule,
    requires: Vec<(String, String)>,
    core: bool,
}

/// Parse a module source into the module it declares, by name.
pub fn parse(source: &str) -> Result<OntologyModule, OntologyError> {
    Ok(parse_source(source)?.module)
}

/// Compile a module source into the module a device installs (ONTOLOGY-DESIGN§1).
pub fn compile(source: &str) -> Result<CompiledModule, OntologyError> {
    let parsed = parse_source(source)?;
    let mut compiled = parsed.module.compile()?;
    compiled.module.requires = parsed.requires;
    compiled.module.core = parsed.core;
    compiled.sealed()
}

fn parse_source(source: &str) -> Result<Parsed, OntologyError> {
    let parsed: Source = toml::from_str(source).map_err(|error| OntologyError::ModuleParse(error.to_string()))?;
    let mut relations = Vec::new();
    let mut tags = Vec::with_capacity(parsed.tags.len());
    for tag in parsed.tags {
        relations.extend(tag.aliases.iter().map(|alias| (alias.clone(), TagRelation::Alias, tag.name.clone())));
        tags.push(TagDefinition {
            id: TagId::new(0),
            semantics: match tag.kind.as_str() {
                "predicate" => TagSemantics::Predicate(PredicateOptions {
                    inverse: tag.inverse.clone(),
                    symmetric: tag.symmetric,
                    transitive: tag.transitive,
                    composite: tag.composite,
                    annotation: tag.value_type.as_deref().map(parse_value_type).transpose()?,
                }),
                _ if tag.inverse.is_some() || tag.symmetric || tag.transitive || tag.composite => {
                    return Err(OntologyError::ModuleParse(format!("`{}` is no predicate: it takes no predicate options", tag.name)));
                }
                kind => parse_kind(kind, tag.value_type.as_deref())?,
            },
            collection: parse_collection(tag.collection.as_deref())?,
            key_options: KeyOptions { hierarchy_sep: tag.hierarchy, ngram: tag.ngram.unwrap_or(0), single: tag.single },
            implies: Vec::new(),
            storage: parse_storage(tag.storage.as_ref())?,
            name: tag.name,
        });
    }
    let mut implications = Vec::new();
    let mut value_rules = Vec::new();
    let missing = |kind: &str, field: &str| OntologyError::ModuleParse(format!("`{kind}` needs `{field}`"));
    for rule in parsed.rules {
        match rule.kind.as_str() {
            "implies" => implications
                .push((rule.from.ok_or_else(|| missing("implies", "from"))?, rule.to.ok_or_else(|| missing("implies", "to"))?)),
            "value-implies" => value_rules.push(ValueRuleSource::ValueImplies {
                key: rule.key.ok_or_else(|| missing("value-implies", "key"))?,
                value: rule.value.ok_or_else(|| missing("value-implies", "value"))?,
                to: rule.to.ok_or_else(|| missing("value-implies", "to"))?,
            }),
            "bucket" => value_rules.push(ValueRuleSource::Bucket {
                key: rule.key.ok_or_else(|| missing("bucket", "key"))?,
                out_key: rule.out_key.ok_or_else(|| missing("bucket", "out_key"))?,
                granularity: granularity_code(&rule.granularity.ok_or_else(|| missing("bucket", "granularity"))?)?,
            }),
            other => return Err(OntologyError::ModuleParse(format!("unknown rule kind `{other}`"))),
        }
    }
    for constraint in parsed.constraints {
        match constraint.kind.as_str() {
            "requires" => value_rules.push(ValueRuleSource::Requires {
                tag: constraint.tag.ok_or_else(|| missing("requires", "tag"))?,
                needs: constraint.needs.ok_or_else(|| missing("requires", "needs"))?,
            }),
            "relation-target" => value_rules.push(ValueRuleSource::RelationTarget {
                predicate: constraint.predicate.ok_or_else(|| missing("relation-target", "predicate"))?,
                needs: constraint.needs.ok_or_else(|| missing("relation-target", "needs"))?,
            }),
            other => return Err(OntologyError::ModuleParse(format!("unknown constraint kind `{other}`"))),
        }
    }
    Ok(Parsed {
        module: OntologyModule {
            id: parsed.module.id,
            version: parsed.module.version,
            name: parsed.module.name,
            tags,
            implications,
            relations,
            value_rules,
        },
        requires: parsed.requires.into_iter().collect(),
        core: parsed.module.core,
    })
}

fn parse_kind(kind: &str, value_type: Option<&str>) -> Result<TagSemantics, OntologyError> {
    match kind {
        "label" if value_type.is_none() => Ok(TagSemantics::Label),
        "attribute" => Ok(TagSemantics::Attribute { value_type: parse_value_type(value_type.unwrap_or("text"))? }),
        "label" => Err(OntologyError::ModuleParse("a label has no value type".into())),
        other => Err(OntologyError::ModuleParse(format!("unknown tag kind `{other}`"))),
    }
}

fn parse_value_type(name: &str) -> Result<ValueType, OntologyError> {
    Ok(match name {
        "text" => ValueType::Text,
        "int" => ValueType::Int,
        "float" => ValueType::Float,
        "timestamp" => ValueType::Timestamp,
        "blob" => ValueType::Blob,
        other => return Err(OntologyError::ModuleParse(format!("unknown value type `{other}`"))),
    })
}

fn parse_collection(collection: Option<&str>) -> Result<Collection, OntologyError> {
    match collection.unwrap_or("plain") {
        "plain" => Ok(Collection::Plain),
        "grouping" => Ok(Collection::Grouping),
        "ordered" => Ok(Collection::Ordered),
        "ranked" => Ok(Collection::Ranked),
        other => Err(OntologyError::ModuleParse(format!("unknown collection flavour `{other}`"))),
    }
}

fn parse_storage(storage: Option<&SourceStorage>) -> Result<Option<StoragePolicy>, OntologyError> {
    let Some(storage) = storage else {
        return Ok(None);
    };
    let unknown = |what: &str, name: &str| OntologyError::ModuleParse(format!("unknown {what} `{name}`"));
    let chunking = match &storage.chunking {
        None => None,
        Some(chunking) => Some(ChunkParams {
            algo: match chunking.algo.as_str() {
                "none" => ChunkingAlgo::None,
                "fixed" | "fixed-size" => ChunkingAlgo::FixedSize,
                "fastcdc" | "cdc" => ChunkingAlgo::FastCDC,
                other => return Err(unknown("chunking algo", other)),
            },
            min_size: chunking.min_size,
            avg_size: chunking.avg_size,
            max_size: chunking.max_size,
        }),
    };
    let compression = match &storage.compression {
        None => None,
        Some(SourceCompression::Plain(name)) => Some(match name.as_str() {
            "none" => CompressionAlgo::None,
            "lz4" => CompressionAlgo::Lz4,
            "zstd" => CompressionAlgo::Zstd(3),
            other => return Err(unknown("compression algo", other)),
        }),
        Some(SourceCompression::Levelled { algo, level }) => match algo.as_str() {
            "zstd" => Some(CompressionAlgo::Zstd(*level)),
            other => return Err(OntologyError::ModuleParse(format!("compression algo `{other}` does not take a level"))),
        },
    };
    let encryption = match &storage.encryption {
        None => None,
        Some(SourceEncryption::Plain(name)) => Some(match name.as_str() {
            "none" => EncryptionMode::None,
            "xts" => EncryptionMode::Xts,
            "aes-gcm" | "gcm" => EncryptionMode::AesGcm,
            "chacha20" | "chacha20-poly1305" => EncryptionMode::ChaCha20Poly1305,
            other => return Err(unknown("encryption mode", other)),
        }),
        Some(SourceEncryption::Hctr2 { algo, object_id }) => match algo.as_str() {
            "hctr2" => Some(EncryptionMode::Hctr2 { object_id: *object_id }),
            other => return Err(OntologyError::ModuleParse(format!("encryption mode `{other}` does not take an object_id"))),
        },
    };
    Ok(Some(StoragePolicy { chunking, compression, encryption }))
}
