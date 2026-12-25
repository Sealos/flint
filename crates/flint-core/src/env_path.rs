//! The `PATH` Flint finds programs on and gives to the programs it starts.
//!
//! Apps started from Finder inherit launchd's minimal `PATH` (and Linux desktop launchers may
//! skip the user's shell rc files), so exec auth plugins (`aws`, `gke-gcloud-auth-plugin`,
//! `kubelogin`, ...) would not be found. Flint runs the user's shell once as an interactive login
//! shell and reads its `PATH`. That can take seconds, so it runs while the window opens
//! (`start_lookup`), and what needs the answer waits for it (`settled`).
//!
//! By then other threads run, so the answer never becomes this process's own `PATH`: changing the
//! environment is only sound while no other thread can read it. It is passed to each program
//! Flint starts instead, and program lookups ask `app_path`, never the environment. Only a
//! `path` in `settings.toml`, known before any thread starts, is installed in the environment too
//! (`install_settings_path`). See ARCHITECTURE.md, "Clusters".

use std::ffi::OsString;
use std::io::Read;
use std::os::unix::process::CommandExt as _;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError, mpsc};
use std::time::{Duration, Instant};

use tokio::sync::SetOnce;

/// How long the login shell may take before Flint gives up on it.
pub const SHELL_TIMEOUT: Duration = Duration::from_secs(3);

/// Directories appended to the inherited `PATH` when the shell cannot be asked.
pub const FALLBACK_DIRS: &[&str] = &["/opt/homebrew/bin", "/usr/local/bin"];

const BEGIN_MARKER: &str = "__FLINT_ENV_BEGIN__";
const END_MARKER: &str = "__FLINT_ENV_END__";

/// Where the resolved `PATH` came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathSource {
    /// The `path` value in `settings.toml`.
    Settings,
    /// The user's login shell (`$SHELL -ilc env`).
    LoginShell,
    /// The inherited `PATH` plus [`FALLBACK_DIRS`]. Carries the reason the shell was not used.
    Fallback(String),
}

impl PathSource {
    /// Where the `PATH` came from, for messages such as "not found on PATH (PATH from login
    /// shell)". The fallback's reason is left out: it can quote the shell's output.
    pub fn describe(&self) -> &'static str {
        match self {
            PathSource::Settings => "PATH from settings.toml",
            PathSource::LoginShell => "PATH from login shell",
            PathSource::Fallback(_) => "fallback PATH: the login shell could not be read",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedPath {
    pub value: String,
    pub source: PathSource,
}

/// Extracts `PATH` from the output of `env`, as printed by an interactive login shell.
///
/// Interactive shells may print banners or prompts around the command's output, so when the
/// begin/end markers are present only the text between them is considered. The last `PATH=`
/// line wins, the same as the shell's own view. Returns `None` if no non-empty `PATH` is found.
pub fn parse_env_path(output: &str) -> Option<String> {
    let section = match output.find(BEGIN_MARKER) {
        Some(start) => {
            let rest = &output[start + BEGIN_MARKER.len()..];
            match rest.find(END_MARKER) {
                Some(end) => &rest[..end],
                None => rest,
            }
        }
        None => output,
    };
    section
        .lines()
        .rev()
        .find_map(|line| line.trim_end_matches('\r').strip_prefix("PATH="))
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .map(str::to_owned)
}

/// Returns `current` with each of [`FALLBACK_DIRS`] appended if it is not already present.
pub fn fallback_path(current: &str) -> String {
    let mut parts: Vec<&str> = current.split(':').filter(|p| !p.is_empty()).collect();
    for dir in FALLBACK_DIRS {
        if !parts.contains(dir) {
            parts.push(dir);
        }
    }
    parts.join(":")
}

/// Flint's `PATH`, which may not be known yet.
struct AppPath {
    /// Whether an answer is coming. Without one, as in tests, the inherited `PATH` stands.
    expected: AtomicBool,
    resolved: SetOnce<ResolvedPath>,
}

/// The one this process uses.
static APP_PATH: AppPath = AppPath::new();

impl AppPath {
    const fn new() -> Self {
        AppPath {
            expected: AtomicBool::new(false),
            resolved: SetOnce::const_new(),
        }
    }

    /// From now on nothing uses the inherited `PATH`: what needs one waits for [`Self::resolve`].
    fn expect(&self) {
        self.expected.store(true, Ordering::SeqCst);
    }

    /// Answers everyone waiting. Only the first answer counts, so a program found once is never
    /// looked for on another `PATH` later.
    fn resolve(&self, path: ResolvedPath) {
        self.expect();
        let _ = self.resolved.set(path);
    }

    fn pending(&self) -> bool {
        self.expected.load(Ordering::SeqCst) && self.resolved.get().is_none()
    }

    async fn settled(&self) -> Option<&ResolvedPath> {
        if !self.expected.load(Ordering::SeqCst) {
            return None;
        }
        Some(self.resolved.wait().await)
    }

    /// The `PATH` to look programs up on, given the `inherited` one.
    fn lookup(&self, inherited: Option<OsString>) -> Option<OsString> {
        match self.resolved.get() {
            Some(path) => Some(OsString::from(&path.value)),
            None if self.expected.load(Ordering::SeqCst) => None,
            None => inherited,
        }
    }
}

/// Where Flint's `PATH` came from: [`PathSource::describe`], or "inherited PATH" while no other
/// is known.
pub fn process_path_origin() -> &'static str {
    APP_PATH
        .resolved
        .get()
        .map_or("inherited PATH", |path| path.source.describe())
}

/// Whether Flint's `PATH` is still being looked up.
pub(crate) fn pending() -> bool {
    APP_PATH.pending()
}

/// Waits until Flint's `PATH` is known, for [`SHELL_TIMEOUT`] or a little more at most. `None` if
/// nobody looked one up, so the inherited one stands. Needs no runtime, and may be dropped.
pub(crate) async fn settled() -> Option<&'static ResolvedPath> {
    APP_PATH.settled().await
}

/// The `PATH` a program is looked up on. `None` while it is not known yet, so a lookup made too
/// early finds nothing, rather than another program than the one that will run. Wait for
/// [`settled`] first.
pub(crate) fn app_path() -> Option<OsString> {
    APP_PATH.lookup(std::env::var_os("PATH"))
}

/// Gives `command` Flint's `PATH`, both to be found on and to run with. Blocks until it is known,
/// so call it off the UI thread.
pub fn give_path(command: &mut Command) {
    if let Some(path) = futures::executor::block_on(settled()) {
        command.env("PATH", &path.value);
    }
}

/// The `path` set in `settings.toml`, if it says anything.
fn settings_path(setting: Option<&str>) -> Option<ResolvedPath> {
    let value = setting.map(str::trim).filter(|path| !path.is_empty())?;
    Some(ResolvedPath {
        value: value.to_owned(),
        source: PathSource::Settings,
    })
}

/// Uses the `path` of `settings.toml` at once, as this process's own `PATH` too. Without one,
/// everything that needs a `PATH` waits from now on for [`start_lookup`], which must follow.
///
/// # Safety
///
/// Must be called while the process is single-threaded: before the tokio runtime, GPUI, or any
/// other thread is started. `std::env::set_var` is unsound when another thread may read the
/// environment concurrently (for example through libc `getenv`).
pub(crate) unsafe fn install_settings_path(setting: Option<&str>) {
    let Some(path) = settings_path(setting) else {
        APP_PATH.expect();
        return;
    };
    // SAFETY: the caller guarantees no other thread reads the environment (see above).
    unsafe { std::env::set_var("PATH", &path.value) };
    APP_PATH.resolve(path);
}

/// Asks the login shell for its `PATH` on a thread of its own, unless the `PATH` is known. The
/// answer, or the fallback once [`SHELL_TIMEOUT`] passed, is what [`settled`] waits for. The
/// environment is only read.
pub(crate) fn start_lookup() {
    let shell = std::env::var("SHELL")
        .ok()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "SHELL is not set".to_owned());
    look_up(&APP_PATH, &LOOKUP, shell, shell_timeout());
}

/// How long the login shell may take: [`SHELL_TIMEOUT`]. A debug build takes another from
/// `FLINT_SHELL_TIMEOUT_MS`, for tests that must not race it.
fn shell_timeout() -> Duration {
    #[cfg(debug_assertions)]
    {
        let set = std::env::var("FLINT_SHELL_TIMEOUT_MS").ok();
        if let Some(ms) = set.and_then(|ms| ms.parse().ok()) {
            return Duration::from_millis(ms);
        }
    }
    SHELL_TIMEOUT
}

/// [`start_lookup`] into `app`, with `run` holding the shell. The limit counts from now and
/// covers starting the shell too, which can block for good (a `SHELL` on a network mount that
/// does not answer): a thread of its own waits for the answer, and gives the fallback once
/// `timeout` passed. Only the first answer counts, so one that comes later changes nothing.
fn look_up(
    app: &'static AppPath,
    run: &'static ShellRun,
    shell: Result<String, String>,
    timeout: Duration,
) {
    if !app.pending() {
        return;
    }
    let deadline = Instant::now() + timeout;
    let name = shell.clone().unwrap_or_default();
    let (answered, answer) = mpsc::channel();
    let asking = std::thread::Builder::new()
        .name("flint-path".into())
        .spawn(move || {
            let asked = std::panic::catch_unwind(|| {
                shell.and_then(|shell| shell_path(&shell, deadline, run))
            })
            .unwrap_or_else(|_| Err("the lookup ended unexpectedly".to_owned()));
            let _ = answered.send(asked);
        });
    if let Err(e) = asking {
        finish_lookup(app, Err(format!("could not start the lookup thread: {e}")));
        return;
    }
    let waiting = std::thread::Builder::new()
        .name("flint-path-limit".into())
        .spawn(move || {
            let left = deadline.saturating_duration_since(Instant::now());
            // Whatever happens, there is an answer: plugins would wait for good without one.
            let answer = answer
                .recv_timeout(left)
                .unwrap_or_else(|_| Err(format!("{name} did not answer within {timeout:?}")));
            // While quitting, what waits for the answer must not start any more.
            if !run.lock().stopped {
                finish_lookup(app, answer);
            }
        });
    if let Err(e) = waiting {
        finish_lookup(app, Err(format!("could not start the lookup thread: {e}")));
    }
}

/// Takes what the login shell answered, logs where the `PATH` came from and lets go what waits.
fn finish_lookup(app: &AppPath, answer: Result<String, String>) {
    if !app.pending() {
        return;
    }
    let path = from_shell(answer, &std::env::var("PATH").unwrap_or_default());
    log_source(&path);
    app.resolve(path);
}

/// The login shell's `PATH`, or the `inherited` one with the usual directories.
fn from_shell(answer: Result<String, String>, inherited: &str) -> ResolvedPath {
    match answer {
        Ok(value) => ResolvedPath {
            value,
            source: PathSource::LoginShell,
        },
        Err(reason) => ResolvedPath {
            value: fallback_path(inherited),
            source: PathSource::Fallback(reason),
        },
    }
}

/// Logs where Flint's `PATH` came from, if it is known already. A lookup logs its own answer.
pub(crate) fn log_known_source() {
    if let Some(path) = APP_PATH.resolved.get() {
        log_source(path);
    }
}

fn log_source(path: &ResolvedPath) {
    match &path.source {
        PathSource::Settings => tracing::info!("PATH from settings.toml"),
        PathSource::LoginShell => tracing::info!("PATH from login shell"),
        PathSource::Fallback(reason) => {
            tracing::warn!(reason, "PATH from fallback (login shell not used)")
        }
    }
    tracing::debug!(path = %path.value, "resolved PATH");
}

/// From now on this process waits for [`answer_for_tests`]. Only for a test in a child process.
#[cfg(test)]
pub(crate) fn expect_for_tests() {
    APP_PATH.expect();
}

/// The login shell answers `path`.
#[cfg(test)]
pub(crate) fn answer_for_tests(path: &str) {
    finish_lookup(&APP_PATH, Ok(path.to_owned()));
}

/// Ends the login shell if it still runs, on the way out of the app: it leads a session of its
/// own, so nothing else would. What still waits for the `PATH` then never starts.
pub fn stop_lookup() {
    LOOKUP.stop();
}

/// The login shell while it runs, so that quitting can end it.
struct ShellRun(Mutex<ShellState>);

struct ShellState {
    /// The shell's process group. Cleared before the shell is reaped, so the id is still its own.
    group: Option<libc::pid_t>,
    stopped: bool,
}

static LOOKUP: ShellRun = ShellRun::new();

impl ShellRun {
    const fn new() -> Self {
        ShellRun(Mutex::new(ShellState {
            group: None,
            stopped: false,
        }))
    }

    fn lock(&self) -> MutexGuard<'_, ShellState> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn stop(&self) {
        let mut state = self.lock();
        state.stopped = true;
        state.kill();
    }
}

impl ShellState {
    /// Kills the shell with everything in its process group, once.
    fn kill(&mut self) {
        if let Some(group) = self.group.take() {
            // SAFETY: plain syscall; the shell leads its own process group (setsid) and has not
            // been reaped yet (see `group`), so the id cannot have been reused.
            unsafe { libc::killpg(group, libc::SIGKILL) };
        }
    }
}

/// The `PATH` `shell` has as an interactive login shell, killed once it answered or `deadline`
/// passed. `run` is never locked while the shell starts, so a quit never waits for that, and a
/// shell that starts after the quit, while Flint still runs, is ended at once. One that starts
/// only after Flint has exited is ended by nothing: it stops once it writes its answer into the
/// pipe nobody reads (`SIGPIPE`), unless its rc files hang first.
fn shell_path(shell: &str, deadline: Instant, run: &ShellRun) -> Result<String, String> {
    let script = format!("echo {BEGIN_MARKER}; env; echo {END_MARKER}");
    let mut command = Command::new(shell);
    command
        .args(["-ilc", &script])
        // Lets users skip slow parts of their rc files, like VS Code's VSCODE_RESOLVING_ENVIRONMENT.
        .env("FLINT_RESOLVING_ENVIRONMENT", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    // SAFETY: `setsid` is async-signal-safe and touches no memory of this process. A new session
    // has no controlling terminal, so an interactive shell cannot take over the terminal Flint was
    // started from (job control, foreground process group), and it leads its own process group,
    // which lets us kill it together with anything its rc files started.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    #[cfg(test)]
    tests::stall_the_launch(&mut command);
    if run.lock().stopped {
        return Err("Flint is quitting".to_owned());
    }
    let mut child = command
        .spawn()
        .map_err(|e| format!("could not start {shell}: {e}"))?;
    let stopped = {
        let mut state = run.lock();
        state.group = libc::pid_t::try_from(child.id()).ok();
        if state.stopped {
            state.kill();
        }
        state.stopped
    };
    if stopped {
        let _ = child.kill();
        let _ = child.wait();
        return Err("Flint is quitting".to_owned());
    }

    // Read stdout on a helper thread and stop at the end marker. Waiting for EOF is not enough:
    // daemons started from rc files (ssh-agent, gpg-agent) can inherit stdout and keep it open.
    let mut stdout = child.stdout.take().expect("stdout is piped");
    let (tx, rx) = mpsc::channel();
    let reader = std::thread::Builder::new()
        .name("flint-path-probe".into())
        .spawn(move || {
            let mut buf = Vec::new();
            let mut chunk = [0u8; 8192];
            loop {
                match stdout.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        buf.extend_from_slice(&chunk[..n]);
                        if contains(&buf, END_MARKER.as_bytes()) {
                            break;
                        }
                    }
                }
            }
            let _ = tx.send(buf);
        })
        .map_err(|e| format!("could not start reader thread: {e}"));

    let result =
        reader.map(|_| rx.recv_timeout(deadline.saturating_duration_since(Instant::now())));
    // The shell has printed everything we need (or ran out of time); do not leave it, or
    // anything it started in its process group, running.
    run.lock().kill();
    let _ = child.kill();
    let _ = child.wait();
    let bytes = result?.map_err(|_| format!("{shell} did not answer in time"))?;
    let text = String::from_utf8_lossy(&bytes);
    parse_env_path(&text).ok_or_else(|| format!("{shell} printed no PATH"))
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    // covers UP-04, UP-05
    #[test]
    fn path_sources_describe_themselves() {
        assert_eq!(PathSource::LoginShell.describe(), "PATH from login shell");
        assert_eq!(PathSource::Settings.describe(), "PATH from settings.toml");
        assert_eq!(
            PathSource::Fallback("timeout".into()).describe(),
            "fallback PATH: the login shell could not be read"
        );
        // Tests never look a PATH up.
        assert_eq!(process_path_origin(), "inherited PATH");
    }

    // covers UP-05
    #[test]
    fn parses_plain_env_output() {
        let out = "HOME=/Users/me\nPATH=/opt/homebrew/bin:/usr/bin:/bin\nSHELL=/bin/zsh\n";
        assert_eq!(
            parse_env_path(out).as_deref(),
            Some("/opt/homebrew/bin:/usr/bin:/bin")
        );
    }

    // covers UP-05
    #[test]
    fn ignores_noise_outside_markers() {
        let out = format!(
            "Welcome!\nPATH=/wrong\n{BEGIN_MARKER}\nUSER=me\nPATH=/right:/bin\n{END_MARKER}\nPATH=/also-wrong\n"
        );
        assert_eq!(parse_env_path(&out).as_deref(), Some("/right:/bin"));
    }

    // covers UP-05
    #[test]
    fn does_not_match_variables_ending_in_path() {
        let out = "MANPATH=/usr/share/man\nINFOPATH=/x\n";
        assert_eq!(parse_env_path(out), None);
    }

    // covers UP-05
    #[test]
    fn handles_crlf_and_multiline_values() {
        let out = "FOO=line one\nPATH=not-a-real-var-line continued\r\nPATH=/a:/b\r\n";
        assert_eq!(parse_env_path(out).as_deref(), Some("/a:/b"));
    }

    // covers UP-05
    #[test]
    fn empty_path_is_none() {
        assert_eq!(parse_env_path("PATH=\n"), None);
        assert_eq!(parse_env_path(""), None);
    }

    // covers UP-05
    #[test]
    fn missing_end_marker_reads_to_end() {
        let out = format!("{BEGIN_MARKER}\nPATH=/x\n");
        assert_eq!(parse_env_path(&out).as_deref(), Some("/x"));
    }

    // covers UP-05
    #[test]
    fn fallback_appends_missing_dirs_once() {
        assert_eq!(
            fallback_path("/usr/bin:/bin"),
            "/usr/bin:/bin:/opt/homebrew/bin:/usr/local/bin"
        );
        assert_eq!(
            fallback_path("/usr/local/bin:/usr/bin"),
            "/usr/local/bin:/usr/bin:/opt/homebrew/bin"
        );
        assert_eq!(fallback_path(""), "/opt/homebrew/bin:/usr/local/bin");
    }

    // covers UP-05
    #[test]
    fn a_path_in_the_settings_is_used_as_written() {
        let path = settings_path(Some(" /custom/bin:/usr/bin ")).unwrap();
        assert_eq!(path.value, "/custom/bin:/usr/bin");
        assert_eq!(path.source, PathSource::Settings);
        assert_eq!(settings_path(Some("  ")), None);
        assert_eq!(settings_path(None), None);
    }

    // covers UP-05
    #[test]
    fn the_shells_path_wins_and_a_failure_falls_back_to_the_inherited_one() {
        let answered = from_shell(Ok("/shell/bin".into()), "/usr/bin");
        assert_eq!(answered.value, "/shell/bin");
        assert_eq!(answered.source, PathSource::LoginShell);
        let failed = from_shell(Err("no answer".into()), "/usr/bin");
        assert_eq!(failed.value, "/usr/bin:/opt/homebrew/bin:/usr/local/bin");
        assert_eq!(failed.source, PathSource::Fallback("no answer".into()));
    }

    fn known(value: &str) -> ResolvedPath {
        ResolvedPath {
            value: value.into(),
            source: PathSource::LoginShell,
        }
    }

    // covers UP-05
    #[test]
    fn the_log_says_where_the_path_came_from() {
        #[derive(Clone, Default)]
        struct Log(std::sync::Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Log {
            fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(data);
                Ok(data.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let log = Log::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            log_source(&settings_path(Some("/custom")).unwrap());
            log_source(&from_shell(Ok("/shell/bin".into()), ""));
            log_source(&from_shell(Err("no answer".into()), ""));
        });
        let text = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
        assert!(text.contains("PATH from settings.toml"), "{text}");
        assert!(text.contains("PATH from login shell"), "{text}");
        assert!(text.contains("PATH from fallback"), "{text}");
        assert!(text.contains("no answer"), "{text}");
    }

    // covers UP-05: a lookup made before the answer must find nothing, not a program on the PATH
    // Flint was started with.
    #[test]
    fn an_expected_path_hides_the_inherited_one_until_it_is_known() {
        let path = AppPath::new();
        let inherited = || Some(OsString::from("/inherited"));
        assert!(!path.pending());
        assert_eq!(path.lookup(inherited()), inherited());

        path.expect();
        assert!(path.pending());
        assert_eq!(path.lookup(inherited()), None);

        path.resolve(known("/shell/bin"));
        assert!(!path.pending());
        assert_eq!(path.lookup(inherited()), Some("/shell/bin".into()));
        path.resolve(known("/other"));
        assert_eq!(path.lookup(inherited()), Some("/shell/bin".into()));
    }

    // covers UP-05
    #[tokio::test]
    async fn waiting_ends_with_the_answer_and_never_starts_without_a_lookup() {
        use futures::FutureExt as _;

        let path = AppPath::new();
        assert_eq!(path.settled().await, None);
        path.expect();
        {
            let mut waiting = std::pin::pin!(path.settled());
            assert!(waiting.as_mut().now_or_never().is_none());
            path.resolve(known("/shell/bin"));
            assert_eq!(waiting.await, Some(&known("/shell/bin")));
        }
        assert_eq!(path.settled().await, Some(&known("/shell/bin")));
    }

    /// A shell script in `dir` that runs `body`, whatever its arguments.
    fn script(dir: &std::path::Path, body: &str) -> String {
        use std::os::unix::fs::PermissionsExt as _;
        let path = dir.join("shell");
        std::fs::write(&path, format!("#!/bin/sh\n{body}")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path.display().to_string()
    }

    // covers UP-05
    #[test]
    fn a_shell_is_asked_and_one_that_hangs_is_given_up_on() {
        let dir = tempfile::tempdir().unwrap();
        // Runs the script it is given, as a shell does, with a PATH of its own.
        let shell = script(
            dir.path(),
            "PATH=/from/rc:/usr/bin:/bin exec /bin/sh -c \"$2\"\n",
        );
        let run = ShellRun::new();
        assert_eq!(
            shell_path(&shell, in_secs(30), &run).as_deref(),
            Ok("/from/rc:/usr/bin:/bin")
        );
        assert!(run.lock().group.is_none());

        let hangs = script(dir.path(), "exec sleep 600\n");
        let soon = Instant::now() + Duration::from_millis(50);
        let failed = shell_path(&hangs, soon, &run).unwrap_err();
        assert!(failed.contains("did not answer in time"), "{failed}");
    }

    #[test]
    fn stopping_the_lookup_ends_the_shell_and_starts_no_other() {
        let dir = tempfile::tempdir().unwrap();
        let shell = script(dir.path(), "exec sleep 600\n");
        let run = ShellRun::new();
        std::thread::scope(|scope| {
            let asked = scope.spawn(|| shell_path(&shell, in_secs(60), &run));
            while run.lock().group.is_none() {
                std::thread::sleep(Duration::from_millis(5));
            }
            run.stop();
            let failed = asked.join().unwrap().unwrap_err();
            assert!(failed.contains("printed no PATH"), "{failed}");
        });
        let refused = shell_path(&shell, in_secs(60), &run).unwrap_err();
        assert_eq!(refused, "Flint is quitting");
    }

    fn in_secs(secs: u64) -> Instant {
        Instant::now() + Duration::from_secs(secs)
    }

    /// Shells whose start takes this long, as one on a network mount that does not answer.
    static STALLED: Mutex<Vec<(OsString, Duration)>> = Mutex::new(Vec::new());

    fn stall(shell: &str, by: Duration) {
        STALLED.lock().unwrap().push((shell.into(), by));
    }

    /// Has `command` start late if its shell is [`STALLED`]. The child waits before it runs the
    /// shell, so `spawn` waits as long, as it does for an `exec` that hangs.
    pub(super) fn stall_the_launch(command: &mut Command) {
        use std::os::unix::process::CommandExt as _;
        let program = command.get_program().to_owned();
        let stalls = STALLED.lock().unwrap();
        let Some((_, by)) = stalls.iter().find(|(shell, _)| *shell == program) else {
            return;
        };
        let by = libc::timespec {
            tv_sec: by.as_secs() as libc::time_t,
            tv_nsec: by.subsec_nanos().into(),
        };
        // SAFETY: `nanosleep` is async-signal-safe and touches no memory of this process.
        unsafe {
            command.pre_exec(move || {
                libc::nanosleep(&by, std::ptr::null_mut());
                Ok(())
            });
        }
    }

    /// Keeps `value` until the process ends, as the lookup's threads need. It stays reachable from
    /// a static, so the leak check of `memory.yml` does not count it as lost.
    fn leak<T: Send + Sync + 'static>(value: T) -> &'static T {
        static KEPT: Mutex<Vec<&'static (dyn std::any::Any + Send + Sync)>> =
            Mutex::new(Vec::new());
        let value: &'static T = Box::leak(Box::new(value));
        KEPT.lock().unwrap().push(value);
        value
    }

    /// What `app` holds once it is known, waiting `within` at most.
    fn known_within(app: &AppPath, within: Duration) -> Option<ResolvedPath> {
        let until = Instant::now() + within;
        while Instant::now() < until {
            if let Some(path) = app.resolved.get() {
                return Some(path.clone());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        app.resolved.get().cloned()
    }

    // covers UP-05 (#1166): a shell that takes long to start is given up on in time, and its
    // late answer changes nothing.
    #[test]
    fn the_limit_covers_starting_the_shell_and_a_late_answer_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let shell = script(
            dir.path(),
            "echo __FLINT_ENV_BEGIN__; echo PATH=/late; echo __FLINT_ENV_END__\n",
        );
        stall(&shell, Duration::from_millis(1500));
        let (app, run) = (leak(AppPath::new()), leak(ShellRun::new()));
        app.expect();
        look_up(app, run, Ok(shell), Duration::from_millis(200));

        let path = known_within(app, Duration::from_secs(1)).expect("the fallback, in time");
        assert!(matches!(path.source, PathSource::Fallback(_)), "{path:?}");
        // The shell started and answered since.
        std::thread::sleep(Duration::from_millis(1500));
        assert_eq!(app.resolved.get(), Some(&path));
    }

    // covers UP-05 (#1166): quitting while the shell starts waits for nothing, and the shell is
    // ended as soon as it is there.
    #[test]
    fn quitting_never_waits_for_the_shell_to_start_and_ends_it_once_it_has() {
        let dir = tempfile::tempdir().unwrap();
        let done = dir.path().join("done");
        let shell = script(
            dir.path(),
            &format!("sleep 0.3\ntouch '{}'\n", done.display()),
        );
        stall(&shell, Duration::from_millis(800));
        let run = leak(ShellRun::new());
        let asked = std::thread::spawn(move || shell_path(&shell, in_secs(60), run));
        std::thread::sleep(Duration::from_millis(100));

        let quitting = Instant::now();
        run.stop();
        assert!(
            quitting.elapsed() < Duration::from_millis(200),
            "{:?}",
            quitting.elapsed()
        );
        assert_eq!(asked.join().unwrap().unwrap_err(), "Flint is quitting");
        std::thread::sleep(Duration::from_millis(600));
        assert!(!done.exists(), "the shell was ended before it got anywhere");
    }
}
