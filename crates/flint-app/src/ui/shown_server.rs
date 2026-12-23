//! The server a menu was drawn for, for a choice that is saved for one server.
//!
//! The endpoint revision alone is not enough: when a kubeconfig file becomes unreadable, a later
//! file's server can show under the same context with the revision unchanged. So both must be the
//! same when the choice is made, the server compared exactly.

use std::fmt;

use flint_core::handle::ClusterSummary;

#[derive(Clone, PartialEq, Eq)]
pub(super) struct ShownServer {
    endpoint: u64,
    server: Option<String>,
}

impl fmt::Debug for ShownServer {
    /// Never the URL: it may hold credentials.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ShownServer")
            .field("endpoint", &self.endpoint)
            .finish_non_exhaustive()
    }
}

impl ShownServer {
    pub(super) fn of(cluster: &ClusterSummary) -> Self {
        Self {
            endpoint: cluster.endpoint,
            server: cluster.info.server.clone(),
        }
    }

    pub(super) fn holds(&self, cluster: &ClusterSummary) -> bool {
        *self == Self::of(cluster)
    }
}

/// `cluster` in `clusters`, unless it is no longer what `shown` says it was. `Err` says why
/// `what` was not changed. An action sent without a menu acts on the server as it is now.
pub(super) fn still_shown<'a>(
    clusters: &'a [ClusterSummary],
    cluster: &str,
    label: &str,
    shown: Option<&ShownServer>,
    what: &str,
) -> Result<Option<&'a ClusterSummary>, String> {
    let now = clusters.iter().find(|c| c.info.name == cluster);
    match shown {
        Some(shown) if !now.is_some_and(|now| shown.holds(now)) => Err(format!(
            "\"{}\" changed since the menu was opened, so its {what} was not changed.",
            crate::notifications::clean(label)
        )),
        _ => Ok(now),
    }
}

#[cfg(test)]
mod tests {
    use flint_core::handle::{ClusterSummary, ConnectionState};
    use flint_core::kubeconfig::ContextInfo;

    use super::{ShownServer, still_shown};

    fn cluster(server: &str, endpoint: u64) -> ClusterSummary {
        ClusterSummary {
            info: ContextInfo {
                name: "prod".into(),
                cluster: None,
                user: None,
                namespace: None,
                server: Some(server.into()),
                proxy_url: None,
                proxy_source: None,
                source: "kubeconfig".into(),
            },
            state: ConnectionState::Disconnected,
            generation: 1,
            definition: 1,
            endpoint,
            fingerprint: Some(1),
            write_epoch: 0,
            confirmed: true,
            provisional: false,
            paused: false,
        }
    }

    #[test]
    fn a_choice_holds_only_for_the_server_and_revision_it_was_drawn_for() {
        let drawn = cluster("https://user:secret@a.example", 1);
        let shown = ShownServer::of(&drawn);
        assert!(!format!("{shown:?}").contains("secret"));
        let ask = |now: &[ClusterSummary], shown: Option<&ShownServer>| {
            still_shown(now, "prod", "prod", shown, "setting").map(|found| found.is_some())
        };
        assert_eq!(ask(&[drawn], Some(&shown)), Ok(true));
        // Another file's server under the same revision, as when the first can't be read.
        let fallback = cluster("https://b.example", 1);
        let refused = ask(std::slice::from_ref(&fallback), Some(&shown)).unwrap_err();
        assert!(refused.contains("changed since the menu"), "{refused}");
        assert!(!refused.contains("example"), "{refused}");
        assert_eq!(ask(&[fallback], None), Ok(true));
        let moved = cluster("https://user:secret@a.example", 2);
        assert!(ask(&[moved], Some(&shown)).is_err());
        assert!(ask(&[], Some(&shown)).is_err());
        assert_eq!(ask(&[], None), Ok(false));
    }
}
