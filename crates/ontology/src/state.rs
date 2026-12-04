//! [`OntologyState`] — the live registry plus install / upgrade / scrub /
//! policy-resolution machinery (SPECIFICATION-DESIGN§3.5, SPECIFICATION-DESIGN§4.4–§4.6).
//!
//! ## Persistence (ONTOLOGY-DESIGN§1)
//!
//! The ontology is one record per tag, rule and module in the
//! [`BtreeKind::Ontology`] region at `RootPointer.ontology_root`, keyed
//! `(record_kind, a, b, snapshot)`. Mount loads every record and rebuilds
//! the name maps, uid map and implication DAG; a flush writes only the
//! records that changed since the last flush or load.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use mimisbrunnr_storage::{
    BlockDevice, BtreeKind, StorageError,
    region::{Region, RegionParams, RunEntry},
};
use mimisbrunnr_types::{
    ChunkParams, Collection, CompressionAlgo, KeyOptions, ModuleId, StoragePolicy, TagDefinition,
    TagId, TagRelation, TagSemantics, TagUid, ValueType,
};

use crate::{
    error::{OntologyError, StorageAxis},
    implication_dag::ImplicationDag,
    materializer::Materializer,
    module::{InstallResult, OntologyModule, RuleTarget},
    records::{
        self, CompressionRecord, OntologyKey, RECORD_KIND_MODULE, RECORD_KIND_RULE, RECORD_KIND_TAG,
        RuleParams, RuleRecord, StoragePolicyRecord, TagRecord, Target, Uid,
    },
};

/// 256 KiB region size in bytes (matches the spec's 18-bit
/// `region_size_log2`). Engine code sizes the on-disk slot from this.
#[allow(dead_code)] // not yet consumed by the engine layout.
pub const ONTOLOGY_REGION_SIZE: u64 = 256 * 1024;
const REGION_SIZE_LOG2: u8 = 18;

fn region_params() -> RegionParams {
    RegionParams {
        kind: BtreeKind::Ontology,
        level: 0,
        region_size_log2: REGION_SIZE_LOG2,
        node_seq: 0,
        created_lsn: 0,
    }
}

/// Bookkeeping per installed module: lets us scrub later by knowing which
/// tags / implications / relations this module added. Persisted as the
/// module's record plus the provenance of its tag and rule records.
#[derive(Debug, Clone, PartialEq)]
pub struct ModuleRecord {
    pub id: ModuleId,
    pub version: String,
    pub name: String,
    /// BLAKE3 of the module's TOML source form. TODO(ONTOLOGY14): the
    /// compiled module's digest.
    pub digest: [u8; 32],
    /// Tags this module *registered* (not pre-existing, not shared with
    /// another module at the time of install).
    pub installed_tags: Vec<TagId>,
    /// Implications this module added at install time.
    pub installed_implications: Vec<(TagId, TagId)>,
    /// `Requires` relations this module added at install time.
    pub installed_relations: Vec<(TagId, TagRelation, TagId)>,
}

/// Identity of a rule record, independent of its rule id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum RuleIdentity {
    Implies(TagId, TagId),
    Requires(TagId, TagId),
}

/// Live ontology registry. Owns the [`ImplicationDag`], the tag tables, the
/// tag-to-tag relation set, and a catalogue of installed modules.
#[derive(Debug, Clone, Default)]
pub struct OntologyState {
    pub tags: HashMap<TagId, TagDefinition>,
    /// Every name that resolves to one tag: unique bare names and aliases,
    /// and qualified names `module:name`.
    pub names: HashMap<String, TagId>,
    pub dag: ImplicationDag,
    /// `Requires` relations (SPECIFICATION-DESIGN§3.2). `ImpliedBy` relations are folded
    /// into `dag` and `TagDefinition.implies` rather than stored here.
    pub relations: Vec<(TagId, TagRelation, TagId)>,
    pub installed_modules: HashMap<ModuleId, ModuleRecord>,
    /// The uid of every tag.
    pub uids: HashMap<TagId, TagUid>,
    /// The tag of every uid.
    pub tags_by_uid: HashMap<TagUid, TagId>,
    /// Bare names (canonical or alias) several tags carry, with those tags;
    /// they resolve only qualified (ONTOLOGY-DESIGN "Names").
    pub ambiguous: BTreeMap<String, Vec<TagId>>,
    /// Alias name → the tag it names; stored in that tag's record.
    pub aliases: BTreeMap<String, TagId>,
    /// The next `TagId` to allocate; ids are never reused. TODO(ENGINE7):
    /// the `Tag` counter of the root list head (ENGINE-DESIGN§1.2).
    pub next_tag_id: u32,
    /// Rule id of every rule record.
    rule_ids: BTreeMap<RuleIdentity, u64>,
    /// Region offset and record images as last flushed or loaded.
    persisted: Option<(u64, BTreeMap<OntologyKey, Vec<u8>>)>,
    /// Record images the region and journal already hold, by
    /// `(record_kind, a, b)`.
    journaled: BTreeMap<(u8, u64, u64), Vec<u8>>,
    /// Journal records applied by replay since the state was last rebuilt.
    replay_pending: bool,
    /// Advances whenever a rule or constraint record changes; derived state
    /// keyed on the rules is rebuilt only then (ONTOLOGY-DESIGN§1, "Updates").
    pub rules_epoch: u64,
}

/// One record change for the journal: `Some` bytes put the record, `None`
/// deletes it.
pub type RecordChange = ((u8, u64, u64), Option<Vec<u8>>);

/// `module_uid`: the first 128 bits of `BLAKE3("mimir-module" ‖ module_id)`.
pub fn module_uid(module_id: &str) -> Uid {
    uid_of(&[b"mimir-module", module_id.as_bytes()])
}

/// A module tag's uid: the first 128 bits of
/// `BLAKE3("mimir-tag" ‖ module_id ‖ 0x00 ‖ name)` (ONTOLOGY-DESIGN "Identity").
pub fn module_tag_uid(module_id: &str, name: &str) -> TagUid {
    TagUid(uid_of(&[b"mimir-tag", module_id.as_bytes(), &[0], name.as_bytes()]))
}

/// Id of the pool's module that declares ad-hoc tags.
pub const LOCAL_MODULE_ID: &str = "local";

fn uid_of(parts: &[&[u8]]) -> Uid {
    let mut hasher = blake3::Hasher::new();
    for part in parts {
        hasher.update(part);
    }
    let mut uid = [0; 16];
    uid.copy_from_slice(&hasher.finalize().as_bytes()[..16]);
    uid
}

impl OntologyState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Install a module. Performs SPECIFICATION-DESIGN§3.5's static invariant check before
    /// committing — refuses install on conflict, leaving state untouched.
    pub fn install(&mut self, module: OntologyModule) -> Result<InstallResult, OntologyError> {
        if self.installed_modules.contains_key(&module.id) || module.id == LOCAL_MODULE_ID {
            return Err(OntologyError::ModuleAlreadyInstalled(module.id));
        }

        // Snapshot the current state so we can roll back on failure.
        let backup = self.clone();

        match self.install_inner(module) {
            Ok(res) => Ok(res),
            Err(e) => {
                *self = backup;
                Err(e)
            }
        }
    }

    fn install_inner(&mut self, module: OntologyModule) -> Result<InstallResult, OntologyError> {
        let module_id = module.id.clone();
        let module_name = module.name.clone();
        let module_version = module.version.clone();

        if let Some(def) = module
            .tags
            .iter()
            .find(|def| def.semantics == TagSemantics::Label && def.key_options != KeyOptions::default())
        {
            return Err(OntologyError::KeyOptionOnLabel(def.name.clone()));
        }
        // A gram is held whole in the dictionary's 14 exact bytes (INDEX-DESIGN§4.1).
        if let Some(def) = module.tags.iter().find(|def| def.key_options.ngram > 14) {
            return Err(OntologyError::NgramTooLong(def.name.clone()));
        }
        // TODO(ONTOLOGY14): the compiled module's digest.
        let digest = *blake3::hash(module.to_toml()?.as_bytes()).as_bytes();

        let mut tags_registered = 0usize;
        let mut tags_skipped = 0usize;
        let mut newly_registered_tags: Vec<TagId> = Vec::new();
        let mut module_relations: Vec<(TagId, TagRelation, TagId)> = Vec::new();

        // Step 1: register tags. A bare name is this module's own tag, found
        // again by its uid on reinstall or upgrade; a qualified name
        // re-declares another module's tag to share it.
        for def in module.tags {
            if let Some((owner, _)) = def.name.split_once(':')
                && owner != module_id
                && self.installed_modules.contains_key(owner)
            {
                let shared = self.resolve(&def.name)?;
                if !same_kind(&self.tags[&shared], &def) {
                    return Err(OntologyError::SharedTagMismatch(def.name));
                }
                tags_skipped += 1;
                newly_registered_tags.push(shared);
                continue;
            }
            let uid = module_tag_uid(&module_id, &def.name);
            if let Some(&existing) = self.tags_by_uid.get(&uid) {
                tags_skipped += 1;
                if !newly_registered_tags.contains(&existing) {
                    newly_registered_tags.push(existing);
                }
                continue;
            }
            let id = self.allocate_tag_id();
            let mut new_def = def;
            new_def.id = id;
            self.dag.add_tag(id);
            self.uids.insert(id, uid);
            self.tags_by_uid.insert(uid, id);
            self.tags.insert(id, new_def);
            tags_registered += 1;
            newly_registered_tags.push(id);
        }
        // Provisional provenance so this module's names resolve qualified.
        self.installed_modules.insert(module_id.clone(), ModuleRecord {
            id: module_id.clone(),
            version: module_version.clone(),
            name: module_name.clone(),
            digest,
            installed_tags: newly_registered_tags.clone(),
            installed_implications: Vec::new(),
            installed_relations: Vec::new(),
        });
        self.rebuild_names();

        // Step 1b: an alias is a name on its target's record; a tag this
        // module declared under the alias name goes.
        for (from_name, _, to_name) in module.relations.iter().filter(|(_, kind, _)| *kind == TagRelation::Alias) {
            let to = self.resolve_in_module(&module_id, to_name)?;
            let declared_uid = module_tag_uid(&module_id, from_name);
            match self.tags_by_uid.get(&declared_uid).copied() {
                Some(declared) if newly_registered_tags.contains(&declared) => {
                    self.tags.remove(&declared);
                    self.uids.remove(&declared);
                    self.tags_by_uid.remove(&declared_uid);
                    self.dag.remove_tag(declared);
                    newly_registered_tags.retain(|tag| *tag != declared);
                    tags_registered = tags_registered.saturating_sub(1);
                }
                Some(_) => return Err(OntologyError::DuplicateTagName(from_name.clone())),
                None => {}
            }
            self.aliases.insert(from_name.clone(), to);
        }
        if let Some(record) = self.installed_modules.get_mut(&module_id) {
            record.installed_tags = newly_registered_tags.clone();
        }
        self.rebuild_names();

        // Step 2: add implications by name.
        let mut implications_added = 0usize;
        let mut module_implications: Vec<(TagId, TagId)> = Vec::new();
        for (from_name, target) in module.implications {
            let from = self.resolve_in_module(&module_id, &from_name)?;
            let to_name = match target {
                RuleTarget::Tag(name) => name,
                RuleTarget::Value { key, value } => return Err(self.value_rule_error(&module_id, from_name, key, value)),
            };
            let to = self.resolve_in_module(&module_id, &to_name)?;
            self.dag.add_implication(from, to)?;
            module_implications.push((from, to));
            implications_added += 1;
            // Also record on the TagDefinition for symmetry with SPECIFICATION-DESIGN§3.1.
            if let Some(def) = self.tags.get_mut(&from)
                && !def.implies.contains(&to)
            {
                def.implies.push(to);
            }
        }

        // Step 3: add `Requires` relations. `ImpliedBy` would duplicate the
        // dag edges built in phase 2 and is rejected. References must resolve
        // to known tag names.
        for (from_name, kind, to_name) in module.relations {
            if kind == TagRelation::Alias {
                continue;
            }
            if matches!(kind, TagRelation::ImpliedBy) {
                return Err(OntologyError::ModuleParse(
                    "use [[implications]] instead of a relation of kind `implied-by`".into(),
                ));
            }
            let from = self.resolve_in_module(&module_id, &from_name)?;
            let to = self.resolve_in_module(&module_id, &to_name)?;
            let edge = (from, kind, to);
            if !self.relations.contains(&edge) {
                self.relations.push(edge);
            }
            module_relations.push(edge);
        }

        // Step 4: static invariant — every storage axis must form a chain
        // among its declaring tags.
        self.check_axis_invariant()?;

        let record = ModuleRecord {
            id: module_id.clone(),
            version: module_version,
            name: module_name.clone(),
            digest,
            installed_tags: newly_registered_tags,
            installed_implications: module_implications,
            installed_relations: module_relations,
        };
        self.installed_modules.insert(module_id.clone(), record);

        Ok(InstallResult {
            tags_registered,
            tags_skipped,
            implications_added,
            module_id,
            module_name,
        })
    }

    /// Upgrade a previously installed module to a new version (SPECIFICATION-DESIGN§4.5).
    /// The diff is "safe-only": new tags and new implications are added.
    /// Removed tags / changed semantics require an explicit migration path
    /// not yet implemented; we error rather than silently destroy data.
    pub fn upgrade(&mut self, new: OntologyModule) -> Result<InstallResult, OntologyError> {
        let prev = self
            .installed_modules
            .get(&new.id)
            .ok_or_else(|| OntologyError::ModuleNotInstalled(new.id.clone()))?
            .clone();

        // Build the set of names registered by the previous module.
        let prev_names: BTreeSet<String> = prev
            .installed_tags
            .iter()
            .filter_map(|id| self.tags.get(id).map(|d| d.name.clone()))
            .collect();
        let new_names: BTreeSet<String> = new.tags.iter().map(|t| t.name.clone()).collect();

        // Refuse on tag removal (would orphan data with no migration path).
        if let Some(name) = prev_names.difference(&new_names).next() {
            return Err(OntologyError::ModuleParse(format!(
                "upgrade would remove tag `{name}`; explicit migration required"
            )));
        }

        // Walk new tags: skip ones already registered with the same declaration,
        // error on any change but `single` (the caller checks no object holds
        // several values of a key turning single).
        // TODO(ONTOLOGY5): the uid diff with blocked-change reports.
        let mut single_changes = Vec::new();
        for t in &new.tags {
            if let Some(&existing_id) = self.tags_by_uid.get(&module_tag_uid(&new.id, &t.name)) {
                let existing = &self.tags[&existing_id];
                let options = KeyOptions { single: existing.key_options.single, ..t.key_options };
                if existing.semantics != t.semantics || existing.collection != t.collection || existing.key_options != options {
                    return Err(OntologyError::ModuleParse(format!(
                        "upgrade would change semantics of tag `{}`",
                        t.name
                    )));
                }
                if existing.key_options.single != t.key_options.single {
                    single_changes.push((existing_id, t.key_options.single));
                }
            }
        }

        // Backup, drop the old record, reinstall the additive parts.
        let backup = self.clone();
        // Remove the record so install() doesn't trip the duplicate check.
        let prev_record = self.installed_modules.remove(&new.id).unwrap();

        match self.install_inner(new) {
            Ok(mut res) => {
                // Carry over previously installed_tags so scrub still
                // covers them, plus any newly added.
                let new_record = self.installed_modules.get_mut(&res.module_id).unwrap();
                let mut combined_tags = prev_record.installed_tags.clone();
                for t in &new_record.installed_tags {
                    if !combined_tags.contains(t) {
                        combined_tags.push(*t);
                    }
                }
                let mut combined_imps = prev_record.installed_implications.clone();
                for i in &new_record.installed_implications {
                    if !combined_imps.contains(i) {
                        combined_imps.push(*i);
                    }
                }
                let mut combined_rels = prev_record.installed_relations.clone();
                for r in &new_record.installed_relations {
                    if !combined_rels.contains(r) {
                        combined_rels.push(*r);
                    }
                }
                new_record.installed_tags = combined_tags;
                new_record.installed_implications = combined_imps;
                new_record.installed_relations = combined_rels;
                res.tags_skipped += prev_record.installed_tags.len();
                for (tag, single) in single_changes {
                    if let Some(def) = self.tags.get_mut(&tag) {
                        def.key_options.single = single;
                    }
                }
                Ok(res)
            }
            Err(e) => {
                *self = backup;
                Err(e)
            }
        }
    }

    /// Remove a module (SPECIFICATION-DESIGN§4.6 `RemoveUnique` policy). Tags exclusive to
    /// this module are removed; tags also registered by another installed
    /// module are kept. Implications added by this module are removed iff
    /// they aren't reproduced by another installed module's record.
    pub fn scrub(&mut self, module_id: &ModuleId) -> Result<usize, OntologyError> {
        let record = self
            .installed_modules
            .remove(module_id)
            .ok_or_else(|| OntologyError::ModuleNotInstalled(module_id.clone()))?;

        // Tags shared with any other installed module survive.
        let mut shared_tags: BTreeSet<TagId> = BTreeSet::new();
        for other in self.installed_modules.values() {
            shared_tags.extend(other.installed_tags.iter().copied());
        }

        // Implications also added by another module survive.
        let mut shared_imps: BTreeSet<(TagId, TagId)> = BTreeSet::new();
        for other in self.installed_modules.values() {
            shared_imps.extend(other.installed_implications.iter().copied());
        }

        // Relations also added by another module survive.
        let mut shared_rels: BTreeSet<(TagId, TagRelation, TagId)> = BTreeSet::new();
        for other in self.installed_modules.values() {
            shared_rels.extend(other.installed_relations.iter().copied());
        }

        // Remove implications first (so that tag removal doesn't have to
        // touch them via remove_tag's edge cleanup unnecessarily).
        for &(from, to) in &record.installed_implications {
            if !shared_imps.contains(&(from, to)) {
                self.dag.remove_implication(from, to);
                if let Some(def) = self.tags.get_mut(&from) {
                    def.implies.retain(|t| *t != to);
                }
            }
        }

        // Drop relations no longer claimed by any installed module.
        for edge in &record.installed_relations {
            if !shared_rels.contains(edge) {
                self.relations.retain(|e| e != edge);
            }
        }

        let mut removed = 0usize;
        for &tag in &record.installed_tags {
            if shared_tags.contains(&tag) {
                continue;
            }
            self.tags.remove(&tag);
            if let Some(uid) = self.uids.remove(&tag) {
                self.tags_by_uid.remove(&uid);
            }
            self.aliases.retain(|_, target| *target != tag);
            self.dag.remove_tag(tag);
            removed += 1;
        }
        self.rebuild_names();

        Ok(removed)
    }

    /// The tag `name` names: a qualified name `module:name`, or a bare name
    /// or alias that only one tag carries (ONTOLOGY-DESIGN "Names").
    pub fn resolve(&self, name: &str) -> Result<TagId, OntologyError> {
        if let Some(&tag) = self.names.get(name) {
            return Ok(tag);
        }
        match self.ambiguous.get(name) {
            Some(tags) => Err(OntologyError::AmbiguousName {
                name: name.to_owned(),
                candidates: tags.iter().map(|tag| self.qualified_name(*tag)).collect(),
            }),
            None => Err(OntologyError::UnknownTag(name.to_owned())),
        }
    }

    /// Resolution inside `module_id`'s declarations: its own tags and
    /// aliases first, then [`Self::resolve`].
    fn resolve_in_module(&self, module_id: &str, name: &str) -> Result<TagId, OntologyError> {
        if let Some(&tag) = self.tags_by_uid.get(&module_tag_uid(module_id, name)) {
            return Ok(tag);
        }
        if let Some(&tag) = self.names.get(&format!("{module_id}:{name}")) {
            return Ok(tag);
        }
        self.resolve(name)
    }

    /// Why a rule from `from` deriving `Attr(key, value)` cannot install: the key is
    /// single-valued, the value is not of its type, or such rules are not built yet.
    fn value_rule_error(&self, module_id: &str, from: String, key: String, value: String) -> OntologyError {
        let key_tag = match self.resolve_in_module(module_id, &key) {
            Ok(tag) => tag,
            Err(error) => return error,
        };
        let def = &self.tags[&key_tag];
        if def.key_options.single {
            return OntologyError::RuleDerivesSingleValue { from, key };
        }
        let parses = match def.semantics {
            TagSemantics::Attribute { value_type: ValueType::Int | ValueType::Timestamp } => value.parse::<i64>().is_ok(),
            TagSemantics::Attribute { value_type: ValueType::Float } => value.parse::<f64>().is_ok(),
            TagSemantics::Attribute { value_type: ValueType::Text | ValueType::Blob } => true,
            TagSemantics::Label => false,
        };
        if !parses {
            return OntologyError::RuleValueType { key, value };
        }
        // TODO(ONTOLOGY6): rules deriving attribute values.
        OntologyError::Unsupported("a rule deriving an attribute value")
    }

    /// One name per tag for listings: its bare name when that resolves to
    /// it, else its qualified name.
    pub fn display_names(&self) -> impl Iterator<Item = (String, TagId)> + '_ {
        self.tags.iter().map(|(tag, def)| {
            if self.names.get(&def.name) == Some(tag) {
                (def.name.clone(), *tag)
            } else {
                (self.qualified_name(*tag), *tag)
            }
        })
    }

    /// `module:name` for a tag with a declaring module, else its bare name.
    pub fn qualified_name(&self, tag: TagId) -> String {
        let name = self.tags.get(&tag).map_or("?", |def| def.name.as_str());
        match self.declaring_module(tag) {
            Some(module) => format!("{module}:{name}"),
            None => name.to_owned(),
        }
    }

    /// The module whose namespace the tag was declared in: the one whose
    /// uid derivation gives the tag's uid, or `local` for an ad-hoc tag.
    fn declaring_module(&self, tag: TagId) -> Option<&str> {
        let def = self.tags.get(&tag)?;
        let uid = self.uids.get(&tag)?;
        let mut local = None;
        for module in self.installed_modules.values() {
            if !module.installed_tags.contains(&tag) {
                continue;
            }
            if module.id == LOCAL_MODULE_ID {
                local = Some(LOCAL_MODULE_ID);
            } else if module_tag_uid(&module.id, &def.name) == *uid {
                return Some(&module.id);
            }
        }
        local
    }

    /// Recompute `names` and `ambiguous` from tags, aliases and provenance.
    fn rebuild_names(&mut self) {
        let mut bare: BTreeMap<&str, Vec<TagId>> = BTreeMap::new();
        let mut qualified: HashMap<String, TagId> = HashMap::new();
        let mut declaring: HashMap<TagId, &str> = HashMap::new();
        for module in self.installed_modules.values() {
            for tag in &module.installed_tags {
                let (Some(def), Some(uid)) = (self.tags.get(tag), self.uids.get(tag)) else {
                    continue;
                };
                if module.id == LOCAL_MODULE_ID {
                    declaring.entry(*tag).or_insert(LOCAL_MODULE_ID);
                } else if module_tag_uid(&module.id, &def.name) == *uid {
                    declaring.insert(*tag, &module.id);
                }
            }
        }
        let tag_names = self.tags.iter().map(|(tag, def)| (def.name.as_str(), *tag));
        let alias_names = self.aliases.iter().map(|(alias, tag)| (alias.as_str(), *tag));
        for (name, tag) in tag_names.chain(alias_names) {
            let tags = bare.entry(name).or_default();
            if !tags.contains(&tag) {
                tags.push(tag);
            }
            if let Some(module) = declaring.get(&tag) {
                qualified.insert(format!("{module}:{name}"), tag);
            }
        }
        self.ambiguous.clear();
        self.names = qualified;
        for (name, mut tags) in bare {
            if let [tag] = tags[..] {
                self.names.insert(name.to_owned(), tag);
            } else {
                tags.sort();
                self.ambiguous.insert(name.to_owned(), tags);
            }
        }
    }

    /// Compute the materialised tag set for an object's direct tags.
    pub fn materialise(&self, direct: &[TagId]) -> Vec<TagId> {
        Materializer::new(&self.dag).materialise(direct)
    }

    /// Resolve effective storage policy for an object given its tag set
    /// (SPECIFICATION-DESIGN§3.5). For each axis, picks the unique most-derived tag
    /// declaring it; falls back to `default` per axis.
    pub fn resolve_policy(
        &self,
        object_tags: &[TagId],
        default: &StoragePolicy,
    ) -> StoragePolicy {
        let mut chunking = default.chunking;
        let mut compression = default.compression;
        let mut encryption = default.encryption;

        // Materialised set so an axis declared on an ancestor still applies.
        let materialised = self.materialise(object_tags);

        if let Some(t) = self.most_derived(&materialised, |p| p.chunking.is_some()) {
            chunking = self.tags[&t].storage.as_ref().unwrap().chunking;
        }
        if let Some(t) = self.most_derived(&materialised, |p| p.compression.is_some()) {
            compression = self.tags[&t].storage.as_ref().unwrap().compression;
        }
        if let Some(t) = self.most_derived(&materialised, |p| p.encryption.is_some()) {
            encryption = self.tags[&t].storage.as_ref().unwrap().encryption;
        }

        StoragePolicy {
            chunking,
            compression,
            encryption,
        }
    }

    /// Among `candidates`, return the unique tag that declares the axis
    /// (per `axis_set`) and is implied by no other axis-declaring tag in the
    /// set. The static invariant guarantees uniqueness when one exists.
    fn most_derived<F>(&self, candidates: &[TagId], axis_set: F) -> Option<TagId>
    where
        F: Fn(&StoragePolicy) -> bool,
    {
        let declaring: Vec<TagId> = candidates
            .iter()
            .copied()
            .filter(|t| {
                self.tags
                    .get(t)
                    .and_then(|d| d.storage.as_ref())
                    .is_some_and(&axis_set)
            })
            .collect();
        if declaring.is_empty() {
            return None;
        }
        // Most-derived = no other declaring tag is its ancestor (i.e. no
        // other implies it via a path *to* it). We pick the tag that is not
        // implied (transitively) by any *other* declaring tag.
        for &candidate in &declaring {
            let mut dominated = false;
            for &other in &declaring {
                if other == candidate {
                    continue;
                }
                // candidate is implied by other ⇒ candidate is *more*
                // general (an ancestor) than other ⇒ candidate is dominated.
                if self.dag.is_a(other, candidate) {
                    dominated = true;
                    break;
                }
            }
            if !dominated {
                return Some(candidate);
            }
        }
        // Should never happen given the install-time invariant — but pick a
        // deterministic answer anyway.
        declaring.into_iter().min()
    }

    /// SPECIFICATION-DESIGN§3.5 static invariant — for each axis, every pair of
    /// directly-declaring tags must form a chain in the implication DAG.
    fn check_axis_invariant(&self) -> Result<(), OntologyError> {
        type AxisPredicate = fn(&StoragePolicy) -> bool;
        let axes: [(StorageAxis, AxisPredicate); 3] = [
            (StorageAxis::Chunking, |p: &StoragePolicy| {
                p.chunking.is_some()
            }),
            (StorageAxis::Compression, |p: &StoragePolicy| {
                p.compression.is_some()
            }),
            (StorageAxis::Encryption, |p: &StoragePolicy| {
                p.encryption.is_some()
            }),
        ];
        for (axis, predicate) in axes {
            let mut declaring: Vec<TagId> = self
                .tags
                .iter()
                .filter_map(|(id, def)| {
                    def.storage.as_ref().filter(|p| predicate(p)).map(|_| *id)
                })
                .collect();
            declaring.sort(); // deterministic conflict reporting
            for (i, &a) in declaring.iter().enumerate() {
                for &b in &declaring[i + 1..] {
                    let related = self.dag.is_a(a, b) || self.dag.is_a(b, a);
                    if !related {
                        let a_name = self.tags[&a].name.clone();
                        let b_name = self.tags[&b].name.clone();
                        return Err(OntologyError::AxisConflict {
                            axis,
                            a,
                            a_name,
                            b,
                            b_name,
                        });
                    }
                }
            }
        }
        Ok(())
    }

    /// The next `TagId`, from 1 upward, never reused.
    fn allocate_tag_id(&mut self) -> TagId {
        let id = self.next_tag_id.max(1);
        self.next_tag_id = id + 1;
        TagId::new(id)
    }

    /// The tag named `name`, or a new ad-hoc label declared by the `local`
    /// module with a random uid (ONTOLOGY-DESIGN "Identity").
    ///
    /// An ambiguous bare name stands for the `local` tag of that name, so the
    /// tag is created in the `local` namespace; callers that must report the
    /// ambiguity use [`Self::resolve`] first.
    pub fn register_ad_hoc(&mut self, name: &str) -> TagId {
        let qualified = format!("{LOCAL_MODULE_ID}:{name}");
        if let Some(&existing) = self.names.get(name).or_else(|| self.names.get(&qualified)) {
            return existing;
        }
        let id = self.allocate_tag_id();
        self.dag.add_tag(id);
        match self.ambiguous.get_mut(name) {
            Some(tags) => tags.push(id),
            None => {
                self.names.insert(name.to_owned(), id);
            }
        }
        self.names.insert(qualified, id);
        let uid = TagUid(rand::random());
        self.uids.insert(id, uid);
        self.tags_by_uid.insert(uid, id);
        self.tags.insert(id, TagDefinition {
            id,
            name: name.into(),
            semantics: TagSemantics::Label,
            collection: Collection::Plain,
            key_options: KeyOptions::default(),
            implies: vec![],
            storage: None,
        });
        self.installed_modules
            .entry(LOCAL_MODULE_ID.to_owned())
            .or_insert_with(|| ModuleRecord {
                id: LOCAL_MODULE_ID.to_owned(),
                version: String::new(),
                name: LOCAL_MODULE_ID.to_owned(),
                digest: [0; 32],
                installed_tags: Vec::new(),
                installed_implications: Vec::new(),
                installed_relations: Vec::new(),
            })
            .installed_tags
            .push(id);
        id
    }

    // ---------------------------------------------------------------------
    // Ontology tree (ONTOLOGY-DESIGN§1). Every record is written under
    // snapshot 0 until SNAPSHOT2.
    // ---------------------------------------------------------------------

    /// Write the records that changed since the last flush or load of the
    /// region at `offset` as one run (whiteouts for removed records), and
    /// return how many it wrote. A region not yet written by this state, or
    /// one too full for the run, is rewritten with every record.
    pub fn flush_to_region<D: BlockDevice>(
        &mut self,
        device: &D,
        offset: u64,
    ) -> Result<usize, OntologyError> {
        let records = self.encoded_records()?;
        if let Some((persisted_offset, persisted)) = &self.persisted
            && *persisted_offset == offset
        {
            let mut changes: Vec<(OntologyKey, RunEntry<'_>)> = records
                .iter()
                .filter(|(key, bytes)| persisted.get(*key) != Some(*bytes))
                .map(|(key, bytes)| (*key, RunEntry::Value(bytes)))
                .collect();
            changes.extend(
                persisted.keys().filter(|key| !records.contains_key(*key)).map(|key| (*key, RunEntry::Whiteout)),
            );
            changes.sort_by_key(|(key, _)| *key);
            let written = changes.len();
            if written == 0 {
                return Ok(0);
            }
            let mut region = Region::open(device, offset, BtreeKind::Ontology)?;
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
        let entries: Vec<(OntologyKey, RunEntry<'_>)> =
            records.iter().map(|(key, bytes)| (*key, RunEntry::Value(bytes))).collect();
        let mut region = Region::create_in_place(device, offset, region_params(), &[])?;
        region.append_entries(device, 0, &entries)?;
        let written = entries.len();
        drop(entries);
        self.persisted = Some((offset, records));
        Ok(written)
    }

    /// The record puts and deletes since the last call (or load), to journal
    /// as `OntologyPut` / `OntologyDelete`; advances `rules_epoch` when a
    /// rule record is among them.
    pub fn take_record_changes(&mut self) -> Result<Vec<RecordChange>, OntologyError> {
        let records: BTreeMap<(u8, u64, u64), Vec<u8>> =
            self.encoded_records()?.into_iter().map(|(key, bytes)| (key.identity(), bytes)).collect();
        let mut changes: Vec<RecordChange> = records
            .iter()
            .filter(|(identity, bytes)| self.journaled.get(*identity) != Some(*bytes))
            .map(|(identity, bytes)| (*identity, Some(bytes.clone())))
            .collect();
        changes.extend(
            self.journaled.keys().filter(|identity| !records.contains_key(*identity)).map(|identity| (*identity, None)),
        );
        if changes.iter().any(|((record_kind, _, _), _)| *record_kind == RECORD_KIND_RULE) {
            self.rules_epoch += 1;
        }
        self.journaled = records;
        Ok(changes)
    }

    /// Replay: `OntologyPut`. The state is rebuilt by [`Self::settle`].
    pub fn replay_put(&mut self, record_kind: u8, a: u64, b: u64, record: Vec<u8>) {
        self.journaled.insert((record_kind, a, b), record);
        self.replay_pending = true;
    }

    /// Replay: `OntologyDelete`. The state is rebuilt by [`Self::settle`].
    pub fn replay_delete(&mut self, record_kind: u8, a: u64, b: u64) {
        self.journaled.remove(&(record_kind, a, b));
        self.replay_pending = true;
    }

    /// Rebuild the state from the replayed records, if any were applied;
    /// the tag counter only rises past the records' ids.
    pub fn settle(&mut self) -> Result<(), OntologyError> {
        if !self.replay_pending {
            return Ok(());
        }
        let records: BTreeMap<(u8, u64, u64), &[u8]> =
            self.journaled.iter().map(|(identity, bytes)| (*identity, bytes.as_slice())).collect();
        let mut rebuilt = Self::from_records(&records)?;
        rebuilt.next_tag_id = rebuilt.next_tag_id.max(self.next_tag_id);
        rebuilt.rules_epoch = self.rules_epoch + 1;
        rebuilt.persisted = self.persisted.take();
        rebuilt.journaled = std::mem::take(&mut self.journaled);
        *self = rebuilt;
        Ok(())
    }

    /// Load every record of the region at `offset`, the newest snapshot of
    /// each; an all-zero (never-written) region returns [`Self::default`].
    pub fn load_from_region<D: BlockDevice>(
        device: &D,
        offset: u64,
    ) -> Result<Self, OntologyError> {
        let mut probe = [0u8; 8];
        device.read_at(offset, &mut probe)?;
        if probe.iter().all(|&b| b == 0) {
            return Ok(Self::default());
        }
        let region = Region::open(device, offset, BtreeKind::Ontology)?;
        let entries = region.entries::<D, OntologyKey>(device)?;
        // Key order puts a record's newest snapshot last.
        let newest: BTreeMap<(u8, u64, u64), &[u8]> =
            entries.iter().map(|(key, value)| (key.identity(), &value[..])).collect();
        let mut state = Self::from_records(&newest)?;
        state.journaled = newest.iter().map(|(identity, bytes)| (*identity, bytes.to_vec())).collect();
        state.persisted =
            Some((offset, entries.iter().map(|(key, value)| (*key, value.to_vec())).collect()));
        Ok(state)
    }

    /// Every record of the current state, keyed for the ontology tree.
    /// Assigns rule ids to new rules and drops the ids of removed ones.
    fn encoded_records(&mut self) -> Result<BTreeMap<OntologyKey, Vec<u8>>, OntologyError> {
        let key = |record_kind, a, b| OntologyKey { record_kind, a, b, snapshot: 0 };
        let mut modules: Vec<(&ModuleRecord, Uid)> = self
            .installed_modules
            .values()
            .map(|module| (module, module_uid(&module.id)))
            .collect();
        modules.sort_by(|left, right| left.0.id.cmp(&right.0.id));
        let mut records = BTreeMap::new();

        for (id, def) in &self.tags {
            let uid = *self.uids.get(id).ok_or(OntologyError::MissingUid(*id))?;
            let (kind, value_type) = match def.semantics {
                TagSemantics::Label => (0, 0),
                TagSemantics::Attribute { value_type } => (1, value_type_code(value_type)),
            };
            let record = TagRecord {
                uid: uid.0,
                name: def.name.clone(),
                aliases: self
                    .aliases
                    .iter()
                    .filter(|(_, target)| *target == id)
                    .map(|(alias, _)| alias.clone())
                    .collect(),
                kind,
                value_type,
                collection: collection_code(def.collection),
                hierarchy_sep: def.key_options.hierarchy_sep.map_or(0, u64::from),
                ngram: u64::from(def.key_options.ngram),
                storage: def.storage.as_ref().map(|policy| storage_record(&def.name, policy)).transpose()?,
                provenance: modules
                    .iter()
                    .filter(|(module, _)| module.installed_tags.contains(id))
                    .map(|(_, uid)| *uid)
                    .collect(),
                record_field: 0,
                inverse: None,
                flags: if def.key_options.single { TAG_FLAG_SINGLE } else { 0 },
            };
            records.insert(key(RECORD_KIND_TAG, u64::from(id.raw()), 0), record.encode());
        }

        let mut rules: BTreeMap<RuleIdentity, (RuleParams, Vec<Uid>)> = BTreeMap::new();
        for (from, to) in self.dag.edges() {
            let provenance = modules
                .iter()
                .filter(|(module, _)| module.installed_implications.contains(&(from, to)))
                .map(|(_, uid)| *uid)
                .collect();
            let params = RuleParams::Implies { from: from.raw(), to: Target::Tag(to.raw()) };
            rules.insert(RuleIdentity::Implies(from, to), (params, provenance));
        }
        for &(tag, kind, needs) in &self.relations {
            if kind != TagRelation::Requires {
                continue;
            }
            let provenance = modules
                .iter()
                .filter(|(module, _)| module.installed_relations.contains(&(tag, kind, needs)))
                .map(|(_, uid)| *uid)
                .collect();
            let params = RuleParams::Requires { tag: Target::Tag(tag.raw()), needs: Target::Tag(needs.raw()) };
            rules.insert(RuleIdentity::Requires(tag, needs), (params, provenance));
        }
        self.rule_ids.retain(|identity, _| rules.contains_key(identity));
        // TODO(ENGINE7): rule ids from the `Rule` id counter, never reused.
        let mut next_rule_id = self.rule_ids.values().max().map_or(1, |highest| highest + 1);
        for (identity, (params, provenance)) in rules {
            let rule_id = *self.rule_ids.entry(identity).or_insert_with(|| {
                next_rule_id += 1;
                next_rule_id - 1
            });
            let record = RuleRecord { params, provenance, state: 0 };
            records.insert(key(RECORD_KIND_RULE, rule_id, 0), record.encode()?);
        }

        for (module, uid) in &modules {
            let record = records::ModuleRecord {
                uid: *uid,
                id: module.id.clone(),
                module_version: module.version.clone(),
                name: module.name.clone(),
                installers: vec![module.id.clone()],
                core: false,
                digest: module.digest,
                requires: Vec::new(),
            };
            let high = u64::from_be_bytes(uid[..8].try_into().expect("8 bytes"));
            let low = u64::from_be_bytes(uid[8..].try_into().expect("8 bytes"));
            records.insert(key(RECORD_KIND_MODULE, high, low), record.encode());
        }
        Ok(records)
    }

    /// Rebuild the state from the tree's records, newest snapshot of each.
    fn from_records(records: &BTreeMap<(u8, u64, u64), &[u8]>) -> Result<Self, OntologyError> {
        let mut state = Self::default();
        let mut module_ids: HashMap<Uid, ModuleId> = HashMap::new();
        for (_, bytes) in records.range((RECORD_KIND_MODULE, 0, 0)..) {
            let record = records::ModuleRecord::decode(bytes)?;
            module_ids.insert(record.uid, record.id.clone());
            state.installed_modules.insert(record.id.clone(), ModuleRecord {
                id: record.id,
                version: record.module_version,
                name: record.name,
                digest: record.digest,
                installed_tags: Vec::new(),
                installed_implications: Vec::new(),
                installed_relations: Vec::new(),
            });
        }
        for (&(_, tag_id, _), bytes) in records.range((RECORD_KIND_TAG, 0, 0)..(RECORD_KIND_RULE, 0, 0)) {
            let record = TagRecord::decode(bytes)?;
            let id = TagId::new(u32::try_from(tag_id).map_err(|_| OntologyError::Unsupported("tag id above u32"))?);
            let semantics = match record.kind {
                0 => TagSemantics::Label,
                1 => TagSemantics::Attribute { value_type: value_type_from_code(record.value_type)? },
                _ => return Err(OntologyError::Unsupported("tag kind")),
            };
            let collection = collection_from_code(record.collection)?;
            let key_options = KeyOptions {
                hierarchy_sep: match record.hierarchy_sep {
                    0 => None,
                    code => Some(
                        u32::try_from(code)
                            .ok()
                            .and_then(char::from_u32)
                            .ok_or(OntologyError::Unsupported("hierarchy separator code point"))?,
                    ),
                },
                ngram: u8::try_from(record.ngram).map_err(|_| OntologyError::Unsupported("n-gram length"))?,
                single: record.flags & TAG_FLAG_SINGLE != 0,
            };
            let storage = record.storage.as_ref().map(storage_policy).transpose()?;
            for uid in &record.provenance {
                let module_id = module_ids.get(uid).ok_or(OntologyError::UnknownModuleUid(*uid))?;
                state.installed_modules.get_mut(module_id).expect("loaded above").installed_tags.push(id);
            }
            for alias in record.aliases {
                state.aliases.insert(alias, id);
            }
            state.uids.insert(id, TagUid(record.uid));
            state.tags_by_uid.insert(TagUid(record.uid), id);
            state.dag.add_tag(id);
            state.tags.insert(id, TagDefinition {
                id,
                name: record.name,
                semantics,
                collection,
                key_options,
                implies: Vec::new(),
                storage,
            });
        }

        for (&(_, rule_id, _), bytes) in records.range((RECORD_KIND_RULE, 0, 0)..(RECORD_KIND_MODULE, 0, 0)) {
            let record = RuleRecord::decode(bytes)?;
            let identity = match record.params {
                RuleParams::Implies { from, to: Target::Tag(to) } => {
                    let (from, to) = (TagId::new(from), TagId::new(to));
                    state.dag.add_implication(from, to)?;
                    state.tags.get_mut(&from).ok_or(OntologyError::TagNotFound(from))?.implies.push(to);
                    RuleIdentity::Implies(from, to)
                }
                RuleParams::Requires { tag: Target::Tag(tag), needs: Target::Tag(needs) } => {
                    state.relations.push((TagId::new(tag), TagRelation::Requires, TagId::new(needs)));
                    RuleIdentity::Requires(TagId::new(tag), TagId::new(needs))
                }
                _ => return Err(OntologyError::Unsupported("rule kind or value target")),
            };
            for uid in &record.provenance {
                let module_id = module_ids.get(uid).ok_or(OntologyError::UnknownModuleUid(*uid))?;
                let module = state.installed_modules.get_mut(module_id).expect("loaded above");
                match identity {
                    RuleIdentity::Implies(from, to) => module.installed_implications.push((from, to)),
                    RuleIdentity::Requires(tag, needs) => {
                        module.installed_relations.push((tag, TagRelation::Requires, needs))
                    }
                }
            }
            state.rule_ids.insert(identity, rule_id);
        }
        // A floor only: the persisted counter (TODO(ENGINE7)) can be higher
        // when the newest tags were removed.
        state.next_tag_id = state.tags.keys().map(|tag| tag.raw()).max().map_or(1, |highest| highest + 1);
        state.rebuild_names();
        Ok(state)
    }
}

/// `TagRecord.flags` bit 3 on an attribute key: single-valued.
const TAG_FLAG_SINGLE: u64 = 1 << 3;

/// Whether a re-declaration matches a tag's kind, value type, collection
/// flavour and key options ("Sharing a tag").
fn same_kind(existing: &TagDefinition, declared: &TagDefinition) -> bool {
    existing.semantics == declared.semantics
        && existing.collection == declared.collection
        && existing.key_options == declared.key_options
}

fn collection_code(collection: Collection) -> u64 {
    match collection {
        Collection::Plain => 0,
        Collection::Grouping => 1,
        Collection::Ordered => 2,
        Collection::Ranked => 3,
    }
}

fn collection_from_code(code: u64) -> Result<Collection, OntologyError> {
    match code {
        0 => Ok(Collection::Plain),
        1 => Ok(Collection::Grouping),
        2 => Ok(Collection::Ordered),
        3 => Ok(Collection::Ranked),
        _ => Err(OntologyError::Unsupported("collection flavour")),
    }
}

fn value_type_code(value_type: ValueType) -> u64 {
    match value_type {
        ValueType::Text => 0,
        ValueType::Int => 1,
        ValueType::Float => 2,
        ValueType::Timestamp => 3,
        ValueType::Blob => 4,
    }
}

fn value_type_from_code(code: u64) -> Result<ValueType, OntologyError> {
    Ok(match code {
        0 => ValueType::Text,
        1 => ValueType::Int,
        2 => ValueType::Float,
        3 => ValueType::Timestamp,
        4 => ValueType::Blob,
        _ => return Err(OntologyError::Unsupported("value type")),
    })
}

fn storage_record(tag_name: &str, policy: &StoragePolicy) -> Result<StoragePolicyRecord, OntologyError> {
    if policy.encryption.is_some() {
        // TODO(ENCRYPTION6): the encryption element of a tag's storage policy.
        return Err(OntologyError::EncryptionPolicy(tag_name.to_owned()));
    }
    Ok(StoragePolicyRecord {
        chunking: policy.chunking.map(|params| params.to_record()),
        deduplication: None,
        compression: policy.compression.map(|algo| match algo {
            CompressionAlgo::None => CompressionRecord::None,
            CompressionAlgo::Zstd(level) => CompressionRecord::Zstd(i64::from(level)),
            CompressionAlgo::Lz4 => CompressionRecord::Lz4,
        }),
    })
}

fn storage_policy(record: &StoragePolicyRecord) -> Result<StoragePolicy, OntologyError> {
    let chunking = record
        .chunking
        .map(|image| ChunkParams::from_record(&image).ok_or(OntologyError::Unsupported("chunking algorithm")))
        .transpose()?;
    let compression = record
        .compression
        .map(|compression| match compression {
            CompressionRecord::None => Ok(CompressionAlgo::None),
            CompressionRecord::Zstd(level) => i32::try_from(level)
                .map(CompressionAlgo::Zstd)
                .map_err(|_| OntologyError::Unsupported("zstd level")),
            CompressionRecord::Lz4 => Ok(CompressionAlgo::Lz4),
        })
        .transpose()?;
    Ok(StoragePolicy { chunking, compression, encryption: None })
}

#[cfg(test)]
mod tests {
    use mimisbrunnr_types::{
        ChunkParams, ChunkingAlgo, CompressionAlgo, StoragePolicy, TagDefinition, TagSemantics,
    };

    use super::*;

    fn label(name: &str) -> TagDefinition {
        TagDefinition {
            id: TagId::new(0),
            name: name.into(),
            semantics: TagSemantics::Label,
            collection: Collection::Plain,
            key_options: KeyOptions::default(),
            implies: vec![],
            storage: None,
        }
    }

    fn label_with_storage(name: &str, storage: StoragePolicy) -> TagDefinition {
        TagDefinition {
            id: TagId::new(0),
            name: name.into(),
            semantics: TagSemantics::Label,
            collection: Collection::Plain,
            key_options: KeyOptions::default(),
            implies: vec![],
            storage: Some(storage),
        }
    }

    fn module(id: &str, tags: Vec<TagDefinition>, imps: &[(&str, &str)]) -> OntologyModule {
        OntologyModule {
            id: id.into(),
            version: "0.1.0".into(),
            name: id.into(),
            tags,
            implications: imps
                .iter()
                .map(|(a, b)| (a.to_string(), (*b).into()))
                .collect(),
            relations: Vec::new(),
        }
    }

    fn module_with_relations(
        id: &str,
        tags: Vec<TagDefinition>,
        imps: &[(&str, &str)],
        rels: &[(&str, TagRelation, &str)],
    ) -> OntologyModule {
        OntologyModule {
            id: id.into(),
            version: "0.1.0".into(),
            name: id.into(),
            tags,
            implications: imps
                .iter()
                .map(|(a, b)| (a.to_string(), (*b).into()))
                .collect(),
            relations: rels
                .iter()
                .map(|(a, k, b)| (a.to_string(), *k, b.to_string()))
                .collect(),
        }
    }

    fn chunk_only() -> StoragePolicy {
        StoragePolicy {
            chunking: Some(ChunkParams {
                algo: ChunkingAlgo::FastCDC,
                min_size: 1024,
                avg_size: 4096,
                max_size: 16384,
            }),
            ..Default::default()
        }
    }

    fn compress_only(level: i32) -> StoragePolicy {
        StoragePolicy {
            compression: Some(CompressionAlgo::Zstd(level)),
            ..Default::default()
        }
    }

    #[test]
    fn install_basic() {
        let mut state = OntologyState::new();
        let m = module(
            "core",
            vec![label("file"), label("binary"), label("vehicle")],
            &[("binary", "file")],
        );
        let res = state.install(m).unwrap();
        assert_eq!(res.tags_registered, 3);
        assert_eq!(res.tags_skipped, 0);
        assert_eq!(res.implications_added, 1);
        assert_eq!(state.tags.len(), 3);
        assert_eq!(state.dag.edge_count(), 1);
    }

    #[test]
    fn two_modules_declaring_one_name_get_two_tags_reachable_qualified() {
        let mut state = OntologyState::new();
        state.install(module("systems.metta.music", vec![label("album"), label("song")], &[])).unwrap();
        let res = state.install(module("systems.metta.photos", vec![label("album"), label("photo")], &[])).unwrap();
        assert_eq!((res.tags_registered, res.tags_skipped), (2, 0));
        assert_eq!(state.tags.len(), 4);

        let music = state.resolve("systems.metta.music:album").unwrap();
        let photos = state.resolve("systems.metta.photos:album").unwrap();
        assert_ne!(music, photos);
        match state.resolve("album") {
            Err(OntologyError::AmbiguousName { candidates, .. }) => assert_eq!(
                candidates,
                ["systems.metta.music:album", "systems.metta.photos:album"]
            ),
            other => panic!("expected an ambiguous name, got {other:?}"),
        }
        assert_eq!(state.resolve("song").unwrap(), state.resolve("systems.metta.music:song").unwrap());
        // A uid depends only on the declaring module and name.
        assert_eq!(state.uids[&music], module_tag_uid("systems.metta.music", "album"));

        // Removing one of them makes the bare name unique again.
        state.scrub(&"systems.metta.photos".to_string()).unwrap();
        assert_eq!(state.resolve("album").unwrap(), music);
    }

    #[test]
    fn names_inside_a_module_prefer_its_own_tags_and_ad_hoc_tags_stay_local() {
        let mut state = OntologyState::new();
        state.install(module("a", vec![label("album")], &[])).unwrap();
        // `b` declares its own `album` and an implication naming it bare.
        state.install(module("b", vec![label("album"), label("single")], &[("single", "album")])).unwrap();
        let (a_album, b_album) = (state.resolve("a:album").unwrap(), state.resolve("b:album").unwrap());
        let single = state.resolve("single").unwrap();
        assert!(state.dag.is_a(single, b_album) && !state.dag.is_a(single, a_album));

        // An ambiguous name registered ad hoc is the `local` tag of that name.
        let local_album = state.register_ad_hoc("album");
        assert!(![a_album, b_album].contains(&local_album));
        assert_eq!(state.register_ad_hoc("album"), local_album);
        assert_eq!(state.resolve("local:album").unwrap(), local_album);
        assert!(matches!(state.resolve("album"), Err(OntologyError::AmbiguousName { candidates, .. }) if candidates.len() == 3));
    }

    #[test]
    fn module_reinstall_after_upgrade_keeps_uids_and_ids() {
        let mut state = OntologyState::new();
        state.install(module("m", vec![label("a")], &[])).unwrap();
        let a = state.resolve("a").unwrap();
        let mut upgrade = module("m", vec![label("a"), label("b")], &[]);
        upgrade.version = "0.2.0".into();
        state.upgrade(upgrade).unwrap();
        assert_eq!(state.resolve("m:a").unwrap(), a);
        assert_eq!(state.tags.len(), 2);
    }

    #[test]
    fn install_duplicate_module_id_errors() {
        let mut state = OntologyState::new();
        state
            .install(module("core", vec![label("a")], &[]))
            .unwrap();
        let err = state
            .install(module("core", vec![label("b")], &[]))
            .unwrap_err();
        assert!(matches!(err, OntologyError::ModuleAlreadyInstalled(_)));
    }

    #[test]
    fn axis_conflict_blocks_install() {
        // archive and log both declare chunking, neither implies the other.
        let mut state = OntologyState::new();
        let m = module(
            "core",
            vec![
                label_with_storage("archive", chunk_only()),
                label_with_storage("log", chunk_only()),
            ],
            &[],
        );
        let err = state.install(m).unwrap_err();
        match err {
            OntologyError::AxisConflict {
                axis,
                a_name,
                b_name,
                ..
            } => {
                assert_eq!(axis, StorageAxis::Chunking);
                let names = (a_name.as_str(), b_name.as_str());
                assert!(names == ("archive", "log") || names == ("log", "archive"));
            }
            other => panic!("expected AxisConflict, got {other:?}"),
        }
        // State unchanged on rollback
        assert!(state.tags.is_empty());
        assert!(state.installed_modules.is_empty());
    }

    #[test]
    fn axis_chain_install_succeeds() {
        // file → binary → vm-disk all declare chunking; vm-disk wins.
        let mut state = OntologyState::new();
        let m = module(
            "chain",
            vec![
                label_with_storage("file", chunk_only()),
                label_with_storage("binary", chunk_only()),
                label_with_storage("vm-disk", chunk_only()),
            ],
            &[("binary", "file"), ("vm-disk", "binary")],
        );
        let res = state.install(m);
        assert!(res.is_ok(), "got {res:?}");
    }

    #[test]
    fn resolve_policy_inherits_from_ancestor() {
        let mut state = OntologyState::new();
        let m = module(
            "x",
            vec![
                label_with_storage("file", compress_only(9)),
                label("binary"),
            ],
            &[("binary", "file")],
        );
        state.install(m).unwrap();
        let binary = state.names["binary"];
        let resolved = state.resolve_policy(&[binary], &StoragePolicy::default());
        assert_eq!(resolved.compression, Some(CompressionAlgo::Zstd(9)));
    }

    #[test]
    fn resolve_policy_descendant_overrides() {
        let mut state = OntologyState::new();
        let m = module(
            "x",
            vec![
                label_with_storage("file", compress_only(9)),
                label_with_storage("binary", StoragePolicy {
                    compression: Some(CompressionAlgo::Lz4),
                    ..Default::default()
                }),
            ],
            &[("binary", "file")],
        );
        state.install(m).unwrap();
        let binary = state.names["binary"];
        let resolved = state.resolve_policy(&[binary], &StoragePolicy::default());
        assert_eq!(resolved.compression, Some(CompressionAlgo::Lz4));
    }

    #[test]
    fn resolve_policy_falls_back_to_default() {
        let mut state = OntologyState::new();
        state
            .install(module("x", vec![label("plain")], &[]))
            .unwrap();
        let plain = state.names["plain"];
        let default = StoragePolicy {
            compression: Some(CompressionAlgo::Lz4),
            ..Default::default()
        };
        let resolved = state.resolve_policy(&[plain], &default);
        assert_eq!(resolved.compression, Some(CompressionAlgo::Lz4));
    }

    #[test]
    fn scrub_removes_exclusive_keeps_shared() {
        let mut state = OntologyState::new();
        // module A registers `media` and `audio`
        state
            .install(
                module("A", vec![label("media"), label("audio")], &[]),
            )
            .unwrap();
        // module B shares `media` by re-declaring it qualified, and adds `video`
        let res = state
            .install(
                module("B", vec![label("A:media"), label("video")], &[]),
            )
            .unwrap();
        assert_eq!((res.tags_registered, res.tags_skipped), (1, 1));
        let media_id = state.names["media"];
        assert!(state.installed_modules["B"].installed_tags.contains(&media_id));

        // A re-declaration with another kind fails.
        let mut keyed = label("A:audio");
        keyed.semantics = TagSemantics::Attribute { value_type: ValueType::Text };
        assert!(matches!(
            state.install(module("C", vec![keyed], &[])),
            Err(OntologyError::SharedTagMismatch(_))
        ));

        let removed = state.scrub(&"A".to_string()).unwrap();
        // `audio` was exclusive to A → removed; `media` now claimed by B too → stays.
        assert_eq!(removed, 1);
        assert!(state.names.contains_key("media"));
        assert!(!state.names.contains_key("audio"));
        assert!(state.names.contains_key("video"));
    }

    #[test]
    fn scrub_unknown_module_errors() {
        let mut state = OntologyState::new();
        let err = state.scrub(&"ghost".to_string()).unwrap_err();
        assert!(matches!(err, OntologyError::ModuleNotInstalled(_)));
    }

    #[test]
    fn upgrade_adds_new_tags() {
        let mut state = OntologyState::new();
        state
            .install(module("m", vec![label("a")], &[]))
            .unwrap();
        let upgrade = OntologyModule {
            id: "m".into(),
            version: "0.2.0".into(),
            name: "m".into(),
            tags: vec![label("a"), label("b")],
            implications: vec![("b".into(), "a".into())],
            relations: Vec::new(),
        };
        let res = state.upgrade(upgrade).unwrap();
        assert_eq!(res.tags_registered, 1); // only `b` is new
        assert!(state.names.contains_key("b"));
        assert_eq!(state.dag.edge_count(), 1);
    }

    #[test]
    fn upgrade_unknown_module_errors() {
        let mut state = OntologyState::new();
        let upgrade = module("ghost", vec![label("x")], &[]);
        assert!(matches!(
            state.upgrade(upgrade),
            Err(OntologyError::ModuleNotInstalled(_))
        ));
    }

    // ----- Ontology tree round-trip -----

    use mimisbrunnr_storage::FileBlockDevice;
    use tempfile::TempDir;

    fn fresh_device() -> (TempDir, FileBlockDevice) {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("ontology.bin");
        let dev = FileBlockDevice::open(&path, 1 << 20).unwrap();
        (dir, dev)
    }

    #[test]
    fn ontology_region_round_trip_empty_returns_default() {
        let (_dir, dev) = fresh_device();
        let state = OntologyState::load_from_region(&dev, 0).unwrap();
        assert!(state.tags.is_empty());
        assert!(state.installed_modules.is_empty());
        assert_eq!(state.dag.edge_count(), 0);
    }

    #[test]
    fn ontology_region_round_trip_preserves_state() {
        let (_dir, dev) = fresh_device();
        let mut state = OntologyState::new();
        state
            .install(
                module(
                    "core",
                    vec![
                        label_with_storage("file", compress_only(9)),
                        label("binary"),
                        label("vehicle"),
                    ],
                    &[("binary", "file")],
                ),
            )
            .unwrap();
        state
            .install(
                module("ext", vec![label("media"), label("audio")], &[]),
            )
            .unwrap();

        state.flush_to_region(&dev, 0).unwrap();
        let back = OntologyState::load_from_region(&dev, 0).unwrap();
        assert_eq!(back.tags.len(), state.tags.len());
        assert_eq!(back.dag.edge_count(), state.dag.edge_count());
        assert_eq!(back.installed_modules.len(), state.installed_modules.len());
        // Policy resolution is preserved (validates DAG round-trip).
        let bin = back.names["binary"];
        let resolved = back.resolve_policy(&[bin], &StoragePolicy::default());
        assert_eq!(resolved.compression, Some(CompressionAlgo::Zstd(9)));
        // Module bookkeeping, uids and digests are preserved.
        assert_eq!(back.installed_modules, state.installed_modules);
        assert_eq!(back.uids, state.uids);
        assert_eq!(back.uids[&back.names["file"]], module_tag_uid("core", "file"));
        for (id, def) in &state.tags {
            assert_eq!(&back.tags[id], def);
        }
    }

    #[test]
    fn creating_one_tag_writes_one_record_and_removals_survive_reopen() {
        let (_dir, dev) = fresh_device();
        let mut state = OntologyState::new();
        state
            .install(module("core", vec![label("file"), label("binary")], &[("binary", "file")]))
            .unwrap();
        // Two tags, one rule, one module.
        assert_eq!(state.flush_to_region(&dev, 0).unwrap(), 4);
        assert_eq!(state.flush_to_region(&dev, 0).unwrap(), 0);

        // The first ad-hoc tag also writes the `local` module's record.
        let holiday = state.register_ad_hoc("holiday");
        assert_eq!(holiday, TagId::new(3));
        assert_eq!(state.register_ad_hoc("holiday"), holiday);
        assert_eq!(state.flush_to_region(&dev, 0).unwrap(), 2);

        let mut back = OntologyState::load_from_region(&dev, 0).unwrap();
        assert_eq!(back.names["holiday"], holiday);
        assert_eq!(back.uids[&holiday], state.uids[&holiday]);
        let travel = back.register_ad_hoc("travel");
        assert_eq!(travel, TagId::new(4));
        assert_ne!(back.uids[&travel], back.uids[&holiday]);
        assert_eq!(back.flush_to_region(&dev, 0).unwrap(), 1);

        // Scrubbing the module whites out its tags, its rule and its record.
        back.scrub(&"core".to_string()).unwrap();
        assert_eq!(back.flush_to_region(&dev, 0).unwrap(), 4);
        let reopened = OntologyState::load_from_region(&dev, 0).unwrap();
        assert_eq!(reopened.installed_modules.len(), 1);
        assert_eq!(reopened.installed_modules[LOCAL_MODULE_ID].installed_tags, vec![holiday, travel]);
        assert!(!reopened.names.contains_key("file"));
        assert_eq!(reopened.dag.edge_count(), 0);
    }

    #[test]
    fn only_rule_changes_advance_the_rules_epoch_and_replay_rebuilds_the_state() {
        let mut state = OntologyState::new();
        state.register_ad_hoc("a");
        state.register_ad_hoc("b");
        let changes = state.take_record_changes().unwrap();
        assert_eq!(changes.len(), 3); // two tags and the `local` module
        assert_eq!(state.rules_epoch, 0);
        assert!(state.take_record_changes().unwrap().is_empty());

        state.install(module("m", vec![label("car"), label("vehicle")], &[("car", "vehicle")])).unwrap();
        let install = state.take_record_changes().unwrap();
        assert_eq!(install.len(), 4); // two tags, one rule, one module
        assert_eq!(state.rules_epoch, 1);
        state.register_ad_hoc("c");
        state.take_record_changes().unwrap();
        assert_eq!(state.rules_epoch, 1);

        // Replaying every change onto an empty state rebuilds the same ontology.
        let mut replayed = OntologyState::new();
        for ((record_kind, a, b), record) in changes.into_iter().chain(install) {
            match record {
                Some(record) => replayed.replay_put(record_kind, a, b, record),
                None => replayed.replay_delete(record_kind, a, b),
            }
        }
        replayed.settle().unwrap();
        let (car, vehicle) = (replayed.resolve("car").unwrap(), replayed.resolve("vehicle").unwrap());
        assert_eq!((car, vehicle), (state.resolve("car").unwrap(), state.resolve("vehicle").unwrap()));
        assert!(replayed.dag.is_a(car, vehicle));
        assert_eq!(replayed.uids[&car], state.uids[&car]);
        assert_eq!(replayed.installed_modules["m"], state.installed_modules["m"]);
        // Replayed records are already journaled.
        assert!(replayed.take_record_changes().unwrap().is_empty());
    }

    #[test]
    fn module_and_ad_hoc_tags_share_one_counter_that_never_goes_back() {
        let mut state = OntologyState::new();
        let adhoc = state.register_ad_hoc("adhoc");
        state.install(module("m", vec![label("a"), label("b")], &[])).unwrap();
        let ids: Vec<u32> = ["adhoc", "a", "b"].iter().map(|name| state.names[*name].raw()).collect();
        assert_eq!(ids, [1, 2, 3]);
        assert_eq!(adhoc, TagId::new(1));
        // Removing the newest tags does not lower the counter.
        state.scrub(&"m".to_string()).unwrap();
        assert_eq!(state.register_ad_hoc("later"), TagId::new(4));
        assert!(matches!(
            state.install(module(LOCAL_MODULE_ID, vec![], &[])),
            Err(OntologyError::ModuleAlreadyInstalled(_))
        ));
    }

    #[test]
    fn a_newer_record_version_fails_with_a_defined_error() {
        let (_dir, dev) = fresh_device();
        let mut state = OntologyState::new();
        state.register_ad_hoc("x");
        state.flush_to_region(&dev, 0).unwrap();
        let key = OntologyKey { record_kind: RECORD_KIND_TAG, a: 1, b: 0, snapshot: 0 };
        let mut bytes = state.persisted.as_ref().unwrap().1[&key].clone();
        bytes[1] = 0x02;
        let mut region = Region::open(&dev, 0, BtreeKind::Ontology).unwrap();
        region.append_entries(&dev, 0, &[(key, RunEntry::Value(&bytes))]).unwrap();
        assert!(matches!(
            OntologyState::load_from_region(&dev, 0),
            Err(OntologyError::Record(mimisbrunnr_types::TypesError::RecordVersionTooNew { found: 2, .. }))
        ));
    }

    const FLAVOURS_SOURCE: &str = r#"
[module]
id = "flavours"
version = "1.0.0"
name = "Flavours"

[[tags]]
name = "location"
kind = "attribute"
value_type = "text"
hierarchy = "/"

[[tags]]
name = "title"
kind = "attribute"
value_type = "text"
ngram = 3

[[tags]]
name = "build-state"
kind = "attribute"
value_type = "text"
single = true

[[tags]]
name = "playlist"
kind = "attribute"
value_type = "text"
collection = "ordered"

[[tags]]
name = "project"
kind = "attribute"
value_type = "text"
collection = "grouping"

[[tags]]
name = "top-ten"
kind = "label"
collection = "ranked"
"#;

    #[test]
    fn key_flavours_and_options_round_trip_through_source_and_the_region() {
        let module = OntologyModule::from_toml(FLAVOURS_SOURCE).unwrap();
        assert_eq!(OntologyModule::from_toml(&module.to_toml().unwrap()).unwrap(), module);
        let (_dir, dev) = fresh_device();
        let mut state = OntologyState::new();
        state.install(module).unwrap();
        state.flush_to_region(&dev, 0).unwrap();
        let back = OntologyState::load_from_region(&dev, 0).unwrap();
        let tag = |name: &str| &back.tags[&back.names[name]];
        assert_eq!(tag("location").key_options, KeyOptions { hierarchy_sep: Some('/'), ..KeyOptions::default() });
        assert_eq!(tag("title").key_options.ngram, 3);
        assert!(tag("build-state").key_options.single);
        assert_eq!(tag("playlist").collection, Collection::Ordered);
        assert_eq!(tag("project").collection, Collection::Grouping);
        assert_eq!((tag("top-ten").semantics.clone(), tag("top-ten").collection), (TagSemantics::Label, Collection::Ranked));
        for name in ["location", "title", "build-state", "playlist", "project", "top-ten"] {
            assert_eq!(tag(name), &state.tags[&state.names[name]], "{name} round-trips whole");
        }
    }

    #[test]
    fn key_options_on_labels_mutual_exclusion_and_rules_deriving_single_values_fail() {
        let mut state = OntologyState::new();
        let mut favourite = label("favourite");
        favourite.key_options.single = true;
        let err = state.install(module("labels", vec![favourite], &[])).unwrap_err();
        assert!(matches!(err, OntologyError::KeyOptionOnLabel(name) if name == "favourite"));
        let long_grams = FLAVOURS_SOURCE.replace("ngram = 3", "ngram = 15");
        let err = state.install(OntologyModule::from_toml(&long_grams).unwrap()).unwrap_err();
        assert!(matches!(err, OntologyError::NgramTooLong(name) if name == "title"));

        let mutex = "[module]\nid = \"m\"\nversion = \"1\"\nname = \"m\"\n\n[[relations]]\nfrom = \"active\"\nkind = \"mutually-exclusive\"\nto = \"discontinued\"\n";
        assert!(matches!(OntologyModule::from_toml(mutex), Err(OntologyError::MutuallyExclusive { .. })));

        let deriving = |key: &str, value: &str| {
            let source = format!(
                "{FLAVOURS_SOURCE}\n[[tags]]\nname = \"rebuilt\"\nkind = \"label\"\n\n[[implications]]\nfrom = \"rebuilt\"\nto = {{ key = \"{key}\", value = \"{value}\" }}\n"
            );
            OntologyState::new().install(OntologyModule::from_toml(&source).unwrap()).unwrap_err()
        };
        assert!(matches!(
            deriving("build-state", "stale"),
            OntologyError::RuleDerivesSingleValue { from, key } if from == "rebuilt" && key == "build-state"
        ));
        assert!(matches!(deriving("playlist", "workout"), OntologyError::Unsupported(_)), "TODO(ONTOLOGY6)");
        assert!(state.tags.is_empty() && state.installed_modules.is_empty());
    }

    #[test]
    fn an_upgrade_may_turn_a_key_single_and_nothing_else_about_it() {
        let mut state = OntologyState::new();
        let multi = FLAVOURS_SOURCE.replace("single = true\n", "");
        state.install(OntologyModule::from_toml(&multi).unwrap()).unwrap();
        let build_state = state.names["build-state"];
        assert!(!state.tags[&build_state].key_options.single);
        state.upgrade(OntologyModule::from_toml(FLAVOURS_SOURCE).unwrap()).unwrap();
        assert!(state.tags[&build_state].key_options.single);
        let reflavoured = FLAVOURS_SOURCE.replace("collection = \"ordered\"", "collection = \"ranked\"");
        assert!(state.upgrade(OntologyModule::from_toml(&reflavoured).unwrap()).is_err());
        assert_eq!(state.tags[&state.names["playlist"]].collection, Collection::Ordered);
    }

    #[test]
    fn an_element_constraint_installs_as_a_requires_rule() {
        let source = r#"
[module]
id = "systems.metta.music"
version = "1.0.0"
name = "Music"

[[tags]]
name = "audio"
kind = "label"

[[tags]]
name = "playlist"
kind = "attribute"
collection = "ordered"
element_constraint = "audio"
"#;
        let (_dir, dev) = fresh_device();
        let mut state = OntologyState::new();
        state.install(OntologyModule::from_toml(source).unwrap()).unwrap();
        state.flush_to_region(&dev, 0).unwrap();
        let back = OntologyState::load_from_region(&dev, 0).unwrap();
        let (playlist, audio) = (back.names["playlist"], back.names["audio"]);
        assert_eq!(back.relations, vec![(playlist, TagRelation::Requires, audio)]);
        assert_eq!(back.tags[&playlist].collection, Collection::Ordered);
        assert_eq!(
            back.installed_modules["systems.metta.music"].installed_relations,
            vec![(playlist, TagRelation::Requires, audio)]
        );
    }

    #[test]
    fn an_encryption_policy_fails_to_persist() {
        let (_dir, dev) = fresh_device();
        let mut state = OntologyState::new();
        let policy = StoragePolicy {
            encryption: Some(mimisbrunnr_types::EncryptionMode::Xts),
            ..Default::default()
        };
        state.install(module("x", vec![label_with_storage("secret", policy)], &[])).unwrap();
        assert!(matches!(state.flush_to_region(&dev, 0), Err(OntologyError::EncryptionPolicy(_))));
    }

    #[test]
    fn ontology_region_overwrite_replaces_state() {
        let (_dir, dev) = fresh_device();
        let mut first = OntologyState::new();
        first
            .install(module("a", vec![label("x"), label("y")], &[]))
            .unwrap();
        first.flush_to_region(&dev, 0).unwrap();

        let mut second = OntologyState::new();
        second
            .install(module("b", vec![label("z")], &[]))
            .unwrap();
        second.flush_to_region(&dev, 0).unwrap();

        let back = OntologyState::load_from_region(&dev, 0).unwrap();
        assert!(back.installed_modules.contains_key("b"));
        assert!(!back.installed_modules.contains_key("a"));
        assert!(back.names.contains_key("z"));
        assert!(!back.names.contains_key("x"));
    }

    #[test]
    fn ontology_region_latest_snapshot_wins() {
        let (_dir, dev) = fresh_device();
        let record = |name: &str| {
            TagRecord {
                uid: [1; 16],
                name: name.into(),
                aliases: vec![],
                kind: 0,
                value_type: 0,
                collection: 0,
                hierarchy_sep: 0,
                ngram: 0,
                storage: None,
                provenance: vec![],
                record_field: 0,
                inverse: None,
                flags: 0,
            }
            .encode()
        };
        let (older, newer) = (record("old"), record("new"));
        let key = |snapshot| OntologyKey { record_kind: RECORD_KIND_TAG, a: 1, b: 0, snapshot };
        let mut region = Region::create_in_place(&dev, 0, region_params(), &[]).unwrap();
        region
            .append_entries(&dev, 0, &[(key(0), RunEntry::Value(&older)), (key(3), RunEntry::Value(&newer))])
            .unwrap();

        let back = OntologyState::load_from_region(&dev, 0).unwrap();
        assert_eq!(back.tags[&TagId::new(1)].name, "new");
        assert!(!back.names.contains_key("old"));
    }

    #[test]
    fn ontology_region_kind_mismatch_errors() {
        let (_dir, dev) = fresh_device();
        let params = RegionParams {
            kind: BtreeKind::Subscriptions,
            ..region_params()
        };
        let mut region = Region::create_in_place(&dev, 0, params, &[]).unwrap();
        region
            .append_entries(&dev, 0, &[(0u32, RunEntry::Value(b"not an ontology"))])
            .unwrap();
        let err = OntologyState::load_from_region(&dev, 0).unwrap_err();
        assert!(
            matches!(
                err,
                OntologyError::Storage(mimisbrunnr_storage::StorageError::RegionKindMismatch { expected, actual })
                    if expected == BtreeKind::Ontology as u16 && actual == BtreeKind::Subscriptions as u16
            ),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn a_full_region_surfaces_as_a_storage_error() {
        // An image larger than one region cannot be written.
        let (_dir, dev) = fresh_device();
        let mut state = OntologyState::new();
        let names: Vec<String> = (0..20_000u32)
            .map(|index| format!("tag-with-a-long-name-to-fill-the-region-{index:05}"))
            .collect();
        let labels = names.iter().map(|name| label(name)).collect();
        state.install(module("huge", labels, &[])).unwrap();
        let err = state.flush_to_region(&dev, 0).unwrap_err();
        assert!(
            matches!(err, OntologyError::Storage(mimisbrunnr_storage::StorageError::RegionFull { .. })),
            "unexpected error: {err:?}"
        );
    }

    // ----- Tag relations (mutex / requires / alias) -----

    #[test]
    fn install_records_relations() {
        let mut state = OntologyState::new();
        let m = module_with_relations(
            "core",
            vec![label("usb-c"), label("electronics"), label("laptop"), label("notebook")],
            &[],
            &[
                ("usb-c", TagRelation::Requires, "electronics"),
                ("laptop", TagRelation::Alias, "notebook"),
            ],
        );
        state.install(m).unwrap();
        let usb_c = state.names["usb-c"];
        let electronics = state.names["electronics"];
        let notebook = state.names["notebook"];
        assert_eq!(state.relations, vec![(usb_c, TagRelation::Requires, electronics)]);
        // The alias names its target; the tag declared under it is gone.
        assert_eq!(state.names["laptop"], notebook);
        assert_eq!(state.tags.len(), 3);

        let rec = &state.installed_modules["core"];
        assert_eq!(rec.installed_relations.len(), 1);
        assert_eq!(rec.installed_tags.len(), 3);
    }

    #[test]
    fn install_rejects_implied_by_in_relations() {
        let mut state = OntologyState::new();
        let m = module_with_relations(
            "x",
            vec![label("car"), label("vehicle")],
            &[],
            &[("car", TagRelation::ImpliedBy, "vehicle")],
        );
        let err = state.install(m).unwrap_err();
        assert!(matches!(err, OntologyError::ModuleParse(_)));
        // Rolled back — no tags installed either.
        assert!(state.tags.is_empty());
    }

    #[test]
    fn install_relation_unknown_tag_errors() {
        let mut state = OntologyState::new();
        let m = module_with_relations(
            "x",
            vec![label("a")],
            &[],
            &[("a", TagRelation::Requires, "ghost")],
        );
        let err = state.install(m).unwrap_err();
        assert!(matches!(err, OntologyError::UnknownTag(_)));
        assert!(state.tags.is_empty());
    }

    #[test]
    fn ontology_region_round_trip_preserves_relations() {
        let (_dir, dev) = fresh_device();
        let mut state = OntologyState::new();
        state
            .install(
                module_with_relations(
                    "core",
                    vec![label("active"), label("discontinued"), label("laptop"), label("notebook")],
                    &[],
                    &[
                        ("active", TagRelation::Requires, "discontinued"),
                        ("laptop", TagRelation::Alias, "notebook"),
                    ],
                ),
            )
            .unwrap();

        state.flush_to_region(&dev, 0).unwrap();
        let back = OntologyState::load_from_region(&dev, 0).unwrap();
        let active = back.names["active"];
        let discontinued = back.names["discontinued"];
        let notebook = back.names["notebook"];
        assert_eq!(back.relations, vec![(active, TagRelation::Requires, discontinued)]);
        assert_eq!(back.names["laptop"], notebook);
        assert_eq!(back.aliases, state.aliases);
        assert_eq!(back.installed_modules["core"].installed_relations.len(), 1);
    }

    #[test]
    fn scrub_removes_exclusive_relations_keeps_shared() {
        let mut state = OntologyState::new();
        state
            .install(
                module_with_relations(
                    "A",
                    vec![label("a"), label("b"), label("c")],
                    &[],
                    &[
                        ("a", TagRelation::Requires, "b"),
                        ("a", TagRelation::Requires, "c"),
                    ],
                ),
            )
            .unwrap();
        // Pretend module B was installed with the (a, Requires, b) relation too.
        let a = state.names["a"];
        let b = state.names["b"];
        let b_record = ModuleRecord {
            id: "B".into(),
            version: "0.1.0".into(),
            name: "B".into(),
            digest: [0; 32],
            installed_tags: vec![],
            installed_implications: vec![],
            installed_relations: vec![(a, TagRelation::Requires, b)],
        };
        state.installed_modules.insert("B".into(), b_record);

        state.scrub(&"A".to_string()).unwrap();
        // (a, Requires, b) is shared → kept; (a, Requires, c) was exclusive → gone.
        assert_eq!(state.relations.len(), 1);
        assert_eq!(state.relations[0], (a, TagRelation::Requires, b));
    }
}
