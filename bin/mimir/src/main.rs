//! `mimir` — query / mutation CLI for a Mímisbrunnr pool.
//!
//! Entry point: parse args with `clap`, open the [`DiskEngine`],
//! dispatch to a command handler in `mimir::commands`, and `checkpoint()` on
//! the way out so the trees are written and the journal trimmed.

#![forbid(unsafe_code)]

use std::{
    io::{self, Write},
    path::PathBuf,
    process::ExitCode,
};

use clap::{Args, Parser, Subcommand};
use log::LevelFilter;

use mimir::{
    commands::{self, CommandError},
    value_parse::ValueKind,
};
use mimisbrunnr::engine::DiskEngine;

#[derive(Parser, Debug)]
#[command(
    name = "mimir",
    version,
    about = "Mímisbrunnr query engine — ask the well",
    long_about = "\
mimir drives a Mímisbrunnr pool's DiskEngine.

Tag-name resolution: subcommands that take tag names auto-register any \
tag that the ontology doesn't yet know as a plain label. For attribute \
keys and collection flavours (grouping, ordered, …), install an ontology module \
via `mimir ontology install <module.toml>` first."
)]
struct Cli {
    /// Path to `pool.toml` (or a directory containing one).
    #[arg(long, default_value = "pool.toml", global = true)]
    pool: PathBuf,

    /// Bump log level. Repeat for trace.
    #[arg(short, long, global = true, action = clap::ArgAction::Count)]
    verbose: u8,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Allocate a fresh object id and print it. (Helper — not in DESIGN §A;
    /// exists so callers have a way to mint ids they can `tag` / `set` /
    /// `info` against.)
    Create,

    /// Add tags to an object.
    Tag {
        /// `obj:<n>` reference.
        oid: String,
        /// One or more tag names.
        #[arg(required = true)]
        tags: Vec<String>,
    },
    /// Remove a single tag from an object.
    Untag { oid: String, tag: String },
    /// Set an attribute on an object.
    Set {
        oid: String,
        key: String,
        value: String,
        /// Force a specific value type (int|float|text|timestamp|blob).
        #[arg(long, value_name = "KIND")]
        r#type: Option<String>,
    },
    /// Show every assertion attached to an object.
    Info { oid: String },

    /// Run a query against the pool.
    Query(QueryArgs),

    /// Run a SQL statement, or start an interactive SQL REPL when none is
    /// given (statements end with `;`; `.help` lists commands).
    Sql {
        /// SQL SELECT statement. Omit to enter the REPL.
        query: Option<String>,
    },

    /// Faceted exploration around `<tag>`.
    Explore {
        tag: String,
        #[arg(long, default_value = "16")]
        max_facets: usize,
    },

    /// Ontology management.
    Ontology {
        #[command(subcommand)]
        action: OntologyAction,
    },

    /// Subscription management.
    Watch {
        #[command(subcommand)]
        action: WatchAction,
    },

    /// Path-projection management.
    Project {
        #[command(subcommand)]
        action: ProjectAction,
    },
}

#[derive(Args, Debug)]
struct QueryArgs {
    /// Query body. Either an S-expression DSL string or, with `--sql`, a SQL
    /// SELECT statement.
    query: String,
    /// Treat `query` as SQL.
    #[arg(long)]
    sql: bool,
    /// Print the plan instead of executing.
    #[arg(long)]
    explain: bool,
}

#[derive(Subcommand, Debug)]
enum OntologyAction {
    /// List installed modules.
    List,
    /// `list` plus the orphan count and the rules not yet active.
    Status,
    /// The implication DAG, whole or around one tag.
    Graph {
        #[arg(long)]
        tag: Option<String>,
    },
    /// Write an installed module back out as source.
    Export {
        module_id: String,
        #[arg(short = 'o')]
        output: Option<PathBuf>,
    },
    /// Compile a module source into a compiled module (touches no pool).
    Compile {
        source: PathBuf,
        #[arg(short = 'o')]
        output: Option<PathBuf>,
    },
    /// Start a module source file (touches no pool).
    CreateModule { id: String, file: PathBuf },
    /// Add a tag declaration to a module source (touches no pool).
    AddTag {
        file: PathBuf,
        name: String,
        #[arg(long, default_value = "label")]
        kind: String,
        #[arg(long)]
        value_type: Option<String>,
    },
    /// Add an `implies` rule to a module source (touches no pool).
    AddRule { file: PathBuf, from: String, to: String },
    /// Upgrade an installed module from a compiled module or a module source.
    Upgrade {
        file: PathBuf,
        /// Apply the blocked changes, converting or dropping what no longer fits.
        #[arg(long)]
        force: bool,
    },
    /// Move every object carrying a tag to another tag.
    Migrate {
        tag: String,
        #[arg(long)]
        to: String,
    },
    /// Install a compiled module or a module source.
    Install {
        file: PathBuf,
        /// The application installing it; the module stays while any installer remains.
        #[arg(long, default_value = mimisbrunnr::ontology::DEFAULT_INSTALLER)]
        installer: String,
    },
    /// Remove an installed module by id.
    Remove {
        module_id: String,
        /// Remove the tags no other module declares from every object (RemoveUnique).
        #[arg(long, conflicts_with = "purge")]
        unique: bool,
        /// Remove every tag the module declares from every object (Purge).
        #[arg(long)]
        purge: bool,
    },
    /// Show tags no installed module declares, with their object counts.
    Orphans,
    /// Remove every orphan tag from every object and the ontology.
    Scrub {
        #[arg(long, required = true)]
        orphans: bool,
    },
    /// List the objects violating constraints, by constraint.
    Conflicts,
    /// Print a tag definition + its implication closure.
    Show { tag: String },
    /// Adopt an orphan tag into an installed module.
    Adopt {
        orphan: String,
        #[arg(long)]
        into: String,
    },
}

#[derive(Subcommand, Debug)]
enum WatchAction {
    /// Register a subscription. Query is an S-expression DSL string.
    Register {
        #[arg(long)]
        name: String,
        sexpr: String,
    },
    /// List all registered subscriptions.
    List,
    /// Drain pending events from a subscription as JSON-ish lines.
    Drain { name: String },
    /// Tear down a subscription.
    Unsubscribe { name: String },
    /// Continuously stream events. (not implemented yet)
    Stream { name: String },
}

#[derive(Subcommand, Debug)]
enum ProjectAction {
    /// Record `path` as a `unix-path` of `oid`.
    SetPath { oid: String, path: String },
    /// Print the Unix view, or the subtree under `path`.
    Tree { path: Option<String> },
    /// Walk a host directory and create one object per file. This does
    /// not read file contents into the blob store.
    Import { dir: PathBuf },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    init_logging(cli.verbose);

    match dispatch(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            let _ = writeln!(io::stderr(), "error: {e}");
            ExitCode::from(1)
        }
    }
}

fn init_logging(verbose: u8) {
    let level = match verbose {
        0 => LevelFilter::Warn,
        1 => LevelFilter::Info,
        2 => LevelFilter::Debug,
        _ => LevelFilter::Trace,
    };
    let _ = env_logger::Builder::from_default_env()
        .filter_level(level)
        .try_init();
}

fn resolve_pool_toml(p: &std::path::Path) -> PathBuf {
    if p.is_dir() {
        p.join("pool.toml")
    } else {
        p.to_path_buf()
    }
}

/// The module-source commands, which touch no pool: run, or hand the command back.
fn run_host<W: Write>(out: &mut W, cmd: Commands) -> Result<Option<Commands>, CommandError> {
    use mimir::module_source;
    let Commands::Ontology { action } = cmd else { return Ok(Some(cmd)) };
    match action {
        OntologyAction::Compile { source, output } => module_source::run_compile(out, &source, output.as_deref())?,
        OntologyAction::CreateModule { id, file } => module_source::run_create_module(out, &id, &file)?,
        OntologyAction::AddTag { file, name, kind, value_type } => {
            module_source::run_add_tag(out, &file, &name, &kind, value_type.as_deref())?;
        }
        OntologyAction::AddRule { file, from, to } => module_source::run_add_rule(out, &file, &from, &to)?,
        action => return Ok(Some(Commands::Ontology { action })),
    }
    Ok(None)
}

fn dispatch(cli: Cli) -> Result<(), CommandError> {
    let Some(command) = run_host(&mut io::stdout().lock(), cli.command)? else { return Ok(()) };
    let cli = Cli { command, ..cli };
    let pool_toml = resolve_pool_toml(&cli.pool);
    let mut engine = DiskEngine::open(&pool_toml).map_err(CommandError::Engine)?;
    let mut stdout = io::stdout().lock();

    let mutated = run(&mut engine, &mut stdout, cli.command)?;
    drop(stdout);

    if mutated {
        engine.checkpoint().map_err(CommandError::Engine)?;
    }
    Ok(())
}

/// Run a single command. Returns whether the command performed a durable
/// mutation that should trigger a `checkpoint()` before exit.
fn run<W: Write>(
    engine: &mut DiskEngine,
    out: &mut W,
    cmd: Commands,
) -> Result<bool, CommandError> {
    match cmd {
        Commands::Create => {
            commands::run_create(engine, out)?;
            Ok(true)
        }
        Commands::Tag { oid, tags } => {
            commands::run_tag(engine, out, &oid, &tags)?;
            Ok(true)
        }
        Commands::Untag { oid, tag } => {
            commands::run_untag(engine, out, &oid, &tag)?;
            Ok(true)
        }
        Commands::Set {
            oid,
            key,
            value,
            r#type,
        } => {
            let kind = match r#type.as_deref() {
                None => ValueKind::Auto,
                Some(s) => ValueKind::parse_kind(s).map_err(CommandError::BadArg)?,
            };
            commands::run_set(engine, out, &oid, &key, &value, kind)?;
            Ok(true)
        }
        Commands::Info { oid } => {
            commands::run_info(engine, out, &oid)?;
            Ok(false)
        }

        Commands::Query(QueryArgs {
            query,
            sql,
            explain,
        }) => {
            if sql {
                commands::run_query_sql(engine, out, &query, explain)?;
            } else {
                commands::run_query_sexpr(engine, out, &query, explain)?;
            }
            Ok(false)
        }

        Commands::Sql { query } => {
            match query {
                Some(sql) => commands::run_query_sql(engine, out, &sql, false)?,
                None => commands::run_sql_repl(
                    engine,
                    io::stdin().lock(),
                    out,
                    &mut io::stderr().lock(),
                )?,
            }
            Ok(false)
        }

        Commands::Explore { tag, max_facets } => {
            commands::run_explore(engine, out, &tag, max_facets)?;
            Ok(false)
        }

        Commands::Ontology { action } => match action {
            OntologyAction::List => {
                commands::run_ontology_list(engine, out)?;
                Ok(false)
            }
            OntologyAction::Upgrade { file, force } => {
                commands::run_ontology_upgrade(engine, out, &file, force)?;
                Ok(true)
            }
            OntologyAction::Migrate { tag, to } => {
                commands::run_ontology_migrate(engine, out, &tag, &to)?;
                Ok(true)
            }
            OntologyAction::Status => {
                commands::run_ontology_status(engine, out)?;
                Ok(false)
            }
            OntologyAction::Graph { tag } => {
                commands::run_ontology_graph(engine, out, tag.as_deref())?;
                Ok(false)
            }
            OntologyAction::Export { module_id, output } => {
                commands::run_ontology_export(engine, out, &module_id, output.as_deref())?;
                Ok(false)
            }
            OntologyAction::Compile { .. }
            | OntologyAction::CreateModule { .. }
            | OntologyAction::AddTag { .. }
            | OntologyAction::AddRule { .. } => unreachable!("host commands run before the pool opens"),
            OntologyAction::Install { file, installer } => {
                commands::run_ontology_install(engine, out, &file, &installer)?;
                Ok(true)
            }
            OntologyAction::Remove { module_id, unique, purge } => {
                use mimisbrunnr::ontology::ScrubPolicy;
                let policy = match (unique, purge) {
                    (_, true) => ScrubPolicy::Purge,
                    (true, false) => ScrubPolicy::RemoveUnique,
                    (false, false) => ScrubPolicy::Preserve,
                };
                commands::run_ontology_remove(engine, out, &module_id, policy)?;
                Ok(true)
            }
            OntologyAction::Scrub { orphans: _ } => {
                commands::run_ontology_scrub_orphans(engine, out)?;
                Ok(true)
            }
            OntologyAction::Orphans => {
                commands::run_ontology_orphans(engine, out)?;
                Ok(false)
            }
            OntologyAction::Conflicts => {
                commands::run_ontology_conflicts(engine, out)?;
                Ok(false)
            }
            OntologyAction::Show { tag } => {
                commands::run_ontology_show(engine, out, &tag)?;
                Ok(false)
            }
            OntologyAction::Adopt { orphan, into } => {
                commands::run_ontology_adopt(engine, out, &orphan, &into)?;
                Ok(true)
            }
        },

        Commands::Watch { action } => match action {
            WatchAction::Register { name, sexpr } => {
                commands::run_watch_register(engine, out, &name, &sexpr)?;
                Ok(true)
            }
            WatchAction::List => {
                commands::run_watch_list(engine, out)?;
                Ok(false)
            }
            WatchAction::Drain { name } => {
                commands::run_watch_drain(engine, out, &name)?;
                Ok(true)
            }
            WatchAction::Unsubscribe { name } => {
                commands::run_watch_unsubscribe(engine, out, &name)?;
                Ok(true)
            }
            WatchAction::Stream { name } => {
                commands::run_watch_stream(engine, out, &name)?;
                Ok(false)
            }
        },

        Commands::Project { action } => match action {
            ProjectAction::SetPath { oid, path } => {
                commands::run_project_set_path(engine, out, &oid, &path)?;
                Ok(true)
            }
            ProjectAction::Tree { path } => {
                commands::run_project_tree(engine, out, path.as_deref())?;
                Ok(false)
            }
            ProjectAction::Import { dir } => {
                commands::run_project_import(engine, out, &dir)?;
                Ok(true)
            }
        },
    }
}
