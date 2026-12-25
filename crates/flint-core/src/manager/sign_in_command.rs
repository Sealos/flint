//! Says while the selected cluster connects that its sign-in command is what it waits for, so a
//! slow command is not taken for a slow server. It only reports: nothing here starts, ends or
//! repeats a run.

use tokio::sync::watch;

use super::ClusterManager;
use crate::cluster;
use crate::connection::policy::ProgramRun;
use crate::handle::{ConnectionState, RunningSignIn};

/// Runs `attempt`, calling `tell` whenever the credential's program starts or ends meanwhile.
pub(super) async fn telling<T>(
    mut runs: watch::Receiver<ProgramRun>,
    attempt: impl Future<Output = T>,
    tell: impl Fn(bool),
) -> T {
    let mut attempt = Box::pin(attempt);
    let mut told = false;
    loop {
        tokio::select! {
            biased;
            result = &mut attempt => return result,
            Ok(()) = runs.changed() => {
                let running = *runs.borrow_and_update() == ProgramRun::Running;
                if running != told {
                    told = running;
                    tell(running);
                }
            }
        }
    }
}

impl ClusterManager {
    /// Notes whether the sign-in command of `id`'s attempt `attempt` runs now.
    pub(super) fn sign_in_command_changed(&mut self, id: &str, attempt: u64, running: bool) {
        if let Some(slot) = self.cluster_mut(id)
            && slot.attempt == attempt
        {
            slot.sign_in_command = running.then_some(attempt);
        }
    }

    /// The sign-in command `id`'s attempt waits for, if it waits for one.
    pub(super) fn running_sign_in(&self, id: &str) -> Option<RunningSignIn> {
        let slot = self.cluster(id)?;
        let running = slot.sign_in_command == Some(slot.attempt)
            && matches!(slot.state, ConnectionState::Connecting);
        running.then(|| RunningSignIn {
            program: cluster::Target::of(&self.kubeconfig.merged, id).exec_command,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use crate::auth_plugin::tests::FakePlugin;
    use crate::handle::{Command, CoreConfig, CoreHandle, Event, RunningSignIn};

    // covers UP-03, UP-04: while a sign-in command hangs, the progress names it, by its program's
    // file name alone; once the attempt is over it is not named any more.
    #[tokio::test]
    async fn a_hanging_sign_in_command_is_named_while_it_runs() {
        let plugin = FakePlugin::hanging();
        let dir = tempfile::tempdir().unwrap();
        let kubeconfig = dir.path().join("kubeconfig");
        let yaml = format!(
            "apiVersion: v1\nkind: Config\nclusters:\n- name: c\n  cluster:\n    server: \
             https://127.0.0.1:1\nusers:\n- name: u\n  user:\n{}      args: [\"--secret-arg\"]\n\
             contexts:\n- name: ctx\n  context:\n    cluster: c\n    user: u\n",
            plugin.user_yaml()
        );
        std::fs::write(&kubeconfig, yaml).unwrap();
        let core = CoreHandle::start(CoreConfig {
            config_dir: dir.path().join("config"),
            settings: Default::default(),
            settings_error: None,
            kubeconfig_base: vec![kubeconfig],
            home: None,
            watch_files: false,
            watch_timing: Default::default(),
        })
        .unwrap();
        let events = core.events();
        let mut generation = 0;
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                if let Event::ClustersChanged(snapshot) = events.recv().await.unwrap()
                    && let Some(cluster) = snapshot.clusters.first()
                {
                    generation = cluster.generation;
                    break;
                }
            }
        })
        .await
        .expect("the kubeconfig loads");
        core.send(Command::Activate("ctx".into()));
        let next = async |wanted: fn(Option<&RunningSignIn>) -> bool| {
            tokio::time::timeout(Duration::from_secs(20), async {
                loop {
                    if let Event::ConnectionProgress(progress) = events.recv().await.unwrap() {
                        let sign_in = progress.and_then(|progress| progress.sign_in);
                        if wanted(sign_in.as_ref()) {
                            return sign_in;
                        }
                    }
                }
            })
            .await
            .expect("the progress says so")
        };

        let named = next(|sign_in| sign_in.is_some()).await.unwrap();
        assert_eq!(named.program.as_deref(), Some("plugin"));

        core.send(Command::CancelConnection {
            cluster: "ctx".into(),
            generation,
        });
        next(|sign_in| sign_in.is_none()).await;
    }
}
