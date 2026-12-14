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

use crate::support::{Equals, until};

/// A sign-in command like `aws eks get-token`: a second's work, then a token good for 15 minutes.
const PLUGIN: &str = r#"#!/bin/sh
sleep 1
at=$(date -u -v+15M +%Y-%m-%dT%H:%M:%SZ)
printf '{"apiVersion":"client.authentication.k8s.io/v1","kind":"ExecCredential","status":{"token":"e2e-token","expirationTimestamp":"%s"}}' "$at"
"#;

/// Points `cluster`'s only user at a plugin in its scratch directory, which answers at once.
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

    // Keep watching and its background sign-in, turned on in Settings and saved.
    let app = App::launch(AppOptions::new(&cluster.kubeconfig).kept_watching(&context))?;
    app.wait_for("/main/view", Equals("home".into()))?;
    app.press_key("secondary-,")?;
    app.wait_for("/settings/open", Equals(true.into()))?;
    app.dispatch(
        "settings::ShowSettingsSection",
        json!({ "section": "cluster_overrides" }),
    )?;
    app.click("settings-override-add")?;
    app.wait_for("/settings/thresholds/candidates", Equals(json!([context])))?;
    app.click("settings-override-pick-0")?;
    app.wait_for(
        "/settings/thresholds/overrides/0/cluster",
        Equals(context.clone().into()),
    )?;
    app.dispatch(
        "settings::EditClusterKeepWatching",
        json!({ "cluster": context, "enabled": true }),
    )?;
    let consent = "/settings/thresholds/overrides/0/sign_in_consent";
    app.wait_for(consent, Equals(false.into()))?;
    app.click("settings-override-0-sign-in")?;
    app.wait_for(consent, Equals(true.into()))?;
    app.dispatch("settings::SaveSettings", Value::Null)?;
    let state = app.wait_for("/settings/dirty", Equals(false.into()))?;
    let row = &state["settings"]["thresholds"]["overrides"][0];
    assert_eq!(row["keep_watching_note"], Value::Null, "{row}");
    let path = app.config_dir().join("settings.toml");
    until(
        "the consent saved with the entry",
        || std::fs::read_to_string(&path).unwrap_or_default(),
        |saved| saved.contains("[watched_clusters.sign_in]"),
    )?;
    let scratch = app.quit()?;

    // Launched again, Home alone reads it, within the usual wait.
    let app = App::launch(
        AppOptions::new(&cluster.kubeconfig)
            .reuse(scratch)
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
