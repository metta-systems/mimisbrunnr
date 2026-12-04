//! [`SqlEngine`] — user-facing driver tying parse → plan → execute → format.

use log::trace;
use mimisbrunnr_index::SequenceIndex;
use mimisbrunnr_ontology::OntologyState;
use mimisbrunnr_query::QueryExecutor;
use mimisbrunnr_types::{CmpOp, ObjectId};

use crate::{
    error::SqlError,
    parser::SqlParser,
    planner::{Aggregate, FieldFilter, PlannedQuery, Projection, RecordField, SequenceOrder, SqlPlanner},
};

/// Result of executing a SQL statement.
#[derive(Debug, Clone, PartialEq)]
pub enum SqlOutput {
    /// `SELECT *` — the matching object IDs (post LIMIT/OFFSET).
    Rows(Vec<ObjectId>),
    /// `SELECT COUNT(*)` — bitmap cardinality.
    Count(u64),
    /// `SELECT id, size, …` — one row of cells per matching object.
    Table { columns: Vec<RecordField>, rows: Vec<Vec<Cell>> },
}

/// One record-field cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cell {
    Id(ObjectId),
    /// Plaintext length in bytes.
    Size(u64),
    /// Nanoseconds since the Unix epoch.
    Timestamp(i64),
}

/// What the SQL layer reads of an object's record (QUERY-DESIGN "Surface").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RecordFields {
    pub size: u64,
    pub created_ns: i64,
    pub modified_ns: i64,
    /// The latest of the payload, description and state change times.
    pub changed_ns: i64,
}

impl RecordFields {
    fn cell(&self, field: RecordField, oid: ObjectId) -> Cell {
        match field {
            RecordField::Id => Cell::Id(oid),
            RecordField::Size => Cell::Size(self.size),
            RecordField::Created => Cell::Timestamp(self.created_ns),
            RecordField::Modified => Cell::Timestamp(self.modified_ns),
            RecordField::Changed => Cell::Timestamp(self.changed_ns),
        }
    }
}

impl FieldFilter {
    fn matches(&self, oid: ObjectId, fields: &RecordFields) -> bool {
        let actual = match fields.cell(self.field, oid) {
            Cell::Id(oid) => i128::from(oid.to_u64()),
            Cell::Size(size) => i128::from(size),
            Cell::Timestamp(ns) => i128::from(ns),
        };
        let expected = i128::from(self.value);
        match self.op {
            CmpOp::Eq => actual == expected,
            CmpOp::Ne => actual != expected,
            CmpOp::Lt => actual < expected,
            CmpOp::Le => actual <= expected,
            CmpOp::Gt => actual > expected,
            CmpOp::Ge => actual >= expected,
            _ => false,
        }
    }
}

/// Reads an object's record fields; `None` for an object with no record.
pub type RecordReader<'a> = &'a dyn Fn(ObjectId) -> Result<Option<RecordFields>, mimisbrunnr_index::IndexError>;

/// Driver for parsing, planning and executing SQL against a borrowed
/// [`QueryExecutor`].
pub struct SqlEngine<'a> {
    /// The bitmap-algebra evaluator.
    pub executor: QueryExecutor<'a>,
    /// Ontology used for tag-name resolution at plan time.
    pub ontology: &'a OntologyState,
    /// Record fields, for record-field columns and filters.
    records: Option<RecordReader<'a>>,
    /// Collections' sequences, for `ORDER BY sequence(...)`.
    sequences: Option<&'a SequenceIndex>,
}

impl<'a> SqlEngine<'a> {
    /// Convenience constructor.
    pub fn new(executor: QueryExecutor<'a>, ontology: &'a OntologyState) -> Self {
        Self { executor, ontology, records: None, sequences: None }
    }

    /// Order by collections through `sequences`.
    pub fn with_sequences(mut self, sequences: &'a SequenceIndex) -> Self {
        self.sequences = Some(sequences);
        self
    }

    /// `ids` (ascending) with the collection's members first in sequence order — reversed
    /// for `DESC` — and the rest after them in id order.
    fn ordered(&self, ids: Vec<ObjectId>, order: &SequenceOrder) -> Result<Vec<ObjectId>, SqlError> {
        let sequences = self.sequences.ok_or_else(|| SqlError::Unsupported("ORDER BY sequence(...) without the sequences".into()))?;
        let term_id = match &order.value {
            Some(value) => self.executor.terms.term_id_of(order.tag, value)?,
            None => Some(u64::from(order.tag.raw())),
        };
        let result: std::collections::BTreeSet<ObjectId> = ids.iter().copied().collect();
        let mut members: Vec<ObjectId> = match term_id {
            Some(term_id) => sequences.sequence(term_id)?.into_iter().map(|(_, oid)| oid).filter(|oid| result.contains(oid)).collect(),
            None => Vec::new(),
        };
        if order.descending {
            members.reverse();
        }
        let in_collection: std::collections::BTreeSet<ObjectId> = members.iter().copied().collect();
        members.extend(ids.into_iter().filter(|oid| !in_collection.contains(oid)));
        Ok(members)
    }

    /// Read record-field columns and filters through `records`.
    pub fn with_records(mut self, records: RecordReader<'a>) -> Self {
        self.records = Some(records);
        self
    }

    fn records(&self) -> Result<RecordReader<'a>, SqlError> {
        self.records.ok_or_else(|| SqlError::Unsupported("record-field columns without the object table".into()))
    }

    /// The query's result, in id order, through its record-field filters.
    fn filtered(&self, planned: &PlannedQuery) -> Result<Vec<ObjectId>, SqlError> {
        let mut ids = self.executor.evaluate_full(&planned.query)?;
        ids.sort();
        // TODO(QUERY16): filter through the per-object evaluator, `matches`.
        if !planned.field_filters.is_empty() {
            let records = self.records()?;
            let mut kept = Vec::with_capacity(ids.len());
            for oid in ids {
                if records(oid)?.is_some_and(|fields| planned.field_filters.iter().all(|filter| filter.matches(oid, &fields))) {
                    kept.push(oid);
                }
            }
            ids = kept;
        }
        // A `LIKE` filter holds when one of the object's text values of its key matches.
        if planned.like_filters.is_empty() {
            return Ok(ids);
        }
        let terms = self.executor.terms;
        let forward_index = self.executor.forward_index;
        let mut kept = Vec::with_capacity(ids.len());
        for oid in ids {
            let Some(entry) = forward_index.entry(oid)? else { continue };
            let mut texts = Vec::new();
            for term_id in &entry.terms {
                if let Some((key, mimisbrunnr_types::Value::Text(text))) = terms.term(*term_id)? {
                    texts.push((key, text));
                }
            }
            let holds = |like: &crate::planner::LikeFilter| texts.iter().any(|(key, text)| *key == like.key && like.matches(text));
            if planned.like_filters.iter().all(holds) {
                kept.push(oid);
            }
        }
        Ok(kept)
    }

    /// Parse, plan, and execute `sql`. Returns either a list of object IDs
    /// (for `SELECT *`) or a count (for `SELECT COUNT(*)`).
    pub fn execute(&self, sql: &str) -> Result<SqlOutput, SqlError> {
        trace!("sql::execute {sql}");
        let stmt = SqlParser::parse(sql)?;
        let planned = SqlPlanner::plan(&stmt, self.ontology)?;
        self.run(&planned)
    }

    /// Execute an already-planned query — exposed so callers that have a
    /// pre-built `PlannedQuery` (e.g. a future query cache) don't have to
    /// re-parse.
    pub fn run(&self, planned: &PlannedQuery) -> Result<SqlOutput, SqlError> {
        match planned.aggregate {
            Aggregate::Count => {
                let total = if planned.field_filters.is_empty() && planned.like_filters.is_empty() {
                    self.executor.evaluate(&planned.query)?.len()
                } else {
                    self.filtered(planned)?.len() as u64
                };
                // LIMIT/OFFSET on a COUNT(*) is unusual but we honour it: it
                // simulates "count of the first N rows after skipping M". This
                // mirrors what most SQL engines do.
                let after_offset = total.saturating_sub(planned.offset.unwrap_or(0) as u64);
                let card = planned.limit.map_or(after_offset, |limit| after_offset.min(limit as u64));
                debug_assert_eq!(planned.projection, Projection::Count);
                Ok(SqlOutput::Count(card))
            }
            Aggregate::None => {
                let mut ids = self.filtered(planned)?;
                if let Some(order) = &planned.order {
                    ids = self.ordered(ids, order)?;
                }
                let page = ids
                    .into_iter()
                    .skip(planned.offset.unwrap_or(0))
                    .take(planned.limit.unwrap_or(usize::MAX));
                match &planned.projection {
                    Projection::Fields(columns) => {
                        let records = self.records()?;
                        let mut rows = Vec::new();
                        for oid in page {
                            let fields = records(oid)?.unwrap_or_default();
                            rows.push(columns.iter().map(|column| fields.cell(*column, oid)).collect());
                        }
                        Ok(SqlOutput::Table { columns: columns.clone(), rows })
                    }
                    _ => Ok(SqlOutput::Rows(page.collect())),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use mimisbrunnr_index::{ForwardIndex, SequenceIndex, TermIndex};
    use mimisbrunnr_ontology::{OntologyModule, OntologyState};
    use mimisbrunnr_query::QueryExecutor;
    use mimisbrunnr_types::{ObjectId, TagDefinition, TagId, TagSemantics, Value};

    use super::*;

    fn label(name: &str) -> TagDefinition {
        TagDefinition {
            id: TagId::new(0),
            name: name.into(),
            semantics: TagSemantics::Label,
            collection: Default::default(),
            key_options: Default::default(),
            implies: vec![],
            storage: None,
        }
    }

    fn ontology_with(names: &[&str]) -> OntologyState {
        let mut state = OntologyState::new();
        let module = OntologyModule {
            id: "test".into(),
            version: "0.1.0".into(),
            name: "test".into(),
            tags: names.iter().map(|n| label(n)).collect(),
            implications: vec![],
            relations: vec![],
            value_rules: vec![],
        };
        state.install(module).unwrap();
        state
    }

    fn oid(local: u64) -> ObjectId {
        ObjectId::from_parts(0, local)
    }

    /// Term postings as the tests fill them.
    struct Terms(TermIndex);

    impl Terms {
        fn add_member(&mut self, tag: TagId, object: ObjectId) {
            self.0.add_tag_member(tag, object).unwrap();
        }
    }

    struct Fixture {
        tag: Terms,
        fwd: ForwardIndex,
        ont: OntologyState,
    }

    impl Fixture {
        fn new(tag_names: &[&str]) -> Self {
            Self {
                tag: Terms(TermIndex::new()),
                fwd: ForwardIndex::new(),
                ont: ontology_with(tag_names),
            }
        }

        fn engine(&self) -> SqlEngine<'_> {
            let executor = QueryExecutor::new(&self.tag.0, &self.fwd, &self.ont);
            SqlEngine::new(executor, &self.ont)
        }

        fn set(&mut self, key: TagId, value: Value, local: u64) {
            let term_id = self.tag.0.intern(key, &value).unwrap();
            self.tag.0.add_posting(term_id, oid(local)).unwrap();
        }
    }

    #[test]
    fn end_to_end_tag_eq() {
        let mut f = Fixture::new(&["song"]);
        let song = f.ont.names["song"];
        for i in 1..=5u64 {
            f.tag.add_member(song, oid(i));
        }
        let out = f
            .engine()
            .execute("SELECT * FROM objects WHERE tag = 'song'")
            .unwrap();
        let SqlOutput::Rows(ids) = out else {
            panic!("expected Rows, got {out:?}");
        };
        let locals: Vec<u64> = ids.iter().map(|o| o.local_seq()).collect();
        assert_eq!(locals, vec![1, 2, 3, 4, 5]);
    }

    #[test]
    fn end_to_end_count_star() {
        let mut f = Fixture::new(&["electronics"]);
        let e = f.ont.names["electronics"];
        for i in 1..=7u64 {
            f.tag.add_member(e, oid(i));
        }
        let out = f
            .engine()
            .execute("SELECT COUNT(*) FROM objects WHERE tag = 'electronics'")
            .unwrap();
        assert_eq!(out, SqlOutput::Count(7));
    }

    #[test]
    fn end_to_end_attr_eq() {
        let mut f = Fixture::new(&["artist"]);
        let artist = f.ont.names["artist"];
        f.set(artist, Value::Text("Aphex".into()), 1);
        f.set(artist, Value::Text("Aphex".into()), 2);
        f.set(artist, Value::Text("Eno".into()), 3);

        let out = f
            .engine()
            .execute("SELECT * FROM objects WHERE artist = 'Aphex'")
            .unwrap();
        let SqlOutput::Rows(ids) = out else {
            panic!("expected Rows");
        };
        let locals: Vec<u64> = ids.iter().map(|o| o.local_seq()).collect();
        assert_eq!(locals, vec![1, 2]);
    }

    #[test]
    fn end_to_end_limit_offset() {
        let mut f = Fixture::new(&["song"]);
        let song = f.ont.names["song"];
        for i in 1..=5u64 {
            f.tag.add_member(song, oid(i));
        }
        let out = f
            .engine()
            .execute("SELECT * FROM objects WHERE tag = 'song' LIMIT 2 OFFSET 1")
            .unwrap();
        let SqlOutput::Rows(ids) = out else {
            panic!("expected Rows");
        };
        let locals: Vec<u64> = ids.iter().map(|o| o.local_seq()).collect();
        assert_eq!(locals, vec![2, 3]);
    }

    #[test]
    fn record_field_columns_and_filters_match_a_hand_computed_result() {
        let mut f = Fixture::new(&["video"]);
        let video = f.ont.names["video"];
        let sizes = [10u64, 2 << 20, 1 << 20, 5 << 20, 3 << 20];
        for local in 1..=5u64 {
            f.tag.add_member(video, oid(local));
        }
        let record = |object: ObjectId| -> Option<RecordFields> {
            let local = object.local_seq() as usize;
            let size = if local == 6 { 9 << 20 } else { *sizes.get(local.checked_sub(1)?)? };
            Some(RecordFields { size, created_ns: local as i64, modified_ns: 0, changed_ns: 0 })
        };
        let records = |object: ObjectId| Ok(record(object));
        let engine = f.engine().with_records(&records);
        let out = engine.execute("SELECT id, size FROM objects WHERE tag = 'video' AND size > 1048576").unwrap();
        // Objects 2, 4 and 5 are videos larger than 1 MiB; 3 is exactly 1 MiB, 6 is no video.
        let expected = [2u64, 4, 5].map(|local| vec![Cell::Id(oid(local)), Cell::Size(sizes[local as usize - 1])]);
        assert_eq!(out, SqlOutput::Table { columns: vec![RecordField::Id, RecordField::Size], rows: expected.into() });
        assert!(engine.execute("SELECT id FROM objects WHERE tag = 'video'").is_ok());
        let count = engine.execute("SELECT COUNT(*) FROM objects WHERE size >= 3145728 AND created < 5").unwrap();
        assert_eq!(count, SqlOutput::Count(1), "object 4: 5 and 6 were created too late");
        assert!(matches!(
            engine.execute("SELECT * FROM objects WHERE tag = 'video' OR size > 1"),
            Err(SqlError::Unsupported(_))
        ));
        assert!(matches!(f.engine().execute("SELECT id FROM objects"), Err(SqlError::Unsupported(_))), "no record reader");
    }

    const COLLECTIONS: &str = r#"
[module]
id = "collections"
version = "1.0.0"
name = "Collections"

[[tags]]
name = "playlist"
kind = "attribute"
value_type = "text"
collection = "ordered"

[[tags]]
name = "queue"
kind = "label"
collection = "ordered"

[[tags]]
name = "song"
kind = "label"
"#;

    fn locals_of(out: SqlOutput) -> Vec<u64> {
        let SqlOutput::Rows(ids) = out else { panic!("expected Rows, got {out:?}") };
        ids.iter().map(|o| o.local_seq()).collect()
    }

    #[test]
    fn order_by_sequence_walks_a_collection_in_its_order() {
        let mut ont = OntologyState::new();
        ont.install(mimisbrunnr_ontology_compiler::parse(COLLECTIONS).unwrap()).unwrap();
        let (playlist, queue, song) = (ont.names["playlist"], ont.names["queue"], ont.names["song"]);
        let mut terms = TermIndex::new();
        let mut sequences = SequenceIndex::new();
        let workout = Value::Text("workout".into());
        let term = terms.intern(playlist, &workout).unwrap();
        for (order, local) in [(10, 3u64), (20, 1), (30, 4), (40, 2)] {
            terms.add_posting(term, oid(local)).unwrap();
            sequences.insert(term, order, oid(local));
        }
        for local in [1u64, 2, 5] {
            terms.add_tag_member(song, oid(local)).unwrap();
        }
        for (order, local) in [(1, 5u64), (2, 2)] {
            terms.add_tag_member(queue, oid(local)).unwrap();
            sequences.insert(u64::from(queue.raw()), order, oid(local));
        }
        let forward = ForwardIndex::new();
        let engine = SqlEngine::new(QueryExecutor::new(&terms, &forward, &ont), &ont).with_sequences(&sequences);
        let run = |sql: &str| engine.execute(sql);

        let playlist_order = "SELECT * FROM objects WHERE playlist = 'workout' ORDER BY sequence(playlist, 'workout')";
        assert_eq!(locals_of(run(playlist_order).unwrap()), [3, 1, 4, 2]);
        assert_eq!(locals_of(run(&format!("{playlist_order} DESC")).unwrap()), [2, 4, 1, 3]);
        assert_eq!(locals_of(run(&format!("{playlist_order} LIMIT 2 OFFSET 1")).unwrap()), [1, 4]);
        // Songs outside the queue follow its members in id order.
        assert_eq!(locals_of(run("SELECT * FROM objects WHERE tag = 'song' ORDER BY sequence(queue)").unwrap()), [5, 2, 1]);

        for refused in [
            "SELECT * FROM objects ORDER BY sequence(song)",
            "SELECT * FROM objects ORDER BY sequence(playlist)",
            "SELECT * FROM objects ORDER BY sequence(queue, 'x')",
            "SELECT * FROM objects ORDER BY sequence(queue), sequence(queue)",
            "SELECT * FROM objects ORDER BY playlist",
        ] {
            assert!(matches!(run(refused), Err(SqlError::Unsupported(_))), "{refused}");
        }
    }

    #[test]
    fn like_with_internal_wildcards_filters_the_pushed_down_result() {
        let mut f = Fixture::new(&["name", "song"]);
        let (name, song) = (f.ont.names["name"], f.ont.names["song"]);
        for (local, value) in [(1, "middle"), (2, "mid-riddle"), (3, "middles"), (4, "amid idle"), (5, "muddle")] {
            f.set(name, Value::Text(value.into()), local);
            let term_id = f.tag.0.term_id_of(name, &Value::Text(value.into())).unwrap().unwrap();
            f.fwd.add_term(oid(local), term_id, 0).unwrap();
        }
        for local in [1, 2, 3] {
            f.tag.add_member(song, oid(local));
        }
        let run = |sql: &str| f.engine().execute(sql).unwrap();
        let SqlOutput::Rows(ids) = run("SELECT * FROM objects WHERE name LIKE 'mid%dle'") else { panic!() };
        assert_eq!(ids.iter().map(|o| o.local_seq()).collect::<Vec<_>>(), [1, 2]);
        let SqlOutput::Rows(ids) = run("SELECT * FROM objects WHERE name LIKE '%mid%dle' AND tag = 'song'") else { panic!() };
        assert_eq!(ids.iter().map(|o| o.local_seq()).collect::<Vec<_>>(), [1, 2]);
        assert_eq!(run("SELECT COUNT(*) FROM objects WHERE name LIKE 'm_ddle'"), SqlOutput::Count(2), "middle and muddle");
    }

    #[test]
    fn end_to_end_unknown_tag_errors() {
        let f = Fixture::new(&["a"]);
        let err = f
            .engine()
            .execute("SELECT * FROM objects WHERE tag = 'nonexistent'")
            .unwrap_err();
        assert!(matches!(err, SqlError::UnknownTag(name) if name == "nonexistent"));
    }
}
