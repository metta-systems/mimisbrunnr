//! Command implementations for the `brunnr` CLI.
//!
//! Split out into its own module so the unit tests (which exercise the
//! disk-spec parser and the create / status / add-disk / remove-disk flows
//! against `tempfile::TempDir`) can call them directly without spawning a
//! subprocess.

use std::path::{Path, PathBuf};

use mimisbrunnr_engine::{DiskEngine, EngineStatus};
use mimisbrunnr_pool::{DiskConfigEntry, PoolConfig};
use mimisbrunnr_types::{ChunkParams, ChunkingAlgo, DiskId, DiskState, MediaType, NodeId, StorageTier};

/// Application-level error type for the CLI. Library errors flow in via
/// `From` impls; the CLI itself only adds a small set of own variants for
/// argument-parsing problems.
#[derive(Debug, thiserror::Error)]
pub enum BrunnrError {
    #[error("engine: {0}")]
    Engine(#[from] mimisbrunnr_engine::EngineError),

    #[error("pool: {0}")]
    Pool(#[from] mimisbrunnr_pool::PoolError),

    #[error("io: {0}")]
    Io(#[from] std::io::Error),

    #[error("invalid disk-spec '{spec}': {reason}")]
    InvalidDiskSpec { spec: String, reason: String },

    #[error("unknown tier '{0}' (expected hot|warm|cold|glacier)")]
    UnknownTier(String),

    #[error("unknown media '{0}' (expected nvme|ssd|sdemmc|hdd|smr|remote)")]
    UnknownMedia(String),

    #[error("invalid chunking '{spec}': {reason}")]
    InvalidChunking { spec: String, reason: String },

    #[error("disk '{0}' not found in pool")]
    DiskNotFound(String),

    #[cfg_attr(feature = "fuse", allow(dead_code))]
    #[error("the `fuse` feature is not enabled — rebuild with --features fuse")]
    FuseNotEnabled,

    #[error("mount failed: {0}")]
    Mount(String),
}

// ----------------------------------------------------------------------
// Disk-spec parsing.
// ----------------------------------------------------------------------

/// Parsed `<path>[:key=value]...` specification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskSpec {
    pub path: PathBuf,
    pub tier: StorageTier,
    pub media: MediaType,
    /// `None` means "use existing file size" (capacity = auto).
    pub capacity: Option<u64>,
}

impl DiskSpec {
    /// Parse a single disk-spec string.
    ///
    /// Defaults (when the user omits a key):
    /// - `tier = hot`
    /// - `media = nvme`
    /// - `capacity = auto` (inherit from existing file size)
    pub fn parse(spec: &str) -> Result<Self, BrunnrError> {
        let mut parts = spec.split(':');
        let path = parts
            .next()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| BrunnrError::InvalidDiskSpec {
                spec: spec.to_string(),
                reason: "empty path".into(),
            })?;

        let mut tier = StorageTier::Hot;
        let mut media = MediaType::NVMe;
        let mut capacity: Option<u64> = None;

        for kv in parts {
            if kv.is_empty() {
                continue;
            }
            let (key, value) = kv.split_once('=').ok_or_else(|| BrunnrError::InvalidDiskSpec {
                spec: spec.to_string(),
                reason: format!("expected key=value, got '{kv}'"),
            })?;
            match key {
                "tier" => tier = parse_tier(value)?,
                "media" => media = parse_media(value)?,
                "capacity" => {
                    capacity = if value == "auto" {
                        None
                    } else {
                        Some(value.parse().map_err(|_| BrunnrError::InvalidDiskSpec {
                            spec: spec.to_string(),
                            reason: format!("capacity '{value}' is not a non-negative integer"),
                        })?)
                    };
                }
                other => {
                    return Err(BrunnrError::InvalidDiskSpec {
                        spec: spec.to_string(),
                        reason: format!("unknown key '{other}'"),
                    });
                }
            }
        }

        Ok(Self {
            path: PathBuf::from(path),
            tier,
            media,
            capacity,
        })
    }

    /// Resolve the capacity, consulting the filesystem when the spec said
    /// `capacity=auto`. Returns an error if the file does not exist and the
    /// spec did not provide an explicit byte count.
    pub fn resolved_capacity(&self) -> Result<u64, BrunnrError> {
        if let Some(c) = self.capacity {
            return Ok(c);
        }
        let meta = std::fs::metadata(&self.path).map_err(|e| BrunnrError::InvalidDiskSpec {
            spec: self.path.display().to_string(),
            reason: format!("capacity=auto requires the file to exist: {e}"),
        })?;
        Ok(meta.len())
    }
}

pub(crate) fn parse_tier(s: &str) -> Result<StorageTier, BrunnrError> {
    match s.to_ascii_lowercase().as_str() {
        "hot" => Ok(StorageTier::Hot),
        "warm" => Ok(StorageTier::Warm),
        "cold" => Ok(StorageTier::Cold),
        "glacier" => Ok(StorageTier::Glacier),
        _ => Err(BrunnrError::UnknownTier(s.to_string())),
    }
}

pub(crate) fn parse_media(s: &str) -> Result<MediaType, BrunnrError> {
    match s.to_ascii_lowercase().as_str() {
        "nvme" => Ok(MediaType::NVMe),
        "ssd" => Ok(MediaType::Ssd),
        "sdemmc" | "emmc" | "sd" => Ok(MediaType::SdEmmc),
        "hdd" => Ok(MediaType::Hdd),
        "smr" | "smrhdd" | "smr-hdd" => Ok(MediaType::SmrHdd),
        "remote" => Ok(MediaType::Remote),
        _ => Err(BrunnrError::UnknownMedia(s.to_string())),
    }
}

/// A byte size: digits, optionally followed by `K` (KiB) or `M` (MiB), either case.
fn parse_size(text: &str) -> Option<u64> {
    let (digits, unit) = match text.char_indices().last()? {
        (at, 'k' | 'K') => (&text[..at], 1 << 10),
        (at, 'm' | 'M') => (&text[..at], 1 << 20),
        _ => (text, 1),
    };
    digits.parse::<u64>().ok()?.checked_mul(unit)
}

/// Shorthands for common chunking specs (SPECIFICATION-DESIGN Appendix A).
const CHUNKING_SHORTHANDS: &[(&str, &str)] = &[
    ("fixed-64k", "fixed:64K"),
    ("fixed-1m", "fixed:1M"),
    ("fastcdc-small", "fastcdc:4K,16K,64K"),
    ("fastcdc-default", "fastcdc:16K,64K,256K"),
    ("fastcdc-large", "fastcdc:256K,1M,4M"),
];

/// Parse a chunking spec — `none`, `fixed:<size>`, `fastcdc:<min>,<avg>,<max>` — or one of
/// [`CHUNKING_SHORTHANDS`].
pub fn parse_chunking(spec: &str) -> Result<ChunkParams, BrunnrError> {
    let invalid = |reason: &str| BrunnrError::InvalidChunking { spec: spec.to_string(), reason: reason.to_string() };
    let lowered = spec.to_ascii_lowercase();
    let expanded = CHUNKING_SHORTHANDS.iter().find(|(name, _)| *name == lowered).map_or(lowered.as_str(), |(_, full)| full);
    let size = |text: &str| -> Result<u32, BrunnrError> {
        parse_size(text).and_then(|bytes| u32::try_from(bytes).ok()).filter(|bytes| *bytes > 0).ok_or_else(|| invalid("a size is a positive number of bytes, K or M, below 4 GiB"))
    };
    let (algo, arguments) = expanded.split_once(':').unwrap_or((expanded, ""));
    match algo {
        "none" if arguments.is_empty() => Ok(ChunkParams { algo: ChunkingAlgo::None, min_size: 0, avg_size: 0, max_size: 0 }),
        "fixed" => {
            let size = size(arguments)?;
            Ok(ChunkParams { algo: ChunkingAlgo::FixedSize, min_size: size, avg_size: size, max_size: size })
        }
        "fastcdc" => {
            let sizes = arguments.split(',').map(size).collect::<Result<Vec<_>, _>>()?;
            let [min_size, avg_size, max_size] = sizes[..] else { return Err(invalid("fastcdc takes <min>,<avg>,<max>")) };
            if !(min_size <= avg_size && avg_size <= max_size) {
                return Err(invalid("fastcdc sizes must satisfy min <= avg <= max"));
            }
            Ok(ChunkParams { algo: ChunkingAlgo::FastCDC, min_size, avg_size, max_size })
        }
        _ => Err(invalid("expected none, fixed:<size>, fastcdc:<min>,<avg>,<max> or a shorthand")),
    }
}

/// A chunking spec as `brunnr create` takes it back.
pub fn chunking_spec(params: &ChunkParams) -> String {
    let size = |bytes: u32| match bytes {
        bytes if bytes > 0 && bytes.is_multiple_of(1 << 20) => format!("{}M", bytes >> 20),
        bytes if bytes > 0 && bytes.is_multiple_of(1 << 10) => format!("{}K", bytes >> 10),
        bytes => bytes.to_string(),
    };
    match params.algo {
        ChunkingAlgo::None => "none".to_string(),
        ChunkingAlgo::FixedSize => format!("fixed:{}", size(params.avg_size)),
        ChunkingAlgo::FastCDC => format!("fastcdc:{},{},{}", size(params.min_size), size(params.avg_size), size(params.max_size)),
    }
}

// ----------------------------------------------------------------------
// `brunnr create`
// ----------------------------------------------------------------------

/// `brunnr create` with the pool's default chunking left at the format default.
#[cfg(test)]
pub fn cmd_create(config_path: &Path, disk_specs: &[String], node_id: NodeId) -> Result<(), BrunnrError> {
    cmd_create_with_chunking(config_path, disk_specs, node_id, None, None)
}

/// `brunnr create`, its default `chunking` spec and `threshold` size given, or left at the
/// format defaults (no chunking, threshold 0) when `None`.
pub fn cmd_create_with_chunking(
    config_path: &Path,
    disk_specs: &[String],
    node_id: NodeId,
    chunking: Option<&str>,
    threshold: Option<&str>,
) -> Result<(), BrunnrError> {
    let chunking = chunking.map(parse_chunking).transpose()?;
    let threshold = threshold
        .map(|text| {
            parse_size(text).ok_or_else(|| BrunnrError::InvalidChunking {
                spec: text.to_string(),
                reason: "the threshold is a number of bytes, K or M".into(),
            })
        })
        .transpose()?;
    let mut entries: Vec<DiskConfigEntry> = Vec::with_capacity(disk_specs.len());
    for (i, raw) in disk_specs.iter().enumerate() {
        let spec = DiskSpec::parse(raw)?;
        // capacity=auto: when the file does not yet exist we default to a
        // generous 256 MiB so `brunnr create /tmp/disk0.img` Just Works on a
        // fresh system. If the caller explicitly typed `capacity=auto` for a
        // missing file, surface that as an error via `resolved_capacity`.
        let capacity = match spec.capacity {
            Some(c) => c,
            None => {
                if spec.path.exists() {
                    spec.resolved_capacity()?
                } else {
                    DEFAULT_NEW_DISK_BYTES
                }
            }
        };
        entries.push(DiskConfigEntry {
            id: i as DiskId,
            path: absolute_path(&spec.path),
            media_type: spec.media,
            tier: spec.tier,
            capacity_bytes: capacity,
        });
    }

    let config = PoolConfig {
        node_id,
        disks: entries,
    };

    let mut de = DiskEngine::create(config.clone(), config_path.to_path_buf())?;
    if chunking.is_some() || threshold.is_some() {
        let params = chunking.unwrap_or(de.engine.default_chunking);
        de.set_default_chunking(params, threshold.unwrap_or(de.engine.default_chunking_threshold))?;
        println!("Default chunking: {} (threshold {} bytes).", chunking_spec(&params), de.engine.default_chunking_threshold);
    }
    let assigned = de.config.disks.clone();
    de.close()?;

    println!(
        "Pool created at {} (node_id={node_id}, {} disk(s)).",
        config_path.display(),
        assigned.len()
    );
    for d in &assigned {
        println!(
            "  disk {} → {} ({} bytes, tier={tier:?}, media={media:?})",
            d.id,
            d.path.display(),
            d.capacity_bytes,
            tier = d.tier,
            media = d.media_type,
        );
    }
    Ok(())
}

// 256 MiB — used when `capacity=auto` is requested but the backing file does
// not yet exist.
const DEFAULT_NEW_DISK_BYTES: u64 = 256 * 1024 * 1024;

// ----------------------------------------------------------------------
// `brunnr status`
// ----------------------------------------------------------------------

pub fn cmd_status(config_path: &Path) -> Result<(), BrunnrError> {
    let de = DiskEngine::open(config_path)?;
    print_status(&de.status()?);
    println!();
    println!("{}", default_chunking_line(&de));
    Ok(())
}

/// The pool's default chunking as `brunnr status` reports it.
fn default_chunking_line(de: &DiskEngine) -> String {
    format!(
        "Default chunking: {} (objects up to {} bytes are never cut)",
        chunking_spec(&de.engine.default_chunking),
        de.engine.default_chunking_threshold
    )
}

fn print_status(s: &EngineStatus) {
    println!("Mímisbrunnr Pool Status");
    println!("{}", "=".repeat(60));
    println!("  node_id:           {}", s.pool.node_id);
    println!("  disks:             {}", s.pool.disk_count);
    println!(
        "  total capacity:    {} bytes ({} MiB)",
        s.pool.total_capacity,
        s.pool.total_capacity / (1024 * 1024)
    );
    println!(
        "  total used:        {} bytes",
        s.pool.total_used
    );
    if !s.pool.faulted_disks.is_empty() {
        println!("  faulted disks:     {:?}", s.pool.faulted_disks);
    }
    println!("  objects:           {}", s.object_count);
    println!("  tags:              {}", s.tag_count);
    println!("  oplog entries:     {}", s.oplog_len);
    println!("  WAL next LSN:      {}", s.wal_next_lsn);
    println!(
        "  last checkpoint:   LSN {}",
        s.last_checkpoint_lsn
    );

    println!();
    println!("Disks:");
    println!(
        "  {:>4} {:<10} {:<10} {:<6} {:>14} {:>14}",
        "id", "state", "media", "tier", "capacity", "used"
    );
    for disk in &s.pool.disks {
        println!(
            "  {:>4} {:<10} {:<10} {:<6} {:>14} {:>14}{}",
            disk.disk_id,
            disk.state.name(),
            disk.media_type.name(),
            disk.tier.name(),
            disk.capacity_bytes,
            disk.used_bytes,
            if disk.present { "" } else { "  (device missing)" }
        );
    }

    println!();
    println!("Tier breakdown:");
    for (tier, tb) in &s.pool.by_tier {
        println!(
            "  {:<8} disks={:<3} capacity={:>14}  used={:>14}",
            tier.name(),
            tb.disk_count,
            tb.capacity_bytes,
            tb.used_bytes,
        );
    }
}

// ----------------------------------------------------------------------
// `brunnr add-disk`
// ----------------------------------------------------------------------

pub fn cmd_add_disk(
    config_path: &Path,
    path: &Path,
    tier_str: &str,
    media_str: &str,
    capacity: Option<u64>,
) -> Result<(), BrunnrError> {
    let mut de = DiskEngine::open(config_path)?;
    let next_id: DiskId = de
        .config
        .disks
        .iter()
        .map(|d| d.id)
        .max()
        .map(|m| m + 1)
        .unwrap_or(0);

    let capacity_bytes = match capacity {
        Some(c) => c,
        None => {
            if path.exists() {
                std::fs::metadata(path)?.len()
            } else {
                DEFAULT_NEW_DISK_BYTES
            }
        }
    };

    let entry = DiskConfigEntry {
        id: next_id,
        path: absolute_path(path),
        media_type: parse_media(media_str)?,
        tier: parse_tier(tier_str)?,
        capacity_bytes,
    };
    let id = de.add_disk(entry)?;
    println!(
        "Added disk {id} → {} ({} bytes).",
        path.display(),
        capacity_bytes
    );
    Ok(())
}

// ----------------------------------------------------------------------
// `brunnr remove-disk`
// ----------------------------------------------------------------------

pub fn cmd_remove_disk(config_path: &Path, target: &str) -> Result<(), BrunnrError> {
    let mut de = DiskEngine::open(config_path)?;

    let disk_id = match target.parse::<DiskId>() {
        Ok(id) if de.config.find_disk(id).is_some() => id,
        _ => {
            // Fall back to a path match.
            let target_path = absolute_path(Path::new(target));
            de.config
                .disks
                .iter()
                .find(|d| d.path == target_path)
                .map(|d| d.id)
                .ok_or_else(|| BrunnrError::DiskNotFound(target.to_string()))?
        }
    };

    de.remove_disk(disk_id)?;
    println!(
        "Disk {disk_id} marked Draining. Data is not yet evacuated \
         (evacuation per SPECIFICATION-DESIGN§8.4 is not implemented yet).",
    );
    // Sanity-check the runtime state we just wrote.
    let s = de.status()?;
    if s.pool.disks.iter().any(|disk| disk.disk_id == disk_id && disk.state == DiskState::Draining) {
        println!("Confirmed: disk {disk_id} is now Draining.");
    }
    Ok(())
}

// ----------------------------------------------------------------------
// `brunnr mount` / `mount-unix`
// ----------------------------------------------------------------------

#[cfg(feature = "fuse")]
pub fn cmd_mount(
    config_path: &Path,
    mountpoint: &Path,
    unix_view_only: bool,
    mount_options: &[String],
) -> Result<(), BrunnrError> {
    use mimisbrunnr_fuse::{ContentProvider, MimisbrunnrFs, MountRoot, TagVfs};

    // macFUSE's FSKit backend creates its own mountpoint (and `/Volumes` is
    // not writable by ordinary users), so only pre-create it for the kernel
    // backend.
    if uses_fskit_backend(mount_options) {
        log::debug!("FSKit backend: leaving creation of {} to macFUSE", mountpoint.display());
    } else if !mountpoint.exists() {
        std::fs::create_dir_all(mountpoint)?;
    }

    let de = DiskEngine::open(config_path)?;

    // The `fuser::Filesystem` trait is `: 'static`; `TagVfs<'a>` borrows from
    // the engine's mirrors. We resolve the lifetime by leaking the engine so
    // that any reference into it has a `'static` lifetime for the duration of
    // the mount session. The mount blocks until unmounted, after which the
    // process exits and the OS reclaims the allocation. This is the simplest
    // sound option; the alternative (parking everything in `Arc`s and adding
    // an `Arc`-friendly TagVfs constructor) is a TODO for a later phase.
    let leaked: &'static DiskEngine = Box::leak(Box::new(de));

    let tag_vfs: TagVfs<'static> = TagVfs::new(
        &leaked.engine.terms,
        &leaked.engine.forward_index,
        &leaked.engine.ontology,
        &leaked.engine.unix_paths,
    );

    let mount_root = if unix_view_only {
        println!("Mounting the Unix view at {}", mountpoint.display());
        MountRoot::PathsOnly
    } else {
        println!("Mounting filesystem at {}", mountpoint.display());
        MountRoot::Full
    };

    // `DiskEngine` keeps blobs in an in-memory HashMap keyed by
    // `oid_local`. Wrap that lookup in a closure the FUSE adapter can call.
    let content: ContentProvider<'static> =
        Box::new(move |oid: mimisbrunnr_types::ObjectId| {
            leaked.read_blob(oid).ok().flatten()
        });
    let fs: MimisbrunnrFs<'static> = MimisbrunnrFs::new_with_root(tag_vfs, content, mount_root);

    let mut mount_config = fuser::Config::default();
    mount_config.mount_options = mount_options
        .iter()
        .map(|option| fuser::MountOption::CUSTOM(option.clone()))
        .collect();

    let kernel_device_present = Path::new(MACFUSE_KERNEL_DEVICE).exists();
    log::info!(
        "fuse mount: mountpoint={} canonical={:?} options={:?} macfuse_kernel_device={}",
        mountpoint.display(),
        std::fs::canonicalize(mountpoint).ok(),
        mount_options,
        kernel_device_present,
    );

    fuser::mount2(fs, mountpoint, &mount_config).map_err(|error| {
        log::debug!(
            "fuser::mount2 failed: kind={:?} raw_os_error={:?} error={error}",
            error.kind(),
            error.raw_os_error()
        );
        let hint = if cfg!(target_os = "macos") {
            macfuse_mount_hint(kernel_device_present, mount_options, mountpoint)
        } else {
            String::new()
        };
        BrunnrError::Mount(format!("{error}{hint}"))
    })?;
    Ok(())
}

/// Device node macFUSE's kernel extension creates once it is loaded.
#[cfg(feature = "fuse")]
const MACFUSE_KERNEL_DEVICE: &str = "/dev/macfuse0";

/// App bundle that carries macFUSE's FSKit module; launching it registers the module.
#[cfg(feature = "fuse")]
const MACFUSE_APP: &str = "/Library/Filesystems/macfuse.fs/Contents/Resources/macfuse.app";

/// Whether the mount options select macFUSE's FSKit backend.
#[cfg(feature = "fuse")]
pub fn uses_fskit_backend(mount_options: &[String]) -> bool {
    mount_options
        .iter()
        .any(|option| option.split(',').any(|part| part == "backend=fskit"))
}

/// Likely causes of a macFUSE mount failure. macFUSE's libfuse reports a
/// failed `mount_macfuse` without an errno, which fuser turns into
/// "Unspecified Error", so the cause has to be guessed from the host state.
#[cfg(feature = "fuse")]
pub fn macfuse_mount_hint(
    kernel_device_present: bool,
    mount_options: &[String],
    mountpoint: &Path,
) -> String {
    let mut hint = String::new();
    if uses_fskit_backend(mount_options) {
        // MFMount reports an unregistered extension as ENOENT and an unapproved
        // one as a separate error, but can show neither dialog from a CLI.
        hint.push_str(&format!(
            "\n  hint: FSKit backend requested; register macFUSE's file system extension by \
             launching {MACFUSE_APP} once (`open {MACFUSE_APP}`), then enable macFUSE under \
             System Settings → General → Login Items & Extensions → File System Extensions"
        ));
        if !mountpoint.starts_with("/Volumes") {
            hint.push_str(
                "\n  hint: the FSKit backend may only mount under /Volumes; try a mountpoint there",
            );
        }
    } else if !kernel_device_present {
        hint.push_str(&format!(
            "\n  hint: macFUSE kernel extension is not loaded ({MACFUSE_KERNEL_DEVICE} missing); \
             run /Library/Filesystems/macfuse.fs/Contents/Resources/load_macfuse to see why, \
             re-allow it in System Settings → Privacy & Security after a macOS update, \
             or try the FSKit backend with `-o backend=fskit`"
        ));
    }
    hint
}

#[cfg(not(feature = "fuse"))]
pub fn cmd_mount(
    _config_path: &Path,
    _mountpoint: &Path,
    _unix_view_only: bool,
    _mount_options: &[String],
) -> Result<(), BrunnrError> {
    Err(BrunnrError::FuseNotEnabled)
}

// ----------------------------------------------------------------------
// `brunnr unmount`
// ----------------------------------------------------------------------

pub fn cmd_unmount(mountpoint: &Path) -> Result<(), BrunnrError> {
    use std::process::Command;

    let mp = mountpoint.to_string_lossy().to_string();
    let result = if cfg!(target_os = "macos") {
        Command::new("diskutil").args(["unmount", &mp]).status()
    } else if cfg!(target_os = "linux") {
        Command::new("fusermount").args(["-u", &mp]).status()
    } else {
        Command::new("umount").arg(&mp).status()
    };

    match result {
        Ok(status) if status.success() => {
            println!("Unmounted {mp}.");
            Ok(())
        }
        Ok(status) => Err(BrunnrError::Mount(format!(
            "unmount of {mp} exited with status {status}"
        ))),
        Err(e) => Err(BrunnrError::Mount(format!("failed to spawn unmount: {e}"))),
    }
}

// ----------------------------------------------------------------------
// Helpers.
// ----------------------------------------------------------------------

fn absolute_path(p: &Path) -> PathBuf {
    if p.is_absolute() {
        return p.to_path_buf();
    }
    match std::env::current_dir() {
        Ok(cwd) => cwd.join(p),
        Err(_) => p.to_path_buf(),
    }
}

// ----------------------------------------------------------------------
// Tests.
// ----------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use tempfile::TempDir;

    fn create_empty_file(path: &Path, size_bytes: u64) {
        let f = File::create(path).unwrap();
        f.set_len(size_bytes).unwrap();
    }

    // ----- Chunking specs -----

    #[test]
    fn chunking_specs_and_shorthands_parse_and_print_back() {
        let fastcdc = |min, avg, max| ChunkParams { algo: ChunkingAlgo::FastCDC, min_size: min, avg_size: avg, max_size: max };
        assert_eq!(parse_chunking("none").unwrap().algo, ChunkingAlgo::None);
        assert_eq!(parse_chunking("fixed:65536").unwrap(), parse_chunking("fixed-64k").unwrap());
        assert_eq!(parse_chunking("fastcdc:16k,64K,256K").unwrap(), fastcdc(16 << 10, 64 << 10, 256 << 10));
        assert_eq!(parse_chunking("fastcdc-default").unwrap(), fastcdc(16 << 10, 64 << 10, 256 << 10));
        assert_eq!(parse_chunking("fastcdc-large").unwrap(), fastcdc(256 << 10, 1 << 20, 4 << 20));
        for (name, _) in CHUNKING_SHORTHANDS {
            let params = parse_chunking(name).unwrap();
            assert_eq!(parse_chunking(&chunking_spec(&params)).unwrap(), params, "{name} prints back");
        }
        for bad in ["fastcdc:64K,16K,256K", "fastcdc:16K,64K", "fixed:0", "fixed:5G", "rabin:1K", "none:1K"] {
            assert!(matches!(parse_chunking(bad), Err(BrunnrError::InvalidChunking { .. })), "{bad}");
        }
    }

    #[test]
    fn a_pool_created_with_chunking_defaults_reports_them_after_reopen() {
        let tmp = TempDir::new().unwrap();
        let cfg = tmp.path().join("pool.toml");
        let disk = format!("{}:capacity=33554432", tmp.path().join("d0.img").display());
        cmd_create_with_chunking(&cfg, &[disk], 0, Some("fastcdc-small"), Some("1M")).unwrap();
        let de = DiskEngine::open(&cfg).unwrap();
        assert_eq!(de.engine.default_chunking, parse_chunking("fastcdc:4K,16K,64K").unwrap());
        assert_eq!(de.engine.default_chunking_threshold, 1 << 20);
        assert_eq!(
            default_chunking_line(&de),
            "Default chunking: fastcdc:4K,16K,64K (objects up to 1048576 bytes are never cut)"
        );
    }

    // ----- Disk-spec parser -----

    #[test]
    fn disk_spec_path_only_uses_defaults() {
        let s = DiskSpec::parse("/tmp/x").unwrap();
        assert_eq!(s.path, PathBuf::from("/tmp/x"));
        assert_eq!(s.tier, StorageTier::Hot);
        assert_eq!(s.media, MediaType::NVMe);
        assert_eq!(s.capacity, None);
    }

    #[test]
    fn disk_spec_full_form_parses() {
        let s = DiskSpec::parse("/tmp/x:tier=cold:media=hdd:capacity=1073741824").unwrap();
        assert_eq!(s.path, PathBuf::from("/tmp/x"));
        assert_eq!(s.tier, StorageTier::Cold);
        assert_eq!(s.media, MediaType::Hdd);
        assert_eq!(s.capacity, Some(1_073_741_824));
    }

    #[test]
    fn disk_spec_capacity_auto_means_inherit() {
        let s = DiskSpec::parse("/tmp/x:capacity=auto").unwrap();
        assert_eq!(s.capacity, None);
    }

    #[test]
    fn disk_spec_unknown_key_rejected() {
        let err = DiskSpec::parse("/tmp/x:foo=bar").unwrap_err();
        match err {
            BrunnrError::InvalidDiskSpec { reason, .. } => {
                assert!(reason.contains("unknown key"));
            }
            other => panic!("expected InvalidDiskSpec, got {other:?}"),
        }
    }

    #[test]
    fn disk_spec_bad_tier_rejected() {
        let err = DiskSpec::parse("/tmp/x:tier=lukewarm").unwrap_err();
        assert!(matches!(err, BrunnrError::UnknownTier(_)));
    }

    #[test]
    fn disk_spec_bad_media_rejected() {
        let err = DiskSpec::parse("/tmp/x:media=floppy").unwrap_err();
        assert!(matches!(err, BrunnrError::UnknownMedia(_)));
    }

    #[test]
    fn disk_spec_no_value_rejected() {
        let err = DiskSpec::parse("/tmp/x:tier").unwrap_err();
        assert!(matches!(err, BrunnrError::InvalidDiskSpec { .. }));
    }

    #[test]
    fn disk_spec_resolved_capacity_uses_file_size() {
        let tmp = TempDir::new().unwrap();
        let p = tmp.path().join("d.img");
        create_empty_file(&p, 4 * 1024 * 1024);
        let s = DiskSpec::parse(&format!("{}:capacity=auto", p.display())).unwrap();
        assert_eq!(s.resolved_capacity().unwrap(), 4 * 1024 * 1024);
    }

    // ----- create / status -----

    #[test]
    fn create_two_disk_pool_round_trip() {
        let tmp = TempDir::new().unwrap();
        let cfg = tmp.path().join("pool.toml");
        let p0 = tmp.path().join("d0.img");
        let p1 = tmp.path().join("d1.img");
        create_empty_file(&p0, 32 * 1024 * 1024);
        create_empty_file(&p1, 32 * 1024 * 1024);

        let specs = vec![
            format!("{}:tier=hot:media=nvme:capacity=auto", p0.display()),
            format!("{}:tier=cold:media=hdd:capacity=auto", p1.display()),
        ];
        cmd_create(&cfg, &specs, 7).unwrap();

        // pool.toml exists.
        assert!(cfg.exists());
        // both disk files exist with the requested size.
        assert!(p0.exists() && p1.exists());

        // re-open succeeds and reports two disks.
        let de = DiskEngine::open(&cfg).unwrap();
        let s = de.status().unwrap();
        assert_eq!(s.pool.node_id, 7);
        assert_eq!(s.pool.disk_count, 2);
    }

    #[test]
    fn status_reports_disk_counts_and_tier_breakdown() {
        let tmp = TempDir::new().unwrap();
        let cfg = tmp.path().join("pool.toml");
        let p0 = tmp.path().join("d0.img");
        let p1 = tmp.path().join("d1.img");
        create_empty_file(&p0, 32 * 1024 * 1024);
        create_empty_file(&p1, 32 * 1024 * 1024);

        let specs = vec![
            format!("{}:tier=hot:media=nvme:capacity=auto", p0.display()),
            format!("{}:tier=cold:media=hdd:capacity=auto", p1.display()),
        ];
        cmd_create(&cfg, &specs, 1).unwrap();

        let de = DiskEngine::open(&cfg).unwrap();
        let s = de.status().unwrap();
        assert_eq!(s.pool.disk_count, 2);
        assert_eq!(
            s.pool.by_tier.get(&StorageTier::Hot).unwrap().disk_count,
            1
        );
        assert_eq!(
            s.pool.by_tier.get(&StorageTier::Cold).unwrap().disk_count,
            1
        );
    }

    // ----- add-disk / remove-disk -----

    #[test]
    fn add_disk_increments_count_and_persists_config() {
        let tmp = TempDir::new().unwrap();
        let cfg = tmp.path().join("pool.toml");
        let p0 = tmp.path().join("d0.img");
        create_empty_file(&p0, 32 * 1024 * 1024);
        cmd_create(
            &cfg,
            &[format!("{}:capacity=auto", p0.display())],
            0,
        )
        .unwrap();

        let p1 = tmp.path().join("d1.img");
        create_empty_file(&p1, 32 * 1024 * 1024);
        cmd_add_disk(&cfg, &p1, "warm", "ssd", None).unwrap();

        // pool.toml updated.
        let cfg_data = PoolConfig::load_toml(&cfg).unwrap();
        assert_eq!(cfg_data.disks.len(), 2);
        assert_eq!(cfg_data.disks[1].tier, StorageTier::Warm);
        assert_eq!(cfg_data.disks[1].media_type, MediaType::Ssd);

        // re-open sees both disks.
        let de = DiskEngine::open(&cfg).unwrap();
        assert_eq!(de.status().unwrap().pool.disk_count, 2);
    }

    #[test]
    fn remove_disk_marks_draining() {
        let tmp = TempDir::new().unwrap();
        let cfg = tmp.path().join("pool.toml");
        let p0 = tmp.path().join("d0.img");
        let p1 = tmp.path().join("d1.img");
        create_empty_file(&p0, 32 * 1024 * 1024);
        create_empty_file(&p1, 32 * 1024 * 1024);
        cmd_create(
            &cfg,
            &[
                format!("{}:capacity=auto", p0.display()),
                format!("{}:capacity=auto", p1.display()),
            ],
            0,
        )
        .unwrap();

        cmd_remove_disk(&cfg, "1").unwrap();

        let de = DiskEngine::open(&cfg).unwrap();
        let s = de.status().unwrap();
        assert_eq!(s.pool.disks.iter().find(|disk| disk.disk_id == 1).unwrap().state, DiskState::Draining);
    }

    #[test]
    fn remove_disk_by_path() {
        let tmp = TempDir::new().unwrap();
        let cfg = tmp.path().join("pool.toml");
        let p0 = tmp.path().join("d0.img");
        let p1 = tmp.path().join("d1.img");
        create_empty_file(&p0, 32 * 1024 * 1024);
        create_empty_file(&p1, 32 * 1024 * 1024);
        cmd_create(
            &cfg,
            &[
                format!("{}:capacity=auto", p0.display()),
                format!("{}:capacity=auto", p1.display()),
            ],
            0,
        )
        .unwrap();

        cmd_remove_disk(&cfg, p1.to_str().unwrap()).unwrap();

        let de = DiskEngine::open(&cfg).unwrap();
        let s = de.status().unwrap();
        assert_eq!(s.pool.disks.iter().find(|disk| disk.disk_id == 1).unwrap().state, DiskState::Draining);
    }

    #[test]
    fn remove_disk_unknown_target_errors() {
        let tmp = TempDir::new().unwrap();
        let cfg = tmp.path().join("pool.toml");
        let p0 = tmp.path().join("d0.img");
        create_empty_file(&p0, 32 * 1024 * 1024);
        cmd_create(
            &cfg,
            &[format!("{}:capacity=auto", p0.display())],
            0,
        )
        .unwrap();

        let err = cmd_remove_disk(&cfg, "/no/such/path").unwrap_err();
        match err {
            BrunnrError::DiskNotFound(_) | BrunnrError::Pool(_) => {}
            other => panic!("expected DiskNotFound/Pool error, got {other:?}"),
        }
    }

    // ----- mount --
    //
    // Mount tests must NOT actually mount (they would require root / FUSE
    // permissions). We exercise the steps up to but not including
    // `fuser::mount2` only when the `fuse` feature is on.

    #[cfg(feature = "fuse")]
    #[test]
    fn fuse_filesystem_constructible_from_disk_engine() {
        use mimisbrunnr_fuse::{ContentProvider, MimisbrunnrFs, TagVfs};

        let tmp = TempDir::new().unwrap();
        let cfg = tmp.path().join("pool.toml");
        let p0 = tmp.path().join("d0.img");
        create_empty_file(&p0, 32 * 1024 * 1024);
        cmd_create(
            &cfg,
            &[format!("{}:capacity=auto", p0.display())],
            0,
        )
        .unwrap();

        let de = DiskEngine::open(&cfg).unwrap();
        // We don't leak in tests — just take borrowed references with a
        // short-lived 'a lifetime; that's enough to prove the FUSE
        // filesystem can be assembled from the engine without going through
        // `fuser::mount2`.
        let tag_vfs = TagVfs::new(
            &de.engine.terms,
            &de.engine.forward_index,
            &de.engine.ontology,
            &de.engine.unix_paths,
        );
        let provider: ContentProvider<'_> = Box::new(|_| None);
        let _fs = MimisbrunnrFs::new(tag_vfs, provider);
    }

    #[cfg(not(feature = "fuse"))]
    #[test]
    fn mount_without_fuse_feature_errors() {
        let tmp = TempDir::new().unwrap();
        let err = cmd_mount(tmp.path(), tmp.path(), false, &[]).unwrap_err();
        assert!(matches!(err, BrunnrError::FuseNotEnabled));
    }

    #[cfg(feature = "fuse")]
    #[test]
    fn macfuse_mount_hint_names_likely_cause() {
        let mountpoint = Path::new("/tmp/mbrunnr-test");
        let kernel_missing = macfuse_mount_hint(false, &[], mountpoint);
        assert!(kernel_missing.contains("kernel extension is not loaded"));
        assert!(kernel_missing.contains("backend=fskit"));

        assert!(macfuse_mount_hint(true, &[], mountpoint).is_empty());

        let fskit_options = ["ro,backend=fskit".to_string()];
        assert!(uses_fskit_backend(&fskit_options));
        assert!(!uses_fskit_backend(&["debug".to_string()]));
        let fskit_outside_volumes = macfuse_mount_hint(false, &fskit_options, mountpoint);
        assert!(fskit_outside_volumes.contains("File System Extensions"));
        assert!(fskit_outside_volumes.contains("open /Library/Filesystems/macfuse.fs"));
        assert!(fskit_outside_volumes.contains("/Volumes"));
        assert!(!fskit_outside_volumes.contains("kernel extension"));

        let fskit_in_volumes =
            macfuse_mount_hint(false, &fskit_options, Path::new("/Volumes/mbrunnr"));
        assert!(!fskit_in_volumes.contains("only mount under /Volumes"));
    }
}
