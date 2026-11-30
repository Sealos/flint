//! Process diagnostics for the desktop app and the stdio MCP server.
//!
//! Whatever `FLINT_LOG` or `RUST_LOG` say, neither output carries an event from the dependency
//! modules that print a response ([`RESPONSE_PRINTING_TARGETS`]): `kube_client::client` logs a
//! body it cannot decode at warn, a `Status` body at trace and an error body or `Status` at debug,
//! and `kube_runtime::watcher` logs a refused watch's `Status` at warn. Stderr drops those modules
//! and the log file keeps only Flint's own events. Flint's own warnings can still name a server's
//! `Status` message, on purpose and after the usual credential redaction. A test drives the real
//! client and watcher paths, so a kube upgrade that moves one of those logs to another module
//! fails it.

use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{self, Write};
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::mpsc::{self, SyncSender};
use std::time::{Duration, Instant};

use tracing_subscriber::filter::{EnvFilter, FilterExt as _, filter_fn};
use tracing_subscriber::prelude::*;

use crate::redact::redact_credentials;

const MAX_BYTES: u64 = 4 * 1024 * 1024;
const BACKUPS: usize = 3;
/// How long a log write waits for another process's write to finish before dropping the event.
const LOCK_WAIT: Duration = Duration::from_millis(50);
/// Events waiting for the writer thread. When it falls behind (a stalled disk, a held lock),
/// further events are dropped from the file instead of blocking the thread that emitted them.
const QUEUE: usize = 1024;
/// How long [`flush`] waits for queued events to reach the file.
const FLUSH_WAIT: Duration = Duration::from_millis(500);
/// How many times a write looks for the current lock file when the directory keeps being
/// replaced while it waits.
const LOCK_ATTEMPTS: usize = 3;

static FILE_QUEUE: OnceLock<SyncSender<Message>> = OnceLock::new();

/// Sets up the global subscriber: stderr filtered by `stderr_filter`, and Flint's events to the
/// rotating log file filtered by `file_filter`.
pub(crate) fn init(stderr_filter: EnvFilter, file_filter: EnvFilter) {
    let state_home = std::env::var_os("XDG_STATE_HOME");
    // Spawning only: the writer thread opens the file, so a log directory on an unresponsive
    // mount cannot hold up startup.
    let file = log_path(
        cfg!(target_os = "macos"),
        std::env::home_dir().as_deref(),
        state_home.as_deref().map(Path::new),
    )
    .map(|path| FileLog::spawn(path, MAX_BYTES))
    .transpose();
    let (file, error) = match file {
        Ok(file) => (file, None),
        Err(error) => (None, Some(error)),
    };
    if let Some(file) = &file {
        let _ = FILE_QUEUE.set(file.queue.clone());
    }
    subscriber(stderr_filter, file_filter, file, io::stderr).init();
    // The writer thread can only report a failed open through a subscriber that is installed.
    if let Some(queue) = FILE_QUEUE.get() {
        let _ = queue.try_send(Message::SubscriberReady);
    }
    if let Some(error) = error {
        tracing::warn!(%error, "could not start Flint's log file; logging to stderr");
    }
}

/// Writes one error to the log file only, for a startup failure before [`init`] would run: the
/// caller has already printed it on stderr. A launch from Finder has no other trace of it.
pub(crate) fn log_startup_failure(file_filter: EnvFilter, message: &str) {
    init(EnvFilter::new("off"), file_filter);
    tracing::error!("{message}");
    flush();
}

/// Waits briefly for queued events to reach the log file. Call it before the process exits.
pub(crate) fn flush() {
    if let Some(queue) = FILE_QUEUE.get() {
        flush_queue(queue);
    }
}

fn flush_queue(queue: &SyncSender<Message>) {
    let deadline = Instant::now() + FLUSH_WAIT;
    let (done, wait) = mpsc::sync_channel(1);
    let mut marker = Message::Flush(done);
    // A full queue may still drain within the budget: keep offering the marker until then.
    loop {
        match queue.try_send(marker) {
            Ok(()) => break,
            Err(mpsc::TrySendError::Full(back)) if Instant::now() < deadline => {
                marker = back;
                std::thread::sleep(Duration::from_millis(2));
            }
            Err(_) => return,
        }
    }
    let _ = wait.recv_timeout(deadline.saturating_duration_since(Instant::now()));
}

fn log_path(macos: bool, home: Option<&Path>, state_home: Option<&Path>) -> Option<PathBuf> {
    if macos {
        return home.map(|home| home.join("Library/Logs/Flint/flint.log"));
    }
    // XDG treats empty and relative paths as unset.
    state_home
        .filter(|path| path.is_absolute())
        .map(Path::to_path_buf)
        .or_else(|| home.map(|home| home.join(".local/state")))
        .map(|state_home| state_home.join("flint/flint.log"))
}

fn subscriber<W: Write>(
    stderr_filter: EnvFilter,
    file_filter: EnvFilter,
    file: Option<FileLog>,
    stderr: impl Fn() -> W + Send + Sync + 'static,
) -> impl tracing::Subscriber + Send + Sync {
    let stderr = tracing_subscriber::fmt::layer()
        .with_ansi(false)
        .with_writer(move || RedactingWriter(stderr()))
        .with_filter(stderr_filter.and(filter_fn(shown_on_stderr)));
    let file = file.map(|file| {
        tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .log_internal_errors(false)
            .with_writer(file)
            // Dependencies may trace whole API responses or protocol messages. Keep only
            // Flint's diagnostics in the report file and omit span fields from dependencies.
            .with_filter(file_filter.and(filter_fn(|metadata| {
                metadata.is_event()
                    && matches!(
                        metadata.target().split("::").next(),
                        Some("flint" | "flint_app" | "flint_core" | "flint_mcp")
                    )
            })))
    });
    tracing_subscriber::registry().with(stderr).with(file)
}

/// The workspace's crates, as named by the first segment of an event's target.
const FLINT_CRATES: [&str; 5] = ["flint", "flint_app", "flint_core", "flint_e2e", "flint_mcp"];

/// Dependency modules whose warnings repeat an API response: `kube_client::client` prints bodies
/// it cannot decode and `kube_runtime::watcher` prints the API's `Status`. Targets are per module,
/// so their other warnings (a watch timeout, an early end of stream) go too; Flint reports those
/// failures itself.
const RESPONSE_PRINTING_TARGETS: [&str; 2] = ["kube_client::client", "kube_runtime::watcher"];

/// Keeps dependency and protocol traffic out of stderr whatever the filter says. Flint's crates
/// follow the filter. Everything else is limited to warnings and errors, without spans, whose
/// fields can hold a request URL. Of those, the ones that repeat a response are left out, as are
/// rmcp's that name a request `id` (an error reply among them) or the version a client asked for.
fn shown_on_stderr(metadata: &tracing::Metadata<'_>) -> bool {
    let target = metadata.target();
    let krate = target.split("::").next().unwrap_or_default();
    if FLINT_CRATES.contains(&krate) {
        return true;
    }
    if metadata.is_span() || *metadata.level() > tracing::Level::WARN {
        return false;
    }
    let fields = metadata.fields();
    !RESPONSE_PRINTING_TARGETS.contains(&target)
        && (krate != "rmcp"
            || (fields.field("id").is_none() && fields.field("client_requested").is_none()))
}

struct RedactingWriter<W>(W);

impl<W: Write> Write for RedactingWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        // The fmt layer hands its writer each formatted event in a single write_all.
        let text = String::from_utf8_lossy(bytes);
        self.0
            .write_all(redact_credentials(&text).text.as_bytes())?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

enum Message {
    Event(Vec<u8>),
    Flush(SyncSender<()>),
    /// The global subscriber is installed, so the writer thread can log a failed open.
    SubscriberReady,
}

/// The file layer's writer: hands each formatted event to the writer thread, so no file or lock
/// work runs on the thread that emitted it (the UI thread, an MCP runtime worker).
struct FileLog {
    queue: SyncSender<Message>,
}

impl FileLog {
    fn spawn(path: PathBuf, max_bytes: u64) -> io::Result<Self> {
        Self::spawn_opening(move || FileWriter::open(path, max_bytes, LOCK_WAIT))
    }

    /// Starts the writer thread, which runs `open` first. Until `open` returns, events wait in
    /// the queue (and past its size are dropped), and if it fails they are dropped: stderr keeps
    /// them, and says why if its filter shows warnings.
    fn spawn_opening(
        open: impl FnOnce() -> io::Result<FileWriter> + Send + 'static,
    ) -> io::Result<Self> {
        let (queue, events) = mpsc::sync_channel(QUEUE);
        std::thread::Builder::new()
            .name("flint-log".into())
            .spawn(move || {
                let (mut writer, mut open_error) = match open() {
                    Ok(writer) => (Some(writer), None),
                    Err(error) => (None, Some(error)),
                };
                for message in events {
                    match message {
                        // Redact here, off the emitting thread. A failed write drops the event;
                        // stderr keeps it.
                        Message::Event(bytes) => {
                            if let Some(writer) = &mut writer {
                                let text = String::from_utf8_lossy(&bytes);
                                let _ = writer.write(redact_credentials(&text).text.as_bytes());
                            }
                        }
                        Message::Flush(done) => {
                            let _ = done.send(());
                        }
                        Message::SubscriberReady => {
                            if let Some(error) = open_error.take() {
                                tracing::warn!(
                                    %error,
                                    "could not open Flint's log file; logging to stderr"
                                );
                            }
                        }
                    }
                }
            })?;
        Ok(Self { queue })
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for FileLog {
    type Writer = &'a FileLog;

    fn make_writer(&'a self) -> Self::Writer {
        self
    }
}

impl Write for &FileLog {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        // A full queue drops the event rather than wait for the writer thread.
        let _ = self.queue.try_send(Message::Event(bytes.to_vec()));
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Appends events to the log file on the writer thread. The app and several MCP processes can
/// share the file: each event is written under a cross-process `flock`, and the file is reopened
/// each time so no writer keeps appending to a rotated file.
struct FileWriter {
    path: PathBuf,
    lock_path: PathBuf,
    lock: File,
    max_bytes: u64,
    lock_wait: Duration,
}

impl FileWriter {
    /// Creates the directory and checks the files can be opened. Takes no lock: opening with
    /// `O_APPEND` is safe while another process writes.
    fn open(path: PathBuf, max_bytes: u64, lock_wait: Duration) -> io::Result<Self> {
        fs::create_dir_all(path.parent().expect("log path has a parent directory"))?;
        let lock_path = path.with_extension("log.lock");
        let lock = open_private(&lock_path)?;
        open_private(&path)?;
        Ok(Self {
            path,
            lock_path,
            lock,
            max_bytes,
            lock_wait,
        })
    }

    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        let event = if bytes.len() as u64 > self.max_bytes {
            b"[log event omitted: exceeds file size limit]\n"
        } else {
            bytes
        };
        self.lock_current()?;
        let _lock = Locked(&self.lock);
        let mut file = open_private(&self.path)?;
        if file.metadata()?.len() + event.len() as u64 > self.max_bytes {
            self.rotate()?;
            file = open_private(&self.path)?;
        }
        file.write_all(event)
    }

    /// Takes the lock on the lock file that is at the path now, so every writer shares one. The
    /// directory may be removed and recreated (by this or another process), also while this
    /// waits for the lock, so the path is compared again once the lock is held. On success the
    /// caller holds the lock and must release it.
    fn lock_current(&mut self) -> io::Result<()> {
        for _ in 0..LOCK_ATTEMPTS {
            if !is_same_file(&self.lock, &self.lock_path)? {
                fs::create_dir_all(self.path.parent().expect("log path has a parent directory"))?;
                self.lock = open_private(&self.lock_path)?;
            }
            std::mem::forget(self.lock()?);
            match is_same_file(&self.lock, &self.lock_path) {
                Ok(true) => return Ok(()),
                Ok(false) => drop(Locked(&self.lock)),
                Err(error) => {
                    drop(Locked(&self.lock));
                    return Err(error);
                }
            }
        }
        Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "Flint's log directory keeps being replaced",
        ))
    }

    /// Takes the cross-process lock, giving up after `lock_wait`: a process stopped while
    /// holding it must not stop this one from logging for good, only drop events meanwhile.
    fn lock(&self) -> io::Result<Locked<'_>> {
        let deadline = Instant::now() + self.lock_wait;
        loop {
            // SAFETY: the descriptor belongs to `self.lock`, which outlives the guard.
            if unsafe { libc::flock(self.lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                return Ok(Locked(&self.lock));
            }
            let error = io::Error::last_os_error();
            match error.kind() {
                io::ErrorKind::Interrupted => {}
                io::ErrorKind::WouldBlock if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(2));
                }
                _ => return Err(error),
            }
        }
    }

    fn rotate(&self) -> io::Result<()> {
        let backup = |index| self.path.with_extension(format!("log.{index}"));
        for index in (1..BACKUPS).rev() {
            match fs::rename(backup(index), backup(index + 1)) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        fs::rename(&self.path, backup(1))
    }
}

/// Whether `path` still names the open `file` (false when it is gone or replaced).
fn is_same_file(file: &File, path: &Path) -> io::Result<bool> {
    let open = file.metadata()?;
    match fs::symlink_metadata(path) {
        Ok(current) => Ok(open.dev() == current.dev() && open.ino() == current.ino()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// Holds the `flock` until dropped.
struct Locked<'a>(&'a File);

impl Drop for Locked<'_> {
    fn drop(&mut self) {
        // SAFETY: the descriptor belongs to the borrowed file.
        unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}

fn open_private(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::other("Flint's log path is not a regular file"));
    }
    if metadata.permissions().mode() & 0o777 != 0o600 {
        file.set_permissions(Permissions::from_mode(0o600))?;
    }
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn macos_uses_library_logs_even_with_xdg_state_home() {
        assert_eq!(
            log_path(
                true,
                Some(Path::new("/Users/test")),
                Some(Path::new("/xdg"))
            ),
            Some(PathBuf::from("/Users/test/Library/Logs/Flint/flint.log"))
        );
        assert_eq!(log_path(true, None, Some(Path::new("/xdg"))), None);
    }

    #[test]
    fn linux_uses_absolute_xdg_state_home_or_the_home_default() {
        assert_eq!(
            log_path(false, None, Some(Path::new("/xdg"))),
            Some(PathBuf::from("/xdg/flint/flint.log"))
        );
        for state_home in [None, Some(Path::new("")), Some(Path::new("relative"))] {
            assert_eq!(
                log_path(false, Some(Path::new("/home/test")), state_home),
                Some(PathBuf::from("/home/test/.local/state/flint/flint.log"))
            );
        }
        assert_eq!(log_path(false, None, None), None);
    }

    /// A writer that waits long enough for the lock that contention in tests never drops events.
    fn writer(path: &Path, max_bytes: u64) -> FileWriter {
        FileWriter::open(path.to_path_buf(), max_bytes, Duration::from_secs(10)).unwrap()
    }

    #[test]
    fn rotation_keeps_the_current_file_and_three_backups() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("logs/flint.log");
        // Two writers on one file, as the app and an MCP process would be.
        let mut writers = [writer(&path, 8), writer(&path, 8)];
        for n in 0..10 {
            writers[n % 2].write(format!("{n}!!\n").as_bytes()).unwrap();
        }
        let read = |path| fs::read_to_string(path).unwrap();
        assert_eq!(read(path.clone()), "8!!\n9!!\n");
        for (index, expected) in [(1, "6!!\n7!!\n"), (2, "4!!\n5!!\n"), (3, "2!!\n3!!\n")] {
            let backup = path.with_extension(format!("log.{index}"));
            assert_eq!(
                fs::metadata(&backup).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(read(backup), expected);
        }
        assert!(!path.with_extension("log.4").exists());
    }

    #[test]
    fn an_oversized_event_is_replaced_and_cannot_overflow_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("flint.log");
        writer(&path, 64).write(&[b'x'; 65]).unwrap();
        assert_eq!(
            fs::read_to_string(path).unwrap(),
            "[log event omitted: exceeds file size limit]\n"
        );
    }

    #[test]
    fn concurrent_writers_keep_every_event_during_rotation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("flint.log");
        let events = b"0123456789abcdef";
        std::thread::scope(|scope| {
            for chunk in events.chunks(4) {
                let mut writer = writer(&path, 8);
                scope.spawn(move || {
                    for &event in chunk {
                        writer.write(&[event, b'\n']).unwrap();
                    }
                });
            }
        });
        let mut recorded = Vec::new();
        for file in ["flint.log", "flint.log.1", "flint.log.2", "flint.log.3"] {
            let bytes = fs::read(dir.path().join(file)).unwrap();
            assert_eq!(bytes.len(), 8);
            for &[event, newline] in bytes.as_chunks::<2>().0 {
                assert_eq!(newline, b'\n');
                recorded.push(event);
            }
        }
        recorded.sort_unstable();
        assert_eq!(recorded, events);
    }

    #[test]
    fn a_removed_log_directory_is_recreated_and_its_lock_shared() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("logs/flint.log");
        let mut first = writer(&path, 1024);
        let mut second = writer(&path, 1024);
        fs::remove_dir_all(dir.path().join("logs")).unwrap();
        first.write(b"after\n").unwrap();
        second.write(b"again\n").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "after\nagain\n");
        // Both now lock the recreated lock file: one holding it makes the other wait.
        let held = first.lock().unwrap();
        second.lock_wait = Duration::ZERO;
        assert_eq!(
            second.write(b"dropped\n").unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        drop(held);
    }

    #[test]
    fn a_lock_file_replaced_during_the_wait_is_not_written_under() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("logs/flint.log");
        let holder = writer(&path, 1024);
        let mut waiting = writer(&path, 1024);
        let held = holder.lock().unwrap();
        std::thread::scope(|scope| {
            let write = scope.spawn(|| waiting.write(b"after\n"));
            // Long enough for the writer to be waiting on the old lock file.
            std::thread::sleep(Duration::from_millis(100));
            fs::remove_dir_all(dir.path().join("logs")).unwrap();
            let mut replacement = writer(&path, 1024);
            replacement.write(b"first\n").unwrap();
            drop(held);
            write.join().unwrap().unwrap();
        });
        assert!(is_same_file(&waiting.lock, &waiting.lock_path).unwrap());
        assert_eq!(fs::read_to_string(&path).unwrap(), "first\nafter\n");
    }

    #[test]
    fn a_log_file_that_cannot_open_is_reported_and_events_are_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let blocked = dir.path().join("file");
        fs::write(&blocked, "").unwrap();
        // Its parent is a file, so the directory cannot be created.
        let log = FileLog::spawn(blocked.join("flint.log"), MAX_BYTES).unwrap();
        (&log).write_all(b"dropped\n").unwrap();
        let started = Instant::now();
        flush_queue(&log.queue);
        assert!(
            started.elapsed() < FLUSH_WAIT,
            "the writer thread still answers"
        );
    }

    #[test]
    fn a_log_file_that_hangs_on_open_does_not_hold_up_the_caller() {
        let (release, hung) = mpsc::channel::<()>();
        let started = Instant::now();
        let log = FileLog::spawn_opening(move || {
            let _ = hung.recv();
            Err(io::Error::other("released"))
        })
        .unwrap();
        (&log).write_all(b"queued\n").unwrap();
        flush_queue(&log.queue);
        assert!(started.elapsed() < FLUSH_WAIT * 2);
        drop(release);
    }

    #[test]
    fn file_logs_use_their_filter_and_exclude_credentials_and_dependency_payloads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("flint.log");
        let log = FileLog::spawn(path.clone(), MAX_BYTES).unwrap();
        let queue = log.queue.clone();
        let subscriber = subscriber(
            EnvFilter::new("warn"),
            EnvFilter::new("info"),
            Some(log),
            io::sink,
        );
        tracing::subscriber::with_default(subscriber, || {
            let span =
                tracing::info_span!(target: "rmcp", "detail", raw = "dependency span payload");
            let _entered = span.enter();
            tracing::info!(target: "rmcp", "dependency event payload");
            tracing::debug!("filtered out");
            tracing::info!("auth failed with token=example-credential");
        });
        flush_queue(&queue);
        let log = fs::read_to_string(path).unwrap();
        assert!(
            log.contains("auth failed with token=[REDACTED:token]"),
            "{log}"
        );
        assert!(!log.contains("example-credential"), "{log}");
        assert!(!log.contains("dependency"), "{log}");
        assert!(!log.contains("filtered out"), "{log}");
    }

    #[test]
    fn stderr_limits_dependencies_to_warnings_without_traffic() {
        #[derive(Clone, Default)]
        struct Captured(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
        impl Write for Captured {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let captured = Captured::default();
        let writer = captured.clone();
        let subscriber = subscriber(
            EnvFilter::new("trace,rmcp::service=trace,kube_client=trace,flint_corex=trace"),
            EnvFilter::new("off"),
            None,
            move || writer.clone(),
        );
        tracing::subscriber::with_default(subscriber, || {
            tracing::debug!(target: "rmcp", "hidden crate root");
            tracing::info!(target: "rmcp::service", "hidden module");
            let (id, error) = (1, "hidden error reply");
            tracing::warn!(target: "rmcp::service", %id, ?error, "response error");
            tracing::warn!(target: "rmcp::service", %id, "hidden request id");
            let client_requested = "hidden version";
            tracing::warn!(target: "rmcp::service", %client_requested, "no version");
            tracing::debug!(target: "kube_client::client", "hidden api status");
            tracing::warn!(target: "kube_client::client", "hidden api body");
            tracing::warn!(target: "kube_runtime::watcher", "hidden watch status");
            tracing::debug!(target: "rmcpfoo", "hidden other crate");
            tracing::debug!(target: "flint_corex", "hidden lookalike crate");
            tracing::debug!(target: "flint_core_extra::read", "hidden longer crate name");
            let span = tracing::warn_span!(target: "hyper", "request", url = "hidden span field");
            let _entered = span.enter();
            tracing::warn!(target: "rmcp::service", "shown rmcp warning");
            tracing::error!(target: "rmcp", "shown rmcp error");
            tracing::warn!(target: "kube_client::client::tls", "shown kube warning");
            tracing::warn!(target: "flint_corex", "shown lookalike warning");
            tracing::debug!(target: "flint_core", "shown flint debug");
            tracing::trace!(target: "flint_mcp::server", "shown flint module trace");
        });
        let output = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
        assert!(!output.contains("hidden"), "{output}");
        for shown in [
            "shown rmcp warning",
            "shown rmcp error",
            "shown kube warning",
            "shown lookalike warning",
            "shown flint debug",
            "shown flint module trace",
        ] {
            assert!(output.contains(shown), "{shown}: {output}");
        }
    }

    /// A client whose server answers every request with `status` and `body`.
    #[allow(clippy::disallowed_methods)] // No cluster and no credentials: a stub transport.
    fn answering(status: u16, body: &'static str) -> kube::Client {
        let service = tower::service_fn(move |_: http::Request<kube::client::Body>| {
            std::future::ready(Ok::<_, std::convert::Infallible>(
                http::Response::builder()
                    .status(status)
                    .body(kube::client::Body::from(body.as_bytes().to_vec()))
                    .unwrap(),
            ))
        });
        kube::Client::new(service, "default")
    }

    /// Runs the kube-client paths that log a response body: an undecodable object, an
    /// undecodable `Status`, an undecodable object from `request_status`, a plain-text error, a
    /// JSON `Status` error, and a watch the API refuses. The stub client skips kube's real
    /// builder stack, so hyper, h2 and tower-http are covered structurally instead: stderr drops
    /// non-Flint events below warn and the file keeps only Flint's targets.
    async fn drive_body_logging_paths() {
        use futures::StreamExt as _;
        use k8s_openapi::api::core::v1::Pod;
        let get = || {
            http::Request::get("/api/v1/namespaces/default/pods/p")
                .body(Vec::new())
                .unwrap()
        };
        let undecodable = answering(200, "not json BODY-SENTINEL");
        assert!(undecodable.request::<Pod>(get()).await.is_err());
        let bad_status = answering(200, r#"{"kind":"Status","code":"BODY-SENTINEL"}"#);
        assert!(bad_status.request_status::<Pod>(get()).await.is_err());
        let bad_object = answering(200, r#"{"kind":"Pod","metadata":"BODY-SENTINEL"}"#);
        assert!(bad_object.request_status::<Pod>(get()).await.is_err());
        let plain_error = answering(500, "BODY-SENTINEL plain-text error");
        assert!(plain_error.request::<Pod>(get()).await.is_err());
        let refused = answering(
            403,
            r#"{"kind":"Status","apiVersion":"v1","status":"Failure","message":"BODY-SENTINEL","reason":"Forbidden","code":403}"#,
        );
        assert!(refused.request::<Pod>(get()).await.is_err());
        let pods = kube::Api::<Pod>::namespaced(refused, "default");
        // The watcher first announces `Init`, then fails its list on the refused request.
        let mut watch =
            kube::runtime::watcher(pods, kube::runtime::watcher::Config::default()).boxed();
        let first = watch.next().await;
        assert!(matches!(first, Some(Ok(_))), "{first:?}");
        let refusal = watch.next().await;
        assert!(matches!(refusal, Some(Err(_))), "{refusal:?}");
    }

    #[derive(Clone, Default)]
    struct Captured(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl Captured {
        fn text(&self) -> String {
            String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
        }
    }

    impl Write for Captured {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn kube_client_response_bodies_reach_neither_stderr_nor_the_file_at_trace() {
        // Unfiltered, the client does log the bodies, and only from the listed targets: a kube
        // upgrade that logs one from another module fails here.
        let everything = Captured::default();
        let writer = everything.clone();
        let unfiltered = tracing_subscriber::fmt()
            .with_ansi(false)
            .without_time()
            .with_max_level(tracing::Level::TRACE)
            .with_writer(move || writer.clone())
            .finish();
        {
            let _default = tracing::subscriber::set_default(unfiltered);
            drive_body_logging_paths().await;
        }
        let everything = everything.text();
        let bodies: Vec<_> = everything
            .lines()
            .filter(|line| line.contains("BODY-SENTINEL"))
            .collect();
        assert!(bodies.len() >= 6, "{everything}");
        assert!(
            bodies
                .iter()
                .any(|line| line.contains(" kube_runtime::watcher: ")),
            "{everything}"
        );
        for line in bodies {
            assert!(
                RESPONSE_PRINTING_TARGETS
                    .iter()
                    .any(|target| line.contains(&format!(" {target}: "))),
                "a body logged from an unlisted target: {line}"
            );
        }

        // Flint's subscriber, as `FLINT_LOG=trace` sets it up.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("flint.log");
        let log = FileLog::spawn(path.clone(), MAX_BYTES).unwrap();
        let queue = log.queue.clone();
        let stderr = Captured::default();
        let writer = stderr.clone();
        let flint = subscriber(
            crate::bootstrap::log_filter(Some("trace"), None, false),
            crate::bootstrap::log_filter(Some("trace"), None, true),
            Some(log),
            move || writer.clone(),
        );
        {
            let _default = tracing::subscriber::set_default(flint);
            drive_body_logging_paths().await;
            tracing::warn!("flint marker");
        }
        flush_queue(&queue);
        let file = fs::read_to_string(path).unwrap();
        let stderr = stderr.text();
        for (name, output) in [("stderr", &stderr), ("file", &file)] {
            assert!(output.contains("flint marker"), "{name}: {output}");
            assert!(!output.contains("BODY-SENTINEL"), "{name}: {output}");
        }
    }

    #[test]
    fn a_held_lock_drops_the_event_instead_of_blocking() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("flint.log");
        let other = writer(&path, 1024);
        let mut writer = FileWriter::open(path.clone(), 1024, LOCK_WAIT).unwrap();
        let held = other.lock().unwrap();
        let started = Instant::now();
        let error = writer.write(b"dropped\n").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        assert!(started.elapsed() < Duration::from_secs(1));
        drop(held);
        writer.write(b"kept\n").unwrap();
        assert_eq!(fs::read_to_string(path).unwrap(), "kept\n");
    }

    #[test]
    fn a_stalled_writer_never_blocks_the_emitting_thread() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("flint.log");
        let other = writer(&path, 1024);
        let held = other.lock().unwrap();
        // The writer thread waits for the held lock on every event; the queue fills up.
        let stalled = writer(&path, 1024);
        let mut log = &FileLog::spawn_opening(move || Ok(stalled)).unwrap();
        let started = Instant::now();
        for _ in 0..QUEUE * 2 {
            log.write_all(b"event\n").unwrap();
        }
        assert!(started.elapsed() < Duration::from_secs(5));
        drop(held);
    }
}
