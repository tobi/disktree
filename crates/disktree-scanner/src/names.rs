//! Bloom-filtered repeated-name dictionary.
//!
//! Real disks repeat most filenames thousands of times (`index.js`, `mod.rs`,
//! `.git`, `package.json`), while a long tail of singletons (UUIDs, git loose
//! object hashes, mangled build outputs) appears once and never again.
//!
//! Interning every name wastes hash-table and offset-table memory on
//! singletons; storing every name verbatim wastes 1 GiB on a whole disk.
//! Instead, a compact "seen once" Bloom filter admits a name to the dictionary
//! only on its second occurrence. First occurrences sit inline in leaf blocks
//! (with zero offset overhead) or in `dir_inline` for directories; second and
//! later occurrences share a single dictionary entry referenced by a 2-byte
//! (`0..65536`) or 3-byte ID. The Bloom filter and lookup hash table are
//! dropped as soon as the tree finishes building.

use std::fmt;
use std::hash::{Hash as _, Hasher as _};

use rustc_hash::FxHasher;

use crate::compact::ChunkedStrings;
use crate::spill::{Buf, StrChunk};

/// Maximum repeated names kept in the dictionary (2M names fits inside 3-byte
/// IDs and bounds the temporary lookup table dropped at `seal()` to 16 MiB).
const DICT_CAP: usize = 1 << 21;

/// Empty slot sentinel in the open-addressed table.
const EMPTY: u32 = u32::MAX;

/// Top bit of a `DirNameRef` distinguishes an inline directory name from a
/// dictionary ID.
const DIR_INLINE_BIT: u32 = 1 << 31;

/// How a leaf's name is represented after interning.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeafName {
    /// Repeated name in [`NameDict`]; IDs `< 65536` pack into 2 bytes.
    Dict(u32),
    /// First occurrence (or dictionary full): store UTF-8 bytes inline in the
    /// leaf block.
    Inline,
}

/// How a directory's name is stored in a `DirSlot`.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DirNameRef(pub(crate) u32);

impl DirNameRef {
    const fn dict(id: u32) -> Self {
        Self(id)
    }

    const fn inline(loc: u32) -> Self {
        Self(DIR_INLINE_BIT | loc)
    }

    pub(crate) const fn is_inline(self) -> bool {
        self.0 & DIR_INLINE_BIT != 0
    }

    pub(crate) const fn payload(self) -> u32 {
        self.0 & !DIR_INLINE_BIT
    }
}

/// Temporary build-only state for deduplicating names; dropped in
/// [`NameDict::seal`].
struct InternState {
    seen_bits: Vec<u64>,
    seen_inserts: usize,
    table: Vec<u32>,
}

impl InternState {
    fn new() -> Self {
        Self {
            seen_bits: vec![0; 512],
            seen_inserts: 0,
            table: vec![EMPTY; 1024],
        }
    }

    fn mark_seen(&mut self, hash: u64) -> bool {
        const MAX_WORDS: usize = 1 << 20;
        let total_bits = (self.seen_bits.len() as u64) * 64;
        let mask = total_bits - 1;
        let b1 = (hash & mask) as usize;
        let b2 =
            ((hash.rotate_right(29) ^ 0x9E37_79B9_7F4A_7C15) & mask) as usize;
        let m1 = 1_u64 << (b1 & 63);
        let m2 = 1_u64 << (b2 & 63);
        let w1 = b1 >> 6;
        let w2 = b2 >> 6;
        let already =
            (self.seen_bits[w1] & m1) != 0 && (self.seen_bits[w2] & m2) != 0;
        if !already {
            self.seen_bits[w1] |= m1;
            self.seen_bits[w2] |= m2;
            self.seen_inserts += 1;
            if self.seen_bits.len() < MAX_WORDS
                && self.seen_inserts * 8 > self.seen_bits.len() * 64
            {
                let next_words = (self.seen_bits.len() * 4).min(MAX_WORDS);
                self.seen_bits = vec![0; next_words];
                self.seen_inserts = 0;
            }
        }
        already
    }
}

/// Hash a filename once (can be called off-lock on worker threads).
#[inline]
pub fn hash_name(name: &str) -> u64 {
    let mut hasher = FxHasher::default();
    name.hash(&mut hasher);
    hasher.finish()
}

/// Repeated-name dictionary plus inline directory names.
pub struct NameDict {
    strings: ChunkedStrings,
    ids: Buf<u32>,
    dir_inline: ChunkedStrings,
    intern: Option<InternState>,
}

impl fmt::Debug for NameDict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NameDict")
            .field("dict_len", &self.ids.len())
            .field("strings", &self.strings)
            .field("dir_inline", &self.dir_inline)
            .field("building", &self.intern.is_some())
            .finish()
    }
}

impl Default for NameDict {
    fn default() -> Self {
        Self {
            strings: ChunkedStrings::default(),
            ids: Buf::default(),
            dir_inline: ChunkedStrings::default(),
            intern: Some(InternState::new()),
        }
    }
}

impl Clone for NameDict {
    fn clone(&self) -> Self {
        let (strings, (ids, dir_inline)) = rayon::join(
            || self.strings.clone(),
            || rayon::join(|| self.ids.par_clone(), || self.dir_inline.clone()),
        );
        Self {
            strings,
            ids,
            dir_inline,
            intern: None,
        }
    }
}

impl NameDict {
    pub(crate) const fn from_parts(
        strings: ChunkedStrings,
        ids: Buf<u32>,
        dir_inline: ChunkedStrings,
    ) -> Self {
        Self {
            strings,
            ids,
            dir_inline,
            intern: None,
        }
    }

    pub(crate) const fn strings(&self) -> &ChunkedStrings {
        &self.strings
    }

    pub(crate) const fn dir_inline(&self) -> &ChunkedStrings {
        &self.dir_inline
    }

    pub(crate) const fn ids(&self) -> &Buf<u32> {
        &self.ids
    }

    /// Intern a leaf name using its precomputed `hash`.
    pub(crate) fn intern_leaf(&mut self, name: &str, hash: u64) -> LeafName {
        if name.len() <= 1 {
            return LeafName::Inline;
        }
        let Some(id) = self.lookup_or_promote(name, hash) else {
            return LeafName::Inline;
        };
        LeafName::Dict(id)
    }

    /// Store a directory's name, interning it if repeated and otherwise
    /// placing it in `dir_inline`.
    pub(crate) fn intern_dir(&mut self, name: &str, hash: u64) -> DirNameRef {
        if let Some(id) = self.lookup_or_promote(name, hash) {
            return DirNameRef::dict(id);
        }
        if self.dir_inline.can_push_inline(name) {
            let loc = self.dir_inline.push(name);
            debug_assert_eq!(loc & DIR_INLINE_BIT, 0);
            DirNameRef::inline(loc)
        } else {
            let loc = self.strings.push(name);
            let id = u32::try_from(self.ids.len()).expect("dict id fits");
            assert!(
                id < DIR_INLINE_BIT,
                "name dictionary exceeded 2^31 entries"
            );
            self.ids.push(loc);
            DirNameRef::dict(id)
        }
    }

    fn lookup_or_promote(&mut self, name: &str, hash: u64) -> Option<u32> {
        let intern = self.intern.as_mut()?;
        let mask = intern.table.len() - 1;
        let mut slot = (hash as usize) & mask;
        loop {
            let entry = intern.table[slot];
            if entry == EMPTY {
                break;
            }
            if self.strings.get(self.ids[entry as usize]) == name {
                return Some(entry);
            }
            slot = (slot + 1) & mask;
        }
        if self.ids.len() >= DICT_CAP {
            return None;
        }
        if !intern.mark_seen(hash) {
            return None;
        }
        let id = u32::try_from(self.ids.len()).expect("dict id fits in u32");
        let loc = self.strings.push(name);
        self.ids.push(loc);
        intern.table[slot] = id;
        if self.ids.len() * 10 > intern.table.len() * 5 {
            self.grow_table();
        }
        Some(id)
    }

    fn grow_table(&mut self) {
        let Some(intern) = self.intern.as_mut() else {
            return;
        };
        let min_len = self.ids.len().saturating_mul(2).saturating_add(1);
        let new_len = min_len
            .next_power_of_two()
            .max(intern.table.len().saturating_mul(2));
        let mask = new_len - 1;
        let mut new_table = vec![EMPTY; new_len];
        for (id, &loc) in self.ids.iter().enumerate() {
            let name = self.strings.get(loc);
            let mut slot = (hash_name(name) as usize) & mask;
            while new_table[slot] != EMPTY {
                slot = (slot + 1) & mask;
            }
            new_table[slot] = id as u32;
        }
        intern.table = new_table;
    }

    #[inline]
    pub(crate) fn get_dict(&self, id: u32) -> &str {
        self.strings.get(self.ids[id as usize])
    }

    #[inline]
    pub(crate) fn get_dir(&self, name: DirNameRef) -> &str {
        if name.is_inline() {
            self.dir_inline.get(name.payload())
        } else {
            self.get_dict(name.payload())
        }
    }

    /// Drop build-only interning tables and trim active chunk slack.
    pub(crate) fn seal(&mut self) {
        self.intern = None;
        if self.ids.capacity() - self.ids.len() > 16 * 1024 {
            self.ids.shrink_to_fit();
        }
        self.strings.seal();
        self.dir_inline.seal();
    }

    pub(crate) fn stage2_parts_mut(
        &mut self,
    ) -> (&mut [StrChunk], &mut [StrChunk], &mut Buf<u32>) {
        (
            self.strings.chunks_mut(),
            self.dir_inline.chunks_mut(),
            &mut self.ids,
        )
    }

    pub(crate) fn spilled_bytes(&self) -> u64 {
        self.strings.spilled_bytes()
            + self.dir_inline.spilled_bytes()
            + self.ids.spilled_bytes()
    }

    pub(crate) fn bytes(&self) -> (usize, usize) {
        let (s_used, s_cap) = self.strings.bytes();
        let (d_used, d_cap) = self.dir_inline.bytes();
        let ids_used = self.ids.len() * size_of::<u32>();
        let ids_cap = self.ids.capacity() * size_of::<u32>();
        let intern_cap = self.intern.as_ref().map_or(0, |st| {
            st.seen_bits.capacity() * size_of::<u64>()
                + st.table.capacity() * size_of::<u32>()
        });
        (
            s_used + d_used + ids_used,
            s_cap + d_cap + ids_cap + intern_cap,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn singletons_stay_inline_and_repeats_share_one_dict_id() {
        let mut dict = NameDict::default();
        let h = hash_name("package.json");
        assert_eq!(dict.intern_leaf("package.json", h), LeafName::Inline);
        let second = dict.intern_leaf("package.json", h);
        let LeafName::Dict(id) = second else {
            panic!("expected repeated name to be interned");
        };
        assert_eq!(dict.intern_leaf("package.json", h), LeafName::Dict(id));
        assert_eq!(dict.get_dict(id), "package.json");

        let short = hash_name("a");
        assert_eq!(dict.intern_leaf("a", short), LeafName::Inline);
        assert_eq!(dict.intern_leaf("a", short), LeafName::Inline);

        let d1 = dict.intern_dir("unique-dir", hash_name("unique-dir"));
        let d2 = dict.intern_dir("package.json", h);
        assert_eq!(dict.get_dir(d1), "unique-dir");
        assert_eq!(dict.get_dir(d2), "package.json");

        dict.seal();
        assert_eq!(dict.get_dict(id), "package.json");
        assert_eq!(dict.get_dir(d1), "unique-dir");
        assert_eq!(dict.get_dir(d2), "package.json");
    }
}
