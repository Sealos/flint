//! One running Flint per config directory. The first one listens on `instance.sock` there
//! ([`super::local_socket`]); launching Flint again asks it to show a window and exits, instead
//! of starting a second app that would watch the same clusters and post the same alerts. This is
//! how a launch reopens an app that runs with no window while clusters are kept watching
//! ([`super::background`]), on Linux and for a binary started outside its macOS bundle (macOS
//! sends a bundle's launch to the running app itself).

use std::io::{self, BufRead as _, BufReader, Write as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::local_socket::{self, SocketFile};

/// The socket's file name in the config directory.
pub const SOCKET_NAME: &str = "instance.sock";

/// The lock launches take turns on while they claim the socket.
const LOCK_NAME: &str = "instance.lock";

/// What the second launch sends, and what the running app answers.
const REOPEN: &str = "reopen";
const DONE: &str = "ok";
const NOT_SHOWN: &str = "failed";
const OTHER_KUBECONFIG: &str = "other-kubeconfig";
const UNKNOWN: &str = "unknown";

/// How long the running app waits for its window to show before it answers.
pub const SHOW_WAIT: Duration = Duration::from_secs(4);

/// How long the second launch waits for the running app's answer.
const ANSWER_WAIT: Duration = Duration::from_secs(5);

/// What this launch is.
pub enum Claim {
    /// The only Flint on this config directory: it serves the socket.
    First(Instance),
    /// Another Flint runs here and was asked to show a window: this launch ends.
    Handed,
    /// The socket could not be set up; this launch runs on its own.
    Unavailable(io::Error),
}

/// The socket this app listens on, until it is served.
pub struct Instance {
    listener: UnixListener,
    file: SocketFile,
    /// The kubeconfig files this app reads, as `KUBECONFIG` names them.
    kubeconfig: String,
}

/// Claims the config directory `dir`, or hands this launch to the Flint already running there
/// when it reads the same `kubeconfig` (the `KUBECONFIG` value, empty when unset). One reading
/// other files is not handed the launch: it would show other clusters than asked for.
pub fn claim(dir: &Path, kubeconfig: &str) -> Claim {
    let kubeconfig = one_line(kubeconfig);
    let path = socket_path(dir);
    if let Err(e) = std::fs::create_dir_all(dir) {
        return Claim::Unavailable(e);
    }
    // Two launches at once take turns: one cannot remove the socket the other just put in
    // place, taking it for one left by a run that ended.
    let _turn = match lock(dir) {
        Ok(turn) => turn,
        Err(e) => return Claim::Unavailable(e),
    };
    match local_socket::bind(&path) {
        Ok((listener, file)) => Claim::First(Instance {
            listener,
            file,
            kubeconfig,
        }),
        // A live socket, or one another launch put in place a moment ago.
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::AddrInUse | io::ErrorKind::AlreadyExists
            ) =>
        {
            match ask_to_reopen(&path, &kubeconfig) {
                Ok(()) => Claim::Handed,
                Err(asked) => Claim::Unavailable(io::Error::new(
                    asked.kind(),
                    format!("{e}; asking it to show a window failed: {asked}"),
                )),
            }
        }
        Err(e) => Claim::Unavailable(e),
    }
}

fn socket_path(dir: &Path) -> PathBuf {
    dir.join(SOCKET_NAME)
}

/// Holds `instance.lock` in `dir` exclusively until the returned file is dropped.
fn lock(dir: &Path) -> io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt as _;
    use std::os::unix::io::AsRawFd as _;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(dir.join(LOCK_NAME))?;
    loop {
        // SAFETY: flock takes a file descriptor we own, open for the call.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0 {
            return Ok(file);
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

/// Asks the Flint listening at `path` to show a window, and waits for its answer.
fn ask_to_reopen(path: &Path, kubeconfig: &str) -> io::Result<()> {
    let mut stream = UnixStream::connect(path)?;
    stream.set_read_timeout(Some(ANSWER_WAIT))?;
    stream.set_write_timeout(Some(ANSWER_WAIT))?;
    stream.write_all(format!("{REOPEN} {kubeconfig}\n").as_bytes())?;
    let mut answer = String::new();
    BufReader::new(stream).read_line(&mut answer)?;
    if answer.trim() == DONE {
        Ok(())
    } else {
        Err(io::Error::other(format!("it answered {:?}", answer.trim())))
    }
}

impl Instance {
    /// Serves the socket: each request to reopen runs `reopen` (from a socket thread), which says
    /// whether a window is open now; the launch that asked is told so. Returns the file to remove
    /// when the app quits.
    pub fn serve(self, reopen: impl Fn() -> bool + Send + Sync + 'static) -> SocketFile {
        let ours = self.kubeconfig;
        local_socket::serve(self.listener, "instance", move |line| {
            // The line comes trimmed: compare ours the same way.
            let answer = match line.split_once(' ').unwrap_or((line, "")) {
                (REOPEN, theirs) if theirs != ours.trim() => OTHER_KUBECONFIG,
                (REOPEN, _) if reopen() => DONE,
                (REOPEN, _) => NOT_SHOWN,
                _ => UNKNOWN,
            };
            answer.to_owned()
        });
        self.file
    }
}

/// `text` on one line, for the request.
fn one_line(text: &str) -> String {
    text.replace(['\n', '\r'], " ")
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    // The first launch serves the socket; the next one asks it to reopen and ends; nothing else
    // is taken as a request.
    #[test]
    fn a_second_launch_asks_the_first_to_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let Claim::First(first) = claim(dir.path(), "k") else {
            panic!("the first launch serves the socket");
        };
        let reopened = Arc::new(AtomicUsize::new(0));
        let count = reopened.clone();
        let file = first.serve(move || {
            count.fetch_add(1, Ordering::SeqCst);
            true
        });
        assert!(matches!(claim(dir.path(), "k"), Claim::Handed));
        assert!(matches!(claim(dir.path(), "k"), Claim::Handed));
        assert_eq!(reopened.load(Ordering::SeqCst), 2);

        let mut stream = UnixStream::connect(socket_path(dir.path())).unwrap();
        stream.write_all(b"quit\n").unwrap();
        let mut answer = String::new();
        BufReader::new(stream).read_line(&mut answer).unwrap();
        assert_eq!(answer, "unknown\n");
        assert_eq!(reopened.load(Ordering::SeqCst), 2);

        file.remove();
        assert!(!socket_path(dir.path()).exists());
    }

    // A running app that reads other kubeconfig files does not take the launch.
    #[test]
    fn a_launch_with_other_kubeconfig_files_is_not_handed() {
        let dir = tempfile::tempdir().unwrap();
        let Claim::First(first) = claim(dir.path(), "/a/config") else {
            panic!("the first launch serves the socket");
        };
        let _file = first.serve(|| true);
        assert!(matches!(
            claim(dir.path(), "/b/config"),
            Claim::Unavailable(_)
        ));
        assert!(matches!(claim(dir.path(), ""), Claim::Unavailable(_)));
        assert!(matches!(claim(dir.path(), "/a/config"), Claim::Handed));
    }

    // A running app that could not show a window does not take the launch: it runs on its own.
    #[test]
    fn a_launch_is_not_handed_to_an_app_that_shows_no_window() {
        let dir = tempfile::tempdir().unwrap();
        let Claim::First(first) = claim(dir.path(), "k") else {
            panic!("the first launch serves the socket");
        };
        let _file = first.serve(|| false);
        assert!(matches!(claim(dir.path(), "k"), Claim::Unavailable(_)));
    }

    // A socket left by a run that ended without removing it is taken over.
    #[test]
    fn a_stale_socket_is_taken_over() {
        let dir = tempfile::tempdir().unwrap();
        drop(UnixListener::bind(socket_path(dir.path())).unwrap());
        assert!(matches!(claim(dir.path(), "k"), Claim::First(_)));
    }

    // Launches at once over a stale socket: exactly one serves it, and every other one is
    // handed to it.
    #[test]
    fn simultaneous_launches_over_a_stale_socket_make_one_app() {
        let dir = tempfile::tempdir().unwrap();
        drop(UnixListener::bind(socket_path(dir.path())).unwrap());
        let path = dir.path().to_owned();
        let launches: Vec<_> = (0..8)
            .map(|_| {
                let path = path.clone();
                std::thread::spawn(move || match claim(&path, "k") {
                    Claim::First(first) => {
                        // Served at once, as the app does, and kept for the others.
                        std::mem::forget(first.serve(|| true));
                        "first"
                    }
                    Claim::Handed => "handed",
                    Claim::Unavailable(_) => "unavailable",
                })
            })
            .collect();
        let mut outcomes: Vec<_> = launches.into_iter().map(|l| l.join().unwrap()).collect();
        outcomes.sort_unstable();
        assert_eq!(
            outcomes,
            [
                "first", "handed", "handed", "handed", "handed", "handed", "handed", "handed"
            ]
        );
    }

    // The config directory is made when missing.
    #[test]
    fn a_missing_config_directory_is_made() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("flint");
        assert!(matches!(claim(&nested, "k"), Claim::First(_)));
        assert!(socket_path(&nested).exists());
    }
}
