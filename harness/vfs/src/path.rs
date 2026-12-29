use serde::{Deserialize, Serialize};
use std::fmt;
use thiserror::Error;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct VfsPath(String);

impl VfsPath {
    pub fn parse(value: impl AsRef<str>) -> Result<Self, VfsPathError> {
        let value = value.as_ref();
        if value.is_empty() {
            return Err(VfsPathError::Empty);
        }
        if value.as_bytes().contains(&0) {
            return Err(VfsPathError::ContainsNul {
                path: value.to_owned(),
            });
        }
        if value == "/" {
            return Ok(Self("/".to_owned()));
        }

        let trimmed = value.strip_prefix('/').unwrap_or(value);
        if trimmed.is_empty() {
            return Err(VfsPathError::InvalidComponent {
                path: value.to_owned(),
                component: String::new(),
            });
        }

        let mut components = Vec::new();
        for component in trimmed.split('/') {
            if component.is_empty() || component == "." || component == ".." {
                return Err(VfsPathError::InvalidComponent {
                    path: value.to_owned(),
                    component: component.to_owned(),
                });
            }
            components.push(component);
        }

        Ok(Self(format!("/{}", components.join("/"))))
    }

    pub fn root() -> Self {
        Self("/".to_owned())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn is_root(&self) -> bool {
        self.0 == "/"
    }

    pub fn depth(&self) -> usize {
        self.components().len()
    }

    pub fn components(&self) -> Vec<&str> {
        if self.is_root() {
            Vec::new()
        } else {
            self.0.trim_start_matches('/').split('/').collect()
        }
    }

    /// The last component, or `None` for the root.
    pub fn name(&self) -> Option<&str> {
        self.0.rsplit('/').next().filter(|name| !name.is_empty())
    }

    /// The folder that contains this path, or `None` for the root.
    pub fn parent(&self) -> Option<Self> {
        if self.is_root() {
            return None;
        }
        Some(match self.0.rfind('/') {
            Some(0) | None => Self::root(),
            Some(end) => Self(self.0[..end].to_owned()),
        })
    }

    /// The path of the entry `name` in this folder.
    pub fn join(&self, name: &str) -> Result<Self, VfsPathError> {
        if name.is_empty() || name.contains('/') {
            return Err(VfsPathError::InvalidComponent {
                path: self.0.clone(),
                component: name.to_owned(),
            });
        }
        // Parsing refuses what no component may be, such as `..`.
        Self::parse(format!("{}/{name}", self.0.trim_end_matches('/')))
    }

    /// Whether this is `folder` or below it.
    pub fn starts_with(&self, folder: &Self) -> bool {
        folder.is_root()
            || self
                .0
                .strip_prefix(&folder.0)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    }
}

impl fmt::Display for VfsPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl TryFrom<&str> for VfsPath {
    type Error = VfsPathError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        Self::parse(value)
    }
}

impl TryFrom<String> for VfsPath {
    type Error = VfsPathError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(value)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum VfsPathError {
    #[error("vfs path must not be empty")]
    Empty,

    #[error("vfs path contains a NUL byte: {path}")]
    ContainsNul { path: String },

    #[error("vfs path has an invalid component '{component}': {path}")]
    InvalidComponent { path: String, component: String },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vfs_path_normalizes_relative_and_absolute_paths() {
        assert_eq!(VfsPath::parse("foo/bar").unwrap().as_str(), "/foo/bar");
        assert_eq!(VfsPath::parse("/foo/bar").unwrap().as_str(), "/foo/bar");
        assert_eq!(VfsPath::parse("/").unwrap(), VfsPath::root());
        assert_eq!(
            VfsPath::parse("foo bar/baz.txt").unwrap().as_str(),
            "/foo bar/baz.txt"
        );
    }

    #[test]
    fn vfs_path_knows_its_folder_and_name() {
        let path = VfsPath::parse("/a/b.txt").unwrap();
        assert_eq!(path.name(), Some("b.txt"));
        assert_eq!(path.parent(), Some(VfsPath::parse("/a").unwrap()));
        assert_eq!(
            path.parent().unwrap().parent().as_ref(),
            Some(&VfsPath::root())
        );
        assert_eq!(VfsPath::root().parent(), None);
        assert_eq!(VfsPath::root().name(), None);
        assert_eq!(path.parent().unwrap().join("b.txt").unwrap(), path);
        assert_eq!(VfsPath::root().join("a").unwrap().as_str(), "/a");
        for name in ["", ".", "..", "x/y", "x\0"] {
            assert!(VfsPath::root().join(name).is_err(), "{name:?}");
        }

        assert!(path.starts_with(&VfsPath::root()));
        assert!(path.starts_with(&path));
        assert!(path.starts_with(&VfsPath::parse("/a").unwrap()));
        assert!(!path.starts_with(&VfsPath::parse("/a/b").unwrap()));
    }

    #[test]
    fn vfs_path_rejects_unsafe_components() {
        assert!(matches!(VfsPath::parse(""), Err(VfsPathError::Empty)));
        assert!(matches!(
            VfsPath::parse("foo//bar"),
            Err(VfsPathError::InvalidComponent { .. })
        ));
        assert!(matches!(
            VfsPath::parse("foo/./bar"),
            Err(VfsPathError::InvalidComponent { .. })
        ));
        assert!(matches!(
            VfsPath::parse("foo/../bar"),
            Err(VfsPathError::InvalidComponent { .. })
        ));
        assert!(matches!(
            VfsPath::parse("foo/\0/bar"),
            Err(VfsPathError::ContainsNul { .. })
        ));
    }
}
