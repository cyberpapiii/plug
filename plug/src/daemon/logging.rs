use std::time::Duration;

use super::ensure_dir;

/// Set up file logging with daily rotation for daemon mode.
///
/// Returns the non-blocking guard that MUST be held for the daemon's lifetime.
/// Must be called BEFORE any other tracing subscriber is initialized.
pub fn setup_file_logging(
    log_directory: &std::path::Path,
    filter: tracing_subscriber::EnvFilter,
) -> anyhow::Result<tracing_appender::non_blocking::WorkerGuard> {
    ensure_dir(log_directory)?;

    let file_appender = ReopeningLog::open(log_directory, LOG_FILE_CHECK_EVERY)?;
    let (non_blocking, guard) = tracing_appender::non_blocking(file_appender);

    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(non_blocking)
        .json()
        .init();

    Ok(guard)
}

/// Daily log files kept, today's included. At about a megabyte a day this is
/// two weeks of history for `scripts/perf.sh` and post-mortems.
const LOG_FILES_KEPT: usize = 14;

/// `plug.log.YYYY-MM-DD`, one file a day, pruning past [`LOG_FILES_KEPT`] when
/// the daemon starts and at each rollover.
fn daily_log_appender(
    log_directory: &std::path::Path,
) -> anyhow::Result<tracing_appender::rolling::RollingFileAppender> {
    Ok(tracing_appender::rolling::RollingFileAppender::builder()
        .rotation(tracing_appender::rolling::Rotation::DAILY)
        .filename_prefix(plug_core::paths::LOG_FILE_PREFIX)
        .max_log_files(LOG_FILES_KEPT)
        .build(log_directory)?)
}

/// How often the log writer checks that its file is still on disk.
const LOG_FILE_CHECK_EVERY: Duration = Duration::from_secs(30);

/// The daily log, reopened when its file is deleted underneath it.
///
/// A disk cleaner that empties the log folder leaves the daemon writing to a
/// file that no longer has a name, so nothing it logs can be read until the
/// next midnight rollover. This notices within [`LOG_FILE_CHECK_EVERY`] and
/// starts a new file.
struct ReopeningLog {
    directory: std::path::PathBuf,
    appender: tracing_appender::rolling::RollingFileAppender,
    check_every: Duration,
    checked: std::time::Instant,
}

impl ReopeningLog {
    fn open(directory: &std::path::Path, check_every: Duration) -> anyhow::Result<Self> {
        Ok(Self {
            directory: directory.to_path_buf(),
            appender: daily_log_appender(directory)?,
            check_every,
            checked: std::time::Instant::now(),
        })
    }

    fn has_a_file(&self) -> bool {
        std::fs::read_dir(&self.directory).is_ok_and(|entries| {
            entries.flatten().any(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(plug_core::paths::LOG_FILE_PREFIX)
            })
        })
    }

    fn reopen_if_deleted(&mut self) {
        if self.checked.elapsed() < self.check_every {
            return;
        }
        self.checked = std::time::Instant::now();
        if self.has_a_file() {
            return;
        }
        if ensure_dir(&self.directory).is_ok()
            && let Ok(appender) = daily_log_appender(&self.directory)
        {
            self.appender = appender;
        }
    }
}

impl std::io::Write for ReopeningLog {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.reopen_if_deleted();
        self.appender.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.appender.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_log_starts_a_new_file_when_its_folder_is_emptied() {
        use std::io::Write;
        let dir = plug_core::paths::test::scratch("log-reopen").join("logs");
        let mut log = ReopeningLog::open(&dir, Duration::ZERO).expect("open the log");
        log.write_all(b"before\n").expect("write");
        log.flush().expect("flush");

        std::fs::remove_dir_all(&dir).expect("empty the log folder");
        log.write_all(b"after\n").expect("write");
        log.flush().expect("flush");

        let file = std::fs::read_dir(&dir)
            .expect("the folder is back")
            .flatten()
            .next()
            .expect("a new log file");
        let text = std::fs::read_to_string(file.path()).expect("read the new file");
        assert_eq!(text, "after\n");
    }

    /// Daily logs used to be kept forever. Pruning must keep the file names
    /// `scripts/perf.sh` globs and leave other files in the directory alone.
    #[test]
    fn daily_log_appender_prunes_old_logs_and_keeps_names() {
        let dir = plug_core::paths::test::scratch("log-retention");
        let old: Vec<String> = (1..=20)
            .map(|day| format!("plug.log.2000-01-{day:02}"))
            .collect();
        for name in &old {
            std::fs::write(dir.join(name), "").unwrap();
        }
        std::fs::write(dir.join("installation-reconciliation.log"), "").unwrap();

        drop(daily_log_appender(&dir).unwrap());

        let names: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        let logs: Vec<&String> = names
            .iter()
            .filter(|name| name.starts_with("plug.log."))
            .collect();
        assert_eq!(logs.len(), LOG_FILES_KEPT, "{names:?}");
        let today: Vec<&&String> = logs.iter().filter(|name| !old.contains(name)).collect();
        assert_eq!(today.len(), 1, "{names:?}");
        let date = today[0].strip_prefix("plug.log.").unwrap();
        assert!(
            date.len() == 10 && date.as_bytes()[4] == b'-' && date.as_bytes()[7] == b'-',
            "today's log must be plug.log.YYYY-MM-DD, got {}",
            today[0]
        );
        assert!(names.contains(&"installation-reconciliation.log".to_string()));
    }
}
