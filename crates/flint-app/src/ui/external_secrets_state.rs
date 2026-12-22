//! The External Secrets screen's part of the visible view tree ([`crate::ui::view_state`]).

// module-tests: external_secrets_tests.rs

use jiff::Timestamp;

use super::super::view_state::{
    ExternalSecretsCountState, ExternalSecretsRowState, ExternalSecretsState,
    ExternalSecretsStatus, ExternalSecretsStoreState,
};
use super::{ExternalSecretsView, Refused, ScreenModel, Status};

impl ScreenModel {
    pub(in crate::ui) fn view_state(&self) -> ExternalSecretsState {
        ExternalSecretsState {
            status: match &self.status {
                Status::Loading => ExternalSecretsStatus::Loading,
                Status::Disconnected => ExternalSecretsStatus::Disconnected,
                Status::Refused(Refused::Changed) => ExternalSecretsStatus::Changed,
                Status::Refused(Refused::Paused) => ExternalSecretsStatus::Paused,
                Status::Forbidden => ExternalSecretsStatus::Forbidden,
                Status::Unreadable(_) => ExternalSecretsStatus::Unreadable,
                Status::Empty => ExternalSecretsStatus::Empty,
                Status::Ready => ExternalSecretsStatus::Ready,
            },
            stale: self.stale.clone(),
            refreshes: self
                .under_way
                .iter()
                .cloned()
                .chain(self.outcomes.iter().map(|outcome| outcome.text.clone()))
                .collect(),
            counts: self
                .counts
                .iter()
                .filter(|_| self.status == Status::Ready)
                .map(|count| ExternalSecretsCountState {
                    kind: count.kind.plural(),
                    text: count.text.clone(),
                    failing: count.failing,
                })
                .collect(),
            attention: self
                .attention
                .iter()
                .map(|row| ExternalSecretsRowState {
                    id: row.id.clone(),
                    kind: row.kind.kind(),
                    name: row.name.clone(),
                    namespace: row.namespace.clone(),
                    failure: row.failure.clone(),
                    message: row.message.clone(),
                    last_synced: row.last_synced.clone(),
                    hidden_behind: row.hidden_behind(),
                })
                .collect(),
            attention_more: self.attention_more,
            stores: self
                .stores
                .iter()
                .map(|row| ExternalSecretsStoreState {
                    id: row.id.clone(),
                    kind: row.kind.kind(),
                    name: row.name.clone(),
                    namespace: row.namespace.clone(),
                    provider: row.provider.clone(),
                    ready: row.ready.label(),
                    readers: row.readers,
                })
                .collect(),
            notes: self.notes.clone(),
        }
    }
}

impl ExternalSecretsView {
    pub(in crate::ui) fn view_state(&self) -> ExternalSecretsState {
        self.model_at(Timestamp::now()).view_state()
    }
}
