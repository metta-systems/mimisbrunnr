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
    BlockDevice, BtreeKind,
    region::{Placer, Region, RegionParams, RunEntry, entries_blocks},
};
use mimisbrunnr_types::{
    ChunkParams, Collection, CompressionAlgo, KeyOptions, ModuleId, StoragePolicy, TagDefinition,
    PredicateOptions, RecordField, SystemLabel, TagId, TagSemantics, TagUid, Value, ValueType,
};

use crate::{
    compiled::CompiledModule,
    error::{BlockedChange, OntologyError, StorageAxis},
    implication_dag::ImplicationDag,
    materializer::Materializer,
    value_rules::{GRANULARITY_HOUR, GRANULARITY_POW2_BASE, Term, ValueRule},
    module::{AmbiguousName, InstallResult, OntologyModule},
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
/// tags, implications and other rules this module added. Persisted as the
/// module's record plus the provenance of its tag and rule records.
#[derive(Debug, Clone, PartialEq)]
pub struct ModuleRecord {
    pub id: ModuleId,
    pub version: String,
    pub name: String,
    /// BLAKE3 of the compiled module (ONTOLOGY-DESIGN§1).
    pub digest: [u8; 32],
    /// The applications that installed it; it stays while any remain.
    pub installers: Vec<String>,
    /// A core module cannot be removed.
    pub core: bool,
    /// `(module_id, version_req)` the module depends on.
    pub requires: Vec<(String, String)>,
    /// Tags this module *registered* (not pre-existing, not shared with
    /// another module at the time of install).
    pub installed_tags: Vec<TagId>,
    /// Implications this module added at install time.
    pub installed_implications: Vec<(TagId, TagId)>,
    /// The rules beyond tag-to-tag `Implies`, and the constraints, this module declares.
    pub installed_value_rules: Vec<ValueRule>,
}

/// What removing a module does to the tags it declared (ONTOLOGY-DESIGN "Removal and scrub
/// policies").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ScrubPolicy {
    /// Tags no other module declares stay, on objects too, as orphans.
    #[default]
    Preserve,
    /// Tags no other module declares go from every object and the ontology.
    RemoveUnique,
    /// Every tag the module declares goes from every object and the ontology.
    Purge,
}

/// Identity of a rule record, independent of its rule id.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum RuleIdentity {
    Implies(TagId, TagId),
    /// Any other rule or constraint, by its record params' encoding.
    Value(Vec<u8>),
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
    /// Rules beyond tag-to-tag `Implies`: `Implies` into a value, `ValueImplies`, `Bucket`,
    /// and the `Requires` constraints.
    pub value_rules: Vec<ValueRule>,
    pub installed_modules: HashMap<ModuleId, ModuleRecord>,
    /// The uid of every tag.
    pub uids: HashMap<TagId, TagUid>,
    /// The tag of every uid.
    pub tags_by_uid: HashMap<TagUid, TagId>,
    /// Bare names (canonical or alias) several tags carry, with those tags;
    /// they resolve only qualified (ONTOLOGY-DESIGN "Names").
    pub ambiguous: BTreeMap<String, Vec<TagId>>,
    /// The names, bare and qualified, that are a predicate's inverse: they read its edges
    /// backwards.
    pub inverse_names: BTreeSet<String>,
    /// Alias name → the tag it names; stored in that tag's record.
    pub aliases: BTreeMap<String, TagId>,
    /// The next `TagId` to allocate; ids are never reused: the `Tag` counter of the root list
    /// head (ENGINE-DESIGN§1.2), 0 standing for the first id, 1.
    pub next_tag_id: u32,
    /// The next rule id to allocate, as [`Self::next_tag_id`]: the `Rule` counter.
    pub next_rule_id: u64,
    /// Rule id of every rule record.
    rule_ids: BTreeMap<RuleIdentity, u64>,
    /// Region offset and record images as last flushed or loaded.
    persisted: Option<(u64, BTreeMap<OntologyKey, Vec<u8>>)>,
    /// Record images the region and journal already hold, by
    /// `(record_kind, a, b)`.
    journaled: BTreeMap<(u8, u64, u64), Vec<u8>>,
    /// Journal records applied by replay since the state was last rebuilt.
    replay_pending: bool,
    /// Advances whenever the rules or constraints change (an install or removal that
    /// carries rules, a replay); derived state keyed on the rules is rebuilt only then
    /// (ONTOLOGY-DESIGN§1, "Updates").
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

    /// Compile `module` and install it for [`DEFAULT_INSTALLER`].
    pub fn install(&mut self, module: OntologyModule) -> Result<InstallResult, OntologyError> {
        self.install_compiled(module.compile()?, DEFAULT_INSTALLER)
    }

    /// Install a compiled module for `installer` into an ontology no object carries a tag
    /// of: [`Self::install_compiled_carrying`] with nothing carried.
    pub fn install_compiled(&mut self, compiled: CompiledModule, installer: &str) -> Result<InstallResult, OntologyError> {
        self.install_compiled_carrying(compiled, installer, &BTreeSet::new())
    }

    /// Install a compiled module for `installer` (ONTOLOGY-DESIGN "Install"), all or
    /// nothing: on any failure the ontology is left as it was. An installed module of the
    /// same version gains the installer and nothing else; another version is an upgrade
    /// ([`Self::upgrade_compiled`]), `carried` the tags of [`Self::upgrade_removals`] that
    /// objects carry.
    pub fn install_compiled_carrying(
        &mut self,
        compiled: CompiledModule,
        installer: &str,
        carried: &BTreeSet<TagId>,
    ) -> Result<InstallResult, OntologyError> {
        self.reporting_ambiguity(|state| state.install_or_upgrade(compiled, installer, carried))
    }

    fn install_or_upgrade(
        &mut self,
        compiled: CompiledModule,
        installer: &str,
        carried: &BTreeSet<TagId>,
    ) -> Result<InstallResult, OntologyError> {
        let module_id = compiled.module.id.clone();
        if module_id == LOCAL_MODULE_ID {
            return Err(OntologyError::ModuleAlreadyInstalled(module_id));
        }
        if let Some(record) = self.installed_modules.get_mut(&module_id) {
            if record.version != compiled.module.module_version {
                return self.upgrade_compiled(compiled, installer, carried);
            }
            if !record.installers.iter().any(|known| known == installer) {
                record.installers.push(installer.to_owned());
            }
            return Ok(InstallResult {
                tags_registered: 0,
                tags_skipped: compiled.tags.len(),
                implications_added: 0,
                module_id,
                module_name: compiled.module.name,
                violations: Vec::new(),
                names_made_ambiguous: Vec::new(),
            });
        }
        let backup = self.clone();
        let result = self.install_records(&compiled, vec![installer.to_owned()]);
        if result.is_err() {
            *self = backup;
        }
        result
    }

    /// Whether every module `module_id` requires is installed at a version its requirement
    /// admits (ONTOLOGY-DESIGN "Install" step 2).
    fn check_requires(&self, module_id: &str, requires: &[(String, String)]) -> Result<(), OntologyError> {
        for (dependency, requirement) in requires {
            let installed = self.installed_modules.get(dependency).map(|record| record.version.clone());
            let met = match &installed {
                Some(version) => version_admits(requirement, version)?,
                None => false,
            };
            if !met {
                return Err(OntologyError::DependencyUnmet {
                    module: module_id.to_owned(),
                    dependency: dependency.clone(),
                    requirement: requirement.clone(),
                    installed,
                });
            }
        }
        Ok(())
    }

    /// Whether every installed module requiring `module_id` admits `version` of it.
    fn check_dependents(&self, module_id: &str, version: &str) -> Result<(), OntologyError> {
        for (dependent, record) in &self.installed_modules {
            for (dependency, requirement) in &record.requires {
                if dependency == module_id && !version_admits(requirement, version)? {
                    return Err(OntologyError::DependencyUnmet {
                        module: dependent.clone(),
                        dependency: dependency.clone(),
                        requirement: requirement.clone(),
                        installed: Some(version.to_owned()),
                    });
                }
            }
        }
        Ok(())
    }

    /// Steps 1–5 of ONTOLOGY-DESIGN "Install" for a module not installed; the engine posts
    /// what the new rules derive and reports what new constraints find violated.
    fn install_records(&mut self, compiled: &CompiledModule, installers: Vec<String>) -> Result<InstallResult, OntologyError> {
        let module = &compiled.module;
        let module_id = module.id.clone();
        self.check_requires(&module_id, &module.requires)?;
        let declared: Vec<TagDefinition> =
            compiled.tags.iter().map(|record| tag_definition(TagId::new(0), record)).collect::<Result<_, _>>()?;
        if let Some(def) = declared
            .iter()
            .find(|def| !matches!(def.semantics, TagSemantics::Attribute { .. }) && def.key_options != KeyOptions::default())
        {
            return Err(OntologyError::KeyOptionOnLabel(def.name.clone()));
        }
        if let Some(def) = declared.iter().find(
            |def| matches!(&def.semantics, TagSemantics::Predicate(options) if options.symmetric && options.inverse.is_some()),
        ) {
            return Err(OntologyError::SymmetricWithInverse(def.name.clone()));
        }
        if let Some(def) = declared.iter().find(|def| matches!(def.semantics, TagSemantics::RecordField(_) | TagSemantics::System(_)))
            && module.digest != core_module()?.module.digest
        {
            return Err(OntologyError::ReservedTag(def.name.clone()));
        }
        // A gram is held whole in the dictionary's 14 exact bytes (INDEX-DESIGN§4.1).
        if let Some(def) = declared.iter().find(|def| def.key_options.ngram > 14) {
            return Err(OntologyError::NgramTooLong(def.name.clone()));
        }

        let mut tags_registered = 0usize;
        let mut tags_skipped = 0usize;
        let mut module_tags: Vec<TagId> = Vec::new();

        // Step 1–2: register tags. A tag whose uid is this module's own is found again by
        // its uid on reinstall or upgrade, or created; any other uid re-declares an
        // installed tag to share it, and must match its declaration.
        for (record, def) in compiled.tags.iter().zip(declared) {
            let uid = TagUid(record.uid);
            let own = uid == module_tag_uid(&module_id, &record.name);
            let id = match self.tags_by_uid.get(&uid).copied() {
                Some(existing) => {
                    if !own && !same_kind(&self.tags[&existing], &def) {
                        return Err(OntologyError::SharedTagMismatch(self.qualified_name(existing)));
                    }
                    tags_skipped += 1;
                    existing
                }
                None if own => {
                    let id = self.allocate_tag_id();
                    self.dag.add_tag(id);
                    self.uids.insert(id, uid);
                    self.tags_by_uid.insert(uid, id);
                    self.tags.insert(id, TagDefinition { id, ..def });
                    tags_registered += 1;
                    id
                }
                None => return Err(OntologyError::UnknownTagUid(record.uid)),
            };
            for alias in &record.aliases {
                self.aliases.insert(alias.clone(), id);
            }
            if !module_tags.contains(&id) {
                module_tags.push(id);
            }
        }

        // Step 3: rules and constraints, their tags mapped from uids.
        let tag_of = |state: &Self, uid: &Uid| state.tags_by_uid.get(&TagUid(*uid)).copied().ok_or(OntologyError::UnknownTagUid(*uid));
        let mut module_implications: Vec<(TagId, TagId)> = Vec::new();
        let mut module_value_rules: Vec<ValueRule> = Vec::new();
        for rule in &compiled.rules {
            match &rule.params {
                RuleParams::Implies { from, to: Target::Tag(to) } => {
                    let (from, to) = (tag_of(self, from)?, tag_of(self, to)?);
                    self.dag.add_implication(from, to)?;
                    module_implications.push((from, to));
                    // Also record on the TagDefinition for symmetry with SPECIFICATION-DESIGN§3.1.
                    if let Some(def) = self.tags.get_mut(&from)
                        && !def.implies.contains(&to)
                    {
                        def.implies.push(to);
                    }
                }
                RuleParams::Implies { from, to: Target::Value(key, value) } => {
                    let (from, key) = (tag_of(self, from)?, tag_of(self, key)?);
                    let value = self.derived_value(from, key, value)?;
                    module_value_rules.push(ValueRule::ImpliesValue { from, key, value });
                }
                RuleParams::ValueImplies { key, value, to } => {
                    let key = tag_of(self, key)?;
                    let value = self.input_value(key, value)?;
                    let to = match to {
                        Target::Tag(tag) => Term::Tag(tag_of(self, tag)?),
                        Target::Value(out_key, out_value) => {
                            let out_key = tag_of(self, out_key)?;
                            Term::Value(out_key, self.derived_value(key, out_key, out_value)?)
                        }
                    };
                    module_value_rules.push(ValueRule::ValueImplies { key, value, to });
                }
                RuleParams::Bucket { key, out_key, granularity } => {
                    let (key, out_key) = (tag_of(self, key)?, tag_of(self, out_key)?);
                    module_value_rules.push(self.bucket_rule(key, out_key, *granularity)?);
                }
                RuleParams::Requires { tag, needs } => {
                    let (tag, needs) = (self.constraint_side(tag, tag_of)?, self.constraint_side(needs, tag_of)?);
                    module_value_rules.push(ValueRule::Requires { tag, needs });
                }
                RuleParams::RelationTarget { predicate, needs } => {
                    let predicate = tag_of(self, predicate)?;
                    if !self.is_predicate(predicate) {
                        return Err(OntologyError::NotAPredicate(self.qualified_name(predicate)));
                    }
                    let needs = self.constraint_side(needs, tag_of)?;
                    module_value_rules.push(ValueRule::RelationTarget { predicate, needs });
                }
            }
        }
        for rule in &module_value_rules {
            if !self.value_rules.contains(rule) {
                self.value_rules.push(rule.clone());
            }
        }
        if !compiled.rules.is_empty() {
            self.rules_epoch += 1;
        }
        // A `Bucket` reads only direct values: no key is both a bucket's input and another's output.
        for rule in &self.value_rules {
            if let ValueRule::Bucket { key, .. } = rule
                && self.value_rules.iter().any(|other| matches!(other, ValueRule::Bucket { out_key, .. } if out_key == key))
            {
                return Err(OntologyError::BucketOfBucket(self.qualified_name(*key)));
            }
        }

        // Step 4: static invariant — every storage axis must form a chain
        // among its declaring tags.
        self.check_axis_invariant()?;

        // Step 5: the module's record; its tags and rules carry it in their provenance.
        let implications_added = module_implications.len();
        self.installed_modules.insert(module_id.clone(), ModuleRecord {
            id: module_id.clone(),
            version: module.module_version.clone(),
            name: module.name.clone(),
            digest: module.digest,
            installers,
            core: module.core,
            requires: module.requires.clone(),
            installed_tags: module_tags,
            installed_implications: module_implications,
            installed_value_rules: module_value_rules,
        });
        self.rebuild_names();

        Ok(InstallResult {
            tags_registered,
            tags_skipped,
            implications_added,
            module_id,
            module_name: module.name.clone(),
            violations: Vec::new(),
            names_made_ambiguous: Vec::new(),
        })
    }

    /// Compile `module` and upgrade its installed version to it, in an ontology no object
    /// carries a tag of.
    pub fn upgrade(&mut self, new: OntologyModule) -> Result<InstallResult, OntologyError> {
        if !self.installed_modules.contains_key(&new.id) {
            return Err(OntologyError::ModuleNotInstalled(new.id));
        }
        self.upgrade_compiled(new.compile()?, DEFAULT_INSTALLER, &BTreeSet::new())
    }

    /// The tags an upgrade to `compiled` would remove from the ontology: the installed
    /// module's tags `compiled` no longer declares and no other module declares. Empty
    /// when the module is not installed.
    pub fn upgrade_removals(&self, compiled: &CompiledModule) -> Vec<TagId> {
        let Some(prev) = self.installed_modules.get(&compiled.module.id) else { return Vec::new() };
        let kept: BTreeSet<Uid> = compiled.tags.iter().map(|record| record.uid).collect();
        let elsewhere: BTreeSet<TagId> = self
            .installed_modules
            .iter()
            .filter(|(id, _)| **id != compiled.module.id)
            .flat_map(|(_, record)| record.installed_tags.iter().copied())
            .collect();
        prev.installed_tags
            .iter()
            .copied()
            .filter(|tag| self.uids.get(tag).is_some_and(|uid| !kept.contains(&uid.0)) && !elsewhere.contains(tag))
            .collect()
    }

    /// The changes of an upgrade to `compiled` that cannot apply without migrating objects
    /// (ONTOLOGY-DESIGN "Upgrade"): removing a tag `carried` holds, and changing a kept
    /// tag's kind, value type, collection flavour or key options other than `single`.
    // TODO(ONTOLOGY8): object counts, migration plans and `--force`.
    fn blocked_changes(&self, compiled: &CompiledModule, carried: &BTreeSet<TagId>) -> Result<Vec<BlockedChange>, OntologyError> {
        let mut blocked: Vec<BlockedChange> = self
            .upgrade_removals(compiled)
            .into_iter()
            .filter(|tag| carried.contains(tag))
            .map(|tag| BlockedChange::RemovesCarriedTag { tag: self.qualified_name(tag) })
            .collect();
        for record in &compiled.tags {
            let Some(&existing_id) = self.tags_by_uid.get(&TagUid(record.uid)) else { continue };
            let declared = tag_definition(existing_id, record)?;
            let existing = &self.tags[&existing_id];
            let tag = self.qualified_name(existing_id);
            if existing.semantics != declared.semantics {
                blocked.push(BlockedChange::ChangesTag { tag, what: "kind or value type" });
            } else if existing.collection != declared.collection {
                blocked.push(BlockedChange::ChangesTag { tag, what: "collection flavour" });
            } else if (KeyOptions { single: existing.key_options.single, ..declared.key_options }) != existing.key_options {
                blocked.push(BlockedChange::ChangesTag { tag, what: "key options" });
            }
        }
        Ok(blocked)
    }

    /// The installed keys `compiled` declares single-valued that are not single yet.
    pub fn keys_turning_single(&self, compiled: &CompiledModule) -> Vec<TagId> {
        compiled
            .tags
            .iter()
            .filter(|record| record.flags & TAG_FLAG_SINGLE != 0)
            .filter_map(|record| self.tags_by_uid.get(&TagUid(record.uid)).copied())
            .filter(|key| !self.tags[key].key_options.single)
            .collect()
    }

    /// Upgrade an installed module to `compiled` by the diff of their tags by uid
    /// (ONTOLOGY-DESIGN "Upgrade"), adding `installer` to its installers: additions are
    /// applied, removed tags no object carries go, the module's rules and constraints become
    /// the new ones. A blocked change fails the whole upgrade with one report naming every
    /// blocked change, the ontology unchanged; `carried` are the tags of
    /// [`Self::upgrade_removals`] objects carry. A key may turn single (the caller checks no
    /// object holds several of its values). The engine reworks the postings of added and
    /// removed rules.
    pub fn upgrade_compiled(
        &mut self,
        compiled: CompiledModule,
        installer: &str,
        carried: &BTreeSet<TagId>,
    ) -> Result<InstallResult, OntologyError> {
        self.upgrade_with(compiled, installer, Some(carried))
    }

    /// [`Self::upgrade_compiled`] with its blocked changes applied (`--force`, ONTOLOGY-DESIGN
    /// "Upgrade"): carried tags go, and each kept tag the module declares takes its new
    /// declaration. The engine moves the objects' assertions first.
    pub fn upgrade_compiled_forced(&mut self, compiled: CompiledModule, installer: &str) -> Result<InstallResult, OntologyError> {
        self.upgrade_with(compiled, installer, None)
    }

    /// The module's own tags `compiled` keeps with another kind, value type, collection
    /// flavour, `hierarchy` or `ngram`, with their new declarations.
    pub fn changed_declarations(&self, compiled: &CompiledModule) -> Result<Vec<(TagId, TagDefinition)>, OntologyError> {
        let mut changed = Vec::new();
        for record in &compiled.tags {
            let Some(&existing_id) = self.tags_by_uid.get(&TagUid(record.uid)) else { continue };
            if TagUid(record.uid) != module_tag_uid(&compiled.module.id, &record.name) {
                continue;
            }
            let existing = &self.tags[&existing_id];
            let mut declared = tag_definition(existing_id, record)?;
            declared.key_options.single = existing.key_options.single;
            if declared.semantics != existing.semantics
                || declared.collection != existing.collection
                || declared.key_options != existing.key_options
            {
                declared.implies = existing.implies.clone();
                changed.push((existing_id, declared));
            }
        }
        Ok(changed)
    }

    /// An upgrade: checked against `carried` when given, forced when not.
    fn upgrade_with(&mut self, compiled: CompiledModule, installer: &str, carried: Option<&BTreeSet<TagId>>) -> Result<InstallResult, OntologyError> {
        self.reporting_ambiguity(|state| state.upgrade_records(compiled, installer, carried))
    }

    /// Run `change`, then report on its result the bare names that resolved before it and
    /// are ambiguous after (ONTOLOGY-DESIGN "Install" step 8).
    fn reporting_ambiguity(
        &mut self,
        change: impl FnOnce(&mut Self) -> Result<InstallResult, OntologyError>,
    ) -> Result<InstallResult, OntologyError> {
        // Qualified names never turn ambiguous, so only bare ones can show up below.
        let resolved_before: Vec<String> = self.names.keys().cloned().collect();
        let mut result = change(self)?;
        result.names_made_ambiguous = resolved_before
            .into_iter()
            .filter_map(|name| match self.resolve(&name) {
                Err(OntologyError::AmbiguousName { name, candidates }) => Some(AmbiguousName { name, candidates }),
                _ => None,
            })
            .collect();
        Ok(result)
    }

    fn upgrade_records(&mut self, compiled: CompiledModule, installer: &str, carried: Option<&BTreeSet<TagId>>) -> Result<InstallResult, OntologyError> {
        let module_id = compiled.module.id.clone();
        if !self.installed_modules.contains_key(&module_id) {
            return Err(OntologyError::ModuleNotInstalled(module_id));
        }
        self.check_dependents(&module_id, &compiled.module.module_version)?;
        let changed = match carried {
            Some(carried) => {
                let blocked = self.blocked_changes(&compiled, carried)?;
                if !blocked.is_empty() {
                    return Err(OntologyError::UpgradeBlocked(blocked));
                }
                Vec::new()
            }
            None => self.changed_declarations(&compiled)?,
        };
        let removals = self.upgrade_removals(&compiled);
        let single_changes: Vec<(TagId, bool)> = compiled
            .tags
            .iter()
            .filter_map(|record| {
                let existing = *self.tags_by_uid.get(&TagUid(record.uid))?;
                let single = record.flags & TAG_FLAG_SINGLE != 0;
                (self.tags[&existing].key_options.single != single).then_some((existing, single))
            })
            .collect();

        let backup = self.clone();
        for (tag, declared) in changed {
            self.tags.insert(tag, declared);
        }
        let result = self.apply_upgrade(&compiled, installer, &removals);
        match result {
            Ok(result) => {
                for (tag, single) in single_changes {
                    if let Some(def) = self.tags.get_mut(&tag) {
                        def.key_options.single = single;
                    }
                }
                Ok(result)
            }
            Err(error) => {
                *self = backup;
                Err(error)
            }
        }
    }

    /// Replace the installed module's record by `compiled`'s: its rules and constraints
    /// no other module declares go, `removals` go, then `compiled` installs over the tags
    /// it keeps.
    fn apply_upgrade(&mut self, compiled: &CompiledModule, installer: &str, removals: &[TagId]) -> Result<InstallResult, OntologyError> {
        let module_id = &compiled.module.id;
        let prev = self.installed_modules.remove(module_id).expect("checked by the caller");
        self.drop_unshared_rules(&prev);
        for &tag in removals {
            self.remove_tag(tag);
        }
        let mut installers = prev.installers.clone();
        if !installers.iter().any(|known| known == installer) {
            installers.push(installer.to_owned());
        }
        let mut result = self.install_records(compiled, installers)?;
        result.tags_skipped = result.tags_skipped.saturating_sub(removals.len());
        Ok(result)
    }

    /// Drop the rules and constraints of `record` that no installed module's record also
    /// holds.
    fn drop_unshared_rules(&mut self, record: &ModuleRecord) {
        let shared_imps: BTreeSet<(TagId, TagId)> =
            self.installed_modules.values().flat_map(|other| other.installed_implications.iter().copied()).collect();
        for &(from, to) in &record.installed_implications {
            if !shared_imps.contains(&(from, to)) {
                self.dag.remove_implication(from, to);
                if let Some(def) = self.tags.get_mut(&from) {
                    def.implies.retain(|t| *t != to);
                }
            }
        }
        self.drop_unshared_value_rules(record);
        self.advance_epoch_if_rules(record);
    }

    /// Advance `rules_epoch` when `record`, a module leaving, carried rules.
    fn advance_epoch_if_rules(&mut self, record: &ModuleRecord) {
        if !record.installed_implications.is_empty() || !record.installed_value_rules.is_empty() {
            self.rules_epoch += 1;
        }
    }

    /// Drop the rules over attribute values of `record` that no installed module's record
    /// also holds.
    fn drop_unshared_value_rules(&mut self, record: &ModuleRecord) {
        let shared: Vec<ValueRule> =
            self.installed_modules.values().flat_map(|other| other.installed_value_rules.iter().cloned()).collect();
        self.value_rules.retain(|rule| !record.installed_value_rules.contains(rule) || shared.contains(rule));
    }

    /// Take `tag` out of the ontology: its definition, uid, aliases and rules.
    fn remove_tag(&mut self, tag: TagId) {
        self.tags.remove(&tag);
        if let Some(uid) = self.uids.remove(&tag) {
            self.tags_by_uid.remove(&uid);
        }
        self.aliases.retain(|_, target| *target != tag);
        self.value_rules.retain(|rule| !rule_mentions(rule, tag));
        self.dag.remove_tag(tag);
        self.rebuild_names();
    }

    /// Remove a module under scrub policy `policy` (ONTOLOGY-DESIGN "Removal and scrub
    /// policies"): rules and constraints no other module declares go under every policy;
    /// under `Preserve` the tags no other module declares stay as orphans, under
    /// `RemoveUnique` they go, under `Purge` every tag the module declares goes. Returns
    /// the tags removed from the ontology, for the engine to take off every object.
    pub fn scrub(&mut self, module_id: &ModuleId, policy: ScrubPolicy) -> Result<Vec<TagId>, OntologyError> {
        if self.installed_modules.get(module_id).is_some_and(|record| record.core) {
            return Err(OntologyError::CoreModule(module_id.clone()));
        }
        let dependents: Vec<ModuleId> = self
            .installed_modules
            .iter()
            .filter(|(_, record)| record.requires.iter().any(|(dependency, _)| dependency == module_id))
            .map(|(dependent, _)| dependent.clone())
            .collect();
        if !dependents.is_empty() {
            return Err(OntologyError::RequiredBy { module: module_id.clone(), dependents });
        }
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

        // Drop rules and constraints no longer claimed by any installed module.
        self.drop_unshared_value_rules(&record);
        self.advance_epoch_if_rules(&record);

        let removed: Vec<TagId> = match policy {
            ScrubPolicy::Preserve => Vec::new(),
            ScrubPolicy::RemoveUnique => record.installed_tags.iter().copied().filter(|tag| !shared_tags.contains(tag)).collect(),
            ScrubPolicy::Purge => record.installed_tags.clone(),
        };
        for &tag in &removed {
            for other in self.installed_modules.values_mut() {
                other.installed_tags.retain(|kept| *kept != tag);
            }
            self.remove_tag(tag);
        }
        self.rebuild_names();
        Ok(removed)
    }

    /// The tags no installed module declares: orphans a `Preserve` removal left.
    pub fn orphans(&self) -> Vec<TagId> {
        let declared: BTreeSet<TagId> = self.installed_modules.values().flat_map(|module| module.installed_tags.iter().copied()).collect();
        let mut orphans: Vec<TagId> = self.tags.keys().copied().filter(|tag| !declared.contains(tag)).collect();
        orphans.sort();
        orphans
    }

    /// Add installed module `module_id` to the provenance of orphan `tag`: the module now
    /// declares it, and removing the module treats it as the module's own.
    pub fn adopt(&mut self, tag: TagId, module_id: &ModuleId) -> Result<(), OntologyError> {
        if !self.orphans().contains(&tag) {
            return Err(OntologyError::NotAnOrphan(self.qualified_name(tag)));
        }
        let module = self.installed_modules.get_mut(module_id).ok_or_else(|| OntologyError::ModuleNotInstalled(module_id.clone()))?;
        module.installed_tags.push(tag);
        self.rebuild_names();
        Ok(())
    }

    /// Remove every orphan from the ontology; returns them, for the engine to take off
    /// every object.
    pub fn scrub_orphans(&mut self) -> Vec<TagId> {
        let orphans = self.orphans();
        for &tag in &orphans {
            self.remove_tag(tag);
        }
        if !orphans.is_empty() {
            self.rules_epoch += 1;
        }
        orphans
    }

    /// The tag `name` names: a qualified name `module:name`, or a bare name
    /// or alias that only one tag carries (ONTOLOGY-DESIGN "Names").
    /// Resolve `name` to a relation predicate and whether it reads the edges backwards (an
    /// inverse name).
    pub fn resolve_relation(&self, name: &str) -> Result<(TagId, bool), OntologyError> {
        let tag = self.resolve(name)?;
        if !self.is_predicate(tag) {
            return Err(OntologyError::NotAPredicate(self.qualified_name(tag)));
        }
        Ok((tag, self.inverse_names.contains(name)))
    }

    /// Whether `tag` is a relation predicate.
    pub fn is_predicate(&self, tag: TagId) -> bool {
        matches!(self.tags.get(&tag).map(|def| &def.semantics), Some(TagSemantics::Predicate(_)))
    }

    /// The options of predicate `tag`, if it is one.
    pub fn predicate(&self, tag: TagId) -> Option<&PredicateOptions> {
        match self.tags.get(&tag).map(|def| &def.semantics) {
            Some(TagSemantics::Predicate(options)) => Some(options),
            _ => None,
        }
    }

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

    /// `value` as a value of attribute key `key`: a source text parsed as the key's type, or
    /// a value of that type already; `None` when it is neither or `key` is a label.
    fn typed_value(&self, key: TagId, value: &Value) -> Option<Value> {
        let TagSemantics::Attribute { value_type } = self.tags.get(&key)?.semantics else { return None };
        match (value_type, value) {
            (ValueType::Text, Value::Text(_))
            | (ValueType::Int, Value::Int(_))
            | (ValueType::Float, Value::Float(_))
            | (ValueType::Timestamp, Value::Timestamp(_))
            | (ValueType::Blob, Value::Blob(_)) => Some(value.clone()),
            (ValueType::Int, Value::Text(text)) => text.parse().ok().map(Value::Int),
            (ValueType::Timestamp, Value::Text(text)) => text.parse().ok().map(Value::Timestamp),
            (ValueType::Float, Value::Text(text)) => text.parse().ok().map(Value::Float),
            (ValueType::Blob, Value::Text(text)) => Some(Value::Blob(text.as_bytes().to_vec())),
            _ => None,
        }
    }

    /// The value a rule from `from` derives on `key`: not of a single-valued key (it could
    /// contradict the value set directly), and of the key's type.
    fn derived_value(&self, from: TagId, key: TagId, value: &Value) -> Result<Value, OntologyError> {
        let (from_name, key_name) = (self.qualified_name(from), self.qualified_name(key));
        if self.tags.get(&key).is_some_and(|def| def.key_options.single) {
            return Err(OntologyError::RuleDerivesSingleValue { from: from_name, key: key_name });
        }
        self.typed_value(key, value).ok_or_else(|| OntologyError::RuleValueType { key: key_name, value: value.to_string() })
    }

    /// A constraint side: a tag, or a value of an attribute key in its type.
    fn constraint_side(
        &self,
        target: &Target<Uid>,
        tag_of: impl Fn(&Self, &Uid) -> Result<TagId, OntologyError>,
    ) -> Result<Term, OntologyError> {
        Ok(match target {
            Target::Tag(tag) => Term::Tag(tag_of(self, tag)?),
            Target::Value(key, value) => {
                let key = tag_of(self, key)?;
                Term::Value(key, self.input_value(key, value)?)
            }
        })
    }

    /// The value a `ValueImplies` reads on `key`, of the key's type.
    fn input_value(&self, key: TagId, value: &Value) -> Result<Value, OntologyError> {
        self.typed_value(key, value).ok_or_else(|| OntologyError::RuleInput { key: self.qualified_name(key), value: value.to_string() })
    }

    /// A `Bucket` from `key` to `out_key`: a timestamp key by calendar unit into a text key,
    /// or an integer key by power-of-two class into an integer key; the output key not single.
    fn bucket_rule(&self, key: TagId, out_key: TagId, granularity: u64) -> Result<ValueRule, OntologyError> {
        let bad = |reason| OntologyError::BadBucket { key: self.qualified_name(key), reason };
        let value_type = |tag: TagId| match self.tags.get(&tag).map(|def| &def.semantics) {
            Some(TagSemantics::Attribute { value_type }) => Some(*value_type),
            _ => None,
        };
        // The input may also be a record field; the output is an attribute key.
        let input_type = match self.tags.get(&key).map(|def| &def.semantics) {
            Some(TagSemantics::RecordField(field)) => Some(field.value_type()),
            _ => value_type(key),
        };
        match (input_type, value_type(out_key)) {
            (Some(ValueType::Timestamp), Some(ValueType::Text)) if granularity <= GRANULARITY_HOUR => {}
            (Some(ValueType::Int), Some(ValueType::Int))
                if (GRANULARITY_POW2_BASE..GRANULARITY_POW2_BASE + 63).contains(&granularity) => {}
            (Some(ValueType::Timestamp | ValueType::Int), Some(_)) => return Err(bad("granularity or output type does not fit the input")),
            _ => return Err(bad("input and output must be timestamp or integer attribute keys")),
        }
        if self.tags.get(&out_key).is_some_and(|def| def.key_options.single) {
            return Err(OntologyError::RuleDerivesSingleValue { from: self.qualified_name(key), key: self.qualified_name(out_key) });
        }
        Ok(ValueRule::Bucket { key, out_key, granularity })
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
        let inverse_names: Vec<(&str, TagId)> = self
            .tags
            .iter()
            .filter_map(|(tag, def)| match &def.semantics {
                TagSemantics::Predicate(PredicateOptions { inverse: Some(inverse), .. }) => Some((inverse.as_str(), *tag)),
                _ => None,
            })
            .collect();
        self.inverse_names.clear();
        for (name, tag) in tag_names.chain(alias_names).chain(inverse_names.iter().copied()) {
            let tags = bare.entry(name).or_default();
            if !tags.contains(&tag) {
                tags.push(tag);
            }
            if let Some(module) = declaring.get(&tag) {
                qualified.insert(format!("{module}:{name}"), tag);
            }
        }
        for (name, tag) in inverse_names {
            self.inverse_names.insert(name.to_owned());
            if let Some(module) = declaring.get(&tag) {
                self.inverse_names.insert(format!("{module}:{name}"));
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

    /// Raise the counters to those of a committed root list; never lowers them.
    pub fn raise_counters(&mut self, next_tag_id: u32, next_rule_id: u64) {
        self.next_tag_id = self.next_tag_id.max(next_tag_id);
        self.next_rule_id = self.next_rule_id.max(next_rule_id);
    }

    /// The next `TagId`, from 1 upward, never reused.
    // shortcut: no defined error past 2³² − 1 tags; needs `register_ad_hoc` to be fallible.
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
                installers: Vec::new(),
                core: false,
                requires: Vec::new(),
                installed_tags: Vec::new(),
                installed_implications: Vec::new(),
                installed_value_rules: Vec::new(),
            })
            .installed_tags
            .push(id);
        id
    }

    // ---------------------------------------------------------------------
    // Ontology tree (ONTOLOGY-DESIGN§1). Every record is written under
    // snapshot 0 until SNAPSHOT2.
    // ---------------------------------------------------------------------

    /// Write the records that changed since the last flush or load of its region as one run
    /// (whiteouts for removed records), and return how many it wrote. A state not yet written
    /// to a region, or one the run would leave due for compaction (BTREE-DESIGN§1.4), writes
    /// every record to a fresh region `place` allocates; [`Self::region_offset`] then names it. No change was journaled after `lsn`.
    pub fn flush_to_region<D: BlockDevice>(
        &mut self,
        device: &D,
        place: &mut Placer<'_>,
        lsn: u64,
    ) -> Result<usize, OntologyError> {
        let records = self.encoded_records()?;
        if let Some((offset, persisted)) = &self.persisted {
            let offset = *offset;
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
            if !region.should_compact(entries_blocks(&changes)?) {
                region.append_entries(device, lsn, &changes)?;
                drop(changes);
                self.persisted = Some((offset, records));
                return Ok(written);
            }
        }
        let entries: Vec<(OntologyKey, RunEntry<'_>)> =
            records.iter().map(|(key, bytes)| (*key, RunEntry::Value(bytes))).collect();
        let mut params = region_params();
        let placed = place(&params)?;
        params.created_lsn = placed.created_lsn;
        let mut region = Region::create(device, placed.offset, params, &[])?;
        region.append_entries(device, lsn, &entries)?;
        let written = entries.len();
        drop(entries);
        self.persisted = Some((placed.offset, records));
        Ok(written)
    }

    /// The byte offset of the region the state was last written to or read from.
    pub fn region_offset(&self) -> Option<u64> {
        self.persisted.as_ref().map(|(offset, _)| *offset)
    }

    /// The record puts and deletes since the last call (or load), to journal
    /// as `OntologyPut` / `OntologyDelete`.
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
        self.journaled = records;
        Ok(changes)
    }

    /// Replay: `OntologyPut`. The state is rebuilt by [`Self::settle`]; the counters pass the
    /// record's id at once, as a later entry may delete it.
    pub fn replay_put(&mut self, record_kind: u8, a: u64, b: u64, record: Vec<u8>) {
        match record_kind {
            RECORD_KIND_TAG => self.raise_counters(u32::try_from(a).unwrap_or(u32::MAX).saturating_add(1), 0),
            RECORD_KIND_RULE => self.raise_counters(0, a.saturating_add(1)),
            _ => {}
        }
        self.journaled.insert((record_kind, a, b), record);
        self.replay_pending = true;
    }

    /// Replay: `OntologyDelete`. The state is rebuilt by [`Self::settle`].
    pub fn replay_delete(&mut self, record_kind: u8, a: u64, b: u64) {
        self.journaled.remove(&(record_kind, a, b));
        self.replay_pending = true;
    }

    /// Rebuild the state from the replayed records, if any were applied;
    /// the id counters only rise past the records' ids.
    pub fn settle(&mut self) -> Result<(), OntologyError> {
        if !self.replay_pending {
            return Ok(());
        }
        let records: BTreeMap<(u8, u64, u64), &[u8]> =
            self.journaled.iter().map(|(identity, bytes)| (*identity, bytes.as_slice())).collect();
        let mut rebuilt = Self::from_records(&records)?;
        rebuilt.raise_counters(self.next_tag_id, self.next_rule_id);
        rebuilt.rules_epoch = self.rules_epoch + 1;
        rebuilt.persisted = self.persisted.take();
        rebuilt.journaled = std::mem::take(&mut self.journaled);
        *self = rebuilt;
        Ok(())
    }

    /// Load every record of the region at `offset`, the newest snapshot of
    /// each, as the root committed at `committed_lsn` left it; an all-zero (never-written)
    /// region returns [`Self::default`].
    pub fn load_from_region<D: BlockDevice>(
        device: &D,
        offset: u64,
        committed_lsn: u64,
    ) -> Result<Self, OntologyError> {
        let mut probe = [0u8; 8];
        device.read_at(offset, &mut probe)?;
        if probe.iter().all(|&b| b == 0) {
            return Ok(Self::default());
        }
        let mut region = Region::open(device, offset, BtreeKind::Ontology)?;
        region.drop_runs_after(committed_lsn);
        let entries = region.entries::<D, OntologyKey>(device)?;
        // Key order puts a record's newest snapshot last.
        let newest: BTreeMap<(u8, u64, u64), &[u8]> =
            entries.iter().map(|(key, value)| (key.identity(), &value[..])).collect();
        let mut state = Self::from_records(&newest)?;
        state.journaled = newest.iter().map(|(identity, bytes)| (*identity, bytes.to_vec())).collect();
        // A region with runs left out takes no more: the next flush writes a fresh one.
        state.persisted = (!region.has_dropped_runs())
            .then(|| (offset, entries.iter().map(|(key, value)| (*key, value.to_vec())).collect()));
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
            let aliases = self.aliases.iter().filter(|(_, target)| *target == id).map(|(alias, _)| alias.clone()).collect();
            let provenance = modules.iter().filter(|(module, _)| module.installed_tags.contains(id)).map(|(_, uid)| *uid).collect();
            let record = tag_record(def, uid.0, aliases, provenance)?;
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
        for rule in &self.value_rules {
            let provenance =
                modules.iter().filter(|(module, _)| module.installed_value_rules.contains(rule)).map(|(_, uid)| *uid).collect();
            let params = value_rule_params(rule);
            let identity = RuleIdentity::Value(RuleRecord { params: params.clone(), provenance: Vec::new(), state: 0 }.encode()?);
            rules.insert(identity, (params, provenance));
        }
        self.rule_ids.retain(|identity, _| rules.contains_key(identity));
        for (identity, (params, provenance)) in rules {
            let next_rule_id = &mut self.next_rule_id;
            let rule_id = *self.rule_ids.entry(identity).or_insert_with(|| {
                let rule_id = (*next_rule_id).max(1);
                *next_rule_id = rule_id + 1;
                rule_id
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
                installers: module.installers.clone(),
                core: module.core,
                digest: module.digest,
                requires: module.requires.clone(),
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
                installers: record.installers,
                core: record.core,
                requires: record.requires,
                installed_tags: Vec::new(),
                installed_implications: Vec::new(),
                installed_value_rules: Vec::new(),
            });
        }
        for (&(_, tag_id, _), bytes) in records.range((RECORD_KIND_TAG, 0, 0)..(RECORD_KIND_RULE, 0, 0)) {
            let record = TagRecord::decode(bytes)?;
            let id = TagId::new(u32::try_from(tag_id).map_err(|_| OntologyError::Unsupported("tag id above u32"))?);
            let definition = tag_definition(id, &record)?;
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
            state.tags.insert(id, definition);
        }

        for (&(_, rule_id, _), bytes) in records.range((RECORD_KIND_RULE, 0, 0)..(RECORD_KIND_MODULE, 0, 0)) {
            let record = RuleRecord::decode(bytes)?;
            let mut value_rule = None;
            let identity = match &record.params {
                RuleParams::Implies { from, to: Target::Tag(to) } => {
                    let (from, to) = (TagId::new(*from), TagId::new(*to));
                    state.dag.add_implication(from, to)?;
                    state.tags.get_mut(&from).ok_or(OntologyError::TagNotFound(from))?.implies.push(to);
                    RuleIdentity::Implies(from, to)
                }
                params => {
                    let rule = value_rule_of(params)?;
                    state.value_rules.push(rule.clone());
                    value_rule = Some(rule);
                    RuleIdentity::Value(RuleRecord { params: params.clone(), provenance: Vec::new(), state: 0 }.encode()?)
                }
            };
            for uid in &record.provenance {
                let module_id = module_ids.get(uid).ok_or(OntologyError::UnknownModuleUid(*uid))?;
                let module = state.installed_modules.get_mut(module_id).expect("loaded above");
                match (&identity, &value_rule) {
                    (RuleIdentity::Implies(from, to), _) => module.installed_implications.push((*from, *to)),
                    (RuleIdentity::Value(_), Some(rule)) => module.installed_value_rules.push(rule.clone()),
                    (RuleIdentity::Value(_), None) => {}
                }
            }
            state.rule_ids.insert(identity, rule_id);
        }
        // Floors only: the root list's counters are higher when the newest tags or rules were
        // removed.
        state.next_tag_id = state.tags.keys().map(|tag| tag.raw()).max().map_or(1, |highest| highest + 1);
        state.next_rule_id = state.rule_ids.values().max().map_or(1, |highest| highest + 1);
        state.rebuild_names();
        Ok(state)
    }
}

/// Whether `term` names `tag`, as a tag or as a value's key.
fn term_mentions(term: &Term, tag: TagId) -> bool {
    match term {
        Term::Tag(named) | Term::Value(named, _) => *named == tag,
    }
}

/// Whether `rule` reads or derives `tag`.
fn rule_mentions(rule: &ValueRule, tag: TagId) -> bool {
    match rule {
        ValueRule::ImpliesValue { from, key, .. } => *from == tag || *key == tag,
        ValueRule::ValueImplies { key, to, .. } => *key == tag || term_mentions(to, tag),
        ValueRule::Bucket { key, out_key, .. } => *key == tag || *out_key == tag,
        ValueRule::Requires { tag: left, needs } => term_mentions(left, tag) || term_mentions(needs, tag),
        ValueRule::RelationTarget { predicate, needs } => *predicate == tag || term_mentions(needs, tag),
    }
}

/// The record `Target` of `term`.
fn target_of(term: &Term) -> Target {
    match term {
        Term::Tag(tag) => Target::Tag(tag.raw()),
        Term::Value(key, value) => Target::Value(key.raw(), value.clone()),
    }
}

/// The term a record `Target` names.
fn term_of(target: &Target) -> Term {
    match target {
        Target::Tag(tag) => Term::Tag(TagId::new(*tag)),
        Target::Value(key, value) => Term::Value(TagId::new(*key), value.clone()),
    }
}

/// The record params of a rule beyond tag-to-tag `Implies`.
fn value_rule_params(rule: &ValueRule) -> RuleParams {
    match rule {
        ValueRule::ImpliesValue { from, key, value } => RuleParams::Implies { from: from.raw(), to: Target::Value(key.raw(), value.clone()) },
        ValueRule::ValueImplies { key, value, to } => RuleParams::ValueImplies { key: key.raw(), value: value.clone(), to: target_of(to) },
        ValueRule::Bucket { key, out_key, granularity } => {
            RuleParams::Bucket { key: key.raw(), out_key: out_key.raw(), granularity: *granularity }
        }
        ValueRule::Requires { tag, needs } => RuleParams::Requires { tag: target_of(tag), needs: target_of(needs) },
        ValueRule::RelationTarget { predicate, needs } => {
            RuleParams::RelationTarget { predicate: predicate.raw(), needs: target_of(needs) }
        }
    }
}

/// The rule beyond tag-to-tag `Implies` a rule record holds.
fn value_rule_of(params: &RuleParams) -> Result<ValueRule, OntologyError> {
    Ok(match params {
        RuleParams::Implies { from, to: Target::Value(key, value) } => {
            ValueRule::ImpliesValue { from: TagId::new(*from), key: TagId::new(*key), value: value.clone() }
        }
        RuleParams::ValueImplies { key, value, to } => ValueRule::ValueImplies { key: TagId::new(*key), value: value.clone(), to: term_of(to) },
        RuleParams::Bucket { key, out_key, granularity } => {
            ValueRule::Bucket { key: TagId::new(*key), out_key: TagId::new(*out_key), granularity: *granularity }
        }
        RuleParams::Requires { tag, needs } => ValueRule::Requires { tag: term_of(tag), needs: term_of(needs) },
        RuleParams::RelationTarget { predicate, needs } => {
            ValueRule::RelationTarget { predicate: TagId::new(*predicate), needs: term_of(needs) }
        }
        RuleParams::Implies { to: Target::Tag(_), .. } => return Err(OntologyError::Unsupported("tag-to-tag Implies is no value rule")),
    })
}

/// `TagRecord.flags` bit 3 on an attribute key: single-valued.
const TAG_FLAG_SINGLE: u64 = 1 << 3;

/// Whether semver `requirement` (Cargo's range syntax) admits module version `version`.
fn version_admits(requirement: &str, version: &str) -> Result<bool, OntologyError> {
    let requirement = semver::VersionReq::parse(requirement).map_err(|_| OntologyError::BadVersion(requirement.to_owned()))?;
    let version = semver::Version::parse(version).map_err(|_| OntologyError::BadVersion(version.to_owned()))?;
    Ok(requirement.matches(&version))
}

/// The core ontology's module id (ONTOLOGY-DESIGN "Modules").
pub const CORE_MODULE_ID: &str = "systems.metta.core";

/// The core ontology the engine installs at pool creation: the record fields and the
/// system labels, which no module source can declare.
pub fn core_module() -> Result<CompiledModule, OntologyError> {
    let semantics = RecordField::ALL
        .into_iter()
        .map(|field| (field.name(), TagSemantics::RecordField(field)))
        .chain(SystemLabel::ALL.into_iter().map(|label| (label.name(), TagSemantics::System(label))));
    let mut tags = Vec::new();
    for (name, semantics) in semantics {
        let definition = TagDefinition {
            id: TagId::new(0),
            name: name.to_owned(),
            semantics,
            collection: Collection::Plain,
            key_options: KeyOptions::default(),
            implies: Vec::new(),
            storage: None,
        };
        tags.push(tag_record(&definition, module_tag_uid(CORE_MODULE_ID, name).0, Vec::new(), Vec::new())?);
    }
    CompiledModule {
        module: crate::records::ModuleRecord {
            uid: module_uid(CORE_MODULE_ID),
            id: CORE_MODULE_ID.to_owned(),
            module_version: "1.0.0".to_owned(),
            name: "Metta core".to_owned(),
            installers: Vec::new(),
            core: true,
            digest: [0; 32],
            requires: Vec::new(),
        },
        tags,
        rules: Vec::new(),
    }
    .sealed()
}

/// Installer recorded when none is named (ONTOLOGY-DESIGN "CLI").
pub const DEFAULT_INSTALLER: &str = "user";

/// The record of tag `def` under `uid`, with its aliases and provenance.
pub(crate) fn tag_record(def: &TagDefinition, uid: Uid, aliases: Vec<String>, provenance: Vec<Uid>) -> Result<TagRecord, OntologyError> {
    let mut record_field = 0;
    let (kind, value_type, inverse, mut flags) = match &def.semantics {
        TagSemantics::Label => (0, 0, None, 0),
        TagSemantics::System(_) => (0, 0, None, TAG_FLAG_SYSTEM),
        TagSemantics::RecordField(field) => {
            record_field = match field {
                RecordField::Size => 1,
                RecordField::Created => 2,
                RecordField::Modified => 3,
                RecordField::Changed => 4,
            };
            (2, value_type_code(field.value_type()), None, 0)
        }
        TagSemantics::Attribute { value_type } => (1, value_type_code(*value_type), None, 0),
        TagSemantics::Predicate(options) => {
            let flag = |set: bool, bit: u64| if set { bit } else { 0 };
            (
                3,
                options.annotation.map_or(NO_ANNOTATION, value_type_code),
                options.inverse.clone(),
                flag(options.symmetric, TAG_FLAG_SYMMETRIC)
                    | flag(options.transitive, TAG_FLAG_TRANSITIVE)
                    | flag(options.composite, TAG_FLAG_COMPOSITE),
            )
        }
    };
    if def.key_options.single {
        flags |= TAG_FLAG_SINGLE;
    }
    Ok(TagRecord {
        uid,
        name: def.name.clone(),
        aliases,
        kind,
        value_type,
        collection: collection_code(def.collection),
        hierarchy_sep: def.key_options.hierarchy_sep.map_or(0, u64::from),
        ngram: u64::from(def.key_options.ngram),
        storage: def.storage.as_ref().map(|policy| storage_record(&def.name, policy)).transpose()?,
        provenance,
        record_field,
        inverse,
        flags,
    })
}

/// `TagRecord.flags` bit 0: a system label, derived by the engine.
const TAG_FLAG_SYSTEM: u64 = 1;

/// `TagRecord.value_type` of a predicate without an annotation.
const NO_ANNOTATION: u64 = 255;
/// `TagRecord.flags` bits of a predicate.
const TAG_FLAG_SYMMETRIC: u64 = 1 << 1;
const TAG_FLAG_TRANSITIVE: u64 = 1 << 2;
const TAG_FLAG_COMPOSITE: u64 = 1 << 4;

/// The definition a tag record holds, as tag `id`.
pub(crate) fn tag_definition(id: TagId, record: &TagRecord) -> Result<TagDefinition, OntologyError> {
    let semantics = match record.kind {
        0 if record.flags & TAG_FLAG_SYSTEM != 0 => TagSemantics::System(
            SystemLabel::ALL
                .into_iter()
                .find(|label| label.name() == record.name)
                .ok_or(OntologyError::Unsupported("system label name"))?,
        ),
        0 => TagSemantics::Label,
        2 => TagSemantics::RecordField(match record.record_field {
            1 => RecordField::Size,
            2 => RecordField::Created,
            3 => RecordField::Modified,
            4 => RecordField::Changed,
            _ => return Err(OntologyError::Unsupported("record field")),
        }),
        1 => TagSemantics::Attribute { value_type: value_type_from_code(record.value_type)? },
        3 => TagSemantics::Predicate(PredicateOptions {
            inverse: record.inverse.clone(),
            symmetric: record.flags & TAG_FLAG_SYMMETRIC != 0,
            transitive: record.flags & TAG_FLAG_TRANSITIVE != 0,
            composite: record.flags & TAG_FLAG_COMPOSITE != 0,
            annotation: match record.value_type {
                NO_ANNOTATION => None,
                code => Some(value_type_from_code(code)?),
            },
        }),
        _ => return Err(OntologyError::Unsupported("tag kind")),
    };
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
    Ok(TagDefinition {
        id,
        name: record.name.clone(),
        semantics,
        collection: collection_from_code(record.collection)?,
        key_options,
        implies: Vec::new(),
        storage: record.storage.as_ref().map(storage_policy).transpose()?,
    })
}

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
        ChunkParams, ChunkingAlgo, CompressionAlgo, StoragePolicy, TagDefinition, TagRelation, TagSemantics,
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
            value_rules: Vec::new(),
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
            value_rules: Vec::new(),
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
        state.scrub(&"systems.metta.photos".to_string(), ScrubPolicy::RemoveUnique).unwrap();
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
    fn a_second_installer_adds_itself_and_changes_nothing_else() {
        let (_dir, dev) = fresh_device();
        let mut state = OntologyState::new();
        let compiled = module("core", vec![label("a")], &[("a", "a2")]).compile().unwrap_err();
        assert!(matches!(compiled, OntologyError::UnknownTag(_)), "a bare name the module does not declare");
        let compiled = module("core", vec![label("a"), label("b")], &[("a", "b")]).compile().unwrap();
        state.install_compiled(compiled.clone(), "music-app").unwrap();
        let before = (state.tags.clone(), state.dag.edges().collect::<Vec<_>>(), state.next_tag_id);
        let result = state.install_compiled(compiled, "photo-app").unwrap();
        assert_eq!((result.tags_registered, result.implications_added), (0, 0));
        assert_eq!((state.tags.clone(), state.dag.edges().collect::<Vec<_>>(), state.next_tag_id), before);
        assert_eq!(state.installed_modules["core"].installers, ["music-app", "photo-app"]);
        state.flush_to_region(&dev, &mut mimisbrunnr_storage::region::placer_at(0), 0).unwrap();
        let back = OntologyState::load_from_region(&dev, 0, u64::MAX).unwrap();
        assert_eq!(back.installed_modules["core"].installers, ["music-app", "photo-app"]);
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

        let removed = state.scrub(&"A".to_string(), ScrubPolicy::RemoveUnique).unwrap();
        // `audio` was exclusive to A → removed; `media` now claimed by B too → stays.
        assert_eq!(removed.len(), 1);
        assert!(state.names.contains_key("media"));
        assert!(!state.names.contains_key("audio"));
        assert!(state.names.contains_key("video"));
    }

    #[test]
    fn scrub_unknown_module_errors() {
        let mut state = OntologyState::new();
        let err = state.scrub(&"ghost".to_string(), ScrubPolicy::Preserve).unwrap_err();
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
            value_rules: Vec::new(),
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
        let state = OntologyState::load_from_region(&dev, 0, u64::MAX).unwrap();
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

        state.flush_to_region(&dev, &mut mimisbrunnr_storage::region::placer_at(0), 0).unwrap();
        let back = OntologyState::load_from_region(&dev, 0, u64::MAX).unwrap();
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
        assert_eq!(state.flush_to_region(&dev, &mut mimisbrunnr_storage::region::placer_at(0), 0).unwrap(), 4);
        assert_eq!(state.flush_to_region(&dev, &mut mimisbrunnr_storage::region::placer_at(0), 0).unwrap(), 0);

        // The first ad-hoc tag also writes the `local` module's record.
        let holiday = state.register_ad_hoc("holiday");
        assert_eq!(holiday, TagId::new(3));
        assert_eq!(state.register_ad_hoc("holiday"), holiday);
        assert_eq!(state.flush_to_region(&dev, &mut mimisbrunnr_storage::region::placer_at(0), 0).unwrap(), 2);

        let mut back = OntologyState::load_from_region(&dev, 0, u64::MAX).unwrap();
        assert_eq!(back.names["holiday"], holiday);
        assert_eq!(back.uids[&holiday], state.uids[&holiday]);
        let travel = back.register_ad_hoc("travel");
        assert_eq!(travel, TagId::new(4));
        assert_ne!(back.uids[&travel], back.uids[&holiday]);
        assert_eq!(back.flush_to_region(&dev, &mut mimisbrunnr_storage::region::placer_at(0), 0).unwrap(), 1);

        // Scrubbing the module whites out its tags, its rule and its record.
        back.scrub(&"core".to_string(), ScrubPolicy::RemoveUnique).unwrap();
        assert_eq!(back.flush_to_region(&dev, &mut mimisbrunnr_storage::region::placer_at(0), 0).unwrap(), 4);
        let reopened = OntologyState::load_from_region(&dev, 0, u64::MAX).unwrap();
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
        state.scrub(&"m".to_string(), ScrubPolicy::RemoveUnique).unwrap();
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
        state.flush_to_region(&dev, &mut mimisbrunnr_storage::region::placer_at(0), 0).unwrap();
        let key = OntologyKey { record_kind: RECORD_KIND_TAG, a: 1, b: 0, snapshot: 0 };
        let mut bytes = state.persisted.as_ref().unwrap().1[&key].clone();
        bytes[1] = 0x02;
        let mut region = Region::open(&dev, 0, BtreeKind::Ontology).unwrap();
        region.append_entries(&dev, 0, &[(key, RunEntry::Value(&bytes))]).unwrap();
        assert!(matches!(
            OntologyState::load_from_region(&dev, 0, u64::MAX),
            Err(OntologyError::Record(mimisbrunnr_types::TypesError::RecordVersionTooNew { found: 2, .. }))
        ));
    }

    #[test]
    fn a_label_with_a_key_option_fails_install() {
        let mut state = OntologyState::new();
        let mut favourite = label("favourite");
        favourite.key_options.single = true;
        let err = state.install(module("labels", vec![favourite], &[])).unwrap_err();
        assert!(matches!(err, OntologyError::KeyOptionOnLabel(name) if name == "favourite"));
        assert!(state.tags.is_empty() && state.installed_modules.is_empty());
    }

    #[test]
    fn an_encryption_policy_fails_to_compile() {
        let mut state = OntologyState::new();
        let policy = StoragePolicy {
            encryption: Some(mimisbrunnr_types::EncryptionMode::Xts),
            ..Default::default()
        };
        // TODO(ENCRYPTION6): the encryption element of a tag's storage policy.
        let err = state.install(module("x", vec![label_with_storage("secret", policy)], &[])).unwrap_err();
        assert!(matches!(err, OntologyError::EncryptionPolicy(_)));
    }

    #[test]
    fn ontology_region_overwrite_replaces_state() {
        let (_dir, dev) = fresh_device();
        let mut first = OntologyState::new();
        first
            .install(module("a", vec![label("x"), label("y")], &[]))
            .unwrap();
        first.flush_to_region(&dev, &mut mimisbrunnr_storage::region::placer_at(0), 0).unwrap();

        let mut second = OntologyState::new();
        second
            .install(module("b", vec![label("z")], &[]))
            .unwrap();
        second.flush_to_region(&dev, &mut mimisbrunnr_storage::region::placer_at(0), 0).unwrap();

        let back = OntologyState::load_from_region(&dev, 0, u64::MAX).unwrap();
        assert!(back.installed_modules.contains_key("b"));
        assert!(!back.installed_modules.contains_key("a"));
        assert!(back.names.contains_key("z"));
        assert!(!back.names.contains_key("x"));
    }

    #[test]
    fn a_fifth_run_moves_the_ontology_to_a_fresh_region() {
        let (_dir, dev) = fresh_device();
        let mut place = mimisbrunnr_storage::region::sequential_placer(0);
        let mut state = OntologyState::new();
        let mut offsets = Vec::new();
        for round in 0..5 {
            state.install(module(&format!("m{round}"), vec![label(&format!("tag{round}"))], &[])).unwrap();
            state.flush_to_region(&dev, &mut place, 0).unwrap();
            offsets.push(state.region_offset().unwrap());
        }
        assert_eq!(offsets[..4], [offsets[0]; 4], "four runs in place");
        assert_ne!(offsets[4], offsets[0]);
        let region = Region::open(&dev, offsets[4], BtreeKind::Ontology).unwrap();
        assert_eq!(region.run_count(), 1);
        let back = OntologyState::load_from_region(&dev, offsets[4], u64::MAX).unwrap();
        assert!((0..5).all(|round| back.names.contains_key(format!("tag{round}").as_str())));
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
        let mut region = Region::create(&dev, 0, region_params(), &[]).unwrap();
        region
            .append_entries(&dev, 0, &[(key(0), RunEntry::Value(&older)), (key(3), RunEntry::Value(&newer))])
            .unwrap();

        let back = OntologyState::load_from_region(&dev, 0, u64::MAX).unwrap();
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
        let mut region = Region::create(&dev, 0, params, &[]).unwrap();
        region
            .append_entries(&dev, 0, &[(0u32, RunEntry::Value(b"not an ontology"))])
            .unwrap();
        let err = OntologyState::load_from_region(&dev, 0, u64::MAX).unwrap_err();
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
        let err = state.flush_to_region(&dev, &mut mimisbrunnr_storage::region::placer_at(0), 0).unwrap_err();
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
        let requires = ValueRule::Requires { tag: Term::Tag(usb_c), needs: Term::Tag(electronics) };
        assert_eq!(state.value_rules, std::slice::from_ref(&requires));
        // The alias names its target; the tag declared under it is gone.
        assert_eq!(state.names["laptop"], notebook);
        assert_eq!(state.tags.len(), 3);

        let rec = &state.installed_modules["core"];
        assert_eq!(rec.installed_value_rules, [requires]);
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

        state.flush_to_region(&dev, &mut mimisbrunnr_storage::region::placer_at(0), 0).unwrap();
        let back = OntologyState::load_from_region(&dev, 0, u64::MAX).unwrap();
        let active = back.names["active"];
        let discontinued = back.names["discontinued"];
        let notebook = back.names["notebook"];
        let requires = ValueRule::Requires { tag: Term::Tag(active), needs: Term::Tag(discontinued) };
        assert_eq!(back.value_rules, std::slice::from_ref(&requires));
        assert_eq!(back.names["laptop"], notebook);
        assert_eq!(back.aliases, state.aliases);
        assert_eq!(back.installed_modules["core"].installed_value_rules, [requires]);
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
        let (a, b) = (state.names["a"], state.names["b"]);
        let shared = ValueRule::Requires { tag: Term::Tag(a), needs: Term::Tag(b) };
        let b_record = ModuleRecord {
            id: "B".into(),
            version: "0.1.0".into(),
            name: "B".into(),
            digest: [0; 32],
            installers: vec![DEFAULT_INSTALLER.into()],
            core: false,
            requires: vec![],
            installed_tags: vec![a, b],
            installed_implications: vec![],
            installed_value_rules: vec![shared.clone()],
        };
        state.installed_modules.insert("B".into(), b_record);

        state.scrub(&"A".to_string(), ScrubPolicy::RemoveUnique).unwrap();
        // (a, Requires, b) is shared → kept; (a, Requires, c) was exclusive → gone.
        assert_eq!(state.value_rules, [shared]);
    }
}
