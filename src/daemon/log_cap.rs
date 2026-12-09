//! A size cap for `daemon.log` (#2304).
//!
//! The daemon's stdout/stderr are sunk to `<socket dir>/daemon.log` by the launchd
//! LaunchAgent (`StandardOutPath`/`StandardErrorPath`) and by the detached spawn
//! `daemon start` falls back to. Nothing bounded that file, so a daemon left at
//! `debug` wrote 500 MB a day until the disk filled. systemd sends the daemon's
//! output to the journal, which has its own limits, and a foreground `daemon run`
//! writes to the terminal, so only the file sink needs a cap.
//!
//! The cap is a *copy-truncate*: the tail of the log is copied to `daemon.log.1`
//! and the log is truncated in place. Renaming the file would not work — launchd
//! (and the spawning parent) hand the daemon an already-open descriptor, which
//! would keep writing to the renamed file. Truncation works because both sinks
//! open the file `O_APPEND`, so the next write lands at the new end rather than
//! at the old offset.
//!
//! Three guards keep it from touching a file it should not:
//!
//! - it acts only on a file the daemon is *itself* writing: the path must be the
//!   same file (device and inode) as the process's stderr or stdout, so a foreground
//!   run, the journal, or a stale `daemon.log` from an earlier launch is left alone;
//! - the descriptor must be `O_APPEND`, because truncating a descriptor that is not
//!   would leave a hole of zeros up to the old offset;
//! - the copy is bounded by the tail it keeps, not by the size of the log, so a
//!   file that is already 40 GB on startup costs a few megabytes to cap.
//!
//! Lines written between the copy and the truncate are lost. That is the usual
//! `copytruncate` trade-off, accepted for a diagnostic log.

use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use crate::utils::settings::ByteSizeSetting;

/// The cap when `daemon.log_max_size` is unset: 64 MiB.
pub const DEFAULT_MAX_BYTES: u64 = 64 * 1024 * 1024;

/// How often the log's size is checked. A stat is cheap; the interval only bounds
/// how far past the cap the file can grow before it is trimmed.
const CHECK_INTERVAL: Duration = Duration::from_secs(30);

/// The share of the cap that is kept, as the tail copied to the `.1` file.
const KEEP_DIVISOR: u64 = 2;

/// The sibling the tail of a capped log is copied to: `<log>.1`.
#[must_use]
pub fn rotated_path(log: &Path) -> PathBuf {
    let mut name = log.as_os_str().to_owned();
    name.push(".1");
    PathBuf::from(name)
}

/// The cap in bytes from `daemon.log_max_size`: [`DEFAULT_MAX_BYTES`] when unset or
/// unparseable (the latter warns), and `0` when the user turned the cap off.
#[must_use]
pub fn max_bytes_from(setting: Option<&ByteSizeSetting>) -> u64 {
    match setting {
        None => DEFAULT_MAX_BYTES,
        Some(ByteSizeSetting::Bytes(bytes)) => *bytes,
        Some(ByteSizeSetting::Other(value)) => {
            tracing::warn!(
                "ignoring daemon.log_max_size {value}: expected a number of bytes or a \
                 string such as \"64mb\"; using {DEFAULT_MAX_BYTES} bytes"
            );
            DEFAULT_MAX_BYTES
        }
        Some(ByteSizeSetting::Text(text)) => {
            crate::request_log::parse_size(text).unwrap_or_else(|error| {
                tracing::warn!(
                    "ignoring invalid daemon.log_max_size {text:?}: {error}; \
                     using {DEFAULT_MAX_BYTES} bytes"
                );
                DEFAULT_MAX_BYTES
            })
        }
    }
}

/// The configured cap, read from `settings.json` (`0` means uncapped).
#[must_use]
pub fn configured_max_bytes() -> u64 {
    max_bytes_from(
        crate::utils::settings::Settings::load_daemon()
            .log_max_size
            .as_ref(),
    )
}

/// What one [`check`] found and did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// There is no log file.
    Absent,
    /// The log is within the cap.
    Within,
    /// The log is over the cap but is not what this process writes to, so it was
    /// left alone.
    NotOurs,
    /// The log is what this process writes to, but the descriptor is not
    /// `O_APPEND`, so truncating it would leave a hole.
    NotAppend,
    /// The tail was copied aside and the log truncated; `before` is the size the
    /// log had.
    Trimmed {
        /// The size the log had before it was truncated.
        before: u64,
    },
}

/// Trims `log` if it is over `max` bytes and one of `stdio` is that file.
///
/// `stdio` is the descriptors the process's output goes to (stderr and stdout in
/// production), passed in so a test can stand in for them.
///
/// # Errors
///
/// When the log cannot be stat-ed, or the tail cannot be copied or the log
/// truncated. The log is left as it was if the copy fails.
pub fn check(log: &Path, max: u64, stdio: &[BorrowedFd<'_>]) -> io::Result<Outcome> {
    let meta = match std::fs::metadata(log) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Outcome::Absent),
        Err(error) => return Err(error),
    };
    if meta.len() <= max {
        return Ok(Outcome::Within);
    }
    let mut ours = None;
    for &fd in stdio {
        // A descriptor that cannot be stat-ed (closed, invalid) is not the log;
        // the other one may be.
        if same_file(fd, &meta).unwrap_or(false) {
            ours = Some(fd);
            break;
        }
    }
    let Some(fd) = ours else {
        return Ok(Outcome::NotOurs);
    };
    if !is_append(fd) {
        return Ok(Outcome::NotAppend);
    }
    copy_tail(log, meta.len(), (max / KEEP_DIVISOR).max(1))?;
    OpenOptions::new().write(true).open(log)?.set_len(0)?;
    Ok(Outcome::Trimmed { before: meta.len() })
}

/// Whether the open descriptor `fd` is the file `meta` describes.
fn same_file(fd: BorrowedFd<'_>, meta: &std::fs::Metadata) -> io::Result<bool> {
    let open = File::from(fd.try_clone_to_owned()?).metadata()?;
    Ok(open.dev() == meta.dev() && open.ino() == meta.ino())
}

/// Whether `fd` was opened `O_APPEND`.
fn is_append(fd: BorrowedFd<'_>) -> bool {
    nix::fcntl::fcntl(fd, nix::fcntl::FcntlArg::F_GETFL).is_ok_and(|flags| {
        nix::fcntl::OFlag::from_bits_truncate(flags).contains(nix::fcntl::OFlag::O_APPEND)
    })
}

/// Where to start copying the tail of a `len`-byte log: `start` if that is the
/// beginning of a line, else the beginning of the next one, so `.1` opens on a
/// whole line. When no line starts inside the tail (it is one huge line) the cut
/// is kept at `start` rather than emptying the copy. Reads at most the tail, and
/// allocates nothing for however long the partial line is.
fn tail_offset(source: &mut File, len: u64, start: u64) -> io::Result<u64> {
    if start == 0 {
        return Ok(0);
    }
    source.seek(SeekFrom::Start(start - 1))?;
    let mut reader = BufReader::new(source);
    let mut previous = [0_u8; 1];
    reader.read_exact(&mut previous)?;
    if previous[0] == b'\n' {
        return Ok(start);
    }
    let skipped = reader.skip_until(b'\n')? as u64;
    Ok(if start + skipped >= len {
        start
    } else {
        start + skipped
    })
}

/// Copies at most the last `keep` bytes of `log` (which is `len` long), starting
/// at a whole line, to [`rotated_path`] — written beside it and renamed over, so
/// a reader never sees a half-written `.1`.
fn copy_tail(log: &Path, len: u64, keep: u64) -> io::Result<()> {
    let rotated = rotated_path(log);
    let mut staging = rotated.as_os_str().to_owned();
    staging.push(".tmp");
    let staging = PathBuf::from(staging);

    let mut source = File::open(log)?;
    let offset = tail_offset(&mut source, len, len.saturating_sub(keep))?;
    source.seek(SeekFrom::Start(offset))?;
    let result = (|| {
        let mut out = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&staging)?;
        io::copy(&mut source, &mut out)?;
        std::fs::rename(&staging, &rotated)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&staging);
    }
    result
}

/// [`spawn`] with the cap read from `settings.json` (`daemon.log_max_size`).
pub fn spawn_configured(
    log: PathBuf,
    shutdown: CancellationToken,
) -> Option<tokio::task::JoinHandle<()>> {
    spawn(log, configured_max_bytes(), shutdown)
}

/// Starts the periodic cap on `log`, or returns `None` when `max` is `0` (uncapped).
///
/// The task checks once at once — a file that is already huge when the daemon
/// starts should not wait a full interval — then every 30 s, and
/// stops when `shutdown` is cancelled.
pub fn spawn(
    log: PathBuf,
    max: u64,
    shutdown: CancellationToken,
) -> Option<tokio::task::JoinHandle<()>> {
    if max == 0 {
        return None;
    }
    // Said once, not every tick: the warning goes into the very file that is too big.
    let warned = Arc::new(AtomicBool::new(false));
    Some(tokio::spawn(run(CHECK_INTERVAL, shutdown, move || {
        trim_once(&log, max, &warned);
    })))
}

/// One production check against this process's own stderr and stdout, logging what
/// it did. Blocking: file I/O.
fn trim_once(log: &Path, max: u64, warned: &AtomicBool) {
    let stderr = std::io::stderr();
    let stdout = std::io::stdout();
    match check(log, max, &[stderr.as_fd(), stdout.as_fd()]) {
        Ok(Outcome::Trimmed { before }) => tracing::info!(
            before,
            max,
            rotated = %rotated_path(log).display(),
            "daemon.log was over its size cap; kept its tail and truncated it"
        ),
        Ok(Outcome::NotAppend) => {
            if !warned.swap(true, Ordering::Relaxed) {
                tracing::warn!(
                    "{} is over its size cap but the daemon's output is not an append-mode \
                     descriptor, so it was not truncated",
                    log.display()
                );
            }
        }
        Ok(Outcome::Absent | Outcome::Within | Outcome::NotOurs) => {}
        Err(error) => {
            if !warned.swap(true, Ordering::Relaxed) {
                tracing::warn!("could not cap {}: {error}", log.display());
            }
        }
    }
}

/// The loop: `tick` on a blocking thread now and then every `interval`, until
/// `shutdown`. Split from [`spawn`] so a test can drive it with its own tick.
async fn run<F>(interval: Duration, shutdown: CancellationToken, tick: F)
where
    F: Fn() + Clone + Send + 'static,
{
    loop {
        let tick = tick.clone();
        if tokio::task::spawn_blocking(tick).await.is_err() {
            tracing::warn!("daemon.log cap check panicked; stopping the cap");
            return;
        }
        tokio::select! {
            () = shutdown.cancelled() => return,
            () = tokio::time::sleep(interval) => {}
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::fmt::Write as _;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    /// A log of `lines` numbered lines, opened the way the real sinks open it, and
    /// the handle standing in for the daemon's stderr.
    fn log_with_lines(dir: &Path, lines: usize, append: bool) -> (PathBuf, File) {
        let path = dir.join("daemon.log");
        let mut body = String::new();
        for n in 0..lines {
            body.push_str(&format!("line {n:05}\n"));
        }
        std::fs::write(&path, body).unwrap();
        let handle = OpenOptions::new()
            .write(true)
            .append(append)
            .open(&path)
            .unwrap();
        (path, handle)
    }

    #[test]
    fn rotated_path_appends_dot_one() {
        assert_eq!(
            rotated_path(Path::new("/r/daemon.log")),
            Path::new("/r/daemon.log.1")
        );
    }

    #[test]
    fn an_absent_log_and_one_within_the_cap_are_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("daemon.log");
        assert_eq!(check(&missing, 10, &[]).unwrap(), Outcome::Absent);

        let (path, handle) = log_with_lines(dir.path(), 3, true);
        let size = std::fs::metadata(&path).unwrap().len();
        assert_eq!(
            check(&path, size, &[handle.as_fd()]).unwrap(),
            Outcome::Within
        );
        assert_eq!(std::fs::metadata(&path).unwrap().len(), size);
        assert!(!rotated_path(&path).exists());
    }

    #[test]
    fn an_oversized_log_keeps_its_whole_line_tail_and_is_truncated_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let (path, mut handle) = log_with_lines(dir.path(), 1000, true);
        let before = std::fs::metadata(&path).unwrap().len();
        let max = 2000;

        let outcome = check(&path, max, &[handle.as_fd()]).unwrap();
        assert_eq!(outcome, Outcome::Trimmed { before });

        let kept = std::fs::read_to_string(rotated_path(&path)).unwrap();
        assert!(kept.len() as u64 <= max / KEEP_DIVISOR, "{}", kept.len());
        assert!(
            kept.starts_with("line "),
            "starts at a whole line: {kept:?}"
        );
        assert!(kept.ends_with("line 00999\n"), "the newest line is kept");
        assert_eq!(
            std::fs::metadata(rotated_path(&path))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 0);

        // The daemon's own descriptor keeps writing, from the new end.
        handle.write_all(b"after\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "after\n");
        assert!(!dir.path().join("daemon.log.1.tmp").exists());
    }

    #[test]
    fn a_tail_that_is_one_huge_line_is_kept_not_emptied() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("daemon.log");
        let mut handle = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .unwrap();
        handle.write_all(b"first\n").unwrap();
        handle.write_all(&vec![b'x'; 5000]).unwrap();
        check(&path, 1000, &[handle.as_fd()]).unwrap();
        let kept = std::fs::read(rotated_path(&path)).unwrap();
        assert_eq!(kept.len(), 500, "the tail of the long line is kept");
        assert!(kept.iter().all(|&b| b == b'x'));
    }

    #[test]
    fn a_cut_that_lands_on_a_line_start_loses_no_line() {
        let dir = tempfile::tempdir().unwrap();
        // 100 lines of exactly 10 bytes; a cap of 200 keeps the last 100 bytes,
        // which is exactly ten whole lines.
        let path = dir.path().join("daemon.log");
        let mut body = String::new();
        for n in 0..100 {
            writeln!(body, "line {n:04}").unwrap();
        }
        std::fs::write(&path, body).unwrap();
        let handle = OpenOptions::new().append(true).open(&path).unwrap();
        check(&path, 200, &[handle.as_fd()]).unwrap();
        let kept = std::fs::read_to_string(rotated_path(&path)).unwrap();
        assert_eq!(kept.lines().count(), 10, "{kept}");
        assert!(kept.starts_with("line 0090\n"), "{kept}");
    }

    #[test]
    fn a_second_trim_replaces_the_previous_rotated_file() {
        let dir = tempfile::tempdir().unwrap();
        let (path, mut handle) = log_with_lines(dir.path(), 500, true);
        check(&path, 1000, &[handle.as_fd()]).unwrap();
        for n in 0..500 {
            writeln!(handle, "second {n:05}").unwrap();
        }
        check(&path, 1000, &[handle.as_fd()]).unwrap();
        let kept = std::fs::read_to_string(rotated_path(&path)).unwrap();
        assert!(kept.contains("second 00499"), "{kept}");
        assert!(!kept.contains("line "), "the first generation is gone");
    }

    #[test]
    fn a_log_the_process_is_not_writing_is_not_touched() {
        let dir = tempfile::tempdir().unwrap();
        let (path, _handle) = log_with_lines(dir.path(), 1000, true);
        let elsewhere = tempfile::tempfile().unwrap();
        let before = std::fs::metadata(&path).unwrap().len();
        assert_eq!(
            check(&path, 100, &[elsewhere.as_fd()]).unwrap(),
            Outcome::NotOurs
        );
        assert_eq!(check(&path, 100, &[]).unwrap(), Outcome::NotOurs);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), before);
        assert!(!rotated_path(&path).exists());
    }

    #[test]
    fn a_descriptor_that_is_not_append_mode_is_not_truncated() {
        let dir = tempfile::tempdir().unwrap();
        let (path, handle) = log_with_lines(dir.path(), 1000, false);
        let before = std::fs::metadata(&path).unwrap().len();
        assert_eq!(
            check(&path, 100, &[handle.as_fd()]).unwrap(),
            Outcome::NotAppend
        );
        assert_eq!(std::fs::metadata(&path).unwrap().len(), before);
        assert!(!rotated_path(&path).exists());
    }

    #[test]
    fn a_failed_copy_leaves_the_log_whole() {
        let dir = tempfile::tempdir().unwrap();
        let (path, handle) = log_with_lines(dir.path(), 1000, true);
        let before = std::fs::metadata(&path).unwrap().len();
        // A directory where the rotated file belongs makes the final rename fail.
        std::fs::create_dir(rotated_path(&path)).unwrap();
        assert!(check(&path, 100, &[handle.as_fd()]).is_err());
        assert_eq!(std::fs::metadata(&path).unwrap().len(), before);
        assert!(!dir.path().join("daemon.log.1.tmp").exists());
    }

    #[test]
    fn a_huge_log_is_capped_by_copying_only_its_tail() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("daemon.log");
        let handle = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .unwrap();
        // A sparse 3 GiB file: the copy must not read or write anywhere near that.
        handle.set_len(3 * 1024 * 1024 * 1024).unwrap();
        let mut tail = handle.try_clone().unwrap();
        tail.write_all(b"\nthe last line\n").unwrap();
        let outcome = check(&path, 1024 * 1024, &[handle.as_fd()]).unwrap();
        assert!(matches!(outcome, Outcome::Trimmed { .. }), "{outcome:?}");
        let kept = std::fs::metadata(rotated_path(&path)).unwrap().len();
        assert!(kept <= 512 * 1024, "{kept}");
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 0);
    }

    #[test]
    fn the_cap_resolves_from_the_setting() {
        assert_eq!(max_bytes_from(None), DEFAULT_MAX_BYTES);
        assert_eq!(max_bytes_from(Some(&ByteSizeSetting::Bytes(4096))), 4096);
        assert_eq!(max_bytes_from(Some(&ByteSizeSetting::Bytes(0))), 0);
        assert_eq!(
            max_bytes_from(Some(&ByteSizeSetting::Text("8mb".into()))),
            8 * 1024 * 1024
        );
        let logs = crate::test_support::capture_at(tracing::Level::WARN, || {
            assert_eq!(
                max_bytes_from(Some(&ByteSizeSetting::Text("lots".into()))),
                DEFAULT_MAX_BYTES
            );
        });
        assert!(logs.contains("daemon.log_max_size"), "{logs}");
        let logs = crate::test_support::capture_at(tracing::Level::WARN, || {
            let other = ByteSizeSetting::Other(serde_json::json!(-1));
            assert_eq!(max_bytes_from(Some(&other)), DEFAULT_MAX_BYTES);
        });
        assert!(logs.contains("daemon.log_max_size"), "{logs}");
    }

    #[tokio::test]
    async fn an_uncapped_daemon_starts_no_task() {
        assert!(spawn(
            PathBuf::from("/nope/daemon.log"),
            0,
            CancellationToken::new()
        )
        .is_none());
    }

    #[tokio::test]
    async fn the_loop_checks_at_once_then_every_interval_and_stops_on_shutdown() {
        let ticks = Arc::new(AtomicUsize::new(0));
        let shutdown = CancellationToken::new();
        let task = {
            let ticks = ticks.clone();
            tokio::spawn(run(Duration::from_millis(5), shutdown.clone(), move || {
                ticks.fetch_add(1, Ordering::SeqCst);
            }))
        };
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while ticks.load(Ordering::SeqCst) < 3 {
            assert!(std::time::Instant::now() < deadline, "the loop stalled");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        shutdown.cancel();
        tokio::time::timeout(Duration::from_secs(10), task)
            .await
            .expect("the loop stops on shutdown")
            .unwrap();
    }

    #[tokio::test]
    async fn a_panicking_check_stops_the_loop_instead_of_the_daemon() {
        let logs = crate::test_support::capture_future_at(tracing::Level::WARN, async {
            run(Duration::from_millis(5), CancellationToken::new(), || {
                panic!("boom")
            })
            .await;
        })
        .await
        .1;
        assert!(logs.contains("panicked"), "{logs}");
    }
}
