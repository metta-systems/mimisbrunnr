//! [`TagVfs`] — read-only tag/path VFS over the engine's in-memory mirrors.
//!
//! See SPECIFICATION-DESIGN§12.6 (`doc/agentic/specification-design.md`) for the mount layout and the faceted-refinement
//! algorithm under `/tags/`. Everything here is **derived** state; nothing is
//! persisted.
//!
//! ## Concurrency
//!
//! `lookup` and `readdir` allocate inodes lazily. To preserve a `&self`
//! contract (so `fuser::Filesystem` can call us behind its `&self` methods)
//! we use interior `Mutex`es around the three pieces of mutable state:
//! the inode table, the `(parent, name) → inode` cache, and the next-inode
//! counter. None of this is hot — it gets touched once per traversed path.

use std::collections::{BTreeSet, HashMap};
use std::sync::Mutex;

use log::trace;
use mimisbrunnr_index::{ForwardIndex, TermIndex};
use mimisbrunnr_ontology::OntologyState;
use mimisbrunnr_types::{ObjectId, TagId};
use mimisbrunnr_unix::PathProjection;
use roaring::RoaringTreemap;

use crate::attr::VfsAttr;
use crate::error::FuseError;
use crate::entry::{VfsEntry, VfsEntryKind};
use crate::inode::{INODE_FIRST_DYNAMIC, INODE_PATHS_ROOT, INODE_ROOT, INODE_TAGS_ROOT, InodeId};

/// Read-only tag/path VFS (SPECIFICATION-DESIGN§12.6).
///
/// Holds shared references into the engine's in-memory mirrors plus a
/// session-local inode table. Borrows are split into immutable (the
/// engine-owned indices) and interior-mutable (the inode bookkeeping); the
/// latter is `Mutex`-guarded so the FUSE adapter can call us behind its
/// `&self` methods.
pub struct TagVfs<'a> {
    /// Term dictionary and postings — tag terms drive the `/tags` view and
    /// faceted refinement.
    pub terms: &'a TermIndex,
    /// Forward index (kept for parity with the engine's handles).
    pub forward_index: &'a ForwardIndex,
    /// Ontology — the source of truth for tag id ↔ name mappings.
    pub ontology: &'a OntologyState,
    /// The pool's Unix view, served under `/paths`.
    pub unix_paths: &'a PathProjection,

    // ----- Session-local inode bookkeeping. -----
    entries: Mutex<HashMap<InodeId, VfsEntry>>,
    lookup_index: Mutex<HashMap<(InodeId, String), InodeId>>,
    next_ino: Mutex<u64>,
}

impl<'a> TagVfs<'a> {
    /// Build a new VFS over the given engine handles. Initialises the three
    /// well-known inodes (root, `/tags`, `/paths`).
    pub fn new(
        terms: &'a TermIndex,
        forward_index: &'a ForwardIndex,
        ontology: &'a OntologyState,
        unix_paths: &'a PathProjection,
    ) -> Self {
        let mut entries: HashMap<InodeId, VfsEntry> = HashMap::new();
        entries.insert(
            INODE_ROOT,
            VfsEntry {
                inode: INODE_ROOT,
                kind: VfsEntryKind::Root,
                parent: None,
            },
        );
        entries.insert(
            INODE_TAGS_ROOT,
            VfsEntry {
                inode: INODE_TAGS_ROOT,
                kind: VfsEntryKind::TagsRoot,
                parent: Some(INODE_ROOT),
            },
        );
        entries.insert(
            INODE_PATHS_ROOT,
            VfsEntry {
                inode: INODE_PATHS_ROOT,
                kind: VfsEntryKind::PathDir {
                    sub_path: String::new(),
                },
                parent: Some(INODE_ROOT),
            },
        );

        let mut lookup_index: HashMap<(InodeId, String), InodeId> = HashMap::new();
        lookup_index.insert((INODE_ROOT, "tags".into()), INODE_TAGS_ROOT);
        lookup_index.insert((INODE_ROOT, "paths".into()), INODE_PATHS_ROOT);

        Self {
            terms,
            forward_index,
            ontology,
            unix_paths,
            entries: Mutex::new(entries),
            lookup_index: Mutex::new(lookup_index),
            next_ino: Mutex::new(INODE_FIRST_DYNAMIC),
        }
    }

    // ----------------------------------------------------------------------
    // Public API: lookup, getattr, readdir, allocate_inode.
    // ----------------------------------------------------------------------

    /// Resolve `(parent, name)` to a full [`VfsEntry`], allocating a fresh
    /// inode if the child has not been seen before.
    pub fn lookup(&self, parent: InodeId, name: &str) -> Result<Option<VfsEntry>, FuseError> {
        trace!("tag_vfs::lookup parent={parent:?} name={name:?}");

        // Cached?
        let cached = self
            .lookup_index
            .lock()
            .map_err(|_| FuseError::LockPoisoned("lookup_index"))?
            .get(&(parent, name.to_string()))
            .copied();
        if let Some(child) = cached {
            return Ok(self.entry(child));
        }

        let Some(parent_entry) = self.entry(parent) else { return Ok(None) };
        let Some(child_kind) = self.derive_child_kind(&parent_entry.kind, name)? else { return Ok(None) };
        let inode = self.allocate_inode(child_kind, parent, name);
        Ok(self.entry(inode))
    }

    /// stat-like info for `inode`. Returns `None` if the inode is unknown.
    pub fn getattr(&self, inode: InodeId) -> Option<VfsAttr> {
        let kind = self.entry(inode)?.kind;
        Some(self.attr_for_kind(&kind))
    }

    /// List the contents of the directory at `inode`. Returns `(name, child)`
    /// pairs in lexical-by-name order; entries that don't yet have an inode
    /// are allocated on the fly.
    ///
    /// Returns an empty `Vec` for non-directory inodes.
    pub fn readdir(&self, inode: InodeId) -> Result<Vec<(String, VfsEntry)>, FuseError> {
        trace!("tag_vfs::readdir inode={inode:?}");
        let entry = match self.entry(inode) {
            Some(e) => e,
            None => return Ok(Vec::new()),
        };

        Ok(match entry.kind {
            VfsEntryKind::Root => self.readdir_root(),
            VfsEntryKind::TagsRoot => self.readdir_tags_root(inode)?,
            VfsEntryKind::TagDir { ref current_tags } => self.readdir_tag_dir(inode, current_tags)?,
            VfsEntryKind::PathDir { ref sub_path } => self.readdir_path_dir(inode, sub_path),
            VfsEntryKind::TagObject { .. } | VfsEntryKind::PathObject { .. } => Vec::new(),
        })
    }

    /// Allocate (or reuse) the inode for `(parent, name)` of the given
    /// `kind`. If the `(parent, name)` lookup is already cached, the existing
    /// inode is returned and `kind` is **ignored** — kinds for a given
    /// `(parent, name)` are stable for the life of a `TagVfs`.
    pub fn allocate_inode(&self, kind: VfsEntryKind, parent: InodeId, name: &str) -> InodeId {
        // Fast path: already cached.
        {
            let lookup = self.lookup_index.lock().expect("lookup_index poisoned");
            if let Some(&existing) = lookup.get(&(parent, name.to_string())) {
                return existing;
            }
        }

        let mut next = self.next_ino.lock().expect("next_ino poisoned");
        let mut entries = self.entries.lock().expect("entries poisoned");
        let mut lookup = self.lookup_index.lock().expect("lookup_index poisoned");

        // Re-check under the write locks to handle a concurrent allocator.
        if let Some(&existing) = lookup.get(&(parent, name.to_string())) {
            return existing;
        }

        let id = *next;
        *next += 1;
        let inode = InodeId(id);
        entries.insert(
            inode,
            VfsEntry {
                inode,
                kind,
                parent: Some(parent),
            },
        );
        lookup.insert((parent, name.to_string()), inode);
        inode
    }

    /// Lookup the full entry record for `inode`.
    pub fn entry(&self, inode: InodeId) -> Option<VfsEntry> {
        self.entries
            .lock()
            .ok()
            .and_then(|m| m.get(&inode).cloned())
    }

    // ----------------------------------------------------------------------
    // lookup helpers
    // ----------------------------------------------------------------------

    fn derive_child_kind(
        &self,
        parent_kind: &VfsEntryKind,
        name: &str,
    ) -> Result<Option<VfsEntryKind>, FuseError> {
        Ok(match parent_kind {
            VfsEntryKind::Root => match name {
                "tags" => Some(VfsEntryKind::TagsRoot),
                "paths" => Some(VfsEntryKind::PathDir {
                    sub_path: String::new(),
                }),
                _ => None,
            },
            VfsEntryKind::TagsRoot => self.derive_child_under_tags_root(name)?,
            VfsEntryKind::TagDir { current_tags } => self.derive_child_under_tag_dir(current_tags, name)?,
            VfsEntryKind::PathDir { sub_path } => self.derive_child_under_path_dir(sub_path, name),
            VfsEntryKind::TagObject { .. } | VfsEntryKind::PathObject { .. } => None,
        })
    }

    fn derive_child_under_tags_root(&self, name: &str) -> Result<Option<VfsEntryKind>, FuseError> {
        let Some(&tag_id) = self.ontology.names.get(name) else { return Ok(None) };
        if self.terms.tag_cardinality(tag_id)? == 0 {
            return Ok(None);
        }
        let mut current_tags = BTreeSet::new();
        current_tags.insert(tag_id);
        Ok(Some(VfsEntryKind::TagDir { current_tags }))
    }

    fn derive_child_under_tag_dir(
        &self,
        current_tags: &BTreeSet<TagId>,
        name: &str,
    ) -> Result<Option<VfsEntryKind>, FuseError> {
        // Try sub-tag first.
        if let Some(&tag_id) = self.ontology.names.get(name) {
            if !current_tags.contains(&tag_id)
                && let Some(candidate_bm) = self.terms.tag_objects(tag_id)?
                && !self.intersect(current_tags)?.is_disjoint(&candidate_bm)
            {
                let mut next = current_tags.clone();
                next.insert(tag_id);
                return Ok(Some(VfsEntryKind::TagDir { current_tags: next }));
            }
            // Fall through — name is a known tag but doesn't refine; not a
            // valid child here.
            return Ok(None);
        }

        // Otherwise try a decimal ObjectId.
        let Ok(raw) = name.parse::<u64>() else { return Ok(None) };
        let oid = ObjectId::from_u64(raw);
        if !self.intersect(current_tags)?.contains(oid.to_u64()) {
            return Ok(None);
        }
        Ok(Some(VfsEntryKind::TagObject { oid }))
    }

    fn derive_child_under_path_dir(&self, sub_path: &str, name: &str) -> Option<VfsEntryKind> {
        let projection = self.unix_paths;
        let candidate_path = if sub_path.is_empty() {
            name.to_string()
        } else {
            format!("{sub_path}/{name}")
        };

        // Is `candidate_path` an exact match (file)?
        if let Some(oid) = projection.reverse_lookup(&candidate_path) {
            return Some(VfsEntryKind::PathObject { oid });
        }

        // Is `candidate_path` a directory prefix of some path?
        let prefix = format!("{candidate_path}/");
        if projection.iter().any(|(_, p)| p.starts_with(&prefix)) {
            return Some(VfsEntryKind::PathDir {
                sub_path: candidate_path,
            });
        }

        None
    }

    // ----------------------------------------------------------------------
    // readdir helpers
    // ----------------------------------------------------------------------

    fn readdir_root(&self) -> Vec<(String, VfsEntry)> {
        let mut out = Vec::with_capacity(2);
        if let Some(e) = self.entry(INODE_TAGS_ROOT) {
            out.push(("tags".into(), e));
        }
        if let Some(e) = self.entry(INODE_PATHS_ROOT) {
            out.push(("paths".into(), e));
        }
        out
    }

    fn readdir_tags_root(&self, parent: InodeId) -> Result<Vec<(String, VfsEntry)>, FuseError> {
        // Show every tag with a non-empty bitmap, sorted lexically by name.
        let mut names: Vec<(String, TagId)> = Vec::new();
        for (name, tag) in self.ontology.display_names() {
            if self.terms.tag_cardinality(tag)? > 0 {
                names.push((name, tag));
            }
        }
        names.sort_by(|a, b| a.0.cmp(&b.0));

        let mut out = Vec::with_capacity(names.len());
        for (name, tag) in names {
            let mut current_tags = BTreeSet::new();
            current_tags.insert(tag);
            let inode = self.allocate_inode(
                VfsEntryKind::TagDir {
                    current_tags: current_tags.clone(),
                },
                parent,
                &name,
            );
            if let Some(entry) = self.entry(inode) {
                out.push((name, entry));
            }
        }
        Ok(out)
    }

    fn readdir_tag_dir(
        &self,
        parent: InodeId,
        current_tags: &BTreeSet<TagId>,
    ) -> Result<Vec<(String, VfsEntry)>, FuseError> {
        let current_bm = self.intersect(current_tags)?;

        // 1. Sub-tags whose bitmap intersects the current match (faceted
        //    refinement).
        let mut refinements: Vec<(String, TagId)> = Vec::new();
        for (name, tag) in self.ontology.display_names() {
            if current_tags.contains(&tag) {
                continue;
            }
            if let Some(bm) = self.terms.tag_objects(tag)?
                && !current_bm.is_disjoint(&bm)
            {
                refinements.push((name, tag));
            }
        }
        refinements.sort_by(|a, b| a.0.cmp(&b.0));

        let mut out: Vec<(String, VfsEntry)> = Vec::new();

        for (name, tag) in refinements {
            let mut next_tags = current_tags.clone();
            next_tags.insert(tag);
            let inode = self.allocate_inode(
                VfsEntryKind::TagDir {
                    current_tags: next_tags,
                },
                parent,
                &name,
            );
            if let Some(entry) = self.entry(inode) {
                out.push((name, entry));
            }
        }

        // 2. Matched objects, named by ObjectId in decimal.
        for raw in current_bm.iter() {
            let oid = ObjectId::from_u64(raw);
            let name = format!("{}", oid.to_u64());
            let inode = self.allocate_inode(
                VfsEntryKind::TagObject { oid },
                parent,
                &name,
            );
            if let Some(entry) = self.entry(inode) {
                out.push((name, entry));
            }
        }

        Ok(out)
    }

    fn readdir_path_dir(&self, parent: InodeId, sub_path: &str) -> Vec<(String, VfsEntry)> {
        let projection = self.unix_paths;

        // Walk every (oid, path) pair. For each, strip `sub_path/`; the next
        // component is either an immediate file or a sub-directory name.
        let prefix = if sub_path.is_empty() {
            String::new()
        } else {
            format!("{sub_path}/")
        };

        // Two collections: dir names and (file_name, oid).
        let mut dir_names: BTreeSet<String> = BTreeSet::new();
        let mut files: BTreeSet<(String, ObjectId)> = BTreeSet::new();

        for (oid, path) in projection.iter() {
            if !prefix.is_empty() && !path.starts_with(&prefix) {
                continue;
            }
            let tail = &path[prefix.len()..];
            if tail.is_empty() {
                continue;
            }
            match tail.find('/') {
                Some(slash) => {
                    let dir = tail[..slash].to_string();
                    if !dir.is_empty() {
                        dir_names.insert(dir);
                    }
                }
                None => {
                    files.insert((tail.to_string(), oid));
                }
            }
        }

        let mut out: Vec<(String, VfsEntry)> = Vec::with_capacity(dir_names.len() + files.len());

        for name in dir_names {
            let next_sub = if sub_path.is_empty() {
                name.clone()
            } else {
                format!("{sub_path}/{name}")
            };
            let inode = self.allocate_inode(
                VfsEntryKind::PathDir { sub_path: next_sub },
                parent,
                &name,
            );
            if let Some(entry) = self.entry(inode) {
                out.push((name, entry));
            }
        }

        for (name, oid) in files {
            let inode = self.allocate_inode(VfsEntryKind::PathObject { oid }, parent, &name);
            if let Some(entry) = self.entry(inode) {
                out.push((name, entry));
            }
        }

        out
    }

    // ----------------------------------------------------------------------
    // attr helper
    // ----------------------------------------------------------------------

    fn attr_for_kind(&self, kind: &VfsEntryKind) -> VfsAttr {
        match kind {
            VfsEntryKind::Root
            | VfsEntryKind::TagsRoot
            | VfsEntryKind::TagDir { .. }
            | VfsEntryKind::PathDir { .. } => VfsAttr::directory(),
            VfsEntryKind::TagObject { .. } | VfsEntryKind::PathObject { .. } => {
                // We don't know object size at this layer; the engine plumbs
                // a content provider into MimisbrunnrFs which provides bytes
                // on `read`. For `getattr` we report 0; the FUSE adapter
                // populates the size from the content provider.
                VfsAttr::regular_file(0)
            }
        }
    }

    // ----------------------------------------------------------------------
    // bitmap helper
    // ----------------------------------------------------------------------

    /// AND of the tags' postings; empty when there are none.
    fn intersect(&self, tags: &BTreeSet<TagId>) -> Result<RoaringTreemap, FuseError> {
        let mut tags = tags.iter();
        let Some(first) = tags.next() else { return Ok(RoaringTreemap::new()) };
        let mut acc = self.terms.tag_members(*first)?;
        for tag in tags {
            acc &= self.terms.tag_members(*tag)?;
        }
        Ok(acc)
    }
}

// ----------------------------------------------------------------------
// Tests
// ----------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use mimisbrunnr_index::{ForwardIndex, TermIndex};
    use mimisbrunnr_ontology::{OntologyModule, OntologyState};
    use mimisbrunnr_types::{ObjectId, TagDefinition, TagId, TagSemantics};

    use super::*;

    fn label(name: &str) -> TagDefinition {
        TagDefinition {
            id: TagId::new(0),
            name: name.into(),
            semantics: TagSemantics::Label,
            collection: Default::default(),
            key_options: Default::default(),
            implies: vec![],
            storage: None,
        }
    }

    fn oid(local: u64) -> ObjectId {
        ObjectId::from_parts(0, local)
    }

    /// `vfs.lookup`, read without error.
    fn found(vfs: &TagVfs<'_>, parent: InodeId, name: &str) -> Option<VfsEntry> {
        vfs.lookup(parent, name).unwrap()
    }

    /// `vfs.readdir`, read without error.
    fn listed(vfs: &TagVfs<'_>, inode: InodeId) -> Vec<(String, VfsEntry)> {
        vfs.readdir(inode).unwrap()
    }

    /// A small fixture mirroring the spec example: tags `electronic`,
    /// `portable`, `stationary`, `discontinued`, `archive`. Objects:
    /// - 4242: electronic, portable
    /// - 4789: electronic, portable
    /// - 1000: electronic, stationary
    /// - 9999: archive
    /// - 7000: discontinued, electronic, stationary
    fn build_state() -> (OntologyState, TermIndex, ForwardIndex, PathProjection) {
        let mut state = OntologyState::new();
        let module = OntologyModule {
            id: "test".into(),
            version: "0.1.0".into(),
            name: "test".into(),
            tags: vec![
                label("electronic"),
                label("portable"),
                label("stationary"),
                label("discontinued"),
                label("archive"),
            ],
            implications: vec![],
            relations: vec![],
            value_rules: vec![],
        };
        state.install(module).unwrap();

        let electronic = state.names["electronic"];
        let portable = state.names["portable"];
        let stationary = state.names["stationary"];
        let discontinued = state.names["discontinued"];
        let archive = state.names["archive"];

        let mut tag_index = TermIndex::new();
        let members = [
            (electronic, 4242u64),
            (portable, 4242),
            (electronic, 4789),
            (portable, 4789),
            (electronic, 1000),
            (stationary, 1000),
            (archive, 9999),
            (discontinued, 7000),
            (electronic, 7000),
            (stationary, 7000),
        ];
        for (tag, local) in members {
            tag_index.add_tag_member(tag, oid(local)).unwrap();
        }

        (state, tag_index, ForwardIndex::default(), PathProjection::new())
    }

    #[test]
    fn well_known_inodes_exist() {
        let (state, tag_index, forward_index, ctx) = build_state();
        let vfs = TagVfs::new(&tag_index, &forward_index, &state, &ctx);
        assert!(vfs.entry(INODE_ROOT).is_some());
        assert!(vfs.entry(INODE_TAGS_ROOT).is_some());
        assert!(vfs.entry(INODE_PATHS_ROOT).is_some());
    }

    #[test]
    fn lookup_root_tags_returns_tags_root() {
        let (state, tag_index, forward_index, ctx) = build_state();
        let vfs = TagVfs::new(&tag_index, &forward_index, &state, &ctx);
        let entry = found(&vfs,INODE_ROOT, "tags").unwrap();
        assert_eq!(entry.inode, INODE_TAGS_ROOT);
        assert!(matches!(entry.kind, VfsEntryKind::TagsRoot));
    }

    #[test]
    fn lookup_root_paths_returns_paths_root() {
        let (state, tag_index, forward_index, ctx) = build_state();
        let vfs = TagVfs::new(&tag_index, &forward_index, &state, &ctx);
        let entry = found(&vfs,INODE_ROOT, "paths").unwrap();
        assert_eq!(entry.inode, INODE_PATHS_ROOT);
    }

    #[test]
    fn tags_root_lookup_allocates_stable_inode() {
        let (state, tag_index, forward_index, ctx) = build_state();
        let vfs = TagVfs::new(&tag_index, &forward_index, &state, &ctx);
        let first = found(&vfs,INODE_TAGS_ROOT, "electronic").unwrap();
        let again = found(&vfs,INODE_TAGS_ROOT, "electronic").unwrap();
        assert_eq!(first.inode, again.inode);
        assert!(matches!(first.kind, VfsEntryKind::TagDir { .. }));
    }

    #[test]
    fn tags_root_readdir_lists_populated_tags_lex_sorted() {
        let (state, tag_index, forward_index, ctx) = build_state();
        let vfs = TagVfs::new(&tag_index, &forward_index, &state, &ctx);
        let listing = listed(&vfs,INODE_TAGS_ROOT);
        let names: Vec<&str> = listing.iter().map(|(n, _)| n.as_str()).collect();
        // All five tags have non-empty bitmaps, sorted alphabetically.
        assert_eq!(
            names,
            vec!["archive", "discontinued", "electronic", "portable", "stationary"]
        );
    }

    #[test]
    fn faceted_refinement_under_tag_dir() {
        let (state, tag_index, forward_index, ctx) = build_state();
        let vfs = TagVfs::new(&tag_index, &forward_index, &state, &ctx);
        let electronic = found(&vfs,INODE_TAGS_ROOT, "electronic").unwrap();
        let listing = listed(&vfs,electronic.inode);
        let names: Vec<&str> = listing.iter().map(|(n, _)| n.as_str()).collect();
        // Sub-tags first (sorted), then matched objects (sorted by oid).
        assert!(names.contains(&"discontinued"));
        assert!(names.contains(&"portable"));
        assert!(names.contains(&"stationary"));
        assert!(!names.contains(&"archive")); // archive ∩ electronic = ∅
        // Files are decimal oids (low 32 bits → just the local seq).
        assert!(names.contains(&"1000"));
        assert!(names.contains(&"4242"));
        assert!(names.contains(&"4789"));
        assert!(names.contains(&"7000"));
    }

    #[test]
    fn faceted_refinement_drops_empty_facet() {
        // Under /tags/electronic/portable, `discontinued` should not appear
        // because portable ∩ electronic ∩ discontinued = ∅.
        let (state, tag_index, forward_index, ctx) = build_state();
        let vfs = TagVfs::new(&tag_index, &forward_index, &state, &ctx);
        let electronic = found(&vfs,INODE_TAGS_ROOT, "electronic").unwrap();
        let portable = found(&vfs,electronic.inode, "portable").unwrap();
        let listing = listed(&vfs,portable.inode);
        let names: Vec<&str> = listing.iter().map(|(n, _)| n.as_str()).collect();
        assert!(!names.contains(&"discontinued"));
        // The two portable electronic objects should be the only files.
        assert!(names.contains(&"4242"));
        assert!(names.contains(&"4789"));
        assert!(!names.contains(&"1000"));
    }

    #[test]
    fn lookup_object_under_tag_dir() {
        let (state, tag_index, forward_index, ctx) = build_state();
        let vfs = TagVfs::new(&tag_index, &forward_index, &state, &ctx);
        let electronic = found(&vfs,INODE_TAGS_ROOT, "electronic").unwrap();
        let obj = found(&vfs,electronic.inode, "4242").unwrap();
        assert!(matches!(obj.kind, VfsEntryKind::TagObject { .. }));
    }

    #[test]
    fn getattr_on_tag_object_is_regular_file() {
        let (state, tag_index, forward_index, ctx) = build_state();
        let vfs = TagVfs::new(&tag_index, &forward_index, &state, &ctx);
        let electronic = found(&vfs,INODE_TAGS_ROOT, "electronic").unwrap();
        let obj = found(&vfs,electronic.inode, "4242").unwrap();
        let attr = vfs.getattr(obj.inode).unwrap();
        assert_eq!(attr.kind, crate::attr::VfsAttrKind::RegularFile);
        assert_eq!(attr.nlink, 1);
        // Size is 0 at this layer; MimisbrunnrFs fills it from the content
        // provider.
        assert_eq!(attr.size, 0);
    }

    #[test]
    fn getattr_on_directories_reports_directory() {
        let (state, tag_index, forward_index, ctx) = build_state();
        let vfs = TagVfs::new(&tag_index, &forward_index, &state, &ctx);
        for inode in [INODE_ROOT, INODE_TAGS_ROOT, INODE_PATHS_ROOT] {
            let attr = vfs.getattr(inode).unwrap();
            assert_eq!(attr.kind, crate::attr::VfsAttrKind::Directory);
        }
    }

    #[test]
    fn missing_tag_lookup_returns_none() {
        let (state, tag_index, forward_index, ctx) = build_state();
        let vfs = TagVfs::new(&tag_index, &forward_index, &state, &ctx);
        assert!(found(&vfs,INODE_TAGS_ROOT, "nonexistent").is_none());
    }

    #[test]
    fn tag_path_order_is_canonical() {
        // /tags/electronic/portable and /tags/portable/electronic resolve to
        // the same TagDir kind (BTreeSet semantics). Inodes will differ
        // because the cache keys on (parent, name), but the *kinds* match.
        let (state, tag_index, forward_index, ctx) = build_state();
        let vfs = TagVfs::new(&tag_index, &forward_index, &state, &ctx);

        let e = found(&vfs,INODE_TAGS_ROOT, "electronic").unwrap();
        let ep = found(&vfs,e.inode, "portable").unwrap();
        let p = found(&vfs,INODE_TAGS_ROOT, "portable").unwrap();
        let pe = found(&vfs,p.inode, "electronic").unwrap();

        match (&ep.kind, &pe.kind) {
            (
                VfsEntryKind::TagDir { current_tags: a },
                VfsEntryKind::TagDir { current_tags: b },
            ) => {
                assert_eq!(a, b);
            }
            other => panic!("unexpected kinds: {other:?}"),
        }
    }

    // ----- /paths/ tests -----

    fn build_state_with_paths() -> (OntologyState, TermIndex, ForwardIndex, PathProjection) {
        let mut unix_paths = PathProjection::new();
        unix_paths.add(oid(100), "boot/vesper".into()).unwrap();
        unix_paths.add(oid(101), "boot/config.txt".into()).unwrap();
        unix_paths.add(oid(102), "etc/fstab".into()).unwrap();
        (OntologyState::new(), TermIndex::default(), ForwardIndex::default(), unix_paths)
    }

    #[test]
    fn paths_root_readdir_lists_first_level_entries() {
        let (state, tag_index, forward_index, unix_paths) = build_state_with_paths();
        let vfs = TagVfs::new(&tag_index, &forward_index, &state, &unix_paths);
        let listing = listed(&vfs,INODE_PATHS_ROOT);
        let names: Vec<&str> = listing.iter().map(|(n, _)| n.as_str()).collect();
        // boot and etc directories synthesised; no top-level files.
        assert_eq!(names, vec!["boot", "etc"]);
    }

    #[test]
    fn paths_dir_lookup_resolves_file() {
        let (state, tag_index, forward_index, unix_paths) = build_state_with_paths();
        let vfs = TagVfs::new(&tag_index, &forward_index, &state, &unix_paths);
        let boot = found(&vfs,INODE_PATHS_ROOT, "boot").unwrap();
        let vesper = found(&vfs,boot.inode, "vesper").unwrap();
        match vesper.kind {
            VfsEntryKind::PathObject { oid: o } => assert_eq!(o, oid(100)),
            other => panic!("expected PathObject, got {other:?}"),
        }
        assert!(found(&vfs,INODE_PATHS_ROOT, "missing").is_none());
    }

    #[test]
    fn paths_dir_readdir_subdir_lists_files() {
        let (state, tag_index, forward_index, unix_paths) = build_state_with_paths();
        let vfs = TagVfs::new(&tag_index, &forward_index, &state, &unix_paths);
        let boot = found(&vfs,INODE_PATHS_ROOT, "boot").unwrap();
        let listing = listed(&vfs,boot.inode);
        let names: Vec<&str> = listing.iter().map(|(n, _)| n.as_str()).collect();
        assert!(names.contains(&"vesper"));
        assert!(names.contains(&"config.txt"));
    }
}
