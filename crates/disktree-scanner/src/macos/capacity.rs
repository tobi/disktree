//! Read the public Foundation estimate and identify its writable volume.

use std::ffi::{CString, OsString, c_char, c_int, c_void};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::{Path, PathBuf};
use std::time::Instant;

use core_foundation::base::{CFType, CFTypeRef, TCFType as _};
use core_foundation::error::CFErrorRef;
use core_foundation::number::CFNumber;
use core_foundation::string::CFStringRef;
use core_foundation::url::{CFURL, CFURLRef};

use crate::SpaceInfo;
use crate::capacity::{Sample, Sampler};
use crate::mounts::stat_space;

use super::AttrList;

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFURLVolumeAvailableCapacityForImportantUsageKey: CFStringRef;
    fn CFURLCopyResourcePropertyForKey(
        url: CFURLRef,
        key: CFStringRef,
        value: *mut CFTypeRef,
        error: *mut CFErrorRef,
    ) -> u8;
}

unsafe extern "C" {
    fn getattrlist(
        path: *const c_char,
        attributes: *mut AttrList,
        buffer: *mut c_void,
        length: usize,
        options: u64,
    ) -> c_int;
}

fn read_important_available(path: &Path) -> Option<u64> {
    // Test executables that launch the CLI inherit the raw-only setting.
    if cfg!(test) || std::env::var_os("DISKTREE_RAW_CAPACITY_ONLY").is_some() {
        return None;
    }
    let url = CFURL::from_path(path, true)?;
    let mut value = std::ptr::null();
    // SAFETY: the URL and system-owned key are live, value is writable,
    // and the optional error is declined. Copy returns a retained object.
    let ok = unsafe {
        CFURLCopyResourcePropertyForKey(
            url.as_concrete_TypeRef(),
            kCFURLVolumeAvailableCapacityForImportantUsageKey,
            &raw mut value,
            std::ptr::null_mut(),
        )
    };
    if value.is_null() {
        return None;
    }
    // SAFETY: the non-null Copy result transfers one reference to CFType.
    let value = unsafe { CFType::wrap_under_create_rule(value) };
    if ok == 0 {
        return None;
    }
    u64::try_from(value.downcast_into::<CFNumber>()?.to_i64()?).ok()
}

fn mount_root(path: &Path) -> Option<PathBuf> {
    let stat = rustix::fs::statfs(path).ok()?;
    let root = mount_field(&stat.f_mntonname);
    (!root.is_empty()).then(|| PathBuf::from(root))
}

fn mount_field(field: &[c_char]) -> OsString {
    OsString::from_vec(
        field
            .iter()
            .take_while(|&&byte| byte != 0)
            .map(|&byte| byte as u8)
            .collect(),
    )
}

fn volume_uuid(path: &Path) -> Option<[u8; 16]> {
    // ATTR_VOL_UUID identifies the filesystem across changes in device
    // numbers. A zero UUID does not identify a volume.
    let path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut attrs = AttrList {
        bitmapcount: 5,
        reserved: 0,
        commonattr: 0,
        // ATTR_VOL_INFO is required when asking for any volume attribute.
        volattr: 0x8000_0000 | 0x0004_0000,
        dirattr: 0,
        fileattr: 0,
        forkattr: 0,
    };
    let mut buffer = [0_u8; 20];
    // SAFETY: path is NUL-terminated, the attribute list has the Darwin ABI,
    // and buffer.len() is the exact size of the writable byte buffer.
    let result = unsafe {
        getattrlist(
            path.as_ptr(),
            &raw mut attrs,
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            0,
        )
    };
    if result != 0
        || u32::from_ne_bytes(buffer.get(..4)?.try_into().ok()?) as usize
            != buffer.len()
    {
        return None;
    }
    let uuid = buffer[4..].try_into().ok()?;
    (uuid != [0; 16]).then_some(uuid)
}

const DATA: &str = "/System/Volumes/Data";

pub fn probe_root(path: &Path) -> Option<PathBuf> {
    let root = mount_root(path)?;
    Some(normalize_root(root, mount_root))
}

fn normalize_root(
    root: PathBuf,
    mount: impl FnOnce(&Path) -> Option<PathBuf>,
) -> PathBuf {
    let data = Path::new(DATA);
    if root == Path::new("/") && mount(data).as_deref() == Some(data) {
        data.into()
    } else {
        root
    }
}

pub fn uuid_for(path: &Path) -> Option<[u8; 16]> {
    volume_uuid(&probe_root(path)?)
}

/// Keep the resolved mount even when it has no persistent UUID.
fn mounted_volume(path: &Path) -> (PathBuf, Option<[u8; 16]>) {
    probe_root(path).map_or_else(
        || (path.into(), None),
        |root| {
            let uuid = volume_uuid(&root);
            (root, uuid)
        },
    )
}

/// Raw capacity and mount identity for a removal checkpoint. statvfs
/// returns the live filesystem ID together with its free-block count.
pub fn raw_checkpoint(
    path: &Path,
) -> Option<(SpaceInfo, u64, Option<[u8; 16]>)> {
    let mount = mounted_volume(path);
    let (raw, fsid) = stat_space(&mount.0).ok()?;
    (mounted_volume(path) == mount).then_some((raw, fsid, mount.1))
}

static SAMPLER: Sampler = Sampler::new();

pub fn measure(path: &Path, refresh: bool) -> std::io::Result<SpaceInfo> {
    measure_with(
        &SAMPLER,
        refresh,
        || mounted_volume(path),
        |root| stat_space(root).map(|(space, _)| space),
        read_important_available,
    )
}

fn measure_with(
    sampler: &Sampler,
    refresh: bool,
    mounted: impl Fn() -> (PathBuf, Option<[u8; 16]>),
    read_raw: impl Fn(&Path) -> std::io::Result<SpaceInfo>,
    probe: impl FnOnce(&Path) -> Option<u64>,
) -> std::io::Result<SpaceInfo> {
    let mount = mounted();
    let root = &mount.0;
    let mut raw = read_raw(root)?;
    let Some(uuid) = mount.1 else { return Ok(raw) };
    let estimate =
        sampler.read(uuid, raw.available, refresh, Instant::now, || {
            let reported = probe(root)?;
            let before = raw.available;
            raw = read_raw(root).ok()?;
            if mounted() != mount {
                return None;
            }
            Sample::from_report(before, raw.available, raw.total, reported)
        });
    let current = mounted();
    if current != mount {
        return read_raw(&current.0);
    }
    raw.important_available =
        estimate.filter(|&n| n >= raw.available && n <= raw.total);
    Ok(raw)
}

pub fn invalidate(uuid: [u8; 16]) {
    SAMPLER.invalidate(uuid);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mount_replaced_during_query_returns_the_new_disks_raw_reading() {
        let disk = std::cell::Cell::new(1_u8);
        let cache = Sampler::new();
        let mounted =
            || (PathBuf::from("/Volumes/disk"), Some([disk.get(); 16]));
        let raw = |_: &Path| {
            Ok(SpaceInfo {
                total: 100,
                available: u64::from(disk.get()),
                ..SpaceInfo::default()
            })
        };
        let stale = measure_with(&cache, true, mounted, raw, |_| {
            disk.set(2);
            Some(50)
        })
        .unwrap();
        assert_eq!(stale.headline(), (2, "free"));
        assert_eq!(
            measure_with(&cache, true, mounted, raw, |_| Some(30))
                .unwrap()
                .headline(),
            (30, "available")
        );
        disk.set(1);
        assert_eq!(
            measure_with(&cache, true, mounted, raw, |_| panic!(
                "budget reset on swap"
            ))
            .unwrap()
            .headline(),
            (1, "free")
        );
    }

    #[test]
    fn startup_quota_uses_data_for_both_raw_checkpoints_and_foundation() {
        let data = Path::new(DATA);
        let mounted = || {
            (
                normalize_root("/".into(), |_| Some(data.into())),
                Some([1; 16]),
            )
        };
        let raw = |root: &Path| {
            Ok(SpaceInfo {
                available: if root == data { 20 } else { 100 },
                total: 100,
                ..SpaceInfo::default()
            })
        };
        let result =
            measure_with(&Sampler::new(), true, mounted, raw, |root| {
                assert_eq!(root, data);
                Some(50)
            })
            .unwrap();
        assert_eq!(result.available, 20);
        assert_eq!(result.headline(), (50, "available"));
    }

    #[test]
    fn only_the_startup_mount_group_shares_a_probe_root() {
        let data = Path::new(DATA);
        for root in ["/", DATA, "/Volumes/External"] {
            let normalized = normalize_root(root.into(), |_| Some(data.into()));
            assert_eq!(
                normalized,
                if root == "/" { data } else { Path::new(root) }
            );
        }
        assert_eq!(
            normalize_root("/".into(), |_| Some("/".into())),
            Path::new("/")
        );
    }
}
