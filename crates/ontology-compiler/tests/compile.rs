//! Module sources compiled and installed (ONTOLOGY-DESIGN "Modules", "Install").

use mimisbrunnr_ontology::{CompiledModule, OntologyError, OntologyState, TagRelation, module_tag_uid};
use mimisbrunnr_ontology_compiler::{compile, parse};
use mimisbrunnr_storage::FileBlockDevice;
use mimisbrunnr_types::{Collection, KeyOptions, TagSemantics};
use tempfile::TempDir;

const FLAVOURS: &str = r#"
[module]
id = "flavours"
version = "1.0.0"
name = "Flavours"

[[tags]]
name = "location"
kind = "attribute"
value_type = "text"
hierarchy = "/"

[[tags]]
name = "title"
kind = "attribute"
value_type = "text"
ngram = 3

[[tags]]
name = "build-state"
kind = "attribute"
value_type = "text"
single = true

[[tags]]
name = "playlist"
kind = "attribute"
value_type = "text"
collection = "ordered"

[[tags]]
name = "project"
kind = "attribute"
value_type = "text"
collection = "grouping"

[[tags]]
name = "top-ten"
collection = "ranked"
"#;

fn device(dir: &TempDir) -> FileBlockDevice {
    FileBlockDevice::open(&dir.path().join("ontology.img"), 1 << 20).unwrap()
}

#[test]
fn key_flavours_and_options_compile_install_and_round_trip_through_the_region() {
    let dir = TempDir::new().unwrap();
    let device = device(&dir);
    let compiled = compile(FLAVOURS).unwrap();
    assert_eq!(CompiledModule::decode(&compiled.encode().unwrap()).unwrap(), compiled, "the compiled form round-trips");
    let mut state = OntologyState::new();
    state.install_compiled(compiled, "test").unwrap();
    state.flush_to_region(&device, 0).unwrap();
    let back = OntologyState::load_from_region(&device, 0).unwrap();
    let tag = |name: &str| &back.tags[&back.names[name]];
    assert_eq!(tag("location").key_options, KeyOptions { hierarchy_sep: Some('/'), ..KeyOptions::default() });
    assert_eq!(tag("title").key_options.ngram, 3);
    assert!(tag("build-state").key_options.single);
    assert_eq!(tag("playlist").collection, Collection::Ordered);
    assert_eq!(tag("project").collection, Collection::Grouping);
    assert_eq!((tag("top-ten").semantics.clone(), tag("top-ten").collection), (TagSemantics::Label, Collection::Ranked));
    for name in ["location", "title", "build-state", "playlist", "project", "top-ten"] {
        assert_eq!(tag(name), &state.tags[&state.names[name]], "{name} round-trips whole");
    }
}

#[test]
fn long_grams_rules_deriving_single_values_and_unknown_sections_fail() {
    let mut state = OntologyState::new();
    let err = state.install(parse(&FLAVOURS.replace("ngram = 3", "ngram = 15")).unwrap()).unwrap_err();
    assert!(matches!(err, OntologyError::NgramTooLong(name) if name == "title"));
    let mutex = "[module]\nid = \"m\"\nversion = \"1\"\nname = \"m\"\n\n[[relations]]\nfrom = \"active\"\nkind = \"mutually-exclusive\"\nto = \"discontinued\"\n";
    assert!(matches!(parse(mutex), Err(OntologyError::ModuleParse(_))), "no relations section: mutual exclusion is a single-valued key");

    let deriving = |key: &str, value: &str| {
        let source = format!(
            "{FLAVOURS}\n[[tags]]\nname = \"rebuilt\"\n\n[[rules]]\nkind = \"implies\"\nfrom = \"rebuilt\"\nto = {{ key = \"{key}\", value = \"{value}\" }}\n"
        );
        OntologyState::new().install_compiled(compile(&source).unwrap(), "test").unwrap_err()
    };
    assert!(matches!(
        deriving("build-state", "stale"),
        OntologyError::RuleDerivesSingleValue { from, key } if from == "rebuilt" && key == "build-state"
    ));
    assert!(matches!(deriving("playlist", "workout"), OntologyError::Unsupported(_)), "TODO(ONTOLOGY6)");
    assert!(state.tags.is_empty() && state.installed_modules.is_empty());
}

#[test]
fn an_upgrade_may_turn_a_key_single_and_nothing_else_about_it() {
    let mut state = OntologyState::new();
    state.install(parse(&FLAVOURS.replace("single = true\n", "")).unwrap()).unwrap();
    let build_state = state.names["build-state"];
    assert!(!state.tags[&build_state].key_options.single);
    state.upgrade(parse(FLAVOURS).unwrap()).unwrap();
    assert!(state.tags[&build_state].key_options.single);
    let reflavoured = FLAVOURS.replace("collection = \"ordered\"", "collection = \"ranked\"");
    assert!(state.upgrade(parse(&reflavoured).unwrap()).is_err());
    assert_eq!(state.tags[&state.names["playlist"]].collection, Collection::Ordered);
}

const MUSIC: &str = r#"
[module]
id = "systems.metta.music"
version = "1.0.0"
name = "Music"

[requires]
"systems.metta.core" = ">=1.0, <2.0"

[[tags]]
name = "audio"

[[tags]]
name = "flac"
aliases = ["free-lossless-audio"]

[[tags]]
name = "playlist"
kind = "attribute"
collection = "ordered"

[[rules]]
kind = "implies"
from = "free-lossless-audio"
to = "audio"

[[constraints]]
kind = "requires"
tag = "playlist"
needs = "audio"
"#;

#[test]
fn rules_constraints_aliases_and_requirements_compile_and_round_trip() {
    let dir = TempDir::new().unwrap();
    let device = device(&dir);
    let compiled = compile(MUSIC).unwrap();
    assert_eq!(compiled.module.requires, [("systems.metta.core".to_owned(), ">=1.0, <2.0".to_owned())]);
    let mut state = OntologyState::new();
    state.install_compiled(compiled, "music-app").unwrap();
    state.flush_to_region(&device, 0).unwrap();
    let back = OntologyState::load_from_region(&device, 0).unwrap();
    let (playlist, audio, flac) = (back.names["playlist"], back.names["audio"], back.names["flac"]);
    assert_eq!(back.names["free-lossless-audio"], flac);
    assert!(back.dag.is_a(flac, audio));
    assert_eq!(back.relations, vec![(playlist, TagRelation::Requires, audio)]);
    let record = &back.installed_modules["systems.metta.music"];
    assert_eq!((record.installers.as_slice(), record.requires.len(), record.digest), (["music-app".to_owned()].as_slice(), 1, state.installed_modules["systems.metta.music"].digest));
}

#[test]
fn an_uninstalled_tag_or_a_rule_cycle_fails_the_install_and_changes_nothing() {
    let mut state = OntologyState::new();
    state.install_compiled(compile(FLAVOURS).unwrap(), "test").unwrap();
    let before = (state.tags.clone(), state.installed_modules.clone(), state.next_tag_id);

    let foreign = "[module]\nid = \"m\"\nversion = \"1\"\nname = \"m\"\n\n[[tags]]\nname = \"x\"\n\n[[rules]]\nkind = \"implies\"\nfrom = \"x\"\nto = \"systems.metta.core:audio\"\n";
    let err = state.install_compiled(compile(foreign).unwrap(), "test").unwrap_err();
    assert!(matches!(err, OntologyError::UnknownTagUid(uid) if uid == module_tag_uid("systems.metta.core", "audio").0));
    assert_eq!((state.tags.clone(), state.installed_modules.clone(), state.next_tag_id), before);

    let cycle = "[module]\nid = \"c\"\nversion = \"1\"\nname = \"c\"\n\n[[tags]]\nname = \"x\"\n\n[[tags]]\nname = \"y\"\n\n[[rules]]\nkind = \"implies\"\nfrom = \"x\"\nto = \"y\"\n\n[[rules]]\nkind = \"implies\"\nfrom = \"y\"\nto = \"x\"\n";
    let err = state.install_compiled(compile(cycle).unwrap(), "test").unwrap_err();
    assert!(matches!(err, OntologyError::CycleDetected { .. }));
    assert_eq!((state.tags.clone(), state.installed_modules.clone(), state.next_tag_id), before);

    // A module may share an installed tag by its qualified name.
    let sharing = "[module]\nid = \"s\"\nversion = \"1\"\nname = \"s\"\n\n[[tags]]\nname = \"flavours:project\"\nkind = \"attribute\"\ncollection = \"grouping\"\n";
    state.install_compiled(compile(sharing).unwrap(), "test").unwrap();
    assert!(state.installed_modules["s"].installed_tags.contains(&state.names["project"]));
}

#[test]
fn a_core_module_cannot_be_removed() {
    let mut state = OntologyState::new();
    let core = "[module]\nid = \"systems.metta.core\"\nversion = \"1\"\nname = \"core\"\ncore = true\n\n[[tags]]\nname = \"audio\"\n";
    state.install_compiled(compile(core).unwrap(), "system").unwrap();
    let err = state.scrub(&"systems.metta.core".to_owned()).unwrap_err();
    assert!(matches!(err, OntologyError::CoreModule(id) if id == "systems.metta.core"));
    assert!(state.names.contains_key("audio"), "nothing was removed");
}

#[test]
fn the_demo_modules_compile() {
    let demo = |name: &str| std::fs::read_to_string(format!("{}/../../demo-data/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap();
    let mut state = OntologyState::new();
    state.install_compiled(compile(&demo("demo-labels.toml")).unwrap(), "test").unwrap();
    let music = compile(&demo("systems.metta.music.toml")).unwrap();
    assert!(matches!(state.install_compiled(music, "test"), Err(OntologyError::UnknownTagUid(_))), "it needs the core module");
}
