//! The daemon, over its own connection loop, against the conformance suite of the
//! data plane.

use std::path::Path;

use environment_client::{
    ConnectOptions, DataClient,
    conformance::data::{DataConformance, run},
};
use environment_daemon::{DaemonRuntime, config::DaemonConfig, server};
use environment_protocol::{
    handshake::ImplementationInfo,
    paths::{EnvironmentPath, PathConvention},
};

fn wire_path(path: &Path) -> EnvironmentPath {
    let text = path.to_str().expect("UTF-8 test path");
    #[cfg(windows)]
    let text = text.strip_prefix(r"\\?\").unwrap_or(text);
    EnvironmentPath::from_native(
        text,
        if cfg!(windows) {
            PathConvention::Windows
        } else {
            PathConvention::Posix
        },
    )
    .expect("environment path")
}

#[tokio::test(flavor = "current_thread")]
async fn envd_passes_the_data_conformance_suite() {
    let temp = tempfile::tempdir().expect("tempdir");
    let base = temp.path().canonicalize().expect("canonical temp");
    #[cfg(windows)]
    let base = std::path::PathBuf::from(wire_path(&base).to_native());
    let root = base.join("root");
    let outside = base.join("outside");
    std::fs::create_dir_all(&root).expect("root");
    std::fs::create_dir_all(&outside).expect("outside");
    let runtime = DaemonRuntime::new(DaemonConfig {
        listen: None,
        cwd: root.clone(),
        fs_root: root.clone(),
        state_dir: base.join("state"),
        read_only_fs: false,
        registration: None,
        scrubbed_env: Vec::new(),
    })
    .expect("runtime");
    let (client_io, server_io) = tokio::io::duplex(1 << 20);
    tokio::spawn(server::serve_stream(runtime.clone(), server_io));
    let options = ConnectOptions::new(ImplementationInfo::new("envd-conformance").expect("name"));
    let (client, _) = DataClient::connect_initialized_over(client_io, options)
        .await
        .expect("initialized");
    let mut suite = DataConformance::new(client, wire_path(&root));
    suite.outside_root = Some(wire_path(&outside));
    if let Err(failure) = run(&suite).await.into_result() {
        panic!("{failure}");
    }
}
