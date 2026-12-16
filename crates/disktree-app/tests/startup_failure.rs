//! Exercises the real X11 startup path with the Vulkan and EGL drivers disabled.

#![cfg(target_os = "linux")]

use std::process::Command;

#[test]
#[ignore = "requires Xvfb, xauth, and the Vulkan and EGL loaders"]
fn missing_gpu_reports_an_error_without_panicking() {
    let root = tempfile::tempdir().expect("scan root");
    let missing_driver = root.path().join("missing-driver.json");
    let output = Command::new("timeout")
        .args(["15s", "xvfb-run", "-a", env!("CARGO_BIN_EXE_disktree")])
        .arg(root.path())
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("WAYLAND_SOCKET")
        .env("XDG_RUNTIME_DIR", root.path())
        .env("VK_DRIVER_FILES", &missing_driver)
        .env("__EGL_VENDOR_LIBRARY_FILENAMES", &missing_driver)
        .output()
        .expect("launch disktree inside Xvfb");

    // xvfb-run can merge stderr into stdout.
    let diagnostics = [output.stdout, output.stderr].concat();
    let diagnostics = String::from_utf8_lossy(&diagnostics);
    assert_eq!(output.status.code(), Some(1), "{diagnostics}");
    assert!(
        diagnostics.contains("open the disktree window"),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains("Failed to create surface"),
        "{diagnostics}"
    );
    assert!(diagnostics.contains("Lavapipe"), "{diagnostics}");
    assert!(!diagnostics.contains("panicked"), "{diagnostics}");
}
