//! Integration tests for `mimir`'s command handlers — driven directly
//! against an in-process `DiskEngine` rooted in a `tempfile::TempDir`.
//!
//! These tests bypass the clap layer (which is just argument routing) and
//! instead exercise the `pub fn run_*` handlers in `mimir::commands`. The
//! library + bin split in `Cargo.toml` makes that possible.

use std::io::Cursor;

use mimir::{
    commands::{self, CommandError},
    value_parse::ValueKind,
};
use mimisbrunnr::{
    engine::DiskEngine,
    pool::{DeviceSpec, DiskSetup, PoolSetup},
    types::{MediaType, ObjectId, StorageTier},
};
use tempfile::TempDir;

const DISK_BYTES: u64 = 64 * 1024 * 1024; // 64 MiB

struct Fixture {
    _tmp: TempDir,
    device: DeviceSpec,
}

impl Fixture {
    fn new() -> Self {
        let tmp = TempDir::new().unwrap();
        let device = DeviceSpec::whole(tmp.path().join("disk0.bin"));
        let setup = PoolSetup {
            node_id: 0,
            fs_uuid: [1; 16],
            disks: vec![DiskSetup {
                device: device.clone(),
                disk_uuid: [2; 16],
                media_type: MediaType::NVMe,
                tier: StorageTier::Hot,
                capacity_bytes: Some(DISK_BYTES),
            }],
        };
        DiskEngine::create(setup).unwrap().close().unwrap();
        Self { _tmp: tmp, device }
    }

    fn open(&self) -> DiskEngine {
        DiskEngine::open(std::slice::from_ref(&self.device)).unwrap()
    }
}

fn capture(s: impl FnOnce(&mut Cursor<Vec<u8>>)) -> String {
    let mut cur = Cursor::new(Vec::new());
    s(&mut cur);
    String::from_utf8(cur.into_inner()).unwrap()
}

fn create_one(engine: &mut DiskEngine) -> ObjectId {
    let mut buf = Cursor::new(Vec::new());
    commands::run_create(engine, &mut buf).unwrap();
    let s = String::from_utf8(buf.into_inner()).unwrap();
    let line = s.trim();
    parse_oid_str(line)
}

fn parse_oid_str(s: &str) -> ObjectId {
    // engine prints `obj:<hex_node>:<dec_local>`
    let body = s.strip_prefix("obj:").unwrap();
    let (node, local) = body.split_once(':').unwrap();
    let node = u16::from_str_radix(node, 16).unwrap();
    let local: u64 = local.parse().unwrap();
    ObjectId::from_parts(node, local)
}

// =========================================================================
// Object operations.
// =========================================================================

#[test]
fn tag_round_trip_info_lists_tag() {
    let f = Fixture::new();
    let mut engine = f.open();

    let oid = create_one(&mut engine);
    let oid_str = format!("obj:{}:{}", oid.node_id(), oid.local_seq());
    let oid_arg = format!("obj:{}", oid.local_seq()); // node 0 → bare local form ok

    commands::run_tag(
        &mut engine,
        &mut Cursor::new(Vec::new()),
        &oid_arg,
        &["electronic".into(), "ambient".into()],
    )
    .unwrap();

    let info = capture(|w| commands::run_info(&mut engine, w, &oid_str).unwrap());
    assert!(info.contains("tag=electronic"), "{info}");
    assert!(info.contains("tag=ambient"), "{info}");
}

#[test]
fn untag_removes_tag() {
    let f = Fixture::new();
    let mut engine = f.open();
    let oid = create_one(&mut engine);
    let oid_arg = format!("obj:{}", oid.local_seq());

    commands::run_tag(
        &mut engine,
        &mut Cursor::new(Vec::new()),
        &oid_arg,
        &["electronic".into()],
    )
    .unwrap();
    commands::run_untag(
        &mut engine,
        &mut Cursor::new(Vec::new()),
        &oid_arg,
        "electronic",
    )
    .unwrap();

    let info = capture(|w| commands::run_info(&mut engine, w, &oid_arg).unwrap());
    assert!(!info.contains("tag=electronic"), "{info}");
}

#[test]
fn set_attr_int_float_text_each() {
    let f = Fixture::new();
    let mut engine = f.open();
    let oid = create_one(&mut engine);
    let oid_arg = format!("obj:{}", oid.local_seq());

    commands::run_set(
        &mut engine,
        &mut Cursor::new(Vec::new()),
        &oid_arg,
        "year",
        "2024",
        ValueKind::Int,
    )
    .unwrap();
    commands::run_set(
        &mut engine,
        &mut Cursor::new(Vec::new()),
        &oid_arg,
        "rating",
        "4.5",
        ValueKind::Float,
    )
    .unwrap();
    commands::run_set(
        &mut engine,
        &mut Cursor::new(Vec::new()),
        &oid_arg,
        "artist",
        "Aphex Twin",
        ValueKind::Text,
    )
    .unwrap();
    commands::run_set(
        &mut engine,
        &mut Cursor::new(Vec::new()),
        &oid_arg,
        "released_at",
        "ns:1700000000000000000",
        ValueKind::Timestamp,
    )
    .unwrap();

    let info = capture(|w| commands::run_info(&mut engine, w, &oid_arg).unwrap());
    assert!(info.contains("attr=year") && info.contains("value=2024"), "{info}");
    assert!(info.contains("attr=rating") && info.contains("4.5"), "{info}");
    assert!(info.contains("attr=artist") && info.contains("Aphex Twin"), "{info}");
    assert!(info.contains("attr=released_at"), "{info}");
}

#[test]
fn auto_value_kind_falls_back_to_text() {
    let f = Fixture::new();
    let mut engine = f.open();
    let oid = create_one(&mut engine);
    let oid_arg = format!("obj:{}", oid.local_seq());

    commands::run_set(
        &mut engine,
        &mut Cursor::new(Vec::new()),
        &oid_arg,
        "name",
        "Selected Ambient Works",
        ValueKind::Auto,
    )
    .unwrap();
    let info = capture(|w| commands::run_info(&mut engine, w, &oid_arg).unwrap());
    assert!(info.contains("attr=name"), "{info}");
    assert!(info.contains("Selected Ambient Works"), "{info}");
}

// =========================================================================
// Queries.
// =========================================================================

#[test]
fn query_sexpr_returns_matching_oids() {
    let f = Fixture::new();
    let mut engine = f.open();

    let mut oids = Vec::new();
    for _ in 0..3 {
        let oid = create_one(&mut engine);
        let oid_arg = format!("obj:{}", oid.local_seq());
        commands::run_tag(
            &mut engine,
            &mut Cursor::new(Vec::new()),
            &oid_arg,
            &["song".into()],
        )
        .unwrap();
        oids.push(oid);
    }
    // One extra without the tag.
    create_one(&mut engine);

    let out = capture(|w| {
        commands::run_query_sexpr(&mut engine, w, "(tag song)", false).unwrap();
    });
    assert!(out.contains("(3 results)"), "{out}");
    for oid in &oids {
        assert!(out.contains(&format!("{oid}")), "{out}");
    }
}

#[test]
fn query_sql_returns_same_set_as_sexpr() {
    let f = Fixture::new();
    let mut engine = f.open();

    for _ in 0..2 {
        let oid = create_one(&mut engine);
        let oid_arg = format!("obj:{}", oid.local_seq());
        commands::run_tag(
            &mut engine,
            &mut Cursor::new(Vec::new()),
            &oid_arg,
            &["electronic".into()],
        )
        .unwrap();
    }

    let out = capture(|w| {
        commands::run_query_sql(
            &mut engine,
            w,
            "SELECT * FROM objects WHERE tag = 'electronic'",
            false,
        )
        .unwrap();
    });
    assert!(out.contains("(2 rows)"), "{out}");
}

#[test]
fn query_sql_reads_record_field_columns_from_the_object_table() {
    let f = Fixture::new();
    let mut engine = f.open();
    let mut oids = Vec::new();
    for size in [100usize, 2 << 20] {
        let oid = create_one(&mut engine);
        let oid_arg = format!("obj:{}", oid.local_seq());
        commands::run_tag(&mut engine, &mut Cursor::new(Vec::new()), &oid_arg, &["video".into()]).unwrap();
        engine.write_blob(oid, &vec![7u8; size], mimisbrunnr::engine::Durability::Sync).unwrap();
        oids.push(oid);
    }
    let out = capture(|w| {
        commands::run_query_sql(&mut engine, w, "SELECT id, size FROM objects WHERE tag = 'video' AND size > 1048576", false)
            .unwrap();
    });
    assert!(out.starts_with("id\tsize\n"), "{out}");
    assert!(out.contains(&format!("{}\t{}", oids[1], 2 << 20)), "{out}");
    assert!(!out.contains(&oids[0].to_string()), "{out}");
    assert!(out.contains("(1 row)"), "{out}");
}

#[test]
fn sql_repl_runs_multiline_statements_and_survives_errors() {
    let f = Fixture::new();
    let mut engine = f.open();
    let oid = create_one(&mut engine);
    commands::run_tag(
        &mut engine,
        &mut Cursor::new(Vec::new()),
        &format!("obj:{}", oid.local_seq()),
        &["electronic".into()],
    )
    .unwrap();

    let input = ".help\n\
                 SELECT * FROM objects\n  WHERE tag = 'electronic';\n\
                 SELECT bogus;\n\
                 .tags\n\
                 SELECT COUNT(*) FROM objects WHERE tag = 'electronic';\n\
                 .quit\n\
                 SELECT * FROM objects WHERE tag = 'electronic';\n";
    let mut prompts = Vec::new();
    let out = capture(|w| {
        commands::run_sql_repl(&mut engine, Cursor::new(input), w, &mut prompts).unwrap();
    });

    assert!(out.contains(".schema"), "help listed: {out}");
    assert!(out.contains("(1 row)"), "multi-line statement ran: {out}");
    assert!(out.contains("error: sql:"), "bad statement reported: {out}");
    assert!(out.contains("electronic Label"), ".tags listed: {out}");
    assert_eq!(out.matches("count=1").count(), 1, "statement after the error ran: {out}");
    assert_eq!(out.matches("(1 row)").count(), 1, "nothing ran after .quit: {out}");
    let prompts = String::from_utf8(prompts).unwrap();
    assert!(prompts.contains("sql> ") && prompts.contains("  -> "), "{prompts}");
}

#[test]
fn query_explain_does_not_execute() {
    let f = Fixture::new();
    let mut engine = f.open();

    // Register a tag so the parser succeeds, but no objects carry it.
    let _ = engine.engine.register_tag("ghost");

    let out = capture(|w| {
        commands::run_query_sexpr(&mut engine, w, "(tag ghost)", true).unwrap();
    });
    assert!(out.contains("HasTag"), "{out}");
    // Plan output, not result count.
    assert!(!out.contains("results"), "{out}");
}

#[test]
fn query_sql_explain_renders_plan() {
    let f = Fixture::new();
    let mut engine = f.open();
    let _ = engine.engine.register_tag("song");

    let out = capture(|w| {
        commands::run_query_sql(
            &mut engine,
            w,
            "SELECT * FROM objects WHERE tag = 'song'",
            true,
        )
        .unwrap();
    });
    assert!(out.contains("SQL:"), "{out}");
    assert!(out.contains("HasTag"), "{out}");
}

#[test]
fn explore_returns_facet_counts() {
    let f = Fixture::new();
    let mut engine = f.open();

    for _ in 0..3 {
        let oid = create_one(&mut engine);
        let oid_arg = format!("obj:{}", oid.local_seq());
        commands::run_tag(
            &mut engine,
            &mut Cursor::new(Vec::new()),
            &oid_arg,
            &["song".into(), "electronic".into()],
        )
        .unwrap();
    }
    let out = capture(|w| {
        commands::run_explore(&mut engine, w, "song", 16).unwrap();
    });
    assert!(out.contains("song\t3"), "{out}");
    assert!(out.contains("electronic\t3"), "{out}");
}

// =========================================================================
// Ontology.
// =========================================================================

#[test]
fn an_install_reports_the_bare_names_it_makes_ambiguous() {
    let f = Fixture::new();
    let mut engine = f.open();
    engine.engine.register_tag("album");
    engine.engine.register_tag("mood");
    let module_toml = r#"
[module]
id = "test.music"
version = "0.1.0"
name = "Test Music"

[[tags]]
name = "album"
kind = "label"
"#;
    let path = f._tmp.path().join("music.toml");
    std::fs::write(&path, module_toml).unwrap();
    let install = capture(|w| commands::run_ontology_install(&mut engine, w, &path, "user").unwrap());
    assert!(
        install.contains(
            r#"ambiguous name "album": no longer resolves on its own, all 2 tags kept; use one of "local:album", "test.music:album""#
        ),
        "{install}"
    );
    assert!(!install.contains("\"mood\""), "a name no module claims stays bare: {install}");
    let again = capture(|w| commands::run_ontology_install(&mut engine, w, &path, "user").unwrap());
    assert!(!again.contains("ambiguous"), "already ambiguous, nothing new to report: {again}");
}

#[test]
fn ontology_install_and_remove_round_trip() {
    let f = Fixture::new();
    let mut engine = f.open();

    let module_toml = r#"
[module]
id = "test.music"
version = "0.1.0"
name = "Test Music"

[[tags]]
name = "song"
kind = "label"

[[tags]]
name = "album"
kind = "label"

[[rules]]
kind = "implies"
from = "song"
to = "album"
"#;
    let path = f._tmp.path().join("music.toml");
    std::fs::write(&path, module_toml).unwrap();

    let install = capture(|w| {
        commands::run_ontology_install(&mut engine, w, &path, "user").unwrap();
    });
    assert!(install.contains("test.music"), "{install}");
    assert!(install.contains("tags_registered=2"), "{install}");
    let conflicts = capture(|w| commands::run_ontology_conflicts(&mut engine, w).unwrap());
    assert_eq!(conflicts.trim(), "conflicts=0");
    let again = capture(|w| commands::run_ontology_install(&mut engine, w, &path, "music-app").unwrap());
    assert!(again.contains("tags_registered=0 tags_skipped=2 implications_added=0"), "{again}");

    let listing = capture(|w| {
        commands::run_ontology_list(&mut engine, w).unwrap();
    });
    assert!(listing.contains("test.music") && listing.contains("installers=user,music-app"), "{listing}");

    let remove = capture(|w| {
        commands::run_ontology_remove(&mut engine, w, "test.music", mimisbrunnr::ontology::ScrubPolicy::RemoveUnique).unwrap();
    });
    assert!(remove.contains("tags_dropped=2"), "{remove}");
}

#[test]
fn tagging_with_an_ambiguous_name_fails_and_a_qualified_name_works() {
    let f = Fixture::new();
    let mut engine = f.open();
    for module_id in ["test.music", "test.photos"] {
        let path = f._tmp.path().join(format!("{module_id}.toml"));
        let source = format!(
            "[module]\nid = \"{module_id}\"\nversion = \"0.1.0\"\nname = \"x\"\n\n[[tags]]\nname = \"album\"\nkind = \"label\"\n"
        );
        std::fs::write(&path, source).unwrap();
        capture(|w| commands::run_ontology_install(&mut engine, w, &path, "user").unwrap());
    }
    let oid = engine.create_object(mimisbrunnr::engine::Durability::Sync).unwrap();
    let oid_arg = format!("obj:{}", oid.local_seq());

    let mut sink = Vec::new();
    let err = commands::run_tag(&mut engine, &mut sink, &oid_arg, &["album".into()]).unwrap_err();
    let message = err.to_string();
    assert!(message.contains("test.music:album") && message.contains("test.photos:album"), "{message}");

    let out = capture(|w| commands::run_tag(&mut engine, w, &oid_arg, &["test.music:album".into()]).unwrap());
    assert!(out.contains("tagged"), "{out}");
}

#[test]
fn a_preserved_removal_leaves_orphans_that_scrub_orphans_removes() {
    let f = Fixture::new();
    let mut engine = f.open();
    // An ad-hoc tag belongs to the `local` module: no orphan.
    let _ = engine.engine.register_tag("freeform");
    let path = f._tmp.path().join("mixing.toml");
    std::fs::write(&path, "[module]\nid = \"mixing\"\nversion = \"1.0.0\"\nname = \"Mixing\"\n\n[[tags]]\nname = \"bpm-tagged\"\n").unwrap();
    capture(|w| commands::run_ontology_install(&mut engine, w, &path, "user").unwrap());
    let tag = engine.engine.resolve_tag_name("bpm-tagged").unwrap();
    let oid = engine.create_object(mimisbrunnr::engine::Durability::Sync).unwrap();
    engine.add_tag(oid, tag, mimisbrunnr::engine::Durability::Sync).unwrap();
    capture(|w| commands::run_ontology_remove(&mut engine, w, "mixing", mimisbrunnr::ontology::ScrubPolicy::Preserve).unwrap());

    let out = capture(|w| commands::run_ontology_orphans(&mut engine, w).unwrap());
    assert!(out.starts_with("orphans=1") && out.contains("bpm-tagged") && out.contains("objects=1"), "{out}");
    assert!(!out.contains("freeform"), "{out}");
    let out = capture(|w| commands::run_ontology_scrub_orphans(&mut engine, w).unwrap());
    assert_eq!(out.trim(), "scrubbed orphans=1");
    assert!(engine.engine.forward_index.direct_tags(oid).unwrap().is_empty());
}

#[test]
fn an_adopted_orphan_is_no_orphan_and_survives_its_previous_owner_leaving_again() {
    use mimisbrunnr::ontology::ScrubPolicy;
    let f = Fixture::new();
    let mut engine = f.open();
    let install = |engine: &mut DiskEngine, id: &str, tags: &str| {
        let path = f._tmp.path().join(format!("{id}.toml"));
        std::fs::write(&path, format!("[module]\nid = \"{id}\"\nversion = \"1.0.0\"\nname = \"{id}\"\n{tags}")).unwrap();
        capture(|w| commands::run_ontology_install(engine, w, &path, "user").unwrap());
    };
    install(&mut engine, "mixing", "\n[[tags]]\nname = \"bpm\"\nkind = \"attribute\"\nvalue_type = \"int\"\n");
    install(&mut engine, "music", "");
    let bpm = engine.engine.resolve_tag_name("bpm").unwrap();
    capture(|w| commands::run_ontology_remove(&mut engine, w, "mixing", ScrubPolicy::Preserve).unwrap());
    assert_eq!(engine.engine.ontology.orphans(), [bpm]);
    let out = capture(|w| commands::run_ontology_adopt(&mut engine, w, "bpm", "music").unwrap());
    assert!(out.contains("adopted"), "{out}");
    assert!(engine.engine.ontology.orphans().is_empty());
    assert!(commands::run_ontology_adopt(&mut engine, &mut Vec::new(), "bpm", "music").is_err(), "no longer an orphan");

    // Its previous owner returns and leaves under RemoveUnique: `music` still declares it.
    install(&mut engine, "mixing", "\n[[tags]]\nname = \"bpm\"\nkind = \"attribute\"\nvalue_type = \"int\"\n");
    capture(|w| commands::run_ontology_remove(&mut engine, w, "mixing", ScrubPolicy::RemoveUnique).unwrap());
    assert!(engine.engine.ontology.tags.contains_key(&bpm));
    drop(engine);
    let engine = f.open();
    assert!(engine.engine.ontology.tags.contains_key(&bpm) && engine.engine.ontology.orphans().is_empty(), "adoption survives reopen");
}

#[test]
fn ontology_show_prints_definition_and_closure() {
    let f = Fixture::new();
    let mut engine = f.open();

    let module_toml = r#"
[module]
id = "test.x"
version = "0.1.0"
name = "x"

[[tags]]
name = "a"
kind = "label"

[[tags]]
name = "b"
kind = "label"

[[rules]]
kind = "implies"
from = "a"
to = "b"
"#;
    let path = f._tmp.path().join("x.toml");
    std::fs::write(&path, module_toml).unwrap();
    commands::run_ontology_install(&mut engine, &mut Cursor::new(Vec::new()), &path, "user").unwrap();

    let out = capture(|w| {
        commands::run_ontology_show(&mut engine, w, "a").unwrap();
    });
    assert!(out.contains("name=a"), "{out}");
    assert!(out.contains("a\t"), "{out}");
    assert!(out.contains("b\t"), "{out}");
}

// =========================================================================
// Subscriptions.
// =========================================================================

#[test]
fn watch_register_drain_round_trip() {
    let f = Fixture::new();
    let mut engine = f.open();

    let _ = engine.engine.register_tag("song");

    commands::run_watch_register(
        &mut engine,
        &mut Cursor::new(Vec::new()),
        "build-watcher",
        "(tag song)",
    )
    .unwrap();

    // Cause a tag mutation that should fire a hook.
    let oid = create_one(&mut engine);
    let oid_arg = format!("obj:{}", oid.local_seq());
    commands::run_tag(
        &mut engine,
        &mut Cursor::new(Vec::new()),
        &oid_arg,
        &["song".into()],
    )
    .unwrap();

    let drained = capture(|w| {
        commands::run_watch_drain(&mut engine, w, "build-watcher").unwrap();
    });
    assert!(drained.contains("drained="), "{drained}");
    // We should have at least one `Entered` or `TagAdded` line.
    assert!(
        drained.contains("Entered") || drained.contains("TagAdded"),
        "{drained}"
    );
}

#[test]
fn watch_list_then_unsubscribe() {
    let f = Fixture::new();
    let mut engine = f.open();
    let _ = engine.engine.register_tag("song");

    commands::run_watch_register(
        &mut engine,
        &mut Cursor::new(Vec::new()),
        "x",
        "(tag song)",
    )
    .unwrap();

    let listing = capture(|w| commands::run_watch_list(&mut engine, w).unwrap());
    assert!(listing.contains("name=\"x\""), "{listing}");

    commands::run_watch_unsubscribe(&mut engine, &mut Cursor::new(Vec::new()), "x").unwrap();
    let listing2 = capture(|w| commands::run_watch_list(&mut engine, w).unwrap());
    assert!(listing2.contains("subscriptions=0"), "{listing2}");
}

#[test]
fn watch_stream_is_unimplemented() {
    let f = Fixture::new();
    let mut engine = f.open();
    let err =
        commands::run_watch_stream(&mut engine, &mut Cursor::new(Vec::new()), "x").unwrap_err();
    assert!(matches!(err, CommandError::Unimplemented(_)), "{err}");
}

// =========================================================================
// Path projections.
// =========================================================================

#[test]
fn project_set_path_and_tree() {
    let f = Fixture::new();
    let mut engine = f.open();

    let kernel = create_one(&mut engine);
    let kernel_arg = format!("obj:{}", kernel.local_seq());
    commands::run_project_set_path(
        &mut engine,
        &mut Cursor::new(Vec::new()),
        &kernel_arg,
        "boot/kernel8.img",
    )
    .unwrap();
    let fstab = create_one(&mut engine);
    commands::run_project_set_path(
        &mut engine,
        &mut Cursor::new(Vec::new()),
        &format!("obj:{}", fstab.local_seq()),
        "etc/fstab",
    )
    .unwrap();

    let tree = capture(|w| {
        commands::run_project_tree(&mut engine, w, None).unwrap();
    });
    assert!(tree.contains("boot/kernel8.img"), "{tree}");
    assert!(tree.contains("entries=2"), "{tree}");

    let boot = capture(|w| {
        commands::run_project_tree(&mut engine, w, Some("boot")).unwrap();
    });
    assert!(boot.contains("boot/kernel8.img"), "{boot}");
    assert!(!boot.contains("etc/fstab"), "{boot}");
    assert!(boot.contains("entries=1"), "{boot}");

    // The `unix-path` attribute is a plain text value.
    let info = capture(|w| commands::run_info(&mut engine, w, &kernel_arg).unwrap());
    assert!(info.contains("attr=unix-path"), "{info}");
    assert!(!info.contains("scoped"), "{info}");
}

#[test]
fn project_import_records_paths_without_a_context() {
    let f = Fixture::new();
    let mut engine = f.open();
    let host_tree = f._tmp.path().join("host-tree");
    std::fs::create_dir_all(host_tree.join("src")).unwrap();
    std::fs::write(host_tree.join("src/main.rs"), "fn main() {}").unwrap();
    std::fs::write(host_tree.join("README.md"), "# hi").unwrap();

    let report = capture(|w| commands::run_project_import(&mut engine, w, &host_tree).unwrap());
    assert!(report.contains("created=2"), "{report}");

    let tree = capture(|w| commands::run_project_tree(&mut engine, w, None).unwrap());
    assert!(tree.contains("src/main.rs"), "{tree}");
    assert!(tree.contains("README.md"), "{tree}");
}

/// Every file under `/paths` of a mount over `engine`, with its object, walked as FUSE would.
fn mounted_paths(engine: &DiskEngine) -> Vec<(String, ObjectId)> {
    use mimisbrunnr_fuse::{INODE_PATHS_ROOT, TagVfs, VfsEntryKind};
    let vfs = TagVfs::new(&engine.engine.terms, &engine.engine.forward_index, &engine.engine.ontology);
    let mut files = Vec::new();
    let mut directories = vec![(String::new(), INODE_PATHS_ROOT)];
    while let Some((prefix, inode)) = directories.pop() {
        for (name, entry) in vfs.readdir(inode).unwrap() {
            match entry.kind {
                VfsEntryKind::PathObject { oid } => files.push((format!("{prefix}{name}"), oid)),
                _ => directories.push((format!("{prefix}{name}/"), entry.inode)),
            }
        }
    }
    files.sort();
    files
}

#[test]
fn an_imported_tree_is_listed_the_same_after_a_reopen_and_after_a_replay() {
    let f = Fixture::new();
    let mut engine = f.open();
    let host_tree = f._tmp.path().join("host-tree");
    let mut expected = vec!["README.md".to_owned()];
    std::fs::create_dir_all(&host_tree).unwrap();
    std::fs::write(host_tree.join("README.md"), "# hi").unwrap();
    for directory in 0..4 {
        let relative = format!("crates/part{directory}/src");
        std::fs::create_dir_all(host_tree.join(&relative)).unwrap();
        for file in 0..30 {
            std::fs::write(host_tree.join(&relative).join(format!("module{file:02}.rs")), "").unwrap();
            expected.push(format!("{relative}/module{file:02}.rs"));
        }
    }
    expected.sort();
    capture(|w| commands::run_project_import(&mut engine, w, &host_tree).unwrap());
    let imported = mounted_paths(&engine);
    assert_eq!(imported.iter().map(|(path, _)| path.clone()).collect::<Vec<_>>(), expected);

    // Dropped without a checkpoint: the paths come back from the journal alone.
    drop(engine);
    let mut engine = f.open();
    assert_eq!(mounted_paths(&engine), imported);
    // After a checkpoint they come from the trees.
    engine.checkpoint().unwrap();
    drop(engine);
    let mut engine = f.open();
    assert_eq!(mounted_paths(&engine), imported);

    let tree = capture(|w| commands::run_project_tree(&mut engine, w, Some("crates/part2/")).unwrap());
    assert!(tree.contains("entries=30"), "{tree}");
    // A name search is a `Contains` on the key's n-grams.
    let key = engine.engine.resolve_tag_name("unix-path").unwrap();
    let found = engine.engine.terms.contains_postings(key, "module07").unwrap();
    assert_eq!(found.iter().map(|objects| objects.len()).sum::<u64>(), 4);
}

// =========================================================================
// Miscellaneous.
// =========================================================================

#[test]
fn info_on_unknown_object_errors() {
    let f = Fixture::new();
    let mut engine = f.open();
    let err = commands::run_info(&mut engine, &mut Cursor::new(Vec::new()), "obj:99999")
        .unwrap_err();
    assert!(matches!(err, CommandError::NotFound(_)), "{err}");
}

#[test]
fn tag_unknown_object_errors() {
    let f = Fixture::new();
    let mut engine = f.open();
    let err = commands::run_tag(
        &mut engine,
        &mut Cursor::new(Vec::new()),
        "obj:9999",
        &["x".into()],
    )
    .unwrap_err();
    assert!(matches!(err, CommandError::NotFound(_)), "{err}");
}

#[test]
fn round_trip_through_commit_and_reopen() {
    let f = Fixture::new();
    let oid;
    {
        let mut engine = f.open();
        let o = create_one(&mut engine);
        oid = o;
        let oid_arg = format!("obj:{}", o.local_seq());
        commands::run_tag(
            &mut engine,
            &mut Cursor::new(Vec::new()),
            &oid_arg,
            &["song".into()],
        )
        .unwrap();
        engine.checkpoint().unwrap();
    }

    let mut reopened = f.open();
    let oid_str = format!("obj:{}:{}", oid.node_id(), oid.local_seq());
    let info = capture(|w| commands::run_info(&mut reopened, w, &oid_str).unwrap());
    assert!(info.contains("tag=song"), "{info}");
}

#[test]
fn a_module_built_with_the_source_commands_installs_compiled_like_its_source_and_exports_back() {
    use mimir::module_source;
    let f = Fixture::new();
    let dir = f._tmp.path();
    let source = dir.join("listening.toml");
    capture(|w| module_source::run_create_module(w, "listening", &source).unwrap());
    capture(|w| module_source::run_add_tag(w, &source, "flac", "label", None).unwrap());
    capture(|w| module_source::run_add_tag(w, &source, "audio", "label", None).unwrap());
    capture(|w| module_source::run_add_tag(w, &source, "media", "label", None).unwrap());
    capture(|w| module_source::run_add_tag(w, &source, "bpm", "attribute", Some("int")).unwrap());
    capture(|w| module_source::run_add_rule(w, &source, "flac", "audio").unwrap());
    capture(|w| module_source::run_add_rule(w, &source, "audio", "media").unwrap());
    assert!(module_source::run_add_tag(&mut Vec::new(), &source, "bad", "colour", None).is_err(), "the source must still parse");
    let compiled = dir.join("listening.compiled");
    let out = capture(|w| module_source::run_compile(w, &source, Some(&compiled)).unwrap());
    assert!(out.contains("module=listening"), "{out}");

    let mut from_compiled = f.open();
    capture(|w| commands::run_ontology_install(&mut from_compiled, w, &compiled, "user").unwrap());
    let from_source = Fixture::new();
    let mut from_source = from_source.open();
    capture(|w| commands::run_ontology_install(&mut from_source, w, &source, "user").unwrap());
    assert_eq!(from_compiled.engine.ontology.installed_modules["listening"], from_source.engine.ontology.installed_modules["listening"]);

    let digest = module_source::read_module(&compiled).unwrap().module.digest;
    let exported = capture(|w| commands::run_ontology_export(&mut from_compiled, w, "listening", None).unwrap());
    assert_eq!(mimisbrunnr_ontology_compiler::compile(&exported).unwrap().module.digest, digest, "{exported}");

    let graph = capture(|w| commands::run_ontology_graph(&mut from_compiled, w, Some("audio")).unwrap());
    assert!(graph.contains("ancestors: listening:media") && graph.contains("descendants: listening:flac"), "{graph}");
    let graph = capture(|w| commands::run_ontology_graph(&mut from_compiled, w, None).unwrap());
    assert!(graph.starts_with("implications=2"), "{graph}");
    let status = capture(|w| commands::run_ontology_status(&mut from_compiled, w).unwrap());
    assert!(status.contains("id=listening") && status.contains("installers=user") && status.contains("orphans=0"), "{status}");
    from_compiled.checkpoint().unwrap();
    drop(from_compiled);
    let mut reopened = f.open();
    let exported = capture(|w| commands::run_ontology_export(&mut reopened, w, "listening", None).unwrap());
    assert_eq!(mimisbrunnr_ontology_compiler::compile(&exported).unwrap().module.digest, digest, "after reopen: {exported}");
}
