//! The data plane: one envd serving one environment's filesystem,
//! processes, jobs and configured agents. The runtime is the client; envd is
//! the server.

pub mod agent;
pub mod exec;
pub mod fs;
pub mod handshake;
pub mod idle;
pub mod job;
pub mod platform;
pub mod process;
pub mod scan;
pub mod transfer;
