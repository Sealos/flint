//! Opens lists from the External Secrets screens (#1445, UP-129): a count tile opens its kind's
//! list, narrowed to the failing objects it counts when some fail, and Read by opens the
//! `ExternalSecret`s that read from a store. Each asks the open screen, as it last read, for the
//! objects, so the list shows what was counted; on a set the combined list shows them.

// module-tests: workspace_es_refresh_tests.rs

use std::sync::Arc;

use flint_core::combined::CombinedObjects;
use flint_core::external_secrets::EsKind;
use gpui_kit::*;

use super::super::dashboard::ProblemList;
use super::super::external_secrets::{ExternalSecretsView, kind_label, store_key};
use super::super::list::{CountedObjects, FoundBy, ObjectFilter};
use super::super::registry::{
    ActionError, OpenExternalSecretsKind, OpenExternalSecretsReadBy, OpenView,
};
use super::Workspace;
use super::es_refresh::store_name;

/// The kind a tile names.
fn kind_named(name: &str) -> Option<EsKind> {
    EsKind::ALL.into_iter().find(|kind| kind.kind() == name)
}

impl Workspace {
    /// What [`OpenExternalSecretsKind`] opens: the kind, when a screen is open.
    pub(super) fn external_secrets_kind(
        &self,
        action: &OpenExternalSecretsKind,
    ) -> Result<EsKind, ActionError> {
        type A = OpenExternalSecretsKind;
        if !self.external_secrets_open() {
            return Err(ActionError::rejected::<A>(
                "the External Secrets screen is not open",
            ));
        }
        kind_named(&action.kind)
            .ok_or_else(|| ActionError::rejected::<A>("not a kind of External Secrets"))
    }

    pub(super) fn open_external_secrets_kind(
        &mut self,
        action: &OpenExternalSecretsKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let kind = match self.external_secrets_kind(action) {
            Ok(kind) => kind,
            Err(e) => return self.refuse(e.for_person(), cx),
        };
        let screens = self.shown_screens(cx);
        let of_each = |objects: &dyn Fn(&ExternalSecretsView) -> CountedObjects| {
            screens
                .iter()
                .map(|(cluster, view)| (cluster.clone(), objects(view.read(cx))))
                .filter(|(_, objects)| objects.len() > 0)
                .collect::<Vec<_>>()
        };
        let failing = of_each(&|view| view.failing(kind));
        if !failing.is_empty() {
            let label = format!("failing {}", kind_label(kind));
            return self.show_counted_external_secrets(kind, label, failing, window, cx);
        }
        // The counted ones, as a namespace filter or a search left on the list would hide some.
        let all = of_each(&|view| view.counted(kind));
        if !all.is_empty() {
            let label = kind_label(kind).to_owned();
            return self.show_counted_external_secrets(kind, label, all, window, cx);
        }
        let empty = OpenView {
            kind: kind.qualified_plural().to_owned(),
            ..OpenView::default()
        };
        self.open_view(&empty, window, cx);
    }

    /// What [`OpenExternalSecretsReadBy`] opens: the cluster, and what reads from the store there.
    pub(super) fn external_secrets_readers(
        &self,
        action: &OpenExternalSecretsReadBy,
        cx: &App,
    ) -> Result<(String, String, CountedObjects), ActionError> {
        type A = OpenExternalSecretsReadBy;
        let screens = self.shown_screens(cx);
        let drawn_for = (action.cluster.as_deref(), action.server.as_deref());
        let (cluster, view) = screens
            .into_iter()
            .find(|(_, view)| {
                let (cluster, server) = view.read(cx).scope();
                drawn_for == (Some(cluster), server)
            })
            .ok_or_else(|| {
                ActionError::rejected::<A>("no External Secrets screen shows that cluster now")
            })?;
        let store = store_key(&action.kind, action.namespace.as_deref(), &action.name).ok_or_else(
            || {
                ActionError::rejected::<A>(
                    "a SecretStore needs its namespace, and a ClusterSecretStore has none",
                )
            },
        )?;
        let readers = view.read(cx).readers(&store).ok_or_else(|| {
            ActionError::rejected::<A>("what reads from this store could not be listed")
        })?;
        let label = format!("External Secrets that read from {}", store_name(&store));
        Ok((cluster, label, readers))
    }

    pub(super) fn open_external_secrets_read_by(
        &mut self,
        action: &OpenExternalSecretsReadBy,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.external_secrets_readers(action, cx) {
            Ok((cluster, label, readers)) => self.show_counted_external_secrets(
                EsKind::ExternalSecret,
                label,
                vec![(cluster, readers)],
                window,
                cx,
            ),
            Err(e) => self.refuse(e.for_person(), cx),
        }
    }

    /// Opens `kind`'s list narrowed to `counted`, called `label`, in place of the screen.
    fn show_counted_external_secrets(
        &mut self,
        kind: EsKind,
        label: String,
        counted: Vec<(String, CountedObjects)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.sets.is_open() {
            let objects = counted.into_iter().map(|(_, objects)| objects).next();
            let list = ProblemList {
                kind: kind.qualified_plural(),
                filter: ObjectFilter {
                    label,
                    found_by: FoundBy::ExternalSecrets,
                    objects: Arc::new(objects.unwrap_or_default()),
                },
            };
            return self.open_problem_list(list, window, cx);
        }
        let mut objects = CombinedObjects::default();
        for (cluster, counted) in &counted {
            counted.add_to(cluster, &mut objects);
        }
        let label = match counted.as_slice() {
            [(cluster, _)] => format!("{label} on {}", self.cluster_names(cx).exact(cluster)),
            many => format!("{label} on {} clusters", many.len()),
        };
        self.navigated(cx);
        self.show_set_kind(kind.id(), kind_label(kind).to_owned(), window, cx);
        if let Some(run) = &self.sets.running {
            run.list.update(cx, |list, cx| {
                list.show_objects(label, Arc::new(objects), cx)
            });
        }
    }
}
