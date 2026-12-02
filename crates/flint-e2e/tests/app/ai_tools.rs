//! UP-93: the app never starts an AI command line tool without an action.

use std::os::unix::fs::PermissionsExt as _;
use std::process::Command;

use anyhow::Result;
use flint_e2e::app::{App, AppOptions};
use serde_json::{Value, json};

use crate::support::*;

const CLUSTER: &str = TwoClusters::A;
const NAMESPACE: &str = "demo";
const POD: &str = "web-69c6f74b8b-qv4xv";

/// Whether the pod log tab displays `line`.
fn log_line_shown(state: &Value, line: &str) -> bool {
    state["dock"]["tabs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|t| t["kind"] == "pod_logs")
        .filter_map(|t| t["logs"]["last_lines"].as_array())
        .flatten()
        .any(|l| l["text"] == line)
}

// covers UP-93: browsing a cluster and reading logs never start an AI command line tool found on
// the PATH.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_93_nothing_sent_without_action() -> Result<()> {
    let two = TwoClusters::start()?;
    let bin = two.scratch.path().join("bin");
    std::fs::create_dir(&bin)?;
    let ran = two.scratch.path().join("claude-ran");
    let claude = bin.join("claude");
    std::fs::write(
        &claude,
        format!("#!/bin/sh\necho run >> '{}'\n", ran.display()),
    )?;
    std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755))?;
    // The detector works: running the stand-in leaves its mark.
    assert!(Command::new(&claude).status()?.success());
    assert!(ran.exists());
    std::fs::remove_file(&ran)?;

    let line = "a known log line";
    two.a.set_log(NAMESPACE, POD, &format!("{line}\n"));
    let path = format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", bin.display());
    let app = App::launch(
        AppOptions::new(two.kubeconfig())
            .settings(&format!("path = \"{path}\"\n"))
            .env("PATH", &path),
    )?;
    app.wait_for("/kubeconfig/loaded", Equals(true.into()))?;
    connect(&app, CLUSTER)?;
    open_live(&app, "pods", 1)?;
    app.select_row(Some(NAMESPACE), POD)?;
    app.wait_for("/detail/fetch", Equals("loaded".into()))?;
    app.dispatch("detail::OpenLogs", Value::Null)?;
    app.wait_for("/dock/tabs", Any(json!({"kind": "pod_logs"})))?;
    until(
        "the known line in the log tab",
        || app.state().is_ok_and(|s| log_line_shown(&s, line)),
        |shown| *shown,
    )?;

    // After the app and everything in its process group have gone, so a late start counts too.
    let group = libc::pid_t::try_from(app.pid())?;
    app.quit()?;
    // SAFETY: signal 0 only checks that a process of the group exists.
    until(
        "the app's child processes to exit",
        || unsafe { libc::killpg(group, 0) == 0 },
        |still| !still,
    )?;
    assert!(!ran.exists(), "an AI tool ran without an action");
    Ok(())
}
