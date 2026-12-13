//! `brunnr` — Mímisbrunnr pool management CLI (DESIGN Appendix A).
//!
//! Subcommands:
//!
//! - `create <disk-spec>...` — format a fresh pool.
//! - `status` — show pool health, per-disk capacity / used / state, tier
//!   breakdown.
//! - `add-disk <path>` / `remove-disk <id-or-path>` — disk lifecycle.
//! - `mount <mountpoint>` / `mount-unix <mountpoint>` —
//!   FUSE mounts (feature-gated behind `--features fuse`).
//! - `unmount <mountpoint>` — platform-specific unmount.

use std::path::PathBuf;

use clap::{Parser, Subcommand};
use mimisbrunnr_pool::DeviceSpec;

mod commands;

#[derive(Parser)]
#[command(name = "brunnr", about = "Mímisbrunnr pool management")]
struct Cli {
    /// One of the pool's devices, once per device in any order: a path, `<path>#<n>` for a
    /// partition, or `<path>@<offset>[+<length>]` for a byte range (sizes in bytes, K, M or G).
    #[arg(long = "device", global = true)]
    devices: Vec<DeviceSpec>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Create a fresh pool. Each disk-spec is
    /// `<path>[:tier=hot|warm|cold|glacier][:media=nvme|ssd|sdemmc|hdd|smr|remote][:capacity=N|auto]`.
    Create {
        /// Disk specifications.
        #[arg(required = true)]
        disks: Vec<String>,

        /// Node id for this machine.
        #[arg(long, default_value = "0")]
        node_id: u16,

        /// The pool's default chunking: `none`, `fixed:<size>` or `fastcdc:<min>,<avg>,<max>`
        /// (sizes in bytes, K or M), or a shorthand: fixed-64k, fixed-1m, fastcdc-small,
        /// fastcdc-default, fastcdc-large. Default: none.
        #[arg(long)]
        chunking: Option<String>,

        /// Objects at or below this size (bytes, K or M) are never cut. Default: 0.
        #[arg(long)]
        chunking_threshold: Option<String>,
    },

    /// Show pool status.
    Status,

    /// Add a disk to the existing pool.
    AddDisk {
        /// The new disk's device: a path, `<path>#<n>` or `<path>@<offset>[+<length>]`.
        device: String,

        /// Storage tier: hot | warm | cold | glacier.
        #[arg(long, default_value = "warm")]
        tier: String,

        /// Media type: nvme | ssd | hdd | smr | remote.
        #[arg(long, default_value = "ssd")]
        media: String,

        /// Capacity in bytes. Omit to inherit from the existing file size.
        #[arg(long)]
        capacity: Option<u64>,
    },

    /// Begin draining a disk (does not yet evacuate data).
    RemoveDisk {
        /// Disk id (decimal) or path.
        target: String,
    },

    /// Mount the full /tags + /paths filesystem (feature = "fuse").
    Mount {
        /// Mount point.
        mountpoint: PathBuf,

        /// Extra mount option passed to libfuse, e.g. `-o backend=fskit` or
        /// `-o debug` (repeatable).
        #[arg(short = 'o', long = "option")]
        options: Vec<String>,
    },

    /// Mount the Unix view (feature = "fuse").
    ///
    /// The mount root is the view's root: `<mountpoint>/<path>` is the
    /// object whose `unix-path` is `<path>`.
    MountUnix {
        /// Mount point.
        mountpoint: PathBuf,

        /// Extra mount option passed to libfuse, e.g. `-o backend=fskit` or
        /// `-o debug` (repeatable).
        #[arg(short = 'o', long = "option")]
        options: Vec<String>,
    },

    /// Unmount a mountpoint (best-effort, platform-specific).
    Unmount {
        /// Mount point.
        mountpoint: PathBuf,
    },
}

fn main() {
    env_logger::init();
    let cli = Cli::parse();

    let result = match cli.command {
        Commands::Create { disks, node_id, chunking, chunking_threshold } => {
            commands::cmd_create_with_chunking(&disks, node_id, chunking.as_deref(), chunking_threshold.as_deref())
        }
        Commands::Status => commands::cmd_status(&cli.devices),
        Commands::AddDisk { device, tier, media, capacity } => {
            commands::cmd_add_disk(&cli.devices, &device, &tier, &media, capacity)
        }
        Commands::RemoveDisk { target } => commands::cmd_remove_disk(&cli.devices, &target),
        Commands::Mount { mountpoint, options } => commands::cmd_mount(&cli.devices, &mountpoint, false, &options),
        Commands::MountUnix { mountpoint, options } => commands::cmd_mount(&cli.devices, &mountpoint, true, &options),
        Commands::Unmount { mountpoint } => commands::cmd_unmount(&mountpoint),
    };

    if let Err(e) = result {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}
