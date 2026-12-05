//! Error type for the ontology crate.

use mimisbrunnr_types::{ModuleId, TagId};

/// Storage axis used in policy-resolution diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageAxis {
    Chunking,
    Compression,
    Encryption,
}

impl std::fmt::Display for StorageAxis {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StorageAxis::Chunking => f.write_str("chunking"),
            StorageAxis::Compression => f.write_str("compression"),
            StorageAxis::Encryption => f.write_str("encryption"),
        }
    }
}

/// A change an upgrade cannot apply without migrating objects (ONTOLOGY-DESIGN "Upgrade").
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BlockedChange {
    /// The upgrade drops a tag objects carry.
    #[error("removes tag `{tag}`, which objects carry")]
    RemovesCarriedTag { tag: String },
    /// The upgrade changes a kept tag's declaration.
    #[error("changes the {what} of tag `{tag}`")]
    ChangesTag { tag: String, what: &'static str },
}

#[derive(Debug, thiserror::Error)]
pub enum OntologyError {
    #[error("tag not found: {0}")]
    TagNotFound(TagId),

    #[error("tag name not found: {0}")]
    TagNameNotFound(String),

    #[error("duplicate tag name: {0}")]
    DuplicateTagName(String),

    #[error("cycle detected in implication DAG: {from} → {to}")]
    CycleDetected { from: TagId, to: TagId },

    #[error("unknown tag: {0}")]
    UnknownTag(String),

    #[error(
        "axis {axis} declared by unrelated tags `{a_name}` (id {a}) and `{b_name}` (id {b}); \
         neither implies the other"
    )]
    AxisConflict {
        axis: StorageAxis,
        a: TagId,
        a_name: String,
        b: TagId,
        b_name: String,
    },

    #[error("module already installed: {0}")]
    ModuleAlreadyInstalled(ModuleId),

    #[error("module not installed: {0}")]
    ModuleNotInstalled(ModuleId),

    #[error("module parse error: {0}")]
    ModuleParse(String),

    #[error("module serialise error: {0}")]
    ModuleSerialise(String),

    /// A bare name several installed tags carry; each candidate is listed by
    /// its qualified name.
    #[error("tag name `{name}` is ambiguous: {}", candidates.join(", "))]
    AmbiguousName { name: String, candidates: Vec<String> },

    /// A module re-declaring another module's tag must match its declaration.
    #[error("`{0}` re-declares a tag with a different kind or value type")]
    SharedTagMismatch(String),

    /// `hierarchy`, `ngram` and `single` are options of attribute keys.
    #[error("label `{0}` declares an attribute key option")]
    KeyOptionOnLabel(String),

    /// A compiled module that does not decode or whose digest does not match.
    #[error("compiled module: {0}")]
    CompiledModule(&'static str),

    /// A compiled module names a tag by a uid no installed tag has.
    #[error("no installed tag has uid {0:02x?}")]
    UnknownTagUid([u8; 16]),

    /// An upgrade holds changes that cannot apply without migrating objects
    /// (ONTOLOGY-DESIGN "Upgrade"); nothing was applied.
    #[error("upgrade blocked: {}", .0.iter().map(ToString::to_string).collect::<Vec<_>>().join("; "))]
    UpgradeBlocked(Vec<BlockedChange>),

    /// A module's dependency is not installed, or not at a version its requirement
    /// admits (ONTOLOGY-DESIGN "Modules").
    #[error("module `{module}` requires `{dependency}` {requirement}; {}", installed.as_ref().map_or("it is not installed".to_owned(), |version| format!("{version} is installed")))]
    DependencyUnmet { module: ModuleId, dependency: ModuleId, requirement: String, installed: Option<String> },

    /// Installed modules require the module being removed; they go first.
    #[error("module `{module}` is required by {}", dependents.join(", "))]
    RequiredBy { module: ModuleId, dependents: Vec<ModuleId> },

    /// A module version or version requirement that is not semver.
    #[error("`{0}` is not a semver version or requirement")]
    BadVersion(String),

    /// A core module cannot be removed (ONTOLOGY-DESIGN "Modules").
    #[error("module `{0}` is core and cannot be removed")]
    CoreModule(ModuleId),

    /// N-grams are at most 14 bytes long.
    #[error("key `{0}` declares n-grams longer than 14 bytes")]
    NgramTooLong(String),

    /// A rule may not derive a value of a single-valued key (ONTOLOGY-DESIGN "Rules and
    /// constraints").
    #[error("rule from `{from}` derives a value of single-valued key `{key}`")]
    RuleDerivesSingleValue { from: String, key: String },

    /// Record fields and system labels belong to the engine-built core ontology alone.
    #[error("`{0}` is a record field or system label: only the core ontology declares them")]
    ReservedTag(String),

    /// A record field or system label is derived by the engine, never asserted or removed.
    #[error("`{0}` is derived by the engine from the object record and cannot be asserted or removed")]
    EngineDerived(String),

    /// Only a tag no installed module declares can be adopted.
    #[error("`{0}` is declared by an installed module, not an orphan")]
    NotAnOrphan(String),

    /// A name used as a relation predicate names another kind of tag.
    #[error("`{0}` is not a relation predicate")]
    NotAPredicate(String),

    /// A predicate names relation edges and is never asserted as a plain tag.
    #[error("`{0}` is a relation predicate, not a tag to assert")]
    PredicateAsTag(String),

    /// A symmetric predicate reads both ways and has no inverse name.
    #[error("symmetric predicate `{0}` declares an inverse name")]
    SymmetricWithInverse(String),

    /// A `Bucket` reads a key another `Bucket` writes: a bucket of a bucket is written
    /// from the source key (ONTOLOGY-DESIGN "Rules and constraints").
    #[error("key `{0}` is both a bucket's input and another bucket's output")]
    BucketOfBucket(String),

    /// A `Bucket` whose input, output or granularity do not fit together.
    #[error("bucket rule on `{key}`: {reason}")]
    BadBucket { key: String, reason: &'static str },

    /// A rule's input value is not on an attribute key, or does not parse as its type.
    #[error("`{value}` is not a value rules can read on `{key}`")]
    RuleInput { key: String, value: String },

    /// A rule's attribute value does not parse as its key's value type.
    #[error("`{value}` is not a value of key `{key}`'s type")]
    RuleValueType { key: String, value: String },

    /// A tag in memory without a uid cannot be written.
    #[error("tag {0} has no uid")]
    MissingUid(TagId),

    /// A record's provenance names a module with no module record.
    #[error("provenance names unknown module uid {0:02x?}")]
    UnknownModuleUid([u8; 16]),

    /// A record this build cannot represent in memory.
    #[error("unsupported ontology record content: {0}")]
    Unsupported(&'static str),

    /// The encryption axis of a tag's storage policy has no encoding yet.
    #[error("tag `{0}` declares an encryption policy, which cannot be persisted yet")]
    EncryptionPolicy(String),

    /// An ontology record failed to decode.
    #[error("ontology record: {0}")]
    Record(#[from] mimisbrunnr_types::TypesError),

    /// Reading or writing the ontology's region failed in the storage layer.
    #[error("storage error: {0}")]
    Storage(#[from] mimisbrunnr_storage::StorageError),
}
