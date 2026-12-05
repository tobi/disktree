//! Property, model, and oracle tests for compact `TreeArena` storage,
//! flat `.dtsnap` persistent snapshots, and `max_db_bytes` enforcement.

use std::collections::HashSet;
use std::path::PathBuf;

use disktree_scanner::{
    CachePolicy, HostKey, Metric, NodeFlags, NodeId, NodeKind, RawLeaf,
    ScanOptions, SnapshotStore, TreeArena, load_snapshot, save_snapshot,
};
use proptest::prelude::*;

#[derive(Clone, Debug)]
struct RefLeaf {
    name: String,
    kind: NodeKind,
    alloc: u64,
    apparent: u64,
    modified: i64,
    hidden: bool,
    read_error: bool,
    hardlink: Option<(u64, u64)>,
}

#[derive(Clone, Debug)]
struct RefDir {
    name: String,
    modified: i64,
    hidden: bool,
    read_error: bool,
    dirs: Vec<Self>,
    leaves: Vec<RefLeaf>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ExpectedTotals {
    alloc: u64,
    apparent: u64,
    files: u64,
    dirs: u32,
}

fn ref_leaf_strategy() -> impl Strategy<Value = RefLeaf> {
    (
        prop_oneof![
            "[a-z0-9_-]{1,12}(\\.[a-z0-9]{1,4})?",
            Just("shared.rs".to_owned()),
            Just(".hidden".to_owned()),
            Just("café-🦀.bin".to_owned()),
        ],
        prop_oneof![
            Just(NodeKind::File),
            Just(NodeKind::File),
            Just(NodeKind::Symlink),
            Just(NodeKind::Other),
        ],
        prop_oneof![
            0u64..100_000,
            Just(0u64),
            Just(u64::from(u32::MAX) + 4096),
            Just(1u64 << 42),
        ],
        prop_oneof![
            0u64..100_000,
            Just(0u64),
            Just(u64::from(u32::MAX) + 17),
            Just(1u64 << 43),
        ],
        prop_oneof![
            Just(0i64),
            Just(1_700_000_000i64),
            Just(-86_400i64),
            Just(5_000_000_000i64),
        ],
        any::<bool>(),
        any::<bool>(),
        prop_oneof![Just(None), (1u64..6).prop_map(|ino| Some((9, ino)))],
    )
        .prop_map(
            |(
                name,
                kind,
                alloc,
                apparent,
                modified,
                hidden,
                read_error,
                hardlink,
            )| RefLeaf {
                hidden: hidden || name.starts_with('.'),
                hardlink: if kind == NodeKind::File {
                    hardlink
                } else {
                    None
                },
                name,
                kind,
                alloc,
                apparent,
                modified,
                read_error,
            },
        )
}

fn ref_dir_strategy(depth: u32) -> BoxedStrategy<RefDir> {
    let leaves = prop::collection::vec(ref_leaf_strategy(), 0..10);
    let subdirs = if depth == 0 {
        Just(Vec::new()).boxed()
    } else {
        prop::collection::vec(ref_dir_strategy(depth - 1), 0..4).boxed()
    };
    (
        prop_oneof!["[a-z0-9_-]{1,10}", Just(".dotdir".to_owned())],
        prop_oneof![Just(0i64), Just(1_700_000_000i64), Just(-10i64)],
        any::<bool>(),
        any::<bool>(),
        subdirs,
        leaves,
    )
        .prop_map(|(name, modified, hidden, read_error, dirs, leaves)| {
            // Ensure unique sibling names within a directory so name lookup
            // and path resolution are unambiguous (as on a real filesystem).
            let mut seen = HashSet::new();
            let dirs = dirs
                .into_iter()
                .enumerate()
                .map(|(i, mut d)| {
                    if !seen.insert(d.name.clone()) {
                        d.name = format!("{}-{i}", d.name);
                        seen.insert(d.name.clone());
                    }
                    d
                })
                .collect();
            let leaves = leaves
                .into_iter()
                .enumerate()
                .map(|(i, mut l)| {
                    if !seen.insert(l.name.clone()) {
                        l.name = format!("{}-f{i}", l.name);
                        seen.insert(l.name.clone());
                    }
                    l
                })
                .collect();
            RefDir {
                hidden: hidden || name.starts_with('.'),
                name,
                modified,
                read_error,
                dirs,
                leaves,
            }
        })
        .boxed()
}

fn build_arena_from_ref(root: &RefDir) -> TreeArena {
    let mut arena = TreeArena::new(PathBuf::from("/oracle"), &root.name);
    let root_id = arena.root();
    arena.set_dir_modified(root_id, root.modified);
    arena.set_dir_flag(root_id, NodeFlags::READ_ERROR, root.read_error);
    arena.set_dir_flag(root_id, NodeFlags::HIDDEN, root.hidden);
    let mut scratch = Vec::new();
    populate_ref(&mut arena, root_id, root, &mut scratch);
    arena.finish_building();
    arena
}

fn populate_ref(
    arena: &mut TreeArena,
    parent: NodeId,
    dir: &RefDir,
    scratch: &mut Vec<u8>,
) {
    let raw_leaves: Vec<RawLeaf> = dir
        .leaves
        .iter()
        .map(|l| {
            let mut flags = NodeFlags::new(l.kind);
            flags.set(NodeFlags::HIDDEN, l.hidden);
            flags.set(NodeFlags::READ_ERROR, l.read_error);
            RawLeaf {
                name: l.name.clone(),
                allocated_bytes: l.alloc,
                apparent_bytes: l.apparent,
                modified: l.modified,
                flags,
                hardlink: l.hardlink,
            }
        })
        .collect();
    arena.commit_dir_leaves(parent, &raw_leaves, 0, scratch);
    for sub in &dir.dirs {
        let mut flags = NodeFlags::new(NodeKind::Directory);
        flags.set(NodeFlags::HIDDEN, sub.hidden);
        flags.set(NodeFlags::READ_ERROR, sub.read_error);
        let id = arena.add_dir(parent, &sub.name, sub.modified, flags, 0);
        populate_ref(arena, id, sub, scratch);
    }
}

/// Simple reference oracle computing expected totals for a `RefDir`.
fn oracle_totals(
    dir: &RefDir,
    dedup_hardlinks: bool,
    include_hidden: bool,
    is_root: bool,
    seen_links: &mut HashSet<(u64, u64)>,
) -> ExpectedTotals {
    if !is_root && !include_hidden && dir.hidden {
        return ExpectedTotals {
            alloc: 0,
            apparent: 0,
            files: 0,
            dirs: 0,
        };
    }
    let mut alloc = 0u64;
    let mut apparent = 0u64;
    let mut files = 0u64;
    let mut dirs = 1u32;

    for l in &dir.leaves {
        if !include_hidden && l.hidden {
            continue;
        }
        if l.kind == NodeKind::File {
            files += 1;
        }
        let dup = dedup_hardlinks
            && l.hardlink.is_some_and(|key| !seen_links.insert(key));
        if !dup {
            alloc = alloc.saturating_add(l.alloc);
            apparent = apparent.saturating_add(l.apparent);
        }
    }
    for sub in &dir.dirs {
        let sub_t = oracle_totals(
            sub,
            dedup_hardlinks,
            include_hidden,
            false,
            seen_links,
        );
        alloc = alloc.saturating_add(sub_t.alloc);
        apparent = apparent.saturating_add(sub_t.apparent);
        files = files.saturating_add(sub_t.files);
        dirs = dirs.saturating_add(sub_t.dirs);
    }
    ExpectedTotals {
        alloc,
        apparent,
        files,
        dirs,
    }
}

fn verify_arena_invariants(arena: &TreeArena, metric: Metric) {
    let mut stack = vec![arena.root()];
    while let Some(dir_id) = stack.pop() {
        let kids: Vec<NodeId> = arena.children(dir_id).collect();
        assert_eq!(kids.len(), arena.child_count(dir_id));
        let mut prev_key: Option<u64> = None;
        for (idx, &cid) in kids.iter().enumerate() {
            assert_eq!(arena.child_at(dir_id, idx), Some(cid));
            let n = arena.node(cid);
            let key = match metric {
                Metric::Bytes => {
                    if n.is_dir() {
                        n.allocated_bytes
                    } else {
                        n.effective_allocated_bytes()
                    }
                }
                Metric::ApparentBytes => {
                    if n.is_dir() {
                        n.apparent_bytes
                    } else {
                        n.effective_apparent_bytes()
                    }
                }
                Metric::Files => n.files,
            };
            if let Some(prev) = prev_key {
                assert!(
                    prev >= key,
                    "children out of descending order for {metric:?}: {prev} < {key}"
                );
            }
            prev_key = Some(key);

            // Round-trip `path_of` -> `find_relative`.
            let full = arena.path_of(cid);
            if let Ok(rel) = full.strip_prefix(arena.root_path()) {
                let parts: Vec<String> = rel
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .collect();
                assert_eq!(
                    arena.find_relative(parts.iter().map(String::as_str)),
                    Some(cid)
                );
            }
            if cid.is_dir() {
                stack.push(cid);
            }
        }
        assert_eq!(arena.child_at(dir_id, kids.len()), None);
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 64,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn compact_arena_matches_reference_oracle_across_toggles_and_sorts(
        root in ref_dir_strategy(3),
    ) {
        let mut arena = build_arena_from_ref(&root);
        for (dedup, hidden) in [(true, true), (false, true), (true, false), (false, false)] {
            arena.aggregate(dedup, hidden);
            let expected = oracle_totals(
                &root,
                dedup,
                hidden,
                true,
                &mut HashSet::new(),
            );
            let got = arena.node(arena.root());
            prop_assert_eq!(got.allocated_bytes, expected.alloc);
            prop_assert_eq!(got.apparent_bytes, expected.apparent);
            prop_assert_eq!(got.files, expected.files);
            prop_assert_eq!(got.dirs, expected.dirs);

            for metric in [Metric::Bytes, Metric::ApparentBytes, Metric::Files] {
                arena.sort_children(metric);
                verify_arena_invariants(&arena, metric);
            }
        }
    }

    #[test]
    fn snapshot_save_load_roundtrips_compact_arena_losslessly(
        root in ref_dir_strategy(3),
    ) {
        let mut arena = build_arena_from_ref(&root);
        arena.aggregate(true, true);
        arena.sort_children(Metric::Bytes);

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("roundtrip.dtsnap");
        save_snapshot(
            &path,
            &HostKey::Local,
            &arena,
            &ScanOptions::default(),
            1_700_000_123,
        )
        .expect("save");
        let loaded = load_snapshot(&path).expect("load");
        prop_assert_eq!(loaded.scanned_at, 1_700_000_123);

        let mut loaded_arena = loaded.arena;
        prop_assert_eq!(loaded_arena.len(), arena.len());
        prop_assert_eq!(loaded_arena.dir_count(), arena.dir_count());
        prop_assert_eq!(loaded_arena.hardlinks().len(), arena.hardlinks().len());

        // Toggling dedup & hidden on the mmap-loaded snapshot must still
        // match the original arena and the reference oracle identically!
        for (dedup, hidden) in [(true, true), (false, true), (true, false)] {
            loaded_arena.aggregate(dedup, hidden);
            arena.aggregate(dedup, hidden);
            let lg = loaded_arena.node(loaded_arena.root());
            let ag = arena.node(arena.root());
            prop_assert_eq!(lg.allocated_bytes, ag.allocated_bytes);
            prop_assert_eq!(lg.apparent_bytes, ag.apparent_bytes);
            prop_assert_eq!(lg.files, ag.files);
            prop_assert_eq!(lg.dirs, ag.dirs);
        }
    }
}

#[test]
fn snapshot_rejects_corruption_and_enforces_max_bytes() {
    let mut arena = TreeArena::new(PathBuf::from("/snap"), "snap");
    let root = arena.root();
    let sub = arena.add_dir(
        root,
        "child",
        1_700_000_000,
        NodeFlags::new(NodeKind::Directory),
        1_700_000_000,
    );
    let mut scratch = Vec::new();
    arena.commit_dir_leaves(
        sub,
        &[RawLeaf {
            name: "alpha.bin".to_owned(),
            allocated_bytes: 8192,
            apparent_bytes: 5000,
            modified: 1_700_000_001,
            flags: NodeFlags::new(NodeKind::File),
            hardlink: None,
        }],
        0,
        &mut scratch,
    );
    arena.finish_building();
    arena.aggregate(true, true);
    arena.sort_children(Metric::Bytes);

    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("test.dtsnap");
    let tight_store =
        SnapshotStore::open(path.clone(), 0, 64).expect("open tight store");
    assert!(
        tight_store
            .save(&HostKey::Local, &arena, &ScanOptions::default(), 100)
            .is_err(),
        "max_bytes=64 must reject snapshot save before writing"
    );
    assert!(!path.exists());

    let store =
        SnapshotStore::open(path.clone(), 0, 0).expect("open snapshot store");
    store
        .save(&HostKey::Local, &arena, &ScanOptions::default(), 100)
        .expect("save ok");

    // Narrowing into `/snap/child` via SnapshotStore works cleanly.
    let policy = CachePolicy {
        min_free_headroom: 0,
        ..CachePolicy::default()
    };
    let narrowed = store
        .load(
            &HostKey::Local,
            &PathBuf::from("/snap/child"),
            &ScanOptions::default(),
            100,
            &policy,
        )
        .expect("load ok")
        .expect("narrow hit");
    assert_eq!(
        narrowed.arena.node(narrowed.arena.root()).apparent_bytes,
        5000
    );

    // Flipping any payload byte invalidates the SHA-256 trailer checksum.
    let mut raw = std::fs::read(&path).expect("read");
    raw[20] ^= 0x55;
    std::fs::write(&path, &raw).expect("corrupt");
    assert!(load_snapshot(&path).is_err());

    // Truncated file is rejected.
    std::fs::write(&path, &raw[..16]).expect("truncate");
    assert!(load_snapshot(&path).is_err());
}

#[cfg(feature = "cache-db")]
#[test]
fn redb_cache_enforces_max_db_bytes_cap() {
    use disktree_scanner::CacheDb;

    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("capped.redb");
    let db = CacheDb::open(db_path, 0, false)
        .expect("open redb")
        .with_max_db_bytes(512);

    let mut arena = TreeArena::new(PathBuf::from("/big"), "big");
    let root = arena.root();
    let mut scratch = Vec::new();
    let leaves: Vec<RawLeaf> = (0..500)
        .map(|i| RawLeaf {
            name: format!("unique-payload-file-{i:06}.dat"),
            allocated_bytes: 4096,
            apparent_bytes: 1234,
            modified: 1_700_000_000,
            flags: NodeFlags::new(NodeKind::File),
            hardlink: None,
        })
        .collect();
    arena.commit_dir_leaves(root, &leaves, 0, &mut scratch);
    arena.finish_building();
    arena.aggregate(true, true);

    let err = db
        .store_subtrees_batch(
            &HostKey::Local,
            &[&arena],
            &ScanOptions::default(),
            1_700_000_000,
        )
        .expect_err("512-byte cap must reject multi-KiB arena before commit");
    assert!(
        matches!(err, disktree_scanner::FallbackReason::LowDiskSpace { .. }),
        "unexpected error: {err:?}"
    );
}
