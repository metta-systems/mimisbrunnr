//! Evaluator for [`mimisbrunnr_types::Query`] over postings, one 65 536-id
//! window at a time (INDEX-DESIGN§3.1).
//!
//! A query compiles to a [`Plan`] whose leaves are term postings, borrowed,
//! or sets a scan computed. Evaluation walks the windows the plan can match
//! — an `And` only where all its operands have objects — and builds each
//! window's result from the operands' containers for that window alone, so
//! the working set is a few containers whatever the postings' sizes. Results
//! are full 64-bit object ids.
//!
//! ## Universe
//!
//! [`Query::Not`] and `CmpOp::Ne` complement against the union of every tag
//! term's postings.

use std::{
    borrow::Cow,
    cell::Cell,
    collections::BTreeSet,
    ops::Bound,
};

use {
    log::trace,
    mimisbrunnr_index::{ForwardIndex, TermIndex},
    mimisbrunnr_ontology::OntologyState,
    mimisbrunnr_types::{CmpOp, ObjectId, Query, SystemLabel, TagId, TagSemantics, Value},
    roaring::{RoaringBitmap, RoaringTreemap},
};

use crate::error::QueryError;

/// Which way [`QueryExecutor::follow`] crosses an edge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// From subjects to their targets.
    Forward,
    /// From targets to the subjects pointing at them.
    Reverse,
}

/// A query compiled for window-by-window evaluation.
enum Plan<'a> {
    /// The union of these postings, held by the index or read through its device.
    Postings(Vec<Cow<'a, RoaringTreemap>>),
    /// A set a scan computed.
    Owned(RoaringTreemap),
    And(Vec<Plan<'a>>),
    Or(Vec<Plan<'a>>),
    /// The universe minus the inner plan.
    Not { universe: Box<Plan<'a>>, inner: Box<Plan<'a>> },
}

/// The windows (`id >> 16`) `objects` has members in.
fn windows_of(objects: &RoaringTreemap) -> Vec<u64> {
    let mut windows = Vec::new();
    for (high32, bitmap) in objects.bitmaps() {
        let mut ids = bitmap.iter();
        while let Some(id) = ids.next() {
            let window = id >> 16;
            windows.push(u64::from(high32) << 16 | u64::from(window));
            if window == 0xFFFF {
                break;
            }
            ids.advance_to((window + 1) << 16);
        }
    }
    windows
}

/// The low 16 bits of `objects`' members in window `window`.
fn window_bits(objects: &RoaringTreemap, window: u64) -> RoaringBitmap {
    let high32 = (window >> 16) as u32;
    let start = ((window & 0xFFFF) as u32) << 16;
    objects
        .bitmaps()
        .find(|(key, _)| *key == high32)
        .map(|(_, bitmap)| bitmap.range(start..=start | 0xFFFF).map(|id| id & 0xFFFF).collect())
        .unwrap_or_default()
}

/// One window's members while it is held; counts itself in `live`.
struct Window<'live> {
    bits: RoaringBitmap,
    live: &'live LiveWindows,
}

impl Drop for Window<'_> {
    fn drop(&mut self) {
        self.live.current.set(self.live.current.get() - 1);
    }
}

/// How many windows evaluation holds at once.
#[derive(Default)]
struct LiveWindows {
    current: Cell<usize>,
    peak: Cell<usize>,
}

impl LiveWindows {
    fn hold(&self, bits: RoaringBitmap) -> Window<'_> {
        let current = self.current.get() + 1;
        self.current.set(current);
        self.peak.set(self.peak.get().max(current));
        Window { bits, live: self }
    }
}

/// The query evaluator. Borrows the indexes and the ontology state.
pub struct QueryExecutor<'a> {
    /// Term dictionary and postings — tag terms serve `HasTag` and the universe; attribute
    /// terms serve `HasKey` and `HasAttr`.
    pub terms: &'a TermIndex,
    /// Forward index — used by `HasTag { direct: true }`, forward `follow` and `Ne` scans.
    pub forward_index: &'a ForwardIndex,
    /// Ontology state — names the `_object` universe and the keys.
    pub ontology: &'a OntologyState,
    live: LiveWindows,
}

impl<'a> QueryExecutor<'a> {
    pub fn new(terms: &'a TermIndex, forward_index: &'a ForwardIndex, ontology: &'a OntologyState) -> Self {
        Self { terms, forward_index, ontology, live: LiveWindows::default() }
    }

    /// The objects matching `query`, by full id.
    pub fn evaluate(&self, query: &Query) -> Result<RoaringTreemap, QueryError> {
        trace!("query::evaluate {query:?}");
        let plan = self.compile(query)?;
        let mut result = RoaringTreemap::new();
        for window in windows(&plan) {
            let bits = self.eval_window(&plan, window);
            result.append(bits.bits.iter().map(|low| window << 16 | u64::from(low))).expect("windows ascend");
        }
        Ok(result)
    }

    /// The objects matching `query`, as ids.
    pub fn evaluate_full(&self, query: &Query) -> Result<Vec<ObjectId>, QueryError> {
        Ok(self.evaluate(query)?.iter().map(ObjectId::from_u64).collect())
    }

    /// The most windows evaluation has held at once.
    pub fn peak_windows(&self) -> usize {
        self.live.peak.get()
    }

    fn compile(&self, query: &Query) -> Result<Plan<'a>, QueryError> {
        Ok(match query {
            Query::HasTag { tag, direct: false } => Plan::Postings(self.terms.tag_objects(*tag)?.into_iter().collect()),
            // The postings hold derived members too; the forward entries say who carries it.
            Query::HasTag { tag, direct: true } => {
                let mut direct = RoaringTreemap::new();
                for raw in &self.terms.tag_members(*tag)? {
                    if self.forward_index.entry(ObjectId::from_u64(raw))?.is_some_and(|entry| entry.tags.contains(tag)) {
                        direct.insert(raw);
                    }
                }
                Plan::Owned(direct)
            }
            Query::HasKey(key) => Plan::Postings(self.terms.range_postings(*key, Bound::Unbounded, Bound::Unbounded)?),
            Query::HasAttr { key, op, value } => self.compile_attr(*key, *op, value)?,
            Query::Under { key, path } => Plan::Postings(self.terms.under_postings(*key, path)?),
            // The subjects with an edge to `target`: the relation term's postings.
            Query::Related { predicate, target } => Plan::Postings(match self.terms.relation_term_id(*predicate, *target)? {
                Some(term_id) => self.terms.term_objects(term_id)?.into_iter().collect(),
                None => Vec::new(),
            }),
            Query::And(queries) => Plan::And(queries.iter().map(|query| self.compile(query)).collect::<Result<_, _>>()?),
            Query::Or(queries) => Plan::Or(queries.iter().map(|query| self.compile(query)).collect::<Result<_, _>>()?),
            Query::Not(inner) => Plan::Not { universe: Box::new(self.universe()?), inner: Box::new(self.compile(inner)?) },
        })
    }

    fn compile_attr(&self, key: TagId, op: CmpOp, value: &Value) -> Result<Plan<'a>, QueryError> {
        Ok(match op {
            CmpOp::Eq => Plan::Postings(self.terms.lookup_postings(key, value)?.into_iter().collect()),
            CmpOp::Ne => {
                // TODO(QUERY3): a per-key index in place of the forward scan.
                Plan::Owned(self.objects_with_attr_key(key)? - self.terms.lookup(key, value)?)
            }
            CmpOp::Lt | CmpOp::Le | CmpOp::Gt | CmpOp::Ge => {
                if matches!(value, Value::Blob(_)) {
                    return Err(QueryError::UnsupportedCmpOp { op: "range over Blob values" });
                }
                let (lower, upper) = match op {
                    CmpOp::Lt => (Bound::Unbounded, Bound::Excluded(value)),
                    CmpOp::Le => (Bound::Unbounded, Bound::Included(value)),
                    CmpOp::Gt => (Bound::Excluded(value), Bound::Unbounded),
                    _ => (Bound::Included(value), Bound::Unbounded),
                };
                Plan::Postings(self.terms.range_postings(key, lower, upper)?)
            }
            CmpOp::Prefix => match value {
                Value::Text(prefix) => Plan::Postings(self.terms.prefix_postings(key, prefix)?),
                _ => Plan::Postings(Vec::new()),
            },
            CmpOp::Contains => match value {
                Value::Text(needle) => Plan::Postings(self.terms.contains_postings(key, needle)?),
                _ => Plan::Postings(Vec::new()),
            },
        })
    }

    /// The live objects: `_object`'s postings (SPECIFICATION-DESIGN§2.3). An ontology built
    /// without the core, which every pool has, takes every tag term's postings.
    fn universe(&self) -> Result<Plan<'a>, QueryError> {
        if let Some(&object_label) = self.ontology.names.get(SystemLabel::Object.name())
            && matches!(self.ontology.tags.get(&object_label).map(|def| &def.semantics), Some(TagSemantics::System(SystemLabel::Object)))
        {
            return Ok(Plan::Postings(self.terms.tag_objects(object_label)?.into_iter().collect()));
        }
        let mut postings = Vec::new();
        for tag in self.terms.tags()? {
            postings.extend(self.terms.tag_objects(tag)?);
        }
        Ok(Plan::Postings(postings))
    }

    fn eval_window(&self, plan: &Plan<'_>, window: u64) -> Window<'_> {
        match plan {
            Plan::Postings(postings) => {
                let mut bits = RoaringBitmap::new();
                for objects in postings {
                    bits |= window_bits(objects, window);
                }
                self.live.hold(bits)
            }
            Plan::Owned(objects) => self.live.hold(window_bits(objects, window)),
            Plan::And(plans) => {
                let mut plans = plans.iter();
                let Some(first) = plans.next() else {
                    return self.live.hold(RoaringBitmap::new());
                };
                let mut acc = self.eval_window(first, window);
                for plan in plans {
                    if acc.bits.is_empty() {
                        break;
                    }
                    let operand = self.eval_window(plan, window);
                    acc.bits &= &operand.bits;
                }
                acc
            }
            Plan::Or(plans) => {
                let mut acc = self.live.hold(RoaringBitmap::new());
                for plan in plans {
                    let operand = self.eval_window(plan, window);
                    acc.bits |= &operand.bits;
                }
                acc
            }
            Plan::Not { universe, inner } => {
                let mut acc = self.eval_window(universe, window);
                let excluded = self.eval_window(inner, window);
                acc.bits -= &excluded.bits;
                acc
            }
        }
    }

    /// Objects with relation term `(predicate, target)`, from forward entries.
    /// TODO(QUERY4): through the relation term's postings.
    /// Follow `predicate` edges from every object of `from` (QUERY-DESIGN "Post-operations",
    /// relation traversal): `Forward` gives their targets, read from their forward entries;
    /// `Reverse` gives the subjects with an edge to any of them, from the relation terms'
    /// postings.
    pub fn follow(&self, from: &RoaringTreemap, predicate: TagId, direction: Direction) -> Result<RoaringTreemap, QueryError> {
        let mut reached = RoaringTreemap::new();
        for raw in from {
            let oid = ObjectId::from_u64(raw);
            match direction {
                Direction::Forward => {
                    let Some(entry) = self.forward_index.entry(oid)? else { continue };
                    for term_id in &entry.terms {
                        if let Some((edge, target)) = self.terms.relation(*term_id)?
                            && edge == predicate
                        {
                            reached.insert(target.to_u64());
                        }
                    }
                }
                Direction::Reverse => {
                    if let Some(term_id) = self.terms.relation_term_id(predicate, oid)?
                        && let Some(subjects) = self.terms.term_objects(term_id)?
                    {
                        reached |= subjects.as_ref();
                    }
                }
            }
        }
        Ok(reached)
    }

    /// Objects asserting any value of `key`: the union of its values' postings.
    fn objects_with_attr_key(&self, key: TagId) -> Result<RoaringTreemap, QueryError> {
        Ok(self.terms.range(key, Bound::Unbounded, Bound::Unbounded)?)
    }
}

/// The windows `plan` can have members in, ascending.
fn windows(plan: &Plan<'_>) -> BTreeSet<u64> {
    match plan {
        Plan::Postings(postings) => postings.iter().flat_map(|objects| windows_of(objects)).collect(),
        Plan::Owned(objects) => windows_of(objects).into_iter().collect(),
        Plan::And(plans) => {
            let mut sets = plans.iter().map(windows);
            let first = sets.next().unwrap_or_default();
            sets.fold(first, |acc, set| acc.intersection(&set).copied().collect())
        }
        Plan::Or(plans) => plans.iter().flat_map(windows).collect(),
        Plan::Not { universe, .. } => windows(universe),
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        mimisbrunnr_index::{ForwardIndex, TermIndex},
        mimisbrunnr_ontology::{OntologyModule, OntologyState},
        mimisbrunnr_types::{ObjectId, TagId, Value},
    };

    fn t(id: u32) -> TagId {
        TagId::new(id)
    }
    fn oid(local: u64) -> ObjectId {
        ObjectId::from_parts(0, local)
    }

    /// Term postings as the tests fill them.
    #[derive(Default)]
    struct Terms(TermIndex);

    impl Terms {
        fn add_member(&mut self, tag: TagId, object: ObjectId) {
            self.0.add_tag_member(tag, object).unwrap();
        }
    }

    /// A bag of mock indices + ontology backing the executor.
    struct Fixture {
        tag: Terms,
        fwd: ForwardIndex,
        ont: OntologyState,
    }

    impl Fixture {
        fn new() -> Self {
            Self {
                tag: Terms::default(),
                fwd: ForwardIndex::new(),
                ont: OntologyState::new(),
            }
        }
        fn exec(&self) -> QueryExecutor<'_> {
            QueryExecutor::new(&self.tag.0, &self.fwd, &self.ont)
        }
        fn set(&mut self, key: TagId, value: Value, local: u64) {
            let term_id = self.tag.0.intern(key, &value).unwrap();
            self.tag.0.add_posting(term_id, oid(local)).unwrap();
            self.fwd.add_term(oid(local), term_id, 0).unwrap();
        }
        fn relate(&mut self, local: u64, predicate: TagId, target: ObjectId) {
            let term_id = self.tag.0.intern_relation(predicate, target).unwrap();
            self.tag.0.add_posting(term_id, oid(local)).unwrap();
            self.fwd.add_term(oid(local), term_id, 0).unwrap();
        }
    }

    fn label(name: &str) -> mimisbrunnr_types::TagDefinition {
        mimisbrunnr_types::TagDefinition {
            id: TagId::new(0),
            name: name.into(),
            semantics: mimisbrunnr_types::TagSemantics::Label,
            collection: Default::default(),
            key_options: Default::default(),
            implies: vec![],
            storage: None,
        }
    }

    fn install_chain(state: &mut OntologyState, names: &[&str], implications: &[(&str, &str)]) {
        let module = OntologyModule {
            id: "test".into(),
            version: "0.1.0".into(),
            name: "test".into(),
            tags: names.iter().map(|n| label(n)).collect(),
            implications: implications
                .iter()
                .map(|(a, b)| (a.to_string(), (*b).into()))
                .collect(),
            relations: vec![],
            value_rules: vec![],
        };
        state.install(module).unwrap();
    }

    fn bm_to_vec(objects: &RoaringTreemap) -> Vec<u32> {
        objects.iter().map(|id| id as u32).collect()
    }

    #[test]
    fn has_tag_round_trip() {
        let mut f = Fixture::new();
        f.tag.add_member(t(1), oid(1));
        f.tag.add_member(t(1), oid(2));
        f.tag.add_member(t(1), oid(3));
        f.tag.add_member(t(2), oid(2));
        f.tag.add_member(t(2), oid(3));
        f.tag.add_member(t(2), oid(4));

        let r = f.exec().evaluate(&Query::has_tag(t(1))).unwrap();
        assert_eq!(bm_to_vec(&r), vec![1, 2, 3]);
    }

    #[test]
    fn and_intersection() {
        let mut f = Fixture::new();
        f.tag.add_member(t(1), oid(1));
        f.tag.add_member(t(1), oid(2));
        f.tag.add_member(t(1), oid(3));
        f.tag.add_member(t(2), oid(2));
        f.tag.add_member(t(2), oid(3));
        f.tag.add_member(t(2), oid(4));

        let q = Query::And(vec![Query::has_tag(t(1)), Query::has_tag(t(2))]);
        let r = f.exec().evaluate(&q).unwrap();
        assert_eq!(bm_to_vec(&r), vec![2, 3]);
    }

    #[test]
    fn or_union() {
        let mut f = Fixture::new();
        f.tag.add_member(t(1), oid(1));
        f.tag.add_member(t(1), oid(2));
        f.tag.add_member(t(1), oid(3));
        f.tag.add_member(t(2), oid(2));
        f.tag.add_member(t(2), oid(3));
        f.tag.add_member(t(2), oid(4));

        let q = Query::Or(vec![Query::has_tag(t(1)), Query::has_tag(t(2))]);
        let r = f.exec().evaluate(&q).unwrap();
        assert_eq!(bm_to_vec(&r), vec![1, 2, 3, 4]);
    }

    #[test]
    fn not_against_universe() {
        let mut f = Fixture::new();
        for i in 1..=4 {
            f.tag.add_member(t(0), oid(i));
        }
        f.tag.add_member(t(1), oid(1));
        f.tag.add_member(t(1), oid(2));
        f.tag.add_member(t(1), oid(3));

        // Universe = {1,2,3,4} ; Not(HasTag(1)) = {4}
        let q = Query::Not(Box::new(Query::has_tag(t(1))));
        let r = f.exec().evaluate(&q).unwrap();
        assert_eq!(bm_to_vec(&r), vec![4]);
    }

    #[test]
    fn not_on_empty_universe_yields_empty() {
        let f = Fixture::new();
        let q = Query::Not(Box::new(Query::has_tag(t(99))));
        let r = f.exec().evaluate(&q).unwrap();
        assert!(r.is_empty());
    }

    #[test]
    fn has_attr_eq_round_trip() {
        let mut f = Fixture::new();
        let year = t(10);
        f.set(year, Value::Int(2024), 1);
        f.set(year, Value::Int(2024), 2);
        f.set(year, Value::Int(2023), 3);

        let q = Query::HasAttr {
            key: year,
            op: CmpOp::Eq,
            value: Value::Int(2024),
        };
        let r = f.exec().evaluate(&q).unwrap();
        assert_eq!(bm_to_vec(&r), vec![1, 2]);
    }

    #[test]
    fn has_attr_lt_via_the_term_dictionary() {
        let mut f = Fixture::new();
        let year = t(10);
        for y in 2020..2025i64 {
            f.set(year, Value::Int(y), y as u64);
        }
        let q = Query::HasAttr {
            key: year,
            op: CmpOp::Lt,
            value: Value::Int(2024),
        };
        let r = f.exec().evaluate(&q).unwrap();
        assert_eq!(bm_to_vec(&r), vec![2020, 2021, 2022, 2023]);
    }

    #[test]
    fn has_attr_gt_via_the_term_dictionary() {
        let mut f = Fixture::new();
        let year = t(10);
        for y in 2020..2025i64 {
            f.set(year, Value::Int(y), y as u64);
        }
        let q = Query::HasAttr {
            key: year,
            op: CmpOp::Gt,
            value: Value::Int(2022),
        };
        let r = f.exec().evaluate(&q).unwrap();
        assert_eq!(bm_to_vec(&r), vec![2023, 2024]);
    }

    #[test]
    fn has_attr_ne() {
        let mut f = Fixture::new();
        let key = t(10);
        // obj1=2024, obj2=2024, obj3=2023, in postings and forward entries.
        f.set(key, Value::Int(2024), 1);
        f.set(key, Value::Int(2024), 2);
        f.set(key, Value::Int(2023), 3);

        let q = Query::HasAttr {
            key,
            op: CmpOp::Ne,
            value: Value::Int(2024),
        };
        let r = f.exec().evaluate(&q).unwrap();
        assert_eq!(bm_to_vec(&r), vec![3]);
    }

    #[test]
    fn contains_matches_a_full_scan_with_and_without_n_grams() {
        let names = [
            "aphex twin",
            "twin peaks soundtrack, a text well past fourteen bytes",
            "boards of canada",
            "tw",
            "twinned",
            "",
        ];
        let patterns = ["twin", "tw", "t", "", "fourteen bytes", "canada", "zzz", "a", "n p", "aphex twin!"];
        for ngram in [0u8, 3] {
            let mut f = Fixture::new();
            f.tag.0.set_key_options(&std::collections::BTreeMap::from([(t(1), mimisbrunnr_types::KeyOptions { ngram, ..Default::default() })]));
            for (local, name) in names.iter().enumerate() {
                f.set(t(1), Value::Text((*name).into()), local as u64 + 1);
            }
            for pattern in patterns {
                let expected: Vec<u32> =
                    names.iter().enumerate().filter(|(_, name)| name.contains(pattern)).map(|(local, _)| local as u32 + 1).collect();
                let query = Query::HasAttr { key: t(1), op: CmpOp::Contains, value: Value::Text(pattern.into()) };
                assert_eq!(bm_to_vec(&f.exec().evaluate(&query).unwrap()), expected, "ngram {ngram}, `{pattern}`");
            }
        }
    }

    #[test]
    fn has_tag_reads_derived_members_and_direct_only_the_forward_entries() {
        let mut f = Fixture::new();
        // ontology: car implies vehicle.
        install_chain(&mut f.ont, &["car", "vehicle"], &[("car", "vehicle")]);
        let car = f.ont.names["car"];
        let vehicle = f.ont.names["vehicle"];

        // obj1 directly tagged car, so posted under vehicle too; obj2 directly tagged vehicle.
        f.tag.add_member(car, oid(1));
        f.tag.add_member(vehicle, oid(1));
        f.fwd.add_tag(oid(1), car, 0).unwrap();
        f.tag.add_member(vehicle, oid(2));
        f.fwd.add_tag(oid(2), vehicle, 0).unwrap();

        assert_eq!(bm_to_vec(&f.exec().evaluate(&Query::has_tag(vehicle)).unwrap()), vec![1, 2]);
        let direct = Query::HasTag { tag: vehicle, direct: true };
        assert_eq!(bm_to_vec(&f.exec().evaluate(&direct).unwrap()), vec![2], "obj1 only derives vehicle");
    }

    #[test]
    fn has_key_matches_any_value_of_the_key() {
        let mut f = Fixture::new();
        f.set(t(1), Value::Int(1), 1);
        f.set(t(1), Value::Int(2), 2);
        f.set(t(2), Value::Int(1), 3);
        assert_eq!(bm_to_vec(&f.exec().evaluate(&Query::HasKey(t(1))).unwrap()), vec![1, 2]);
    }

    #[test]
    fn related_reads_the_relation_terms_postings_not_forward_entries() {
        let mut f = Fixture::new();
        let pred = t(7);
        let target = oid(900);
        f.relate(1, pred, target);
        f.relate(2, pred, oid(901)); // different target
        f.relate(3, t(8), target); // different predicate
        // An edge known only to the postings: no forward entry is read.
        let term_id = f.tag.0.intern_relation(pred, target).unwrap();
        f.tag.0.add_posting(term_id, oid(4)).unwrap();
        let q = Query::Related { predicate: pred, target };
        assert_eq!(bm_to_vec(&f.exec().evaluate(&q).unwrap()), vec![1, 4]);
        assert!(f.exec().evaluate(&Query::Related { predicate: pred, target: oid(5) }).unwrap().is_empty());
    }

    #[test]
    fn follow_crosses_edges_in_both_directions() {
        let mut f = Fixture::new();
        let (derived_from, links) = (t(7), t(8));
        // 1 and 2 are derived from 10; 2 also from 11; 3 links to 10.
        f.relate(1, derived_from, oid(10));
        f.relate(2, derived_from, oid(10));
        f.relate(2, derived_from, oid(11));
        f.relate(3, links, oid(10));
        let exec = f.exec();
        let set = |locals: &[u64]| locals.iter().map(|local| oid(*local).to_u64()).collect::<RoaringTreemap>();
        let follow = |from: &[u64], predicate, direction| exec.follow(&set(from), predicate, direction).unwrap();
        assert_eq!(follow(&[2], derived_from, Direction::Forward), set(&[10, 11]));
        assert_eq!(follow(&[1, 3], derived_from, Direction::Forward), set(&[10]), "3's edge has another predicate");
        assert_eq!(follow(&[10], derived_from, Direction::Reverse), set(&[1, 2]));
        assert_eq!(follow(&[10, 11], links, Direction::Reverse), set(&[3]));
        assert!(follow(&[99], derived_from, Direction::Forward).is_empty());
    }

    #[test]
    fn evaluate_full_reconstructs_object_ids() {
        let mut f = Fixture::new();
        f.tag.add_member(t(1), oid(10));
        f.tag.add_member(t(1), oid(20));
        let ids = f.exec().evaluate_full(&Query::has_tag(t(1))).unwrap();
        let mut locals: Vec<u64> = ids.iter().map(|o| o.local_seq()).collect();
        locals.sort();
        assert_eq!(locals, vec![10, 20]);
    }

    #[test]
    fn complex_query_from_design_doc() {
        // "all portable electronics from 2024, not discontinued"
        let mut f = Fixture::new();
        let electronics = t(1);
        let portable = t(2);
        let discontinued = t(3);
        let year = t(10);

        for id in 1..=10u64 {
            f.tag.add_member(electronics, oid(id));
        }
        for id in [3u64, 5, 7, 8] {
            f.tag.add_member(portable, oid(id));
        }
        for id in [5u64, 7, 8, 9] {
            f.set(year, Value::Int(2024), id);
        }
        f.tag.add_member(discontinued, oid(7));

        let q = Query::And(vec![
            Query::has_tag(electronics),
            Query::has_tag(portable),
            Query::HasAttr {
                key: year,
                op: CmpOp::Eq,
                value: Value::Int(2024),
            },
            Query::Not(Box::new(Query::has_tag(discontinued))),
        ]);
        let r = f.exec().evaluate(&q).unwrap();
        assert_eq!(bm_to_vec(&r), vec![5, 8]);
    }

    #[test]
    fn full_width_ids_from_two_nodes_match_exactly() {
        let mut f = Fixture::new();
        let far = [
            ObjectId::from_parts(0, 7),
            ObjectId::from_parts(0, (1 << 32) + 7),
            ObjectId::from_parts(3, 7),
            ObjectId::from_parts(3, (1 << 40) + 9),
        ];
        for object in far {
            f.tag.add_member(t(1), object);
        }
        f.tag.add_member(t(2), far[1]);
        f.tag.add_member(t(2), far[3]);
        f.tag.add_member(t(2), ObjectId::from_parts(1, 7));
        let both = f.exec().evaluate_full(&Query::And(vec![Query::has_tag(t(1)), Query::has_tag(t(2))])).unwrap();
        assert_eq!(both, [far[1], far[3]]);
        let not_two = f.exec().evaluate_full(&Query::And(vec![Query::has_tag(t(1)), Query::Not(Box::new(Query::has_tag(t(2))))])).unwrap();
        assert_eq!(not_two, [far[0], far[2]]);
    }

    #[test]
    fn intersecting_two_million_object_terms_holds_a_bounded_number_of_containers() {
        let mut f = Fixture::new();
        for local in 0..1_000_000u64 {
            f.tag.add_member(t(1), oid(local * 2));
            f.tag.add_member(t(2), oid(local * 3));
        }
        let exec = f.exec();
        let result = exec.evaluate(&Query::And(vec![Query::has_tag(t(1)), Query::has_tag(t(2))])).unwrap();
        // Multiples of 6 below 2 000 000.
        assert_eq!(result.len(), 333_334);
        assert!(exec.peak_windows() <= 2, "held {} windows at once", exec.peak_windows());
    }
}
