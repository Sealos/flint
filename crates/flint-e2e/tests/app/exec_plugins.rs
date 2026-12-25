//! UP-04 with exec auth plugins (docs/USER-PATHS.md): one that is missing and one that never
//! answers, each next to a healthy cluster, and Retry on both.
//!
//! The plugins are small shell stubs in the test's scratch directory. The hanging one takes the
//! real `CONNECT_TIMEOUT` to fail, so its test lasts a little over a minute.

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use flint_e2e::app::{App, AppOptions, WAIT};
use flint_e2e::fake_api::kubeconfig;
use kube::config::{ExecConfig, Kubeconfig};
use serde_json::{Value, json};

use crate::support::*;

/// The plugin's file name, the only part of its path the app may show.
const PLUGIN: &str = "flint-e2e-stub-plugin";

/// How long the hanging plugin's attempt may take to be reported: `CONNECT_TIMEOUT` and a margin.
const HANG_REPORTED: Duration = Duration::from_secs(90);

/// Answers with a credential once the `answer` file exists, and until then waits. Each run
/// records its process id and starts a child that waits the same way and records its own, with
/// its output detached so it cannot hold the plugin's pipe open. Both end by themselves once the
/// scratch directory is gone (or after five minutes).
const STUB: &str = r#"#!/bin/sh
dir=$(dirname "$0")
wait_for_answer() {
  waited=0
  while [ ! -e "$dir/answer" ]; do
    [ -d "$dir" ] && [ "$waited" -lt 300 ] || exit 1
    sleep 1
    waited=$((waited + 1))
  done
}
if [ "$1" = child ]; then
  wait_for_answer
  exit 0
fi
echo $$ >> "$dir/starts"
"$0" child </dev/null >/dev/null 2>&1 &
echo $! >> "$dir/children"
wait_for_answer
printf '%s' '{"apiVersion":"client.authentication.k8s.io/v1beta1","kind":"ExecCredential","status":{"token":"e2e-stub-token"}}'
"#;

/// A stub plugin's directory. `fake-a` runs the program at [`Plugin::path`], `fake-b` has no
/// plugin.
struct Plugin {
    dir: PathBuf,
}

impl Plugin {
    /// Sets `two`'s `kind-fake-a` to authenticate with the plugin, which is not installed yet.
    fn configure(two: &TwoClusters) -> Result<Plugin> {
        Self::configure_as(two, |plugin| plugin.path().display().to_string())
    }

    /// [`Plugin::configure`], with `command` as the kubeconfig names the program.
    fn configure_as(two: &TwoClusters, command: impl FnOnce(&Plugin) -> String) -> Result<Plugin> {
        let dir = two.scratch.path().join("plugin");
        std::fs::create_dir(&dir)?;
        let plugin = Plugin { dir };
        let path = two.kubeconfig();
        let mut config = Kubeconfig::read_from(&path)?;
        let user = config
            .auth_infos
            .iter_mut()
            .find(|user| user.name == TwoClusters::A)
            .and_then(|user| user.auth_info.as_mut())
            .context("kind-fake-a's user")?;
        user.exec = Some(serde_json::from_value::<ExecConfig>(json!({
            "apiVersion": "client.authentication.k8s.io/v1beta1",
            "command": command(&plugin),
            "interactiveMode": "Never",
        }))?);
        kubeconfig::write(&path, &config)?;
        Ok(plugin)
    }

    fn path(&self) -> PathBuf {
        self.dir.join(PLUGIN)
    }

    /// Puts the stub in place in one step, so the app never runs a half-written file.
    fn install(&self) -> Result<()> {
        let partial = self.dir.join("partial");
        std::fs::write(&partial, STUB)?;
        std::fs::set_permissions(&partial, std::fs::Permissions::from_mode(0o755))?;
        std::fs::rename(&partial, self.path())?;
        Ok(())
    }

    /// From now on the stub answers with a credential.
    fn answer(&self) -> Result<()> {
        std::fs::write(self.dir.join("answer"), "")?;
        Ok(())
    }

    /// The process id of each run so far.
    fn starts(&self) -> Vec<i32> {
        read_pids(&self.dir.join("starts"))
    }

    /// The process id of the child each run started.
    fn children(&self) -> Vec<i32> {
        read_pids(&self.dir.join("children"))
    }
}

/// Kills whatever is left of the stub, also when a test fails. A recorded id counts only while
/// it still runs this stub's file, since the system may have given it to another process.
impl Drop for Plugin {
    fn drop(&mut self) {
        let program = self.path().display().to_string();
        for pid in self.starts().into_iter().chain(self.children()) {
            if runs(pid, &program) {
                // SAFETY: kill takes plain integers, and `pid` was just seen running the stub.
                unsafe { libc::kill(pid, libc::SIGKILL) };
            }
        }
    }
}

fn read_pids(path: &Path) -> Vec<i32> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| line.trim().parse().ok())
        .collect()
}

/// Whether a process with this id exists (a zombie not reaped yet counts).
fn exists(pid: i32) -> bool {
    // SAFETY: signal 0 only checks the process; nothing is sent.
    let sent = unsafe { libc::kill(pid, 0) };
    sent == 0 || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

/// Whether process `pid` has `program` on its command line.
fn runs(pid: i32, program: &str) -> bool {
    std::process::Command::new("ps")
        .args(["-o", "command=", "-p", &pid.to_string()])
        .output()
        .is_ok_and(|ps| String::from_utf8_lossy(&ps.stdout).contains(program))
}

fn main_error(state: &Value) -> &str {
    state["main"]["error"].as_str().unwrap_or_default()
}

/// Retries the shown cluster and waits until it is connected and listing pods.
fn retry_connects(app: &App) -> Result<()> {
    app.dispatch("workspace::RetryConnection", Value::Null)?;
    app.wait_for("/main/view", Equals("connected".into()))?;
    app.wait_for("/nav/status", Equals("ready".into()))?;
    open_live(app, "pods", 17)?;
    Ok(())
}

// covers UP-04: a missing plugin is named in plain words, without its directory, at once; the
// other cluster stays connected and still works, and Retry connects once the plugin is installed.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_04_missing_exec_plugin_is_named_and_retries() -> Result<()> {
    let two = TwoClusters::start()?;
    let plugin = Plugin::configure(&two)?;
    let app = App::launch(AppOptions::new(two.kubeconfig()))?;
    app.wait_for("/kubeconfig/loaded", Equals(true.into()))?;

    connect(&app, TwoClusters::B)?;
    open_live(&app, "pods", 17)?;

    let started = Instant::now();
    app.select_cluster(TwoClusters::A)?;
    let state = app.wait_for("/main/view", Equals("failed".into()))?;
    assert!(started.elapsed() < WAIT, "{:?}", started.elapsed());
    let error = main_error(&state);
    assert!(
        error.starts_with(&format!(
            "the file `{PLUGIN}` of the exec auth plugin is missing"
        )),
        "{error}"
    );
    assert!(
        !error.contains(&plugin.dir.display().to_string()),
        "the plugin's directory is hidden: {error}"
    );
    assert!(
        two.a.requests().is_empty(),
        "no credential, so no request: {:?}",
        two.a.requests()
    );

    assert_eq!(sidebar(&state, TwoClusters::B)["connection"], "connected");

    // `fake-a` stays selected: selecting it again would start an attempt of its own.
    plugin.install()?;
    plugin.answer()?;
    retry_connects(&app)?;
    assert_eq!(plugin.starts().len(), 1, "one run, from the retry");
    assert!(!two.a.requests().is_empty());

    connect(&app, TwoClusters::B)?;
    open_live(&app, "pods", 17)?;
    Ok(())
}

// covers UP-04: switching away from a cluster whose plugin hangs ends the attempt and kills the
// plugin with the child it started, and the other cluster connects and lists. Selected again, the
// plugin runs anew, fails at the connect timeout while the UI answers, and is killed the same way;
// Retry runs it once more.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_04_hanging_exec_plugin_times_out_and_retries() -> Result<()> {
    let two = TwoClusters::start()?;
    let plugin = Plugin::configure(&two)?;
    plugin.install()?;
    let app = App::launch(AppOptions::new(two.kubeconfig()))?;
    app.wait_for("/kubeconfig/loaded", Equals(true.into()))?;

    app.select_cluster(TwoClusters::A)?;
    app.wait_for("/main/view", Equals("connecting".into()))?;
    let starts = until("the plugin to start", || plugin.starts(), |s| s.len() == 1)?;
    let abandoned = starts[0];
    let children = until("its child to start", || plugin.children(), |c| c.len() == 1)?;
    let abandoned_child = children[0];
    assert!(exists(abandoned), "the plugin is waiting");
    assert!(exists(abandoned_child), "its child is waiting");

    // A credential that runs a program does not go on in the background.
    connect(&app, TwoClusters::B)?;
    open_live(&app, "pods", 17)?;
    let state = app.state()?;
    assert_ne!(sidebar(&state, TwoClusters::A)["connection"], "connecting");
    until(
        "the plugin to be killed",
        || exists(abandoned),
        |alive| !alive,
    )?;
    until(
        "its child to be killed",
        || exists(abandoned_child),
        |alive| !alive,
    )?;
    assert!(two.a.requests().is_empty(), "{:?}", two.a.requests());

    // Back on the hanging cluster: a new attempt, which stays selected until it runs out.
    let started = Instant::now();
    app.select_cluster(TwoClusters::A)?;
    let starts = until(
        "the plugin to run again",
        || plugin.starts(),
        |s| s.len() == 2,
    )?;
    let hung = starts[1];
    let children = until("its new child", || plugin.children(), |c| c.len() == 2)?;
    let child = children[1];
    assert!(app.actions()?["actions"].as_array().is_some());
    // From five seconds on the screen names the command it waits for.
    std::thread::sleep(Duration::from_secs(7).saturating_sub(started.elapsed()));
    app.screenshot_themes("up04-slow-sign-in")?;
    let left = HANG_REPORTED.saturating_sub(started.elapsed());
    let state = app.wait_for_within("/main/view", Equals("failed".into()), left)?;
    assert!(two.a.requests().is_empty(), "{:?}", two.a.requests());
    let error = main_error(&state);
    assert!(error.contains("1m0s"), "{error}");
    assert!(
        error.contains(&format!("waiting for the exec plugin `{PLUGIN}`")),
        "{error}"
    );
    app.screenshot_themes("up04-sign-in-timeout")?;
    assert!(
        !error.contains(&plugin.dir.display().to_string()),
        "the plugin's directory is hidden: {error}"
    );
    until("the plugin to be killed", || exists(hung), |alive| !alive)?;
    until("its child to be killed", || exists(child), |alive| !alive)?;
    assert_eq!(
        plugin.starts(),
        [abandoned, hung],
        "no further run without a retry"
    );

    plugin.answer()?;
    retry_connects(&app)?;
    assert_eq!(plugin.starts().len(), 3, "Retry ran the plugin again");
    assert!(!two.a.requests().is_empty());
    Ok(())
}

// covers UP-06: the file of a connected cluster is edited so that it signs in with a program. The
// window says so, names the command and waits; the program runs once, after Connect.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_06_an_edited_sign_in_program_waits_for_connect() -> Result<()> {
    let two = TwoClusters::start()?;
    let app = App::launch(AppOptions::new(two.kubeconfig()))?;
    app.wait_for("/kubeconfig/loaded", Equals(true.into()))?;
    connect(&app, TwoClusters::A)?;
    open_live(&app, "pods", 17)?;

    let kubeconfig = two.kubeconfig();
    let plugin = app.edit_kubeconfig([&kubeconfig], || Plugin::configure(&two))?;
    plugin.install()?;
    plugin.answer()?;
    let state = app.wait_for("/main/view", Equals("failed".into()))?;
    let expected =
        format!("Its definition in your kubeconfig changed. Connecting runs {PLUGIN} to sign in.");
    assert_eq!(main_error(&state), expected);
    app.wait_for_stable_bounds("connection-command")?;
    app.screenshot_themes("up06-edited-sign-in")?;

    // The question stays, also when the cluster is picked where it is selected.
    app.select_cluster(TwoClusters::A)?;
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(main_error(&app.state()?), expected);
    assert!(plugin.starts().is_empty(), "{:?}", plugin.starts());

    // The list that was open comes back once it is connected, so the main area is no sign of it.
    app.click("connection-retry")?;
    app.wait_for("/nav/status", Equals("ready".into()))?;
    let state = app.state()?;
    assert_eq!(sidebar(&state, TwoClusters::A)["connection"], "connected");
    open_live(&app, "pods", 17)?;
    assert_eq!(plugin.starts().len(), 1, "one run, from Connect");
    app.screenshot("up06-edited-sign-in-connected")?;
    Ok(())
}

/// Edits `two`'s `kind-fake-a` to sign in with a plugin that answers at once, while `app` runs.
fn edit_to_plugin(app: &App, two: &TwoClusters) -> Result<Plugin> {
    let kubeconfig = two.kubeconfig();
    let plugin = app.edit_kubeconfig([&kubeconfig], || Plugin::configure(two))?;
    plugin.install()?;
    plugin.answer()?;
    app.wait_for(
        "/clusters",
        Any(json!({"name": TwoClusters::A, "connection": "failed"})),
    )?;
    app.wait_for_stable_bounds("connection-command")?;
    Ok(plugin)
}

/// The question goes on waiting, and nothing runs before its Connect, which connects.
fn connects_on_click_alone(app: &App, plugin: &Plugin) -> Result<()> {
    std::thread::sleep(Duration::from_secs(3));
    assert!(plugin.starts().is_empty(), "{:?}", plugin.starts());
    app.click("connection-retry")?;
    app.wait_for(
        "/clusters",
        Any(json!({"name": TwoClusters::A, "connection": "connected"})),
    )?;
    assert_eq!(plugin.starts().len(), 1, "one run, from Connect");
    Ok(())
}

// covers UP-06, UP-51: with a YAML edit that is not applied yet, the question of its edited cluster
// shows above it, and connecting leaves the edit in the editor.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_06_an_edited_sign_in_asks_above_an_unapplied_edit() -> Result<()> {
    let two = TwoClusters::start()?;
    let app = App::launch(AppOptions::new(two.kubeconfig()))?;
    app.wait_for("/kubeconfig/loaded", Equals(true.into()))?;
    connect(&app, TwoClusters::A)?;
    app.open_view("deployments")?;
    app.wait_for(
        "/list/rows",
        Any(json!({"namespace": "demo", "name": "web"})),
    )?;
    app.select_row(Some("demo"), "web")?;
    app.wait_for("/detail/fetch", Equals("loaded".into()))?;
    app.dispatch("detail::ShowYaml", Value::Null)?;
    app.wait_for("/detail/edit_blocked", Equals(Value::Null))?;
    app.dispatch("detail::EditYaml", Value::Null)?;
    app.wait_for("/detail/edit", Equals("editing".into()))?;
    app.wait_for("/focus", Equals("detail_yaml".into()))?;
    app.press_key("secondary-down")?;
    app.type_text("# not applied yet")?;

    let plugin = edit_to_plugin(&app, &two)?;
    assert_eq!(app.state()?["detail"]["edit"], "editing");
    app.screenshot_themes("up06-question-above-edit")?;
    connects_on_click_alone(&app, &plugin)?;
    assert_eq!(app.state()?["detail"]["edit"], "editing");
    assert!(two.a.writes().is_empty(), "{:?}", two.a.writes());
    app.screenshot("up06-question-above-edit-connected")?;
    // The edit would be asked about on the way out.
    app.dispatch("detail::Close", Value::Null)?;
    app.wait_for("/dialog/title", Equals("Discard unapplied edit?".into()))?;
    app.dispatch("ui::Confirm", Value::Null)?;
    app.wait_for("/detail", Equals(Value::Null))?;
    Ok(())
}

// covers UP-06, UP-82: in an open set that is not saved, the question of its edited member shows
// over the list. Nothing closes the set, and connecting brings the member's rows back.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_06_an_edited_sign_in_asks_over_an_open_set() -> Result<()> {
    let two = TwoClusters::start()?;
    let app = App::launch(AppOptions::new(two.kubeconfig()))?;
    app.wait_for("/kubeconfig/loaded", Equals(true.into()))?;
    connect(&app, TwoClusters::A)?;
    crate::cluster_sets::open_together(&app, &[TwoClusters::A, TwoClusters::B])?;
    app.wait_for("/sets/open/list/rows", Test::at_least(34))?;

    let plugin = edit_to_plugin(&app, &two)?;
    app.select_cluster(TwoClusters::A)?;
    let state = app.state()?;
    assert!(state["sets"]["open"].is_object(), "{}", state["sets"]);
    assert!(state["dialog"].is_null(), "{}", state["dialog"]);
    app.screenshot_themes("up06-question-over-set")?;
    connects_on_click_alone(&app, &plugin)?;
    let state = app.wait_for("/sets/open/list/rows", Test::at_least(34))?;
    assert!(state["dialog"].is_null(), "{}", state["dialog"]);
    app.screenshot("up06-question-over-set-connected")?;
    Ok(())
}

/// How long a debug build gives the login shell, in milliseconds.
const SHELL_TIMEOUT_ENV: &str = "FLINT_SHELL_TIMEOUT_MS";

/// A login shell that notes its process id in `asked`, waits for `go` and then runs the script it
/// is given as a shell does, with the stub plugin's directory on its `PATH`.
const LOGIN_SHELL: &str = r#"#!/bin/sh
dir=$(dirname "$0")
echo $$ > "$dir/asked"
while [ -d "$dir" ] && [ ! -e "$dir/go" ]; do
  sleep 0.05
done
echo answered > "$dir/answered"
PATH="$dir:/usr/bin:/bin" exec /bin/sh -c "$2"
"#;

impl Plugin {
    /// Puts [`LOGIN_SHELL`] next to the stub.
    fn login_shell(&self) -> Result<PathBuf> {
        let shell = self.dir.join("login-shell");
        std::fs::write(&shell, LOGIN_SHELL)?;
        std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o755))?;
        Ok(shell)
    }

    fn has(&self, name: &str) -> bool {
        self.dir.join(name).exists()
    }
}

// covers UP-05: the window lists the clusters and one without a plugin connects while the login
// shell is still asked for its PATH. A cluster whose plugin is only on that PATH shows that it
// connects, runs nothing until the shell answers, and then connects.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_05_the_window_shows_before_the_login_shell_answers() -> Result<()> {
    let two = TwoClusters::start()?;
    let plugin = Plugin::configure_as(&two, |_| PLUGIN.to_owned())?;
    plugin.install()?;
    plugin.answer()?;
    let shell = plugin.login_shell()?;
    // A limit that a slow machine never reaches: the test says when the shell answers.
    let app = App::launch(
        AppOptions::new(two.kubeconfig())
            .login_shell(shell)
            .env(SHELL_TIMEOUT_ENV, "600000"),
    )?;
    app.wait_for("/kubeconfig/loaded", Equals(true.into()))?;
    app.select_cluster(TwoClusters::A)?;
    app.wait_for("/main/view", Equals("connecting".into()))?;
    until(
        "the login shell to be asked",
        || plugin.has("asked"),
        |asked| *asked,
    )?;
    assert!(!plugin.has("answered"), "it has not answered yet");
    assert!(plugin.starts().is_empty(), "nothing runs before it does");

    std::fs::write(plugin.dir.join("go"), "")?;
    app.wait_for("/main/view", Equals("connected".into()))?;
    assert_eq!(plugin.starts().len(), 1);
    assert!(app.log().contains("PATH from login shell"));
    Ok(())
}

// covers UP-05: a login shell that never answers is given up on after its limit, and the plugin's
// error says that the fallback PATH was searched. The window was up before that.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_05_a_login_shell_that_hangs_falls_back() -> Result<()> {
    let two = TwoClusters::start()?;
    let plugin = Plugin::configure_as(&two, |_| PLUGIN.to_owned())?;
    plugin.install()?;
    plugin.answer()?;
    let shell = plugin.login_shell()?;
    // Longer than the 3 s of a release, so a slow machine has the window up well before it.
    let app = App::launch(
        AppOptions::new(two.kubeconfig())
            .login_shell(&shell)
            .env(SHELL_TIMEOUT_ENV, "12000"),
    )?;
    app.wait_for("/kubeconfig/loaded", Equals(true.into()))?;
    let asked = until(
        "the login shell to be asked",
        || read_pids(&plugin.dir.join("asked")),
        |asked| asked.len() == 1,
    )?[0];
    assert!(
        runs(asked, &shell.display().to_string()),
        "the window is up while the login shell hangs"
    );
    connect(&app, TwoClusters::B)?;

    app.select_cluster(TwoClusters::A)?;
    let state = app.wait_for("/main/view", Equals("failed".into()))?;
    let error = main_error(&state);
    assert!(
        error.contains("fallback PATH: the login shell could not be read"),
        "{error}"
    );
    assert!(plugin.starts().is_empty());
    until(
        "the login shell to be ended",
        || exists(asked),
        |there| !there,
    )?;
    assert!(app.log().contains("PATH from fallback"));
    Ok(())
}
