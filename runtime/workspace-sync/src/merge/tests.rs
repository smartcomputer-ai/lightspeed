use std::collections::BTreeSet;

use environment_protocol::paths::ContentDigest;

use super::*;

type Tree = BTreeMap<String, Entry>;

fn file(content: u8) -> Entry {
    Entry::File(File {
        digest: ContentDigest::from_sha256([content; 32]),
        size_bytes: u64::from(content),
        executable: false,
    })
}

fn executable(content: u8) -> Entry {
    let Entry::File(file) = file(content) else {
        unreachable!()
    };
    Entry::File(File {
        executable: true,
        ..file
    })
}

const DIR: Entry = Entry::Directory;

/// A tree with the folders that its paths need.
fn tree<const N: usize>(entries: [(&str, Entry); N]) -> Tree {
    let mut tree = Tree::new();
    for (path, entry) in entries {
        for parent in parents(path) {
            tree.insert(parent.to_owned(), DIR);
        }
        tree.insert(path.to_owned(), entry);
    }
    tree
}

fn differences(common: &Tree, workspace: &Tree, machine: &Tree) -> Differences {
    let paths: BTreeSet<&String> = common
        .keys()
        .chain(workspace.keys())
        .chain(machine.keys())
        .collect();
    paths
        .into_iter()
        .map(|path| {
            let sides = Sides {
                common: common.get(path).copied(),
                workspace: workspace.get(path).copied(),
                machine: machine.get(path).copied(),
            };
            (path.clone(), sides)
        })
        .filter(|(_, sides)| !sides.all_equal())
        .collect()
}

struct Result {
    workspace: Tree,
    machine: Tree,
    kept: Tree,
    lost: Vec<Lost>,
}

fn overlay<'a>(base: &Tree, changes: impl Iterator<Item = (&'a str, Option<Entry>)>) -> Tree {
    let mut tree = base.clone();
    for (path, entry) in changes {
        match entry {
            Some(entry) => tree.insert(path.to_owned(), entry),
            None => tree.remove(path),
        };
    }
    for path in tree.keys() {
        for parent in parents(path) {
            assert_eq!(tree.get(parent), Some(&DIR), "{parent} above {path}");
        }
    }
    tree
}

fn run(common: &Tree, workspace: &Tree, machine: &Tree, rule: Rule) -> Result {
    let differences = differences(common, workspace, machine);
    let merged = merge(&differences, rule);
    assert_eq!(merged.decisions.len(), differences.len());
    let decisions = || merged.decisions.iter();
    Result {
        workspace: overlay(
            workspace,
            decisions().map(|(path, decision)| (path.as_str(), decision.workspace)),
        ),
        machine: overlay(
            machine,
            decisions().map(|(path, decision)| (path.as_str(), decision.machine)),
        ),
        kept: overlay(workspace, machine_version(&differences, rule)),
        lost: merged.lost,
    }
}

fn lost(path: &str, version: Option<Entry>, workspace: WorkspaceChange) -> Lost {
    Lost {
        path: path.to_owned(),
        version: version.and_then(Entry::file),
        workspace,
    }
}

/// Both sides have `expected` in the end.
#[track_caller]
fn edit(common: Tree, workspace: Tree, machine: Tree, expected: Tree, expected_lost: Vec<Lost>) {
    let result = run(&common, &workspace, &machine, Rule::Edit);
    assert_eq!(result.workspace, expected);
    assert_eq!(result.machine, expected);
    assert_eq!(result.lost, expected_lost);
    for lost in &result.lost {
        if let Some(version) = lost.version {
            assert_eq!(result.kept.get(&lost.path), Some(&Entry::File(version)));
        }
    }
}

#[test]
fn one_side_changed_a_file() {
    let common = || tree([("a", file(1)), ("b", file(1))]);
    let changed = || tree([("a", file(2)), ("c", file(3))]);
    edit(common(), changed(), common(), changed(), vec![]);
    edit(common(), common(), changed(), changed(), vec![]);
    edit(common(), changed(), changed(), changed(), vec![]);
    edit(
        tree([("a", file(1)), ("b", file(1))]),
        tree([("a", file(2)), ("b", file(1))]),
        tree([("a", file(1)), ("b", file(2))]),
        tree([("a", file(2)), ("b", file(2))]),
        vec![],
    );
}

#[test]
fn both_changed_a_file() {
    use WorkspaceChange::{Changed, Deleted};
    let common = || tree([("d/a", file(1))]);
    let workspace = || tree([("d/a", file(2))]);
    edit(
        common(),
        workspace(),
        tree([("d/a", file(3))]),
        workspace(),
        vec![lost("d/a", Some(file(3)), Changed)],
    );
    // Deleted here, changed there.
    edit(
        common(),
        workspace(),
        tree([("d", DIR)]),
        workspace(),
        vec![lost("d/a", None, Changed)],
    );
    edit(
        common(),
        tree([("d", DIR)]),
        tree([("d/a", file(3))]),
        tree([("d", DIR)]),
        vec![lost("d/a", Some(file(3)), Deleted)],
    );
    // Both added it.
    edit(
        tree([]),
        workspace(),
        tree([("d/a", file(3))]),
        workspace(),
        vec![lost("d/a", Some(file(3)), Changed)],
    );
}

#[test]
fn the_executable_bit_is_part_of_the_version_but_no_content() {
    edit(
        tree([("a", file(1))]),
        tree([("a", file(1))]),
        tree([("a", executable(1))]),
        tree([("a", executable(1))]),
        vec![],
    );
    edit(
        tree([("a", file(1))]),
        tree([("a", executable(1))]),
        tree([("a", file(2))]),
        tree([("a", executable(1))]),
        vec![lost("a", Some(file(2)), WorkspaceChange::Changed)],
    );
    // The same content on both sides, and the bit from the one that set it.
    edit(
        tree([("a", file(1))]),
        tree([("a", file(2))]),
        tree([("a", executable(2))]),
        tree([("a", executable(2))]),
        vec![],
    );
    edit(
        tree([]),
        tree([("a", executable(2))]),
        tree([("a", file(2))]),
        tree([("a", executable(2))]),
        vec![],
    );
}

#[test]
fn new_files_bring_a_removed_folder_back() {
    let common = || tree([("d/a", file(1)), ("d/b", file(1))]);
    let more = || tree([("d/a", file(1)), ("d/b", file(1)), ("d/e/new", file(2))]);
    let expected = || tree([("d/e/new", file(2))]);
    edit(common(), tree([]), more(), expected(), vec![]);
    edit(common(), more(), tree([]), expected(), vec![]);
}

#[test]
fn empty_folders() {
    edit(
        tree([]),
        tree([("w", DIR)]),
        tree([("m/n", DIR)]),
        tree([("w", DIR), ("m/n", DIR)]),
        vec![],
    );
    edit(
        tree([("a", DIR), ("b", DIR)]),
        tree([("a", DIR)]),
        tree([("b", DIR)]),
        tree([]),
        vec![],
    );
}

#[test]
fn a_file_of_the_workspace_replaces_a_folder_of_the_machine() {
    use WorkspaceChange::Deleted;
    edit(
        tree([("d/a", file(1)), ("d/b", file(1))]),
        tree([("d", file(5))]),
        tree([("d/a", file(1)), ("d/b", file(2)), ("d/e/new", file(3))]),
        tree([("d", file(5))]),
        vec![
            lost("d/b", Some(file(2)), Deleted),
            lost("d/e/new", Some(file(3)), Deleted),
        ],
    );
    // Also if the place was empty before.
    edit(
        tree([]),
        tree([("d", file(5))]),
        tree([("d/a", file(1))]),
        tree([("d", file(5))]),
        vec![lost("d/a", Some(file(1)), Deleted)],
    );
}

#[test]
fn a_file_of_the_machine_replaces_a_folder_that_nobody_changed() {
    let common = || tree([("d/a", file(1)), ("d/b", file(1))]);
    edit(
        common(),
        common(),
        tree([("d", file(5))]),
        tree([("d", file(5))]),
        vec![],
    );
    // Nor if the workspace only removed something.
    edit(
        common(),
        tree([("d/a", file(1))]),
        tree([("d", file(5))]),
        tree([("d", file(5))]),
        vec![],
    );
    edit(
        common(),
        tree([]),
        tree([("d", file(5))]),
        tree([("d", file(5))]),
        vec![],
    );
}

#[test]
fn a_changed_folder_of_the_workspace_stays_as_a_whole() {
    let workspace = || tree([("d/a", file(1)), ("d/b", file(1)), ("d/e/new", file(2))]);
    edit(
        tree([("d/a", file(1)), ("d/b", file(1))]),
        workspace(),
        tree([("d", file(5))]),
        workspace(),
        vec![lost("d", Some(file(5)), WorkspaceChange::Deleted)],
    );
    // A new folder counts even if it is empty.
    edit(
        tree([]),
        tree([("d", DIR)]),
        tree([("d", file(5))]),
        tree([("d", DIR)]),
        vec![lost("d", Some(file(5)), WorkspaceChange::Deleted)],
    );
}

#[test]
fn a_file_became_a_folder() {
    let common = || tree([("a", file(1))]);
    let folder = || tree([("a/x", file(2))]);
    edit(common(), folder(), common(), folder(), vec![]);
    edit(common(), common(), folder(), folder(), vec![]);
    edit(
        common(),
        folder(),
        tree([("a", file(3))]),
        folder(),
        vec![lost("a", Some(file(3)), WorkspaceChange::Deleted)],
    );
    edit(
        common(),
        tree([("a", file(3))]),
        folder(),
        tree([("a", file(3))]),
        vec![
            lost("a", None, WorkspaceChange::Changed),
            lost("a/x", Some(file(2)), WorkspaceChange::Deleted),
        ],
    );
}

#[test]
fn a_fresh_machine_gets_the_workspace() {
    let workspace = tree([("a", file(1)), ("d/b", file(2)), ("same", file(9))]);
    let machine = tree([
        ("d/b", file(3)),
        ("own/x", file(4)),
        ("same", file(9)),
        ("known", file(7)),
    ]);
    let common = tree([("known", file(7))]);
    let result = run(&common, &workspace, &machine, Rule::Fresh);
    assert_eq!(result.workspace, workspace);
    assert_eq!(result.machine, workspace);
    assert_eq!(
        result.lost,
        [
            lost("d/b", Some(file(3)), WorkspaceChange::Changed),
            lost("own/x", Some(file(4)), WorkspaceChange::Deleted),
        ]
    );
    // Missing files are not deleted, and `known` came from the workspace.
    assert_eq!(
        result.kept,
        tree([
            ("a", file(1)),
            ("d/b", file(3)),
            ("own/x", file(4)),
            ("same", file(9)),
        ])
    );
}

#[test]
fn a_read_only_folder_is_put_back() {
    use WorkspaceChange::{Changed, Deleted, ReadOnly};
    let common = tree([
        ("a", file(1)),
        ("b", file(1)),
        ("c", file(1)),
        ("gone/x", file(1)),
        ("place", DIR),
    ]);
    let workspace = tree([
        ("a", file(1)),
        ("b", file(2)),
        ("c", file(1)),
        ("place", file(6)),
    ]);
    let machine = tree([
        ("a", file(3)),
        ("b", file(3)),
        ("gone/own", file(4)),
        ("gone/x", file(1)),
        ("own", file(5)),
        ("place/own", file(5)),
    ]);
    let differences = differences(&common, &workspace, &machine);
    let merged = merge(&differences, Rule::Read);
    let after = |path: &str| {
        let decision = merged.decisions[path];
        assert_eq!(decision.workspace, workspace.get(path).copied(), "{path}");
        decision.machine
    };
    assert_eq!(after("a"), Some(file(1)));
    assert_eq!(after("b"), Some(file(2)));
    assert_eq!(after("c"), Some(file(1)));
    assert_eq!(after("gone/x"), None);
    // The machine keeps the folder, because it has something in it.
    assert_eq!(after("gone"), None);
    assert_eq!(after("gone/own"), Some(file(4)));
    assert_eq!(after("own"), Some(file(5)));
    assert_eq!(after("place"), Some(file(6)));
    assert_eq!(after("place/own"), None);
    assert_eq!(
        merged.lost,
        [
            lost("a", Some(file(3)), ReadOnly),
            lost("b", Some(file(3)), Changed),
            lost("c", None, ReadOnly),
            lost("place/own", Some(file(5)), Deleted),
        ]
    );
}

/// Small numbers from a seed.
struct Random(u64);

impl Random {
    fn below(&mut self, bound: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut value = self.0;
        value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        (value ^ (value >> 31)) % bound
    }

    fn change(&mut self, tree: &mut Tree) {
        // Few names, so that files, folders and what is in them meet.
        let depth = 1 + self.below(3);
        let path: Vec<&str> = (0..depth)
            .map(|_| ["a", "a-b", "b"][self.below(3) as usize])
            .collect();
        let path = path.join("/");
        let below = format!("{path}/");
        tree.retain(|other, _| *other != path && !other.starts_with(&below));
        if self.below(3) == 0 {
            return;
        }
        for parent in parents(&path) {
            tree.insert(parent.to_owned(), DIR);
        }
        let entry = match self.below(6) {
            0 => DIR,
            1 => executable(self.below(4) as u8),
            _ => file(self.below(4) as u8),
        };
        tree.insert(path, entry);
    }
}

#[test]
fn random_trees_become_the_same_and_nothing_is_lost() {
    let mut losses = 0;
    for seed in 0..10_000 {
        let mut random = Random(seed);
        let mut common = Tree::new();
        for _ in 0..random.below(8) {
            random.change(&mut common);
        }
        let mut workspace = common.clone();
        for _ in 0..random.below(4) {
            random.change(&mut workspace);
        }
        let mut machine = common.clone();
        for _ in 0..random.below(4) {
            random.change(&mut machine);
        }
        for rule in [Rule::Edit, Rule::Fresh] {
            let result = run(&common, &workspace, &machine, rule);
            let context = format!(
                "seed {seed}, {rule:?}\ncommon {common:?}\nworkspace {workspace:?}\nmachine {machine:?}\nresult {:?}",
                result.workspace
            );
            assert_eq!(result.workspace, result.machine, "{context}");
            let content = |tree: &Tree, path: &str| {
                tree.get(path)
                    .and_then(|entry| entry.file())
                    .map(|file| file.digest)
            };
            for path in common.keys().chain(workspace.keys()).chain(machine.keys()) {
                let had = content(&common, path);
                let theirs = content(&workspace, path);
                let ours = content(&machine, path);
                let now = content(&result.workspace, path);
                if theirs != had {
                    assert_eq!(now, theirs, "{path} of the workspace, {context}");
                }
                if ours.is_some() && ours != had && now != ours {
                    losses += 1;
                    assert_eq!(content(&result.kept, path), ours, "{path}, {context}");
                    assert!(
                        result
                            .lost
                            .iter()
                            .any(|lost| lost.path == *path && lost.version.is_some()),
                        "{path}, {context}"
                    );
                }
                if theirs == had && ours == had && rule == Rule::Edit {
                    assert_eq!(now, had, "{path}, {context}");
                }
            }
            assert!(
                result.lost.iter().all(|lost| {
                    lost.version.map(|file| file.digest) != content(&result.machine, &lost.path)
                }),
                "{context}"
            );
        }
    }
    assert!(losses > 500, "the trees hardly meet: {losses}");
}
