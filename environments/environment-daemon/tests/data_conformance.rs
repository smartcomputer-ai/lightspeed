//! The daemon, over its own connection loop, against the conformance suite of the
//! data plane.

use std::path::{Path, PathBuf};

use environment_client::{
    ConnectOptions, DataClient,
    conformance::data::{DataConformance, run},
};
use environment_daemon::{
    DaemonRuntime,
    config::DaemonConfig,
    dispatch::{RequestContext, handle_request},
    server,
};
use environment_protocol::{
    error::{Capability, ProtocolError},
    handshake::ImplementationInfo,
    jsonrpc::Response,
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

struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    outside: PathBuf,
    runtime: DaemonRuntime,
}

fn fixture() -> Fixture {
    let temp = tempfile::tempdir().expect("tempdir");
    let base = temp.path().canonicalize().expect("canonical temp");
    #[cfg(windows)]
    let base = PathBuf::from(wire_path(&base).to_native());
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
    Fixture {
        _temp: temp,
        root,
        outside,
        runtime,
    }
}

async fn conforms(client: DataClient, fixture: &Fixture) {
    let mut suite = DataConformance::new(client, wire_path(&fixture.root));
    suite.outside_root = Some(wire_path(&fixture.outside));
    if let Err(failure) = run(&suite).await.into_result() {
        panic!("{failure}");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn envd_passes_the_data_conformance_suite() {
    let fixture = fixture();
    let (client_io, server_io) = tokio::io::duplex(1 << 20);
    tokio::spawn(server::serve_stream(fixture.runtime.clone(), server_io));
    let options = ConnectOptions::new(ImplementationInfo::new("envd-conformance").expect("name"));
    let (client, _) = DataClient::connect_initialized_over(client_io, options)
        .await
        .expect("initialized");
    conforms(client, &fixture).await;
}

/// The same daemon as one that cannot write secrets to files or connect folders.
#[tokio::test(flavor = "current_thread")]
async fn a_daemon_without_optional_capabilities_passes_the_suite() {
    let fixture = fixture();
    let mut initialize = fixture.runtime.initialize_response();
    initialize.capabilities.secrets = None;
    initialize.capabilities.folder = None;
    let runtime = fixture.runtime.clone();
    let client = DataClient::in_process(initialize, move |request| {
        let runtime = runtime.clone();
        Box::pin(async move {
            let secrets = request.params["command"]["secretEnv"].as_object();
            if secrets.is_some_and(|secrets| {
                secrets
                    .values()
                    .any(|secret| matches!(secret["as"].as_str(), Some("file" | "plainFile")))
            }) {
                let error =
                    ProtocolError::capability_unavailable(Capability::SecretFile, "no files");
                return Ok(Response::failure(Some(request.id), error));
            }
            if request.method.starts_with("folder/") {
                let error = ProtocolError::capability_unavailable(Capability::Folder, "no folders");
                return Ok(Response::failure(Some(request.id), error));
            }
            let context = RequestContext::detached();
            let reply = handle_request(&runtime, &context, &request.method, request.params).await;
            Ok(Response::from_result(
                request.id,
                reply.map(|reply| {
                    if let Some(written) = reply.on_written {
                        written();
                    }
                    reply.value
                }),
            ))
        })
    });
    conforms(client, &fixture).await;
}
