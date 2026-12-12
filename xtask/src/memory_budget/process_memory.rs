//! Cross-platform process peak memory sampling.
//!
//! Each measurement runs in a fresh subprocess so the OS lifetime peak metric
//! (`VmHWM` on Linux, `ri_lifetime_max_phys_footprint` on macOS,
//! `PeakWorkingSetSize` on Windows) reflects only that single scan.

/// Process memory reading captured at the end of an isolated worker run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemorySample {
    pub peak_bytes: u64,
    pub current_bytes: u64,
    pub metric: &'static str,
}

/// Parse a `Key: <N> kB` line from Linux `/proc/self/status`.
#[cfg(any(target_os = "linux", test))]
#[must_use]
pub fn parse_proc_status_kib(status: &str, key: &str) -> Option<u64> {
    status.lines().find_map(|line| {
        let rest = line.strip_prefix(key)?;
        rest.split_whitespace().next()?.parse::<u64>().ok()
    })
}

/// Sample peak and current process memory for the running process.
#[cfg(target_os = "linux")]
pub fn sample() -> Result<MemorySample, String> {
    let status = std::fs::read_to_string("/proc/self/status")
        .map_err(|err| format!("read /proc/self/status: {err}"))?;
    let peak_kib = parse_proc_status_kib(&status, "VmHWM:")
        .ok_or_else(|| "VmHWM missing from /proc/self/status".to_owned())?;
    let current_kib =
        parse_proc_status_kib(&status, "VmRSS:").unwrap_or(peak_kib);
    Ok(MemorySample {
        peak_bytes: peak_kib.saturating_mul(1024),
        current_bytes: current_kib.saturating_mul(1024),
        metric: "VmHWM",
    })
}

/// Sample peak and current process physical footprint on macOS.
#[cfg(target_os = "macos")]
#[allow(
    unsafe_code,
    reason = "proc_pid_rusage is a Darwin syscall not wrapped by std"
)]
pub fn sample() -> Result<MemorySample, String> {
    // SAFETY: `rusage_info_v4` is a plain C struct; zero-initialization is valid.
    let mut info: libc::rusage_info_v4 = unsafe { std::mem::zeroed() };
    let pid = i32::try_from(std::process::id())
        .map_err(|err| format!("pid overflows i32: {err}"))?;
    // SAFETY: `info` is valid for writes of `rusage_info_v4` matching
    // `RUSAGE_INFO_V4` for the current process ID.
    let status = unsafe {
        libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V4, (&raw mut info).cast())
    };
    if status != 0 {
        return Err(format!(
            "proc_pid_rusage failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(MemorySample {
        peak_bytes: info.ri_lifetime_max_phys_footprint,
        current_bytes: info.ri_phys_footprint,
        metric: "phys_footprint",
    })
}

/// Sample peak and current process working set on Windows.
#[cfg(windows)]
#[allow(
    unsafe_code,
    reason = "K32GetProcessMemoryInfo is a Win32 API not wrapped by std"
)]
pub fn sample() -> Result<MemorySample, String> {
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    let mut counters = PROCESS_MEMORY_COUNTERS::default();
    let cb = u32::try_from(std::mem::size_of::<PROCESS_MEMORY_COUNTERS>())
        .map_err(|err| format!("counters size overflows u32: {err}"))?;
    // SAFETY: `GetCurrentProcess` returns the current-process pseudo-handle and
    // `counters` is a valid buffer of `cb` bytes.
    let ok = unsafe {
        K32GetProcessMemoryInfo(GetCurrentProcess(), &raw mut counters, cb)
    };
    if ok == 0 {
        return Err(format!(
            "K32GetProcessMemoryInfo failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(MemorySample {
        peak_bytes: u64::try_from(counters.PeakWorkingSetSize)
            .unwrap_or(u64::MAX),
        current_bytes: u64::try_from(counters.WorkingSetSize)
            .unwrap_or(u64::MAX),
        metric: "PeakWorkingSetSize",
    })
}

/// Fallback for unsupported Unix targets.
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub fn sample() -> Result<MemorySample, String> {
    Err(format!(
        "peak memory sampling is not implemented for {}",
        std::env::consts::OS
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_proc_status_vmhwm_and_vmrss() {
        let sample = "\
Name:\txtask
VmPeak:\t   98304 kB
VmSize:\t   65536 kB
VmHWM:\t   24576 kB
VmRSS:\t   18432 kB
";
        assert_eq!(parse_proc_status_kib(sample, "VmHWM:"), Some(24_576));
        assert_eq!(parse_proc_status_kib(sample, "VmRSS:"), Some(18_432));
        assert_eq!(parse_proc_status_kib(sample, "Missing:"), None);
    }

    #[test]
    fn sample_returns_nonzero_peak_memory() {
        let reading = sample().expect("process memory sample succeeds");
        assert!(reading.peak_bytes > 0);
        assert!(reading.current_bytes > 0);
        assert!(!reading.metric.is_empty());
    }
}
