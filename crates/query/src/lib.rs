//! `mimisbrunnr-query` — query algebra evaluator (SPECIFICATION-DESIGN§2.3, SPECIFICATION-DESIGN§5).
//!
//! Walks the [`mimisbrunnr_types::Query`] tree, consulting the in-memory
//! mirrors exposed by `mimisbrunnr-index` and the
//! [`mimisbrunnr_ontology::OntologyState`] for the `_object` universe. Queries are
//! evaluated one 65 536-id window at a time; result sets are
//! `roaring::RoaringTreemap`s of full 64-bit object ids, and
//! [`QueryExecutor::evaluate_full`] returns them as [`ObjectId`]s.
//!
//! ## DSL
//!
//! [`QueryParser`] parses a small bracketed S-expression form. See its
//! module documentation for the grammar. The richer SQL surface lives in
//! `mimisbrunnr-sql`.
//!
//! ## Public surface
//!
//! - [`QueryExecutor`] — bitmap-algebra evaluator.
//! - [`QueryError`] — error type for the whole crate.
//! - [`FacetedExplorer`] / [`FacetGroup`] — selection-driven facet rollup.
//! - [`QueryParser`] / [`to_sexpr`] — DSL round-trip.
//! - [`explain`] — tree-shaped human-readable plan dump.
//!
//! [`ObjectId`]: mimisbrunnr_types::ObjectId

#![forbid(unsafe_code)]

mod error;
mod executor;
mod explain;
mod facets;
mod parser;

pub use {
    error::QueryError,
    executor::{Direction, QueryExecutor},
    explain::explain,
    facets::{FacetGroup, FacetedExplorer},
    parser::{QueryParser, to_sexpr},
};
