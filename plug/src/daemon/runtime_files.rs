//! The files that make a process the daemon: the locked PID file, the socket
//! and the token clients present on it.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use tokio::net::{UnixListener, UnixStream};

use plug_core::paths::{pid_path, socket_path, token_path};

use super::ensure_dir;

fn set_file_permissions_0600(path: &Path) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .with_context(|| format!("failed to set permissions on {}", path.display()))
}

/// How long to keep retrying a contended PID-file lock before concluding that
/// another daemon owns it.
///
/// `ipc_client::daemon_state` probes the same lock by taking it and letting it go
/// again, and every status surface calls that probe. A real daemon holds the
/// lock for its whole life, so retrying cannot mistake one for a probe; without
/// the retry, a `plug status` that happened to land in the same microsecond as
/// a cold start would fail that start outright.
const LOCK_CONTENTION_WINDOW: Duration = Duration::from_millis(100);

/// Take the singleton lock, tolerating the momentary contention a probe causes.
///
/// `WouldBlock` past the window means another daemon holds it; any other error
/// is a real I/O failure and is surfaced as such.
fn lock_with_retry(file: &std::fs::File, pid_path: &Path, window: Duration) -> anyhow::Result<()> {
    let deadline = Instant::now() + window;
    loop {
        // Fully qualified: std's inherent `File::try_lock` (Rust 1.89+) would
        // otherwise shadow the fs4 trait method depending on toolchain version.
        match fs4::FileExt::try_lock(file) {
            Ok(()) => return Ok(()),
            Err(fs4::TryLockError::Error(e)) => {
                return Err(e)
                    .with_context(|| format!("failed to lock PID file: {}", pid_path.display()));
            }
            Err(fs4::TryLockError::WouldBlock) => {
                if Instant::now() >= deadline {
                    return Err(anyhow::anyhow!(
                        "another plug daemon is already running (PID file locked)"
                    ));
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }
}

/// Acquire an exclusive lock on the PID file, returning the locked file handle.
///
/// Dropping the handle releases the lock.
fn acquire_pid_lock(pid_path: &Path) -> anyhow::Result<std::fs::File> {
    use std::os::unix::fs::MetadataExt;

    let file = loop {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .read(true)
            .open(pid_path)
            .with_context(|| format!("failed to open PID file: {}", pid_path.display()))?;
        lock_with_retry(&file, pid_path, LOCK_CONTENTION_WINDOW)?;
        // A daemon that stopped between the open and the lock took the file
        // with it, and a lock on an unlinked file excludes nobody.
        let ours = file.metadata()?.ino();
        if std::fs::metadata(pid_path).is_ok_and(|current| current.ino() == ours) {
            break file;
        }
    };

    use std::io::Write;
    let mut f = &file;
    f.set_len(0)?;
    write!(f, "{}", std::process::id())?;
    f.flush()?;

    set_file_permissions_0600(pid_path)?;

    Ok(file)
}

/// The right to be the daemon. Whoever holds it is the only process that loads
/// OAuth credentials, spawns upstreams or touches the socket and the token, so
/// it is taken before any of that and dropped after the last upstream is gone.
pub(crate) struct RuntimeLock {
    _file: std::fs::File,
    path: PathBuf,
}

impl RuntimeLock {
    pub(crate) fn acquire() -> anyhow::Result<Self> {
        ensure_dir(&plug_core::paths::dir())?;
        let path = pid_path();
        Ok(Self {
            _file: acquire_pid_lock(&path)?,
            path,
        })
    }
}

impl Drop for RuntimeLock {
    /// Unlinks while still locked, so it can only be this daemon's own file.
    fn drop(&mut self) {
        std::fs::remove_file(&self.path).ok();
    }
}

/// The bound daemon socket and the token its operator requests must carry.
/// Both files go when this is dropped.
pub(crate) struct Endpoint {
    listener: UnixListener,
    path: PathBuf,
    token_file: PathBuf,
    token: String,
}

impl Endpoint {
    pub(crate) async fn bind(_lock: &RuntimeLock) -> anyhow::Result<Self> {
        let path = socket_path();
        if std::fs::symlink_metadata(&path).is_ok() {
            anyhow::ensure!(
                UnixStream::connect(&path).await.is_err(),
                "another plug daemon is already running on {}",
                path.display()
            );
            std::fs::remove_file(&path)
                .with_context(|| format!("failed to remove stale socket: {}", path.display()))?;
        }

        // Clients read the token before they connect, so it is in place
        // before there is a socket to connect to.
        let token = plug_core::auth::generate_auth_token();
        let token_file = token_path();
        plug_core::auth::write_token_file(&token_file, &token)
            .with_context(|| format!("failed to write auth token: {}", token_file.display()))?;

        let listener = UnixListener::bind(&path)
            .with_context(|| format!("failed to bind Unix socket: {}", path.display()))?;
        let endpoint = Self {
            listener,
            path,
            token_file,
            token,
        };
        set_file_permissions_0600(&endpoint.path)?;
        tracing::info!(socket = %endpoint.path.display(), "daemon started");
        Ok(endpoint)
    }

    pub(super) async fn accept(&self) -> std::io::Result<UnixStream> {
        self.listener.accept().await.map(|(stream, _)| stream)
    }

    pub(super) fn token(&self) -> &str {
        &self.token
    }
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        std::fs::remove_file(&self.path).ok();
        std::fs::remove_file(&self.token_file).ok();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    use crate::daemon::run_daemon;
    use plug_core::engine::Engine;
    use plug_core::test_helpers::mock_server;

    #[test]
    fn pid_lock_survives_the_momentary_hold_a_status_probe_takes() {
        // `ipc_client::daemon_state` takes the lock and lets it go again, and every
        // status surface calls it. A start that collided with one used to fail
        // outright. The window is passed explicitly so the assertion is about
        // retrying at all, not about how a loaded machine schedules threads.
        let temp = plug_core::paths::test::scratch("daemon-pid-lock-probe");
        let pid_file = temp.join("plug.pid");

        let held = acquire_pid_lock(&pid_file).expect("probe holds the lock");
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(20));
            drop(held);
        });

        let claiming = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&pid_file)
            .expect("open pid file");
        let claimed = lock_with_retry(&claiming, &pid_file, std::time::Duration::from_secs(10));
        releaser.join().expect("probe thread");
        assert!(
            claimed.is_ok(),
            "a start must outwait a probe-length hold: {:?}",
            claimed.err()
        );

        drop(claiming);
    }

    #[test]
    fn pid_lock_still_refuses_a_second_daemon_that_keeps_holding_it() {
        let temp = plug_core::paths::test::scratch("daemon-pid-lock-held");
        let pid_file = temp.join("plug.pid");

        let _held = acquire_pid_lock(&pid_file).expect("first pid lock");
        let error = acquire_pid_lock(&pid_file).expect_err("second pid lock must fail");
        assert!(
            error.to_string().contains("already running"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn acquire_pid_lock_does_not_truncate_existing_file_on_failed_relock() {
        let temp = plug_core::paths::test::scratch("daemon-pid-lock");
        let pid_file = temp.join("plug.pid");

        let first_lock = acquire_pid_lock(&pid_file).expect("first pid lock");
        let initial = std::fs::read_to_string(&pid_file).expect("read pid after first lock");
        assert!(
            !initial.trim().is_empty(),
            "first lock should write the current pid"
        );

        let second = acquire_pid_lock(&pid_file);
        assert!(second.is_err(), "second pid lock should fail");

        let after_failed_relock =
            std::fs::read_to_string(&pid_file).expect("read pid after failed relock");
        assert_eq!(
            after_failed_relock, initial,
            "failed relock must not blank or rewrite the existing pid file"
        );

        drop(first_lock);
    }

    #[tokio::test]
    async fn losing_daemon_start_does_not_boot_upstream_servers() {
        let temp = plug_core::paths::test::scratch("plug-d");

        std::fs::create_dir_all(plug_core::paths::dir()).expect("create daemon runtime dir");
        let winning_lock = acquire_pid_lock(&pid_path()).expect("winning daemon lock");

        let marker = temp.join("upstream-started");
        let config_path = temp.join("config.toml");
        let mut config = plug_core::config::Config::default();
        let probe = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("reserve HTTP port");
        config.http.port = probe.local_addr().expect("HTTP address").port();
        drop(probe);
        config.servers.insert(
            "marker".to_string(),
            plug_core::config::ServerConfig {
                command: Some("/bin/sh".to_string()),
                args: vec!["-c".to_string(), "touch \"$MARKER\"".to_string()],
                env: HashMap::from([("MARKER".to_string(), marker.display().to_string())]),
                timeout_secs: 1,
                call_timeout_secs: 1,
                circuit_breaker_enabled: false,
                ..Default::default()
            },
        );
        std::fs::write(
            &config_path,
            toml::to_string(&config).expect("serialize config"),
        )
        .expect("write config");

        let result = crate::runtime::serve_until(
            Some(&config_path),
            std::future::pending(),
            plug_core::ipc::DaemonOwnershipMode::Unknown,
        )
        .await;
        let error = result.expect_err("losing daemon should exit immediately");
        assert!(
            error.to_string().contains("PID file locked"),
            "startup should reach the singleton lock: {error:#}"
        );
        assert!(
            !marker.exists(),
            "a daemon that loses the singleton lock must not start upstream servers"
        );

        drop(winning_lock);
    }

    /// `serve_until` binds the IPC socket while upstreams are still starting.
    /// `Engine::start` waits on third-party server processes, so a socket bound
    /// after it makes a healthy cold start look like an absent daemon for as
    /// long as the slowest upstream takes.
    #[tokio::test]
    async fn ipc_socket_is_bound_while_upstream_startup_is_still_running() {
        // `/bin/sleep` never completes an MCP handshake, so this start stays in
        // flight for the five seconds it sleeps, far longer than the checks
        // below take, and the child is gone soon after the test.
        let mut server = mock_server("noop");
        server.command = Some("/bin/sleep".to_string());
        server.args = vec!["5".to_string()];
        server.timeout_secs = 20;
        let mut config = plug_core::config::Config::default();
        config.servers.insert("slow".to_string(), server);
        let probe = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("reserve HTTP port");
        let port = probe.local_addr().expect("HTTP address").port();
        drop(probe);
        config.http.port = port;

        std::fs::create_dir_all(plug_core::paths::dir()).expect("create runtime dir");
        let config_path = plug_core::paths::dir().join("config.toml");
        std::fs::write(
            &config_path,
            toml::to_string(&config).expect("serialize config"),
        )
        .expect("write config");

        let mut daemon = tokio::spawn(async move {
            crate::runtime::serve_until(
                Some(&config_path),
                std::future::pending(),
                plug_core::ipc::DaemonOwnershipMode::Unknown,
            )
            .await
        });

        crate::ipc_client::wait_for_daemon(&mut daemon).await;
        // HTTP binds only once every upstream has started, so a closed port
        // shows the slow start is still in flight.
        assert!(
            tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .is_err(),
            "HTTP came up, so upstream startup finished first and this run proves nothing"
        );

        daemon.abort();
    }

    #[tokio::test]
    async fn run_daemon_losing_start_does_not_rotate_existing_token() {
        let temp = plug_core::paths::test::scratch("plug-d");

        let rt_dir = plug_core::paths::dir();
        std::fs::create_dir_all(&rt_dir).expect("create daemon runtime dir");
        let token_file = token_path();
        std::fs::write(&token_file, "stable-token").expect("write seed token");
        let pid_file = pid_path();
        let winning_lock = acquire_pid_lock(&pid_file).expect("winning pid lock");

        let config_path = temp.join("config.toml");
        std::fs::write(&config_path, "").expect("write config");
        let engine = Engine::for_file(plug_core::config::Config::default(), config_path);

        let result = run_daemon(engine).await;
        assert!(result.is_err(), "losing concurrent start should fail");

        let token_after =
            std::fs::read_to_string(&token_file).expect("read token after failed start");
        assert_eq!(token_after, "stable-token");

        drop(winning_lock);
    }

    #[tokio::test]
    async fn run_daemon_restores_existing_token_when_startup_fails_after_token_write() {
        let temp = plug_core::paths::test::scratch("plug-d");

        let rt_dir = plug_core::paths::dir();
        std::fs::create_dir_all(&rt_dir).expect("create daemon runtime dir");
        let token_file = token_path();
        std::fs::write(&token_file, "stable-token").expect("write seed token");
        let sock_path = socket_path();
        std::fs::create_dir_all(&sock_path).expect("create blocking socket directory");

        let config_path = temp.join("config.toml");
        std::fs::write(&config_path, "").expect("write config");
        let engine = Engine::for_file(plug_core::config::Config::default(), config_path);

        let result = run_daemon(engine).await;
        assert!(
            result.is_err(),
            "startup with a blocking socket directory should fail"
        );

        let token_after =
            std::fs::read_to_string(&token_file).expect("read token after failed startup");
        assert_eq!(token_after, "stable-token");
    }

    /// A lock file can be unlinked by a stopping daemon after a starting one
    /// opened it. The starter must end up locking the file at the path.
    #[test]
    fn pid_lock_is_taken_on_the_file_at_the_path() {
        let pid_file = plug_core::paths::test::scratch("daemon-pid-lock-gone").join("plug.pid");
        let stopping = acquire_pid_lock(&pid_file).expect("stopping daemon's lock");
        let starter = std::thread::spawn({
            let pid_file = pid_file.clone();
            move || acquire_pid_lock(&pid_file)
        });
        std::thread::sleep(Duration::from_millis(30));
        std::fs::remove_file(&pid_file).expect("unlink");
        drop(stopping);

        let _held = starter.join().expect("starter thread").expect("lock");
        assert!(
            acquire_pid_lock(&pid_file).is_err(),
            "two daemons hold the lock at once"
        );
    }

    async fn until(ready: impl Fn() -> bool) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while !ready() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("timed out");
    }

    /// The lock says who may run upstreams, so it is held until the last one
    /// is gone, not just until the socket closes.
    #[tokio::test]
    async fn the_lock_outlives_the_upstreams() {
        let temp = plug_core::paths::test::scratch("plug-d");
        let retiring = temp.join("retiring");
        let mut server = mock_server("echo");
        let mock = server
            .command
            .replace("/bin/sh".to_string())
            .expect("command");
        // After its stdin closes this server takes a while to exit.
        server.args = [
            "-c",
            "trap '' TERM; \"$@\"; touch \"$RETIRING\"; sleep 0.6",
            "sh",
            &mock,
        ]
        .into_iter()
        .map(String::from)
        .chain(server.args)
        .collect();
        server.env = HashMap::from([("RETIRING".to_string(), retiring.display().to_string())]);
        let mut config = plug_core::config::Config::default();
        config.servers.insert("slow-exit".to_string(), server);
        let probe = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("reserve HTTP port");
        let port = probe.local_addr().expect("HTTP address").port();
        drop(probe);
        config.http.port = port;
        let config_path = temp.join("config.toml");
        std::fs::write(&config_path, toml::to_string(&config).expect("config")).expect("write");

        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let daemon = tokio::spawn(async move {
            crate::runtime::serve_until(
                Some(&config_path),
                async {
                    let _ = stop_rx.await;
                },
                plug_core::ipc::DaemonOwnershipMode::Unknown,
            )
            .await
        });
        // HTTP opens once every upstream has started.
        until(|| std::net::TcpStream::connect(("127.0.0.1", port)).is_ok()).await;
        stop_tx.send(()).expect("daemon is listening for the stop");
        until(|| retiring.exists()).await;

        assert!(!socket_path().exists(), "the socket closes first");
        assert!(
            RuntimeLock::acquire().is_err(),
            "the lock is free while an upstream still runs"
        );
        daemon.await.expect("join").expect("clean stop");
        RuntimeLock::acquire().expect("the lock is free once the daemon is gone");
    }
}
