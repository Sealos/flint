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

/// What the second launch sends, and what the running app answers.
const REOPEN: &str = "reopen";
const DONE: &str = "ok";
const UNKNOWN: &str = "unknown";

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
}

/// Claims the config directory `dir`, or hands this launch to the Flint already running there.
pub fn claim(dir: &Path) -> Claim {
    let path = socket_path(dir);
    if let Err(e) = std::fs::create_dir_all(dir) {
        return Claim::Unavailable(e);
    }
    match local_socket::bind(&path) {
        Ok((listener, file)) => Claim::First(Instance { listener, file }),
        // A live socket, or one another launch put in place a moment ago.
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::AddrInUse | io::ErrorKind::AlreadyExists
            ) =>
        {
            match ask_to_reopen(&path) {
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

/// Asks the Flint listening at `path` to show a window, and waits for its answer.
fn ask_to_reopen(path: &Path) -> io::Result<()> {
    let mut stream = UnixStream::connect(path)?;
    stream.set_read_timeout(Some(ANSWER_WAIT))?;
    stream.set_write_timeout(Some(ANSWER_WAIT))?;
    stream.write_all(format!("{REOPEN}\n").as_bytes())?;
    let mut answer = String::new();
    BufReader::new(stream).read_line(&mut answer)?;
    if answer.trim() == DONE {
        Ok(())
    } else {
        Err(io::Error::other(format!("it answered {:?}", answer.trim())))
    }
}

impl Instance {
    /// Serves the socket: each request to reopen runs `reopen` (from a socket thread). Returns
    /// the file to remove when the app quits.
    pub fn serve(self, reopen: impl Fn() + Send + Sync + 'static) -> SocketFile {
        local_socket::serve(self.listener, "instance", move |line| {
            if line == REOPEN {
                reopen();
                DONE.to_owned()
            } else {
                UNKNOWN.to_owned()
            }
        });
        self.file
    }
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
        let Claim::First(first) = claim(dir.path()) else {
            panic!("the first launch serves the socket");
        };
        let reopened = Arc::new(AtomicUsize::new(0));
        let count = reopened.clone();
        let file = first.serve(move || {
            count.fetch_add(1, Ordering::SeqCst);
        });
        assert!(matches!(claim(dir.path()), Claim::Handed));
        assert!(matches!(claim(dir.path()), Claim::Handed));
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

    // A socket left by a run that ended without removing it is taken over.
    #[test]
    fn a_stale_socket_is_taken_over() {
        let dir = tempfile::tempdir().unwrap();
        drop(UnixListener::bind(socket_path(dir.path())).unwrap());
        assert!(matches!(claim(dir.path()), Claim::First(_)));
    }

    // The config directory is made when missing.
    #[test]
    fn a_missing_config_directory_is_made() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("flint");
        assert!(matches!(claim(&nested), Claim::First(_)));
        assert!(socket_path(&nested).exists());
    }
}
