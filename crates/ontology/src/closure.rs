//! Closure tables (INDEX-DESIGN§2.4): for every tag, the tags it implies
//! and the tags implying it, transitively. Derived from the rules, never
//! persisted; rebuilt at mount and whenever the rules change.

use std::collections::{BTreeSet, HashMap};

use mimisbrunnr_types::TagId;

use crate::implication_dag::ImplicationDag;

/// `ancestors[t]` and `descendants[t]` as ascending arrays.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClosureTables {
    ancestors: HashMap<TagId, Vec<TagId>>,
    descendants: HashMap<TagId, Vec<TagId>>,
}

impl ClosureTables {
    /// The tables of `dag`'s implications.
    pub fn build(dag: &ImplicationDag) -> Self {
        let mut tables = Self::default();
        for tag in dag.tags() {
            let ancestors: Vec<TagId> = dag.closure(&[tag]).into_iter().filter(|other| *other != tag).collect();
            for ancestor in &ancestors {
                tables.descendants.entry(*ancestor).or_default().push(tag);
            }
            if !ancestors.is_empty() {
                tables.ancestors.insert(tag, ancestors);
            }
        }
        tables.descendants.values_mut().for_each(|descendants| descendants.sort());
        tables
    }

    /// Every tag `tag` implies, transitively, ascending.
    pub fn ancestors(&self, tag: TagId) -> &[TagId] {
        self.ancestors.get(&tag).map_or(&[], Vec::as_slice)
    }

    /// Every tag implying `tag`, transitively, ascending.
    pub fn descendants(&self, tag: TagId) -> &[TagId] {
        self.descendants.get(&tag).map_or(&[], Vec::as_slice)
    }

    /// `G(D)`: the tags themselves and everything they imply.
    pub fn closure(&self, tags: impl IntoIterator<Item = TagId>) -> BTreeSet<TagId> {
        let mut closure = BTreeSet::new();
        for tag in tags {
            closure.insert(tag);
            closure.extend(self.ancestors(tag).iter().copied());
        }
        closure
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(id: u32) -> TagId {
        TagId::new(id)
    }

    #[test]
    fn ancestors_and_descendants_are_transitive_and_sorted() {
        // flac → audio → media; mp3 → audio; photo → media
        let mut dag = ImplicationDag::new();
        (1..=5).for_each(|id| dag.add_tag(t(id)));
        for (from, to) in [(1, 2), (2, 3), (4, 2), (5, 3)] {
            dag.add_implication(t(from), t(to)).unwrap();
        }
        let tables = ClosureTables::build(&dag);
        assert_eq!(tables.ancestors(t(1)), [t(2), t(3)]);
        assert_eq!(tables.ancestors(t(3)), []);
        assert_eq!(tables.descendants(t(3)), [t(1), t(2), t(4), t(5)]);
        assert_eq!(tables.descendants(t(2)), [t(1), t(4)]);
        assert_eq!(tables.closure([t(1), t(5)]), BTreeSet::from([t(1), t(2), t(3), t(5)]));
        assert_eq!(tables.closure([t(99)]), BTreeSet::from([t(99)]), "an unknown tag is its own closure");
    }
}
