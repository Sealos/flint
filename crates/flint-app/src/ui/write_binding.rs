//! Ties a write's dialogs to the connection they were opened on. Once that connection changes, a
//! dialog about it can no longer be answered, even if the context later returns to the same
//! server: what the person read was about a connection that has since been replaced.

use std::rc::Rc;

use flint_core::{ClusterSummary, ConnectionIdentity};
use gpui_kit::*;

use super::cluster_tag::ClusterMark;
use super::clusters::ClustersModel;

/// What a notice says when an open confirmation closed because its connection changed.
pub(in crate::ui) fn connection_changed_text() -> String {
    "The cluster connection changed, so this action was cancelled and nothing was sent. Open it \
     again to review it on the current connection."
        .to_owned()
}

/// The connection of `cluster` now, if a write could be asked for on it: the core's
/// [`ConnectionIdentity`], which a fleet run also checks before each member's turn.
fn identity_of(clusters: &[ClusterSummary], cluster: &str) -> Option<ConnectionIdentity> {
    clusters
        .iter()
        .find(|c| c.info.name == cluster)?
        .connection_identity()
}

/// Answers whether the connection a dialog was opened on is still the current one.
#[derive(Clone)]
pub(in crate::ui) struct ConnectionGuard {
    holds: Rc<dyn Fn(&App) -> bool>,
    /// The one connection it was opened on, if it is about one.
    opened: Option<ConnectionIdentity>,
    /// What a confirmation shows of each cluster it is about, read as it is drawn. For display
    /// only: nothing decides from it whether the dialog can be answered.
    marks: Rc<Marks>,
}

/// Reads the [`ClusterMark`]s of the clusters a guard is about.
type Marks = dyn Fn(&App) -> Vec<ClusterMark>;

impl ConnectionGuard {
    /// A guard on the connection of `cluster` now; `None` if it has no settled connection.
    pub(in crate::ui) fn of(
        model: &Entity<ClustersModel>,
        cluster: &str,
        cx: &App,
    ) -> Option<Self> {
        let opened = identity_of(&model.read(cx).clusters, cluster)?;
        let (model, cluster) = (model.downgrade(), cluster.to_owned());
        let held = opened.clone();
        let (shown, named) = (model.clone(), cluster.clone());
        Some(Self {
            holds: Rc::new(move |cx| {
                model.upgrade().is_some_and(|model| {
                    identity_of(&model.read(cx).clusters, &cluster).as_ref() == Some(&held)
                })
            }),
            opened: Some(opened),
            marks: Rc::new(move |cx| {
                vec![match shown.upgrade() {
                    Some(model) => ClusterMark::of(model.read(cx), &named),
                    None => ClusterMark::unknown(&named),
                }]
            }),
        })
    }

    /// The connection this guard was opened on, if it is about one: what following a write's
    /// rollout holds the core to ([`flint_core::rollout_follow`]).
    pub(in crate::ui) fn opened_on(&self) -> Option<ConnectionIdentity> {
        self.opened.clone()
    }

    /// A guard for a dialog test with no connection behind it.
    #[cfg(test)]
    pub(in crate::ui) fn always() -> Self {
        Self {
            holds: Rc::new(|_| true),
            opened: None,
            marks: Rc::new(|_| Vec::new()),
        }
    }

    /// A guard that answers from `check`, for a dialog test.
    #[cfg(test)]
    pub(in crate::ui) fn from_check(check: impl Fn() -> bool + 'static) -> Self {
        Self {
            holds: Rc::new(move |_| check()),
            opened: None,
            marks: Rc::new(|_| Vec::new()),
        }
    }

    /// This guard, showing `marks`, for a dialog test.
    #[cfg(test)]
    pub(in crate::ui) fn showing(self, marks: Vec<ClusterMark>) -> Self {
        Self {
            marks: Rc::new(move |_| marks.clone()),
            ..self
        }
    }

    /// A guard that holds only while every one of `guards` does, for a dialog about several
    /// connections (a fleet action's). With none, it never holds.
    pub(in crate::ui) fn all(guards: Vec<ConnectionGuard>) -> Self {
        let shown = guards.clone();
        Self {
            holds: Rc::new(move |cx| {
                !guards.is_empty() && guards.iter().all(|guard| guard.holds(cx))
            }),
            opened: None,
            marks: Rc::new(move |cx| shown.iter().flat_map(|guard| guard.marks(cx)).collect()),
        }
    }

    /// A guard that holds while `holds` says so, for a dialog whose content decides which
    /// connections it is about now (a fleet target list's chosen members). It marks none.
    pub(in crate::ui) fn held_while(holds: impl Fn(&App) -> bool + 'static) -> Self {
        Self {
            holds: Rc::new(holds),
            opened: None,
            marks: Rc::new(|_| Vec::new()),
        }
    }

    pub(in crate::ui) fn holds(&self, cx: &App) -> bool {
        (self.holds)(cx)
    }

    /// This guard, marking only `clusters` of those it is about: a fleet plan's members that will
    /// be written. Whether it holds is unchanged.
    pub(in crate::ui) fn marking_only(self, clusters: Vec<String>) -> Self {
        let marks = self.marks.clone();
        Self {
            marks: Rc::new(move |cx| {
                marks(cx)
                    .into_iter()
                    .filter(|mark| clusters.contains(&mark.cluster))
                    .collect()
            }),
            ..self
        }
    }

    /// Each cluster this guard is about, as a confirmation shows it now: its colour tag and
    /// whether it is protected. Display only.
    pub(in crate::ui) fn marks(&self, cx: &App) -> Vec<ClusterMark> {
        (self.marks)(cx)
    }
}

/// Makes guards on the window's connections, for a view whose write is reviewed before its
/// confirmation opens: the guard is taken when the review starts, so a change during the review
/// closes the confirmation too.
#[derive(Clone)]
pub(in crate::ui) struct ConnectionGuards(WeakEntity<ClustersModel>);

impl ConnectionGuards {
    pub(in crate::ui) fn new(model: &Entity<ClustersModel>) -> Self {
        Self(model.downgrade())
    }

    /// A guard on the connection of `cluster` now; `None` if it has no settled connection.
    pub(in crate::ui) fn guard(&self, cluster: &str, cx: &App) -> Option<ConnectionGuard> {
        ConnectionGuard::of(&self.0.upgrade()?, cluster, cx)
    }
}

#[cfg(test)]
mod tests {
    use flint_core::kubeconfig::ContextInfo;
    use flint_core::{ClusterSummary, ConnectionState};

    use flint_core::ConnectionIdentity;

    use super::identity_of;

    fn summary(generation: u64, definition: u64, server: &str) -> ClusterSummary {
        ClusterSummary {
            info: ContextInfo {
                name: "dev".into(),
                cluster: None,
                user: None,
                namespace: None,
                server: Some(server.to_owned()),
                proxy_url: None,
                proxy_source: None,
                source: "/k".into(),
            },
            state: ConnectionState::Disconnected,
            generation,
            definition,
            endpoint: 1,
            fingerprint: Some(1),
            write_epoch: 0,
            confirmed: true,
            provisional: false,
            paused: false,
        }
    }

    fn identity(clusters: &[ClusterSummary]) -> Option<ConnectionIdentity> {
        identity_of(clusters, "dev")
    }

    // Moved, moved back, or its definition edited: never the connection a dialog was opened on.
    #[test]
    fn any_change_of_connection_is_another_identity() {
        let opened = identity(&[summary(1, 1, "https://a.invalid")]);
        assert!(opened.is_some());
        assert_eq!(opened, identity(&[summary(1, 1, "https://a.invalid")]));
        for changed in [
            summary(2, 1, "https://a.invalid"),
            summary(1, 2, "https://a.invalid"),
            summary(1, 1, "https://b.invalid"),
        ] {
            assert_ne!(opened, identity(&[changed]));
        }
    }

    // Disconnected since, even if connected again on the same definition.
    #[test]
    fn a_disconnect_is_another_identity() {
        let opened = identity(&[summary(1, 1, "https://a.invalid")]);
        let mut reconnected = summary(1, 1, "https://a.invalid");
        reconnected.write_epoch += 1;
        assert_ne!(opened, identity(&[reconnected]));
    }

    // A context that left, is paused, or may be redefined by an unreadable file has none.
    #[test]
    fn an_unsettled_context_has_no_identity() {
        assert_eq!(identity(&[]), None);
        let mut paused = summary(1, 1, "https://a.invalid");
        paused.paused = true;
        assert_eq!(identity(&[paused]), None);
        let mut provisional = summary(1, 1, "https://a.invalid");
        provisional.provisional = true;
        assert_eq!(identity(&[provisional]), None);
    }
}
