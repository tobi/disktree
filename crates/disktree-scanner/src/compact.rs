//! Compact encodings and chunked arenas that grow without doubling copies.
//!
//! A `Vec` that grows to hundreds of megabytes doubles its capacity, holding
//! up to 50 % unused headroom and transiently needing 3× memory during a
//! `realloc` copy. Fixed-size chunks grow in 4 MiB steps with zero copies.

use std::borrow::Cow;
use std::fmt;

use rayon::prelude::*;
use rustc_hash::FxHashMap;

use crate::spill::{
    ByteChunk, ChunkSpillWriter, SpillPolicy, SpillState, StrChunk,
};

/// Maximum length of a single name stored in a compact tree.
pub const MAX_NAME_BYTES: usize = 4096;

/// Shift for 4 MiB chunks (`1 << 22` bytes).
pub const CHUNK_SHIFT: u32 = 22;
/// Four MiB per chunk: large enough that a whole-disk tree holds ~100 chunks
/// (freed in < 1 ms) and small enough that tail slack is under 4 MiB.
pub const CHUNK_SIZE: usize = 1 << CHUNK_SHIFT;
const CHUNK_MASK: u32 = (1 << CHUNK_SHIFT) - 1;
/// Top bit of a `u32` locator marks an out-of-line block in `overflow`.
const OVERFLOW_BIT: u32 = 1 << 31;
/// Maximum number of inline 4 MiB chunks addressable in 31 bits (512 × 4 MiB =
/// 2 GiB). Past that, blocks spill cleanly into `overflow` with no hard cap.
const MAX_CHUNKS: usize = 1 << (31 - CHUNK_SHIFT);

/// Exact `u64` byte count packed into 32 bits for the common cases.
///
/// Tag bits (top two bits):
/// - `00`: exact bytes (`0 .. 2^30`, up to 1 GiB)
/// - `01`: 512-byte blocks (`0 .. 2^30 * 512`, up to 512 GiB)
/// - `10`: 4096-byte blocks (`0 .. 2^30 * 4096`, up to 4 TiB)
/// - `11`: index into `overflow: Vec<u64>` (any exact `u64` up to `u64::MAX`)
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CompactBytes(u32);

impl CompactBytes {
    const TAG_SHIFT: u32 = 30;
    const PAYLOAD_MASK: u32 = (1 << Self::TAG_SHIFT) - 1;
    const EXACT: u32 = 0;
    const BLOCKS_512: u32 = 1;
    const BLOCKS_4K: u32 = 2;
    const OVERFLOW: u32 = 3;

    pub(crate) fn encode(value: u64, overflow: &mut Vec<u64>) -> Self {
        if let Some(inline) = Self::try_inline(value) {
            return inline;
        }
        let index = u32::try_from(overflow.len())
            .ok()
            .filter(|i| *i <= Self::PAYLOAD_MASK)
            .expect("fewer than one billion overflow byte values");
        overflow.push(value);
        Self((Self::OVERFLOW << Self::TAG_SHIFT) | index)
    }

    /// Encode `value`, reusing `previous`'s overflow slot in place when it
    /// already had one so repeated aggregation passes do not leak slots.
    pub(crate) fn replace(
        previous: Self,
        value: u64,
        overflow: &mut Vec<u64>,
    ) -> Self {
        if let Some(inline) = Self::try_inline(value) {
            return inline;
        }
        if previous.tag() == Self::OVERFLOW {
            overflow[previous.payload() as usize] = value;
            return previous;
        }
        Self::encode(value, overflow)
    }

    pub(crate) const fn try_inline(value: u64) -> Option<Self> {
        let limit = Self::PAYLOAD_MASK as u64;
        if value <= limit {
            return Some(Self((Self::EXACT << Self::TAG_SHIFT) | value as u32));
        }
        if value.trailing_zeros() >= 12 {
            let blocks = value >> 12;
            if blocks <= limit {
                return Some(Self(
                    (Self::BLOCKS_4K << Self::TAG_SHIFT) | blocks as u32,
                ));
            }
        }
        if value.trailing_zeros() >= 9 {
            let blocks = value >> 9;
            if blocks <= limit {
                return Some(Self(
                    (Self::BLOCKS_512 << Self::TAG_SHIFT) | blocks as u32,
                ));
            }
        }
        None
    }

    #[inline]
    pub(crate) fn decode(self, overflow: &[u64]) -> u64 {
        let payload = u64::from(self.payload());
        match self.tag() {
            Self::EXACT => payload,
            Self::BLOCKS_512 => payload << 9,
            Self::BLOCKS_4K => payload << 12,
            _ => overflow[payload as usize],
        }
    }

    #[inline]
    pub(crate) const fn is_valid(self, overflow_len: usize) -> bool {
        self.tag() != Self::OVERFLOW || (self.payload() as usize) < overflow_len
    }

    const fn tag(self) -> u32 {
        self.0 >> Self::TAG_SHIFT
    }

    const fn payload(self) -> u32 {
        self.0 & Self::PAYLOAD_MASK
    }
}

/// Exact Unix seconds packed into 32 bits for 1970..2106, with an overflow map
/// for negative or post-2106 timestamps.
///
/// - `0`: unknown (`0`)
/// - `1..=u32::MAX - 1`: exact Unix timestamp `1..=4_294_967_294`
/// - `u32::MAX`: sentinel for an entry in `overflow_times` (keyed by dir idx)
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CompactTime(u32);

impl CompactTime {
    pub(crate) const ZERO: Self = Self(0);
    pub(crate) const OVERFLOW: u32 = u32::MAX;

    pub(crate) fn try_inline(secs: i64) -> Option<Self> {
        if secs == 0 {
            Some(Self::ZERO)
        } else if secs > 0 && secs < i64::from(Self::OVERFLOW) {
            Some(Self(secs as u32))
        } else {
            None
        }
    }

    pub(crate) const fn is_overflow(self) -> bool {
        self.0 == Self::OVERFLOW
    }

    pub(crate) const fn raw(self) -> u32 {
        self.0
    }

    pub(crate) const fn from_raw(raw: u32) -> Self {
        Self(raw)
    }
}

/// Write `value` as unsigned LEB128 into `out`.
#[inline]
pub fn put_varint_u64(mut value: u64, out: &mut Vec<u8>) {
    loop {
        let byte = (value & 0x7F) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

/// Read unsigned LEB128 from `bytes` starting at `*pos`.
#[inline]
pub fn get_varint_u64(bytes: &[u8], pos: &mut usize) -> u64 {
    let mut value = 0_u64;
    let mut shift = 0_u32;
    loop {
        let byte = bytes[*pos];
        *pos += 1;
        value |= u64::from(byte & 0x7F) << shift;
        if byte & 0x80 == 0 {
            return value;
        }
        shift += 7;
    }
}

/// Read unsigned LEB128 `u32` from `bytes` starting at `*pos`.
#[inline]
pub fn get_varint_u32(bytes: &[u8], pos: &mut usize) -> u32 {
    let mut value = 0_u32;
    let mut shift = 0_u32;
    loop {
        let byte = bytes[*pos];
        *pos += 1;
        value |= u32::from(byte & 0x7F) << shift;
        if byte & 0x80 == 0 {
            return value;
        }
        shift += 7;
    }
}

/// Encode signed `i64` as zigzag `u64` (`0 -> 0, -1 -> 1, 1 -> 2, ...`).
#[inline]
pub const fn zigzag_i64(value: i64) -> u64 {
    ((value << 1) ^ (value >> 63)).cast_unsigned()
}

/// Decode zigzag `u64` back to `i64`.
#[inline]
pub const fn unzigzag_i64(value: u64) -> i64 {
    ((value >> 1).cast_signed()) ^ -((value & 1).cast_signed())
}

/// A locator into [`ChunkedBytes`].
///
/// Zero is valid only when paired with a non-zero leaf count; empty blocks do
/// not allocate.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct BlockLoc(pub(crate) u32);

impl BlockLoc {
    pub(crate) const EMPTY: Self = Self(0);

    const fn inline(chunk: usize, offset: usize) -> Self {
        Self(((chunk as u32) << CHUNK_SHIFT) | (offset as u32))
    }

    const fn overflow(index: usize) -> Self {
        Self(OVERFLOW_BIT | (index as u32))
    }

    const fn is_overflow(self) -> bool {
        self.0 & OVERFLOW_BIT != 0
    }

    const fn chunk(self) -> usize {
        (self.0 >> CHUNK_SHIFT) as usize
    }

    const fn offset(self) -> usize {
        (self.0 & CHUNK_MASK) as usize
    }

    const fn overflow_index(self) -> usize {
        (self.0 & !OVERFLOW_BIT) as usize
    }
}

#[inline]
const fn encode_len_varint(mut value: u32) -> ([u8; 5], usize) {
    let mut out = [0_u8; 5];
    let mut i = 0;
    loop {
        let byte = (value & 0x7F) as u8;
        value >>= 7;
        if value == 0 {
            out[i] = byte;
            return (out, i + 1);
        }
        out[i] = byte | 0x80;
        i += 1;
    }
}

/// Append-only arena of variable-sized contiguous byte blocks, backed by fixed
/// 4 MiB chunks so growth never reallocates or copies earlier blocks.
#[derive(Default)]
pub struct ChunkedBytes {
    chunks: Vec<ByteChunk>,
    overflow: Vec<Box<[u8]>>,
    /// Original slot capacity for inline blocks replaced in place with a
    /// shorter payload, so repeated metric toggles stay O(1) in arena memory.
    slot_cap: FxHashMap<BlockLoc, u32>,
    /// Active Stage 1 spill writer while building under `SpillPolicy::Bounded`.
    writer: Option<Box<ChunkSpillWriter>>,
}

impl fmt::Debug for ChunkedBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChunkedBytes")
            .field("chunks", &self.chunks.len())
            .field("overflow", &self.overflow.len())
            .field("has_writer", &self.writer.is_some())
            .finish_non_exhaustive()
    }
}

impl Clone for ChunkedBytes {
    fn clone(&self) -> Self {
        let (chunks, overflow) = rayon::join(
            || self.chunks.par_iter().cloned().collect(),
            || self.overflow.par_iter().cloned().collect(),
        );
        Self {
            chunks,
            overflow,
            slot_cap: self.slot_cap.clone(),
            writer: None,
        }
    }
}

impl ChunkedBytes {
    pub(crate) fn for_policy(policy: &SpillPolicy) -> Self {
        let writer = match policy {
            SpillPolicy::Off => None,
            SpillPolicy::Bounded(budget) => {
                Some(Box::new(ChunkSpillWriter::new(budget.clone())))
            }
        };
        Self {
            chunks: Vec::new(),
            overflow: Vec::new(),
            slot_cap: FxHashMap::default(),
            writer,
        }
    }

    pub(crate) fn from_parts(
        chunks: Vec<ByteChunk>,
        overflow: Vec<Box<[u8]>>,
    ) -> Self {
        Self {
            chunks,
            overflow,
            slot_cap: FxHashMap::default(),
            writer: None,
        }
    }

    pub(crate) fn chunks(&self) -> &[ByteChunk] {
        &self.chunks
    }

    pub(crate) fn overflow(&self) -> &[Box<[u8]>] {
        &self.overflow
    }

    /// Store `block` as one contiguous slice and return its locator.
    pub(crate) fn push(&mut self, block: &[u8]) -> BlockLoc {
        let len = u32::try_from(block.len()).expect("block fits in u32");
        let (hdr, hdr_len) = encode_len_varint(len);
        let total = hdr_len.saturating_add(block.len());
        if total > CHUNK_SIZE {
            return self.push_overflow(block);
        }
        let need_new = match self.chunks.last() {
            Some(ByteChunk::Ram(chunk)) => chunk.len() + total > CHUNK_SIZE,
            None | Some(ByteChunk::Staged { .. } | ByteChunk::Spilled(_)) => {
                true
            }
        };
        if need_new {
            if self.chunks.len() >= MAX_CHUNKS {
                return self.push_overflow(block);
            }
            let completed = self.chunks.len();
            if completed > 0
                && let Some(writer) = &mut self.writer
            {
                writer.maybe_spill(&mut self.chunks, completed);
            }
            let initial = if self.chunks.is_empty() {
                total.next_power_of_two().clamp(1024, CHUNK_SIZE)
            } else {
                CHUNK_SIZE
            };
            self.chunks
                .push(ByteChunk::Ram(Vec::with_capacity(initial)));
        }
        let chunk_idx = self.chunks.len() - 1;
        let ByteChunk::Ram(chunk) = &mut self.chunks[chunk_idx] else {
            unreachable!("active tail chunk is always in RAM");
        };
        if chunk.len() + total > chunk.capacity() {
            let next =
                (chunk.len() + total).next_power_of_two().min(CHUNK_SIZE);
            chunk.reserve_exact(next - chunk.len());
        }
        let offset = chunk.len();
        chunk.extend_from_slice(&hdr[..hdr_len]);
        chunk.extend_from_slice(block);
        BlockLoc::inline(chunk_idx, offset)
    }

    fn push_overflow(&mut self, block: &[u8]) -> BlockLoc {
        let index = self.overflow.len();
        assert!(index < (OVERFLOW_BIT as usize), "too many overflow blocks");
        self.overflow.push(block.to_vec().into_boxed_slice());
        BlockLoc::overflow(index)
    }

    /// Validate that `loc` addresses a complete varint-framed block inside this
    /// buffer without panicking. Returns the payload byte slice if valid.
    pub(crate) fn validate_loc(&self, loc: BlockLoc) -> Option<&[u8]> {
        if loc.is_overflow() {
            return self.overflow.get(loc.overflow_index()).map(Box::as_ref);
        }
        let chunk = self.chunks.get(loc.chunk())?.as_slice();
        let mut pos = loc.offset();
        if pos >= chunk.len() {
            return None;
        }
        let mut len = 0_u32;
        let mut shift = 0_u32;
        loop {
            let byte = *chunk.get(pos)?;
            pos += 1;
            if shift >= 32 {
                return None;
            }
            len |= u32::from(byte & 0x7F) << shift;
            if byte & 0x80 == 0 {
                break;
            }
            shift += 7;
        }
        let end = pos.checked_add(len as usize)?;
        chunk.get(pos..end)
    }

    /// The contiguous bytes of the block at `loc`.
    #[inline]
    pub(crate) fn get(&self, loc: BlockLoc) -> &[u8] {
        if loc.is_overflow() {
            return &self.overflow[loc.overflow_index()];
        }
        let chunk = self.chunks[loc.chunk()].as_slice();
        let mut pos = loc.offset();
        let len = get_varint_u32(chunk, &mut pos) as usize;
        &chunk[pos..pos + len]
    }

    /// Like [`Self::get`], but also reads blocks whose chunk has already been
    /// staged to the Stage 1 scratch file while building is still active.
    pub(crate) fn get_maybe_staged(&mut self, loc: BlockLoc) -> Cow<'_, [u8]> {
        if loc.is_overflow() {
            return Cow::Borrowed(&self.overflow[loc.overflow_index()]);
        }
        match &self.chunks[loc.chunk()] {
            ByteChunk::Ram(_) | ByteChunk::Spilled(_) => {
                Cow::Borrowed(self.get(loc))
            }
            &ByteChunk::Staged { offset, len } => {
                let writer = self
                    .writer
                    .as_mut()
                    .expect("staged chunk requires active Stage 1 writer");
                let block = writer
                    .read_staged_block(offset, len, loc.offset())
                    .expect("failed to read back committed Stage 1 leaf block");
                Cow::Owned(block)
            }
        }
    }

    /// Replace the block at `loc` with `replacement`: in place when it fits in
    /// the existing slot (and the chunk is in RAM), otherwise as a new block.
    pub(crate) fn replace(
        &mut self,
        loc: BlockLoc,
        replacement: &[u8],
    ) -> BlockLoc {
        if loc.is_overflow() {
            self.overflow[loc.overflow_index()] =
                replacement.to_vec().into_boxed_slice();
            return loc;
        }
        if let ByteChunk::Ram(chunk) = &mut self.chunks[loc.chunk()] {
            let offset = loc.offset();
            let mut pos = offset;
            let old_len = get_varint_u32(chunk, &mut pos) as usize;
            let old_slot = (pos - offset) + old_len;
            let cap = self
                .slot_cap
                .get(&loc)
                .copied()
                .map_or(old_slot, |c| c as usize);
            let new_len =
                u32::try_from(replacement.len()).expect("block fits in u32");
            let (hdr, hdr_len) = encode_len_varint(new_len);
            let needed = hdr_len + replacement.len();
            if needed <= cap {
                chunk[offset..offset + hdr_len]
                    .copy_from_slice(&hdr[..hdr_len]);
                chunk[offset + hdr_len..offset + needed]
                    .copy_from_slice(replacement);
                if needed < cap {
                    self.slot_cap.insert(
                        loc,
                        u32::try_from(cap).expect("slot cap fits"),
                    );
                } else {
                    self.slot_cap.remove(&loc);
                }
                return loc;
            }
        }
        self.slot_cap.remove(&loc);
        self.push(replacement)
    }

    /// Seal Stage 1 spilling at the end of building.
    pub(crate) fn finish_stage1(&mut self, state: &mut SpillState) {
        if let Some(writer) = self.writer.take() {
            writer.finish(&mut self.chunks, state);
        }
    }

    /// Shrink the active tail chunk if a small tree grew past its actual use.
    pub(crate) fn seal(&mut self) {
        if let Some(ByteChunk::Ram(last)) = self.chunks.last_mut()
            && last.capacity() - last.len() > 64 * 1024
        {
            last.shrink_to_fit();
        }
    }

    pub(crate) fn chunks_mut(&mut self) -> &mut [ByteChunk] {
        &mut self.chunks
    }

    pub(crate) fn spilled_bytes(&self) -> u64 {
        self.chunks.iter().map(ByteChunk::spilled_bytes).sum()
    }

    pub(crate) fn bytes(&self) -> (usize, usize) {
        let chunk_used: usize = self.chunks.iter().map(ByteChunk::len).sum();
        let chunk_cap: usize =
            self.chunks.iter().map(ByteChunk::capacity).sum();
        let over_used: usize = self.overflow.iter().map(|b| b.len()).sum();
        let slot_used = self.slot_cap.len() * size_of::<(BlockLoc, u32)>();
        let slot_cap =
            self.slot_cap.capacity() * (size_of::<(BlockLoc, u32)>() + 1);
        let meta = self.chunks.capacity() * size_of::<ByteChunk>()
            + self.overflow.capacity() * size_of::<Box<[u8]>>()
            + slot_cap;
        (
            chunk_used + over_used + slot_used,
            chunk_cap + over_used + meta,
        )
    }
}

/// Append-only arena of UTF-8 strings backed by fixed 4 MiB chunks.
///
/// Every stored string is preceded by its length as a `char` (`MAX_NAME_BYTES`
/// is well below the UTF-16 surrogate range), so lookups return `&str` in O(1)
/// without UTF-8 validation or `unsafe`.
#[derive(Default)]
pub struct ChunkedStrings {
    chunks: Vec<StrChunk>,
    overflow: Vec<Box<str>>,
}

impl fmt::Debug for ChunkedStrings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChunkedStrings")
            .field("chunks", &self.chunks.len())
            .field("overflow", &self.overflow.len())
            .finish_non_exhaustive()
    }
}

impl Clone for ChunkedStrings {
    fn clone(&self) -> Self {
        let (chunks, overflow) = rayon::join(
            || self.chunks.par_iter().cloned().collect(),
            || self.overflow.par_iter().cloned().collect(),
        );
        Self { chunks, overflow }
    }
}

impl ChunkedStrings {
    pub(crate) const fn from_parts(
        chunks: Vec<StrChunk>,
        overflow: Vec<Box<str>>,
    ) -> Self {
        Self { chunks, overflow }
    }

    pub(crate) fn chunks(&self) -> &[StrChunk] {
        &self.chunks
    }

    pub(crate) fn overflow(&self) -> &[Box<str>] {
        &self.overflow
    }

    /// Whether pushing `text` will fit into the inline chunk pool (without
    /// setting `OVERFLOW_BIT`).
    pub(crate) fn can_push_inline(&self, text: &str) -> bool {
        if text.len() > MAX_NAME_BYTES {
            return false;
        }
        let Ok(len_u32) = u32::try_from(text.len()) else {
            return false;
        };
        let Some(prefix) = char::from_u32(len_u32) else {
            return false;
        };
        let total = prefix.len_utf8() + text.len();
        if total > CHUNK_SIZE {
            return false;
        }
        let need_new = match self.chunks.last() {
            Some(StrChunk::Ram(chunk)) => chunk.len() + total > CHUNK_SIZE,
            None | Some(StrChunk::Spilled(_)) => true,
        };
        !need_new || self.chunks.len() < MAX_CHUNKS
    }

    /// Validate that `loc` addresses a valid length-prefixed UTF-8 slice in
    /// this string store.
    pub(crate) fn validate_loc(&self, loc: u32) -> Option<&str> {
        if loc & OVERFLOW_BIT != 0 {
            return self
                .overflow
                .get((loc & !OVERFLOW_BIT) as usize)
                .map(Box::as_ref);
        }
        let chunk = self.chunks.get((loc >> CHUNK_SHIFT) as usize)?.as_str();
        let offset = (loc & CHUNK_MASK) as usize;
        let rest = chunk.get(offset..)?;
        let prefix = rest.chars().next()?;
        let len = prefix as usize;
        let start = prefix.len_utf8();
        let end = start.checked_add(len)?;
        rest.get(start..end)
    }

    pub(crate) fn push(&mut self, text: &str) -> u32 {
        assert!(
            text.len() <= MAX_NAME_BYTES,
            "a name of {} bytes exceeds limit {MAX_NAME_BYTES}",
            text.len()
        );
        let prefix = char::from_u32(
            u32::try_from(text.len()).expect("name length fits in u32"),
        )
        .expect("name length below surrogates");
        let total = prefix.len_utf8() + text.len();
        if total > CHUNK_SIZE {
            return self.push_overflow(text);
        }
        let need_new = match self.chunks.last() {
            Some(StrChunk::Ram(chunk)) => chunk.len() + total > CHUNK_SIZE,
            None | Some(StrChunk::Spilled(_)) => true,
        };
        if need_new {
            if self.chunks.len() >= MAX_CHUNKS {
                return self.push_overflow(text);
            }
            let initial = if self.chunks.is_empty() {
                total.next_power_of_two().clamp(1024, CHUNK_SIZE)
            } else {
                CHUNK_SIZE
            };
            self.chunks
                .push(StrChunk::Ram(String::with_capacity(initial)));
        }
        let chunk_idx = self.chunks.len() - 1;
        let StrChunk::Ram(chunk) = &mut self.chunks[chunk_idx] else {
            unreachable!("active tail chunk is always in RAM");
        };
        if chunk.len() + total > chunk.capacity() {
            let next =
                (chunk.len() + total).next_power_of_two().min(CHUNK_SIZE);
            chunk.reserve_exact(next - chunk.len());
        }
        let offset = chunk.len();
        chunk.push(prefix);
        chunk.push_str(text);
        ((chunk_idx as u32) << CHUNK_SHIFT) | (offset as u32)
    }

    fn push_overflow(&mut self, text: &str) -> u32 {
        let index = self.overflow.len();
        assert!(index < (OVERFLOW_BIT as usize), "too many overflow strings");
        self.overflow.push(text.into());
        OVERFLOW_BIT | (index as u32)
    }

    #[inline]
    pub(crate) fn get(&self, loc: u32) -> &str {
        if loc & OVERFLOW_BIT != 0 {
            return &self.overflow[(loc & !OVERFLOW_BIT) as usize];
        }
        let chunk = self.chunks[(loc >> CHUNK_SHIFT) as usize].as_str();
        let rest = &chunk[(loc & CHUNK_MASK) as usize..];
        let mut chars = rest.chars();
        let len = chars.next().map_or(0, |c| c as usize);
        let start = rest.len() - chars.as_str().len();
        &rest[start..start + len]
    }

    pub(crate) fn seal(&mut self) {
        if let Some(StrChunk::Ram(last)) = self.chunks.last_mut()
            && last.capacity() - last.len() > 64 * 1024
        {
            last.shrink_to_fit();
        }
    }

    pub(crate) fn chunks_mut(&mut self) -> &mut [StrChunk] {
        &mut self.chunks
    }

    pub(crate) fn spilled_bytes(&self) -> u64 {
        self.chunks.iter().map(StrChunk::spilled_bytes).sum()
    }

    pub(crate) fn bytes(&self) -> (usize, usize) {
        let chunk_used: usize = self.chunks.iter().map(StrChunk::len).sum();
        let chunk_cap: usize = self.chunks.iter().map(StrChunk::capacity).sum();
        let over_used: usize = self.overflow.iter().map(|s| s.len()).sum();
        let meta = self.chunks.capacity() * size_of::<StrChunk>()
            + self.overflow.capacity() * size_of::<Box<str>>();
        (chunk_used + over_used, chunk_cap + over_used + meta)
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 256,
            failure_persistence: None,
            ..ProptestConfig::default()
        })]

        #[test]
        fn compact_bytes_round_trips_every_u64(
            values in prop::collection::vec(
                prop_oneof![
                    any::<u64>(),
                    (0_u64..1_000_000).prop_map(|n| n * 4096),
                    (0_u64..1_000_000).prop_map(|n| n * 512),
                    0_u64..100_000,
                ],
                1..64,
            )
        ) {
            let mut overflow = Vec::new();
            let encoded: Vec<_> = values
                .iter()
                .map(|&v| CompactBytes::encode(v, &mut overflow))
                .collect();
            for (c, &expected) in encoded.iter().zip(&values) {
                prop_assert_eq!(c.decode(&overflow), expected);
            }
        }

        #[test]
        fn varint_and_zigzag_round_trip(value in any::<u64>(), signed in any::<i64>()) {
            let mut buf = Vec::new();
            put_varint_u64(value, &mut buf);
            let mut pos = 0;
            prop_assert_eq!(get_varint_u64(&buf, &mut pos), value);
            prop_assert_eq!(pos, buf.len());
            prop_assert_eq!(unzigzag_i64(zigzag_i64(signed)), signed);
        }
    }

    #[test]
    fn chunked_bytes_and_strings_round_trip_and_replace() {
        let mut bytes = ChunkedBytes::default();
        let a = bytes.push(b"hello world");
        let b = bytes.push(b"second");
        assert_eq!(bytes.get(a), b"hello world");
        assert_eq!(bytes.get(b), b"second");
        let a2 = bytes.replace(a, b"short");
        assert_eq!(a2, a);
        assert_eq!(bytes.get(a2), b"short");
        // Re-expanding within original capacity stays in place!
        let a2b = bytes.replace(a2, b"hello world");
        assert_eq!(a2b, a);
        assert_eq!(bytes.get(a2b), b"hello world");
        // Larger replacement allocates a new slot without disturbing `b`.
        let a3 = bytes.replace(a2b, b"much longer replacement");
        assert_ne!(a3, a2b);
        assert_eq!(bytes.get(a3), b"much longer replacement");
        assert_eq!(bytes.get(b), b"second");

        let mut strings = ChunkedStrings::default();
        let s1 = strings.push("");
        let s2 = strings.push("hello \u{1F980}");
        let long = "\u{00E9}".repeat(500);
        let s3 = strings.push(&long);
        assert_eq!(strings.get(s1), "");
        assert_eq!(strings.get(s2), "hello \u{1F980}");
        assert_eq!(strings.get(s3), long);
    }
}
