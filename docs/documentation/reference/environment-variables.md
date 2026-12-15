# Environment variables

This is the authoritative reference for environment variables read by
Lightspeed services, command-line tools, development helpers, tests, and
release automation. Variables are grouped by the component that owns them so
deployment configuration does not accidentally mix the Rust runtime with the
TypeScript Platform plane.

For configuration choices and examples, read
[Configure a deployment](../deployment/configuration.md).

Unless stated otherwise, an unset variable uses the listed default. A variable
marked **required** must be non-empty for the relevant component or role.
Secrets should be supplied by the deployment secret manager and must not be
committed to `.env` files.

The Rust server, CLI, evaluator, and Incus provider load a root `.env` file when
present. The environment daemon does not: it reads its command line and its
process environment only, because it usually starts in or above a directory
agents write to. The unified development supervisor inherits the caller's
environment and then applies the defaults from `scripts/dev/env.sh`.

| Namespace | Owner |
| --- | --- |
| `LIGHTSPEED_*` | Core runtime and shared client/deployment settings. Check the owning section because a few, such as `LIGHTSPEED_API_URL`, are client-side rather than server-side. |
| `LIGHTSPEED_PLATFORM_*` | TypeScript Platform management plane and its database. |
| `LIGHTSPEED_CONFIGURATOR_MCP_*` | Configurator MCP service. |
| `LIGHTSPEED_ENVD_*` | Environment daemon. |
| `OPENAI_*` / `ANTHROPIC_*` | Provider transport and live-test overrides. |
| `VITE_*` | Platform web UI build flags, read by Vite and compiled into the browser bundle. Never put secrets in them. |
| Unprefixed infrastructure names | Local Docker Compose only unless their component section says otherwise. |

## Core runtime

These variables configure `lightspeed-runtime`, including its HTTP API gateway,
Temporal worker, PostgreSQL stores, CAS, provider clients, and preprocessing.
They do not configure the TypeScript Platform backend.

### Gateway, Temporal, and storage

| Variable | Requirement/default | Purpose |
| --- | --- | --- |
| `LIGHTSPEED_POSTGRES_URL` | **Required**; falls back to `LIGHTSPEED_TEST_POSTGRES_URL` | PostgreSQL connection URL used by the runtime, migration commands, and schema diagnostics. Production must use this name. TLS is supported; use `sslmode=verify-full` for remote databases to verify the certificate and hostname. |
| `LIGHTSPEED_POSTGRES_AUTH_MODE` | `password` | `password` or `workload_identity`. With `workload_identity`, the Runtime logs in with a Microsoft Entra token using the [`AZURE_*` settings](#object-storage). The URL must name the identity as its user, hold no password, and set `sslmode=verify-full`. |
| `LIGHTSPEED_PG_UNIVERSE_ID` | **Required in `single` auth mode** | UUID of the sole universe in a single-tenant deployment. Not used to auto-create universes in multi-tenant modes. |
| `LIGHTSPEED_ROLES` | `gateway,environment-gateway,sessions,bots,code` | Roles this process runs, a comma-separated subset of `gateway` (private HTTP API plus a separate public bot webhook listener), `environment-gateway` (worker environment routes, the public daemon registration routes, the lifecycle reconciler that creates and closes provisioned environments, and the registered-environment sweep), `sessions` (session workflows plus the promise-repair reaper, the session-retention reaper, both every five minutes, and the hourly CAS blob sweeper), `bots`, `code` (isolated JavaScript execution; also `--roles`). Each worker role polls its own task queue with that subsystem's workflows, activities, and background loops. Environment gateway replicas require individual peer URLs and a shared gateway token. |
| `LIGHTSPEED_TASK_QUEUE` | `lightspeed-sessions` | Sessions task queue shared by the gateway and the `sessions` role. Deployments sharing a Temporal namespace must use distinct queues. |
| `LIGHTSPEED_TASK_QUEUE_BOTS` | `lightspeed-bots` | Task queue of the `bots` role (bot controllers, trigger fires, bot activities). |
| `TEMPORAL_ADDRESS` | `localhost:7233` | Temporal frontend address as `host:port` (also `--temporal-target`). An `http://` or `https://` URL is accepted too, and `https://` turns TLS on. The address names a host and port only: user information, a path, or a query is a startup error. Written without a port, a bare host uses `7233` and a URL the default port of its scheme (`80` or `443`). |
| `TEMPORAL_NAMESPACE` | `default` | Temporal namespace (also `--namespace`). |
| `TEMPORAL_TLS`, `TEMPORAL_TLS_*`, `TEMPORAL_API_KEY`, `TEMPORAL_API_KEY_FILE` | Unset: unencrypted, unauthenticated | TLS, client certificate, and API key for the Temporal connection. See [Temporal connection security](#temporal-connection-security). |
| `LIGHTSPEED_GATEWAY_BIND` | `127.0.0.1:18080` | Private HTTP API listener (`--bind`), started by the `gateway` role. Admit only trusted components and operators. |
| `LIGHTSPEED_PUBLIC_BIND` | `127.0.0.1:18082` | Bot webhook listener (`--public-bind`), started by the `gateway` role. Never serves `/api/v1`. |
| `LIGHTSPEED_ENVIRONMENT_GATEWAY_BIND` | `127.0.0.1:18083` | Environment daemon, worker and replica-peer listener (`--environment-bind`), started by `environment-gateway`. Never serves application API or public webhook routes. |
| `LIGHTSPEED_GATEWAY_MAX_REQUEST_BODY_BYTES` | `67108864` | Maximum gateway request body size in bytes. In `authenticated` mode the gateway reads an API body only after the request presented a valid configured API token; a request without one is answered HTTP 401 with its body unread. |
| `LIGHTSPEED_GATEWAY_MAX_BLOB_UPLOAD_BYTES` | `536870912` (512 MiB) | Largest body one streamed blob upload (`blobs/upload`) may carry. The body is spooled to a temporary file rather than held in memory, so this can exceed the general request limit; it needs that much free temporary disk per concurrent upload. Larger files are uploaded as parts of at most this size and joined with `blobs/compose`; the CLI uses 256 MiB parts (`--part-bytes`). |
| `LIGHTSPEED_PUBLIC_BASE_URL` | `http://{LIGHTSPEED_PUBLIC_BIND}` | Externally reachable URL for `/ingress/webhooks/bots/…` (`--public-base-url`). Hosted deployments should set it explicitly. This URL does not configure the environment gateway. |
| `LIGHTSPEED_ENVIRONMENT_PUBLIC_BASE_URL` | `http://{LIGHTSPEED_ENVIRONMENT_GATEWAY_BIND}` for loopback; otherwise it or registration URLs are required | Origin registered daemons dial and sign (`--environment-public-base-url`). Also supplies the local environment route default when this process runs `environment-gateway`; workers may override it with `LIGHTSPEED_ENVIRONMENT_GATEWAY_URL`. A non-loopback environment listener requires this or `LIGHTSPEED_ENVIRONMENT_REGISTRATION_URLS`. |
| `LIGHTSPEED_ENVIRONMENT_REGISTRATION_URLS` | Unset | Comma-separated further gateway URLs registered daemons may dial and sign (also `--environment-registration-urls`), for example a cluster-internal Service address such as `ws://lightspeed-environment-gateway.lightspeed.svc:18083/environments/connect`. Only each URL's origin counts; an entry without a WebSocket origin is a startup error. Read only by a process running `environment-gateway`. |
| `LIGHTSPEED_MCP_PRIVATE_NETWORKS` | Empty (`localhost,127.0.0.1,::1` in `dev.sh` profiles and `scripts/dev/env.sh`) | Comma-separated exact hostnames and CIDR ranges that outbound requests may reach on private networks: runtime MCP discovery and execution (where the MCP server record must also opt in with `allowPrivateNetwork`), MCP OAuth token refresh, and bot URL polls. The sign-in itself runs in the Platform and follows `LIGHTSPEED_PLATFORM_OAUTH_PRIVATE_NETWORKS`. A listed hostname is allowed wherever it resolves. A range admits any server, named by hostname or by IP, whose resolved address falls inside it; for example `10.0.0.0/8,172.16.0.0/12,192.168.0.0/16` covers the usual internal networks while leaving loopback and link-local addresses blocked. Plain HTTP is accepted only for a listed hostname or an address inside a listed range. Token refresh is decided for each URL separately, redirects included, and does not consult the record's opt-in: an authorization server is a different host from the MCP server it protects, so an internal one must be covered by the list in its own right. All other targets retain public-only HTTPS/SSRF policy. |
| `LIGHTSPEED_AUTH_MODE` | **Required** | `single` for private local development (no credential check, one configured universe for ordinary operations) or `authenticated` (configured API tokens with full deployment authority). |
| `LIGHTSPEED_SECRETS_MASTER_KEY` | Unset | Base64-encoded 32-byte AES key for encrypted secret values, including credentials and provider keys. Required before encrypted secret material can be persisted or resolved. Keep stable across restarts. |
| `LIGHTSPEED_BLOB_CACHE_BYTES` | `268435456` | Per-process CAS blob-cache budget. `0` disables the cache. |
| `LIGHTSPEED_CAS_SWEEP_GRACE_MS` | `604800000` (seven days) | Minimum time since a blob's last put or API admission before an unheld blob is eligible for collection; reads do not refresh it. `0` disables background collection. One elected `sessions` process examines up to 100,000 old catalog rows per universe per hourly pass in pages of at most 1,024 rows, resuming its cursor next time. Passes have a soft 10-minute budget between pages; database statements have a five-second timeout and a one-second lock timeout. `lightspeed-runtime cas-sweep [--dry-run]` runs one bounded pass; deletion yields to an active background leader. Profiles and uncommitted workflow handoffs do not retain blobs; a handoff stalled beyond grace may require resubmission. |
| `LIGHTSPEED_LLM_DEBUG_DUMPS` | `false` | Store every generation's raw provider request (credentials redacted) and raw response as unreferenced CAS blobs and log their refs at debug level. Nothing references the dumps, so they are collected after one grace period. Each request carries the whole context; leave this off outside debugging. |
| `LIGHTSPEED_ALLOW_UNLEDGERED_SCHEMA` | `false` | Allows runtime startup against externally managed Lightspeed tables without a migration ledger. It does not relax `migrate` or schema diagnostics. |
| `LIGHTSPEED_LOG_FORMAT` | `compact` | Log renderer: `compact`, `pretty`, or `json`. |
| `RUST_LOG` | Built-in service filter | Standard tracing filter override, for example `temporal_runtime=debug`. |

`LIGHTSPEED_UNIVERSE_AUTO_CREATE` is retired. Setting it is an error; create
universes explicitly through the deployment API or `lightspeed-runtime universe
create`.

Remove the retired `LIGHTSPEED_CONFIGURATOR_MCP_INTERNAL_TRUSTED_HEADER_URL`
from runtime configuration. A nonempty value prevents startup.

In authenticated mode, a token authenticates a trusted component with full
deployment authority. Universe resources select their UUID or handle in
`/api/v1/universes/{universe}/…`. Vault contents use `/api/v1/vaults/{vault}/…`,
where a universe's own vault is its UUID. Connection discovery and deployment
resources use their own paths. The HTTP API rejects `x-lightspeed-universe`. Any token
may supply `x-lightspeed-actor` for attribution. Single mode rejects credential
and actor headers and only serves its configured universe. See
[API keys and runtime tokens](../access-and-security/api-keys-and-service-access.md).

### Temporal connection security

With none of these variables set, the connection is
unencrypted and carries no credential, which suits only a Temporal frontend on
a private network that accepts such connections.

| Variable | Requirement/default | Purpose |
| --- | --- | --- |
| `TEMPORAL_TLS` | Unset | `true` or `false`. `true` connects over TLS and verifies the server certificate. Unset, TLS is on when any `TEMPORAL_TLS_*` variable or an API key is set, or when `TEMPORAL_ADDRESS` is an `https://` URL. `false` forces an unencrypted connection: together with a `TEMPORAL_TLS_*` variable or an `https://` address it is a startup error, and together with an API key it sends the key in the clear, so use it only where the link is encrypted by other means, such as a service-mesh sidecar. |
| `TEMPORAL_TLS_SERVER_CA_FILE` | Operating system trust store | PEM file of the CA certificates that issued the Temporal server certificate. When set, only these are trusted. |
| `TEMPORAL_TLS_SERVER_NAME` | Host in `TEMPORAL_ADDRESS` | Bare host name the server certificate is verified against, for a frontend reached through an address its certificate does not name. It is also sent as the request authority. |
| `TEMPORAL_TLS_CLIENT_CERT_FILE` | Unset | PEM file of the client certificate, with its chain, presented for mutual TLS. Needs `TEMPORAL_TLS_CLIENT_KEY_FILE`. |
| `TEMPORAL_TLS_CLIENT_KEY_FILE` | Unset | PEM file of the client certificate's private key, unencrypted. Needs `TEMPORAL_TLS_CLIENT_CERT_FILE`. |
| `TEMPORAL_API_KEY` | Unset | API key sent as a bearer credential with every Temporal request. A secret. Set this or `TEMPORAL_API_KEY_FILE`, not both. |
| `TEMPORAL_API_KEY_FILE` | Unset | File holding the API key; surrounding whitespace is ignored. |

A blank value counts as unset. The process refuses to start, naming the
variable, when the settings contradict each other (a client certificate without
its key, TLS switched on for an `http://` address), when a named file cannot be
read, or when a file does not hold what its variable needs (a private key where
a certificate is expected, an encrypted private key, an empty key file).

Certificate, key, and API key files are read once, when the process connects.
Restart the process after replacing one.

The runtime also accepts each file and TLS setting as a flag
(`--temporal-tls`, `--temporal-tls-server-ca-file`, `--temporal-tls-server-name`,
`--temporal-tls-client-cert-file`, `--temporal-tls-client-key-file`,
`--temporal-api-key-file`). The API key itself has no flag. Neither process
logs the key or the file contents; the runtime's startup line states only
whether TLS, a client certificate, and an API key are in use.

### Runtime API tokens

| Variable | Requirement/default | Purpose |
| --- | --- | --- |
| `LIGHTSPEED_API_TOKEN` | At least one token required in authenticated mode | Full-authority runtime credential, named `default`. At least 32 non-whitespace printable ASCII characters. |
| `LIGHTSPEED_API_TOKEN_FILE` | Alternative to inline value | Mounted secret file; strips one terminal LF or CRLF. |
| `LIGHTSPEED_API_TOKEN_<NAME>` | Optional additional named token | Lower-case suffix is the attribution name. Every token has the same authority. |
| `LIGHTSPEED_API_TOKEN_<NAME>_FILE` | Alternative to a named inline value | Mounted secret for that name. Duplicate names, duplicate secrets and conflicting sources fail startup. |

Tokens are loaded at startup. Rotation uses overlapping named tokens and a
restart after each configuration change. There is no database key provisioning.


### Default model and provider transport

The runtime does not read provider keys from its environment, and warns when
`OPENAI_API_KEY` or `ANTHROPIC_API_KEY` is set. Store each key with its
provider in the universe or in a shared vault attached to it; see
[Models and credentials](../using-lightspeed/models-and-credentials.md#understand-shared-vaults).

Model selections belong to each universe. Set **Agent runs** and
**Speech-to-text** under **Models → Defaults**, or use
[`lightspeed model defaults`](../using-lightspeed/cli.md#configure-universe-model-defaults),
or give many universes the same defaults with a
[template](../deployment/universe-templates.md). There is no deployment-wide
default model.
`LIGHTSPEED_CHAT_PROVIDER` and `LIGHTSPEED_CHAT_MODEL` are retired: setting
either prevents runtime startup. Remove them and save the intended complete
provider/API/model route in each universe that needs it.

| Variable | Requirement/default | Purpose |
| --- | --- | --- |
| `LIGHTSPEED_MODEL_CATALOG_FILES` | Unset: built-in data only | Comma-separated [model catalog files](../deployment/configuration.md#describe-models), applied in order after the built-in data. A directory reads its `*.yaml` files in name order. Read at startup; a missing or invalid file stops startup, as does a file that still sets `defaultModels`. |
| `OPENAI_BASE_URL` | `https://api.openai.com/v1` | Deployment fallback URL for the built-in `openai` provider, shared by Responses, Chat Completions, and audio transcription. Custom universe providers use their stored endpoint instead. |
| `OPENAI_ORG_ID` | Unset | Optional `OpenAI-Organization` header. |
| `OPENAI_PROJECT_ID` | Unset | Optional `OpenAI-Project` header. |
| `ANTHROPIC_BASE_URL` | `https://api.anthropic.com/v1` | Anthropic-compatible API base URL. |
| `ANTHROPIC_VERSION` | `2023-06-01` | Anthropic API version header. |
| `ANTHROPIC_BETA` | Unset | Comma-separated Anthropic beta headers. Anthropic provider-mode MCP requires `mcp-client-2025-11-20`; runtime MCP does not. Betas a request body needs, such as `thinking-binding-controls-2026-08-01` for `thinking.block_binding`, are added per request. |
| `LIGHTSPEED_ANTHROPIC_THINKING_PREFIX_MISMATCH` | `drop_block` | What Anthropic does with preserved thinking once content it was bound to has changed, for example an earlier image newly downscaled: `drop_block` continues without the affected reasoning; `error` fails the request. Use `error` in live suites that must catch unintended history edits. An Anthropic-compatible endpoint behind `ANTHROPIC_BASE_URL` must accept `thinking.block_binding` and its beta header. |

### Object storage

Blobs up to 64 KiB remain inline in PostgreSQL; larger blobs require object
storage. With the group absent, writes above that inline limit fail. Setting
any variable in the group activates validation, even if its value is empty.
Existing configurations default to S3; Azure must be selected explicitly.

| Variable | Requirement/default | Purpose |
| --- | --- | --- |
| `LIGHTSPEED_OBJECT_STORE_BACKEND` | `s3` | `s3` or `azure`. Azure settings require the explicit `azure` selection. |
| `LIGHTSPEED_OBJECT_STORE_BUCKET` | Required for S3 | S3 bucket for CAS payloads. Not accepted with Azure. |
| `LIGHTSPEED_OBJECT_STORE_ENDPOINT` | Provider default | Optional S3-compatible endpoint or Azure account endpoint. Azure endpoints must use HTTPS; HTTP is allowed only for loopback emulators. Do not include credentials or a SAS query in an Azure endpoint. |
| `LIGHTSPEED_OBJECT_STORE_REGION` | `us-east-1` | S3 region. |
| `LIGHTSPEED_OBJECT_STORE_PREFIX` | Unset | Key prefix inside the S3 bucket or Azure container. |
| `LIGHTSPEED_OBJECT_STORE_FORCE_PATH_STYLE` | `false` | Boolean path-style addressing override; use `true` for the local MinIO stack. |
| `AWS_ACCESS_KEY_ID` | Credential-chain dependent | S3 access key used when explicit object-store credentials are needed. |
| `AWS_SECRET_ACCESS_KEY` | Credential-chain dependent | S3 secret key. |
| `LIGHTSPEED_OBJECT_STORE_AZURE_ACCOUNT` | Required for Azure | Azure storage account name. |
| `LIGHTSPEED_OBJECT_STORE_AZURE_CONTAINER` | Required for Azure | Existing Blob container name. |
| `LIGHTSPEED_OBJECT_STORE_AZURE_AUTH_MODE` | Inferred from the static credential | `access_key`, `sas_token`, or `workload_identity`. Unset selects whichever single static credential is present. |
| `LIGHTSPEED_OBJECT_STORE_AZURE_ACCESS_KEY` | Required for `access_key` | Storage account access key. Supply through a Secret. Rejected with `workload_identity`. |
| `LIGHTSPEED_OBJECT_STORE_AZURE_SAS_TOKEN` | Required for `sas_token` | SAS token, with or without a leading `?`. Supply through a Secret; permit the read/write/list/delete operations the blob store uses. Rejected with `workload_identity`. |
| `AZURE_CLIENT_ID` | Required for `workload_identity` | Client ID of the federated Microsoft Entra identity. Blob storage and PostgreSQL in one process share these `AZURE_*` settings. |
| `AZURE_TENANT_ID` | Required for `workload_identity` | Tenant ID or domain name. |
| `AZURE_FEDERATED_TOKEN_FILE` | Required for `workload_identity` | Absolute path of the projected service account token. Read again for each token exchange, so rotation needs no restart. |
| `AZURE_AUTHORITY_HOST` | `https://login.microsoftonline.com` | Microsoft Entra authority for `workload_identity`. Must be HTTPS with no path, query, or credentials; a trailing slash is optional. |

Azure uses only the selected credential and never falls back to another one,
such as the Azure CLI, a node or VM identity, or a client secret. S3-only bucket,
region, and path-style settings are rejected with Azure. The `AZURE_*` variables
are read only where a setting selects `workload_identity`; they do not activate
object storage, change the backend, or change how a process logs in to PostgreSQL. That mode requires an HTTPS endpoint, even for loopback
addresses. Both backends use normal HTTPS certificate trust by default; no
certificate file is required for a server trusted by the container's CA roots.
Keep the backend, account/container, and existing objects consistent across
restarts: PostgreSQL records physical keys, not enough information to migrate
objects between backends or containers automatically.

### Audio preprocessing

These settings control the optional transcoder used by standalone
transcription. Select the transcription provider and model through the
universe's **Speech-to-text** default or an explicit `transcriptions/start`
model. Session input must already be transcribed; see
[the integration flow](../integrating-and-extending/api-and-typescript.md#transcribe-audio-before-submitting-session-input).

| Variable | Requirement/default | Purpose |
| --- | --- | --- |
| `LIGHTSPEED_AUDIO_TRANSCODER` | `none` | Set to `ffmpeg` to enable audio transcoding; `none` or unset disables it. |
| `LIGHTSPEED_FFMPEG_PATH` | `ffmpeg` | Executable used when the FFmpeg transcoder is enabled. |
| `LIGHTSPEED_AUDIO_TRANSCODE_TIMEOUT_MS` | `30000` | Positive transcoding timeout in milliseconds. Invalid/non-positive values fall back to the default. |

### Split environment routing

| Variable | Requirement/default | Purpose |
| --- | --- | --- |
| `LIGHTSPEED_ENVIRONMENT_GATEWAY_URL` | **Required unless the process runs `environment-gateway`** | Stable environment-gateway base URL used by workers and `gateway`-only processes for environment data routes. |
| `LIGHTSPEED_ENVIRONMENT_GATEWAY_TOKEN` | **Required for separate workers and whenever a peer URL is configured** | Shared deployment bearer token for worker and peer routing; also authenticates stream pairing tokens. All replicas must use the same value. |
| `LIGHTSPEED_ENVIRONMENT_GATEWAY_PEER_URL` | Unset; **required on every replica in a multi-replica gateway deployment** | This process's direct HTTP(S) origin, advertised in PostgreSQL for other gateways. Use the pod/host address and listener port, without a path, credentials, query, or fragment. A single gateway can omit it. |

A process running the `environment-gateway` role derives a local environment
route automatically. Every other process, including one that runs only the
`gateway` role, must provide both values.

The `environment-gateway` role serves worker routes, private peer endpoints,
and the public registration routes `/environments/connect` and
`/environments/data`. Replicas register their own direct peer URL in
`runtime_instances`, renew a 20-second lease every five seconds, and record
the owner and control connection ID on each registered environment. Workers
may reach any replica through the shared URL. A dial-back landing on another
replica is relayed to the process holding the worker connection.

Starting a replica leaves existing connections alone. Lease expiry invalidates
an owner; a process unable to renew closes its sockets and exits. Each
background lifecycle, display, and registered sweep loop has one advisory-lock
leader. The registered sweep runs every 30 seconds and also applies the
registration key's disconnect policy. Local ownership and route checks run
on lease renewal, every five seconds.

Use `/ready` to exclude draining or expired gateways from new traffic;
`/health` remains a liveness endpoint. Shutdown drains for up to ten seconds,
then closes control connections so daemons reconnect with their normal
backoff. Streams may be interrupted; gateway failover does not automatically
repeat tool operations.

Expose only the two public daemon routes through TLS on the host named by
`LIGHTSPEED_ENVIRONMENT_PUBLIC_BASE_URL`; keep `/environments/routes/` and
`/environments/peer/` private. The daemon refuses plain `ws://` toward
anything but loopback unless `LIGHTSPEED_ENVD_ALLOW_INSECURE_GATEWAY` is set,
and derives the data route from its connect URL.

Provider controllers are not configured through environment variables. Each
provider's controller endpoint, optional data route base, and optional
bearer credential are registered through
`deployment/environment-providers/put`; a credential is stored sealed with
`LIGHTSPEED_SECRETS_MASTER_KEY` and never returned. Without one, Lightspeed
sends no `Authorization` header to the provider.

## Rust CLI

These variables configure the `lightspeed` CLI, not the server. Command-line
flags override their corresponding environment values. `lightspeed chat` uses
the universe's default model unless `--provider`, `--api-kind`, and `--model`
are given together.

| Variable | Requirement/default | Purpose |
| --- | --- | --- |
| `LIGHTSPEED_API_URL` | Required unless a saved connection or `--api-url` supplies it | Lightspeed HTTP API base URL ending in `/api/v1`. Also used as the Platform backend's fallback gateway URL. |
| `LIGHTSPEED_API_TOKEN` | Unset | Token sent by the CLI to an authenticated runtime. |
| `LIGHTSPEED_API_TOKEN_FILE` | Alternative to the inline token | File containing a runtime key, Platform key, or workload token. The CLI rereads it for each HTTP request. The command-line equivalent is `lightspeed --token-file PATH …`. |
| `LIGHTSPEED_UNIVERSE` | Unset | Universe UUID or handle overriding saved selection, sent to the runtime as given. Runtime tokens may select any universe. |
| `LIGHTSPEED_CONFIG_DIR` | `$XDG_CONFIG_HOME/lightspeed`, otherwise `$HOME/.config/lightspeed` | Saved CLI connection metadata and protected owned credential files. |
| `LIGHTSPEED_CHAT_REASONING_EFFORT` | `high` | Default effort: `low`, `medium`, `high`, or `none`. Invalid values fall back to `high`. |
| `LIGHTSPEED_CHAT_MAX_TOKENS` | Unset | Optional positive integer maximum output-token setting for new sessions. |

`--connection NAME` selects a saved endpoint and credential together, ignoring
ambient connection variables. `--universe` overrides selection for one call.
See [Use Lightspeed from the terminal](../using-lightspeed/cli.md).

CLI options such as `--api-key-env`, `--private-key-env`, `--token-env`, and
`--client-secret-env` intentionally accept an arbitrary environment-variable
name. Those caller-chosen secret names are not Lightspeed configuration keys.

## Environment services

### Environment daemon

`lightspeed-envd` runs in one of two transports, or both. Passive: it listens
and Lightspeed (or a provider) dials it; it needs no identity or credential.
Outbound: given a gateway URL, it dials Lightspeed, proves an Ed25519 identity
it keeps in its state directory, and registers as an environment through a
registration key the first time. Every `LIGHTSPEED_ENVD_*` variable is removed
from the environment of each process and job the daemon starts.

| Variable | Requirement/default | Purpose |
| --- | --- | --- |
| `LIGHTSPEED_ENVD_LISTEN` | `127.0.0.1:19091` unless a gateway URL is set | WebSocket listener for the passive transport: `host:port` (or `tcp://host:port`) for TCP, or `unix:///absolute/path` for a Unix socket only the daemon's user can connect to. Set it explicitly to listen while also registering outbound. |
| `LIGHTSPEED_ENVD_GATEWAY_URL` | Unset | Public connect route to dial, `wss://<host>/environments/connect`, or another URL in the gateway's `LIGHTSPEED_ENVIRONMENT_REGISTRATION_URLS`. Plain `ws://` is accepted only toward loopback unless `LIGHTSPEED_ENVD_ALLOW_INSECURE_GATEWAY` is set. |
| `LIGHTSPEED_ENVD_ALLOW_INSECURE_GATEWAY` | `false` | Accept a plain `ws://` gateway URL toward a non-loopback host, such as a cluster-internal service inside one trusted network (also `--allow-insecure-gateway`). The registration key and every data stream then cross that network in the clear. Refused without a gateway URL. The discovery URL derived from such a gateway is plain `http://` and only named in mismatch reports, so `LIGHTSPEED_ENVD_AUTO_UPGRADE` with an insecure gateway needs an explicit HTTPS `LIGHTSPEED_ENVD_DISCOVERY_URL`. |
| `LIGHTSPEED_ENVD_ON_CLOSED` | `exit` | What a registered daemon does once its environment is closed (also `--on-closed`): `exit` ends the process with status 4; `park` stops registering and listening, logs once, keeps open data connections until it is stopped, and exits with status 0 on `SIGTERM` or `SIGINT`. Use `park` under a supervisor that restarts on every exit, such as a Kubernetes pod, so a spent identity is not restarted forever. Applies both to a close while connected and to a closed identity's refused registration; a superseded daemon always exits with status 5. Refused without a gateway URL. |
| `LIGHTSPEED_ENVD_DISCOVERY_URL` | `https://<gateway-host>/.well-known/lightspeed-envd` | Override the deployment discovery document used by `lightspeed-envd upgrade` and automatic protocol-mismatch upgrades. Must use HTTPS, except that HTTP is accepted toward loopback for development. |
| `LIGHTSPEED_ENVD_AUTO_UPGRADE` | `false` | Opt a registered outbound daemon into installing and re-executing the build in the deployment discovery document when the gateway challenges it with a different protocol number. Accepts boolean values including `1`/`0`; automatic upgrade is attempted once for each protocol version the gateway names. It replaces the executable in place, so leave it off on a read-only root filesystem and in containers, and roll out a new image instead. |
| `LIGHTSPEED_ENVD_REGISTRATION_KEY` | Unset | Registration key admitting a first-seen daemon identity. Read once and dropped from the process environment, and sent to the gateway only until the first admission; on Linux the initial environment stays readable through `/proc` to commands the daemon starts, so use the file form for untrusted workloads. |
| `LIGHTSPEED_ENVD_REGISTRATION_KEY_FILE` | Unset | File holding the registration key; mutually exclusive with the direct form. The daemon sends it only until its first admission, so the file can be deleted once the receipt appears, or stay mounted as a Kubernetes Secret. File and transfer operations never address the file while it exists, under any name that reaches it. When its directory is a mount of its own, as a Secret volume is, they refuse that whole volume, unless the volume also holds the working directory or the filesystem root; keep the key in a directory of its own. Commands can still read the file when the daemon's user can. |
| `LIGHTSPEED_ENVD_REGISTRATION_NAME` | Unset | Display-name hint recorded on the environment at first registration; ignored on later connections, so rename the environment in Lightspeed instead. At first registration it also selects an environment declared under the key with this name, which the daemon then becomes. An out-of-bounds value refuses admission. |
| `LIGHTSPEED_ENVD_REGISTRATION_METADATA` | Unset | JSON object of string correlation metadata (at most 32 entries; keys up to 64 bytes, values up to 256; the `lightspeed.` prefix is reserved), recorded at first registration only. Descriptive only. |
| `LIGHTSPEED_ENVD_REGISTRATION_RECEIPT` | Unset | Path the daemon writes `{environmentId, daemonId, controlConnectionId, identityMode, admission}` to once admitted; `identityMode` is `persistent` or `ephemeral`, and `admission` is `created` or `reconnected`. The daemon refuses to start when the path is not writable and exits when writing it fails. |
| `LIGHTSPEED_ENVD_CA_FILE` | Unset | PEM bundle of additional TLS trust anchors for a gateway behind a private CA. |
| `LIGHTSPEED_ENVD_CWD` | Current directory | Default working directory of commands, jobs, and relative tool paths. |
| `LIGHTSPEED_ENVD_FS_ROOT` | Native filesystem root containing the working directory | Filesystem boundary of file, search, scan, and transfer operations and of every command's working directory. Paths stay absolute in the machine's own namespace; the root is not a chroot, and it does not confine what commands can access. Under any root, these operations refuse the daemon's state directory, the registration key file, and on Linux the `/proc` and `/sys` filesystems. |
| `LIGHTSPEED_ENVD_STATE_DIR` | `$XDG_STATE_HOME/lightspeed-envd`, else `$HOME/.local/state/lightspeed-envd` | Durable daemon state directory, created with mode `0700`; a relative path resolves under the working directory. Holds the daemon key (`daemon-key`, mode `0600`), job records and output, process spawn records, and the transfer journal. File and transfer operations never address it, wherever it lives. The daemon refuses to start when the default would lie inside the working directory; set this variable explicitly in that case. Keep it on storage that survives the intended restarts. Deleting identity state causes a new registration and does not clean up the old environment; deleting the directory also removes its job history. |

Identity mode (persistent or ephemeral) is not daemon configuration: it is
the registration key's policy, minted with
`lightspeed environment registration-keys create` or on the Platform Environments
page. A closed environment's daemon identity is spent. The daemon never
generates a new identity on its own, and its exit status says why it stopped:

| Status | Meaning |
| --- | --- |
| `0` | Deliberate shutdown on `SIGTERM` or `SIGINT`; a registered daemon tells the gateway first. |
| `1` | An unexpected failure. |
| `2` | Local configuration, state directory, or receipt-file error. |
| `3` | The gateway refused registration for good, or speaks another protocol version and no automatic upgrade succeeded. |
| `4` | The environment was closed; the identity is spent. With `LIGHTSPEED_ENVD_ON_CLOSED=park`, the daemon parks instead and exits with `0` once stopped. |
| `5` | Another process with the same daemon identity connected and won; the log names the identity. Run one daemon per state directory. |

Disconnects, missed heartbeats, and retryable refusals never end the process:
the daemon reconnects with backoff. It treats a control connection that
receives nothing for three heartbeat intervals as dead.

Run `lightspeed-envd upgrade` to install the build currently named by the
deployment. It uses `LIGHTSPEED_ENVD_DISCOVERY_URL` when set, otherwise derives
the well-known HTTPS URL from `LIGHTSPEED_ENVD_GATEWAY_URL`. The daemon streams
the target-specific archive with a size limit, verifies its SHA-256 checksum,
runs the candidate's `--print-build`, and checks its version, commit, target,
and protocol before atomically replacing the current executable. The command
prints manual installation commands instead when the executable directory is
not writable. `LIGHTSPEED_ENVD_CA_FILE` supplies additional trust roots to both
gateway WebSockets and upgrade downloads.

Automatic upgrade applies only to registered outbound daemons and only to a
protocol mismatch—not ordinary commit drift. After replacement it re-executes
the original executable path with the same arguments, preserving the working
directory, process ID, state directory, and daemon identity. A marker records
the protocol version the upgrade targeted, so a stale discovery document cannot
cause an upgrade loop. Network failures and server errors while fetching the
discovery document or archive are retried; a checksum, build-fact, or protocol
mismatch in the candidate ends the daemon with status 3.

`./dev.sh full` and `./dev.sh runtime` also start one daemon on the developer
machine (opt out with `./dev.sh --no-envd` or `LIGHTSPEED_DEV_ENVD=off`):
listening on
`LIGHTSPEED_ENVD_LISTEN` (default `127.0.0.1:19091`), working directory
`LIGHTSPEED_DEV_ENVD_CWD` (default `.lightspeed-dev/envd/workspace`, git-
ignored). It is not registered anywhere automatically; the Platform
Environments page offers **Attach local daemon** (an external environment,
no provider) with the endpoint prefilled through
`LIGHTSPEED_PLATFORM_DEV_ENVD_ENDPOINT`, which the dev supervisor sets for the
Platform process. Provider-backed provisioning (Incus) is not available on
machines without Incus.

### Incus provider

| Variable | Requirement/default | Purpose |
| --- | --- | --- |
| `LIGHTSPEED_INCUS_PROVIDER_CONFIG` | **Required unless `--config` is supplied** | Path to the provider's JSON configuration. Incus credentials, templates, network policy, and ingress settings live in that file rather than separate environment variables. |

## Platform backend

These variables configure the TypeScript management API/web server under
`platform/backend`. Its database and authentication are separate concerns from
the Rust runtime database and gateway authentication. For provider setup and
acceptance checks, follow [Company sign-in (SSO)](../access-and-security/single-sign-on.md).

| Variable | Requirement/default | Purpose |
| --- | --- | --- |
| `LIGHTSPEED_PLATFORM_API_TOKEN`, `LIGHTSPEED_PLATFORM_API_TOKEN_FILE` | Unset | Backend runtime token, inline or mounted file. Configure the same secret on the runtime. Interactive calls name the universe and actor after Platform checks. Supply only one form. |
| `LIGHTSPEED_PLATFORM_DATABASE_URL` | **Required** | Platform PostgreSQL connection URL. |
| `LIGHTSPEED_PLATFORM_DATABASE_AUTH_MODE` | `password` | `password` or `workload_identity`. With `workload_identity`, the Platform logs in with a Microsoft Entra token using the [`AZURE_*` settings](#object-storage). The URL must name the identity as its user, hold no password, and set `sslmode=verify-full`. |
| `LIGHTSPEED_PLATFORM_AUTH_SECRET` | **Required** | Better Auth signing/encryption secret. Use a strong, stable deployment secret. |
| `LIGHTSPEED_PLATFORM_BASE_URL` | `http://localhost:3000` (`http://localhost:5173` under `dev.sh`) | Public Platform origin used by authentication, CLI device approval, MCP sign-in callbacks (`/api/oauth/callback`), and trusted-origin checks. |
| `LIGHTSPEED_PLATFORM_TRUSTED_ORIGINS` | Empty list | Comma-separated additional browser origins accepted by Better Auth. The development supervisor supplies both `http://127.0.0.1:5173` and `http://localhost:5173`. |
| `LIGHTSPEED_PLATFORM_OAUTH_PRIVATE_NETWORKS` | Empty (`localhost,127.0.0.1,::1` in the `dev.sh` full profile) | Comma-separated hostnames, IP addresses, and CIDR ranges that MCP sign-in may reach on private networks. The Platform discovers the authorization server, registers its client, and exchanges the code; each request resolves its host and refuses loopback, private, link-local, unique-local, shared (CGNAT), unspecified, and multicast addresses unless the host or address is listed. A listed hostname is allowed wherever it resolves; a range admits a server whose resolved address falls inside it, over HTTPS. Plain HTTP is narrower than in the runtime: it needs the hostname listed by name, or a URL with a literal IP address inside a listed range, so a range alone never admits `http://` to a named host. Redirects are refused. The list applies to every sign-in in the deployment, whatever the MCP server record's **Allow private-network egress** setting says: any member who may configure MCP servers can make the Platform contact a listed destination, and sign-in discovery returns parts of what it fetched. List only the specific MCP and authorization hosts, not broad ranges. The runtime's later token refresh follows `LIGHTSPEED_MCP_PRIVATE_NETWORKS`, so an internal authorization server belongs in both lists, and if it is reached over plain HTTP, by its hostname in this one. |
| `PORT` | `3000` | Platform HTTP listen port. |
| `LIGHTSPEED_PLATFORM_ADMIN_EMAIL` | Unset | Seeds an emergency local admin with the password when the users table is empty. Also designates an existing local password admin as emergency access, without elevating roles or resetting its password. |
| `LIGHTSPEED_PLATFORM_ADMIN_PASSWORD` | Unset | Bootstrap administrator password. Applied only with the email and only while the users table is empty. |
| `LIGHTSPEED_PLATFORM_PASSWORD_SIGN_IN` | `break-glass` with OIDC; `local` without | `break-glass` permits only designated local emergency admins; `off` disables password sign-in and changes. `local` is rejected with OIDC. |
| `LIGHTSPEED_PLATFORM_API_KEY_DEFAULT_EXPIRY_DAYS` | `365` | Default user/service-user key lifetime, capped by the maximum. |
| `LIGHTSPEED_PLATFORM_API_KEY_MAX_EXPIRY_DAYS` | Unset | Maximum key lifetime. Unset means no maximum, and keys may be created without expiry when chosen explicitly; set, it also refuses keys without expiry. Both expiry settings accept 1–3650 days. |
| `LIGHTSPEED_PLATFORM_SESSION_IDLE_DAYS` | `30` | Local browser and CLI session inactivity lifetime, from 1 to 365 days. |
| `LIGHTSPEED_PLATFORM_SESSION_MAX_DAYS` | `90` | Absolute local browser and CLI session lifetime, from 1 to 3,650 days. Company sign-in uses its own admission window. |
| `LIGHTSPEED_PLATFORM_FEDERATION_FILE` | Unset | Path to the YAML workload federation file, read at Platform startup: trusted issuers, [enrollment rules](../deployment/configuration.md#enroll-organizations-with-workload-identity), and [deployment workloads](../deployment/configuration.md#manage-shared-vaults-and-templates-from-a-pipeline). An invalid file fails startup. |
| `LIGHTSPEED_PLATFORM_OIDC_ISSUER` | Unset | Exact OIDC issuer. Setting any OIDC variable enables configuration validation; incomplete configuration fails startup. HTTPS is required except loopback HTTP for development. |
| `LIGHTSPEED_PLATFORM_OIDC_DISCOVERY_URL` | `<issuer>/.well-known/openid-configuration` | Metadata URL override, including providers with a separate discovery path. Must describe the exact issuer. HTTPS except loopback HTTP. |
| `LIGHTSPEED_PLATFORM_OIDC_CLIENT_ID` | Required with OIDC | Confidential application client ID. |
| `LIGHTSPEED_PLATFORM_OIDC_CLIENT_SECRET` | Required with OIDC | Client secret used by the server's code exchange. |
| `LIGHTSPEED_PLATFORM_OIDC_SCOPES` | `openid profile email` | Whitespace-separated scopes. Must include `openid`; `offline_access` is rejected. |
| `LIGHTSPEED_PLATFORM_OIDC_GROUPS_CLAIM` | `groups` | Exact claim name holding one string or an array of strings; no splitting or group-name parsing. |
| `LIGHTSPEED_PLATFORM_OIDC_USER_GROUP` | Required with OIDC | Exact ordinary application-admission entitlement. |
| `LIGHTSPEED_PLATFORM_OIDC_ADMIN_GROUP` | Required with OIDC | Exact Platform admin entitlement, sufficient by itself and distinct from the ordinary value. |
| `LIGHTSPEED_PLATFORM_OIDC_CLAIMS_TOKEN` | `id` | Read entitlements from the verified ID token, or `access` for a separately verified JWT access token. Identity always requires an ID token. |
| `LIGHTSPEED_PLATFORM_OIDC_RESOURCE` | Unset | Optional resource parameter sent to the authorization endpoint. |
| `LIGHTSPEED_PLATFORM_OIDC_AUDIENCE` | Required when claims token is `access` | Expected JWT access-token audience; separate from resource selection. |
| `LIGHTSPEED_PLATFORM_OIDC_AUTO_SIGN_IN` | `true` with OIDC | Automatically start company sign-in on unauthenticated app visits and session expiry. `false` waits for a click. Explicit `/app/login` remains manual. Restart the Platform and refresh the browser after changes; no frontend rebuild is needed. |
| `LIGHTSPEED_PLATFORM_OIDC_SESSION_MAX_AGE_SECONDS` | `28800` | Absolute session lifetime with OIDC, including emergency sessions. Integer from 60 to 86400; requests cannot extend it. |
| `LIGHTSPEED_PLATFORM_OIDC_AUTO_CREATE` | `true` with OIDC | Create an account at sign-in for an entitled person with no matching record. `false` admits only [provisioned](../access-and-security/company-user-provisioning.md) or existing accounts. Independent of the binding mode. |
| `LIGHTSPEED_PLATFORM_OIDC_BINDING_MODE` | `exact` | How a first sign-in from the configured issuer claims an `unbound` [provisioned user](../access-and-security/company-user-provisioning.md#how-a-provisioned-user-signs-in). `exact` never claims one; provision the issuer and subject instead. `email` matches the provisioned email, ignoring case, and refuses `email_verified: false`; a token without `email_verified` is accepted, so use it only with a provider whose emails you trust. `claim` matches the binding claim to the external ID and refuses later sign-ins whose value changes. Bound users always match on issuer and subject. |
| `LIGHTSPEED_PLATFORM_OIDC_BINDING_CLAIM` | Required when binding mode is `claim` | Exact ID-token claim whose value must equal the provisioned external ID, case-sensitive. Use an immutable directory attribute. |
| `LIGHTSPEED_PLATFORM_GITHUB_CLIENT_ID` | Unset | GitHub login client ID. GitHub login is enabled only when both GitHub variables are present and OIDC is absent. |
| `LIGHTSPEED_PLATFORM_GITHUB_CLIENT_SECRET` | Unset | GitHub login client secret. |
| `LIGHTSPEED_API_URL` | Unset | Runtime endpoint used with the Platform API token. Per-universe overrides must match it exactly. |
| `LIGHTSPEED_PLATFORM_REQUEST_TIMEOUT_MS` | `1800000` (30 minutes) | Time allowed to receive one HTTP request, including a binary upload part. Set this to accommodate the slowest expected connection. The ingress must also allow the part body and keep the compose connection open while storage assembles the file. |
| `LIGHTSPEED_PLATFORM_WORKSPACE_UPLOAD_MAX_BYTES` | `1099511627776` (1 TiB) | Total file content allowed in one workspace upload, from 1 byte to 1 TiB. The web UI reads this limit from the workspace tree. File bytes travel separately in binary parts. The Runtime setting `LIGHTSPEED_GATEWAY_MAX_BLOB_UPLOAD_BYTES` and ingress limits must admit each part (256 MiB for large browser uploads). |
| `LIGHTSPEED_PLATFORM_WORKSPACE_UPLOAD_MAX_ENTRIES` | `10000` | Files and folders one workspace upload may contain, from 1 to 1,000,000. |
| `LIGHTSPEED_PLATFORM_CONTENT_SECURITY_POLICY` | `img-src 'self' data: blob:; connect-src 'self'; frame-ancestors 'none'` | `Content-Security-Policy` header sent with the web UI's pages under `/app`. The default allows images only from the Platform's origin and `data:`/`blob:` URLs, allows requests only to the Platform's origin, and forbids framing; scripts and styles are not restricted. Set a full policy to replace it, or an empty value to send none. |
| `LIGHTSPEED_PLATFORM_DEV_ENVD_ENDPOINT` | unset | Development only: `lightspeed-envd` endpoint offered as the default when registering an external environment. Set by `./dev.sh`; never in deployed configuration. |
| `LIGHTSPEED_PLATFORM_DEV_SEED` | `false` (`true` in the authenticated full dev profile) | Development only: ensure the Test universe and Admin, Operator, Contributor, Viewer logins at startup. New logins share the bootstrap Admin password; existing passwords are preserved. |

### Platform settings

A Platform Admin can set these under **Admin → Platform → Settings**. An
environment variable locks its setting to the supplied value. With the variable
unset, Platform uses the saved value or the built-in default shown below.
An organization-specific universe limit takes precedence over the deployment's
default limit.

| Variable | Built-in default | Purpose |
| --- | --- | --- |
| `LIGHTSPEED_PLATFORM_PERSONAL_ORGANIZATIONS` | `true` | Provision a personal organization for each admitted user. |
| `LIGHTSPEED_PLATFORM_PERSONAL_UNIVERSE_QUOTA` | `25` | Default universe limit for personal organizations. Accepts 0 to 100,000. |
| `LIGHTSPEED_PLATFORM_SHARED_UNIVERSE_QUOTA` | `100` | Default universe limit for shared organizations. Accepts 0 to 100,000. |
| `LIGHTSPEED_PLATFORM_REGISTRATION_KEYS_ADMIN_ONLY` | `false` | Let only Organization Admins (and Platform Admins) create, rotate and declare environment registration keys, the operations that return a secret. Operators can still list, edit and revoke keys. |

### Saved CLI connections

The unified `lightspeed` CLI stores runtime and Platform connections under
`LIGHTSPEED_CONFIG_DIR`, or `$XDG_CONFIG_HOME/lightspeed` /
`$HOME/.config/lightspeed`. `connect login --url` and `connect add --url` select the
deployment; `--connection` chooses a saved connection. The Node SDK
`createClientFromConnection` and Python `AsyncLightspeedClient.from_connection`
use the same configuration directory unless one is supplied explicitly.
See [CLI connections](../using-lightspeed/cli.md) and
[SDK connection reuse](../integrating-and-extending/api-and-typescript.md#reuse-a-saved-cli-connection).

## Configurator MCP

Clients connect to Configurator with a restricted Platform API key. The full
and platform development profiles start Configurator in authenticated mode against
Platform at port 3000. Do not give an agent a runtime infrastructure token.
The defaults below describe standalone service startup.

| Variable | Requirement/default | Purpose |
| --- | --- | --- |
| `LIGHTSPEED_AUTH_MODE` | `single` | `single` (private development, no identity headers) or `authenticated` (bearer credential forwarded upstream). Must match the upstream gateway. |
| `LIGHTSPEED_CONFIGURATOR_MCP_BIND_HOST` | `127.0.0.1` | HTTP bind host. |
| `LIGHTSPEED_CONFIGURATOR_MCP_BIND_PORT` | `18081` | HTTP bind port. |
| `LIGHTSPEED_CONFIGURATOR_MCP_API_URL` | `http://127.0.0.1:18080/api/v1` | Upstream HTTP API base URL. Managed agent use targets Platform; the development launcher supplies its `/api/v1` endpoint at port 3000 by default. |
| `LIGHTSPEED_CONFIGURATOR_MCP_ALLOWED_HOSTS` | Loopback hosts | Comma-separated HTTP `Host` allow-list; **required** when binding beyond loopback. |
| `LIGHTSPEED_CONFIGURATOR_MCP_ALLOWED_ORIGINS` | Empty list | Comma-separated browser `Origin` allow-list. |
| `LIGHTSPEED_CONFIGURATOR_MCP_MAX_BODY_BYTES` | `67108864` | Maximum MCP JSON request size. |
| `LIGHTSPEED_CONFIGURATOR_MCP_UPSTREAM_TIMEOUT_MS` | `60000` | Per-probe and per-tool upstream timeout. |
| `LIGHTSPEED_CONFIGURATOR_MCP_SHUTDOWN_TIMEOUT_MS` | `10000` | Grace period before open HTTP connections are closed. |

## Local development

`./dev.sh` and the helpers under `scripts/dev/` provide development-only defaults.
Never reuse their credentials in a deployed environment.

### Supervisor overrides

| Variable | Default | Purpose |
| --- | --- | --- |
| `LIGHTSPEED_AUTH_MODE` | `authenticated` | Both `full` and `runtime` configure a CLI token and connection handoff; full also configures a Platform token when needed. Explicit `single` remains supported for runtime-only local use. |
| `PORT` | `3000` | Platform backend port. |
| `LIGHTSPEED_CONFIGURATOR_MCP_BIND_PORT` | `18081` | Configurator port used by the supervisor. |

The supervisor also honors runtime, Platform, and Configurator variables
documented above.

The `full` and `runtime` development profiles store `OPENAI_API_KEY` and
`ANTHROPIC_API_KEY` from `.env` in the shared vault `development` and attach it
to the development universe. When the Platform development seed runs and the
vault holds a key but has no rule, the seed makes it required for every
Platform universe.
They warn when neither key is set: they still start, and provider
API keys can be added per universe from the Platform UI (**Models → Add provider**); the Sessions view shows a banner until a usable key exists.
Provider credentials are separate from runtime API tokens.

### Web UI debug mode

Vite reads these from the environment or from `platform/web/.env.local`
(git-ignored) when the dev server starts or a build runs, and compiles them into
the browser bundle. Restart the dev server after a change.

| Variable | Default | Purpose |
| --- | --- | --- |
| `VITE_ENABLE_DEBUG_MODE` | Unset (off) | `true`, `1`, `yes` or `on` enables the web UI debug toolbar (Ctrl+D) with its element feedback picker and the design-token editor at `/debug/design-configuration`. Development only; leave it unset in deployed builds. |

### Docker infrastructure

| Variable | Default | Purpose |
| --- | --- | --- |
| `COMPOSE_PROJECT_NAME` | `lightspeed-dev` | Compose project name. |
| `POSTGRES_IMAGE` | `postgres:17` | PostgreSQL image. |
| `POSTGRES_CONTAINER_NAME` | `lightspeed-postgres` | PostgreSQL container name. |
| `POSTGRES_USER` | `lightspeed` | Local database user. |
| `POSTGRES_PASSWORD` | `lightspeed` | Local database password. |
| `POSTGRES_DB` | `lightspeed` | Rust runtime database name. |
| `LIGHTSPEED_PLATFORM_POSTGRES_DB` | `lightspeed_platform` | Platform database name on the same local PostgreSQL server. |
| `POSTGRES_PORT` | `15432` | Host PostgreSQL port. |
| `PGADMIN_IMAGE` | `dpage/pgadmin4:8` | pgAdmin image. |
| `PGADMIN_CONTAINER_NAME` | `lightspeed-pgadmin` | pgAdmin container name. |
| `PGADMIN_DEFAULT_EMAIL` | `admin@lightspeed.dev` | Local pgAdmin account. |
| `PGADMIN_DEFAULT_PASSWORD` | `lightspeed` | Local pgAdmin password. |
| `PGADMIN_PORT` | `15080` | Host pgAdmin port. |
| `MINIO_IMAGE` | `chainguard/minio:latest` | MinIO server image. |
| `MINIO_MC_IMAGE` | `chainguard/minio-client:latest` | MinIO client image. |
| `MINIO_CONTAINER_NAME` | `lightspeed-minio` | MinIO container name. |
| `MINIO_ROOT_USER` | `minioadmin` | Local MinIO access key. |
| `MINIO_ROOT_PASSWORD` | `minioadmin` | Local MinIO secret key. |
| `MINIO_API_PORT` | `29000` | Host MinIO API port. |
| `MINIO_CONSOLE_PORT` | `29001` | Host MinIO console port. |
| `TEMPORAL_IMAGE` | `temporalio/admin-tools:latest` | Local Temporal development-server image. |
| `TEMPORAL_CONTAINER_NAME` | `lightspeed-temporal` | Temporal container name. |
| `TEMPORAL_PORT` | `7233` | Host Temporal frontend port. |
| `TEMPORAL_UI_PORT` | `8233` | Host Temporal UI port. |

`scripts/dev/env.sh` derives and exports the runtime and Platform connection URLs from
these values. The two databases are intentionally separate because their
independent migration systems contain overlapping table names. The script also
supplies a fixed local `LIGHTSPEED_SECRETS_MASTER_KEY`; that key is public
development material and is unsafe for any shared or production deployment.
The key encodes `lightspeed-local-dev-master-key!`; changing it requires
resetting local encrypted state. It also exports
`LIGHTSPEED_MCP_PRIVATE_NETWORKS=localhost,127.0.0.1,::1` unless the variable is
already set, matching the `dev.sh` profiles, so live tests that call loopback MCP
servers work from a sourced shell.

## Tests and evaluations

These variables opt into external integration tests or select live-provider
fixtures. Ordinary unit tests do not require them.

| Variable | Purpose |
| --- | --- |
| `LIGHTSPEED_TEST_POSTGRES_URL` | PostgreSQL URL for Rust live store/runtime tests and the development fallback. |
| `LIGHTSPEED_TEST_ENVD_BINARY` | Absolute path to the extracted Windows envd executable, set by release acceptance. Windows live fixtures otherwise use Cargo's built executable; an invalid override fails the tests. |
| `LIGHTSPEED_TEST_ACP_ARGV` | Required by the [installed ACP adapter tests](../development/testing-and-evaluation.md#test-acp-sessions). Set it to the command and arguments for an authenticated adapter as a JSON array, for example `["opencode","acp"]`. |
| `LIGHTSPEED_PLATFORM_MIGRATION_TEST_URL` | Scratch PostgreSQL URL used by the Platform empty-install and upgrade migration test. |
| `OPENAI_API_KEY`, `ANTHROPIC_API_KEY` | Provider keys for live suites and evaluations. Hosted runtime live suites store them in a test-owned shared vault, `live-tests`. |
| `LIGHTSPEED_OPENAI_MODEL` | First-choice model override in hosted runtime live tests. |
| `OPENAI_LIVE_MODEL` | Shared fallback model for OpenAI live suites. |
| `OPENAI_RESPONSES_MODEL` | OpenAI Responses live-test model. |
| `OPENAI_RESPONSES_WEB_SEARCH_MODEL` | Web-search-specific Responses model; falls back to the Responses live model. |
| `OPENAI_RESPONSES_COMPACTION_MODEL` | Responses compaction live-test model. |
| `OPENAI_RESPONSES_PROMPTS_MODEL` | Responses prompts live-test model. |
| `OPENAI_COMPLETIONS_API_KEY` | Credential override for OpenAI-compatible Completions tests; falls back to `OPENAI_API_KEY`. |
| `OPENAI_COMPLETIONS_BASE_URL` | Base URL override for Completions tests; falls back to `OPENAI_BASE_URL`. |
| `OPENAI_COMPLETIONS_MODEL` | Completions live-test model. |
| `DEEPSEEK_API_KEY` | Credential for ignored DeepSeek compatibility and endpoint-routing live tests. |
| `DEEPSEEK_BASE_URL` | DeepSeek live-test endpoint; defaults to `https://api.deepseek.com`. |
| `DEEPSEEK_COMPLETIONS_MODEL` | DeepSeek live-test model; defaults to `deepseek-v4-pro`. |
| `OPENAI_AUDIO_TRANSCRIPTION_MODEL` | Audio transcription live-test model; defaults to `gpt-4o-transcribe`. |
| `OPENAI_AUDIO_TRANSCRIPTION_FIXTURE` | Repository-relative local audio fixture; overrides the remote fixture URL. |
| `OPENAI_AUDIO_TRANSCRIPTION_FIXTURE_URL` | Remote audio fixture URL. |
| `OPENAI_AUDIO_TRANSCRIPTION_EXPECT` | Optional case-insensitive text expected in the transcription. |
| `ANTHROPIC_LIVE_MODEL` | Shared fallback model for Anthropic live suites (default `claude-opus-5`). |
| `ANTHROPIC_MESSAGES_MODEL` | Anthropic Messages live-test model (default `claude-opus-5`). |
| `ANTHROPIC_PRESERVED_THINKING_MODEL` | Model for the Anthropic history-edit live test; must enforce preserved thinking (default `claude-opus-5-5`). |

Provider live tests also use the production provider transport variables from
the core-runtime section. Most Rust live suites read either the process
environment or the repository root `.env`.

## Build and release automation

These are build inputs, not runtime configuration. Normal deployments should
consume the resulting release manifest and image digests instead of setting
them on services.

| Variable | Purpose |
| --- | --- |
| `LIGHTSPEED_RELEASE_VERSION` | Release version override used by local/CI builds. |
| `LIGHTSPEED_GIT_SHA` | Full source revision embedded in binaries and image labels. |
| `LIGHTSPEED_RELEASE_BUILD_IMAGE` | Digest-pinned build environment recorded in the manifest. |
| `SOURCE_DATE_EPOCH` | Reproducible SBOM/archive timestamp. |
| `LIGHTSPEED_BINARY_URL_RUNTIME` | Published runtime archive URL recorded in the manifest. |
| `LIGHTSPEED_BINARY_URL_PROVIDER_INCUS` | Published Incus-provider archive URL. |
| `LIGHTSPEED_BINARY_URL_ENVD` | Legacy Linux bootstrap daemon archive URL; the target-specific value takes precedence. |
| `LIGHTSPEED_BINARY_URL_ENVD_<TARGET>` | Immutable daemon archive URL for each target, uppercased with hyphens replaced by underscores (for example `X86_64_PC_WINDOWS_MSVC`). Set by archive publication during assembly. |
| `LIGHTSPEED_BINARY_URL_CLI` | Published CLI archive URL. |
| `LIGHTSPEED_ARTIFACT_URL_DEMO` | Published static demo archive URL recorded in the manifest. |
| `LIGHTSPEED_ARTIFACT_URL_DOCS` | Published static documentation archive URL recorded in the manifest. |
| `LIGHTSPEED_RELEASE_CHANNEL` | `release` for a tagged build, `main` (default) for a snapshot; recorded in the envd discovery document (`envd.json`). |
| `LIGHTSPEED_ENVD_PUBLIC_URL_BASE` | HTTPS base under which the envd archives are downloadable without credentials (a tag's GitHub release assets); unset for snapshots, whose discovery document then carries `null` URLs for the serving deployment to fill in. |
| `LIGHTSPEED_ENVD_TARGETS` | Complete comma-separated daemon target set from release metadata, baked into release servers so `initialize` reports Linux musl and Windows MSVC. A direct local Cargo build reports its own target unless overridden. |
| `LIGHTSPEED_RUNTIME_IMAGE` | Digest-pinned runtime image recorded in the manifest. |
| `LIGHTSPEED_PLATFORM_IMAGE` | Digest-pinned Platform image recorded in the manifest. |
| `LIGHTSPEED_CONFIGURATOR_MCP_IMAGE` | Digest-pinned Configurator image recorded in the manifest. |

`release/metadata.env` additionally owns these release-source values. They are
consumed by build scripts and should not be used as deployment overrides.

| Variable | Purpose |
| --- | --- |
| `LIGHTSPEED_RELEASE_TARGET` | Rust release target triple for the server, provider, and CLI. |
| `LIGHTSPEED_ENVD_TARGET` | Linux bootstrap daemon target, retained alongside the complete `LIGHTSPEED_ENVD_TARGETS` set. |
| `LIGHTSPEED_PRODUCT_VERSION` | Product version used when no explicit release version is supplied. |
| `LIGHTSPEED_RELEASE_RUST_VERSION` | Pinned release Rust toolchain. |
| `LIGHTSPEED_RELEASE_BUILD_BASE_IMAGE` | Digest-pinned base used to construct the build environment. |
| `LIGHTSPEED_HTTP_CONTRACT_REVISION` | Resource HTTP contract revision recorded in release metadata and matched against runtime discovery. |
| `LIGHTSPEED_ENVD_PROTOCOL_VERSION` | Environment protocol number of the data plane and the registration channel: the gateway, the runtime, and envd must match it exactly. Checked against the protocol crate and published in `envd.json`. Changing it is the release event that stops older daemons from registering. |
| `LIGHTSPEED_CONTROLLER_PROTOCOL_VERSION` | Environment protocol number of the provider controller plane: the runtime and every provider controller must match it exactly. Checked against the protocol crate and recorded in the release manifest. |
| `LIGHTSPEED_SCHEMA_REVISION` | Required Rust runtime database revision. |
| `LIGHTSPEED_PLATFORM_SCHEMA_REVISION` | Required Platform database revision. |
| `LIGHTSPEED_PLATFORM_UPGRADE_FROM` | Oldest Platform migration baseline exercised by release checks. |

The release-info build script generates `LIGHTSPEED_BUILD_VERSION`,
`LIGHTSPEED_BUILD_GIT_SHA`, `LIGHTSPEED_BUILD_RUST_VERSION`, and
`LIGHTSPEED_BUILD_TARGET` as compile-time inputs. Do not set them on running
services.

GitHub publication uses the `NPM_TOKEN` environment secret for npm and the
built-in `GITHUB_TOKEN` for repository/GHCR operations. Snapshot notification
uses the `LIGHTSPEED_DEPLOYMENT_DISPATCH_TOKEN` repository secret and the
`LIGHTSPEED_DEPLOYMENT_REPOSITORY` repository variable; these are GitHub
configuration, not container environment variables.
