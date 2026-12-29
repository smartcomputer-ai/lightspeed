//! The names of entries as they are stored.
//!
//! Where upper and lower case are the same, an entry is also found under a name
//! that it does not have: after `docs` was renamed to `Docs`, `docs/file` still
//! opens a file. For the common state these are different entries. So whoever
//! removes, writes or reports one asks here first, for every name on the way.

use std::{
    collections::HashSet,
    ffi::{OsStr, OsString},
    io,
};

use super::compare::{Opener, is_missing, join, split};
use crate::filesystem::utf8_name;

/// Directories on the way to the last entry, as they were listed, the outer ones
/// first.
#[derive(Default)]
pub(super) struct Names(Vec<(String, HashSet<OsString>)>);

/// An entry that is stored under another name.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Alias {
    /// As somebody asked for it.
    pub path: String,
    pub stored: String,
}

impl Names {
    /// The first entry on the way to `path`, or that one itself, that has
    /// another name. `None` also if nothing is there.
    pub fn alias(&mut self, opener: &mut Opener<'_>, path: &str) -> io::Result<Option<Alias>> {
        let ends = path.match_indices('/').map(|(end, _)| end);
        for (depth, end) in ends.chain([path.len()]).enumerate() {
            let place = &path[..end];
            let (parent, name) = split(place);
            let names = match self.list(opener, depth, parent) {
                Ok(names) => names,
                Err(error) if is_missing(&error) => return Ok(None),
                Err(error) => return Err(error),
            };
            if names.contains(OsStr::new(name)) {
                continue;
            }
            match opener.stat(place) {
                Ok(_) => {}
                Err(error) if is_missing(&error) => return Ok(None),
                Err(error) => return Err(error),
            }
            // A listing can also miss a name while something is renamed.
            if let Some(stored) = find_same(opener, parent, name, names) {
                return Ok(Some(Alias {
                    path: place.to_owned(),
                    stored: join(parent, &stored),
                }));
            }
        }
        Ok(None)
    }

    fn list(
        &mut self,
        opener: &mut Opener<'_>,
        depth: usize,
        directory: &str,
    ) -> io::Result<&HashSet<OsString>> {
        if self.0.get(depth).is_none_or(|(path, _)| path != directory) {
            self.0.truncate(depth);
            let names = opener.directory(directory)?.names()?;
            self.0
                .push((directory.to_owned(), names.into_iter().collect()));
        }
        Ok(&self.0[depth].1)
    }

    fn listed(&mut self, directory: &str) -> Option<&mut HashSet<OsString>> {
        let found = self.0.iter_mut().find(|(path, _)| path == directory);
        found.map(|(_, names)| names)
    }

    pub fn add(&mut self, path: &str) {
        let (parent, name) = split(path);
        if let Some(names) = self.listed(parent) {
            names.insert(name.into());
        }
    }

    pub fn remove(&mut self, path: &str) {
        let (parent, name) = split(path);
        if let Some(names) = self.listed(parent) {
            names.remove(OsStr::new(name));
        }
        // What was listed in it is gone too.
        if let Some(depth) = self.0.iter().position(|(listed, _)| listed == path) {
            self.0.truncate(depth);
        }
    }

    pub fn forget(&mut self) {
        self.0.clear();
    }
}

/// Which of `names` opens the same as `name`.
fn find_same(
    opener: &mut Opener<'_>,
    parent: &str,
    name: &str,
    names: &HashSet<OsString>,
) -> Option<String> {
    let folded = name.to_lowercase();
    let texts = || names.iter().filter_map(|name| utf8_name(name));
    if let Some(same) = texts().find(|text| text.to_lowercase() == folded) {
        return Some(same.to_owned());
    }
    // Accents can be written in two ways, not every system changes case as we do,
    // and Windows has a second, short name for many entries.
    let identity = opener.stat(&join(parent, name)).ok()?.identity();
    texts()
        .filter(|text| cfg!(windows) || !name.is_ascii() || !text.is_ascii())
        .find(|text| {
            let other = opener.stat(&join(parent, text));
            other.is_ok_and(|other| other.identity() == identity)
        })
        .map(str::to_owned)
}
