//! The Keep watching column of Settings' Cluster overrides (#961, ADR-0012).
//!
//! The column shows each row's saved choice, `watched_clusters` in `settings.toml`, and edits it
//! in the Settings draft like the other overrides. There is no global default: a cluster
//! without an entry is off. The core checks a Save that turns it on as it checks the overview's
//! toggle, the cap of [`MAX_WATCHED_CLUSTERS`](flint_core::keep_watching::MAX_WATCHED_CLUSTERS)
//! included, and saving it never lets a sign-in command run.
//!
//! A cluster whose sign-in runs a command asks for the same consent as the overview: the
//! background sign-in switch, under the row, naming the command. Only a click on that switch
//! gives it, never an action, a key or automation, and it is never saved. A Save without it
//! leaves the cluster off and the row says why ([`DECLINED`]). Once the Save is written, the
//! consent goes to the core as the overview's switch sends it, for the definition the switch
//! showed.

use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;

use flint_core::ClusterId;
use flint_core::keep_watching::{BackgroundSignIn, KeepWatchView, KeepWatching};
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{Disableable as _, Sizable as _, Theme, h_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use serde::Deserialize;

use super::keep_watching;
use super::registry;
use super::settings_draft::{Change, Field, SettingsDraft};
use super::settings_thresholds::{OverrideRow, ThresholdStop};
use super::settings_view::{SettingsPage, Stop, ring};

/// Keep a cluster watched in the background, or stop, in the Settings draft. Turning it on for
/// a cluster whose sign-in runs a command also needs its background sign-in switch, under the
/// row; without it, Save leaves the cluster off.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = settings, no_json)]
#[serde(deny_unknown_fields)]
pub struct EditClusterKeepWatching {
    pub cluster: String,
    pub enabled: bool,
}

/// What a row says when Save left its Keep watching off for want of consent.
pub const DECLINED: &str = "Keep watching stays off: its sign-in command was not allowed to run \
                            in the background. Turn on the switch below it, then save.";

/// What the column's control says it does.
const TIP: &str = "Gather overview data and alerts while this cluster is not selected. There is \
                   no global default.";

/// The background sign-in switch's handler: a cluster and the definition its switch showed, or
/// `None` to drop the consent.
pub type OnConsent = Rc<dyn Fn(&str, Option<u64>, &mut App)>;

/// What the column needs besides the page: each cluster's keep-watching state as the core
/// reports it, and the background sign-in switch's handler.
#[derive(Clone)]
pub struct KeepWatchingColumn {
    pub views: Arc<BTreeMap<ClusterId, KeepWatchView>>,
    /// For the background sign-in switch alone: records consent for the cluster at the
    /// definition the switch showed (`Some`), or drops it (`None`).
    pub on_consent: OnConsent,
}

/// The consent the draft holds besides its edits: what the background sign-in switches of
/// Cluster overrides were turned on for, and why a row was left off.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeepWatchingDraft {
    /// The definition each cluster's switch was turned on over
    /// ([`KeepWatchView::shown_sign_in`]). Never saved.
    pub consents: BTreeMap<String, u64>,
    /// Why a Save left a row's Keep watching off.
    pub notes: BTreeMap<String, String>,
}

impl KeepWatchingDraft {
    /// Drops what the draft held (Revert, Reload, Discard).
    pub fn clear(&mut self) {
        self.consents.clear();
        self.notes.clear();
    }

    /// Whether the switch of `context` is on for the definition `view` shows.
    pub fn consented(&self, context: &str, view: &KeepWatchView) -> bool {
        view.shown_sign_in
            .is_some_and(|shown| self.consents.get(context) == Some(&shown))
    }
}

/// Whether turning `view`'s cluster on needs its background sign-in switch: its sign-in runs a
/// command, and the core holds no consent for it.
pub fn needs_consent(view: &KeepWatchView) -> bool {
    view.sign_in == BackgroundSignIn::Off
}

/// The clusters `draft` turns on whose sign-in runs a command and whose switch is not on: Save
/// leaves them off.
pub fn declined(
    draft: &SettingsDraft,
    views: &BTreeMap<ClusterId, KeepWatchView>,
    held: &KeepWatchingDraft,
) -> Vec<String> {
    turned_on(draft)
        .filter(|context| {
            views
                .get(*context)
                .is_some_and(|view| needs_consent(view) && !held.consented(context, view))
        })
        .map(str::to_owned)
        .collect()
}

/// The clusters `draft` turns Keep watching on for.
pub fn turned_on(draft: &SettingsDraft) -> impl Iterator<Item = &str> + '_ {
    draft.changes().filter_map(|change| match change {
        Change::KeepWatching {
            context,
            on: Some(_),
        } => Some(context.as_str()),
        _ => None,
    })
}

/// The row's Keep watching control, its on/off as `shown` holds it.
pub fn cell(
    page: &SettingsPage,
    index: usize,
    row: &OverrideRow,
    on: bool,
    column: &KeepWatchingColumn,
    width: f32,
    theme: &Theme,
) -> impl IntoElement {
    let stop = ThresholdStop::Keep(index);
    let view = column.views.get(&row.context);
    let unavailable = view.is_none_or(|v| v.sign_in == BackgroundSignIn::Unavailable);
    let tip = match view {
        Some(view) if view.sign_in == BackgroundSignIn::Unavailable => {
            keep_watching::sign_in_tip(KeepWatching::Off, BackgroundSignIn::Unavailable)
        }
        None => "Flint can keep watching only a cluster in your kubeconfig.",
        Some(_) => TIP,
    };
    let label = if on { "On" } else { "Off" };
    ring(
        page,
        Stop::Threshold(stop),
        theme,
        Button::new(stop.id())
            .small()
            .when(!on, |b| b.ghost())
            .w(px(width))
            .accessibility_label(format!("Keep watching {}: {label}", row.context))
            .label(label)
            .tooltip(tip)
            // Turning it off always can.
            .disabled(!on && unavailable)
            .on_click(registry::on_click(EditClusterKeepWatching {
                cluster: row.context.clone(),
                enabled: !on,
            })),
    )
}

/// Under a row the draft turns on, for a cluster whose sign-in runs a command: the background
/// sign-in switch and the command it names. None otherwise.
pub fn consent_row(
    page: &SettingsPage,
    index: usize,
    row: &OverrideRow,
    column: &KeepWatchingColumn,
    theme: &Theme,
) -> Option<AnyElement> {
    let turns_on = page
        .draft
        .edit_of(&Field::KeepWatching(row.context.clone()));
    if !matches!(turns_on, Some(Change::KeepWatching { on: Some(_), .. })) {
        return None;
    }
    let view = column.views.get(&row.context)?;
    if !needs_consent(view) {
        return None;
    }
    let shown = view.shown_sign_in;
    let context = row.context.clone();
    let on_consent = column.on_consent.clone();
    let toggle = Switch::new(SharedString::from(format!(
        "settings-override-{index}-sign-in"
    )))
    .small()
    .checked(page.thresholds.keep_watching.consented(&row.context, view))
    .disabled(shown.is_none() || page.saving.is_some())
    .label(keep_watching::SIGN_IN_LABEL)
    .tooltip(keep_watching::sign_in_tip(
        KeepWatching::NeedsConfirming,
        BackgroundSignIn::Off,
    ))
    // Deliberately not a registered action: consent comes from this control alone, never from
    // the command palette, a key binding or automation.
    .on_change(move |wanted, _, cx| {
        if *wanted && shown.is_none() {
            return;
        }
        on_consent(&context, shown.filter(|_| *wanted), cx);
    });
    let command = view.command.clone().map(|command| {
        div()
            .id(SharedString::from(format!(
                "settings-override-{index}-sign-in-command"
            )))
            .min_w_0()
            .truncate()
            .text_xs()
            .font_family(theme.mono_font_family.clone())
            .text_color(theme.muted_foreground)
            .child(flint_core::display::single_line(&command).to_string())
            .test_support()
    });
    Some(
        h_flex()
            .id(SharedString::from(format!(
                "settings-override-{index}-sign-in-row"
            )))
            .w_full()
            .gap_3()
            .child(div().flex_none().child(toggle))
            .children(command)
            .test_support()
            .into_any_element(),
    )
}

/// Why a Save left the row's Keep watching off, if it did.
pub fn note(
    page: &SettingsPage,
    index: usize,
    row: &OverrideRow,
    theme: &Theme,
) -> Option<AnyElement> {
    let why = page.thresholds.keep_watching.notes.get(&row.context)?;
    Some(
        div()
            .id(SharedString::from(format!(
                "settings-override-{index}-keep-watching-note"
            )))
            .text_xs()
            .text_color(theme.danger)
            .aria_label(why.clone())
            .child(why.clone())
            .test_support()
            .into_any_element(),
    )
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use flint_core::Settings;
    use flint_core::keep_watching::{
        BackgroundSignIn, KeepWatchView, KeepWatching, KeepWatchingOn,
    };

    use super::{Change, KeepWatchingDraft, SettingsDraft, declined};

    fn view(sign_in: BackgroundSignIn, shown: Option<u64>) -> KeepWatchView {
        KeepWatchView {
            status: KeepWatching::Off,
            may_need_browser: false,
            sign_in,
            command: None,
            shown_sign_in: shown,
            definition: Some(1),
            refusal: None,
            session: None,
            saved: false,
            route: None,
        }
    }

    fn on(context: &str) -> Change {
        Change::KeepWatching {
            context: context.to_owned(),
            on: Some(KeepWatchingOn {
                server: format!("https://{context}.example"),
                definition: 1,
            }),
        }
    }

    #[test]
    fn only_a_command_without_consent_is_declined() {
        let file = Arc::new(Settings::default());
        let mut draft = SettingsDraft::default();
        for context in ["static", "plugin", "allowed", "stale"] {
            draft.edit(on(context), &file);
        }
        draft.edit(
            Change::KeepWatching {
                context: "off".into(),
                on: None,
            },
            &file,
        );
        let views = BTreeMap::from([
            ("static".to_owned(), view(BackgroundSignIn::NotNeeded, None)),
            ("plugin".to_owned(), view(BackgroundSignIn::Off, Some(7))),
            ("allowed".to_owned(), view(BackgroundSignIn::Off, Some(8))),
            ("stale".to_owned(), view(BackgroundSignIn::Off, Some(9))),
            ("off".to_owned(), view(BackgroundSignIn::Off, Some(10))),
        ]);
        let mut held = KeepWatchingDraft::default();
        held.consents.insert("allowed".into(), 8);
        // Given for a definition the switch no longer shows.
        held.consents.insert("stale".into(), 3);
        assert_eq!(declined(&draft, &views, &held), ["plugin", "stale"]);
        held.clear();
        assert!(held.consents.is_empty() && held.notes.is_empty());
    }
}
