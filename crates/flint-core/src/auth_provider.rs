//! The command of a `gcp` auth provider, which kube runs itself.
//!
//! kube starts it with this process's environment and has no way to change that, so a `PATH` that
//! is not in the environment ([`crate::env_path`]) has to travel with the command. It becomes a
//! shell that sets `PATH` and then replaces itself with the command, which so is found on that
//! `PATH` and passes it on to what it starts (`gcloud` finds its Python that way).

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
    let script = script(path, &program(command), args);
    config.insert("cmd-args".to_owned(), format!("-c {script}"));
    config.insert("cmd-path".to_owned(), SHELL.to_owned());
}

/// How the script finds the provider's command.
#[derive(Debug, PartialEq, Eq)]
enum Program {
    /// A path (it has a slash), relative or not: run as it is, `./` before one that starts with
    /// `-`, so the shell can never read it as an option.
    At(String),
    /// A name, searched for on the `PATH` at each start by the shell's `exec`, as kube's own start
    /// does. A name that starts with `-` is run by the path the search found, for the same reason.
    Named(String),
    NotFound,
}

fn program(command: &str) -> Program {
    if command.is_empty() {
        Program::NotFound
    } else if !command.contains('/') {
        Program::Named(command.to_owned())
    } else if command.starts_with('-') {
        Program::At(format!("./{command}"))
    } else {
        Program::At(command.to_owned())
    }
}

/// A script that runs `program` with `args`, split as kube splits them, with `path` as its
/// `PATH`. It holds no space, since kube splits its own arguments at each one: tabs and newlines
/// separate its words, and `$s` is a space inside one. A program that is not there, or can't be
/// run, is said on its own output just before the `exec`, as [`NotRun`] reads it: a name is
/// looked for on `PATH` as a file this user may execute (`[ -x ]`), never as a builtin or a
/// function, and `exec` itself runs only a program. The `exec` then searches by itself, so what
/// runs is what kube's own start would run.
fn script(path: &str, program: &Program, args: &str) -> String {
    let say = |what: &str, status: u8| format!("printf\t'%s'\t{}\nexit\t{status}", quoted(what));
    let mut run = match program {
        Program::NotFound => say(NOT_FOUND, 127),
        Program::At(at) => {
            let at = quoted(at);
            format!(
                "if\t[\t!\t-e\t{at}\t];\tthen\n{}\nfi\n\
                 if\t[\t-d\t{at}\t]\t||\t[\t!\t-x\t{at}\t];\tthen\n{}\nfi\n\
                 exec\t{at}",
                say(NOT_FOUND, 127),
                say(NOT_RUNNABLE, 126),
            )
        }
        Program::Named(name) => {
            // `x`: the first file on `PATH` this user may run, `f`: whether one is there at all.
            // No globbing, and `PATH` split at its colons, an empty entry being the current
            // directory. One more colon keeps a last empty entry, which splitting drops, and
            // adds none otherwise.
            let search = format!(
                "set\t-f\nc={}\nx=\nf=\np=$PATH:\nIFS=:\n\
                 for\td\tin\t$p;\tdo\n\
                 if\t[\t-z\t\"$d\"\t];\tthen\td=.;\tfi\n\
                 if\t[\t-f\t\"$d/$c\"\t]\t&&\t[\t-x\t\"$d/$c\"\t];\tthen\tx=\"$d/$c\";\tbreak;\tfi\n\
                 if\t[\t-e\t\"$d/$c\"\t];\tthen\tf=1;\tfi\n\
                 done\n\
                 if\t[\t-z\t\"$x\"\t]\t&&\t[\t-n\t\"$f\"\t];\tthen\n{}\nfi\n\
                 if\t[\t-z\t\"$x\"\t];\tthen\n{}\nfi\n",
                quoted(name),
                say(NOT_RUNNABLE, 126),
                say(NOT_FOUND, 127),
            );
            if name.starts_with('-') {
                format!("{search}case\t\"$x\"\tin\t-*)\tx=\"./$x\";;\tesac\nexec\t\"$x\"")
            } else {
                format!("{search}exec\t{}", quoted(name))
            }
        }
    };
    if !matches!(program, Program::NotFound) {
        for arg in args.trim().split(' ') {
            run.push('\t');
            run.push_str(&quoted(arg));
        }
    }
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
        run_in(auth, setting(auth, "cmd-path"))
    }

    /// [`run`], the script run by `shell` in place of `/bin/sh`.
    fn run_in(auth: &AuthInfo, shell: &str) -> std::process::Output {
        run_at(auth, shell, &std::env::current_dir().unwrap())
    }

    /// [`run_in`], in the working directory `dir`.
    fn run_at(auth: &AuthInfo, shell: &str, dir: &std::path::Path) -> std::process::Output {
        std::process::Command::new(shell)
            .args(setting(auth, "cmd-args").trim().split(' '))
            .current_dir(dir)
            .output()
            .unwrap()
    }

    /// The shells the script is tried with: `/bin/sh`, and `dash` where the system has it.
    fn shells() -> Vec<&'static str> {
        ["/bin/sh", "/bin/dash"]
            .into_iter()
            .filter(|shell| std::path::Path::new(shell).exists())
            .collect()
    }

    /// What the command of `auth` printed, run by each of [`shells`].
    fn printed(auth: &AuthInfo) -> Vec<String> {
        shells()
            .into_iter()
            .map(|shell| String::from_utf8(run_in(auth, shell).stdout).unwrap())
            .collect()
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

    /// What Flint says when the command of `auth`, run as kube does, failed, the same with each
    /// of [`shells`].
    fn failure(auth: &AuthInfo) -> String {
        let said: Vec<String> = shells()
            .into_iter()
            .map(|shell| {
                let out = run_in(auth, shell);
                assert!(!out.status.success(), "{shell}: {out:?}");
                let failed = kube::client::AuthError::AuthExecRun {
                    cmd: "the command".to_owned(),
                    out: Box::new(out),
                };
                crate::cluster::ClusterError::kube(kube::Error::Auth(failed)).to_string()
            })
            .collect();
        assert!(said.windows(2).all(|two| two[0] == two[1]), "{said:?}");
        said[0].clone()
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
        for shell in shells() {
            let out = run_in(&auth, shell);
            assert_eq!(
                String::from_utf8(out.stdout).unwrap(),
                "the tool|/bin/echo hi",
                "{shell}: {:?}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }

    // #1166: a name is searched for at each start as kube's own start does: a copy this user may
    // not run is passed over for the next one, and one removed since the last start is too.
    #[test]
    fn a_name_is_searched_for_at_each_start_as_before() {
        let scratch = tempfile::tempdir().unwrap();
        let (first, second) = (scratch.path().join("first"), scratch.path().join("second"));
        for dir in [&first, &second] {
            std::fs::create_dir(dir).unwrap();
            let name = dir.file_name().unwrap().to_str().unwrap();
            tool(dir, "gtool", &format!("printf '{name}'\n"));
        }
        let path = format!("{}:{}:/usr/bin:/bin", first.display(), second.display());
        let mut auth = provider("gcp", &[("cmd-path", "gtool"), ("cmd-args", "")]);
        give_path(&mut auth, &path);
        let both = |name: &str| vec![name.to_owned(); shells().len()];
        assert_eq!(printed(&auth), both("first"));

        // Executable for others, not for this user.
        let first_copy = first.join("gtool");
        std::fs::set_permissions(&first_copy, std::fs::Permissions::from_mode(0o077)).unwrap();
        assert_eq!(
            printed(&auth),
            both("second"),
            "a copy this user may not run"
        );

        std::fs::remove_file(&first_copy).unwrap();
        assert_eq!(printed(&auth), both("second"), "a copy removed since");
    }

    // #1166: an empty entry of `PATH` is the working directory, the last one too, as for the
    // shell's own search; a `PATH` with no other entry as well.
    #[test]
    fn an_empty_entry_of_path_is_the_working_directory() {
        let scratch = tempfile::tempdir().unwrap();
        tool(scratch.path(), "gcwd", "printf 'here'\n");
        for path in ["/usr/bin:/bin:", ":/usr/bin:/bin", "/usr/bin::/bin", ""] {
            let mut auth = provider("gcp", &[("cmd-path", "gcwd"), ("cmd-args", "")]);
            give_path(&mut auth, path);
            for shell in shells() {
                let out = run_at(&auth, shell, scratch.path());
                let printed = String::from_utf8(out.stdout).unwrap();
                assert_eq!(printed, "here", "{shell} with PATH {path:?}");
            }
        }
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
        // A builtin is no program: `export` is one in every shell, and a file nowhere.
        for missing in ["flint-no-such-command", "export", gone.as_str()] {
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
