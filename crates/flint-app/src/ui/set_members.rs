//! Why a member of an open cluster set cannot show rows, and what the set view offers for it.
//!
//! A signed-out member is said so in one place only: its chip beside the list, or, when no
//! member can show rows, one block with a row per member (its name, its cause and its action).

use flint_core::handle::{FailedNext, MemberReport, MemberStatus};
use flint_core::settings::ClusterPin;
use flint_core::{ClusterId, ClusterSummary};

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use flint_core::handle::AdmittedMember;
use gpui_kit::component::Sizable as _;
use gpui_kit::component::button::Button;
use gpui_kit::{App, ClickEvent, SharedString, WeakEntity, Window};

use super::connection_failure;
use super::registry::{self, RetryConnection, RetrySetMember, SelectCluster};
use super::workspace::Workspace;

/// Why a member's rows cannot be shown or acted on now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MemberCause {
    /// Its kubeconfig entry is gone.
    Removed,
    /// A kubeconfig file defining it can't be read, and it was never confirmed.
    Provisional,
    /// It points at another server than the one admitted.
    Moved,
    /// A kubeconfig file defining it can't be read: nothing new starts.
    Paused,
    /// Its credential needs a sign-in, which only selecting it retries.
    SignIn,
    /// Its connection failed, and what brings it back.
    Failed(FailedNext),
    /// Its definition changed and it waits for the person to connect it: by its question's Connect
    /// while it is the selected cluster, or by selecting it.
    Waits { selected: bool },
    /// The person disconnected it: its rows are gone until the set is opened again.
    Disconnected,
    /// It left the server it was admitted on: its rows are gone until the set is opened again.
    Changed,
}

/// What a row of the empty-state block offers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MemberAction {
    SignIn,
    Retry,
    /// Selects the cluster, which connects it.
    Select,
    /// Answers the question of the selected cluster, or brings it up if it is not on screen.
    Connect,
}

impl MemberAction {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::SignIn => "Sign In",
            Self::Retry => "Retry",
            Self::Select => "Select",
            Self::Connect => "Connect",
        }
    }
}

impl MemberCause {
    /// Why a row of `shown` cannot be opened or acted on, for a refusal. `None` for a cause that
    /// only keeps rows off the screen: a failed connection is retried by itself.
    pub(super) fn refusal(self, shown: &str) -> Option<String> {
        Some(match self {
            Self::Removed => format!("{shown} is no longer in kubeconfig"),
            Self::Provisional => {
                format!("{shown} is provisional: a kubeconfig file defining it can't be read")
            }
            Self::Moved => format!("{shown} now points at another server"),
            Self::Paused => paused_text(shown),
            Self::SignIn => format!("{shown} needs sign-in: use its Sign In"),
            Self::Failed(_) | Self::Waits { .. } => return None,
            Self::Disconnected => format!("{shown} was disconnected. Open the set again."),
            Self::Changed => {
                format!("{shown} changed since this set opened. Open the set again.")
            }
        })
    }

    /// The cause as one row of the empty-state block says it.
    pub(super) fn line(self) -> &'static str {
        match self {
            Self::Removed => "No longer in kubeconfig",
            Self::Provisional => "Provisional: a kubeconfig file defining it can't be read",
            Self::Moved => "Now points at another server",
            Self::Paused => "Paused: a kubeconfig file defining it can't be read",
            Self::SignIn => "Sign-in needed",
            Self::Failed(_) => "Connection failed",
            Self::Waits { .. } => "Not connected: its definition changed",
            Self::Disconnected => "Disconnected: open the set again",
            Self::Changed => "Changed since the set opened: open the set again",
        }
    }

    /// Whether it has no connection, for a reason its report gives ([`failure_text`]).
    pub(super) fn is_unconnected(self) -> bool {
        matches!(self, Self::Failed(_) | Self::Waits { .. })
    }

    pub(super) fn action(self) -> Option<MemberAction> {
        match self {
            Self::SignIn => Some(MemberAction::SignIn),
            Self::Failed(FailedNext::Retry) => Some(MemberAction::Retry),
            Self::Failed(FailedNext::SignIn) => Some(MemberAction::SignIn),
            Self::Failed(FailedNext::Select) | Self::Waits { selected: false } => {
                Some(MemberAction::Select)
            }
            Self::Waits { selected: true } => Some(MemberAction::Connect),
            Self::Removed
            | Self::Provisional
            | Self::Moved
            | Self::Paused
            | Self::Disconnected
            | Self::Changed => None,
        }
    }
}

pub(super) fn paused_text(shown: &str) -> String {
    format!("{shown} is paused: a kubeconfig file defining it can't be read")
}

/// The cause that closes a row of `pin`'s cluster, if any. Protection is not one: a protected
/// cluster's rows open read-only and the write path refuses their actions.
pub(super) fn refusal_cause(
    pin: &ClusterPin,
    summary: Option<&ClusterSummary>,
    report: Option<&MemberReport>,
) -> Option<MemberCause> {
    let Some(summary) = summary else {
        return Some(MemberCause::Removed);
    };
    if !summary.confirmed {
        return Some(MemberCause::Provisional);
    }
    let on_pin = summary
        .info
        .server
        .as_deref()
        .is_some_and(|server| pin.matches(&pin.context, server));
    if !on_pin {
        return Some(MemberCause::Moved);
    }
    if summary.paused || report.is_some_and(|r| r.paused) {
        return Some(MemberCause::Paused);
    }
    match &report?.status {
        MemberStatus::SignInNeeded { .. } => Some(MemberCause::SignIn),
        _ => None,
    }
}

/// Failed when `report` says the member's connection did: it shows no rows, though a row it
/// held could still be opened. `selected`: it is the selected cluster.
pub(super) fn failed_cause(report: Option<&MemberReport>, selected: bool) -> Option<MemberCause> {
    match &report?.status {
        MemberStatus::Failed { error, .. } if error.waits_for_connect() => {
            Some(MemberCause::Waits { selected })
        }
        MemberStatus::Failed { next, .. } => Some(MemberCause::Failed(*next)),
        _ => None,
    }
}

/// Why `report`'s connection failed, or waits for the person, as a sentence, if it does.
pub(super) fn failure_text(report: &MemberReport) -> Option<String> {
    let MemberStatus::Failed { error, .. } = &report.status else {
        return None;
    };
    if error.waits_for_connect() {
        return Some(connection_failure::line(error));
    }
    let error = error.to_string();
    let error = error.trim().trim_end_matches('.');
    Some(if error.is_empty() {
        "Connection failed.".to_owned()
    } else {
        format!("Connection failed: {error}.")
    })
}

/// One member of the empty-state block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct MemberLine {
    pub(super) cluster: ClusterId,
    /// The member's full name on screen.
    pub(super) shown: String,
    pub(super) cause: MemberCause,
}

/// A member with its full name on screen, and the cause that keeps it from showing rows.
pub(super) type MemberCauses = Vec<(ClusterId, String, Option<MemberCause>)>;

/// The empty-state block's rows: one per member, when none can show rows (`members` holds a
/// cause for every member). Otherwise `None`, and the list stays with its member chips.
pub(super) fn empty_state(members: MemberCauses) -> Option<Vec<MemberLine>> {
    let lines: Option<Vec<MemberLine>> = members
        .into_iter()
        .map(|(cluster, shown, cause)| {
            Some(MemberLine {
                cluster,
                shown,
                cause: cause?,
            })
        })
        .collect();
    lines.filter(|lines| !lines.is_empty())
}

/// What one member's Sign in was drawn for: the member as the set admitted it, and the
/// definitions its view showed then. The click sends these, so a click on a control drawn
/// before a change is refused by the core rather than run on what changed.
#[derive(Clone)]
pub(super) struct SignInTarget {
    pub(super) member: AdmittedMember,
    pub(super) definition: Option<u64>,
    pub(super) shown: Option<u64>,
    /// Whether its sign-in can run from the set view. An auth provider's runs only for the
    /// selected cluster, so its control selects it instead, as the selected member's does.
    pub(super) in_place: bool,
}

/// What every "Sign in" in the set view runs: the chip of a signed-out member and a row of the
/// empty-state block. The click is the consent to run that member's sign-in command once, now
/// ([`Workspace::sign_in_set_member`]), for what the control was drawn with. Deliberately not a
/// registered action: no command palette entry, key binding or automation `dispatch` reaches
/// it.
#[derive(Clone)]
pub(super) struct MemberSignIn {
    workspace: WeakEntity<Workspace>,
    targets: Rc<HashMap<ClusterId, SignInTarget>>,
}

impl MemberSignIn {
    pub(super) fn new(
        workspace: WeakEntity<Workspace>,
        targets: HashMap<ClusterId, SignInTarget>,
    ) -> Self {
        Self {
            workspace,
            targets: Rc::new(targets),
        }
    }

    /// What `cluster`'s control says.
    pub(super) fn label(&self, cluster: &str) -> &'static str {
        match self.targets.get(cluster) {
            Some(target) if !target.in_place => "Select to sign in",
            _ => MemberAction::SignIn.label(),
        }
    }

    /// The Retry of `cluster`, bound to the definition its view shows now.
    pub(super) fn retry(&self, cluster: &str) -> RetrySetMember {
        RetrySetMember {
            cluster: cluster.to_owned(),
            definition: self.targets.get(cluster).and_then(|t| t.definition),
        }
    }

    /// Whether `cluster`'s control runs its sign-in, rather than select it.
    fn runs_in_place(&self, cluster: &str) -> bool {
        self.targets
            .get(cluster)
            .is_some_and(|target| target.in_place)
    }

    /// The click handler of `cluster`'s Sign in. It stops the click there, so a control inside
    /// a member's chip never also toggles the chip's filter.
    pub(super) fn on_click(
        &self,
        cluster: &str,
    ) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static {
        let workspace = self.workspace.clone();
        let target = self.targets.get(cluster).cloned();
        let cluster = cluster.to_owned();
        move |event, window, cx| {
            cx.stop_propagation();
            match &target {
                Some(target) if target.in_place => {
                    let target = target.clone();
                    let _ = workspace.update(cx, |ws, cx| ws.sign_in_set_member(target, cx));
                }
                _ => registry::on_click(SelectCluster {
                    cluster: cluster.clone(),
                })(event, window, cx),
            }
        }
    }
}

/// The members that need the person, and what the set view offers each: one place for the chips
/// beside the list, the cards of the dashboard and the empty-state block.
#[derive(Clone, Default)]
pub(super) struct MemberHelp {
    /// Members that need a sign-in, and nothing else is wrong with.
    pub(super) signed_out: HashSet<ClusterId>,
    /// Members whose connection failed, with why.
    pub(super) failed: HashMap<ClusterId, String>,
    /// Why each member that cannot show current rows cannot.
    pub(super) causes: HashMap<ClusterId, MemberCause>,
    /// Members whose discovery cannot say whether they serve the kind shown.
    pub(super) unconfirmed: HashSet<ClusterId>,
    /// What brings each of them back.
    pub(super) actions: HashMap<ClusterId, MemberAction>,
    /// Members whose Sign In click waits for the sign-in slot, with what it waits for.
    pub(super) waits: HashMap<ClusterId, String>,
    /// What a Sign In runs, and what a Retry is bound to.
    pub(super) sign_in: Option<MemberSignIn>,
}

impl MemberHelp {
    /// Whether it shows what `other` shows. What a Sign In is bound to is not shown: the core
    /// refuses a click bound to anything that changed since.
    pub(super) fn shows_same(&self, other: &Self) -> bool {
        self.signed_out == other.signed_out
            && self.failed == other.failed
            && self.causes == other.causes
            && self.unconfirmed == other.unconfirmed
            && self.actions == other.actions
            && self.waits == other.waits
    }

    /// What the chip of `cluster` offers after a failed connection. A signed-out member's chip
    /// says "Sign-in needed" itself.
    pub(super) fn chip_action(&self, cluster: &str, shown: &str) -> Option<Button> {
        self.failed
            .contains_key(cluster)
            .then(|| self.button("member", cluster, shown))
            .flatten()
    }

    /// What the dashboard card of `cluster`, called `shown`, offers.
    pub(super) fn card_action(&self, cluster: &str, shown: &str) -> Option<Button> {
        self.button("set-card", cluster, shown)
    }

    /// The button at `place` that brings `cluster` back. It stops its click there, so it never
    /// also toggles a chip's filter. None while its Sign In click waits.
    fn button(&self, place: &str, cluster: &str, shown: &str) -> Option<Button> {
        if self.waits.contains_key(cluster) {
            return None;
        }
        let action = *self.actions.get(cluster)?;
        let sign_in = self.sign_in.as_ref()?;
        let id = |what: &str| SharedString::from(format!("{place}-{what}-{cluster}"));
        let styled = |button: Button| button.xsmall().outline();
        Some(match action {
            MemberAction::Retry => {
                let retry = sign_in.retry(cluster);
                styled(Button::new(id("retry")))
                    .label(action.label())
                    .accessibility_label(format!("Retry {shown}"))
                    .on_click(stopping(registry::on_click(retry)))
            }
            MemberAction::Connect => styled(Button::new(id("connect")))
                .label(action.label())
                .accessibility_label(format!("Connect {shown}"))
                .tooltip(format!(
                    "Connect {shown} on its changed definition, as its question shows it."
                ))
                .on_click(stopping(registry::on_click(RetryConnection))),
            MemberAction::Select => {
                let select = SelectCluster {
                    cluster: cluster.to_owned(),
                };
                styled(Button::new(id("select")))
                    .label(action.label())
                    .accessibility_label(format!("Select {shown} to connect it"))
                    .tooltip(format!("Select {shown}, which connects it again."))
                    .on_click(stopping(registry::on_click(select)))
            }
            MemberAction::SignIn => {
                let (label, tip) = if sign_in.runs_in_place(cluster) {
                    (
                        format!("Sign in once to {shown}"),
                        format!("Run {shown}'s sign-in command once, now."),
                    )
                } else {
                    (
                        format!("Select {shown} to sign in"),
                        format!("Select {shown}, which signs in as the selected cluster."),
                    )
                };
                styled(Button::new(id("sign-in")))
                    .label(sign_in.label(cluster))
                    .accessibility_label(label)
                    .tooltip(tip)
                    // not-an-action: the click is the consent for one sign-in run.
                    .on_click(sign_in.on_click(cluster))
            }
        })
    }
}

/// `click`, stopped at the button it is on.
fn stopping(
    click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static {
    move |event, window, cx| {
        cx.stop_propagation();
        click(event, window, cx);
    }
}

#[cfg(test)]
mod tests {
    use flint_core::{FailureKind, SafeErrorText};

    use super::*;

    fn block(causes: &[Option<MemberCause>]) -> Option<Vec<MemberLine>> {
        empty_state(
            causes
                .iter()
                .enumerate()
                .map(|(i, cause)| (format!("c{i}"), format!("cluster-{i}"), *cause))
                .collect(),
        )
    }

    fn actions(lines: Option<Vec<MemberLine>>) -> Vec<Option<MemberAction>> {
        lines
            .expect("the block")
            .into_iter()
            .map(|l| l.cause.action())
            .collect()
    }

    #[test]
    fn signed_out_members_get_one_row_each_with_a_sign_in() {
        let lines = block(&[Some(MemberCause::SignIn), Some(MemberCause::SignIn)]).unwrap();
        let shown: Vec<&str> = lines.iter().map(|l| l.shown.as_str()).collect();
        assert_eq!(shown, ["cluster-0", "cluster-1"]);
        assert!(lines.iter().all(|l| l.cause.line() == "Sign-in needed"));
        assert!(
            lines
                .iter()
                .all(|l| l.cause.action() == Some(MemberAction::SignIn))
        );
        assert_eq!(MemberAction::SignIn.label(), "Sign In");
    }

    #[test]
    fn paused_members_say_why_and_offer_nothing() {
        let found = actions(block(&[
            Some(MemberCause::Paused),
            Some(MemberCause::Provisional),
        ]));
        assert_eq!(found, [None, None]);
        assert!(MemberCause::Paused.line().starts_with("Paused"));
    }

    #[test]
    fn failed_members_offer_retry() {
        let found = actions(block(&[
            Some(MemberCause::Failed(FailedNext::Retry)),
            Some(MemberCause::Failed(FailedNext::Retry)),
        ]));
        assert_eq!(found, [Some(MemberAction::Retry); 2]);
        assert_eq!(MemberAction::Retry.label(), "Retry");
    }

    // #1423: a retry is offered only where it may bring the member back.
    #[test]
    fn a_failed_member_offers_what_brings_it_back() {
        let found = actions(block(&[
            Some(MemberCause::Failed(FailedNext::SignIn)),
            Some(MemberCause::Failed(FailedNext::Select)),
        ]));
        assert_eq!(
            found,
            [Some(MemberAction::SignIn), Some(MemberAction::Select)]
        );
        assert_eq!(MemberAction::Select.label(), "Select");
    }

    // A member that waits for the person has not failed: the selected one is connected by its
    // question, another one by selecting it.
    #[test]
    fn a_waiting_member_offers_connect_or_select() {
        let report = |error: SafeErrorText| MemberReport {
            cluster: "a".into(),
            status: MemberStatus::Failed {
                error,
                next: FailedNext::Select,
            },
            paused: false,
        };
        let waits = report(
            SafeErrorText::reduced("Its definition changed.").of_kind(FailureKind::WaitsForConnect),
        );
        for (selected, action) in [(true, MemberAction::Connect), (false, MemberAction::Select)] {
            let cause = failed_cause(Some(&waits), selected).unwrap();
            assert_eq!(cause.action(), Some(action));
            assert!(!cause.line().contains("failed"), "{}", cause.line());
            assert!(cause.is_unconnected());
        }
        let text = failure_text(&waits).unwrap();
        assert_eq!(text, "Not connected. Its definition changed.");
        assert_eq!(MemberAction::Connect.label(), "Connect");
        let failed = report(SafeErrorText::reduced("refused"));
        let cause = failed_cause(Some(&failed), true);
        assert_eq!(cause, Some(MemberCause::Failed(FailedNext::Select)));
    }

    #[test]
    fn mixed_causes_each_keep_their_own_row_and_action() {
        let found = actions(block(&[
            Some(MemberCause::SignIn),
            Some(MemberCause::Paused),
            Some(MemberCause::Failed(FailedNext::Retry)),
        ]));
        assert_eq!(
            found,
            [Some(MemberAction::SignIn), None, Some(MemberAction::Retry)]
        );
    }

    #[test]
    fn a_member_that_can_show_rows_keeps_the_list() {
        assert_eq!(block(&[Some(MemberCause::SignIn), None]), None);
        assert_eq!(block(&[]), None);
    }

    #[test]
    fn only_a_failed_connection_is_no_reason_to_refuse_a_row() {
        assert_eq!(MemberCause::Failed(FailedNext::Retry).refusal("a"), None);
        assert!(
            MemberCause::SignIn
                .refusal("a")
                .unwrap()
                .contains("Sign In")
        );
    }
}
