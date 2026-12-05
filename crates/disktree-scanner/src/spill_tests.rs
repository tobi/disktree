//! Fallback, budget, copy-on-write and differential property tests for
//! bounded-write ephemeral disk spilling in `disktree-scanner`.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use proptest::prelude::*;

use crate::spill::{SpillBudget, SpillFallback, SpillPolicy, fault};
use crate::tree::{NodeFlags, NodeId, RawLeaf, TreeArena};
use crate::types::{Metric, NodeKind, ScanOptions, SpaceInfo};
use crate::walk::{WalkConfig, WalkProgress, walk_parallel};

fn ample_space() -> SpaceInfo {
    SpaceInfo {
        total: 100 * 1024 * 1024 * 1024,
        free: 50 * 1024 * 1024 * 1024,
        available: 50 * 1024 * 1024 * 1024,
        important_available: None,
    }
}

fn zero_space() -> SpaceInfo {
    SpaceInfo {
        total: 100 * 1024 * 1024 * 1024,
        free: 0,
        available: 0,
        important_available: None,
    }
}

fn permissive_budget(
    min_spill_bytes: u64,
    max_write_bytes: u64,
    spill_sealed_nodes: bool,
) -> SpillBudget {
    SpillBudget {
        min_spill_bytes,
        max_write_bytes,
        min_free_bytes: 1024 * 1024,
        min_free_percent: 1,
        max_free_divisor: 10,
        spill_sealed_nodes,
        dir: None,
    }
}

fn assert_arenas_equal(actual: &TreeArena, expected: &TreeArena) {
    assert_eq!(actual.len(), expected.len());
    assert_eq!(actual.dir_count(), expected.dir_count());
    assert_subtrees_equal(actual, actual.root(), expected, expected.root());
}

fn assert_subtrees_equal(
    actual: &TreeArena,
    a_id: NodeId,
    expected: &TreeArena,
    e_id: NodeId,
) {
    let an = actual.node(a_id);
    let en = expected.node(e_id);
    assert_eq!(actual.name(a_id), expected.name(e_id));
    assert_eq!(an.kind(), en.kind());
    assert_eq!(an.allocated_bytes, en.allocated_bytes);
    assert_eq!(an.apparent_bytes, en.apparent_bytes);
    assert_eq!(
        an.effective_allocated_bytes(),
        en.effective_allocated_bytes()
    );
    assert_eq!(an.effective_apparent_bytes(), en.effective_apparent_bytes());
    assert_eq!(an.files, en.files);
    assert_eq!(an.dirs, en.dirs);
    assert_eq!(an.modified, en.modified);
    assert_eq!(an.read_error(), en.read_error());
    assert_eq!(an.hidden(), en.hidden());

    let a_kids: Vec<NodeId> = actual.children(a_id).collect();
    let e_kids: Vec<NodeId> = expected.children(e_id).collect();
    assert_eq!(a_kids.len(), e_kids.len());
    for (ac, ec) in a_kids.into_iter().zip(e_kids) {
        assert_subtrees_equal(actual, ac, expected, ec);
    }
}

fn build_rich_arena(policy: SpillPolicy, groups: usize) -> TreeArena {
    let mut arena =
        TreeArena::with_spill_policy(PathBuf::from("/root"), "root", policy);
    let root = arena.root();
    let mut scratch = Vec::new();
    for group in 0..groups {
        let dir_name = format!("dir-{group:04}");
        let mut dir_flags = NodeFlags::new(NodeKind::Directory);
        if group % 7 == 0 {
            dir_flags.set(NodeFlags::HIDDEN, true);
        }
        let group_i64 = i64::try_from(group).expect("group fits in i64");
        let dir_id = arena.add_dir(
            root,
            &dir_name,
            1_700_000_000 + group_i64,
            dir_flags,
            0,
        );
        let mut leaves = Vec::with_capacity(6);
        let shared_size = 4096 + (group as u64 % 5) * 4096;
        leaves.push(RawLeaf {
            name: format!("shared-{group}-é🦀.bin"),
            allocated_bytes: shared_size,
            apparent_bytes: shared_size + 123,
            modified: 1_700_000_000 + group_i64,
            flags: NodeFlags::new(NodeKind::File),
            hardlink: Some((7, (group as u64 % 8) + 1)),
        });
        leaves.push(RawLeaf {
            name: format!("partial-{group}.dat"),
            allocated_bytes: 8192,
            apparent_bytes: 7900,
            modified: 1_700_000_050 + group_i64,
            flags: NodeFlags::new(NodeKind::File),
            hardlink: None,
        });
        let mut hidden_flags = NodeFlags::new(NodeKind::File);
        hidden_flags.set(NodeFlags::HIDDEN, true);
        leaves.push(RawLeaf {
            name: format!(".dot-{group}.cfg"),
            allocated_bytes: 512,
            apparent_bytes: 42 + group as u64,
            modified: 1_650_000_000,
            flags: hidden_flags,
            hardlink: None,
        });
        leaves.push(RawLeaf {
            name: format!("plain-{group}-αβγ.txt"),
            allocated_bytes: 4096,
            apparent_bytes: 512 + group as u64,
            modified: 0,
            flags: NodeFlags::new(NodeKind::File),
            hardlink: None,
        });
        leaves.push(RawLeaf {
            name: "common-name.log".to_owned(),
            allocated_bytes: 4096,
            apparent_bytes: 100,
            modified: 1_710_000_000,
            flags: NodeFlags::new(NodeKind::File),
            hardlink: None,
        });
        arena.commit_dir_leaves(dir_id, &leaves, 0, &mut scratch);
    }
    arena.finish_building();
    arena.aggregate(true, true);
    arena.sort_children(Metric::Bytes);
    arena.seal_cold_buffers();
    arena
}

#[test]
fn zero_bytes_free_fallback_writes_nothing_and_matches_oracle() {
    let oracle = build_rich_arena(SpillPolicy::Off, 40);
    let budget = permissive_budget(0, 128 * 1024 * 1024, true);

    let spilled = fault::with(fault::Plan::space(zero_space()), || {
        build_rich_arena(SpillPolicy::Bounded(budget), 40)
    });

    let stats = spilled.spill_stats();
    assert_eq!(stats.bytes_written, 0);
    assert_eq!(stats.spilled_bytes(), 0);
    assert_eq!(stats.fallback, Some(SpillFallback::LowFreeSpace));
    assert_arenas_equal(&spilled, &oracle);
}

#[test]
fn real_walk_with_zero_bytes_free_behaves_like_off() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(dir.path().join("alpha/beta")).expect("mkdir");
    std::fs::write(dir.path().join("alpha/one.txt"), b"hello world")
        .expect("write");
    std::fs::write(dir.path().join("alpha/beta/two.bin"), vec![7u8; 4096])
        .expect("write");

    let run = |spill: SpillPolicy| {
        let options = ScanOptions {
            spill,
            ..ScanOptions::default()
        };
        walk_parallel(
            dir.path(),
            WalkConfig {
                options: &options,
                cancel: Arc::new(AtomicBool::new(false)),
                progress: Arc::new(WalkProgress::default()),
                pause_gate: None,
                skip_oracle: None,
                on_dir_start: None,
                on_dir_tally: None,
                on_dir_complete: None,
            },
        )
        .expect("walk")
        .arena
    };

    let oracle = run(SpillPolicy::Off);
    let budget = permissive_budget(0, 64 * 1024 * 1024, true);
    let zero_arena =
        fault::with_global(fault::Plan::space(zero_space()), || {
            run(SpillPolicy::Bounded(budget))
        });

    let stats = zero_arena.spill_stats();
    assert_eq!(stats.bytes_written, 0);
    assert_eq!(stats.spilled_bytes(), 0);
    assert_eq!(stats.fallback, Some(SpillFallback::LowFreeSpace));
    assert_arenas_equal(&zero_arena, &oracle);
}

#[test]
fn mid_scan_enospc_rolls_back_stage1_to_ram_and_matches_oracle() {
    let dir_count = 160usize;
    let leaves_per_dir = 800usize;
    let build = |policy: SpillPolicy| {
        let mut arena = TreeArena::with_spill_policy(
            PathBuf::from("/root"),
            "root",
            policy,
        );
        let root = arena.root();
        let mut scratch = Vec::new();
        for d in 0..dir_count {
            let dir_id = arena.add_dir(
                root,
                &format!("dir-{d:04}"),
                0,
                NodeFlags::new(NodeKind::Directory),
                0,
            );
            let mut batch = Vec::with_capacity(leaves_per_dir);
            for i in 0..leaves_per_dir {
                let id = d * leaves_per_dir + i;
                batch.push(RawLeaf {
                    name: format!(
                        "entry-{id:07}-xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"
                    ),
                    allocated_bytes: (id % 1024) as u64 + 1,
                    apparent_bytes: (id % 2048) as u64 + 1,
                    modified: 0,
                    flags: NodeFlags::new(NodeKind::File),
                    hardlink: None,
                });
            }
            arena.commit_dir_leaves(dir_id, &batch, 0, &mut scratch);
        }
        arena.finish_building();
        arena.aggregate(true, true);
        arena.sort_children(Metric::Bytes);
        arena.seal_cold_buffers();
        arena
    };

    let oracle = build(SpillPolicy::Off);
    let budget = permissive_budget(64 * 1024, 64 * 1024 * 1024, true);

    // Allow the first 4 MiB leaf chunk to commit, then fail the next write
    // with ENOSPC.
    let mut plan = fault::Plan::fail_write_after(4 * 1024 * 1024 + 64 * 1024);
    plan.space = Some(ample_space());
    let recovered = fault::with(plan, || build(SpillPolicy::Bounded(budget)));

    let stats = recovered.spill_stats();
    assert!(
        stats.bytes_written >= 3 * 1024 * 1024,
        "expected first leaf chunk to write before ENOSPC rollback, got {}",
        stats.bytes_written
    );
    assert_eq!(
        stats.nodes_spilled_bytes, 0,
        "rollback must close unlinked file and hold leaf chunks in RAM"
    );
    assert_eq!(stats.names_spilled_bytes, 0);
    assert_eq!(stats.fallback, Some(SpillFallback::IoError));
    assert_arenas_equal(&recovered, &oracle);
}

#[test]
fn open_failure_and_missing_dir_fall_back_to_ram() {
    let oracle = build_rich_arena(SpillPolicy::Off, 20);

    let budget_open = permissive_budget(0, 64 * 1024 * 1024, true);
    let mut open_plan = fault::Plan::fail_open();
    open_plan.space = Some(ample_space());
    let failed_open = fault::with(open_plan, || {
        build_rich_arena(SpillPolicy::Bounded(budget_open), 20)
    });
    assert_eq!(failed_open.spill_stats().bytes_written, 0);
    assert_eq!(
        failed_open.spill_stats().fallback,
        Some(SpillFallback::IoError)
    );
    assert_arenas_equal(&failed_open, &oracle);

    let mut budget_dir = permissive_budget(0, 64 * 1024 * 1024, true);
    budget_dir.dir = Some(PathBuf::from(
        "/nonexistent/disktree-spill-directory-does-not-exist",
    ));
    let missing_dir = build_rich_arena(SpillPolicy::Bounded(budget_dir), 20);
    assert_eq!(missing_dir.spill_stats().bytes_written, 0);
    assert_eq!(
        missing_dir.spill_stats().fallback,
        Some(SpillFallback::IoError)
    );
    assert_arenas_equal(&missing_dir, &oracle);
}

#[test]
fn tight_write_budget_caps_total_writes_and_matches_oracle() {
    let oracle = build_rich_arena(SpillPolicy::Off, 80);
    let cap = 2000u64;
    let budget = permissive_budget(512, cap, true);
    let arena = fault::with(fault::Plan::space(ample_space()), || {
        build_rich_arena(SpillPolicy::Bounded(budget), 80)
    });

    let stats = arena.spill_stats();
    assert!(stats.bytes_written <= cap);
    assert_arenas_equal(&arena, &oracle);
}

#[test]
fn full_two_stage_spill_supports_clone_sort_and_leaves_no_files_on_disk() {
    let spill_dir = tempfile::tempdir().expect("spill dir");
    let mut oracle = build_rich_arena(SpillPolicy::Off, 60);
    let mut budget = permissive_budget(0, 64 * 1024 * 1024, true);
    budget.dir = Some(spill_dir.path().to_path_buf());

    let arena = fault::with(fault::Plan::space(ample_space()), || {
        build_rich_arena(SpillPolicy::Bounded(budget), 60)
    });

    let stats = arena.spill_stats();
    assert_eq!(stats.fallback, None);
    assert!(
        stats.bytes_written > 0,
        "expected non-zero spill bytes written"
    );
    assert!(
        stats.nodes_spilled_bytes > 0,
        "expected dirs/leaves to be spilled"
    );
    assert!(
        stats.names_spilled_bytes > 0,
        "expected name buffers to be spilled"
    );

    // Unlinked ephemeral files leave zero directory entries in spill_dir even
    // while the arena is still alive on Unix; on Windows, DELETE_ON_CLOSE
    // removes the directory entry when the final handle closes on drop.
    #[cfg(not(windows))]
    {
        let leftover = std::fs::read_dir(spill_dir.path())
            .expect("read spill_dir")
            .count();
        assert_eq!(leftover, 0, "ephemeral spill files must be unlinked");
    }

    assert_arenas_equal(&arena, &oracle);

    // Cloning shares read-only mappings with zero extra writes while leaving
    // the original intact.
    let mut copy = arena.clone();
    assert_eq!(copy.spill_stats(), stats);
    assert_eq!(arena.spill_stats(), stats);

    // Copy-on-write mutation via sort_children + toggle hidden/dedup writes
    // zero extra bytes to disk and matches the in-RAM oracle.
    for (dedup, hidden, metric) in [
        (true, true, Metric::Files),
        (true, true, Metric::ApparentBytes),
        (false, false, Metric::Bytes),
        (true, false, Metric::Files),
    ] {
        copy.aggregate(dedup, hidden);
        copy.sort_children(metric);
        oracle.aggregate(dedup, hidden);
        oracle.sort_children(metric);
        assert_eq!(copy.spill_stats().bytes_written, stats.bytes_written);
        assert_arenas_equal(&copy, &oracle);
    }

    drop(copy);
    drop(arena);
    let leftover_after_drop = std::fs::read_dir(spill_dir.path())
        .expect("read spill_dir after drop")
        .count();
    assert_eq!(
        leftover_after_drop, 0,
        "all ephemeral spill files must be gone after drop"
    );
}

#[test]
fn record_hardlink_works_on_stage1_staged_chunk() {
    let spill_dir = tempfile::tempdir().expect("spill dir");
    let mut budget = permissive_budget(1, 64 * 1024 * 1024, false);
    budget.dir = Some(spill_dir.path().to_path_buf());

    fault::with(fault::Plan::space(ample_space()), || {
        let mut arena = TreeArena::with_spill_policy(
            PathBuf::from("/staged-hl"),
            "staged-hl",
            SpillPolicy::Bounded(budget),
        );
        let root = arena.root();
        let mut scratch = Vec::new();
        let mut first_dir = None;
        // Write > 4 MiB of unique leaf blocks so chunk 0 stages to Stage 1.
        for g in 0..160u32 {
            let d = arena.add_dir(
                root,
                &format!("g{g:04}"),
                1_700_000_000,
                NodeFlags::new(NodeKind::Directory),
                0,
            );
            if first_dir.is_none() {
                first_dir = Some(d);
            }
            let leaves: Vec<RawLeaf> = (0..600)
                .map(|i| RawLeaf {
                    name: format!("uniq-{g:04}-{i:04}-payload-abcdef.bin"),
                    allocated_bytes: 4096,
                    apparent_bytes: 4096,
                    modified: 1_700_000_000,
                    flags: NodeFlags::new(NodeKind::File),
                    hardlink: None,
                })
                .collect();
            arena.commit_dir_leaves(d, &leaves, 0, &mut scratch);
        }
        let target_dir = first_dir.expect("first dir");
        let leaf0 = NodeId::leaf(target_dir.dir_index(), 0);
        let leaf1 = NodeId::leaf(target_dir.dir_index(), 1);
        arena.record_hardlink(leaf0, 9, 42);
        arena.record_hardlink(leaf1, 9, 42);
        arena.finish_building();
        arena.aggregate(true, true);
        let with_dedup = arena.node(target_dir).allocated_bytes;
        arena.aggregate(false, true);
        let without_dedup = arena.node(target_dir).allocated_bytes;
        assert_eq!(without_dedup - with_dedup, 4096);
    });
}

#[derive(Clone, Debug)]
struct GenEntry {
    name: String,
    alloc: u64,
    apparent: u64,
    dir_slot: u8,
    hidden: bool,
    hardlink_group: Option<u64>,
}

fn gen_entry() -> impl Strategy<Value = GenEntry> {
    (
        prop_oneof!["[a-zA-Z0-9._-]{1,24}", "[a-z]{1,8}é🦀[a-z]{1,6}"],
        0u64..100_000,
        0u64..100_000,
        0u8..8,
        any::<bool>(),
        prop_oneof![Just(None), (1u64..10).prop_map(Some)],
    )
        .prop_map(
            |(name, alloc, apparent, dir_slot, hidden, hardlink_group)| {
                GenEntry {
                    name,
                    alloc,
                    apparent,
                    dir_slot,
                    hidden,
                    hardlink_group,
                }
            },
        )
}

fn build_from_gen(policy: SpillPolicy, entries: &[GenEntry]) -> TreeArena {
    let mut arena =
        TreeArena::with_spill_policy(PathBuf::from("/root"), "root", policy);
    let root = arena.root();
    let mut buckets: [Vec<RawLeaf>; 8] = std::array::from_fn(|_| Vec::new());
    for item in entries {
        let mut flags = NodeFlags::new(NodeKind::File);
        flags.set(NodeFlags::HIDDEN, item.hidden || item.name.starts_with('.'));
        buckets[item.dir_slot as usize].push(RawLeaf {
            name: item.name.clone(),
            allocated_bytes: item.alloc,
            apparent_bytes: item.apparent,
            modified: 1_700_000_000,
            flags,
            hardlink: item.hardlink_group.map(|ino| (3, ino)),
        });
    }
    let mut scratch = Vec::new();
    for (slot, leaves) in buckets.into_iter().enumerate() {
        let dir_id = arena.add_dir(
            root,
            &format!("d{slot}"),
            0,
            NodeFlags::new(NodeKind::Directory),
            0,
        );
        arena.commit_dir_leaves(dir_id, &leaves, 0, &mut scratch);
    }
    arena.finish_building();
    arena.aggregate(true, true);
    arena.sort_children(Metric::Bytes);
    arena.seal_cold_buffers();
    arena
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 64,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn proptest_differential_spill_matches_ram_oracle(
        entries in prop::collection::vec(gen_entry(), 1..150),
        min_spill in prop_oneof![Just(0u64), Just(512u64), Just(4096u64), Just(1_000_000u64)],
        max_write in prop_oneof![Just(0u64), Just(256u64), Just(1500u64), Just(16_384u64), Just(4 * 1024 * 1024u64)],
        spill_nodes in any::<bool>(),
    ) {
        let mut oracle = build_from_gen(SpillPolicy::Off, &entries);
        let budget = permissive_budget(min_spill, max_write, spill_nodes);
        let mut candidate = fault::with(
            fault::Plan::space(ample_space()),
            || build_from_gen(SpillPolicy::Bounded(budget.clone()), &entries),
        );

        let stats = candidate.spill_stats();
        prop_assert!(
            stats.bytes_written <= budget.max_write_bytes,
            "wrote {} > cap {}",
            stats.bytes_written,
            budget.max_write_bytes
        );
        assert_arenas_equal(&candidate, &oracle);

        let written_before = candidate.spill_stats().bytes_written;
        candidate.sort_children(Metric::Files);
        oracle.sort_children(Metric::Files);
        prop_assert_eq!(candidate.spill_stats().bytes_written, written_before);
        assert_arenas_equal(&candidate, &oracle);
    }

    #[test]
    fn stateful_spill_model_with_mutations_and_faults_matches_oracle(
        entries in prop::collection::vec(gen_entry(), 1..80),
        min_spill in prop_oneof![Just(0u64), Just(512u64), Just(4096u64)],
        max_write in prop_oneof![Just(0u64), Just(512u64), Just(4096u64), Just(65_536u64)],
        free_gib in prop_oneof![Just(0u64), Just(3u64), Just(10u64), Just(100u64)],
        spill_nodes in any::<bool>(),
        fail_after in prop_oneof![Just(None), Just(Some(0usize)), Just(Some(1024usize))],
        ops in prop::collection::vec(0_u8..6, 1..10),
    ) {
        let gib = 1024_u64 * 1024 * 1024;
        let space = SpaceInfo {
            total: 200 * gib,
            free: free_gib * gib,
            available: free_gib * gib,
            important_available: None,
        };
        let budget = SpillBudget {
            min_spill_bytes: min_spill,
            max_write_bytes: max_write,
            min_free_bytes: 4 * gib,
            min_free_percent: 5,
            max_free_divisor: 10,
            spill_sealed_nodes: spill_nodes,
            dir: None,
        };
        let mut plan = fault::Plan::space(space);
        plan.fail_write_after = fail_after;

        let mut oracle = build_from_gen(SpillPolicy::Off, &entries);
        let mut candidate = fault::with(plan.clone(), || {
            build_from_gen(SpillPolicy::Bounded(budget.clone()), &entries)
        });

        let stats = candidate.spill_stats();
        prop_assert!(stats.bytes_written <= budget.max_write_bytes);
        if space.available < budget.min_free_bytes {
            prop_assert_eq!(stats.bytes_written, 0);
            prop_assert_eq!(stats.spilled_bytes(), 0);
        }
        assert_arenas_equal(&candidate, &oracle);

        for op in ops {
            let written_before = candidate.spill_stats().bytes_written;
            match op {
                0 => {
                    candidate.sort_children(Metric::Files);
                    oracle.sort_children(Metric::Files);
                    prop_assert_eq!(candidate.spill_stats().bytes_written, written_before);
                }
                1 => {
                    candidate.sort_children(Metric::ApparentBytes);
                    oracle.sort_children(Metric::ApparentBytes);
                    prop_assert_eq!(candidate.spill_stats().bytes_written, written_before);
                }
                2 => {
                    candidate.aggregate(true, false);
                    candidate.sort_children(Metric::Bytes);
                    oracle.aggregate(true, false);
                    oracle.sort_children(Metric::Bytes);
                    prop_assert_eq!(candidate.spill_stats().bytes_written, written_before);
                }
                3 => {
                    candidate.aggregate(false, true);
                    candidate.sort_children(Metric::Bytes);
                    oracle.aggregate(false, true);
                    oracle.sort_children(Metric::Bytes);
                    prop_assert_eq!(candidate.spill_stats().bytes_written, written_before);
                }
                4 => {
                    let cloned_c = candidate.clone();
                    let cloned_o = oracle.clone();
                    prop_assert_eq!(cloned_c.spill_stats(), candidate.spill_stats());
                    assert_arenas_equal(&cloned_c, &cloned_o);
                }
                _ => {
                    fault::with(plan.clone(), || {
                        candidate.seal_cold_buffers();
                    });
                    prop_assert!(
                        candidate.spill_stats().bytes_written <= budget.max_write_bytes
                    );
                }
            }
            assert_arenas_equal(&candidate, &oracle);
        }
    }
}

#[test]
fn clone_on_stage1_staged_arena_preserves_all_entries_and_cursor() {
    let spill_dir = tempfile::tempdir().expect("spill dir");
    let mut budget = permissive_budget(0, 64 * 1024 * 1024, true);
    budget.dir = Some(spill_dir.path().to_path_buf());

    let push_batch = |arena: &mut TreeArena, start_dir: usize, count: usize| {
        let root = arena.root();
        let mut scratch = Vec::new();
        for d in start_dir..start_dir + count {
            let dir_id = arena.add_dir(
                root,
                &format!("stage1_dir_{d:04}"),
                1_700_000_000,
                NodeFlags::new(NodeKind::Directory),
                1_700_000_000,
            );
            let leaves: Vec<RawLeaf> = (0..120)
                .map(|f| RawLeaf {
                    name: format!("uniq_stage1_{d:04}_{f:04}_payload.bin"),
                    allocated_bytes: 4096 * (f as u64 + 1),
                    apparent_bytes: 1000 * (f as u64 + 1),
                    modified: 1_700_000_000 + f as i64,
                    flags: NodeFlags::new(NodeKind::File),
                    hardlink: None,
                })
                .collect();
            arena.commit_dir_leaves(dir_id, &leaves, 0, &mut scratch);
        }
    };

    let (mut mid_oracle, mut full_oracle) = {
        let mut o = TreeArena::new(PathBuf::from("/root"), "root");
        push_batch(&mut o, 0, 1200);
        let mut mid = o.clone();
        mid.finish_building();
        mid.aggregate(true, true);
        mid.sort_children(Metric::Bytes);

        push_batch(&mut o, 1200, 300);
        o.finish_building();
        o.aggregate(true, true);
        o.sort_children(Metric::Bytes);
        (mid, o)
    };

    let (mut mid_cloned, mut full_spilled) =
        fault::with(fault::Plan::space(ample_space()), || {
            let mut arena = TreeArena::with_spill_policy(
                PathBuf::from("/root"),
                "root",
                SpillPolicy::Bounded(budget),
            );
            // >4 MiB of unique leaves stages at least chunk 0 to disk.
            push_batch(&mut arena, 0, 1200);
            let mut cloned = arena.clone();
            cloned.finish_building();
            cloned.aggregate(true, true);
            cloned.sort_children(Metric::Bytes);

            // Continue writing to original after cloning; file cursor must
            // remain intact for subsequent Stage 1 chunks!
            push_batch(&mut arena, 1200, 300);
            arena.finish_building();
            arena.aggregate(true, true);
            arena.sort_children(Metric::Bytes);
            arena.seal_cold_buffers();
            (cloned, arena)
        });

    assert_arenas_equal(&mid_cloned, &mid_oracle);
    assert_arenas_equal(&full_spilled, &full_oracle);
    assert!(full_spilled.spill_stats().nodes_spilled_bytes > 0);
    // Re-sorting the cloned arena must also match the oracle.
    mid_cloned.sort_children(Metric::ApparentBytes);
    mid_oracle.sort_children(Metric::ApparentBytes);
    assert_arenas_equal(&mid_cloned, &mid_oracle);
    full_spilled.sort_children(Metric::Files);
    full_oracle.sort_children(Metric::Files);
    assert_arenas_equal(&full_spilled, &full_oracle);
}

#[test]
fn stage2_uses_remaining_budget_after_stage1_budget_reached() {
    let spill_dir = tempfile::tempdir().expect("spill dir");
    let cap = 2 * 1024 * 1024_u64; // 2 MiB: smaller than a 4 MiB leaf chunk
    let mut budget = permissive_budget(0, cap, true);
    budget.dir = Some(spill_dir.path().to_path_buf());

    let build = |policy: SpillPolicy| {
        let mut arena = TreeArena::with_spill_policy(
            PathBuf::from("/root"),
            "root",
            policy,
        );
        let root = arena.root();
        let mut scratch = Vec::new();
        for d in 0..1200 {
            let dir_id = arena.add_dir(
                root,
                &format!("budget_dir_{d:04}"),
                1_700_000_000,
                NodeFlags::new(NodeKind::Directory),
                1_700_000_000,
            );
            let leaves: Vec<RawLeaf> = (0..120)
                .map(|f| RawLeaf {
                    name: format!("uniq_budget_{d:04}_{f:04}_payload.bin"),
                    allocated_bytes: 4096,
                    apparent_bytes: 1000,
                    modified: 1_700_000_000,
                    flags: NodeFlags::new(NodeKind::File),
                    hardlink: None,
                })
                .collect();
            arena.commit_dir_leaves(dir_id, &leaves, 0, &mut scratch);
        }
        arena.finish_building();
        arena.aggregate(true, true);
        arena.sort_children(Metric::Bytes);
        arena.seal_cold_buffers();
        arena
    };

    let oracle = build(SpillPolicy::Off);
    let spilled = fault::with(fault::Plan::space(ample_space()), || {
        build(SpillPolicy::Bounded(budget))
    });

    let stats = spilled.spill_stats();
    assert!(
        stats.bytes_written <= cap,
        "must stay within 2 MiB budget, wrote {}",
        stats.bytes_written
    );
    assert!(
        stats.spilled_bytes() > 0,
        "Stage 2 should still spill dirs/names that fit within remaining 2 MiB budget"
    );
    assert_eq!(stats.fallback, Some(SpillFallback::BudgetReached));
    assert_arenas_equal(&spilled, &oracle);
}

#[test]
fn scaling_stage1_maybe_spill_chunk_visits_stay_linear() {
    use crate::spill::MAYBE_SPILL_CHUNK_VISITS;

    let measure = |dirs: usize| -> usize {
        let spill_dir = tempfile::tempdir().expect("spill dir");
        // High min_spill_bytes so chunks accumulate across multiple calls
        // without opening the file — exercises `maybe_spill` chunk counting!
        let mut budget =
            permissive_budget(1024 * 1024 * 1024, 64 * 1024 * 1024, false);
        budget.dir = Some(spill_dir.path().to_path_buf());
        MAYBE_SPILL_CHUNK_VISITS.set(0);
        let _arena = fault::with(fault::Plan::space(ample_space()), || {
            let mut arena = TreeArena::with_spill_policy(
                PathBuf::from("/root"),
                "root",
                SpillPolicy::Bounded(budget),
            );
            let root = arena.root();
            let mut scratch = Vec::new();
            for d in 0..dirs {
                let dir_id = arena.add_dir(
                    root,
                    &format!("scale_dir_{d:04}"),
                    1_700_000_000,
                    NodeFlags::new(NodeKind::Directory),
                    1_700_000_000,
                );
                let leaves: Vec<RawLeaf> = (0..200)
                    .map(|f| RawLeaf {
                        name: format!("uniq_scale_{d:04}_{f:04}_file.dat"),
                        allocated_bytes: 4096,
                        apparent_bytes: 1000,
                        modified: 1_700_000_000,
                        flags: NodeFlags::new(NodeKind::File),
                        hardlink: None,
                    })
                    .collect();
                arena.commit_dir_leaves(dir_id, &leaves, 0, &mut scratch);
            }
            arena
        });
        MAYBE_SPILL_CHUNK_VISITS.get()
    };

    let v1 = measure(800);
    let v2 = measure(1600);
    let v4 = measure(3200);
    assert!(v1 >= 1 && v2 >= v1 && v4 >= v2);
    assert!(
        v4 <= v1 * 5,
        "maybe_spill chunk visits must scale linearly: {v1} -> {v2} -> {v4}"
    );
}
