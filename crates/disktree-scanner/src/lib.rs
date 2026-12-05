//! `disktree-scanner`: high-efficiency filesystem scanner with a compact
//! directory/packed-leaf arena tree, two-stage bounded-write ephemeral disk
//! spill, flat mmap-able compact snapshots, columnar Protobuf cache DB,
//! priority-interruptible stale-while-revalidate (SWR), and automatic fallback
//! to in-memory or streaming modes.

pub mod backend;
pub(crate) mod compact;
pub mod db;
pub(crate) mod leaves;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(windows)]
pub mod mft;
pub mod mounts;
pub(crate) mod names;
pub mod proto;
pub mod session;
pub mod snapshot;
pub mod spill;
#[cfg(test)]
mod spill_tests;
pub mod stream;
pub mod strings;
pub mod tree;
pub mod types;
pub mod walk;
#[cfg(windows)]
pub mod windows;

pub use backend::{DirEntryMeta, ScanBackend};
pub use db::{CacheDb, CachedSubtree, InvalidateReport, SubtreeCatalog};
pub use mounts::{default_cache_db_path, space_info};
pub use session::{ScanEvent, ScanSession, ScanSnapshot, Scanner};
pub use snapshot::{
    CompactSnapshot, SnapshotStore, estimate_snapshot_bytes, load_snapshot,
    save_snapshot,
};
pub use spill::{SpillBudget, SpillFallback, SpillPolicy, SpillStats};
pub use stream::{
    StreamConfig, StreamItem, stream_walk, stream_walk_with_config,
};
pub use strings::{NameId, StringPool};
pub use tree::{
    ArenaNode, ChildrenIter, DirectLeavesIter, HardlinkEntry, NodeFlags,
    NodeId, RawLeaf, RawLeafRef, TreeArena,
};
pub use types::{
    ActiveStorageMode, CachePolicy, CacheStats, DEFAULT_CACHE_TTL,
    DEFAULT_MAX_DB_BYTES, DEFAULT_MIN_FREE_HEADROOM, FallbackReason, Freshness,
    HostIdentity, HostKey, Metric, NodeKind, Priority, ScanOptions, ScanStats,
    SpaceInfo, StorageMode, SubtreeStatus, unix_now,
};
pub use walk::{
    DirFreshness, DirTallyHook, PauseGate, SkipOracle, WalkConfig, WalkOutcome,
    WalkProgress,
};
