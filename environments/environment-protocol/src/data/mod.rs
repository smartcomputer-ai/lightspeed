//! The data plane: one envd serving one environment's filesystem,
//! processes and configured servers. The runtime is the client; envd is
//! the server.

pub mod exec;
pub mod folder;
pub mod fs;
pub mod handshake;
pub mod idle;
pub mod platform;
pub mod process;
pub mod scan;
pub mod secret;
pub mod server;
