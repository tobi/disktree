//! Property, model, and oracle tests for compact `TreeArena` storage,
//! `SKIP_STRIDE` checkpoints, and `leaf_file_overrides`.

use std::collections::HashSet;
use std::path::PathBuf;

use disktree_scanner::{
    Metric, NodeFlags, NodeId, NodeKind, RawLeaf, TreeArena,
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

    // Extract subtree preserves leaf_file_overrides.
    let sub_id = arena.find_relative(["sub"]).expect("sub");
    let mut extracted = arena.extract_subtree(sub_id);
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
    arena.replace_node_contents(sub_id, &replacement);
    arena.finish_building();
    arena.aggregate(true, true);
    assert_eq!(arena.node(arena.root()).files, 620 + 1);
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

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 32,
        ..ProptestConfig::default()
    })]

    #[test]
    fn proptest_child_at_matches_iter_with_ties_dedup_and_overrides(
        dir_count in 1usize..=8,
        leaf_count in 260usize..=310,
        seed in any::<u64>(),
    ) {
        let mut s = seed ^ 0x9E37_79B9_7F4A_7C15;
        let mut next = || -> u64 {
            s = s.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            s >> 32
        };

        let mut arena = TreeArena::new(PathBuf::from("/root"), "root");
        let root = arena.root();
        let mut scratch = Vec::new();
        let shared_sizes = [0u64, 4096, 8192, 16384];

        for d in 0..dir_count {
            // Deliberately reuse names that also appear as leaves (possible
            // with lossy/synthetic trees) and shared sizes to exercise exact
            // `(value, name)` ties between dirs and leaves!
            let name = if d % 2 == 0 {
                format!("tie_{d:02}")
            } else {
                format!("dir_{d:02}")
            };
            let mut flags = NodeFlags::new(NodeKind::Directory);
            if next() % 5 == 0 {
                flags.set(NodeFlags::HIDDEN, true);
            }
            let dir_id = arena.add_dir(root, &name, 100, flags, 100);
            let sz = shared_sizes[(next() as usize) % shared_sizes.len()];
            if sz > 0 {
                arena.commit_dir_leaves(
                    dir_id,
                    &[RawLeaf {
                        name: "payload".into(),
                        allocated_bytes: sz,
                        apparent_bytes: sz / 2 + (next() % 17),
                        modified: 100,
                        flags: NodeFlags::new(NodeKind::File),
                        hardlink: None,
                    }],
                    0,
                    &mut scratch,
                );
            }
        }

        let mut leaves = Vec::with_capacity(leaf_count);
        for f in 0..leaf_count {
            let name = if f < dir_count && f % 2 == 0 {
                format!("tie_{f:02}")
            } else {
                format!("leaf_{f:04}")
            };
            let alloc = shared_sizes[(next() as usize) % shared_sizes.len()];
            let app = shared_sizes[(next() as usize) % shared_sizes.len()];
            let mut flags = NodeFlags::new(NodeKind::File);
            if next() % 6 == 0 {
                flags.set(NodeFlags::HIDDEN, true);
            }
            let hardlink = if next() % 7 == 0 {
                Some((1, (next() % 12) + 1))
            } else {
                None
            };
            leaves.push(RawLeaf {
                name,
                allocated_bytes: alloc,
                apparent_bytes: app,
                modified: 100 + (next() % 10).cast_signed(),
                flags,
                hardlink,
            });
        }
        arena.commit_dir_leaves(root, &leaves, 0, &mut scratch);
        arena.finish_building();
        // Exercise synthetic leaf_file_overrides alongside SKIP_STRIDE!
        arena.set_leaf_files(NodeId::leaf(0, 5), 42);
        arena.set_leaf_files(NodeId::leaf(0, 258), 99);

        for dedup in [true, false] {
            for include_hidden in [true, false] {
                arena.aggregate(dedup, include_hidden);
                for metric in [Metric::Bytes, Metric::ApparentBytes, Metric::Files] {
                    arena.sort_children(metric);
                    let expected: Vec<NodeId> = arena.children(root).collect();
                    prop_assert_eq!(expected.len(), dir_count + leaf_count);
                    // Verify every single index matches `children().nth(i)`
                    for (idx, &want) in expected.iter().enumerate() {
                        prop_assert_eq!(
                            arena.child_at(root, idx),
                            Some(want),
                            "mismatch at idx={} dedup={} hidden={} metric={:?}",
                            idx,
                            dedup,
                            include_hidden,
                            metric
                        );
                    }
                    prop_assert_eq!(arena.child_at(root, expected.len()), None);
                }
            }
        }
    }
}
