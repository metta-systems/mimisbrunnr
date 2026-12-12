//! An ontology module by name, as a source declares it, and its compilation to a
//! [`CompiledModule`] (ONTOLOGY-DESIGN "Modules"). Parsing source is the host-only
//! `mimisbrunnr-ontology-compiler`'s.

use std::collections::BTreeMap;

use mimisbrunnr_types::{ModuleId, ObjectId, TagDefinition, TagRelation, Value};
use serde::{Deserialize, Serialize};

use crate::{
    compiled::CompiledModule,
    error::OntologyError,
    records::{ModuleRecord, RuleParams, RuleRecord, Target, Uid},
    state::{module_tag_uid, module_uid, tag_record},
    value_rules::ValueRule,
};

/// An ontology module by name.
///
/// Tag IDs in `tags` are placeholders set to `TagId::new(0)`; installing allocates real
/// ids. A tag named `module:name` re-declares another module's tag to share it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OntologyModule {
    pub id: ModuleId,
    pub version: String,
    pub name: String,
    pub tags: Vec<TagDefinition>,
    /// `Implies { from, to }` rules by name.
    pub implications: Vec<(String, RuleTarget)>,
    /// `(from_name, kind, to_name)` triples for the non-implication relations
    /// (`Requires` / `Alias`). `ImpliedBy` belongs in `implications`.
    #[serde(default)]
    pub relations: Vec<(String, TagRelation, String)>,
    /// `ValueImplies` and `Bucket` rules by name.
    #[serde(default)]
    pub value_rules: Vec<ValueRuleSource>,
}

/// A rule over attribute values, by name; values as their source text, parsed as the key's
/// type at install.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ValueRuleSource {
    ValueImplies { key: String, value: String, to: RuleTarget },
    /// `granularity` is a code of ONTOLOGY-DESIGN§1.
    Bucket { key: String, out_key: String, granularity: u64 },
    /// A `Requires` constraint; a tag naming an attribute key matches any value of it.
    Requires { tag: RuleTarget, needs: RuleTarget },
    /// A `RelationTarget` constraint on predicate `predicate`.
    RelationTarget { predicate: String, needs: RuleTarget },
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

/// Result of installing a module.
#[derive(Debug, Clone, PartialEq)]
pub struct InstallResult {
    pub tags_registered: usize,
    pub tags_skipped: usize,
    pub implications_added: usize,
    pub module_id: ModuleId,
    pub module_name: String,
    /// The objects already violating each new constraint, reported, not changed
    /// (ONTOLOGY-DESIGN "Install" step 7); the engine fills it.
    pub violations: Vec<ConstraintViolation>,
    /// Bare names that resolved before the change and are ambiguous after it (ONTOLOGY-DESIGN
    /// "Install" step 8): the tags behind them stay, each under its qualified name.
    pub names_made_ambiguous: Vec<AmbiguousName>,
}

/// A bare name two or more tags now share, with each tag's qualified name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AmbiguousName {
    pub name: String,
    pub candidates: Vec<String>,
}

/// The objects violating a constraint: carrying a `Requires`' `tag` without its `needs`, or
/// holding a `RelationTarget` predicate's edge to a target without its `needs`.
#[derive(Debug, Clone, PartialEq)]
pub struct ConstraintViolation {
    pub constraint: ValueRule,
    pub objects: Vec<ObjectId>,
}

impl OntologyModule {
    /// Compile to the uid-named form a device installs (ONTOLOGY-DESIGN§1). A bare name is
    /// the module's own tag, or the tag its alias names; `module:name` is that module's tag.
    pub fn compile(&self) -> Result<CompiledModule, OntologyError> {
        let aliases: BTreeMap<&str, &str> = self
            .relations
            .iter()
            .filter(|(_, kind, _)| *kind == TagRelation::Alias)
            .map(|(alias, _, target)| (alias.as_str(), target.as_str()))
            .collect();
        // A tag declared under an alias's name gives way to the alias.
        let declared: Vec<(Uid, &str, &TagDefinition)> = self
            .tags
            .iter()
            .filter(|def| !aliases.contains_key(def.name.as_str()))
            .map(|def| match def.name.split_once(':') {
                Some((owner, name)) => (module_tag_uid(owner, name).0, name, def),
                None => (module_tag_uid(&self.id, &def.name).0, def.name.as_str(), def),
            })
            .collect();
        let resolve = |name: &str| -> Result<Uid, OntologyError> {
            let name = aliases.get(name).copied().unwrap_or(name);
            match name.split_once(':') {
                Some((owner, bare)) => Ok(module_tag_uid(owner, bare).0),
                None if declared.iter().any(|(_, declared_name, _)| *declared_name == name) => {
                    Ok(module_tag_uid(&self.id, name).0)
                }
                None => Err(OntologyError::UnknownTag(name.to_owned())),
            }
        };

        let mut tags = Vec::with_capacity(declared.len());
        for (uid, name, def) in &declared {
            let alias_names = aliases
                .iter()
                .filter(|(_, target)| resolve(target).is_ok_and(|target_uid| target_uid == *uid))
                .map(|(alias, _)| (*alias).to_owned())
                .collect();
            let mut record = tag_record(def, *uid, alias_names, Vec::new())?;
            record.name = (*name).to_owned();
            tags.push(record);
        }
        for (alias, target) in &aliases {
            let target_uid = resolve(target)?;
            if !declared.iter().any(|(uid, _, _)| *uid == target_uid) {
                return Err(OntologyError::UnknownTag(format!("{target} (alias `{alias}` names a tag the module does not declare)")));
            }
        }

        let mut rules = Vec::new();
        for (from, target) in &self.implications {
            let to = match target {
                RuleTarget::Tag(name) => Target::Tag(resolve(name)?),
                RuleTarget::Value { key, value } => Target::Value(resolve(key)?, Value::Text(value.clone())),
            };
            rules.push(RuleRecord { params: RuleParams::Implies { from: resolve(from)?, to }, provenance: Vec::new(), state: 0 });
        }
        let target = |target: &RuleTarget| -> Result<Target<Uid>, OntologyError> {
            Ok(match target {
                RuleTarget::Tag(name) => Target::Tag(resolve(name)?),
                RuleTarget::Value { key, value } => Target::Value(resolve(key)?, Value::Text(value.clone())),
            })
        };
        for rule in &self.value_rules {
            let params = match rule {
                ValueRuleSource::ValueImplies { key, value, to } => {
                    RuleParams::ValueImplies { key: resolve(key)?, value: Value::Text(value.clone()), to: target(to)? }
                }
                ValueRuleSource::Bucket { key, out_key, granularity } => {
                    RuleParams::Bucket { key: resolve(key)?, out_key: resolve(out_key)?, granularity: *granularity }
                }
                ValueRuleSource::Requires { tag, needs } => RuleParams::Requires { tag: target(tag)?, needs: target(needs)? },
                ValueRuleSource::RelationTarget { predicate, needs } => {
                    RuleParams::RelationTarget { predicate: resolve(predicate)?, needs: target(needs)? }
                }
            };
            rules.push(RuleRecord { params, provenance: Vec::new(), state: 0 });
        }
        for (from, kind, to) in &self.relations {
            match kind {
                TagRelation::Alias => {}
                TagRelation::Requires => rules.push(RuleRecord {
                    params: RuleParams::Requires { tag: Target::Tag(resolve(from)?), needs: Target::Tag(resolve(to)?) },
                    provenance: Vec::new(),
                    state: 0,
                }),
                TagRelation::ImpliedBy => {
                    return Err(OntologyError::ModuleParse("use an implication instead of a relation of kind `implied-by`".into()));
                }
            }
        }

        CompiledModule {
            module: ModuleRecord {
                uid: module_uid(&self.id),
                id: self.id.clone(),
                module_version: self.version.clone(),
                name: self.name.clone(),
                installers: Vec::new(),
                core: false,
                digest: [0; 32],
                requires: Vec::new(),
            },
            tags,
            rules,
        }
        .sealed()
    }
}
