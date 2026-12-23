//! Opens the objects the detail pane's object names (its owner, a pod's node, a Secret's
//! `ExternalSecret`), on the cluster and connection that object was read on. A link that can't be
//! followed says why. A reference that says which object it means, by uid, is followed only to
//! that one: another object that has its name since is not opened.

// module-tests: detail_related_tests.rs

use gpui_kit::{App, Context, Window};

use super::super::dashboard::HELM_RELEASES_KIND;
use super::super::detail::ObjectRef;
use super::super::object_links::shown;
use super::super::registry::{OpenObject, OpenRelatedObject};
use super::Workspace;

/// The object a link that was just followed means, until its row is selected.
pub(super) struct Followed {
    cluster: String,
    /// As [`flint_core::KindId`] writes it.
    kind: String,
    /// The kind as the reference names it, for a refusal.
    kind_label: String,
    name: String,
    uid: String,
    /// The navigation that followed it: any later one asks for something else.
    epoch: u64,
}

impl Workspace {
    /// What `a` opens, or why it can't.
    pub(super) fn related_target(
        &self,
        a: &OpenRelatedObject,
        cx: &App,
    ) -> Result<OpenObject, String> {
        let detail = self.shown_detail(cx)?.read(cx);
        let cluster = &detail.object().cluster;
        let cluster_shown = self.cluster_names(cx).exact(cluster);
        if let Some(why) = self
            .sets
            .is_open()
            .then(|| self.set_row_refusal(cluster, cx))
            .flatten()
        {
            return Err(why);
        }
        if !self.sets.is_open() && self.cluster.as_deref() != Some(cluster.as_str()) {
            return Err(format!("{cluster_shown} is not the open cluster any more"));
        }
        // The row's own binding: the slot, and for a set's row the server, it was read on. The
        // fingerprint also tells another user or credential on the same server.
        let moved = || format!("{cluster_shown} has changed since this object was read");
        let server = self.row_pin(cluster, cx).ok_or_else(moved)?.server;
        if !self.same_connection(cluster, server.as_deref(), detail.read_fingerprint(), cx) {
            return Err(moved());
        }
        if a.kind == HELM_RELEASES_KIND {
            // No resource list: it opens the cluster's Helm releases, on the same check.
            let release = OpenObject {
                kind: a.kind.clone(),
                namespace: a.namespace.clone(),
                name: a.name.clone(),
                cluster: Some(cluster.clone()),
                server,
            };
            self.check_open_object(&release, cx)
                .map_err(|e| super::super::detail::reason(&e))?;
            return Ok(release);
        }
        let kind = shown(&a.kind);
        let discovery = self
            .model
            .read(cx)
            .discovered(cluster)
            .and_then(|found| found.discovery.as_ref())
            .ok_or_else(|| format!("the kinds {cluster_shown} serves have not been read"))?;
        let Some(info) = discovery
            .kinds
            .iter()
            .find(|k| k.group() == a.group && k.kind() == a.kind)
        else {
            let group = match a.group.as_str() {
                "" => "the core API group".to_owned(),
                group => shown(group),
            };
            return Err(if discovery.incomplete_groups.contains(&a.group) {
                format!("{cluster_shown} did not say which kinds {group} has")
            } else {
                format!("{cluster_shown} does not serve {kind} of {group}")
            });
        };
        let id = info.id();
        if discovery.navigation.entry(&id).is_none() {
            return Err(format!(
                "{kind} cannot be listed, so it has no list to open"
            ));
        }
        let namespace = a.namespace.clone().filter(|_| info.namespaced);
        if info.namespaced && namespace.is_none() {
            return Err(format!(
                "this object does not say which namespace {kind} is in"
            ));
        }
        let object = OpenObject {
            kind: id.to_string(),
            namespace,
            name: a.name.clone(),
            cluster: Some(cluster.clone()),
            server,
        };
        self.check_open_object(&object, cx)
            .map_err(|e| super::super::detail::reason(&e))?;
        Ok(object)
    }

    /// [`OpenRelatedObject`]: shows the object in its kind's list, selected, as a pick by name
    /// does. Go Back returns to the object it was opened from.
    pub(super) fn open_related(
        &mut self,
        a: &OpenRelatedObject,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target = match self.related_target(a, cx) {
            Ok(target) => target,
            Err(why) => return self.refuse(why, cx),
        };
        // Its tab opens beside the pane, which stays as it is.
        if target.kind == HELM_RELEASES_KIND {
            return self.open_object(&target, window, cx);
        }
        // Asked here, not by the open below: what is followed is noted once it opens.
        let again = a.clone();
        if self.asks_before_leaving(window, cx, move |ws, window, cx| {
            ws.open_related(&again, window, cx)
        }) {
            return;
        }
        self.open_object(&target, window, cx);
        let epoch = self.model.read(cx).navigation_epoch;
        self.followed = a.uid.clone().map(|uid| Followed {
            cluster: target.cluster.unwrap_or_default(),
            kind: target.kind,
            kind_label: shown(&a.kind),
            name: target.name,
            uid,
            epoch,
        });
    }

    /// Why `selected`, a row selected just now, is not to be shown: it is another object than the
    /// link followed last means, though it has its name. The caller clears the selection, then
    /// says why with [`Self::refuse_after_clearing`].
    pub(super) fn replacement(&mut self, selected: &ObjectRef, cx: &App) -> Option<String> {
        let followed = self.followed.take()?;
        let same_place = followed.epoch == self.model.read(cx).navigation_epoch
            && followed.cluster == selected.cluster
            && followed.kind == selected.kind.as_str()
            && followed.name == selected.name;
        (same_place && *followed.uid != *selected.uid).then(|| {
            format!(
                "{} {} was replaced: the one that was named is gone, and another object has its \
                 name",
                followed.kind_label,
                shown(&followed.name)
            )
        })
    }

    /// Says `why` once a selection cleared just now is handled, which takes an earlier reason
    /// away.
    pub(super) fn refuse_after_clearing(
        &mut self,
        why: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.defer_in(window, move |ws, _, cx| ws.refuse(why, cx));
    }
}
