//! Compact arena-backed filesystem tree.
//!
//! Roughly 85 % of entries on a real disk are leaves. Keeping only directories
//! in a flat 36-byte [`DirSlot`] buffer and packing each directory's direct
//! leaves into variable-width byte blocks inside 4 MiB [`ChunkedBytes`] chunks
//! (with Bloom-filtered repeated-name interning via [`NameDict`]) cuts peak
//! and steady-state memory by ~8× while remaining 100 % lossless for both
//! `allocated_bytes` and `apparent_bytes`, timestamps, flags, hardlinks, and
//! UTF-8 names.

use std::cmp::Ordering;
use std::path::{Path, PathBuf};

use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::compact::{
    BlockLoc, ChunkedBytes, CompactBytes, CompactTime, MAX_NAME_BYTES,
};
use crate::leaves::{
    BLOCK_HAS_HARDLINKS, BLOCK_HAS_HIDDEN, BLOCK_SORTED_ALLOC,
    BLOCK_SORTED_APPARENT, BLOCK_SORTED_FILES, BlockHeader, EncodedName,
    LeafCursor, LeafRecord, SKIP_STRIDE, encode_block, encode_block_iter,
};
use crate::names::{DirNameRef, LeafName, NameDict, hash_name};
use crate::types::{Metric, NodeKind, SubtreeStatus};

#[cfg(test)]
thread_local! {
    static REPLACE_HARDLINK_VISITS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    static EXTRACT_HARDLINK_VISITS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

/// Hint the platform allocator to return unused free pages to the OS after
/// dropping large build-time structures.
#[allow(
    clippy::missing_const_for_fn,
    reason = "calls macOS malloc_zone_pressure_relief on macOS"
)]
pub(crate) fn release_allocator_cache() {
    #[cfg(target_os = "macos")]
    crate::macos::release_unused_memory();
}

/// Dense 64-bit node handle.
///
/// Bit 63 == 0 addresses a directory (`dir_index: u32`) in `TreeArena::dirs`.
/// Bit 63 == 1 addresses a direct leaf `(dir_index << 31) | leaf_index`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NodeId(u64);

impl NodeId {
    pub const ROOT: Self = Self(0);
    const LEAF_BIT: u64 = 1 << 63;
    const DIR_SHIFT: u32 = 31;
    const LEAF_MASK: u64 = (1 << Self::DIR_SHIFT) - 1;

    #[inline]
    pub const fn dir(index: u32) -> Self {
        Self(index as u64)
    }

    #[inline]
    pub const fn leaf(dir: u32, index: u32) -> Self {
        debug_assert!((index as u64) <= Self::LEAF_MASK);
        Self(
            Self::LEAF_BIT | ((dir as u64) << Self::DIR_SHIFT) | (index as u64),
        )
    }

    #[inline]
    pub const fn is_dir(self) -> bool {
        self.0 & Self::LEAF_BIT == 0
    }

    #[inline]
    pub const fn dir_index(self) -> u32 {
        if self.is_dir() {
            self.0 as u32
        } else {
            ((self.0 & !Self::LEAF_BIT) >> Self::DIR_SHIFT) as u32
        }
    }

    #[inline]
    pub const fn leaf_index(self) -> u32 {
        (self.0 & Self::LEAF_MASK) as u32
    }
}

/// Bit-packed node flags (4 bytes).
///
/// Layout:
/// - bits 0..2: `NodeKind`
/// - bit 2: `read_error`
/// - bit 3: `mount_boundary`
/// - bit 4: `lossy_name` (non-UTF-8 name replaced with U+FFFD)
/// - bit 5: `hidden` (leading dot or OS hidden attribute)
/// - bit 6: `has_hardlink` (present in `TreeArena::hardlinks`)
/// - bit 7: `external_shard_ref` (serialization marker for child shards)
/// - bits 8..10: `SubtreeStatus` tag
/// - bit 10: `deduped_link` (duplicate hardlink leaf zeroed during aggregate)
/// - bit 11: `has_scanned_at_override` (directory timestamp differs from base)
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct NodeFlags(pub u32);

impl NodeFlags {
    pub const READ_ERROR: u32 = 1 << 2;
    pub const MOUNT_BOUNDARY: u32 = 1 << 3;
    pub const LOSSY_NAME: u32 = 1 << 4;
    pub const HIDDEN: u32 = 1 << 5;
    pub const HAS_HARDLINK: u32 = 1 << 6;
    pub const EXTERNAL_SHARD_REF: u32 = 1 << 7;
    const STATUS_SHIFT: u32 = 8;
    const STATUS_MASK: u32 = 0b11 << Self::STATUS_SHIFT;
    pub const DEDUPED_LINK: u32 = 1 << 10;
    const SCANNED_AT_OVERRIDE: u32 = 1 << 11;

    pub const fn new(kind: NodeKind) -> Self {
        Self(kind.to_bits())
    }

    pub const fn kind(self) -> NodeKind {
        NodeKind::from_bits(self.0)
    }

    pub const fn set(&mut self, bit: u32, value: bool) {
        if value {
            self.0 |= bit;
        } else {
            self.0 &= !bit;
        }
    }

    pub const fn has(self, bit: u32) -> bool {
        (self.0 & bit) != 0
    }

    pub const fn status_tag(self) -> u32 {
        (self.0 & Self::STATUS_MASK) >> Self::STATUS_SHIFT
    }

    pub const fn set_status_tag(&mut self, tag: u32) {
        self.0 = (self.0 & !Self::STATUS_MASK)
            | ((tag & 0b11) << Self::STATUS_SHIFT);
    }

    /// Flags stripped of transient serialization/aggregation bits.
    pub const fn persistent_bits(self) -> u32 {
        self.0
            & !(Self::EXTERNAL_SHARD_REF
                | Self::STATUS_MASK
                | Self::DEDUPED_LINK
                | Self::SCANNED_AT_OVERRIDE)
    }
}

/// Sentinel for absent directory links (`parent`, `first_child_dir`, etc.).
pub(crate) const NO_DIR: u32 = u32::MAX;

/// Overflow sentinel for the 16-bit packed `files` and `dirs` halves of
/// [`DirSlot::files_dirs`].
pub(crate) const FILES_DIRS_OVERFLOW: u32 = u16::MAX as u32;

/// Overflow sentinel for the 12-bit packed `leaf_count` and `child_dir_count`
/// fields of [`DirSlot::meta`] (inline range `0..=4094`).
pub(crate) const DIR_COUNT_OVERFLOW: u32 = 0x0FFF;
const CHILD_DIR_COUNT_SHIFT: u32 = 12;
const DIR_FLAGS_SHIFT: u32 = 24;

/// Pack the 8 directory-applicable bits of [`NodeFlags`] into a single byte.
pub(crate) const fn pack_dir_flags(flags: NodeFlags) -> u8 {
    let mut b = 0u8;
    if flags.has(NodeFlags::READ_ERROR) {
        b |= 1 << 0;
    }
    if flags.has(NodeFlags::MOUNT_BOUNDARY) {
        b |= 1 << 1;
    }
    if flags.has(NodeFlags::LOSSY_NAME) {
        b |= 1 << 2;
    }
    if flags.has(NodeFlags::HIDDEN) {
        b |= 1 << 3;
    }
    if flags.has(NodeFlags::EXTERNAL_SHARD_REF) {
        b |= 1 << 4;
    }
    b |= ((flags.status_tag() & 0b11) as u8) << 5;
    if flags.has(NodeFlags::SCANNED_AT_OVERRIDE) {
        b |= 1 << 7;
    }
    b
}

/// Unpack a directory's 8 packed flag bits back into full [`NodeFlags`].
pub(crate) const fn unpack_dir_flags(packed: u8) -> NodeFlags {
    let mut flags = NodeFlags::new(NodeKind::Directory);
    if packed & (1 << 0) != 0 {
        flags.0 |= NodeFlags::READ_ERROR;
    }
    if packed & (1 << 1) != 0 {
        flags.0 |= NodeFlags::MOUNT_BOUNDARY;
    }
    if packed & (1 << 2) != 0 {
        flags.0 |= NodeFlags::LOSSY_NAME;
    }
    if packed & (1 << 3) != 0 {
        flags.0 |= NodeFlags::HIDDEN;
    }
    if packed & (1 << 4) != 0 {
        flags.0 |= NodeFlags::EXTERNAL_SHARD_REF;
    }
    flags.set_status_tag(((packed >> 5) & 0b11) as u32);
    if packed & (1 << 7) != 0 {
        flags.0 |= NodeFlags::SCANNED_AT_OVERRIDE;
    }
    flags
}

/// Compact 36-byte directory record stored in [`TreeArena::dirs`].
///
/// Naturally 4-byte aligned with nine 4-byte fields and zero padding bytes.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct DirSlot {
    pub(crate) name: DirNameRef,
    pub(crate) parent: u32,
    /// When finalized: start index of contiguous child directories.
    /// While building: head of singly-linked child directory list (`NO_DIR` = empty).
    pub(crate) first_child_dir: u32,
    pub(crate) allocated_bytes: CompactBytes,
    pub(crate) apparent_bytes: CompactBytes,
    /// Low 16 bits: subtree `files` (`u16::MAX` signals `overflow_files`).
    /// High 16 bits: subtree `dirs` (`u16::MAX` signals `overflow_dirs`).
    pub(crate) files_dirs: u32,
    pub(crate) modified: CompactTime,
    pub(crate) leaf_block: BlockLoc,
    /// Bit-packed `leaf_count` (bits 0..12, `0xFFF` = `overflow_leaf_counts`),
    /// `child_dir_count` (bits 12..24, `0xFFF` = `overflow_child_dir_counts`),
    /// and 8 directory flag bits (bits 24..32).
    pub(crate) meta: u32,
}

impl DirSlot {
    #[inline]
    pub(crate) const fn pack_files_dirs(files_lo: u32, dirs_hi: u32) -> u32 {
        (files_lo & 0xFFFF) | ((dirs_hi & 0xFFFF) << 16)
    }

    #[inline]
    pub(crate) const fn pack_meta(
        leaf_count_lo: u32,
        child_dir_count_lo: u32,
        flags: NodeFlags,
    ) -> u32 {
        (leaf_count_lo & DIR_COUNT_OVERFLOW)
            | ((child_dir_count_lo & DIR_COUNT_OVERFLOW)
                << CHILD_DIR_COUNT_SHIFT)
            | ((pack_dir_flags(flags) as u32) << DIR_FLAGS_SHIFT)
    }

    #[inline]
    pub(crate) const fn files_inline(self) -> u32 {
        self.files_dirs & 0xFFFF
    }

    #[inline]
    pub(crate) const fn dirs_inline(self) -> u32 {
        self.files_dirs >> 16
    }

    #[inline]
    pub(crate) const fn set_files_inline(&mut self, value: u32) {
        self.files_dirs = (self.files_dirs & 0xFFFF_0000) | (value & 0xFFFF);
    }

    #[inline]
    pub(crate) const fn set_dirs_inline(&mut self, value: u32) {
        self.files_dirs =
            (self.files_dirs & 0x0000_FFFF) | ((value & 0xFFFF) << 16);
    }

    #[inline]
    pub(crate) const fn leaf_count_inline(self) -> u32 {
        self.meta & DIR_COUNT_OVERFLOW
    }

    #[inline]
    pub(crate) const fn child_dir_count_inline(self) -> u32 {
        (self.meta >> CHILD_DIR_COUNT_SHIFT) & DIR_COUNT_OVERFLOW
    }

    #[inline]
    pub(crate) const fn set_leaf_count_inline(&mut self, value: u32) {
        self.meta =
            (self.meta & !DIR_COUNT_OVERFLOW) | (value & DIR_COUNT_OVERFLOW);
    }

    #[inline]
    pub(crate) const fn set_child_dir_count_inline(&mut self, value: u32) {
        self.meta = (self.meta
            & !(DIR_COUNT_OVERFLOW << CHILD_DIR_COUNT_SHIFT))
            | ((value & DIR_COUNT_OVERFLOW) << CHILD_DIR_COUNT_SHIFT);
    }

    #[inline]
    pub(crate) const fn flags(self) -> NodeFlags {
        unpack_dir_flags((self.meta >> DIR_FLAGS_SHIFT) as u8)
    }

    #[inline]
    pub(crate) const fn set_flags(&mut self, flags: NodeFlags) {
        self.meta = (self.meta & 0x00FF_FFFF)
            | ((pack_dir_flags(flags) as u32) << DIR_FLAGS_SHIFT);
    }
}

/// Decoded metadata snapshot for a single node returned by [`TreeArena::node`].
///
/// Returned by value (`Copy`) so callers inspect both directories and packed
/// leaves uniformly without allocating or materializing a second node array.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ArenaNode {
    pub parent: Option<NodeId>,
    pub allocated_bytes: u64,
    pub apparent_bytes: u64,
    pub files: u64,
    pub dirs: u32,
    pub flags: NodeFlags,
    pub modified: i64,
    pub scanned_at: u64,
}

impl ArenaNode {
    #[inline]
    pub const fn is_dir(&self) -> bool {
        self.flags.kind().is_dir()
    }

    #[inline]
    pub const fn kind(&self) -> NodeKind {
        self.flags.kind()
    }

    #[inline]
    pub const fn read_error(&self) -> bool {
        self.flags.has(NodeFlags::READ_ERROR)
    }

    #[inline]
    pub const fn lossy_name(&self) -> bool {
        self.flags.has(NodeFlags::LOSSY_NAME)
    }

    #[inline]
    pub const fn hidden(&self) -> bool {
        self.flags.has(NodeFlags::HIDDEN)
    }

    #[inline]
    pub const fn status(&self) -> SubtreeStatus {
        SubtreeStatus::from_tag(self.flags.status_tag(), self.scanned_at)
    }

    /// Allocated bytes charged to this node (0 for a deduplicated hardlink
    /// leaf whose inode was already charged elsewhere).
    #[inline]
    pub const fn effective_allocated_bytes(&self) -> u64 {
        if !self.is_dir() && self.flags.has(NodeFlags::DEDUPED_LINK) {
            0
        } else {
            self.allocated_bytes
        }
    }

    /// Apparent bytes charged to this node (0 for a deduplicated hardlink leaf).
    #[inline]
    pub const fn effective_apparent_bytes(&self) -> u64 {
        if !self.is_dir() && self.flags.has(NodeFlags::DEDUPED_LINK) {
            0
        } else {
            self.apparent_bytes
        }
    }

    #[inline]
    pub const fn value(&self, metric: Metric) -> u64 {
        match metric {
            Metric::Bytes => self.effective_allocated_bytes(),
            Metric::ApparentBytes => self.effective_apparent_bytes(),
            Metric::Files => self.files,
        }
    }
}

/// Sparse hardlink record: only populated for files with `nlink > 1` (or
/// followed symlinks), so single-link files pay zero bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct HardlinkEntry {
    pub node: NodeId,
    pub dev: u64,
    pub ino: u64,
}

/// Staging leaf used by incremental `add_child` calls before packing into
/// `ChunkedBytes`. Empty on parallel walks that commit packed blocks directly.
#[derive(Clone, Debug)]
struct PendingLeaf {
    name: Box<str>,
    allocated_bytes: u64,
    apparent_bytes: u64,
    modified: i64,
    flags: NodeFlags,
}

/// Raw leaf entry passed to [`TreeArena::commit_dir_leaves`] during parallel
/// walks before sorting and packing into a leaf block.
#[derive(Clone, Debug)]
pub struct RawLeaf {
    pub name: String,
    pub allocated_bytes: u64,
    pub apparent_bytes: u64,
    pub modified: i64,
    pub flags: NodeFlags,
    pub hardlink: Option<(u64, u64)>,
}

/// Borrowed leaf descriptor for zero-allocation bulk commits (such as
/// streaming postorder remote decoders).
#[derive(Clone, Copy, Debug)]
pub struct RawLeafRef<'a> {
    pub name: &'a str,
    pub allocated_bytes: u64,
    pub apparent_bytes: u64,
    pub modified: i64,
    pub flags: NodeFlags,
    pub hardlink: Option<(u64, u64)>,
}

/// Compact arena holding a scanned or cached filesystem subtree.
#[derive(Debug)]
pub struct TreeArena {
    pub root_path: PathBuf,
    dirs: Vec<DirSlot>,
    /// Build-time next-sibling pointer per directory; cleared once
    /// `dir_children_finalized == true`.
    next_sibling_dir: Vec<u32>,
    /// Build-time tail pointer per directory for O(1) child-dir append;
    /// cleared once `dir_children_finalized == true`.
    last_child_dir: Vec<u32>,
    /// True once `dirs` is laid out in BFS contiguous-child order.
    dir_children_finalized: bool,
    leaves: ChunkedBytes,
    names: NameDict,
    total_leaves: usize,
    /// Incremental leaf buffer used only by `add_child`/`add_child_raw`.
    pending_leaves: FxHashMap<u32, Vec<PendingLeaf>>,
    hardlinks: Vec<HardlinkEntry>,
    /// Lazily-initialized build-only index from `dir_index` to indices in
    /// `hardlinks`, built only when `extract_subtree_mut` checkpoints run
    /// during a walk and dropped in `finish_building()`.
    build_hardlinks_by_dir: Option<FxHashMap<u32, Vec<usize>>>,
    /// Sorted list of hardlink leaf `NodeId`s zeroed by the last `aggregate`.
    /// Stored out-of-line so packed leaf blocks stay immutable across toggles.
    deduped_links: Vec<NodeId>,
    overflow_bytes: Vec<u64>,
    overflow_files: FxHashMap<u32, u64>,
    overflow_dirs: FxHashMap<u32, u32>,
    overflow_leaf_counts: FxHashMap<u32, u32>,
    overflow_child_dir_counts: FxHashMap<u32, u32>,
    overflow_times: FxHashMap<u32, i64>,
    /// Sparse per-leaf file count overrides for synthetic summary leaves
    /// (remote `--connected` pruned nodes and scan preview buckets). Always
    /// empty on local filesystem walks.
    leaf_file_overrides: FxHashMap<NodeId, u64>,
    base_scanned_at: u64,
    scanned_at_overrides: FxHashMap<u32, u64>,
    /// `(dedup_hardlinks, include_hidden)` passed to the most recent
    /// `aggregate`, or `None` if mutated since.
    last_aggregate: Option<(bool, bool)>,
    sorted_metric: Option<Metric>,
}

impl Clone for TreeArena {
    fn clone(&self) -> Self {
        let (dirs, (leaves, names)) = rayon::join(
            || self.dirs.clone(),
            || rayon::join(|| self.leaves.clone(), || self.names.clone()),
        );
        Self {
            root_path: self.root_path.clone(),
            dirs,
            next_sibling_dir: self.next_sibling_dir.clone(),
            last_child_dir: self.last_child_dir.clone(),
            dir_children_finalized: self.dir_children_finalized,
            leaves,
            names,
            total_leaves: self.total_leaves,
            pending_leaves: self.pending_leaves.clone(),
            hardlinks: self.hardlinks.clone(),
            build_hardlinks_by_dir: None,
            deduped_links: self.deduped_links.clone(),
            overflow_bytes: self.overflow_bytes.clone(),
            overflow_files: self.overflow_files.clone(),
            overflow_dirs: self.overflow_dirs.clone(),
            overflow_leaf_counts: self.overflow_leaf_counts.clone(),
            overflow_child_dir_counts: self.overflow_child_dir_counts.clone(),
            overflow_times: self.overflow_times.clone(),
            leaf_file_overrides: self.leaf_file_overrides.clone(),
            base_scanned_at: self.base_scanned_at,
            scanned_at_overrides: self.scanned_at_overrides.clone(),
            last_aggregate: self.last_aggregate,
            sorted_metric: self.sorted_metric,
        }
    }
}

impl TreeArena {
    /// Create a new arena with a single directory root node.
    pub fn new(root_path: PathBuf, root_name: &str) -> Self {
        let mut names = NameDict::default();
        let clipped = clip_name(root_name);
        let name_ref = names.intern_dir(clipped, hash_name(clipped));
        let root = DirSlot {
            name: name_ref,
            parent: NO_DIR,
            first_child_dir: NO_DIR,
            allocated_bytes: CompactBytes::default(),
            apparent_bytes: CompactBytes::default(),
            files_dirs: DirSlot::pack_files_dirs(0, 1),
            modified: CompactTime::ZERO,
            leaf_block: BlockLoc::EMPTY,
            meta: DirSlot::pack_meta(0, 0, NodeFlags::new(NodeKind::Directory)),
        };
        Self {
            root_path,
            dirs: vec![root],
            next_sibling_dir: vec![NO_DIR],
            last_child_dir: vec![NO_DIR],
            dir_children_finalized: false,
            leaves: ChunkedBytes::default(),
            names,
            total_leaves: 0,
            pending_leaves: FxHashMap::default(),
            hardlinks: Vec::new(),
            build_hardlinks_by_dir: None,
            deduped_links: Vec::new(),
            overflow_bytes: Vec::new(),
            overflow_files: FxHashMap::default(),
            overflow_dirs: FxHashMap::default(),
            overflow_leaf_counts: FxHashMap::default(),
            overflow_child_dir_counts: FxHashMap::default(),
            overflow_times: FxHashMap::default(),
            leaf_file_overrides: FxHashMap::default(),
            base_scanned_at: 0,
            scanned_at_overrides: FxHashMap::default(),
            last_aggregate: None,
            sorted_metric: None,
        }
    }

    /// Create an arena with pre-allocated directory capacity.
    pub fn with_capacity(
        root_path: PathBuf,
        root_name: &str,
        expected_nodes: usize,
    ) -> Self {
        let mut arena = Self::new(root_path, root_name);
        // Roughly 12-15% of filesystem nodes are directories.
        let expected_dirs = (expected_nodes / 6).max(1);
        arena.dirs.reserve(expected_dirs.saturating_sub(1));
        arena
            .next_sibling_dir
            .reserve(expected_dirs.saturating_sub(1));
        arena
            .last_child_dir
            .reserve(expected_dirs.saturating_sub(1));
        arena
    }

    /// Create an arena with pre-allocated capacity (compatibility constructor).
    pub fn with_exact_capacity(
        root_path: PathBuf,
        root_name: &str,
        expected_nodes: usize,
        _expected_string_bytes: usize,
    ) -> Self {
        Self::with_capacity(root_path, root_name, expected_nodes)
    }

    #[inline]
    pub const fn root(&self) -> NodeId {
        NodeId::ROOT
    }

    /// Total number of nodes (directories + direct leaves).
    #[inline]
    pub const fn len(&self) -> usize {
        self.dirs.len() + self.total_leaves
    }

    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.dirs.is_empty()
    }

    /// Number of directory entries stored in `dirs`.
    #[inline]
    pub const fn dir_count(&self) -> usize {
        self.dirs.len()
    }

    /// Number of leaf entries stored across packed leaf blocks.
    #[inline]
    pub const fn leaf_count(&self) -> usize {
        self.total_leaves
    }

    /// Canonicalized root path for this arena.
    #[inline]
    pub fn root_path(&self) -> &Path {
        &self.root_path
    }

    #[inline]
    pub fn hardlinks(&self) -> &[HardlinkEntry] {
        &self.hardlinks
    }

    #[inline]
    pub const fn sorted_metric(&self) -> Option<Metric> {
        self.sorted_metric
    }

    #[inline]
    pub const fn aggregated_state(&self) -> Option<(bool, bool)> {
        self.last_aggregate
    }

    #[inline]
    fn push_hardlink(&mut self, entry: HardlinkEntry) {
        let idx = self.hardlinks.len();
        if !entry.node.is_dir()
            && let Some(by_dir) = self.build_hardlinks_by_dir.as_mut()
        {
            by_dir.entry(entry.node.dir_index()).or_default().push(idx);
        }
        self.hardlinks.push(entry);
    }

    /// Override the file count of a synthetic summary leaf (e.g. remote
    /// depth-pruned `(deeper files)` or scan-preview buckets).
    pub fn set_leaf_files(&mut self, leaf: NodeId, files: u64) {
        if leaf.is_dir() {
            return;
        }
        let dir_idx = leaf.dir_index();
        let leaf_idx = leaf.leaf_index();
        let Some(slot) = self.dirs.get(dir_idx as usize) else {
            return;
        };
        let leaf_count = self.dir_leaf_count(dir_idx, slot);
        let kind = if leaf_idx < leaf_count {
            let block = self.leaves.get(slot.leaf_block);
            let Some(rec) = LeafCursor::decode_at(block, leaf_count, leaf_idx)
            else {
                return;
            };
            rec.kind()
        } else if let Some(pending) = self.pending_leaves.get(&dir_idx)
            && let Some(p) = pending.get((leaf_idx - leaf_count) as usize)
        {
            p.flags.kind()
        } else {
            return;
        };
        let default = u64::from(kind == NodeKind::File);
        if files == default {
            if self.leaf_file_overrides.remove(&leaf).is_some() {
                self.last_aggregate = None;
                self.sorted_metric = None;
            }
        } else {
            self.leaf_file_overrides.insert(leaf, files);
            self.last_aggregate = None;
            self.sorted_metric = None;
        }
    }

    #[inline]
    fn leaf_files(&self, id: NodeId, kind: NodeKind) -> u64 {
        if !self.leaf_file_overrides.is_empty()
            && let Some(&count) = self.leaf_file_overrides.get(&id)
        {
            return count;
        }
        u64::from(kind == NodeKind::File)
    }

    /// Approximate `(used_bytes, allocated_bytes)` held by this arena's buffers.
    pub fn memory_bytes(&self) -> (usize, usize) {
        let d_used = self.dirs.len() * size_of::<DirSlot>();
        let d_cap = self.dirs.capacity() * size_of::<DirSlot>();
        let (l_used, l_cap) = self.leaves.bytes();
        let (n_used, n_cap) = self.names.bytes();
        let h_used = self.hardlinks.len() * size_of::<HardlinkEntry>()
            + self.deduped_links.len() * size_of::<NodeId>();
        let h_cap = self.hardlinks.capacity() * size_of::<HardlinkEntry>()
            + self.deduped_links.capacity() * size_of::<NodeId>();
        (
            d_used + l_used + n_used + h_used,
            d_cap + l_cap + n_cap + h_cap,
        )
    }

    pub(crate) fn is_finalized(&self) -> bool {
        self.dir_children_finalized && self.pending_leaves.is_empty()
    }

    #[inline]
    fn dir_files(&self, dir_idx: u32, slot: &DirSlot) -> u64 {
        let inline = slot.files_inline();
        if inline == FILES_DIRS_OVERFLOW {
            self.overflow_files
                .get(&dir_idx)
                .copied()
                .unwrap_or_else(|| u64::from(FILES_DIRS_OVERFLOW))
        } else {
            u64::from(inline)
        }
    }

    #[inline]
    fn dir_dirs(&self, dir_idx: u32, slot: &DirSlot) -> u32 {
        let inline = slot.dirs_inline();
        if inline == FILES_DIRS_OVERFLOW {
            self.overflow_dirs
                .get(&dir_idx)
                .copied()
                .unwrap_or(FILES_DIRS_OVERFLOW)
        } else {
            inline
        }
    }

    #[inline]
    fn dir_leaf_count(&self, dir_idx: u32, slot: &DirSlot) -> u32 {
        let inline = slot.leaf_count_inline();
        if inline == DIR_COUNT_OVERFLOW {
            self.overflow_leaf_counts
                .get(&dir_idx)
                .copied()
                .unwrap_or(DIR_COUNT_OVERFLOW)
        } else {
            inline
        }
    }

    #[inline]
    fn dir_child_dir_count(&self, dir_idx: u32, slot: &DirSlot) -> u32 {
        let inline = slot.child_dir_count_inline();
        if inline == DIR_COUNT_OVERFLOW {
            self.overflow_child_dir_counts
                .get(&dir_idx)
                .copied()
                .unwrap_or(DIR_COUNT_OVERFLOW)
        } else {
            inline
        }
    }

    #[inline]
    fn set_dir_leaf_count(&mut self, dir_idx: u32, count: u32) {
        let slot = &mut self.dirs.as_mut_slice()[dir_idx as usize];
        if count < DIR_COUNT_OVERFLOW {
            slot.set_leaf_count_inline(count);
            if !self.overflow_leaf_counts.is_empty() {
                self.overflow_leaf_counts.remove(&dir_idx);
            }
        } else {
            slot.set_leaf_count_inline(DIR_COUNT_OVERFLOW);
            self.overflow_leaf_counts.insert(dir_idx, count);
        }
    }

    #[inline]
    fn set_dir_child_dir_count(&mut self, dir_idx: u32, count: u32) {
        let slot = &mut self.dirs.as_mut_slice()[dir_idx as usize];
        if count < DIR_COUNT_OVERFLOW {
            slot.set_child_dir_count_inline(count);
            if !self.overflow_child_dir_counts.is_empty() {
                self.overflow_child_dir_counts.remove(&dir_idx);
            }
        } else {
            slot.set_child_dir_count_inline(DIR_COUNT_OVERFLOW);
            self.overflow_child_dir_counts.insert(dir_idx, count);
        }
    }

    #[inline]
    fn set_dir_files_dirs(&mut self, dir_idx: u32, files: u64, dirs: u32) {
        let slot = &mut self.dirs.as_mut_slice()[dir_idx as usize];
        if files < u64::from(FILES_DIRS_OVERFLOW) {
            slot.set_files_inline(files as u32);
            if !self.overflow_files.is_empty() {
                self.overflow_files.remove(&dir_idx);
            }
        } else {
            slot.set_files_inline(FILES_DIRS_OVERFLOW);
            self.overflow_files.insert(dir_idx, files);
        }
        if dirs < FILES_DIRS_OVERFLOW {
            slot.set_dirs_inline(dirs);
            if !self.overflow_dirs.is_empty() {
                self.overflow_dirs.remove(&dir_idx);
            }
        } else {
            slot.set_dirs_inline(FILES_DIRS_OVERFLOW);
            self.overflow_dirs.insert(dir_idx, dirs);
        }
    }

    #[inline]
    fn dir_modified(&self, dir_idx: u32, slot: &DirSlot) -> i64 {
        if slot.modified.is_overflow() {
            self.overflow_times.get(&dir_idx).copied().unwrap_or(0)
        } else {
            i64::from(slot.modified.raw())
        }
    }

    #[inline]
    fn dir_scanned_at(&self, dir_idx: u32, slot: &DirSlot) -> u64 {
        if slot.flags().has(NodeFlags::SCANNED_AT_OVERRIDE) {
            self.scanned_at_overrides
                .get(&dir_idx)
                .copied()
                .unwrap_or(0)
        } else {
            self.base_scanned_at
        }
    }

    #[inline]
    fn is_deduped(&self, id: NodeId) -> bool {
        !self.deduped_links.is_empty()
            && self.deduped_links.binary_search(&id).is_ok()
    }

    /// Decode metadata for `id` (directory or leaf) as a copyable [`ArenaNode`].
    #[inline]
    pub fn node(&self, id: NodeId) -> ArenaNode {
        if id.is_dir() {
            let idx = id.dir_index();
            let slot = &self.dirs[idx as usize];
            ArenaNode {
                parent: (slot.parent != NO_DIR)
                    .then(|| NodeId::dir(slot.parent)),
                allocated_bytes: slot
                    .allocated_bytes
                    .decode(&self.overflow_bytes),
                apparent_bytes: slot
                    .apparent_bytes
                    .decode(&self.overflow_bytes),
                files: self.dir_files(idx, slot),
                dirs: self.dir_dirs(idx, slot),
                flags: NodeFlags(
                    slot.flags().0 & !NodeFlags::SCANNED_AT_OVERRIDE,
                ),
                modified: self.dir_modified(idx, slot),
                scanned_at: self.dir_scanned_at(idx, slot),
            }
        } else {
            let dir_idx = id.dir_index();
            let leaf_idx = id.leaf_index();
            let slot = &self.dirs[dir_idx as usize];
            let leaf_count = self.dir_leaf_count(dir_idx, slot);
            if leaf_idx < leaf_count {
                let block = self.leaves.get(slot.leaf_block);
                let rec = LeafCursor::decode_at(block, leaf_count, leaf_idx)
                    .expect("leaf index in bounds");
                self.leaf_record_to_arena_node(dir_idx, leaf_idx, rec)
            } else {
                let pending = &self.pending_leaves[&dir_idx];
                let p = &pending[(leaf_idx - leaf_count) as usize];
                let mut flags = p.flags;
                if self.is_deduped(id) {
                    flags.set(NodeFlags::DEDUPED_LINK, true);
                }
                ArenaNode {
                    parent: Some(NodeId::dir(dir_idx)),
                    allocated_bytes: p.allocated_bytes,
                    apparent_bytes: p.apparent_bytes,
                    files: self.leaf_files(id, flags.kind()),
                    dirs: 0,
                    flags,
                    modified: p.modified,
                    scanned_at: 0,
                }
            }
        }
    }

    #[inline]
    fn leaf_record_to_arena_node(
        &self,
        dir_idx: u32,
        leaf_idx: u32,
        rec: LeafRecord<'_>,
    ) -> ArenaNode {
        let leaf_id = NodeId::leaf(dir_idx, leaf_idx);
        let mut flags = rec.flags;
        if flags.has(NodeFlags::HAS_HARDLINK) && self.is_deduped(leaf_id) {
            flags.set(NodeFlags::DEDUPED_LINK, true);
        }
        ArenaNode {
            parent: Some(NodeId::dir(dir_idx)),
            allocated_bytes: rec.allocated_bytes,
            apparent_bytes: rec.apparent_bytes,
            files: self.leaf_files(leaf_id, flags.kind()),
            dirs: 0,
            flags,
            modified: rec.modified,
            scanned_at: 0,
        }
    }

    /// Borrow the UTF-8 basename of `id` directly from compact storage.
    #[inline]
    pub fn name(&self, id: NodeId) -> &str {
        if id.is_dir() {
            let slot = &self.dirs[id.dir_index() as usize];
            self.names.get_dir(slot.name)
        } else {
            let dir_idx = id.dir_index();
            let leaf_idx = id.leaf_index();
            let slot = &self.dirs[dir_idx as usize];
            let leaf_count = self.dir_leaf_count(dir_idx, slot);
            if leaf_idx < leaf_count {
                let block = self.leaves.get(slot.leaf_block);
                let rec = LeafCursor::decode_at(block, leaf_count, leaf_idx)
                    .expect("leaf index in bounds");
                rec.name.as_str(&self.names)
            } else {
                let pending = &self.pending_leaves[&dir_idx];
                &pending[(leaf_idx - leaf_count) as usize].name
            }
        }
    }

    /// Set the default `scanned_at` timestamp shared by directories without an
    /// explicit override (avoids allocating per-directory timestamp entries).
    pub const fn set_base_scanned_at(&mut self, scanned_at: u64) {
        self.base_scanned_at = scanned_at;
    }

    /// Update a directory's status and timestamp.
    pub fn set_dir_status(&mut self, id: NodeId, status: SubtreeStatus) {
        debug_assert!(
            id.is_dir(),
            "set_dir_status requires a directory NodeId"
        );
        let idx = id.dir_index();
        let scanned_at = match status {
            SubtreeStatus::Fresh { scanned_at }
            | SubtreeStatus::Stale { scanned_at } => scanned_at,
            SubtreeStatus::Updating {
                previous_scanned_at,
            } => previous_scanned_at.unwrap_or(0),
            SubtreeStatus::Unscanned => 0,
        };
        if self.dirs.len() == 1 && idx == 0 && self.base_scanned_at == 0 {
            self.base_scanned_at = scanned_at;
        }
        let is_override = scanned_at != self.base_scanned_at;
        let slot = &mut self.dirs.as_mut_slice()[idx as usize];
        let mut flags = slot.flags();
        flags.set_status_tag(status.tag());
        flags.set(NodeFlags::SCANNED_AT_OVERRIDE, is_override);
        slot.set_flags(flags);
        if is_override {
            self.scanned_at_overrides.insert(idx, scanned_at);
        } else {
            self.scanned_at_overrides.remove(&idx);
        }
    }

    /// Update a directory's modification timestamp.
    pub fn set_dir_modified(&mut self, id: NodeId, modified: i64) {
        debug_assert!(id.is_dir());
        let idx = id.dir_index();
        let slot = &mut self.dirs.as_mut_slice()[idx as usize];
        if let Some(compact) = CompactTime::try_inline(modified) {
            slot.modified = compact;
            self.overflow_times.remove(&idx);
        } else {
            slot.modified = CompactTime::from_raw(CompactTime::OVERFLOW);
            self.overflow_times.insert(idx, modified);
        }
        self.last_aggregate = None;
    }

    /// Set or clear a persistent flag bit on a directory.
    pub fn set_dir_flag(&mut self, id: NodeId, bit: u32, value: bool) {
        debug_assert!(id.is_dir());
        let idx = id.dir_index();
        let slot = &mut self.dirs.as_mut_slice()[idx as usize];
        let mut flags = slot.flags();
        flags.set(bit, value);
        slot.set_flags(flags);
        if bit == NodeFlags::HIDDEN {
            self.last_aggregate = None;
            self.sorted_metric = None;
        }
    }

    /// Set a directory's derived totals directly (used by deserializers before
    /// aggregation or for synthetic summaries).
    pub fn set_dir_totals(
        &mut self,
        id: NodeId,
        allocated_bytes: u64,
        apparent_bytes: u64,
        files: u64,
        dirs: u32,
    ) {
        debug_assert!(id.is_dir());
        let idx = id.dir_index();
        let slot = &mut self.dirs.as_mut_slice()[idx as usize];
        slot.allocated_bytes = CompactBytes::replace(
            slot.allocated_bytes,
            allocated_bytes,
            &mut self.overflow_bytes,
        );
        slot.apparent_bytes = CompactBytes::replace(
            slot.apparent_bytes,
            apparent_bytes,
            &mut self.overflow_bytes,
        );
        self.set_dir_files_dirs(idx, files, dirs);
        self.last_aggregate = None;
        self.sorted_metric = None;
    }

    /// Switch back to linked-list directory-child storage if mutations happen
    /// after `finish_building()`.
    fn ensure_unfinalized(&mut self) {
        if !self.dir_children_finalized {
            return;
        }
        let n = self.dirs.len();
        let mut firsts = vec![NO_DIR; n];
        let mut nexts = vec![NO_DIR; n];
        let mut lasts = vec![NO_DIR; n];
        for idx in 0..n {
            let slot = &self.dirs[idx];
            let count = self.dir_child_dir_count(idx as u32, slot);
            if count > 0 {
                let start = slot.first_child_dir;
                firsts[idx] = start;
                lasts[idx] = start + count - 1;
                for offset in 0..count - 1 {
                    nexts[(start + offset) as usize] = start + offset + 1;
                }
            }
        }
        let dirs = self.dirs.as_mut_slice();
        for idx in 0..n {
            dirs[idx].first_child_dir = firsts[idx];
            dirs[idx].set_child_dir_count_inline(0);
        }
        self.overflow_child_dir_counts.clear();
        self.next_sibling_dir = nexts;
        self.last_child_dir = lasts;
        self.dir_children_finalized = false;
        self.last_aggregate = None;
        self.sorted_metric = None;
    }

    /// Create a detached directory slot (for bottom-up postorder streams such
    /// as SSH `Record` decoding) that will later be attached via
    /// [`Self::attach_child_dir`] or promoted to root via
    /// [`Self::finish_building_from`].
    pub fn add_detached_dir(
        &mut self,
        name: &str,
        modified: i64,
        flags: NodeFlags,
        scanned_at: u64,
    ) -> NodeId {
        self.ensure_unfinalized();
        let idx = u32::try_from(self.dirs.len())
            .expect("directory count fits in u32");
        let clipped = clip_name(name);
        let name_ref = self.names.intern_dir(clipped, hash_name(clipped));
        let compact_mod = if let Some(ct) = CompactTime::try_inline(modified) {
            ct
        } else {
            self.overflow_times.insert(idx, modified);
            CompactTime::from_raw(CompactTime::OVERFLOW)
        };
        let mut dir_flags = flags;
        let is_override = scanned_at != self.base_scanned_at;
        dir_flags.set(NodeFlags::SCANNED_AT_OVERRIDE, is_override);
        if is_override {
            self.scanned_at_overrides.insert(idx, scanned_at);
        }
        self.dirs.push(DirSlot {
            name: name_ref,
            parent: NO_DIR,
            first_child_dir: NO_DIR,
            allocated_bytes: CompactBytes::default(),
            apparent_bytes: CompactBytes::default(),
            files_dirs: DirSlot::pack_files_dirs(0, 1),
            modified: compact_mod,
            leaf_block: BlockLoc::EMPTY,
            meta: DirSlot::pack_meta(0, 0, dir_flags),
        });
        self.next_sibling_dir.push(NO_DIR);
        self.last_child_dir.push(NO_DIR);
        self.last_aggregate = None;
        self.sorted_metric = None;
        NodeId::dir(idx)
    }

    /// Link a previously created detached directory `child` under `parent`.
    pub fn attach_child_dir(&mut self, parent: NodeId, child: NodeId) {
        debug_assert!(parent.is_dir() && child.is_dir());
        self.ensure_unfinalized();
        let parent_idx = parent.dir_index();
        let child_idx = child.dir_index();
        self.dirs.as_mut_slice()[child_idx as usize].parent = parent_idx;
        self.link_child_dir(parent_idx, child_idx);
        self.last_aggregate = None;
        self.sorted_metric = None;
    }

    fn link_child_dir(&mut self, parent_idx: u32, child_idx: u32) {
        debug_assert!(!self.dir_children_finalized);
        let p = parent_idx as usize;
        let prev = self.last_child_dir[p];
        if prev == NO_DIR {
            self.dirs.as_mut_slice()[p].first_child_dir = child_idx;
        } else {
            self.next_sibling_dir[prev as usize] = child_idx;
        }
        self.last_child_dir[p] = child_idx;
    }

    /// Add a direct child directory under `parent` and return its [`NodeId`].
    pub fn add_dir(
        &mut self,
        parent: NodeId,
        name: &str,
        modified: i64,
        flags: NodeFlags,
        scanned_at: u64,
    ) -> NodeId {
        debug_assert!(parent.is_dir());
        self.ensure_unfinalized();
        let parent_idx = parent.dir_index();
        let idx = u32::try_from(self.dirs.len())
            .expect("directory count fits in u32");
        let clipped = clip_name(name);
        let name_ref = self.names.intern_dir(clipped, hash_name(clipped));
        let compact_mod = if let Some(ct) = CompactTime::try_inline(modified) {
            ct
        } else {
            self.overflow_times.insert(idx, modified);
            CompactTime::from_raw(CompactTime::OVERFLOW)
        };
        let mut dir_flags = flags;
        let is_override = scanned_at != self.base_scanned_at;
        dir_flags.set(NodeFlags::SCANNED_AT_OVERRIDE, is_override);
        if is_override {
            self.scanned_at_overrides.insert(idx, scanned_at);
        }
        self.dirs.push(DirSlot {
            name: name_ref,
            parent: parent_idx,
            first_child_dir: NO_DIR,
            allocated_bytes: CompactBytes::default(),
            apparent_bytes: CompactBytes::default(),
            files_dirs: DirSlot::pack_files_dirs(0, 1),
            modified: compact_mod,
            leaf_block: BlockLoc::EMPTY,
            meta: DirSlot::pack_meta(0, 0, dir_flags),
        });
        self.next_sibling_dir.push(NO_DIR);
        self.last_child_dir.push(NO_DIR);
        self.link_child_dir(parent_idx, idx);
        NodeId::dir(idx)
    }

    /// Bulk-commit a directory's direct leaves in one packed leaf block.
    ///
    /// Used by the parallel walker: workers collect & pre-sort `raw_leaves`
    /// off-lock, then call this under a brief lock so zero per-leaf heap
    /// objects ever outlive the directory scan.
    pub fn commit_dir_leaves(
        &mut self,
        dir_id: NodeId,
        raw_leaves: &[RawLeaf],
        sorted_flags: u8,
        scratch: &mut Vec<u8>,
    ) {
        debug_assert!(dir_id.is_dir());
        if raw_leaves.is_empty() {
            return;
        }
        let dir_idx = dir_id.dir_index();
        debug_assert_eq!(
            self.dir_leaf_count(dir_idx, &self.dirs[dir_idx as usize]),
            0,
            "commit_dir_leaves called on directory that already has leaves"
        );
        let mut dict_ids: Vec<u32> = Vec::with_capacity(raw_leaves.len());
        for (i, raw) in raw_leaves.iter().enumerate() {
            let clipped = clip_name(&raw.name);
            let interned = self.names.intern_leaf(clipped, hash_name(clipped));
            dict_ids.push(match interned {
                LeafName::Dict(id) => id,
                LeafName::Inline => u32::MAX,
            });
            if let Some((dev, ino)) = raw.hardlink {
                self.push_hardlink(HardlinkEntry {
                    node: NodeId::leaf(dir_idx, i as u32),
                    dev,
                    ino,
                });
            }
        }
        let iter = raw_leaves.iter().zip(&dict_ids).map(|(raw, &dict_id)| {
            let clipped = clip_name(&raw.name);
            let mut flags = raw.flags;
            if raw.hardlink.is_some() {
                flags.set(NodeFlags::HAS_HARDLINK, true);
            }
            LeafRecord {
                name: if dict_id == u32::MAX {
                    EncodedName::Inline(clipped)
                } else {
                    EncodedName::Dict(dict_id)
                },
                allocated_bytes: raw.allocated_bytes,
                apparent_bytes: raw.apparent_bytes,
                modified: raw.modified,
                flags,
            }
        });
        encode_block_iter(iter, sorted_flags, scratch);
        let loc = self.leaves.push(scratch);
        self.dirs.as_mut_slice()[dir_idx as usize].leaf_block = loc;
        self.set_dir_leaf_count(dir_idx, raw_leaves.len() as u32);
        self.total_leaves += raw_leaves.len();
        self.last_aggregate = None;
        self.sorted_metric = None;
    }

    /// Bulk-commit a directory's direct leaves from borrowed slices with zero
    /// intermediate per-leaf heap allocations.
    ///
    /// When `presorted_by` is `Some(metric)`, callers promise the iterator is
    /// already sorted descending by `metric` (ties broken by name ascending)
    /// so subsequent `sort_children(metric)` skips decoding and rewriting this
    /// leaf block.
    pub fn commit_dir_leaves_ref<'a, I>(
        &mut self,
        dir_id: NodeId,
        raw_leaves: I,
        presorted_by: Option<Metric>,
        scratch: &mut Vec<u8>,
    ) where
        I: ExactSizeIterator<Item = RawLeafRef<'a>> + Clone,
    {
        debug_assert!(dir_id.is_dir());
        let count = raw_leaves.len();
        if count == 0 {
            return;
        }
        let dir_idx = dir_id.dir_index();
        debug_assert_eq!(
            self.dir_leaf_count(dir_idx, &self.dirs[dir_idx as usize]),
            0,
            "commit_dir_leaves_ref called on directory that already has leaves"
        );
        let mut dict_ids: Vec<u32> = Vec::with_capacity(count);
        let mut all_equal_sizes = true;
        for (i, raw) in raw_leaves.clone().enumerate() {
            if raw.allocated_bytes != raw.apparent_bytes {
                all_equal_sizes = false;
            }
            let clipped = clip_name(raw.name);
            let interned = self.names.intern_leaf(clipped, hash_name(clipped));
            dict_ids.push(match interned {
                LeafName::Dict(id) => id,
                LeafName::Inline => u32::MAX,
            });
            if let Some((dev, ino)) = raw.hardlink {
                self.push_hardlink(HardlinkEntry {
                    node: NodeId::leaf(dir_idx, i as u32),
                    dev,
                    ino,
                });
            }
        }
        let sorted_flags = match presorted_by {
            Some(Metric::Bytes) if all_equal_sizes => {
                BLOCK_SORTED_ALLOC | BLOCK_SORTED_APPARENT
            }
            Some(m) => metric_block_flag(m),
            None => 0,
        };
        let iter = raw_leaves.zip(&dict_ids).map(|(raw, &dict_id)| {
            let clipped = clip_name(raw.name);
            let mut flags = raw.flags;
            if raw.hardlink.is_some() {
                flags.set(NodeFlags::HAS_HARDLINK, true);
            }
            LeafRecord {
                name: if dict_id == u32::MAX {
                    EncodedName::Inline(clipped)
                } else {
                    EncodedName::Dict(dict_id)
                },
                allocated_bytes: raw.allocated_bytes,
                apparent_bytes: raw.apparent_bytes,
                modified: raw.modified,
                flags,
            }
        });
        encode_block_iter(iter, sorted_flags, scratch);
        let loc = self.leaves.push(scratch);
        self.dirs.as_mut_slice()[dir_idx as usize].leaf_block = loc;
        self.set_dir_leaf_count(dir_idx, count as u32);
        self.total_leaves += count;
        self.last_aggregate = None;
        self.sorted_metric = None;
    }

    /// Add a child entry (directory or leaf) under `parent` and return its
    /// [`NodeId`].
    #[allow(clippy::too_many_arguments, reason = "flat child constructor")]
    pub fn add_child(
        &mut self,
        parent: NodeId,
        name: &str,
        kind: NodeKind,
        allocated_bytes: u64,
        apparent_bytes: u64,
        modified: i64,
        mut flags: NodeFlags,
    ) -> NodeId {
        debug_assert!(parent.is_dir());
        flags.0 = (flags.0 & !0b11) | kind.to_bits();
        if kind == NodeKind::Directory {
            return self.add_dir(parent, name, modified, flags, 0);
        }
        let dir_idx = parent.dir_index();
        let base_count =
            self.dir_leaf_count(dir_idx, &self.dirs[dir_idx as usize]);
        let pending = self.pending_leaves.entry(dir_idx).or_default();
        let leaf_idx = base_count + pending.len() as u32;
        pending.push(PendingLeaf {
            name: clip_name(name).into(),
            allocated_bytes,
            apparent_bytes,
            modified,
            flags,
        });
        self.total_leaves += 1;
        self.last_aggregate = None;
        self.sorted_metric = None;
        NodeId::leaf(dir_idx, leaf_idx)
    }

    /// Hot-path child insertion (equivalent to [`Self::add_child`] in compact
    /// storage, where Bloom-filtered interning is already O(1)).
    #[allow(clippy::too_many_arguments, reason = "flat child constructor")]
    pub fn add_child_raw(
        &mut self,
        parent: NodeId,
        name: &str,
        kind: NodeKind,
        allocated_bytes: u64,
        apparent_bytes: u64,
        modified: i64,
        flags: NodeFlags,
    ) -> NodeId {
        self.add_child(
            parent,
            name,
            kind,
            allocated_bytes,
            apparent_bytes,
            modified,
            flags,
        )
    }

    /// Record a hardlink identity for `node`.
    pub fn record_hardlink(&mut self, node: NodeId, dev: u64, ino: u64) {
        if node.is_dir() {
            self.set_dir_flag(node, NodeFlags::HAS_HARDLINK, true);
        } else {
            let dir_idx = node.dir_index();
            let leaf_idx = node.leaf_index();
            let packed_count =
                self.dir_leaf_count(dir_idx, &self.dirs[dir_idx as usize]);
            if leaf_idx >= packed_count {
                if let Some(pending) = self.pending_leaves.get_mut(&dir_idx)
                    && let Some(leaf) =
                        pending.get_mut((leaf_idx - packed_count) as usize)
                {
                    leaf.flags.set(NodeFlags::HAS_HARDLINK, true);
                }
            } else {
                // Unpack existing block, flip HAS_HARDLINK on `leaf_idx`, and
                // replace block. Rare path (only if called after packing).
                let slot = self.dirs[dir_idx as usize];
                let block = self.leaves.get(slot.leaf_block).to_vec();
                let header = BlockHeader::parse(&block);
                let mut recs = Vec::with_capacity(packed_count as usize);
                let mut cursor = LeafCursor::new(&block, packed_count);
                while let Some((idx, mut rec)) = cursor.next_leaf() {
                    if idx == leaf_idx {
                        rec.flags.set(NodeFlags::HAS_HARDLINK, true);
                    }
                    recs.push(rec);
                }
                let mut scratch = Vec::new();
                encode_block(&recs, header.flags, &mut scratch);
                let new_loc = self.leaves.replace(slot.leaf_block, &scratch);
                self.dirs.as_mut_slice()[dir_idx as usize].leaf_block = new_loc;
            }
        }
        self.push_hardlink(HardlinkEntry { node, dev, ino });
        self.last_aggregate = None;
        self.sorted_metric = None;
    }

    /// Pack all staged `pending_leaves` into `ChunkedBytes`.
    pub(crate) fn flush_pending_leaves(&mut self) {
        if self.pending_leaves.is_empty() {
            return;
        }
        let pending_map = std::mem::take(&mut self.pending_leaves);
        let mut scratch = Vec::new();
        for (dir_idx, pending) in pending_map {
            let slot = self.dirs[dir_idx as usize];
            let existing_count = self.dir_leaf_count(dir_idx, &slot);
            let total_count = existing_count as usize + pending.len();
            if existing_count == 0 {
                let mut recs = Vec::with_capacity(total_count);
                for leaf in &pending {
                    let interned = self
                        .names
                        .intern_leaf(&leaf.name, hash_name(&leaf.name));
                    recs.push(LeafRecord {
                        name: EncodedName::from_interned(interned, &leaf.name),
                        allocated_bytes: leaf.allocated_bytes,
                        apparent_bytes: leaf.apparent_bytes,
                        modified: leaf.modified,
                        flags: leaf.flags,
                    });
                }
                encode_block(&recs, 0, &mut scratch);
                let loc = self.leaves.push(&scratch);
                self.dirs.as_mut_slice()[dir_idx as usize].leaf_block = loc;
            } else {
                let old_block = self.leaves.get(slot.leaf_block).to_vec();
                let mut owned_names: Vec<String> = Vec::new();
                let mut existing_recs =
                    Vec::with_capacity(existing_count as usize);
                let mut cursor = LeafCursor::new(&old_block, existing_count);
                while let Some((_, rec)) = cursor.next_leaf() {
                    let name_idx = match rec.name {
                        EncodedName::Dict(id) => Err(id),
                        EncodedName::Inline(s) => {
                            let i = owned_names.len();
                            owned_names.push(s.to_owned());
                            Ok(i)
                        }
                    };
                    existing_recs.push((
                        name_idx,
                        rec.allocated_bytes,
                        rec.apparent_bytes,
                        rec.modified,
                        rec.flags,
                    ));
                }
                let mut recs = Vec::with_capacity(total_count);
                for (name_idx, alloc, app, modified, flags) in &existing_recs {
                    let name = match *name_idx {
                        Err(id) => EncodedName::Dict(id),
                        Ok(i) => EncodedName::Inline(&owned_names[i]),
                    };
                    recs.push(LeafRecord {
                        name,
                        allocated_bytes: *alloc,
                        apparent_bytes: *app,
                        modified: *modified,
                        flags: *flags,
                    });
                }
                for leaf in &pending {
                    let interned = self
                        .names
                        .intern_leaf(&leaf.name, hash_name(&leaf.name));
                    recs.push(LeafRecord {
                        name: EncodedName::from_interned(interned, &leaf.name),
                        allocated_bytes: leaf.allocated_bytes,
                        apparent_bytes: leaf.apparent_bytes,
                        modified: leaf.modified,
                        flags: leaf.flags,
                    });
                }
                encode_block(&recs, 0, &mut scratch);
                let loc = self.leaves.replace(slot.leaf_block, &scratch);
                self.dirs.as_mut_slice()[dir_idx as usize].leaf_block = loc;
            }
            self.set_dir_leaf_count(dir_idx, total_count as u32);
        }
    }

    /// Finalize building starting from `root` (used by postorder builders such
    /// as SSH decoding where the root directory is created last), dropping any
    /// unreachable placeholder root and reordering reachable dirs into BFS
    /// layout with `root` at `NodeId::ROOT`.
    pub fn finish_building_from(&mut self, root: NodeId) {
        debug_assert!(root.is_dir());
        self.flush_pending_leaves();
        // Seal leaves and drop `NameDict`'s build-time Bloom filter & lookup
        // table BEFORE BFS directory permutation so they never overlap in peak
        // RAM.
        self.build_hardlinks_by_dir = None;
        self.leaves.seal();
        self.names.seal();
        if !self.dir_children_finalized || root != NodeId::ROOT {
            self.ensure_unfinalized();
            self.finalize_bfs_dirs_from(root.dir_index());
        }
        self.dirs.shrink_to_fit();
    }

    /// Finalize building: flush any incremental leaves, reorder directories into
    /// BFS contiguous-child layout, and drop build-time interning tables.
    pub fn finish_building(&mut self) {
        self.flush_pending_leaves();
        self.build_hardlinks_by_dir = None;
        self.leaves.seal();
        self.names.seal();
        if !self.dir_children_finalized {
            self.finalize_bfs_dirs_from(0);
        }
        self.dirs.shrink_to_fit();
    }

    /// Reorder `dirs` in place into BFS level order starting from
    /// `root_old_idx` so every directory's direct child dirs sit contiguously
    /// at `[first_child_dir .. first_child_dir + count]` and every child index
    /// is strictly greater than its parent index.
    ///
    /// Uses an O(N) cycle-following in-place permutation so we never hold two
    /// full copies of `dirs` in memory at once.
    fn finalize_bfs_dirs_from(&mut self, root_old_idx: u32) {
        let n = self.dirs.len();
        if n == 0 {
            self.next_sibling_dir.clear();
            self.next_sibling_dir.shrink_to_fit();
            self.last_child_dir.clear();
            self.last_child_dir.shrink_to_fit();
            self.dir_children_finalized = true;
            return;
        }
        let next_sibling = std::mem::take(&mut self.next_sibling_dir);
        drop(std::mem::take(&mut self.last_child_dir));

        let mut old_to_new = vec![NO_DIR; n];
        // Serves as both the BFS queue and the `new_idx -> old_idx` permutation
        // table.
        let mut bfs_order: Vec<u32> = Vec::with_capacity(n);
        old_to_new[root_old_idx as usize] = 0;
        bfs_order.push(root_old_idx);

        let mut head = 0usize;
        while head < bfs_order.len() {
            let old_parent = bfs_order[head];
            head += 1;
            let first_new = bfs_order.len() as u32;
            let mut cur = self.dirs[old_parent as usize].first_child_dir;
            while cur != NO_DIR {
                let new_idx = bfs_order.len() as u32;
                old_to_new[cur as usize] = new_idx;
                bfs_order.push(cur);
                cur = next_sibling[cur as usize];
            }
            let count = bfs_order.len() as u32 - first_new;
            self.dirs.as_mut_slice()[old_parent as usize].first_child_dir =
                if count == 0 { 0 } else { first_new };
            self.set_dir_child_dir_count(old_parent, count);
        }
        drop(next_sibling);

        let reachable_len = bfs_order.len();
        {
            let dirs_mut = self.dirs.as_mut_slice();
            for &old_idx in &bfs_order {
                let slot = &mut dirs_mut[old_idx as usize];
                if old_idx == root_old_idx {
                    slot.parent = NO_DIR;
                } else {
                    slot.parent = old_to_new[slot.parent as usize];
                }
            }
        }

        // Complete `bfs_order` into a bijection on `0..n` when unreachable
        // directories exist (e.g. replaced subtrees or detached placeholder
        // roots), permute `dirs` in place, then truncate to `reachable_len`.
        if reachable_len < n {
            for (old_idx, &mapped) in old_to_new.iter().enumerate() {
                if mapped == NO_DIR {
                    bfs_order.push(old_idx as u32);
                }
            }
        }
        {
            let dirs_mut = self.dirs.as_mut_slice();
            for i in 0..n {
                if bfs_order[i] == NO_DIR || bfs_order[i] as usize == i {
                    bfs_order[i] = NO_DIR;
                    continue;
                }
                let saved = dirs_mut[i];
                let mut cur = i;
                loop {
                    let src = bfs_order[cur] as usize;
                    bfs_order[cur] = NO_DIR;
                    if src == i {
                        dirs_mut[cur] = saved;
                        break;
                    }
                    dirs_mut[cur] = dirs_mut[src];
                    cur = src;
                }
            }
        }
        drop(bfs_order);

        if reachable_len < n {
            self.dirs.truncate(reachable_len);
        }

        // Remap directory indices in sparse side tables, dropping unreachable
        // entries (e.g. replaced subtrees).
        self.remap_side_tables(&old_to_new, true);
        drop(old_to_new);

        if reachable_len < n {
            self.total_leaves = (0..reachable_len)
                .map(|i| self.dir_leaf_count(i as u32, &self.dirs[i]) as usize)
                .sum();
        }
        self.dir_children_finalized = true;
    }

    fn remap_side_tables(
        &mut self,
        old_to_new: &[u32],
        remap_child_dir_counts: bool,
    ) {
        if !self.hardlinks.is_empty() {
            let mut kept = Vec::with_capacity(self.hardlinks.len());
            for link in &self.hardlinks {
                let old_dir = link.node.dir_index() as usize;
                let new_dir =
                    old_to_new.get(old_dir).copied().unwrap_or(NO_DIR);
                if new_dir == NO_DIR {
                    continue;
                }
                let node = if link.node.is_dir() {
                    NodeId::dir(new_dir)
                } else {
                    NodeId::leaf(new_dir, link.node.leaf_index())
                };
                kept.push(HardlinkEntry {
                    node,
                    dev: link.dev,
                    ino: link.ino,
                });
            }
            self.hardlinks = kept;
        }
        if !self.deduped_links.is_empty() {
            let mut kept = Vec::with_capacity(self.deduped_links.len());
            for &id in &self.deduped_links {
                let old_dir = id.dir_index() as usize;
                let new_dir =
                    old_to_new.get(old_dir).copied().unwrap_or(NO_DIR);
                if new_dir == NO_DIR {
                    continue;
                }
                kept.push(if id.is_dir() {
                    NodeId::dir(new_dir)
                } else {
                    NodeId::leaf(new_dir, id.leaf_index())
                });
            }
            kept.sort_unstable();
            self.deduped_links = kept;
        }
        if !self.overflow_files.is_empty() {
            let old = std::mem::take(&mut self.overflow_files);
            for (k, v) in old {
                let nk = old_to_new.get(k as usize).copied().unwrap_or(NO_DIR);
                if nk != NO_DIR {
                    self.overflow_files.insert(nk, v);
                }
            }
        }
        if !self.overflow_dirs.is_empty() {
            let old = std::mem::take(&mut self.overflow_dirs);
            for (k, v) in old {
                let nk = old_to_new.get(k as usize).copied().unwrap_or(NO_DIR);
                if nk != NO_DIR {
                    self.overflow_dirs.insert(nk, v);
                }
            }
        }
        if !self.overflow_leaf_counts.is_empty() {
            let old = std::mem::take(&mut self.overflow_leaf_counts);
            for (k, v) in old {
                let nk = old_to_new.get(k as usize).copied().unwrap_or(NO_DIR);
                if nk != NO_DIR {
                    self.overflow_leaf_counts.insert(nk, v);
                }
            }
        }
        if remap_child_dir_counts && !self.overflow_child_dir_counts.is_empty()
        {
            let old = std::mem::take(&mut self.overflow_child_dir_counts);
            for (k, v) in old {
                let nk = old_to_new.get(k as usize).copied().unwrap_or(NO_DIR);
                if nk != NO_DIR {
                    self.overflow_child_dir_counts.insert(nk, v);
                }
            }
        }
        if !self.overflow_times.is_empty() {
            let old = std::mem::take(&mut self.overflow_times);
            for (k, v) in old {
                let nk = old_to_new.get(k as usize).copied().unwrap_or(NO_DIR);
                if nk != NO_DIR {
                    self.overflow_times.insert(nk, v);
                }
            }
        }
        if !self.scanned_at_overrides.is_empty() {
            let old = std::mem::take(&mut self.scanned_at_overrides);
            for (k, v) in old {
                let nk = old_to_new.get(k as usize).copied().unwrap_or(NO_DIR);
                if nk != NO_DIR {
                    self.scanned_at_overrides.insert(nk, v);
                }
            }
        }
        if !self.leaf_file_overrides.is_empty() {
            let old = std::mem::take(&mut self.leaf_file_overrides);
            for (id, v) in old {
                let nk = old_to_new
                    .get(id.dir_index() as usize)
                    .copied()
                    .unwrap_or(NO_DIR);
                if nk != NO_DIR {
                    self.leaf_file_overrides
                        .insert(NodeId::leaf(nk, id.leaf_index()), v);
                }
            }
        }
    }

    /// Direct child directory [`NodeId`]s of `parent`, in stored order.
    pub fn child_dirs(&self, parent: NodeId) -> ChildDirsIter<'_> {
        if !parent.is_dir() {
            return ChildDirsIter::empty();
        }
        let dir_idx = parent.dir_index();
        let slot = &self.dirs[dir_idx as usize];
        if self.dir_children_finalized {
            let count = self.dir_child_dir_count(dir_idx, slot);
            ChildDirsIter {
                mode: ChildDirsMode::Slice {
                    cur: slot.first_child_dir,
                    end: slot.first_child_dir + count,
                },
            }
        } else {
            ChildDirsIter {
                mode: ChildDirsMode::Linked {
                    next_sibling: &self.next_sibling_dir,
                    cur: slot.first_child_dir,
                },
            }
        }
    }

    /// Number of direct children (subdirectories + leaves) under `parent`.
    #[inline]
    pub fn child_count(&self, parent: NodeId) -> usize {
        if !parent.is_dir() {
            return 0;
        }
        let dir_idx = parent.dir_index();
        let slot = &self.dirs[dir_idx as usize];
        let dir_len = if self.dir_children_finalized {
            self.dir_child_dir_count(dir_idx, slot) as usize
        } else {
            self.child_dirs(parent).count()
        };
        let leaf_len = self.dir_leaf_count(dir_idx, slot) as usize;
        let pending_len = self.pending_leaves.get(&dir_idx).map_or(0, Vec::len);
        dir_len + leaf_len + pending_len
    }

    /// Direct child count split into `(child_dirs, direct_leaves)`.
    #[inline]
    pub fn dir_and_leaf_counts(&self, parent: NodeId) -> (u32, u32) {
        if !parent.is_dir() {
            return (0, 0);
        }
        let dir_idx = parent.dir_index();
        let slot = &self.dirs[dir_idx as usize];
        let dir_len = if self.dir_children_finalized {
            self.dir_child_dir_count(dir_idx, slot)
        } else {
            self.child_dirs(parent).count() as u32
        };
        let leaf_len = self.dir_leaf_count(dir_idx, slot);
        let pending_len = self
            .pending_leaves
            .get(&dir_idx)
            .map_or(0, |v| v.len() as u32);
        (dir_len, leaf_len + pending_len)
    }

    /// True if `parent` has any hidden direct leaf according to its leaf block
    /// header (or staged `pending_leaves`).
    #[inline]
    pub fn dir_has_hidden_leaves(&self, parent: NodeId) -> bool {
        if !parent.is_dir() {
            return false;
        }
        let dir_idx = parent.dir_index();
        let slot = &self.dirs[dir_idx as usize];
        if self.dir_leaf_count(dir_idx, slot) > 0 {
            let hdr = BlockHeader::parse(self.leaves.get(slot.leaf_block));
            if hdr.flags & BLOCK_HAS_HIDDEN != 0 {
                return true;
            }
        }
        if let Some(pending) = self.pending_leaves.get(&dir_idx)
            && pending.iter().any(|l| l.flags.has(NodeFlags::HIDDEN))
        {
            return true;
        }
        false
    }

    /// Iterate over direct children of `parent`.
    /// Zero-allocation iterator over a directory's direct children with their
    /// decoded `(NodeId, ArenaNode, &str)` entries.
    ///
    /// When finalized and sorted by a metric, performs a zero-allocation 2-way
    /// merge of sorted subdirectories and sorted packed leaves, decoding each
    /// leaf sequentially once without calling `LeafCursor::decode_at`.
    pub fn child_entries(&self, parent: NodeId) -> ChildEntriesIter<'_> {
        if !parent.is_dir() {
            return ChildEntriesIter::empty(self);
        }
        let dir_idx = parent.dir_index();
        let slot = &self.dirs[dir_idx as usize];
        let leaf_count = self.dir_leaf_count(dir_idx, slot);
        let pending = self
            .pending_leaves
            .get(&dir_idx)
            .map_or(&[][..], Vec::as_slice);
        let dir_iter = self.child_dirs(parent);
        let leaf_cursor = if leaf_count > 0 {
            LeafCursor::new(self.leaves.get(slot.leaf_block), leaf_count)
        } else {
            LeafCursor::new(&[], 0)
        };
        let merge_metric = if self.dir_children_finalized && pending.is_empty()
        {
            self.sorted_metric.filter(|&m| {
                leaf_count <= 1
                    || (BlockHeader::parse(self.leaves.get(slot.leaf_block))
                        .flags
                        & metric_block_flag(m)
                        != 0)
            })
        } else {
            None
        };
        ChildEntriesIter::new(
            self,
            dir_idx,
            dir_iter,
            leaf_cursor,
            leaf_count,
            pending,
            merge_metric,
        )
    }

    /// Zero-allocation iterator over a directory's direct children in sorted
    /// order (or insertion order if not yet sorted).
    ///
    /// When finalized and sorted by a metric, performs a zero-allocation 2-way
    /// merge of sorted subdirectories and sorted packed leaves.
    pub fn children(&self, parent: NodeId) -> ChildrenIter<'_> {
        ChildrenIter {
            inner: self.child_entries(parent),
        }
    }

    /// Look up the `index`-th direct child of `parent` in `O(1)` when dirs-only
    /// or leaves-only (using skip checkpoints) and `O(log(min(dirs, leaves)))`
    /// when both are present and sorted.
    pub fn child_at(&self, parent: NodeId, index: usize) -> Option<NodeId> {
        if !parent.is_dir() {
            return None;
        }
        let dir_idx = parent.dir_index();
        let slot = &self.dirs[dir_idx as usize];
        let pending_len = self.pending_leaves.get(&dir_idx).map_or(0, Vec::len);
        if !self.dir_children_finalized || pending_len > 0 {
            return self.children(parent).nth(index);
        }
        let dir_len = self.dir_child_dir_count(dir_idx, slot) as usize;
        let leaf_len = self.dir_leaf_count(dir_idx, slot) as usize;
        if index >= dir_len + leaf_len {
            return None;
        }
        if leaf_len == 0 {
            return Some(NodeId::dir(slot.first_child_dir + index as u32));
        }
        if dir_len == 0 {
            return Some(NodeId::leaf(dir_idx, index as u32));
        }
        let Some(metric) = self.sorted_metric else {
            return if index < dir_len {
                Some(NodeId::dir(slot.first_child_dir + index as u32))
            } else {
                Some(NodeId::leaf(dir_idx, (index - dir_len) as u32))
            };
        };
        if leaf_len <= SKIP_STRIDE as usize || index < SKIP_STRIDE as usize {
            return self.children(parent).nth(index);
        }
        let block = self.leaves.get(slot.leaf_block);
        if BlockHeader::parse(block).flags & metric_block_flag(metric) == 0 {
            return self.children(parent).nth(index);
        }
        // Binary search for the index-th element in the 2-way merge of sorted
        // child dirs and sorted packed leaves.
        let first_dir = slot.first_child_dir;
        let mut lo = index.saturating_sub(leaf_len);
        let mut hi = index.min(dir_len);
        let dir_before_leaf = |d_idx: u32, l_idx: u32| -> bool {
            let d_id = NodeId::dir(first_dir + d_idx);
            let l_id = NodeId::leaf(dir_idx, l_idx);
            let dn = self.node(d_id);
            let ln = self.node(l_id);
            compare_metric(
                dn.value(metric),
                self.name(d_id),
                ln.value(metric),
                self.name(l_id),
            ) != Ordering::Greater
        };
        while lo <= hi {
            let i = lo + (hi - lo) / 2;
            let j = index - i;
            if i < hi && j > 0 && dir_before_leaf(i as u32, (j - 1) as u32) {
                lo = i + 1;
                continue;
            }
            if i > lo
                && j < leaf_len
                && !dir_before_leaf((i - 1) as u32, j as u32)
            {
                hi = i - 1;
                continue;
            }
            if i == dir_len {
                return Some(NodeId::leaf(dir_idx, j as u32));
            }
            if j == leaf_len {
                return Some(NodeId::dir(first_dir + i as u32));
            }
            return Some(if dir_before_leaf(i as u32, j as u32) {
                NodeId::dir(first_dir + i as u32)
            } else {
                NodeId::leaf(dir_idx, j as u32)
            });
        }
        None
    }

    /// Iterate decoded direct leaves of `parent` sequentially with zero
    /// per-leaf allocation.
    pub fn direct_leaves(&self, parent: NodeId) -> DirectLeavesIter<'_> {
        if !parent.is_dir() {
            return DirectLeavesIter::empty(self);
        }
        let dir_idx = parent.dir_index();
        let slot = &self.dirs[dir_idx as usize];
        let leaf_count = self.dir_leaf_count(dir_idx, slot);
        let cursor = if leaf_count > 0 {
            LeafCursor::new(self.leaves.get(slot.leaf_block), leaf_count)
        } else {
            LeafCursor::new(&[], 0)
        };
        let pending = self.pending_leaves.get(&dir_idx).map(Vec::as_slice);
        DirectLeavesIter {
            arena: self,
            dir_idx,
            cursor,
            packed_count: leaf_count,
            pending: pending.unwrap_or(&[]),
            pending_pos: 0,
        }
    }

    /// Graft an entire `child` arena under `parent`, renaming the grafted root
    /// to `child_name` (if `Some`). Preserves hardlinks, flags, and timestamps.
    pub fn graft_subtree(
        &mut self,
        parent: NodeId,
        child: &Self,
        child_name: Option<&str>,
    ) -> NodeId {
        debug_assert!(parent.is_dir());
        self.ensure_unfinalized();
        let src_root = child.root();
        let src_node = child.node(src_root);
        let root_name = child_name.unwrap_or_else(|| child.name(src_root));
        let grafted_root = self.add_dir(
            parent,
            root_name,
            src_node.modified,
            src_node.flags,
            src_node.scanned_at,
        );
        self.set_dir_totals(
            grafted_root,
            src_node.allocated_bytes,
            src_node.apparent_bytes,
            src_node.files,
            src_node.dirs,
        );
        self.copy_subtree_contents(grafted_root, child, src_root);
        grafted_root
    }

    /// Replace the children and metadata of an existing directory `target`
    /// with the contents of `replacement`.
    pub fn replace_node_contents(
        &mut self,
        target: NodeId,
        replacement: &Self,
    ) {
        if !target.is_dir() {
            return;
        }
        self.ensure_unfinalized();
        let target_idx = target.dir_index();

        // Subtract old leaves under `target` from `total_leaves` and detach
        // old subtree dirs so `finalize_bfs_dirs` drops them cleanly.
        let mut old_dirs_set: FxHashSet<u32> = FxHashSet::default();
        let mut old_had_leaves = false;
        let mut stack = vec![target_idx];
        while let Some(d) = stack.pop() {
            if d != target_idx {
                old_dirs_set.insert(d);
            }
            let slot = &self.dirs[d as usize];
            let leaf_count = self.dir_leaf_count(d, slot);
            if leaf_count > 0 {
                old_had_leaves = true;
                self.total_leaves =
                    self.total_leaves.saturating_sub(leaf_count as usize);
            }
            if let Some(pending) = self.pending_leaves.remove(&d) {
                if !pending.is_empty() {
                    old_had_leaves = true;
                }
                self.total_leaves =
                    self.total_leaves.saturating_sub(pending.len());
            }
            let mut cur = slot.first_child_dir;
            while cur != NO_DIR {
                stack.push(cur);
                cur = self.next_sibling_dir[cur as usize];
            }
        }
        let had_old_descendants = !old_dirs_set.is_empty();
        if had_old_descendants || old_had_leaves {
            old_dirs_set.insert(target_idx);
            self.build_hardlinks_by_dir = None;
            if !self.hardlinks.is_empty() {
                self.hardlinks.retain(|h| {
                    #[cfg(test)]
                    REPLACE_HARDLINK_VISITS
                        .set(REPLACE_HARDLINK_VISITS.get() + 1);
                    !old_dirs_set.contains(&h.node.dir_index())
                });
            }
            if !self.deduped_links.is_empty() {
                self.deduped_links
                    .retain(|id| !old_dirs_set.contains(&id.dir_index()));
            }
            if !self.leaf_file_overrides.is_empty() {
                self.leaf_file_overrides
                    .retain(|id, _| !old_dirs_set.contains(&id.dir_index()));
            }
            if !self.overflow_leaf_counts.is_empty() {
                self.overflow_leaf_counts
                    .retain(|d, _| !old_dirs_set.contains(d));
            }
            if !self.overflow_child_dir_counts.is_empty() {
                self.overflow_child_dir_counts
                    .retain(|d, _| !old_dirs_set.contains(d));
            }
            if !self.overflow_files.is_empty() {
                self.overflow_files.retain(|d, _| !old_dirs_set.contains(d));
            }
            if !self.overflow_dirs.is_empty() {
                self.overflow_dirs.retain(|d, _| !old_dirs_set.contains(d));
            }
            if !self.overflow_times.is_empty() {
                self.overflow_times.retain(|d, _| !old_dirs_set.contains(d));
            }
            if !self.scanned_at_overrides.is_empty() {
                self.scanned_at_overrides
                    .retain(|d, _| !old_dirs_set.contains(d));
            }
        } else {
            // Fast O(1) path for empty shard stubs (e.g. `load_shard_recursive`):
            // no prior leaves or child directories means zero hardlinks or
            // descendant entries to prune.
            if !self.overflow_leaf_counts.is_empty() {
                self.overflow_leaf_counts.remove(&target_idx);
            }
            if !self.overflow_child_dir_counts.is_empty() {
                self.overflow_child_dir_counts.remove(&target_idx);
            }
            if !self.overflow_files.is_empty() {
                self.overflow_files.remove(&target_idx);
            }
            if !self.overflow_dirs.is_empty() {
                self.overflow_dirs.remove(&target_idx);
            }
            if !self.overflow_times.is_empty() {
                self.overflow_times.remove(&target_idx);
            }
            if !self.scanned_at_overrides.is_empty() {
                self.scanned_at_overrides.remove(&target_idx);
            }
        }

        let src_root = replacement.root();
        let src_node = replacement.node(src_root);
        {
            let dst = &mut self.dirs.as_mut_slice()[target_idx as usize];
            dst.first_child_dir = NO_DIR;
            dst.leaf_block = BlockLoc::EMPTY;
            dst.set_leaf_count_inline(0);
            dst.set_child_dir_count_inline(0);
            dst.set_flags(src_node.flags);
        }
        self.last_child_dir[target_idx as usize] = NO_DIR;
        self.set_dir_modified(target, src_node.modified);
        self.set_dir_status(target, src_node.status());
        self.set_dir_totals(
            target,
            src_node.allocated_bytes,
            src_node.apparent_bytes,
            src_node.files,
            src_node.dirs,
        );

        self.copy_subtree_contents(target, replacement, src_root);
    }

    fn copy_subtree_contents(
        &mut self,
        dst_root: NodeId,
        src: &Self,
        src_root: NodeId,
    ) {
        // Index source hardlinks and leaf file overrides by `src_dir_idx` once.
        let mut src_links: FxHashMap<u32, Vec<(u32, u64, u64)>> =
            FxHashMap::default();
        for link in &src.hardlinks {
            if !link.node.is_dir() {
                src_links.entry(link.node.dir_index()).or_default().push((
                    link.node.leaf_index(),
                    link.dev,
                    link.ino,
                ));
            }
        }
        let mut src_overrides: FxHashMap<u32, Vec<(u32, u64)>> =
            FxHashMap::default();
        for (&id, &count) in &src.leaf_file_overrides {
            if !id.is_dir() {
                src_overrides
                    .entry(id.dir_index())
                    .or_default()
                    .push((id.leaf_index(), count));
            }
        }

        let mut scratch = Vec::new();
        let mut stack: Vec<(NodeId, NodeId)> = vec![(src_root, dst_root)];
        while let Some((src_dir, dst_dir)) = stack.pop() {
            let src_dir_idx = src_dir.dir_index();
            let dst_dir_idx = dst_dir.dir_index();

            // Copy direct leaves as a packed block directly.
            let (_, leaf_count) = src.dir_and_leaf_counts(src_dir);
            if leaf_count > 0 {
                let mut raw_leaves = Vec::with_capacity(leaf_count as usize);
                for (_, an, name) in src.direct_leaves(src_dir) {
                    raw_leaves.push(RawLeaf {
                        name: name.to_owned(),
                        allocated_bytes: an.allocated_bytes,
                        apparent_bytes: an.apparent_bytes,
                        modified: an.modified,
                        flags: an.flags,
                        hardlink: None,
                    });
                }
                // Preserve multiple hardlinks per leaf if any.
                let mut extra_links = Vec::new();
                if let Some(links) = src_links.get(&src_dir_idx) {
                    for &(leaf_idx, dev, ino) in links {
                        if let Some(raw) = raw_leaves.get_mut(leaf_idx as usize)
                        {
                            if raw.hardlink.is_none() {
                                raw.hardlink = Some((dev, ino));
                            } else {
                                extra_links.push((leaf_idx, dev, ino));
                            }
                        }
                    }
                }
                self.commit_dir_leaves(dst_dir, &raw_leaves, 0, &mut scratch);
                for (leaf_idx, dev, ino) in extra_links {
                    self.push_hardlink(HardlinkEntry {
                        node: NodeId::leaf(dst_dir_idx, leaf_idx),
                        dev,
                        ino,
                    });
                }
                if let Some(overrides) = src_overrides.get(&src_dir_idx) {
                    for &(leaf_idx, count) in overrides {
                        if (leaf_idx as usize) < raw_leaves.len() {
                            self.leaf_file_overrides.insert(
                                NodeId::leaf(dst_dir_idx, leaf_idx),
                                count,
                            );
                        }
                    }
                }
            }

            // Copy direct child directories in order.
            let child_dirs: Vec<NodeId> = src.child_dirs(src_dir).collect();
            for src_kid in child_dirs {
                let kn = src.node(src_kid);
                let dst_kid = self.add_dir(
                    dst_dir,
                    src.name(src_kid),
                    kn.modified,
                    kn.flags,
                    kn.scanned_at,
                );
                self.set_dir_totals(
                    dst_kid,
                    kn.allocated_bytes,
                    kn.apparent_bytes,
                    kn.files,
                    kn.dirs,
                );
                stack.push((src_kid, dst_kid));
            }
        }
    }

    /// Extract the subtree rooted at `sub_root` into a standalone
    /// [`TreeArena`].
    #[must_use]
    pub fn extract_subtree(&self, sub_root: NodeId) -> Self {
        let sub_path = self.path_of(sub_root);
        let sub_name = self.name(sub_root);
        let mut out = Self::new(sub_path, sub_name);
        let src_node = self.node(sub_root);
        let out_root = out.root();
        out.set_dir_modified(out_root, src_node.modified);
        out.dirs.as_mut_slice()[0].set_flags(src_node.flags);
        out.set_dir_status(out_root, src_node.status());
        out.set_dir_totals(
            out_root,
            src_node.allocated_bytes,
            src_node.apparent_bytes,
            src_node.files,
            src_node.dirs,
        );
        if sub_root.is_dir() {
            out.copy_subtree_contents(out_root, self, sub_root);
        }
        out.finish_building();
        out
    }

    /// Extract the subtree rooted at `sub_root` into a standalone
    /// [`TreeArena`], reading through Stage 1 staged chunks if building is
    /// still active.
    #[must_use]
    pub fn extract_subtree_mut(&mut self, sub_root: NodeId) -> Self {
        let sub_path = self.path_of(sub_root);
        let sub_name = self.name(sub_root).to_owned();
        let mut out = Self::new(sub_path, &sub_name);
        let src_node = self.node(sub_root);
        let out_root = out.root();
        out.set_dir_modified(out_root, src_node.modified);
        out.dirs.as_mut_slice()[0].set_flags(src_node.flags);
        out.set_dir_status(out_root, src_node.status());
        out.set_dir_totals(
            out_root,
            src_node.allocated_bytes,
            src_node.apparent_bytes,
            src_node.files,
            src_node.dirs,
        );
        if !sub_root.is_dir() {
            out.finish_building();
            return out;
        }
        if !self.hardlinks.is_empty() && self.build_hardlinks_by_dir.is_none() {
            let mut by_dir: FxHashMap<u32, Vec<usize>> = FxHashMap::default();
            for (idx, link) in self.hardlinks.iter().enumerate() {
                #[cfg(test)]
                EXTRACT_HARDLINK_VISITS.set(EXTRACT_HARDLINK_VISITS.get() + 1);
                if !link.node.is_dir() {
                    by_dir.entry(link.node.dir_index()).or_default().push(idx);
                }
            }
            self.build_hardlinks_by_dir = Some(by_dir);
        }
        let mut src_overrides: FxHashMap<u32, Vec<(u32, u64)>> =
            FxHashMap::default();
        for (&id, &count) in &self.leaf_file_overrides {
            if !id.is_dir() {
                src_overrides
                    .entry(id.dir_index())
                    .or_default()
                    .push((id.leaf_index(), count));
            }
        }
        let mut scratch = Vec::new();
        let mut stack: Vec<(NodeId, NodeId)> = vec![(sub_root, out_root)];
        while let Some((src_dir, dst_dir)) = stack.pop() {
            let src_dir_idx = src_dir.dir_index();
            let dst_dir_idx = dst_dir.dir_index();
            let slot = self.dirs[src_dir_idx as usize];
            let leaf_count = self.dir_leaf_count(src_dir_idx, &slot);
            let mut raw_leaves = Vec::new();
            if leaf_count > 0 {
                let block = self.leaves.get(slot.leaf_block);
                let mut cursor = LeafCursor::new(block, leaf_count);
                while let Some((_, rec)) = cursor.next_leaf() {
                    raw_leaves.push(RawLeaf {
                        name: rec.name.as_str(&self.names).to_owned(),
                        allocated_bytes: rec.allocated_bytes,
                        apparent_bytes: rec.apparent_bytes,
                        modified: rec.modified,
                        flags: rec.flags,
                        hardlink: None,
                    });
                }
            }
            if let Some(pending) = self.pending_leaves.get(&src_dir_idx) {
                for p in pending {
                    raw_leaves.push(RawLeaf {
                        name: p.name.to_string(),
                        allocated_bytes: p.allocated_bytes,
                        apparent_bytes: p.apparent_bytes,
                        modified: p.modified,
                        flags: p.flags,
                        hardlink: None,
                    });
                }
            }
            if !raw_leaves.is_empty() {
                let mut extra_links = Vec::new();
                if let Some(hl_indices) = self
                    .build_hardlinks_by_dir
                    .as_ref()
                    .and_then(|m| m.get(&src_dir_idx))
                {
                    for &hl_i in hl_indices {
                        #[cfg(test)]
                        EXTRACT_HARDLINK_VISITS
                            .set(EXTRACT_HARDLINK_VISITS.get() + 1);
                        let link = self.hardlinks[hl_i];
                        let leaf_idx = link.node.leaf_index();
                        if let Some(raw) = raw_leaves.get_mut(leaf_idx as usize)
                        {
                            if raw.hardlink.is_none() {
                                raw.hardlink = Some((link.dev, link.ino));
                            } else {
                                extra_links
                                    .push((leaf_idx, link.dev, link.ino));
                            }
                        }
                    }
                }
                out.commit_dir_leaves(dst_dir, &raw_leaves, 0, &mut scratch);
                for (leaf_idx, dev, ino) in extra_links {
                    out.hardlinks.push(HardlinkEntry {
                        node: NodeId::leaf(dst_dir_idx, leaf_idx),
                        dev,
                        ino,
                    });
                }
                if let Some(overrides) = src_overrides.get(&src_dir_idx) {
                    for &(leaf_idx, count) in overrides {
                        if (leaf_idx as usize) < raw_leaves.len() {
                            out.leaf_file_overrides.insert(
                                NodeId::leaf(dst_dir_idx, leaf_idx),
                                count,
                            );
                        }
                    }
                }
            }
            let child_dirs: Vec<NodeId> = self.child_dirs(src_dir).collect();
            for src_kid in child_dirs {
                let kn = self.node(src_kid);
                let dst_kid = out.add_dir(
                    dst_dir,
                    self.name(src_kid),
                    kn.modified,
                    kn.flags,
                    kn.scanned_at,
                );
                out.set_dir_totals(
                    dst_kid,
                    kn.allocated_bytes,
                    kn.apparent_bytes,
                    kn.files,
                    kn.dirs,
                );
                stack.push((src_kid, dst_kid));
            }
        }
        out.finish_building();
        out
    }

    /// Count whether the subtree rooted at `dir_id` has at least `threshold`
    /// total entries (dirs + leaves) without reading leaf block payloads.
    pub(crate) fn subtree_has_at_least(
        &self,
        dir_id: NodeId,
        threshold: usize,
    ) -> bool {
        let mut count = 0usize;
        let mut stack = vec![dir_id];
        while let Some(id) = stack.pop() {
            if !id.is_dir() {
                continue;
            }
            let idx = id.dir_index();
            let slot = &self.dirs[idx as usize];
            let leaf_count = self.dir_leaf_count(idx, slot);
            let pending = self.pending_leaves.get(&idx).map_or(0, Vec::len);
            count = count
                .saturating_add(1)
                .saturating_add(leaf_count as usize)
                .saturating_add(pending);
            if count >= threshold {
                return true;
            }
            for kid in self.child_dirs(id) {
                stack.push(kid);
            }
        }
        false
    }

    /// Reconstruct the absolute path of `id` by walking parent pointers.
    pub fn path_of(&self, id: NodeId) -> PathBuf {
        let mut parts: Vec<&str> = Vec::new();
        if !id.is_dir() {
            parts.push(self.name(id));
        }
        let mut current = id.dir_index();
        while current != 0 && current != NO_DIR {
            parts.push(self.names.get_dir(self.dirs[current as usize].name));
            current = self.dirs[current as usize].parent;
        }
        let mut path = self.root_path.clone();
        for part in parts.into_iter().rev() {
            path.push(part);
        }
        path
    }

    /// Locate a descendant by relative path components from the arena root.
    pub fn find_relative<'a>(
        &self,
        components: impl IntoIterator<Item = &'a str>,
    ) -> Option<NodeId> {
        let mut current = self.root();
        for component in components {
            if !current.is_dir() {
                return None;
            }
            // Check child directories first (fast O(child_dirs)), then direct
            // leaves.
            if let Some(dir_id) = self
                .child_dirs(current)
                .find(|&cid| self.name(cid) == component)
            {
                current = dir_id;
                continue;
            }
            let found_leaf = self
                .direct_leaves(current)
                .find(|&(_, _, name)| name == component)
                .map(|(lid, _, _)| lid)?;
            current = found_leaf;
        }
        Some(current)
    }

    /// Derive every directory's `allocated_bytes`, `apparent_bytes`, `files`,
    /// `dirs`, and `modified` bottom-up from leaf entries, deduplicating
    /// hardlinks if requested, and optionally filtering hidden entries from
    /// totals when `include_hidden` is false.
    pub fn aggregate(&mut self, dedup_hardlinks: bool, include_hidden: bool) {
        self.finish_building();
        let n = self.dirs.len();
        if n == 0 {
            return;
        }

        // Precompute per-dir hidden ancestry when `include_hidden == false`
        // (strict BFS order guarantees parent < child).
        let dir_under_hidden: Vec<bool> = if !include_hidden
            && !self.hardlinks.is_empty()
        {
            let dirs = self.dirs.as_slice();
            let mut hidden = vec![false; n];
            for i in 1..n {
                let p = dirs[i].parent as usize;
                hidden[i] = dirs[i].flags().has(NodeFlags::HIDDEN) || hidden[p];
            }
            hidden
        } else {
            Vec::new()
        };

        // Mark duplicate hardlink leaves out-of-line in `deduped_links` so
        // packed leaf blocks stay immutable.
        self.deduped_links.clear();
        if dedup_hardlinks && !self.hardlinks.is_empty() {
            let mut seen = FxHashSet::with_capacity_and_hasher(
                self.hardlinks.len(),
                rustc_hash::FxBuildHasher,
            );
            for link in &self.hardlinks {
                if !include_hidden {
                    let dir_idx = link.node.dir_index() as usize;
                    if dir_under_hidden.get(dir_idx).copied().unwrap_or(false) {
                        continue;
                    }
                    if !link.node.is_dir() && self.node(link.node).hidden() {
                        continue;
                    }
                }
                if !seen.insert((link.dev, link.ino)) {
                    self.deduped_links.push(link.node);
                }
            }
            self.deduped_links.sort_unstable();
            self.deduped_links.dedup();
        }
        drop(dir_under_hidden);

        // Roll up bottom-up in 64K-dir reverse BFS chunks so peak temporary RAM
        // stays bounded at ~2 MiB regardless of tree size (instead of ~68 B/dir
        // across the whole arena). Every child index is strictly > parent index
        // in BFS order, so every child directory already has its final derived
        // totals stored in `self.dirs[child_idx]` before its parent is
        // processed.
        let agg_chunk: usize = 65_536;
        let mut chunk_leaves: Vec<(u64, u64, u64, i64)> =
            Vec::with_capacity(n.min(agg_chunk));
        let mut chunk_end = n;
        while chunk_end > 0 {
            let chunk_start = chunk_end.saturating_sub(agg_chunk);
            let chunk_len = chunk_end - chunk_start;
            {
                let dirs_slice = self.dirs.as_slice();
                let leaves_ref = &self.leaves;
                let deduped_ref = &self.deduped_links;
                let overflow_leaf_counts = &self.overflow_leaf_counts;
                let leaf_file_overrides = &self.leaf_file_overrides;
                let compute_dir_leaves =
                    |dir_idx: usize| -> (u64, u64, u64, i64) {
                        let slot = &dirs_slice[dir_idx];
                        let leaf_count = {
                            let inline = slot.leaf_count_inline();
                            if inline == DIR_COUNT_OVERFLOW {
                                overflow_leaf_counts
                                    .get(&(dir_idx as u32))
                                    .copied()
                                    .unwrap_or(DIR_COUNT_OVERFLOW)
                            } else {
                                inline
                            }
                        };
                        if leaf_count == 0 {
                            return (0, 0, 0, i64::MIN);
                        }
                        let block = leaves_ref.get(slot.leaf_block);
                        let hdr = BlockHeader::parse(block);
                        let check_hidden = !include_hidden
                            && (hdr.flags & BLOCK_HAS_HIDDEN != 0);
                        let check_dedup = !deduped_ref.is_empty()
                            && (hdr.flags & BLOCK_HAS_HARDLINKS != 0);
                        let mut alloc = 0u64;
                        let mut app = 0u64;
                        let mut files = 0u64;
                        let mut newest = i64::MIN;
                        let mut cursor = LeafCursor::new(block, leaf_count);
                        while let Some((leaf_idx, rec)) = cursor.next_leaf() {
                            if check_hidden && rec.hidden() {
                                continue;
                            }
                            let leaf_id =
                                NodeId::leaf(dir_idx as u32, leaf_idx);
                            let is_dup = check_dedup
                                && rec.has_hardlink()
                                && deduped_ref.binary_search(&leaf_id).is_ok();
                            if !is_dup {
                                alloc =
                                    alloc.saturating_add(rec.allocated_bytes);
                                app = app.saturating_add(rec.apparent_bytes);
                            }
                            let f = if !leaf_file_overrides.is_empty()
                                && let Some(&count) =
                                    leaf_file_overrides.get(&leaf_id)
                            {
                                count
                            } else {
                                u64::from(rec.kind() == NodeKind::File)
                            };
                            files = files.saturating_add(f);
                            if rec.modified > newest {
                                newest = rec.modified;
                            }
                        }
                        (alloc, app, files, newest)
                    };

                chunk_leaves.clear();
                if chunk_len >= 2048 {
                    (chunk_start..chunk_end)
                        .into_par_iter()
                        .map(compute_dir_leaves)
                        .collect_into_vec(&mut chunk_leaves);
                } else {
                    chunk_leaves.extend(
                        (chunk_start..chunk_end).map(compute_dir_leaves),
                    );
                }
            }

            for i in (chunk_start..chunk_end).rev() {
                let slot = self.dirs[i];
                let (mut alloc, mut app, mut files, leaf_mod) =
                    chunk_leaves[i - chunk_start];
                let mut dirs_cnt = 1u32;
                let mut newest =
                    self.dir_modified(i as u32, &slot).max(leaf_mod);
                let start = slot.first_child_dir as usize;
                let end =
                    start + self.dir_child_dir_count(i as u32, &slot) as usize;
                for child_idx in start..end {
                    let child = &self.dirs[child_idx];
                    if !include_hidden && child.flags().has(NodeFlags::HIDDEN) {
                        continue;
                    }
                    alloc = alloc.saturating_add(
                        child.allocated_bytes.decode(&self.overflow_bytes),
                    );
                    app = app.saturating_add(
                        child.apparent_bytes.decode(&self.overflow_bytes),
                    );
                    files = files.saturating_add(
                        self.dir_files(child_idx as u32, child),
                    );
                    dirs_cnt = dirs_cnt
                        .saturating_add(self.dir_dirs(child_idx as u32, child));
                    let child_mod = self.dir_modified(child_idx as u32, child);
                    if child_mod > newest {
                        newest = child_mod;
                    }
                }
                let dir_idx = i as u32;
                let alloc_cb = CompactBytes::replace(
                    slot.allocated_bytes,
                    alloc,
                    &mut self.overflow_bytes,
                );
                let app_cb = CompactBytes::replace(
                    slot.apparent_bytes,
                    app,
                    &mut self.overflow_bytes,
                );
                let mod_ct = if let Some(ct) = CompactTime::try_inline(newest) {
                    if !self.overflow_times.is_empty() {
                        self.overflow_times.remove(&dir_idx);
                    }
                    ct
                } else {
                    self.overflow_times.insert(dir_idx, newest);
                    CompactTime::from_raw(CompactTime::OVERFLOW)
                };
                {
                    let dst = &mut self.dirs.as_mut_slice()[i];
                    dst.allocated_bytes = alloc_cb;
                    dst.apparent_bytes = app_cb;
                    dst.modified = mod_ct;
                }
                self.set_dir_files_dirs(dir_idx, files, dirs_cnt);
            }
            chunk_end = chunk_start;
        }
        self.last_aggregate = Some((dedup_hardlinks, include_hidden));
        self.sorted_metric = None;
    }

    /// For each of `picked`, the bytes charged inside it that stay on disk
    /// when all of `picked` are removed, because the file has another name
    /// elsewhere in this tree.
    ///
    /// Only names this scan saw can be known: a link outside the scanned
    /// root is not, and a Windows listing does not say how many there are.
    pub fn bytes_held_by_links(
        &self,
        picked: &[NodeId],
        metric: Metric,
    ) -> Vec<u64> {
        const NONE: u32 = u32::MAX;
        let mut held = vec![0; picked.len()];
        if picked.is_empty() || self.hardlinks.is_empty() {
            return held;
        }

        let mut picked_dirs = vec![NONE; self.dirs.len()];
        let mut picked_leaves = FxHashMap::default();
        for (pick, id) in (0_u32..).zip(picked) {
            if id.is_dir() {
                picked_dirs[id.dir_index() as usize] = pick;
            } else {
                picked_leaves.insert(*id, pick);
            }
        }
        // A parent comes before its children (see `aggregate`), so one pass
        // hands every directory the outermost pick it goes with.
        for i in 1..self.dirs.len() {
            let outer = picked_dirs[self.dirs[i].parent as usize];
            if outer != NONE {
                picked_dirs[i] = outer;
            }
        }
        let pick_of = |id: NodeId| match picked_dirs[id.dir_index() as usize] {
            NONE => picked_leaves.get(&id).copied(),
            pick => Some(pick),
        };

        // The picked side first: a Windows scan records an identity for every
        // file, and what is marked is the smaller part to remember.
        let inside: FxHashSet<(u64, u64)> = self
            .hardlinks
            .iter()
            .filter(|link| pick_of(link.node).is_some())
            .map(|link| (link.dev, link.ino))
            .collect();
        let left_behind: FxHashSet<(u64, u64)> = self
            .hardlinks
            .iter()
            .map(|link| (link.node, (link.dev, link.ino)))
            .filter(|(node, id)| {
                inside.contains(id) && pick_of(*node).is_none()
            })
            .map(|(_, id)| id)
            .collect();
        for link in &self.hardlinks {
            if left_behind.contains(&(link.dev, link.ino))
                && let Some(pick) = pick_of(link.node)
                && self.is_counted(link.node)
            {
                let bytes = self.node(link.node).value(metric);
                let held = &mut held[pick as usize];
                *held = held.saturating_add(bytes);
            }
        }
        held
    }

    /// Whether the last [`Self::aggregate`] added this leaf to the totals
    /// above it, which it does not for a hidden one when those are left out.
    fn is_counted(&self, leaf: NodeId) -> bool {
        !matches!(self.last_aggregate, Some((_, false)))
            || std::iter::successors(Some(leaf), |id| self.node(*id).parent)
                .all(|id| id == self.root() || !self.node(id).hidden())
    }

    /// Sort every directory's subdirectories and direct leaves descending by
    /// `metric` (tie-break by name ascending for deterministic output).
    pub fn sort_children(&mut self, metric: Metric) {
        self.finish_building();
        if self.sorted_metric == Some(metric) {
            return;
        }
        let n = self.dirs.len();
        if n == 0 {
            self.sorted_metric = Some(metric);
            return;
        }

        // 1. Sort each directory's contiguous child-dir slice in place without
        //    materializing full-arena `dir_keys` or `ranges` arrays. Because
        //    `dirs` is in BFS order (`parent < start`), each child slice
        //    `start..start + count` is still at its original pre-sort indices
        //    when visited by its parent; we only keep `overflow_child_dir_counts`
        //    in sync on the fly for moved slices and lazily allocate
        //    `old_to_new` only if at least one slice actually reorders.
        let mut old_to_new: Option<Vec<u32>> = None;
        let mut keys_scratch: Vec<(u32, u64)> = Vec::new();
        let mut moved_slots: Vec<DirSlot> = Vec::new();
        let mut moved_child_over: Vec<(u32, u32)> = Vec::new();

        for parent_idx in 0..n {
            let parent_slot = self.dirs[parent_idx];
            let count = self
                .dir_child_dir_count(parent_idx as u32, &parent_slot)
                as usize;
            if count <= 1 {
                continue;
            }
            let start = parent_slot.first_child_dir as usize;
            keys_scratch.clear();
            for idx in start..start + count {
                let slot = &self.dirs[idx];
                let key = match metric {
                    Metric::Bytes => {
                        slot.allocated_bytes.decode(&self.overflow_bytes)
                    }
                    Metric::ApparentBytes => {
                        slot.apparent_bytes.decode(&self.overflow_bytes)
                    }
                    Metric::Files => self.dir_files(idx as u32, slot),
                };
                keys_scratch.push((idx as u32, key));
            }
            let dirs_slice = self.dirs.as_slice();
            let names = &self.names;
            keys_scratch.sort_unstable_by(|&(a, ka), &(b, kb)| {
                kb.cmp(&ka).then_with(|| {
                    let na = names.get_dir(dirs_slice[a as usize].name);
                    let nb = names.get_dir(dirs_slice[b as usize].name);
                    na.cmp(nb)
                })
            });
            let already_sorted = keys_scratch
                .iter()
                .enumerate()
                .all(|(off, &(old, _))| old as usize == start + off);
            if already_sorted {
                continue;
            }

            let map = old_to_new.get_or_insert_with(|| (0..n as u32).collect());
            moved_slots.clear();
            let track_child_over = !self.overflow_child_dir_counts.is_empty();
            if track_child_over {
                moved_child_over.clear();
            }
            for (off, &(old, _)) in keys_scratch.iter().enumerate() {
                let new_pos = (start + off) as u32;
                map[old as usize] = new_pos;
                let slot = self.dirs[old as usize];
                if track_child_over
                    && slot.child_dir_count_inline() == DIR_COUNT_OVERFLOW
                    && let Some(cnt) =
                        self.overflow_child_dir_counts.remove(&old)
                {
                    moved_child_over.push((new_pos, cnt));
                }
                moved_slots.push(slot);
            }
            self.dirs.as_mut_slice()[start..start + count]
                .copy_from_slice(&moved_slots);
            if track_child_over {
                for &(new_pos, cnt) in &moved_child_over {
                    self.overflow_child_dir_counts.insert(new_pos, cnt);
                }
            }
        }
        drop(keys_scratch);
        drop(moved_slots);
        drop(moved_child_over);

        if let Some(old_to_new) = old_to_new {
            let dirs_mut = self.dirs.as_mut_slice();
            for slot in dirs_mut.iter_mut().skip(1) {
                if slot.parent != NO_DIR {
                    slot.parent = old_to_new[slot.parent as usize];
                }
            }
            self.remap_side_tables(&old_to_new, false);
        }

        // 2. Sort packed leaf blocks that are not already marked sorted for
        //    `metric` (preserving hardlink/dedup leaf index mappings!).
        let needed_flag = metric_block_flag(metric);
        let mut links_by_dir: FxHashMap<u32, Vec<usize>> = FxHashMap::default();
        for (idx, link) in self.hardlinks.iter().enumerate() {
            if !link.node.is_dir() {
                links_by_dir
                    .entry(link.node.dir_index())
                    .or_default()
                    .push(idx);
            }
        }
        let mut overrides_by_dir: FxHashMap<u32, Vec<(u32, u64)>> =
            FxHashMap::default();
        for (&id, &count) in &self.leaf_file_overrides {
            if !id.is_dir() {
                overrides_by_dir
                    .entry(id.dir_index())
                    .or_default()
                    .push((id.leaf_index(), count));
            }
        }
        let mut scratch = Vec::new();

        for dir_idx in 0..n as u32 {
            let slot = self.dirs[dir_idx as usize];
            let leaf_count = self.dir_leaf_count(dir_idx, &slot);
            if leaf_count <= 1 {
                continue;
            }
            let block = self.leaves.get(slot.leaf_block);
            let hdr = BlockHeader::parse(block);
            let has_hardlinks = hdr.flags & BLOCK_HAS_HARDLINKS != 0;
            let has_file_overrides = overrides_by_dir.contains_key(&dir_idx);
            if hdr.flags & needed_flag != 0
                && !has_hardlinks
                && !has_file_overrides
            {
                continue;
            }
            // Copy block bytes so we can borrow names cleanly while re-encoding.
            let owned_block = block.to_vec();
            let mut items: Vec<(u32, LeafRecord<'_>, u64)> =
                Vec::with_capacity(leaf_count as usize);
            let mut cursor = LeafCursor::new(&owned_block, leaf_count);
            while let Some((leaf_idx, rec)) = cursor.next_leaf() {
                let leaf_id = NodeId::leaf(dir_idx, leaf_idx);
                let is_dup = rec.has_hardlink() && self.is_deduped(leaf_id);
                let val = match metric {
                    Metric::Bytes => {
                        if is_dup {
                            0
                        } else {
                            rec.allocated_bytes
                        }
                    }
                    Metric::ApparentBytes => {
                        if is_dup {
                            0
                        } else {
                            rec.apparent_bytes
                        }
                    }
                    Metric::Files => self.leaf_files(leaf_id, rec.kind()),
                };
                items.push((leaf_idx, rec, val));
            }
            let names = &self.names;
            items.sort_unstable_by(|a, b| {
                b.2.cmp(&a.2).then_with(|| {
                    a.1.name.as_str(names).cmp(b.1.name.as_str(names))
                })
            });
            let leaf_order_changed = items
                .iter()
                .enumerate()
                .any(|(new_i, &(old_i, _, _))| new_i as u32 != old_i);
            if !leaf_order_changed && (hdr.flags & needed_flag != 0) {
                continue;
            }
            let sorted_recs: Vec<LeafRecord<'_>> =
                items.iter().map(|&(_, rec, _)| rec).collect();
            let new_flags = if leaf_order_changed {
                needed_flag
            } else {
                hdr.flags | needed_flag
            };
            encode_block(&sorted_recs, new_flags, &mut scratch);
            let new_loc = self.leaves.replace(slot.leaf_block, &scratch);
            self.dirs.as_mut_slice()[dir_idx as usize].leaf_block = new_loc;

            if leaf_order_changed {
                let need_remap = links_by_dir.contains_key(&dir_idx)
                    || overrides_by_dir.contains_key(&dir_idx);
                if need_remap {
                    let mut leaf_remap = vec![0u32; leaf_count as usize];
                    for (new_i, &(old_i, _, _)) in items.iter().enumerate() {
                        leaf_remap[old_i as usize] = new_i as u32;
                    }
                    if let Some(hl_indices) = links_by_dir.get(&dir_idx) {
                        for &hl_i in hl_indices {
                            let old_leaf =
                                self.hardlinks[hl_i].node.leaf_index();
                            self.hardlinks[hl_i].node = NodeId::leaf(
                                dir_idx,
                                leaf_remap[old_leaf as usize],
                            );
                        }
                        if !self.deduped_links.is_empty() {
                            let start =
                                self.deduped_links.partition_point(|&id| {
                                    id < NodeId::leaf(dir_idx, 0)
                                });
                            let mut end = start;
                            while end < self.deduped_links.len()
                                && !self.deduped_links[end].is_dir()
                                && self.deduped_links[end].dir_index()
                                    == dir_idx
                            {
                                let old_leaf =
                                    self.deduped_links[end].leaf_index();
                                self.deduped_links[end] = NodeId::leaf(
                                    dir_idx,
                                    leaf_remap[old_leaf as usize],
                                );
                                end += 1;
                            }
                            if end > start {
                                self.deduped_links[start..end].sort_unstable();
                            }
                        }
                    }
                    if let Some(ov_list) = overrides_by_dir.get(&dir_idx) {
                        for &(old_leaf, _) in ov_list {
                            self.leaf_file_overrides
                                .remove(&NodeId::leaf(dir_idx, old_leaf));
                        }
                        for &(old_leaf, count) in ov_list {
                            self.leaf_file_overrides.insert(
                                NodeId::leaf(
                                    dir_idx,
                                    leaf_remap[old_leaf as usize],
                                ),
                                count,
                            );
                        }
                    }
                }
            }
        }
        self.sorted_metric = Some(metric);
    }

    /// Stamp every directory in the arena as `Fresh { scanned_at }` (used for
    /// freshly completed remote SSH scans whose streamed records carry no
    /// per-directory timestamps).
    pub fn stamp_all_fresh(&mut self, scanned_at: u64) {
        self.base_scanned_at = scanned_at;
        self.scanned_at_overrides.clear();
        let fresh_tag = SubtreeStatus::Fresh { scanned_at }.tag();
        for slot in self.dirs.as_mut_slice() {
            let mut flags = slot.flags();
            flags.set_status_tag(fresh_tag);
            flags.set(NodeFlags::SCANNED_AT_OVERRIDE, false);
            slot.set_flags(flags);
        }
    }

    /// Apply a status tag to every directory in the arena based on `now` and
    /// `ttl_secs`.
    pub fn refresh_statuses(&mut self, now: u64, ttl_secs: u64) {
        let n = self.dirs.len();
        for i in 0..n {
            let slot = &self.dirs[i];
            let ts = self.dir_scanned_at(i as u32, slot);
            let status = if ts == 0 {
                SubtreeStatus::Unscanned
            } else if now.saturating_sub(ts) <= ttl_secs {
                SubtreeStatus::Fresh { scanned_at: ts }
            } else {
                SubtreeStatus::Stale { scanned_at: ts }
            };
            let mut flags = slot.flags();
            flags.set_status_tag(status.tag());
            self.dirs.as_mut_slice()[i].set_flags(flags);
        }
    }

    /// Count how many total nodes (dirs + leaves) live at or beneath every
    /// directory in the arena (indexed by `dir_index`).
    #[cfg(feature = "cache-db")]
    pub(crate) fn dir_subtree_counts(&self) -> Vec<u32> {
        let n = self.dirs.len();
        let mut counts = vec![0u32; n];
        if self.is_finalized() {
            for i in (0..n).rev() {
                let slot = &self.dirs[i];
                let leaf_count = self.dir_leaf_count(i as u32, slot);
                let child_dir_count = self.dir_child_dir_count(i as u32, slot);
                let mut total = 1u32.saturating_add(leaf_count);
                let start = slot.first_child_dir as usize;
                let end = start + child_dir_count as usize;
                for &count in &counts[start..end] {
                    total = total.saturating_add(count);
                }
                counts[i] = total;
            }
        } else {
            let mut order = Vec::with_capacity(n);
            let mut stack = vec![0u32];
            while let Some(d) = stack.pop() {
                order.push(d);
                for kid in self.child_dirs(NodeId::dir(d)) {
                    stack.push(kid.dir_index());
                }
            }
            for &d in order.iter().rev() {
                let slot = &self.dirs[d as usize];
                let leaf_count = self.dir_leaf_count(d, slot);
                let pending =
                    self.pending_leaves.get(&d).map_or(0, |v| v.len() as u32);
                let mut total =
                    1u32.saturating_add(leaf_count).saturating_add(pending);
                for kid in self.child_dirs(NodeId::dir(d)) {
                    total =
                        total.saturating_add(counts[kid.dir_index() as usize]);
                }
                counts[d as usize] = total;
            }
        }
        counts
    }

    /// Direct leaf bytes inside `id` (or this file's own bytes).
    pub fn own_bytes(&self, id: NodeId, apparent: bool) -> u64 {
        let node = self.node(id);
        if !node.is_dir() {
            return if apparent {
                node.effective_apparent_bytes()
            } else {
                node.effective_allocated_bytes()
            };
        }
        self.direct_leaves(id).fold(0u64, |sum, (_, leaf, _)| {
            let val = if apparent {
                leaf.effective_apparent_bytes()
            } else {
                leaf.effective_allocated_bytes()
            };
            sum.saturating_add(val)
        })
    }

    /// Direct leaf bytes inside `id`, optionally excluding hidden leaves.
    pub fn own_bytes_filtered(
        &self,
        id: NodeId,
        apparent: bool,
        include_hidden: bool,
    ) -> u64 {
        let node = self.node(id);
        if !node.is_dir() {
            return if apparent {
                node.effective_apparent_bytes()
            } else {
                node.effective_allocated_bytes()
            };
        }
        self.direct_leaves(id)
            .filter(|(_, leaf, _)| include_hidden || !leaf.hidden())
            .fold(0u64, |sum, (_, leaf, _)| {
                let val = if apparent {
                    leaf.effective_apparent_bytes()
                } else {
                    leaf.effective_allocated_bytes()
                };
                sum.saturating_add(val)
            })
    }

    /// Direct leaf file count inside `id` (or this leaf's own file count).
    pub fn own_files_filtered(&self, id: NodeId, include_hidden: bool) -> u64 {
        let node = self.node(id);
        if !node.is_dir() {
            return node.files;
        }
        self.direct_leaves(id)
            .filter(|(_, leaf, _)| include_hidden || !leaf.hidden())
            .map(|(_, leaf, _)| leaf.files)
            .sum()
    }
}

#[inline]
const fn metric_block_flag(metric: Metric) -> u8 {
    match metric {
        Metric::Bytes => BLOCK_SORTED_ALLOC,
        Metric::ApparentBytes => BLOCK_SORTED_APPARENT,
        Metric::Files => BLOCK_SORTED_FILES,
    }
}

#[inline]
fn compare_metric(
    a_val: u64,
    a_name: &str,
    b_val: u64,
    b_name: &str,
) -> Ordering {
    b_val.cmp(&a_val).then_with(|| a_name.cmp(b_name))
}

#[inline]
fn clip_name(name: &str) -> &str {
    if name.len() <= MAX_NAME_BYTES {
        return name;
    }
    let mut end = MAX_NAME_BYTES;
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    &name[..end]
}

/// Iterator over direct child directory [`NodeId`]s.
#[derive(Clone, Debug)]
pub struct ChildDirsIter<'a> {
    mode: ChildDirsMode<'a>,
}

#[derive(Clone, Debug)]
enum ChildDirsMode<'a> {
    Slice { cur: u32, end: u32 },
    Linked { next_sibling: &'a [u32], cur: u32 },
}

impl ChildDirsIter<'_> {
    const fn empty() -> Self {
        Self {
            mode: ChildDirsMode::Slice { cur: 0, end: 0 },
        }
    }
}

impl Iterator for ChildDirsIter<'_> {
    type Item = NodeId;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        match &mut self.mode {
            ChildDirsMode::Slice { cur, end } => {
                if *cur >= *end {
                    return None;
                }
                let id = NodeId::dir(*cur);
                *cur += 1;
                Some(id)
            }
            ChildDirsMode::Linked { next_sibling, cur } => {
                if *cur == NO_DIR {
                    return None;
                }
                let id = NodeId::dir(*cur);
                *cur = next_sibling[*cur as usize];
                Some(id)
            }
        }
    }
}

/// Sequential zero-allocation iterator over a directory's direct leaves.
#[derive(Clone, Debug)]
pub struct DirectLeavesIter<'a> {
    arena: &'a TreeArena,
    dir_idx: u32,
    cursor: LeafCursor<'a>,
    packed_count: u32,
    pending: &'a [PendingLeaf],
    pending_pos: usize,
}

impl<'a> DirectLeavesIter<'a> {
    fn empty(arena: &'a TreeArena) -> Self {
        Self {
            arena,
            dir_idx: 0,
            cursor: LeafCursor::new(&[], 0),
            packed_count: 0,
            pending: &[],
            pending_pos: 0,
        }
    }
}

impl<'a> Iterator for DirectLeavesIter<'a> {
    type Item = (NodeId, ArenaNode, &'a str);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if let Some((leaf_idx, rec)) = self.cursor.next_leaf() {
            let id = NodeId::leaf(self.dir_idx, leaf_idx);
            let node = self.arena.leaf_record_to_arena_node(
                self.dir_idx,
                leaf_idx,
                rec,
            );
            let name = rec.name.as_str(&self.arena.names);
            return Some((id, node, name));
        }
        if self.pending_pos < self.pending.len() {
            let p = &self.pending[self.pending_pos];
            let leaf_idx = self.packed_count + self.pending_pos as u32;
            self.pending_pos += 1;
            let id = NodeId::leaf(self.dir_idx, leaf_idx);
            let mut flags = p.flags;
            if self.arena.is_deduped(id) {
                flags.set(NodeFlags::DEDUPED_LINK, true);
            }
            let node = ArenaNode {
                parent: Some(NodeId::dir(self.dir_idx)),
                allocated_bytes: p.allocated_bytes,
                apparent_bytes: p.apparent_bytes,
                files: self.arena.leaf_files(id, flags.kind()),
                dirs: 0,
                flags,
                modified: p.modified,
                scanned_at: 0,
            };
            return Some((id, node, &p.name));
        }
        None
    }
}

/// Zero-allocation iterator over a directory's direct children yielding
/// decoded `(NodeId, ArenaNode, &str)` entries. Performs a 2-way merge when
/// sorted, decoding each packed leaf once sequentially.
#[derive(Clone, Debug)]
pub struct ChildEntriesIter<'a> {
    arena: &'a TreeArena,
    dir_idx: u32,
    dirs: ChildDirsIter<'a>,
    leaves: LeafCursor<'a>,
    packed_leaf_count: u32,
    pending: &'a [PendingLeaf],
    pending_idx: usize,
    merge_metric: Option<Metric>,
    peek_dir: Option<(NodeId, ArenaNode, u64, &'a str)>,
    peek_leaf: Option<(NodeId, ArenaNode, u64, &'a str)>,
}

impl<'a> ChildEntriesIter<'a> {
    fn empty(arena: &'a TreeArena) -> Self {
        Self {
            arena,
            dir_idx: 0,
            dirs: ChildDirsIter::empty(),
            leaves: LeafCursor::new(&[], 0),
            packed_leaf_count: 0,
            pending: &[],
            pending_idx: 0,
            merge_metric: None,
            peek_dir: None,
            peek_leaf: None,
        }
    }

    fn new(
        arena: &'a TreeArena,
        dir_idx: u32,
        mut dirs: ChildDirsIter<'a>,
        mut leaves: LeafCursor<'a>,
        packed_leaf_count: u32,
        pending: &'a [PendingLeaf],
        merge_metric: Option<Metric>,
    ) -> Self {
        let (peek_dir, peek_leaf) = if let Some(metric) = merge_metric {
            let pd = dirs.next().map(|id| {
                let n = arena.node(id);
                (id, n, n.value(metric), arena.name(id))
            });
            let pl = leaves.next_leaf().map(|(leaf_idx, rec)| {
                let id = NodeId::leaf(dir_idx, leaf_idx);
                let n = arena.leaf_record_to_arena_node(dir_idx, leaf_idx, rec);
                (id, n, n.value(metric), rec.name.as_str(&arena.names))
            });
            (pd, pl)
        } else {
            (None, None)
        };
        Self {
            arena,
            dir_idx,
            dirs,
            leaves,
            packed_leaf_count,
            pending,
            pending_idx: 0,
            merge_metric,
            peek_dir,
            peek_leaf,
        }
    }
}

impl<'a> Iterator for ChildEntriesIter<'a> {
    type Item = (NodeId, ArenaNode, &'a str);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if let Some(metric) = self.merge_metric {
            match (self.peek_dir, self.peek_leaf) {
                (
                    Some((d_id, d_node, d_val, d_name)),
                    Some((l_id, l_node, l_val, l_name)),
                ) => {
                    if compare_metric(d_val, d_name, l_val, l_name)
                        == Ordering::Greater
                    {
                        self.peek_leaf =
                            self.leaves.next_leaf().map(|(leaf_idx, rec)| {
                                let id = NodeId::leaf(self.dir_idx, leaf_idx);
                                let n = self.arena.leaf_record_to_arena_node(
                                    self.dir_idx,
                                    leaf_idx,
                                    rec,
                                );
                                (
                                    id,
                                    n,
                                    n.value(metric),
                                    rec.name.as_str(&self.arena.names),
                                )
                            });
                        Some((l_id, l_node, l_name))
                    } else {
                        self.peek_dir = self.dirs.next().map(|id| {
                            let n = self.arena.node(id);
                            (id, n, n.value(metric), self.arena.name(id))
                        });
                        Some((d_id, d_node, d_name))
                    }
                }
                (Some((d_id, d_node, _, d_name)), None) => {
                    self.peek_dir = self.dirs.next().map(|id| {
                        let n = self.arena.node(id);
                        (id, n, n.value(metric), self.arena.name(id))
                    });
                    Some((d_id, d_node, d_name))
                }
                (None, Some((l_id, l_node, _, l_name))) => {
                    self.peek_leaf =
                        self.leaves.next_leaf().map(|(leaf_idx, rec)| {
                            let id = NodeId::leaf(self.dir_idx, leaf_idx);
                            let n = self.arena.leaf_record_to_arena_node(
                                self.dir_idx,
                                leaf_idx,
                                rec,
                            );
                            (
                                id,
                                n,
                                n.value(metric),
                                rec.name.as_str(&self.arena.names),
                            )
                        });
                    Some((l_id, l_node, l_name))
                }
                (None, None) => None,
            }
        } else if let Some(d_id) = self.dirs.next() {
            Some((d_id, self.arena.node(d_id), self.arena.name(d_id)))
        } else if let Some((leaf_idx, rec)) = self.leaves.next_leaf() {
            let id = NodeId::leaf(self.dir_idx, leaf_idx);
            let node = self.arena.leaf_record_to_arena_node(
                self.dir_idx,
                leaf_idx,
                rec,
            );
            let name = rec.name.as_str(&self.arena.names);
            Some((id, node, name))
        } else if self.pending_idx < self.pending.len() {
            let p = &self.pending[self.pending_idx];
            let leaf_idx = self.packed_leaf_count + self.pending_idx as u32;
            self.pending_idx += 1;
            let id = NodeId::leaf(self.dir_idx, leaf_idx);
            let mut flags = p.flags;
            if self.arena.is_deduped(id) {
                flags.set(NodeFlags::DEDUPED_LINK, true);
            }
            let node = ArenaNode {
                parent: Some(NodeId::dir(self.dir_idx)),
                allocated_bytes: p.allocated_bytes,
                apparent_bytes: p.apparent_bytes,
                files: self.arena.leaf_files(id, flags.kind()),
                dirs: 0,
                flags,
                modified: p.modified,
                scanned_at: 0,
            };
            Some((id, node, &p.name))
        } else {
            None
        }
    }
}

/// Zero-allocation iterator over a directory's direct children (subdirectories
/// and direct leaves). Performs a 2-way merge when sorted.
#[derive(Clone, Debug)]
pub struct ChildrenIter<'a> {
    inner: ChildEntriesIter<'a>,
}

impl Iterator for ChildrenIter<'_> {
    type Item = NodeId;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        self.inner.next().map(|(id, _, _)| id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dir_slot_stays_compact() {
        assert_eq!(size_of::<DirSlot>(), 36);
        assert_eq!(align_of::<DirSlot>(), 4);
    }

    #[test]
    fn packed_dir_counts_overflow_roundtrip_and_sort() {
        let mut arena = TreeArena::new(PathBuf::from("/root"), "root");
        let root = arena.root();
        // Exercise `child_dir_count >= DIR_COUNT_OVERFLOW` (4095) and
        // `leaf_count >= DIR_COUNT_OVERFLOW` (4095) plus `files >= u16::MAX`
        // via synthetic totals and real directories/leaves.
        let big_parent = arena.add_dir(
            root,
            "big_parent",
            10,
            NodeFlags::new(NodeKind::Directory),
            100,
        );
        let tiny_sibling = arena.add_dir(
            root,
            "tiny_sibling",
            10,
            NodeFlags::new(NodeKind::Directory),
            100,
        );
        let total_sub_dirs = DIR_COUNT_OVERFLOW + 5;
        for i in 0..total_sub_dirs {
            let sub = arena.add_dir(
                big_parent,
                &format!("d{i:04}"),
                10,
                NodeFlags::new(NodeKind::Directory),
                100,
            );
            arena.add_child(
                sub,
                "f",
                NodeKind::File,
                4096,
                100,
                10,
                NodeFlags::new(NodeKind::File),
            );
        }
        // Make `tiny_sibling` larger so `sort_children` swaps `big_parent`
        // (which has an overflow child_dir_count!) to a new index.
        let total_leaves = DIR_COUNT_OVERFLOW + 12;
        let raw_leaves: Vec<RawLeaf> = (0..total_leaves)
            .map(|i| RawLeaf {
                name: format!("l{i:04}"),
                allocated_bytes: 8192,
                apparent_bytes: 5000,
                modified: 20,
                flags: NodeFlags::new(NodeKind::File),
                hardlink: None,
            })
            .collect();
        let mut scratch = Vec::new();
        arena.commit_dir_leaves(tiny_sibling, &raw_leaves, 0, &mut scratch);

        arena.aggregate(true, true);
        arena.sort_children(Metric::Bytes);

        // `tiny_sibling` (8192 * 4107) sorts ahead of `big_parent` (4096 * 4100).
        let kids: Vec<NodeId> = arena.child_dirs(arena.root()).collect();
        assert_eq!(kids.len(), 2);
        assert_eq!(arena.name(kids[0]), "tiny_sibling");
        assert_eq!(arena.name(kids[1]), "big_parent");
        assert_eq!(arena.dir_and_leaf_counts(kids[0]), (0, total_leaves));
        assert_eq!(arena.dir_and_leaf_counts(kids[1]), (total_sub_dirs, 0));
        assert_eq!(arena.child_dirs(kids[1]).count(), total_sub_dirs as usize);
        assert_eq!(arena.direct_leaves(kids[0]).count(), total_leaves as usize);

        // Verify `u16::MAX` overflow for `files` and `dirs` via `set_dir_totals`.
        arena.set_dir_totals(kids[0], 100, 200, 100_000, 70_000);
        let n0 = arena.node(kids[0]);
        assert_eq!(n0.files, 100_000);
        assert_eq!(n0.dirs, 70_000);
        // Shrinking back below u16::MAX clears overflow cleanly.
        arena.set_dir_totals(kids[0], 100, 200, 42, 7);
        let n0 = arena.node(kids[0]);
        assert_eq!(n0.files, 42);
        assert_eq!(n0.dirs, 7);
    }

    #[test]
    fn aggregate_and_dedup_hardlinks_across_grafted_subtrees() {
        let mut sub = TreeArena::new(PathBuf::from("/root/sub"), "sub");
        let f1 = sub.add_child(
            sub.root(),
            "shared.bin",
            NodeKind::File,
            4096,
            100,
            10,
            NodeFlags::new(NodeKind::File),
        );
        sub.record_hardlink(f1, 1, 999);
        sub.aggregate(true, true);
        assert_eq!(sub.node(sub.root()).allocated_bytes, 4096);

        let mut root = TreeArena::new(PathBuf::from("/root"), "root");
        let f2 = root.add_child(
            root.root(),
            "alias.bin",
            NodeKind::File,
            4096,
            100,
            20,
            NodeFlags::new(NodeKind::File),
        );
        root.record_hardlink(f2, 1, 999);
        root.graft_subtree(root.root(), &sub, None);

        root.aggregate(true, true);
        assert_eq!(root.node(root.root()).allocated_bytes, 4096);
        assert_eq!(root.node(root.root()).apparent_bytes, 100);
        assert_eq!(root.node(root.root()).files, 2);
        assert_eq!(root.node(root.root()).dirs, 2);
    }

    /// Three files with a name under each of `project` and `store`: `a`, `b`
    /// (in a hidden directory of `project`) and `z` (hidden there itself).
    /// `c` and `d` are both names of a file of `project`; `own` has one name,
    /// and so has `other`, on another device under the inode number of `a`.
    /// The name recorded first is the one charged: `project`'s.
    fn linked_tree() -> TreeArena {
        let mut arena = TreeArena::new(PathBuf::from("/r"), "r");
        let mut dir = |parent: Option<NodeId>, name: &str| {
            let mut flags = NodeFlags::new(NodeKind::Directory);
            flags.set(NodeFlags::HIDDEN, name.starts_with('.'));
            let parent = parent.unwrap_or_else(|| arena.root());
            arena.add_child(parent, name, NodeKind::Directory, 0, 0, 0, flags)
        };
        let project = dir(None, "project");
        let store = dir(None, "store");
        let hidden = dir(Some(project), ".hidden");
        let inner = dir(Some(hidden), "inner");
        let deep = dir(Some(store), "deep");
        for (parent, name, bytes, identity) in [
            (project, "a", 100, Some((1, 1))),
            (project, "c", 4000, Some((1, 3))),
            (project, "d", 4000, Some((1, 3))),
            (project, ".z", 600, Some((1, 4))),
            (inner, "b", 20, Some((1, 2))),
            (store, "a", 100, Some((1, 1))),
            (store, "z", 600, Some((1, 4))),
            (store, "own", 3, None),
            (store, "other", 8, Some((2, 1))),
            (deep, "b", 20, Some((1, 2))),
        ] {
            let mut flags = NodeFlags::new(NodeKind::File);
            flags.set(NodeFlags::HIDDEN, name.starts_with('.'));
            let leaf = arena.add_child(
                parent,
                name,
                NodeKind::File,
                bytes,
                bytes / 2,
                0,
                flags,
            );
            if let Some((dev, ino)) = identity {
                arena.record_hardlink(leaf, dev, ino);
            }
        }
        arena
    }

    fn at(arena: &TreeArena, path: &[&str]) -> NodeId {
        path.iter().fold(arena.root(), |node, name| {
            arena
                .children(node)
                .find(|child| arena.name(*child) == *name)
                .expect("a child of that name")
        })
    }

    #[test]
    fn links_hold_bytes_until_every_name_is_picked() {
        let mut arena = linked_tree();
        arena.aggregate(true, true);
        arena.sort_children(Metric::Bytes);
        // What comes back when `picked` go: allocated, then apparent.
        let frees = |picked: &[&[&str]]| {
            let picked: Vec<_> =
                picked.iter().map(|path| at(&arena, path)).collect();
            [Metric::Bytes, Metric::ApparentBytes].map(|metric| {
                let held = arena.bytes_held_by_links(&picked, metric);
                assert_eq!(held.len(), picked.len());
                let charged =
                    picked.iter().map(|id| arena.node(*id).value(metric));
                charged.sum::<u64>() - held.iter().sum::<u64>()
            })
        };

        // Whichever name is charged, neither pays while the other stays.
        assert_eq!(frees(&[&["store"]]), [11, 5]);
        assert_eq!(frees(&[&["store", "a"]]), [0, 0]);
        assert_eq!(frees(&[&["project", "a"]]), [0, 0]);
        // Both names of `c` are inside `project`, so it pays there.
        assert_eq!(frees(&[&["project"]]), [4000, 2000]);
        assert_eq!(frees(&[&["project", "c"]]), [0, 0]);
        // Every name of a file, wherever it is, pays once.
        assert_eq!(frees(&[&["store", "a"], &["project", "a"]]), [100, 50]);
        assert_eq!(
            frees(&[&["project", "c"], &["project", "d"]]),
            [4000, 2000]
        );
        assert_eq!(frees(&[&["store"], &["project"]]), [4731, 2365]);

        // A pick inside another goes with it, in either order.
        let outer = at(&arena, &["project"]);
        for inner in [&["project", ".hidden"], &["project", "a"]] {
            let inner = at(&arena, inner);
            assert_eq!(
                arena.bytes_held_by_links(&[outer, inner], Metric::Bytes),
                [720, 0]
            );
            assert_eq!(
                arena.bytes_held_by_links(&[inner, outer], Metric::Bytes),
                [0, 720]
            );
        }
        assert!(arena.bytes_held_by_links(&[], Metric::Bytes).is_empty());
    }

    #[test]
    fn links_hold_only_bytes_the_totals_counted() {
        let mut arena = linked_tree();
        // Hidden entries left out: `project`'s `b` and `z` are in no total,
        // so nothing may be taken off for them, but they still hold
        // `store`'s.
        arena.aggregate(true, false);
        let project = at(&arena, &["project"]);
        let store = at(&arena, &["store"]);
        let both = arena.node(project).allocated_bytes
            + arena.node(store).allocated_bytes;
        assert_eq!(both, 4731);
        let held = arena.bytes_held_by_links(&[project], Metric::Bytes)[0];
        assert_eq!(arena.node(project).allocated_bytes - held, 4000);
        let held = arena.bytes_held_by_links(&[store], Metric::Bytes)[0];
        assert_eq!(arena.node(store).allocated_bytes - held, 11);

        // Every name charged in full: each is held while the other stays.
        arena.aggregate(false, true);
        for name in ["store", "project"] {
            let pick = at(&arena, &[name, "a"]);
            assert_eq!(
                arena.bytes_held_by_links(&[pick], Metric::Bytes),
                [100]
            );
        }
    }

    #[test]
    fn extract_and_path_reconstruction_work() {
        let mut arena = TreeArena::new(PathBuf::from("/home/tobi"), "tobi");
        let src = arena.add_child(
            arena.root(),
            "src",
            NodeKind::Directory,
            0,
            0,
            0,
            NodeFlags::new(NodeKind::Directory),
        );
        let file = arena.add_child(
            src,
            "main.rs",
            NodeKind::File,
            4096,
            250,
            123,
            NodeFlags::new(NodeKind::File),
        );
        assert_eq!(
            arena.path_of(file),
            PathBuf::from("/home/tobi/src/main.rs")
        );

        let extracted = arena.extract_subtree(src);
        assert_eq!(extracted.root_path(), Path::new("/home/tobi/src"));
        let found = extracted.find_relative(["main.rs"]).expect("found");
        assert_eq!(extracted.node(found).apparent_bytes, 250);
    }

    #[test]
    fn merged_child_at_matches_iter_across_dirs_and_many_leaves() {
        let mut arena = TreeArena::new(PathBuf::from("/demo"), "demo");
        let root = arena.root();
        for d in 0..8 {
            let sub = arena.add_child(
                root,
                &format!("dir_{d:02}"),
                NodeKind::Directory,
                0,
                0,
                0,
                NodeFlags::new(NodeKind::Directory),
            );
            arena.add_child(
                sub,
                "inner.bin",
                NodeKind::File,
                (d + 1) * 4096 * 10,
                (d + 1) * 1000,
                100,
                NodeFlags::new(NodeKind::File),
            );
        }
        for f in 0..600 {
            arena.add_child(
                root,
                &format!("file_{f:04}.dat"),
                NodeKind::File,
                (f % 100) * 4096,
                (f % 100) * 100,
                100 + f.cast_signed(),
                NodeFlags::new(NodeKind::File),
            );
        }
        arena.aggregate(true, true);
        for metric in [Metric::Bytes, Metric::ApparentBytes, Metric::Files] {
            arena.sort_children(metric);
            let all: Vec<NodeId> = arena.children(root).collect();
            assert_eq!(all.len(), 608);
            for (i, &expected) in all.iter().enumerate() {
                assert_eq!(
                    arena.child_at(root, i),
                    Some(expected),
                    "mismatch at index {i} for {metric:?}"
                );
            }
            assert_eq!(arena.child_at(root, 608), None);
        }
    }

    #[test]
    fn replace_node_contents_resets_child_dir_count_and_cleans_side_tables() {
        let mut arena = TreeArena::new(PathBuf::from("/root"), "root");
        let root = arena.root();
        let target = arena.add_dir(
            root,
            "target",
            100,
            NodeFlags::new(NodeKind::Directory),
            1000,
        );
        // Populate `target` with 2 old child dirs, an overflow timestamp, and a
        // custom scanned_at override.
        let old_a = arena.add_dir(
            target,
            "old_a",
            -500,
            NodeFlags::new(NodeKind::Directory),
            1234,
        );
        let _old_b = arena.add_dir(
            target,
            "old_b",
            -600,
            NodeFlags::new(NodeKind::Directory),
            1235,
        );
        arena.add_child(
            old_a,
            "stale.bin",
            NodeKind::File,
            4096,
            100,
            100,
            NodeFlags::new(NodeKind::File),
        );
        arena.set_dir_modified(target, -42);
        arena.set_dir_status(target, SubtreeStatus::Fresh { scanned_at: 9999 });
        assert_eq!(arena.child_count(target), 2);

        // Build replacement with only 1 child dir and normal timestamp/status.
        let mut repl = TreeArena::new(PathBuf::from("/root/target"), "target");
        let repl_root = repl.root();
        repl.set_dir_modified(repl_root, 500);
        repl.set_dir_status(repl_root, SubtreeStatus::Unscanned);
        let new_a = repl.add_dir(
            repl_root,
            "new_a",
            500,
            NodeFlags::new(NodeKind::Directory),
            0,
        );
        repl.add_child(
            new_a,
            "fresh.bin",
            NodeKind::File,
            8192,
            200,
            500,
            NodeFlags::new(NodeKind::File),
        );
        repl.finish_building();
        repl.aggregate(true, true);

        arena.replace_node_contents(target, &repl);
        // Immediately after replacement (before finish_building), child_count
        // and dir_and_leaf_counts must reflect ONLY the 1 new child dir!
        assert_eq!(arena.dir_and_leaf_counts(target), (1, 0));
        assert_eq!(arena.child_count(target), 1);
        let kids: Vec<&str> =
            arena.children(target).map(|id| arena.name(id)).collect();
        assert_eq!(kids, vec!["new_a"]);
        assert_eq!(arena.node(target).modified, 500);
        assert_eq!(arena.node(target).status(), SubtreeStatus::Unscanned);

        arena.finish_building();
        arena.aggregate(true, true);
        assert_eq!(arena.dir_count(), 3); // root, target, new_a
        assert_eq!(arena.leaf_count(), 1);
        assert_eq!(arena.node(arena.root()).allocated_bytes, 8192);
        assert!(arena.overflow_times.is_empty());
        assert!(arena.scanned_at_overrides.is_empty());
    }

    #[test]
    fn scaling_replace_node_contents_on_empty_stubs_stays_linear() {
        let measure = |n: usize| -> usize {
            let mut root_arena = TreeArena::new(PathBuf::from("/root"), "root");
            let root = root_arena.root();
            let mut stubs = Vec::with_capacity(n);
            for i in 0..n {
                stubs.push(root_arena.add_dir(
                    root,
                    &format!("shard_{i:04}"),
                    100,
                    NodeFlags::new(NodeKind::Directory),
                    100,
                ));
            }
            let mut shards = Vec::with_capacity(n);
            for i in 0..n {
                let mut s = TreeArena::new(
                    PathBuf::from(format!("/root/shard_{i:04}")),
                    &format!("shard_{i:04}"),
                );
                let sroot = s.root();
                let mut scratch = Vec::new();
                s.commit_dir_leaves(
                    sroot,
                    &[RawLeaf {
                        name: "hl.bin".into(),
                        allocated_bytes: 4096,
                        apparent_bytes: 100,
                        modified: 100,
                        flags: NodeFlags::new(NodeKind::File),
                        hardlink: Some((1, (i + 1) as u64)),
                    }],
                    0,
                    &mut scratch,
                );
                s.finish_building();
                shards.push(s);
            }
            REPLACE_HARDLINK_VISITS.set(0);
            for (stub, shard) in stubs.into_iter().zip(&shards) {
                root_arena.replace_node_contents(stub, shard);
            }
            let visits = REPLACE_HARDLINK_VISITS.get();
            root_arena.finish_building();
            root_arena.aggregate(true, true);
            assert_eq!(root_arena.hardlinks().len(), n);
            assert_eq!(root_arena.node(root_arena.root()).files, n as u64);
            visits
        };
        let v1 = measure(100);
        let v2 = measure(200);
        let v4 = measure(400);
        assert!(
            v4 <= 400,
            "splicing into empty stubs must not scan existing hardlinks quadratically: n=100->{v1}, n=200->{v2}, n=400->{v4}"
        );
    }

    #[test]
    fn scaling_extract_subtree_mut_checkpoints_stay_linear() {
        let measure = |n: usize| -> usize {
            let mut arena = TreeArena::new(PathBuf::from("/root"), "root");
            let root = arena.root();
            let mut scratch = Vec::new();
            EXTRACT_HARDLINK_VISITS.set(0);
            for i in 0..n {
                let dir = arena.add_dir(
                    root,
                    &format!("d_{i:04}"),
                    100,
                    NodeFlags::new(NodeKind::Directory),
                    100,
                );
                arena.commit_dir_leaves(
                    dir,
                    &[RawLeaf {
                        name: "hl.bin".into(),
                        allocated_bytes: 4096,
                        apparent_bytes: 100,
                        modified: 100,
                        flags: NodeFlags::new(NodeKind::File),
                        hardlink: Some((1, (i + 1) as u64)),
                    }],
                    0,
                    &mut scratch,
                );
                let mut sub = arena.extract_subtree_mut(dir);
                sub.aggregate(true, true);
                assert_eq!(sub.hardlinks().len(), 1);
                assert_eq!(sub.node(sub.root()).allocated_bytes, 4096);
            }
            EXTRACT_HARDLINK_VISITS.get()
        };
        let v1 = measure(100);
        let v2 = measure(200);
        let v4 = measure(400);
        assert!(
            v4 <= 1200,
            "checkpoint extract_subtree_mut must stay linear in hardlinks: n=100->{v1}, n=200->{v2}, n=400->{v4}"
        );
    }

    #[test]
    fn child_entries_decodes_packed_leaves_without_decode_at() {
        let mut arena = TreeArena::new(PathBuf::from("/root"), "root");
        let root = arena.root();
        let d1 = arena.add_dir(
            root,
            "dir_a",
            100,
            NodeFlags::new(NodeKind::Directory),
            100,
        );
        arena.add_child(
            d1,
            "inside.bin",
            NodeKind::File,
            50_000,
            50_000,
            100,
            NodeFlags::new(NodeKind::File),
        );
        for i in 0..600u32 {
            let mut flags = NodeFlags::new(NodeKind::File);
            if i % 7 == 0 {
                flags.set(NodeFlags::HIDDEN, true);
            }
            arena.add_child(
                root,
                &format!("f_{i:04}.bin"),
                NodeKind::File,
                4096 * u64::from(i + 1),
                1000 + u64::from(i),
                100 + i64::from(i),
                flags,
            );
        }
        arena.finish_building();
        arena.aggregate(true, true);
        arena.sort_children(Metric::Bytes);

        crate::leaves::reset_decode_at_calls();
        let entries: Vec<(NodeId, u64, String)> = arena
            .child_entries(root)
            .map(|(id, node, name)| (id, node.allocated_bytes, name.to_owned()))
            .collect();
        let calls = crate::leaves::decode_at_calls();
        assert_eq!(
            calls, 0,
            "child_entries must decode packed leaves sequentially without LeafCursor::decode_at (saw {calls} calls)"
        );
        assert_eq!(entries.len(), 601);
        for pair in entries.windows(2) {
            assert!(
                pair[0].1 >= pair[1].1,
                "sorted child_entries must preserve descending byte order"
            );
        }
    }
}
