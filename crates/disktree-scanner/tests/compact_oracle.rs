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

fn verify_arena_invariants(
    arena: &TreeArena,
    metric: Metric,
    include_hidden: bool,
) {
    let mut stack = vec![arena.root()];
    while let Some(dir_id) = stack.pop() {
        let dir_node = arena.node(dir_id);
        let kids: Vec<NodeId> = arena.children(dir_id).collect();
        assert_eq!(kids.len(), arena.child_count(dir_id));
        let mut prev_key: Option<(u64, &str)> = None;
        let mut sum_alloc = 0u64;
        let mut sum_apparent = 0u64;
        let mut sum_files = 0u64;
        let mut sum_dirs = 1u32;
        let mut own_alloc = 0u64;
        let mut own_apparent = 0u64;
        let mut own_files = 0u64;

        for (idx, &cid) in kids.iter().enumerate() {
            assert_eq!(arena.child_at(dir_id, idx), Some(cid));
            let n = arena.node(cid);
            let name = arena.name(cid);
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
            if let Some((prev_v, prev_name)) = prev_key {
                assert!(
                    prev_v > key || (prev_v == key && prev_name <= name),
                    "children out of (desc value, asc name) order for {metric:?}: \
                     ({prev_v}, {prev_name:?}) before ({key}, {name:?})"
                );
            }
            prev_key = Some((key, name));

            let child_visible = include_hidden || !n.hidden();
            if child_visible {
                if cid.is_dir() {
                    sum_alloc = sum_alloc.saturating_add(n.allocated_bytes);
                    sum_apparent =
                        sum_apparent.saturating_add(n.apparent_bytes);
                    sum_files = sum_files.saturating_add(n.files);
                    sum_dirs = sum_dirs.saturating_add(n.dirs);
                } else {
                    let ea = n.effective_allocated_bytes();
                    let ep = n.effective_apparent_bytes();
                    sum_alloc = sum_alloc.saturating_add(ea);
                    sum_apparent = sum_apparent.saturating_add(ep);
                    sum_files = sum_files.saturating_add(n.files);
                    own_alloc = own_alloc.saturating_add(ea);
                    own_apparent = own_apparent.saturating_add(ep);
                    own_files = own_files.saturating_add(n.files);
                }
            }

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

        // Verify intermediate directory bottom-up totals and direct own totals.
        assert_eq!(dir_node.allocated_bytes, sum_alloc);
        assert_eq!(dir_node.apparent_bytes, sum_apparent);
        assert_eq!(dir_node.files, sum_files);
        assert_eq!(dir_node.dirs, sum_dirs);
        assert_eq!(
            arena.own_bytes_filtered(dir_id, false, include_hidden),
            own_alloc
        );
        assert_eq!(
            arena.own_bytes_filtered(dir_id, true, include_hidden),
            own_apparent
        );
        assert_eq!(arena.own_files_filtered(dir_id, include_hidden), own_files);
    }
}

fn verify_ref_dir_totals_no_dedup(
    arena: &TreeArena,
    dir_id: NodeId,
    ref_dir: &RefDir,
    include_hidden: bool,
) {
    // Each directory stores its own visible-children totals even when its
    // parent excludes it for being hidden.
    let expected = oracle_totals(
        ref_dir,
        false,
        include_hidden,
        true,
        &mut HashSet::new(),
    );
    let got = arena.node(dir_id);
    assert_eq!(got.allocated_bytes, expected.alloc);
    assert_eq!(got.apparent_bytes, expected.apparent);
    assert_eq!(got.files, expected.files);
    assert_eq!(got.dirs, expected.dirs);
    for sub in &ref_dir.dirs {
        let sub_id = arena
            .child_dirs(dir_id)
            .find(|&cid| arena.name(cid) == sub.name)
            .expect("child dir present");
        verify_ref_dir_totals_no_dedup(arena, sub_id, sub, include_hidden);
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
            if !dedup {
                verify_ref_dir_totals_no_dedup(
                    &arena,
                    arena.root(),
                    &root,
                    hidden,
                );
            }

            for metric in [Metric::Bytes, Metric::ApparentBytes, Metric::Files] {
                arena.sort_children(metric);
                verify_arena_invariants(&arena, metric, hidden);
            }
        }
    }

    #[test]
    fn snapshot_save_load_roundtrips_compact_arena_losslessly(
        root in ref_dir_strategy(3),
        save_dedup in any::<bool>(),
        save_hidden in any::<bool>(),
    ) {
        let mut arena = build_arena_from_ref(&root);
        arena.aggregate(save_dedup, save_hidden);
        arena.sort_children(Metric::Bytes);

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("roundtrip.dtsnap");
        let save_opts = ScanOptions {
            dedup_hardlinks: save_dedup,
            include_hidden: save_hidden,
            ..ScanOptions::default()
        };
        save_snapshot(
            &path,
            &HostKey::Local,
            &arena,
            &save_opts,
            1_700_000_123,
        )
        .expect("save");
        let loaded = load_snapshot(&path).expect("load");
        prop_assert_eq!(loaded.scanned_at, 1_700_000_123);
        prop_assert_eq!(
            loaded.arena.aggregated_state(),
            Some((save_dedup, save_hidden))
        );

        // Verify totals directly from mmap BEFORE any re-aggregation.
        let before_reagg = loaded.arena.node(loaded.arena.root());
        let saved_root = arena.node(arena.root());
        prop_assert_eq!(before_reagg.allocated_bytes, saved_root.allocated_bytes);
        prop_assert_eq!(before_reagg.apparent_bytes, saved_root.apparent_bytes);
        prop_assert_eq!(before_reagg.files, saved_root.files);
        prop_assert_eq!(before_reagg.dirs, saved_root.dirs);

        // Loading via SnapshotStore with default (true, true) must re-aggregate
        // whenever the saved snapshot used different dedup/hidden options.
        let store = SnapshotStore::open(path, 0, 0).expect("open store");
        let policy = CachePolicy {
            min_free_headroom: 0,
            ..CachePolicy::default()
        };
        let default_loaded = store
            .load(
                &HostKey::Local,
                arena.root_path(),
                &ScanOptions::default(),
                1_700_000_123,
                &policy,
            )
            .expect("store load")
            .expect("cache hit");
        let expected_default = oracle_totals(
            &root,
            true,
            true,
            true,
            &mut HashSet::new(),
        );
        let dl_root = default_loaded.arena.node(default_loaded.arena.root());
        prop_assert_eq!(dl_root.allocated_bytes, expected_default.alloc);
        prop_assert_eq!(dl_root.apparent_bytes, expected_default.apparent);
        prop_assert_eq!(dl_root.files, expected_default.files);
        prop_assert_eq!(dl_root.dirs, expected_default.dirs);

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

    // Narrowing onto a leaf target returns None instead of corrupting dirs[0].
    assert!(
        store
            .load(
                &HostKey::Local,
                &PathBuf::from("/snap/child/alpha.bin"),
                &ScanOptions::default(),
                100,
                &policy,
            )
            .expect("load ok")
            .is_none()
    );

    // Flipping any payload byte invalidates the SHA-256 trailer checksum.
    let mut raw = std::fs::read(&path).expect("read");
    raw[20] ^= 0x55;
    std::fs::write(&path, &raw).expect("corrupt");
    assert!(load_snapshot(&path).is_err());

    // SnapshotStore::load treats InvalidData as a self-healing cache miss
    // (`Ok(None)`) rather than downgrading storage to InMemory.
    let healed = store
        .load(
            &HostKey::Local,
            &PathBuf::from("/snap"),
            &ScanOptions::default(),
            100,
            &policy,
        )
        .expect("corrupt snapshot should self-heal as cache miss");
    assert!(healed.is_none());

    // Truncated file is rejected directly by load_snapshot.
    std::fs::write(&path, &raw[..16]).expect("truncate");
    assert!(load_snapshot(&path).is_err());
}

#[test]
fn large_dir_skip_checkpoints_and_leaf_overrides_roundtrip() {
    let mut arena = TreeArena::new(PathBuf::from("/wide"), "wide");
    let root = arena.root();
    let sub = arena.add_dir(
        root,
        "sub",
        1_700_000_000,
        NodeFlags::new(NodeKind::Directory),
        1_700_000_000,
    );
    let mut scratch = Vec::new();
    // > 256 leaves exercises SKIP_STRIDE checkpoints and binary-search child_at.
    let leaves: Vec<RawLeaf> = (0..620u64)
        .map(|i| RawLeaf {
            name: format!("file-{:04}.bin", 620 - i),
            allocated_bytes: (i % 7) * 4096,
            apparent_bytes: (i % 11) * 1000 + 17,
            modified: 1_700_000_000 + i.cast_signed(),
            flags: NodeFlags::new(NodeKind::File),
            hardlink: None,
        })
        .collect();
    arena.commit_dir_leaves(root, &leaves, 0, &mut scratch);
    let summary_leaf = arena.add_child(
        sub,
        "(deeper files)",
        NodeKind::Other,
        8192,
        8192,
        1_700_000_000,
        NodeFlags::new(NodeKind::Other),
    );
    arena.set_leaf_files(summary_leaf, 42);
    // Setting a NodeKind::Other leaf to 1 must keep the override (default is 0).
    let single_other = arena.add_child(
        sub,
        "bucket-one",
        NodeKind::Other,
        4096,
        4096,
        1_700_000_000,
        NodeFlags::new(NodeKind::Other),
    );
    arena.set_leaf_files(single_other, 1);

    arena.finish_building();
    arena.aggregate(true, true);
    for metric in [Metric::Bytes, Metric::ApparentBytes, Metric::Files] {
        arena.sort_children(metric);
        verify_arena_invariants(&arena, metric, true);
    }
    assert_eq!(arena.node(root).files, 620 + 42 + 1);

    // Snapshot preserves leaf_file_overrides across save/load.
    let dir = tempfile::tempdir().expect("tempdir");
    let snap_path = dir.path().join("wide.dtsnap");
    save_snapshot(
        &snap_path,
        &HostKey::Local,
        &arena,
        &ScanOptions::default(),
        1_700_000_000,
    )
    .expect("save");
    let mut loaded = load_snapshot(&snap_path).expect("load").arena;
    loaded.aggregate(true, true);
    assert_eq!(loaded.node(loaded.root()).files, 620 + 42 + 1);

    // Extract subtree preserves leaf_file_overrides.
    let sub_id = loaded.find_relative(["sub"]).expect("sub");
    let mut extracted = loaded.extract_subtree(sub_id);
    extracted.aggregate(true, true);
    assert_eq!(extracted.node(extracted.root()).files, 43);

    // Replacing `sub` purges old leaf_file_overrides instead of leaking them.
    let mut replacement = TreeArena::new(PathBuf::from("/wide/sub"), "sub");
    let rep_root = replacement.root();
    replacement.add_child(
        rep_root,
        "real.txt",
        NodeKind::File,
        1024,
        1024,
        1_700_000_000,
        NodeFlags::new(NodeKind::File),
    );
    replacement.finish_building();
    replacement.aggregate(true, true);
    loaded.replace_node_contents(sub_id, &replacement);
    loaded.finish_building();
    loaded.aggregate(true, true);
    assert_eq!(loaded.node(loaded.root()).files, 620 + 1);
}

#[test]
fn arena_finish_building_from_finalized_and_leaf_replace_guard() {
    let mut arena = TreeArena::new(PathBuf::from("/root"), "root");
    let root = arena.root();
    let keep = arena.add_dir(
        root,
        "keep",
        10,
        NodeFlags::new(NodeKind::Directory),
        10,
    );
    let drop_dir = arena.add_dir(
        root,
        "drop",
        10,
        NodeFlags::new(NodeKind::Directory),
        10,
    );
    let leaf = arena.add_child(
        keep,
        "a.bin",
        NodeKind::File,
        4096,
        4096,
        10,
        NodeFlags::new(NodeKind::File),
    );
    arena.add_child(
        drop_dir,
        "b.bin",
        NodeKind::File,
        8192,
        8192,
        10,
        NodeFlags::new(NodeKind::File),
    );
    arena.finish_building();
    arena.aggregate(true, true);
    assert_eq!(arena.leaf_count(), 2);

    // Calling replace_node_contents on a leaf must be a no-op, not corrupt `keep`.
    let replacement = TreeArena::new(PathBuf::from("/x"), "x");
    let keep_id = arena.find_relative(["keep"]).expect("keep");
    let leaf_id = arena.find_relative(["keep", "a.bin"]).expect("leaf");
    assert_ne!(leaf, keep_id);
    arena.replace_node_contents(leaf_id, &replacement);
    assert_eq!(arena.find_relative(["keep", "a.bin"]), Some(leaf_id));

    // Mutating after aggregate invalidates cached aggregate/sort state.
    arena.set_dir_flag(keep_id, NodeFlags::HIDDEN, true);
    assert_eq!(arena.aggregated_state(), None);
    arena.set_dir_flag(keep_id, NodeFlags::HIDDEN, false);
    arena.aggregate(true, true);

    // Re-rooting an already-finalized arena onto `keep` must not panic or
    // leave `leaf_count()` inflated by dropped siblings.
    arena.finish_building_from(keep_id);
    assert_eq!(arena.dir_count(), 1);
    assert_eq!(arena.leaf_count(), 1);
}

#[test]
fn snapshot_narrowing_respects_depth_offset_and_priority_revalidation_keeps_root()
 {
    use disktree_scanner::{Scanner, StorageMode};

    let tmp = tempfile::tempdir().expect("tempdir");
    let snap_dir = tempfile::tempdir().expect("snap tempdir");
    let deep = tmp.path().join("a/b/c");
    std::fs::create_dir_all(&deep).expect("mkdir");
    std::fs::write(deep.join("leaf.bin"), [1u8; 256]).expect("write");
    std::fs::write(tmp.path().join("top.bin"), [2u8; 512]).expect("write");

    let snap_path = snap_dir.path().join("depth.dtsnap");
    let store = SnapshotStore::open(snap_path, 0, 0).expect("open store");
    let mut arena = TreeArena::new(tmp.path().to_path_buf(), "root");
    let root = arena.root();
    let a =
        arena.add_dir(root, "a", 10, NodeFlags::new(NodeKind::Directory), 10);
    let _b = arena.add_dir(a, "b", 10, NodeFlags::new(NodeKind::Directory), 10);
    arena.finish_building();
    arena.aggregate(true, true);
    store
        .save(
            &HostKey::Local,
            &arena,
            &ScanOptions {
                max_depth: Some(2),
                ..ScanOptions::default()
            },
            100,
        )
        .expect("save depth-2 snapshot");

    let policy = CachePolicy {
        min_free_headroom: 0,
        ..CachePolicy::default()
    };
    // Narrowing two levels down (`/a/b`) leaves effective remaining depth 0,
    // so requesting `max_depth: Some(1)` must miss (not serve empty stub).
    let miss = store
        .load(
            &HostKey::Local,
            &tmp.path().join("a/b"),
            &ScanOptions {
                max_depth: Some(1),
                ..ScanOptions::default()
            },
            100,
            &policy,
        )
        .expect("load ok");
    assert!(miss.is_none());
    let hit = store
        .load(
            &HostKey::Local,
            &tmp.path().join("a/b"),
            &ScanOptions {
                max_depth: Some(0),
                ..ScanOptions::default()
            },
            100,
            &policy,
        )
        .expect("load ok");
    assert!(hit.is_some());

    // Priority revalidation of a child must not overwrite the root snapshot.
    let snap2 = snap_dir.path().join("root.dtsnap");
    let scanner = Scanner::new(
        StorageMode::Snapshot {
            path: snap2.clone(),
            strict: true,
        },
        policy,
    )
    .expect("open scanner");
    let opts = ScanOptions {
        apparent_size: true,
        ..ScanOptions::default()
    };
    let root_canon = tmp.path().canonicalize().expect("canon");
    let first = scanner
        .scan_blocking(&root_canon, opts.clone(), policy, false)
        .expect("scan root");
    assert_eq!(first.arena.node(first.arena.root()).apparent_bytes, 768);
    let session = scanner
        .open_with(
            HostKey::Local,
            root_canon.clone(),
            opts,
            CachePolicy {
                force_refresh: false,
                ..policy
            },
        )
        .expect("open session");
    session
        .prioritize(&root_canon.join("a"))
        .expect("prioritize");
    let deadline =
        std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        if let Ok(disktree_scanner::ScanEvent::SubtreeRefreshed { .. }) =
            session.recv_timeout(std::time::Duration::from_millis(50))
        {
            break;
        }
    }
    session.cancel();
    let loaded_root = load_snapshot(&snap2).expect("root snapshot intact");
    assert_eq!(loaded_root.root_path, root_canon);
    assert_eq!(
        loaded_root
            .arena
            .node(loaded_root.arena.root())
            .apparent_bytes,
        768
    );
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

    // Overwriting an existing root when DB file > 50% of max_db_bytes must
    // subtract purged chunk bytes so SWR refreshes do not double-count.
    let db_path2 = dir.path().join("swr-overwrite.redb");
    let db_uncapped =
        CacheDb::open(db_path2.clone(), 0, false).expect("open redb 2");
    db_uncapped
        .store_subtrees_batch(
            &HostKey::Local,
            &[&arena],
            &ScanOptions::default(),
            1_700_000_000,
        )
        .expect("initial write");
    let size_after_first = std::fs::metadata(&db_path2).expect("meta").len();
    let db_tight = db_uncapped.with_max_db_bytes(size_after_first + 4096);
    db_tight
        .store_subtrees_batch(
            &HostKey::Local,
            &[&arena],
            &ScanOptions::default(),
            1_700_000_100,
        )
        .expect("SWR overwrite must not double-count pre-purge DB size");
}
