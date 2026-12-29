//! Environment protocol adapters.

mod contents;
pub mod remote;

pub use remote::{RemoteEnvironmentConnection, RemoteEnvironmentFileSystem, RemoteProcessExecutor};
