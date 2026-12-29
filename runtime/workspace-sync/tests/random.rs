//! Random changes on all sides, interrupted anywhere. In the end everything is the
//! same, and no version of a file is lost.

mod support;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use environment_protocol::{
    data::{folder::FolderAccess, fs::TreeContent},
    paths::ContentDigest,
};
use support::{
    Random,
    machine::{Disk, FakeMachine, Fault},
    trace,
    world::{Connection, Tree, Workspace, killed_after},
};
use vfs::{RevisionAuthor, RevisionKind};
use workspace_sync::{SyncFailure, Synced};

struct Machine {
    remote: FakeMachine,
    connection: Connection,
    /// Changes that the last sync could not make.
    refused: HashSet<String>,
}

/// What an agent does in its folder.
fn work(random: &mut Random, disk: &mut Disk) {
    let path = random.path();
    match random.below(12) {
        0..6 => {
            let content = random.content();
            disk.write(&path, &content);
        }
        6..8 => disk.remove(&path),
        8 => disk.make_directory(&path),
        9 => disk.set_executable(&path),
        10 => disk.write(&format!("{path}/node_modules/x"), b"generated"),
        _ => {
            // Move a file.
            let content = disk.read(&path).map(<[u8]>::to_vec);
            if let Some(content) = content {
                disk.remove(&path);
                let to = random.path();
                disk.write(&to, &content);
            }
        }
    }
}

/// What a person does in the workspace.
async fn edit(random: &mut Random, workspace: &Workspace) {
    let path = random.path();
    match random.below(10) {
        0..5 => {
            let content = random.content();
            workspace.write(&path, &content).await;
        }
        5..7 => workspace.remove(&path).await,
        7..9 => put_back(random, workspace).await,
        _ => {
            workspace
                .edit(vec![(&path, Some(vfs::TreeEntry::Directory))])
                .await;
        }
    }
}

/// One of the last states again, also that of a version that was kept.
async fn put_back(random: &mut Random, workspace: &Workspace) {
    let revisions = workspace.revisions().await;
    let back = 1 + random.below(4.min(revisions.len()));
    workspace.restore(&revisions[revisions.len() - back]).await;
}

async fn sync(random: &mut Random, workspace: &Workspace, machine: &mut Machine, disturb: bool) {
    let fault = match random.below(if disturb { 4 } else { 1 }) {
        1 => Some(Fault::Before(random.below(14))),
        2 => Some(Fault::After(random.below(14))),
        _ => None,
    };
    machine.remote.connect_again(fault);
    if disturb && random.one_in(3) {
        let mut hook_random = Random(random.below(usize::MAX) as u64);
        machine.remote.state().hook = Some(Box::new(move |disk| {
            if hook_random.one_in(4) {
                work(&mut hook_random, disk);
            }
        }));
    }
    let killed = disturb && random.one_in(4);
    let polls = if killed { random.below(80) } else { usize::MAX };
    let mut sync = workspace.sync();
    if random.one_in(5) {
        sync = sync.saving_all();
    }
    if random.one_in(4) {
        sync = sync.comparing_all();
    }
    let result = killed_after(polls, machine.connection.sync_with(sync, &machine.remote)).await;
    if let Some(Err(error)) = result {
        assert!(
            matches!(
                error.failure,
                SyncFailure::MachineUnreachable(_) | SyncFailure::Interrupted(_)
            ),
            "{error:?}"
        );
    }
    machine.remote.state().hook = None;
}

fn files(tree: &Tree) -> BTreeMap<&str, &TreeContent> {
    tree.iter()
        .filter(|(_, content)| matches!(content, TreeContent::File { .. }))
        .map(|(path, content)| (path.as_str(), content))
        .collect()
}

/// Sync until nothing moves any more, and look at everything.
async fn settle(workspace: &Workspace, machines: &mut [Machine]) {
    for round in 0.. {
        assert!(round < 12, "it does not come to rest");
        let mut quiet = true;
        for machine in machines.iter_mut() {
            machine.remote.connect_again(None);
            let before = workspace.head().await.revision;
            let outcome = machine
                .connection
                .sync_all(workspace, &machine.remote)
                .await
                .unwrap();
            assert!(outcome.unsaved.is_empty());
            // A file cannot take the place of a folder with entries that stay.
            machine.refused = outcome
                .refused
                .iter()
                .map(|refused| refused.path.clone())
                .collect();
            if trace() {
                println!(
                    "{outcome:#?}\n{:?}\ncommon {:?}\ntree {:?}\nworkspace {:?}",
                    machine.remote.log(),
                    machine.remote.common(),
                    machine.remote.tree(),
                    workspace.tree().await
                );
            }
            quiet &= !outcome.again
                && outcome.stats.applied_changes == 0
                && workspace.head().await.revision == before;
        }
        if quiet {
            break;
        }
    }
    let expected = workspace.tree().await;
    for machine in machines.iter() {
        let without_refused = |mut tree: Tree| {
            tree.retain(|path, _| !machine.refused.contains(path));
            tree
        };
        let expected = without_refused(expected.clone());
        let common = machine.remote.common();
        let synced = machine.connection.synced.as_ref().unwrap();
        assert_eq!(workspace.tree_at(&synced.snapshot_ref).await, common);
        assert_eq!(without_refused(common), expected, "common state");
        let mut actual = without_refused(machine.remote.tree());
        if machine.connection.target.access == FolderAccess::Read {
            // Its own files stay.
            actual.retain(|path, _| expected.contains_key(path));
        }
        assert_eq!(actual, expected, "folder");
    }
    nothing_is_lost(workspace, machines).await;
}

/// Everything is the same, and then only one side changes something: that is never a
/// conflict, whatever happened before.
async fn change_one_side(random: &mut Random, workspace: &Workspace, machine: &mut Machine) {
    if machine.connection.target.access == FolderAccess::Read || !machine.refused.is_empty() {
        return;
    }
    if random.one_in(2) {
        work(random, &mut machine.remote.state().disk);
    } else {
        edit(random, workspace).await;
    }
    let mut sync = workspace.sync().saving_all();
    if random.one_in(2) {
        sync = sync.comparing_all();
    }
    let kept = workspace.kept_versions().await.len();
    let outcome = machine.connection.sync_with(sync, &machine.remote).await;
    assert_eq!(outcome.unwrap().replaced, []);
    assert_eq!(workspace.kept_versions().await.len(), kept);
}

fn digest_at(tree: &Tree, path: &str) -> Option<ContentDigest> {
    match tree.get(path)? {
        TreeContent::File { digest, .. } => *digest,
        TreeContent::Directory {} => None,
    }
}

async fn nothing_is_lost(workspace: &Workspace, machines: &[Machine]) {
    let revisions = workspace.revisions().await;
    let mut versions = HashSet::new();
    let mut before = Tree::new();
    // What each machine made of a file with its last commit that changed it.
    let mut made: HashMap<(usize, String), Option<ContentDigest>> = HashMap::new();
    for revision in &revisions {
        let tree = workspace.tree_at(&revision.snapshot_ref).await;
        if trace() {
            println!(
                "{} {:?} {:?}: {tree:?}",
                revision.revision, revision.kind, revision.author
            );
        }
        for (path, content) in files(&tree) {
            let TreeContent::File {
                digest: Some(digest),
                ..
            } = content
            else {
                unreachable!()
            };
            versions.insert((path.to_owned(), *digest));
        }
        if revision.kind == RevisionKind::KeptVersion {
            continue;
        }
        // A machine only replaces what it has seen.
        if let RevisionAuthor::Environment { id } = &revision.author {
            let index: usize = id.parse().unwrap();
            let machine = &machines[index];
            assert_eq!(machine.connection.target.access, FolderAccess::Edit);
            let changed: BTreeSet<&String> = before
                .keys()
                .chain(tree.keys())
                .filter(|path| digest_at(&before, path) != digest_at(&tree, path))
                .collect();
            let state = machine.remote.state();
            let seen = &state.disk.seen;
            for path in changed {
                let made = made.insert((index, path.clone()), digest_at(&tree, path));
                let Some(replaced) = digest_at(&before, path) else {
                    continue;
                };
                let revision = revision.revision;
                let had = seen.get(&(path.clone(), Some(replaced)));
                let Some((_, last)) = had else {
                    panic!("revision {revision} replaced {path}, which machine {id} never had");
                };
                // Somebody has put this version back after the machine had changed
                // it. The machine can only change it again once it has it again.
                if let Some(made) = made
                    && made != Some(replaced)
                    && let Some((first, _)) = seen.get(&(path.clone(), made))
                {
                    assert!(
                        last > first,
                        "revision {revision} of machine {id} undoes that {path} was put back"
                    );
                }
            }
        }
        before = tree;
    }
    for machine in machines {
        if machine.connection.target.access == FolderAccess::Edit {
            for version in &machine.remote.state().destroyed {
                assert!(versions.contains(version), "{version:?} is lost");
            }
        }
    }
}

fn machine(index: usize, access: FolderAccess) -> Machine {
    Machine {
        remote: FakeMachine::default(),
        connection: Connection::new(&index.to_string(), access),
        refused: HashSet::new(),
    }
}

/// Says which seed failed.
struct Seed(u64);

impl Drop for Seed {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("failed with seed {}", self.0);
        }
    }
}

async fn several_machines(seed: u64) {
    let _seed = Seed(seed);
    let mut random = Random(seed);
    let workspace = Workspace::new().await;
    for _ in 0..random.below(5) {
        edit(&mut random, &workspace).await;
    }
    let mut machines: Vec<Machine> = (0..1 + random.below(3))
        .map(|index| {
            let read = random.one_in(4);
            machine(
                index,
                if read {
                    FolderAccess::Read
                } else {
                    FolderAccess::Edit
                },
            )
        })
        .collect();
    for machine in &machines {
        machine.connection.connect(&machine.remote).await;
    }
    for _ in 0..5 + random.below(25) {
        let index = random.below(machines.len());
        match random.below(21) {
            20 => sync_twice(&workspace, &mut machines[index]).await,
            0..5 => edit(&mut random, &workspace).await,
            5..11 => work(&mut random, &mut machines[index].remote.state().disk),
            11..17 => {
                let before = workspace.head().await.revision;
                sync(&mut random, &workspace, &mut machines[index], true).await;
                // Somebody sees what came and does not want it.
                if workspace.head().await.revision > before && random.one_in(3) {
                    let revisions = workspace.revisions().await;
                    workspace.restore(&revisions[before as usize]).await;
                }
            }
            17 => {
                // All at the same time.
                let syncs = machines.iter_mut().map(|machine| {
                    let mut random = Random(random.below(usize::MAX) as u64);
                    let workspace = &workspace;
                    async move { sync(&mut random, workspace, machine, true).await }
                });
                futures_util::future::join_all(syncs).await;
            }
            18 => machines[index].remote.lose_memory(),
            _ => machines[index].remote.replace_disk(),
        }
        if random.one_in(12) {
            settle(&workspace, &mut machines).await;
            for _ in 0..random.below(4) {
                let index = random.below(machines.len());
                change_one_side(&mut random, &workspace, &mut machines[index]).await;
                settle(&workspace, &mut machines).await;
            }
        }
    }
    settle(&workspace, &mut machines).await;
}

/// Two gateways that both believe that the machine is theirs.
async fn sync_twice(workspace: &Workspace, machine: &mut Machine) {
    machine.remote.connect_again(None);
    let connection = &mut machine.connection;
    let mut other = Connection {
        target: connection.target.clone(),
        synced: connection.synced.clone(),
        epoch: connection.epoch + 1,
    };
    let (first, second) = futures_util::join!(
        connection.sync(workspace, &machine.remote),
        other.sync(workspace, &machine.remote)
    );
    for result in [first, second] {
        if let Err(error) = result {
            assert_eq!(error.failure, SyncFailure::Superseded);
        }
    }
    connection.epoch = other.epoch;
    let state = |synced: &Option<Synced>| synced.as_ref().map(|synced| synced.state);
    if state(&other.synced) > state(&connection.synced) {
        connection.synced = other.synced;
    }
}

/// One machine and nobody else: then its folder is right, whatever happens to
/// the syncs.
async fn one_machine_alone(seed: u64) {
    let _seed = Seed(seed);
    let mut random = Random(seed);
    let workspace = Workspace::new().await;
    let mut machines = vec![machine(0, FolderAccess::Edit)];
    machines[0].connection.connect(&machines[0].remote).await;
    sync(&mut random, &workspace, &mut machines[0], false).await;
    for _ in 0..5 + random.below(15) {
        if random.one_in(2) {
            work(&mut random, &mut machines[0].remote.state().disk);
        } else {
            sync(&mut random, &workspace, &mut machines[0], true).await;
        }
        if trace() {
            println!(
                "{:?}\nsynced {:?}\ncommon {:?}\ntree {:?}\nworkspace {:?}\n",
                machines[0].remote.log(),
                machines[0].connection.synced,
                machines[0].remote.common(),
                machines[0].remote.tree(),
                workspace.tree().await
            );
        }
    }
    let expected = machines[0].remote.tree();
    settle(&workspace, &mut machines).await;
    assert_eq!(machines[0].remote.tree(), expected);
    assert!(workspace.kept_versions().await.is_empty());
    assert!(machines[0].remote.state().destroyed.is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn several_machines_become_the_same() {
    for seed in 0..600 {
        several_machines(seed).await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_machine_never_loses_against_itself() {
    for seed in 0..600 {
        one_machine_alone(seed).await;
    }
}

/// `SYNC_SEED` runs a single one again and prints what it does.
#[tokio::test(flavor = "current_thread")]
#[ignore = "takes a quarter of an hour"]
async fn many_random_runs() {
    let seeds = match std::env::var("SYNC_SEED") {
        Ok(seed) => {
            let seed = seed.parse().expect("SYNC_SEED is a number");
            seed..seed + 1
        }
        Err(_) => 1_000_000..1_060_000,
    };
    for seed in seeds {
        several_machines(seed).await;
        one_machine_alone(seed).await;
    }
}
