//! Ontology engine for Mímisbrunnr.
//!
//! This crate owns the *engine*: implication DAG, materialiser, ontology
//! module loader / installer / upgrader / scrubber, and storage-policy
//! resolution. The logical types — [`TagDefinition`], [`TagSemantics`],
//! [`TagRelation`], [`ValueType`], [`StoragePolicy`] — live in
//! `mimisbrunnr-types` per `doc/agentic/operations-design.md` (type ownership).
//!
//! See SPECIFICATION-DESIGN§3 (Ontology layer) and SPECIFICATION-DESIGN§4 (Modules), and
//! ONTOLOGY-DESIGN§1 (on-disk persistence), all under `doc/agentic/`. State persists as one
//! record per tag, rule and module in the `BtreeKind::Ontology` tree.

#![forbid(unsafe_code)]

mod closure;
mod compiled;
mod error;
mod implication_dag;
mod materializer;
mod module;
pub mod records;
mod state;
mod value_rules;

pub use closure::{ClosureTables, Derived};
pub use compiled::{COMPILED_MODULE_VERSION, CompiledModule};
pub use error::{BlockedChange, OntologyError, StorageAxis};
pub use implication_dag::ImplicationDag;
pub use materializer::Materializer;
pub use module::{AmbiguousName, ConstraintViolation, InstallResult, OntologyModule, RuleTarget, ValueRuleSource};
pub use value_rules::{
    GRANULARITY_DAY, GRANULARITY_HOUR, GRANULARITY_MONTH, GRANULARITY_POW2_BASE, GRANULARITY_WEEK,
    GRANULARITY_YEAR, Term, ValueRule, bucket,
};
pub use state::{CORE_MODULE_ID, DEFAULT_INSTALLER, LOCAL_MODULE_ID, core_module, ModuleRecord, OntologyState, RecordChange, ScrubPolicy, module_tag_uid, module_uid};

// Re-export the logical types so downstream callers can use the engine
// without an extra `mimisbrunnr-types` dep just for tag definitions.
pub use mimisbrunnr_types::{
    Collection, KeyOptions, TagDefinition, TagId, TagRelation, TagSemantics, ValueType,
};
