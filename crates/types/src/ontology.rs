//! Ontology surface types (SPECIFICATION-DESIGN§3).
//!
//! These describe the *shape* of tag definitions and tag-to-tag relations.
//! The implication DAG, materialiser, and policy resolver live in
//! `mimisbrunnr-ontology`.

use serde::{Deserialize, Serialize};

use crate::{ids::TagId, storage_policy::StoragePolicy};

/// Permitted value type for an `Attribute` tag (SPECIFICATION-DESIGN§3.1). Maps 1:1 to
/// the variants of [`crate::Value`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ValueType {
    Text,
    Int,
    Float,
    Timestamp,
    Blob,
}

/// Kind of a tag (ONTOLOGY-DESIGN "Tags and attribute keys").
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TagSemantics {
    /// Bare label: `electronic`, `favorite`.
    Label,
    /// Key of `Attr(key, value)`: `artist = "Aphex Twin"`.
    Attribute { value_type: ValueType },
    /// A relation predicate naming edges `Relation(predicate, target)` (ONTOLOGY-DESIGN
    /// "Relation predicates"): `derived-from`, `part-of`.
    Predicate(PredicateOptions),
    /// A field of the object record, declared by the core ontology; never asserted, usable
    /// as a `Bucket` input (ONTOLOGY-DESIGN "Tags and attribute keys").
    RecordField(RecordField),
    /// A label the engine derives from the object record, declared by the core ontology;
    /// never asserted or removed.
    System(SystemLabel),
}

/// The object record fields the core ontology names (`TagRecord.record_field`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum RecordField {
    /// `size`: the plaintext length.
    Size,
    /// `created`: `created_ns`.
    Created,
    /// `modified`: `modified_ns`, the last content change.
    Modified,
    /// `changed`: the latest of `modified_ns`, the forward entry's `modified_ns` and
    /// `state_ns`.
    Changed,
}

impl RecordField {
    pub const ALL: [Self; 4] = [Self::Size, Self::Created, Self::Modified, Self::Changed];

    /// The core ontology's name for the field.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Size => "size",
            Self::Created => "created",
            Self::Modified => "modified",
            Self::Changed => "changed",
        }
    }

    /// The type of the field's values.
    pub const fn value_type(self) -> ValueType {
        match self {
            Self::Size => ValueType::Int,
            _ => ValueType::Timestamp,
        }
    }
}

/// The labels the engine derives from the object record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum SystemLabel {
    /// `_object`: the object is live.
    Object,
    /// `_presence:remote`: its content is held by other nodes only.
    PresenceRemote,
    /// `_writing`: a stream not yet closed.
    Writing,
}

impl SystemLabel {
    pub const ALL: [Self; 3] = [Self::Object, Self::PresenceRemote, Self::Writing];

    /// The core ontology's name for the label.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Object => "_object",
            Self::PresenceRemote => "_presence:remote",
            Self::Writing => "_writing",
        }
    }
}

/// What a relation predicate's declaration gives it (ONTOLOGY-DESIGN "Relation predicates").
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PredicateOptions {
    /// The name reading the same edges backwards: `produces` for `derived-from`.
    pub inverse: Option<String>,
    /// One stored edge reads both ways; no inverse name.
    pub symmetric: bool,
    /// `Related` and traversal follow the closure.
    pub transitive: bool,
    /// From a part to its whole: deleting the whole deletes its parts.
    pub composite: bool,
    /// The type of the one annotation each edge may carry.
    pub annotation: Option<ValueType>,
}

/// Collection flavour of a label or an attribute key (ONTOLOGY-DESIGN "Tags and attribute keys").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum Collection {
    /// Membership only.
    #[default]
    Plain,
    /// The label, or each value of the key, is a named group.
    Grouping,
    /// Each group keeps a user-defined order.
    Ordered,
    /// Each group keeps members ordered by a score.
    Ranked,
}

impl Collection {
    /// Whether each group keeps a sequence (INDEX-DESIGN§3.3): ordered and ranked.
    pub fn is_sequenced(self) -> bool {
        matches!(self, Self::Ordered | Self::Ranked)
    }
}

/// Options of an attribute key (ONTOLOGY-DESIGN "Attribute key options").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct KeyOptions {
    /// Values are paths split by this separator.
    pub hierarchy_sep: Option<char>,
    /// `Contains` uses n-gram postings of this length; 0 = none.
    pub ngram: u8,
    /// The key holds at most one value per object.
    pub single: bool,
}

/// Definition of a single tag in the ontology (SPECIFICATION-DESIGN§3.1).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TagDefinition {
    pub id: TagId,
    pub name: String,
    pub semantics: TagSemantics,
    #[serde(default)]
    pub collection: Collection,
    /// Attribute keys only; a label declares none.
    #[serde(default)]
    pub key_options: KeyOptions,
    pub implies: Vec<TagId>,
    /// Per-tag storage policy (SPECIFICATION-DESIGN§3.5). Most user-facing tags omit
    /// this; only tags meant to drive storage behaviour declare one.
    pub storage: Option<StoragePolicy>,
}

/// Tag-to-tag relation (SPECIFICATION-DESIGN§3.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum TagRelation {
    /// `child` "is-a" `parent`. (`car` ⇒ `vehicle`.)
    ImpliedBy,
    /// Presence demands the other tag be present too. (`usb-c` requires
    /// `electronics`.)
    Requires,
    /// Synonym: `laptop` = `notebook`.
    Alias,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semantics_round_trip() {
        for s in [
            TagSemantics::Label,
            TagSemantics::Attribute { value_type: ValueType::Int },
        ] {
            let mut buf = Vec::new();
            ciborium::ser::into_writer(&s, &mut buf).unwrap();
            let back: TagSemantics = ciborium::de::from_reader(buf.as_slice()).unwrap();
            assert_eq!(s, back);
        }
    }

    #[test]
    fn definition_round_trip() {
        let def = TagDefinition {
            id: TagId::new(42),
            name: "vm-disk".into(),
            semantics: TagSemantics::Attribute { value_type: ValueType::Text },
            collection: Collection::Ranked,
            key_options: KeyOptions { hierarchy_sep: Some('/'), ngram: 3, single: true },
            implies: vec![TagId::new(1), TagId::new(2)],
            storage: None,
        };
        let mut buf = Vec::new();
        ciborium::ser::into_writer(&def, &mut buf).unwrap();
        let back: TagDefinition = ciborium::de::from_reader(buf.as_slice()).unwrap();
        assert_eq!(def, back);
    }

    #[test]
    fn relation_variants_distinct() {
        let rs = [
            TagRelation::ImpliedBy,
            TagRelation::Requires,
            TagRelation::Alias,
        ];
        for (i, a) in rs.iter().enumerate() {
            for (j, b) in rs.iter().enumerate() {
                assert_eq!(i == j, a == b);
            }
        }
    }
}
