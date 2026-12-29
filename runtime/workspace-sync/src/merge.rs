//! Which version of an entry counts. Pure functions over entries.
//!
//! Each file is compared with the version that both sides had last. If only one
//! side has changed it since, that change counts. If both have, the workspace's
//! version counts, and the machine's is reported as [`Lost`] so that it can be
//! kept. Nothing depends on times.
//!
//! Folders have no versions. They are only there or not, so they never
//! conflict, and a folder that one side removed comes back if the other side has
//! something new in it. A file and a folder cannot share a place, though:
//!
//! - The workspace has a file where the machine has a folder: the file counts, and
//!   what the machine has changed below is lost.
//! - The machine has a file where the workspace has a folder, and something
//!   in that folder has changed: the folder counts with everything in it.

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::entry::{Entry, File, parents};

/// What is at one path.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Sides {
    /// What both sides had last.
    pub common: Option<Entry>,
    pub workspace: Option<Entry>,
    pub machine: Option<Entry>,
}

impl Sides {
    pub fn all_equal(&self) -> bool {
        self.common == self.workspace && self.workspace == self.machine
    }
}

/// Paths relative to the folder, such as `a/b`. A path that is missing is the
/// same on all sides; every path that differs has to be there.
pub type Differences = BTreeMap<String, Sides>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rule {
    /// Changes go in both directions.
    Edit,
    /// Changes only go to the machine. What only the machine has is left alone.
    Read,
    /// The machine doesn't know what it had, for example after its disk was
    /// replaced. The workspace counts, and nothing that is missing was deleted.
    Fresh,
}

/// What the two sides have after a sync.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Decision {
    pub workspace: Option<Entry>,
    pub machine: Option<Entry>,
}

/// What the workspace did to a file whose version on the machine didn't count.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WorkspaceChange {
    /// It has another version.
    Changed,
    /// It doesn't have the file any more, or never had it.
    Deleted,
    /// Nothing. The machine may not change the file.
    ReadOnly,
}

/// A change of the machine that doesn't count.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lost {
    pub path: String,
    /// The version the machine had; `None` if it had deleted the file.
    pub version: Option<File>,
    pub workspace: WorkspaceChange,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Merged {
    /// One for each path of the input.
    pub decisions: BTreeMap<String, Decision>,
    /// In the order of the paths.
    pub lost: Vec<Lost>,
}

/// Decide for every path. On both sides, the result is a proper tree.
pub fn merge(differences: &Differences, rule: Rule) -> Merged {
    let decisions: BTreeMap<String, Decision> = match rule {
        Rule::Edit => three_way(differences, |_, sides| Contest {
            common: sides.common,
            winner: sides.workspace,
            loser: sides.machine,
        })
        .into_iter()
        .map(|(path, entry)| {
            (
                path.to_owned(),
                Decision {
                    workspace: entry,
                    machine: entry,
                },
            )
        })
        .collect(),
        Rule::Fresh => differences
            .iter()
            .map(|(path, sides)| {
                (
                    path.clone(),
                    Decision {
                        workspace: sides.workspace,
                        machine: sides.workspace,
                    },
                )
            })
            .collect(),
        Rule::Read => read_only(differences),
    };
    let lost = differences
        .iter()
        .filter_map(|(path, sides)| lost(path, sides, decisions[path], rule))
        .collect();
    Merged { decisions, lost }
}

/// The workspace with every change of the machine, also those that lost: the
/// state to keep when something is lost.
pub fn machine_version(
    differences: &Differences,
    rule: Rule,
) -> impl Iterator<Item = (&str, Option<Entry>)> {
    let changed = |sides: &Sides| sides.machine.is_some() && sides.machine != sides.common;
    // Nothing is known to be deleted on a fresh machine, and what is unchanged
    // is not news, except for the folders that the news are in.
    let on_the_way: HashSet<&str> = if rule == Rule::Fresh {
        differences
            .iter()
            .filter(|(_, sides)| changed(sides))
            .flat_map(|(path, _)| parents(path))
            .collect()
    } else {
        HashSet::new()
    };
    three_way(differences, |path, sides| Contest {
        common: sides.common.filter(|_| rule != Rule::Fresh),
        winner: sides
            .machine
            .filter(|_| rule != Rule::Fresh || changed(sides) || on_the_way.contains(path)),
        loser: sides.workspace,
    })
    .into_iter()
}

fn read_only(differences: &Differences) -> BTreeMap<String, Decision> {
    let is_file = |path: &str| {
        differences
            .get(path)
            .is_some_and(|sides| matches!(sides.workspace, Some(Entry::File(_))))
    };
    differences
        .iter()
        .map(|(path, sides)| {
            let own =
                sides.common.is_none() && sides.workspace.is_none() && !parents(path).any(is_file);
            let decision = Decision {
                workspace: sides.workspace,
                machine: if own { sides.machine } else { sides.workspace },
            };
            (path.clone(), decision)
        })
        .collect()
}

fn lost(path: &str, sides: &Sides, decision: Decision, rule: Rule) -> Option<Lost> {
    let machine = sides.machine.and_then(Entry::file);
    let common = sides.common.and_then(Entry::file);
    let workspace = sides.workspace.and_then(Entry::file);
    let result = decision.machine.and_then(Entry::file);
    if machine == common {
        return None;
    }
    let change = match workspace {
        None => WorkspaceChange::Deleted,
        Some(_) if rule == Rule::Read && workspace == common => WorkspaceChange::ReadOnly,
        Some(_) => WorkspaceChange::Changed,
    };
    let lost = match (machine, result) {
        // Only the executable bit differs: no content is lost.
        (Some(machine), Some(result)) => machine.digest != result.digest,
        (Some(_), None) => true,
        // Deleted on the machine, and it comes back. A missing file means nothing
        // on a fresh machine.
        (None, Some(_)) => {
            rule != Rule::Fresh && (change == WorkspaceChange::ReadOnly || workspace != common)
        }
        (None, None) => false,
    };
    lost.then(|| Lost {
        path: path.to_owned(),
        version: machine,
        workspace: change,
    })
}

/// The three versions of an entry, with the side that counts if both changed it.
struct Contest {
    common: Option<Entry>,
    winner: Option<Entry>,
    loser: Option<Entry>,
}

impl Contest {
    /// The result, looking at this path alone.
    fn decide(&self) -> Option<Entry> {
        let file = |entry: Option<Entry>| entry.and_then(Entry::file);
        if let Some(file) = decide_file(file(self.common), file(self.winner), file(self.loser)) {
            let folder_is_new =
                self.winner == Some(Entry::Directory) && self.common != Some(Entry::Directory);
            // Then the file is the loser's.
            return Some(if folder_is_new {
                Entry::Directory
            } else {
                Entry::File(file)
            });
        }
        let folder = |entry: Option<Entry>| entry == Some(Entry::Directory);
        let changed_by_loser = folder(self.winner) == folder(self.common);
        folder(if changed_by_loser {
            self.loser
        } else {
            self.winner
        })
        .then_some(Entry::Directory)
    }

    fn winner_changed(&self) -> bool {
        self.winner.is_some() && self.winner != self.common
    }
}

fn decide_file(common: Option<File>, winner: Option<File>, loser: Option<File>) -> Option<File> {
    if winner == loser || loser == common {
        return winner;
    }
    if winner == common {
        return loser;
    }
    match (common, winner, loser) {
        // Both made the same content, and only one of them changed the bit.
        (Some(common), Some(winner), Some(loser))
            if winner.digest == loser.digest && winner.executable == common.executable =>
        {
            Some(loser)
        }
        _ => winner,
    }
}

fn three_way(
    differences: &Differences,
    contest: impl Fn(&str, &Sides) -> Contest,
) -> BTreeMap<&str, Option<Entry>> {
    let contests: HashMap<&str, Contest> = differences
        .iter()
        .map(|(path, sides)| (path.as_str(), contest(path, sides)))
        .collect();
    let mut result: BTreeMap<&str, Option<Entry>> = contests
        .iter()
        .map(|(path, contest)| (*path, contest.decide()))
        .collect();

    // Files of the loser in the place of a folder of the winner, and files of the
    // winner in the place of a folder of the loser.
    let mut instead_of_winner = HashSet::new();
    let mut instead_of_loser = HashSet::new();
    for (path, entry) in &result {
        if matches!(entry, Some(Entry::File(_))) {
            let contest = &contests[path];
            if contest.winner == Some(Entry::Directory) {
                instead_of_winner.insert(*path);
            } else if contest.loser == Some(Entry::Directory) {
                instead_of_loser.insert(*path);
            }
        }
    }
    // The loser's file cannot replace a folder in which the winner has changed
    // something. All of the folder stays then.
    let refused: HashSet<&str> = if instead_of_winner.is_empty() {
        HashSet::new()
    } else {
        contests
            .iter()
            .filter(|(_, contest)| contest.winner_changed())
            .flat_map(|(path, _)| parents(path))
            .filter(|parent| instead_of_winner.contains(parent))
            .collect()
    };
    if !refused.is_empty() || !instead_of_loser.is_empty() {
        for (path, entry) in &mut result {
            if refused.contains(path) || parents(path).any(|parent| refused.contains(parent)) {
                *entry = contests[path].winner;
            } else if parents(path).any(|parent| instead_of_loser.contains(parent)) {
                *entry = None;
            }
        }
    }

    // A folder that has something in it is there.
    let needed: Vec<&str> = result
        .iter()
        .filter(|(_, entry)| entry.is_some())
        .flat_map(|(path, _)| parents(path))
        .collect();
    for parent in needed {
        if let Some(entry) = result.get_mut(parent)
            && entry.is_none()
        {
            *entry = Some(Entry::Directory);
        }
    }
    result
}

#[cfg(test)]
mod tests;
