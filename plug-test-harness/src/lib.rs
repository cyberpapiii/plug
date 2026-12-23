#![forbid(unsafe_code)]

/// Build the `mock-mcp-server` binary once and return its path. Cargo does not
/// build a dev-dependency's `[[bin]]` for another crate's tests, and a `cargo
/// run` in each test would contend on Cargo's `target/` lock.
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
