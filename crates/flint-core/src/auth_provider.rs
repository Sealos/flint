//! The command of a `gcp` auth provider, which kube runs itself.
//!
//! kube starts it with this process's environment and has no way to change that, so a `PATH` that
//! is not in the environment ([`crate::env_path`]) has to travel with the command. It becomes a
//! shell that sets `PATH` and then replaces itself with the command, which so is found on that
//! `PATH` and passes it on to what it starts (`gcloud` finds its Python that way).

use std::os::unix::fs::PermissionsExt as _;

use kube::config::AuthInfo;

/// The shell, by a path every system Flint runs on has.
const SHELL: &str = "/bin/sh";

/// What the wrapper prints, and nothing else, when the command is not there, or cannot be run.
/// Only the wrapper says so: a provider's own exit status keeps its meaning.
const NOT_FOUND: &str = "__FLINT_PROVIDER_COMMAND_NOT_FOUND__";
const NOT_RUNNABLE: &str = "__FLINT_PROVIDER_COMMAND_NOT_RUNNABLE__";

/// Why the wrapper did not run the provider's command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NotRun {
    NotFound,
    /// It is a directory, or may not be executed.
    NotRunnable,
}

impl NotRun {
    /// What the wrapper printed on `stdout`, if it ran nothing.
    pub(crate) fn of(stdout: &[u8]) -> Option<Self> {
        match stdout {
            out if out == NOT_FOUND.as_bytes() => Some(NotRun::NotFound),
            out if out == NOT_RUNNABLE.as_bytes() => Some(NotRun::NotRunnable),
            _ => None,
        }
    }
}

/// Has kube run the provider's command of `auth`, if it has one, with `path` as its `PATH`, at
/// each refresh too. Nothing changes if the environment has that `PATH` already, or if the
/// provider drops `PATH` (`cmd-drop-env`).
pub(crate) fn give_path(auth: &mut AuthInfo, path: &str) {
    if std::env::var_os("PATH").is_some_and(|inherited| inherited == path) {
        return;
    }
    let Some(config) = auth
        .auth_provider
        .as_mut()
        .filter(|provider| provider.name == "gcp")
        .map(|provider| &mut provider.config)
    else {
        return;
    };
    let dropped = config.get("cmd-drop-env").map_or("", String::as_str);
    if dropped.trim().split(' ').any(|name| name == "PATH") {
        return;
    }
    let Some(command) = config.get("cmd-path") else {
        return;
    };
    let args = config.get("cmd-args").map_or("", String::as_str);
    let script = script(path, &program(command, path), args);
    config.insert("cmd-args".to_owned(), format!("-c {script}"));
    config.insert("cmd-path".to_owned(), SHELL.to_owned());
}

/// What `command` names, looked up on `path` as running it would.
#[derive(Debug, PartialEq, Eq)]
enum Program {
    /// By a path that starts with `/` or `.`, so the shell can never read it as an option.
    At(String),
    NotFound,
    NotRunnable,
}

/// `command` as the shell runs it. A name without a slash is looked up on `path` here, the way
/// `execvp` does: the first executable file wins, and one that is there but can't be run counts
/// only if no other can.
fn program(command: &str, path: &str) -> Program {
    let anchored = |at: String| match at.starts_with(['/', '.']) {
        true => at,
        false => format!("./{at}"),
    };
    if command.contains('/') {
        return Program::At(anchored(command.to_owned()));
    }
    if command.is_empty() {
        return Program::NotFound;
    }
    let mut there = false;
    for dir in path.split(':') {
        let dir = if dir.is_empty() { "." } else { dir };
        let at = std::path::Path::new(dir).join(command);
        let Ok(meta) = std::fs::metadata(&at) else {
            continue;
        };
        there = true;
        if meta.is_file() && meta.permissions().mode() & 0o111 != 0 {
            return Program::At(anchored(at.display().to_string()));
        }
    }
    if there {
        Program::NotRunnable
    } else {
        Program::NotFound
    }
}

/// A script that runs `program` with `args`, split as kube splits them, with `path` as its
/// `PATH`. It holds no space, since kube splits its own arguments at each one: tabs and newlines
/// separate its words, and `$s` is a space inside one. A program that is not there, or can't be
/// run, when the script runs is said on its own output, as [`NotRun`] reads it.
fn script(path: &str, program: &Program, args: &str) -> String {
    let say = |what: &str, status: u8| format!("printf\t'%s'\t{}\nexit\t{status}", quoted(what));
    let run = match program {
        Program::NotFound => say(NOT_FOUND, 127),
        Program::NotRunnable => say(NOT_RUNNABLE, 126),
        Program::At(at) => {
            let at = quoted(at);
            let mut run = format!(
                "if\t[\t!\t-e\t{at}\t];\tthen\n{}\nfi\n\
                 if\t[\t-d\t{at}\t]\t||\t[\t!\t-x\t{at}\t];\tthen\n{}\nfi\n\
                 exec\t{at}",
                say(NOT_FOUND, 127),
                say(NOT_RUNNABLE, 126),
            );
            for arg in args.trim().split(' ') {
                run.push('\t');
                run.push_str(&quoted(arg));
            }
            run
        }
    };
    format!(
        "s=$(printf\t'\\040')\nPATH={}\nexport\tPATH\n{run}",
        quoted(path)
    )
}

/// `text` as one word of the script: nothing in it is expanded.
fn quoted(text: &str) -> String {
    let text = text.replace('\'', "'\\''").replace(' ', "'\"$s\"'");
    format!("'{text}'")
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use kube::config::AuthProviderConfig;

    use super::*;

    fn provider(name: &str, config: &[(&str, &str)]) -> AuthInfo {
        AuthInfo {
            auth_provider: Some(AuthProviderConfig {
                name: name.to_owned(),
                config: config
                    .iter()
                    .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                    .collect(),
                other: Default::default(),
            }),
            ..AuthInfo::default()
        }
    }

    fn setting<'a>(auth: &'a AuthInfo, key: &str) -> &'a str {
        &auth.auth_provider.as_ref().unwrap().config[key]
    }

    /// Runs the command of `auth` exactly as kube does.
    fn run(auth: &AuthInfo) -> std::process::Output {
        std::process::Command::new(setting(auth, "cmd-path"))
            .args(setting(auth, "cmd-args").trim().split(' '))
            .output()
            .unwrap()
    }

    // covers UP-05: the program is the one on the given PATH, with its own arguments, and what it
    // starts sees that PATH, whatever characters are in either.
    #[test]
    fn the_command_is_found_on_the_given_path_and_passes_it_on() {
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path().join("it's $HOME `id` \"a\"  \\ dir");
        std::fs::create_dir(&dir).unwrap();
        let tool = dir.join("my tool");
        std::fs::write(
            &tool,
            "#!/bin/sh\nprintf '%s|' \"$#\" \"$@\"\nprintf '%s' \"$PATH\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = format!("{}:/usr/bin:/bin", dir.display());
        for (args, seen) in [
            (
                "config  x='$HOME' --format=json ",
                "4|config||x='$HOME'|--format=json|",
            ),
            // kube passes one empty argument then.
            ("", "1||"),
        ] {
            let mut auth = provider("gcp", &[("cmd-path", "my tool"), ("cmd-args", args)]);
            give_path(&mut auth, &path);
            let out = run(&auth);
            assert!(out.status.success(), "{out:?}");
            let text = String::from_utf8(out.stdout).unwrap();
            assert_eq!(text, format!("{seen}{path}"));
        }
    }

    /// An executable `name` in `dir` that runs `body`.
    fn tool(dir: &std::path::Path, name: &str, body: &str) {
        let tool = dir.join(name);
        std::fs::write(&tool, format!("#!/bin/sh\n{body}")).unwrap();
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// What Flint says when the command of `auth`, run as kube does, failed.
    fn failure(auth: &AuthInfo) -> String {
        let out = run(auth);
        assert!(!out.status.success(), "{out:?}");
        let failed = kube::client::AuthError::AuthExecRun {
            cmd: "the command".to_owned(),
            out: Box::new(out),
        };
        crate::cluster::ClusterError::kube(kube::Error::Auth(failed)).to_string()
    }

    // #1166: a command named like an option is still the program run, never an option of the
    // shell's `exec`, which would run its first argument instead.
    #[test]
    fn a_command_named_like_an_option_is_the_program_run() {
        let scratch = tempfile::tempdir().unwrap();
        tool(scratch.path(), "-c", "printf 'the tool|%s' \"$*\"\n");
        let path = format!("{}:/usr/bin:/bin", scratch.path().display());
        let mut auth = provider("gcp", &[("cmd-path", "-c"), ("cmd-args", "/bin/echo hi")]);
        give_path(&mut auth, &path);
        let out = run(&auth);
        assert_eq!(
            String::from_utf8(out.stdout).unwrap(),
            "the tool|/bin/echo hi",
            "{:?}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // #1166: a command that is not there, or can't be run, is said to be so. A command that
    // fails with the same status on its own is not.
    #[test]
    fn a_missing_or_unrunnable_command_says_so() {
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path();
        std::fs::write(dir.join("plain"), "not a program").unwrap();
        std::fs::create_dir(dir.join("folder")).unwrap();
        tool(dir, "fails", "exit 127\n");
        let path = format!("{}:/usr/bin:/bin", dir.display());
        let command = |command: &str| {
            let mut auth = provider("gcp", &[("cmd-path", command), ("cmd-args", "config")]);
            give_path(&mut auth, &path);
            failure(&auth)
        };
        let gone = format!("{}/gone", dir.display());
        for missing in ["flint-no-such-command", gone.as_str()] {
            let said = command(missing);
            assert!(said.contains("not found on PATH"), "{missing}: {said}");
        }
        let at = |name: &str| dir.join(name).display().to_string();
        for unrunnable in ["plain".to_owned(), at("plain"), at("folder")] {
            let said = command(&unrunnable);
            assert!(said.contains("is not executable"), "{unrunnable}: {said}");
        }
        let said = command("fails");
        assert!(said.contains("exited with exit status: 127"), "{said}");
    }

    #[test]
    fn a_command_that_needs_no_other_path_is_left_alone() {
        let command = [("cmd-path", "gcloud"), ("cmd-args", "config")];
        let untouched = |auth: &AuthInfo| setting(auth, "cmd-path") == "gcloud";

        let mut auth = provider("gcp", &command);
        give_path(&mut auth, &std::env::var("PATH").unwrap());
        assert!(untouched(&auth));

        let mut auth = provider("oidc", &command);
        give_path(&mut auth, "/other");
        assert!(untouched(&auth));

        let drops = [command.as_slice(), &[("cmd-drop-env", "HOME PATH")]].concat();
        let mut auth = provider("gcp", &drops);
        give_path(&mut auth, "/other");
        assert!(untouched(&auth));

        let mut auth = provider("gcp", &[("access-token", "t")]);
        give_path(&mut auth, "/other");
        assert_eq!(auth.auth_provider.unwrap().config.len(), 1);

        let mut auth = AuthInfo::default();
        give_path(&mut auth, "/other");
        assert!(auth.auth_provider.is_none());
    }
}
