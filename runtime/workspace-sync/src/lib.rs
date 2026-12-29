//! One sync of a connected workspace with its folder on a machine.
//!
//! The daemon knows the folder and what it had in common with the workspace. The
//! store has the workspace. [`WorkspaceSync::sync_folder`] compares the two,
//! brings what is new to the other side, and says what both have in common now.
//! It has no loop, no database and no memory of its own: when to sync, and who
//! may, is up to the caller.
//!
//! - **No version of a file is lost.** What the machine has is in the store, and
//!   a revision refers to it, before anything replaces it on the machine. The
//!   daemon replaces a file only if it is still the one that was compared.
//! - **It can stop anywhere.** The next sync finds out what was done: the daemon
//!   knows it for each entry, and the revisions say which versions came from this
//!   machine.
//! - **Memory** holds the names and hashes of what differs, and a few megabytes of
//!   contents.
//!
//! [`merge`] has the rule which version counts.

mod content;
mod entry;
mod error;
pub mod merge;
mod remote;
mod sync;

pub use content::TransferLimits;
pub use entry::{Entry, File};
pub use error::{SyncError, SyncFailure};
pub use merge::WorkspaceChange;
pub use remote::{FolderRemote, SyncStats};
pub use sync::{
    FolderTarget, RefusedChange, ReplacedFile, SyncOutcome, Synced, Unsaved, UnsavedFile,
    WorkspaceSync, connect_folder,
};
