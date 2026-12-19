//! Home's sign-in of several watched clusters at once (#1306): the groups of clusters that need
//! one through the same credential, each with a button that signs them in one after another, and
//! how that queue goes.
//!
//! The clicks here are consent, so what each button sends is what the row beside it says: the
//! command and every cluster it runs for now. The core runs nothing else from it
//! (`flint_core::CoreHandle::start_sign_ins`), and asks again, here, before a cluster whose run
//! differs.

use std::collections::HashMap;
use std::rc::Rc;

use flint_core::keep_watching::{
    KeepWatchView, KeepWatching, SharedCredential, SignInQueueView, SignInResult, SignInTarget,
};
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{Sizable as _, Theme, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::dashboard::cluster_card::CardState;
use super::home::{CardSignIn, OnSignIn, Standing, WatchedCard};
use super::registry::{self, StopHomeSignIns};

/// What a click on one of this file's buttons, or of a fleet action's connect step, agrees to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum SignInsClick {
    /// Start a queue over these clusters: one run for each whose run is the first one's.
    Start(Vec<SignInTarget>),
    /// One run for each of these, which the queue asks for.
    Allow {
        queue: u64,
        targets: Vec<SignInTarget>,
    },
}

pub(super) type OnSignIns = Rc<dyn Fn(SignInsClick, &mut App)>;

/// What Home's Sign in buttons run: a card's own, and those of several clusters at once.
pub(super) struct SignInClicks {
    pub one: OnSignIn,
    pub several: OnSignIns,
}

#[cfg(test)]
impl SignInClicks {
    /// A card's alone.
    pub fn one(one: &OnSignIn) -> Self {
        Self {
            one: Rc::clone(one),
            several: Rc::new(|_, _| {}),
        }
    }
}

/// What Home shows of several clusters' sign-ins.
#[derive(Default)]
pub(super) struct HomeSignIns {
    pub groups: Vec<SignInGroup>,
    pub queue: Option<QueuePanel>,
}

/// Why a cluster needs its sign-in, as its card tells it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Reason {
    /// Its background sign-in failed or ended, or its credential expired.
    Ended,
    /// Its background sign-in did not finish without a person.
    OutOfTime,
    /// No background sign-in was agreed to for what it is now.
    NotAgreed,
}

impl Reason {
    fn of(view: &KeepWatchView) -> Self {
        match view.status {
            KeepWatching::SignInNeeded if view.may_need_browser => Self::OutOfTime,
            KeepWatching::SignInNeeded => Self::Ended,
            _ => Self::NotAgreed,
        }
    }

    fn text(self) -> &'static str {
        match self {
            Self::Ended => "Their sign-in ended or failed.",
            Self::OutOfTime => "Their background sign-in did not finish and may need a browser.",
            Self::NotAgreed => "They have no background sign-in.",
        }
    }
}

/// Watched clusters that need a sign-in for the same reason, through one credential source.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct SignInGroup {
    reason: &'static str,
    /// What the click runs at once, and for which clusters, as shown.
    command: String,
    now: Vec<String>,
    /// The clusters whose run differs: the queue asks before each kind of them.
    later: Vec<String>,
    /// Those of `now`, then those of `later`.
    targets: Vec<SignInTarget>,
    /// [`afterwards`] for the clusters of `now`.
    after: String,
}

impl SignInGroup {
    pub fn label(&self) -> String {
        format!("Sign in to these {}", self.targets.len())
    }

    /// What the click agrees to, and what it does not.
    pub fn text(&self) -> String {
        let mut text = format!(
            "{} Runs {} once for {}, one after another.",
            self.reason,
            self.command,
            names(&self.now)
        );
        if !self.later.is_empty() {
            text.push_str(&format!(
                " Asks again before {}, whose sign-in runs differently.",
                names(&self.later)
            ));
        }
        text
    }

    pub fn click(&self) -> SignInsClick {
        SignInsClick::Start(self.targets.clone())
    }
}

/// The groups of two or more among `watched`, in its order: the clusters whose own card offers
/// Sign in once, by credential source and reason.
pub(super) fn groups<'a>(
    watched: &[WatchedCard<'_>],
    view: impl Fn(&str) -> Option<&'a KeepWatchView>,
) -> Vec<SignInGroup> {
    struct Member {
        shown: String,
        target: SignInTarget,
        command: String,
        credential: SharedCredential,
        resumes: bool,
    }
    let mut order: Vec<(u64, Reason)> = Vec::new();
    let mut found: HashMap<(u64, Reason), Vec<Member>> = HashMap::new();
    for card in watched {
        let Some(Ok(sign_in)) = card.sign_in.as_ref().filter(|_| card.waiting_for.is_none()) else {
            continue;
        };
        let Some(view) = view(&card.cluster) else {
            continue;
        };
        let (Some(credential), Some(command)) = (view.credential, &view.command) else {
            continue;
        };
        let key = (credential.source, Reason::of(view));
        let members = found.entry(key).or_default();
        if members.is_empty() {
            order.push(key);
        }
        members.push(Member {
            shown: card.shown.clone(),
            target: target(sign_in),
            command: command.clone(),
            credential,
            resumes: sign_in.resumes,
        });
    }
    order
        .into_iter()
        .filter_map(|key| {
            let members = found.remove(&key).filter(|members| members.len() > 1)?;
            let first = members.first()?;
            let (execution, command) = (first.credential.execution, first.command.clone());
            let (now, later): (Vec<Member>, Vec<Member>) = members
                .into_iter()
                .partition(|member| member.credential.execution == execution);
            let shown = |members: &[Member]| members.iter().map(|m| m.shown.clone()).collect();
            Some(SignInGroup {
                reason: key.1.text(),
                command,
                now: shown(&now),
                later: shown(&later),
                after: afterwards(
                    &now.iter()
                        .map(|m| (m.shown.clone(), m.resumes))
                        .collect::<Vec<_>>(),
                ),
                targets: now.into_iter().chain(later).map(|m| m.target).collect(),
            })
        })
        .collect()
}

fn target(sign_in: &CardSignIn) -> SignInTarget {
    SignInTarget {
        cluster: sign_in.cluster.clone(),
        server: sign_in.server.clone(),
        definition: sign_in.definition,
        shown: sign_in.shown,
    }
}

/// "a", "a and b", "a, b and c": every name, as the click beside it is consent for each.
pub(super) fn names(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [only] => only.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

/// What follows the one run a click agrees to, for each cluster it runs for, as shown, with
/// whether its background sign-in resumes ([`CardSignIn::resumes`]).
pub(super) fn afterwards(clusters: &[(String, bool)]) -> String {
    const NOTHING: &str = "nothing is saved, and nothing runs it again.";
    let resuming: Vec<String> = clusters
        .iter()
        .filter(|(_, resumes)| *resumes)
        .map(|(shown, _)| shown.clone())
        .collect();
    if resuming.is_empty() {
        return NOTHING.replacen('n', "N", 1);
    }
    let mut text = format!(
        "Background sign-in is already allowed for {}. Signing in resumes it, so Flint can run the \
         command again by itself.",
        names(&resuming)
    );
    if resuming.len() < clusters.len() {
        text.push_str(&format!(" For the others, {NOTHING}"));
    }
    text
}

/// How the queue goes, as drawn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct QueuePanel {
    /// What it does or waits for now, if it is not over.
    pub now: Option<String>,
    /// The button for the runs it asks for: its label and click.
    pub asks: Option<(String, SignInsClick)>,
    /// [`afterwards`] for the clusters that button runs for.
    after: String,
    /// How the clusters done with went, and why it stopped.
    pub lines: Vec<String>,
    live: bool,
}

impl QueuePanel {
    /// `None` with nothing to say. `shown` gives a cluster's name on screen. `watched` says how those signed in stand now.
    pub fn new(
        queue: &SignInQueueView,
        watched: &[WatchedCard<'_>],
        shown: impl Fn(&str) -> String,
    ) -> Option<Self> {
        let all =
            |clusters: &[String]| names(&clusters.iter().map(|c| shown(c)).collect::<Vec<_>>());
        let mut asks = None;
        let mut after = String::new();
        let now = if let Some(running) = &queue.running {
            let mut text = format!("Signing in to {}.", shown(running));
            if !queue.waiting.is_empty() {
                text.push_str(&format!(" Then {}.", all(&queue.waiting)));
            }
            Some(text)
        } else if let Some(ask) = &queue.asks {
            let clusters: Vec<String> = ask.targets.iter().map(|t| t.cluster.clone()).collect();
            let label = match &clusters[..] {
                [only] => format!("Sign in to {}", shown(only)),
                more => format!("Sign in to these {}", more.len()),
            };
            asks = Some((
                label,
                SignInsClick::Allow {
                    queue: queue.id,
                    targets: ask.targets.clone(),
                },
            ));
            let resumes = |cluster: &str| {
                let card = watched.iter().find(|card| card.cluster == cluster);
                card.is_some_and(|card| matches!(&card.sign_in, Some(Ok(it)) if it.resumes))
            };
            after = afterwards(
                &clusters
                    .iter()
                    .map(|c| (shown(c), resumes(c)))
                    .collect::<Vec<_>>(),
            );
            let why = if ask.again {
                "The last click ran out of time. "
            } else {
                ""
            };
            Some(format!(
                "{why}Next runs {} once for {}.",
                ask.command,
                all(&clusters)
            ))
        } else if !queue.waiting.is_empty() {
            Some(format!("Waiting to sign in to {}.", all(&queue.waiting)))
        } else {
            None
        };
        let lines = result_lines(queue, watched, shown);
        // Over, with nothing left to say: every cluster it signed in is signed out again.
        (now.is_some() || !lines.is_empty()).then_some(Self {
            now,
            asks,
            after,
            lines,
            live: queue.live(),
        })
    }
}

/// Why not every kind of a cluster read again can be checked, if so: its card names the kinds, and
/// whether they are forbidden. Values carried from an earlier feed say nothing of this sign-in.
fn limits(card: &WatchedCard<'_>) -> Option<String> {
    match &card.card.filter(|card| !card.card.carried)?.card.state {
        CardState::Partial(why) | CardState::Unavailable(why) => Some(why.clone()),
        _ => None,
    }
}

/// How the clusters done with went. One signed in that can't read every kind is told apart from
/// one whose sign-in failed: signing in again would not help it.
fn result_lines(
    queue: &SignInQueueView,
    watched: &[WatchedCard<'_>],
    shown: impl Fn(&str) -> String,
) -> Vec<String> {
    let (mut signed_in, mut limited, mut failed, mut passed) = (vec![], vec![], vec![], vec![]);
    for (cluster, result) in &queue.finished {
        let name = shown(cluster);
        let card = watched.iter().find(|card| card.cluster == *cluster);
        match result {
            SignInResult::Failed => failed.push(name),
            SignInResult::Unread(why) => {
                limited.push(format!(
                    "The sign-in of {name} ran, but it can't be read: {why}"
                ));
            }
            SignInResult::Skipped(why) => passed.push(format!("Passed over {name}: {why}.")),
            SignInResult::SignedIn => match card.map(WatchedCard::standing) {
                // Signed out again since: its row says so.
                Some(Standing::SignIn) => {}
                _ => match card.and_then(limits) {
                    Some(why) => limited.push(format!("Signed in to {name}. {why}")),
                    None => signed_in.push(name),
                },
            },
        }
    }
    let mut lines = Vec::new();
    if let Some(why) = queue.stopped.as_ref().filter(|why| !why.is_empty()) {
        lines.push(format!("Stopped, and nothing more runs. {why}"));
    }
    if !signed_in.is_empty() {
        lines.push(format!("Signed in to {}.", names(&signed_in)));
    }
    lines.extend(limited);
    if !failed.is_empty() {
        lines.push(format!("Sign-in failed for {}.", names(&failed)));
    }
    lines.extend(passed);
    lines
}

/// A button that is consent to run sign-in commands. Deliberately not a registered action, as a
/// card's Sign in once is not (`home::sign_in_button`).
pub(super) fn consent_button(
    id: impl Into<SharedString>,
    label: String,
    tip: &str,
    after: &str,
    click: SignInsClick,
    on_sign_ins: &OnSignIns,
) -> Button {
    let on_sign_ins = Rc::clone(on_sign_ins);
    Button::new(id.into())
        .xsmall()
        .primary()
        .label(label.clone())
        .accessibility_label(format!("{label}. {tip}"))
        .tooltip(format!("{tip} {after}"))
        // not-an-action: the click is the consent for one sign-in run of each cluster named.
        .on_click(move |_, _, cx| {
            cx.stop_propagation();
            on_sign_ins(click.clone(), cx);
        })
}

pub(super) fn row(
    id: impl Into<SharedString>,
    texts: Vec<String>,
    buttons: Vec<Button>,
    theme: &Theme,
) -> Div {
    let id = id.into();
    h_flex()
        .w_full()
        .flex_wrap()
        .items_start()
        .gap_2()
        .px_2()
        .py_1()
        .text_xs()
        .child(
            v_flex()
                .id(id)
                .aria_label(texts.join(" "))
                .flex_1()
                .min_w(px(180.))
                .gap_1()
                .text_color(theme.foreground)
                // Wrapped, never cut: every cluster and command a click agrees to can be read.
                .children(texts.into_iter().map(|text| div().w_full().child(text)))
                .test_support(),
        )
        .child(h_flex().flex_none().gap_1().children(buttons))
}

/// The queue, or else the groups, over the rows of the clusters needing attention.
pub(super) fn render(
    sign_ins: &HomeSignIns,
    on_sign_ins: &OnSignIns,
    theme: &Theme,
) -> Option<AnyElement> {
    if sign_ins.groups.is_empty() && sign_ins.queue.is_none() {
        return None;
    }
    let queue = sign_ins.queue.as_ref().map(|panel| {
        let texts: Vec<String> = panel.now.iter().chain(&panel.lines).cloned().collect();
        let allow = panel.asks.as_ref().map(|(label, click)| {
            consent_button(
                "home-sign-ins-allow",
                label.clone(),
                panel.now.as_deref().unwrap_or_default(),
                &panel.after,
                click.clone(),
                on_sign_ins,
            )
        });
        let (label, tip) = if panel.live {
            ("Stop", "Sign in to none of the clusters still waiting.")
        } else {
            ("Dismiss", "Hide how these sign-ins went.")
        };
        let stop = Button::new("home-sign-ins-stop")
            .xsmall()
            .ghost()
            .label(label)
            .accessibility_label(format!("{label}. {tip}"))
            .tooltip(tip)
            .on_click(registry::on_click(StopHomeSignIns));
        row(
            "home-sign-ins-queue",
            texts,
            allow.into_iter().chain([stop]).collect(),
            theme,
        )
    });
    let groups = sign_ins.groups.iter().enumerate().map(|(at, group)| {
        let text = group.text();
        let button = consent_button(
            format!("home-sign-ins-{at}"),
            group.label(),
            &text,
            &group.after,
            group.click(),
            on_sign_ins,
        );
        row(
            format!("home-sign-ins-group-{at}"),
            vec![text],
            vec![button],
            theme,
        )
    });
    Some(
        v_flex()
            .id("home-sign-ins")
            .gap_1()
            .max_w(px(720.))
            .when_some(queue, |el, queue| el.child(queue))
            .children(groups)
            .test_support()
            .into_any_element(),
    )
}

#[cfg(test)]
mod tests {
    use super::afterwards;

    // A click's tooltip promises that nothing runs the command again only where that holds: a
    // sign-in that works resumes a background sign-in already allowed.
    #[test]
    fn a_click_says_where_background_sign_in_resumes() {
        let of = |clusters: &[(&str, bool)]| {
            let named: Vec<_> = clusters
                .iter()
                .map(|(c, r)| ((*c).to_owned(), *r))
                .collect();
            afterwards(&named)
        };
        assert_eq!(
            of(&[("a", false), ("b", false)]),
            "Nothing is saved, and nothing runs it again."
        );
        assert_eq!(
            of(&[("a", true), ("b", true)]),
            "Background sign-in is already allowed for a and b. Signing in resumes it, so Flint \
             can run the command again by itself."
        );
        assert_eq!(
            of(&[("a", false), ("b", true)]),
            "Background sign-in is already allowed for b. Signing in resumes it, so Flint can run \
             the command again by itself. For the others, nothing is saved, and nothing runs it \
             again."
        );
    }
}
