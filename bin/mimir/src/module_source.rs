//! Module sources on the host (ONTOLOGY-DESIGN "CLI"): `compile`, `create-module`,
//! `add-tag`, `add-rule` touch no pool; `export` writes an installed module back out as
//! source.

use std::{fmt::Write as _, io::Write, path::Path};

use mimisbrunnr::{
    ontology::{
        CompiledModule, GRANULARITY_DAY, GRANULARITY_HOUR, GRANULARITY_MONTH, GRANULARITY_POW2_BASE, GRANULARITY_WEEK,
        GRANULARITY_YEAR, OntologyState, Term, ValueRule,
    },
    types::{ChunkingAlgo, Collection, CompressionAlgo, EncryptionMode, TagId, TagSemantics, Value, ValueType},
};

use crate::commands::{CommandError, CommandResult};

/// A TOML basic string.
fn quoted(text: &str) -> String {
    let mut quoted = String::with_capacity(text.len() + 2);
    quoted.push('"');
    for character in text.chars() {
        match character {
            '"' => quoted.push_str("\\\""),
            '\\' => quoted.push_str("\\\\"),
            '\n' => quoted.push_str("\\n"),
            control if control.is_control() => {
                let _ = write!(quoted, "\\u{:04X}", u32::from(control));
            }
            other => quoted.push(other),
        }
    }
    quoted.push('"');
    quoted
}

/// `compile <source> [-o <file>]`: the compiled module, written to `output` or beside the
/// source with the `.compiled` extension.
pub fn run_compile<W: Write>(out: &mut W, source: &Path, output: Option<&Path>) -> CommandResult {
    let compiled = mimisbrunnr_ontology_compiler::compile(&std::fs::read_to_string(source)?)?;
    let output = output.map_or_else(|| source.with_extension("compiled"), Path::to_path_buf);
    std::fs::write(&output, compiled.encode()?)?;
    let digest: String = compiled.module.digest.iter().map(|byte| format!("{byte:02x}")).collect();
    writeln!(out, "compiled module={} digest={digest} file={}", compiled.module.id, output.display())?;
    Ok(())
}

/// A module file `path` holds: a compiled module, or a source to compile.
pub fn read_module(path: &Path) -> Result<CompiledModule, CommandError> {
    let bytes = std::fs::read(path)?;
    match std::str::from_utf8(&bytes) {
        Ok(source) => Ok(mimisbrunnr_ontology_compiler::compile(source)?),
        Err(_) => Ok(CompiledModule::decode(&bytes)?),
    }
}

/// `create-module <id> <file>`: a source declaring module `id` and nothing else yet.
pub fn run_create_module<W: Write>(out: &mut W, id: &str, file: &Path) -> CommandResult {
    if file.exists() {
        return Err(CommandError::BadArg(format!("{} exists", file.display())));
    }
    std::fs::write(file, format!("[module]\nid = {}\nversion = \"0.1.0\"\nname = {}\n", quoted(id), quoted(id)))?;
    writeln!(out, "created module={id} file={}", file.display())?;
    Ok(())
}

/// Append `block` to source `file`, which must still parse afterwards.
fn append(file: &Path, block: &str) -> CommandResult {
    let mut source = std::fs::read_to_string(file)?;
    source.push('\n');
    source.push_str(block);
    mimisbrunnr_ontology_compiler::parse(&source)?;
    std::fs::write(file, source)?;
    Ok(())
}

/// `add-tag <file> <name> [--kind label|attribute|predicate] [--value-type …]`.
pub fn run_add_tag<W: Write>(out: &mut W, file: &Path, name: &str, kind: &str, value_type: Option<&str>) -> CommandResult {
    let mut block = format!("[[tags]]\nname = {}\nkind = {}\n", quoted(name), quoted(kind));
    if let Some(value_type) = value_type {
        let _ = writeln!(block, "value_type = {}", quoted(value_type));
    }
    append(file, &block)?;
    writeln!(out, "added tag={name} kind={kind} file={}", file.display())?;
    Ok(())
}

/// `add-rule <file> <from> <to>`: an `implies` rule.
pub fn run_add_rule<W: Write>(out: &mut W, file: &Path, from: &str, to: &str) -> CommandResult {
    append(file, &format!("[[rules]]\nkind = \"implies\"\nfrom = {}\nto = {}\n", quoted(from), quoted(to)))?;
    writeln!(out, "added rule {from} -> {to} file={}", file.display())?;
    Ok(())
}

/// A value as source text: rules carry their values as text, parsed as the key's type.
fn value_text(value: &Value) -> String {
    match value {
        Value::Text(text) => text.clone(),
        Value::Int(number) | Value::Timestamp(number) => number.to_string(),
        Value::Float(number) => number.to_string(),
        Value::Blob(bytes) => String::from_utf8_lossy(bytes).into_owned(),
    }
}

fn value_type_name(value_type: ValueType) -> &'static str {
    match value_type {
        ValueType::Text => "text",
        ValueType::Int => "int",
        ValueType::Float => "float",
        ValueType::Timestamp => "timestamp",
        ValueType::Blob => "blob",
    }
}

fn granularity_name(granularity: u64) -> String {
    match granularity {
        GRANULARITY_YEAR => "year".into(),
        GRANULARITY_MONTH => "month".into(),
        GRANULARITY_WEEK => "week".into(),
        GRANULARITY_DAY => "day".into(),
        GRANULARITY_HOUR => "hour".into(),
        code => format!("pow2-{}", code - GRANULARITY_POW2_BASE),
    }
}

/// Write an installed module back out as source (`export <module> [-o <file>]`). Its own
/// tags are named bare, other modules' tags qualified.
pub fn export_source(ontology: &OntologyState, module_id: &str) -> Result<String, CommandError> {
    let record =
        ontology.installed_modules.get(module_id).ok_or_else(|| CommandError::NotFound(format!("module {module_id}")))?;
    let mut tags = record.installed_tags.clone();
    tags.sort();
    let name_of = |tag: TagId| {
        let qualified = ontology.qualified_name(tag);
        match qualified.split_once(':') {
            Some((owner, bare)) if owner == module_id => bare.to_owned(),
            _ => qualified,
        }
    };
    let term = |term: &Term| match term {
        Term::Tag(tag) => quoted(&name_of(*tag)),
        Term::Value(key, value) => format!("{{ key = {}, value = {} }}", quoted(&name_of(*key)), quoted(&value_text(value))),
    };

    let mut source = String::new();
    let _ = writeln!(source, "[module]\nid = {}\nversion = {}\nname = {}", quoted(&record.id), quoted(&record.version), quoted(&record.name));
    if record.core {
        source.push_str("core = true\n");
    }
    if !record.requires.is_empty() {
        source.push_str("\n[requires]\n");
        for (dependency, requirement) in &record.requires {
            let _ = writeln!(source, "{} = {}", quoted(dependency), quoted(requirement));
        }
    }
    for &tag in &tags {
        let Some(def) = ontology.tags.get(&tag) else { continue };
        let _ = write!(source, "\n[[tags]]\nname = {}\n", quoted(&name_of(tag)));
        match &def.semantics {
            TagSemantics::Label => {}
            TagSemantics::Attribute { value_type } => {
                let _ = writeln!(source, "kind = \"attribute\"\nvalue_type = {}", quoted(value_type_name(*value_type)));
            }
            TagSemantics::RecordField(_) | TagSemantics::System(_) => {
                return Err(CommandError::BadArg(format!("module {module_id} declares engine-built tags no source can hold")));
            }
            TagSemantics::Predicate(options) => {
                source.push_str("kind = \"predicate\"\n");
                if let Some(inverse) = &options.inverse {
                    let _ = writeln!(source, "inverse = {}", quoted(inverse));
                }
                for (set, flag) in [(options.symmetric, "symmetric"), (options.transitive, "transitive"), (options.composite, "composite")] {
                    if set {
                        let _ = writeln!(source, "{flag} = true");
                    }
                }
                if let Some(annotation) = options.annotation {
                    let _ = writeln!(source, "value_type = {}", quoted(value_type_name(annotation)));
                }
            }
        }
        let collection = match def.collection {
            Collection::Plain => None,
            Collection::Grouping => Some("grouping"),
            Collection::Ordered => Some("ordered"),
            Collection::Ranked => Some("ranked"),
        };
        if let Some(collection) = collection {
            let _ = writeln!(source, "collection = {}", quoted(collection));
        }
        if let Some(separator) = def.key_options.hierarchy_sep {
            let _ = writeln!(source, "hierarchy = {}", quoted(&separator.to_string()));
        }
        if def.key_options.ngram > 0 {
            let _ = writeln!(source, "ngram = {}", def.key_options.ngram);
        }
        if def.key_options.single {
            source.push_str("single = true\n");
        }
        let aliases: Vec<String> =
            ontology.aliases.iter().filter(|(_, target)| **target == tag).map(|(alias, _)| quoted(alias)).collect();
        if !aliases.is_empty() {
            let _ = writeln!(source, "aliases = [{}]", aliases.join(", "));
        }
        if let Some(storage) = &def.storage {
            write_storage(&mut source, storage);
        }
    }
    for (from, to) in &record.installed_implications {
        let _ = write!(source, "\n[[rules]]\nkind = \"implies\"\nfrom = {}\nto = {}\n", quoted(&name_of(*from)), quoted(&name_of(*to)));
    }
    let mut constraints = String::new();
    for rule in &record.installed_value_rules {
        match rule {
            ValueRule::ImpliesValue { from, key, value } => {
                let _ = write!(
                    source,
                    "\n[[rules]]\nkind = \"implies\"\nfrom = {}\nto = {}\n",
                    quoted(&name_of(*from)),
                    term(&Term::Value(*key, value.clone()))
                );
            }
            ValueRule::ValueImplies { key, value, to } => {
                let _ = write!(
                    source,
                    "\n[[rules]]\nkind = \"value-implies\"\nkey = {}\nvalue = {}\nto = {}\n",
                    quoted(&name_of(*key)),
                    quoted(&value_text(value)),
                    term(to)
                );
            }
            ValueRule::Bucket { key, out_key, granularity } => {
                let _ = write!(
                    source,
                    "\n[[rules]]\nkind = \"bucket\"\nkey = {}\nout_key = {}\ngranularity = {}\n",
                    quoted(&name_of(*key)),
                    quoted(&name_of(*out_key)),
                    quoted(&granularity_name(*granularity))
                );
            }
            ValueRule::Requires { tag, needs } => {
                let _ = write!(constraints, "\n[[constraints]]\nkind = \"requires\"\ntag = {}\nneeds = {}\n", term(tag), term(needs));
            }
            ValueRule::RelationTarget { predicate, needs } => {
                let _ = write!(
                    constraints,
                    "\n[[constraints]]\nkind = \"relation-target\"\npredicate = {}\nneeds = {}\n",
                    quoted(&name_of(*predicate)),
                    term(needs)
                );
            }
        }
    }
    source.push_str(&constraints);
    Ok(source)
}

/// A tag's `[tags.storage]` table.
fn write_storage(source: &mut String, storage: &mimisbrunnr::types::StoragePolicy) {
    source.push_str("storage = { ");
    let mut parts = Vec::new();
    if let Some(chunking) = &storage.chunking {
        let algo = match chunking.algo {
            ChunkingAlgo::None => "none",
            ChunkingAlgo::FixedSize => "fixed",
            ChunkingAlgo::FastCDC => "fastcdc",
        };
        parts.push(format!(
            "chunking = {{ algo = \"{algo}\", min_size = {}, avg_size = {}, max_size = {} }}",
            chunking.min_size, chunking.avg_size, chunking.max_size
        ));
    }
    if let Some(compression) = &storage.compression {
        parts.push(match compression {
            CompressionAlgo::None => "compression = \"none\"".into(),
            CompressionAlgo::Lz4 => "compression = \"lz4\"".into(),
            CompressionAlgo::Zstd(level) => format!("compression = {{ algo = \"zstd\", level = {level} }}"),
        });
    }
    if let Some(encryption) = &storage.encryption {
        parts.push(match encryption {
            EncryptionMode::None => "encryption = \"none\"".into(),
            EncryptionMode::Xts => "encryption = \"xts\"".into(),
            EncryptionMode::AesGcm => "encryption = \"aes-gcm\"".into(),
            EncryptionMode::ChaCha20Poly1305 => "encryption = \"chacha20-poly1305\"".into(),
            EncryptionMode::Hctr2 { object_id } => format!("encryption = {{ algo = \"hctr2\", object_id = {object_id} }}"),
        });
    }
    source.push_str(&parts.join(", "));
    source.push_str(" }\n");
}
