//! Hosts the External Secrets screen of the running set (#943, ADR-0023): opens it in place of the
//! combined list, tells it what each member allows (its admitted server, its connection and what
//! its discovery says of the operator), and opens a row's object in the combined list.
//!
//! A member is read only while the set still holds it as admitted: one that changed, was
//! disconnected or is paused is not read, and says why.

// module-tests: external_secrets_set_tests.rs

use std::rc::Rc;
use std::sync::Arc;

use flint_core::combined::CombinedObjects;
use flint_core::external_secrets::{self, Detection};
use flint_core::handle::{MemberReport, MemberStatus, ReadPin};
use flint_core::{ClusterId, KindId};
use gpui_kit::*;

use super::super::super::external_secrets::core_reads;
use super::super::super::external_secrets_set::{
    Access, Closed, ExternalSecretsSetView, MakeReads, MemberInput,
};
use super::super::super::focus::release_unfocused_input;
use super::super::super::list::combined::ObjectIdentity;
use super::super::super::registry::OpenObject;
use super::Workspace;

/// Why a member is down, from what the core reports of it and of its connection. The
/// connection's own state decides whether it is up: a report that lags behind it is not read.
fn down_text(report: Option<&MemberReport>, state: &flint_core::ConnectionState) -> Option<String> {
    match report.map(|report| &report.status) {
        Some(MemberStatus::SignInNeeded { reason }) => {
            return Some(format!("Sign-in needed: {reason}"));
        }
        Some(MemberStatus::Failed { error, .. }) => {
            return Some(format!("Connection failed: {error}"));
        }
        Some(MemberStatus::Reconnecting { error }) => {
            return Some(format!("Reconnecting: {error}"));
        }
        _ => {}
    }
    match state {
        flint_core::ConnectionState::Connected(_) => None,
        flint_core::ConnectionState::Connecting => Some("Connecting…".to_owned()),
        _ => Some("Not connected.".to_owned()),
    }
}

impl Workspace {
    /// What the screen needs to read, or say about, each member of the open set now: a member
    /// the set no longer holds as admitted is not read; one whose discovery proves it has no
    /// operator says so; one whose discovery cannot say, or that has none yet, is not called
    /// healthy or lacking. Reads only what the core already published.
    pub(in crate::ui) fn external_secrets_inputs(&self, cx: &App) -> Vec<MemberInput> {
        let Some(run) = &self.sets.running else {
            return Vec::new();
        };
        let names = self.cluster_names(cx);
        let model = self.model.read(cx);
        let admitted = run.members.iter().map(|member| {
            let cluster = member.context();
            let access = if let Some(why) = self.set_row_refusal(cluster, cx) {
                Access::Closed(Closed::Blocked(why))
            } else if let Some(summary) = self.cluster_summary(cluster, cx) {
                let report = run.reports.iter().find(|r| r.cluster == cluster);
                let down = down_text(report, &summary.state);
                let found = model.discovered(cluster);
                let discovery = found.and_then(|d| d.discovery.as_deref());
                match discovery.map(external_secrets::detect) {
                    // Kinds kept from an older discovery prove nothing: a failed refresh or a
                    // group that could not be vouched for leaves them in place.
                    Some(Detection::Served(_))
                        if found.is_some_and(|d| d.error.is_some())
                            || discovery.is_some_and(|d| {
                                d.incomplete_groups
                                    .iter()
                                    .any(|g| g == external_secrets::GROUP)
                            }) =>
                    {
                        Access::Closed(Closed::NotConfirmed(String::new()))
                    }
                    Some(Detection::Served(kinds)) => Access::Readable {
                        // The server the set admitted the member on, not the one it shows now:
                        // the core refuses the read if they differ.
                        pin: ReadPin {
                            definition: summary.definition,
                            server: Some(member.server().to_owned()),
                        },
                        kinds,
                        down,
                    },
                    // Only a complete discovery of a connected member proves the operator absent.
                    Some(Detection::NotServed)
                        if down.is_none() && found.is_some_and(|d| d.error.is_none()) =>
                    {
                        Access::Closed(Closed::NoOperator)
                    }
                    Some(Detection::NotServed | Detection::Unknown) => {
                        Access::Closed(Closed::NotConfirmed(String::new()))
                    }
                    None => Access::Closed(Closed::Waiting(
                        down.unwrap_or_else(|| "Waiting for discovery.".to_owned()),
                    )),
                }
            } else {
                Access::Closed(Closed::Waiting("Not connected.".to_owned()))
            };
            MemberInput {
                cluster: cluster.to_owned(),
                shown: names.exact(cluster),
                tag: self
                    .cluster_summary(cluster, cx)
                    .and_then(|summary| model.cluster_tag(summary)),
                access,
            }
        });
        let left_out = run.left_out.iter().map(|member| MemberInput {
            cluster: member.context.clone(),
            shown: names.exact(&member.context),
            tag: self
                .cluster_summary(&member.context, cx)
                .and_then(|summary| model.cluster_tag(summary)),
            access: Access::Closed(Closed::Blocked(format!(
                "{}, left out of this set.",
                member.reason.label()
            ))),
        });
        admitted.chain(left_out).collect()
    }

    /// Whether some member of the open set serves the operator's kinds, so the screen can open.
    pub(in crate::ui) fn set_serves_external_secrets(&self, cx: &App) -> bool {
        self.external_secrets_inputs(cx)
            .iter()
            .any(|input| matches!(input.access, Access::Readable { .. }))
    }

    /// The set's External Secrets screen, while it is open.
    pub(in crate::ui) fn set_external_secrets(&self) -> Option<Entity<ExternalSecretsSetView>> {
        self.sets.running.as_ref()?.external_secrets.clone()
    }

    /// Narrows the open set screen's lists to `cluster`, or shows every cluster's.
    pub(in crate::ui) fn show_external_secrets_of(
        &mut self,
        cluster: Option<ClusterId>,
        cx: &mut Context<Self>,
    ) {
        if let Some(view) = self.set_external_secrets() {
            view.update(cx, |view, cx| view.show_only(cluster, cx));
        }
    }

    /// Gives the navigation its entry and the open screen what each member allows. Called as the
    /// members' state or discovery changes.
    pub(in crate::ui) fn refresh_set_external_secrets(&mut self, cx: &mut Context<Self>) {
        if !self.sets.is_open() {
            return;
        }
        let inputs = self.external_secrets_inputs(cx);
        let served = inputs
            .iter()
            .any(|input| matches!(input.access, Access::Readable { .. }));
        self.nav
            .update(cx, |nav, cx| nav.set_set_external_secrets(served, cx));
        if let Some(view) = self.set_external_secrets() {
            view.update(cx, |view, cx| view.set_members(inputs, cx));
        }
    }

    /// Opens the screen in place of the combined list or the dashboard.
    pub(in crate::ui) fn show_set_external_secrets(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.sets.is_open() {
            return;
        }
        self.leave_home();
        if let Some(view) = self.set_external_secrets() {
            let focus = view.read(cx).focus_handle(cx);
            window.focus(&focus, cx);
            return;
        }
        if !self.set_serves_external_secrets(cx) {
            return;
        }
        // An unapplied edit stays on show: ask before covering it.
        if self.asks_before_leaving(window, cx, |ws, window, cx| {
            ws.show_set_external_secrets(window, cx)
        }) {
            return;
        }
        self.navigated(cx);
        self.close_set_detail(cx);
        let core = self.model.read(cx).core().clone();
        // Tests hand the members what was read; nothing goes to a cluster from them.
        let make: Option<MakeReads> = (!cfg!(test)).then(|| {
            Rc::new(move |cluster: &ClusterId, pin: &ReadPin| {
                core_reads(core.clone(), cluster.clone(), pin.clone())
            }) as MakeReads
        });
        let Some(label) = self.sets.running.as_ref().map(|run| run.label.clone()) else {
            return;
        };
        let view = cx.new(|cx| ExternalSecretsSetView::new(label, make, cx));
        let focus = view.read(cx).focus_handle(cx);
        if let Some(run) = &mut self.sets.running {
            // In place of the dashboard, if it is open.
            run.dashboard = None;
            run.external_secrets = Some(view);
        }
        self.hold_set_usage(cx);
        window.focus(&focus, cx);
        release_unfocused_input(window, cx);
        self.nav.update(cx, |nav, cx| {
            nav.set_overview(false, cx);
            nav.set_external_secrets_open(true, cx)
        });
        self.refresh_set_external_secrets(cx);
        cx.notify();
    }

    /// Tells the open screen whether the main area shows it, so it reads only while it does.
    pub(in crate::ui) fn set_external_secrets_follow_main(&mut self, shown: bool, cx: &mut App) {
        if let Some(view) = self.set_external_secrets() {
            view.update(cx, |view, cx| view.set_shown(shown, cx));
        }
    }

    /// Why the object an `OpenObject` names cannot be opened from the open set: its cluster is
    /// not an admitted member that can be read, or is not on the server the row was drawn for, or
    /// does not serve the kind.
    pub(in crate::ui) fn check_set_object(&self, action: &OpenObject, cx: &App) -> Option<String> {
        let Some(cluster) = action.cluster.as_deref() else {
            return Some("a set's row names its cluster".to_owned());
        };
        if let Some(why) = self.check_set_member(cluster, action.server.as_deref(), cx) {
            return Some(why);
        }
        self.set_object_entry(cluster, &action.kind, cx)
            .is_none()
            .then(|| format!("{cluster} does not serve {}", action.kind))
    }

    /// Why a row of the set's screen, listed on `cluster` at `server`, can no longer be
    /// followed: the cluster left the set, cannot be used now, or moved to another server.
    pub(in crate::ui) fn check_set_member(
        &self,
        cluster: &str,
        server: Option<&str>,
        cx: &App,
    ) -> Option<String> {
        let Some(member) = self.sets.member(cluster) else {
            return Some(format!("{cluster} is not in this set"));
        };
        if let Some(why) = self.set_row_refusal(cluster, cx) {
            return Some(why);
        }
        (server != Some(member.server()))
            .then(|| format!("{cluster} is not on the server this row was listed on any more"))
    }

    pub(in crate::ui) fn set_object_entry(
        &self,
        cluster: &str,
        kind: &str,
        cx: &App,
    ) -> Option<flint_core::NavEntry> {
        let model = self.model.read(cx);
        let discovery = model.discovered(cluster)?.discovery.as_ref()?;
        discovery.nav_entry(kind).ok().cloned()
    }

    /// Shows and selects the object in the combined list of its kind.
    pub(in crate::ui) fn open_set_object(
        &mut self,
        action: &OpenObject,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.check_set_object(action, cx).is_some() {
            return;
        }
        let Some(cluster) = action.cluster.as_deref() else {
            return;
        };
        let Some(entry) = self.set_object_entry(cluster, &action.kind, cx) else {
            return;
        };
        let name = action.name.trim();
        let namespace = action
            .namespace
            .as_deref()
            .map(str::trim)
            .filter(|ns| entry.namespaced && !ns.is_empty());
        let key = namespace.map_or_else(|| name.to_owned(), |ns| format!("{ns}/{name}"));
        let mut objects = CombinedObjects::default();
        objects.extend(cluster, [], [key]);
        let shown_here = self.detail.as_ref().is_some_and(|detail| {
            let object = detail.read(cx).object();
            object.cluster == cluster
                && object.kind == entry.id
                && object.namespace.as_deref() == namespace
                && object.name == name
        });
        let again = action.clone();
        if !shown_here
            && self.asks_before_leaving(window, cx, move |ws, window, cx| {
                ws.open_object(&again, window, cx)
            })
        {
            return;
        }
        self.leave_home();
        let label = format!(
            "{} {name} on {}",
            entry.kind,
            self.cluster_names(cx).exact(cluster)
        );
        let (id, kind_label): (KindId, String) = (entry.id.clone(), entry.label.clone());
        self.navigated(cx);
        self.show_set_kind(id, kind_label, window, cx);
        if let Some(run) = &self.sets.running {
            run.list.update(cx, |list, cx| {
                list.show_objects(label, Arc::new(objects), cx);
                list.select_object(
                    ObjectIdentity {
                        cluster: cluster.to_owned(),
                        namespace: namespace.map(str::to_owned),
                        name: name.to_owned(),
                        uid: None,
                    },
                    window,
                    cx,
                );
            });
        }
    }
}

#[cfg(test)]
impl Workspace {
    /// The server the open set admitted `cluster` on.
    pub(in crate::ui) fn set_member_server_for_test(&self, cluster: &str) -> Option<String> {
        self.sets
            .member(cluster)
            .map(|member| member.server().to_owned())
    }

    pub(in crate::ui) fn refresh_set_external_secrets_for_test(&mut self, cx: &mut Context<Self>) {
        self.refresh_set_external_secrets(cx);
    }
}
