//! UP-06: thousands of random sequences of edits, clicks and losses, each step checked against a
//! small model of what the person agreed to. No program runs and nothing is contacted: every
//! attempt is noted where it starts, and ends as the sequence says.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use super::{ClusterManager, Internal};
use crate::cluster::{self, SafeErrorText, ServerVersion, context_fingerprint};
use crate::connection::policy::CredentialAccess;
use crate::credential::CredentialSource;
use crate::handle::{Command, ConnectionState, CoreConfig};
use crate::kubeconfig::{FileRead, load};
use crate::protection::{ClusterClients, SessionUnlocks};
use crate::settings::Settings;
use crate::watch::HubRegistry;

const SEQUENCES: u64 = 3000;
/// Threads that share them.
const BATCHES: u64 = 4;
const STEPS: usize = 30;
const IDS: [&str; 3] = ["a", "b", "c"];
const BROKEN: &str = "clusters: [oops";

/// The user entries a cluster can have. The first [`TOKENS`] run no program.
const TOKENS: usize = 2;
const USERS: [&str; 6] = [
    "{token: one}",
    "{token: two}",
    "{exec: {apiVersion: client.authentication.k8s.io/v1, interactiveMode: Never, command: \
     /nonexistent/one}}",
    "{exec: {apiVersion: client.authentication.k8s.io/v1, interactiveMode: Never, command: \
     /nonexistent/one, args: [more]}}",
    "{exec: {apiVersion: client.authentication.k8s.io/v1, interactiveMode: Never, command: \
     /nonexistent/one, env: [{name: MORE, value: x}]}}",
    "{exec: {apiVersion: client.authentication.k8s.io/v1, interactiveMode: Never, command: \
     /nonexistent/two}}",
];

/// The user entry each cluster of a file has, if the file defines it.
type File = [Option<usize>; IDS.len()];

fn yaml(file: &File) -> String {
    let (mut clusters, mut users, mut contexts) = (String::new(), String::new(), String::new());
    for (id, user) in IDS.iter().zip(file) {
        let Some(user) = user else { continue };
        clusters += &format!("- {{name: {id}, cluster: {{server: 'http://127.0.0.1:1'}}}}\n");
        users += &format!("- {{name: {id}, user: {}}}\n", USERS[*user]);
        contexts += &format!("- {{name: {id}, context: {{cluster: {id}, user: {id}}}}}\n");
    }
    let list = |name: &str, items: &str| match items {
        "" => format!("{name}: []\n"),
        items => format!("{name}:\n{items}"),
    };
    format!(
        "apiVersion: v1\nkind: Config\n{}{}{}",
        list("clusters", &clusters),
        list("users", &users),
        list("contexts", &contexts)
    )
}

/// `SplitMix64`: enough to pick steps with.
struct Random(u64);

impl Random {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        ((z ^ (z >> 31)) % n as u64) as usize
    }
}

/// What the model knows of one cluster.
#[derive(Default)]
struct Known {
    /// The definition shown last.
    shown: Option<u64>,
    /// The definition the person answered for, or that was there from the start.
    agreed: Option<u64>,
    /// The definition its connection is up on.
    up: Option<u64>,
    /// The definition it was connected on when that was replaced, until the next answer.
    ran: Option<u64>,
    /// Its latest attempt.
    attempt: u64,
    /// What it asked about since the last answer, to tell the failures apart.
    asked: &'static str,
}

struct Sequence {
    folder: PathBuf,
    /// `0.yaml`, which wins, and `1.yaml`.
    files: [File; 2],
    broken: [bool; 2],
    manager: ClusterManager,
    /// The program each definition runs, if it runs one.
    programs: HashMap<u64, bool>,
    clients: (ClusterClients, crate::credential::WriteCredential),
    known: [Known; IDS.len()],
    /// A click made earlier: on which cluster, and the state it showed then.
    old_click: Option<(usize, Command, ConnectionState)>,
    trace: Vec<String>,
}

/// What a step did, as far as the model has to know.
enum Step {
    Other,
    /// The person chose this cluster, on the definition it shows.
    Answered(usize),
}

impl Sequence {
    fn load(&mut self) {
        for ((name, file), broken) in ["0.yaml", "1.yaml"]
            .iter()
            .zip(&self.files)
            .zip(self.broken)
        {
            let path = self.folder.join(name);
            let text = if broken {
                BROKEN.to_owned()
            } else {
                yaml(file)
            };
            std::fs::write(path, text).unwrap();
        }
        let read = FileRead::of(std::slice::from_ref(&self.folder), load);
        self.manager.apply_files(read);
    }

    fn listed(&self, at: usize) -> bool {
        self.manager.cluster(IDS[at]).is_some()
    }

    fn readable(&self, at: usize) -> bool {
        self.listed(at) && !self.manager.paused(IDS[at])
    }

    fn selected(&self) -> Option<usize> {
        let active = self.manager.active.as_deref()?;
        IDS.iter().position(|id| *id == active)
    }

    fn click_on(&self, at: usize) -> Option<Command> {
        let slot = self.manager.cluster(IDS[at])?;
        Some(Command::ActivateShown {
            cluster: IDS[at].to_owned(),
            generation: slot.generation,
            fingerprint: slot.fingerprint,
        })
    }

    async fn step(&mut self, random: &mut Random) -> Step {
        let at = random.below(IDS.len());
        let id = IDS[at].to_owned();
        match random.below(25) {
            0..=3 => {
                let user = random.below(USERS.len());
                self.trace.push(format!("edit {id} to {user}"));
                self.files[1][at] = Some(user);
                self.load();
            }
            4 => {
                self.trace.push(format!("remove {id}"));
                self.files[1][at] = None;
                self.load();
            }
            5 => {
                let user = random.below(USERS.len());
                self.trace.push(format!("take {id} over with {user}"));
                self.files[0][at] = Some(user);
                self.load();
            }
            6 => {
                self.trace.push(format!("undo the take-over of {id}"));
                self.files[0][at] = None;
                self.load();
            }
            7 => {
                let file = random.below(2);
                self.trace.push(format!("break {file}.yaml"));
                self.broken[file] = true;
                self.load();
            }
            8..=9 => {
                self.trace.push("repair".to_owned());
                self.broken = [false; 2];
                self.load();
            }
            10..=12 => {
                self.trace.push(format!("select {id}"));
                let answers = self.selected() != Some(at) && self.readable(at);
                self.manager.handle_command(Command::Activate(id)).await;
                if answers {
                    return Step::Answered(at);
                }
            }
            13 => {
                if let Some(at) = self.selected()
                    && let Some(click) = self.click_on(at)
                {
                    self.trace.push(format!("connect {} as shown", IDS[at]));
                    let answers = self.readable(at);
                    self.manager.handle_command(click).await;
                    if answers {
                        return Step::Answered(at);
                    }
                }
            }
            14 => {
                if let Some(at) = self.selected()
                    && let Some(click) = self.click_on(at)
                {
                    self.trace.push(format!("look at {}", IDS[at]));
                    let state = self.manager.cluster(IDS[at]).unwrap().state.clone();
                    self.old_click = Some((at, click, state));
                }
            }
            15 => {
                if let Some((at, click, state)) = self.old_click.take() {
                    self.trace.push("connect as shown before".to_owned());
                    let shown = self.manager.cluster(IDS[at]).map(|slot| &slot.state);
                    // Made on the same slot and definition, it is an answer: to what is still
                    // shown, or by selecting the cluster from another one. One made while the
                    // file couldn't be read is none.
                    let answers = self.readable(at)
                        && state != ConnectionState::AwaitingConfirmation
                        && (self.selected() != Some(at) || shown == Some(&state))
                        && self.click_on(at).is_some_and(|now| same(&now, &click));
                    self.manager.handle_command(click).await;
                    if answers {
                        return Step::Answered(at);
                    }
                }
            }
            16 => {
                if let Some(slot) = self.manager.cluster(&id) {
                    self.trace.push(format!("open an alert of {id}"));
                    let pin = slot
                        .summary(&self.manager.contexts, false, false)
                        .read_pin();
                    let generation = slot.generation;
                    let asked = self.manager.disconnects.count.of(&id);
                    let _ = self.manager.activate_pinned(id, &pin, generation, asked);
                }
            }
            17 => {
                if self.listed(at) {
                    self.trace.push(format!("disconnect {id}"));
                    self.manager.disconnect_cluster(id).await;
                    self.known[at].up = None;
                }
            }
            18 => {
                let ids = match random.below(3) {
                    0 => Vec::new(),
                    _ => IDS[..2].iter().map(|id| (*id).to_owned()).collect(),
                };
                self.trace.push(format!("open the set {ids:?}"));
                self.manager.set_running_set(ids);
            }
            19..=20 => {
                self.trace.push("the members' turn".to_owned());
                let later = Instant::now() + Duration::from_secs(3600);
                self.manager.tick_members(later);
                self.manager.pump_members(later);
            }
            21 => {
                if self.listed(at) {
                    self.trace.push(format!("a log tab of {id} reads"));
                    let pin = self.manager.session_pin(&id);
                    let _ = self.manager.log_client(&id, &pin);
                }
            }
            _ => {
                let nth = random.below(IDS.len());
                self.finish_an_attempt(nth, random.below(3) > 0).await;
            }
        }
        Step::Other
    }

    /// Whether the program of `slot`'s attempt or connection may start now. No consent and no
    /// Sign in click is part of a sequence, so only the person's choice allows that.
    fn may_run(&self, slot: &super::Cluster) -> bool {
        slot.fingerprint
            .is_some_and(|definition| self.programs[&definition])
            && slot.access.grant(CredentialSource::Plugin).allowed()
    }

    /// Ends one of the attempts under way. One whose program may not run is refused, as it would
    /// be for real.
    async fn finish_an_attempt(&mut self, nth: usize, connects: bool) {
        let connecting = |slot: &&super::Cluster| slot.state == ConnectionState::Connecting;
        let under_way: Vec<_> = self.manager.clusters.iter().filter(connecting).collect();
        if under_way.is_empty() {
            return;
        }
        let slot = under_way[nth % under_way.len()];
        let (cluster, attempt) = (slot.info.name.clone(), slot.attempt);
        let refused = slot.fingerprint.is_some_and(|d| self.programs[&d]) && !self.may_run(slot);
        let connects = connects && !refused;
        self.trace.push(format!("{cluster} connects: {connects}"));
        if refused {
            let cluster = cluster.clone();
            let message = Internal::AttemptRejected { cluster, attempt };
            self.manager.handle_internal(message).await;
        }
        let result = if connects {
            let (clients, credential) = self.clients.clone();
            let version = ServerVersion {
                git_version: "v1.34.0".into(),
                platform: "linux/arm64".into(),
            };
            let connection = cluster::GatedConnection {
                clients,
                credential,
            };
            Ok((connection, version))
        } else {
            Err(SafeErrorText::reduced("refused"))
        };
        let message = Internal::Connected {
            cluster: cluster.clone(),
            attempt,
            result,
        };
        self.manager.handle_internal(message).await;
        let slot = self.manager.cluster(&cluster).unwrap();
        if matches!(slot.state, ConnectionState::Connected(_)) {
            let at = IDS.iter().position(|id| *id == cluster).unwrap();
            self.known[at].up = slot.fingerprint;
        }
    }

    /// What is wrong after `step`, if something is.
    fn check(&mut self, step: Step) -> Result<(), String> {
        let selected = self.selected();
        let may_run = IDS.map(|id| (self.manager.cluster(id)).is_some_and(|s| self.may_run(s)));
        for at in 0..IDS.len() {
            let readable = self.readable(at);
            let slot = self.manager.cluster(IDS[at]);
            let shown = slot.and_then(|slot| slot.fingerprint);
            let known = &mut self.known[at];
            if shown != known.shown {
                if known.up.is_some() {
                    known.ran = known.up.take();
                }
                known.shown = shown;
            }
            if matches!(step, Step::Answered(answered) if answered == at) {
                known.agreed = shown;
                known.ran = None;
                known.asked = "";
            }
            // Another definition is what the files give for certain: an answer covers one only.
            if readable && known.agreed != shown {
                known.agreed = None;
            }
            let Some(slot) = slot else { continue };
            let runs = shown.is_some_and(|definition| self.programs[&definition]);
            if slot.state == ConnectionState::Connecting {
                let started = slot.attempt != known.attempt;
                if started {
                    known.attempt = slot.attempt;
                    known.up = None;
                }
                // Asked of an attempt that goes on too: its role changes with the selection.
                if may_run[at] && known.agreed != shown && known.ran != shown {
                    let how = if started { "runs" } else { "goes on to run" };
                    return Err(format!("a program {how} unanswered{}", known.asked));
                }
            }
            let up = matches!(
                slot.state,
                ConnectionState::Connecting | ConnectionState::Connected(_)
            );
            if matches!(step, Step::Answered(answered) if answered == at) && !up {
                return Err(format!("an answer connects nothing: {:?}", slot.state));
            }
            if selected != Some(at) {
                continue;
            }
            let asks = match &slot.state {
                ConnectionState::Failed(why) if why.waits_for_connect() => Some(why.command()),
                _ => None,
            };
            if let ConnectionState::Failed(why) = &slot.state
                && asks.is_some()
            {
                known.asked = match why.as_str().contains(".yaml") {
                    true => " though it asked about a take-over",
                    false => " though it asked about an edit",
                };
            }
            if asks.is_some() && !readable {
                return Err("it asks about a file that can't be read".to_owned());
            }
            if asks.is_some_and(|command| command.is_some() != runs) {
                return Err(format!("it asks about another command: {:?}", slot.state));
            }
            let idle = matches!(
                slot.state,
                ConnectionState::Disconnected | ConnectionState::AwaitingConfirmation
            );
            if idle && readable {
                return Err(format!("it neither connects nor asks: {:?}", slot.state));
            }
        }
        Ok(())
    }
}

fn same(a: &Command, b: &Command) -> bool {
    match (a, b) {
        (
            Command::ActivateShown {
                cluster: a,
                generation,
                fingerprint,
            },
            Command::ActivateShown {
                cluster: b,
                generation: other_generation,
                fingerprint: other_fingerprint,
            },
        ) => (a, generation, fingerprint) == (b, other_generation, other_fingerprint),
        _ => false,
    }
}

/// Names the sequence a panic inside the manager came from.
struct Running(u64);

impl Drop for Running {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("in the sequence of seed {}", self.0);
        }
    }
}

/// The shortest failing sequence of each kind, by its last step and what is wrong: its length, its
/// seed and its steps.
type Failures = BTreeMap<String, (usize, u64, Vec<String>)>;

#[test]
fn random_sequences_run_no_program_unasked_and_leave_nobody_stuck() {
    let batches: Vec<Failures> = std::thread::scope(|scope| {
        let runs: Vec<_> = (0..BATCHES)
            .map(|batch| {
                scope.spawn(move || {
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .unwrap();
                    runtime.block_on(run(batch))
                })
            })
            .collect();
        runs.into_iter().map(|run| run.join().unwrap()).collect()
    });
    let mut failures = Failures::new();
    for (kind, found) in batches.into_iter().flatten() {
        if failures
            .get(&kind)
            .is_none_or(|(least, ..)| found.0 < *least)
        {
            failures.insert(kind, found);
        }
    }
    let told: Vec<String> = failures
        .iter()
        .map(|(kind, (_, seed, trace))| format!("seed {seed}: {kind}\n  {}", trace.join("\n  ")))
        .collect();
    assert!(told.is_empty(), "{}", told.join("\n"));
}

/// Runs every [`BATCHES`]th sequence, from `batch` on.
async fn run(batch: u64) -> Failures {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("clusters");
    std::fs::create_dir(&folder).unwrap();
    let mut programs = HashMap::new();
    let scratch = dir.path().join("scratch");
    for user in 0..USERS.len() {
        std::fs::write(&scratch, yaml(&[Some(user); IDS.len()])).unwrap();
        let loaded = load(std::slice::from_ref(&scratch));
        for id in IDS {
            let definition = context_fingerprint(&loaded.merged, id).unwrap();
            programs.insert(definition, user >= TOKENS);
        }
    }
    std::fs::write(&scratch, yaml(&[Some(0); IDS.len()])).unwrap();
    let merged = load(std::slice::from_ref(&scratch)).merged;
    let access = CredentialAccess::always();
    let built = cluster::connect_gated_with_policy(&merged, "a", &access).await;
    let Ok(connection) = built else {
        panic!("building a client contacts nothing");
    };

    let mut failures = Failures::new();
    for seed in (batch..SEQUENCES).step_by(BATCHES as usize) {
        let _running = Running(seed);
        let mut random = Random(seed);
        let (events, _rx) = crate::events::channel();
        let config = CoreConfig {
            config_dir: dir.path().join("flint"),
            settings: Settings::default(),
            settings_error: None,
            kubeconfig_base: Vec::new(),
            home: None,
            watch_files: false,
            watch_timing: Default::default(),
        };
        let mut manager = ClusterManager::new(
            config,
            events,
            HubRegistry::default(),
            SessionUnlocks::default(),
        );
        manager.kubeconfig_paths = vec![folder.clone()];
        let first = [0; IDS.len()].map(|_| Some(random.below(USERS.len())));
        let mut sequence = Sequence {
            folder: folder.clone(),
            files: [[None; IDS.len()], first],
            broken: [false; 2],
            manager,
            programs: programs.clone(),
            clients: (connection.clients.clone(), connection.credential.clone()),
            known: Default::default(),
            old_click: None,
            trace: vec![format!("start with {first:?}")],
        };
        sequence.load();
        for (id, known) in IDS.iter().zip(&mut sequence.known) {
            known.shown = sequence.manager.cluster(id).unwrap().fingerprint;
            known.agreed = known.shown;
        }
        // What the last sequence started and dropped goes.
        tokio::task::yield_now().await;
        for _ in 0..STEPS {
            let step = sequence.step(&mut random).await;
            sequence.manager.sync_selected_retry();
            if let Err(why) = sequence.check(step) {
                let steps = sequence.trace.len();
                let last = sequence.trace[steps - 1].split(' ').next().unwrap();
                let kind = format!("{why}, after {last}");
                let shortest = failures.get(&kind).is_none_or(|(least, ..)| steps < *least);
                if shortest {
                    failures.insert(kind, (steps, seed, sequence.trace));
                }
                break;
            }
        }
    }
    failures
}
