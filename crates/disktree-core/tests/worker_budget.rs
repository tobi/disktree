//! Integration test verifying `disktree-core` scan, projection, reproject, and
//! stamping paths honor `ScanOptions::threads` without initializing Rayon's
//! process-global thread pool.

use std::fs;
use std::sync::Arc;

use disktree_core::scan::{
    ScanOptions, scan, stamp_arena_at, stamp_arena_at_with_threads,
};
use disktree_core::tree::{Metric, Tree};

#[test]
fn core_scan_projection_and_stamping_never_touch_global_rayon_pool() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    for p in 0..30 {
        let parent = root.join(format!("p{p:02}"));
        fs::create_dir_all(&parent).expect("mkdir parent");
        for c in 0..70 {
            fs::create_dir(parent.join(format!("d{c:03}")))
                .expect("mkdir child");
        }
    }
    fs::write(root.join("p00/d000/data.bin"), vec![1u8; 4096]).expect("write");
    fs::write(root.join("p00/d000/.hidden.bin"), vec![2u8; 2048])
        .expect("write hidden");

    let opts = ScanOptions {
        apparent_size: true,
        threads: Some(1),
        ..ScanOptions::default()
    };
    let mut tree = scan(root, opts).expect("scan");
    assert!(tree.arena().dir_count() >= 2048);
    assert_eq!(tree.root().bytes(), 4096 + 2048);

    // Reprojecting hidden / metric / apparent flags must stay off Rayon's
    // global pool (including copy-on-write when another Arc holds the arena).
    let pinned = Arc::clone(tree.arena());
    tree.reproject_with_threads(true, false, true, Metric::Files, Some(1));
    assert_eq!(tree.root().bytes(), 4096);
    tree.reproject_with_threads(true, true, true, Metric::Bytes, Some(2));
    assert_eq!(tree.root().bytes(), 4096 + 2048);

    // Stamping and rebuilding a Tree from a shared arena must stay off Rayon's
    // global pool.
    let stamped_one =
        Arc::new(stamp_arena_at_with_threads(&pinned, 1_700_000_000, Some(1)));
    let rebuilt = Tree::from_arena_with_threads(
        stamped_one,
        true,
        false,
        true,
        Metric::Bytes,
        Some(1),
    );
    assert_eq!(rebuilt.root().bytes(), 4096);

    let stamped_default = Arc::new(stamp_arena_at(&pinned, 1_700_000_001));
    let rebuilt_default =
        Tree::from_arena(stamped_default, true, false, true, Metric::Bytes);
    assert_eq!(rebuilt_default.root().bytes(), 4096);

    assert!(
        rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build_global()
            .is_ok(),
        "disktree-core scan, reproject, stamp, and from_arena must never initialize Rayon's global thread pool"
    );
}
