//! Query algebra (SPECIFICATION-DESIGN§2.3). Pure data — the executor lives in
//! `mimisbrunnr-query`.

use serde::{Deserialize, Serialize};

use crate::{
    ObjectId, TagId, TagUid, TypesError, Value,
    cbor::{CborReader, CborWriter},
};

/// The `TagId` a stored query decodes to for a `TagUid` the ontology does
/// not know: never allocated, so such an operand matches nothing
/// (QUERY-DESIGN§1.2).
pub const UNKNOWN_TAG: TagId = TagId::new(0);

/// Comparison operators for [`Query::HasAttr`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CmpOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    /// Lexicographic prefix match (text only).
    Prefix,
    /// Substring match (text only).
    Contains,
}

/// A query over the object space, evaluated via bitmap algebra.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Query {
    /// Objects that carry `tag`: directly or derived when `direct` is false (postings hold
    /// every member a rule derives), directly when true.
    HasTag { tag: TagId, direct: bool },
    /// Objects that hold any value of attribute key `key`.
    HasKey(TagId),
    /// Objects whose attribute `key` compares against `value` via `op`.
    HasAttr { key: TagId, op: CmpOp, value: Value },
    /// Objects related to `target` via `predicate`.
    Related { predicate: TagId, target: ObjectId },
    /// Hierarchical keys: objects whose `key` value is `path` or anything below it.
    Under { key: TagId, path: Value },
    /// Intersection.
    And(Vec<Query>),
    /// Union.
    Or(Vec<Query>),
    /// Complement within the live objects (`_object`).
    Not(Box<Query>),
}

impl CmpOp {
    const ALL: [CmpOp; 8] = [
        CmpOp::Eq,
        CmpOp::Ne,
        CmpOp::Lt,
        CmpOp::Le,
        CmpOp::Gt,
        CmpOp::Ge,
        CmpOp::Prefix,
        CmpOp::Contains,
    ];
}

impl Query {
    /// `HasTag { tag, direct: false }`: the objects that carry `tag`, directly or derived.
    pub const fn has_tag(tag: TagId) -> Self {
        Query::HasTag { tag, direct: false }
    }

    /// Write the stored form (QUERY-DESIGN§1.2), naming tags by the uid
    /// `uid_of` gives.
    pub fn encode_stored(
        &self,
        writer: &mut CborWriter,
        uid_of: &dyn Fn(TagId) -> Option<TagUid>,
    ) -> Result<(), TypesError> {
        let uid = |tag: TagId| uid_of(tag).ok_or(TypesError::TagWithoutUid(tag.raw()));
        match self {
            Query::HasTag { tag, direct } => {
                writer.variant(0, 2);
                writer.bytes(&uid(*tag)?.0);
                writer.bool(*direct);
            }
            Query::HasKey(key) => {
                writer.variant(1, 1);
                writer.bytes(&uid(*key)?.0);
            }
            Query::HasAttr { key, op, value } => {
                writer.variant(2, 3);
                writer.bytes(&uid(*key)?.0);
                writer.uint(CmpOp::ALL.iter().position(|candidate| candidate == op).expect("listed") as u64);
                value.encode(writer)?;
            }
            Query::Under { key, path } => {
                writer.variant(3, 2);
                writer.bytes(&uid(*key)?.0);
                path.encode(writer)?;
            }
            Query::Related { predicate, target } => {
                writer.variant(4, 2);
                writer.bytes(&uid(*predicate)?.0);
                writer.uint(target.to_u64());
            }
            Query::And(operands) | Query::Or(operands) => {
                writer.variant(if matches!(self, Query::And(_)) { 5 } else { 6 }, 1);
                writer.array(operands.len());
                for operand in operands {
                    operand.encode_stored(writer, uid_of)?;
                }
            }
            Query::Not(operand) => {
                writer.variant(7, 1);
                operand.encode_stored(writer, uid_of)?;
            }
        }
        Ok(())
    }

    /// Read one stored query, resolving uids through `tag_of`; a uid it does
    /// not know becomes [`UNKNOWN_TAG`].
    pub fn decode_stored(
        reader: &mut CborReader<'_>,
        tag_of: &dyn Fn(TagUid) -> Option<TagId>,
    ) -> Result<Self, TypesError> {
        let tag = |reader: &mut CborReader<'_>| -> Result<TagId, TypesError> {
            let bytes = reader.bytes()?;
            let uid: [u8; 16] = bytes.try_into().map_err(|_| TypesError::WrongElementCount {
                type_name: "TagUid",
                expected: 16,
                found: bytes.len(),
            })?;
            Ok(tag_of(TagUid(uid)).unwrap_or(UNKNOWN_TAG))
        };
        let (index, fields) = reader.variant()?;
        let expected = match index {
            0 | 3 | 4 => 2,
            2 => 3,
            1 | 5..=7 => 1,
            _ => return Err(TypesError::UnknownVariant { type_name: "Query", index }),
        };
        if fields != expected {
            return Err(TypesError::WrongElementCount { type_name: "Query", expected, found: fields });
        }
        Ok(match index {
            0 => Query::HasTag { tag: tag(reader)?, direct: reader.bool()? },
            1 => Query::HasKey(tag(reader)?),
            2 => {
                let key = tag(reader)?;
                let op_index = reader.uint()?;
                let op = *CmpOp::ALL
                    .get(op_index as usize)
                    .ok_or(TypesError::UnknownVariant { type_name: "CmpOp", index: op_index })?;
                Query::HasAttr { key, op, value: Value::decode(reader)? }
            }
            3 => Query::Under { key: tag(reader)?, path: Value::decode(reader)? },
            4 => Query::Related { predicate: tag(reader)?, target: ObjectId::from_u64(reader.uint()?) },
            5 | 6 => {
                let count = reader.array()?;
                let operands = (0..count).map(|_| Query::decode_stored(reader, tag_of)).collect::<Result<_, _>>()?;
                if index == 5 { Query::And(operands) } else { Query::Or(operands) }
            }
            _ => Query::Not(Box::new(Query::decode_stored(reader, tag_of)?)),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uid_of(tag: TagId) -> Option<TagUid> {
        (tag.raw() != 99).then(|| TagUid([tag.raw() as u8; 16]))
    }

    fn tag_of(uid: TagUid) -> Option<TagId> {
        (uid.0[0] != 50).then(|| TagId::new(u32::from(uid.0[0])))
    }

    fn stored(query: &Query) -> Vec<u8> {
        let mut writer = CborWriter::new();
        query.encode_stored(&mut writer, &uid_of).unwrap();
        writer.into_bytes()
    }

    fn loaded(bytes: &[u8]) -> Result<Query, TypesError> {
        let mut reader = CborReader::new(bytes);
        let query = Query::decode_stored(&mut reader, &tag_of)?;
        reader.finish()?;
        Ok(query)
    }

    fn uid_bytes(tag: u8) -> Vec<u8> {
        let mut bytes = vec![0x50];
        bytes.extend([tag; 16]);
        bytes
    }

    #[test]
    fn every_variant_has_fixed_stored_bytes_and_round_trips() {
        let has_tag = [vec![0x83, 0x00], uid_bytes(1), vec![0xf4]].concat();
        let has_attr = [vec![0x84, 0x02], uid_bytes(2), vec![0x04, 0x82, 0x01, 0x18, 0x2a]].concat();
        let related = [vec![0x83, 0x04], uid_bytes(3), vec![0x07]].concat();
        let cases: Vec<(Query, Vec<u8>)> = vec![
            (Query::has_tag(TagId::new(1)), has_tag.clone()),
            (Query::HasTag { tag: TagId::new(1), direct: true }, [vec![0x83, 0x00], uid_bytes(1), vec![0xf5]].concat()),
            (Query::HasKey(TagId::new(5)), [vec![0x82, 0x01], uid_bytes(5)].concat()),
            (Query::HasAttr { key: TagId::new(2), op: CmpOp::Gt, value: Value::Int(42) }, has_attr.clone()),
            (Query::Related { predicate: TagId::new(3), target: ObjectId::from_u64(7) }, related.clone()),
            // Under: [3, key, path]; the path "/a" as the Value encoding [0, "/a"].
            (
                Query::Under { key: TagId::new(4), path: Value::Text("/a".into()) },
                [vec![0x83, 0x03], uid_bytes(4), vec![0x82, 0x00, 0x62, b'/', b'a']].concat(),
            ),
            (
                Query::And(vec![Query::has_tag(TagId::new(1)), Query::HasAttr { key: TagId::new(2), op: CmpOp::Gt, value: Value::Int(42) }]),
                [vec![0x82, 0x05, 0x82], has_tag.clone(), has_attr.clone()].concat(),
            ),
            (Query::Or(vec![]), vec![0x82, 0x06, 0x80]),
            (Query::Not(Box::new(Query::has_tag(TagId::new(1)))), [vec![0x82, 0x07], has_tag.clone()].concat()),
        ];
        for (query, expected) in cases {
            assert_eq!(stored(&query), expected, "{query:?}");
            assert_eq!(loaded(&expected).unwrap(), query);
        }
        // Every CmpOp takes its listed index.
        for (index, op) in CmpOp::ALL.into_iter().enumerate() {
            let bytes = stored(&Query::HasAttr { key: TagId::new(2), op, value: Value::Int(42) });
            assert_eq!(bytes[19], index as u8);
        }
    }

    #[test]
    fn malformed_stored_queries_are_defined_errors() {
        let mut writer = CborWriter::new();
        assert!(matches!(
            Query::has_tag(TagId::new(99)).encode_stored(&mut writer, &uid_of),
            Err(TypesError::TagWithoutUid(99))
        ));
        assert!(matches!(loaded(&[0x82, 0x08, 0x00]), Err(TypesError::UnknownVariant { index: 8, .. })));
        assert!(matches!(loaded(&[0x83, 0x01, 0x40, 0x40]), Err(TypesError::WrongElementCount { .. })));
        let mut bad_op = [vec![0x84, 0x02], uid_bytes(2), vec![0x08, 0x82, 0x01, 0x01]].concat();
        assert!(matches!(loaded(&bad_op), Err(TypesError::UnknownVariant { type_name: "CmpOp", .. })));
        bad_op[0] = 0x83; // wrong element count for HasAttr
        assert!(matches!(loaded(&bad_op), Err(TypesError::WrongElementCount { .. })));
        let short_uid = [0x83, 0x00, 0x42, 1, 2, 0xf4];
        assert!(matches!(loaded(&short_uid), Err(TypesError::WrongElementCount { type_name: "TagUid", .. })));
    }

    #[test]
    fn an_unknown_uid_loads_as_a_tag_that_matches_nothing() {
        let bytes = [vec![0x82, 0x07, 0x83, 0x00], uid_bytes(50), vec![0xf4]].concat();
        assert_eq!(loaded(&bytes).unwrap(), Query::Not(Box::new(Query::has_tag(UNKNOWN_TAG))));
    }

    #[test]
    fn query_derives() {
        // Compile-time check the contract-mandated derives.
        fn assert_traits<T: Clone + std::fmt::Debug + PartialEq + Serialize>() {}
        assert_traits::<Query>();
        assert_traits::<CmpOp>();
    }

    #[test]
    fn compound_query_serde_round_trip() {
        let q = Query::And(vec![
            Query::has_tag(TagId::new(1)),
            Query::HasAttr {
                key: TagId::new(10),
                op: CmpOp::Eq,
                value: Value::Int(2024),
            },
            Query::Not(Box::new(Query::has_tag(TagId::new(3)))),
            Query::HasTag { tag: TagId::new(99), direct: true },
            Query::HasKey(TagId::new(10)),
            Query::Or(vec![
                Query::has_tag(TagId::new(20)),
                Query::Related {
                    predicate: TagId::new(7),
                    target: ObjectId::from_parts(1, 42),
                },
            ]),
        ]);
        let mut buf = Vec::new();
        ciborium::ser::into_writer(&q, &mut buf).unwrap();
        let back: Query = ciborium::de::from_reader(buf.as_slice()).unwrap();
        assert_eq!(q, back);
    }

    #[test]
    fn cmp_op_variants_distinct() {
        let ops = [
            CmpOp::Eq, CmpOp::Ne, CmpOp::Lt, CmpOp::Le,
            CmpOp::Gt, CmpOp::Ge, CmpOp::Prefix, CmpOp::Contains,
        ];
        for (i, a) in ops.iter().enumerate() {
            for (j, b) in ops.iter().enumerate() {
                assert_eq!(i == j, a == b);
            }
        }
    }
}
