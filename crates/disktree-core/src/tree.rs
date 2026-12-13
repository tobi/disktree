//! The scanned tree, backed directly by [`disktree_scanner::TreeArena`].
//!
//! Instead of copying tens of millions of arena entries into a second
//! heap-allocated recursive tree, [`Tree`] wraps an `Arc<TreeArena>` plus a
//! 1-byte-per-directory classification table (`Category` + `Option<Reclaim>`).
//! Every leaf inherits its parent directory's classification at zero bytes per
//! leaf. Callers inspect nodes through the 16-byte `Copy` handle [`Node`].

use std::collections::VecDeque;
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};

use disktree_scanner::{
    ArenaNode, ChildEntriesIter, Metric as ScannerMetric, NodeFlags, NodeId,
    NodeKind as ScannerKind, TreeArena,
};
use rustc_hash::FxHashSet;

use crate::classify::{Category, Reclaim};
use crate::path_style::PathStyle;

/// What a node represents on disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeKind {
    Directory,
    File,
    Symlink,
    /// Sockets, fifos and devices: addressable, but not space.
    Other,
}

impl NodeKind {
    pub const fn is_dir(self) -> bool {
        matches!(self, Self::Directory)
    }

    pub const fn from_scanner(kind: ScannerKind) -> Self {
        match kind {
            ScannerKind::Directory => Self::Directory,
            ScannerKind::File => Self::File,
            ScannerKind::Symlink => Self::Symlink,
            ScannerKind::Other => Self::Other,
        }
    }

    pub const fn to_scanner(self) -> ScannerKind {
        match self {
            Self::Directory => ScannerKind::Directory,
            Self::File => ScannerKind::File,
            Self::Symlink => ScannerKind::Symlink,
            Self::Other => ScannerKind::Other,
        }
    }
}

/// How a node's importance is measured.
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    serde::Serialize,
    serde::Deserialize,
)]
pub enum Metric {
    /// Bytes, apparent or on-disk depending on [`crate::scan::ScanOptions`].
    #[default]
    Bytes,
    /// Number of files at or beneath the node.
    Files,
}

impl Metric {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Bytes => "size",
            Self::Files => "files",
        }
    }

    #[must_use]
    pub const fn toggled(self) -> Self {
        match self {
            Self::Bytes => Self::Files,
            Self::Files => Self::Bytes,
        }
    }

    #[must_use]
    pub const fn to_scanner(self, apparent_size: bool) -> ScannerMetric {
        match (self, apparent_size) {
            (Self::Files, _) => ScannerMetric::Files,
            (Self::Bytes, true) => ScannerMetric::ApparentBytes,
            (Self::Bytes, false) => ScannerMetric::Bytes,
        }
    }
}

/// Whether projecting or reprojecting `arena` will execute parallelizable work
/// (an aggregation pass or a deep copy-on-write clone of a shared arena).
///
/// Pure sequential re-sorts of a uniquely owned arena must skip worker-pool
/// creation.
fn needs_worker_pool(arena: &Arc<TreeArena>, needs_aggregate: bool) -> bool {
    let will_clone = Arc::strong_count(arena) > 1;
    (needs_aggregate || will_clone)
        && arena.dir_count() >= disktree_scanner::tree::PARALLEL_MIN_DIRS
}

/// Pack `(Category, Option<Reclaim>)` into a single byte per directory.
#[inline]
pub(crate) const fn pack_class(
    category: Category,
    reclaim: Option<Reclaim>,
) -> u8 {
    let cat = category.to_u8() & 0x0F;
    let rec = match reclaim {
        None => 0,
        Some(r) => r.to_u8() + 1,
    };
    cat | ((rec & 0x0F) << 4)
}

/// Unpack a directory's `(Category, Option<Reclaim>)` byte.
#[inline]
pub(crate) const fn unpack_class(byte: u8) -> (Category, Option<Reclaim>) {
    let cat = Category::from_u8(byte & 0x0F);
    let rec = match byte >> 4 {
        0 => None,
        code => Reclaim::from_u8(code - 1),
    };
    (cat, rec)
}

/// Classified view over a compact [`TreeArena`].
///
/// Serves the GPUI treemap, insights, typeahead filter, and mark resolution
/// directly from `arena` without copying nodes into a second tree.
#[derive(Clone, Debug)]
pub struct Tree {
    arena: Arc<TreeArena>,
    /// One packed byte per directory in `arena`; leaves inherit their parent
    /// directory's classification at zero bytes per leaf.
    classes: Vec<u8>,
    apparent_size: bool,
    include_hidden: bool,
    dedup_hardlinks: bool,
    metric: Metric,
}

impl Tree {
    /// Wrap a [`TreeArena`] as a classified [`Tree`].
    ///
    /// When `arena` is already finalized, aggregated for `(dedup_hardlinks,
    /// include_hidden)`, and sorted for `(metric, apparent_size)`, this is
    /// zero-copy: it wraps `arena` directly and classifies only directories.
    #[must_use]
    pub fn from_arena(
        arena: Arc<TreeArena>,
        apparent_size: bool,
        include_hidden: bool,
        dedup_hardlinks: bool,
        metric: Metric,
    ) -> Self {
        Self::from_arena_with_threads(
            arena,
            apparent_size,
            include_hidden,
            dedup_hardlinks,
            metric,
            None,
        )
    }

    /// Like [`Self::from_arena`], scoping any required clone or aggregation to
    /// `threads` (`ScanOptions::threads`, `RAYON_NUM_THREADS`, or the default
    /// worker heuristic).
    #[must_use]
    pub fn from_arena_with_threads(
        arena: Arc<TreeArena>,
        apparent_size: bool,
        include_hidden: bool,
        dedup_hardlinks: bool,
        metric: Metric,
        threads: Option<usize>,
    ) -> Self {
        let want_metric = metric.to_scanner(apparent_size);
        let needs_aggregate =
            arena.aggregated_state() != Some((dedup_hardlinks, include_hidden));
        let needs_sort =
            needs_aggregate || arena.sorted_metric() != Some(want_metric);

        let arena = if needs_aggregate || needs_sort {
            let should_pool = needs_worker_pool(&arena, needs_aggregate);
            let work = || {
                let mut owned = match Arc::try_unwrap(arena) {
                    Ok(inner) => inner,
                    Err(shared) => (*shared).clone(),
                };
                if needs_aggregate {
                    owned.aggregate(dedup_hardlinks, include_hidden);
                }
                owned
            };
            let mut owned = if should_pool {
                disktree_scanner::walk::with_worker_pool(threads, work)
            } else {
                work()
            };
            if needs_sort {
                owned.sort_children(want_metric);
            }
            Arc::new(owned)
        } else {
            arena
        };

        let classes =
            vec![pack_class(Category::Other, None); arena.dir_count()];
        let mut tree = Self {
            arena,
            classes,
            apparent_size,
            include_hidden,
            dedup_hardlinks,
            metric,
        };
        crate::classify::classify(&mut tree);
        tree
    }

    /// Re-aggregate, re-sort, and re-classify this tree in place for new view
    /// options (`apparent_size`, `include_hidden`, `dedup_hardlinks`, `metric`)
    /// without re-scanning disk or duplicating the tree.
    pub fn reproject(
        &mut self,
        apparent_size: bool,
        include_hidden: bool,
        dedup_hardlinks: bool,
        metric: Metric,
    ) {
        self.reproject_with_threads(
            apparent_size,
            include_hidden,
            dedup_hardlinks,
            metric,
            None,
        );
    }

    /// Like [`Self::reproject`], scoping any required copy-on-write clone or
    /// aggregation to `threads`.
    pub fn reproject_with_threads(
        &mut self,
        apparent_size: bool,
        include_hidden: bool,
        dedup_hardlinks: bool,
        metric: Metric,
        threads: Option<usize>,
    ) {
        let want_metric = metric.to_scanner(apparent_size);
        let needs_aggregate = self.arena.aggregated_state()
            != Some((dedup_hardlinks, include_hidden));
        let needs_sort =
            needs_aggregate || self.arena.sorted_metric() != Some(want_metric);
        let needs_reclassify =
            needs_sort || self.include_hidden != include_hidden;

        if needs_aggregate || needs_sort {
            let should_pool = needs_worker_pool(&self.arena, needs_aggregate);
            let mut work = || {
                let owned = Arc::make_mut(&mut self.arena);
                if needs_aggregate {
                    owned.aggregate(dedup_hardlinks, include_hidden);
                }
            };
            if should_pool {
                disktree_scanner::walk::with_worker_pool(threads, work);
            } else {
                work();
            }
            if needs_sort {
                Arc::make_mut(&mut self.arena).sort_children(want_metric);
            }
        }
        self.apparent_size = apparent_size;
        self.include_hidden = include_hidden;
        self.dedup_hardlinks = dedup_hardlinks;
        self.metric = metric;

        if needs_reclassify {
            self.classes.resize(
                self.arena.dir_count(),
                pack_class(Category::Other, None),
            );
            crate::classify::classify(self);
        }
    }

    /// Re-rank children for `metric` in place.
    pub fn re_rank(&mut self, metric: Metric) {
        self.re_rank_with_threads(metric, None);
    }

    /// Like [`Self::re_rank`], scoping any required copy-on-write clone or
    /// aggregation to `threads`.
    pub fn re_rank_with_threads(
        &mut self,
        metric: Metric,
        threads: Option<usize>,
    ) {
        self.reproject_with_threads(
            self.apparent_size,
            self.include_hidden,
            self.dedup_hardlinks,
            metric,
            threads,
        );
    }

    /// Build a small classified [`Tree`] from a [`Draft`] (for tests and
    /// coarse live-scan previews).
    #[must_use]
    pub fn from_draft(draft: &Draft, metric: Metric) -> Self {
        Self::from_draft_with(draft, PathBuf::new(), metric, false)
    }

    /// Build a classified [`Tree`] from a [`Draft`] with hardlink
    /// de-duplication enabled.
    #[must_use]
    pub fn from_draft_deduped(draft: &Draft, metric: Metric) -> Self {
        Self::from_draft_with(draft, PathBuf::new(), metric, true)
    }

    /// Build a [`Tree`] from a [`Draft`] with an explicit root path.
    #[must_use]
    pub fn from_draft_with(
        draft: &Draft,
        root_path: PathBuf,
        metric: Metric,
        dedup_hardlinks: bool,
    ) -> Self {
        let mut arena = TreeArena::new(root_path, &draft.name);
        let root_id = arena.root();
        populate_from_draft(&mut arena, root_id, draft);
        arena.finish_building();
        Self::from_arena(Arc::new(arena), false, true, dedup_hardlinks, metric)
    }

    #[inline]
    pub const fn arena(&self) -> &Arc<TreeArena> {
        &self.arena
    }

    #[inline]
    pub const fn apparent_size(&self) -> bool {
        self.apparent_size
    }

    #[inline]
    pub const fn include_hidden(&self) -> bool {
        self.include_hidden
    }

    #[inline]
    pub const fn dedup_hardlinks(&self) -> bool {
        self.dedup_hardlinks
    }

    #[inline]
    pub const fn metric(&self) -> Metric {
        self.metric
    }

    #[inline]
    pub fn root(&self) -> Node<'_> {
        Node {
            tree: self,
            id: self.arena.root(),
        }
    }

    #[inline]
    pub const fn node(&self, id: NodeId) -> Node<'_> {
        Node { tree: self, id }
    }

    #[inline]
    pub(crate) fn dir_class(
        &self,
        dir_idx: u32,
    ) -> (Category, Option<Reclaim>) {
        self.classes
            .get(dir_idx as usize)
            .copied()
            .map_or((Category::Other, None), unpack_class)
    }

    #[inline]
    pub(crate) fn set_classes(&mut self, classes: Vec<u8>) {
        self.classes = classes;
    }

    /// Convenience forwarding to [`Node::resolve`].
    #[inline]
    pub fn resolve(&self, crumbs: &[usize]) -> Option<Node<'_>> {
        self.root().resolve(crumbs)
    }

    /// Convenience forwarding to [`Node::resolve_chain`].
    #[inline]
    pub fn resolve_chain(&self, crumbs: &[usize]) -> Vec<Node<'_>> {
        self.root().resolve_chain(crumbs)
    }

    /// Convenience forwarding to [`Node::find`].
    #[inline]
    pub fn find(&self, needle: &str) -> Option<(Vec<usize>, Node<'_>)> {
        self.root().find(needle)
    }
}

/// Lightweight `Copy` handle to a node inside a [`Tree`].
#[derive(Clone, Copy)]
pub struct Node<'a> {
    tree: &'a Tree,
    id: NodeId,
}

impl std::fmt::Debug for Node<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Node")
            .field("id", &self.id)
            .field("name", &self.name())
            .field("kind", &self.kind())
            .field("bytes", &self.bytes())
            .field("files", &self.files())
            .field("dirs", &self.dirs())
            .finish()
    }
}

impl<'a> Node<'a> {
    #[inline]
    pub const fn id(self) -> NodeId {
        self.id
    }

    #[inline]
    pub const fn tree(self) -> &'a Tree {
        self.tree
    }

    #[inline]
    pub fn name(self) -> &'a str {
        self.tree.arena.name(self.id)
    }

    #[inline]
    pub fn kind(self) -> NodeKind {
        NodeKind::from_scanner(self.tree.arena.node(self.id).kind())
    }

    #[inline]
    pub const fn is_dir(self) -> bool {
        self.id.is_dir()
    }

    /// Subtree total bytes (allocated or apparent depending on `Tree` options),
    /// or this file's effective size (0 for a deduplicated hardlink).
    #[inline]
    pub fn bytes(self) -> u64 {
        let an = self.tree.arena.node(self.id);
        if self.tree.apparent_size {
            an.effective_apparent_bytes()
        } else {
            an.effective_allocated_bytes()
        }
    }

    #[inline]
    pub fn files(self) -> u64 {
        self.tree.arena.node(self.id).files
    }

    #[inline]
    pub fn dirs(self) -> u32 {
        self.tree.arena.node(self.id).dirs
    }

    #[inline]
    pub fn modified(self) -> i64 {
        self.tree.arena.node(self.id).modified
    }

    #[inline]
    pub fn read_error(self) -> bool {
        self.tree.arena.node(self.id).read_error()
    }

    #[inline]
    pub fn hidden(self) -> bool {
        self.tree.arena.node(self.id).hidden()
    }

    /// Category of this node; leaves inherit their parent directory's category.
    #[inline]
    pub fn category(self) -> Category {
        self.tree.dir_class(self.id.dir_index()).0
    }

    /// Reclaim reason of this node; leaves inherit their parent directory's
    /// reclaim reason.
    #[inline]
    pub fn reclaim(self) -> Option<Reclaim> {
        self.tree.dir_class(self.id.dir_index()).1
    }

    /// Bytes of the leaf entries directly in this directory, or this file's
    /// own size.
    pub fn own_bytes(self) -> u64 {
        if !self.is_dir() {
            return self.bytes();
        }
        let mut sum = 0u64;
        for (_, an, _) in self.tree.arena.direct_leaves(self.id) {
            if !self.tree.include_hidden && an.hidden() {
                continue;
            }
            let b = if self.tree.apparent_size {
                an.effective_apparent_bytes()
            } else {
                an.effective_allocated_bytes()
            };
            sum = sum.saturating_add(b);
        }
        sum
    }

    /// Files directly in this directory; `1` for a file.
    pub fn own_files(self) -> u64 {
        if !self.is_dir() {
            return self.files();
        }
        let mut sum = 0u64;
        for (_, an, _) in self.tree.arena.direct_leaves(self.id) {
            if !self.tree.include_hidden && an.hidden() {
                continue;
            }
            sum = sum.saturating_add(an.files);
        }
        sum
    }

    /// The value a treemap should weight this node by.
    #[inline]
    pub fn value(self, metric: Metric) -> u64 {
        match metric {
            Metric::Bytes => self.bytes(),
            Metric::Files => self.files(),
        }
    }

    /// Number of visible direct children of this node.
    pub fn child_count(self) -> usize {
        if !self.is_dir() {
            return 0;
        }
        if self.tree.include_hidden {
            self.tree.arena.child_count(self.id)
        } else {
            self.children().count()
        }
    }

    /// Whether this node has any visible direct children.
    pub fn has_children(self) -> bool {
        if !self.is_dir() {
            return false;
        }
        if self.tree.include_hidden {
            self.tree.arena.child_count(self.id) > 0
        } else {
            self.children().next().is_some()
        }
    }

    /// Zero-allocation iterator over visible direct children in sorted order.
    #[inline]
    pub fn children(self) -> NodeChildren<'a> {
        NodeChildren {
            inner: self.child_entries(),
        }
    }

    /// Zero-allocation iterator over decoded visible direct children in sorted
    /// order. Carries each child's decoded `ArenaNode` and `&str` name so
    /// sequential traversals never call `LeafCursor::decode_at`.
    #[inline]
    pub fn child_entries(self) -> NodeChildEntries<'a> {
        NodeChildEntries {
            tree: self.tree,
            inner: self.tree.arena.child_entries(self.id),
            include_hidden: self.tree.include_hidden,
        }
    }

    /// Fast iterator over visible direct child directories only (skips all
    /// leaf blocks).
    pub fn child_dirs(self) -> impl Iterator<Item = Self> + 'a {
        let tree = self.tree;
        let include_hidden = tree.include_hidden;
        tree.arena
            .child_dirs(self.id)
            .filter(move |&id| include_hidden || !tree.arena.node(id).hidden())
            .map(move |id| Self { tree, id })
    }

    /// The visible child at `index`, if present.
    pub fn child(self, index: usize) -> Option<Self> {
        if !self.is_dir() {
            return None;
        }
        if self.tree.include_hidden {
            let id = self.tree.arena.child_at(self.id, index)?;
            Some(Self {
                tree: self.tree,
                id,
            })
        } else {
            self.children().nth(index)
        }
    }

    /// The visible child with this exact name, if there is one.
    pub fn child_named(self, name: &str) -> Option<Self> {
        if !self.is_dir() {
            return None;
        }
        for dir_id in self.tree.arena.child_dirs(self.id) {
            if !self.tree.include_hidden
                && self.tree.arena.node(dir_id).hidden()
            {
                continue;
            }
            if self.tree.arena.name(dir_id) == name {
                return Some(Self {
                    tree: self.tree,
                    id: dir_id,
                });
            }
        }
        for (leaf_id, an, leaf_name) in self.tree.arena.direct_leaves(self.id) {
            if !self.tree.include_hidden && an.hidden() {
                continue;
            }
            if leaf_name == name {
                return Some(Self {
                    tree: self.tree,
                    id: leaf_id,
                });
            }
        }
        None
    }

    /// Follow `crumbs` from this node.
    pub fn resolve(self, crumbs: &[usize]) -> Option<Self> {
        let mut node = self;
        for &index in crumbs {
            node = node.child(index)?;
        }
        Some(node)
    }

    /// The chain of nodes ending at `crumbs`, including this node.
    pub fn resolve_chain(self, crumbs: &[usize]) -> Vec<Self> {
        let mut chain = Vec::with_capacity(crumbs.len() + 1);
        chain.push(self);
        let mut node = self;
        for &index in crumbs {
            match node.child(index) {
                Some(child) => {
                    chain.push(child);
                    node = child;
                }
                None => break,
            }
        }
        chain
    }

    /// Index of the largest visible child, used to pick a useful descent target.
    pub fn largest_child(self) -> Option<usize> {
        self.has_children().then_some(0)
    }

    /// Depth of the deepest visible descendant.
    pub fn depth(self) -> u32 {
        if !self.is_dir() {
            return 0;
        }
        let mut max_depth = 0u32;
        let mut stack = vec![(self, 0u32)];
        while let Some((node, d)) = stack.pop() {
            let mut has_child = false;
            for child in node.child_dirs() {
                has_child = true;
                max_depth = max_depth.max(d + 1);
                stack.push((child, d + 1));
            }
            if !has_child && node.has_children() {
                max_depth = max_depth.max(d + 1);
            }
        }
        max_depth
    }

    /// Breadth-first search for the first node whose name contains `needle`
    /// (case-insensitive), returning its crumbs and the node.
    pub fn find(self, needle: &str) -> Option<(Vec<usize>, Self)> {
        let needle = needle.to_lowercase();
        if needle.is_empty() {
            return None;
        }
        let mut queue = VecDeque::from([(Vec::new(), self)]);
        while let Some((crumbs, node)) = queue.pop_front() {
            for (index, child) in node.child_entries().enumerate() {
                if child.name().to_lowercase().contains(&needle) {
                    let found: Vec<usize> = crumbs
                        .iter()
                        .copied()
                        .chain(std::iter::once(index))
                        .collect();
                    return Some((found, child.node()));
                }
                if child.is_dir() && child.has_children() {
                    let mut next = crumbs.clone();
                    next.push(index);
                    queue.push_back((next, child.node()));
                }
            }
        }
        None
    }
}

/// Decoded visible direct child yielded by [`Node::child_entries`].
///
/// Carries the already-decoded `ArenaNode` and `&str` name from the sequential
/// cursor so full-directory callers avoid `LeafCursor::decode_at`.
#[derive(Clone, Copy)]
pub struct ChildEntry<'a> {
    tree: &'a Tree,
    id: NodeId,
    arena_node: ArenaNode,
    name: &'a str,
}

impl std::fmt::Debug for ChildEntry<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChildEntry")
            .field("id", &self.id)
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

impl<'a> ChildEntry<'a> {
    #[inline]
    pub const fn node(self) -> Node<'a> {
        Node {
            tree: self.tree,
            id: self.id,
        }
    }

    #[inline]
    pub const fn id(self) -> NodeId {
        self.id
    }

    #[inline]
    pub const fn name(self) -> &'a str {
        self.name
    }

    #[inline]
    pub const fn is_dir(self) -> bool {
        self.id.is_dir()
    }

    #[inline]
    pub const fn bytes(self) -> u64 {
        if self.tree.apparent_size {
            self.arena_node.effective_apparent_bytes()
        } else {
            self.arena_node.effective_allocated_bytes()
        }
    }

    #[inline]
    pub const fn files(self) -> u64 {
        self.arena_node.files
    }

    #[inline]
    pub const fn modified(self) -> i64 {
        self.arena_node.modified
    }

    #[inline]
    pub const fn value(self, metric: Metric) -> u64 {
        match metric {
            Metric::Bytes => self.bytes(),
            Metric::Files => self.files(),
        }
    }

    #[inline]
    pub fn has_children(self) -> bool {
        self.node().has_children()
    }
}

/// Zero-allocation iterator over decoded visible direct children of a [`Node`].
pub struct NodeChildEntries<'a> {
    tree: &'a Tree,
    inner: ChildEntriesIter<'a>,
    include_hidden: bool,
}

impl std::fmt::Debug for NodeChildEntries<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NodeChildEntries")
            .field("include_hidden", &self.include_hidden)
            .finish_non_exhaustive()
    }
}

impl<'a> Iterator for NodeChildEntries<'a> {
    type Item = ChildEntry<'a>;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        for (id, arena_node, name) in self.inner.by_ref() {
            if !self.include_hidden && arena_node.hidden() {
                continue;
            }
            return Some(ChildEntry {
                tree: self.tree,
                id,
                arena_node,
                name,
            });
        }
        None
    }
}

/// Zero-allocation iterator over visible direct children of a [`Node`].
pub struct NodeChildren<'a> {
    inner: NodeChildEntries<'a>,
}

impl std::fmt::Debug for NodeChildren<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NodeChildren")
            .field("include_hidden", &self.inner.include_hidden)
            .finish_non_exhaustive()
    }
}

impl<'a> Iterator for NodeChildren<'a> {
    type Item = Node<'a>;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        self.inner.next().map(ChildEntry::node)
    }
}

/// Ergonomic owned tree builder for unit tests and coarse live previews.
#[derive(Clone, Debug)]
pub struct Draft {
    pub name: Box<str>,
    pub kind: NodeKind,
    pub bytes: u64,
    pub files: u64,
    pub inode: Option<(u64, NonZeroU64)>,
    pub read_error: bool,
    pub modified: i64,
    pub children: Vec<Self>,
}

impl Draft {
    #[allow(
        clippy::missing_const_for_fn,
        reason = "`impl Into<Box<str>>` cannot be called in a const fn"
    )]
    pub fn directory(name: impl Into<Box<str>>) -> Self {
        Self {
            name: name.into(),
            kind: NodeKind::Directory,
            bytes: 0,
            files: 0,
            inode: None,
            read_error: false,
            modified: 0,
            children: Vec::new(),
        }
    }

    pub fn entry(
        name: impl Into<Box<str>>,
        kind: NodeKind,
        bytes: u64,
    ) -> Self {
        Self {
            name: name.into(),
            kind,
            bytes,
            files: u64::from(kind == NodeKind::File),
            inode: None,
            read_error: false,
            modified: 0,
            children: Vec::new(),
        }
    }
}

fn populate_from_draft(arena: &mut TreeArena, parent: NodeId, draft: &Draft) {
    arena.set_dir_modified(parent, draft.modified);
    arena.set_dir_flag(parent, NodeFlags::READ_ERROR, draft.read_error);
    arena.set_dir_flag(parent, NodeFlags::HIDDEN, draft.name.starts_with('.'));

    for child in &draft.children {
        let kind = child.kind.to_scanner();
        let mut flags = NodeFlags::new(kind);
        flags.set(NodeFlags::READ_ERROR, child.read_error);
        flags.set(NodeFlags::HIDDEN, child.name.starts_with('.'));
        let bytes = if child.kind.is_dir() { 0 } else { child.bytes };
        let id = arena.add_child(
            parent,
            &child.name,
            kind,
            bytes,
            bytes,
            child.modified,
            flags,
        );
        if !child.kind.is_dir()
            && child.files != u64::from(child.kind == NodeKind::File)
        {
            arena.set_leaf_files(id, child.files);
        }
        if let Some((dev, ino)) = child.inode {
            arena.record_hardlink(id, dev, ino.get());
        }
        if child.kind.is_dir() {
            populate_from_draft(arena, id, child);
        }
    }
}

/// Identities a finish pass or SSH client-dedup stream has met.
pub(crate) struct Seen {
    volume: OnceLock<u64>,
    bits: LazyLock<Box<[AtomicU64]>>,
    rest: Box<[Shard]>,
}

type Shard = Mutex<FxHashSet<(u64, u64)>>;

impl Seen {
    const BITS: u64 = 1 << 26;
    const SHARD_BITS: u32 = 6;

    pub(crate) fn new() -> Self {
        Self {
            volume: OnceLock::new(),
            bits: LazyLock::new(|| {
                std::iter::repeat_with(|| AtomicU64::new(0))
                    .take((Self::BITS / 64) as usize)
                    .collect()
            }),
            rest: std::iter::repeat_with(Mutex::default)
                .take(1 << Self::SHARD_BITS)
                .collect(),
        }
    }

    pub(crate) fn insert(&self, key: (u64, u64)) -> bool {
        let (volume, number) = key;
        if *self.volume.get_or_init(|| volume) == volume && number < Self::BITS
        {
            let bit = 1 << (number % 64);
            let word = &self.bits[(number / 64) as usize];
            return word.fetch_or(bit, Ordering::Relaxed) & bit == 0;
        }
        let shard = (number.wrapping_mul(0x9E37_79B9_7F4A_7C15)
            >> (u64::BITS - Self::SHARD_BITS)) as usize;
        crate::scan::lock(&self.rest[shard]).insert(key)
    }
}

/// Absolute path of the node at `crumbs` beneath a scanned root, joined by
/// the rules of the machine that was scanned.
pub fn path_of(
    root_path: &Path,
    root: Node<'_>,
    crumbs: &[usize],
    style: PathStyle,
) -> PathBuf {
    let mut path = root_path.to_path_buf();
    let mut node = root;
    for &index in crumbs {
        match node.child(index) {
            Some(child) => {
                style.push(&mut path, child.name());
                node = child;
            }
            None => break,
        }
    }
    path
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leaf(name: &str, bytes: u64) -> Draft {
        Draft::entry(name, NodeKind::File, bytes)
    }

    /// `Node` is a lightweight `Copy` handle into `Tree` (no per-node heap
    /// allocation, no recursive `Vec<Node>`).
    #[test]
    #[cfg(target_pointer_width = "64")]
    fn a_node_handle_stays_small() {
        assert_eq!(size_of::<Node<'_>>(), 16);
    }

    #[test]
    fn seen_charges_an_identity_once_in_either_store() {
        let seen = Seen::new();
        assert!(seen.insert((7, 42)));
        assert!(!seen.insert((7, 42)));
        assert!(seen.insert((7, 43)));
        let far = Seen::BITS + 42;
        assert!(seen.insert((7, far)));
        assert!(!seen.insert((7, far)));
        assert!(seen.insert((8, 42)), "another volume's 42 is another file");
        assert!(!seen.insert((8, 42)));
    }

    #[test]
    fn identities_that_differ_only_in_their_top_bits_are_two_files() {
        let older = (7, (1 << 48) | 0x2A);
        let newer = (7, (2 << 48) | 0x2A);
        let mut root = Draft::directory("root");
        for (name, bytes, key) in [
            ("older", 4096, older),
            ("newer", 8192, newer),
            ("newer again", 8192, newer),
        ] {
            let mut file = leaf(name, bytes);
            file.inode = Some((key.0, NonZeroU64::new(key.1).unwrap()));
            root.children.push(file);
        }
        let tree = Tree::from_draft_deduped(&root, Metric::Bytes);
        assert_eq!(tree.root().bytes(), 4096 + 8192);
    }

    #[test]
    fn aggregate_derives_totals_and_orders_children() {
        let mut root = Draft::directory("root");
        let mut nested = Draft::directory("child");
        nested.children.push(leaf("deep", 7));
        root.children.push(nested);
        root.children.push(leaf("direct", 5));
        root.children.push(leaf("small", 9));

        let tree = Tree::from_draft(&root, Metric::Bytes);
        let r = tree.root();
        assert_eq!(r.own_bytes(), 5 + 9, "direct leaves only");
        assert_eq!(r.bytes(), 5 + 9 + 7);
        assert_eq!(r.files(), 3);
        assert_eq!(r.own_files(), 2);
        assert_eq!(r.dirs(), 2);
        assert_eq!(r.child_named("child").expect("child").own_bytes(), 7);
        assert_eq!(
            r.child(0).expect("first").name(),
            "small",
            "9 bytes, largest first"
        );
        assert_eq!(r.child(2).expect("last").name(), "direct");
    }

    #[test]
    fn aggregate_can_rank_by_file_count() {
        let mut root = Draft::directory("root");
        let mut many = Draft::directory("many");
        for index in 0..5 {
            many.children.push(leaf(&format!("f{index}"), 1));
        }
        root.children.push(many);
        root.children.push(leaf("huge", 10_000));

        let mut tree = Tree::from_draft(&root, Metric::Bytes);
        assert_eq!(tree.root().child(0).expect("first").name(), "huge");
        tree.re_rank(Metric::Files);
        assert_eq!(tree.root().child(0).expect("first").name(), "many");
        assert_eq!(tree.root().child(0).expect("first").files(), 5);
    }

    #[test]
    fn resolve_walks_child_indices() {
        let mut root = Draft::directory("root");
        let mut nested = Draft::directory("child");
        nested.children.push(leaf("deep", 1));
        root.children.push(nested);

        let tree = Tree::from_draft(&root, Metric::Bytes);
        let r = tree.root();
        assert!(r.resolve(&[]).is_some());
        assert_eq!(r.resolve(&[0, 0]).map(Node::name), Some("deep"));
        assert!(r.resolve(&[0, 1]).is_none());
        assert_eq!(r.resolve_chain(&[0, 0]).len(), 3);
    }

    #[test]
    fn path_of_joins_names_beneath_the_root() {
        let mut root = Draft::directory("root");
        let mut nested = Draft::directory("child");
        nested.children.push(leaf("deep", 1));
        root.children.push(nested);

        let tree = Tree::from_draft(&root, Metric::Bytes);
        let path = path_of(
            Path::new("/home/tobi"),
            tree.root(),
            &[0, 0],
            PathStyle::Native,
        );
        assert_eq!(path, PathBuf::from("/home/tobi/child/deep"));
        let path = path_of(
            Path::new("/home/tobi"),
            tree.root(),
            &[0, 0],
            PathStyle::Posix,
        );
        assert_eq!(path.to_str(), Some("/home/tobi/child/deep"));
    }

    #[test]
    fn largest_child_is_the_first_child_because_children_are_sorted() {
        let mut root = Draft::directory("root");
        root.children.push(leaf("big", 10));
        root.children.push(leaf("small", 1));
        let tree = Tree::from_draft(&root, Metric::Bytes);
        assert_eq!(tree.root().largest_child(), Some(0));
        let empty = Tree::from_draft(&Draft::directory("empty"), Metric::Bytes);
        assert_eq!(empty.root().largest_child(), None);
    }

    #[test]
    fn find_reports_crumbs_and_is_case_insensitive() {
        let mut root = Draft::directory("root");
        let mut target = Draft::directory("target");
        target.children.push(leaf("needle-file", 1));
        root.children.push(target);

        let tree = Tree::from_draft(&root, Metric::Bytes);
        let r = tree.root();
        let (crumbs, found) = r.find("NEEDLE").expect("found");
        assert_eq!(crumbs, vec![0, 0]);
        assert_eq!(found.name(), "needle-file");
        assert!(r.find("").is_none());
        assert!(r.find("absent").is_none());
    }

    #[test]
    fn depth_counts_edges() {
        let mut root = Draft::directory("root");
        let mut nested = Draft::directory("child");
        nested.children.push(leaf("deep", 1));
        root.children.push(nested);
        let tree = Tree::from_draft(&root, Metric::Bytes);
        assert_eq!(tree.root().depth(), 2);
        assert_eq!(tree.root().resolve(&[0, 0]).expect("deep").depth(), 0);
    }

    #[test]
    fn needs_worker_pool_skips_unique_pure_resorts() {
        let mut small = TreeArena::new(PathBuf::from("/small"), "small");
        small.finish_building();
        let small = Arc::new(small);
        assert!(!needs_worker_pool(&small, false));
        assert!(!needs_worker_pool(&small, true));
        let _small_shared = Arc::clone(&small);
        assert!(!needs_worker_pool(&small, false));

        let mut large = TreeArena::new(PathBuf::from("/large"), "large");
        let root = large.root();
        let dir_flags = NodeFlags::new(ScannerKind::Directory);
        for i in 0..disktree_scanner::tree::PARALLEL_MIN_DIRS {
            large.add_dir(root, &format!("d{i}"), 0, dir_flags, 0);
        }
        large.finish_building();
        let large = Arc::new(large);
        assert!(large.dir_count() >= disktree_scanner::tree::PARALLEL_MIN_DIRS);

        // Unique owner with only a sequential re-sort pending: no pool needed.
        assert!(!needs_worker_pool(&large, false));
        // Unique owner needing aggregation: pool is used.
        assert!(needs_worker_pool(&large, true));
        // Shared owner needing copy-on-write clone (even for pure re-sort):
        // pool is used to parallelize the clone.
        let _large_shared = Arc::clone(&large);
        assert!(needs_worker_pool(&large, false));
    }
}
