//! One forward of the port-forward panel (`port_forward_view.rs`): what its row holds and says,
//! what ended it, and how many of several are in each state.

use flint_core::port_forward::{
    DeclaredPort, ForwardSnapshot, ForwardState, PortForward, browser_url, is_http_port,
};
use gpui_kit::*;

use super::dock::TabStatus;
use super::dock_model::TabCluster;
use super::port_forward_view::FormBinding;

/// A forward's state in words.
pub fn state_text(snapshot: &ForwardSnapshot) -> String {
    match &snapshot.state {
        ForwardState::Starting => "Starting".to_owned(),
        ForwardState::Listening => match &snapshot.warning {
            Some(warning) => format!("Listening, but {warning}"),
            None => match &snapshot.pod {
                Some(pod) => format!("Listening, via {pod}"),
                None => "Listening".to_owned(),
            },
        },
        ForwardState::Stopping => "Stopping".to_owned(),
        ForwardState::Failed(failure) => format!("Failed: {failure}"),
        ForwardState::Stopped => "Stopped".to_owned(),
    }
}

/// How many connections are open through a running forward, if any is.
fn connections_text(snapshot: &ForwardSnapshot) -> Option<String> {
    let open = match snapshot.state.is_finished() {
        true => 0,
        false => snapshot.connections,
    };
    connections_open(open)
}

/// `2 connections open`; `None` for none.
pub(super) fn connections_open(open: usize) -> Option<String> {
    match open {
        0 => None,
        1 => Some("1 connection open".to_owned()),
        n => Some(format!("{n} connections open")),
    }
}

/// How many of some forwards are in each state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Tally {
    pub(super) starting: usize,
    pub(super) listening: usize,
    /// Of those listening, the ones whose last connection dropped.
    pub(super) warned: usize,
    pub(super) stopping: usize,
    pub(super) failed: usize,
    pub(super) stopped: usize,
}

impl Tally {
    pub(super) fn of<'a>(forwards: impl Iterator<Item = &'a ForwardSnapshot>) -> Self {
        let mut tally = Tally::default();
        for shown in forwards {
            match shown.state {
                ForwardState::Starting => tally.starting += 1,
                ForwardState::Listening => {
                    tally.listening += 1;
                    tally.warned += usize::from(shown.warning.is_some());
                }
                ForwardState::Stopping => tally.stopping += 1,
                ForwardState::Failed(_) => tally.failed += 1,
                ForwardState::Stopped => tally.stopped += 1,
            }
        }
        tally
    }

    /// The worst of them first: a running forward never hides one that failed or dropped.
    pub(super) fn status(self) -> TabStatus {
        if self.failed > 0 {
            TabStatus::Failed
        } else if self.warned > 0 {
            TabStatus::Retrying
        } else if self.listening > 0 {
            TabStatus::Live
        } else if self.starting + self.stopping > 0 {
            TabStatus::Starting
        } else {
            TabStatus::Ended
        }
    }

    /// `2 listening (1 with a warning), 1 failed`.
    pub(super) fn text(self) -> String {
        let listening = match self.warned {
            0 => "listening".to_owned(),
            n => format!("listening ({n} with a warning)"),
        };
        let parts: Vec<String> = [
            (self.listening, listening.as_str()),
            (self.starting, "starting"),
            (self.stopping, "stopping"),
            (self.failed, "failed"),
            (self.stopped, "stopped"),
        ]
        .into_iter()
        .filter(|(n, _)| *n > 0)
        .map(|(n, what)| format!("{n} {what}"))
        .collect();
        if parts.is_empty() {
            "no forwards".to_owned()
        } else {
            parts.join(", ")
        }
    }
}

/// A forward that failed by itself and was not looked at yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForwardFailed {
    pub id: u64,
    pub cluster: TabCluster,
    /// Its target, local address and remote port, as a question names it.
    pub line: String,
    pub why: String,
}

/// What ended a forward, as its row says it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum EndedBy {
    /// Its Stop, or Stop All Port Forwards.
    Panel,
    /// A move such as `switching to "prod"`, which ends it in the core.
    Move(String),
}

/// A move that is to end a row's forward.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Expected {
    /// `switching to "prod"`.
    pub(super) doing: String,
    /// Names this move among others that read the same (`PortForwardsView::expect_end`).
    pub(super) id: u64,
}

pub(super) struct Row {
    pub(super) id: u64,
    pub(super) focus: FocusHandle,
    /// The context and server it was started on: what it is listed under.
    pub(super) cluster: TabCluster,
    pub(super) forward: PortForward,
    pub(super) declared: Option<DeclaredPort>,
    /// It was started again: what `declared` says was read before, and the port may speak
    /// another protocol since.
    pub(super) restarted: bool,
    /// When its Stop was pressed: Dismiss, which takes that button's place, ignores the second
    /// press of a double click.
    pub(super) stopped_at: Option<std::time::Instant>,
    /// The connection the forward started on, which a restart starts through again.
    pub(super) binding: Option<FormBinding>,
    /// What ended it, or is about to: this panel (Stop, Stop All), or the move that was going ahead
    /// when the core reported it stopped. `None` for a forward the core ended on its own
    /// account.
    pub(super) ended_by: Option<EndedBy>,
    /// The move going ahead that ends it (`switching to "prod"`), until the core reports it
    /// stopped: then it says what stopped it. Only a move that ends it replaces it, and one that
    /// was refused withdraws it.
    pub(super) expected: Option<Expected>,
    /// It failed by itself, and nobody has dismissed that or gone to its row yet: a number that
    /// is higher for a later failure.
    pub(super) announced: Option<u64>,
    pub(super) shown: ForwardSnapshot,
    pub(super) _updates: Task<()>,
    pub(super) _focused: Subscription,
}

impl Row {
    pub(super) fn url(&self) -> Option<String> {
        // The live state, not the row's copy: the port may be on its way to being released.
        let now = self.forward.snapshot();
        if now.state != ForwardState::Listening {
            return None;
        }
        let declared = self.declared.as_ref();
        Some(browser_url(
            now.local_port?,
            declared.and_then(|p| p.name.as_deref()),
            declared.and_then(|p| p.app_protocol.as_deref()),
        ))
    }

    /// Its local address for any client, `127.0.0.1:8080`, while it listens.
    pub(super) fn address(&self) -> Option<String> {
        let now = self.forward.snapshot();
        let port = now.local_port?;
        (now.state == ForwardState::Listening).then(|| format!("127.0.0.1:{port}"))
    }

    /// Whether the target declares the port and says it speaks HTTP, as read when it was
    /// started: its URL is worth copying.
    pub(super) fn declares_http(&self) -> bool {
        self.declared.is_some() && !self.restarted && self.is_http()
    }

    /// Whether the port says it speaks HTTP, and so shows the Open in Browser button.
    pub(super) fn is_http(&self) -> bool {
        // A port the target does not declare (or whose details were not loaded yet) cannot be
        // told apart, so it keeps the button.
        let Some(declared) = self.declared.as_ref() else {
            return true;
        };
        is_http_port(declared.name.as_deref(), declared.app_protocol.as_deref())
    }

    /// The state in words, saying what stopped a stopped forward.
    pub(super) fn state_text(&self) -> String {
        match (&self.shown.state, &self.ended_by) {
            (ForwardState::Stopped, Some(EndedBy::Move(doing))) => format!("Stopped by {doing}"),
            // No move named it: the core's rule, not a guess at which change it was.
            (ForwardState::Stopped, None) => {
                "Stopped by Flint: a forward runs only while its cluster is selected, in the open \
                 set or kept watching"
                    .to_owned()
            }
            _ => match (state_text(&self.shown), connections_text(&self.shown)) {
                (state, Some(connections)) => format!("{state}, {connections}"),
                (state, None) => state,
            },
        }
    }

    /// Whether Restart can start it again: it ended, and its connection is known.
    pub(super) fn can_restart(&self) -> bool {
        self.shown.state.is_finished() && self.binding.is_some()
    }

    pub(super) fn is_running(&self) -> bool {
        !self.shown.state.is_finished()
    }

    /// Whether a question about ending forwards is about it: it runs, nobody stopped it yet, and
    /// it is not ending by itself.
    pub(super) fn is_kept(&self) -> bool {
        self.is_running() && self.ended_by.is_none() && self.shown.state != ForwardState::Stopping
    }

    /// Target, local address and remote port, as questions and notices name it, and how many
    /// connections are open through it.
    pub(super) fn line(&self) -> String {
        let request = self.forward.request();
        let local = self
            .shown
            .local_port
            .or(request.local_port)
            .map_or("a free port".to_owned(), |p| format!("127.0.0.1:{p}"));
        let used = connections_text(&self.shown).map_or_else(String::new, |n| format!(", {n}"));
        format!(
            "{}/{} ({local} → {}{used})",
            request.namespace, request.target, request.remote_port
        )
    }

    /// Target, ports, cluster and state, as one line for the row's accessible name.
    pub(super) fn label(&self) -> String {
        let request = self.forward.request();
        let local = self
            .shown
            .local_port
            .map_or("…".to_owned(), |p| format!("127.0.0.1:{p}"));
        format!(
            "{}/{} {local} to {} on {}: {}",
            request.namespace,
            request.target,
            request.remote_port,
            self.cluster.context,
            self.state_text()
        )
    }

    pub(super) fn stop_label(&self) -> &'static str {
        if self.shown.state.is_finished() {
            "Dismiss"
        } else {
            "Stop"
        }
    }
}

#[cfg(test)]
mod tests {
    use flint_core::port_forward::{ForwardSnapshot, ForwardState};

    use super::{TabStatus, Tally, connections_text, state_text};

    fn snapshot(state: ForwardState) -> ForwardSnapshot {
        ForwardSnapshot {
            state,
            local_port: Some(8080),
            pod: None,
            connections: 0,
            warning: None,
        }
    }

    // covers UP-70: the state says what happened.
    #[test]
    fn the_state_says_a_drop_and_a_failure() {
        let mut shown = snapshot(ForwardState::Listening);
        assert_eq!(state_text(&shown), "Listening");
        shown.pod = Some("web-1".into());
        assert_eq!(state_text(&shown), "Listening, via web-1");
        shown.warning = Some("a connection to port 80 dropped".into());
        assert_eq!(
            state_text(&shown),
            "Listening, but a connection to port 80 dropped"
        );
        assert_eq!(state_text(&snapshot(ForwardState::Stopped)), "Stopped");
    }

    // covers UP-70: a forward in use says so, one that ended never does.
    #[test]
    fn open_connections_are_counted_while_it_runs() {
        let mut shown = snapshot(ForwardState::Listening);
        assert_eq!(connections_text(&shown), None);
        for (n, text) in [(1, "1 connection open"), (3, "3 connections open")] {
            shown.connections = n;
            assert_eq!(connections_text(&shown).as_deref(), Some(text));
        }
        shown.state = ForwardState::Stopped;
        assert_eq!(connections_text(&shown), None);
    }

    // covers UP-70: one running forward never makes the tab read as live over another that
    // failed or dropped.
    #[test]
    fn the_tab_says_its_worst_forward_and_counts_each_state() {
        use flint_core::port_forward::{ForwardFailure, ForwardFailureKind};
        let failed = snapshot(ForwardState::Failed(ForwardFailure {
            kind: ForwardFailureKind::TargetGone,
            message: "pod/web is gone".into(),
        }));
        let live = snapshot(ForwardState::Listening);
        let mut warned = live.clone();
        warned.warning = Some("a connection to port 80 dropped".into());
        let starting = snapshot(ForwardState::Starting);
        let stopped = snapshot(ForwardState::Stopped);
        for (forwards, status, text) in [
            (vec![], TabStatus::Ended, "no forwards"),
            (vec![&live], TabStatus::Live, "1 listening"),
            (
                vec![&live, &failed],
                TabStatus::Failed,
                "1 listening, 1 failed",
            ),
            (
                vec![&live, &warned],
                TabStatus::Retrying,
                "2 listening (1 with a warning)",
            ),
            (
                vec![&warned, &failed],
                TabStatus::Failed,
                "1 listening (1 with a warning), 1 failed",
            ),
            (vec![&starting], TabStatus::Starting, "1 starting"),
            (vec![&stopped], TabStatus::Ended, "1 stopped"),
        ] {
            let tally = Tally::of(forwards.into_iter());
            assert_eq!((tally.status(), tally.text().as_str()), (status, text));
        }
    }
}
