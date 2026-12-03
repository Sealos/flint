//! Sidebar search and pins, through the text field and the cluster's context menu.

use anyhow::{Context as _, Result};
use flint_e2e::app::{App, AppOptions};
use serde_json::json;

use crate::support::*;

#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn filter_then_pin_a_cluster_from_its_row() -> Result<()> {
    let two = TwoClusters::start()?;
    let (a, b) = (TwoClusters::A, TwoClusters::B);
    let app = App::launch(AppOptions::new(two.kubeconfig()))?;
    app.wait_for("/clusters/0/name", Equals(json!(a)))?;
    app.click("cluster-filter")?;
    app.type_text(b)?;
    let state = app.wait_for("/clusters/0/name", Equals(json!(b)))?;
    assert_eq!(cluster_names(&state), [b]);
    app.press_key("escape")?;
    app.wait_for("/clusters/1/name", Equals(json!(b)))?;

    app.right_click(&format!("cluster-{b}"))?;
    let state = app.wait_for("/menu/entries", Any(json!({"label": "Pin to Top"})))?;
    let entries = state["menu"]["entries"]
        .as_array()
        .context("cluster menu")?;
    let index = entries
        .iter()
        .position(|e| e["label"] == "Pin to Top")
        .context("pin entry")?;
    for _ in entries[..=index].iter().filter(|e| e["enabled"] != false) {
        app.press_key("down")?;
    }
    app.press_key("enter")?;
    let state = app.wait_for("/clusters/0/name", Equals(json!(b)))?;
    assert_eq!(cluster_names(&state), [b, a]);
    assert_eq!(state["clusters"][0]["pinned"], true);
    let settings: toml::Table =
        std::fs::read_to_string(app.config_dir().join("settings.toml"))?.parse()?;
    assert_eq!(
        settings["pinned_clusters"].as_array().unwrap(),
        &[toml::Value::String(b.into())]
    );
    Ok(())
}
