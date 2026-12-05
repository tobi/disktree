//! Variable-width packed encoding for a directory's direct leaves.
//!
//! Roughly 85 % of entries on a real disk are leaves, and most are ordinary
//! files whose allocated size is a small multiple of 4 KiB, whose apparent
//! size sits within 4 KiB of allocated size, and whose timestamp matches their
//! directory or preceding sibling. Packing each directory's direct leaves into
//! a contiguous byte block shrinks a typical leaf from ~90 bytes (64-byte
//! `ArenaNode` + 4-byte `last_child` + 22-byte name) to 5–16 bytes while
//! staying 100 % lossless for every `(allocated_bytes, apparent_bytes)`,
//! timestamp, flag combination, and UTF-8 name.

use crate::compact::{
    MAX_NAME_BYTES, get_varint_u64, put_varint_u64, unzigzag_i64, zigzag_i64,
};
use crate::names::{LeafName, NameDict};
use crate::tree::NodeFlags;
use crate::types::NodeKind;

/// Block header flag bits (byte 0 of every non-empty leaf block).
pub const BLOCK_HAS_BASE_MOD: u8 = 1 << 0;
pub const BLOCK_HAS_HIDDEN: u8 = 1 << 1;
pub const BLOCK_HAS_HARDLINKS: u8 = 1 << 2;
pub const BLOCK_SORTED_ALLOC: u8 = 1 << 3;
pub const BLOCK_SORTED_APPARENT: u8 = 1 << 4;
pub const BLOCK_SORTED_FILES: u8 = 1 << 5;

/// Stride of the trailing skip-offset table appended to blocks with more than
/// `SKIP_STRIDE` leaves. Keeping checkpoints out of smaller blocks adds zero
/// bytes to ~99.8 % of directories while bounding random leaf lookup to at
/// most `SKIP_STRIDE` sequential decodes even in million-file directories.
pub const SKIP_STRIDE: u32 = 256;

// Per-leaf tag byte layout:
// - bits 0..2: allocated_bytes encoding
// - bits 2..4: modified encoding
// - bits 4..6: name encoding
// - bit 6:     apparent_bytes differs from allocated_bytes
// - bit 7:     rare flags byte follows (non-File kind or any flag set)
const SIZE_MASK: u8 = 0x03;
const SIZE_ZERO: u8 = 0;
const SIZE_4K_ONE: u8 = 1;
const SIZE_4K_U8: u8 = 2;
const SIZE_VARINT: u8 = 3;

const MOD_SHIFT: u32 = 2;
const MOD_MASK: u8 = 0x03 << MOD_SHIFT;
const MOD_SAME: u8 = 0 << MOD_SHIFT;
const MOD_I8: u8 = 1 << MOD_SHIFT;
const MOD_I16: u8 = 2 << MOD_SHIFT;
const MOD_FULL: u8 = 3 << MOD_SHIFT;

const NAME_SHIFT: u32 = 4;
const NAME_MASK: u8 = 0x03 << NAME_SHIFT;
const NAME_DICT_U16: u8 = 0 << NAME_SHIFT;
const NAME_DICT_U24: u8 = 1 << NAME_SHIFT;
const NAME_INLINE: u8 = 2 << NAME_SHIFT;
const NAME_DICT_U32: u8 = 3 << NAME_SHIFT;

const APPARENT_DIFF_BIT: u8 = 1 << 6;
const RARE_BIT: u8 = 1 << 7;

// Extended flags byte (present only when `RARE_BIT` is set):
// - bits 0..2: NodeKind
// - bit 2:     READ_ERROR
// - bit 3:     MOUNT_BOUNDARY
// - bit 4:     LOSSY_NAME
// - bit 5:     HIDDEN
// - bit 6:     HAS_HARDLINK
const EXT_KIND_MASK: u8 = 0x03;
const EXT_READ_ERROR: u8 = 1 << 2;
const EXT_MOUNT_BOUNDARY: u8 = 1 << 3;
const EXT_LOSSY_NAME: u8 = 1 << 4;
const EXT_HIDDEN: u8 = 1 << 5;
const EXT_HAS_HARDLINK: u8 = 1 << 6;

/// Sentinel zigzag value (`zigzag_i64(i64::MIN)`) marking a full `u64`
/// apparent byte count when `apparent - allocated` does not fit in `i64`
/// (excluding `i64::MIN`).
const APPARENT_OVERFLOW_SENTINEL: u64 = u64::MAX;

/// Inline name encoding: raw UTF-8 slice or interned dictionary ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EncodedName<'a> {
    Dict(u32),
    Inline(&'a str),
}

impl<'a> EncodedName<'a> {
    #[inline]
    pub(crate) fn as_str(self, dict: &'a NameDict) -> &'a str {
        match self {
            Self::Dict(id) => dict.get_dict(id),
            Self::Inline(text) => text,
        }
    }

    #[inline]
    pub(crate) const fn from_interned(
        interned: LeafName,
        raw: &'a str,
    ) -> Self {
        match interned {
            LeafName::Dict(id) => Self::Dict(id),
            LeafName::Inline => Self::Inline(raw),
        }
    }
}

/// One leaf entry ready to be encoded into a block, or decoded back out of one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LeafRecord<'a> {
    pub(crate) name: EncodedName<'a>,
    pub(crate) allocated_bytes: u64,
    pub(crate) apparent_bytes: u64,
    pub(crate) modified: i64,
    pub(crate) flags: NodeFlags,
}

impl LeafRecord<'_> {
    #[inline]
    pub(crate) const fn kind(&self) -> NodeKind {
        self.flags.kind()
    }

    #[inline]
    pub(crate) const fn hidden(&self) -> bool {
        self.flags.has(NodeFlags::HIDDEN)
    }

    #[inline]
    pub(crate) const fn has_hardlink(&self) -> bool {
        self.flags.has(NodeFlags::HAS_HARDLINK)
    }
}

/// What a directory's leaf block header summarizes in O(1) without decoding.
#[derive(Clone, Copy, Debug)]
pub struct BlockHeader {
    pub(crate) flags: u8,
    pub(crate) base_mod: u32,
    pub(crate) data_start: usize,
}

impl BlockHeader {
    #[inline]
    pub(crate) fn parse(block: &[u8]) -> Self {
        let flags = block[0];
        if flags & BLOCK_HAS_BASE_MOD != 0 {
            let base_mod = u32::from_le_bytes(
                block[1..5].try_into().expect("base_mod bytes"),
            );
            Self {
                flags,
                base_mod,
                data_start: 5,
            }
        } else {
            Self {
                flags,
                base_mod: 0,
                data_start: 1,
            }
        }
    }
}

/// Encode `leaves` into `out` (appended after clearing `out`).
pub fn encode_block(
    leaves: &[LeafRecord<'_>],
    sorted_flags: u8,
    out: &mut Vec<u8>,
) {
    encode_block_iter(leaves.iter().copied(), sorted_flags, out);
}

/// Streaming encoder for a directory's direct leaves.
pub fn encode_block_iter<'a, I>(leaves: I, sorted_flags: u8, out: &mut Vec<u8>)
where
    I: ExactSizeIterator<Item = LeafRecord<'a>> + Clone,
{
    out.clear();
    let count = leaves.len();
    if count == 0 {
        return;
    }

    let base_mod = leaves
        .clone()
        .find_map(|leaf| {
            let m = leaf.modified;
            (m > 0 && m < i64::from(u32::MAX)).then_some(m as u32)
        })
        .unwrap_or(0);

    let mut flags = sorted_flags
        & (BLOCK_SORTED_ALLOC | BLOCK_SORTED_APPARENT | BLOCK_SORTED_FILES);
    if base_mod != 0 {
        flags |= BLOCK_HAS_BASE_MOD;
    }

    out.push(0);
    if base_mod != 0 {
        out.extend_from_slice(&base_mod.to_le_bytes());
    }

    let with_skip = count > SKIP_STRIDE as usize;
    let mut checkpoints: Vec<u32> = if with_skip {
        Vec::with_capacity((count - 1) / SKIP_STRIDE as usize)
    } else {
        Vec::new()
    };

    let mut prev_mod = i64::from(base_mod);

    for (leaf_i, leaf) in leaves.enumerate() {
        if with_skip && leaf_i > 0 && (leaf_i & (SKIP_STRIDE as usize - 1)) == 0
        {
            checkpoints.push(
                u32::try_from(out.len()).expect("leaf block fits in u32"),
            );
            prev_mod = i64::from(base_mod);
        }

        let mut tag = 0_u8;

        // 1. Allocated bytes mode.
        let alloc = leaf.allocated_bytes;
        if alloc == 0 {
            tag |= SIZE_ZERO;
        } else if alloc == 4096 {
            tag |= SIZE_4K_ONE;
        } else if alloc.trailing_zeros() >= 12
            && u8::try_from(alloc >> 12).is_ok()
        {
            tag |= SIZE_4K_U8;
        } else {
            tag |= SIZE_VARINT;
        }

        // 2. Modified timestamp mode.
        let modified = leaf.modified;
        let mod_mode =
            if modified == prev_mod && (modified != 0 || base_mod == 0) {
                MOD_SAME
            } else if modified != 0 {
                let delta = modified.saturating_sub(prev_mod);
                if modified.checked_sub(prev_mod) == Some(delta)
                    && i8::try_from(delta).is_ok()
                {
                    MOD_I8
                } else if modified.checked_sub(prev_mod) == Some(delta)
                    && i16::try_from(delta).is_ok()
                {
                    MOD_I16
                } else {
                    MOD_FULL
                }
            } else {
                MOD_FULL
            };
        tag |= mod_mode;

        // 3. Name mode.
        match leaf.name {
            EncodedName::Dict(id) if u16::try_from(id).is_ok() => {
                tag |= NAME_DICT_U16;
            }
            EncodedName::Dict(id) if id < (1 << 24) => {
                tag |= NAME_DICT_U24;
            }
            EncodedName::Dict(_) => {
                tag |= NAME_DICT_U32;
            }
            EncodedName::Inline(text) => {
                assert!(
                    text.len() <= MAX_NAME_BYTES,
                    "a name of {} bytes exceeds limit {MAX_NAME_BYTES}",
                    text.len()
                );
                tag |= NAME_INLINE;
            }
        }

        // 4. Apparent bytes delta flag.
        let apparent_differs = leaf.apparent_bytes != alloc;
        if apparent_differs {
            tag |= APPARENT_DIFF_BIT;
        }

        // 5. Rare flags (non-File kind or any persistent flag set).
        let kind = leaf.flags.kind();
        let read_error = leaf.flags.has(NodeFlags::READ_ERROR);
        let mount_boundary = leaf.flags.has(NodeFlags::MOUNT_BOUNDARY);
        let lossy_name = leaf.flags.has(NodeFlags::LOSSY_NAME);
        let hidden = leaf.flags.has(NodeFlags::HIDDEN);
        let has_hardlink = leaf.flags.has(NodeFlags::HAS_HARDLINK);
        if hidden {
            flags |= BLOCK_HAS_HIDDEN;
        }
        if has_hardlink {
            flags |= BLOCK_HAS_HARDLINKS;
        }
        let rare = kind != NodeKind::File
            || read_error
            || mount_boundary
            || lossy_name
            || hidden
            || has_hardlink;
        if rare {
            tag |= RARE_BIT;
        }

        out.push(tag);

        // Emit allocated bytes payload.
        match tag & SIZE_MASK {
            SIZE_ZERO | SIZE_4K_ONE => {}
            SIZE_4K_U8 => out.push((alloc >> 12) as u8),
            _ => put_varint_u64(alloc, out),
        }

        // Emit apparent bytes delta payload when different.
        if apparent_differs {
            let delta = i128::from(leaf.apparent_bytes) - i128::from(alloc);
            if delta > i128::from(i64::MIN) && delta <= i128::from(i64::MAX) {
                put_varint_u64(zigzag_i64(delta as i64), out);
            } else {
                put_varint_u64(APPARENT_OVERFLOW_SENTINEL, out);
                put_varint_u64(leaf.apparent_bytes, out);
            }
        }

        // Emit modified payload.
        match mod_mode {
            MOD_SAME => {}
            MOD_I8 => out.push(((modified - prev_mod) as i8) as u8),
            MOD_I16 => {
                out.extend_from_slice(
                    &((modified - prev_mod) as i16).to_le_bytes(),
                );
            }
            _ => {
                if modified == 0 {
                    out.extend_from_slice(&0_u32.to_le_bytes());
                } else if modified > 0 && modified < i64::from(u32::MAX) {
                    out.extend_from_slice(&(modified as u32).to_le_bytes());
                } else {
                    out.extend_from_slice(&u32::MAX.to_le_bytes());
                    out.extend_from_slice(&modified.to_le_bytes());
                }
            }
        }
        if modified != 0 {
            prev_mod = modified;
        }

        // Emit name payload.
        match leaf.name {
            EncodedName::Dict(id) if u16::try_from(id).is_ok() => {
                out.extend_from_slice(&(id as u16).to_le_bytes());
            }
            EncodedName::Dict(id) if id < (1 << 24) => {
                let b = id.to_le_bytes();
                out.extend_from_slice(&b[..3]);
            }
            EncodedName::Dict(id) => {
                out.extend_from_slice(&id.to_le_bytes());
            }
            EncodedName::Inline(text) => {
                let len = text.len();
                if len < 255 {
                    out.push(len as u8);
                } else {
                    out.push(255);
                    out.extend_from_slice(&(len as u16).to_le_bytes());
                }
                out.extend_from_slice(text.as_bytes());
            }
        }

        // Emit rare flags payload.
        if rare {
            let mut ext = (kind.to_bits() as u8) & EXT_KIND_MASK;
            if read_error {
                ext |= EXT_READ_ERROR;
            }
            if mount_boundary {
                ext |= EXT_MOUNT_BOUNDARY;
            }
            if lossy_name {
                ext |= EXT_LOSSY_NAME;
            }
            if hidden {
                ext |= EXT_HIDDEN;
            }
            if has_hardlink {
                ext |= EXT_HAS_HARDLINK;
            }
            out.push(ext);
        }
    }

    if with_skip {
        for offset in checkpoints {
            out.extend_from_slice(&offset.to_le_bytes());
        }
    }

    out[0] = flags;
}

#[cfg(test)]
std::thread_local! {
    static DECODE_AT_CALLS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub fn reset_decode_at_calls() {
    DECODE_AT_CALLS.with(|c| c.set(0));
}

#[cfg(test)]
pub fn decode_at_calls() -> usize {
    DECODE_AT_CALLS.with(std::cell::Cell::get)
}

/// Sequential zero-allocation decoder over one directory's packed leaf block.
#[derive(Clone, Debug)]
pub struct LeafCursor<'t> {
    block: &'t [u8],
    pos: usize,
    remaining: u32,
    index: u32,
    base_mod: i64,
    prev_mod: i64,
}

impl<'t> LeafCursor<'t> {
    #[inline]
    pub(crate) fn new(block: &'t [u8], leaf_len: u32) -> Self {
        if leaf_len == 0 || block.is_empty() {
            return Self {
                block,
                pos: 0,
                remaining: 0,
                index: 0,
                base_mod: 0,
                prev_mod: 0,
            };
        }
        let header = BlockHeader::parse(block);
        let base_mod = i64::from(header.base_mod);
        Self {
            block,
            pos: header.data_start,
            remaining: leaf_len,
            index: 0,
            base_mod,
            prev_mod: base_mod,
        }
    }

    /// Position the cursor at the `target`-th leaf, jumping via the trailing
    /// skip-checkpoint table when `leaf_len > SKIP_STRIDE`.
    pub(crate) fn seek_to(
        block: &'t [u8],
        leaf_len: u32,
        target: u32,
    ) -> Option<Self> {
        if target >= leaf_len || block.is_empty() {
            return None;
        }
        let mut cursor = Self::new(block, leaf_len);
        if leaf_len > SKIP_STRIDE && target >= SKIP_STRIDE {
            let num_checkpoints = ((leaf_len - 1) / SKIP_STRIDE) as usize;
            let table_start = block.len() - num_checkpoints * 4;
            let cp = (target / SKIP_STRIDE) as usize - 1;
            let off_pos = table_start + cp * 4;
            let offset = u32::from_le_bytes(
                block[off_pos..off_pos + 4]
                    .try_into()
                    .expect("checkpoint bytes"),
            ) as usize;
            cursor.pos = offset;
            cursor.index = (cp as u32 + 1) * SKIP_STRIDE;
            cursor.remaining = leaf_len - cursor.index;
            cursor.prev_mod = cursor.base_mod;
        }
        while cursor.index < target {
            cursor.skip_one();
        }
        Some(cursor)
    }

    /// Decode the `target`-th leaf in O(min(target, `SKIP_STRIDE`)) steps.
    pub(crate) fn decode_at(
        block: &'t [u8],
        leaf_len: u32,
        target: u32,
    ) -> Option<LeafRecord<'t>> {
        #[cfg(test)]
        DECODE_AT_CALLS.with(|c| c.set(c.get() + 1));
        let mut cursor = Self::seek_to(block, leaf_len, target)?;
        cursor.next_leaf().map(|(_, rec)| rec)
    }

    /// Skip the current leaf without constructing a full `LeafRecord`.
    #[inline]
    fn skip_one(&mut self) {
        let _ = self.next_leaf();
    }

    /// Decode the next leaf as `(leaf_index, LeafRecord)`.
    #[inline]
    pub(crate) fn next_leaf(&mut self) -> Option<(u32, LeafRecord<'t>)> {
        if self.remaining == 0 {
            return None;
        }
        let idx = self.index;
        if idx > 0 && (idx & (SKIP_STRIDE - 1)) == 0 {
            self.prev_mod = self.base_mod;
        }
        self.index += 1;
        self.remaining -= 1;

        let block = self.block;
        let tag = block[self.pos];
        self.pos += 1;

        // 1. Allocated bytes.
        let allocated_bytes = match tag & SIZE_MASK {
            SIZE_ZERO => 0,
            SIZE_4K_ONE => 4096,
            SIZE_4K_U8 => {
                let n = u64::from(block[self.pos]);
                self.pos += 1;
                n << 12
            }
            _ => get_varint_u64(block, &mut self.pos),
        };

        // 2. Apparent bytes.
        let apparent_bytes = if tag & APPARENT_DIFF_BIT != 0 {
            let zz = get_varint_u64(block, &mut self.pos);
            if zz == APPARENT_OVERFLOW_SENTINEL {
                get_varint_u64(block, &mut self.pos)
            } else {
                let delta = unzigzag_i64(zz);
                (i128::from(allocated_bytes) + i128::from(delta)) as u64
            }
        } else {
            allocated_bytes
        };

        // 3. Modified timestamp.
        let modified = match tag & MOD_MASK {
            MOD_SAME => self.prev_mod,
            MOD_I8 => {
                let d = i64::from(block[self.pos].cast_signed());
                self.pos += 1;
                let m = self.prev_mod + d;
                self.prev_mod = m;
                m
            }
            MOD_I16 => {
                let d = i64::from(i16::from_le_bytes(
                    block[self.pos..self.pos + 2].try_into().expect("mod i16"),
                ));
                self.pos += 2;
                let m = self.prev_mod + d;
                self.prev_mod = m;
                m
            }
            _ => {
                let raw = u32::from_le_bytes(
                    block[self.pos..self.pos + 4].try_into().expect("mod u32"),
                );
                self.pos += 4;
                let m = if raw == 0 {
                    0
                } else if raw == u32::MAX {
                    let full = i64::from_le_bytes(
                        block[self.pos..self.pos + 8]
                            .try_into()
                            .expect("mod i64"),
                    );
                    self.pos += 8;
                    full
                } else {
                    i64::from(raw)
                };
                if m != 0 {
                    self.prev_mod = m;
                }
                m
            }
        };

        // 4. Name.
        let name = match tag & NAME_MASK {
            NAME_DICT_U16 => {
                let id = u16::from_le_bytes(
                    block[self.pos..self.pos + 2].try_into().expect("dict u16"),
                );
                self.pos += 2;
                EncodedName::Dict(u32::from(id))
            }
            NAME_DICT_U24 => {
                let b0 = u32::from(block[self.pos]);
                let b1 = u32::from(block[self.pos + 1]);
                let b2 = u32::from(block[self.pos + 2]);
                self.pos += 3;
                EncodedName::Dict(b0 | (b1 << 8) | (b2 << 16))
            }
            NAME_DICT_U32 => {
                let id = u32::from_le_bytes(
                    block[self.pos..self.pos + 4].try_into().expect("dict u32"),
                );
                self.pos += 4;
                EncodedName::Dict(id)
            }
            _ => {
                let first = block[self.pos];
                self.pos += 1;
                let len = if first < 255 {
                    usize::from(first)
                } else {
                    let l = u16::from_le_bytes(
                        block[self.pos..self.pos + 2]
                            .try_into()
                            .expect("inline len"),
                    );
                    self.pos += 2;
                    usize::from(l)
                };
                let slice = &block[self.pos..self.pos + len];
                self.pos += len;
                let text = std::str::from_utf8(slice)
                    .expect("packed inline leaf name is valid UTF-8");
                EncodedName::Inline(text)
            }
        };

        // 5. Flags.
        let flags = if tag & RARE_BIT != 0 {
            let ext = block[self.pos];
            self.pos += 1;
            let mut f = NodeFlags::new(NodeKind::from_bits(u32::from(
                ext & EXT_KIND_MASK,
            )));
            if ext & EXT_READ_ERROR != 0 {
                f.set(NodeFlags::READ_ERROR, true);
            }
            if ext & EXT_MOUNT_BOUNDARY != 0 {
                f.set(NodeFlags::MOUNT_BOUNDARY, true);
            }
            if ext & EXT_LOSSY_NAME != 0 {
                f.set(NodeFlags::LOSSY_NAME, true);
            }
            if ext & EXT_HIDDEN != 0 {
                f.set(NodeFlags::HIDDEN, true);
            }
            if ext & EXT_HAS_HARDLINK != 0 {
                f.set(NodeFlags::HAS_HARDLINK, true);
            }
            f
        } else {
            NodeFlags::new(NodeKind::File)
        };

        Some((
            idx,
            LeafRecord {
                name,
                allocated_bytes,
                apparent_bytes,
                modified,
                flags,
            },
        ))
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn arb_kind() -> impl Strategy<Value = NodeKind> {
        prop_oneof![
            Just(NodeKind::File),
            Just(NodeKind::Symlink),
            Just(NodeKind::Other),
        ]
    }

    #[derive(Clone, Debug)]
    struct OwnedLeaf {
        name: String,
        dict_id: Option<u32>,
        allocated_bytes: u64,
        apparent_bytes: u64,
        modified: i64,
        kind: NodeKind,
        hidden: bool,
        lossy: bool,
        read_error: bool,
        has_hardlink: bool,
        mount_boundary: bool,
    }

    fn arb_leaf() -> impl Strategy<Value = OwnedLeaf> {
        (
            "[a-zA-Z0-9._-]{0,32}",
            prop_oneof![
                Just(None),
                (0_u32..70_000).prop_map(Some),
                ((1_u32 << 24)..(1_u32 << 24) + 100).prop_map(Some),
            ],
            prop_oneof![
                Just(0_u64),
                Just(4096_u64),
                (1_u64..256).prop_map(|n| n * 4096),
                any::<u64>(),
            ],
            prop_oneof![
                Just(0_u64),
                Just(4096_u64),
                0_u64..100_000,
                any::<u64>(),
            ],
            prop_oneof![
                Just(0_i64),
                1_700_000_000_i64..1_700_001_000,
                any::<i64>(),
            ],
            arb_kind(),
            (
                any::<bool>(),
                any::<bool>(),
                any::<bool>(),
                any::<bool>(),
                any::<bool>(),
            ),
        )
            .prop_map(
                |(
                    name,
                    dict_id,
                    allocated_bytes,
                    apparent_bytes,
                    modified,
                    kind,
                    (hidden, lossy, read_error, has_hardlink, mount_boundary),
                )| OwnedLeaf {
                    name,
                    dict_id,
                    allocated_bytes,
                    apparent_bytes,
                    modified,
                    kind,
                    hidden,
                    lossy,
                    read_error,
                    has_hardlink,
                    mount_boundary,
                },
            )
    }

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 128,
            failure_persistence: None,
            ..ProptestConfig::default()
        })]

        #[test]
        fn leaf_block_round_trips_all_fields_and_skip_checkpoints(
            items in prop::collection::vec(arb_leaf(), 0..320)
        ) {
            let records: Vec<LeafRecord<'_>> = items
                .iter()
                .map(|item| {
                    let mut flags = NodeFlags::new(item.kind);
                    flags.set(NodeFlags::HIDDEN, item.hidden);
                    flags.set(NodeFlags::LOSSY_NAME, item.lossy);
                    flags.set(NodeFlags::READ_ERROR, item.read_error);
                    flags.set(NodeFlags::HAS_HARDLINK, item.has_hardlink);
                    flags.set(NodeFlags::MOUNT_BOUNDARY, item.mount_boundary);
                    let name = match item.dict_id {
                        Some(id) => EncodedName::Dict(id),
                        None => EncodedName::Inline(&item.name),
                    };
                    LeafRecord {
                        name,
                        allocated_bytes: item.allocated_bytes,
                        apparent_bytes: item.apparent_bytes,
                        modified: item.modified,
                        flags,
                    }
                })
                .collect();

            let mut block = Vec::new();
            encode_block(&records, BLOCK_SORTED_ALLOC, &mut block);

            let mut cursor = LeafCursor::new(&block, records.len() as u32);
            let mut decoded = Vec::with_capacity(records.len());
            while let Some((idx, rec)) = cursor.next_leaf() {
                prop_assert_eq!(idx as usize, decoded.len());
                decoded.push(rec);
            }
            prop_assert_eq!(&decoded, &records);

            // Spot-check random access via skip checkpoints.
            for &probe in &[0usize, 1, 255, 256, 257, records.len().saturating_sub(1)] {
                if probe < records.len() {
                    let got = LeafCursor::decode_at(&block, records.len() as u32, probe as u32);
                    prop_assert_eq!(got, Some(records[probe]));
                }
            }
        }
    }
}
