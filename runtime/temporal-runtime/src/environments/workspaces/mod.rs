//! Workspaces that are folders on machines: connecting them, keeping them the same,
//! and what a command waits for.
//!
//! - [`service`] is the API.
//! - [`runner`] gives each machine with connected workspaces to one process of the
//!   environment-gateway role, and [`machine`] keeps the folders of one machine in
//!   sync. It never wakes a machine.
//! - [`gate`] is asked by whoever uses a machine. It compares numbers in the database,
//!   and only waits if a folder is behind. [`starts`] starts a command that relies on it.
//! - [`notices`] puts into words what an agent has to know at once, and [`lookup`] what
//!   it can ask for. [`revisions`] opens earlier versions of its files.

pub(crate) mod gate;
pub(crate) mod lookup;
pub(crate) mod machine;
pub(crate) mod notices;
pub(crate) mod revisions;
pub(crate) mod runner;
pub(crate) mod service;
pub(crate) mod starts;

#[cfg(test)]
pub(crate) mod testing;
#[cfg(test)]
mod tests;
