//! Hand-written Protobuf schema (`prost::Message`), columnar `SubtreeChunk`
//! encoding/decoding, and LZ4 frame compression.
//!
//! Mirrors `proto/disktree_cache.proto` directly with zero `protoc` or
//! `build.rs` dependency.

use std::collections::HashMap;
use std::hash::BuildHasher;
use std::io;
use std::path::PathBuf;

use rustc_hash::FxHashMap;

use crate::strings::{NameId, StringPool};
use crate::tree::{NodeFlags, NodeId, TreeArena};
use crate::types::SubtreeStatus;

/// Current binary cache schema version.
pub const FORMAT_VERSION: u32 = 1;

/// Frame codec tags prepended to stored chunks.
pub const CODEC_RAW: u8 = 0;
pub const CODEC_LZ4: u8 = 1;

/// Directory coverage states stored in [`DirIndexEntry::coverage`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum Coverage {
    /// Ancestor placeholder; directory itself has not been scanned.
    Stub = 0,
    /// Full recursive scan completed under its recorded options.
    Complete = 1,
    /// Scanned only down to `scanned_max_depth`.
    Shallow = 2,
    /// Stopped at a mount boundary.
    MountBoundary = 3,
    /// Directory could not be read.
    ReadError = 4,
}

impl Coverage {
    pub const fn from_u32(value: u32) -> Self {
        match value {
            1 => Self::Complete,
            2 => Self::Shallow,
            3 => Self::MountBoundary,
            4 => Self::ReadError,
            _ => Self::Stub,
        }
    }
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct DbHeader {
    #[prost(uint32, tag = "1")]
    pub format_version: u32,
    #[prost(uint64, tag = "2")]
    pub created_at_unix: u64,
    #[prost(uint32, tag = "3")]
    pub codec: u32,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct HostRecord {
    #[prost(string, tag = "1")]
    pub host_key: String,
    #[prost(string, tag = "2")]
    pub hostname: String,
    #[prost(string, tag = "3")]
    pub machine_id: String,
    #[prost(string, tag = "4")]
    pub platform: String,
    #[prost(uint32, tag = "5")]
    pub path_style: u32,
    #[prost(uint64, tag = "6")]
    pub updated_at_unix: u64,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct DirIndexEntry {
    #[prost(uint64, tag = "1")]
    pub dir_id: u64,
    #[prost(uint64, tag = "2")]
    pub parent_id: u64,
    #[prost(string, tag = "3")]
    pub name: String,
    #[prost(uint64, tag = "4")]
    pub scanned_at_unix: u64,
    #[prost(uint32, tag = "5")]
    pub coverage: u32,
    #[prost(uint32, tag = "6")]
    pub scanned_max_depth: u32,
    #[prost(uint32, tag = "7")]
    pub options_mask: u32,
    #[prost(uint64, tag = "8")]
    pub mount_dev: u64,
    #[prost(int64, tag = "9")]
    pub dir_mtime: i64,
    #[prost(uint64, tag = "10")]
    pub chunk_id: u64,
    #[prost(uint64, tag = "11")]
    pub allocated_bytes: u64,
    #[prost(uint64, tag = "12")]
    pub apparent_bytes: u64,
    #[prost(uint64, tag = "13")]
    pub files: u64,
    #[prost(uint32, tag = "14")]
    pub dirs: u32,
    #[prost(int64, tag = "15")]
    pub newest_mtime: i64,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct FrontCodedStrings {
    #[prost(uint32, tag = "1")]
    pub count: u32,
    #[prost(bytes = "vec", tag = "2")]
    pub encoded: Vec<u8>,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct SubtreeChunk {
    #[prost(uint64, tag = "1")]
    pub chunk_id: u64,
    #[prost(uint64, tag = "2")]
    pub root_dir_id: u64,
    #[prost(uint64, tag = "3")]
    pub scanned_at_unix: u64,
    #[prost(int64, tag = "4")]
    pub base_mtime: i64,
    #[prost(message, optional, tag = "5")]
    pub strings: Option<FrontCodedStrings>,

    #[prost(uint32, repeated, packed = "true", tag = "6")]
    pub name_ids: Vec<u32>,
    #[prost(uint32, repeated, packed = "true", tag = "7")]
    pub child_counts: Vec<u32>,
    #[prost(uint32, repeated, packed = "true", tag = "8")]
    pub flags: Vec<u32>,
    #[prost(uint64, repeated, packed = "true", tag = "9")]
    pub allocated_bytes: Vec<u64>,
    #[prost(sint64, repeated, packed = "true", tag = "10")]
    pub apparent_deltas: Vec<i64>,
    #[prost(sint64, repeated, packed = "true", tag = "11")]
    pub mtime_deltas: Vec<i64>,

    #[prost(uint32, repeated, packed = "true", tag = "12")]
    pub hardlink_node_idx: Vec<u32>,
    #[prost(uint64, repeated, packed = "true", tag = "13")]
    pub hardlink_devs: Vec<u64>,
    #[prost(uint64, repeated, packed = "true", tag = "14")]
    pub hardlink_inos: Vec<u64>,

    #[prost(uint64, repeated, packed = "true", tag = "15")]
    pub external_dir_ids: Vec<u64>,
}

/// Decoded chunk together with any external child shard links that must be
/// grafted into the returned arena.
#[derive(Debug)]
pub struct DecodedChunk {
    pub arena: TreeArena,
    pub scanned_at: u64,
    /// `(node_id_in_arena, child_dir_id_in_db)`
    pub external_links: Vec<(NodeId, u64)>,
}

/// Encode a protobuf message into a 1-byte codec-tagged frame, using LZ4 when
/// it saves space.
pub fn encode_framed<M: prost::Message>(msg: &M) -> Vec<u8> {
    let raw = msg.encode_to_vec();
    if raw.len() >= 64 {
        let compressed = lz4_flex::compress_prepend_size(&raw);
        if compressed.len() < raw.len() {
            let mut framed = Vec::with_capacity(1 + compressed.len());
            framed.push(CODEC_LZ4);
            framed.extend_from_slice(&compressed);
            return framed;
        }
    }
    let mut framed = Vec::with_capacity(1 + raw.len());
    framed.push(CODEC_RAW);
    framed.extend_from_slice(&raw);
    framed
}

/// Decode a codec-tagged protobuf frame produced by [`encode_framed`].
pub fn decode_framed<M: prost::Message + Default>(
    bytes: &[u8],
) -> io::Result<M> {
    let (&codec, payload) = bytes.split_first().ok_or_else(|| {
        io::Error::new(io::ErrorKind::UnexpectedEof, "empty protobuf frame")
    })?;
    match codec {
        CODEC_RAW => M::decode(payload)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err)),
        CODEC_LZ4 => {
            let raw = lz4_flex::decompress_size_prepended(payload).map_err(
                |err| io::Error::new(io::ErrorKind::InvalidData, err),
            )?;
            M::decode(raw.as_slice())
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
        }
        other => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unsupported protobuf frame codec {other}"),
        )),
    }
}

#[cfg(all(test, feature = "cache-db"))]
thread_local! {
    static HARDLINK_INDEX_VISITS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

#[cfg(all(test, feature = "cache-db"))]
pub(crate) fn reset_hardlink_index_visits() {
    HARDLINK_INDEX_VISITS.with(|c| c.set(0));
}

#[cfg(all(test, feature = "cache-db"))]
pub(crate) fn hardlink_index_visits() -> usize {
    HARDLINK_INDEX_VISITS.with(std::cell::Cell::get)
}

/// Pre-indexed view of an arena's sparse hardlink table, built once per arena
/// so encoding many shards stays `O(nodes + hardlinks)` instead of
/// `O(shards * hardlinks)`.
#[derive(Debug, Default)]
pub struct HardlinkIndex {
    /// Primary `(dev, ino)` for a node. Every file node has at most one
    /// hardlink identity in normal scans, so this avoids per-node `Vec`
    /// allocations.
    first: FxHashMap<NodeId, (u64, u64)>,
    /// Rare overflow if the same `NodeId` has multiple recorded entries.
    overflow: FxHashMap<NodeId, Vec<(u64, u64)>>,
}

impl HardlinkIndex {
    /// Build a hardlink index for `arena` in a single pass over
    /// `arena.hardlinks()`.
    #[must_use]
    pub fn from_arena(arena: &TreeArena) -> Self {
        let links = arena.hardlinks();
        if links.is_empty() {
            return Self::default();
        }
        let mut first = FxHashMap::with_capacity_and_hasher(
            links.len(),
            rustc_hash::FxBuildHasher,
        );
        let mut overflow: FxHashMap<NodeId, Vec<(u64, u64)>> =
            FxHashMap::default();
        for link in links {
            #[cfg(all(test, feature = "cache-db"))]
            HARDLINK_INDEX_VISITS.with(|c| c.set(c.get() + 1));
            match first.entry(link.node) {
                std::collections::hash_map::Entry::Vacant(slot) => {
                    slot.insert((link.dev, link.ino));
                }
                std::collections::hash_map::Entry::Occupied(_) => {
                    overflow
                        .entry(link.node)
                        .or_default()
                        .push((link.dev, link.ino));
                }
            }
        }
        Self { first, overflow }
    }

    pub fn is_empty(&self) -> bool {
        self.first.is_empty()
    }

    fn push_for(
        &self,
        node_id: NodeId,
        preorder_idx: u32,
        node_idxs: &mut Vec<u32>,
        devs: &mut Vec<u64>,
        inos: &mut Vec<u64>,
    ) {
        if let Some(&(dev, ino)) = self.first.get(&node_id) {
            node_idxs.push(preorder_idx);
            devs.push(dev);
            inos.push(ino);
            if !self.overflow.is_empty()
                && let Some(extras) = self.overflow.get(&node_id)
            {
                for &(dev, ino) in extras {
                    node_idxs.push(preorder_idx);
                    devs.push(dev);
                    inos.push(ino);
                }
            }
        }
    }
}

/// Encode a subtree of `arena` rooted at `sub_root` into a columnar
/// [`SubtreeChunk`], stopping at any descendant listed in `external_shards`.
pub fn encode_subtree_chunk<S: BuildHasher>(
    arena: &TreeArena,
    sub_root: NodeId,
    chunk_id: u64,
    root_dir_id: u64,
    scanned_at_unix: u64,
    external_shards: &HashMap<NodeId, u64, S>,
) -> SubtreeChunk {
    let hardlinks = HardlinkIndex::from_arena(arena);
    encode_subtree_chunk_with_hardlinks(
        arena,
        sub_root,
        chunk_id,
        root_dir_id,
        scanned_at_unix,
        external_shards,
        &hardlinks,
    )
}

/// Encode a subtree of `arena` rooted at `sub_root` using a pre-built
/// [`HardlinkIndex`], avoiding `O(shards * hardlinks)` re-indexing when
/// encoding many shards from the same arena.
#[allow(
    clippy::too_many_arguments,
    reason = "mirrors encode_subtree_chunk with a shared hardlink index"
)]
pub fn encode_subtree_chunk_with_hardlinks<S: BuildHasher>(
    arena: &TreeArena,
    sub_root: NodeId,
    chunk_id: u64,
    root_dir_id: u64,
    scanned_at_unix: u64,
    external_shards: &HashMap<NodeId, u64, S>,
    hardlinks: &HardlinkIndex,
) -> SubtreeChunk {
    let mut local_strings = StringPool::new();
    let mut name_ids = Vec::new();
    let mut child_counts = Vec::new();
    let mut flags = Vec::new();
    let mut allocated_bytes = Vec::new();
    let mut apparent_deltas = Vec::new();
    let mut mtime_deltas = Vec::new();
    let mut hardlink_node_idx = Vec::new();
    let mut hardlink_devs = Vec::new();
    let mut hardlink_inos = Vec::new();
    let mut external_dir_ids = Vec::new();

    let base_mtime = arena.node(sub_root).modified;
    let mut prev_mtime = base_mtime;

    let mut stack = vec![sub_root];
    let mut dir_kids = Vec::new();
    while let Some(node_id) = stack.pop() {
        let node = arena.node(node_id);
        let preorder_idx = name_ids.len() as u32;
        let local_name = local_strings.intern(arena.name(node_id));
        name_ids.push(local_name.0);

        let is_external =
            node_id != sub_root && external_shards.contains_key(&node_id);

        let mut bits = node.flags.persistent_bits();
        if is_external {
            bits |= NodeFlags::EXTERNAL_SHARD_REF;
            flags.push(bits);
            child_counts.push(0);
            allocated_bytes.push(0);
            apparent_deltas.push(0);
            mtime_deltas.push(node.modified.saturating_sub(prev_mtime));
            prev_mtime = node.modified;
            external_dir_ids.push(external_shards[&node_id]);
            continue;
        }

        flags.push(bits);

        if node.is_dir() {
            dir_kids.clear();
            dir_kids.extend(arena.child_dirs(node_id));
            let child_count_idx = child_counts.len();
            child_counts.push(0);
            // Derived totals are recomputed on decode; store 0 for dirs to
            // maximize compression and uphold Invariant #2.
            allocated_bytes.push(0);
            apparent_deltas.push(0);
            mtime_deltas.push(node.modified.saturating_sub(prev_mtime));
            prev_mtime = node.modified;

            // Emit direct leaves inline via `direct_leaves` so each packed leaf
            // is decoded sequentially once instead of calling `arena.node` and
            // `arena.name` (`LeafCursor::decode_at`) per leaf.
            let mut leaf_count = 0u32;
            for (leaf_id, leaf, leaf_name) in arena.direct_leaves(node_id) {
                let leaf_preorder_idx = name_ids.len() as u32;
                let local_leaf_name = local_strings.intern(leaf_name);
                name_ids.push(local_leaf_name.0);
                flags.push(leaf.flags.persistent_bits());
                child_counts.push(0);
                allocated_bytes.push(leaf.allocated_bytes);
                let delta = i128::from(leaf.apparent_bytes)
                    - i128::from(leaf.allocated_bytes);
                let clamped = delta
                    .clamp(i128::from(i64::MIN), i128::from(i64::MAX))
                    as i64;
                apparent_deltas.push(clamped);
                mtime_deltas.push(leaf.modified.saturating_sub(prev_mtime));
                prev_mtime = leaf.modified;

                if !hardlinks.is_empty() {
                    hardlinks.push_for(
                        leaf_id,
                        leaf_preorder_idx,
                        &mut hardlink_node_idx,
                        &mut hardlink_devs,
                        &mut hardlink_inos,
                    );
                }
                leaf_count += 1;
            }
            child_counts[child_count_idx] = dir_kids.len() as u32 + leaf_count;

            for &kid in dir_kids.iter().rev() {
                stack.push(kid);
            }
        } else {
            child_counts.push(0);
            allocated_bytes.push(node.allocated_bytes);
            let delta = i128::from(node.apparent_bytes)
                - i128::from(node.allocated_bytes);
            let clamped =
                delta.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64;
            apparent_deltas.push(clamped);
            mtime_deltas.push(node.modified.saturating_sub(prev_mtime));
            prev_mtime = node.modified;

            if !hardlinks.is_empty() {
                hardlinks.push_for(
                    node_id,
                    preorder_idx,
                    &mut hardlink_node_idx,
                    &mut hardlink_devs,
                    &mut hardlink_inos,
                );
            }
        }
    }

    // Prefix-trie front-code the local string dictionary and remap name IDs.
    let (encoded_strings, remap) = local_strings.encode_front_coded();
    for id in &mut name_ids {
        *id = remap[*id as usize].0;
    }

    SubtreeChunk {
        chunk_id,
        root_dir_id,
        scanned_at_unix,
        base_mtime,
        strings: Some(FrontCodedStrings {
            count: local_strings.len() as u32,
            encoded: encoded_strings,
        }),
        name_ids,
        child_counts,
        flags,
        allocated_bytes,
        apparent_deltas,
        mtime_deltas,
        hardlink_node_idx,
        hardlink_devs,
        hardlink_inos,
        external_dir_ids,
    }
}

/// Decode a columnar [`SubtreeChunk`] back into a [`TreeArena`] and its
/// external child shard references.
pub fn decode_subtree_chunk(
    chunk: &SubtreeChunk,
    root_path: PathBuf,
) -> io::Result<DecodedChunk> {
    let (count, strings) = validate_and_decode_chunk_header(chunk)?;
    let root_name_raw = chunk.name_ids[0];

    let mut arena = TreeArena::with_capacity(
        root_path,
        strings.get(NameId(root_name_raw)),
        count,
    );
    if chunk.scanned_at_unix > 0 {
        arena.set_base_scanned_at(chunk.scanned_at_unix);
    }
    let root = arena.root();
    let external_links =
        decode_chunk_body_into(chunk, &strings, &mut arena, root)?;

    Ok(DecodedChunk {
        arena,
        scanned_at: chunk.scanned_at_unix,
        external_links,
    })
}

/// Decode a columnar [`SubtreeChunk`] directly into an existing [`TreeArena`]
/// anchored at `target_root`, avoiding temporary per-shard arenas and
/// re-packing leaf blocks on recursive shard loads.
pub fn decode_subtree_chunk_into(
    chunk: &SubtreeChunk,
    arena: &mut TreeArena,
    target_root: NodeId,
) -> io::Result<Vec<(NodeId, u64)>> {
    let (_count, strings) = validate_and_decode_chunk_header(chunk)?;
    decode_chunk_body_into(chunk, &strings, arena, target_root)
}

fn validate_and_decode_chunk_header(
    chunk: &SubtreeChunk,
) -> io::Result<(usize, StringPool)> {
    let count = chunk.name_ids.len();
    if count == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "empty subtree chunk",
        ));
    }
    if chunk.child_counts.len() != count
        || chunk.flags.len() != count
        || chunk.allocated_bytes.len() != count
        || chunk.apparent_deltas.len() != count
        || chunk.mtime_deltas.len() != count
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "mismatched columnar lengths in subtree chunk",
        ));
    }
    if chunk.hardlink_node_idx.len() != chunk.hardlink_devs.len()
        || chunk.hardlink_node_idx.len() != chunk.hardlink_inos.len()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "mismatched hardlink arrays in subtree chunk",
        ));
    }

    let strings = match &chunk.strings {
        Some(dict) => {
            StringPool::decode_front_coded(dict.count, &dict.encoded)?
        }
        None => StringPool::new(),
    };

    let root_name_raw = chunk.name_ids[0];
    if (root_name_raw as usize) >= strings.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "root name_id out of bounds in subtree chunk",
        ));
    }

    Ok((count, strings))
}

fn decode_chunk_body_into(
    chunk: &SubtreeChunk,
    strings: &StringPool,
    arena: &mut TreeArena,
    target_root: NodeId,
) -> io::Result<Vec<(NodeId, u64)>> {
    let count = chunk.name_ids.len();
    let mut node_ids: Vec<NodeId> = Vec::with_capacity(count);
    let mut external_links = Vec::with_capacity(chunk.external_dir_ids.len());
    let mut ext_cursor = 0usize;
    let mut cur_mtime = chunk.base_mtime;

    // Stack of `(parent_node_id, remaining_children_expected)`.
    let mut parent_stack: Vec<(NodeId, u32)> = Vec::new();

    for idx in 0..count {
        let name_raw = chunk.name_ids[idx];
        if (name_raw as usize) >= strings.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "name_id out of bounds in subtree chunk",
            ));
        }

        let parent = if idx == 0 {
            None
        } else {
            let Some(&(parent_id, _)) = parent_stack.last() else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "orphan node in subtree chunk preorder",
                ));
            };
            Some(parent_id)
        };

        if let Some((_, remaining)) = parent_stack.last_mut() {
            *remaining -= 1;
            if *remaining == 0 {
                parent_stack.pop();
            }
        }

        let raw_flags = chunk.flags[idx];
        let mut node_flags = NodeFlags(raw_flags);
        let is_external = node_flags.has(NodeFlags::EXTERNAL_SHARD_REF);
        node_flags.set(NodeFlags::EXTERNAL_SHARD_REF, false);

        cur_mtime = cur_mtime.saturating_add(chunk.mtime_deltas[idx]);
        let alloc = chunk.allocated_bytes[idx];
        let is_dir = node_flags.kind().is_dir();
        let apparent = if is_dir {
            0
        } else {
            let sum =
                i128::from(alloc) + i128::from(chunk.apparent_deltas[idx]);
            sum.max(0) as u64
        };

        if idx == 0 && !is_dir {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "subtree chunk root must be a directory",
            ));
        }
        if !is_dir && (is_external || chunk.child_counts[idx] > 0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "non-directory node cannot have children or external shard ref",
            ));
        }

        let id = if idx == 0 {
            arena.set_dir_modified(target_root, cur_mtime);
            arena.set_dir_flag(
                target_root,
                NodeFlags::READ_ERROR,
                node_flags.has(NodeFlags::READ_ERROR),
            );
            arena.set_dir_flag(
                target_root,
                NodeFlags::MOUNT_BOUNDARY,
                node_flags.has(NodeFlags::MOUNT_BOUNDARY),
            );
            arena.set_dir_flag(
                target_root,
                NodeFlags::LOSSY_NAME,
                node_flags.has(NodeFlags::LOSSY_NAME),
            );
            arena.set_dir_flag(
                target_root,
                NodeFlags::HIDDEN,
                node_flags.has(NodeFlags::HIDDEN),
            );
            if chunk.scanned_at_unix > 0 {
                arena.set_dir_status(
                    target_root,
                    SubtreeStatus::Fresh {
                        scanned_at: chunk.scanned_at_unix,
                    },
                );
            }
            target_root
        } else {
            let parent_id = parent.expect("non-root has parent");
            let name = strings.get(NameId(name_raw));
            if is_dir {
                if chunk.scanned_at_unix > 0 {
                    node_flags.set_status_tag(
                        SubtreeStatus::Fresh {
                            scanned_at: chunk.scanned_at_unix,
                        }
                        .tag(),
                    );
                }
                arena.add_dir(
                    parent_id,
                    name,
                    cur_mtime,
                    node_flags,
                    chunk.scanned_at_unix,
                )
            } else {
                arena.add_child(
                    parent_id,
                    name,
                    node_flags.kind(),
                    alloc,
                    apparent,
                    cur_mtime,
                    node_flags,
                )
            }
        };
        node_ids.push(id);

        if is_external {
            let Some(&ext_dir_id) = chunk.external_dir_ids.get(ext_cursor)
            else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "missing external_dir_id for shard ref",
                ));
            };
            ext_cursor += 1;
            external_links.push((id, ext_dir_id));
        } else {
            let child_count = chunk.child_counts[idx];
            if child_count > 0 {
                parent_stack.push((id, child_count));
            }
        }
    }

    if !parent_stack.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "truncated children in subtree chunk",
        ));
    }

    for ((&node_idx, &dev), &ino) in chunk
        .hardlink_node_idx
        .iter()
        .zip(&chunk.hardlink_devs)
        .zip(&chunk.hardlink_inos)
    {
        let Some(&node) = node_ids.get(node_idx as usize) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "hardlink node index out of bounds",
            ));
        };
        arena.record_hardlink(node, dev, ino);
    }

    // Pack this shard's staged leaves immediately so multi-shard loads never
    // accumulate unpacked `PendingLeaf` heap strings across the whole disk.
    arena.flush_pending_leaves();

    Ok(external_links)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::NodeKind;

    #[test]
    fn subtree_chunk_roundtrips_columnar_data_and_hardlinks() {
        let mut arena = TreeArena::new(PathBuf::from("/data"), "data");
        let sub = arena.add_child(
            arena.root(),
            "crates",
            NodeKind::Directory,
            0,
            0,
            1_700_000_000,
            NodeFlags::new(NodeKind::Directory),
        );
        let f1 = arena.add_child(
            sub,
            "Cargo.toml",
            NodeKind::File,
            4096,
            1234,
            1_700_000_100,
            NodeFlags::new(NodeKind::File),
        );
        let f2 = arena.add_child(
            sub,
            "Cargo.lock",
            NodeKind::File,
            4096,
            1234,
            1_700_000_200,
            NodeFlags::new(NodeKind::File),
        );
        arena.record_hardlink(f1, 42, 777);
        arena.record_hardlink(f2, 42, 777);

        let chunk = encode_subtree_chunk(
            &arena,
            arena.root(),
            1,
            10,
            1_700_001_000,
            &FxHashMap::default(),
        );
        let framed = encode_framed(&chunk);
        let decoded_proto: SubtreeChunk =
            decode_framed(&framed).expect("decode frame");
        let mut decoded =
            decode_subtree_chunk(&decoded_proto, PathBuf::from("/data"))
                .expect("decode chunk");
        decoded.arena.aggregate(true, true);

        assert_eq!(decoded.scanned_at, 1_700_001_000);
        assert_eq!(decoded.arena.len(), 4);
        assert_eq!(
            decoded.arena.node(decoded.arena.root()).allocated_bytes,
            4096
        );
        assert_eq!(
            decoded.arena.node(decoded.arena.root()).apparent_bytes,
            1234
        );
        assert_eq!(decoded.arena.node(decoded.arena.root()).files, 2);
        assert_eq!(decoded.arena.hardlinks().len(), 2);
    }

    #[test]
    fn external_shard_refs_stop_traversal_and_decode_links() {
        let mut arena = TreeArena::new(PathBuf::from("/root"), "root");
        let big = arena.add_child(
            arena.root(),
            "big",
            NodeKind::Directory,
            0,
            0,
            100,
            NodeFlags::new(NodeKind::Directory),
        );
        let _inside = arena.add_child(
            big,
            "hidden_inside_shard.bin",
            NodeKind::File,
            8192,
            8000,
            100,
            NodeFlags::new(NodeKind::File),
        );
        let _sibling = arena.add_child(
            arena.root(),
            "small.txt",
            NodeKind::File,
            4096,
            12,
            100,
            NodeFlags::new(NodeKind::File),
        );

        let mut ext = FxHashMap::default();
        ext.insert(big, 999);

        let chunk =
            encode_subtree_chunk(&arena, arena.root(), 1, 1, 5000, &ext);
        let decoded = decode_subtree_chunk(&chunk, PathBuf::from("/root"))
            .expect("decode");
        // Only root, big (stub ref), and small.txt should be in this chunk.
        assert_eq!(decoded.arena.len(), 3);
        assert_eq!(decoded.external_links.len(), 1);
        assert_eq!(decoded.external_links[0].1, 999);
        assert_eq!(decoded.arena.name(decoded.external_links[0].0), "big");
    }

    #[test]
    fn decode_subtree_chunk_rejects_non_dir_parents_and_roots() {
        let mut arena = TreeArena::new(PathBuf::from("/root"), "root");
        arena.add_child(
            arena.root(),
            "leaf.txt",
            NodeKind::File,
            4096,
            10,
            100,
            NodeFlags::new(NodeKind::File),
        );
        let ext = FxHashMap::default();
        let mut chunk =
            encode_subtree_chunk(&arena, arena.root(), 1, 1, 5000, &ext);
        // Corrupt root node kind from Directory (0) to File (1).
        chunk.flags[0] = (chunk.flags[0] & !0b11) | NodeKind::File.to_bits();
        let err = decode_subtree_chunk(&chunk, PathBuf::from("/root"))
            .expect_err("non-dir root must be rejected");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        // Restore root kind, corrupt leaf to claim child_count = 1.
        chunk.flags[0] =
            (chunk.flags[0] & !0b11) | NodeKind::Directory.to_bits();
        chunk.child_counts[1] = 1;
        let err = decode_subtree_chunk(&chunk, PathBuf::from("/root"))
            .expect_err("leaf with children must be rejected");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn encode_subtree_chunk_avoids_leaf_decode_at() {
        let mut arena = TreeArena::new(PathBuf::from("/big"), "big");
        let root = arena.root();
        let sub = arena.add_dir(
            root,
            "sub",
            100,
            NodeFlags::new(NodeKind::Directory),
            1000,
        );
        for i in 0..600u32 {
            let f = arena.add_child(
                sub,
                &format!("file_{i:04}.bin"),
                NodeKind::File,
                4096,
                1000 + u64::from(i),
                100 + i64::from(i),
                NodeFlags::new(NodeKind::File),
            );
            if i == 10 || i == 20 {
                arena.record_hardlink(f, 1, 99);
            }
        }
        arena.finish_building();
        arena.aggregate(true, true);

        crate::leaves::reset_decode_at_calls();
        let chunk = encode_subtree_chunk(
            &arena,
            root,
            1,
            1,
            1000,
            &FxHashMap::default(),
        );
        let calls = crate::leaves::decode_at_calls();
        assert_eq!(
            calls, 0,
            "encode_subtree_chunk must decode packed leaves sequentially via direct_leaves, not LeafCursor::decode_at (saw {calls} calls)"
        );

        let mut decoded = decode_subtree_chunk(&chunk, PathBuf::from("/big"))
            .expect("decode");
        decoded.arena.finish_building();
        decoded.arena.aggregate(true, true);
        assert_eq!(decoded.arena.len(), arena.len());
        assert_eq!(
            decoded.arena.node(decoded.arena.root()).allocated_bytes,
            arena.node(root).allocated_bytes
        );
        assert_eq!(
            decoded.arena.node(decoded.arena.root()).files,
            arena.node(root).files
        );
        assert_eq!(decoded.arena.hardlinks().len(), 2);
    }

    #[test]
    fn shared_hardlink_index_matches_single_shot_encoder_and_handles_multi_entry()
     {
        let mut seed: u64 = 0x5eed_c0de_7ee5;
        let mut next = move || {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            seed >> 33
        };

        let mut arena = TreeArena::new(PathBuf::from("/root"), "root");
        let mut dirs = vec![arena.root()];
        let mut ext: FxHashMap<NodeId, u64> = FxHashMap::default();
        let mut next_ext_id = 100u64;

        for d in 0..12 {
            let parent = dirs[(next() as usize) % dirs.len()];
            let dir = arena.add_child(
                parent,
                &format!("d{d}"),
                NodeKind::Directory,
                0,
                0,
                100 + d,
                NodeFlags::new(NodeKind::Directory),
            );
            dirs.push(dir);
            if d % 3 == 0 {
                ext.insert(dir, next_ext_id);
                next_ext_id += 1;
            }
            for f in 0..8 {
                let file = arena.add_child(
                    dir,
                    &format!("f{f}.bin"),
                    NodeKind::File,
                    4096,
                    500 + (next() % 1000),
                    200 + f,
                    NodeFlags::new(NodeKind::File),
                );
                let roll = next() % 4;
                if roll == 0 {
                    arena.record_hardlink(file, 1, (next() % 16) + 1);
                } else if roll == 1 {
                    // Exercise the overflow bucket when one node records
                    // multiple hardlink entries.
                    arena.record_hardlink(file, 1, (next() % 16) + 1);
                    arena.record_hardlink(file, 2, (next() % 16) + 100);
                }
            }
        }
        arena.finish_building();

        let shared_index = HardlinkIndex::from_arena(&arena);
        let mut total_multi_entry_nodes = 0usize;
        for &sub_root in &dirs {
            let expected =
                encode_subtree_chunk(&arena, sub_root, 1, 2, 5000, &ext);
            let actual = encode_subtree_chunk_with_hardlinks(
                &arena,
                sub_root,
                1,
                2,
                5000,
                &ext,
                &shared_index,
            );
            assert_eq!(actual, expected);

            // Independent oracle: walk `sub_root` in chunk preorder (direct
            // leaves then child dirs, stopping at external shards) and collect
            // hardlink records directly from `arena.hardlinks()` without going
            // through `HardlinkIndex`.
            let mut oracle: Vec<(u32, u64, u64)> = Vec::new();
            let mut stack = vec![sub_root];
            let mut kids = Vec::new();
            let mut preorder_idx = 0u32;
            while let Some(node_id) = stack.pop() {
                let idx = preorder_idx;
                preorder_idx += 1;
                if node_id != sub_root && ext.contains_key(&node_id) {
                    continue;
                }
                if arena.node(node_id).is_dir() {
                    for (leaf_id, _, _) in arena.direct_leaves(node_id) {
                        let leaf_idx = preorder_idx;
                        preorder_idx += 1;
                        let before = oracle.len();
                        for link in arena.hardlinks() {
                            if link.node == leaf_id {
                                oracle.push((leaf_idx, link.dev, link.ino));
                            }
                        }
                        if oracle.len() - before > 1 {
                            total_multi_entry_nodes += 1;
                        }
                    }
                    kids.clear();
                    kids.extend(arena.child_dirs(node_id));
                    for &kid in kids.iter().rev() {
                        stack.push(kid);
                    }
                } else {
                    let before = oracle.len();
                    for link in arena.hardlinks() {
                        if link.node == node_id {
                            oracle.push((idx, link.dev, link.ino));
                        }
                    }
                    if oracle.len() - before > 1 {
                        total_multi_entry_nodes += 1;
                    }
                }
            }

            let encoded_links: Vec<(u32, u64, u64)> = actual
                .hardlink_node_idx
                .iter()
                .zip(&actual.hardlink_devs)
                .zip(&actual.hardlink_inos)
                .map(|((&idx, &dev), &ino)| (idx, dev, ino))
                .collect();
            assert_eq!(encoded_links, oracle);

            let decoded =
                decode_subtree_chunk(&actual, arena.path_of(sub_root))
                    .expect("decode");
            let decoded_links: Vec<(u64, u64)> = decoded
                .arena
                .hardlinks()
                .iter()
                .map(|l| (l.dev, l.ino))
                .collect();
            let oracle_pairs: Vec<(u64, u64)> =
                oracle.iter().map(|&(_, dev, ino)| (dev, ino)).collect();
            assert_eq!(decoded_links, oracle_pairs);
        }
        assert!(
            total_multi_entry_nodes > 0,
            "test must exercise multi-entry hardlink overflow"
        );
    }
}
