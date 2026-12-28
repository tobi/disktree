//! Persistent Protobuf cache database backed by `redb`.
//!
//! Models each host's full canonical filesystem tree rooted at `/` (or Windows
//! volume roots). Partial scans of any subdirectory graft into the host tree
//! as adaptive Protobuf `SubtreeChunk`s, enabling:
//!
//! - O(1) skip checks for fresh subtrees during wider scans,
//! - sub-millisecond narrowing queries into already-scanned descendants,
//! - targeted subtree invalidation (preserving untouched fresh siblings),
//! - automatic graceful fallback on `ENOSPC`, `EROFS`, `EACCES`, low free
//!   space, or corrupt DB files.

use std::io;
use std::path::{Component, MAIN_SEPARATOR, Path, PathBuf};

#[cfg(feature = "cache-db")]
use redb::{
    Database, ReadableTable as _, ReadableTableMetadata as _, TableDefinition,
};
use rustc_hash::{FxHashMap, FxHashSet};

#[cfg(feature = "cache-db")]
use crate::mounts::check_cache_headroom;
#[cfg(feature = "cache-db")]
use crate::proto::{
    CODEC_LZ4, Coverage, DbHeader, DirIndexEntry, FORMAT_VERSION,
    HardlinkIndex, HostRecord, SubtreeChunk, decode_framed,
    decode_subtree_chunk, decode_subtree_chunk_into, encode_framed,
    encode_subtree_chunk_with_hardlinks,
};
#[cfg(feature = "cache-db")]
use crate::tree::NodeId;
use crate::tree::TreeArena;
use crate::types::{
    CachePolicy, CacheStats, FallbackReason, Freshness, HostKey, ScanOptions,
};
#[cfg(feature = "cache-db")]
use crate::types::{SubtreeStatus, unix_now};

/// Cap `redb`'s userspace page cache at 32 MiB instead of its 1 GiB default
/// (`~921 MiB` read + `~102 MiB` write heap cache). The OS page cache already
/// caches `scan-cache.redb` in reclaimable kernel memory; pinning 1 GiB in
/// process heap more than doubles peak RSS/footprint on full-disk scans.
#[cfg(feature = "cache-db")]
const REDB_CACHE_SIZE_BYTES: usize = 32 * 1024 * 1024;

/// Directories with at least this many nodes become independent shards so
/// partial updates never rewrite unrelated subtrees.
#[cfg(feature = "cache-db")]
const SHARD_NODE_THRESHOLD: u32 = 2_048;

/// Shallow directories (depth <= 2 from scan root) with at least this many
/// nodes also become shards so top-level folders (e.g. `~/Downloads`, `~/src`)
/// can be skipped or invalidated independently.
#[cfg(feature = "cache-db")]
const SHALLOW_SHARD_DEPTH: usize = 2;
#[cfg(feature = "cache-db")]
const SHALLOW_SHARD_MIN_NODES: u32 = 64;

#[cfg(feature = "cache-db")]
const META_TABLE: TableDefinition<'_, &str, &[u8]> =
    TableDefinition::new("meta");
#[cfg(feature = "cache-db")]
const HOSTS_TABLE: TableDefinition<'_, &str, &[u8]> =
    TableDefinition::new("hosts");
#[cfg(feature = "cache-db")]
const PATH_TO_DIR_TABLE: TableDefinition<'_, (&str, &str), u64> =
    TableDefinition::new("path_to_dir");
#[cfg(feature = "cache-db")]
const DIR_INDEX_TABLE: TableDefinition<'_, (&str, u64), &[u8]> =
    TableDefinition::new("dir_index");
#[cfg(feature = "cache-db")]
const DIR_CHILDREN_TABLE: TableDefinition<'_, (&str, u64, u64), ()> =
    TableDefinition::new("dir_children");
#[cfg(feature = "cache-db")]
const CHUNKS_TABLE: TableDefinition<'_, (&str, u64), &[u8]> =
    TableDefinition::new("chunks");

/// Result of reading a cached subtree from [`CacheDb`].
#[derive(Debug)]
pub struct CachedSubtree {
    pub arena: TreeArena,
    pub freshness: Freshness,
}

/// Partition of cached subdirectories below a scan root into fresh (skip) and
/// stale (defer behind unscanned/missing directories, oldest first).
#[derive(Clone, Debug, Default)]
pub struct SubtreeCatalog {
    /// Fresh cached shards (`path -> dir_id`), safe to graft without walking.
    pub fresh: FxHashMap<PathBuf, u64>,
    /// Stale cached shards (`path -> scanned_at_unix`), refreshed after
    /// unscanned directories.
    pub stale: FxHashMap<PathBuf, u64>,
}

/// Summary of an invalidation operation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InvalidateReport {
    pub invalidated_dirs: u64,
    pub touched_ancestors: u64,
}

/// Persistent (or temporary-file) cache database handle.
#[derive(Debug)]
pub struct CacheDb {
    #[cfg(feature = "cache-db")]
    db: Database,
    path: PathBuf,
    temp_file: bool,
    #[cfg(feature = "cache-db")]
    min_free_headroom: u64,
}

impl Drop for CacheDb {
    fn drop(&mut self) {
        if self.temp_file {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

impl CacheDb {
    /// Open or create a persistent cache DB at `path`, checking free-space
    /// headroom first.
    #[cfg(feature = "cache-db")]
    pub fn open(
        path: PathBuf,
        min_free_headroom: u64,
        temp_file: bool,
    ) -> Result<Self, FallbackReason> {
        check_cache_headroom(&path, min_free_headroom)?;

        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
            && let Err(err) = std::fs::create_dir_all(parent)
        {
            return Err(classify_io_error(&err));
        }

        let db = match Database::builder()
            .set_cache_size(REDB_CACHE_SIZE_BYTES)
            .create(&path)
        {
            Ok(db) => db,
            Err(err) => return Err(classify_redb_error(&err.into())),
        };

        let instance = Self {
            db,
            path,
            temp_file,
            min_free_headroom,
        };
        instance.init_schema()?;
        Ok(instance)
    }

    #[cfg(not(feature = "cache-db"))]
    pub fn open(
        _path: PathBuf,
        _min_free_headroom: u64,
        _temp_file: bool,
    ) -> Result<Self, FallbackReason> {
        Err(FallbackReason::DatabaseUnavailable {
            detail: "compiled without cache-db feature".to_owned(),
        })
    }

    /// Create an ephemeral cache DB in the OS temp directory (deleted on drop).
    pub fn open_temp(min_free_headroom: u64) -> Result<Self, FallbackReason> {
        let pid = std::process::id();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let path = std::env::temp_dir()
            .join(format!("disktree-cache-{pid}-{nanos}.redb"));
        Self::open(path, min_free_headroom, true)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub const fn is_temp(&self) -> bool {
        self.temp_file
    }

    #[cfg(feature = "cache-db")]
    fn init_schema(&self) -> Result<(), FallbackReason> {
        let txn = self
            .db
            .begin_write()
            .map_err(|e| classify_redb_error(&e.into()))?;
        {
            let mut meta = txn
                .open_table(META_TABLE)
                .map_err(|e| classify_redb_error(&e.into()))?;
            let _ = txn
                .open_table(HOSTS_TABLE)
                .map_err(|e| classify_redb_error(&e.into()))?;
            let _ = txn
                .open_table(PATH_TO_DIR_TABLE)
                .map_err(|e| classify_redb_error(&e.into()))?;
            let _ = txn
                .open_table(DIR_INDEX_TABLE)
                .map_err(|e| classify_redb_error(&e.into()))?;
            let _ = txn
                .open_table(DIR_CHILDREN_TABLE)
                .map_err(|e| classify_redb_error(&e.into()))?;
            let _ = txn
                .open_table(CHUNKS_TABLE)
                .map_err(|e| classify_redb_error(&e.into()))?;

            let existing = meta
                .get("header")
                .map_err(|e| classify_redb_error(&e.into()))?
                .map(|v| v.value().to_vec());

            if let Some(bytes) = existing {
                let header: DbHeader = decode_framed(&bytes).map_err(|e| {
                    FallbackReason::DatabaseUnavailable {
                        detail: format!("corrupt cache header: {e}"),
                    }
                })?;
                if header.format_version != FORMAT_VERSION {
                    return Err(FallbackReason::DatabaseUnavailable {
                        detail: format!(
                            "incompatible cache format version {} (expected {})",
                            header.format_version, FORMAT_VERSION
                        ),
                    });
                }
            } else {
                let header = DbHeader {
                    format_version: FORMAT_VERSION,
                    created_at_unix: unix_now(),
                    codec: u32::from(CODEC_LZ4),
                };
                let bytes = encode_framed(&header);
                meta.insert("header", bytes.as_slice())
                    .map_err(|e| classify_redb_error(&e.into()))?;
                meta.insert("next_id", 1u64.to_le_bytes().as_slice())
                    .map_err(|e| classify_redb_error(&e.into()))?;
            }
        }
        txn.commit().map_err(|e| classify_redb_error(&e.into()))?;
        Ok(())
    }

    /// Persist a scanned [`TreeArena`] into the host's whole-filesystem tree,
    /// replacing any previous data strictly at or beneath `arena.root_path()`.
    #[cfg(feature = "cache-db")]
    pub fn store_subtree(
        &self,
        host: &HostKey,
        arena: &TreeArena,
        options: &ScanOptions,
        scanned_at: u64,
    ) -> Result<(), FallbackReason> {
        self.store_subtrees_batch(host, &[arena], options, scanned_at)
    }

    /// Persist a batch of completed subtrees inside a single `redb` write
    /// transaction (used for cadence-based incremental checkpointing during
    /// long walks so interrupted scans resume from already-finished folders).
    #[cfg(feature = "cache-db")]
    pub fn store_subtrees_batch(
        &self,
        host: &HostKey,
        arenas: &[&TreeArena],
        options: &ScanOptions,
        scanned_at: u64,
    ) -> Result<(), FallbackReason> {
        let host_key = host.as_db_key();
        let planned: Vec<(String, Vec<NodeId>, &TreeArena)> = arenas
            .iter()
            .filter_map(|&arena| {
                let canonical_root = cache_key(arena.root_path())?;
                let counts = arena.dir_subtree_counts();
                let shard_nodes = choose_shard_roots(arena, &counts);
                Some((canonical_root, shard_nodes, arena))
            })
            .collect();
        if planned.is_empty() {
            return Ok(());
        }
        check_cache_headroom(&self.path, self.min_free_headroom)?;

        let txn = self
            .db
            .begin_write()
            .map_err(|e| classify_redb_error(&e.into()))?;
        {
            let mut meta = txn
                .open_table(META_TABLE)
                .map_err(|e| classify_redb_error(&e.into()))?;
            let mut hosts = txn
                .open_table(HOSTS_TABLE)
                .map_err(|e| classify_redb_error(&e.into()))?;
            let mut path_to_dir = txn
                .open_table(PATH_TO_DIR_TABLE)
                .map_err(|e| classify_redb_error(&e.into()))?;
            let mut dir_index = txn
                .open_table(DIR_INDEX_TABLE)
                .map_err(|e| classify_redb_error(&e.into()))?;
            let mut dir_children = txn
                .open_table(DIR_CHILDREN_TABLE)
                .map_err(|e| classify_redb_error(&e.into()))?;
            let mut chunks = txn
                .open_table(CHUNKS_TABLE)
                .map_err(|e| classify_redb_error(&e.into()))?;

            let mut next_id = read_next_id(&meta)?;

            // Upsert host record once per batch transaction.
            let host_record = make_host_record(host, &host_key, scanned_at);
            let host_bytes = encode_framed(&host_record);
            hosts
                .insert(host_key.as_str(), host_bytes.as_slice())
                .map_err(|e| classify_redb_error(&e.into()))?;

            let coverage = if options.max_depth.is_some() {
                Coverage::Shallow as u32
            } else {
                Coverage::Complete as u32
            };
            let max_depth_u32 = options
                .max_depth
                .map_or(0, |d| d.min(u32::MAX as usize) as u32);

            for (canonical_root, shard_nodes, arena) in planned {
                let mut known_dirs: FxHashMap<String, u64> =
                    FxHashMap::default();
                // Ensure ancestor chain exists from filesystem root down to
                // `canonical_root`.
                let root_dir_id = ensure_ancestor_chain(
                    &host_key,
                    &canonical_root,
                    &mut next_id,
                    &mut known_dirs,
                    &mut path_to_dir,
                    &mut dir_index,
                    &mut dir_children,
                )?;

                // Remove old descendants and old chunk(s) under `root_dir_id`
                // so deleted directories never linger as ghost shards.
                purge_descendants(
                    &host_key,
                    &canonical_root,
                    root_dir_id,
                    &mut path_to_dir,
                    &mut dir_index,
                    &mut dir_children,
                    &mut chunks,
                )?;

                // Index hardlinks once per arena instead of rebuilding a map
                // over all hardlinks for every shard (`O(shards * hardlinks)`).
                let hardlink_index = HardlinkIndex::from_arena(arena);

                // Resolve normalized shard paths top-down from `canonical_root`
                // once without running `fs::canonicalize` per shard.
                let mut node_paths: FxHashMap<NodeId, String> =
                    FxHashMap::with_capacity_and_hasher(
                        shard_nodes.len(),
                        rustc_hash::FxBuildHasher,
                    );
                node_paths.insert(arena.root(), canonical_root);

                // Allocate deterministic dir_ids and chunk_ids for every shard
                // root in this arena.
                let mut node_to_dir_id: FxHashMap<NodeId, u64> =
                    FxHashMap::with_capacity_and_hasher(
                        shard_nodes.len(),
                        rustc_hash::FxBuildHasher,
                    );
                let mut node_to_chunk_id: FxHashMap<NodeId, u64> =
                    FxHashMap::with_capacity_and_hasher(
                        shard_nodes.len(),
                        rustc_hash::FxBuildHasher,
                    );
                node_to_dir_id.insert(arena.root(), root_dir_id);
                node_to_chunk_id.insert(arena.root(), alloc_id(&mut next_id));

                let canonical_root_ref = node_paths[&arena.root()].clone();
                for &shard_node in &shard_nodes {
                    if shard_node == arena.root() {
                        continue;
                    }
                    let shard_path = normalized_node_path(
                        arena,
                        shard_node,
                        &canonical_root_ref,
                        &mut node_paths,
                    );
                    let dir_id = if let Some(existing) = path_to_dir
                        .get((host_key.as_str(), shard_path.as_str()))
                        .map_err(|e| classify_redb_error(&e.into()))?
                        .map(|v| v.value())
                    {
                        existing
                    } else {
                        alloc_id(&mut next_id)
                    };
                    node_to_dir_id.insert(shard_node, dir_id);
                    node_to_chunk_id.insert(shard_node, alloc_id(&mut next_id));
                }

                let root_parent_id = dir_index
                    .get((host_key.as_str(), root_dir_id))
                    .map_err(|e| classify_redb_error(&e.into()))?
                    .and_then(|v| {
                        decode_framed::<DirIndexEntry>(v.value()).ok()
                    })
                    .map_or(0, |entry| entry.parent_id);

                for &shard_node in &shard_nodes {
                    let dir_id = node_to_dir_id[&shard_node];
                    let chunk_id = node_to_chunk_id[&shard_node];
                    let shard_path = &node_paths[&shard_node];

                    let parent_dir_id = if shard_node == arena.root() {
                        root_parent_id
                    } else {
                        let parent_path = parent_normalized_path(shard_path);
                        match parent_path {
                            Some(p) => ensure_ancestor_chain(
                                &host_key,
                                &p,
                                &mut next_id,
                                &mut known_dirs,
                                &mut path_to_dir,
                                &mut dir_index,
                                &mut dir_children,
                            )?,
                            None => 0,
                        }
                    };

                    // Encode chunk stopping at nested shard roots.
                    let chunk = encode_subtree_chunk_with_hardlinks(
                        arena,
                        shard_node,
                        chunk_id,
                        dir_id,
                        scanned_at,
                        &node_to_dir_id,
                        &hardlink_index,
                    );
                    let chunk_bytes = encode_framed(&chunk);
                    chunks
                        .insert(
                            (host_key.as_str(), chunk_id),
                            chunk_bytes.as_slice(),
                        )
                        .map_err(|e| classify_redb_error(&e.into()))?;

                    let node = arena.node(shard_node);
                    let dir_ts = if node.scanned_at > 0 {
                        node.scanned_at
                    } else {
                        scanned_at
                    };
                    let entry = DirIndexEntry {
                        dir_id,
                        parent_id: parent_dir_id,
                        name: leaf_name(shard_path).to_owned(),
                        scanned_at_unix: dir_ts,
                        coverage,
                        scanned_max_depth: max_depth_u32,
                        options_mask: options.cache_topology_mask(),
                        mount_dev: 0,
                        dir_mtime: node.modified,
                        chunk_id,
                        allocated_bytes: node.allocated_bytes,
                        apparent_bytes: node.apparent_bytes,
                        files: node.files,
                        dirs: node.dirs,
                        newest_mtime: node.modified,
                    };
                    let entry_bytes = encode_framed(&entry);

                    path_to_dir
                        .insert(
                            (host_key.as_str(), shard_path.as_str()),
                            dir_id,
                        )
                        .map_err(|e| classify_redb_error(&e.into()))?;
                    known_dirs.insert(shard_path.clone(), dir_id);
                    dir_index
                        .insert(
                            (host_key.as_str(), dir_id),
                            entry_bytes.as_slice(),
                        )
                        .map_err(|e| classify_redb_error(&e.into()))?;
                    if parent_dir_id != 0 {
                        dir_children
                            .insert(
                                (host_key.as_str(), parent_dir_id, dir_id),
                                (),
                            )
                            .map_err(|e| classify_redb_error(&e.into()))?;
                    }
                }
            }

            meta.insert("next_id", next_id.to_le_bytes().as_slice())
                .map_err(|e| classify_redb_error(&e.into()))?;
        }

        txn.commit().map_err(|e| classify_redb_error(&e.into()))?;
        Ok(())
    }

    #[cfg(not(feature = "cache-db"))]
    pub fn store_subtree(
        &self,
        _host: &HostKey,
        _arena: &TreeArena,
        _options: &ScanOptions,
        _scanned_at: u64,
    ) -> Result<(), FallbackReason> {
        Err(FallbackReason::DatabaseUnavailable {
            detail: "compiled without cache-db feature".to_owned(),
        })
    }

    #[cfg(not(feature = "cache-db"))]
    pub fn store_subtrees_batch(
        &self,
        _host: &HostKey,
        _arenas: &[&TreeArena],
        _options: &ScanOptions,
        _scanned_at: u64,
    ) -> Result<(), FallbackReason> {
        Err(FallbackReason::DatabaseUnavailable {
            detail: "compiled without cache-db feature".to_owned(),
        })
    }

    /// Load a cached subtree rooted at `root_path` (supporting direct hits,
    /// narrowing into a cached ancestor shard, and partial ancestor hits).
    #[cfg(feature = "cache-db")]
    pub fn load_subtree(
        &self,
        host: &HostKey,
        root_path: &Path,
        options: &ScanOptions,
        now: u64,
        policy: &CachePolicy,
    ) -> Result<Option<CachedSubtree>, FallbackReason> {
        let host_key = host.as_db_key();
        let Some(normalized) = cache_key(root_path) else {
            return Ok(None);
        };
        let ttl_secs = policy.ttl.as_secs();
        let max_stale_secs = policy.max_stale.map(|d| d.as_secs());

        let txn = self
            .db
            .begin_read()
            .map_err(|e| classify_redb_error(&e.into()))?;
        let path_to_dir = txn
            .open_table(PATH_TO_DIR_TABLE)
            .map_err(|e| classify_redb_error(&e.into()))?;
        let dir_index = txn
            .open_table(DIR_INDEX_TABLE)
            .map_err(|e| classify_redb_error(&e.into()))?;
        let dir_children = txn
            .open_table(DIR_CHILDREN_TABLE)
            .map_err(|e| classify_redb_error(&e.into()))?;
        let chunks = txn
            .open_table(CHUNKS_TABLE)
            .map_err(|e| classify_redb_error(&e.into()))?;

        // 1. Direct lookup on `normalized`.
        if let Some(dir_id) = path_to_dir
            .get((host_key.as_str(), normalized.as_str()))
            .map_err(|e| classify_redb_error(&e.into()))?
            .map(|v| v.value())
            && let Some(entry) = read_dir_entry(&dir_index, &host_key, dir_id)?
        {
            if entry.chunk_id != 0
                && is_entry_compatible(&entry, options)
                && !exceeds_max_stale(
                    entry.scanned_at_unix,
                    now,
                    max_stale_secs,
                )
            {
                let mut tracker = FreshnessTracker::default();
                let mut arena = load_shard_recursive(
                    &host_key,
                    &entry,
                    root_path.to_path_buf(),
                    now,
                    ttl_secs,
                    &dir_index,
                    &chunks,
                    &mut tracker,
                )?;
                arena.finish_building();
                arena
                    .aggregate(options.dedup_hardlinks, options.include_hidden);
                arena.sort_children(options.byte_metric());
                arena.refresh_statuses(now, ttl_secs);
                crate::tree::release_allocator_cache();
                return Ok(Some(CachedSubtree {
                    arena,
                    freshness: tracker.finish(),
                }));
            }

            // Stub or invalidated directory that still has cached descendants
            // (e.g. scanned `~/src` earlier, now querying `~`).
            if entry.coverage == Coverage::Stub as u32
                || entry.scanned_at_unix == 0
            {
                let mut partial = TreeArena::new(
                    root_path.to_path_buf(),
                    leaf_name(&normalized),
                );
                let partial_root = partial.root();
                partial.set_dir_status(partial_root, SubtreeStatus::Unscanned);
                let mut cached_dirs = 0u32;
                let mut oldest: Option<u64> = None;
                let mut newest: Option<u64> = None;
                let grafted = graft_cached_children(
                    &host_key,
                    dir_id,
                    partial.root(),
                    &mut partial,
                    options,
                    now,
                    ttl_secs,
                    max_stale_secs,
                    &dir_index,
                    &dir_children,
                    &chunks,
                    &mut cached_dirs,
                    &mut oldest,
                    &mut newest,
                )?;
                if grafted > 0 {
                    partial.finish_building();
                    partial.aggregate(
                        options.dedup_hardlinks,
                        options.include_hidden,
                    );
                    partial.sort_children(options.byte_metric());
                    partial.refresh_statuses(now, ttl_secs);
                    crate::tree::release_allocator_cache();
                    return Ok(Some(CachedSubtree {
                        arena: partial,
                        freshness: Freshness::Partial {
                            cached_dirs,
                            missing_dirs: 1,
                            oldest_at: oldest,
                            newest_at: newest,
                        },
                    }));
                }
            }
        }

        // 2. Narrowing lookup: walk up ancestors to find a cached shard that
        //    contains `normalized` inside its chunk.
        let mut cursor = normalized;
        let mut rel_parts: Vec<String> = Vec::new();
        while let Some(parent) = parent_normalized_path(&cursor) {
            rel_parts.push(leaf_name(&cursor).to_owned());
            if let Some(anc_id) = path_to_dir
                .get((host_key.as_str(), parent.as_str()))
                .map_err(|e| classify_redb_error(&e.into()))?
                .map(|v| v.value())
                && let Some(entry) =
                    read_dir_entry(&dir_index, &host_key, anc_id)?
                && entry.chunk_id != 0
                && is_entry_compatible(&entry, options)
                && !exceeds_max_stale(
                    entry.scanned_at_unix,
                    now,
                    max_stale_secs,
                )
            {
                let mut tracker = FreshnessTracker::default();
                let anc_arena = load_shard_recursive(
                    &host_key,
                    &entry,
                    PathBuf::from(&parent),
                    now,
                    ttl_secs,
                    &dir_index,
                    &chunks,
                    &mut tracker,
                )?;
                rel_parts.reverse();
                if let Some(target_node) = anc_arena
                    .find_relative(rel_parts.iter().map(String::as_str))
                    // Found by the name it is displayed as, which may stand
                    // for another one.
                    && !has_lossy_name(&anc_arena, target_node)
                {
                    let mut sub = anc_arena.extract_subtree(target_node);
                    drop(anc_arena);
                    sub.root_path = root_path.to_path_buf();
                    sub.finish_building();
                    sub.aggregate(
                        options.dedup_hardlinks,
                        options.include_hidden,
                    );
                    sub.sort_children(options.byte_metric());
                    sub.refresh_statuses(now, ttl_secs);
                    crate::tree::release_allocator_cache();
                    return Ok(Some(CachedSubtree {
                        arena: sub,
                        freshness: tracker.finish(),
                    }));
                }
                // Found the containing shard and the path wasn't in it.
                return Ok(None);
            }
            cursor = parent;
        }

        Ok(None)
    }

    #[cfg(not(feature = "cache-db"))]
    pub const fn load_subtree(
        &self,
        _host: &HostKey,
        _root_path: &Path,
        _options: &ScanOptions,
        _now: u64,
        _policy: &CachePolicy,
    ) -> Result<Option<CachedSubtree>, FallbackReason> {
        Ok(None)
    }

    /// Preload the map of fresh cached shard paths strictly beneath `root_path`
    /// so a live walk can skip them with a lock-free O(1) lookup.
    /// Classify all cached shards strictly beneath `root_path` into fresh
    /// (<= TTL, skip via [`Self::load_shard_by_dir_id`]) and stale (> TTL,
    /// defer behind unscanned directories and refresh oldest-first).
    #[cfg(feature = "cache-db")]
    pub fn cached_subtrees_below(
        &self,
        host: &HostKey,
        root_path: &Path,
        options: &ScanOptions,
        now: u64,
        ttl_secs: u64,
        exclude: &FxHashSet<PathBuf>,
    ) -> Result<SubtreeCatalog, FallbackReason> {
        let host_key = host.as_db_key();
        let normalized_root = normalize_path(root_path);
        // Keys are native paths, so the separator is the platform's: `\` on
        // Windows, where a `/` here would match no cached descendant. A root
        // (`/`, `\\?\C:\`) already ends in one.
        let prefix = if normalized_root.ends_with(MAIN_SEPARATOR) {
            normalized_root
        } else {
            format!("{normalized_root}{MAIN_SEPARATOR}")
        };

        let txn = self
            .db
            .begin_read()
            .map_err(|e| classify_redb_error(&e.into()))?;
        let path_to_dir = txn
            .open_table(PATH_TO_DIR_TABLE)
            .map_err(|e| classify_redb_error(&e.into()))?;
        let dir_index = txn
            .open_table(DIR_INDEX_TABLE)
            .map_err(|e| classify_redb_error(&e.into()))?;

        let mut catalog = SubtreeCatalog::default();
        let start = (host_key.as_str(), prefix.as_str());
        let iter = path_to_dir
            .range(start..)
            .map_err(|e| classify_redb_error(&e.into()))?;

        for item in iter {
            let (key, val) =
                item.map_err(|e| classify_redb_error(&e.into()))?;
            let (entry_host, entry_path) = key.value();
            if entry_host != host_key || !entry_path.starts_with(&prefix) {
                break;
            }
            let dir_id = val.value();
            let path_buf = PathBuf::from(entry_path);
            if exclude
                .iter()
                .any(|ex| path_buf.starts_with(ex) || ex.starts_with(&path_buf))
            {
                continue;
            }
            if let Some(entry) = read_dir_entry(&dir_index, &host_key, dir_id)?
                && entry.chunk_id != 0
                && entry.scanned_at_unix > 0
                && is_entry_compatible(&entry, options)
            {
                if now.saturating_sub(entry.scanned_at_unix) <= ttl_secs {
                    catalog.fresh.insert(path_buf, dir_id);
                } else {
                    catalog.stale.insert(path_buf, entry.scanned_at_unix);
                }
            }
        }

        Ok(catalog)
    }

    #[cfg(not(feature = "cache-db"))]
    pub fn cached_subtrees_below(
        &self,
        _host: &HostKey,
        _root_path: &Path,
        _options: &ScanOptions,
        _now: u64,
        _ttl_secs: u64,
        _exclude: &FxHashSet<PathBuf>,
    ) -> Result<SubtreeCatalog, FallbackReason> {
        Ok(SubtreeCatalog::default())
    }

    /// Preload the map of fresh (`<= ttl_secs`) cached shard `dir_id`s
    /// strictly beneath `root_path` so the parallel walker can skip them
    /// lock-free.
    pub fn fresh_subtrees_below(
        &self,
        host: &HostKey,
        root_path: &Path,
        options: &ScanOptions,
        now: u64,
        ttl_secs: u64,
        exclude: &FxHashSet<PathBuf>,
    ) -> Result<FxHashMap<PathBuf, u64>, FallbackReason> {
        self.cached_subtrees_below(
            host, root_path, options, now, ttl_secs, exclude,
        )
        .map(|catalog| catalog.fresh)
    }

    /// Load a single shard by `dir_id` (used when grafting a skipped fresh
    /// subtree during a wider walk).
    #[cfg(feature = "cache-db")]
    pub fn load_shard_by_dir_id(
        &self,
        host: &HostKey,
        dir_id: u64,
        root_path: PathBuf,
        now: u64,
        ttl_secs: u64,
    ) -> Result<Option<TreeArena>, FallbackReason> {
        let host_key = host.as_db_key();
        let txn = self
            .db
            .begin_read()
            .map_err(|e| classify_redb_error(&e.into()))?;
        let dir_index = txn
            .open_table(DIR_INDEX_TABLE)
            .map_err(|e| classify_redb_error(&e.into()))?;
        let chunks = txn
            .open_table(CHUNKS_TABLE)
            .map_err(|e| classify_redb_error(&e.into()))?;

        let Some(entry) = read_dir_entry(&dir_index, &host_key, dir_id)? else {
            return Ok(None);
        };
        if entry.chunk_id == 0 {
            return Ok(None);
        }
        let mut tracker = FreshnessTracker::default();
        let arena = load_shard_recursive(
            &host_key,
            &entry,
            root_path,
            now,
            ttl_secs,
            &dir_index,
            &chunks,
            &mut tracker,
        )?;
        Ok(Some(arena))
    }

    #[cfg(not(feature = "cache-db"))]
    pub fn load_shard_by_dir_id(
        &self,
        _host: &HostKey,
        _dir_id: u64,
        _root_path: PathBuf,
        _now: u64,
        _ttl_secs: u64,
    ) -> Result<Option<TreeArena>, FallbackReason> {
        Ok(None)
    }

    /// Mark one or more paths dirty in the cache (e.g. after files were
    /// deleted), invalidating the target subtrees and their ancestor rollups
    /// while preserving untouched fresh sibling shards.
    #[cfg(feature = "cache-db")]
    pub fn invalidate(
        &self,
        host: &HostKey,
        paths: &[PathBuf],
    ) -> Result<InvalidateReport, FallbackReason> {
        // Invalidating discards cached chunks. The headroom threshold for
        // adding data must not keep a deleted path fresh across a restart.
        let host_key = host.as_db_key();
        let mut report = InvalidateReport::default();

        let txn = self
            .db
            .begin_write()
            .map_err(|e| classify_redb_error(&e.into()))?;
        {
            let mut path_to_dir = txn
                .open_table(PATH_TO_DIR_TABLE)
                .map_err(|e| classify_redb_error(&e.into()))?;
            let mut dir_index = txn
                .open_table(DIR_INDEX_TABLE)
                .map_err(|e| classify_redb_error(&e.into()))?;
            let mut dir_children = txn
                .open_table(DIR_CHILDREN_TABLE)
                .map_err(|e| classify_redb_error(&e.into()))?;
            let mut chunks = txn
                .open_table(CHUNKS_TABLE)
                .map_err(|e| classify_redb_error(&e.into()))?;

            for raw_path in paths {
                let normalized = normalize_potentially_deleted_path(raw_path);

                // Find either the exact directory or its nearest indexed
                // containing shard.
                let mut target_dir_id = path_to_dir
                    .get((host_key.as_str(), normalized.as_str()))
                    .map_err(|e| classify_redb_error(&e.into()))?
                    .map(|v| v.value());

                if target_dir_id.is_none() {
                    let mut cursor = normalized.clone();
                    while let Some(parent) = parent_normalized_path(&cursor) {
                        if let Some(id) = path_to_dir
                            .get((host_key.as_str(), parent.as_str()))
                            .map_err(|e| classify_redb_error(&e.into()))?
                            .map(|v| v.value())
                        {
                            target_dir_id = Some(id);
                            break;
                        }
                        cursor = parent;
                    }
                }

                let Some(dir_id) = target_dir_id else {
                    continue;
                };

                // Purge cached descendants strictly beneath `dir_id` if `dir_id`
                // matches `normalized` exactly (if we fell back to a parent
                // shard, we only dirty that parent shard without wiping
                // unrelated indexed child shards).
                let exact_match = path_to_dir
                    .get((host_key.as_str(), normalized.as_str()))
                    .map_err(|e| classify_redb_error(&e.into()))?
                    .is_some();

                if exact_match {
                    let removed = purge_descendants(
                        &host_key,
                        &normalized,
                        dir_id,
                        &mut path_to_dir,
                        &mut dir_index,
                        &mut dir_children,
                        &mut chunks,
                    )?;
                    report.invalidated_dirs += removed;
                }

                // Mark the target entry itself dirty (timestamp = 0).
                if let Some(mut entry) =
                    read_dir_entry(&dir_index, &host_key, dir_id)?
                {
                    if entry.chunk_id != 0 {
                        let _ = chunks
                            .remove((host_key.as_str(), entry.chunk_id))
                            .map_err(|e| classify_redb_error(&e.into()))?;
                        entry.chunk_id = 0;
                    }
                    entry.scanned_at_unix = 0;
                    entry.coverage = Coverage::Stub as u32;
                    let parent_id = entry.parent_id;
                    let bytes = encode_framed(&entry);
                    dir_index
                        .insert((host_key.as_str(), dir_id), bytes.as_slice())
                        .map_err(|e| classify_redb_error(&e.into()))?;
                    report.invalidated_dirs += 1;

                    // Mark ancestors stale so a wider scan doesn't skip the
                    // parent while keeping untouched sibling shards fresh.
                    let mut anc_id = parent_id;
                    while anc_id != 0 {
                        let Some(mut anc) =
                            read_dir_entry(&dir_index, &host_key, anc_id)?
                        else {
                            break;
                        };
                        let next_parent = anc.parent_id;
                        if anc.scanned_at_unix != 0 {
                            anc.scanned_at_unix = 0;
                            let bytes = encode_framed(&anc);
                            dir_index
                                .insert(
                                    (host_key.as_str(), anc_id),
                                    bytes.as_slice(),
                                )
                                .map_err(|e| classify_redb_error(&e.into()))?;
                            report.touched_ancestors += 1;
                        }
                        anc_id = next_parent;
                    }
                }
            }
        }
        txn.commit().map_err(|e| classify_redb_error(&e.into()))?;
        Ok(report)
    }

    #[cfg(not(feature = "cache-db"))]
    pub fn invalidate(
        &self,
        _host: &HostKey,
        _paths: &[PathBuf],
    ) -> Result<InvalidateReport, FallbackReason> {
        Ok(InvalidateReport::default())
    }

    /// Return cache statistics (file size, indexed dirs, chunk count).
    #[cfg(feature = "cache-db")]
    pub fn stats(&self) -> Result<CacheStats, FallbackReason> {
        let db_bytes = std::fs::metadata(&self.path).map_or(0, |m| m.len());
        let txn = self
            .db
            .begin_read()
            .map_err(|e| classify_redb_error(&e.into()))?;
        let hosts = txn
            .open_table(HOSTS_TABLE)
            .map_err(|e| classify_redb_error(&e.into()))?
            .len()
            .map_err(|e| classify_redb_error(&e.into()))?;
        let indexed_dirs = txn
            .open_table(DIR_INDEX_TABLE)
            .map_err(|e| classify_redb_error(&e.into()))?
            .len()
            .map_err(|e| classify_redb_error(&e.into()))?;
        let chunks = txn
            .open_table(CHUNKS_TABLE)
            .map_err(|e| classify_redb_error(&e.into()))?
            .len()
            .map_err(|e| classify_redb_error(&e.into()))?;
        Ok(CacheStats {
            db_path: Some(self.path.clone()),
            db_bytes,
            hosts,
            indexed_dirs,
            chunks,
        })
    }

    #[cfg(not(feature = "cache-db"))]
    pub fn stats(&self) -> Result<CacheStats, FallbackReason> {
        Ok(CacheStats::default())
    }

    /// Delete every cached host, directory index entry, and chunk.
    #[cfg(feature = "cache-db")]
    pub fn clear(&self) -> Result<(), FallbackReason> {
        let txn = self
            .db
            .begin_write()
            .map_err(|e| classify_redb_error(&e.into()))?;
        {
            for table_fn in [
                clear_str_bytes_table(&txn, HOSTS_TABLE),
                clear_path_table(&txn),
                clear_dir_index_table(&txn),
                clear_dir_children_table(&txn),
                clear_chunks_table(&txn),
            ] {
                table_fn?;
            }
        }
        txn.commit().map_err(|e| classify_redb_error(&e.into()))?;
        Ok(())
    }

    #[cfg(not(feature = "cache-db"))]
    pub const fn clear(&self) -> Result<(), FallbackReason> {
        Ok(())
    }

    /// Prune cached chunks older than `max_age` seconds.
    #[cfg(feature = "cache-db")]
    pub fn prune_older_than(
        &self,
        now: u64,
        max_age_secs: u64,
    ) -> Result<u64, FallbackReason> {
        let mut pruned = 0u64;
        let txn = self
            .db
            .begin_write()
            .map_err(|e| classify_redb_error(&e.into()))?;
        {
            let mut dir_index = txn
                .open_table(DIR_INDEX_TABLE)
                .map_err(|e| classify_redb_error(&e.into()))?;
            let mut chunks = txn
                .open_table(CHUNKS_TABLE)
                .map_err(|e| classify_redb_error(&e.into()))?;

            let mut expired: Vec<(String, u64, DirIndexEntry)> = Vec::new();
            {
                let iter = dir_index
                    .iter()
                    .map_err(|e| classify_redb_error(&e.into()))?;
                for item in iter {
                    let (key, val) =
                        item.map_err(|e| classify_redb_error(&e.into()))?;
                    let (host, dir_id) = key.value();
                    let Ok(entry) = decode_framed::<DirIndexEntry>(val.value())
                    else {
                        continue;
                    };
                    if entry.chunk_id != 0
                        && now.saturating_sub(entry.scanned_at_unix)
                            > max_age_secs
                    {
                        expired.push((host.to_owned(), dir_id, entry));
                    }
                }
            }

            for (host, dir_id, mut entry) in expired {
                let _ = chunks
                    .remove((host.as_str(), entry.chunk_id))
                    .map_err(|e| classify_redb_error(&e.into()))?;
                entry.chunk_id = 0;
                entry.scanned_at_unix = 0;
                entry.coverage = Coverage::Stub as u32;
                let bytes = encode_framed(&entry);
                dir_index
                    .insert((host.as_str(), dir_id), bytes.as_slice())
                    .map_err(|e| classify_redb_error(&e.into()))?;
                pruned += 1;
            }
        }
        txn.commit().map_err(|e| classify_redb_error(&e.into()))?;
        Ok(pruned)
    }

    #[cfg(not(feature = "cache-db"))]
    pub const fn prune_older_than(
        &self,
        _now: u64,
        _max_age_secs: u64,
    ) -> Result<u64, FallbackReason> {
        Ok(0)
    }
}

/// Choose which directories in `arena` become independent shards.
#[cfg(feature = "cache-db")]
fn choose_shard_roots(arena: &TreeArena, counts: &[u32]) -> Vec<NodeId> {
    let mut shards = vec![arena.root()];
    let mut stack: Vec<(NodeId, usize)> =
        arena.children(arena.root()).map(|kid| (kid, 1)).collect();

    while let Some((node_id, depth)) = stack.pop() {
        let node = arena.node(node_id);
        // A shard is found by its path, and no path at or beneath a lossy
        // name is a key (see `cache_key`): it stays in the shard above.
        if !node.is_dir() || node.lossy_name() {
            continue;
        }
        let count = counts[node_id.dir_index() as usize];
        let is_shallow_shard =
            depth <= SHALLOW_SHARD_DEPTH && count >= SHALLOW_SHARD_MIN_NODES;
        let is_large_shard = count >= SHARD_NODE_THRESHOLD;
        if is_shallow_shard || is_large_shard {
            shards.push(node_id);
        }
        for child in arena.children(node_id) {
            if arena.node(child).is_dir() {
                stack.push((child, depth + 1));
            }
        }
    }

    shards
}

/// Whether `node`, or a directory above it, is displayed with U+FFFD in place
/// of bytes that are not UTF-8.
#[cfg(feature = "cache-db")]
fn has_lossy_name(arena: &TreeArena, node: NodeId) -> bool {
    std::iter::successors(Some(node), |id| arena.node(*id).parent)
        .any(|id| arena.node(id).lossy_name())
}

#[cfg(feature = "cache-db")]
#[derive(Default)]
struct FreshnessTracker {
    oldest: Option<u64>,
    newest: Option<u64>,
    stale_dirs: u32,
}

#[cfg(feature = "cache-db")]
impl FreshnessTracker {
    fn observe(&mut self, scanned_at: u64, now: u64, ttl_secs: u64) {
        self.oldest = Some(match self.oldest {
            Some(old) => old.min(scanned_at),
            None => scanned_at,
        });
        self.newest = Some(match self.newest {
            Some(new) => new.max(scanned_at),
            None => scanned_at,
        });
        if scanned_at == 0 || now.saturating_sub(scanned_at) > ttl_secs {
            self.stale_dirs = self.stale_dirs.saturating_add(1);
        }
    }

    fn finish(self) -> Freshness {
        let oldest_at = self.oldest.unwrap_or(0);
        let newest_at = self.newest.unwrap_or(0);
        if self.stale_dirs == 0 && oldest_at > 0 {
            Freshness::Fresh {
                oldest_at,
                newest_at,
            }
        } else {
            Freshness::Stale {
                oldest_at,
                newest_at,
                stale_dirs: self.stale_dirs.max(1),
            }
        }
    }
}

#[cfg(feature = "cache-db")]
#[allow(clippy::too_many_arguments, reason = "recursive DB loader state")]
fn load_shard_recursive(
    host_key: &str,
    entry: &DirIndexEntry,
    root_path: PathBuf,
    now: u64,
    ttl_secs: u64,
    dir_index: &redb::ReadOnlyTable<(&str, u64), &[u8]>,
    chunks: &redb::ReadOnlyTable<(&str, u64), &[u8]>,
    tracker: &mut FreshnessTracker,
) -> Result<TreeArena, FallbackReason> {
    let raw = chunks
        .get((host_key, entry.chunk_id))
        .map_err(|e| classify_redb_error(&e.into()))?
        .ok_or_else(|| FallbackReason::DatabaseUnavailable {
            detail: format!("missing chunk {}", entry.chunk_id),
        })?;
    let proto_chunk: SubtreeChunk =
        decode_framed(raw.value()).map_err(|e| {
            FallbackReason::DatabaseUnavailable {
                detail: format!("corrupt chunk {}: {e}", entry.chunk_id),
            }
        })?;
    let mut decoded =
        decode_subtree_chunk(&proto_chunk, root_path).map_err(|e| {
            FallbackReason::DatabaseUnavailable {
                detail: format!("invalid chunk {}: {e}", entry.chunk_id),
            }
        })?;
    drop(proto_chunk);
    drop(raw);

    tracker.observe(entry.scanned_at_unix, now, ttl_secs);
    let root_id = decoded.arena.root();
    if entry.scanned_at_unix > 0 {
        decoded.arena.set_dir_status(
            root_id,
            SubtreeStatus::Fresh {
                scanned_at: entry.scanned_at_unix,
            },
        );
    }

    // Decode nested shards iteratively directly into `decoded.arena` so each
    // shard's leaves are packed once without O(depth) temporary `TreeArena`
    // copies or recursion-stack risk on deep shard chains.
    let mut stack: Vec<(NodeId, u64)> =
        decoded.external_links.into_iter().rev().collect();

    while let Some((stub_node_id, ext_dir_id)) = stack.pop() {
        let Some(child_entry) =
            read_dir_entry(dir_index, host_key, ext_dir_id)?
        else {
            continue;
        };
        if child_entry.chunk_id == 0 {
            decoded
                .arena
                .set_dir_status(stub_node_id, SubtreeStatus::Unscanned);
            tracker.observe(0, now, ttl_secs);
            continue;
        }
        let raw = chunks
            .get((host_key, child_entry.chunk_id))
            .map_err(|e| classify_redb_error(&e.into()))?
            .ok_or_else(|| FallbackReason::DatabaseUnavailable {
                detail: format!("missing chunk {}", child_entry.chunk_id),
            })?;
        let proto_chunk: SubtreeChunk =
            decode_framed(raw.value()).map_err(|e| {
                FallbackReason::DatabaseUnavailable {
                    detail: format!(
                        "corrupt chunk {}: {e}",
                        child_entry.chunk_id
                    ),
                }
            })?;
        let external_links = decode_subtree_chunk_into(
            &proto_chunk,
            &mut decoded.arena,
            stub_node_id,
        )
        .map_err(|e| FallbackReason::DatabaseUnavailable {
            detail: format!("invalid chunk {}: {e}", child_entry.chunk_id),
        })?;
        drop(proto_chunk);
        drop(raw);

        tracker.observe(child_entry.scanned_at_unix, now, ttl_secs);
        if child_entry.scanned_at_unix > 0 {
            decoded.arena.set_dir_status(
                stub_node_id,
                SubtreeStatus::Fresh {
                    scanned_at: child_entry.scanned_at_unix,
                },
            );
        }

        for link in external_links.into_iter().rev() {
            stack.push(link);
        }
    }

    Ok(decoded.arena)
}

#[cfg(feature = "cache-db")]
#[allow(clippy::too_many_arguments, reason = "recursive partial graft state")]
fn graft_cached_children(
    host_key: &str,
    parent_dir_id: u64,
    parent_node: NodeId,
    target: &mut TreeArena,
    options: &ScanOptions,
    now: u64,
    ttl_secs: u64,
    max_stale_secs: Option<u64>,
    dir_index: &redb::ReadOnlyTable<(&str, u64), &[u8]>,
    dir_children: &redb::ReadOnlyTable<(&str, u64, u64), ()>,
    chunks: &redb::ReadOnlyTable<(&str, u64), &[u8]>,
    cached_dirs: &mut u32,
    oldest: &mut Option<u64>,
    newest: &mut Option<u64>,
) -> Result<u32, FallbackReason> {
    let mut grafted = 0u32;
    let range_start = (host_key, parent_dir_id, 0u64);
    let range_end = (host_key, parent_dir_id, u64::MAX);
    let iter = dir_children
        .range(range_start..=range_end)
        .map_err(|e| classify_redb_error(&e.into()))?;

    let mut child_ids = Vec::new();
    for item in iter {
        let (key, _) = item.map_err(|e| classify_redb_error(&e.into()))?;
        let (h, p, cid) = key.value();
        if h == host_key && p == parent_dir_id {
            child_ids.push(cid);
        }
    }

    for child_id in child_ids {
        let Some(entry) = read_dir_entry(dir_index, host_key, child_id)? else {
            continue;
        };
        if entry.chunk_id != 0
            && is_entry_compatible(&entry, options)
            && !exceeds_max_stale(entry.scanned_at_unix, now, max_stale_secs)
        {
            let mut tracker = FreshnessTracker::default();
            let child_path = target.path_of(parent_node).join(&entry.name);
            let child_arena = load_shard_recursive(
                host_key,
                &entry,
                child_path,
                now,
                ttl_secs,
                dir_index,
                chunks,
                &mut tracker,
            )?;
            target.graft_subtree(parent_node, &child_arena, Some(&entry.name));
            grafted += 1;
            *cached_dirs = cached_dirs.saturating_add(1);
            if let Some(o) = tracker.oldest {
                *oldest = Some(oldest.map_or(o, |cur| cur.min(o)));
            }
            if let Some(n) = tracker.newest {
                *newest = Some(newest.map_or(n, |cur| cur.max(n)));
            }
        } else {
            // Recurse through intermediate stub directories.
            let stub_id = target.add_child(
                parent_node,
                &entry.name,
                crate::types::NodeKind::Directory,
                0,
                0,
                0,
                crate::tree::NodeFlags::new(crate::types::NodeKind::Directory),
            );
            target.set_dir_status(stub_id, SubtreeStatus::Unscanned);
            let sub = graft_cached_children(
                host_key,
                child_id,
                stub_id,
                target,
                options,
                now,
                ttl_secs,
                max_stale_secs,
                dir_index,
                dir_children,
                chunks,
                cached_dirs,
                oldest,
                newest,
            )?;
            grafted += sub;
        }
    }

    Ok(grafted)
}

#[cfg(feature = "cache-db")]
fn read_dir_entry<T>(
    table: &T,
    host_key: &str,
    dir_id: u64,
) -> Result<Option<DirIndexEntry>, FallbackReason>
where
    T: redb::ReadableTable<(&'static str, u64), &'static [u8]>,
{
    let Some(bytes) = table
        .get((host_key, dir_id))
        .map_err(|e| classify_redb_error(&e.into()))?
    else {
        return Ok(None);
    };
    let entry: DirIndexEntry = decode_framed(bytes.value()).map_err(|e| {
        FallbackReason::DatabaseUnavailable {
            detail: format!("corrupt dir_index entry {dir_id}: {e}"),
        }
    })?;
    Ok(Some(entry))
}

#[cfg(all(test, feature = "cache-db"))]
thread_local! {
    static PURGE_PATH_SCANS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    static ANCESTOR_PATH_GETS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

#[cfg(feature = "cache-db")]
#[allow(clippy::too_many_arguments, reason = "transaction table handles")]
fn ensure_ancestor_chain(
    host_key: &str,
    normalized_path: &str,
    next_id: &mut u64,
    known_dirs: &mut FxHashMap<String, u64>,
    path_to_dir: &mut redb::Table<'_, (&str, &str), u64>,
    dir_index: &mut redb::Table<'_, (&str, u64), &[u8]>,
    dir_children: &mut redb::Table<'_, (&str, u64, u64), ()>,
) -> Result<u64, FallbackReason> {
    if let Some(&id) = known_dirs.get(normalized_path) {
        return Ok(id);
    }

    // Walk up only until hitting an ancestor already cached in `known_dirs` or
    // stored in `path_to_dir`, avoiding `O(shards * depth)` B-tree probes.
    let mut missing: Vec<String> = Vec::new();
    let mut cur = normalized_path.to_owned();
    let mut parent_id = 0u64;
    loop {
        if let Some(&id) = known_dirs.get(&cur) {
            parent_id = id;
            break;
        }
        #[cfg(test)]
        ANCESTOR_PATH_GETS.with(|c| c.set(c.get() + 1));
        if let Some(existing) = path_to_dir
            .get((host_key, cur.as_str()))
            .map_err(|e| classify_redb_error(&e.into()))?
            .map(|v| v.value())
        {
            known_dirs.insert(cur, existing);
            parent_id = existing;
            break;
        }
        let next_parent = parent_normalized_path(&cur);
        missing.push(cur);
        match next_parent {
            Some(p) => cur = p,
            None => break,
        }
    }

    for anc in missing.into_iter().rev() {
        let id = alloc_id(next_id);
        let stub = DirIndexEntry {
            dir_id: id,
            parent_id,
            name: leaf_name(&anc).to_owned(),
            scanned_at_unix: 0,
            coverage: Coverage::Stub as u32,
            scanned_max_depth: 0,
            options_mask: 0,
            mount_dev: 0,
            dir_mtime: 0,
            chunk_id: 0,
            allocated_bytes: 0,
            apparent_bytes: 0,
            files: 0,
            dirs: 0,
            newest_mtime: 0,
        };
        let bytes = encode_framed(&stub);
        path_to_dir
            .insert((host_key, anc.as_str()), id)
            .map_err(|e| classify_redb_error(&e.into()))?;
        dir_index
            .insert((host_key, id), bytes.as_slice())
            .map_err(|e| classify_redb_error(&e.into()))?;
        if parent_id != 0 {
            dir_children
                .insert((host_key, parent_id, id), ())
                .map_err(|e| classify_redb_error(&e.into()))?;
        }
        known_dirs.insert(anc, id);
        parent_id = id;
    }

    Ok(parent_id)
}

#[cfg(feature = "cache-db")]
fn path_separator(path: &str) -> char {
    if path.contains('\\') && !path.contains('/') {
        '\\'
    } else if path.contains('/') && !path.contains('\\') {
        '/'
    } else {
        MAIN_SEPARATOR
    }
}

#[cfg(feature = "cache-db")]
fn normalized_node_path(
    arena: &TreeArena,
    node_id: NodeId,
    canonical_root: &str,
    cache: &mut FxHashMap<NodeId, String>,
) -> String {
    if let Some(existing) = cache.get(&node_id) {
        return existing.clone();
    }
    let mut tail: Vec<NodeId> = Vec::new();
    let mut cur = node_id;
    let base = loop {
        if cur == arena.root() {
            break canonical_root.to_owned();
        }
        if let Some(existing) = cache.get(&cur) {
            break existing.clone();
        }
        tail.push(cur);
        match arena.node(cur).parent {
            Some(parent) => cur = parent,
            None => break canonical_root.to_owned(),
        }
    };
    let sep = path_separator(canonical_root);
    let mut path = base;
    for id in tail.into_iter().rev() {
        if !path.ends_with(sep) {
            path.push(sep);
        }
        path.push_str(arena.name(id));
        cache.insert(id, path.clone());
    }
    path
}

#[cfg(feature = "cache-db")]
fn child_path_prefix(normalized_root: &str) -> String {
    let sep = path_separator(normalized_root);
    if normalized_root.ends_with(sep) {
        normalized_root.to_owned()
    } else {
        format!("{normalized_root}{sep}")
    }
}

#[cfg(feature = "cache-db")]
fn purge_descendants(
    host_key: &str,
    root_path: &str,
    root_dir_id: u64,
    path_to_dir: &mut redb::Table<'_, (&str, &str), u64>,
    dir_index: &mut redb::Table<'_, (&str, u64), &[u8]>,
    dir_children: &mut redb::Table<'_, (&str, u64, u64), ()>,
    chunks: &mut redb::Table<'_, (&str, u64), &[u8]>,
) -> Result<u64, FallbackReason> {
    // Also drop old chunk on `root_dir_id` itself before replacing it.
    if let Some(root_entry) = read_dir_entry(dir_index, host_key, root_dir_id)?
        && root_entry.chunk_id != 0
    {
        let _ = chunks
            .remove((host_key, root_entry.chunk_id))
            .map_err(|e| classify_redb_error(&e.into()))?;
    }

    let mut stack = vec![root_dir_id];
    let mut edges_to_remove = Vec::new();
    let mut dirs_to_remove = Vec::new();

    while let Some(parent) = stack.pop() {
        let range_start = (host_key, parent, 0u64);
        let range_end = (host_key, parent, u64::MAX);
        let mut kids = Vec::new();
        {
            let iter = dir_children
                .range(range_start..=range_end)
                .map_err(|e| classify_redb_error(&e.into()))?;
            for item in iter {
                let (key, _) =
                    item.map_err(|e| classify_redb_error(&e.into()))?;
                let (h, p, cid) = key.value();
                if h == host_key && p == parent {
                    kids.push(cid);
                }
            }
        }
        for cid in kids {
            edges_to_remove.push((parent, cid));
            dirs_to_remove.push(cid);
            stack.push(cid);
        }
    }

    for (p, cid) in edges_to_remove {
        let _ = dir_children
            .remove((host_key, p, cid))
            .map_err(|e| classify_redb_error(&e.into()))?;
    }

    let remove_set: FxHashSet<u64> = dirs_to_remove.iter().copied().collect();
    let mut removed_count = 0u64;
    for cid in dirs_to_remove {
        if let Some(entry) = read_dir_entry(dir_index, host_key, cid)?
            && entry.chunk_id != 0
        {
            let _ = chunks
                .remove((host_key, entry.chunk_id))
                .map_err(|e| classify_redb_error(&e.into()))?;
        }
        let _ = dir_index
            .remove((host_key, cid))
            .map_err(|e| classify_redb_error(&e.into()))?;
        removed_count += 1;
    }

    // Clean stale `path_to_dir` entries strictly beneath `root_path` so
    // purging one subtree never scans unrelated directories in the host table.
    if !remove_set.is_empty() {
        let prefix = child_path_prefix(root_path);
        let mut stale_paths = Vec::new();
        {
            let iter = path_to_dir
                .range((host_key, prefix.as_str())..)
                .map_err(|e| classify_redb_error(&e.into()))?;
            for item in iter {
                #[cfg(test)]
                PURGE_PATH_SCANS.with(|c| c.set(c.get() + 1));
                let (key, val) =
                    item.map_err(|e| classify_redb_error(&e.into()))?;
                let (h, p) = key.value();
                if h != host_key || !p.starts_with(&prefix) {
                    break;
                }
                if remove_set.contains(&val.value()) {
                    stale_paths.push(p.to_owned());
                }
            }
        }
        for p in stale_paths {
            let _ = path_to_dir
                .remove((host_key, p.as_str()))
                .map_err(|e| classify_redb_error(&e.into()))?;
        }
    }

    Ok(removed_count)
}

#[cfg(feature = "cache-db")]
fn read_next_id(
    meta: &redb::Table<'_, &str, &[u8]>,
) -> Result<u64, FallbackReason> {
    let val = meta
        .get("next_id")
        .map_err(|e| classify_redb_error(&e.into()))?;
    match val {
        Some(bytes) if bytes.value().len() == 8 => {
            let mut arr = [0u8; 8];
            arr.copy_from_slice(bytes.value());
            Ok(u64::from_le_bytes(arr))
        }
        _ => Ok(1),
    }
}

#[cfg(feature = "cache-db")]
const fn alloc_id(next_id: &mut u64) -> u64 {
    let id = *next_id;
    *next_id = next_id.saturating_add(1);
    id
}

#[cfg(feature = "cache-db")]
const fn is_entry_compatible(
    entry: &DirIndexEntry,
    options: &ScanOptions,
) -> bool {
    if entry.options_mask != options.cache_topology_mask() {
        return false;
    }
    match Coverage::from_u32(entry.coverage) {
        Coverage::Complete => true,
        Coverage::Shallow => match options.max_depth {
            Some(req) => (entry.scanned_max_depth as usize) >= req,
            None => false,
        },
        _ => false,
    }
}

#[cfg(feature = "cache-db")]
const fn exceeds_max_stale(
    scanned_at: u64,
    now: u64,
    max_stale_secs: Option<u64>,
) -> bool {
    match max_stale_secs {
        Some(limit) => {
            scanned_at == 0 || now.saturating_sub(scanned_at) > limit
        }
        None => false,
    }
}

#[cfg(feature = "cache-db")]
fn make_host_record(
    host: &HostKey,
    host_key: &str,
    updated_at_unix: u64,
) -> HostRecord {
    match host {
        HostKey::Local => HostRecord {
            host_key: host_key.to_owned(),
            hostname: crate::types::HostIdentity::current()
                .map_or_else(|| "local".to_owned(), |id| id.hostname),
            machine_id: crate::types::HostIdentity::current()
                .and_then(|id| id.machine_id)
                .unwrap_or_default(),
            platform: std::env::consts::OS.to_owned(),
            path_style: u32::from(cfg!(windows)),
            updated_at_unix,
        },
        HostKey::Remote(identity) => HostRecord {
            host_key: host_key.to_owned(),
            hostname: identity.hostname.clone(),
            machine_id: identity.machine_id.clone().unwrap_or_default(),
            platform: "unix".to_owned(),
            path_style: 0,
            updated_at_unix,
        },
    }
}

/// Normalize an existing or canonical path into a clean string key.
pub fn normalize_path(path: &Path) -> String {
    let resolved = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    normalize_path_lexical(&resolved)
}

/// The key `path` is cached under, or `None` when it is not UTF-8. Keys are
/// strings: two names that differ only in the bytes U+FFFD replaces would
/// share one, and each directory would be shown with the other's contents.
#[cfg(feature = "cache-db")]
fn cache_key(path: &Path) -> Option<String> {
    let resolved = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    resolved.to_str()?;
    Some(normalize_path_lexical(&resolved))
}

/// Normalize a path that may already have been deleted by canonicalizing its
/// nearest existing ancestor and re-appending the remaining components.
pub fn normalize_potentially_deleted_path(path: &Path) -> String {
    if let Ok(canon) = path.canonicalize() {
        return normalize_path_lexical(&canon);
    }
    let mut existing = path.to_path_buf();
    let mut tail = Vec::new();
    while !existing.exists() {
        let Some(name) = existing.file_name() else {
            break;
        };
        tail.push(name.to_os_string());
        if !existing.pop() {
            break;
        }
    }
    let mut base = existing.canonicalize().unwrap_or(existing);
    for part in tail.into_iter().rev() {
        base.push(part);
    }
    normalize_path_lexical(&base)
}

fn normalize_path_lexical(path: &Path) -> String {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    let text = out.to_string_lossy();
    if text.len() > 1 && text.ends_with('/') {
        text.trim_end_matches('/').to_owned()
    } else if text.is_empty() {
        "/".to_owned()
    } else {
        text.into_owned()
    }
}

/// The parent of a normalized key, or `None` at a root.
///
/// Keys are native path strings, so this goes through `std::path` instead of
/// splitting on `/`: on Windows a key is `\\?\C:\Users\me`, which holds no
/// `/` at all, and a `/`-only split found no parent, so `invalidate` never
/// reached the shard that held a path and dirtied nothing.
#[cfg(feature = "cache-db")]
fn parent_normalized_path(path: &str) -> Option<String> {
    let parent = Path::new(path).parent()?;
    if parent.as_os_str().is_empty() {
        return None;
    }
    Some(parent.to_string_lossy().into_owned())
}

#[cfg(all(test, feature = "cache-db"))]
fn ancestor_paths(path: &str) -> Vec<String> {
    let mut chain = vec![path.to_owned()];
    let mut cur = path.to_owned();
    while let Some(parent) = parent_normalized_path(&cur) {
        chain.push(parent.clone());
        cur = parent;
    }
    chain.reverse();
    chain
}

#[cfg(feature = "cache-db")]
fn leaf_name(path: &str) -> &str {
    // A root has no file name and is its own label; see
    // `parent_normalized_path` for why this is not a split on `/`.
    Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(path)
}

/// Classify a `std::io::Error` into a [`FallbackReason`].
pub fn classify_io_error(error: &io::Error) -> FallbackReason {
    match error.kind() {
        io::ErrorKind::StorageFull => FallbackReason::DiskFull,
        io::ErrorKind::ReadOnlyFilesystem => FallbackReason::ReadOnlyFilesystem,
        io::ErrorKind::PermissionDenied => FallbackReason::PermissionDenied,
        _ => {
            // Check raw Unix errno for ENOSPC (28) / EDQUOT (122) / EROFS (30)
            // when not mapped to a dedicated ErrorKind.
            #[cfg(unix)]
            if let Some(code) = error.raw_os_error() {
                if code == 28 || code == 122 {
                    return FallbackReason::DiskFull;
                }
                if code == 30 {
                    return FallbackReason::ReadOnlyFilesystem;
                }
            }
            FallbackReason::DatabaseUnavailable {
                detail: error.to_string(),
            }
        }
    }
}

#[cfg(feature = "cache-db")]
fn classify_redb_error(error: &redb::Error) -> FallbackReason {
    match error {
        redb::Error::Io(io_err) => classify_io_error(io_err),
        other => FallbackReason::DatabaseUnavailable {
            detail: other.to_string(),
        },
    }
}

#[cfg(feature = "cache-db")]
fn clear_str_bytes_table(
    txn: &redb::WriteTransaction,
    def: TableDefinition<'_, &str, &[u8]>,
) -> Result<(), FallbackReason> {
    let mut table = txn
        .open_table(def)
        .map_err(|e| classify_redb_error(&e.into()))?;
    let keys: Vec<String> = table
        .iter()
        .map_err(|e| classify_redb_error(&e.into()))?
        .filter_map(Result::ok)
        .map(|(k, _)| k.value().to_owned())
        .collect();
    for k in keys {
        let _ = table
            .remove(k.as_str())
            .map_err(|e| classify_redb_error(&e.into()))?;
    }
    Ok(())
}

#[cfg(feature = "cache-db")]
fn clear_path_table(
    txn: &redb::WriteTransaction,
) -> Result<(), FallbackReason> {
    let mut table = txn
        .open_table(PATH_TO_DIR_TABLE)
        .map_err(|e| classify_redb_error(&e.into()))?;
    let keys: Vec<(String, String)> = table
        .iter()
        .map_err(|e| classify_redb_error(&e.into()))?
        .filter_map(Result::ok)
        .map(|(k, _)| (k.value().0.to_owned(), k.value().1.to_owned()))
        .collect();
    for (h, p) in keys {
        let _ = table
            .remove((h.as_str(), p.as_str()))
            .map_err(|e| classify_redb_error(&e.into()))?;
    }
    Ok(())
}

#[cfg(feature = "cache-db")]
fn clear_dir_index_table(
    txn: &redb::WriteTransaction,
) -> Result<(), FallbackReason> {
    let mut table = txn
        .open_table(DIR_INDEX_TABLE)
        .map_err(|e| classify_redb_error(&e.into()))?;
    let keys: Vec<(String, u64)> = table
        .iter()
        .map_err(|e| classify_redb_error(&e.into()))?
        .filter_map(Result::ok)
        .map(|(k, _)| (k.value().0.to_owned(), k.value().1))
        .collect();
    for (h, id) in keys {
        let _ = table
            .remove((h.as_str(), id))
            .map_err(|e| classify_redb_error(&e.into()))?;
    }
    Ok(())
}

#[cfg(feature = "cache-db")]
fn clear_dir_children_table(
    txn: &redb::WriteTransaction,
) -> Result<(), FallbackReason> {
    let mut table = txn
        .open_table(DIR_CHILDREN_TABLE)
        .map_err(|e| classify_redb_error(&e.into()))?;
    let keys: Vec<(String, u64, u64)> = table
        .iter()
        .map_err(|e| classify_redb_error(&e.into()))?
        .filter_map(Result::ok)
        .map(|(k, _)| (k.value().0.to_owned(), k.value().1, k.value().2))
        .collect();
    for (h, p, c) in keys {
        let _ = table
            .remove((h.as_str(), p, c))
            .map_err(|e| classify_redb_error(&e.into()))?;
    }
    Ok(())
}

#[cfg(feature = "cache-db")]
fn clear_chunks_table(
    txn: &redb::WriteTransaction,
) -> Result<(), FallbackReason> {
    let mut table = txn
        .open_table(CHUNKS_TABLE)
        .map_err(|e| classify_redb_error(&e.into()))?;
    let keys: Vec<(String, u64)> = table
        .iter()
        .map_err(|e| classify_redb_error(&e.into()))?
        .filter_map(Result::ok)
        .map(|(k, _)| (k.value().0.to_owned(), k.value().1))
        .collect();
    for (h, id) in keys {
        let _ = table
            .remove((h.as_str(), id))
            .map_err(|e| classify_redb_error(&e.into()))?;
    }
    Ok(())
}

#[cfg(all(test, feature = "cache-db"))]
mod tests {
    use super::*;
    use crate::tree::NodeFlags;
    use crate::types::NodeKind;

    #[test]
    fn store_narrow_widen_and_invalidate_roundtrip() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut db = CacheDb::open(dir.path().join("cache.redb"), 0, false)
            .expect("open db");

        // Real directories, because keys are canonical paths. A path that
        // does not exist is normalized lexically by a store but from its
        // nearest existing ancestor by an invalidate, and on Windows that
        // ancestor is the drive root, so a made-up `home/src` was
        // stored under one key and invalidated under another.
        let home = dir.path().canonicalize().expect("canonical").join("home");
        let src_path = home.join("src");
        let app_path = src_path.join("app");
        std::fs::create_dir_all(&app_path).expect("mkdir");

        // Build a synthetic arena for `home/src`.
        let mut src = TreeArena::new(src_path.clone(), "src");
        let app = src.add_child(
            src.root(),
            "app",
            NodeKind::Directory,
            0,
            0,
            100,
            NodeFlags::new(NodeKind::Directory),
        );
        src.add_child(
            app,
            "main.rs",
            NodeKind::File,
            4096,
            250,
            100,
            NodeFlags::new(NodeKind::File),
        );
        src.aggregate(true, true);

        let opts = ScanOptions::default();
        let policy = CachePolicy::default();
        db.store_subtree(&HostKey::Local, &src, &opts, 1_000)
            .expect("store");

        // 1. Direct fresh hit at `home/src`.
        let hit = db
            .load_subtree(&HostKey::Local, &src_path, &opts, 1_100, &policy)
            .expect("load")
            .expect("hit");
        assert!(matches!(hit.freshness, Freshness::Fresh { .. }));
        assert_eq!(hit.arena.node(hit.arena.root()).allocated_bytes, 4096);
        assert_eq!(hit.arena.node(hit.arena.root()).apparent_bytes, 250);

        // 2. Narrowing hit into `home/src/app` packed inside the chunk!
        let narrow = db
            .load_subtree(&HostKey::Local, &app_path, &opts, 1_100, &policy)
            .expect("narrow")
            .expect("narrow hit");
        assert!(matches!(narrow.freshness, Freshness::Fresh { .. }));
        assert_eq!(narrow.arena.node(narrow.arena.root()).apparent_bytes, 250);

        // 3. Partial hit at ancestor `home` (grafts cached `src` child).
        let partial = db
            .load_subtree(&HostKey::Local, &home, &opts, 1_100, &policy)
            .expect("partial")
            .expect("partial hit");
        assert!(matches!(partial.freshness, Freshness::Partial { .. }));
        assert_eq!(
            partial.arena.node(partial.arena.root()).allocated_bytes,
            4096
        );

        // 4. Stale detection past 15-minute TTL (1000 + 1000 > 900s).
        let stale = db
            .load_subtree(&HostKey::Local, &src_path, &opts, 2_000, &policy)
            .expect("stale")
            .expect("stale hit");
        assert!(matches!(stale.freshness, Freshness::Stale { .. }));

        // Headroom can vanish between storing a scan and removing a path.
        // Even after reopening the DB, that path must no longer be a hit.
        db.min_free_headroom = u64::MAX;
        let report = db
            .invalidate(&HostKey::Local, std::slice::from_ref(&src_path))
            .expect("invalidate");
        assert!(report.invalidated_dirs >= 1);
        drop(db);
        let db = CacheDb::open(dir.path().join("cache.redb"), 0, false)
            .expect("reopen db");
        let after = db
            .load_subtree(&HostKey::Local, &src_path, &opts, 1_100, &policy)
            .expect("after");
        assert!(after.is_none());
    }

    #[test]
    fn key_helpers_follow_the_platform_separator() {
        // Built with `join`, so the keys carry `\` on Windows and `/`
        // elsewhere: the shape `normalize_path` stores.
        let root = if cfg!(windows) {
            PathBuf::from(r"\\?\C:\")
        } else {
            PathBuf::from("/")
        };
        let users = root.join("Users");
        let me = users.join("me");
        let key = |path: &Path| path.to_string_lossy().into_owned();

        assert_eq!(parent_normalized_path(&key(&me)), Some(key(&users)));
        assert_eq!(parent_normalized_path(&key(&users)), Some(key(&root)));
        assert_eq!(parent_normalized_path(&key(&root)), None);
        assert_eq!(parent_normalized_path("relative"), None);
        assert_eq!(leaf_name(&key(&me)), "me");
        assert_eq!(leaf_name(&key(&root)), key(&root));
        assert_eq!(
            ancestor_paths(&key(&me)),
            [key(&root), key(&users), key(&me)]
        );
    }

    #[test]
    fn load_subtree_finalizes_arena_and_preserves_sharded_hardlinks_and_timestamps()
     {
        use crate::tree::NodeFlags;
        use crate::types::NodeKind;

        let temp = tempfile::tempdir().expect("tempdir");
        let db = CacheDb::open(temp.path().join("sharded.redb"), 0, false)
            .expect("open db");

        // Build a tree large enough to trigger multiple nested shards
        // (shallow shard at depth 1 + nested shard at depth 2 with >= 64 nodes)
        // plus cross-shard hardlinks and hidden entries.
        let mut arena =
            TreeArena::new(PathBuf::from("/fake/sharded"), "sharded");
        arena.set_base_scanned_at(1_000);
        let root = arena.root();
        let d1 = arena.add_dir(
            root,
            "d1",
            10,
            NodeFlags::new(NodeKind::Directory),
            1_000,
        );
        let d2 = arena.add_dir(
            d1,
            "d2",
            20,
            NodeFlags::new(NodeKind::Directory),
            1_000,
        );
        let sibling = arena.add_dir(
            root,
            "sib",
            30,
            NodeFlags::new(NodeKind::Directory),
            1_000,
        );

        for i in 0..70u32 {
            let mut flags = NodeFlags::new(NodeKind::File);
            if i % 10 == 0 {
                flags.set(NodeFlags::HIDDEN, true);
            }
            let f = arena.add_child(
                d2,
                &format!("f{i:03}.bin"),
                NodeKind::File,
                4096,
                1000 + u64::from(i),
                100 + i64::from(i),
                flags,
            );
            if i == 1 {
                arena.record_hardlink(f, 7, 42);
            }
        }
        // Cross-shard hardlink duplicate in `sibling`.
        let dup = arena.add_child(
            sibling,
            "dup.bin",
            NodeKind::File,
            4096,
            1001,
            101,
            NodeFlags::new(NodeKind::File),
        );
        arena.record_hardlink(dup, 7, 42);
        arena.finish_building();
        arena.aggregate(true, true);

        let opts = ScanOptions::default();
        db.store_subtree(&HostKey::Local, &arena, &opts, 1_000)
            .expect("store sharded");

        // Confirm multiple shards were actually written.
        assert!(db.stats().expect("stats").chunks >= 2);

        let policy = CachePolicy::default();
        let loaded = db
            .load_subtree(
                &HostKey::Local,
                Path::new("/fake/sharded"),
                &opts,
                1_050,
                &policy,
            )
            .expect("load")
            .expect("hit");

        assert!(
            loaded.arena.is_finalized(),
            "loaded arena must be finalized (BFS-packed, pending_leaves flushed, Bloom dropped)"
        );
        assert_eq!(
            loaded.arena.node(loaded.arena.root()).allocated_bytes,
            arena.node(arena.root()).allocated_bytes,
            "deduped allocated bytes must match across shards"
        );
        assert_eq!(
            loaded.arena.node(loaded.arena.root()).apparent_bytes,
            arena.node(arena.root()).apparent_bytes,
            "deduped apparent bytes must match across shards"
        );
        assert_eq!(
            loaded.arena.node(loaded.arena.root()).files,
            arena.node(arena.root()).files,
        );
        assert_eq!(
            loaded.arena.node(loaded.arena.root()).dirs,
            arena.node(arena.root()).dirs,
        );
    }

    #[test]
    fn store_subtree_indexes_hardlinks_once_across_shards() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = CacheDb::open(dir.path().join("hl-scale.redb"), 0, false)
            .expect("open db");
        let base = dir
            .path()
            .canonicalize()
            .unwrap_or_else(|_| dir.path().to_path_buf());
        let hl_root = base.join("hl");

        // 16 shallow depth-1 shards (each >= SHALLOW_SHARD_MIN_NODES = 64) +
        // root = 17 shards total, with 512 hardlink entries spread across them
        // including cross-shard aliases.
        let shard_count = 16u32;
        let files_per_shard = 64u32;
        let mut arena = TreeArena::new(hl_root.clone(), "hl");
        let mut hardlink_count = 0usize;
        for s in 0..shard_count {
            let sub = arena.add_child(
                arena.root(),
                &format!("shard_{s:02}"),
                NodeKind::Directory,
                0,
                0,
                100,
                NodeFlags::new(NodeKind::Directory),
            );
            for f in 0..files_per_shard {
                let file = arena.add_child(
                    sub,
                    &format!("f_{f:03}.bin"),
                    NodeKind::File,
                    4096,
                    1000,
                    100 + i64::from(f),
                    NodeFlags::new(NodeKind::File),
                );
                if f < 32 {
                    // Pair hardlinks across shards so dedup spans shards.
                    arena.record_hardlink(file, 7, u64::from(f) + 1);
                    hardlink_count += 1;
                }
            }
        }
        arena.finish_building();
        arena.aggregate(true, true);

        let opts = ScanOptions::default();
        let policy = CachePolicy::default();
        crate::proto::reset_hardlink_index_visits();
        db.store_subtree(&HostKey::Local, &arena, &opts, 1_000)
            .expect("store");
        let visits = crate::proto::hardlink_index_visits();
        assert!(
            visits <= hardlink_count,
            "hardlinks must be indexed at most once per arena, not once per \
             shard: visits={visits}, hardlinks={hardlink_count}"
        );

        let loaded = db
            .load_subtree(&HostKey::Local, &hl_root, &opts, 1_100, &policy)
            .expect("load")
            .expect("hit");
        assert_eq!(
            loaded.arena.node(loaded.arena.root()).allocated_bytes,
            arena.node(arena.root()).allocated_bytes
        );
        assert_eq!(
            loaded.arena.node(loaded.arena.root()).apparent_bytes,
            arena.node(arena.root()).apparent_bytes
        );
        assert_eq!(
            loaded.arena.node(loaded.arena.root()).files,
            arena.node(arena.root()).files
        );
        assert_eq!(loaded.arena.hardlinks().len(), hardlink_count);
    }

    fn path_to_dir_id(
        db: &CacheDb,
        host: &HostKey,
        path: &Path,
    ) -> Option<u64> {
        let host_key = host.as_db_key();
        let norm = normalize_path(path);
        let txn = db.db.begin_read().expect("begin_read");
        let table = txn.open_table(PATH_TO_DIR_TABLE).expect("open table");
        table
            .get((host_key.as_str(), norm.as_str()))
            .expect("get path")
            .map(|v| v.value())
    }

    fn has_dir_child_edge(
        db: &CacheDb,
        host: &HostKey,
        parent_id: u64,
        child_id: u64,
    ) -> bool {
        let host_key = host.as_db_key();
        let txn = db.db.begin_read().expect("begin_read");
        let table = txn.open_table(DIR_CHILDREN_TABLE).expect("open table");
        table
            .get((host_key.as_str(), parent_id, child_id))
            .expect("get edge")
            .is_some()
    }

    #[test]
    fn child_path_prefix_matches_path_separator() {
        assert_eq!(child_path_prefix("/"), "/");
        assert_eq!(child_path_prefix("/tmp/dir"), "/tmp/dir/");
        assert_eq!(child_path_prefix("/tmp/dir/"), "/tmp/dir/");
        assert_eq!(child_path_prefix("C:\\"), "C:\\");
        assert_eq!(child_path_prefix("C:\\Users\\demo"), "C:\\Users\\demo\\");
        assert_eq!(child_path_prefix("C:\\Users\\demo\\"), "C:\\Users\\demo\\");
        #[cfg(unix)]
        assert_eq!(child_path_prefix("/tmp/dir\\"), "/tmp/dir\\/");
    }

    #[test]
    fn purge_descendants_scans_only_target_prefix_not_whole_host() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = CacheDb::open(dir.path().join("purge-scale.redb"), 0, false)
            .expect("open db");
        let base = dir
            .path()
            .canonicalize()
            .unwrap_or_else(|_| dir.path().to_path_buf())
            .join("siblings");
        let opts = ScanOptions::default();
        let policy = CachePolicy::default();

        // Populate 64 sibling subtrees, each containing a shallow child shard
        // so `path_to_dir` holds ~192 entries for this host.
        for s in 0..64usize {
            let name = format!("s{s:02}");
            let root_path = base.join(&name);
            let mut arena = TreeArena::new(root_path, &name);
            let child = arena.add_child(
                arena.root(),
                "inner",
                NodeKind::Directory,
                0,
                0,
                100,
                NodeFlags::new(NodeKind::Directory),
            );
            for f in 0..64 {
                arena.add_child(
                    child,
                    &format!("f{f}.txt"),
                    NodeKind::File,
                    4096,
                    100,
                    100,
                    NodeFlags::new(NodeKind::File),
                );
            }
            arena.finish_building();
            arena.aggregate(true, true);
            db.store_subtree(&HostKey::Local, &arena, &opts, 1_000)
                .expect("store sibling");
        }

        // Replace just one sibling (`s00`, which has 1 descendant shard).
        let s00_path = base.join("s00");
        let s00_inner = s00_path.join("inner");
        let s01_path = base.join("s01");
        let s01_inner = s01_path.join("inner");
        let s63_path = base.join("s63");
        let s63_inner = s63_path.join("inner");
        assert!(
            path_to_dir_id(&db, &HostKey::Local, &s00_inner).is_some(),
            "s00/inner should exist in path_to_dir before replacement"
        );
        assert!(
            path_to_dir_id(&db, &HostKey::Local, &s01_inner).is_some(),
            "s01/inner should exist in path_to_dir before invalidation"
        );

        let mut replacement = TreeArena::new(s00_path.clone(), "s00");
        replacement.add_child(
            replacement.root(),
            "fresh.txt",
            NodeKind::File,
            4096,
            55,
            200,
            NodeFlags::new(NodeKind::File),
        );
        replacement.finish_building();
        replacement.aggregate(true, true);

        PURGE_PATH_SCANS.with(|c| c.set(0));
        db.store_subtree(&HostKey::Local, &replacement, &opts, 1_100)
            .expect("replace s00");
        let store_scans = PURGE_PATH_SCANS.with(std::cell::Cell::get);
        assert!(
            (1..=4).contains(&store_scans),
            "store_subtree purge must scan only the target prefix, not the \
             whole host table (and must actually visit purged descendants): \
             scanned={store_scans}"
        );
        assert!(
            path_to_dir_id(&db, &HostKey::Local, &s00_inner).is_none(),
            "replaced s00/inner must be removed from path_to_dir"
        );
        assert!(
            path_to_dir_id(&db, &HostKey::Local, &s00_path).is_some(),
            "replaced s00 root must remain in path_to_dir"
        );

        // Invalidate a second sibling (`s01`) and check its prefix scan too.
        PURGE_PATH_SCANS.with(|c| c.set(0));
        let report = db
            .invalidate(&HostKey::Local, std::slice::from_ref(&s01_path))
            .expect("invalidate s01");
        let inv_scans = PURGE_PATH_SCANS.with(std::cell::Cell::get);
        assert!(report.invalidated_dirs >= 2);
        assert!(
            (1..=4).contains(&inv_scans),
            "invalidate purge must scan only the target prefix, not the \
             whole host table (and must actually visit purged descendants): \
             scanned={inv_scans}"
        );
        assert!(
            path_to_dir_id(&db, &HostKey::Local, &s01_inner).is_none(),
            "invalidated s01/inner must be removed from path_to_dir"
        );
        assert!(
            path_to_dir_id(&db, &HostKey::Local, &s63_inner).is_some(),
            "untouched sibling s63/inner must remain in path_to_dir"
        );

        // Verify untouched sibling `s63` is still intact and `s00` updated.
        let s00 = db
            .load_subtree(&HostKey::Local, &s00_path, &opts, 1_150, &policy)
            .expect("load s00")
            .expect("s00 hit");
        assert_eq!(s00.arena.node(s00.arena.root()).apparent_bytes, 55);
        let s63 = db
            .load_subtree(&HostKey::Local, &s63_path, &opts, 1_150, &policy)
            .expect("load s63")
            .expect("s63 hit");
        assert_eq!(s63.arena.node(s63.arena.root()).files, 64);
    }

    #[test]
    fn nested_shard_chain_stores_with_linear_ancestor_lookups() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = CacheDb::open(dir.path().join("chain-store.redb"), 0, false)
            .expect("open db");
        let base = dir
            .path()
            .canonicalize()
            .unwrap_or_else(|_| dir.path().to_path_buf());
        let chain_root = base.join("chain");
        let opts = ScanOptions::default();
        let policy = CachePolicy::default();

        // A 20-deep chain of nested shard directories where the leaf holds
        // SHARD_NODE_THRESHOLD files so every ancestor becomes its own shard.
        let depth = 20u32;
        let mut arena = TreeArena::new(chain_root.clone(), "chain");
        let mut cur = arena.root();
        let mut shard_paths = Vec::with_capacity((depth as usize) + 1);
        shard_paths.push(chain_root.clone());
        let mut cur_path = chain_root.clone();
        for d in 0..depth {
            let name = format!("d{d:02}");
            cur = arena.add_child(
                cur,
                &name,
                NodeKind::Directory,
                0,
                0,
                100 + i64::from(d),
                NodeFlags::new(NodeKind::Directory),
            );
            cur_path = cur_path.join(&name);
            shard_paths.push(cur_path.clone());
        }
        for f in 0..(SHARD_NODE_THRESHOLD as usize) {
            arena.add_child(
                cur,
                &format!("leaf_{f:04}.dat"),
                NodeKind::File,
                4096,
                128,
                200,
                NodeFlags::new(NodeKind::File),
            );
        }
        arena.finish_building();
        arena.aggregate(true, true);

        let root_components =
            ancestor_paths(&normalize_path(&chain_root)).len();
        ANCESTOR_PATH_GETS.with(|c| c.set(0));
        db.store_subtree(&HostKey::Local, &arena, &opts, 1_000)
            .expect("store chain");
        let ancestor_gets = ANCESTOR_PATH_GETS.with(std::cell::Cell::get);
        assert!(
            ancestor_gets <= root_components + (depth as usize) + 2,
            "store_subtree must not re-probe full ancestor chains for every \
             shard: gets={ancestor_gets}, root_components={root_components}, \
             depth={depth}"
        );

        // Verify every nested shard path is persisted in `path_to_dir` and
        // linked to its parent in `dir_children`.
        let mut prev_id = path_to_dir_id(&db, &HostKey::Local, &chain_root)
            .expect("chain_root must be in path_to_dir");
        for shard_path in &shard_paths[1..] {
            let child_id = path_to_dir_id(&db, &HostKey::Local, shard_path)
                .unwrap_or_else(|| {
                    panic!(
                        "nested shard {} must be in path_to_dir",
                        shard_path.display()
                    )
                });
            assert!(
                has_dir_child_edge(&db, &HostKey::Local, prev_id, child_id),
                "missing dir_children edge {prev_id} -> {child_id} for {}",
                shard_path.display()
            );
            prev_id = child_id;
        }

        // Verify `cached_subtrees_below` sees all 20 nested shards.
        let catalog = db
            .cached_subtrees_below(
                &HostKey::Local,
                &chain_root,
                &opts,
                1_100,
                policy.ttl.as_secs(),
                &FxHashSet::default(),
            )
            .expect("cached_subtrees_below");
        assert_eq!(catalog.fresh.len(), depth as usize);

        // Verify loading from `chain_root`, a middle shard (`d10`), and the
        // deepest nested shard (`d19`) directly by path.
        let expected_files = u64::from(SHARD_NODE_THRESHOLD);
        let expected_apparent = expected_files * 128;

        let root_hit = db
            .load_subtree(&HostKey::Local, &chain_root, &opts, 1_100, &policy)
            .expect("load chain_root")
            .expect("chain_root hit");
        assert_eq!(root_hit.arena.len(), arena.len());
        assert_eq!(
            root_hit.arena.node(root_hit.arena.root()).files,
            expected_files
        );
        assert_eq!(
            root_hit.arena.node(root_hit.arena.root()).apparent_bytes,
            expected_apparent
        );

        let mid_path = &shard_paths[11];
        let mid_hit = db
            .load_subtree(&HostKey::Local, mid_path, &opts, 1_100, &policy)
            .expect("load mid shard")
            .expect("mid shard hit");
        assert_eq!(
            mid_hit.arena.node(mid_hit.arena.root()).files,
            expected_files
        );
        assert_eq!(
            mid_hit.arena.node(mid_hit.arena.root()).apparent_bytes,
            expected_apparent
        );

        let deepest_path = shard_paths.last().expect("deepest shard");
        let deep_hit = db
            .load_subtree(&HostKey::Local, deepest_path, &opts, 1_100, &policy)
            .expect("load deepest shard")
            .expect("deepest shard hit");
        assert_eq!(
            deep_hit.arena.node(deep_hit.arena.root()).files,
            expected_files
        );
        assert_eq!(
            deep_hit.arena.node(deep_hit.arena.root()).apparent_bytes,
            expected_apparent
        );
    }
}
