//! Readiness and rollout state for the built-in replica workloads.

use std::sync::Arc;

use crate::table::WireItem;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplicaKind {
    ReplicaSet,
    ReplicationController,
    Deployment,
    StatefulSet,
    DaemonSet,
}

impl ReplicaKind {
    /// identifies the built-in kinds whose Tables get a Flint Ready column.
    pub fn detect(group: Option<&str>, kind: &str) -> Option<Self> {
        match (group, kind) {
            (Some("apps"), "ReplicaSet") => Some(Self::ReplicaSet),
            (Some(""), "ReplicationController") => Some(Self::ReplicationController),
            (Some("apps"), "Deployment") => Some(Self::Deployment),
            (Some("apps"), "StatefulSet") => Some(Self::StatefulSet),
            (Some("apps"), "DaemonSet") => Some(Self::DaemonSet),
            _ => None,
        }
    }

    /// whether the raw Table cells leave out fields needed for rollout state.
    pub fn needs_object(self) -> bool {
        matches!(self, Self::Deployment | Self::StatefulSet | Self::DaemonSet)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateMode {
    Rolling,
    OnDelete,
    Partitioned,
}

/// health, in ascending sort order from worst to best, with scaled-to-zero rows last.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Health {
    Red,
    Amber,
    Green,
    Grey,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rollout {
    None,
    RollingOut,
    Paused,
    Stuck,
    Partitioned,
    OnDelete,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ReplicaFacts {
    pub kind: ReplicaKind,
    pub ready: i64,
    pub desired: i64,
    pub current: i64,
    pub updated: Option<i64>,
    pub available: Option<i64>,
    pub generation: Option<i64>,
    pub observed_generation: Option<i64>,
    pub paused: bool,
    pub update: UpdateMode,
    pub stuck: Option<Arc<str>>,
    /// a Deployment whose Progressing condition reports a rollout still under way.
    pub progressing: bool,
}

impl ReplicaFacts {
    /// builds facts when only the Table's own counts are available.
    pub fn from_cells(kind: ReplicaKind, ready: i64, desired: i64, current: i64) -> Self {
        Self {
            kind,
            ready,
            desired,
            current,
            updated: None,
            available: None,
            generation: None,
            observed_generation: None,
            paused: false,
            update: UpdateMode::Rolling,
            stuck: None,
            progressing: false,
        }
    }

    /// builds facts from a full object, whose omitted status counts are zero.
    pub(crate) fn from_object(
        kind: ReplicaKind,
        object: &WireItem,
        generation: Option<i64>,
    ) -> Self {
        let default_spec = Default::default();
        let spec = object.spec.as_deref().unwrap_or(&default_spec);
        let default_status = Default::default();
        let status = object.status.as_deref().unwrap_or(&default_status);
        let (ready, desired, current, updated, available) = if kind == ReplicaKind::DaemonSet {
            (
                status.number_ready,
                status.desired_number_scheduled,
                status.current_number_scheduled,
                status.updated_number_scheduled,
                status.number_available,
            )
        } else {
            (
                status.ready_replicas,
                spec.replicas.unwrap_or(1),
                status.replicas,
                status.updated_replicas,
                status.available_replicas,
            )
        };
        let strategy = &spec.update_strategy;
        let update = match (kind, strategy.ty.as_str()) {
            (ReplicaKind::StatefulSet | ReplicaKind::DaemonSet, "OnDelete") => UpdateMode::OnDelete,
            (ReplicaKind::StatefulSet, "RollingUpdate")
                if strategy.rolling_update.partition != 0 =>
            {
                UpdateMode::Partitioned
            }
            _ => UpdateMode::Rolling,
        };
        let mut facts = Self::from_cells(kind, ready, desired, current);
        facts.generation = generation;
        if kind.needs_object() {
            facts.updated = Some(updated);
            facts.available = Some(available);
            facts.observed_generation = Some(status.observed_generation);
        }
        if kind == ReplicaKind::Deployment {
            facts.paused = spec.paused;
            facts.progressing = status.conditions.iter().any(|condition| {
                condition.ty == "Progressing"
                    && matches!(
                        condition.reason.as_str(),
                        "ReplicaSetUpdated" | "NewReplicaSetCreated" | "FoundNewReplicaSet"
                    )
            });
            facts.stuck = status.conditions.iter().find_map(|condition| {
                (condition.ty == "Progressing" && condition.reason == "ProgressDeadlineExceeded")
                    .then(|| {
                        if condition.message.is_empty() {
                            Arc::from("Progress deadline exceeded")
                        } else {
                            Arc::from(condition.message.as_str())
                        }
                    })
            });
        }
        facts.update = update;
        facts
    }

    pub fn rollout(&self) -> Rollout {
        if !self.kind.needs_object() {
            return Rollout::None;
        }
        let spec_pending = self
            .observed_generation
            .zip(self.generation)
            .is_some_and(|(observed, generation)| observed < generation);
        if self.kind == ReplicaKind::Deployment {
            if self.paused {
                return Rollout::Paused;
            }
            // a stored deadline belongs to the previous spec until the controller sees the new one
            if self.stuck.is_some() && !spec_pending {
                return Rollout::Stuck;
            }
        }
        match self.update {
            UpdateMode::OnDelete => Rollout::OnDelete,
            UpdateMode::Partitioned => Rollout::Partitioned,
            UpdateMode::Rolling => {
                let replicas_pending = self
                    .updated
                    .is_some_and(|updated| updated < self.desired || self.current > updated);
                if replicas_pending || spec_pending || self.progressing {
                    Rollout::RollingOut
                } else {
                    Rollout::None
                }
            }
        }
    }

    pub fn health(&self) -> Health {
        let rollout = self.rollout();
        if rollout == Rollout::Stuck {
            Health::Red
        } else if self.desired == 0 && self.ready == 0 {
            Health::Grey
        } else if self.ready >= self.desired {
            Health::Green
        } else if self.ready == 0
            && short_of_desired_not_rolling_out(
                self.ready,
                self.desired,
                rollout == Rollout::RollingOut,
            )
        {
            Health::Red
        } else {
            Health::Amber
        }
    }

    /// orders by health, then by the exact ready share (cross-multiplied, never rounded).
    pub fn sort_cmp(&self, other: &Self) -> std::cmp::Ordering {
        let share = |facts: &Self| {
            if facts.desired > 0 && facts.health() != Health::Grey {
                (i128::from(facts.ready.max(0)), i128::from(facts.desired))
            } else {
                (0, 1)
            }
        };
        let ((a_ready, a_desired), (b_ready, b_desired)) = (share(self), share(other));
        self.health()
            .cmp(&other.health())
            .then_with(|| (a_ready * b_desired).cmp(&(b_ready * a_desired)))
    }

    pub fn text(&self) -> String {
        use std::fmt::Write as _;

        let mut text = format!("{}/{}", self.ready, self.desired);
        if self.current != self.desired {
            let _ = write!(text, " · {} current", self.current);
        }
        text.push_str(match self.rollout() {
            Rollout::RollingOut => " ↻ rolling out",
            Rollout::Paused => " paused",
            Rollout::Stuck => " stuck",
            Rollout::None | Rollout::Partitioned | Rollout::OnDelete => "",
        });
        text
    }

    /// the kind's extra counts and rollout state, one line per detail.
    pub fn details(&self) -> String {
        let mut lines = Vec::new();
        if self.kind == ReplicaKind::Deployment {
            if let Some(updated) = self.updated {
                lines.push(format!("{updated} up-to-date"));
            }
            if let Some(available) = self.available {
                lines.push(format!("{available} available"));
            }
        }
        let state = match self.rollout() {
            Rollout::None => "",
            Rollout::RollingOut => "rolling out",
            Rollout::Paused => "paused",
            Rollout::Stuck => self.stuck.as_deref().unwrap_or_default(),
            Rollout::Partitioned => "partitioned",
            Rollout::OnDelete => "on delete",
        };
        if !state.is_empty() {
            lines.push(state.to_owned());
        }
        lines.join("\n")
    }
}

/// shared with future pod and dashboard rules for workloads short of their desired replicas.
pub fn short_of_desired_not_rolling_out(ready: i64, desired: i64, rolling_out: bool) -> bool {
    desired > 0 && ready < desired && !rolling_out
}

#[cfg(test)]
#[path = "replicas_tests.rs"]
mod tests;
