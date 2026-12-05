//! Bounded-write, ephemeral disk spilling for cold compact tree buffers.
//!
//! Spilling is strictly an optimization: a full disk (zero bytes free) is a
//! primary use case for disktree, so every write is gated by an explicit byte
//! budget and live free-space floor, uses sequential `write` syscalls (never
//! `PROT_WRITE` `mmap`, which raises `SIGBUS` on `ENOSPC`), and falls back
//! transparently to holding all buffers in RAM on any space or I/O error.
//!
//! Two stages keep write amplification at 1.0x on top of the compact tree
//! layout:
//!
//! 1. **Stage 1 (during build)**: completed 4 MiB leaf chunks in
//!    [`crate::compact::ChunkedBytes`] stream sequentially to an unlinked
//!    scratch file once accumulated leaf bytes pass
//!    [`SpillBudget::min_spill_bytes`]. Leaf blocks are never read while
//!    walking, so each full chunk's `Vec<u8>` is dropped as soon as it lands.
//!    At the end of building, the unlinked file is mapped read-only for
//!    aggregation, sorting, and browsing.
//! 2. **Stage 2 (after finalizing totals)**: the sealed cold tables (`dirs`,
//!    remaining `leaves` tail chunks, interned and inline `names` chunks +
//!    `ids`) are written once sequentially to a second unlinked scratch file
//!    and mapped read-only if they fit inside the remaining write budget and
//!    free-space floor.

use std::fmt;
use std::fs::File;
use std::io::{self, Read as _, Seek as _, SeekFrom, Write};
use std::marker::PhantomData;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::sync::Arc;

use crate::mounts::space_info;
use crate::types::SpaceInfo;

/// Minimum accumulated bytes before a scan opens a scratch file (32 MiB).
/// Smaller scans stay completely in RAM and write zero bytes.
pub const DEFAULT_MIN_SPILL_BYTES: u64 = 32 * 1024 * 1024;

/// Hard per-scan write ceiling across Stage 1 and Stage 2 (2 GiB).
pub const DEFAULT_MAX_WRITE_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Minimum free space required on the spill volume before writing (4 GiB).
pub const DEFAULT_MIN_FREE_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// Minimum percentage of volume capacity that must remain free.
pub const DEFAULT_MIN_FREE_PERCENT: u8 = 5;

/// Never consume more than `available / DEFAULT_MAX_FREE_DIVISOR` of free
/// space.
pub const DEFAULT_MAX_FREE_DIVISOR: u64 = 10;

/// Sequential write chunk size for Stage 2 POD slices (4 MiB).
const WRITE_CHUNK_BYTES: usize = 4 * 1024 * 1024;

/// Re-query live volume free space and purge allocator caches every 32 MiB
/// written during Stage 1 streaming.
const SPACE_RECHECK_BYTES: usize = 32 * 1024 * 1024;

/// Alignment of each typed region inside a Stage 2 spill or snapshot file
/// (64 KiB): a multiple of 4 KiB x86 pages, 16 KiB Apple Silicon pages, and
/// 64 KiB Windows allocation granularity, as well as every `SpillPod`
/// alignment.
pub(crate) const REGION_ALIGN: usize = 64 * 1024;

/// Minimum bytes worth opening a Stage 2 file for when `dirs` did not fit.
const STAGE2_MIN_USEFUL_BYTES: usize = 4 * 1024 * 1024;

/// How a scan may spill cold tree buffers to ephemeral scratch files.
#[derive(
    Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize,
)]
#[serde(tag = "policy", rename_all = "snake_case")]
pub enum SpillPolicy {
    /// Keep all tree buffers in RAM (default). Zero scratch files, zero writes.
    #[default]
    Off,
    /// Spill cold buffers within an explicit write budget and free-space floor.
    Bounded(SpillBudget),
}

impl SpillPolicy {
    /// Default bounded-write spill policy (32 MiB threshold, 2 GiB cap,
    /// 4 GiB / 5% free-space floor, 10% free-space divisor).
    #[must_use]
    pub fn bounded() -> Self {
        Self::Bounded(SpillBudget::default())
    }
}

/// Limits governing bounded-write disk spilling.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct SpillBudget {
    /// Minimum accumulated bytes before opening a scratch file.
    pub min_spill_bytes: u64,
    /// Hard upper bound on total bytes written across Stage 1 and Stage 2.
    pub max_write_bytes: u64,
    /// Minimum free bytes required on the spill volume before writing.
    pub min_free_bytes: u64,
    /// Minimum percentage of volume capacity that must be free (`0..=100`).
    pub min_free_percent: u8,
    /// Never write more than `available / max_free_divisor` of currently free
    /// space on the spill volume (`0` disables the fractional cap).
    pub max_free_divisor: u64,
    /// After finalizing totals, also spill the sealed `dirs`, `names`, and
    /// tail `leaves` buffers if they fit inside the remaining budget.
    pub spill_sealed_nodes: bool,
    /// Optional explicit directory for unlinked scratch files; defaults to
    /// [`std::env::temp_dir`].
    pub dir: Option<PathBuf>,
}

impl Default for SpillBudget {
    fn default() -> Self {
        Self {
            min_spill_bytes: DEFAULT_MIN_SPILL_BYTES,
            max_write_bytes: DEFAULT_MAX_WRITE_BYTES,
            min_free_bytes: DEFAULT_MIN_FREE_BYTES,
            min_free_percent: DEFAULT_MIN_FREE_PERCENT,
            max_free_divisor: DEFAULT_MAX_FREE_DIVISOR,
            spill_sealed_nodes: true,
            dir: None,
        }
    }
}

/// Why spilling was skipped, stopped early, or rolled back to RAM.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum SpillFallback {
    /// Volume free space was zero or below the configured floor.
    LowFreeSpace,
    /// The scratch directory lives on a memory-backed filesystem
    /// (`tmpfs`/`ramfs`).
    MemoryBackedFs,
    /// The per-scan write budget was reached; remaining data stayed in RAM.
    BudgetReached,
    /// Creating, writing, or mapping a scratch file failed (for example
    /// `ENOSPC`); the spill rolled back to RAM without failing the scan.
    IoError,
}

/// Accounting for a tree's ephemeral disk spill.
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
pub struct SpillStats {
    /// Total logical bytes written to scratch files while building and sealing
    /// this tree (including any bytes written before a mid-scan rollback).
    pub bytes_written: u64,
    /// Name dictionary and inline directory name bytes currently backed by a
    /// read-only spill mapping.
    pub names_spilled_bytes: u64,
    /// Directory slot and packed leaf bytes currently backed by a read-only
    /// spill mapping.
    pub nodes_spilled_bytes: u64,
    /// Reason spilling was skipped, capped, or rolled back, if any.
    pub fallback: Option<SpillFallback>,
}

impl SpillStats {
    /// Total bytes currently backed by read-only spill mappings.
    pub const fn spilled_bytes(&self) -> u64 {
        self.names_spilled_bytes + self.nodes_spilled_bytes
    }
}

/// Per-tree spill configuration and cumulative write history.
#[derive(Clone, Debug, Default)]
pub(crate) struct SpillState {
    pub(crate) policy: SpillPolicy,
    pub(crate) bytes_written: u64,
    pub(crate) fallback: Option<SpillFallback>,
}

impl SpillState {
    pub(crate) const fn new(policy: SpillPolicy) -> Self {
        Self {
            policy,
            bytes_written: 0,
            fallback: None,
        }
    }
}

/// Pure free-space check returning the maximum bytes that may be written right
/// now without violating `budget`.
pub fn effective_write_cap(
    budget: &SpillBudget,
    space: SpaceInfo,
    already_written: u64,
) -> Result<usize, SpillFallback> {
    let available = space.available;
    let percent_floor = if budget.min_free_percent > 0 {
        if space.total == 0 {
            return Err(SpillFallback::LowFreeSpace);
        }
        let pct = u128::from(budget.min_free_percent.min(100));
        let floor = (u128::from(space.total) * pct).div_ceil(100);
        u64::try_from(floor).unwrap_or(u64::MAX)
    } else {
        0
    };
    let min_floor = budget.min_free_bytes.max(percent_floor);
    if available == 0 || available < min_floor {
        return Err(SpillFallback::LowFreeSpace);
    }
    let remaining_budget =
        budget.max_write_bytes.saturating_sub(already_written);
    if remaining_budget == 0 {
        return Err(SpillFallback::BudgetReached);
    }
    let headroom = available.saturating_sub(min_floor);
    if headroom == 0 {
        return Err(SpillFallback::LowFreeSpace);
    }
    let remaining_fractional = if budget.max_free_divisor > 0 {
        let total_pool = u128::from(available) + u128::from(already_written);
        let allowed = total_pool / u128::from(budget.max_free_divisor);
        let allowed = u64::try_from(allowed).unwrap_or(u64::MAX);
        allowed.saturating_sub(already_written)
    } else {
        u64::MAX
    };
    if remaining_fractional == 0 {
        return Err(if already_written > 0 {
            SpillFallback::BudgetReached
        } else {
            SpillFallback::LowFreeSpace
        });
    }
    let cap = remaining_budget.min(headroom).min(remaining_fractional);
    Ok(usize::try_from(cap).unwrap_or(usize::MAX))
}

/// Whether `path` resolves onto a RAM-backed mount such as `tmpfs` or `ramfs`
/// in a `/proc/self/mounts`-formatted table.
///
/// Spilling onto a memory-backed filesystem would copy data from RAM into RAM
/// while paying syscall overhead.
#[cfg_attr(
    not(any(target_os = "linux", test)),
    allow(
        dead_code,
        reason = "used on Linux at runtime and tested on every platform"
    )
)]
pub fn is_memory_backed_mount_in(table: &str, path: &Path) -> bool {
    let mut best_len = 0usize;
    let mut best_mem = false;
    for line in table.lines() {
        let mut fields = line.split_whitespace();
        let Some(_device) = fields.next() else {
            continue;
        };
        let Some(raw_point) = fields.next() else {
            continue;
        };
        let Some(fstype) = fields.next() else {
            continue;
        };
        let point = PathBuf::from(unescape_mount_point(raw_point));
        if path.starts_with(&point) {
            let len = point.as_os_str().len();
            if len >= best_len {
                best_len = len;
                best_mem = matches!(fstype, "tmpfs" | "ramfs" | "devtmpfs");
            }
        }
    }
    best_mem
}

#[cfg_attr(
    not(any(target_os = "linux", test)),
    allow(dead_code, reason = "used by Linux mount-table check and tests")
)]
fn unescape_mount_point(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && i + 3 < bytes.len()
            && bytes[i + 1..i + 4]
                .iter()
                .all(|b| (b'0'..=b'7').contains(b))
        {
            let val = ((bytes[i + 1] - b'0') << 6)
                | ((bytes[i + 2] - b'0') << 3)
                | (bytes[i + 3] - b'0');
            out.push(val);
            i += 4;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn resolve_spill_dir(budget: &SpillBudget) -> Result<PathBuf, SpillFallback> {
    let dir = budget.dir.clone().unwrap_or_else(std::env::temp_dir);
    if !dir.is_dir() {
        return Err(SpillFallback::IoError);
    }
    #[cfg(target_os = "linux")]
    {
        if let Ok(table) = std::fs::read_to_string("/proc/self/mounts") {
            let resolved = dir.canonicalize().unwrap_or_else(|_| dir.clone());
            if is_memory_backed_mount_in(&table, &resolved) {
                return Err(SpillFallback::MemoryBackedFs);
            }
        }
    }
    Ok(dir)
}

fn query_space(dir: &Path) -> io::Result<SpaceInfo> {
    #[cfg(test)]
    if let Some(space) = fault::space_override() {
        return Ok(space);
    }
    space_info(dir)
}

/// Ask the platform allocator to return freed large buffers (such as dropped
/// leaf chunks or spilled Stage 2 tables) to the OS immediately.
#[cfg(target_os = "macos")]
pub(crate) fn release_allocator_cache() {
    crate::macos::release_unused_memory();
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[allow(
    unsafe_code,
    reason = "malloc_trim releases freed heap pages back to Linux"
)]
pub(crate) fn release_allocator_cache() {
    unsafe extern "C" {
        fn malloc_trim(pad: usize) -> std::ffi::c_int;
    }
    // SAFETY: `malloc_trim(0)` is a thread-safe glibc hint to trim arenas.
    unsafe {
        let _ = malloc_trim(0);
    }
}

#[cfg(not(any(
    target_os = "macos",
    all(target_os = "linux", target_env = "gnu")
)))]
pub(crate) const fn release_allocator_cache() {}

#[cfg(test)]
thread_local! {
    pub(crate) static MAYBE_SPILL_CHUNK_VISITS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    pub(crate) static SCRATCH_FILE_OPENS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    pub(crate) static BUF_COW_COPIES: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

fn create_scratch_file(dir: &Path) -> io::Result<File> {
    #[cfg(test)]
    if fault::should_fail_open() {
        return Err(io::Error::new(
            io::ErrorKind::StorageFull,
            "injected scratch open failure",
        ));
    }
    #[cfg(test)]
    SCRATCH_FILE_OPENS.set(SCRATCH_FILE_OPENS.get() + 1);
    // `tempfile_in` opens exclusively and unlinks immediately on Unix, and
    // sets `FILE_SHARE_NONE | FILE_ATTRIBUTE_TEMPORARY | FILE_FLAG_DELETE_ON_CLOSE`
    // on Windows: zero leaked files on crash, zero path exposure.
    tempfile::tempfile_in(dir)
}

pub(crate) fn write_checked(file: &mut File, bytes: &[u8]) -> io::Result<()> {
    #[cfg(test)]
    fault::check_write(bytes.len())?;
    file.write_all(bytes)
}

/// An immutable, read-only memory mapping of a private unlinked scratch file
/// or immutable compact snapshot file.
///
/// The file is never mapped writable (`PROT_READ` only), so `ENOSPC` cannot
/// raise `SIGBUS`, and clean pages can be evicted by the OS without swap I/O.
#[allow(
    unsafe_code,
    reason = "read-only mmap of private unlinked scratch or snapshot file"
)]
pub(crate) struct ReadMapping {
    ptr: NonNull<u8>,
    len: usize,
    #[cfg(windows)]
    _file: File,
}

// SAFETY: `ReadMapping` owns a read-only (`PROT_READ` / `FILE_MAP_READ`) view
// of a private unlinked or immutable snapshot file that is never modified.
#[allow(unsafe_code, reason = "immutable read-only mapping is thread-safe")]
unsafe impl Send for ReadMapping {}

// SAFETY: as above; concurrent reads through `&[u8]` have no data races.
#[allow(unsafe_code, reason = "immutable read-only mapping is thread-safe")]
unsafe impl Sync for ReadMapping {}

impl fmt::Debug for ReadMapping {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReadMapping")
            .field("len", &self.len)
            .finish_non_exhaustive()
    }
}

impl ReadMapping {
    #[cfg(not(windows))]
    #[allow(unsafe_code, reason = "rustix::mm::mmap for read-only spill file")]
    pub(crate) fn map(file: File, len: usize) -> io::Result<Self> {
        use rustix::mm::{MapFlags, ProtFlags, mmap};
        if len == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "cannot map zero-length spill file",
            ));
        }
        // SAFETY: `file` is a valid open descriptor of at least `len` bytes
        // that is never mutated through this mapping. Mapping with
        // `PROT_READ | MAP_SHARED` exposes immutable bytes and lets the
        // kernel reclaim clean pages without swap writes.
        let raw = unsafe {
            mmap(
                std::ptr::null_mut(),
                len,
                ProtFlags::READ,
                MapFlags::SHARED,
                &file,
                0,
            )
        }
        .map_err(io::Error::from)?;
        let ptr = NonNull::new(raw.cast::<u8>())
            .ok_or_else(|| io::Error::other("mmap returned null pointer"))?;
        // Dropping `file` closes the fd while the mapping keeps the inode
        // alive until `munmap`, avoiding extra open descriptors per tree.
        drop(file);
        Ok(Self { ptr, len })
    }

    #[cfg(windows)]
    #[allow(
        unsafe_code,
        reason = "Win32 CreateFileMappingW/MapViewOfFile for read-only spill"
    )]
    pub(crate) fn map(file: File, len: usize) -> io::Result<Self> {
        use std::os::windows::io::AsRawHandle as _;

        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Memory::{
            CreateFileMappingW, FILE_MAP_READ, MapViewOfFile, PAGE_READONLY,
        };

        if len == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "cannot map zero-length spill file",
            ));
        }
        // SAFETY: `file` is a valid handle of at least `len` bytes.
        let mapping = unsafe {
            CreateFileMappingW(
                file.as_raw_handle(),
                std::ptr::null(),
                PAGE_READONLY,
                0,
                0,
                std::ptr::null(),
            )
        };
        if mapping.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `mapping` is a valid read-only section object covering `len`.
        let view = unsafe { MapViewOfFile(mapping, FILE_MAP_READ, 0, 0, len) };
        let map_error = view.Value.is_null().then(io::Error::last_os_error);
        // SAFETY: closing the section handle while the view exists is valid;
        // the mapped view retains its kernel reference until `UnmapViewOfFile`.
        unsafe {
            CloseHandle(mapping);
        }
        let Some(ptr) = NonNull::new(view.Value.cast::<u8>()) else {
            return Err(map_error.unwrap_or_else(|| {
                io::Error::other("MapViewOfFile returned null pointer")
            }));
        };
        Ok(Self {
            ptr,
            len,
            _file: file,
        })
    }

    pub(crate) const fn as_ptr(&self) -> *const u8 {
        self.ptr.as_ptr()
    }

    pub(crate) const fn len(&self) -> usize {
        self.len
    }

    #[allow(unsafe_code, reason = "borrow immutable mapped byte subslice")]
    pub(crate) fn subslice(&self, offset: usize, len: usize) -> &[u8] {
        assert!(
            offset.checked_add(len).is_some_and(|end| end <= self.len),
            "mapped subslice out of bounds"
        );
        // SAFETY: bounds checked above; `self.ptr` points to `self.len`
        // immutable bytes for the lifetime of `&self`.
        unsafe {
            std::slice::from_raw_parts(self.ptr.as_ptr().add(offset), len)
        }
    }
}

impl Drop for ReadMapping {
    #[cfg(not(windows))]
    #[allow(unsafe_code, reason = "rustix::mm::munmap pairs with mmap")]
    fn drop(&mut self) {
        // SAFETY: `(self.ptr, self.len)` came from `rustix::mm::mmap` and is
        // unmapped exactly once here.
        let _ =
            unsafe { rustix::mm::munmap(self.ptr.as_ptr().cast(), self.len) };
    }

    #[cfg(windows)]
    #[allow(unsafe_code, reason = "UnmapViewOfFile pairs with MapViewOfFile")]
    fn drop(&mut self) {
        use windows_sys::Win32::System::Memory::{
            MEMORY_MAPPED_VIEW_ADDRESS, UnmapViewOfFile,
        };
        // SAFETY: `self.ptr` came from `MapViewOfFile` and is unmapped once.
        let _ = unsafe {
            UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                Value: self.ptr.as_ptr().cast(),
            })
        };
    }
}

/// Plain-old-data element that may be written sequentially to a private
/// ephemeral scratch or compact snapshot file and mapped back read-only.
///
/// # Safety
///
/// Implementors must guarantee:
/// 1. `align_of::<Self>() <= REGION_ALIGN` and `size_of::<Self>() > 0`.
/// 2. `write_all_initialized` writes exactly `slice.len() * size_of::<Self>()`
///    fully initialized bytes whose bit pattern is a valid representation of
///    `slice` on this target (no uninitialized padding or niche bytes are ever
///    exposed as `&[u8]`).
#[allow(
    unsafe_code,
    reason = "trait encodes invariants for POD spill mappings"
)]
pub(crate) unsafe trait SpillPod:
    Copy + Send + Sync + 'static
{
    fn write_all_initialized(slice: &[Self], file: &mut File)
    -> io::Result<()>;

    fn write_all_to(slice: &[Self], out: &mut dyn Write) -> io::Result<()>;
}

/// Write a slice of zero-padding, always-initialized `T` values directly.
///
/// # Safety
///
/// Every byte in every `T` value must be initialized (no struct padding and
/// no enums with uninitialized payload bytes).
#[allow(
    unsafe_code,
    reason = "caller guarantees zero uninitialized bytes in T"
)]
pub(crate) unsafe fn write_zero_pad_pod<T: Copy>(
    slice: &[T],
    file: &mut File,
) -> io::Result<()> {
    let byte_len = slice
        .len()
        .checked_mul(size_of::<T>())
        .ok_or_else(|| io::Error::other("spill slice byte length overflow"))?;
    if byte_len == 0 {
        return Ok(());
    }
    // SAFETY: caller guarantees `T` has no padding or uninitialized bytes, so
    // the entire `byte_len` span is initialized and valid as `&[u8]`.
    let bytes = unsafe {
        std::slice::from_raw_parts(slice.as_ptr().cast::<u8>(), byte_len)
    };
    for chunk in bytes.chunks(WRITE_CHUNK_BYTES) {
        write_checked(file, chunk)?;
    }
    Ok(())
}

/// Write a slice of zero-padding, always-initialized `T` values to an arbitrary
/// `Write` sink (used by compact snapshot serialization).
///
/// # Safety
///
/// Every byte in every `T` value must be initialized.
#[allow(
    unsafe_code,
    reason = "caller guarantees zero uninitialized bytes in T"
)]
pub(crate) unsafe fn write_zero_pad_pod_to<T: Copy>(
    slice: &[T],
    out: &mut dyn Write,
) -> io::Result<()> {
    let byte_len =
        slice.len().checked_mul(size_of::<T>()).ok_or_else(|| {
            io::Error::other("snapshot slice byte length overflow")
        })?;
    if byte_len == 0 {
        return Ok(());
    }
    // SAFETY: caller guarantees `T` has no padding or uninitialized bytes.
    let bytes = unsafe {
        std::slice::from_raw_parts(slice.as_ptr().cast::<u8>(), byte_len)
    };
    for chunk in bytes.chunks(WRITE_CHUNK_BYTES) {
        out.write_all(chunk)?;
    }
    Ok(())
}

/// `u8` has zero padding and is always initialized.
#[allow(unsafe_code, reason = "u8 has no padding or uninitialized bytes")]
unsafe impl SpillPod for u8 {
    fn write_all_initialized(
        slice: &[Self],
        file: &mut File,
    ) -> io::Result<()> {
        // SAFETY: `u8` has zero padding and is always initialized.
        unsafe { write_zero_pad_pod(slice, file) }
    }

    fn write_all_to(slice: &[Self], out: &mut dyn Write) -> io::Result<()> {
        // SAFETY: `u8` has zero padding and is always initialized.
        unsafe { write_zero_pad_pod_to(slice, out) }
    }
}

/// `u32` has zero padding and is always initialized.
#[allow(unsafe_code, reason = "u32 has no padding or uninitialized bytes")]
unsafe impl SpillPod for u32 {
    fn write_all_initialized(
        slice: &[Self],
        file: &mut File,
    ) -> io::Result<()> {
        // SAFETY: `u32` has zero padding and is always initialized.
        unsafe { write_zero_pad_pod(slice, file) }
    }

    fn write_all_to(slice: &[Self], out: &mut dyn Write) -> io::Result<()> {
        // SAFETY: `u32` has zero padding and is always initialized.
        unsafe { write_zero_pad_pod_to(slice, out) }
    }
}

/// Read-only memory-mapped slice of `T` residing at an aligned offset inside a
/// shared [`ReadMapping`].
pub(crate) struct MappedSlice<T: SpillPod> {
    mapping: Arc<ReadMapping>,
    offset: usize,
    len: usize,
    _marker: PhantomData<[T]>,
}

impl<T: SpillPod> fmt::Debug for MappedSlice<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MappedSlice")
            .field("offset", &self.offset)
            .field("len", &self.len)
            .finish_non_exhaustive()
    }
}

impl<T: SpillPod> MappedSlice<T> {
    pub(crate) fn new(
        mapping: Arc<ReadMapping>,
        offset: usize,
        len: usize,
    ) -> Self {
        let byte_len = len
            .checked_mul(size_of::<T>())
            .expect("mapped slice byte length overflow");
        assert!(
            offset.is_multiple_of(align_of::<T>()),
            "unaligned spill region"
        );
        assert!(
            offset
                .checked_add(byte_len)
                .is_some_and(|end| end <= mapping.len()),
            "spill region out of bounds"
        );
        Self {
            mapping,
            offset,
            len,
            _marker: PhantomData,
        }
    }

    pub(crate) fn new_checked(
        mapping: Arc<ReadMapping>,
        offset: usize,
        len: usize,
    ) -> io::Result<Self> {
        let byte_len = len.checked_mul(size_of::<T>()).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "snapshot region byte length overflow",
            )
        })?;
        if !offset.is_multiple_of(align_of::<T>()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unaligned snapshot region",
            ));
        }
        if offset
            .checked_add(byte_len)
            .is_none_or(|end| end > mapping.len())
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "snapshot region out of bounds",
            ));
        }
        Ok(Self {
            mapping,
            offset,
            len,
            _marker: PhantomData,
        })
    }

    pub(crate) const fn len(&self) -> usize {
        self.len
    }

    #[allow(unsafe_code, reason = "borrow immutable mapped POD slice")]
    pub(crate) fn as_slice(&self) -> &[T] {
        // SAFETY: `new` verified `offset` is aligned for `T` and
        // `offset + len * size_of::<T>() <= mapping.len()`. The mapping holds
        // valid, immutable `T` values written by `T::write_all_initialized`.
        unsafe {
            let ptr = self.mapping.as_ptr().add(self.offset).cast::<T>();
            std::slice::from_raw_parts(ptr, self.len)
        }
    }
}

/// Read-only memory-mapped UTF-8 string chunk inside a shared [`ReadMapping`].
#[derive(Debug)]
pub(crate) struct MappedStrSlice {
    mapping: Arc<ReadMapping>,
    offset: usize,
    len: usize,
}

impl MappedStrSlice {
    /// Wrap a region known to contain valid UTF-8 (written by this process).
    pub(crate) fn new(
        mapping: Arc<ReadMapping>,
        offset: usize,
        len: usize,
    ) -> Self {
        assert!(
            offset
                .checked_add(len)
                .is_some_and(|end| end <= mapping.len()),
            "mapped string slice out of bounds"
        );
        Self {
            mapping,
            offset,
            len,
        }
    }

    /// Validate UTF-8 on load (used when opening persistent snapshot files).
    pub(crate) fn new_validated(
        mapping: Arc<ReadMapping>,
        offset: usize,
        len: usize,
    ) -> io::Result<Self> {
        if offset
            .checked_add(len)
            .is_none_or(|end| end > mapping.len())
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "snapshot string region out of bounds",
            ));
        }
        let _ = std::str::from_utf8(mapping.subslice(offset, len))
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        Ok(Self {
            mapping,
            offset,
            len,
        })
    }

    pub(crate) const fn len(&self) -> usize {
        self.len
    }

    #[allow(
        unsafe_code,
        reason = "only validated &str UTF-8 slices are wrapped in MappedStrSlice"
    )]
    pub(crate) fn as_str(&self) -> &str {
        // SAFETY: `new` is only called on UTF-8 bytes written by this process
        // into an unlinked file; `new_validated` runs `std::str::from_utf8`.
        unsafe {
            std::str::from_utf8_unchecked(
                self.mapping.subslice(self.offset, self.len),
            )
        }
    }
}

/// One 4 MiB chunk inside [`crate::compact::ChunkedBytes`].
#[derive(Debug)]
pub(crate) enum ByteChunk {
    Ram(Vec<u8>),
    /// Written to the unlinked Stage 1 file and dropped from RAM while building
    /// is still active; converted to `Spilled` on `finish_stage1`.
    Staged {
        offset: usize,
        len: usize,
    },
    Spilled(Arc<MappedSlice<u8>>),
}

impl Clone for ByteChunk {
    fn clone(&self) -> Self {
        match self {
            Self::Ram(v) => Self::Ram(v.clone()),
            Self::Spilled(m) => Self::Spilled(Arc::clone(m)),
            Self::Staged { .. } => {
                panic!(
                    "cannot clone ChunkedBytes while Stage 1 writer is active"
                )
            }
        }
    }
}

impl ByteChunk {
    pub(crate) fn len(&self) -> usize {
        match self {
            Self::Ram(v) => v.len(),
            Self::Staged { len, .. } => *len,
            Self::Spilled(m) => m.len(),
        }
    }

    pub(crate) fn capacity(&self) -> usize {
        match self {
            Self::Ram(v) => v.capacity(),
            Self::Staged { len, .. } => *len,
            Self::Spilled(m) => m.len(),
        }
    }

    pub(crate) fn spilled_bytes(&self) -> u64 {
        match self {
            Self::Spilled(m) => m.len() as u64,
            Self::Ram(_) | Self::Staged { .. } => 0,
        }
    }

    #[inline]
    pub(crate) fn as_slice(&self) -> &[u8] {
        match self {
            Self::Ram(v) => v,
            Self::Spilled(m) => m.as_slice(),
            Self::Staged { .. } => {
                panic!(
                    "cannot read ChunkedBytes while Stage 1 writer is active"
                )
            }
        }
    }
}

/// One 4 MiB chunk inside [`crate::compact::ChunkedStrings`].
#[derive(Debug)]
pub(crate) enum StrChunk {
    Ram(String),
    Spilled(Arc<MappedStrSlice>),
}

impl Clone for StrChunk {
    fn clone(&self) -> Self {
        match self {
            Self::Ram(s) => Self::Ram(s.clone()),
            Self::Spilled(m) => Self::Spilled(Arc::clone(m)),
        }
    }
}

impl StrChunk {
    pub(crate) fn len(&self) -> usize {
        match self {
            Self::Ram(s) => s.len(),
            Self::Spilled(m) => m.len(),
        }
    }

    pub(crate) fn capacity(&self) -> usize {
        match self {
            Self::Ram(s) => s.capacity(),
            Self::Spilled(m) => m.len(),
        }
    }

    pub(crate) fn spilled_bytes(&self) -> u64 {
        match self {
            Self::Spilled(m) => m.len() as u64,
            Self::Ram(_) => 0,
        }
    }

    #[inline]
    pub(crate) fn as_str(&self) -> &str {
        match self {
            Self::Ram(s) => s,
            Self::Spilled(m) => m.as_str(),
        }
    }
}

/// Streaming Stage 1 writer for completed leaf chunks during tree build.
#[derive(Debug)]
pub(crate) struct ChunkSpillWriter {
    budget: SpillBudget,
    file: Option<File>,
    spill_dir: Option<PathBuf>,
    file_len: usize,
    bytes_written: u64,
    last_space_check: usize,
    dropped_since_purge: usize,
    effective_cap: usize,
    next_chunk: usize,
    counted_chunks: usize,
    pending_bytes: u64,
    fallback: Option<SpillFallback>,
}

impl ChunkSpillWriter {
    pub(crate) const fn new(budget: SpillBudget) -> Self {
        Self {
            budget,
            file: None,
            spill_dir: None,
            file_len: 0,
            bytes_written: 0,
            last_space_check: 0,
            dropped_since_purge: 0,
            effective_cap: 0,
            next_chunk: 0,
            counted_chunks: 0,
            pending_bytes: 0,
            fallback: None,
        }
    }

    /// Read one length-prefixed leaf block from a chunk already staged in the
    /// Stage 1 scratch file, restoring the file cursor to `self.file_len` so
    /// subsequent Stage 1 writes keep appending at EOF.
    pub(crate) fn read_staged_block(
        &mut self,
        chunk_offset: usize,
        chunk_len: usize,
        block_offset: usize,
    ) -> io::Result<Vec<u8>> {
        let file = self
            .file
            .as_mut()
            .ok_or_else(|| io::Error::other("missing Stage 1 scratch file"))?;
        if block_offset >= chunk_len {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "staged block offset out of bounds",
            ));
        }
        let start = chunk_offset
            .checked_add(block_offset)
            .ok_or_else(|| io::Error::other("staged block offset overflow"))?;
        let avail = chunk_len - block_offset;
        let hdr_cap = avail.min(5);
        let mut hdr = [0_u8; 5];
        let read_result = (|| -> io::Result<Vec<u8>> {
            file.seek(SeekFrom::Start(start as u64))?;
            file.read_exact(&mut hdr[..hdr_cap])?;
            if !hdr[..hdr_cap].iter().any(|&b| b & 0x80 == 0) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "unterminated staged block length varint",
                ));
            }
            let mut pos = 0;
            let block_len =
                crate::compact::get_varint_u32(&hdr[..hdr_cap], &mut pos)
                    as usize;
            if pos.checked_add(block_len).is_none_or(|end| end > avail) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "staged block length exceeds chunk bounds",
                ));
            }
            let payload_start = start.checked_add(pos).ok_or_else(|| {
                io::Error::other("staged payload offset overflow")
            })?;
            let mut out = vec![0_u8; block_len];
            file.seek(SeekFrom::Start(payload_start as u64))?;
            file.read_exact(&mut out)?;
            Ok(out)
        })();
        let restore_result = file.seek(SeekFrom::Start(self.file_len as u64));
        let block = read_result?;
        restore_result?;
        Ok(block)
    }

    /// Spill any completed `ByteChunk::Ram` chunks in `chunks[..completed]`
    /// once accumulated bytes pass `min_spill_bytes`.
    pub(crate) fn maybe_spill(
        &mut self,
        chunks: &mut [ByteChunk],
        completed: usize,
    ) {
        if self.fallback.is_some() || completed <= self.next_chunk {
            return;
        }
        if self.file.is_none() {
            while self.counted_chunks < completed {
                #[cfg(test)]
                MAYBE_SPILL_CHUNK_VISITS
                    .set(MAYBE_SPILL_CHUNK_VISITS.get() + 1);
                self.pending_bytes = self
                    .pending_bytes
                    .saturating_add(chunks[self.counted_chunks].len() as u64);
                self.counted_chunks += 1;
            }
            if self.pending_bytes < self.budget.min_spill_bytes {
                return;
            }
            let first_len = chunks[self.next_chunk..completed]
                .iter()
                .map(ByteChunk::len)
                .find(|&len| len > 0)
                .unwrap_or(0);
            if !self.open_file(first_len) {
                return;
            }
        }
        self.spill_range(chunks, completed);
    }

    fn open_file(&mut self, first_chunk_len: usize) -> bool {
        if first_chunk_len == 0 {
            return false;
        }
        let dir = match resolve_spill_dir(&self.budget) {
            Ok(dir) => dir,
            Err(reason) => {
                self.fallback = Some(reason);
                return false;
            }
        };
        let Ok(space) = query_space(&dir) else {
            self.fallback = Some(SpillFallback::IoError);
            return false;
        };
        let cap = match effective_write_cap(
            &self.budget,
            space,
            self.bytes_written,
        ) {
            Ok(cap) => cap,
            Err(reason) => {
                self.fallback = Some(reason);
                return false;
            }
        };
        if first_chunk_len > cap {
            self.fallback = Some(SpillFallback::BudgetReached);
            return false;
        }
        let Ok(file) = create_scratch_file(&dir) else {
            self.fallback = Some(SpillFallback::IoError);
            return false;
        };
        self.file = Some(file);
        self.spill_dir = Some(dir);
        self.effective_cap = cap;
        self.last_space_check = 0;
        true
    }

    fn spill_range(&mut self, chunks: &mut [ByteChunk], end: usize) {
        while self.next_chunk < end {
            if self.fallback.is_some() || self.file.is_none() {
                break;
            }
            if self.file_len.saturating_sub(self.last_space_check)
                >= SPACE_RECHECK_BYTES
                && let Some(dir) = self.spill_dir.as_deref()
            {
                match query_space(dir)
                    .map_err(|_| SpillFallback::IoError)
                    .and_then(|space| {
                        effective_write_cap(
                            &self.budget,
                            space,
                            self.bytes_written,
                        )
                    }) {
                    Ok(remaining) => {
                        self.effective_cap =
                            self.file_len.saturating_add(remaining);
                        self.last_space_check = self.file_len;
                    }
                    Err(SpillFallback::BudgetReached) => {
                        self.effective_cap = self.file_len;
                        self.fallback = Some(SpillFallback::BudgetReached);
                        break;
                    }
                    Err(reason) => {
                        self.rollback_to_ram(chunks, reason);
                        return;
                    }
                }
            }

            let idx = self.next_chunk;
            let ByteChunk::Ram(vec) = &chunks[idx] else {
                self.next_chunk += 1;
                continue;
            };
            let len = vec.len();
            if len == 0 {
                self.next_chunk += 1;
                continue;
            }
            let remaining = self.effective_cap.saturating_sub(self.file_len);
            if len > remaining {
                self.fallback = Some(SpillFallback::BudgetReached);
                break;
            }
            let write_res = {
                let Some(file) = self.file.as_mut() else {
                    break;
                };
                write_checked(file, vec)
            };
            if write_res.is_ok() {
                let offset = self.file_len;
                self.file_len += len;
                self.bytes_written =
                    self.bytes_written.saturating_add(len as u64);
                chunks[idx] = ByteChunk::Staged { offset, len };
                self.dropped_since_purge += len;
                self.next_chunk += 1;
            } else {
                self.rollback_to_ram(chunks, SpillFallback::IoError);
                return;
            }
        }
        if self.dropped_since_purge >= SPACE_RECHECK_BYTES {
            self.dropped_since_purge = 0;
            release_allocator_cache();
        }
    }

    fn rollback_to_ram(
        &mut self,
        chunks: &mut [ByteChunk],
        reason: SpillFallback,
    ) {
        self.fallback = Some(reason);
        let Some(mut file) = self.file.take() else {
            return;
        };
        for chunk in chunks {
            let ByteChunk::Staged { offset, len } = *chunk else {
                continue;
            };
            let mut recovered = vec![0u8; len];
            let read_ok = file
                .seek(SeekFrom::Start(offset as u64))
                .and_then(|_| file.read_exact(&mut recovered))
                .is_ok();
            assert!(
                read_ok,
                "failed to read back committed Stage 1 leaf chunk during RAM rollback"
            );
            *chunk = ByteChunk::Ram(recovered);
        }
        drop(file);
        self.file_len = 0;
    }

    /// Seal Stage 1 at the end of building: flush remaining in-budget chunks,
    /// map the unlinked file read-only, and convert staged chunks to
    /// `ByteChunk::Spilled`.
    pub(crate) fn finish(
        mut self,
        chunks: &mut [ByteChunk],
        state: &mut SpillState,
    ) {
        if self.fallback.is_none() {
            if self.file.is_none() {
                while self.counted_chunks < chunks.len() {
                    self.pending_bytes = self.pending_bytes.saturating_add(
                        chunks[self.counted_chunks].len() as u64,
                    );
                    self.counted_chunks += 1;
                }
                if self.pending_bytes >= self.budget.min_spill_bytes {
                    let first_len = chunks[self.next_chunk..]
                        .iter()
                        .map(ByteChunk::len)
                        .find(|&len| len > 0)
                        .unwrap_or(0);
                    let _ = self.open_file(first_len);
                }
            }
            if self.file.is_some() {
                self.spill_range(chunks, chunks.len());
            }
        }
        if self.file.is_some() && self.file_len > 0 {
            let mapped = self
                .file
                .as_ref()
                .expect("file present")
                .try_clone()
                .and_then(|dup| ReadMapping::map(dup, self.file_len));
            match mapped {
                Ok(mapping) => {
                    self.file = None;
                    let mapping = Arc::new(mapping);
                    for chunk in chunks {
                        if let ByteChunk::Staged { offset, len } = *chunk {
                            *chunk =
                                ByteChunk::Spilled(Arc::new(MappedSlice::new(
                                    Arc::clone(&mapping),
                                    offset,
                                    len,
                                )));
                        }
                    }
                    release_allocator_cache();
                }
                Err(_) => {
                    self.rollback_to_ram(chunks, SpillFallback::IoError);
                }
            }
        } else {
            self.file = None;
        }
        state.bytes_written =
            state.bytes_written.saturating_add(self.bytes_written);
        if state.fallback.is_none() {
            state.fallback = self.fallback;
        }
    }
}

/// Copy a `Copy` slice into a fresh `Vec` in a single pass.
pub(crate) fn copied<T: Copy + Send + Sync>(slice: &[T]) -> Vec<T> {
    slice.to_vec()
}

/// A buffer that lives in RAM or in a read-only spill/snapshot mapping.
///
/// Reading (`Deref<Target = [T]>`) is uniform; mutating lazily copies back to
/// RAM once without writing any extra bytes to disk; cloning a spilled buffer
/// is an O(1) `Arc::clone`.
#[derive(Debug)]
pub(crate) enum Buf<T: SpillPod> {
    Ram(Vec<T>),
    Spilled(Arc<MappedSlice<T>>),
}

impl<T: SpillPod> Default for Buf<T> {
    fn default() -> Self {
        Self::Ram(Vec::new())
    }
}

impl<T: SpillPod> From<Vec<T>> for Buf<T> {
    fn from(v: Vec<T>) -> Self {
        Self::Ram(v)
    }
}

impl<T: SpillPod> Deref for Buf<T> {
    type Target = [T];

    fn deref(&self) -> &[T] {
        self.as_slice()
    }
}

impl<T: SpillPod> Buf<T> {
    pub(crate) fn as_slice(&self) -> &[T] {
        match self {
            Self::Ram(v) => v,
            Self::Spilled(m) => m.as_slice(),
        }
    }

    pub(crate) fn len(&self) -> usize {
        match self {
            Self::Ram(v) => v.len(),
            Self::Spilled(m) => m.len(),
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub(crate) fn capacity(&self) -> usize {
        match self {
            Self::Ram(v) => v.capacity(),
            Self::Spilled(m) => m.len(),
        }
    }

    pub(crate) fn spilled_bytes(&self) -> u64 {
        match self {
            Self::Ram(_) => 0,
            Self::Spilled(m) => (m.len() * size_of::<T>()) as u64,
        }
    }

    pub(crate) fn make_mut_slice(&mut self) -> &mut [T] {
        if let Self::Spilled(mapped) = self {
            #[cfg(test)]
            BUF_COW_COPIES.set(BUF_COW_COPIES.get() + 1);
            let copy = copied(mapped.as_slice());
            *self = Self::Ram(copy);
        }
        match self {
            Self::Ram(v) => v,
            Self::Spilled(_) => unreachable!(),
        }
    }

    pub(crate) fn shrink_to_fit(&mut self) {
        if let Self::Ram(v) = self {
            v.shrink_to_fit();
        }
    }

    pub(crate) fn truncate(&mut self, len: usize) {
        if let Self::Spilled(mapped) = self {
            if len >= mapped.len() {
                return;
            }
            let copy = copied(&mapped.as_slice()[..len]);
            *self = Self::Ram(copy);
            return;
        }
        if let Self::Ram(v) = self {
            v.truncate(len);
        }
    }

    pub(crate) fn par_clone(&self) -> Self {
        match self {
            Self::Ram(v) => Self::Ram(copied(v)),
            Self::Spilled(m) => Self::Spilled(Arc::clone(m)),
        }
    }

    pub(crate) fn push(&mut self, value: T) {
        if let Self::Spilled(mapped) = self {
            let mut copy = copied(mapped.as_slice());
            copy.push(value);
            *self = Self::Ram(copy);
            return;
        }
        match self {
            Self::Ram(v) => v.push(value),
            Self::Spilled(_) => unreachable!(),
        }
    }

    pub(crate) fn reserve(&mut self, additional: usize) {
        if let Self::Spilled(mapped) = self {
            let mut copy = Vec::with_capacity(mapped.len() + additional);
            copy.extend_from_slice(mapped.as_slice());
            *self = Self::Ram(copy);
            return;
        }
        match self {
            Self::Ram(v) => v.reserve(additional),
            Self::Spilled(_) => unreachable!(),
        }
    }
}

pub(crate) const fn align_up(value: usize, align: usize) -> usize {
    let rem = value % align;
    if rem == 0 {
        value
    } else {
        value + (align - rem)
    }
}

struct RegionPlan {
    offset: usize,
    byte_len: usize,
    elem_len: usize,
}

struct ChunkPlan {
    index: usize,
    offset: usize,
    len: usize,
}

fn plan_region<T: SpillPod>(
    buf: &Buf<T>,
    cursor: &mut usize,
    cap: usize,
) -> Option<RegionPlan> {
    if matches!(buf, Buf::Spilled(_)) {
        return None;
    }
    let slice = buf.as_slice();
    if slice.is_empty() {
        return None;
    }
    let byte_len = slice.len().checked_mul(size_of::<T>())?;
    let offset = align_up(*cursor, REGION_ALIGN);
    let end = offset.checked_add(byte_len)?;
    if end > cap {
        return None;
    }
    *cursor = end;
    Some(RegionPlan {
        offset,
        byte_len,
        elem_len: slice.len(),
    })
}

fn plan_byte_chunks(
    chunks: &[ByteChunk],
    cursor: &mut usize,
    cap: usize,
) -> (Vec<ChunkPlan>, bool) {
    let mut plans = Vec::new();
    let mut skipped_any = false;
    for (index, chunk) in chunks.iter().enumerate() {
        let ByteChunk::Ram(vec) = chunk else {
            continue;
        };
        if vec.is_empty() {
            continue;
        }
        let offset = *cursor;
        let Some(end) = offset.checked_add(vec.len()) else {
            skipped_any = true;
            continue;
        };
        if end > cap {
            skipped_any = true;
            continue;
        }
        *cursor = end;
        plans.push(ChunkPlan {
            index,
            offset,
            len: vec.len(),
        });
    }
    (plans, skipped_any)
}

fn plan_str_chunks(
    chunks: &[StrChunk],
    cursor: &mut usize,
    cap: usize,
) -> (Vec<ChunkPlan>, bool) {
    let mut plans = Vec::new();
    let mut skipped_any = false;
    for (index, chunk) in chunks.iter().enumerate() {
        let StrChunk::Ram(s) = chunk else {
            continue;
        };
        if s.is_empty() {
            continue;
        }
        let offset = *cursor;
        let Some(end) = offset.checked_add(s.len()) else {
            skipped_any = true;
            continue;
        };
        if end > cap {
            skipped_any = true;
            continue;
        }
        *cursor = end;
        plans.push(ChunkPlan {
            index,
            offset,
            len: s.len(),
        });
    }
    (plans, skipped_any)
}

pub(crate) fn pad_to(
    file: &mut File,
    written: &mut usize,
    target: usize,
) -> io::Result<()> {
    const ZEROS: [u8; 4096] = [0; 4096];
    let gap = target.saturating_sub(*written);
    if gap == 0 {
        return Ok(());
    }
    let mut left = gap;
    while left > 0 {
        let take = left.min(ZEROS.len());
        write_checked(file, &ZEROS[..take])?;
        *written += take;
        left -= take;
    }
    Ok(())
}

/// Mutable bundle of sealed cold buffers passed into Stage 2 spilling.
pub(crate) struct Stage2Targets<'a, D: SpillPod> {
    pub(crate) dirs: &'a mut Buf<D>,
    pub(crate) leaves: &'a mut [ByteChunk],
    pub(crate) dict_strings: &'a mut [StrChunk],
    pub(crate) dir_inline_strings: &'a mut [StrChunk],
    pub(crate) dict_ids: &'a mut Buf<u32>,
}

/// Stage 2: write sealed cold buffers once sequentially to one unlinked
/// scratch file if they fit inside the remaining write budget and live
/// free-space floor, then map read-only and drop the heap `Vec`s / `String`s.
pub(crate) fn seal_stage2<D: SpillPod>(
    state: &mut SpillState,
    total_tree_bytes: u64,
    targets: &mut Stage2Targets<'_, D>,
) {
    let SpillPolicy::Bounded(budget) = &state.policy else {
        return;
    };
    if !budget.spill_sealed_nodes {
        return;
    }
    if matches!(
        state.fallback,
        Some(
            SpillFallback::LowFreeSpace
                | SpillFallback::MemoryBackedFs
                | SpillFallback::IoError
                | SpillFallback::BudgetReached
        )
    ) {
        return;
    }
    if total_tree_bytes < budget.min_spill_bytes {
        return;
    }

    let dir = match resolve_spill_dir(budget) {
        Ok(dir) => dir,
        Err(reason) => {
            state.fallback = Some(reason);
            return;
        }
    };
    let Ok(space) = query_space(&dir) else {
        state.fallback = Some(SpillFallback::IoError);
        return;
    };
    let cap = match effective_write_cap(budget, space, state.bytes_written) {
        Ok(cap) => cap,
        Err(reason) => {
            state.fallback = Some(reason);
            return;
        }
    };

    let mut cursor = 0usize;
    let dirs_plan = plan_region(targets.dirs, &mut cursor, cap);
    let (leaves_plans, leaves_skipped) =
        plan_byte_chunks(targets.leaves, &mut cursor, cap);
    let (dict_plans, dict_skipped) =
        plan_str_chunks(targets.dict_strings, &mut cursor, cap);
    let (inline_plans, inline_skipped) =
        plan_str_chunks(targets.dir_inline_strings, &mut cursor, cap);
    let ids_plan = plan_region(targets.dict_ids, &mut cursor, cap);

    let dirs_skipped = dirs_plan.is_none()
        && !matches!(targets.dirs, Buf::Spilled(_))
        && !targets.dirs.is_empty();
    let ids_skipped = ids_plan.is_none()
        && !matches!(targets.dict_ids, Buf::Spilled(_))
        && !targets.dict_ids.is_empty();

    if dirs_skipped
        || leaves_skipped
        || dict_skipped
        || inline_skipped
        || ids_skipped
    {
        state.fallback = Some(SpillFallback::BudgetReached);
    }

    let payload_bytes = dirs_plan.as_ref().map_or(0, |p| p.byte_len)
        + leaves_plans.iter().map(|p| p.len).sum::<usize>()
        + dict_plans.iter().map(|p| p.len).sum::<usize>()
        + inline_plans.iter().map(|p| p.len).sum::<usize>()
        + ids_plan.as_ref().map_or(0, |p| p.byte_len);

    if cursor == 0
        || (dirs_plan.is_none() && payload_bytes < STAGE2_MIN_USEFUL_BYTES)
    {
        return;
    }

    let Ok(mut file) = create_scratch_file(&dir) else {
        state.fallback = Some(SpillFallback::IoError);
        return;
    };

    let mut written = 0usize;
    let write_res = (|| -> io::Result<()> {
        if let Some(plan) = &dirs_plan {
            pad_to(&mut file, &mut written, plan.offset)?;
            D::write_all_initialized(targets.dirs.as_slice(), &mut file)?;
            written += plan.byte_len;
        }
        for plan in &leaves_plans {
            pad_to(&mut file, &mut written, plan.offset)?;
            write_checked(&mut file, targets.leaves[plan.index].as_slice())?;
            written += plan.len;
        }
        for plan in &dict_plans {
            pad_to(&mut file, &mut written, plan.offset)?;
            write_checked(
                &mut file,
                targets.dict_strings[plan.index].as_str().as_bytes(),
            )?;
            written += plan.len;
        }
        for plan in &inline_plans {
            pad_to(&mut file, &mut written, plan.offset)?;
            write_checked(
                &mut file,
                targets.dir_inline_strings[plan.index].as_str().as_bytes(),
            )?;
            written += plan.len;
        }
        if let Some(plan) = &ids_plan {
            pad_to(&mut file, &mut written, plan.offset)?;
            u32::write_all_initialized(targets.dict_ids.as_slice(), &mut file)?;
            written += plan.byte_len;
        }
        Ok(())
    })();

    state.bytes_written = state.bytes_written.saturating_add(written as u64);

    if write_res.is_err() {
        drop(file);
        state.fallback = Some(SpillFallback::IoError);
        return;
    }

    let Ok(mapping) = ReadMapping::map(file, written) else {
        state.fallback = Some(SpillFallback::IoError);
        return;
    };
    let mapping = Arc::new(mapping);

    if let Some(plan) = dirs_plan {
        *targets.dirs = Buf::Spilled(Arc::new(MappedSlice::new(
            Arc::clone(&mapping),
            plan.offset,
            plan.elem_len,
        )));
    }
    for plan in leaves_plans {
        targets.leaves[plan.index] = ByteChunk::Spilled(Arc::new(
            MappedSlice::new(Arc::clone(&mapping), plan.offset, plan.len),
        ));
    }
    for plan in dict_plans {
        targets.dict_strings[plan.index] = StrChunk::Spilled(Arc::new(
            MappedStrSlice::new(Arc::clone(&mapping), plan.offset, plan.len),
        ));
    }
    for plan in inline_plans {
        targets.dir_inline_strings[plan.index] = StrChunk::Spilled(Arc::new(
            MappedStrSlice::new(Arc::clone(&mapping), plan.offset, plan.len),
        ));
    }
    if let Some(plan) = ids_plan {
        *targets.dict_ids = Buf::Spilled(Arc::new(MappedSlice::new(
            mapping,
            plan.offset,
            plan.elem_len,
        )));
    }
    release_allocator_cache();
}

#[cfg(test)]
pub(crate) mod fault {
    use std::cell::RefCell;
    use std::io;
    use std::sync::{Mutex, RwLock};

    use crate::types::SpaceInfo;

    /// Deterministic fault injection for testing full-disk and `ENOSPC`
    /// fallback paths without needing a real full partition.
    #[derive(Clone, Debug)]
    pub struct Plan {
        pub(crate) space: Option<SpaceInfo>,
        pub(crate) fail_open: bool,
        pub(crate) fail_write_after: Option<usize>,
        pub(crate) written_so_far: usize,
    }

    impl Plan {
        pub(crate) const fn space(space: SpaceInfo) -> Self {
            Self {
                space: Some(space),
                fail_open: false,
                fail_write_after: None,
                written_so_far: 0,
            }
        }

        pub(crate) const fn fail_open() -> Self {
            Self {
                space: None,
                fail_open: true,
                fail_write_after: None,
                written_so_far: 0,
            }
        }

        pub(crate) const fn fail_write_after(bytes: usize) -> Self {
            Self {
                space: None,
                fail_open: false,
                fail_write_after: Some(bytes),
                written_so_far: 0,
            }
        }
    }

    thread_local! {
        static ACTIVE: RefCell<Option<Plan>> = const { RefCell::new(None) };
    }

    static GLOBAL_LOCK: RwLock<()> = RwLock::new(());
    static GLOBAL_ACTIVE: Mutex<Option<Plan>> = Mutex::new(None);

    struct ResetLocal;

    impl Drop for ResetLocal {
        fn drop(&mut self) {
            ACTIVE.with_borrow_mut(|slot| *slot = None);
        }
    }

    struct ResetGlobal;

    impl Drop for ResetGlobal {
        fn drop(&mut self) {
            *GLOBAL_ACTIVE
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        }
    }

    /// Run `f` with a thread-local fault plan installed; clears on exit/panic.
    pub fn with<R>(plan: Plan, f: impl FnOnce() -> R) -> R {
        let _shared = GLOBAL_LOCK
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ACTIVE.with_borrow_mut(|slot| *slot = Some(plan));
        let _guard = ResetLocal;
        f()
    }

    /// Run `f` with a process-wide fault plan installed (for Rayon pools).
    pub fn with_global<R>(plan: Plan, f: impl FnOnce() -> R) -> R {
        let _exclusive = GLOBAL_LOCK
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *GLOBAL_ACTIVE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(plan);
        let _guard = ResetGlobal;
        f()
    }

    pub(super) fn space_override() -> Option<SpaceInfo> {
        if let Some(space) =
            ACTIVE.with_borrow(|slot| slot.as_ref().and_then(|p| p.space))
        {
            return Some(space);
        }
        GLOBAL_ACTIVE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .and_then(|p| p.space)
    }

    pub(super) fn should_fail_open() -> bool {
        if ACTIVE.with_borrow(|slot| slot.as_ref().is_some_and(|p| p.fail_open))
        {
            return true;
        }
        GLOBAL_ACTIVE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .is_some_and(|p| p.fail_open)
    }

    pub(super) fn check_write(len: usize) -> io::Result<()> {
        let local = ACTIVE.with_borrow_mut(|slot| {
            let plan = slot.as_mut()?;
            let limit = plan.fail_write_after?;
            if plan.written_so_far.saturating_add(len) > limit {
                return Some(Err(io::Error::new(
                    io::ErrorKind::StorageFull,
                    "injected ENOSPC",
                )));
            }
            plan.written_so_far += len;
            Some(Ok(()))
        });
        if let Some(res) = local {
            return res;
        }
        let mut guard = GLOBAL_ACTIVE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(plan) = guard.as_mut()
            && let Some(limit) = plan.fail_write_after
        {
            if plan.written_so_far.saturating_add(len) > limit {
                return Err(io::Error::new(
                    io::ErrorKind::StorageFull,
                    "injected ENOSPC",
                ));
            }
            plan.written_so_far += len;
        }
        drop(guard);
        Ok(())
    }
}
