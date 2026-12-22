//! The Record trouble column of Settings' Cluster overrides (#110, ADR-0018).
//!
//! The column shows each row's saved choice, `auto_record_clusters` in `settings.toml`, and edits
//! it in the Settings draft like the other overrides. It is off for every cluster by default.
//! Turned on, it is pinned to the server the context points to now, with its proxy
//! ([`flint_core::kubeconfig::ContextInfo::grant_server`]), so only a context in the kubeconfig
//! with a server can be turned on; turning it off always can, also for a context gone from the
//! kubeconfig. It records only while the cluster is kept watching: a row that is not says so.

use flint_core::recordings::{MAX_AUTO_FOR, MAX_AUTO_PODS, MAX_AUTO_RECORDINGS};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{Disableable as _, Sizable as _, Theme};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use serde::Deserialize;

use super::registry;
use super::settings_draft::Change;
use super::settings_thresholds::{OverrideRow, ThresholdStop};
use super::settings_view::{SettingsPage, Stop, ring};

/// Record a cluster's trouble by itself, or stop, in the Settings draft. Turning it on needs the
/// cluster in the kubeconfig with a server; it records while the cluster is kept watching.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = settings, no_json)]
#[serde(deny_unknown_fields)]
pub struct EditClusterAutoRecord {
    pub cluster: String,
    pub enabled: bool,
}

/// The column's heading.
pub const HEADING: &str = "Record trouble";

/// What the column's control says it does, with every limit it records within.
fn what_it_does() -> String {
    format!(
        "Record a workload's logs, events and usage by itself when it crash-loops, runs out of \
         memory or its Job fails, while this cluster is kept watching. At most {MAX_AUTO_PODS} \
         pods each, and {MAX_AUTO_RECORDINGS} such recordings at once over all clusters: \
         Recordings lists what was left out. Stops 30 minutes after it is healthy again, or \
         after {} hours.",
        MAX_AUTO_FOR.as_secs() / 3600
    )
}

/// What a row adds to [`what_it_does`] while it is not kept watching.
const NOT_WATCHED: &str = "This cluster is not kept watching: it records once it is.";

/// What a row that can't be turned on says.
const NO_SERVER: &str = "Flint can record trouble only for a cluster in your kubeconfig with a \
                         server.";

/// The draft's write that turns `context`'s Record trouble on at `server` (its grant server), or
/// off (`None`).
pub fn change(context: &str, server: Option<String>) -> Change {
    Change::AutoRecord {
        context: context.to_owned(),
        server,
    }
}

/// Whether `row` can be turned on: the kubeconfig defines it with a server to pin it to.
pub fn can_turn_on(row: &OverrideRow) -> bool {
    row.known && row.server.is_some() && row.watch_server.is_some()
}

/// The row's tooltip: why it can't be turned on, else what it does, and whether it waits for
/// Keep watching.
pub fn tip(row: &OverrideRow, on: bool, kept_watching: bool) -> String {
    if !on && !can_turn_on(row) {
        return NO_SERVER.to_owned();
    }
    if kept_watching {
        what_it_does()
    } else {
        format!("{} {NOT_WATCHED}", what_it_does())
    }
}

/// What the control shows, and what it tells assistive technology: on, but waiting, while the
/// cluster is not kept watching, since nothing is recorded then.
fn state(on: bool, kept_watching: bool) -> (&'static str, &'static str) {
    match (on, kept_watching) {
        (true, true) => ("On", "On"),
        (true, false) => (
            "On, waiting",
            "On, waiting: records once Keep watching is on",
        ),
        (false, _) => ("Off", "Off"),
    }
}

/// The row's Record trouble control, `on` as the draft over the file shows it.
pub fn cell(
    page: &SettingsPage,
    index: usize,
    row: &OverrideRow,
    on: bool,
    kept_watching: bool,
    width: f32,
    theme: &Theme,
) -> impl IntoElement {
    let stop = ThresholdStop::Record(index);
    let (label, spoken) = state(on, kept_watching);
    ring(
        page,
        Stop::Threshold(stop),
        theme,
        Button::new(stop.id())
            .small()
            .when(!on, |b| b.ghost())
            // "On, waiting" may need more.
            .min_w(px(width))
            .accessibility_label(format!("{HEADING} {}: {spoken}", row.context))
            .label(label)
            .tooltip(tip(row, on, kept_watching))
            // Turning it off always can.
            .disabled(!on && !can_turn_on(row))
            .on_click(registry::on_click(EditClusterAutoRecord {
                cluster: row.context.clone(),
                enabled: !on,
            })),
    )
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use flint_core::Settings;

    use super::super::settings_draft::{Field, SettingsDraft};
    use super::super::settings_thresholds::{KnownCluster, OverrideRow, override_rows};
    use super::{NO_SERVER, NOT_WATCHED, can_turn_on, change, state, tip};

    const GRANT: &str = "https://alpha.example:6443";

    fn known(context: &str) -> KnownCluster {
        KnownCluster {
            context: context.to_owned(),
            server: Some(GRANT.to_owned()),
            watch_server: Some(GRANT.to_owned()),
        }
    }

    fn row(shown: &Settings, clusters: &[KnownCluster], context: &str) -> OverrideRow {
        override_rows(shown, clusters, &[context.to_owned()])
            .into_iter()
            .find(|row| row.context == context)
            .unwrap()
    }

    // Turning it on puts the grant server in the draft; the row shows it On, and a context
    // repointed elsewhere shows Off. Off puts no server, and the row shows Off.
    #[test]
    fn the_draft_holds_the_grant_server_and_the_row_shows_it() {
        let file = Arc::new(Settings::default());
        let clusters = [known("alpha")];
        let mut draft = SettingsDraft::default();
        assert!(!row(&draft.shown(&file), &clusters, "alpha").auto_record(&draft.shown(&file)));

        draft.edit(change("alpha", Some(GRANT.to_owned())), &file);
        assert_eq!(
            draft.edit_of(&Field::AutoRecord("alpha".into())),
            Some(&change("alpha", Some(GRANT.to_owned())))
        );
        let shown = draft.shown(&file);
        assert!(row(&shown, &clusters, "alpha").auto_record(&shown));
        let repointed = [KnownCluster {
            watch_server: Some("https://elsewhere.example".into()),
            ..known("alpha")
        }];
        assert!(!row(&shown, &repointed, "alpha").auto_record(&shown));

        // Saved, then turned off in the draft.
        let saved = Arc::new(shown);
        let mut draft = SettingsDraft::default();
        let rows = override_rows(&saved, &clusters, &[]);
        assert_eq!(rows.len(), 1, "a cluster recording trouble has a row");
        assert!(rows[0].auto_record(&saved));
        draft.edit(change("alpha", None), &saved);
        assert_eq!(
            draft.edit_of(&Field::AutoRecord("alpha".into())),
            Some(&change("alpha", None))
        );
        let shown = draft.shown(&saved);
        assert!(!row(&shown, &clusters, "alpha").auto_record(&shown));
    }

    // A context gone from the kubeconfig shows its entry On, so it can be turned off, but can't
    // be turned on; the tooltip says when the row waits for Keep watching.
    #[test]
    fn only_a_context_with_a_server_turns_on() {
        let mut file = Settings::default();
        file.auto_record_clusters
            .push(flint_core::settings::AutoRecordCluster {
                context: "gone".into(),
                server: GRANT.into(),
            });
        let gone = row(&file, &[], "gone");
        assert!(gone.auto_record(&file));
        assert!(!can_turn_on(&gone));
        assert_eq!(tip(&gone, false, false), NO_SERVER);
        assert_ne!(tip(&gone, true, true), NO_SERVER, "off always can");

        let alpha = row(&file, &[known("alpha")], "alpha");
        assert!(can_turn_on(&alpha));
        assert!(tip(&alpha, false, false).ends_with(NOT_WATCHED));
        assert!(!tip(&alpha, false, true).contains(NOT_WATCHED));
    }

    #[test]
    fn the_tooltip_names_every_limit_and_a_waiting_row_says_so() {
        let file = Settings::default();
        let tip = tip(&row(&file, &[known("alpha")], "alpha"), true, true);
        for limit in ["10 pods", "4 such recordings", "4 hours", "30 minutes"] {
            assert!(tip.contains(limit), "{limit}: {tip}");
        }
        assert_eq!(state(true, true).0, "On");
        assert_eq!(state(true, false).0, "On, waiting");
        assert_eq!(state(false, false).0, "Off");
    }
}
