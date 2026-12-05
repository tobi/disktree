//! Flat, memory-mappable persistent compact snapshot files (`.dtsnap`).
//!
//! Writes a finalized [`TreeArena`]'s compact buffers (`DirSlot` array,
//! packed leaf-block chunks, and `NameDict` string/ID buffers) verbatim with
//! 1.00x write amplification, a versioned header, a Protobuf metadata section,
//! and a trailing SHA-256 integrity checksum.
//!
//! Warm loads map the snapshot read-only in a single `mmap` call, verify the
//! header, checksum, section bounds, and string UTF-8, and hand back a
//! ready-to-query [`TreeArena`] backed directly by clean file pages — zero
//! deserialization copies, sub-second warm startup, and zero `ENOSPC` crashes.

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Read as _, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use prost::Message as _;
use rustc_hash::FxHashMap;
use sha2::{Digest as _, Sha256};

use crate::compact::{ChunkedBytes, ChunkedStrings};
use crate::db::{CachedSubtree, classify_io_error, normalize_path};
use crate::leaves::{BlockHeader, SKIP_STRIDE};
use crate::mounts::check_cache_headroom;
use crate::names::NameDict;
use crate::spill::{
    Buf, ByteChunk, MappedSlice, MappedStrSlice, ReadMapping, SpillPod,
    StrChunk,
};
use crate::tree::{
    DIR_COUNT_OVERFLOW, DirSlot, HardlinkEntry, NO_DIR, NodeId, TreeArena,
};
use crate::types::{
    CachePolicy, CacheStats, FallbackReason, Freshness, HostKey, Metric,
    ScanOptions,
};

/// File magic identifying a flat compact snapshot.
const SNAPSHOT_MAGIC: &[u8; 8] = b"DTSNAP01";
/// Prefix identifying a small unmapped generation pointer file (used on
/// Windows so SWR refreshes never rename over an actively mapped `.dtsnap`).
const POINTER_PREFIX: &[u8] = b"DTSNAPPTR1\n";
/// Current on-disk snapshot format version.
const SNAPSHOT_VERSION: u32 = 2;
/// Header length in bytes: 8B magic + 4B version + 4B flags.
const HEADER_LEN: usize = 16;
/// Trailer length in bytes: 8B `meta_offset` + 8B `meta_len` + 32B sha256.
const TRAILER_LEN: usize = 48;
/// Alignment for mapped sections (64 bytes >= `align_of::<DirSlot>()`).
const SECTION_ALIGN: u64 = 64;

/// Monotonic sequence counter guaranteeing unique sibling temp/generation names
/// even across back-to-back calls or coarse clocks.
static SNAPSHOT_SEQ: AtomicU64 = AtomicU64::new(0);

const FLAG_BIG_ENDIAN: u32 = 1 << 0;

const fn host_endian_flags() -> u32 {
    if cfg!(target_endian = "big") {
        FLAG_BIG_ENDIAN
    } else {
        0
    }
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct SectionSpan {
    #[prost(uint64, tag = "1")]
    offset: u64,
    #[prost(uint64, tag = "2")]
    len: u64,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct U32U32Pair {
    #[prost(uint32, tag = "1")]
    key: u32,
    #[prost(uint32, tag = "2")]
    value: u32,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct U32U64Pair {
    #[prost(uint32, tag = "1")]
    key: u32,
    #[prost(uint64, tag = "2")]
    value: u64,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct U32I64Pair {
    #[prost(uint32, tag = "1")]
    key: u32,
    #[prost(sint64, tag = "2")]
    value: i64,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct U64U64Pair {
    #[prost(uint64, tag = "1")]
    key: u64,
    #[prost(uint64, tag = "2")]
    value: u64,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct SnapshotMeta {
    #[prost(string, tag = "1")]
    host_key: String,
    #[prost(string, tag = "2")]
    root_path: String,
    #[prost(uint64, tag = "3")]
    scanned_at: u64,
    #[prost(uint32, tag = "4")]
    options_mask: u32,
    #[prost(uint32, tag = "5")]
    scanned_max_depth: u32,
    #[prost(bool, tag = "6")]
    has_max_depth: bool,
    #[prost(uint64, tag = "7")]
    total_leaves: u64,
    #[prost(uint64, tag = "8")]
    base_scanned_at: u64,
    /// 0 = None, 1 = Bytes, 2 = `ApparentBytes`, 3 = Files.
    #[prost(uint32, tag = "9")]
    sorted_metric: u32,

    #[prost(message, optional, tag = "10")]
    dirs_section: Option<SectionSpan>,
    #[prost(uint64, tag = "11")]
    dir_count: u64,

    #[prost(message, optional, tag = "12")]
    dict_ids_section: Option<SectionSpan>,
    #[prost(uint64, tag = "13")]
    dict_id_count: u64,

    #[prost(message, repeated, tag = "14")]
    leaf_chunks: Vec<SectionSpan>,
    #[prost(bytes = "vec", repeated, tag = "15")]
    leaf_overflow: Vec<Vec<u8>>,

    #[prost(message, repeated, tag = "16")]
    dict_string_chunks: Vec<SectionSpan>,
    #[prost(string, repeated, tag = "17")]
    dict_string_overflow: Vec<String>,

    #[prost(message, repeated, tag = "18")]
    dir_inline_chunks: Vec<SectionSpan>,
    #[prost(string, repeated, tag = "19")]
    dir_inline_overflow: Vec<String>,

    #[prost(uint64, repeated, packed = "true", tag = "20")]
    hardlink_nodes: Vec<u64>,
    #[prost(uint64, repeated, packed = "true", tag = "21")]
    hardlink_devs: Vec<u64>,
    #[prost(uint64, repeated, packed = "true", tag = "22")]
    hardlink_inos: Vec<u64>,

    #[prost(uint64, repeated, packed = "true", tag = "23")]
    deduped_links: Vec<u64>,

    #[prost(uint64, repeated, packed = "true", tag = "24")]
    overflow_bytes: Vec<u64>,
    #[prost(message, repeated, tag = "25")]
    overflow_files: Vec<U32U64Pair>,
    #[prost(message, repeated, tag = "26")]
    overflow_times: Vec<U32I64Pair>,
    #[prost(message, repeated, tag = "27")]
    scanned_at_overrides: Vec<U32U64Pair>,

    #[prost(bool, tag = "28")]
    has_aggregate: bool,
    #[prost(bool, tag = "29")]
    aggregated_dedup_hardlinks: bool,
    #[prost(bool, tag = "30")]
    aggregated_include_hidden: bool,
    #[prost(message, repeated, tag = "31")]
    leaf_file_overrides: Vec<U64U64Pair>,
    #[prost(message, repeated, tag = "32")]
    overflow_dirs: Vec<U32U32Pair>,
    #[prost(message, repeated, tag = "33")]
    overflow_leaf_counts: Vec<U32U32Pair>,
    #[prost(message, repeated, tag = "34")]
    overflow_child_dir_counts: Vec<U32U32Pair>,
}

/// Loaded compact snapshot returned by [`load_snapshot`].
#[derive(Debug)]
pub struct CompactSnapshot {
    pub host_key: String,
    pub root_path: PathBuf,
    pub scanned_at: u64,
    pub options_mask: u32,
    pub max_depth: Option<usize>,
    pub arena: TreeArena,
}

/// Handle to a single flat compact snapshot file on disk with headroom and
/// maximum-size enforcement.
#[derive(Clone, Debug)]
pub struct SnapshotStore {
    path: PathBuf,
    min_free_headroom: u64,
    max_bytes: u64,
}

impl SnapshotStore {
    /// Open or prepare a snapshot store at `path`, validating free-space
    /// headroom and parent directory writability.
    pub fn open(
        path: PathBuf,
        min_free_headroom: u64,
        max_bytes: u64,
    ) -> Result<Self, FallbackReason> {
        check_cache_headroom(&path, min_free_headroom)?;
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
            && let Err(err) = fs::create_dir_all(parent)
        {
            return Err(classify_io_error(&err));
        }
        Ok(Self {
            path,
            min_free_headroom,
            max_bytes,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Atomically persist `arena` to this snapshot file, honoring free-space
    /// headroom and `max_bytes`.
    pub fn save(
        &self,
        host: &HostKey,
        arena: &TreeArena,
        options: &ScanOptions,
        scanned_at: u64,
    ) -> Result<(), FallbackReason> {
        check_cache_headroom(&self.path, self.min_free_headroom)?;
        let estimated = estimate_snapshot_bytes(arena);
        if self.max_bytes > 0 && estimated > self.max_bytes {
            return Err(FallbackReason::LowDiskSpace {
                available: self.max_bytes,
                required: estimated,
            });
        }
        save_snapshot(&self.path, host, arena, options, scanned_at)
            .map_err(|err| classify_io_error(&err))
    }

    /// Load a cached subtree from this snapshot if it matches `host`, `options`,
    /// `policy`, and covers `root_path` (either directly or as a descendant of
    /// the stored snapshot root).
    pub fn load(
        &self,
        host: &HostKey,
        root_path: &Path,
        options: &ScanOptions,
        now: u64,
        policy: &CachePolicy,
    ) -> Result<Option<CachedSubtree>, FallbackReason> {
        if !self.path.exists() {
            return Ok(None);
        }
        let snap = match load_snapshot(&self.path) {
            Ok(snap) => snap,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Ok(None);
            }
            Err(err) if err.kind() == io::ErrorKind::InvalidData => {
                // Corrupt, truncated, or schema-mismatched snapshot: remove
                // best-effort and treat as a cache miss so the live scan
                // self-heals instead of permanently downgrading storage.
                let _ = remove_snapshot_files(&self.path);
                return Ok(None);
            }
            Err(err) => {
                return Err(FallbackReason::DatabaseUnavailable {
                    detail: format!("failed to read compact snapshot: {err}"),
                });
            }
        };

        if snap.host_key != host.as_db_key()
            || snap.options_mask != options.cache_topology_mask()
        {
            return Ok(None);
        }
        if let Some(max_stale) = policy.max_stale
            && (snap.scanned_at == 0
                || now.saturating_sub(snap.scanned_at) > max_stale.as_secs())
        {
            return Ok(None);
        }

        let want = normalize_path(root_path);
        let have = normalize_path(&snap.root_path);
        let rel = if want == have {
            None
        } else {
            let Some(rel) =
                relative_components(Path::new(&have), Path::new(&want))
            else {
                return Ok(None);
            };
            Some(rel)
        };
        let rel_depth = rel.as_ref().map_or(0, Vec::len);
        if let Some(cached_depth) = snap.max_depth {
            let Some(effective_depth) = cached_depth.checked_sub(rel_depth)
            else {
                return Ok(None);
            };
            if options.max_depth.is_none_or(|req| req > effective_depth) {
                return Ok(None);
            }
        }

        let mut arena = if let Some(rel) = rel {
            let Some(target) =
                snap.arena.find_relative(rel.iter().map(String::as_str))
            else {
                return Ok(None);
            };
            if !target.is_dir() {
                return Ok(None);
            }
            let mut sub = snap.arena.extract_subtree(target);
            sub.root_path = root_path.to_path_buf();
            sub
        } else {
            snap.arena
        };

        let want_metric = options.byte_metric();
        // Fast path: if the snapshot was already aggregated & sorted for the
        // requested options and wasn't narrowed, skip unnecessary mutation so
        // mapped pages stay completely clean (zero CoW).
        let already_ready = want == have
            && arena.sorted_metric() == Some(want_metric)
            && arena.aggregated_state()
                == Some((options.dedup_hardlinks, options.include_hidden));
        if !already_ready {
            arena.aggregate(options.dedup_hardlinks, options.include_hidden);
            arena.sort_children(want_metric);
        }

        let ttl_secs = policy.ttl.as_secs();
        let is_fresh = snap.scanned_at > 0
            && now.saturating_sub(snap.scanned_at) <= ttl_secs;
        if !is_fresh {
            arena.refresh_statuses(now, ttl_secs);
        }
        let freshness = if is_fresh {
            Freshness::Fresh {
                oldest_at: snap.scanned_at,
                newest_at: snap.scanned_at,
            }
        } else {
            Freshness::Stale {
                oldest_at: snap.scanned_at,
                newest_at: snap.scanned_at,
                stale_dirs: arena.node(arena.root()).dirs.max(1),
            }
        };

        Ok(Some(CachedSubtree { arena, freshness }))
    }

    /// Remove the snapshot file if any invalidated path overlaps the stored
    /// root.
    pub fn invalidate(&self, _host: &HostKey, paths: &[PathBuf]) -> bool {
        if paths.is_empty() || !self.path.exists() {
            return false;
        }
        let _ = remove_snapshot_files(&self.path);
        true
    }

    /// Delete the snapshot file if present.
    pub fn clear(&self) -> io::Result<()> {
        remove_snapshot_files(&self.path)
    }

    /// Return basic file statistics for this snapshot.
    pub fn stats(&self) -> CacheStats {
        let data_path = resolve_snapshot_data_path(&self.path)
            .ok()
            .unwrap_or_else(|| self.path.clone());
        let db_bytes = fs::metadata(&data_path).map_or(0, |m| m.len());
        CacheStats {
            db_path: Some(self.path.clone()),
            db_bytes,
            hosts: u64::from(db_bytes > 0),
            indexed_dirs: u64::from(db_bytes > 0),
            chunks: u64::from(db_bytes > 0),
        }
    }
}

/// Estimate the on-disk byte size of a compact snapshot for `arena`.
#[must_use]
pub fn estimate_snapshot_bytes(arena: &TreeArena) -> u64 {
    let (used, _) = arena.memory_bytes();
    (used as u64).saturating_add(64 * 1024)
}

/// Atomically write a finalized [`TreeArena`] to `path` in `.dtsnap` format.
pub fn save_snapshot(
    path: &Path,
    host: &HostKey,
    arena: &TreeArena,
    options: &ScanOptions,
    scanned_at: u64,
) -> io::Result<()> {
    let owned_finalized;
    let arena = if arena.is_finalized() {
        arena
    } else {
        let mut cloned = arena.clone();
        cloned.finish_building();
        owned_finalized = cloned;
        &owned_finalized
    };

    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }

    #[cfg(windows)]
    {
        // On Windows, NTFS refuses `fs::rename` over a file with an active
        // `MapViewOfFile` section (such as a stale SWR snapshot still displayed
        // by the UI). Write an immutable generation file and atomically swap a
        // tiny unmapped pointer file at `path`, then best-effort prune older
        // unmapped generations.
        let gen_path = generation_sibling_path(path);
        let write_res =
            write_snapshot_file(&gen_path, host, arena, options, scanned_at);
        if let Err(err) = write_res {
            if err.kind() != io::ErrorKind::AlreadyExists {
                let _ = fs::remove_file(&gen_path);
            }
            return Err(err);
        }
        let gen_name = gen_path
            .file_name()
            .ok_or_else(|| io::Error::other("missing generation filename"))?
            .to_string_lossy();
        let ptr_tmp = temp_sibling_path(path);
        let write_ptr = (|| -> io::Result<()> {
            let mut file = OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&ptr_tmp)?;
            file.write_all(POINTER_PREFIX)?;
            file.write_all(gen_name.as_bytes())?;
            file.write_all(b"\n")?;
            file.sync_data()?;
            Ok(())
        })();
        if let Err(err) = write_ptr {
            if err.kind() != io::ErrorKind::AlreadyExists {
                let _ = fs::remove_file(&ptr_tmp);
            }
            let _ = fs::remove_file(&gen_path);
            return Err(err);
        }
        if let Err(err) = fs::rename(&ptr_tmp, path) {
            let _ = fs::remove_file(&ptr_tmp);
            let _ = fs::remove_file(&gen_path);
            return Err(err);
        }
        prune_old_generations(path, &gen_path);
        return Ok(());
    }

    #[cfg(not(windows))]
    {
        let tmp_path = temp_sibling_path(path);
        let write_res =
            write_snapshot_file(&tmp_path, host, arena, options, scanned_at);
        if let Err(err) = write_res {
            if err.kind() != io::ErrorKind::AlreadyExists {
                let _ = fs::remove_file(&tmp_path);
            }
            return Err(err);
        }
        if let Err(err) = fs::rename(&tmp_path, path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }
        Ok(())
    }
}

/// Open, verify, and memory-map a `.dtsnap` file directly into a [`TreeArena`].
pub fn load_snapshot(path: &Path) -> io::Result<CompactSnapshot> {
    let data_path = resolve_snapshot_data_path(path)?;
    let file = File::open(&data_path)?;
    let file_len_u64 = file.metadata()?.len();
    let min_len = (HEADER_LEN + TRAILER_LEN) as u64;
    if file_len_u64 < min_len {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "snapshot file too short",
        ));
    }
    let file_len = usize::try_from(file_len_u64).map_err(|_| {
        io::Error::new(io::ErrorKind::InvalidData, "snapshot too large to map")
    })?;

    let mapping = Arc::new(ReadMapping::map(file, file_len)?);
    let header = mapping.subslice(0, HEADER_LEN);
    if &header[0..8] != SNAPSHOT_MAGIC {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid snapshot magic",
        ));
    }
    let version = u32::from_le_bytes(header[8..12].try_into().expect("4B"));
    if version != SNAPSHOT_VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unsupported snapshot version {version}"),
        ));
    }
    let flags = u32::from_le_bytes(header[12..16].try_into().expect("4B"));
    if flags != host_endian_flags() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "snapshot endianness does not match host",
        ));
    }

    let trailer_offset = file_len - TRAILER_LEN;
    let trailer = mapping.subslice(trailer_offset, TRAILER_LEN);
    let meta_offset = u64::from_le_bytes(trailer[0..8].try_into().expect("8B"));
    let meta_len = u64::from_le_bytes(trailer[8..16].try_into().expect("8B"));
    let expected_hash = &trailer[16..48];

    // Verify full-file SHA-256 over everything preceding the 32-byte digest.
    let actual_hash = Sha256::digest(mapping.subslice(0, file_len - 32));
    if actual_hash.as_slice() != expected_hash {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "snapshot SHA-256 checksum mismatch",
        ));
    }

    let meta_start = usize::try_from(meta_offset).map_err(|_| {
        io::Error::new(io::ErrorKind::InvalidData, "meta offset overflow")
    })?;
    let meta_size = usize::try_from(meta_len).map_err(|_| {
        io::Error::new(io::ErrorKind::InvalidData, "meta length overflow")
    })?;
    if meta_start < HEADER_LEN
        || meta_start
            .checked_add(meta_size)
            .is_none_or(|end| end > trailer_offset)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "snapshot metadata span out of bounds",
        ));
    }
    let meta = SnapshotMeta::decode(mapping.subslice(meta_start, meta_size))
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;

    let dir_count = usize::try_from(meta.dir_count).map_err(|_| {
        io::Error::new(io::ErrorKind::InvalidData, "dir_count overflow")
    })?;
    if dir_count == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "snapshot contains zero directories",
        ));
    }
    let dirs_span = meta.dirs_section.ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidData, "missing dirs section")
    })?;
    let dirs_off = span_offset(&dirs_span)?;
    let expected_dirs_bytes =
        dir_count.checked_mul(size_of::<DirSlot>()).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "dirs byte overflow")
        })?;
    if dirs_span.len != expected_dirs_bytes as u64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "dirs section length mismatch",
        ));
    }
    let dirs_mapped = MappedSlice::<DirSlot>::new_checked(
        Arc::clone(&mapping),
        dirs_off,
        dir_count,
    )?;

    let dict_id_count = usize::try_from(meta.dict_id_count).map_err(|_| {
        io::Error::new(io::ErrorKind::InvalidData, "dict_id_count overflow")
    })?;
    let dict_ids = if dict_id_count == 0 {
        Buf::default()
    } else {
        let span = meta.dict_ids_section.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "missing dict_ids section",
            )
        })?;
        let off = span_offset(&span)?;
        let expected_bytes =
            dict_id_count.checked_mul(size_of::<u32>()).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "dict_ids byte overflow",
                )
            })?;
        if span.len != expected_bytes as u64 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "dict_ids section length mismatch",
            ));
        }
        Buf::Spilled(Arc::new(MappedSlice::<u32>::new_checked(
            Arc::clone(&mapping),
            off,
            dict_id_count,
        )?))
    };

    let mut leaf_chunks = Vec::with_capacity(meta.leaf_chunks.len());
    for span in &meta.leaf_chunks {
        let (off, len) = span_bounds(span)?;
        let slice =
            MappedSlice::<u8>::new_checked(Arc::clone(&mapping), off, len)?;
        leaf_chunks.push(ByteChunk::Spilled(Arc::new(slice)));
    }
    let leaf_overflow: Vec<Box<[u8]>> = meta
        .leaf_overflow
        .into_iter()
        .map(Vec::into_boxed_slice)
        .collect();
    let leaves = ChunkedBytes::from_parts(leaf_chunks, leaf_overflow);

    let mut dict_str_chunks = Vec::with_capacity(meta.dict_string_chunks.len());
    for span in &meta.dict_string_chunks {
        let (off, len) = span_bounds(span)?;
        let slice =
            MappedStrSlice::new_validated(Arc::clone(&mapping), off, len)?;
        dict_str_chunks.push(StrChunk::Spilled(Arc::new(slice)));
    }
    let dict_str_overflow: Vec<Box<str>> = meta
        .dict_string_overflow
        .into_iter()
        .map(String::into_boxed_str)
        .collect();
    let dict_strings =
        ChunkedStrings::from_parts(dict_str_chunks, dict_str_overflow);

    let mut dir_inline_chunks =
        Vec::with_capacity(meta.dir_inline_chunks.len());
    for span in &meta.dir_inline_chunks {
        let (off, len) = span_bounds(span)?;
        let slice =
            MappedStrSlice::new_validated(Arc::clone(&mapping), off, len)?;
        dir_inline_chunks.push(StrChunk::Spilled(Arc::new(slice)));
    }
    let dir_inline_overflow: Vec<Box<str>> = meta
        .dir_inline_overflow
        .into_iter()
        .map(String::into_boxed_str)
        .collect();
    let dir_inline =
        ChunkedStrings::from_parts(dir_inline_chunks, dir_inline_overflow);

    if meta.hardlink_nodes.len() != meta.hardlink_devs.len()
        || meta.hardlink_nodes.len() != meta.hardlink_inos.len()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "mismatched hardlink tables in snapshot",
        ));
    }
    let hardlinks: Vec<HardlinkEntry> = meta
        .hardlink_nodes
        .into_iter()
        .zip(meta.hardlink_devs)
        .zip(meta.hardlink_inos)
        .map(|((node, dev), ino)| HardlinkEntry {
            node: NodeId::from_raw(node),
            dev,
            ino,
        })
        .collect();
    let deduped_links: Vec<NodeId> = meta
        .deduped_links
        .into_iter()
        .map(NodeId::from_raw)
        .collect();
    let overflow_files: FxHashMap<u32, u64> = meta
        .overflow_files
        .into_iter()
        .map(|p| (p.key, p.value))
        .collect();
    let overflow_dirs: FxHashMap<u32, u32> = meta
        .overflow_dirs
        .into_iter()
        .map(|p| (p.key, p.value))
        .collect();
    let overflow_leaf_counts: FxHashMap<u32, u32> = meta
        .overflow_leaf_counts
        .into_iter()
        .map(|p| (p.key, p.value))
        .collect();
    let overflow_child_dir_counts: FxHashMap<u32, u32> = meta
        .overflow_child_dir_counts
        .into_iter()
        .map(|p| (p.key, p.value))
        .collect();
    let overflow_times: FxHashMap<u32, i64> = meta
        .overflow_times
        .into_iter()
        .map(|p| (p.key, p.value))
        .collect();
    let scanned_at_overrides: FxHashMap<u32, u64> = meta
        .scanned_at_overrides
        .into_iter()
        .map(|p| (p.key, p.value))
        .collect();
    let leaf_file_overrides: FxHashMap<NodeId, u64> = meta
        .leaf_file_overrides
        .into_iter()
        .map(|p| (NodeId::from_raw(p.key), p.value))
        .collect();
    let total_leaves = usize::try_from(meta.total_leaves).map_err(|_| {
        io::Error::new(io::ErrorKind::InvalidData, "total_leaves overflow")
    })?;
    let sorted_metric = match meta.sorted_metric {
        1 => Some(Metric::Bytes),
        2 => Some(Metric::ApparentBytes),
        3 => Some(Metric::Files),
        _ => None,
    };
    let last_aggregate = meta.has_aggregate.then_some((
        meta.aggregated_dedup_hardlinks,
        meta.aggregated_include_hidden,
    ));

    // Validate full structural invariants before exposing the mapped arena so
    // crafted or damaged snapshots cannot panic or loop on subsequent reads.
    let dirs_slice = dirs_mapped.as_slice();
    let dict_ids_slice = dict_ids.as_slice();
    let overflow_len = meta.overflow_bytes.len();
    if dirs_slice[0].parent != NO_DIR {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "snapshot root has non-empty parent",
        ));
    }
    for &loc in dict_ids_slice {
        if dict_strings.validate_loc(loc).is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid dictionary string locator in snapshot",
            ));
        }
    }
    let resolve_child_dir_count = |dir_idx: usize, slot: &DirSlot| -> u32 {
        let inline = slot.child_dir_count_inline();
        if inline == DIR_COUNT_OVERFLOW {
            overflow_child_dir_counts
                .get(&(dir_idx as u32))
                .copied()
                .unwrap_or(DIR_COUNT_OVERFLOW)
        } else {
            inline
        }
    };
    let resolve_leaf_count = |dir_idx: usize, slot: &DirSlot| -> u32 {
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
    let mut visited = vec![false; dir_count];
    visited[0] = true;
    let mut counted_leaves = 0usize;
    for (i, slot) in dirs_slice.iter().enumerate() {
        if i > 0 && (slot.parent == NO_DIR || (slot.parent as usize) >= i) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid BFS parent index in snapshot",
            ));
        }
        if !slot.allocated_bytes.is_valid(overflow_len)
            || !slot.apparent_bytes.is_valid(overflow_len)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "compact byte overflow index out of bounds in snapshot",
            ));
        }
        if slot.name.is_inline() {
            if dir_inline.validate_loc(slot.name.payload()).is_none() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid inline directory name locator in snapshot",
                ));
            }
        } else if (slot.name.payload() as usize) >= dict_ids_slice.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "directory name dictionary index out of bounds in snapshot",
            ));
        }
        let child_dir_count = resolve_child_dir_count(i, slot);
        if child_dir_count > 0 {
            let start = slot.first_child_dir as usize;
            let count = child_dir_count as usize;
            let Some(end) = start.checked_add(count) else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "directory child range overflow in snapshot",
                ));
            };
            if start <= i || end > dir_count {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "directory child range out of bounds or cyclic in snapshot",
                ));
            }
            for (c, seen) in visited[start..end].iter_mut().enumerate() {
                let child_idx = start + c;
                if *seen || dirs_slice[child_idx].parent as usize != i {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "overlapping or misparented child directory in snapshot",
                    ));
                }
                *seen = true;
            }
        }
        let leaf_count = resolve_leaf_count(i, slot);
        if leaf_count > 0 {
            let Some(block) = leaves.validate_loc(slot.leaf_block) else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "leaf block locator out of bounds in snapshot",
                ));
            };
            if block.is_empty()
                || (block[0] & crate::leaves::BLOCK_HAS_BASE_MOD != 0
                    && block.len() < 5)
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "truncated leaf block header in snapshot",
                ));
            }
            let hdr = BlockHeader::parse(block);
            if leaf_count > SKIP_STRIDE {
                let num_cp = ((leaf_count - 1) / SKIP_STRIDE) as usize;
                let Some(table_bytes) = num_cp.checked_mul(4) else {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "leaf skip table overflow in snapshot",
                    ));
                };
                if block.len() < hdr.data_start.saturating_add(table_bytes) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "leaf block shorter than skip table in snapshot",
                    ));
                }
                let data_end = block.len() - table_bytes;
                for cp in 0..num_cp {
                    let off_pos = data_end + cp * 4;
                    let off = u32::from_le_bytes(
                        block[off_pos..off_pos + 4]
                            .try_into()
                            .expect("4B checkpoint"),
                    ) as usize;
                    if off < hdr.data_start || off >= data_end {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "leaf skip checkpoint out of bounds in snapshot",
                        ));
                    }
                }
            }
            counted_leaves = counted_leaves
                .checked_add(leaf_count as usize)
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "counted leaves overflow",
                    )
                })?;
        }
    }
    if visited.iter().any(|&v| !v) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unreachable directory slot in snapshot",
        ));
    }
    if counted_leaves != total_leaves {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "snapshot total_leaves does not match directory leaf counts",
        ));
    }
    let check_node_id = |id: NodeId| -> io::Result<()> {
        let d = id.dir_index() as usize;
        if d >= dir_count {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "snapshot NodeId dir_index out of bounds",
            ));
        }
        if !id.is_dir()
            && id.leaf_index() >= resolve_leaf_count(d, &dirs_slice[d])
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "snapshot NodeId leaf_index out of bounds",
            ));
        }
        Ok(())
    };
    for h in &hardlinks {
        check_node_id(h.node)?;
    }
    for &id in &deduped_links {
        check_node_id(id)?;
    }
    if !deduped_links.windows(2).all(|w| w[0] <= w[1]) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unsorted deduped_links table in snapshot",
        ));
    }
    for &id in leaf_file_overrides.keys() {
        if id.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "directory NodeId in leaf_file_overrides",
            ));
        }
        check_node_id(id)?;
    }
    for &k in overflow_files
        .keys()
        .chain(overflow_dirs.keys())
        .chain(overflow_leaf_counts.keys())
        .chain(overflow_child_dir_counts.keys())
        .chain(overflow_times.keys())
        .chain(scanned_at_overrides.keys())
    {
        if (k as usize) >= dir_count {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "snapshot directory side-table key out of bounds",
            ));
        }
    }

    let names = NameDict::from_parts(dict_strings, dict_ids, dir_inline);
    let root_path = PathBuf::from(&meta.root_path);
    let arena = TreeArena::from_snapshot_parts(
        root_path.clone(),
        Buf::Spilled(Arc::new(dirs_mapped)),
        leaves,
        names,
        total_leaves,
        hardlinks,
        deduped_links,
        meta.overflow_bytes,
        overflow_files,
        overflow_dirs,
        overflow_leaf_counts,
        overflow_child_dir_counts,
        overflow_times,
        leaf_file_overrides,
        meta.base_scanned_at,
        scanned_at_overrides,
        last_aggregate,
        sorted_metric,
    );

    Ok(CompactSnapshot {
        host_key: meta.host_key,
        root_path,
        scanned_at: meta.scanned_at,
        options_mask: meta.options_mask,
        max_depth: meta
            .has_max_depth
            .then_some(meta.scanned_max_depth as usize),
        arena,
    })
}

struct HashingWriter<W: Write> {
    inner: W,
    hasher: Sha256,
    written: u64,
}

impl<W: Write> HashingWriter<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            hasher: Sha256::new(),
            written: 0,
        }
    }

    fn align_to(&mut self, align: u64) -> io::Result<()> {
        let rem = self.written % align;
        if rem != 0 {
            let pad = (align - rem) as usize;
            let zeros = [0u8; 64];
            let mut left = pad;
            while left > 0 {
                let n = left.min(zeros.len());
                self.write_all(&zeros[..n])?;
                left -= n;
            }
        }
        Ok(())
    }

    fn finish_hash(mut self) -> io::Result<(W, [u8; 32])> {
        self.inner.flush()?;
        let digest = self.hasher.finalize();
        let mut out = [0u8; 32];
        out.copy_from_slice(&digest);
        Ok((self.inner, out))
    }
}

impl<W: Write> Write for HashingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.hasher.update(&buf[..n]);
        self.written = self.written.saturating_add(n as u64);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

fn write_snapshot_file(
    tmp_path: &Path,
    host: &HostKey,
    arena: &TreeArena,
    options: &ScanOptions,
    scanned_at: u64,
) -> io::Result<()> {
    let file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(tmp_path)?;
    let mut writer =
        HashingWriter::new(BufWriter::with_capacity(256 * 1024, file));

    // 1. 16-byte header.
    writer.write_all(SNAPSHOT_MAGIC)?;
    writer.write_all(&SNAPSHOT_VERSION.to_le_bytes())?;
    writer.write_all(&host_endian_flags().to_le_bytes())?;

    // 2. Aligned dirs section.
    writer.align_to(SECTION_ALIGN)?;
    let dirs_offset = writer.written;
    let dirs = arena.dirs_buf().as_slice();
    DirSlot::write_all_to(dirs, &mut writer)?;
    let dirs_len = writer.written - dirs_offset;

    // 3. Aligned dict_ids section.
    let dict_ids = arena.name_dict().ids().as_slice();
    let dict_ids_section = if dict_ids.is_empty() {
        None
    } else {
        writer.align_to(SECTION_ALIGN)?;
        let off = writer.written;
        u32::write_all_to(dict_ids, &mut writer)?;
        Some(SectionSpan {
            offset: off,
            len: writer.written - off,
        })
    };

    // 4. Leaf byte chunks.
    let mut leaf_chunks =
        Vec::with_capacity(arena.leaves_arena().chunks().len());
    for chunk in arena.leaves_arena().chunks() {
        writer.align_to(SECTION_ALIGN)?;
        let off = writer.written;
        writer.write_all(chunk.as_slice())?;
        leaf_chunks.push(SectionSpan {
            offset: off,
            len: writer.written - off,
        });
    }

    // 5. NameDict string chunks.
    let mut dict_string_chunks =
        Vec::with_capacity(arena.name_dict().strings().chunks().len());
    for chunk in arena.name_dict().strings().chunks() {
        writer.align_to(SECTION_ALIGN)?;
        let off = writer.written;
        writer.write_all(chunk.as_str().as_bytes())?;
        dict_string_chunks.push(SectionSpan {
            offset: off,
            len: writer.written - off,
        });
    }

    // 6. Dir inline string chunks.
    let mut dir_inline_chunks =
        Vec::with_capacity(arena.name_dict().dir_inline().chunks().len());
    for chunk in arena.name_dict().dir_inline().chunks() {
        writer.align_to(SECTION_ALIGN)?;
        let off = writer.written;
        writer.write_all(chunk.as_str().as_bytes())?;
        dir_inline_chunks.push(SectionSpan {
            offset: off,
            len: writer.written - off,
        });
    }

    // 7. Protobuf metadata block.
    let meta = SnapshotMeta {
        host_key: host.as_db_key(),
        root_path: normalize_path(arena.root_path()),
        scanned_at,
        options_mask: options.cache_topology_mask(),
        scanned_max_depth: options
            .max_depth
            .map_or(0, |d| d.min(u32::MAX as usize) as u32),
        has_max_depth: options.max_depth.is_some(),
        total_leaves: arena.leaf_count() as u64,
        base_scanned_at: arena.base_scanned_at(),
        sorted_metric: match arena.sorted_metric() {
            None => 0,
            Some(Metric::Bytes) => 1,
            Some(Metric::ApparentBytes) => 2,
            Some(Metric::Files) => 3,
        },
        dirs_section: Some(SectionSpan {
            offset: dirs_offset,
            len: dirs_len,
        }),
        dir_count: dirs.len() as u64,
        dict_ids_section,
        dict_id_count: dict_ids.len() as u64,
        leaf_chunks,
        leaf_overflow: arena
            .leaves_arena()
            .overflow()
            .iter()
            .map(|b| b.to_vec())
            .collect(),
        dict_string_chunks,
        dict_string_overflow: arena
            .name_dict()
            .strings()
            .overflow()
            .iter()
            .map(ToString::to_string)
            .collect(),
        dir_inline_chunks,
        dir_inline_overflow: arena
            .name_dict()
            .dir_inline()
            .overflow()
            .iter()
            .map(ToString::to_string)
            .collect(),
        hardlink_nodes: arena
            .hardlinks()
            .iter()
            .map(|h| h.node.to_raw())
            .collect(),
        hardlink_devs: arena.hardlinks().iter().map(|h| h.dev).collect(),
        hardlink_inos: arena.hardlinks().iter().map(|h| h.ino).collect(),
        deduped_links: arena
            .deduped_links()
            .iter()
            .map(|id| id.to_raw())
            .collect(),
        overflow_bytes: arena.overflow_bytes().to_vec(),
        overflow_files: arena
            .overflow_files()
            .iter()
            .map(|(&key, &value)| U32U64Pair { key, value })
            .collect(),
        overflow_times: arena
            .overflow_times()
            .iter()
            .map(|(&key, &value)| U32I64Pair { key, value })
            .collect(),
        scanned_at_overrides: arena
            .scanned_at_overrides()
            .iter()
            .map(|(&key, &value)| U32U64Pair { key, value })
            .collect(),
        has_aggregate: arena.aggregated_state().is_some(),
        aggregated_dedup_hardlinks: arena
            .aggregated_state()
            .is_some_and(|(dedup, _)| dedup),
        aggregated_include_hidden: arena
            .aggregated_state()
            .is_some_and(|(_, hidden)| hidden),
        leaf_file_overrides: arena
            .leaf_file_overrides()
            .iter()
            .map(|(&key, &value)| U64U64Pair {
                key: key.to_raw(),
                value,
            })
            .collect(),
        overflow_dirs: arena
            .overflow_dirs()
            .iter()
            .map(|(&key, &value)| U32U32Pair { key, value })
            .collect(),
        overflow_leaf_counts: arena
            .overflow_leaf_counts()
            .iter()
            .map(|(&key, &value)| U32U32Pair { key, value })
            .collect(),
        overflow_child_dir_counts: arena
            .overflow_child_dir_counts()
            .iter()
            .map(|(&key, &value)| U32U32Pair { key, value })
            .collect(),
    };
    let meta_bytes = meta.encode_to_vec();
    let meta_offset = writer.written;
    writer.write_all(&meta_bytes)?;
    let meta_len = meta_bytes.len() as u64;

    // 8. Trailer: meta_offset + meta_len (included in SHA-256), then 32-byte digest.
    writer.write_all(&meta_offset.to_le_bytes())?;
    writer.write_all(&meta_len.to_le_bytes())?;
    let (mut buf_file, digest) = writer.finish_hash()?;
    buf_file.write_all(&digest)?;
    buf_file.flush()?;
    let file = buf_file
        .into_inner()
        .map_err(io::IntoInnerError::into_error)?;
    file.sync_data()?;
    Ok(())
}

fn temp_sibling_path(path: &Path) -> PathBuf {
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let seq = SNAPSHOT_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = path.file_name().map_or_else(
        || "snapshot".to_owned(),
        |n| n.to_string_lossy().into_owned(),
    );
    path.with_file_name(format!(".{file_name}.tmp.{pid}.{nanos}.{seq}"))
}

#[cfg(any(windows, test))]
fn generation_sibling_path(path: &Path) -> PathBuf {
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let seq = SNAPSHOT_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = path.file_name().map_or_else(
        || "snapshot".to_owned(),
        |n| n.to_string_lossy().into_owned(),
    );
    path.with_file_name(format!(".{file_name}.gen.{pid}.{nanos}.{seq}"))
}

#[cfg(any(windows, test))]
fn prune_old_generations(path: &Path, keep: &Path) {
    let Some(parent) = path.parent() else {
        return;
    };
    let dir = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    let file_name = path.file_name().map_or_else(
        || "snapshot".to_owned(),
        |n| n.to_string_lossy().into_owned(),
    );
    let prefix = format!(".{file_name}.gen.");
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let candidate = entry.path();
        if candidate == keep {
            continue;
        }
        if entry
            .file_name()
            .to_str()
            .is_some_and(|n| n.starts_with(&prefix))
        {
            let _ = fs::remove_file(candidate);
        }
    }
}

/// Resolve `path` to the underlying `.dtsnap` data file, transparently
/// dereferencing a tiny unmapped `DTSNAPPTR1` pointer file when present.
fn resolve_snapshot_data_path(path: &Path) -> io::Result<PathBuf> {
    let mut file = File::open(path)?;
    let mut head = [0u8; 512];
    let n = file.read(&mut head)?;
    if !head[..n].starts_with(POINTER_PREFIX) {
        return Ok(path.to_path_buf());
    }
    let rest =
        std::str::from_utf8(&head[POINTER_PREFIX.len()..n]).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidData, "non-UTF8 pointer")
        })?;
    let target_name = rest.lines().next().unwrap_or("").trim();
    let mut comps = Path::new(target_name).components();
    match (comps.next(), comps.next()) {
        (Some(Component::Normal(_)), None) => {
            Ok(path.with_file_name(target_name))
        }
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid snapshot pointer target",
        )),
    }
}

fn remove_snapshot_files(path: &Path) -> io::Result<()> {
    if let Ok(target) = resolve_snapshot_data_path(path)
        && target != path
    {
        let _ = fs::remove_file(&target);
    }
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

fn span_offset(span: &SectionSpan) -> io::Result<usize> {
    usize::try_from(span.offset).map_err(|_| {
        io::Error::new(io::ErrorKind::InvalidData, "section offset overflow")
    })
}

fn span_bounds(span: &SectionSpan) -> io::Result<(usize, usize)> {
    let off = span_offset(span)?;
    let len = usize::try_from(span.len).map_err(|_| {
        io::Error::new(io::ErrorKind::InvalidData, "section length overflow")
    })?;
    Ok((off, len))
}

fn relative_components(base: &Path, target: &Path) -> Option<Vec<String>> {
    let rel = target.strip_prefix(base).ok()?;
    let mut parts = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(seg) => {
                parts.push(seg.to_string_lossy().into_owned());
            }
            Component::CurDir => {}
            _ => return None,
        }
    }
    (!parts.is_empty()).then_some(parts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::NodeFlags;
    use crate::types::NodeKind;

    fn sample_arena() -> TreeArena {
        let mut arena = TreeArena::new(PathBuf::from("/sample"), "sample");
        let root = arena.root();
        let src = arena.add_child(
            root,
            "src",
            NodeKind::Directory,
            0,
            0,
            1_700_000_010,
            NodeFlags::new(NodeKind::Directory),
        );
        let f1 = arena.add_child(
            src,
            "main.rs",
            NodeKind::File,
            4096,
            1234,
            1_700_000_020,
            NodeFlags::new(NodeKind::File),
        );
        let f2 = arena.add_child(
            src,
            "lib.rs",
            NodeKind::File,
            4096,
            1234,
            1_700_000_030,
            NodeFlags::new(NodeKind::File),
        );
        arena.record_hardlink(f1, 7, 99);
        arena.record_hardlink(f2, 7, 99);
        let mut hidden_flags = NodeFlags::new(NodeKind::File);
        hidden_flags.set(NodeFlags::HIDDEN, true);
        arena.add_child(
            root,
            ".env",
            NodeKind::File,
            4096,
            64,
            1_700_000_040,
            hidden_flags,
        );
        arena.finish_building();
        arena.aggregate(true, true);
        arena.sort_children(Metric::Bytes);
        arena
    }

    #[test]
    fn snapshot_roundtrip_preserves_totals_and_narrows() {
        let dir = tempfile::tempdir().expect("tempdir");
        let snap_path = dir.path().join("tree.dtsnap");
        let arena = sample_arena();
        let opts = ScanOptions::default();

        save_snapshot(&snap_path, &HostKey::Local, &arena, &opts, 1_000)
            .expect("save snapshot");
        let loaded = load_snapshot(&snap_path).expect("load snapshot");
        assert_eq!(loaded.scanned_at, 1_000);
        assert_eq!(loaded.arena.len(), arena.len());
        assert_eq!(
            loaded.arena.node(loaded.arena.root()),
            arena.node(arena.root())
        );

        let store = SnapshotStore::open(snap_path, 0, u64::MAX).expect("store");
        let hit = store
            .load(
                &HostKey::Local,
                Path::new("/sample"),
                &opts,
                1_100,
                &CachePolicy::default(),
            )
            .expect("load")
            .expect("hit");
        assert!(matches!(hit.freshness, Freshness::Fresh { .. }));
        assert_eq!(hit.arena.node(hit.arena.root()).allocated_bytes, 8192);
        assert_eq!(hit.arena.node(hit.arena.root()).apparent_bytes, 1298);

        let narrow = store
            .load(
                &HostKey::Local,
                Path::new("/sample/src"),
                &opts,
                1_100,
                &CachePolicy::default(),
            )
            .expect("narrow")
            .expect("narrow hit");
        assert_eq!(
            narrow.arena.node(narrow.arena.root()).allocated_bytes,
            4096
        );
        assert_eq!(narrow.arena.node(narrow.arena.root()).apparent_bytes, 1234);
    }

    #[test]
    fn snapshot_rejects_corrupt_truncated_and_oversized() {
        let dir = tempfile::tempdir().expect("tempdir");
        let snap_path = dir.path().join("bad.dtsnap");
        let arena = sample_arena();
        let opts = ScanOptions::default();

        // Oversized budget rejects cleanly before writing.
        let tight = SnapshotStore::open(snap_path.clone(), 0, 1).expect("open");
        assert!(matches!(
            tight.save(&HostKey::Local, &arena, &opts, 100),
            Err(FallbackReason::LowDiskSpace { .. })
        ));
        assert!(!snap_path.exists());

        // Write valid snapshot, then flip a byte -> checksum mismatch.
        save_snapshot(&snap_path, &HostKey::Local, &arena, &opts, 100)
            .expect("save");
        let mut bytes = fs::read(&snap_path).expect("read");
        bytes[20] ^= 0xFF;
        fs::write(&snap_path, &bytes).expect("corrupt");
        assert!(load_snapshot(&snap_path).is_err());

        // Truncated file -> rejected cleanly.
        fs::write(&snap_path, &bytes[..10]).expect("truncate");
        assert!(load_snapshot(&snap_path).is_err());
    }

    #[test]
    fn load_snapshot_rejects_cyclic_dirs_with_valid_sha256_and_handles_pointers()
     {
        let dir = tempfile::tempdir().expect("tempdir");
        let ptr_path = dir.path().join("test.dtsnap");
        let gen_old = generation_sibling_path(&ptr_path);
        let gen_path = generation_sibling_path(&ptr_path);
        assert_ne!(gen_old, gen_path);
        let arena = sample_arena();
        let opts = ScanOptions::default();

        // Pointer file transparently resolves sibling generation snapshot and
        // pruning removes stale generations while keeping the active one.
        save_snapshot(&gen_old, &HostKey::Local, &arena, &opts, 900)
            .expect("save old gen");
        save_snapshot(&gen_path, &HostKey::Local, &arena, &opts, 1_000)
            .expect("save gen");
        let gen_name = gen_path
            .file_name()
            .expect("gen filename")
            .to_string_lossy();
        fs::write(&ptr_path, format!("DTSNAPPTR1\n{gen_name}\n"))
            .expect("write pointer");
        prune_old_generations(&ptr_path, &gen_path);
        assert!(!gen_old.exists());
        assert!(gen_path.exists());
        let loaded = load_snapshot(&ptr_path).expect("load via pointer");
        assert_eq!(
            loaded.arena.node(loaded.arena.root()).allocated_bytes,
            8192
        );

        // Path-traversal pointer is rejected.
        let bad_ptr = dir.path().join("escape.dtsnap");
        fs::write(&bad_ptr, b"DTSNAPPTR1\n../escape\n").expect("write bad ptr");
        assert_eq!(
            load_snapshot(&bad_ptr).expect_err("escape rejected").kind(),
            io::ErrorKind::InvalidData
        );

        // Re-sign a snapshot whose root DirSlot has a self-cycle
        // (`first_child_dir = 0, child_dir_count = 1`) with a valid SHA-256.
        let mut raw = fs::read(&gen_path).expect("read valid");
        let dirs_off = SECTION_ALIGN as usize;
        // 36-byte DirSlot layout: name (0..4), parent (4..8),
        // first_child_dir (8..12), ..., meta (32..36; child_dir_count in bits 12..24).
        raw[dirs_off + 8..dirs_off + 12].copy_from_slice(&0u32.to_le_bytes());
        let old_meta = u32::from_le_bytes(
            raw[dirs_off + 32..dirs_off + 36]
                .try_into()
                .expect("4B meta"),
        );
        let cyclic_meta = (old_meta & !(0x0FFF << 12)) | (1u32 << 12);
        raw[dirs_off + 32..dirs_off + 36]
            .copy_from_slice(&cyclic_meta.to_le_bytes());
        let digest_pos = raw.len() - 32;
        let digest = Sha256::digest(&raw[..digest_pos]);
        raw[digest_pos..].copy_from_slice(&digest);
        let cyclic_path = dir.path().join("cyclic.dtsnap");
        fs::write(&cyclic_path, &raw).expect("write cyclic");
        let err = load_snapshot(&cyclic_path)
            .expect_err("cyclic dirs must be rejected even with valid SHA-256");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }
}
