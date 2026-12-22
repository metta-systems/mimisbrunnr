//! `rework-bench` — rule-change rework cost on a large pool (ONTOLOGY18).
//!
//! Creates a pool of `--objects` objects in `--dir`, reopens it cold, and times four rule
//! changes, each committed by a checkpoint:
//!
//! 1. a new `Implies` from a tag 90 % of the objects carry;
//! 2. a `Bucket` on a timestamp key with one distinct value per object;
//! 3. the removal of that `Implies`, whose suspects are the tag's holders;
//! 4. declaring `single` a key half the objects hold two values of (refused, with its report).
//!
//! Prints one markdown table row per case. Rework runs inline today: one step, one commit
//! per change.

use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use clap::Parser;
use mimisbrunnr::{
    engine::{DiskEngine, Durability, EngineError},
    pool::{DeviceSpec, DiskSetup, PoolSetup, uuid_v4},
    types::{MediaType, StorageTier, Value},
};

#[derive(Parser, Debug)]
#[command(name = "rework-bench", about = "Measure rule-change rework on a generated pool (ONTOLOGY18)")]
struct Cli {
    /// Empty scratch directory for the pool; it is created, and must not hold one.
    #[arg(long)]
    dir: PathBuf,
    /// Number of objects in the pool.
    #[arg(long, default_value_t = 1_000_000)]
    objects: u64,
    /// Disk image size in bytes; by default 2 KiB per object plus 256 MiB.
    #[arg(long)]
    disk_bytes: Option<u64>,
    /// The device the directory lives on, for the report (`nvme`, `hdd`, …).
    #[arg(long, default_value = "unknown")]
    device: String,
}

const MODULE: &str = "[module]\nid = \"bench\"\nversion = \"VERSION\"\nname = \"Bench\"\n\n[[tags]]\nname = \"common\"\n\n[[tags]]\nname = \"derived\"\n\n[[tags]]\nname = \"stamp\"\nkind = \"attribute\"\nvalue_type = \"timestamp\"\n\n[[tags]]\nname = \"stamp-day\"\nkind = \"attribute\"\n\n[[tags]]\nname = \"labels\"\nkind = \"attribute\"\nSINGLE\n";
const IMPLIES: &str = "\n[[rules]]\nkind = \"implies\"\nfrom = \"common\"\nto = \"derived\"\n";
const BUCKET: &str = "\n[[rules]]\nkind = \"bucket\"\nkey = \"stamp\"\nout_key = \"stamp-day\"\ngranularity = \"day\"\n";

/// The bench module at `version`, with or without each rule, `labels` single or not.
fn module(version: &str, implies: bool, bucket: bool, single: bool) -> String {
    let mut source = MODULE.replace("VERSION", version).replace("SINGLE", if single { "single = true" } else { "" });
    if implies {
        source.push_str(IMPLIES);
    }
    if bucket {
        source.push_str(BUCKET);
    }
    source
}

/// One measured rule change.
struct Case {
    name: &'static str,
    /// Objects whose postings the change reworks (or, refused, that hold several values).
    objects: u64,
    /// Forward entries the rework read.
    entry_reads: u64,
    change: Duration,
    commit: Duration,
    outcome: &'static str,
}

/// Create the pool on `dir`/disk0.img and fill it; returns its device.
fn populate(dir: &Path, objects: u64, disk_bytes: u64) -> Result<DeviceSpec, EngineError> {
    let device = DeviceSpec::whole(dir.join("disk0.img"));
    let setup = PoolSetup {
        node_id: 1,
        fs_uuid: uuid_v4(rand::random()),
        disks: vec![DiskSetup {
            device: device.clone(),
            disk_uuid: uuid_v4(rand::random()),
            media_type: MediaType::NVMe,
            tier: StorageTier::Hot,
            capacity_bytes: Some(disk_bytes),
        }],
    };
    let mut engine = DiskEngine::create(setup)?;
    let compiled = mimisbrunnr_ontology_compiler::compile(&module("1.0.0", false, false, false))?;
    engine.install_compiled_module(compiled, "bench", Durability::Sync)?;
    let tag = |engine: &DiskEngine, name: &str| engine.engine.resolve_tag_name(name).expect("installed above");
    let (common, stamp, labels) = (tag(&engine, "common"), tag(&engine, "stamp"), tag(&engine, "labels"));
    let buffered = Durability::Buffered { max_delay: Duration::from_secs(1) };
    const BASE_NS: i64 = 1_780_000_000_000_000_000;
    for index in 0..objects {
        let oid = engine.create_object(buffered)?;
        if index % 10 != 0 {
            engine.add_tag(oid, common, buffered)?;
        }
        let distinct = BASE_NS + i64::try_from(index).unwrap_or(i64::MAX) * 1_000_000_000;
        engine.set_attr(oid, stamp, Value::Timestamp(distinct), buffered)?;
        if index % 2 == 0 {
            engine.set_attr(oid, labels, Value::Text("left".into()), buffered)?;
            engine.set_attr(oid, labels, Value::Text("right".into()), buffered)?;
        }
    }
    engine.close()?;
    Ok(device)
}

/// Upgrade the bench module to `source`, then commit; times both.
fn measure(engine: &mut DiskEngine, name: &'static str, source: &str, affected: u64) -> Result<Case, EngineError> {
    let compiled = mimisbrunnr_ontology_compiler::compile(source)?;
    let reads = engine.engine.rework_entry_reads;
    let started = Instant::now();
    let (objects, outcome) = match engine.upgrade_compiled_module(compiled, false, Durability::Sync) {
        Ok(_) => (affected, "applied"),
        Err(EngineError::SeveralValues { objects, .. }) => (objects.len() as u64, "refused: several values"),
        Err(error) => return Err(error),
    };
    let change = started.elapsed();
    let committed = Instant::now();
    engine.checkpoint()?;
    Ok(Case { name, objects, entry_reads: engine.engine.rework_entry_reads - reads, change, commit: committed.elapsed(), outcome })
}

/// Populate a pool of `objects` in `dir`, reopen it, and measure the four cases.
fn run(dir: &Path, objects: u64, disk_bytes: u64) -> Result<(Duration, Duration, Vec<Case>), EngineError> {
    let started = Instant::now();
    let device = populate(dir, objects, disk_bytes)?;
    let populated = started.elapsed();
    let opening = Instant::now();
    let mut engine = DiskEngine::open(&[device])?;
    let opened = opening.elapsed();
    let common_holders = objects - objects.div_ceil(10);
    let cases = vec![
        measure(&mut engine, "new Implies from a tag on 90% of objects", &module("2.0.0", true, false, false), common_holders)?,
        measure(&mut engine, "new Bucket, one distinct value per object", &module("3.0.0", true, true, false), objects)?,
        measure(&mut engine, "Implies removal, its holders suspect", &module("4.0.0", false, true, false), common_holders)?,
        measure(&mut engine, "single on a key half the objects hold twice", &module("5.0.0", false, true, true), 0)?,
    ];
    Ok((populated, opened, cases))
}

fn main() -> std::process::ExitCode {
    env_logger::init();
    let cli = Cli::parse();
    if cli.dir.join("disk0.img").exists() {
        eprintln!("rework-bench: {} already holds a pool", cli.dir.display());
        return std::process::ExitCode::FAILURE;
    }
    if let Err(error) = std::fs::create_dir_all(&cli.dir) {
        eprintln!("rework-bench: {error}");
        return std::process::ExitCode::FAILURE;
    }
    let disk_bytes = cli.disk_bytes.unwrap_or(cli.objects * 2048 + (256 << 20));
    match run(&cli.dir, cli.objects, disk_bytes) {
        Ok((populated, opened, cases)) => {
            println!("pool: {} objects on {} — populated in {:.1?}, reopened in {:.1?}", cli.objects, cli.device, populated, opened);
            println!();
            println!("| objects | device | case | objects reworked | entry reads | change | commit | steps | commits | outcome |");
            println!("|---|---|---|---|---|---|---|---|---|---|");
            for case in cases {
                println!(
                    "| {} | {} | {} | {} | {} | {:.1?} | {:.1?} | 1 | 1 | {} |",
                    cli.objects, cli.device, case.name, case.objects, case.entry_reads, case.change, case.commit, case.outcome
                );
            }
            std::process::ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("rework-bench: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_small_pool_runs_all_four_cases() {
        let dir = tempfile::TempDir::new().unwrap();
        let (_, _, cases) = run(dir.path(), 200, 64 << 20).unwrap();
        let summary: Vec<(u64, u64, &str)> = cases.iter().map(|case| (case.objects, case.entry_reads, case.outcome)).collect();
        assert_eq!(summary, [
            (180, 180, "applied"),
            (200, 200, "applied"),
            (180, 180, "applied"),
            (100, 0, "refused: several values"),
        ]);
    }
}
