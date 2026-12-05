//! `CompiledModule` (ONTOLOGY-DESIGN§1): what a module source compiles to on the host
//! and what a device installs. Every tag is named by its `TagUid`; installing maps them to
//! the pool's `TagId`s.

use mimisbrunnr_types::cbor::{CborReader, CborWriter};

use crate::{
    error::OntologyError,
    records::{CompiledRule, ModuleRecord, TagRecord},
};

/// The `CompiledModule` layout version this build reads and writes.
pub const COMPILED_MODULE_VERSION: u64 = 1;

/// A compiled module: its module record, the tags it declares or shares, and its rules
/// and constraints.
#[derive(Clone, Debug, PartialEq)]
pub struct CompiledModule {
    pub module: ModuleRecord,
    pub tags: Vec<TagRecord>,
    pub rules: Vec<CompiledRule>,
}

impl CompiledModule {
    /// The module in canonical order — tags ascending by uid, rules by their encoding — with
    /// its digest set: the BLAKE3 of its encoding with the digest zeroed. Declaration order
    /// does not change what a module means, so it does not change the digest.
    pub fn sealed(mut self) -> Result<Self, OntologyError> {
        self.tags.sort_by_key(|tag| tag.uid);
        let mut keyed: Vec<(Vec<u8>, CompiledRule)> =
            self.rules.into_iter().map(|rule| Ok((rule.encode()?, rule))).collect::<Result<_, OntologyError>>()?;
        keyed.sort_by(|left, right| left.0.cmp(&right.0));
        self.rules = keyed.into_iter().map(|(_, rule)| rule).collect();
        self.module.digest = self.computed_digest()?;
        Ok(self)
    }

    fn computed_digest(&self) -> Result<[u8; 32], OntologyError> {
        let mut unsealed = self.clone();
        unsealed.module.digest = [0; 32];
        Ok(*blake3::hash(&unsealed.encode()?).as_bytes())
    }

    /// `[version, module: bytes, tags: [bytes], rules: [bytes]]`, each bytes element one
    /// record's own encoding.
    pub fn encode(&self) -> Result<Vec<u8>, OntologyError> {
        let mut writer = CborWriter::new();
        writer.array(4);
        writer.uint(COMPILED_MODULE_VERSION);
        writer.bytes(&self.module.encode());
        writer.array(self.tags.len());
        for tag in &self.tags {
            writer.bytes(&tag.encode());
        }
        writer.array(self.rules.len());
        for rule in &self.rules {
            writer.bytes(&rule.encode()?);
        }
        Ok(writer.into_bytes())
    }

    /// Decode a compiled module, refusing an unknown version or a digest that does not match.
    pub fn decode(bytes: &[u8]) -> Result<Self, OntologyError> {
        let mut reader = CborReader::new(bytes);
        let elements = reader.array()?;
        if elements != 4 {
            return Err(OntologyError::CompiledModule("not a four-element CompiledModule"));
        }
        if reader.uint()? != COMPILED_MODULE_VERSION {
            return Err(OntologyError::CompiledModule("unknown CompiledModule version"));
        }
        let module = ModuleRecord::decode(reader.bytes()?)?;
        let tag_count = reader.array()?;
        let tags = (0..tag_count).map(|_| Ok(TagRecord::decode(reader.bytes()?)?)).collect::<Result<_, OntologyError>>()?;
        let rule_count = reader.array()?;
        let rules = (0..rule_count).map(|_| Ok(CompiledRule::decode(reader.bytes()?)?)).collect::<Result<_, OntologyError>>()?;
        reader.finish()?;
        let compiled = Self { module, tags, rules };
        if compiled.computed_digest()? != compiled.module.digest {
            return Err(OntologyError::CompiledModule("digest does not match the compiled module"));
        }
        Ok(compiled)
    }
}

#[cfg(test)]
mod tests {
    use mimisbrunnr_types::{Collection, KeyOptions, TagDefinition, TagId, TagSemantics};

    use super::*;
    use crate::{OntologyModule, OntologyState};

    fn label(name: &str) -> TagDefinition {
        TagDefinition {
            id: TagId::new(0),
            name: name.into(),
            semantics: TagSemantics::Label,
            collection: Collection::Plain,
            key_options: KeyOptions::default(),
            implies: Vec::new(),
            storage: None,
        }
    }

    #[test]
    fn compiled_module_round_trips_installs_and_a_wrong_digest_or_version_fails() {
        let module = OntologyModule {
            id: "music".into(),
            version: "1.0.0".into(),
            name: "Melodies".into(),
            tags: vec![label("flac"), label("audio")],
            implications: vec![("flac".into(), "audio".into())],
            relations: Vec::new(),
            value_rules: Vec::new(),
        };
        let compiled = module.compile().unwrap();
        let bytes = compiled.encode().unwrap();
        let decoded = CompiledModule::decode(&bytes).unwrap();
        assert_eq!(decoded, compiled);

        let mut state = OntologyState::new();
        state.install_compiled(decoded, "test").unwrap();
        assert!(state.dag.is_a(state.names["flac"], state.names["audio"]), "installed with no source parser linked");

        let name_at = bytes.windows(8).position(|window| window == b"Melodies").unwrap();
        let mut tampered = bytes.clone();
        tampered[name_at] = b'm';
        assert!(matches!(CompiledModule::decode(&tampered), Err(OntologyError::CompiledModule(_))));
        let mut newer = bytes;
        newer[1] = 2; // the version follows the array header
        assert!(matches!(CompiledModule::decode(&newer), Err(OntologyError::CompiledModule(_))));
    }
}
