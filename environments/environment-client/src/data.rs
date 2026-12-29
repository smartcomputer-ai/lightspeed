//! The data-plane client: the runtime's connection to one envd.

use std::{sync::Arc, time::Duration};

use environment_protocol::{
    ENVD_PROTOCOL_REVISION, ENVD_PROTOCOL_VERSION,
    data::{
        folder::{WaitFoldersParams, WaitFoldersResponse},
        handshake::{InitializeParams, InitializeResponse},
        process::{
            FirstRead, ReadProcessParams, ReadProcessResponse, StartProcessParams,
            StartProcessResponse, WaitProcessesParams, WaitProcessesResponse,
        },
        server::{ReadServerParams, ReadServerResponse},
    },
    handshake::Plane,
    jsonrpc::{Request, Response},
    manifest::{
        DataInitialize, EnvGetIdle, FolderApply, FolderConnect, FolderDisconnect, FolderList,
        FolderListMissing, FolderReadContent, FolderScan, FolderWait, FolderWriteContent,
        FsCreateDirectory, FsGetMetadata, FsGlobFiles, FsReadDirectory, FsReadFile, FsRemove,
        FsRename, FsScan, FsSearchText, FsWriteFile, ProcessRead, ProcessStart, ProcessTerminate,
        ProcessWait, ProcessWrite, RequestMethod, ServerRead, ServerSend, ServerStart, ServerStop,
    },
};
use futures_util::future::BoxFuture;
use tokio::io::{AsyncRead, AsyncWrite};

use crate::{
    connection::{Connection, InProcessHandler},
    error::ClientError,
    options::ConnectOptions,
};

/// What a call that waits on the daemon's side gets on top of its wait before
/// it fails: time for the round trip and a large page. A daemon that stopped
/// answering is found this way, because no ping tells.
const WAIT_GRACE: Duration = Duration::from_secs(30);

/// Typed sugar: one method per manifest entry, each a [`call`] of its
/// marker.
///
/// [`call`]: DataClient::call
macro_rules! typed_calls {
    ($( $(#[$doc:meta])* $name:ident => $marker:ident; )+) => {
        $(
            $(#[$doc])*
            pub async fn $name(
                &self,
                params: &<$marker as RequestMethod>::Params,
            ) -> Result<<$marker as RequestMethod>::Response, ClientError> {
                self.call::<$marker>(params).await
            }
        )+
    };
}
pub(crate) use typed_calls;

/// A data-plane connection after a successful `initialize`.
///
/// Cheap to clone; clones share one socket. Calls take `&self`, may run
/// concurrently and are answered in any order. Dropping a call's future
/// abandons it (an abortable one is sent `$/cancelRequest`). The socket
/// closes when [`close`](Self::close) is called or the last clone is
/// dropped.
#[derive(Clone)]
pub struct DataClient {
    inner: Arc<Inner>,
}

struct Inner {
    connection: Connection,
    initialize: InitializeResponse,
}

impl DataClient {
    /// Dial `endpoint` (`ws://`, `wss://` or `unix:///path`) and run
    /// `initialize` with [`ENVD_PROTOCOL_VERSION`]. Fails with
    /// [`ClientError::VersionMismatch`] or [`ClientError::WrongPlane`]
    /// before the connection is used; sends nothing else.
    pub async fn connect_initialized(
        endpoint: &str,
        options: ConnectOptions,
    ) -> Result<(Self, InitializeResponse), ClientError> {
        let connection = Connection::connect(endpoint, &options, Plane::Data).await?;
        Self::initialize(connection, &options).await
    }

    /// [`connect_initialized`](Self::connect_initialized) over a byte
    /// stream that is already connected to a data server, such as one end
    /// of [`tokio::io::duplex`] or an accepted Unix socket. The upgrade
    /// targets `/` with `Host: localhost`.
    pub async fn connect_initialized_over<S>(
        stream: S,
        options: ConnectOptions,
    ) -> Result<(Self, InitializeResponse), ClientError>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let connection = Connection::connect_over(stream, &options, Plane::Data).await?;
        Self::initialize(connection, &options).await
    }

    /// A client whose requests `handler` answers in process, for tests that
    /// need no socket. `initialize` is what
    /// [`initialize_response`](Self::initialize_response) reports; the
    /// handler sees every later request, with the id this client chose.
    /// Requests and responses pass the same size limit and decoding as on a
    /// socket; calls have no default deadline. A handler `Err` fails
    /// that one call with the error, a stand-in for a lost response.
    pub fn in_process(
        initialize: InitializeResponse,
        handler: impl Fn(Request) -> BoxFuture<'static, Result<Response, ClientError>>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        let handler: InProcessHandler = Arc::new(handler);
        Self {
            inner: Arc::new(Inner {
                connection: Connection::in_process(Plane::Data, handler),
                initialize,
            }),
        }
    }

    async fn initialize(
        connection: Connection,
        options: &ConnectOptions,
    ) -> Result<(Self, InitializeResponse), ClientError> {
        let params = InitializeParams {
            protocol_version: ENVD_PROTOCOL_VERSION,
            protocol_revision: ENVD_PROTOCOL_REVISION,
            client_info: options.client_info.clone(),
        };
        let initialized = connection
            .initialize::<_, InitializeResponse>(
                DataInitialize::NAME,
                &params,
                ENVD_PROTOCOL_VERSION,
                options.initialize_timeout,
            )
            .await
            .and_then(|initialize| {
                initialize
                    .validate_platform()
                    .map_err(|error| ClientError::Decode(error.to_string()))?;
                Ok(initialize)
            });
        match initialized {
            Ok(initialize) => Ok((
                Self {
                    inner: Arc::new(Inner {
                        connection,
                        initialize: initialize.clone(),
                    }),
                },
                initialize,
            )),
            Err(error) => {
                let _ = connection.close().await;
                Err(error)
            }
        }
    }

    /// The daemon's `initialize` response: protocol revision, instance id,
    /// capabilities, ceilings and default cwd.
    pub fn initialize_response(&self) -> &InitializeResponse {
        &self.inner.initialize
    }

    /// Call any data-plane method, with the connection's default deadline
    /// ([`ConnectOptions::request_timeout`]).
    pub async fn call<M: RequestMethod>(
        &self,
        params: &M::Params,
    ) -> Result<M::Response, ClientError> {
        self.inner.connection.call::<M>(params, None).await
    }

    /// [`call`](Self::call) with this deadline instead of the default one.
    /// When it passes, an abortable method is sent `$/cancelRequest` and the
    /// call fails with [`ClientError::DeadlineExceeded`].
    pub async fn call_with_timeout<M: RequestMethod>(
        &self,
        params: &M::Params,
        timeout: Duration,
    ) -> Result<M::Response, ClientError> {
        self.inner.connection.call::<M>(params, Some(timeout)).await
    }

    /// Close the connection for every clone: pending calls fail with
    /// [`ClientError::Closed`]. Idempotent.
    pub async fn close(&self) -> Result<(), ClientError> {
        self.inner.connection.close().await
    }

    /// True once the connection ended, by either side.
    pub fn is_closed(&self) -> bool {
        self.inner.connection.is_closed()
    }

    /// True once an answer did not arrive in time. A connection can look open long
    /// after its server is gone, so new calls are better off on another one.
    pub fn is_overdue(&self) -> bool {
        self.inner.connection.is_overdue()
    }

    /// `server/read`. Verifies that the page covers the requested cursor and
    /// respects the journal limits advertised at initialization.
    pub async fn read_server(
        &self,
        params: &ReadServerParams,
    ) -> Result<ReadServerResponse, ClientError> {
        let page = self.call::<ServerRead>(params).await?;
        let limits = self
            .initialize_response()
            .limits
            .server
            .as_ref()
            .ok_or_else(|| {
                ClientError::Decode("server/read succeeded without advertised server limits".into())
            })?;
        page.validate_for(params, limits)
            .map_err(|error| ClientError::Decode(error.to_string()))?;
        Ok(page)
    }

    /// `process/start` without the first read. An id that is already in use is
    /// `alreadyExists`.
    pub async fn start_process(
        &self,
        params: &StartProcessParams,
    ) -> Result<StartProcessResponse, ClientError> {
        self.call::<ProcessStart>(&params.clone().into()).await
    }

    /// Start a process, wait for it and read its first page, in one message.
    ///
    /// The call can be repeated with the same params, also over a new
    /// connection, when its answer was lost. The process never runs twice, and
    /// the page starts at the beginning of the output again. `notFound` with a
    /// reason then says that the process ran and can no longer be read:
    /// `daemonRestarted` or `expired`. Another command under the same id is
    /// `alreadyExists`.
    ///
    /// Fails with [`ClientError::DeadlineExceeded`] when the answer is 30
    /// seconds late. Dropping the call ends the wait and not the process.
    pub async fn start_and_read_process(
        &self,
        params: &StartProcessParams,
        read: FirstRead,
    ) -> Result<ReadProcessResponse, ClientError> {
        let response = self
            .call_waiting::<ProcessStart>(&params.clone().and_read(read), read.wait_ms)
            .await?;
        response.read.map(|read| *read).ok_or_else(|| {
            ClientError::Decode("process/start answered without the read it was sent".into())
        })
    }

    /// `process/read`. Repeating a read that names its `seriesId` gets the
    /// output of a lost answer again.
    ///
    /// Fails with [`ClientError::DeadlineExceeded`] when the answer is 30
    /// seconds late.
    pub async fn read_process(
        &self,
        params: &ReadProcessParams,
    ) -> Result<ReadProcessResponse, ClientError> {
        self.call_waiting::<ProcessRead>(params, params.wait_ms)
            .await
    }

    /// Wait until one of several processes is no longer running, without
    /// reading them.
    ///
    /// Fails with [`ClientError::DeadlineExceeded`] when the answer is 30
    /// seconds late.
    pub async fn wait_processes(
        &self,
        params: &WaitProcessesParams,
    ) -> Result<WaitProcessesResponse, ClientError> {
        self.call_waiting::<ProcessWait>(params, params.wait_ms)
            .await
    }

    /// `folder/wait`.
    ///
    /// Fails with [`ClientError::DeadlineExceeded`] when the answer is 30
    /// seconds late. Dropping the call ends the wait.
    pub async fn wait_folders(
        &self,
        params: &WaitFoldersParams,
    ) -> Result<WaitFoldersResponse, ClientError> {
        self.call_waiting::<FolderWait>(params, params.wait_ms)
            .await
    }

    /// A call that the daemon answers after at most `wait_ms` and its work.
    async fn call_waiting<M: RequestMethod>(
        &self,
        params: &M::Params,
        wait_ms: u64,
    ) -> Result<M::Response, ClientError> {
        self.call_with_timeout::<M>(params, Duration::from_millis(wait_ms) + WAIT_GRACE)
            .await
    }

    typed_calls! {
        /// `env/getIdle`.
        get_idle => EnvGetIdle;
        /// `fs/readFile`.
        read_file => FsReadFile;
        /// `fs/writeFile`.
        write_file => FsWriteFile;
        /// `fs/createDirectory`.
        create_directory => FsCreateDirectory;
        /// `fs/getMetadata`.
        get_metadata => FsGetMetadata;
        /// `fs/readDirectory`.
        read_directory => FsReadDirectory;
        /// `fs/remove`.
        remove => FsRemove;
        /// `fs/rename`.
        rename => FsRename;
        /// `fs/searchText`.
        search_text => FsSearchText;
        /// `fs/globFiles`.
        glob_files => FsGlobFiles;
        /// `fs/scan`.
        scan => FsScan;
        /// `folder/connect`.
        connect_folder => FolderConnect;
        /// `folder/list`.
        list_folders => FolderList;
        /// `folder/disconnect`.
        disconnect_folder => FolderDisconnect;
        /// `folder/scan`.
        scan_folder => FolderScan;
        /// `folder/readContent`.
        read_folder_content => FolderReadContent;
        /// `folder/listMissing`.
        list_missing_folder_content => FolderListMissing;
        /// `folder/writeContent`.
        write_folder_content => FolderWriteContent;
        /// `folder/apply`.
        apply_folder_changes => FolderApply;
        /// `process/write`.
        write_process => ProcessWrite;
        /// `process/terminate`.
        terminate_process => ProcessTerminate;
        /// `server/start`.
        start_server => ServerStart;
        /// `server/send`.
        send_server => ServerSend;
        /// `server/stop`.
        stop_server => ServerStop;
    }
}

impl std::fmt::Debug for DataClient {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DataClient")
            .field(
                "daemon_instance_id",
                &self.inner.initialize.daemon_instance_id,
            )
            .field("closed", &self.is_closed())
            .finish_non_exhaustive()
    }
}
