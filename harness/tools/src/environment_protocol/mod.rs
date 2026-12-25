//! Environment protocol adapters.

pub mod remote;

pub use remote::{
    RemoteEnvironmentConnection, RemoteEnvironmentFileSystem, RemoteJobExecutor,
    RemoteProcessExecutor,
};
