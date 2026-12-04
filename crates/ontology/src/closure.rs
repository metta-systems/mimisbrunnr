//! Closure tables (INDEX-DESIGN§2.4): for every tag, the tags it implies
//! and the tags implying it, transitively. Derived from the rules, never
//! persisted; rebuilt at mount and whenever the rules change.

use std::collections::{BTreeSet, HashMap};

use mimisbrunnr_types::{TagId, Value};

use crate::{
    implication_dag::ImplicationDag,
    value_rules::{Term, ValueRule, bucket},
};

/// `ancestors[t]` and `descendants[t]` as ascending arrays, and the rules over attribute
/// values: `value_rules[key]` and the values each tag's `Implies` derives.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ClosureTables {
    ancestors: HashMap<TagId, Vec<TagId>>,
    descendants: HashMap<TagId, Vec<TagId>>,
    /// The `ValueImplies` and `Bucket` rules reading key `key`.
    value_rules: HashMap<TagId, Vec<ValueRule>>,
    /// The attribute values tag `t`'s own `Implies` rules derive.
    tag_values: HashMap<TagId, Vec<(TagId, Value)>>,
}

/// What the rules derive for an object (INDEX-DESIGN§2.4): `G(D)`, every tag it has, and
/// `B(D) ∪ A(D)`, the attribute values.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Derived {
    pub tags: BTreeSet<TagId>,
    pub values: Vec<(TagId, Value)>,
}

impl ClosureTables {
    /// The tables of `dag`'s implications and of `value_rules`.
    pub fn build_with(dag: &ImplicationDag, value_rules: &[ValueRule]) -> Self {
        let mut tables = Self::build(dag);
        for rule in value_rules {
            match rule {
                ValueRule::ImpliesValue { from, key, value } => {
                    tables.tag_values.entry(*from).or_default().push((*key, value.clone()));
                }
                ValueRule::ValueImplies { key, .. } | ValueRule::Bucket { key, .. } => {
                    tables.value_rules.entry(*key).or_default().push(rule.clone());
                }
                ValueRule::Requires { .. } | ValueRule::RelationTarget { .. } => {}
            }
        }
        tables
    }

    /// Whether any rule reads or derives attribute values.
    pub fn has_value_rules(&self) -> bool {
        !self.value_rules.is_empty() || !self.tag_values.is_empty()
    }

    /// The closure of direct tags `tags` and direct attribute values `values`, in the fixed
    /// single-pass order: `Bucket` over direct values, then `ValueImplies` over direct and
    /// bucketed values, then `Implies` (INDEX-DESIGN§2.4). Values derived are terminal.
    pub fn derive(&self, tags: impl IntoIterator<Item = TagId>, values: &[(TagId, Value)]) -> Derived {
        let mut derived_values: Vec<(TagId, Value)> = Vec::new();
        let push = |values: &mut Vec<(TagId, Value)>, key: TagId, value: Value| {
            if !values.iter().any(|(known_key, known)| *known_key == key && *known == value) {
                values.push((key, value));
            }
        };
        // B(D)
        for (key, value) in values {
            for rule in self.value_rules.get(key).into_iter().flatten() {
                if let ValueRule::Bucket { out_key, granularity, .. } = rule
                    && let Some(bucketed) = bucket(value, *granularity)
                {
                    push(&mut derived_values, *out_key, bucketed);
                }
            }
        }
        // V(D) and its values in A(D), over D ∪ B(D).
        let mut tags: BTreeSet<TagId> = tags.into_iter().collect();
        let inputs: Vec<(TagId, Value)> = values.iter().cloned().chain(derived_values.iter().cloned()).collect();
        for (key, value) in &inputs {
            for rule in self.value_rules.get(key).into_iter().flatten() {
                match rule {
                    ValueRule::ValueImplies { value: matched, to: Term::Tag(tag), .. } if matched == value => {
                        tags.insert(*tag);
                    }
                    ValueRule::ValueImplies { value: matched, to: Term::Value(out_key, out_value), .. } if matched == value => {
                        push(&mut derived_values, *out_key, out_value.clone());
                    }
                    _ => {}
                }
            }
        }
        // G(D), then the values its tags' `Implies` derive.
        let tags = self.closure(tags);
        for tag in &tags {
            for (key, value) in self.tag_values.get(tag).into_iter().flatten() {
                push(&mut derived_values, *key, value.clone());
            }
        }
        Derived { tags, values: derived_values }
    }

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

    #[test]
    fn derivation_runs_bucket_then_value_implies_then_implies_and_derived_values_are_terminal() {
        // flac(1) → audio(2); mime(10) = audio/flac → flac; released(11) → released-month(12);
        // released-month = 2026-11 → november(3); audio → kind(13) = sound;
        // kind = sound → never(4) — must not fire, kind = sound being derived.
        let mut dag = ImplicationDag::new();
        (1..=4).for_each(|id| dag.add_tag(t(id)));
        dag.add_implication(t(1), t(2)).unwrap();
        let text = |label: &str| Value::Text(label.into());
        let rules = [
            ValueRule::ValueImplies { key: t(10), value: text("audio/flac"), to: Term::Tag(t(1)) },
            ValueRule::Bucket { key: t(11), out_key: t(12), granularity: crate::value_rules::GRANULARITY_MONTH },
            ValueRule::ValueImplies { key: t(12), value: text("2026-11"), to: Term::Tag(t(3)) },
            ValueRule::ImpliesValue { from: t(2), key: t(13), value: text("sound") },
            ValueRule::ValueImplies { key: t(13), value: text("sound"), to: Term::Tag(t(4)) },
        ];
        let tables = ClosureTables::build_with(&dag, &rules);
        let november = Value::Timestamp(20_760 * 86_400_000_000_000);
        let derived = tables.derive([], &[(t(10), text("audio/flac")), (t(11), november)]);
        assert_eq!(derived.tags, BTreeSet::from([t(1), t(2), t(3)]));
        assert_eq!(derived.values, [(t(12), text("2026-11")), (t(13), text("sound"))]);
        let direct = tables.derive([], &[(t(13), text("sound"))]);
        assert_eq!(direct.tags, BTreeSet::from([t(4)]), "a value asserted directly matches the rule");
    }
}
