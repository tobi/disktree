//! Integration tests verifying that worker-thread limits (`ScanOptions::threads`,
//! `RAYON_NUM_THREADS`, and the macOS APFS default worker cap) apply across
//! walking, post-walk aggregation, cache loading, and arena cloning without
//! leaking into Rayon's unbounded global thread pool.
//!
//! Kept in a single integration test binary with one entry point so no sibling
//! test can touch Rayon's process-global thread pool concurrently.

use std::fs;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use disktree_scanner::walk::{
    DirStartHook, WalkConfig, WalkProgress, default_worker_threads,
    walk_parallel,
};
use disktree_scanner::{CachePolicy, ScanOptions, Scanner, StorageMode};

const ENV_CHILD_FLAG: &str = "DISKTREE_TEST_RAYON_ENV_CHILD";
const PARALLEL_DIR_COUNT: usize = 2_100;

fn create_wide_dir_tree(root: &std::path::Path, count: usize) {
    // Spread across 30 parents x 70 subdirs = 2,100+ dirs so aggregation hits
    // the >= 2,048-dir parallel chunk threshold quickly without one giant dir.
    let parents = 30;
    let per_parent = count.div_ceil(parents);
    for p in 0..parents {
        let parent = root.join(format!("p{p:02}"));
        fs::create_dir_all(&parent).expect("mkdir parent");
        for c in 0..per_parent {
            let child = parent.join(format!("d{c:03}"));
            fs::create_dir(&child).expect("mkdir child");
        }
    }
    fs::write(root.join("p00/d000/sample.bin"), vec![7u8; 4096])
        .expect("write sample");
}

fn observe_walk_pool_threads(
    root: &std::path::Path,
    threads: Option<usize>,
) -> (usize, disktree_scanner::WalkOutcome) {
    let max_pool_threads = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&max_pool_threads);
    let on_dir_start: DirStartHook = Arc::new(move |_| {
        seen.fetch_max(rayon::current_num_threads(), Ordering::Relaxed);
    });
    let options = ScanOptions {
        threads,
        ..ScanOptions::default()
    };
    let outcome = walk_parallel(
        root,
        WalkConfig {
            options: &options,
            cancel: Arc::new(AtomicBool::new(false)),
            progress: Arc::new(WalkProgress::default()),
            pause_gate: None,
            skip_oracle: None,
            on_dir_start: Some(on_dir_start),
            on_dir_tally: None,
            on_dir_complete: None,
        },
    )
    .expect("walk_parallel");
    (max_pool_threads.load(Ordering::Relaxed), outcome)
}

#[test]
fn worker_limits_apply_end_to_end_without_touching_global_rayon_pool() {
    // Subprocess mode for testing `RAYON_NUM_THREADS` without mutating the
    // parent process environment (`std::env::set_var` is unsafe in Rust 2024).
    if std::env::var_os(ENV_CHILD_FLAG).is_some() {
        let temp = tempfile::tempdir().expect("tempdir");
        fs::create_dir_all(temp.path().join("a/b")).expect("mkdir");
        fs::write(temp.path().join("a/b/f.bin"), b"hello").expect("write");

        let (observed, _outcome) = observe_walk_pool_threads(temp.path(), None);
        assert_eq!(
            observed, 1,
            "walk_parallel must honor RAYON_NUM_THREADS=1 when ScanOptions::threads is None"
        );
        assert!(
            rayon::ThreadPoolBuilder::new()
                .num_threads(1)
                .build_global()
                .is_ok(),
            "RAYON_NUM_THREADS=1 child walk must not initialize Rayon's global pool"
        );
        return;
    }

    // 1. macOS APFS default worker cap: never exceed 6 workers by default.
    if cfg!(target_os = "macos") {
        assert_eq!(default_worker_threads(18), 6);
        assert_eq!(default_worker_threads(24), 6);
        assert_eq!(default_worker_threads(64), 6);
    } else {
        assert_eq!(default_worker_threads(18), 9);
        assert_eq!(default_worker_threads(64), 32);
    }

    // 2. Child process check for `RAYON_NUM_THREADS=1` with `threads: None`.
    let exe = std::env::current_exe().expect("current test binary");
    let child = Command::new(exe)
        .args([
            "--exact",
            "worker_limits_apply_end_to_end_without_touching_global_rayon_pool",
            "--nocapture",
        ])
        .env(ENV_CHILD_FLAG, "1")
        .env("RAYON_NUM_THREADS", "1")
        .output()
        .expect("spawn child test");
    assert!(
        child.status.success(),
        "RAYON_NUM_THREADS=1 child failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&child.stdout),
        String::from_utf8_lossy(&child.stderr),
    );

    // 3. Large (>= 2,048 dirs) walk, post-walk aggregate, cache reload, and
    //    arena clone must obey `ScanOptions::threads` and NEVER initialize
    //    Rayon's process-global thread pool.
    let temp = tempfile::tempdir().expect("tempdir");
    let tree_root = temp.path().join("wide");
    create_wide_dir_tree(&tree_root, PARALLEL_DIR_COUNT);

    let (observed_one, mut outcome) =
        observe_walk_pool_threads(&tree_root, Some(1));
    assert_eq!(observed_one, 1, "threads: Some(1) must run on 1 worker");
    assert!(outcome.arena.dir_count() >= 2048);

    // Explicit `threads: Some(2)` runs on at most 2 workers.
    let (observed_two, _) = observe_walk_pool_threads(&tree_root, Some(2));
    assert!(
        (1..=2).contains(&observed_two),
        "threads: Some(2) must run on 1..=2 workers, got {observed_two}"
    );

    // Direct clone & aggregate on a >= 2,048-dir arena must not initialize the
    // global Rayon pool.
    let mut cloned = outcome.arena.clone();
    cloned.aggregate(true, true);
    let mut cloned_bounded = outcome.arena.clone_with_threads(Some(2));
    cloned_bounded.aggregate_with_threads(true, true, Some(2));
    assert_eq!(
        cloned.node(cloned.root()).allocated_bytes,
        cloned_bounded.node(cloned_bounded.root()).allocated_bytes
    );
    assert_eq!(
        cloned.node(cloned.root()).files,
        cloned_bounded.node(cloned_bounded.root()).files
    );
    outcome.arena.aggregate(true, true);

    // Nested pool downgrade: inside a 4-thread pool, asking for 1 or 2 workers
    // still respects the narrower cap.
    let nested_observed =
        disktree_scanner::walk::with_worker_pool(Some(4), || {
            disktree_scanner::walk::with_worker_pool(Some(2), || {
                rayon::current_num_threads()
            })
        });
    assert!(
        (1..=2).contains(&nested_observed),
        "nested with_worker_pool(Some(2)) must not exceed 2 workers, got {nested_observed}"
    );

    // Persistent cache store + reload (triggers `CacheDb::load_subtree`
    // aggregation) with `threads: Some(1)`.
    let db_path = temp.path().join("cache.redb");
    let scanner = Scanner::new(
        StorageMode::Persistent {
            path: db_path,
            strict: true,
        },
        CachePolicy {
            min_free_headroom: 0,
            ..CachePolicy::default()
        },
    )
    .expect("scanner");
    let opts_one = ScanOptions {
        threads: Some(1),
        ..ScanOptions::default()
    };
    let policy = CachePolicy {
        min_free_headroom: 0,
        ..CachePolicy::default()
    };
    let live = scanner
        .scan_blocking(&tree_root, opts_one, policy, false)
        .expect("live scan");
    assert_eq!(live.stats.apparent_bytes, 4096);
    let cached = scanner
        .scan_blocking(&tree_root, opts_one, policy, false)
        .expect("cached reload");
    assert_eq!(cached.stats.apparent_bytes, 4096);

    // In-memory cache store + reload (triggers `try_load_cached` clone +
    // aggregate) with `threads: Some(1)`.
    let mem_scanner =
        Scanner::new(StorageMode::InMemory, policy).expect("mem scanner");
    let mem_live = mem_scanner
        .scan_blocking(&tree_root, opts_one, policy, false)
        .expect("mem live");
    assert_eq!(mem_live.stats.apparent_bytes, 4096);
    let mem_cached = mem_scanner
        .scan_blocking(&tree_root, opts_one, policy, false)
        .expect("mem cached");
    assert_eq!(mem_cached.stats.apparent_bytes, 4096);

    // Final ironclad oracle: if ANY path above leaked into Rayon's global
    // thread pool, `build_global()` returns `Err(ThreadPoolBuildError)`.
    assert!(
        rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build_global()
            .is_ok(),
        "walk_parallel, post-walk aggregate, cache reload, and arena clone must never initialize Rayon's global thread pool"
    );
}
