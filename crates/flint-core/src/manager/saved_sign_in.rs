//! Background sign-in consent saved with a cluster's keep-watching entry (#1016, ADR-0012).
//!
//! A consent given for the saved choice is written with the entry once held, as a
//! [`SavedSignIn`]: the same binding the consent in memory has, a seal over the context's whole
//! definition and the program's path and SHA-256. At launch each saved one is read back once,
//! off the manager's loop, and held only if it still seals the definition the files give and the
//! program is the same file with the same contents. A saved consent that no held one stands for
//! (it could not be read back, its toggle or keep watching was turned off, a change voided it)
//! is removed from the settings, so undoing a change brings nothing back. Quitting removes
//! nothing of its own: it ends the consents in memory, not the choice, but an Off sent before it
//! is still written.
//!
//! A choice for the session (#962) is never written, and neither is the consent given for it.

use std::sync::Arc;
use std::time::{Duration, Instant};

use super::super::{ClusterManager, Internal};
use super::SignIn;
use crate::ClusterId;
use crate::keep_watching::{PluginConsent, SavedSignIn};
use crate::kubeconfig::LoadedKubeconfig;
use crate::settings::WatchedSignIn;

/// How long a saved consent whose removal failed waits before it is tried again.
const CLEAR_RETRY: Duration = Duration::from_secs(30);

impl ClusterManager {
    /// Writes the consents held for the saved choice, starts reading back saved ones not tried
    /// yet, and removes saved ones no held consent stands for. While quitting it only removes
    /// those whose grant was ended on purpose, so a quit never undoes an Off sent before it. Does
    /// nothing while the settings can't be read: what they hold is then unknown.
    pub(in crate::manager) async fn sync_saved_sign_ins(&mut self) {
        if self.settings_error.is_some() {
            return;
        }
        let quitting = self.keep.grants.quitting();
        if !quitting {
            self.save_held_sign_ins().await;
            self.restore_saved_sign_ins();
        }
        self.clear_unheld_sign_ins(quitting).await;
    }

    /// Writes each consent held for the saved choice with its entry, if that entry is still on
    /// the route it was given on. One whose program changed since it was given ends instead.
    async fn save_held_sign_ins(&mut self) {
        let ids: Vec<ClusterId> = self.keep.unsaved.drain().collect();
        for id in ids {
            let Some(server) = self
                .settings
                .watched_cluster(&id)
                .map(|entry| entry.server.clone())
            else {
                continue;
            };
            let Some(consent) = self.consent_on(&id, &server).cloned() else {
                continue;
            };
            let read = Arc::clone(&consent);
            let Ok(Some(saved)) = tokio::task::spawn_blocking(move || read.saved()).await else {
                continue;
            };
            let (name, route, change) = (
                id.clone(),
                server.clone(),
                WatchedSignIn::Save(saved.clone()),
            );
            let written = self
                .try_write_settings("background sign-in", move |dir| {
                    crate::settings::set_watched_sign_in(dir, &name, &route, change)
                })
                .await
                .is_ok();
            let still_held = self
                .keep
                .consents
                .get(&id)
                .is_some_and(|held| Arc::ptr_eq(held, &consent));
            let in_file = self.settings.watched_cluster(&id).is_some_and(|entry| {
                entry.server == server && entry.sign_in.as_ref() == Some(&saved)
            });
            if written && still_held && in_file {
                self.keep.saved.insert(id, saved);
            }
        }
    }

    /// Starts reading back, once per run, each saved consent of an entry under the cap once the
    /// kubeconfig files are read. One that can't be checked then (its context missing, paused
    /// behind an unreadable file, on another route, not kept watching) is tried and fails, so it
    /// is removed. One past the cap waits for a slot: nothing runs for it meanwhile.
    fn restore_saved_sign_ins(&mut self) {
        // Without a `PATH` none could be checked, and each would be removed.
        if !self.definitions_settled() || crate::env_path::pending() {
            return;
        }
        let saved: Vec<(ClusterId, String, SavedSignIn)> = self
            .settings
            .watched_clusters
            .iter()
            .filter(|entry| self.settings.watched_cluster(&entry.context) == Some(*entry))
            .filter_map(|entry| {
                let sign_in = entry.sign_in.clone()?;
                Some((entry.context.clone(), entry.server.clone(), sign_in))
            })
            .collect();
        for (id, server, sign_in) in saved {
            if self.keep.restore_tried.contains(&id) || self.waits_for_definition(&id) {
                continue;
            }
            self.keep.restore_tried.insert(id.clone());
            if !self.restorable(&id, &server) {
                continue;
            }
            let definition = self.sign_in(&id);
            let revocations = self.keep.grants.revocations(&id);
            let load = Arc::clone(&self.kubeconfig);
            let generation = self.cluster(&id).map(|slot| slot.generation);
            let internal = self.internal_tx.clone();
            self.keep.restoring.insert(id.clone());
            let record = sign_in.clone();
            tokio::spawn(async move {
                let consent = tokio::task::spawn_blocking(move || match &*definition {
                    SignIn::Plugin(definition) => PluginConsent::restore(definition, &record),
                    _ => None,
                })
                .await
                .ok()
                .flatten();
                let _ = internal.send(Internal::SignInRestored {
                    cluster: id,
                    sign_in,
                    consent,
                    revocations,
                    load,
                    generation,
                });
            });
        }
    }

    /// Whether `id`'s definition is still being read for certain: a file defining it may still
    /// change what it is. A context missing once the files are read, or one paused behind an
    /// unreadable file, is not waited for: its saved consent can't be checked, and fails.
    fn waits_for_definition(&self, id: &str) -> bool {
        self.cluster(id).is_some() && self.unsettled(id) && !self.paused(id)
    }

    /// Whether a saved consent of `id`, given on `server`, may be read back: `id` is kept
    /// watching on that route and confirmed there, and nothing voided or replaced its consent.
    fn restorable(&self, id: &str, server: &str) -> bool {
        let Some(slot) = self.cluster(id) else {
            return false;
        };
        let shown = slot.info.server.as_deref();
        !self.paused(id)
            && !self.unsettled(id)
            && self.contexts.shown(id, shown).confirmed
            && slot.info.grant_server().as_deref() == Some(server)
            && self.kept_route(id) == Some(server)
            && !self.keep.voided.contains(id)
            && !self.keep.consents.contains_key(id)
    }

    /// A saved consent was read back ([`Self::restore_saved_sign_ins`]): holds it if it is still
    /// the one saved, the context's definition is still the one it was checked against, no
    /// consent was given or voided meanwhile, and its grant was not ended since. Anything else
    /// holds nothing, and the next pass removes it: a definition that changed while it was read,
    /// even back again, asks once more. A load of the files that changed nothing of the context
    /// keeps its slot, whose generation any change replaces, so a read that only repeats the
    /// last one (the watcher's first read at launch, say) holds it.
    pub(in crate::manager) fn sign_in_restored(
        &mut self,
        id: ClusterId,
        sign_in: SavedSignIn,
        consent: Option<PluginConsent>,
        (revocations, load, generation): (u64, Arc<LoadedKubeconfig>, Option<u64>),
    ) {
        self.keep.restoring.remove(&id);
        let Some(consent) = consent else {
            tracing::debug!("a saved background sign-in consent no longer holds");
            return;
        };
        let unchanged = Arc::ptr_eq(&load, &self.kubeconfig)
            || generation
                .is_some_and(|at| self.cluster(&id).map(|slot| slot.generation) == Some(at));
        if !unchanged || self.keep.grants.quitting() {
            return;
        }
        let Some(entry) = self.settings.watched_cluster(&id) else {
            return;
        };
        if entry.sign_in.as_ref() != Some(&sign_in)
            || self.keep.consents.contains_key(&id)
            || self.keep.voided.contains(&id)
        {
            return;
        }
        let server = entry.server.clone();
        if self.hold_consent(&id, &server, consent, revocations) {
            self.keep.saved.insert(id, sign_in);
        }
    }

    /// Removes from the settings each saved consent of an entry under the cap that no held
    /// consent stands for; while `quitting`, only those whose grant was ended on purpose. A
    /// removal that fails is tried again after [`CLEAR_RETRY`].
    async fn clear_unheld_sign_ins(&mut self, quitting: bool) {
        let now = Instant::now();
        let unheld: Vec<(ClusterId, String, SavedSignIn)> = self
            .settings
            .watched_clusters
            .iter()
            .filter(|entry| self.settings.watched_cluster(&entry.context) == Some(*entry))
            .filter_map(|entry| Some((entry, entry.sign_in.as_ref()?)))
            .filter(|(entry, sign_in)| {
                let id = &entry.context;
                let unheld = if quitting {
                    self.ended_on_purpose(id)
                } else {
                    !self.keep.unsaved.contains(id) && !self.stands_for(id, &entry.server, sign_in)
                };
                self.keep.restore_tried.contains(id)
                    && !self.keep.restoring.contains(id)
                    && unheld
                    && self
                        .keep
                        .clear_retry
                        .get(&(id.clone(), (*sign_in).clone()))
                        .is_none_or(|at| now >= *at)
            })
            .map(|(entry, sign_in)| (entry.context.clone(), entry.server.clone(), sign_in.clone()))
            .collect();
        for (id, server, sign_in) in unheld {
            self.keep.saved.remove(&id);
            let (name, change) = (id.clone(), WatchedSignIn::Remove(sign_in.clone()));
            let removed = self
                .try_write_settings("background sign-in", move |dir| {
                    crate::settings::set_watched_sign_in(dir, &name, &server, change)
                })
                .await
                .is_ok();
            let key = (id, sign_in);
            if removed {
                self.keep.clear_retry.remove(&key);
            } else {
                self.keep.clear_retry.insert(key, now + CLEAR_RETRY);
            }
        }
    }

    /// Whether `id`'s consent ended for a reason of its own: none was ever held this run, its
    /// grant was ended since it was held, or a change voided it. Quitting ends every consent in
    /// memory for none of these.
    fn ended_on_purpose(&self, id: &str) -> bool {
        self.keep.held_revocations.get(id).copied() != Some(self.keep.grants.revocations(id))
            || self.keep.voided.contains(id)
    }

    /// Whether `id`'s held consent, given on `server` and still in force, is the one `sign_in`
    /// saved.
    fn stands_for(&self, id: &str, server: &str, sign_in: &SavedSignIn) -> bool {
        self.keep.saved.get(id) == Some(sign_in)
            && self
                .consent_on(id, server)
                .is_some_and(|consent| !consent.is_void())
    }
}

#[cfg(test)]
#[path = "saved_sign_in_tests.rs"]
mod tests;
