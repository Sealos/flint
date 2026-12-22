//! The `flint` binary: the desktop app.

mod notifications;
mod ui;

use std::process::ExitCode;

use flint_core::bootstrap;

/// Help for `flint`: commands, options and the environment variables Flint reads. The
/// development aids are listed apart, so nobody mistakes them for settings.
const USAGE: &str = "\
Flint, a native Kubernetes desktop manager.

usage: flint [--verbose]        start the app
       flint --help             print this help
       flint --version          print the version

options:
  --verbose          log info as well as warnings and errors

environment:
  KUBECONFIG         kubeconfig files to load, separated by colons (default ~/.kube/config)
  FLINT_CONFIG_DIR   where settings.toml and state.toml live. Default on macOS:
                       ~/Library/Application Support/Flint
                     on Linux: $XDG_CONFIG_HOME/flint, else ~/.config/flint
  FLINT_LOG          log filter, for example debug or flint_core=debug; overrides --verbose.
                     RUST_LOG is read when FLINT_LOG is unset, empty or invalid
  XDG_STATE_HOME     parent of flint/flint.log on Linux (default ~/.local/state).
                     On macOS the log file is ~/Library/Logs/Flint/flint.log
  SHELL              login shell Flint asks for your PATH, unless settings.toml sets path
  PATH               used, plus the usual tool directories, when that login shell fails

development and testing only:
  FLINT_CLUSTER      activate this kubeconfig context at startup, as a click would
  FLINT_VIEW         with FLINT_CLUSTER, open a view: kind, kind/name or namespace/kind/name,
                     with #yaml for the YAML tab or #logs for a pod's logs
  FLINT_APPEARANCE   light or dark, over the appearance setting";

fn version() -> String {
    format!("flint {}", env!("CARGO_PKG_VERSION"))
}

/// Whether to log info as well as warnings (`--verbose`), from the command line (program name
/// excluded). `Err` holds what to print and the exit code. There is no `-v`: `flint -v` meaning
/// the version elsewhere, it would start the app.
fn parse_args(args: impl IntoIterator<Item = String>) -> Result<bool, (String, u8)> {
    // Finder (LaunchServices) can add a process serial number, `-psn_0_12345`, when it starts
    // an app bundle; it is not an argument for us.
    let (flags, rest): (Vec<String>, Vec<String>) = args
        .into_iter()
        .filter(|a| !a.starts_with("-psn_"))
        .partition(|a| a == "--verbose");
    match rest.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        [] => Ok(!flags.is_empty()),
        ["-h" | "--help" | "help", ..] => Err((USAGE.to_owned(), 0)),
        ["-V" | "--version" | "version", ..] => Err((version(), 0)),
        [other, ..] => Err((
            format!("flint: unknown command \"{other}\" (try --help)"),
            2,
        )),
    }
}

fn main() -> ExitCode {
    // Only argument parsing may run before `bootstrap`: it must not start threads.
    let verbose = match parse_args(std::env::args().skip(1)) {
        Ok(verbose) => verbose,
        Err((text, 0)) => {
            println!("{text}");
            return ExitCode::SUCCESS;
        }
        Err((text, code)) => {
            eprintln!("{text}");
            return ExitCode::from(code);
        }
    };

    // SAFETY: nothing has started a thread yet. This must stay ahead of anything that might:
    // it may change the process environment (PATH), which is only sound while single-threaded.
    let boot = match unsafe { bootstrap::bootstrap() } {
        Ok(boot) => boot,
        Err(e) => {
            eprintln!("flint: {e}");
            bootstrap::log_startup_failure(&format!("flint: {e}"));
            return ExitCode::FAILURE;
        }
    };
    bootstrap::init_logging(verbose);
    boot.log_summary();
    ui::run(boot);
    bootstrap::flush_logs();
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::parse_args;

    fn parse(args: &[&str]) -> Result<bool, (String, u8)> {
        parse_args(args.iter().map(|a| (*a).to_owned()))
    }

    #[test]
    fn finder_process_serial_numbers_are_ignored() {
        assert_eq!(parse(&[]), Ok(false));
        assert_eq!(parse(&["-psn_0_1234567"]), Ok(false));
        assert_eq!(parse(&["--help"]).unwrap_err().1, 0);
        assert_eq!(parse(&["bogus"]).unwrap_err().1, 2);
    }

    #[test]
    fn verbose_turns_on_info_logs() {
        assert_eq!(parse(&["--verbose"]), Ok(true));
        assert_eq!(parse(&["--verbose", "bogus"]).unwrap_err().1, 2);
        // `-v` is no flag here: it must not start the app.
        assert_eq!(parse(&["-v"]).unwrap_err().1, 2);
    }

    #[test]
    fn help_lists_commands_options_and_environment_variables() {
        for help in ["-h", "--help", "help"] {
            let (text, code) = parse(&[help]).unwrap_err();
            assert_eq!(code, 0);
            for want in [
                "flint --version",
                "--verbose",
                "KUBECONFIG",
                "FLINT_CONFIG_DIR",
                "FLINT_LOG",
                "RUST_LOG",
                "XDG_STATE_HOME",
                "~/Library/Logs/Flint/flint.log",
                "SHELL",
                "PATH",
                "FLINT_CLUSTER",
                "FLINT_VIEW",
                "FLINT_APPEARANCE",
            ] {
                assert!(text.contains(want), "{want} missing from:\n{text}");
            }
            // The development aids come after their heading, apart from the real settings.
            let dev = text.find("development and testing only:").unwrap();
            for aid in ["FLINT_CLUSTER", "FLINT_VIEW", "FLINT_APPEARANCE"] {
                assert!(
                    text.find(aid).unwrap() > dev,
                    "{aid} is not marked development-only"
                );
            }
            for setting in [
                "KUBECONFIG",
                "FLINT_CONFIG_DIR",
                "FLINT_LOG",
                "XDG_STATE_HOME",
                "SHELL",
                "  PATH ",
            ] {
                assert!(
                    text.find(setting).unwrap() < dev,
                    "{setting} is under development"
                );
            }
        }
    }

    #[test]
    fn version_prints_the_crate_version() {
        let (text, code) = parse(&["--version"]).unwrap_err();
        assert_eq!(code, 0);
        assert_eq!(text, format!("flint {}", env!("CARGO_PKG_VERSION")));
    }
}
