//! Module sources compiled and installed (ONTOLOGY-DESIGN "Modules", "Install").

use std::collections::BTreeSet;

use mimisbrunnr_ontology::{BlockedChange, CompiledModule, OntologyError, OntologyState, ScrubPolicy, module_tag_uid};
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
    state.flush_to_region(&device, &mut mimisbrunnr_storage::region::placer_at(0), 0).unwrap();
    let back = OntologyState::load_from_region(&device, 0, u64::MAX).unwrap();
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
        OntologyState::new().install_compiled(compile(&source).unwrap(), "test")
    };
    assert!(matches!(
        deriving("build-state", "stale").unwrap_err(),
        OntologyError::RuleDerivesSingleValue { from, key } if from == "rebuilt" && key == "build-state"
    ));
    deriving("playlist", "workout").expect("a rule derives a value of a multi-valued key");
    assert!(state.tags.is_empty() && state.installed_modules.is_empty());
}

const RELEASES: &str = r#"
[module]
id = "releases"
version = "1.0.0"
name = "Releases"

[[tags]]
name = "released"
kind = "attribute"
value_type = "timestamp"

[[tags]]
name = "released-month"
kind = "attribute"
value_type = "text"

[[tags]]
name = "size"
kind = "attribute"
value_type = "int"

[[tags]]
name = "size-class"
kind = "attribute"
value_type = "int"

[[tags]]
name = "mime"
kind = "attribute"
value_type = "text"

[[tags]]
name = "flac"

[[rules]]
kind = "bucket"
key = "released"
out_key = "released-month"
granularity = "month"

[[rules]]
kind = "bucket"
key = "size"
out_key = "size-class"
granularity = "pow2-20"

[[rules]]
kind = "value-implies"
key = "mime"
value = "audio/flac"
to = "flac"
"#;

#[test]
fn value_implies_and_bucket_rules_compile_install_and_round_trip_through_the_region() {
    use mimisbrunnr_ontology::{GRANULARITY_MONTH, GRANULARITY_POW2_BASE, Term, ValueRule};
    use mimisbrunnr_types::Value;

    let dir = TempDir::new().unwrap();
    let device = device(&dir);
    let mut state = OntologyState::new();
    state.install_compiled(compile(RELEASES).unwrap(), "test").unwrap();
    let id = |name: &str| state.names[name];
    let expected = [
        ValueRule::Bucket { key: id("released"), out_key: id("released-month"), granularity: GRANULARITY_MONTH },
        ValueRule::Bucket { key: id("size"), out_key: id("size-class"), granularity: GRANULARITY_POW2_BASE + 20 },
        ValueRule::ValueImplies { key: id("mime"), value: Value::Text("audio/flac".into()), to: Term::Tag(id("flac")) },
    ];
    assert!(state.value_rules.len() == 3 && expected.iter().all(|rule| state.value_rules.contains(rule)), "{:?}", state.value_rules);
    state.flush_to_region(&device, &mut mimisbrunnr_storage::region::placer_at(0), 0).unwrap();
    let back = OntologyState::load_from_region(&device, 0, u64::MAX).unwrap();
    let same_rules = |rules: &[ValueRule]| rules.len() == state.value_rules.len() && rules.iter().all(|rule| state.value_rules.contains(rule));
    assert!(same_rules(&back.value_rules), "{:?}", back.value_rules);
    assert!(same_rules(&back.installed_modules["releases"].installed_value_rules));

    let bucket_of_bucket = RELEASES.replace("key = \"size\"\n", "key = \"released-month\"\n");
    assert!(matches!(
        OntologyState::new().install_compiled(compile(&bucket_of_bucket).unwrap(), "test").unwrap_err(),
        OntologyError::BadBucket { .. }
    ), "a text key is no bucket input");
    let calendar_of_integer = RELEASES.replace("granularity = \"pow2-20\"", "granularity = \"year\"");
    assert!(matches!(
        OntologyState::new().install_compiled(compile(&calendar_of_integer).unwrap(), "test").unwrap_err(),
        OntologyError::BadBucket { .. }
    ), "an integer key has no calendar bucket");
    let chained = format!("{RELEASES}\n[[rules]]\nkind = \"bucket\"\nkey = \"size-class\"\nout_key = \"size\"\ngranularity = \"pow2-4\"\n");
    let err = OntologyState::new().install_compiled(compile(&chained).unwrap(), "test").unwrap_err();
    assert!(matches!(err, OntologyError::BucketOfBucket(_)), "{err:?}");
    assert!(matches!(
        compile(&RELEASES.replace("\"pow2-20\"", "\"fortnight\"")),
        Err(OntologyError::ModuleParse(message)) if message.contains("fortnight")
    ));
    let mistyped = RELEASES.replace("key = \"mime\"\nvalue = \"audio/flac\"", "key = \"size\"\nvalue = \"big\"");
    assert!(matches!(
        OntologyState::new().install_compiled(compile(&mistyped).unwrap(), "test").unwrap_err(),
        OntologyError::RuleInput { .. }
    ));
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
    state.install_compiled(compile(&core("1.2.0")).unwrap(), "system").unwrap();
    state.install_compiled(compiled, "music-app").unwrap();
    state.flush_to_region(&device, &mut mimisbrunnr_storage::region::placer_at(0), 0).unwrap();
    let back = OntologyState::load_from_region(&device, 0, u64::MAX).unwrap();
    let music_tag = |name: &str| back.resolve(&format!("systems.metta.music:{name}")).unwrap();
    let (playlist, audio, flac) = (music_tag("playlist"), music_tag("audio"), music_tag("flac"));
    assert_eq!(back.resolve("free-lossless-audio").unwrap(), flac);
    assert!(back.dag.is_a(flac, audio));
    assert_eq!(back.value_rules, [mimisbrunnr_ontology::ValueRule::Requires {
        tag: mimisbrunnr_ontology::Term::Tag(playlist),
        needs: mimisbrunnr_ontology::Term::Tag(audio)
    }]);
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
    let err = state.scrub(&"systems.metta.core".to_owned(), ScrubPolicy::Preserve).unwrap_err();
    assert!(matches!(err, OntologyError::CoreModule(id) if id == "systems.metta.core"));
    assert!(state.names.contains_key("audio"), "nothing was removed");
}

const MIXING_V1: &str = r#"
[module]
id = "com.djapp.mixing"
version = "1.0.0"
name = "Mixing"

[[tags]]
name = "bpm"
kind = "attribute"
value_type = "int"

[[tags]]
name = "beats"

[[tags]]
name = "cue-point"

[[tags]]
name = "loop"

[[rules]]
kind = "implies"
from = "loop"
to = "cue-point"
"#;

#[test]
fn an_upgrade_changing_a_value_type_is_blocked_with_a_report_and_changes_nothing() {
    let mut state = OntologyState::new();
    state.install_compiled(compile(MIXING_V1).unwrap(), "dj").unwrap();
    let before = (state.tags.clone(), state.installed_modules.clone(), state.names.clone());
    let retyped = MIXING_V1.replace("version = \"1.0.0\"", "version = \"2.0.0\"").replace("value_type = \"int\"", "value_type = \"text\"");
    let err = state.install_compiled(compile(&retyped).unwrap(), "dj").unwrap_err();
    let OntologyError::UpgradeBlocked(report) = err else { panic!("expected a blocked upgrade, got {err:?}") };
    assert_eq!(report, [BlockedChange::ChangesTag { tag: "com.djapp.mixing:bpm".into(), what: "kind or value type" }]);
    assert_eq!((state.tags.clone(), state.installed_modules.clone(), state.names.clone()), before);

    // A carried tag the new version drops is blocked too, in the same report.
    let cue = state.names["cue-point"];
    let dropped = retyped.replace("[[tags]]\nname = \"cue-point\"\n\n", "").replace("[[rules]]\nkind = \"implies\"\nfrom = \"loop\"\nto = \"cue-point\"\n", "");
    let compiled = compile(&dropped).unwrap();
    assert_eq!(state.upgrade_removals(&compiled), [cue]);
    let err = state.install_compiled_carrying(compiled, "dj", &BTreeSet::from([cue])).unwrap_err();
    let OntologyError::UpgradeBlocked(report) = err else { panic!("expected a blocked upgrade, got {err:?}") };
    assert_eq!(report.len(), 2);
    assert!(report.contains(&BlockedChange::RemovesCarriedTag { tag: "com.djapp.mixing:cue-point".into() }));
}

#[test]
fn an_upgrade_adds_drops_unused_tags_and_rules_and_a_renamed_tag_keeps_its_old_name() {
    let mut state = OntologyState::new();
    state.install_compiled(compile(MIXING_V1).unwrap(), "dj").unwrap();
    let (old_beats, cue, looped) = (state.names["beats"], state.names["cue-point"], state.names["loop"]);
    assert!(state.dag.is_a(looped, cue));
    let v2 = r#"
[module]
id = "com.djapp.mixing"
version = "2.0.0"
name = "Mixing"

[[tags]]
name = "bpm"
kind = "attribute"
value_type = "int"

[[tags]]
name = "tempo-beats"
aliases = ["beats"]

[[tags]]
name = "cue-point"

[[tags]]
name = "loop"

[[tags]]
name = "key"
kind = "attribute"
"#;
    let result = state.install_compiled(compile(v2).unwrap(), "mixer").unwrap();
    assert_eq!(result.tags_registered, 2, "tempo-beats and key");
    let renamed = state.names["tempo-beats"];
    assert_eq!(state.resolve("beats").unwrap(), renamed, "queries by the old name reach the renamed tag");
    assert!(!state.tags.contains_key(&old_beats), "the old tag no object carried is gone");
    assert!(!state.dag.is_a(looped, cue), "the dropped rule is gone");
    assert!(state.names.contains_key("key"));
    let record = &state.installed_modules["com.djapp.mixing"];
    assert_eq!((record.version.as_str(), record.installers.clone()), ("2.0.0", vec!["dj".to_owned(), "mixer".to_owned()]));
    assert!(!record.installed_tags.contains(&old_beats));
}

#[test]
fn the_demo_modules_compile() {
    let demo = |name: &str| std::fs::read_to_string(format!("{}/../../demo-data/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap();
    let mut state = OntologyState::new();
    state.install_compiled(compile(&demo("demo-labels.toml")).unwrap(), "test").unwrap();
    let music = compile(&demo("systems.metta.music.toml")).unwrap();
    assert!(
        matches!(state.install_compiled(music, "test"), Err(OntologyError::DependencyUnmet { dependency, .. }) if dependency == "systems.metta.core"),
        "it needs the core module"
    );
}

/// A core module source at `version`, declaring what the music modules use of it.
fn core(version: &str) -> String {
    format!(
        "[module]\nid = \"systems.metta.core\"\nversion = \"{version}\"\nname = \"core\"\n\n[[tags]]\nname = \"audio\"\n\n[[tags]]\nname = \"rock\"\n\n[[tags]]\nname = \"flac\"\n"
    )
}

#[test]
fn dependencies_gate_install_upgrade_and_removal() {
    let mut state = OntologyState::new();
    let music = || compile(MUSIC).unwrap();
    let err = state.install_compiled(music(), "music-app").unwrap_err();
    assert!(
        matches!(&err, OntologyError::DependencyUnmet { module, dependency, installed: None, .. } if module == "systems.metta.music" && dependency == "systems.metta.core"),
        "{err}"
    );
    state.install_compiled(compile(&core("0.9.0")).unwrap(), "system").unwrap();
    let err = state.install_compiled(music(), "music-app").unwrap_err();
    assert!(matches!(&err, OntologyError::DependencyUnmet { installed: Some(version), .. } if version == "0.9.0"), "{err}");
    assert!(!state.installed_modules.contains_key("systems.metta.music"), "nothing installed");

    state.install_compiled(compile(&core("1.4.0")).unwrap(), "system").unwrap();
    state.install_compiled(music(), "music-app").unwrap();
    let err = state.install_compiled(compile(&core("2.0.0")).unwrap(), "system").unwrap_err();
    assert!(matches!(&err, OntologyError::DependencyUnmet { module, .. } if module == "systems.metta.music"), "{err}");
    assert_eq!(state.installed_modules["systems.metta.core"].version, "1.4.0");
    state.install_compiled(compile(&core("1.9.1")).unwrap(), "system").unwrap();

    let err = state.scrub(&"systems.metta.core".to_owned(), ScrubPolicy::Preserve).unwrap_err();
    assert!(matches!(&err, OntologyError::RequiredBy { dependents, .. } if dependents == &["systems.metta.music".to_owned()]), "{err}");
    state.scrub(&"systems.metta.music".to_owned(), ScrubPolicy::Preserve).unwrap();
    state.scrub(&"systems.metta.core".to_owned(), ScrubPolicy::Preserve).unwrap();
    assert!(state.installed_modules.is_empty());
}

#[test]
fn declaration_order_does_not_change_the_compiled_module_or_its_digest() {
    let header = "[module]\nid = \"order\"\nversion = \"1.0.0\"\nname = \"Order\"\n";
    let tags = ["\n[[tags]]\nname = \"flac\"\n", "\n[[tags]]\nname = \"audio\"\n", "\n[[tags]]\nname = \"media\"\n"];
    let rules = [
        "\n[[rules]]\nkind = \"implies\"\nfrom = \"flac\"\nto = \"audio\"\n",
        "\n[[rules]]\nkind = \"implies\"\nfrom = \"audio\"\nto = \"media\"\n",
    ];
    let forward = format!("{header}{}{}", tags.concat(), rules.concat());
    let backward = format!(
        "{header}{}{}",
        tags.iter().rev().copied().collect::<String>(),
        rules.iter().rev().copied().collect::<String>()
    );
    assert_eq!(compile(&forward).unwrap(), compile(&backward).unwrap());
}

const RELATIONS: &str = r#"
[module]
id = "relations"
version = "1.0.0"
name = "Relations"

[[tags]]
name = "derived-from"
kind = "predicate"
inverse = "produces"
transitive = true
value_type = "blob"

[[tags]]
name = "part-of"
kind = "predicate"
composite = true

[[tags]]
name = "duplicate-of"
kind = "predicate"
symmetric = true

[[tags]]
name = "links"
kind = "predicate"

[[tags]]
name = "role"
kind = "attribute"

[[constraints]]
kind = "relation-target"
predicate = "links"
needs = { key = "role", value = "library" }
"#;

#[test]
fn predicates_round_trip_resolve_their_inverse_and_reject_bad_declarations() {
    use mimisbrunnr_ontology::{Term, ValueRule};
    use mimisbrunnr_types::{PredicateOptions, TagSemantics, Value, ValueType};

    let dir = TempDir::new().unwrap();
    let device = device(&dir);
    let mut state = OntologyState::new();
    state.install_compiled(compile(RELATIONS).unwrap(), "test").unwrap();
    state.flush_to_region(&device, &mut mimisbrunnr_storage::region::placer_at(0), 0).unwrap();
    let back = OntologyState::load_from_region(&device, 0, u64::MAX).unwrap();
    let derived_from = back.resolve("derived-from").unwrap();
    assert_eq!(
        back.tags[&derived_from].semantics,
        TagSemantics::Predicate(PredicateOptions {
            inverse: Some("produces".into()),
            transitive: true,
            annotation: Some(ValueType::Blob),
            ..PredicateOptions::default()
        })
    );
    assert!(back.predicate(back.resolve("part-of").unwrap()).unwrap().composite);
    assert!(back.predicate(back.resolve("duplicate-of").unwrap()).unwrap().symmetric);
    assert_eq!(back.resolve_relation("produces").unwrap(), (derived_from, true));
    assert_eq!(back.resolve_relation("relations:produces").unwrap(), (derived_from, true));
    assert_eq!(back.resolve_relation("derived-from").unwrap(), (derived_from, false));
    assert!(matches!(back.resolve_relation("role"), Err(OntologyError::NotAPredicate(_))));
    let (links, role) = (back.resolve("links").unwrap(), back.resolve("role").unwrap());
    assert_eq!(back.value_rules, [ValueRule::RelationTarget { predicate: links, needs: Term::Value(role, Value::Text("library".into())) }]);

    // An inverse name is a name like any other: one shared with a tag is ambiguous.
    let clash = "[module]\nid = \"factory\"\nversion = \"1.0.0\"\nname = \"Factory\"\n\n[[tags]]\nname = \"produces\"\n";
    state.install_compiled(compile(clash).unwrap(), "test").unwrap();
    assert!(matches!(state.resolve("produces"), Err(OntologyError::AmbiguousName { .. })));
    assert!(state.resolve_relation("relations:produces").unwrap().1);

    let symmetric_inverse = RELATIONS.replace("symmetric = true", "symmetric = true\ninverse = \"duplicated-by\"");
    assert!(matches!(
        OntologyState::new().install_compiled(compile(&symmetric_inverse).unwrap(), "test"),
        Err(OntologyError::SymmetricWithInverse(name)) if name == "duplicate-of"
    ));
    let label_target = RELATIONS.replace("predicate = \"links\"", "predicate = \"role\"");
    assert!(matches!(
        OntologyState::new().install_compiled(compile(&label_target).unwrap(), "test"),
        Err(OntologyError::NotAPredicate(_))
    ));
    assert!(matches!(compile(&RELATIONS.replace("kind = \"attribute\"", "kind = \"attribute\"\ncomposite = true")), Err(OntologyError::ModuleParse(_))));
}
