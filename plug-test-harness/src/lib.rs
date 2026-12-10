#![forbid(unsafe_code)]

//! Test utilities for plug integration tests.

/// Build the `mock-mcp-server` binary once and return its path.
///
/// `mock-mcp-server` is a `[[bin]]` of this dev-dependency crate, so Cargo does
/// not build it automatically for a downstream crate's tests. This builds it on
/// first use, in the profile of the running test binary, and returns its path
/// beside that binary, so tests exec it directly instead of each running
/// `cargo run` and contending on Cargo's `target/` lock.
///
/// Parallel tests within a process share one build behind a `OnceLock`;
/// across test-binary processes Cargo's own lock serializes the builds.
pub fn mock_server_bin() -> std::path::PathBuf {
    static PATH: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
    PATH.get_or_init(|| {
        let exe = std::env::current_exe().expect("failed to get current exe path");
        let release = exe
            .components()
            .any(|component| component.as_os_str() == "release");

        let workspace_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("plug-test-harness should live under the workspace root");
        let mut build = std::process::Command::new("cargo");
        build.current_dir(workspace_root).args([
            "build",
            "--quiet",
            "-p",
            "plug-test-harness",
            "--bin",
            "mock-mcp-server",
        ]);
        if release {
            build.arg("--release");
        }
        let status = build.status().expect("build mock-mcp-server");
        assert!(status.success(), "mock-mcp-server build failed");

        let target_dir = std::env::var_os("CARGO_TARGET_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| workspace_root.join("target"));
        target_dir
            .join(if release { "release" } else { "debug" })
            .join("mock-mcp-server")
    })
    .clone()
}
