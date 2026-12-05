//! Run explicitly on an APFS startup disk with purgeable data.
#![cfg(target_os = "macos")]

use std::path::Path;

use disktree_scanner::mounts::{
    capacity_info, check_cache_headroom, volume_uuid,
};

#[test]
#[ignore = "one native CacheDelete query, requires purgeable data"]
fn startup_disk_and_data_share_the_native_headroom_estimate() {
    let root = Path::new("/");
    let data = Path::new("/System/Volumes/Data");
    let uuid = volume_uuid(data).expect("Data volume UUID");
    assert_eq!(volume_uuid(root), Some(uuid));

    let from_root = capacity_info(root, true).unwrap();
    let from_data = capacity_info(data, false).unwrap();
    for space in [from_root, from_data] {
        let important =
            space.important_available.expect("important-usage capacity");
        assert!(important > space.available && important <= space.total);
    }
    let threshold = u64::midpoint(from_data.available, from_data.headline().0);
    assert!(check_cache_headroom(data, threshold).is_ok());
}
