//! The command of a `gcp` auth provider, which kube runs itself.
//!
//! kube starts it with this process's environment and has no way to change that, so a `PATH` that
//! is not in the environment ([`crate::env_path`]) has to travel with the command. It becomes a
//! shell that sets `PATH` and then replaces itself with the command, which so is found on that
//! `PATH` and passes it on to what it starts (`gcloud` finds its Python that way).

use kube::config::AuthInfo;

/// The shell, by a path every system Flint runs on has.
const SHELL: &str = "/bin/sh";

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
    let script = script(path, command, args);
    config.insert("cmd-args".to_owned(), format!("-c {script}"));
    config.insert("cmd-path".to_owned(), SHELL.to_owned());
}

/// A script that runs `command` with `args`, split as kube splits them, with `path` as its
/// `PATH`. It holds no space, since kube splits its own arguments at each one: tabs and newlines
/// separate its words, and `$s` is a space inside one.
fn script(path: &str, command: &str, args: &str) -> String {
    let mut run = format!("exec\t{}", quoted(command));
    for arg in args.trim().split(' ') {
        run.push('\t');
        run.push_str(&quoted(arg));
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
