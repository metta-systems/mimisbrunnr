//! Command handlers — one `pub fn` per CLI subcommand.
//!
//! All commands take a `&mut DiskEngine`, perform their work, and **never**
//! call `checkpoint()` themselves; the caller (the binary, or a test)
//! checkpoints after the dispatch.
//!
//! Output goes to a generic `&mut dyn Write` so unit tests can capture it. In
//! the binary we pass `std::io::stdout()` for stdout-bound output and
//! `std::io::stderr()` for diagnostics.

use std::io::Write;
use std::path::Path;

use mimisbrunnr::{
    engine::{DiskEngine, Durability::Sync as SYNC, EngineError},
    ontology::{DEFAULT_INSTALLER, OntologyError},
    query::{QueryParser, explain as explain_query, to_sexpr},
    sql::{Cell, RecordFields, SqlEngine, SqlError, SqlOutput, explain as explain_sql},
    types::{
        Assertion, ChangeInterest, ObjectId, Query, TagId, TagSemantics, Value,
    },
    unix::{Importer, UNIX_INTEROP_MODULE, UNIX_PATH_TAG_NAME, build_path_attr},
    watch::Retention,
};

use crate::{
    oid::parse_oid,
    value_parse::{ValueKind, parse_value},
};

/// Public command error. Wrapping engine + parse + IO errors lets the binary
/// print a single line and exit non-zero.
#[derive(Debug)]
pub enum CommandError {
    Engine(EngineError),
    Sql(SqlError),
    Query(mimisbrunnr::query::QueryError),
    Ontology(OntologyError),
    Unix(mimisbrunnr::unix::UnixError),
    Io(std::io::Error),
    BadArg(String),
    NotFound(String),
    Unimplemented(&'static str),
}

impl std::fmt::Display for CommandError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Engine(e) => write!(f, "engine: {e}"),
            Self::Sql(e) => write!(f, "sql: {e}"),
            Self::Query(e) => write!(f, "query: {e}"),
            Self::Ontology(e) => write!(f, "ontology: {e}"),
            Self::Unix(e) => write!(f, "unix: {e}"),
            Self::Io(e) => write!(f, "io: {e}"),
            Self::BadArg(m) => write!(f, "bad argument: {m}"),
            Self::NotFound(m) => write!(f, "not found: {m}"),
            Self::Unimplemented(m) => write!(f, "not implemented yet: {m}"),
        }
    }
}

impl std::error::Error for CommandError {}

impl From<EngineError> for CommandError {
    fn from(e: EngineError) -> Self {
        Self::Engine(e)
    }
}
impl From<SqlError> for CommandError {
    fn from(e: SqlError) -> Self {
        Self::Sql(e)
    }
}
impl From<mimisbrunnr::query::QueryError> for CommandError {
    fn from(e: mimisbrunnr::query::QueryError) -> Self {
        Self::Query(e)
    }
}
impl From<OntologyError> for CommandError {
    fn from(e: OntologyError) -> Self {
        Self::Ontology(e)
    }
}
impl From<mimisbrunnr::unix::UnixError> for CommandError {
    fn from(e: mimisbrunnr::unix::UnixError) -> Self {
        Self::Unix(e)
    }
}
impl From<std::io::Error> for CommandError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

/// Convenience alias for command return values.
pub type CommandResult<T = ()> = Result<T, CommandError>;

// =========================================================================
// Object operations.
// =========================================================================

/// `mimir tag obj:<oid> <tag1> <tag2> ...`
///
/// Tags missing from the ontology are auto-registered as `Label`-semantics
/// tags via [`mimisbrunnr::engine::Engine::register_tag`] before the assertion
/// is recorded.
pub fn run_tag<W: Write>(
    engine: &mut DiskEngine,
    out: &mut W,
    oid_arg: &str,
    tag_names: &[String],
) -> CommandResult {
    let oid = parse_oid(oid_arg).map_err(CommandError::BadArg)?;
    ensure_object(engine, oid)?;

    for tag_name in tag_names {
        let tag_id = engine.engine.resolve_or_register_tag(tag_name)?;
        engine.add_tag(oid, tag_id, SYNC)?;
        writeln!(out, "tagged {oid} {tag_name}")?;
    }
    Ok(())
}

/// `mimir untag obj:<oid> <tag>`
pub fn run_untag<W: Write>(
    engine: &mut DiskEngine,
    out: &mut W,
    oid_arg: &str,
    tag_name: &str,
) -> CommandResult {
    let oid = parse_oid(oid_arg).map_err(CommandError::BadArg)?;
    let tag_id = resolve_existing_tag(engine, tag_name)?;
    engine.remove_tag(oid, tag_id, SYNC)?;
    writeln!(out, "untagged {oid} {tag_name}")?;
    Ok(())
}

/// `mimir set obj:<oid> <key> <value> [--type <kind>]`
pub fn run_set<W: Write>(
    engine: &mut DiskEngine,
    out: &mut W,
    oid_arg: &str,
    key: &str,
    raw_value: &str,
    kind: ValueKind,
) -> CommandResult {
    let oid = parse_oid(oid_arg).map_err(CommandError::BadArg)?;
    ensure_object(engine, oid)?;
    let key_id = engine.engine.resolve_or_register_tag(key)?;
    let value = parse_value(raw_value, kind).map_err(CommandError::BadArg)?;
    engine.set_attr(oid, key_id, value.clone(), SYNC)?;
    writeln!(out, "set {oid} {key}={value}")?;
    Ok(())
}

/// `mimir info obj:<oid>` — show every assertion attached to the object.
pub fn run_info<W: Write>(
    engine: &mut DiskEngine,
    out: &mut W,
    oid_arg: &str,
) -> CommandResult {
    let oid = parse_oid(oid_arg).map_err(CommandError::BadArg)?;
    let raw = oid.to_u64();
    let rec = engine
        .engine
        .object_table
        .get(raw)
        .map_err(EngineError::from)?
        .ok_or_else(|| CommandError::NotFound(format!("{oid}")))?;
    writeln!(out, "object={oid}")?;
    writeln!(
        out,
        "state={:?} content={:?} length={} stored_length={}",
        rec.state().unwrap_or(mimisbrunnr::types::ObjectState::Active),
        rec.content_kind().map_err(|error| CommandError::BadArg(error.to_string()))?,
        rec.length,
        rec.stored_length,
    )?;

    // Snapshot assertions for this oid.
    let assertions = engine.engine.assertions_of(oid)?;
    for (a, origin) in assertions {
        match a {
            Assertion::Tag(t) => {
                let name = name_or_id(engine, t);
                writeln!(out, "tag={name} origin={origin:?}")?;
            }
            Assertion::Attr { key, value } => {
                let name = name_or_id(engine, key);
                writeln!(out, "attr={name} value={value} origin={origin:?}")?;
            }
            Assertion::Relation { predicate, target } => {
                let name = name_or_id(engine, predicate);
                writeln!(
                    out,
                    "relation={name} target={target} origin={origin:?}"
                )?;
            }
        }
    }
    Ok(())
}

// =========================================================================
// Queries.
// =========================================================================

/// `mimir query "<sexpr>"` — DSL form.
pub fn run_query_sexpr<W: Write>(
    engine: &mut DiskEngine,
    out: &mut W,
    sexpr: &str,
    explain_only: bool,
) -> CommandResult {
    let query = parse_sexpr(engine, sexpr)?;
    if explain_only {
        write!(out, "{}", explain_query(&query))?;
        return Ok(());
    }
    let mut ids = engine.engine.query_full(&query)?;
    ids.sort();
    for oid in &ids {
        writeln!(out, "{oid}")?;
    }
    writeln!(out, "({} result{})", ids.len(), if ids.len() == 1 { "" } else { "s" })?;
    Ok(())
}

/// `mimir query --sql "<sql>"`
pub fn run_query_sql<W: Write>(
    engine: &mut DiskEngine,
    out: &mut W,
    sql: &str,
    explain_only: bool,
) -> CommandResult {
    if explain_only {
        let plan = explain_sql(sql, &engine.engine.ontology)?;
        write!(out, "{plan}")?;
        return Ok(());
    }
    let executor = mimisbrunnr::query::QueryExecutor::new(
        &engine.engine.terms,
        &engine.engine.forward_index,
        &engine.engine.ontology,
    );
    let records = |oid: mimisbrunnr::types::ObjectId| record_fields(&engine.engine, oid);
    let sql_engine = SqlEngine::new(executor, &engine.engine.ontology)
        .with_records(&records)
        .with_sequences(&engine.engine.sequences);
    match sql_engine.execute(sql)? {
        SqlOutput::Rows(rows) => {
            for oid in &rows {
                writeln!(out, "{oid}")?;
            }
            writeln!(out, "({} row{})", rows.len(), if rows.len() == 1 { "" } else { "s" })?;
        }
        SqlOutput::Count(c) => writeln!(out, "count={c}")?,
        SqlOutput::Table { columns, rows } => {
            let header: Vec<&str> = columns.iter().map(|column| column.name()).collect();
            writeln!(out, "{}", header.join("\t"))?;
            for row in &rows {
                let cells: Vec<String> = row
                    .iter()
                    .map(|cell| match cell {
                        Cell::Id(oid) => oid.to_string(),
                        Cell::Size(size) => size.to_string(),
                        Cell::Timestamp(ns) => ns.to_string(),
                    })
                    .collect();
                writeln!(out, "{}", cells.join("\t"))?;
            }
            writeln!(out, "({} row{})", rows.len(), if rows.len() == 1 { "" } else { "s" })?;
        }
    }
    Ok(())
}

/// An object's record-field columns: `changed` is the latest of its payload, description
/// (forward entry) and state change times (METADATA-DESIGN§1.1).
pub fn record_fields(
    engine: &mimisbrunnr::engine::Engine,
    oid: mimisbrunnr::types::ObjectId,
) -> Result<Option<RecordFields>, SqlError> {
    let record = engine.object_table.get(oid.to_u64()).map_err(|error| SqlError::Record(error.into()))?;
    let Some(record) = record else { return Ok(None) };
    let described_ns = engine.forward_index.entry(oid)?.map_or(i64::MIN, |entry| entry.modified_ns);
    Ok(Some(RecordFields {
        size: record.length,
        created_ns: record.created_ns,
        modified_ns: record.modified_ns,
        changed_ns: record.modified_ns.max(described_ns).max(record.state_ns),
    }))
}

/// `mimir sql` with no statement — interactive SQL REPL.
///
/// Reads statements from `input` (terminated by `;`, possibly spanning
/// lines) and runs each through [`run_query_sql`]. Dot-commands at the start
/// of a statement: `.help`, `.quit`, `.tables`, `.tags`, `.schema`. Prompts go
/// to `prompt`, so piping SQL into the REPL keeps `out` clean. A failing
/// statement prints its error and the REPL continues.
pub fn run_sql_repl<R: std::io::BufRead, W: Write, P: Write>(
    engine: &mut DiskEngine,
    input: R,
    out: &mut W,
    prompt: &mut P,
) -> CommandResult {
    writeln!(prompt, "mimir sql — type SQL statements ending with `;`, or .help")?;
    let mut statement = String::new();
    let mut lines = input.lines();
    loop {
        write!(prompt, "{}", if statement.is_empty() { "sql> " } else { "  -> " })?;
        prompt.flush()?;
        let Some(line) = lines.next() else { break };
        let line = line?;
        let trimmed = line.trim();

        if statement.is_empty() {
            match trimmed {
                "" => continue,
                ".quit" | ".exit" | ".q" => break,
                ".help" | ".h" => {
                    write_sql_help(out)?;
                    continue;
                }
                ".tables" => {
                    writeln!(out, "objects  (the only table — every object in the pool)")?;
                    continue;
                }
                ".tags" | ".schema" => {
                    let attributes_only = trimmed == ".schema";
                    let mut definitions: Vec<_> = engine.engine.ontology.tags.values().collect();
                    definitions.sort_by(|left, right| left.name.cmp(&right.name));
                    for definition in definitions {
                        let is_attribute =
                            matches!(definition.semantics, TagSemantics::Attribute { .. });
                        if !attributes_only || is_attribute {
                            writeln!(out, "  {} {:?}", definition.name, definition.semantics)?;
                        }
                    }
                    continue;
                }
                dot if dot.starts_with('.') => {
                    writeln!(out, "unknown command {dot}; try .help")?;
                    continue;
                }
                _ => {}
            }
        }

        statement.push_str(&line);
        statement.push('\n');
        if statement.trim_end().ends_with(';') {
            let sql = statement.trim().trim_end_matches(';').trim().to_string();
            statement.clear();
            if sql.is_empty() {
                continue;
            }
            if let Err(error) = run_query_sql(engine, out, &sql, false) {
                writeln!(out, "error: {error}")?;
            }
        }
    }
    writeln!(prompt)?;
    Ok(())
}

fn write_sql_help<W: Write>(out: &mut W) -> CommandResult {
    writeln!(out, "Commands:")?;
    writeln!(out, "  .help     Show this help")?;
    writeln!(out, "  .quit     Exit the REPL")?;
    writeln!(out, "  .tables   List tables")?;
    writeln!(out, "  .tags     List registered tags")?;
    writeln!(out, "  .schema   List attribute tags and their value types")?;
    writeln!(out)?;
    writeln!(out, "Statements (see `mimisbrunnr-sql` for the full surface):")?;
    writeln!(out, "  SELECT * FROM objects WHERE tag = 'electronic';")?;
    writeln!(out, "  SELECT * FROM objects WHERE tag IN ('rock', 'jazz');")?;
    writeln!(out, "  SELECT * FROM objects WHERE artist = 'Aphex Twin';")?;
    writeln!(out, "  SELECT * FROM objects WHERE year >= 1990 AND NOT tag = 'favorite';")?;
    writeln!(out, "  SELECT * FROM objects WHERE isa('media') LIMIT 10;")?;
    writeln!(out, "  SELECT COUNT(*) FROM objects WHERE tag = 'ambient';")?;
    Ok(())
}

/// `mimir explore <tag>` — faceted breakdown of objects carrying `tag`.
pub fn run_explore<W: Write>(
    engine: &mut DiskEngine,
    out: &mut W,
    tag_name: &str,
    max_facets: usize,
) -> CommandResult {
    let tag_id = resolve_existing_tag(engine, tag_name)?;

    let executor = mimisbrunnr::query::QueryExecutor::new(
        &engine.engine.terms,
        &engine.engine.forward_index,
        &engine.engine.ontology,
    );
    let explorer = mimisbrunnr::query::FacetedExplorer::new(&executor);
    let groups = explorer.explore(&Query::has_tag(tag_id), max_facets)?;
    writeln!(out, "selection={tag_name} facets={}", groups.len())?;
    for g in &groups {
        let name = name_or_id(engine, g.tag);
        writeln!(out, "{name}\t{}", g.count)?;
    }
    Ok(())
}

// =========================================================================
// Ontology.
// =========================================================================

/// `mimir ontology list` — installed modules.
pub fn run_ontology_list<W: Write>(
    engine: &mut DiskEngine,
    out: &mut W,
) -> CommandResult {
    let mut modules: Vec<_> = engine.engine.ontology.installed_modules.values().collect();
    modules.sort_by(|a, b| a.id.cmp(&b.id));
    writeln!(out, "modules={}", modules.len())?;
    for m in &modules {
        writeln!(
            out,
            "id={} version={} name={:?} installers={} tags={} implications={}",
            m.id,
            m.version,
            m.name,
            m.installers.join(","),
            m.installed_tags.len(),
            m.installed_implications.len()
        )?;
    }
    Ok(())
}

/// `mimir ontology install <file> [--installer NAME]`: installs a compiled module, or
/// compiles a module source and installs it, for `installer`.
pub fn run_ontology_install<W: Write>(
    engine: &mut DiskEngine,
    out: &mut W,
    path: &Path,
    installer: &str,
) -> CommandResult {
    let compiled = crate::module_source::read_module(path)?;
    let res = engine.install_compiled_module(compiled, installer, SYNC)?;
    writeln!(
        out,
        "installed module={} name={:?} tags_registered={} tags_skipped={} implications_added={}",
        res.module_id,
        res.module_name,
        res.tags_registered,
        res.tags_skipped,
        res.implications_added
    )?;
    write_ambiguous_names(out, &res.names_made_ambiguous)?;
    write_violations(engine, out, &res.violations)?;
    Ok(())
}

/// One line per bare name the change made ambiguous: the name no longer resolves on its own,
/// every tag sharing it is kept, and each stays reachable by the qualified name listed.
fn write_ambiguous_names<W: Write>(out: &mut W, names: &[mimisbrunnr::ontology::AmbiguousName]) -> CommandResult {
    for ambiguous in names {
        let candidates: Vec<String> = ambiguous.candidates.iter().map(|candidate| format!("{candidate:?}")).collect();
        writeln!(
            out,
            "ambiguous name {:?}: no longer resolves on its own, all {} tags kept; use one of {}",
            ambiguous.name,
            candidates.len(),
            candidates.join(", ")
        )?;
    }
    Ok(())
}

/// One line per violated constraint, then its objects.
fn write_violations<W: Write>(
    engine: &DiskEngine,
    out: &mut W,
    violations: &[mimisbrunnr::ontology::ConstraintViolation],
) -> CommandResult {
    for violation in violations {
        let objects: Vec<String> = violation.objects.iter().map(ToString::to_string).collect();
        writeln!(
            out,
            "violated {} objects={} [{}]",
            engine.engine.constraint_name(&violation.constraint),
            objects.len(),
            objects.join(" ")
        )?;
    }
    Ok(())
}

/// `mimir ontology conflicts`
pub fn run_ontology_conflicts<W: Write>(engine: &mut DiskEngine, out: &mut W) -> CommandResult {
    let violations = engine.engine.constraint_violations()?;
    writeln!(out, "conflicts={}", violations.len())?;
    write_violations(engine, out, &violations)
}

/// `mimir ontology remove <module-id> [--unique | --purge]`
pub fn run_ontology_remove<W: Write>(
    engine: &mut DiskEngine,
    out: &mut W,
    module_id: &str,
    policy: mimisbrunnr::ontology::ScrubPolicy,
) -> CommandResult {
    let dropped = engine.remove_ontology_module(module_id, policy, SYNC)?;
    writeln!(out, "removed module={module_id} policy={policy:?} tags_dropped={}", dropped.len())?;
    Ok(())
}

/// `mimir ontology upgrade <file> [--force]`: a blocked upgrade prints its report — per
/// change, the objects it touches, the values that convert or go, and the migration plan —
/// and changes nothing.
pub fn run_ontology_upgrade<W: Write>(engine: &mut DiskEngine, out: &mut W, path: &Path, force: bool) -> CommandResult {
    let compiled = crate::module_source::read_module(path)?;
    match engine.upgrade_compiled_module(compiled, force, SYNC) {
        Ok(res) => {
            writeln!(out, "upgraded module={} tags_registered={}", res.module_id, res.tags_registered)?;
            write_ambiguous_names(out, &res.names_made_ambiguous)?;
            write_violations(engine, out, &res.violations)
        }
        Err(EngineError::UpgradeBlocked(reports)) => {
            writeln!(out, "blocked changes={} (apply with --force)", reports.len())?;
            for report in &reports {
                writeln!(
                    out,
                    "{}: objects={} converted={} dropped={}\n  plan: {}",
                    report.change, report.objects, report.converted, report.dropped, report.plan
                )?;
            }
            Err(EngineError::UpgradeBlocked(reports).into())
        }
        Err(error) => Err(error.into()),
    }
}

/// `mimir ontology migrate <tag> --to <tag>`
pub fn run_ontology_migrate<W: Write>(engine: &mut DiskEngine, out: &mut W, source: &str, target: &str) -> CommandResult {
    let (source_tag, target_tag) = (resolve_existing_tag(engine, source)?, resolve_existing_tag(engine, target)?);
    let changes = engine.migrate(source_tag, target_tag, SYNC)?;
    writeln!(out, "migrated {source} -> {target} changes={changes}")?;
    Ok(())
}

/// `mimir ontology status`: `list`, the orphan count and the rules not yet active.
pub fn run_ontology_status<W: Write>(engine: &mut DiskEngine, out: &mut W) -> CommandResult {
    run_ontology_list(engine, out)?;
    writeln!(out, "orphans={}", engine.engine.ontology.orphans().len())?;
    // TODO(ONTOLOGY22): rules installing or removing by a resumable rework.
    writeln!(out, "rules_pending=0")?;
    Ok(())
}

/// `mimir ontology graph [--tag <t>]`: every implication `from -> to`, or one tag's
/// ancestors and descendants.
pub fn run_ontology_graph<W: Write>(engine: &mut DiskEngine, out: &mut W, tag: Option<&str>) -> CommandResult {
    let ontology = &engine.engine.ontology;
    let names = |tags: Vec<TagId>| -> String {
        let mut names: Vec<String> = tags.into_iter().map(|tag| ontology.qualified_name(tag)).collect();
        names.sort();
        names.join(" ")
    };
    match tag {
        Some(name) => {
            let tag = ontology.resolve(name)?;
            let closures = &engine.engine.closures;
            writeln!(out, "tag={}", ontology.qualified_name(tag))?;
            writeln!(out, "ancestors: {}", names(closures.ancestors(tag).to_vec()))?;
            writeln!(out, "descendants: {}", names(closures.descendants(tag).to_vec()))?;
        }
        None => {
            let mut edges: Vec<(String, String)> =
                ontology.dag.edges().map(|(from, to)| (ontology.qualified_name(from), ontology.qualified_name(to))).collect();
            edges.sort();
            writeln!(out, "implications={}", edges.len())?;
            for (from, to) in edges {
                writeln!(out, "{from} -> {to}")?;
            }
        }
    }
    Ok(())
}

/// `mimir ontology export <module> [-o <file>]`: the installed module as source, to `file`
/// or the output.
pub fn run_ontology_export<W: Write>(engine: &mut DiskEngine, out: &mut W, module_id: &str, file: Option<&Path>) -> CommandResult {
    let source = crate::module_source::export_source(&engine.engine.ontology, module_id)?;
    match file {
        Some(file) => {
            std::fs::write(file, source)?;
            writeln!(out, "exported module={module_id} file={}", file.display())?;
        }
        None => out.write_all(source.as_bytes())?,
    }
    Ok(())
}

/// `mimir ontology scrub --orphans`
pub fn run_ontology_scrub_orphans<W: Write>(engine: &mut DiskEngine, out: &mut W) -> CommandResult {
    let dropped = engine.scrub_orphans(SYNC)?;
    writeln!(out, "scrubbed orphans={}", dropped.len())?;
    Ok(())
}

/// `mimir ontology orphans` — tags no installed module declares, with the number of
/// objects carrying each.
pub fn run_ontology_orphans<W: Write>(
    engine: &mut DiskEngine,
    out: &mut W,
) -> CommandResult {
    let orphans = engine.engine.ontology.orphans();
    writeln!(out, "orphans={}", orphans.len())?;
    for tag in &orphans {
        let name = engine.engine.ontology.tags.get(tag).map_or("?", |def| def.name.as_str());
        writeln!(out, "{name}\t{}\tobjects={}", tag.raw(), engine.engine.tag_holder_count(*tag)?)?;
    }
    Ok(())
}

/// `mimir ontology show <tag>` — tag definition + implication closure.
pub fn run_ontology_show<W: Write>(
    engine: &mut DiskEngine,
    out: &mut W,
    name: &str,
) -> CommandResult {
    let id = resolve_existing_tag(engine, name)?;
    let def = engine
        .engine
        .ontology
        .tags
        .get(&id)
        .cloned()
        .ok_or_else(|| CommandError::NotFound(format!("tag-def {name:?}")))?;
    writeln!(
        out,
        "name={} id={} semantics={:?} storage={:?}",
        def.name,
        def.id.raw(),
        def.semantics,
        def.storage
    )?;
    let closure = engine.engine.ontology.materialise(&[id]);
    writeln!(out, "closure={}", closure.len())?;
    for t in &closure {
        let name = name_or_id(engine, *t);
        writeln!(out, "{name}\t{}", t.raw())?;
    }
    Ok(())
}

/// `mimir ontology adopt <tag> --into <module>`
pub fn run_ontology_adopt<W: Write>(
    engine: &mut DiskEngine,
    out: &mut W,
    orphan: &str,
    module_id: &str,
) -> CommandResult {
    let tag = resolve_existing_tag(engine, orphan)?;
    engine.adopt_orphan(tag, module_id, SYNC)?;
    writeln!(out, "adopted tag={orphan} into={module_id}")?;
    Ok(())
}

// =========================================================================
// Subscriptions.
// =========================================================================

/// `mimir watch "<sexpr>" --name <n>` — register a subscription.
pub fn run_watch_register<W: Write>(
    engine: &mut DiskEngine,
    out: &mut W,
    name: &str,
    sexpr: &str,
) -> CommandResult {
    let query = parse_sexpr(engine, sexpr)?;
    let id = engine.subscribe(
        name.to_string(),
        query,
        ChangeInterest::ALL,
        Retention::default(),
    )?;
    writeln!(out, "subscription_id={id} name={name}")?;
    Ok(())
}

/// `mimir watch list`
pub fn run_watch_list<W: Write>(
    engine: &mut DiskEngine,
    out: &mut W,
) -> CommandResult {
    let mut subs: Vec<_> = engine
        .engine
        .subscriptions
        .subscriptions
        .values()
        .collect();
    subs.sort_by_key(|s| s.id);
    writeln!(out, "subscriptions={}", subs.len())?;
    for s in &subs {
        writeln!(
            out,
            "id={} name={:?} state={:?} cursor={} pending={} sexpr={}",
            s.id,
            s.name,
            s.state,
            s.cursor,
            engine
                .engine
                .subscriptions
                .pending_events
                .get(&s.id)
                .map(|q| q.len())
                .unwrap_or(0),
            to_sexpr(&s.query, |t| name_or_id(engine, t)),
        )?;
    }
    Ok(())
}

/// `mimir watch drain <name>` — drain pending events as JSON-ish lines.
pub fn run_watch_drain<W: Write>(
    engine: &mut DiskEngine,
    out: &mut W,
    name: &str,
) -> CommandResult {
    let id = sub_id_by_name(engine, name)
        .ok_or_else(|| CommandError::NotFound(format!("subscription {name:?}")))?;
    let events = engine.engine.subscriptions.drain(id);
    writeln!(out, "drained={}", events.len())?;
    for ev in &events {
        writeln!(out, "{ev}")?;
    }
    Ok(())
}

/// `mimir watch unsubscribe <name>`
pub fn run_watch_unsubscribe<W: Write>(
    engine: &mut DiskEngine,
    out: &mut W,
    name: &str,
) -> CommandResult {
    let id = sub_id_by_name(engine, name)
        .ok_or_else(|| CommandError::NotFound(format!("subscription {name:?}")))?;
    engine
        .engine
        .subscriptions
        .unregister(id)
        .map_err(|e| CommandError::BadArg(e.to_string()))?;
    writeln!(out, "unsubscribed name={name} id={id}")?;
    Ok(())
}

/// Stub for `mimir watch stream`. Returns `Unimplemented` (SUBSCRIPTION5).
pub fn run_watch_stream<W: Write>(
    _engine: &mut DiskEngine,
    _out: &mut W,
    _name: &str,
) -> CommandResult {
    Err(CommandError::Unimplemented(
        "watch stream: continuous output deferred",
    ))
}

// =========================================================================
// Path projections.
// =========================================================================

/// The `unix-path` key's id; a pool without the module declaring it gets the module.
fn unix_path_tag(engine: &mut DiskEngine) -> Result<TagId, CommandError> {
    if let Some(key) = engine.engine.resolve_tag_name(UNIX_PATH_TAG_NAME) {
        return Ok(key);
    }
    let compiled = mimisbrunnr_ontology_compiler::compile(UNIX_INTEROP_MODULE)?;
    engine.install_compiled_module(compiled, DEFAULT_INSTALLER, SYNC)?;
    Ok(engine.engine.ontology.resolve(UNIX_PATH_TAG_NAME)?)
}

/// `mimir project set-path obj:<oid> <path>`
pub fn run_project_set_path<W: Write>(
    engine: &mut DiskEngine,
    out: &mut W,
    oid_arg: &str,
    path: &str,
) -> CommandResult {
    let oid = parse_oid(oid_arg).map_err(CommandError::BadArg)?;
    ensure_object(engine, oid)?;

    let unix_path_id = unix_path_tag(engine)?;
    let assertion = build_path_attr(unix_path_id, path)?;
    if let Assertion::Attr { key, value } = assertion {
        engine.set_attr(oid, key, value, SYNC)?;
    }

    writeln!(out, "set-path oid={oid} path={path:?}")?;
    Ok(())
}

/// `mimir project tree [<path>]` — the Unix view, or the subtree under `path`.
pub fn run_project_tree<W: Write>(
    engine: &mut DiskEngine,
    out: &mut W,
    subtree: Option<&str>,
) -> CommandResult {
    let mut rows: Vec<(String, ObjectId)> = Vec::new();
    if let Some(key) = engine.engine.resolve_tag_name(UNIX_PATH_TAG_NAME) {
        let terms = &engine.engine.terms;
        let start = match subtree {
            Some(path) => terms.term_id_of(key, &Value::Text(path.trim_end_matches('/').to_owned())).map_err(EngineError::from)?,
            None => Some(0),
        };
        let mut pending: Vec<u64> = start.into_iter().collect();
        while let Some(directory) = pending.pop() {
            for (node, _) in terms.children(key, directory).map_err(EngineError::from)? {
                if let Some(objects) = terms.term_objects(node).map_err(EngineError::from)?
                    && let Some((_, Value::Text(path))) = terms.term(node).map_err(EngineError::from)?
                {
                    rows.extend(objects.iter().map(|raw| (path.clone(), ObjectId::from_u64(raw))));
                }
                pending.push(node);
            }
        }
    }
    rows.sort();
    writeln!(out, "entries={}", rows.len())?;
    for (path, oid) in &rows {
        writeln!(out, "{path}\t{oid}")?;
    }
    Ok(())
}

/// `mimir project import <dir>`
///
/// Walks the host tree via [`Importer`] and creates one object
/// per file with the path attribute attached, but **does not** read file
/// contents into the blob store. Use the populate tool for that.
pub fn run_project_import<W: Write>(
    engine: &mut DiskEngine,
    out: &mut W,
    dir: &Path,
) -> CommandResult {
    let unix_path_id = unix_path_tag(engine)?;

    let importer = Importer::new(dir);
    let entries = importer.scan()?;

    let mut created = 0usize;
    let mut skipped = 0usize;
    for entry in &entries {
        if !matches!(entry.kind, mimisbrunnr::unix::ImportKind::File) {
            skipped += 1;
            continue;
        }
        let oid = engine.create_object(SYNC)?;
        let assertion = build_path_attr(unix_path_id, &entry.relative_path)?;
        if let Assertion::Attr { key, value } = assertion {
            engine.set_attr(oid, key, value, SYNC)?;
        }
        created += 1;
    }
    writeln!(
        out,
        "import dir={} created={created} skipped={skipped} (blob ingestion deferred)",
        dir.display()
    )?;
    Ok(())
}

// =========================================================================
// Internal helpers.
// =========================================================================

/// An existing tag by name; an ambiguous name reports its qualified candidates.
fn resolve_existing_tag(engine: &DiskEngine, name: &str) -> Result<TagId, CommandError> {
    match engine.engine.ontology.resolve(name) {
        Err(OntologyError::UnknownTag(_)) => Err(CommandError::NotFound(format!("tag {name:?}"))),
        resolved => Ok(resolved?),
    }
}

fn ensure_object(engine: &DiskEngine, oid: ObjectId) -> CommandResult {
    if !engine.engine.object_table.contains(oid.to_u64()).map_err(EngineError::from)? {
        return Err(CommandError::NotFound(format!(
            "object {oid} (use `mimir create` first)"
        )));
    }
    Ok(())
}

/// `mimir create` — allocate one fresh object id and print it. Not in the
/// DESIGN §A surface but we keep it as the only way for callers to mint an
/// id they can then `tag`, `set`, etc.
pub fn run_create<W: Write>(engine: &mut DiskEngine, out: &mut W) -> CommandResult {
    let oid = engine.create_object(SYNC)?;
    writeln!(out, "{oid}")?;
    Ok(())
}

fn name_or_id(engine: &DiskEngine, tag: TagId) -> String {
    engine
        .engine
        .ontology
        .tags
        .get(&tag)
        .map(|d| d.name.clone())
        .unwrap_or_else(|| format!("@{}", tag.raw()))
}

fn parse_sexpr(engine: &mut DiskEngine, sexpr: &str) -> CommandResult<Query> {
    // Snapshot the names map so the resolver closure doesn't borrow `engine`
    // for the duration of the parse.
    let names = engine.engine.ontology.names.clone();
    QueryParser::parse(sexpr, |n| names.get(n).copied()).map_err(CommandError::Query)
}

fn sub_id_by_name(engine: &DiskEngine, name: &str) -> Option<u64> {
    engine
        .engine
        .subscriptions
        .subscriptions
        .values()
        .find(|s| s.name == name)
        .map(|s| s.id)
}
