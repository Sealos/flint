//! The Overview's problem rows as their menu needs them: the list Home draws for one cluster,
//! so a problem has the same id, menu and checks on both.

// module-tests: dashboard_wiring_tests.rs

use flint_core::ClusterSummary;
use flint_core::telemetry::ClusterTelemetry;
use flint_core::thresholds::Thresholds;
use jiff::Timestamp;

use super::DashboardModel;
#[cfg(test)]
use super::ProblemLists;
use super::cluster_card::{self, ClusterRead};
use super::cross_cluster::CrossClusterProblems;

/// What a row's actions are bound to: the connection its cluster is on when it is read.
pub struct Identity {
    cluster: String,
    shown: String,
    server: String,
    definition: u64,
    fingerprint: u64,
}

impl Identity {
    pub fn of(summary: &ClusterSummary, shown: String) -> Self {
        Self {
            cluster: summary.info.name.clone(),
            shown,
            server: summary.info.server.clone().unwrap_or_default(),
            definition: summary.definition,
            fingerprint: summary.fingerprint.unwrap_or(0),
        }
    }

    /// Gives `model` the rows of the problems `telemetry` holds.
    pub fn bind(
        self,
        model: &mut DashboardModel,
        telemetry: Option<&ClusterTelemetry>,
        thresholds: &Thresholds,
        now: Timestamp,
    ) {
        model.actions_off = telemetry
            .is_some_and(|telemetry| telemetry.carried)
            .then_some("Flint is reading this cluster again, so this row may be out of date");
        model.actions = self.rows(telemetry, thresholds, now);
    }

    /// The rows of the problems `telemetry` holds, every one of them.
    pub fn rows(
        self,
        telemetry: Option<&ClusterTelemetry>,
        thresholds: &Thresholds,
        now: Timestamp,
    ) -> CrossClusterProblems {
        let card = cluster_card::card(
            ClusterRead {
                cluster: self.cluster.clone(),
                shown: self.shown,
                tag: None,
                blocked: None,
                // A carried read's rows stay, with their focus; `actions_off` says why they
                // do nothing yet.
                telemetry: telemetry.cloned().map(|telemetry| ClusterTelemetry {
                    carried: false,
                    ..telemetry
                }),
                server: self.server,
                definition: self.definition,
                fingerprint: self.fingerprint,
                thresholds: *thresholds,
            },
            now,
        );
        CrossClusterProblems::build([(self.cluster.as_str(), Some(&card))], now).expandable(true)
    }
}

/// The overview of `telemetry` as a view's read builds it, rows and menu, for tests.
#[cfg(test)]
pub(in crate::ui) fn overview_for_test(
    telemetry: &ClusterTelemetry,
    summary: &ClusterSummary,
    now: Timestamp,
) -> (DashboardModel, ProblemLists) {
    let cluster = summary.info.name.clone();
    let server = summary.info.server.as_deref();
    let thresholds = Thresholds::default();
    let (mut model, lists) = super::feed::read(Some(telemetry), &cluster, server, &thresholds, now);
    Identity::of(summary, cluster).bind(&mut model, Some(telemetry), &thresholds, now);
    (model, lists)
}
