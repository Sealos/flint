//! UP-123 with Home alone: a cluster kept watching whose sign-in runs a command, with its
//! background sign-in consent saved, is read from the launch. With only the home screen open,
//! never its overview, its card gets a first metrics sample and its problem counts, and the
//! problems across clusters cover it.

use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;

use anyhow::{Context as _, Result};
use flint_e2e::app::{App, AppOptions};
use flint_e2e::backend::TestCluster;
use flint_e2e::fake_api::{MetricsTarget, Options, kubeconfig};
use kube::config::{ExecConfig, Kubeconfig};
use serde_json::{Value, json};

use flint_core::handle::{Command, CoreConfig, CoreHandle};
use flint_core::keep_watching::KeepWatching;
use flint_core::{Settings, WatchTiming, settings};

use crate::support::{Contains, Equals};

/// A sign-in command like `aws eks get-token`: a second's work, then a token good for 15 minutes.
const PLUGIN: &str = r#"#!/bin/sh
sleep 1
at=$(date -u -v+15M +%Y-%m-%dT%H:%M:%SZ)
printf '{"apiVersion":"client.authentication.k8s.io/v1","kind":"ExecCredential","status":{"token":"e2e-token","expirationTimestamp":"%s"}}' "$at"
"#;

/// Points `cluster`'s only user at a plugin in its scratch directory, which answers after a
/// second, as `aws eks get-token` does.
fn sign_in_with_a_plugin(cluster: &TestCluster, dir: &std::path::Path) -> Result<PathBuf> {
    let program = dir.join("flint-e2e-token-plugin");
    std::fs::write(&program, PLUGIN)?;
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755))?;
    let mut config = Kubeconfig::read_from(&cluster.kubeconfig)?;
    let user = config
        .auth_infos
        .first_mut()
        .and_then(|user| user.auth_info.as_mut())
        .context("the context's user")?;
    *user = Default::default();
    user.exec = Some(serde_json::from_value::<ExecConfig>(json!({
        "apiVersion": "client.authentication.k8s.io/v1",
        "command": program,
        "interactiveMode": "Never",
    }))?);
    kubeconfig::write(&cluster.kubeconfig, &config)?;
    Ok(program)
}

/// Turns on keep watching and background sign-in for `context` on a core of its own, the way
/// the Settings switch does, and returns the settings it saved, the consent included.
fn consent_saved_by_a_core(cluster: &TestCluster, context: &str) -> Result<String> {
    let dir = tempfile::tempdir()?;
    let config_dir = dir.path().join("config");
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let handle = CoreHandle::start(CoreConfig {
            config_dir: config_dir.clone(),
            settings: Settings::default(),
            settings_error: None,
            kubeconfig_base: vec![cluster.kubeconfig.clone()],
            home: None,
            watch_files: false,
            watch_timing: WatchTiming::default(),
        })?;
        let view = |handle: &CoreHandle| {
            let handle = handle.clone();
            let context = context.to_owned();
            async move { handle.keep_watching().await.get(&context).cloned() }
        };
        let definition = poll(|| view(&handle), |v| v.is_some())
            .await?
            .and_then(|v| v.definition);
        handle.send(Command::SetKeepWatching {
            cluster: context.to_owned(),
            definition,
        });
        let shown = poll(
            || view(&handle),
            |v| v.as_ref().is_some_and(|v| v.status != KeepWatching::Off),
        )
        .await?
        .and_then(|v| v.shown_sign_in)
        .context("a sign-in command to show")?;
        let offer = handle
            .offer_keep_watching(context, shown)
            .await
            .map_err(anyhow::Error::msg)?;
        handle.send(Command::ApproveKeepWatching(offer.approve()));
        let saved = || async {
            settings::load_settings(&config_dir)
                .ok()
                .and_then(|saved| saved.watched_cluster(context).cloned())
        };
        poll(saved, |entry| {
            entry.as_ref().is_some_and(|entry| entry.sign_in.is_some())
        })
        .await?;
        anyhow::Ok(())
    })?;
    let text = std::fs::read_to_string(config_dir.join("settings.toml"))?;
    // The harness gives the app its own PATH line.
    Ok(text
        .lines()
        .filter(|line| !line.starts_with("path ="))
        .map(|line| format!("{line}\n"))
        .collect())
}

/// Calls `observe` until `done` holds, for up to 20 s.
async fn poll<T, F: std::future::Future<Output = T>>(
    observe: impl Fn() -> F,
    done: impl Fn(&T) -> bool,
) -> Result<T> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let seen = observe().await;
        if done(&seen) {
            return Ok(seen);
        }
        anyhow::ensure!(std::time::Instant::now() < deadline, "timed out");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

// covers UP-123: Home alone reads a kept cluster signed in by its saved consent, at once.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_123_home_alone_reads_a_kept_plugin_cluster_after_a_restart() -> Result<()> {
    let cluster = TestCluster::fake(Options::default())?;
    let fake = cluster.fake_server().expect("a fake server");
    fake.set_metrics(
        &MetricsTarget::node("flint-dev-control-plane"),
        "500m",
        "128Mi",
    );
    let plugin_dir = tempfile::tempdir()?;
    sign_in_with_a_plugin(&cluster, plugin_dir.path())?;
    let context = cluster.context.clone();

    // The automation build can't turn background sign-in on (only a person may), so a core
    // gives the consent, as the switch does, and saves it with the entry.
    let settings = consent_saved_by_a_core(&cluster, &context)?;

    // Home alone reads it from the launch, within the usual wait.
    let app = App::launch(
        AppOptions::new(&cluster.kubeconfig)
            .settings(&settings)
            .kept_watching(&context),
    )?;
    app.wait_for("/main/view", Equals("home".into()))?;
    let state = app.wait_for("/main/watched/0/cpu_level", Equals("healthy".into()))?;
    assert_eq!(state["main"]["watched"][0]["status"], "watching", "{state}");
    let state = app.wait_for(
        "/main/coverage",
        Equals("1 watched · 1 fully checked · 0 need sign-in · 0 unavailable".into()),
    )?;
    let home = &state["main"];
    assert!(
        home["watched"][0]["updated"].is_string(),
        "the card was read: {home}"
    );
    let card = home["watched"][0]["card"].as_str().unwrap_or_default();
    assert!(
        !card.contains("checking…") && !card.contains("cannot be checked"),
        "every count was read: {card}"
    );
    assert_eq!(home["problems"]["not_covered"], json!([]), "{home}");
    assert_ne!(home["problems"]["status"], "Problem data is unavailable.");
    // Nothing was opened: the card alone read the cluster.
    assert_eq!(state["active_cluster"], Value::Null, "{state}");
    assert!(fake.writes().is_empty());
    app.quit()?;
    Ok(())
}

// A kept cluster whose server can't be reached is not shown as starting or watching: its Home card
// says so, why and when it tries again, with a warning dot, and the line on top counts it as
// unavailable.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn home_says_why_a_kept_cluster_cannot_be_reached() -> Result<()> {
    let cluster = TestCluster::fake(Options::default())?;
    let fake = cluster.fake_server().expect("a fake server");
    // Its static token stays; its server is a port nothing listens on.
    let unreachable = "https://127.0.0.1:1";
    let mut config = Kubeconfig::read_from(&cluster.kubeconfig)?;
    config
        .clusters
        .first_mut()
        .and_then(|named| named.cluster.as_mut())
        .context("the context's cluster")?
        .server = Some(unreachable.to_owned());
    kubeconfig::write(&cluster.kubeconfig, &config)?;
    let context = cluster.context.clone();
    let settings =
        format!("[[watched_clusters]]\ncontext = \"{context}\"\nserver = \"{unreachable}\"\n");

    let app = App::launch(
        AppOptions::new(&cluster.kubeconfig)
            .settings(&settings)
            .kept_watching(&context),
    )?;
    app.wait_for("/main/view", Equals("home".into()))?;
    let state = app.wait_for(
        "/main/watched/0/note",
        Contains("Can't reach the cluster: ".into()),
    )?;
    let card = &state["main"]["watched"][0];
    let note = card["note"].as_str().unwrap_or_default();
    assert!(note.contains("Trying again "), "{note}");
    assert_eq!(card["status"], "can't reach", "{card}");
    assert_eq!(card["dot"], "warning", "{card}");
    assert_eq!(card["card"], Value::Null, "no values to show: {card}");
    app.wait_for(
        "/main/coverage",
        Equals("1 watched · 0 fully checked · 0 need sign-in · 1 unavailable".into()),
    )?;
    assert!(fake.writes().is_empty());
    app.quit()?;
    Ok(())
}
