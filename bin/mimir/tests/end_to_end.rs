//! End-to-end CLI runs (`L3`): `brunnr` and `mimir` as subprocesses against
//! file-backed pools in a temporary directory. Every `mimir` call reopens
//! the pool, so each assertion also checks what survived the previous run.

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    process::Command,
    sync::OnceLock,
};

use tempfile::TempDir;

const DISK_BYTES: u64 = 64 * 1024 * 1024;

/// The `brunnr` binary next to this package's `mimir`, built once by the
/// cargo running the tests (a binary of another package has no
/// `CARGO_BIN_EXE_` variable here).
fn brunnr() -> &'static Path {
    static BRUNNR: OnceLock<PathBuf> = OnceLock::new();
    BRUNNR.get_or_init(|| {
        let mimir = Path::new(env!("CARGO_BIN_EXE_mimir"));
        let profile_dir = mimir.parent().expect("binary directory");
        let mut build = Command::new(env!("CARGO"));
        // The whole workspace, so features resolve as in `cargo test --workspace`
        // and its already built binaries are reused.
        build.args(["build", "--quiet", "--workspace", "--bins"]);
        if profile_dir.file_name().is_some_and(|name| name == "release") {
            build.arg("--release");
        }
        let status = build.status().expect("run cargo build");
        assert!(status.success(), "building brunnr failed");
        profile_dir.join(format!("brunnr{}", std::env::consts::EXE_SUFFIX))
    })
}

struct Pool {
    _dir: TempDir,
    pool_toml: PathBuf,
}

impl Pool {
    /// `brunnr create` with one hot disk.
    fn create() -> Self {
        let dir = TempDir::new().unwrap();
        let pool_toml = dir.path().join("pool.toml");
        let disk = format!("{}:tier=hot:media=nvme:capacity={DISK_BYTES}", dir.path().join("disk0.img").display());
        let output = Command::new(brunnr())
            .args(["--config", pool_toml.to_str().unwrap(), "create", &disk])
            .output()
            .expect("run brunnr");
        assert!(output.status.success(), "brunnr create: {}", String::from_utf8_lossy(&output.stderr));
        Self { _dir: dir, pool_toml }
    }

    /// Run `mimir` on the pool; its stdout, after asserting success.
    fn mimir(&self, args: &[&str]) -> String {
        let output = Command::new(env!("CARGO_BIN_EXE_mimir"))
            .arg("--pool")
            .arg(&self.pool_toml)
            .args(args)
            .output()
            .expect("run mimir");
        assert!(
            output.status.success(),
            "mimir {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    /// `mimir create`: the new object's id.
    fn create_object(&self) -> String {
        self.mimir(&["create"]).trim().to_owned()
    }

    /// The object ids a query prints.
    fn query(&self, args: &[&str]) -> BTreeSet<String> {
        let mut full = vec!["query"];
        full.extend_from_slice(args);
        object_ids(&self.mimir(&full))
    }
}

fn object_ids(stdout: &str) -> BTreeSet<String> {
    stdout.lines().filter(|line| line.starts_with("obj:")).map(str::to_owned).collect()
}

fn ids(objects: &[&String]) -> BTreeSet<String> {
    objects.iter().map(|object| (*object).clone()).collect()
}

#[test]
fn create_tag_query_round_trip_returns_the_expected_object_ids_without_a_path() {
    let pool = Pool::create();
    let beach = pool.create_object();
    let city = pool.create_object();
    let receipt = pool.create_object();
    assert_eq!(BTreeSet::from([&beach, &city, &receipt]).len(), 3, "ids are distinct");

    pool.mimir(&["tag", &beach, "photo", "travel"]);
    pool.mimir(&["tag", &city, "photo"]);
    pool.mimir(&["tag", &receipt, "document"]);

    assert_eq!(pool.query(&["(tag photo)"]), ids(&[&beach, &city]));
    assert_eq!(pool.query(&["(and (tag photo) (tag travel))"]), ids(&[&beach]));
    assert_eq!(pool.query(&["(or (tag travel) (tag document))"]), ids(&[&beach, &receipt]));
    assert_eq!(pool.query(&["(and (tag photo) (not (tag travel)))"]), ids(&[&city]));
    assert_eq!(pool.query(&["--sql", "SELECT * FROM objects WHERE tag = 'photo'"]), ids(&[&beach, &city]));

    pool.mimir(&["untag", &beach, "travel"]);
    assert!(pool.query(&["(tag travel)"]).is_empty());
    assert_eq!(pool.query(&["(tag photo)"]), ids(&[&beach, &city]));
}

#[test]
fn attribute_values_answer_equality_range_and_prefix_queries_across_runs() {
    let pool = Pool::create();
    let old = pool.create_object();
    let new = pool.create_object();
    pool.mimir(&["set", &old, "year", "2019"]);
    pool.mimir(&["set", &new, "year", "2024"]);
    pool.mimir(&["set", &old, "name", "abcdefghijklmnop-first"]);
    pool.mimir(&["set", &new, "name", "abcdefghijklmnop-second"]);

    assert_eq!(pool.query(&["(attr year = 2019)"]), ids(&[&old]));
    assert_eq!(pool.query(&["(attr year >= 2020)"]), ids(&[&new]));
    assert_eq!(pool.query(&["(attr year < 2030)"]), ids(&[&old, &new]));
    assert_eq!(pool.query(&["(attr name = \"abcdefghijklmnop-second\")"]), ids(&[&new]));
    assert_eq!(pool.query(&["(attr name prefix \"abcdefghijklmnop\")"]), ids(&[&old, &new]));
    assert!(pool.mimir(&["info", &new]).contains("attr=year value=2024"));
}
