//! Parallel Rayon filesystem walker writing directly into compact
//! [`TreeArena`] storage with cache-skip grafting and priority-interruptible
//! pausing.
//!
//! Follows `disktree`'s core invariants:
//! - One `rayon::scope` per scan root so stack depth is O(1).
//! - `+1` completion sentinel on every directory so no directory completes
//!   before both its direct scan and every child task finish (Invariant #3).
//! - Both `allocated_bytes` and `apparent_bytes` captured in a single metadata
//!   pass (Invariant #1), and hidden entries flagged rather than dropped from
//!   raw storage so `-a` and `-H` toggle instantly without rescanning.
//! - Direct leaves are pre-sorted off-lock and packed straight into
//!   [`TreeArena`] leaf blocks, eliminating intermediate `BuiltNode` trees.
//! - Lock-free `SkipOracle` checks fresh subtrees before touching disk,
//!   and `PauseGate` parks background workers cleanly whenever a user-focused
//!   `Priority::Immediate` subtree preempts the refresh.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Instant;

use rayon::Scope;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::leaves::{
    BLOCK_SORTED_ALLOC, BLOCK_SORTED_APPARENT, BLOCK_SORTED_FILES,
};
use crate::mounts::{mount_boundaries_for, never_scanned};
#[cfg(not(target_os = "linux"))]
use crate::stream::measure_both;
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
use crate::stream::nlink_of;
use crate::stream::{device_of, inode_of, modified_seconds};
use crate::tree::{NodeFlags, NodeId, RawLeaf, TreeArena};
use crate::types::{
    Metric, NodeKind, ScanOptions, ScanStats, SubtreeStatus, unix_now,
};

/// Callback invoked right as a directory begins walking.
pub type DirStartHook = Arc<dyn Fn(&Path) + Send + Sync>;

/// Callback invoked once per walked directory with its direct file totals:
/// `(dir_path, allocated_bytes, apparent_bytes, files)`.
pub type DirTallyHook = Arc<dyn Fn(&Path, u64, u64, u64) + Send + Sync>;

/// Callback invoked when a complete, uncancelled subtree finishes walking
/// (used for cadence-based incremental DB checkpointing and live UI updates):
/// `(dir_path, depth, materialized_arena)`.
pub type DirCompleteHook =
    Arc<dyn Fn(PathBuf, usize, Arc<TreeArena>) + Send + Sync>;

/// Callback loading a cached shard by `dir_id` and path.
pub type ShardLoader =
    Arc<dyn Fn(u64, &Path) -> Option<TreeArena> + Send + Sync>;

/// Maximum number of per-path error strings retained on [`WalkProgress`].
const MAX_ERROR_DETAIL: usize = 50;

/// Minimum node count before a `depth == 2` directory is checkpointed
/// independently (every `depth == 1` directory is always eligible).
const DEPTH2_CHECKPOINT_THRESHOLD: usize = 512;

/// Pure state machine for [`PauseGate`].
///
/// Atomic transition: `step(state, event) -> (state, Vec<Effect>)`.
/// `Cancelled` is terminal: later `Pause` or `Resume` events are ignored.
mod gate_machine {
    use std::num::NonZeroUsize;

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub enum State {
        #[default]
        Running,
        Paused {
            holds: NonZeroUsize,
        },
        Cancelled,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Event {
        Pause,
        Resume,
        Cancel,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Effect {
        WakeAll,
    }

    pub fn step(state: State, event: Event) -> (State, Vec<Effect>) {
        match (state, event) {
            (State::Running, Event::Pause) => (
                State::Paused {
                    holds: NonZeroUsize::MIN,
                },
                vec![],
            ),
            (State::Paused { holds }, Event::Pause) => (
                State::Paused {
                    holds: holds.saturating_add(1),
                },
                vec![],
            ),
            (State::Paused { holds }, Event::Resume) => {
                match NonZeroUsize::new(holds.get() - 1) {
                    Some(remaining) => {
                        (State::Paused { holds: remaining }, vec![])
                    }
                    None => (State::Running, vec![Effect::WakeAll]),
                }
            }
            (State::Running, Event::Resume) => (State::Running, vec![]),
            (State::Running | State::Paused { .. }, Event::Cancel) => {
                (State::Cancelled, vec![Effect::WakeAll])
            }
            (
                State::Cancelled,
                Event::Pause | Event::Resume | Event::Cancel,
            ) => (State::Cancelled, vec![]),
        }
    }
}

/// Cooperative pause gate that lets `Priority::Immediate` scans preempt
/// background directory workers cleanly between syscalls and resume them once
/// immediate work finishes.
#[derive(Debug, Default)]
pub struct PauseGate {
    state: Mutex<gate_machine::State>,
    cv: Condvar,
}

impl PauseGate {
    pub fn new() -> Self {
        Self::default()
    }

    fn apply(&self, event: gate_machine::Event) {
        let effects = {
            let mut guard = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let (next, effects) = gate_machine::step(*guard, event);
            *guard = next;
            effects
        };
        for effect in effects {
            self.perform(effect);
        }
    }

    fn perform(&self, effect: gate_machine::Effect) {
        match effect {
            gate_machine::Effect::WakeAll => self.cv.notify_all(),
        }
    }

    /// Pause background workers while an immediate subtree task runs.
    pub fn pause(&self) {
        self.apply(gate_machine::Event::Pause);
    }

    /// Release one immediate hold; wakes background workers when returning to
    /// `Running`.
    pub fn resume(&self) {
        self.apply(gate_machine::Event::Resume);
    }

    /// Transition to terminal `Cancelled` and wake any parked workers.
    pub fn cancel(&self) {
        self.apply(gate_machine::Event::Cancel);
    }

    /// Wait while in `Paused` (returns immediately on `Running` or `Cancelled`).
    pub fn wait_if_paused(&self, cancel: &AtomicBool) {
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while matches!(*guard, gate_machine::State::Paused { .. })
            && !cancel.load(Ordering::Relaxed)
        {
            guard = self
                .cv
                .wait(guard)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        drop(guard);
    }
}

/// Freshness tier of a subdirectory for priority-ordered traversal.
///
/// Scheduling order:
/// 1. `Priority::Immediate` (user-requested, preempts via [`PauseGate`])
/// 2. [`Self::Unscanned`] (no cached data at all — fill blind spots first)
/// 3. [`Self::Stale`] (cached data exists, older than TTL — oldest first, last)
/// 4. [`Self::Fresh`] (within TTL — grafted from cache without touching disk)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DirFreshness {
    /// Cached and within TTL: graft without walking disk.
    Fresh,
    /// No complete cached data (missing, stub, or invalidated): walk first.
    Unscanned,
    /// Complete cached data exists, older than TTL: defer and walk oldest-first.
    Stale { scanned_at: u64 },
}

/// Oracle consulted before entering a subdirectory.
///
/// Reuses already-fresh cached (or freshly prioritized) subtrees without
/// touching disk, and classifies remaining subdirectories as unscanned vs stale.
pub trait SkipOracle: Send + Sync {
    /// If `path` is already fresh and compatible, return its ready
    /// [`TreeArena`] to graft directly into the walk.
    fn try_reuse(&self, path: &Path) -> Option<TreeArena>;

    /// Whether this oracle has any fresh subtrees available to reuse. Returning
    /// `false` lets hot loops skip per-directory path construction on cold scans.
    fn has_fresh(&self) -> bool {
        true
    }

    /// Classify `path` for priority ordering: unscanned (no data) walks before
    /// stale (has cached data).
    fn freshness(&self, _path: &Path) -> DirFreshness {
        DirFreshness::Unscanned
    }
}

/// Live atomic counters published while a walk is in progress.
#[derive(Debug, Default)]
pub struct WalkProgress {
    pub files: AtomicU64,
    pub dirs: AtomicU64,
    pub allocated_bytes: AtomicU64,
    pub apparent_bytes: AtomicU64,
    pub errors: AtomicU64,
    pub skipped_fresh_dirs: AtomicU64,
    pub walked_dirs: AtomicU64,
    pub active_path: Mutex<Option<PathBuf>>,
    pub messages: Mutex<Vec<String>>,
}

impl WalkProgress {
    pub fn record_error(&self, path: &Path, error: &io::Error) {
        self.errors.fetch_add(1, Ordering::Relaxed);
        let mut messages = self
            .messages
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if messages.len() < MAX_ERROR_DETAIL {
            messages.push(format!("{}: {error}", path.display()));
        }
        drop(messages);
    }

    pub fn messages(&self) -> Vec<String> {
        self.messages
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn snapshot(&self, duration_ms: u64) -> ScanStats {
        ScanStats {
            files: self.files.load(Ordering::Relaxed),
            dirs: self.dirs.load(Ordering::Relaxed),
            allocated_bytes: self.allocated_bytes.load(Ordering::Relaxed),
            apparent_bytes: self.apparent_bytes.load(Ordering::Relaxed),
            errors: self.errors.load(Ordering::Relaxed),
            skipped_fresh_dirs: self.skipped_fresh_dirs.load(Ordering::Relaxed),
            walked_dirs: self.walked_dirs.load(Ordering::Relaxed),
            duration_ms,
        }
    }
}

/// Parameters controlling a single parallel walk.
pub struct WalkConfig<'a> {
    pub options: &'a ScanOptions,
    pub cancel: Arc<AtomicBool>,
    pub progress: Arc<WalkProgress>,
    pub pause_gate: Option<Arc<PauseGate>>,
    pub skip_oracle: Option<Arc<dyn SkipOracle>>,
    /// Optional hook invoked right as a directory begins walking (for live
    /// `SubtreeStatus::Updating` indicators).
    pub on_dir_start: Option<DirStartHook>,
    /// Optional hook invoked after a directory's direct files are tallied (for
    /// live treemap previews during cold scans).
    pub on_dir_tally: Option<DirTallyHook>,
    /// Optional hook invoked when a complete `depth == 1` (or large `depth == 2`)
    /// subtree finishes walking, for incremental checkpointing and live UI
    /// updates without blocking scan workers.
    pub on_dir_complete: Option<DirCompleteHook>,
}

impl std::fmt::Debug for WalkConfig<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WalkConfig")
            .field("options", self.options)
            .field("has_pause_gate", &self.pause_gate.is_some())
            .field("has_skip_oracle", &self.skip_oracle.is_some())
            .finish_non_exhaustive()
    }
}

/// Result of a completed parallel walk.
#[derive(Debug)]
pub struct WalkOutcome {
    pub arena: TreeArena,
    pub stats: ScanStats,
    pub scanned_at: u64,
    pub cancelled: bool,
}

/// Default worker cap on macOS.
///
/// APFS catalog and object-map lookups contend on container `IORWLock`s past
/// ~6 concurrent walkers on Apple Silicon: 6 workers match or beat higher
/// counts in wall time while cutting total scan CPU roughly in half.
pub const MACOS_DEFAULT_WORKER_CAP: usize = 6;

/// Default worker cap on non-macOS hosts (multi-socket / many-core servers).
const NON_MACOS_DEFAULT_WORKER_CAP: usize = 32;

/// Pure default worker heuristic parameterized by platform ceiling
/// `max_workers`.
#[must_use]
pub(crate) const fn default_worker_threads_with_cap(
    cpus: usize,
    max_workers: usize,
) -> usize {
    let cap = if max_workers == 0 { 1 } else { max_workers };
    let chosen = if cpus <= 1 {
        1
    } else if cpus <= 4 {
        cpus
    } else if cpus <= 8 {
        4
    } else {
        cpus / 2
    };
    if chosen > cap { cap } else { chosen }
}

/// Choose a balanced worker count from the host's logical CPU count when the
/// caller does not pass an explicit `--scan-threads` override or
/// `RAYON_NUM_THREADS`.
///
/// Stays quiet on laptops (4–6 workers on macOS APFS, 4–8 on 4–16 logical CPUs
/// elsewhere) while letting non-macOS multi-socket / many-core servers scale up
/// to 32 workers.
#[must_use]
pub const fn default_worker_threads(cpus: usize) -> usize {
    let cap = if cfg!(target_os = "macos") {
        MACOS_DEFAULT_WORKER_CAP
    } else {
        NON_MACOS_DEFAULT_WORKER_CAP
    };
    default_worker_threads_with_cap(cpus, cap)
}

/// Parse a `RAYON_NUM_THREADS`-style environment value.
///
/// Matches Rayon's own convention: positive integers apply, while `0`, empty
/// strings, and unparseable values are ignored so callers fall back to
/// [`default_worker_threads`].
#[must_use]
pub(crate) fn parse_env_threads(raw: Option<&str>) -> Option<usize> {
    raw.and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|&n| n > 0)
}

/// Resolve the effective worker count for a scan or post-walk pass.
///
/// Precedence:
/// 1. Explicit `ScanOptions::threads` (`--scan-threads N`), clamped to `1..=cpus`.
/// 2. `RAYON_NUM_THREADS` when set to a positive integer, clamped to `1..=cpus`.
/// 3. [`default_worker_threads(cpus)`].
#[must_use]
pub const fn resolve_worker_threads(
    explicit: Option<usize>,
    env_threads: Option<usize>,
    cpus: usize,
) -> usize {
    let cpus = if cpus == 0 { 1 } else { cpus };
    let requested = match explicit {
        Some(n) => Some(n),
        None => match env_threads {
            Some(n) if n > 0 => Some(n),
            _ => None,
        },
    };
    match requested {
        Some(n) => {
            if n <= 1 {
                1
            } else if n > cpus {
                cpus
            } else {
                n
            }
        }
        None => default_worker_threads(cpus),
    }
}

/// Effective worker count for the current host, applying explicit
/// `ScanOptions::threads`, `RAYON_NUM_THREADS`, or [`default_worker_threads`].
#[must_use]
pub fn effective_worker_threads(explicit: Option<usize>) -> usize {
    let cpus = std::thread::available_parallelism().map_or(1, usize::from);
    let env_raw = std::env::var("RAYON_NUM_THREADS").ok();
    let env_threads = parse_env_threads(env_raw.as_deref());
    resolve_worker_threads(explicit, env_threads, cpus)
}

/// True only when running inside an active Rayon worker pool with more than
/// one thread.
///
/// Checks `rayon::current_thread_index()` first so calling this from a plain
/// thread never initializes Rayon's unbounded global thread pool.
#[inline]
pub(crate) fn in_parallel_pool() -> bool {
    rayon::current_thread_index().is_some() && rayon::current_num_threads() > 1
}

fn build_worker_pool(threads: usize) -> io::Result<rayon::ThreadPool> {
    rayon::ThreadPoolBuilder::new()
        .num_threads(threads.max(1))
        .thread_name(|index| format!("disktree-walk-{index}"))
        .build()
        .map_err(io::Error::other)
}

/// Execute `f` inside a bounded Rayon pool sized by
/// [`effective_worker_threads`].
///
/// Runs `f` directly on the current thread when the resolved budget is `1` or
/// when already inside a bounded Rayon pool with at most `budget` workers.
/// Never initializes Rayon's global thread pool, and falls back to the current
/// thread if the OS refuses to spawn a temporary worker pool.
pub fn with_worker_pool<R: Send>(
    threads: Option<usize>,
    f: impl FnOnce() -> R + Send,
) -> R {
    let budget = effective_worker_threads(threads);
    if rayon::current_thread_index().is_some() {
        if rayon::current_num_threads() <= budget {
            return f();
        }
    } else if budget <= 1 {
        return f();
    }
    match build_worker_pool(budget) {
        Ok(pool) => pool.install(f),
        Err(_) => f(),
    }
}

/// Pre-sort a directory's direct leaves off-lock so `sort_children` can skip
/// decoding and rewriting packed leaf blocks.
pub(crate) fn presort_raw_leaves(leaves: &mut [RawLeaf], metric: Metric) -> u8 {
    if leaves.len() <= 1 {
        return BLOCK_SORTED_ALLOC | BLOCK_SORTED_APPARENT | BLOCK_SORTED_FILES;
    }
    match metric {
        Metric::Bytes => {
            leaves.sort_unstable_by(|a, b| {
                b.allocated_bytes
                    .cmp(&a.allocated_bytes)
                    .then_with(|| a.name.cmp(&b.name))
            });
            BLOCK_SORTED_ALLOC
        }
        Metric::ApparentBytes => {
            leaves.sort_unstable_by(|a, b| {
                b.apparent_bytes
                    .cmp(&a.apparent_bytes)
                    .then_with(|| a.name.cmp(&b.name))
            });
            BLOCK_SORTED_APPARENT
        }
        Metric::Files => {
            leaves.sort_unstable_by(|a, b| {
                let fa = u8::from(a.flags.kind() == NodeKind::File);
                let fb = u8::from(b.flags.kind() == NodeKind::File);
                fb.cmp(&fa).then_with(|| a.name.cmp(&b.name))
            });
            BLOCK_SORTED_FILES
        }
    }
}

/// Walk `root` in parallel, grafting any fresh subtrees returned by
/// `config.skip_oracle`, and returning the aggregated, sorted [`TreeArena`].
pub fn walk_parallel(
    root: &Path,
    config: WalkConfig<'_>,
) -> io::Result<WalkOutcome> {
    let started = Instant::now();
    let started_unix = unix_now();
    let canonical_root =
        root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let root_meta = fs::metadata(&canonical_root)?;
    if !root_meta.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a directory", root.display()),
        ));
    }
    let root_dev = device_of(&root_meta);

    let never = never_scanned(&canonical_root);
    let foreign_mounts = if config.options.one_filesystem {
        mount_boundaries_for(&canonical_root)
    } else {
        None
    };
    #[cfg(target_os = "linux")]
    let mount_parents = {
        let mut parents: FxHashSet<PathBuf> = FxHashSet::default();
        for path in &never {
            if let Some(parent) = path.parent() {
                parents.insert(parent.to_path_buf());
            }
        }
        if let Some(mounts) = &foreign_mounts {
            for path in mounts {
                if let Some(parent) = path.parent() {
                    parents.insert(parent.to_path_buf());
                }
            }
        }
        parents
    };

    let mut visited_dirs = FxHashSet::default();
    if let Some(id) = inode_of(&root_meta) {
        visited_dirs.insert(id);
    }

    let root_name = canonical_root.file_name().map_or_else(
        || canonical_root.to_string_lossy().into_owned(),
        |n| n.to_string_lossy().into_owned(),
    );

    #[cfg(windows)]
    let volume = if config.options.follow_links {
        None
    } else {
        crate::windows::walk_volume(&canonical_root)
    };

    let mut initial_arena = TreeArena::new(canonical_root.clone(), &root_name);
    initial_arena.set_base_scanned_at(started_unix);
    let root_id = initial_arena.root();
    initial_arena.set_dir_modified(root_id, modified_seconds(&root_meta));
    initial_arena.set_dir_status(
        root_id,
        SubtreeStatus::Fresh {
            scanned_at: started_unix,
        },
    );

    let ctx = Arc::new(WalkContext {
        options: *config.options,
        #[cfg(target_os = "linux")]
        backend: config.options.backend.resolve(),
        started_unix,
        root_dev,
        foreign_mounts,
        never_scanned: never,
        #[cfg(target_os = "linux")]
        mount_parents,
        visited_dirs: Mutex::new(visited_dirs),
        cancel: config.cancel,
        progress: config.progress,
        pause_gate: config.pause_gate,
        skip_oracle: config.skip_oracle,
        on_dir_start: config.on_dir_start,
        on_dir_tally: config.on_dir_tally,
        on_dir_complete: config.on_dir_complete,
        #[cfg(windows)]
        volume,
        deferred_stale: Mutex::new(Vec::new()),
        arena: Mutex::new(initial_arena),
    });

    let root_pending = Arc::new(PendingDir::new(
        root_id,
        canonical_root,
        None,
        0,
        false,
        false,
    ));

    let run_walk = || -> io::Result<()> {
        #[cfg(windows)]
        if ctx.skip_oracle.is_none()
            && let Some(result) = crate::mft::scan(
                root,
                &root_pending.path,
                &ctx.options,
                &ctx.cancel,
                &ctx.progress,
                ctx.started_unix,
            )
        {
            let mft_arena = result?;
            *ctx.arena
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = mft_arena;
            return Ok(());
        }
        let (mut phase, mut effects) = walk_machine::step(
            walk_machine::State::Idle,
            walk_machine::Event::Start,
        );
        while let Some(effect) = effects.pop() {
            let event = perform_walk_effect(&ctx, &root_pending, effect);
            let (next, next_effects) = walk_machine::step(phase, event);
            phase = next;
            effects.extend(next_effects);
        }
        Ok(())
    };

    let threads = effective_worker_threads(config.options.threads);
    let pool = build_worker_pool(threads)?;
    pool.install(run_walk)?;

    let scanned_at = unix_now();
    let cancelled = ctx.cancel.load(Ordering::Relaxed);
    let progress = Arc::clone(&ctx.progress);
    let mut arena = std::mem::replace(
        &mut *ctx
            .arena
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        TreeArena::new(PathBuf::new(), ""),
    );

    if cancelled {
        // Drop partial arena immediately and skip aggregation and sorting.
        let root_path = root_pending.path.clone();
        drop(arena);
        drop(root_pending);
        drop(ctx);
        drop(pool);
        let stats = progress.snapshot(started.elapsed().as_millis() as u64);
        return Ok(WalkOutcome {
            arena: TreeArena::new(root_path, &root_name),
            stats,
            scanned_at,
            cancelled: true,
        });
    }

    // Free visited-dir sets and pending frontier before finalization and
    // aggregation so build-time structures never overlap with post-walk passes
    // in peak RSS/footprint, while keeping `pool` alive so `arena.aggregate`
    // obeys the same worker budget instead of falling back to Rayon's global
    // pool.
    drop(root_pending);
    drop(ctx);
    crate::tree::release_allocator_cache();

    arena.finish_building();
    pool.install(|| {
        arena.aggregate(
            config.options.dedup_hardlinks,
            config.options.include_hidden,
        );
    });
    drop(pool);
    arena.sort_children(config.options.byte_metric());
    crate::tree::release_allocator_cache();

    let root_node = arena.node(arena.root());
    let mut stats = progress.snapshot(started.elapsed().as_millis() as u64);
    stats.files = root_node.files;
    stats.dirs = u64::from(root_node.dirs);
    stats.allocated_bytes = root_node.allocated_bytes;
    stats.apparent_bytes = root_node.apparent_bytes;

    Ok(WalkOutcome {
        arena,
        stats,
        scanned_at,
        cancelled,
    })
}

/// Pure phase scheduler for [`walk_parallel`].
///
/// Ordering: every unscanned (no-data) directory runs first; deferred stale
/// directories run last, sorted oldest `scanned_at` first.
mod walk_machine {
    use std::sync::Arc;

    use super::PendingDir;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum State {
        Idle,
        WalkingUnscanned,
        WalkingStale,
        Done,
    }

    pub enum Event {
        Start,
        PhaseCompleted {
            deferred_stale: Vec<(u64, Arc<PendingDir>)>,
            cancelled: bool,
        },
    }

    pub enum Effect {
        WalkUnscannedRoot,
        WalkStaleBatch(Vec<Arc<PendingDir>>),
    }

    pub fn step(state: State, event: Event) -> (State, Vec<Effect>) {
        match (state, event) {
            (State::Idle, Event::Start) => {
                (State::WalkingUnscanned, vec![Effect::WalkUnscannedRoot])
            }
            (
                State::WalkingUnscanned | State::WalkingStale,
                Event::PhaseCompleted {
                    mut deferred_stale,
                    cancelled,
                },
            ) => {
                if cancelled || deferred_stale.is_empty() {
                    return (State::Done, vec![]);
                }
                // Oldest cached data refreshes first.
                deferred_stale.sort_by_key(|(scanned_at, _)| *scanned_at);
                let ordered =
                    deferred_stale.into_iter().map(|(_, dir)| dir).collect();
                (State::WalkingStale, vec![Effect::WalkStaleBatch(ordered)])
            }
            (
                state @ (State::WalkingUnscanned
                | State::WalkingStale
                | State::Done),
                Event::Start,
            )
            | (
                state @ (State::Idle | State::Done),
                Event::PhaseCompleted { .. },
            ) => (state, vec![]),
        }
    }
}

fn perform_walk_effect(
    ctx: &Arc<WalkContext>,
    root_pending: &Arc<PendingDir>,
    effect: walk_machine::Effect,
) -> walk_machine::Event {
    match effect {
        walk_machine::Effect::WalkUnscannedRoot => {
            rayon::scope(|scope| {
                let ctx = Arc::clone(ctx);
                let root_pending = Arc::clone(root_pending);
                scope.spawn(move |s| {
                    scan_dir(s, &ctx, &root_pending);
                });
            });
        }
        walk_machine::Effect::WalkStaleBatch(batch) => {
            // `scope_fifo` preserves oldest-first spawn order rather than
            // Rayon's default LIFO deque.
            rayon::scope_fifo(|scope| {
                for sub in batch {
                    let ctx = Arc::clone(ctx);
                    scope.spawn_fifo(move |_| {
                        run_deferred_stale(&ctx, &sub);
                    });
                }
            });
        }
    }
    let cancelled = ctx.cancel.load(Ordering::Relaxed);
    let deferred_stale = std::mem::take(
        &mut *ctx
            .deferred_stale
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    );
    walk_machine::Event::PhaseCompleted {
        deferred_stale,
        cancelled,
    }
}

fn run_deferred_stale(ctx: &Arc<WalkContext>, sub: &Arc<PendingDir>) {
    // A user may have prioritized this stale subtree while unscanned
    // directories were walking: graft it without walking twice.
    if let Some(oracle) = &ctx.skip_oracle
        && let Some(reused) = oracle.try_reuse(&sub.path)
    {
        let reused_root = reused.node(reused.root());
        ctx.progress
            .skipped_fresh_dirs
            .fetch_add(u64::from(reused_root.dirs), Ordering::Relaxed);
        ctx.progress
            .dirs
            .fetch_add(u64::from(reused_root.dirs), Ordering::Relaxed);
        ctx.progress
            .files
            .fetch_add(reused_root.files, Ordering::Relaxed);
        ctx.progress
            .allocated_bytes
            .fetch_add(reused_root.allocated_bytes, Ordering::Relaxed);
        ctx.progress
            .apparent_bytes
            .fetch_add(reused_root.apparent_bytes, Ordering::Relaxed);
        {
            let mut arena = ctx
                .arena
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            arena.replace_node_contents(sub.node_id, &reused);
            arena.set_dir_flag(sub.node_id, NodeFlags::HIDDEN, sub.hidden);
            arena.set_dir_flag(
                sub.node_id,
                NodeFlags::LOSSY_NAME,
                sub.lossy_name,
            );
        }
        if let Some(parent) = &sub.parent {
            complete_one(ctx, parent);
        }
        return;
    }
    rayon::scope(|inner| {
        scan_dir(inner, ctx, sub);
    });
}

struct WalkContext {
    options: ScanOptions,
    #[cfg(target_os = "linux")]
    backend: crate::backend::ScanBackend,
    started_unix: u64,
    root_dev: u64,
    foreign_mounts: Option<FxHashSet<PathBuf>>,
    never_scanned: FxHashSet<PathBuf>,
    /// Parent directories of every path in `never_scanned` / `foreign_mounts`.
    /// Directories absent from this set skip all per-entry mount hash checks.
    #[cfg(target_os = "linux")]
    mount_parents: FxHashSet<PathBuf>,
    visited_dirs: Mutex<FxHashSet<(u64, u64)>>,
    cancel: Arc<AtomicBool>,
    progress: Arc<WalkProgress>,
    pause_gate: Option<Arc<PauseGate>>,
    skip_oracle: Option<Arc<dyn SkipOracle>>,
    on_dir_start: Option<DirStartHook>,
    on_dir_tally: Option<DirTallyHook>,
    on_dir_complete: Option<DirCompleteHook>,
    #[cfg(windows)]
    volume: Option<u64>,
    /// Stale subdirectories (already have cached data) deferred until every
    /// Unscanned (no-data) subdirectory finishes.
    deferred_stale: Mutex<Vec<(u64, Arc<PendingDir>)>>,
    /// Compact arena populated directly by workers as directories are scanned.
    arena: Mutex<TreeArena>,
}

/// Directory completion tracker using the `+1` sentinel (Invariant #3):
/// a directory is never checkpointed or marked complete until both its own
/// listing AND every child task finish.
struct PendingDir {
    node_id: NodeId,
    path: PathBuf,
    parent: Option<Arc<Self>>,
    depth: usize,
    hidden: bool,
    lossy_name: bool,
    /// Set if this directory or any descendant was cut short by cancellation.
    /// Incomplete subtrees are never incrementally checkpointed to the DB.
    incomplete: AtomicBool,
    /// Starts at `1` (the `+1` sentinel for this directory's own scan).
    pending: AtomicUsize,
}

impl PendingDir {
    const fn new(
        node_id: NodeId,
        path: PathBuf,
        parent: Option<Arc<Self>>,
        depth: usize,
        hidden: bool,
        lossy_name: bool,
    ) -> Self {
        Self {
            node_id,
            path,
            parent,
            depth,
            hidden,
            lossy_name,
            incomplete: AtomicBool::new(false),
            pending: AtomicUsize::new(1),
        }
    }
}

struct PendingSubdirSpec {
    name: String,
    path: PathBuf,
    modified: i64,
    hidden: bool,
    lossy_name: bool,
}

struct GraftSpec {
    name: String,
    arena: TreeArena,
    hidden: bool,
    lossy_name: bool,
}

#[cfg(not(target_os = "linux"))]
struct DirFacts {
    device: u64,
    modified: i64,
    evicted: bool,
    inode: Option<(u64, u64)>,
}

#[cfg(not(target_os = "linux"))]
struct LeafFacts {
    allocated_bytes: u64,
    apparent_bytes: u64,
    modified: i64,
    hardlink: Option<(u64, u64)>,
}

#[cfg(not(target_os = "linux"))]
trait Listed {
    fn file_name_parts(&self) -> (String, bool);
    fn entry_path(&self, dir: &Path) -> PathBuf;
    fn is_hidden(&self, name: &str) -> bool {
        name.starts_with('.')
    }
    fn kind(&self) -> io::Result<NodeKind>;
    fn dir_facts(&self) -> io::Result<DirFacts>;
    fn leaf_facts(&self, follow_links: bool) -> io::Result<LeafFacts>;
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
impl Listed for fs::DirEntry {
    fn file_name_parts(&self) -> (String, bool) {
        let raw = self.file_name();
        let lossy = raw.to_str().is_none();
        (raw.to_string_lossy().into_owned(), lossy)
    }

    fn entry_path(&self, _dir: &Path) -> PathBuf {
        self.path()
    }

    fn kind(&self) -> io::Result<NodeKind> {
        let ft = self.file_type()?;
        Ok(if ft.is_symlink() {
            NodeKind::Symlink
        } else if ft.is_dir() {
            NodeKind::Directory
        } else if ft.is_file() {
            NodeKind::File
        } else {
            NodeKind::Other
        })
    }

    fn dir_facts(&self) -> io::Result<DirFacts> {
        let meta = self.metadata()?;
        Ok(DirFacts {
            device: device_of(&meta),
            modified: modified_seconds(&meta),
            evicted: false,
            inode: inode_of(&meta),
        })
    }

    fn leaf_facts(&self, follow_links: bool) -> io::Result<LeafFacts> {
        let meta = self.metadata()?;
        let (allocated_bytes, apparent_bytes) = measure_both(&meta);
        let hardlink = if follow_links || nlink_of(&meta) > 1 {
            inode_of(&meta)
        } else {
            None
        };
        Ok(LeafFacts {
            allocated_bytes,
            apparent_bytes,
            modified: modified_seconds(&meta),
            hardlink,
        })
    }
}

#[cfg(target_os = "macos")]
impl Listed for crate::macos::Entry {
    fn file_name_parts(&self) -> (String, bool) {
        let lossy = self.file_name().to_str().is_none();
        (self.name().to_owned(), lossy)
    }

    fn entry_path(&self, dir: &Path) -> PathBuf {
        self.path(dir)
    }

    fn kind(&self) -> io::Result<NodeKind> {
        Ok(match self.kind() {
            crate::macos::Kind::Link => NodeKind::Symlink,
            crate::macos::Kind::Directory => NodeKind::Directory,
            crate::macos::Kind::File => NodeKind::File,
            crate::macos::Kind::Other => NodeKind::Other,
        })
    }

    fn dir_facts(&self) -> io::Result<DirFacts> {
        Ok(DirFacts {
            device: self.device(),
            modified: self.modified(),
            evicted: self.evicted(),
            inode: Some(self.identity()),
        })
    }

    fn leaf_facts(&self, follow_links: bool) -> io::Result<LeafFacts> {
        Ok(LeafFacts {
            allocated_bytes: self.allocated(),
            apparent_bytes: self.apparent(),
            modified: self.modified(),
            hardlink: (follow_links || self.shared()).then(|| self.identity()),
        })
    }
}

#[cfg(windows)]
impl Listed for crate::windows::Entry {
    fn file_name_parts(&self) -> (String, bool) {
        (self.name().to_owned(), false)
    }

    fn entry_path(&self, dir: &Path) -> PathBuf {
        self.path(dir)
    }

    fn is_hidden(&self, name: &str) -> bool {
        name.starts_with('.') || self.hidden()
    }

    fn kind(&self) -> io::Result<NodeKind> {
        Ok(match self.kind() {
            crate::windows::Kind::Link => NodeKind::Symlink,
            crate::windows::Kind::Directory => NodeKind::Directory,
            crate::windows::Kind::File => NodeKind::File,
        })
    }

    fn dir_facts(&self) -> io::Result<DirFacts> {
        Ok(DirFacts {
            device: 0,
            modified: self.modified(),
            evicted: self.evicted(),
            inode: self.identity(),
        })
    }

    fn leaf_facts(&self, _follow_links: bool) -> io::Result<LeafFacts> {
        Ok(LeafFacts {
            allocated_bytes: self.allocated(),
            apparent_bytes: self.apparent(),
            modified: self.modified(),
            hardlink: self.identity(),
        })
    }
}

#[cfg(target_os = "macos")]
fn read_dir_entries(
    path: &Path,
    _ctx: &WalkContext,
) -> io::Result<crate::macos::ReadDir> {
    crate::macos::read_dir(path)
}

#[cfg(windows)]
fn read_dir_entries(
    path: &Path,
    ctx: &WalkContext,
) -> io::Result<crate::windows::ReadDir> {
    crate::windows::read_dir(path, ctx.volume)
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn read_dir_entries(
    path: &Path,
    _ctx: &WalkContext,
) -> io::Result<fs::ReadDir> {
    fs::read_dir(path)
}

/// Commit a scanned directory's direct leaves, child directory slots, and
/// grafted fresh subtrees into `ctx.arena` under a single brief lock,
/// returning the `PendingDir` handles for child directories that must be walked.
fn commit_dir_batch(
    ctx: &WalkContext,
    dir: &Arc<PendingDir>,
    mut local_leaves: Vec<RawLeaf>,
    subdir_specs: Vec<PendingSubdirSpec>,
    grafts: Vec<GraftSpec>,
    read_error: bool,
) -> Vec<Arc<PendingDir>> {
    let sorted_flags = if local_leaves.is_empty() {
        0
    } else {
        presort_raw_leaves(&mut local_leaves, ctx.options.byte_metric())
    };
    let mut scratch = Vec::new();
    let mut subdirs = Vec::with_capacity(subdir_specs.len());

    let mut arena = ctx
        .arena
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if read_error {
        arena.set_dir_flag(dir.node_id, NodeFlags::READ_ERROR, true);
    }
    if !local_leaves.is_empty() {
        arena.commit_dir_leaves(
            dir.node_id,
            &local_leaves,
            sorted_flags,
            &mut scratch,
        );
    }
    for graft in grafts {
        let gid =
            arena.graft_subtree(dir.node_id, &graft.arena, Some(&graft.name));
        arena.set_dir_flag(gid, NodeFlags::HIDDEN, graft.hidden);
        arena.set_dir_flag(gid, NodeFlags::LOSSY_NAME, graft.lossy_name);
    }
    let fresh_tag = SubtreeStatus::Fresh {
        scanned_at: ctx.started_unix,
    }
    .tag();
    for spec in subdir_specs {
        let mut flags = NodeFlags::new(NodeKind::Directory);
        flags.set(NodeFlags::HIDDEN, spec.hidden);
        flags.set(NodeFlags::LOSSY_NAME, spec.lossy_name);
        flags.set_status_tag(fresh_tag);
        let child_id = arena.add_dir(
            dir.node_id,
            &spec.name,
            spec.modified,
            flags,
            ctx.started_unix,
        );
        subdirs.push(Arc::new(PendingDir::new(
            child_id,
            spec.path,
            Some(Arc::clone(dir)),
            dir.depth + 1,
            spec.hidden,
            spec.lossy_name,
        )));
    }
    drop(arena);
    subdirs
}

/// Depth at which Linux workers switch from Rayon fan-out to a zero-allocation
/// iterative subtree walker (`scan_dir_linux_direct`), keeping all cores
/// saturated across shallow branches while eliminating per-directory `Arc`/
/// `PendingDir` allocations across the 95%+ deeper directories.
#[cfg(target_os = "linux")]
const DIRECT_SUBTREE_DEPTH: usize = 4;

#[cfg(target_os = "linux")]
fn scan_dir(scope: &Scope<'_>, ctx: &Arc<WalkContext>, dir: &Arc<PendingDir>) {
    if dir.depth >= DIRECT_SUBTREE_DEPTH {
        scan_dir_linux_direct(ctx, dir);
    } else {
        scan_dir_linux(scope, ctx, dir);
    }
}

#[cfg(target_os = "linux")]
#[allow(
    clippy::too_many_lines,
    clippy::significant_drop_tightening,
    reason = "strategy-invariant zero-alloc iterative subtree walker holding arena lock across per-dir commits"
)]
fn scan_dir_linux_direct(ctx: &Arc<WalkContext>, dir: &Arc<PendingDir>) {
    use std::ffi::OsStr;
    use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};

    struct Frame {
        node_id: NodeId,
        depth: usize,
        path_len: usize,
        name_start: usize,
        name_end: usize,
    }

    struct DirectSubdir {
        name: String,
        raw_bytes: Vec<u8>,
        modified: i64,
        hidden: bool,
        lossy_name: bool,
    }

    if let Some(gate) = &ctx.pause_gate {
        gate.wait_if_paused(&ctx.cancel);
    }
    if ctx.cancel.load(Ordering::Relaxed) {
        dir.incomplete.store(true, Ordering::Relaxed);
        complete_one(ctx, dir);
        return;
    }

    let mut cur_path = dir.path.clone().into_os_string();
    let mut name_buf: Vec<u8> = Vec::with_capacity(1024);
    let mut stack: Vec<Frame> = Vec::with_capacity(64);
    stack.push(Frame {
        node_id: dir.node_id,
        depth: dir.depth,
        path_len: cur_path.len(),
        name_start: 0,
        name_end: 0,
    });

    let mut incomplete = false;
    let mut batch_dirs = 0u64;
    let mut batch_files = 0u64;
    let mut batch_alloc = 0u64;
    let mut batch_apparent = 0u64;
    let mut batch_errors = 0u64;
    let mut scratch: Vec<u8> = Vec::new();
    let fresh_tag = SubtreeStatus::Fresh {
        scanned_at: ctx.started_unix,
    }
    .tag();

    let flush_batch = |batch_dirs: &mut u64,
                       batch_files: &mut u64,
                       batch_alloc: &mut u64,
                       batch_apparent: &mut u64,
                       batch_errors: &mut u64| {
        if *batch_dirs > 0 {
            ctx.progress
                .walked_dirs
                .fetch_add(*batch_dirs, Ordering::Relaxed);
            ctx.progress.dirs.fetch_add(*batch_dirs, Ordering::Relaxed);
            *batch_dirs = 0;
        }
        if *batch_files > 0 {
            ctx.progress
                .files
                .fetch_add(*batch_files, Ordering::Relaxed);
            *batch_files = 0;
        }
        if *batch_alloc > 0 {
            ctx.progress
                .allocated_bytes
                .fetch_add(*batch_alloc, Ordering::Relaxed);
            *batch_alloc = 0;
        }
        if *batch_apparent > 0 {
            ctx.progress
                .apparent_bytes
                .fetch_add(*batch_apparent, Ordering::Relaxed);
            *batch_apparent = 0;
        }
        if *batch_errors > 0 {
            ctx.progress
                .errors
                .fetch_add(*batch_errors, Ordering::Relaxed);
            *batch_errors = 0;
        }
    };

    while let Some(frame) = stack.pop() {
        if let Some(gate) = &ctx.pause_gate {
            gate.wait_if_paused(&ctx.cancel);
        }
        if ctx.cancel.load(Ordering::Relaxed) {
            incomplete = true;
            break;
        }

        if frame.name_end > frame.name_start {
            let mut bytes = cur_path.into_vec();
            bytes.truncate(frame.path_len);
            if !bytes.ends_with(b"/") {
                bytes.push(b'/');
            }
            bytes
                .extend_from_slice(&name_buf[frame.name_start..frame.name_end]);
            name_buf.truncate(frame.name_start);
            cur_path = std::ffi::OsString::from_vec(bytes);
        }

        batch_dirs += 1;
        if batch_dirs >= 64 {
            flush_batch(
                &mut batch_dirs,
                &mut batch_files,
                &mut batch_alloc,
                &mut batch_apparent,
                &mut batch_errors,
            );
            if let Ok(mut active) = ctx.progress.active_path.try_lock() {
                *active = Some(PathBuf::from(&cur_path));
            }
        }

        let dir_path_ref = Path::new(&cur_path);
        let check_mounts = !ctx.mount_parents.is_empty()
            && ctx.mount_parents.contains(dir_path_ref);
        let check_oracle =
            ctx.skip_oracle.as_ref().is_some_and(|o| o.has_fresh());
        let parent_path_len = cur_path.len();
        let mut dir_files = 0u64;
        let mut dir_alloc = 0u64;
        let mut dir_apparent = 0u64;
        let mut local_leaves: Vec<RawLeaf> = Vec::new();
        let mut local_subdirs: Vec<DirectSubdir> = Vec::new();
        let mut deferred_grafts: Vec<(Vec<u8>, TreeArena)> = Vec::new();

        let read_res = crate::backend::visit_dir_entries(
            dir_path_ref,
            ctx.options.follow_links,
            ctx.backend,
            |raw_bytes, is_dir_hint| {
                if check_mounts {
                    let path = dir_path_ref.join(OsStr::from_bytes(raw_bytes));
                    if ctx.never_scanned.contains(&path)
                        || (ctx.options.one_filesystem
                            && ctx
                                .foreign_mounts
                                .as_ref()
                                .is_some_and(|m| m.contains(&path)))
                    {
                        return true;
                    }
                }
                if is_dir_hint
                    && check_oracle
                    && let Some(oracle) = &ctx.skip_oracle
                {
                    let path = dir_path_ref.join(OsStr::from_bytes(raw_bytes));
                    if let Some(reused) = oracle.try_reuse(&path) {
                        deferred_grafts.push((raw_bytes.to_vec(), reused));
                        return true;
                    }
                }
                false
            },
            |raw_bytes, meta_res| {
                if ctx.cancel.load(Ordering::Relaxed) {
                    incomplete = true;
                    return false;
                }
                let st = match meta_res {
                    Ok(st) => st,
                    Err(err) => {
                        if !(ctx.options.follow_links
                            && err.kind() == io::ErrorKind::NotFound)
                        {
                            batch_errors += 1;
                        }
                        return true;
                    }
                };
                let hidden = st.hidden_attr || raw_bytes.first() == Some(&b'.');
                let utf8 = std::str::from_utf8(raw_bytes);
                let lossy_name = utf8.is_err();
                let name = utf8.map_or_else(
                    |_| String::from_utf8_lossy(raw_bytes).into_owned(),
                    str::to_owned,
                );

                if st.kind == NodeKind::Directory {
                    if st.evicted {
                        return true;
                    }
                    if ctx.options.one_filesystem
                        && ctx.foreign_mounts.is_none()
                        && st.device != ctx.root_dev
                    {
                        return true;
                    }
                    if ctx.options.follow_links
                        && let Some(id) = st.inode
                        && !ctx
                            .visited_dirs
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .insert(id)
                    {
                        return true;
                    }
                    if ctx
                        .options
                        .max_depth
                        .is_some_and(|limit| frame.depth + 1 > limit)
                    {
                        return true;
                    }
                    local_subdirs.push(DirectSubdir {
                        name,
                        raw_bytes: raw_bytes.to_vec(),
                        modified: st.modified,
                        hidden,
                        lossy_name,
                    });
                    return true;
                }

                let (alloc, apparent) = if st.kind == NodeKind::Other {
                    (0, 0)
                } else {
                    (st.allocated_bytes, st.apparent_bytes)
                };
                if st.kind == NodeKind::File {
                    dir_files += 1;
                }
                dir_alloc = dir_alloc.saturating_add(alloc);
                dir_apparent = dir_apparent.saturating_add(apparent);
                let mut flags = NodeFlags::new(st.kind);
                flags.set(NodeFlags::HIDDEN, hidden);
                flags.set(NodeFlags::LOSSY_NAME, lossy_name);
                local_leaves.push(RawLeaf {
                    name,
                    allocated_bytes: alloc,
                    apparent_bytes: apparent,
                    modified: st.modified,
                    flags,
                    hardlink: (st.kind == NodeKind::File)
                        .then_some(st.hardlink)
                        .flatten(),
                });
                true
            },
        );

        let sorted_flags = if local_leaves.is_empty() {
            0
        } else {
            presort_raw_leaves(&mut local_leaves, ctx.options.byte_metric())
        };

        let mut graft_specs = Vec::with_capacity(deferred_grafts.len());
        for (raw_bytes, reused) in deferred_grafts {
            let hidden = raw_bytes.first() == Some(&b'.');
            let utf8 = std::str::from_utf8(&raw_bytes);
            let lossy_name = utf8.is_err();
            let name = utf8.map_or_else(
                |_| String::from_utf8_lossy(&raw_bytes).into_owned(),
                str::to_owned,
            );
            let reused_root = reused.node(reused.root());
            ctx.progress
                .skipped_fresh_dirs
                .fetch_add(u64::from(reused_root.dirs), Ordering::Relaxed);
            batch_dirs += u64::from(reused_root.dirs);
            batch_files += reused_root.files;
            batch_alloc =
                batch_alloc.saturating_add(reused_root.allocated_bytes);
            batch_apparent =
                batch_apparent.saturating_add(reused_root.apparent_bytes);
            if let Some(hook) = &ctx.on_dir_tally {
                let path = dir_path_ref.join(OsStr::from_bytes(&raw_bytes));
                hook(
                    &path,
                    reused_root.allocated_bytes,
                    reused_root.apparent_bytes,
                    reused_root.files,
                );
            }
            graft_specs.push(GraftSpec {
                name,
                arena: reused,
                hidden,
                lossy_name,
            });
        }

        let read_err = if let Err(error) = read_res {
            ctx.progress.record_error(dir_path_ref, &error);
            true
        } else {
            false
        };

        if read_err
            || !local_leaves.is_empty()
            || !local_subdirs.is_empty()
            || !graft_specs.is_empty()
        {
            let mut added_subs = Vec::with_capacity(local_subdirs.len());
            {
                let mut arena = ctx
                    .arena
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if read_err {
                    arena.set_dir_flag(
                        frame.node_id,
                        NodeFlags::READ_ERROR,
                        true,
                    );
                }
                if !local_leaves.is_empty() {
                    arena.commit_dir_leaves(
                        frame.node_id,
                        &local_leaves,
                        sorted_flags,
                        &mut scratch,
                    );
                }
                for graft in graft_specs {
                    let gid = arena.graft_subtree(
                        frame.node_id,
                        &graft.arena,
                        Some(&graft.name),
                    );
                    arena.set_dir_flag(gid, NodeFlags::HIDDEN, graft.hidden);
                    arena.set_dir_flag(
                        gid,
                        NodeFlags::LOSSY_NAME,
                        graft.lossy_name,
                    );
                }
                for sub in local_subdirs {
                    let mut flags = NodeFlags::new(NodeKind::Directory);
                    flags.set(NodeFlags::HIDDEN, sub.hidden);
                    flags.set(NodeFlags::LOSSY_NAME, sub.lossy_name);
                    flags.set_status_tag(fresh_tag);
                    let cid = arena.add_dir(
                        frame.node_id,
                        &sub.name,
                        sub.modified,
                        flags,
                        ctx.started_unix,
                    );
                    added_subs.push((cid, sub.raw_bytes));
                }
            }
            for (cid, raw_bytes) in added_subs {
                let name_start = name_buf.len();
                name_buf.extend_from_slice(&raw_bytes);
                let name_end = name_buf.len();
                stack.push(Frame {
                    node_id: cid,
                    depth: frame.depth + 1,
                    path_len: parent_path_len,
                    name_start,
                    name_end,
                });
            }
        }

        if dir_files > 0 || dir_alloc > 0 || dir_apparent > 0 {
            batch_files += dir_files;
            batch_alloc = batch_alloc.saturating_add(dir_alloc);
            batch_apparent = batch_apparent.saturating_add(dir_apparent);
            if let Some(hook) = &ctx.on_dir_tally {
                hook(dir_path_ref, dir_alloc, dir_apparent, dir_files);
            }
        }
    }

    flush_batch(
        &mut batch_dirs,
        &mut batch_files,
        &mut batch_alloc,
        &mut batch_apparent,
        &mut batch_errors,
    );

    if incomplete {
        dir.incomplete.store(true, Ordering::Relaxed);
    }

    complete_one(ctx, dir);
}

#[cfg(target_os = "linux")]
#[allow(
    clippy::too_many_lines,
    reason = "strategy-invariant shallow fan-out directory scan"
)]
fn scan_dir_linux(
    scope: &Scope<'_>,
    ctx: &Arc<WalkContext>,
    dir: &Arc<PendingDir>,
) {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt as _;

    if let Some(gate) = &ctx.pause_gate {
        gate.wait_if_paused(&ctx.cancel);
    }

    if ctx.cancel.load(Ordering::Relaxed) {
        dir.incomplete.store(true, Ordering::Relaxed);
        complete_one(ctx, dir);
        return;
    }

    ctx.progress.walked_dirs.fetch_add(1, Ordering::Relaxed);
    ctx.progress.dirs.fetch_add(1, Ordering::Relaxed);
    if let Ok(mut active) = ctx.progress.active_path.try_lock() {
        *active = Some(dir.path.clone());
    }
    if let Some(hook) = &ctx.on_dir_start {
        hook(&dir.path);
    }

    let check_mounts = ctx.mount_parents.contains(&dir.path);
    let check_oracle = ctx.skip_oracle.as_ref().is_some_and(|o| o.has_fresh());
    let mut local_leaves: Vec<RawLeaf> = Vec::new();
    let mut local_grafts: Vec<GraftSpec> = Vec::new();
    let mut subdir_specs: Vec<PendingSubdirSpec> = Vec::new();
    let mut local_files = 0u64;
    let mut local_alloc = 0u64;
    let mut local_apparent = 0u64;

    let read_res = crate::backend::visit_dir_entries(
        &dir.path,
        ctx.options.follow_links,
        ctx.backend,
        |raw_bytes, is_dir_hint| {
            if check_mounts {
                let path = dir.path.join(OsStr::from_bytes(raw_bytes));
                if ctx.never_scanned.contains(&path)
                    || (ctx.options.one_filesystem
                        && ctx
                            .foreign_mounts
                            .as_ref()
                            .is_some_and(|m| m.contains(&path)))
                {
                    return true;
                }
            }
            if is_dir_hint
                && check_oracle
                && let Some(oracle) = &ctx.skip_oracle
            {
                let path = dir.path.join(OsStr::from_bytes(raw_bytes));
                if let Some(reused) = oracle.try_reuse(&path) {
                    let hidden = raw_bytes.first() == Some(&b'.');
                    let utf8 = std::str::from_utf8(raw_bytes);
                    let lossy_name = utf8.is_err();
                    let name = utf8.map_or_else(
                        |_| String::from_utf8_lossy(raw_bytes).into_owned(),
                        str::to_owned,
                    );
                    let reused_root = reused.node(reused.root());
                    ctx.progress.skipped_fresh_dirs.fetch_add(
                        u64::from(reused_root.dirs),
                        Ordering::Relaxed,
                    );
                    ctx.progress.dirs.fetch_add(
                        u64::from(reused_root.dirs),
                        Ordering::Relaxed,
                    );
                    ctx.progress
                        .files
                        .fetch_add(reused_root.files, Ordering::Relaxed);
                    ctx.progress.allocated_bytes.fetch_add(
                        reused_root.allocated_bytes,
                        Ordering::Relaxed,
                    );
                    ctx.progress.apparent_bytes.fetch_add(
                        reused_root.apparent_bytes,
                        Ordering::Relaxed,
                    );
                    if let Some(hook) = &ctx.on_dir_tally {
                        hook(
                            &path,
                            reused_root.allocated_bytes,
                            reused_root.apparent_bytes,
                            reused_root.files,
                        );
                    }
                    local_grafts.push(GraftSpec {
                        name,
                        arena: reused,
                        hidden,
                        lossy_name,
                    });
                    return true;
                }
            }
            false
        },
        |raw_bytes, meta_res| {
            if ctx.cancel.load(Ordering::Relaxed) {
                dir.incomplete.store(true, Ordering::Relaxed);
                return false;
            }
            let st = match meta_res {
                Ok(st) => st,
                Err(err) => {
                    if !(ctx.options.follow_links
                        && err.kind() == io::ErrorKind::NotFound)
                    {
                        ctx.progress.errors.fetch_add(1, Ordering::Relaxed);
                    }
                    return true;
                }
            };

            let hidden = st.hidden_attr || raw_bytes.first() == Some(&b'.');
            let utf8 = std::str::from_utf8(raw_bytes);
            let lossy_name = utf8.is_err();
            let name = utf8.map_or_else(
                |_| String::from_utf8_lossy(raw_bytes).into_owned(),
                str::to_owned,
            );

            if st.kind == NodeKind::Directory {
                if st.evicted {
                    return true;
                }
                if ctx.options.one_filesystem
                    && ctx.foreign_mounts.is_none()
                    && st.device != ctx.root_dev
                {
                    return true;
                }
                if ctx.options.follow_links
                    && let Some(id) = st.inode
                    && !ctx
                        .visited_dirs
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .insert(id)
                {
                    return true;
                }
                if ctx
                    .options
                    .max_depth
                    .is_some_and(|limit| dir.depth + 1 > limit)
                {
                    return true;
                }
                let path = dir.path.join(OsStr::from_bytes(raw_bytes));
                subdir_specs.push(PendingSubdirSpec {
                    name,
                    path,
                    modified: st.modified,
                    hidden,
                    lossy_name,
                });
                return true;
            }

            let (alloc, apparent) = if st.kind == NodeKind::Other {
                (0, 0)
            } else {
                (st.allocated_bytes, st.apparent_bytes)
            };
            if st.kind == NodeKind::File {
                local_files += 1;
            }
            local_alloc = local_alloc.saturating_add(alloc);
            local_apparent = local_apparent.saturating_add(apparent);
            let mut flags = NodeFlags::new(st.kind);
            flags.set(NodeFlags::HIDDEN, hidden);
            flags.set(NodeFlags::LOSSY_NAME, lossy_name);
            local_leaves.push(RawLeaf {
                name,
                allocated_bytes: alloc,
                apparent_bytes: apparent,
                modified: st.modified,
                flags,
                hardlink: (st.kind == NodeKind::File)
                    .then_some(st.hardlink)
                    .flatten(),
            });
            true
        },
    );

    let read_err = if let Err(error) = read_res {
        ctx.progress.record_error(&dir.path, &error);
        true
    } else {
        false
    };

    if local_files > 0 || local_alloc > 0 || local_apparent > 0 {
        ctx.progress.files.fetch_add(local_files, Ordering::Relaxed);
        ctx.progress
            .allocated_bytes
            .fetch_add(local_alloc, Ordering::Relaxed);
        ctx.progress
            .apparent_bytes
            .fetch_add(local_apparent, Ordering::Relaxed);
        if let Some(hook) = &ctx.on_dir_tally {
            hook(&dir.path, local_alloc, local_apparent, local_files);
        }
    }

    let subdirs = commit_dir_batch(
        ctx,
        dir,
        local_leaves,
        subdir_specs,
        local_grafts,
        read_err,
    );

    if !subdirs.is_empty() {
        dir.pending.fetch_add(subdirs.len(), Ordering::AcqRel);
        let mut stale_deferred: Vec<(u64, Arc<PendingDir>)> = Vec::new();
        for sub in subdirs {
            if let Some(oracle) = &ctx.skip_oracle
                && let DirFreshness::Stale { scanned_at } =
                    oracle.freshness(&sub.path)
            {
                stale_deferred.push((scanned_at, sub));
                continue;
            }
            let ctx = Arc::clone(ctx);
            scope.spawn(move |s| {
                scan_dir(s, &ctx, &sub);
            });
        }
        if !stale_deferred.is_empty() {
            ctx.deferred_stale
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .extend(stale_deferred);
        }
    }

    complete_one(ctx, dir);
}

#[cfg(not(target_os = "linux"))]
#[allow(
    clippy::too_many_lines,
    reason = "single-pass directory scanner covering symlinks, mounts, and oracle skips"
)]
fn scan_dir(scope: &Scope<'_>, ctx: &Arc<WalkContext>, dir: &Arc<PendingDir>) {
    if let Some(gate) = &ctx.pause_gate {
        gate.wait_if_paused(&ctx.cancel);
    }

    if ctx.cancel.load(Ordering::Relaxed) {
        dir.incomplete.store(true, Ordering::Relaxed);
        complete_one(ctx, dir);
        return;
    }

    ctx.progress.walked_dirs.fetch_add(1, Ordering::Relaxed);
    ctx.progress.dirs.fetch_add(1, Ordering::Relaxed);
    if let Ok(mut active) = ctx.progress.active_path.try_lock() {
        *active = Some(dir.path.clone());
    }
    if let Some(hook) = &ctx.on_dir_start {
        hook(&dir.path);
    }

    let entries = match read_dir_entries(&dir.path, ctx) {
        Ok(entries) => entries,
        Err(error) => {
            ctx.progress.record_error(&dir.path, &error);
            let _ = commit_dir_batch(
                ctx,
                dir,
                Vec::new(),
                Vec::new(),
                Vec::new(),
                true,
            );
            complete_one(ctx, dir);
            return;
        }
    };

    let mut local_leaves: Vec<RawLeaf> = Vec::new();
    let mut local_grafts: Vec<GraftSpec> = Vec::new();
    let mut subdir_specs: Vec<PendingSubdirSpec> = Vec::new();
    let mut local_files = 0u64;
    let mut local_alloc = 0u64;
    let mut local_apparent = 0u64;
    let mut saw_entry_error = false;

    for entry_res in entries {
        if ctx.cancel.load(Ordering::Relaxed) {
            dir.incomplete.store(true, Ordering::Relaxed);
            break;
        }
        let entry = match entry_res {
            Ok(entry) => entry,
            Err(error) => {
                saw_entry_error = true;
                ctx.progress.record_error(&dir.path, &error);
                continue;
            }
        };

        let (name, lossy_name) = entry.file_name_parts();
        let hidden = entry.is_hidden(&name);
        let path = entry.entry_path(&dir.path);

        let Ok(kind) = Listed::kind(&entry) else {
            ctx.progress.errors.fetch_add(1, Ordering::Relaxed);
            continue;
        };

        if kind == NodeKind::Symlink {
            if !ctx.options.follow_links {
                if let Ok(meta) = fs::symlink_metadata(&path) {
                    let (alloc, apparent) = measure_both(&meta);
                    local_alloc = local_alloc.saturating_add(alloc);
                    local_apparent = local_apparent.saturating_add(apparent);
                    let mut flags = NodeFlags::new(NodeKind::Symlink);
                    flags.set(NodeFlags::HIDDEN, hidden);
                    flags.set(NodeFlags::LOSSY_NAME, lossy_name);
                    local_leaves.push(RawLeaf {
                        name,
                        allocated_bytes: alloc,
                        apparent_bytes: apparent,
                        modified: modified_seconds(&meta),
                        flags,
                        hardlink: None,
                    });
                } else {
                    ctx.progress.errors.fetch_add(1, Ordering::Relaxed);
                }
                continue;
            }

            let Ok(meta) = fs::metadata(&path) else {
                continue;
            };
            if meta.is_dir() {
                if ctx.never_scanned.contains(&path) {
                    continue;
                }
                if ctx.options.one_filesystem
                    && ctx
                        .foreign_mounts
                        .as_ref()
                        .is_some_and(|m| m.contains(&path))
                {
                    continue;
                }
                if ctx.options.one_filesystem
                    && ctx.foreign_mounts.is_none()
                    && device_of(&meta) != ctx.root_dev
                {
                    continue;
                }
                if let Some(id) = inode_of(&meta)
                    && !ctx
                        .visited_dirs
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .insert(id)
                {
                    continue;
                }
                if ctx
                    .options
                    .max_depth
                    .is_some_and(|limit| dir.depth + 1 > limit)
                {
                    continue;
                }
                subdir_specs.push(PendingSubdirSpec {
                    name,
                    path,
                    modified: modified_seconds(&meta),
                    hidden,
                    lossy_name,
                });
                continue;
            }

            let (alloc, apparent) = measure_both(&meta);
            let target_kind = if meta.is_file() {
                NodeKind::File
            } else {
                NodeKind::Other
            };
            local_files += u64::from(target_kind == NodeKind::File);
            local_alloc = local_alloc.saturating_add(alloc);
            local_apparent = local_apparent.saturating_add(apparent);
            let mut flags = NodeFlags::new(target_kind);
            flags.set(NodeFlags::HIDDEN, hidden);
            flags.set(NodeFlags::LOSSY_NAME, lossy_name);
            local_leaves.push(RawLeaf {
                name,
                allocated_bytes: alloc,
                apparent_bytes: apparent,
                modified: modified_seconds(&meta),
                flags,
                hardlink: inode_of(&meta),
            });
            continue;
        }

        if kind == NodeKind::Directory {
            if ctx.never_scanned.contains(&path) {
                continue;
            }
            if ctx.options.one_filesystem
                && ctx
                    .foreign_mounts
                    .as_ref()
                    .is_some_and(|m| m.contains(&path))
            {
                continue;
            }

            // Consult the cache-skip oracle BEFORE reading directory metadata
            // or opening the directory.
            if let Some(oracle) = &ctx.skip_oracle
                && let Some(reused) = oracle.try_reuse(&path)
            {
                let reused_root = reused.node(reused.root());
                ctx.progress
                    .skipped_fresh_dirs
                    .fetch_add(u64::from(reused_root.dirs), Ordering::Relaxed);
                ctx.progress
                    .dirs
                    .fetch_add(u64::from(reused_root.dirs), Ordering::Relaxed);
                ctx.progress
                    .files
                    .fetch_add(reused_root.files, Ordering::Relaxed);
                ctx.progress
                    .allocated_bytes
                    .fetch_add(reused_root.allocated_bytes, Ordering::Relaxed);
                ctx.progress
                    .apparent_bytes
                    .fetch_add(reused_root.apparent_bytes, Ordering::Relaxed);
                if let Some(hook) = &ctx.on_dir_tally {
                    hook(
                        &path,
                        reused_root.allocated_bytes,
                        reused_root.apparent_bytes,
                        reused_root.files,
                    );
                }
                local_grafts.push(GraftSpec {
                    name,
                    arena: reused,
                    hidden,
                    lossy_name,
                });
                continue;
            }

            let Ok(facts) = entry.dir_facts() else {
                ctx.progress.errors.fetch_add(1, Ordering::Relaxed);
                continue;
            };
            if facts.evicted {
                continue;
            }
            if ctx.options.one_filesystem
                && ctx.foreign_mounts.is_none()
                && facts.device != ctx.root_dev
            {
                continue;
            }
            if ctx.options.follow_links
                && let Some(id) = facts.inode
                && !ctx
                    .visited_dirs
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(id)
            {
                continue;
            }
            if ctx
                .options
                .max_depth
                .is_some_and(|limit| dir.depth + 1 > limit)
            {
                continue;
            }
            subdir_specs.push(PendingSubdirSpec {
                name,
                path,
                modified: facts.modified,
                hidden,
                lossy_name,
            });
            continue;
        }

        // Leaf file or special node.
        let Ok(facts) = entry.leaf_facts(ctx.options.follow_links) else {
            ctx.progress.errors.fetch_add(1, Ordering::Relaxed);
            continue;
        };
        let (alloc, apparent) = if kind == NodeKind::Other {
            (0, 0)
        } else {
            (facts.allocated_bytes, facts.apparent_bytes)
        };
        if kind == NodeKind::File {
            local_files += 1;
        }
        local_alloc = local_alloc.saturating_add(alloc);
        local_apparent = local_apparent.saturating_add(apparent);
        let mut flags = NodeFlags::new(kind);
        flags.set(NodeFlags::HIDDEN, hidden);
        flags.set(NodeFlags::LOSSY_NAME, lossy_name);
        local_leaves.push(RawLeaf {
            name,
            allocated_bytes: alloc,
            apparent_bytes: apparent,
            modified: facts.modified,
            flags,
            hardlink: (kind == NodeKind::File)
                .then_some(facts.hardlink)
                .flatten(),
        });
    }

    if local_files > 0 || local_alloc > 0 || local_apparent > 0 {
        ctx.progress.files.fetch_add(local_files, Ordering::Relaxed);
        ctx.progress
            .allocated_bytes
            .fetch_add(local_alloc, Ordering::Relaxed);
        ctx.progress
            .apparent_bytes
            .fetch_add(local_apparent, Ordering::Relaxed);
        if let Some(hook) = &ctx.on_dir_tally {
            hook(&dir.path, local_alloc, local_apparent, local_files);
        }
    }

    let subdirs = commit_dir_batch(
        ctx,
        dir,
        local_leaves,
        subdir_specs,
        local_grafts,
        saw_entry_error,
    );

    // Add every subdirectory to `pending` BEFORE spawning or deferring so the
    // `+1` sentinel guarantees `dir` cannot complete prematurely.
    if !subdirs.is_empty() {
        dir.pending.fetch_add(subdirs.len(), Ordering::AcqRel);
        let mut stale_deferred: Vec<(u64, Arc<PendingDir>)> = Vec::new();
        for sub in subdirs {
            if let Some(oracle) = &ctx.skip_oracle
                && let DirFreshness::Stale { scanned_at } =
                    oracle.freshness(&sub.path)
            {
                stale_deferred.push((scanned_at, sub));
                continue;
            }
            let ctx = Arc::clone(ctx);
            scope.spawn(move |s| {
                scan_dir(s, &ctx, &sub);
            });
        }
        if !stale_deferred.is_empty() {
            ctx.deferred_stale
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .extend(stale_deferred);
        }
    }

    // Release this directory's own `+1` sentinel.
    complete_one(ctx, dir);
}

fn complete_one(ctx: &WalkContext, start: &Arc<PendingDir>) {
    let mut current = Arc::clone(start);
    loop {
        if current.pending.fetch_sub(1, Ordering::AcqRel) != 1 {
            return;
        }
        let incomplete = current.incomplete.load(Ordering::Relaxed);
        if let Some(parent) = current.parent.as_ref().map(Arc::clone) {
            if incomplete {
                parent.incomplete.store(true, Ordering::Relaxed);
            }
            // If `parent` is clean and `current` is its very last pending
            // child (`parent.pending == 1`), `parent` will complete on the next
            // iteration of this loop — either emitting the enclosing depth-1
            // checkpoint or ending the walk immediately before final root
            // persistence. Skip extracting a redundant copy of `current` (e.g.
            // the largest last-finishing depth-1 directory).
            let parent_completes_next =
                !parent.incomplete.load(Ordering::Acquire)
                    && parent.pending.load(Ordering::Acquire) == 1;
            if !incomplete
                && !parent_completes_next
                && !ctx.cancel.load(Ordering::Relaxed)
                && let Some(hook) = &ctx.on_dir_complete
                && matches!(current.depth, 1 | 2)
            {
                let extracted = {
                    let mut arena = ctx
                        .arena
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let eligible = current.depth == 1
                        || arena.subtree_has_at_least(
                            current.node_id,
                            DEPTH2_CHECKPOINT_THRESHOLD,
                        );
                    let sub = eligible.then(|| {
                        let mut sub =
                            arena.extract_subtree_mut(current.node_id);
                        sub.root_path.clone_from(&current.path);
                        sub
                    });
                    drop(arena);
                    sub
                };
                if let Some(mut sub_arena) = extracted {
                    sub_arena.aggregate(
                        ctx.options.dedup_hardlinks,
                        ctx.options.include_hidden,
                    );
                    hook(
                        current.path.clone(),
                        current.depth,
                        Arc::new(sub_arena),
                    );
                }
            }
            current = parent;
        } else {
            return;
        }
    }
}

/// Simple map-backed [`SkipOracle`] combining fresh DB shards, stale DB
/// timestamps (for defer-last ordering), and recently completed immediate
/// priority revalidations.
pub struct MapSkipOracle {
    /// Already-materialized subtrees (e.g. finished `Priority::Immediate`
    /// scans that the resumed background scan must not re-walk).
    pub in_memory: Arc<Mutex<FxHashMap<PathBuf, TreeArena>>>,
    /// Fresh DB shard `dir_id`s preloaded before the walk began (skipped).
    pub db_fresh: FxHashMap<PathBuf, u64>,
    /// Stale DB shard `scanned_at` timestamps preloaded before the walk began
    /// (deferred behind unscanned directories, refreshed oldest-first).
    pub db_stale: FxHashMap<PathBuf, u64>,
    /// Loader callback for `db_fresh` hits.
    pub loader: Option<ShardLoader>,
}

impl std::fmt::Debug for MapSkipOracle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MapSkipOracle")
            .field("db_fresh_len", &self.db_fresh.len())
            .field("db_stale_len", &self.db_stale.len())
            .field("has_loader", &self.loader.is_some())
            .finish_non_exhaustive()
    }
}

impl SkipOracle for MapSkipOracle {
    fn has_fresh(&self) -> bool {
        !self.db_fresh.is_empty()
            || !self
                .in_memory
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty()
    }

    fn try_reuse(&self, path: &Path) -> Option<TreeArena> {
        if let Some(arena) = self
            .in_memory
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(path)
        {
            return Some(arena.clone());
        }
        if let Some(&dir_id) = self.db_fresh.get(path)
            && let Some(loader) = &self.loader
        {
            return loader(dir_id, path);
        }
        None
    }

    fn freshness(&self, path: &Path) -> DirFreshness {
        if self
            .in_memory
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(path)
            || self.db_fresh.contains_key(path)
        {
            return DirFreshness::Fresh;
        }
        if let Some(&scanned_at) = self.db_stale.get(path) {
            return DirFreshness::Stale { scanned_at };
        }
        DirFreshness::Unscanned
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestOracle {
        fresh: FxHashMap<PathBuf, TreeArena>,
        stale: FxHashMap<PathBuf, u64>,
    }

    impl SkipOracle for TestOracle {
        fn try_reuse(&self, path: &Path) -> Option<TreeArena> {
            self.fresh.get(path).cloned()
        }

        fn freshness(&self, path: &Path) -> DirFreshness {
            if self.fresh.contains_key(path) {
                DirFreshness::Fresh
            } else if let Some(&scanned_at) = self.stale.get(path) {
                DirFreshness::Stale { scanned_at }
            } else {
                DirFreshness::Unscanned
            }
        }
    }

    #[test]
    fn default_worker_heuristic_scales_and_caps_quietly() {
        // Non-macOS server ceiling (32):
        assert_eq!(default_worker_threads_with_cap(0, 32), 1);
        assert_eq!(default_worker_threads_with_cap(1, 32), 1);
        assert_eq!(default_worker_threads_with_cap(4, 32), 4);
        assert_eq!(default_worker_threads_with_cap(8, 32), 4);
        assert_eq!(default_worker_threads_with_cap(12, 32), 6);
        assert_eq!(default_worker_threads_with_cap(18, 32), 9);
        assert_eq!(default_worker_threads_with_cap(64, 32), 32);
        assert_eq!(default_worker_threads_with_cap(128, 32), 32);

        // macOS APFS IORWLock ceiling (6):
        assert_eq!(
            default_worker_threads_with_cap(0, MACOS_DEFAULT_WORKER_CAP),
            1
        );
        assert_eq!(
            default_worker_threads_with_cap(1, MACOS_DEFAULT_WORKER_CAP),
            1
        );
        assert_eq!(
            default_worker_threads_with_cap(4, MACOS_DEFAULT_WORKER_CAP),
            4
        );
        assert_eq!(
            default_worker_threads_with_cap(8, MACOS_DEFAULT_WORKER_CAP),
            4
        );
        assert_eq!(
            default_worker_threads_with_cap(10, MACOS_DEFAULT_WORKER_CAP),
            5
        );
        assert_eq!(
            default_worker_threads_with_cap(12, MACOS_DEFAULT_WORKER_CAP),
            6
        );
        assert_eq!(
            default_worker_threads_with_cap(18, MACOS_DEFAULT_WORKER_CAP),
            6
        );
        assert_eq!(
            default_worker_threads_with_cap(64, MACOS_DEFAULT_WORKER_CAP),
            6
        );
        assert_eq!(
            default_worker_threads_with_cap(128, MACOS_DEFAULT_WORKER_CAP),
            6
        );

        // Platform default matches the active target ceiling.
        let expected_18 = if cfg!(target_os = "macos") { 6 } else { 9 };
        let expected_64 = if cfg!(target_os = "macos") { 6 } else { 32 };
        assert_eq!(default_worker_threads(18), expected_18);
        assert_eq!(default_worker_threads(64), expected_64);
    }

    #[test]
    fn resolve_worker_threads_respects_precedence_and_clamps() {
        assert_eq!(parse_env_threads(None), None);
        assert_eq!(parse_env_threads(Some("")), None);
        assert_eq!(parse_env_threads(Some("0")), None);
        assert_eq!(parse_env_threads(Some("-2")), None);
        assert_eq!(parse_env_threads(Some("abc")), None);
        assert_eq!(parse_env_threads(Some(" 4 ")), Some(4));

        // Exhaustive model check across explicit overrides, env overrides, and
        // CPU counts.
        let opts =
            [None, Some(0), Some(1), Some(2), Some(6), Some(18), Some(99)];
        for cpus in [0usize, 1, 2, 4, 8, 12, 18, 64] {
            let max_cpus = cpus.max(1);
            for explicit in opts {
                for env in opts {
                    let got = resolve_worker_threads(explicit, env, cpus);
                    assert!(
                        (1..=max_cpus).contains(&got),
                        "out of bounds for explicit={explicit:?} env={env:?} cpus={cpus}: {got}"
                    );
                    let expected = if let Some(n) = explicit {
                        n.clamp(1, max_cpus)
                    } else if let Some(n) = env.filter(|&n| n > 0) {
                        n.clamp(1, max_cpus)
                    } else {
                        default_worker_threads(max_cpus)
                    };
                    assert_eq!(
                        got, expected,
                        "mismatch for explicit={explicit:?} env={env:?} cpus={cpus}"
                    );
                }
            }
        }
    }

    #[test]
    fn gate_machine_nested_holds_and_terminal_cancel() {
        use gate_machine::{Effect, Event, State, step};

        let (state, effects) = step(State::Running, Event::Pause);
        assert!(matches!(state, State::Paused { holds } if holds.get() == 1));
        assert!(effects.is_empty());

        let (state, effects) = step(state, Event::Pause);
        assert!(matches!(state, State::Paused { holds } if holds.get() == 2));
        assert!(effects.is_empty());

        let (state, effects) = step(state, Event::Resume);
        assert!(matches!(state, State::Paused { holds } if holds.get() == 1));
        assert!(effects.is_empty());

        let (state, effects) = step(state, Event::Resume);
        assert_eq!(state, State::Running);
        assert_eq!(effects, vec![Effect::WakeAll]);

        // Duplicate resume in Running is a safe no-op.
        let (state, effects) = step(state, Event::Resume);
        assert_eq!(state, State::Running);
        assert!(effects.is_empty());

        // Cancel wakes parked workers and is terminal.
        let (state, _) = step(state, Event::Pause);
        let (state, effects) = step(state, Event::Cancel);
        assert_eq!(state, State::Cancelled);
        assert_eq!(effects, vec![Effect::WakeAll]);

        let (state, effects) = step(state, Event::Pause);
        assert_eq!(state, State::Cancelled);
        assert!(effects.is_empty());
    }

    #[test]
    fn walk_machine_orders_unscanned_then_oldest_stale_and_stops_on_cancel() {
        use walk_machine::{Effect, Event, State, step};

        let (state, effects) = step(State::Idle, Event::Start);
        assert_eq!(state, State::WalkingUnscanned);
        assert!(matches!(effects.as_slice(), [Effect::WalkUnscannedRoot]));

        let newer = Arc::new(PendingDir::new(
            NodeId::dir(1),
            PathBuf::from("/newer"),
            None,
            1,
            false,
            false,
        ));
        let older = Arc::new(PendingDir::new(
            NodeId::dir(2),
            PathBuf::from("/older"),
            None,
            1,
            false,
            false,
        ));
        let (state, effects) = step(
            state,
            Event::PhaseCompleted {
                deferred_stale: vec![(2000, newer), (1000, older)],
                cancelled: false,
            },
        );
        assert_eq!(state, State::WalkingStale);
        let [Effect::WalkStaleBatch(batch)] = effects.as_slice() else {
            panic!("expected WalkStaleBatch");
        };
        let names: Vec<&str> = batch
            .iter()
            .map(|d| d.path.file_name().unwrap().to_str().unwrap())
            .collect();
        assert_eq!(names, ["older", "newer"]);

        // Cancellation terminates immediately even if more stale dirs remain.
        let extra = Arc::new(PendingDir::new(
            NodeId::dir(3),
            PathBuf::from("/extra"),
            None,
            1,
            false,
            false,
        ));
        let (state, effects) = step(
            state,
            Event::PhaseCompleted {
                deferred_stale: vec![(500, extra)],
                cancelled: true,
            },
        );
        assert_eq!(state, State::Done);
        assert!(effects.is_empty());
    }

    #[test]
    fn unscanned_dirs_walk_before_stale_and_oldest_stale_walks_first() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().canonicalize().expect("canonical");
        let fresh_dir = root.join("a_fresh");
        let stale_newer = root.join("b_stale_newer");
        let stale_older = root.join("c_stale_older");
        let unscanned = root.join("d_unscanned");
        for dir in [&fresh_dir, &stale_newer, &stale_older, &unscanned] {
            fs::create_dir(dir).expect("mkdir");
            fs::write(dir.join("file.bin"), b"1234").expect("write");
        }

        let mut fresh_arena = TreeArena::new(fresh_dir.clone(), "a_fresh");
        let fresh_root = fresh_arena.root();
        fresh_arena.add_child(
            fresh_root,
            "file.bin",
            NodeKind::File,
            4096,
            4,
            0,
            NodeFlags::new(NodeKind::File),
        );
        fresh_arena.aggregate(true, true);

        let mut fresh = FxHashMap::default();
        fresh.insert(fresh_dir.clone(), fresh_arena);
        let mut stale = FxHashMap::default();
        stale.insert(stale_newer.clone(), 2000);
        stale.insert(stale_older.clone(), 1000);

        let oracle: Arc<dyn SkipOracle> = Arc::new(TestOracle { fresh, stale });
        let visited: Arc<Mutex<Vec<PathBuf>>> =
            Arc::new(Mutex::new(Vec::new()));
        let visited_hook = Arc::clone(&visited);
        let on_dir_start: DirStartHook = Arc::new(move |dir: &Path| {
            visited_hook
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(dir.to_path_buf());
        });

        // Single worker guarantees deterministic FIFO ordering within each tier.
        let options = ScanOptions {
            apparent_size: true,
            threads: Some(1),
            ..ScanOptions::default()
        };
        let outcome = walk_parallel(
            &root,
            WalkConfig {
                options: &options,
                cancel: Arc::new(AtomicBool::new(false)),
                progress: Arc::new(WalkProgress::default()),
                pause_gate: None,
                skip_oracle: Some(oracle),
                on_dir_start: Some(on_dir_start),
                on_dir_tally: None,
                on_dir_complete: None,
            },
        )
        .expect("walk");

        let order = visited
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert!(!order.contains(&fresh_dir), "fresh dir must be skipped");
        let pos_unscanned = order
            .iter()
            .position(|p| p == &unscanned)
            .expect("unscanned walked");
        let pos_older = order
            .iter()
            .position(|p| p == &stale_older)
            .expect("older stale walked");
        let pos_newer = order
            .iter()
            .position(|p| p == &stale_newer)
            .expect("newer stale walked");
        assert!(
            pos_unscanned < pos_older && pos_older < pos_newer,
            "expected unscanned < older_stale < newer_stale, got {order:?}"
        );
        assert_eq!(outcome.stats.apparent_bytes, 16);
        assert_eq!(outcome.stats.files, 4);
    }

    #[test]
    fn raw_leaf_stays_compact() {
        // Transient per-dir staging struct: String (24) + allocated/apparent/
        // modified (24) + flags (4) + Option<(u64, u64)> (24) = 80 bytes.
        assert!(
            size_of::<RawLeaf>() <= 80,
            "RawLeaf grew to {} bytes",
            size_of::<RawLeaf>()
        );
    }

    #[test]
    fn complete_one_skips_redundant_checkpoint_when_parent_completes_next() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().join("single-branch");
        let d1 = root.join("only_dir");
        fs::create_dir_all(&d1).expect("mkdir");
        fs::write(d1.join("a.bin"), vec![1u8; 64]).expect("write");

        let checkpoints: Arc<Mutex<Vec<(PathBuf, usize)>>> =
            Arc::new(Mutex::new(Vec::new()));
        let cp_clone = Arc::clone(&checkpoints);
        let on_dir_complete: DirCompleteHook =
            Arc::new(move |path, depth, _| {
                cp_clone
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push((path, depth));
            });

        let options = ScanOptions {
            threads: Some(1),
            ..ScanOptions::default()
        };
        let outcome = walk_parallel(
            &root,
            WalkConfig {
                options: &options,
                cancel: Arc::new(AtomicBool::new(false)),
                progress: Arc::new(WalkProgress::default()),
                pause_gate: None,
                skip_oracle: None,
                on_dir_start: None,
                on_dir_tally: None,
                on_dir_complete: Some(on_dir_complete),
            },
        )
        .expect("walk");

        assert_eq!(outcome.stats.files, 1);
        let emitted = checkpoints
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert!(
            emitted.is_empty(),
            "sole depth-1 child completing right before root finishes must not trigger redundant subtree extraction: {emitted:?}"
        );
    }
}
