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
//! gives it, never an action, a key or automation, and it is never saved. The click asks the
//! core for an offer sealed over the definition the switch showed and the program it runs, as
//! the overview's toggle does; the Save carries it, and the core gives the consent with the write
//! of the entry, or refuses the Save if the definition or program changed. A Save without it
//! leaves the cluster off and the row says why ([`DECLINED`]).

use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;

use flint_core::ClusterId;
use flint_core::keep_watching::{
    BackgroundSignIn, KeepWatchView, KeepWatching, PluginApproval, too_many_watched,
};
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
    /// [`ClustersModel::any_kept_watching`](super::clusters::ClustersModel::any_kept_watching),
    /// which decides alerts never chosen.
    pub any_watching: bool,
    /// Why `settings.toml` is not in force, if it is not.
    pub settings: Option<super::watch_gaps::SettingsProblem>,
    /// For the background sign-in switch alone: records consent for the cluster at the
    /// definition the switch showed (`Some`), or drops it (`None`).
    pub on_consent: OnConsent,
}

/// A row's background sign-in switch, turned on: the core's offer for the definition it showed,
/// approved by the click.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldSignIn {
    /// The definition the switch showed ([`KeepWatchView::shown_sign_in`]).
    pub shown: u64,
    /// The core's offer for it, sealed over that definition and the program it runs, approved.
    pub approval: PluginApproval,
}

/// The consent the draft holds besides its edits: what the background sign-in switches of
/// Cluster overrides were turned on for, and why a row was left off.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeepWatchingDraft {
    /// Each cluster's switch, turned on. Never saved: a Save carries it to the core, which gives
    /// the consent only with the write of the cluster's entry.
    pub consents: BTreeMap<String, HeldSignIn>,
    /// Why a Save left a row's Keep watching off.
    pub notes: BTreeMap<String, String>,
    /// The switch click each cluster's offer is awaited for, by its number: an answer to any
    /// other, or after the draft was dropped, is dropped too.
    asked: BTreeMap<String, u64>,
    /// The number of the next click; never reused, Revert included.
    next_ask: u64,
}

impl KeepWatchingDraft {
    /// Drops what the draft held (Revert, Reload, Discard), offers still awaited included.
    pub fn clear(&mut self) {
        self.consents.clear();
        self.notes.clear();
        self.asked.clear();
    }

    /// A click on `context`'s switch asks the core for an offer: the number its answer must
    /// carry. It replaces any click before.
    pub fn ask(&mut self, context: &str) -> u64 {
        self.next_ask += 1;
        self.asked.insert(context.to_owned(), self.next_ask);
        self.next_ask
    }

    /// Whether the answer to click `ask` on `context`'s switch still counts: it is the newest,
    /// and the switch was not turned off nor the draft dropped since. It counts once.
    pub fn answered(&mut self, context: &str, ask: u64) -> bool {
        if self.asked.get(context) != Some(&ask) {
            return false;
        }
        self.asked.remove(context);
        true
    }

    /// Turns `context`'s switch off, an offer still awaited included.
    pub fn switch_off(&mut self, context: &str) {
        self.consents.remove(context);
        self.asked.remove(context);
    }

    /// The switch of `context`, if it is on for the definition `view` shows.
    pub fn held(&self, context: &str, view: &KeepWatchView) -> Option<&HeldSignIn> {
        let held = self.consents.get(context)?;
        (view.shown_sign_in == Some(held.shown)).then_some(held)
    }

    /// Whether the switch of `context` is on for the definition `view` shows.
    pub fn consented(&self, context: &str, view: &KeepWatchView) -> bool {
        self.held(context, view).is_some()
    }
}

/// Why `view`'s cluster can't be turned on in the draft, if so. The cap is left to Save, which
/// counts the whole draft: one turned off in it makes room.
pub fn edit_refusal(view: &KeepWatchView) -> Option<&str> {
    view.refusal
        .as_deref()
        .filter(|why| *why != too_many_watched())
}

/// `writes` as a Save hands them to the core: each that turns on a cluster whose switch is on
/// for the definition `views` show carries that switch's consent.
pub fn signed(
    writes: Vec<Change>,
    views: &BTreeMap<ClusterId, KeepWatchView>,
    held: &KeepWatchingDraft,
) -> Vec<Change> {
    writes
        .into_iter()
        .map(|write| match write {
            Change::KeepWatching {
                context,
                on: Some(mut on),
            } => {
                on.sign_in = views
                    .get(&context)
                    .filter(|view| needs_consent(view))
                    .and_then(|view| held.held(&context, view))
                    .map(|held| held.approval.clone());
                Change::KeepWatching {
                    context,
                    on: Some(on),
                }
            }
            other => other,
        })
        .collect()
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

/// The clusters `draft` turns on whose switch was turned on for a definition the view no longer
/// shows: the definition changed since the click, so Save refuses until it is clicked again.
pub fn stale(
    draft: &SettingsDraft,
    views: &BTreeMap<ClusterId, KeepWatchView>,
    held: &KeepWatchingDraft,
) -> Vec<String> {
    turned_on(draft)
        .filter(|context| {
            views.get(*context).is_some_and(|view| {
                needs_consent(view)
                    && held.consents.contains_key(*context)
                    && !held.consented(context, view)
            })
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
    let refusal = view.and_then(edit_refusal);
    let unavailable = view.is_none_or(|v| v.sign_in == BackgroundSignIn::Unavailable);
    let tip: SharedString = match view {
        Some(view) if view.sign_in == BackgroundSignIn::Unavailable => {
            keep_watching::sign_in_tip(KeepWatching::Off, BackgroundSignIn::Unavailable).into()
        }
        None => "Flint can keep watching only a cluster in your kubeconfig.".into(),
        // Disconnected, an unreadable kubeconfig, no server: it can't be turned on now.
        Some(_) => match refusal.filter(|_| !on) {
            Some(why) => why.to_owned().into(),
            None => TIP.into(),
        },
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
            .disabled(!on && (unavailable || refusal.is_some()))
            .on_click(registry::on_click(EditClusterKeepWatching {
                cluster: row.context.clone(),
                enabled: !on,
            })),
    )
}

/// The keep-watching view of a row that draws the background sign-in switch: the draft turns it
/// on and its sign-in runs a command.
pub fn consent_view<'a>(
    page: &SettingsPage,
    row: &OverrideRow,
    views: &'a BTreeMap<ClusterId, KeepWatchView>,
) -> Option<&'a KeepWatchView> {
    let turns_on = page
        .draft
        .edit_of(&Field::KeepWatching(row.context.clone()));
    if !matches!(turns_on, Some(Change::KeepWatching { on: Some(_), .. })) {
        return None;
    }
    views.get(&row.context).filter(|view| needs_consent(view))
}

/// Whether the switch drawn for `view` works: not for a sign-in that cannot be shown, nor
/// while a Save is under way.
pub fn consent_enabled(page: &SettingsPage, view: &KeepWatchView) -> bool {
    view.shown_sign_in.is_some() && page.saving.is_none()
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
    let view = consent_view(page, row, &column.views)?;
    let shown = view.shown_sign_in;
    let context = row.context.clone();
    let on_consent = column.on_consent.clone();
    let toggle = Switch::new(SharedString::from(format!(
        "settings-override-{index}-sign-in"
    )))
    .small()
    .checked(page.thresholds.keep_watching.consented(&row.context, view))
    .disabled(!consent_enabled(page, view))
    .label(keep_watching::SIGN_IN_LABEL)
    .accessibility_label(format!(
        "{} for {}",
        keep_watching::SIGN_IN_LABEL,
        row.context
    ))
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
            .child(
                ring(
                    page,
                    Stop::Threshold(ThresholdStop::SignIn(index)),
                    theme,
                    div()
                        .key_context(super::settings_view::SIGN_IN_SWITCH_KEYS)
                        .when_some(page.sign_in_focus.get(&row.context), |el, around| {
                            el.track_focus(around)
                        })
                        .child(toggle),
                )
                .flex_none(),
            )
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
        BackgroundSignIn, KeepWatchView, KeepWatching, KeepWatchingOn, too_many_watched,
    };

    use super::{Change, KeepWatchingDraft, SettingsDraft, declined, edit_refusal, signed};

    fn view(sign_in: BackgroundSignIn, shown: Option<u64>) -> KeepWatchView {
        KeepWatchView {
            status: KeepWatching::Off,
            may_need_browser: false,
            waiting_turn: false,
            feed_up: false,
            connect_failure: None,
            retry_at: None,
            sign_in,
            command: None,
            shown_sign_in: shown,
            definition: Some(1),
            refusal: None,
            session: None,
            saved: false,
            route: None,
            grant_route: None,
            credential: None,
        }
    }

    fn on(context: &str) -> Change {
        Change::KeepWatching {
            context: context.to_owned(),
            on: Some(KeepWatchingOn {
                server: format!("https://{context}.example"),
                definition: 1,
                sign_in: None,
            }),
        }
    }

    // A switch turned on is held only with the core's offer, so its cases are in
    // `settings_keep_watching_tests.rs`, over a running core.
    #[test]
    fn only_a_command_without_consent_is_declined() {
        let file = Arc::new(Settings::default());
        let mut draft = SettingsDraft::default();
        for context in ["static", "plugin", "consented"] {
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
            // The core already holds its consent.
            ("consented".to_owned(), view(BackgroundSignIn::On, Some(8))),
            ("off".to_owned(), view(BackgroundSignIn::Off, Some(10))),
        ]);
        let mut held = KeepWatchingDraft::default();
        assert_eq!(declined(&draft, &views, &held), ["plugin"]);
        // Without a switch on, a Save carries no consent.
        let writes = signed(draft.edits(), &views, &held);
        assert!(writes.iter().all(|write| !matches!(
            write,
            Change::KeepWatching { on: Some(on), .. } if on.sign_in.is_some()
        )));
        held.notes.insert("plugin".into(), "why".into());
        held.clear();
        assert!(held.consents.is_empty() && held.notes.is_empty());
    }

    // An offer answered after Revert, after the switch was turned off, or after a newer click is
    // dropped: only the newest click of the draft as it is counts, and only once.
    #[test]
    fn only_the_newest_click_of_the_draft_is_answered() {
        let mut held = KeepWatchingDraft::default();
        let before_revert = held.ask("a");
        held.clear();
        assert!(!held.answered("a", before_revert), "Revert drops it");
        let again = held.ask("a");
        assert_ne!(again, before_revert, "numbers are never reused");
        assert!(!held.answered("a", before_revert));

        let older = held.ask("b");
        let newer = held.ask("b");
        assert!(!held.answered("b", older), "a newer click replaces it");
        assert!(held.answered("b", newer));
        assert!(!held.answered("b", newer), "it counts once");

        let off = held.ask("c");
        held.switch_off("c");
        assert!(!held.answered("c", off), "turned off since");
        assert!(held.answered("a", again));
    }

    // What refuses an edit: what the core says, but the cap, which Save counts over the draft.
    #[test]
    fn the_cap_is_left_to_save() {
        let mut refused = view(BackgroundSignIn::NotNeeded, None);
        assert_eq!(edit_refusal(&refused), None);
        refused.refusal = Some(too_many_watched());
        assert_eq!(edit_refusal(&refused), None);
        refused.refusal = Some("\"a\" is disconnected.".into());
        assert_eq!(edit_refusal(&refused), Some("\"a\" is disconnected."));
    }
}
