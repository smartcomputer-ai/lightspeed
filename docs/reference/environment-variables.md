# Environment variables

This page lists every environment variable that Lightspeed's programs, launcher, tests,
and builds read. For the decisions behind the most important ones, read
[Configure a deployment](../deployment/configuration.md).

An unset variable has the listed default. **Required** means that the program does not
start without a value. Give secrets to a program through your secret manager, and do not
commit them in a `.env` file.

The runtime, the CLI, the Incus provider, and the evaluator also read a `.env` file in
their working directory or a folder above it. Values in the environment win. The
environment daemon does not read `.env`, because it often starts in a folder that agents
can write to.

| Prefix | Program |
| --- | --- |
| `LIGHTSPEED_` | The [runtime](#runtime), and some settings of the [CLI](#cli) |
| `TEMPORAL_` | The runtime's [connection to Temporal](#temporal-connection-security) |
| `LIGHTSPEED_ENVD_` | The [environment daemon](#environment-daemon) |
| `OPENAI_`, `ANTHROPIC_` | The runtime's [provider addresses](#models-and-provider-addresses), and live tests |
| `POSTGRES_`, `PGADMIN_`, `MINIO_` | The containers for [local development](#local-development) |

## Runtime

These variables configure `lightspeed-runtime`.

### API, database, and Temporal

| Variable | Default | Purpose |
| --- | --- | --- |
| `LIGHTSPEED_POSTGRES_URL` | **Required** | PostgreSQL connection URL. For a remote database, use `sslmode=verify-full`, which checks the certificate and the host name. If the variable is unset, the runtime uses `LIGHTSPEED_TEST_POSTGRES_URL`. |
| `LIGHTSPEED_POSTGRES_AUTH_MODE` | `password` | `password`, or `workload_identity` to log in with a Microsoft Entra token from the [`AZURE_*` settings](#object-storage). The URL then names the identity as the user, has no password, and sets `sslmode=verify-full`. |
| `LIGHTSPEED_ALLOW_UNLEDGERED_SCHEMA` | `false` | Start on Lightspeed tables that another system created, without a record of migrations. Does not change `migrate` and `schema-version`. |
| `LIGHTSPEED_AUTH_MODE` | **Required** | `authenticated`: every API request needs a [runtime token](#runtime-api-tokens). `single`: no check, one universe, for private development only. |
| `LIGHTSPEED_PG_UNIVERSE_ID` | **Required** in `single` mode | UUID of the one universe. The runtime creates it at startup. Not used in `authenticated` mode. |
| `LIGHTSPEED_SECRETS_MASTER_KEY` | Unset | 32 random bytes in base64 that encrypt stored credentials. Without it, credentials and provider keys cannot be stored or used. Keep it the same forever. |
| `LIGHTSPEED_ROLES` | All roles | Comma-separated [roles](../deployment/overview.md#runtime-roles-and-scaling) that this process runs: `gateway`, `environment-gateway`, `sessions`, `bots`, `code`. Also `--roles`. |
| `LIGHTSPEED_GATEWAY_BIND` | `127.0.0.1:18080` | Listener of the HTTP API, in the `gateway` role (`--bind`). Keep it private. |
| `LIGHTSPEED_PUBLIC_BIND` | `127.0.0.1:18082` | Listener for bot webhooks, in the `gateway` role (`--public-bind`). It never serves the API. |
| `LIGHTSPEED_ENVIRONMENT_GATEWAY_BIND` | `127.0.0.1:18083` | Listener for environment daemons, workers, and other gateways, in the `environment-gateway` role (`--environment-bind`). |
| `LIGHTSPEED_PUBLIC_BASE_URL` | `http://` and `LIGHTSPEED_PUBLIC_BIND` | Address under which outside systems reach the webhooks at `/ingress/webhooks/bots/` (`--public-base-url`). Set it on every server. |
| `LIGHTSPEED_GATEWAY_MAX_REQUEST_BODY_BYTES` | `67108864` (64 MiB) | Largest request body. In `authenticated` mode, the runtime checks the token before it reads the body. |
| `LIGHTSPEED_GATEWAY_MAX_BLOB_UPLOAD_BYTES` | `536870912` (512 MiB) | Largest body of one `blobs/upload` request. The runtime writes the body to a temporary file, so it needs that much free temporary space for each upload at the same time. Clients send larger files in parts and join them with `blobs/compose`. The CLI uses parts of 256 MiB (`--part-bytes`). |
| `TEMPORAL_ADDRESS` | `localhost:7233` | Temporal frontend as `host:port`, or as an `http://` or `https://` URL (`--temporal-target`). `https://` turns TLS on. A user name, path, or query is an error. Without a port, a plain host uses 7233 and a URL the default port of its scheme. |
| `TEMPORAL_NAMESPACE` | `default` | Temporal namespace (`--namespace`). |
| `LIGHTSPEED_TASK_QUEUE` | `lightspeed-sessions` | Task queue of the `sessions` role. The role also uses a second queue, with `-watch` at the end of this name. Deployments that share a namespace need different values for all three queues. |
| `LIGHTSPEED_TASK_QUEUE_BOTS` | `lightspeed-bots` | Task queue of the `bots` role. |
| `LIGHTSPEED_TASK_QUEUE_CODE` | `lightspeed-code` | Task queue of the `code` role. |
| `LIGHTSPEED_CODE_MAX_CONCURRENT_EXECUTIONS` | `4` | Code Mode scripts that one process with the `code` role runs at the same time. |
| `LIGHTSPEED_BLOB_CACHE_BYTES` | `268435456` (256 MiB) | Memory for the blob cache of each process. `0` turns it off. |
| `LIGHTSPEED_CAS_SWEEP_GRACE_MS` | `604800000` (7 days) | Shortest time after a blob's last write, or after a request or an agent's tool last used it, before the runtime deletes it if nothing refers to it. A download does not extend it. `0` turns collection off. See [Blob collection](../deployment/operations.md#blob-collection). |
| `LIGHTSPEED_MCP_PRIVATE_NETWORKS` | Empty | Comma-separated host names and CIDR ranges on private networks that the runtime may call. See [Private networks](#private-networks). |
| `LIGHTSPEED_LOG_FORMAT` | `compact` | `compact`, `pretty`, or `json`. |
| `RUST_LOG` | `warn,temporal_runtime=info,temporal_workflow=info,temporalio_sdk_core=info` | Log levels by module. |
| `LIGHTSPEED_LLM_DEBUG_DUMPS` | `false` | Store each request to and response from a model provider as a blob, without credentials, and log where it is at the debug level. The dumps contain whole conversations. |

### Runtime API tokens

| Variable | Default | Purpose |
| --- | --- | --- |
| `LIGHTSPEED_API_TOKEN` | At least one token is **required** in `authenticated` mode | A runtime token with the name `default`: at least 32 printable ASCII characters without spaces. |
| `LIGHTSPEED_API_TOKEN_<NAME>` | Unset | One more token. `<NAME>` in lower case is its name. Letters, digits, and `_` are allowed. |
| `LIGHTSPEED_API_TOKEN_FILE`, `LIGHTSPEED_API_TOKEN_<NAME>_FILE` | Unset | A file with the token instead of the value. One line break at the end is ignored. |

Every token has full authority over the deployment. The runtime does not start if two
variables define the same name or hold the same secret. It reads tokens at startup. See
[Manage runtime tokens](../deployment/configuration.md#manage-runtime-tokens).

### Temporal connection security

Without these variables, the connection has no encryption and no login. That is
suitable only on a private network.

| Variable | Default | Purpose |
| --- | --- | --- |
| `TEMPORAL_TLS` | Unset | `true` connects with TLS and checks the server certificate. If it is unset, TLS is on when another `TEMPORAL_TLS_*` variable or an API key is set, or when the address begins with `https://`. `false` turns TLS off. It is an error together with another `TEMPORAL_TLS_*` variable or an `https://` address. Together with an API key, it sends the key without encryption, so use it only if something else encrypts the connection. |
| `TEMPORAL_TLS_SERVER_CA_FILE` | The operating system's certificates | PEM file with the CA certificates that may have issued the server certificate. If you set it, no others are trusted. |
| `TEMPORAL_TLS_SERVER_NAME` | The host in `TEMPORAL_ADDRESS` | Host name that the server certificate must contain. Also sent as the request authority. |
| `TEMPORAL_TLS_CLIENT_CERT_FILE` | Unset | PEM file with the client certificate and its chain, for mutual TLS. Needs the key file. |
| `TEMPORAL_TLS_CLIENT_KEY_FILE` | Unset | PEM file with the client certificate's private key, not encrypted. Needs the certificate file. |
| `TEMPORAL_API_KEY` | Unset | API key, sent with every request to Temporal. Set this or the file, not both. |
| `TEMPORAL_API_KEY_FILE` | Unset | File with the API key. Spaces and line breaks around it are ignored. |

An empty value counts as unset. The runtime does not start, and names the variable, if
settings contradict each other, a file cannot be read, or a file has the wrong
content. It reads the files when it connects, so restart it after you replace one.
Each setting except `TEMPORAL_API_KEY` also exists as a flag, such as `--temporal-tls`.

### Private networks

The runtime calls MCP servers, OAuth servers, and the URLs that bots poll only at
public addresses and over HTTPS, unless `LIGHTSPEED_MCP_PRIVATE_NETWORKS` lists them:

- A listed **host name** is allowed wherever it resolves.
- A listed **range** allows every server whose resolved address is in it. For example,
  `10.0.0.0/8,172.16.0.0/12,192.168.0.0/16` covers common internal networks, but not
  the machine itself or link-local addresses.
- Plain HTTP works only for a listed host name or an address in a listed range.
- An MCP server also needs `allowPrivateNetwork` in its own record. The renewal of its
  OAuth token does not look at that record, so list an internal authorization server
  too.

`./dev.sh` and `scripts/dev/env.sh` set the list to `localhost,127.0.0.1,::1`.

### Models and provider addresses

The runtime does not read model keys from its environment, and logs a warning if it
finds `OPENAI_API_KEY` or `ANTHROPIC_API_KEY` there. Store keys with
[`lightspeed model provider put`](../using-lightspeed/models-and-credentials.md).

| Variable | Default | Purpose |
| --- | --- | --- |
| `LIGHTSPEED_MODEL_CATALOG_FILES` | Unset | Comma-separated [model catalog files](../deployment/configuration.md#describe-models) and folders, applied in this order after the built-in data. A missing or invalid file stops startup. |
| `OPENAI_BASE_URL` | `https://api.openai.com/v1` | Address of the built-in provider `openai`, for all its APIs. Providers with an address of their own ignore it. |
| `OPENAI_ORG_ID` | Unset | Value of the `OpenAI-Organization` header. |
| `OPENAI_PROJECT_ID` | Unset | Value of the `OpenAI-Project` header. |
| `ANTHROPIC_BASE_URL` | `https://api.anthropic.com/v1` | Address of the built-in provider `anthropic`. |
| `ANTHROPIC_VERSION` | `2023-06-01` | Value of the `anthropic-version` header. |
| `ANTHROPIC_BETA` | Unset | Comma-separated beta headers for every request. MCP servers that Anthropic calls itself need `mcp-client-2025-11-20`. The runtime adds the betas that a request needs by itself. |
| `LIGHTSPEED_ANTHROPIC_THINKING_PREFIX_MISMATCH` | `drop_block` | What Anthropic does with earlier thinking after the content before it changed, for example because an image was made smaller. `drop_block` continues without that thinking. `error` fails the request, which is useful in tests. A compatible service behind `ANTHROPIC_BASE_URL` must accept `thinking.block_binding` and its beta header. |

### Object storage

Blobs above 64 KiB need object storage. Without these variables, writing them fails.
One variable of the group is enough to turn it on, even with an empty value. See
[Choose the blob backend](../deployment/configuration.md#choose-the-blob-backend).

| Variable | Default | Purpose |
| --- | --- | --- |
| `LIGHTSPEED_OBJECT_STORE_BACKEND` | `s3` | `s3` or `azure`. |
| `LIGHTSPEED_OBJECT_STORE_ENDPOINT` | The provider's own | Address of an S3-compatible service or an Azure account. Azure needs HTTPS, except for an emulator on the same machine. Do not put credentials in it. |
| `LIGHTSPEED_OBJECT_STORE_PREFIX` | Unset | Prefix of all object keys. |
| `LIGHTSPEED_OBJECT_STORE_BUCKET` | **Required** for S3 | Bucket. Not allowed with Azure. |
| `LIGHTSPEED_OBJECT_STORE_REGION` | `us-east-1` | S3 region. Not allowed with Azure. |
| `LIGHTSPEED_OBJECT_STORE_FORCE_PATH_STYLE` | `false` | `true` puts the bucket in the path instead of the host name, as MinIO needs it. Not allowed with Azure. |
| `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` | Unset | S3 key. Set both. Without them, the runtime uses the role of the EC2 instance. |
| `LIGHTSPEED_OBJECT_STORE_AZURE_ACCOUNT` | **Required** for Azure | Storage account. |
| `LIGHTSPEED_OBJECT_STORE_AZURE_CONTAINER` | **Required** for Azure | Existing container. |
| `LIGHTSPEED_OBJECT_STORE_AZURE_AUTH_MODE` | By the credential that is set | `access_key`, `sas_token`, or `workload_identity`. |
| `LIGHTSPEED_OBJECT_STORE_AZURE_ACCESS_KEY` | **Required** for `access_key` | Key of the storage account. Not allowed with `workload_identity`. |
| `LIGHTSPEED_OBJECT_STORE_AZURE_SAS_TOKEN` | **Required** for `sas_token` | SAS token that allows reading, writing, listing, and deleting. Not allowed with `workload_identity`. |
| `AZURE_CLIENT_ID` | **Required** for `workload_identity` | Client ID of the Microsoft Entra identity. Blob storage and PostgreSQL share the `AZURE_*` settings. |
| `AZURE_TENANT_ID` | **Required** for `workload_identity` | Tenant ID or domain name. |
| `AZURE_FEDERATED_TOKEN_FILE` | **Required** for `workload_identity` | Absolute path of the projected service account token. Read again for each exchange. |
| `AZURE_AUTHORITY_HOST` | `https://login.microsoftonline.com` | Microsoft Entra address. HTTPS without a path, query, or credentials. |

The `AZURE_*` variables have an effect only where a setting selects `workload_identity`.
The runtime then uses only this identity and never falls back to another credential.

### Audio transcription

The model for transcription comes from the universe's default or from the request.
These settings let the runtime convert audio that the provider does not accept.

| Variable | Default | Purpose |
| --- | --- | --- |
| `LIGHTSPEED_AUDIO_TRANSCODER` | `none` | `ffmpeg` turns conversion on. The runtime's container image contains ffmpeg. |
| `LIGHTSPEED_FFMPEG_PATH` | `ffmpeg` | Program to run. |
| `LIGHTSPEED_AUDIO_TRANSCODE_TIMEOUT_MS` | `30000` | Longest time for one conversion. An invalid value means the default. |

### Environment routing

| Variable | Default | Purpose |
| --- | --- | --- |
| `LIGHTSPEED_ENVIRONMENT_PUBLIC_BASE_URL` | `http://` and `LIGHTSPEED_ENVIRONMENT_GATEWAY_BIND`, if that is a loopback address | Address that daemons connect to and sign (`--environment-public-base-url`). With another bind address, the `environment-gateway` role does not start without it or `LIGHTSPEED_ENVIRONMENT_REGISTRATION_URLS`. |
| `LIGHTSPEED_ENVIRONMENT_REGISTRATION_URLS` | Unset | Comma-separated further addresses that daemons may connect to and sign, such as `ws://lightspeed-environment-gateway.lightspeed.svc:18083/environments/connect` inside a cluster (`--environment-registration-urls`). Only the scheme, host, and port count. |
| `LIGHTSPEED_ENVIRONMENT_GATEWAY_URL` | The public base URL, or the bind address without one. **Required** in a process without the `environment-gateway` role | Private address where workers reach an environment gateway. |
| `LIGHTSPEED_ENVIRONMENT_GATEWAY_TOKEN` | Random at each start. **Required** in a process without the `environment-gateway` role, and with a peer URL | Secret for the requests of workers and gateways to each other. The same in all processes. |
| `LIGHTSPEED_ENVIRONMENT_GATEWAY_PEER_URL` | Unset. **Required** with several environment gateways | Address where the other gateways reach this process directly: scheme, host, and port only. |
| `LIGHTSPEED_ALLOW_EXTERNAL_ENVIRONMENTS` | `false` (`true` in `./dev.sh` with its local daemon) | Whether the `environment-gateway` role connects to daemons whose address was given with `lightspeed environment register`. API users can then make the runtime connect to any address that it can reach. |

Publish only `/environments/connect` and `/environments/data`. Keep
`/environments/routes/` and `/environments/peer/` private. See
[Networking and ingress](../environments/networking-and-ingress.md).

Gateways register in the database and renew this every five seconds. A gateway that
cannot renew for 20 seconds closes its connections and exits, so let your service manager
restart it. During a shutdown, it answers 503 on `/ready` and waits up to ten seconds for
open connections.

Environment providers have no variables in the runtime. Register them with
`lightspeed environment provider put`. Their credentials are stored encrypted.

## CLI

Flags win over these variables, and the variables win over the saved connection. With
`--connection NAME`, the CLI uses only what it saved under that name and ignores
the address, token, and universe variables.

| Variable | Default | Purpose |
| --- | --- | --- |
| `LIGHTSPEED_API_URL` | The selected connection | Address of the runtime, with or without `/api/v1`. |
| `LIGHTSPEED_API_TOKEN` | Unset | Runtime token. |
| `LIGHTSPEED_API_TOKEN_FILE` | Unset | File with the token, instead of the value. The CLI reads it for every request. Also `--token-file`. |
| `LIGHTSPEED_UNIVERSE` | The connection's universe | UUID or handle of the universe. |
| `LIGHTSPEED_CONFIG_DIR` | `$XDG_CONFIG_HOME/lightspeed`, else `$HOME/.config/lightspeed` | Folder for saved connections and their tokens. The SDKs read it too when they use a saved connection. |
| `LIGHTSPEED_CHAT_REASONING_EFFORT` | The model decides | Effort for `lightspeed chat`, such as `low`, `medium`, `high`, or `none`. |
| `LIGHTSPEED_CHAT_MAX_TOKENS` | Unset | Most tokens that the model may write in one response in `lightspeed chat`. |
| `NO_COLOR` | Unset | Any value turns colors off in the chat. |

Flags such as `--token-env` and `--api-key-env` take the name of a variable that you
choose. Those names are not listed here. See the
[command line guide](../using-lightspeed/cli.md).

## Environment services

### Environment daemon

`lightspeed-envd` either connects to a gateway and registers there, or listens for
the runtime or a provider, or both. [Bring your own compute](../environments/bring-your-own-compute.md)
and [Registered daemons](../environments/registered-daemons.md) show how to run it. Each
variable has a flag of the same name, for example `--gateway-url`.

The commands that the daemon starts do not see any `LIGHTSPEED_ENVD_*` or
`LIGHTSPEED_API_TOKEN*` variable.

| Variable | Default | Purpose |
| --- | --- | --- |
| `LIGHTSPEED_ENVD_GATEWAY_URL` | Unset | Address to connect to: `wss://<host>/environments/connect`. Without encryption (`ws://`), only the same machine is allowed, unless `LIGHTSPEED_ENVD_ALLOW_INSECURE_GATEWAY` is set. |
| `LIGHTSPEED_ENVD_REGISTRATION_KEY` | Unset | Key that admits a new daemon. Read once and removed from the daemon's environment. On Linux, commands can still find it in `/proc`, so use the file for work that you do not trust. |
| `LIGHTSPEED_ENVD_REGISTRATION_KEY_FILE` | Unset | File with the registration key, instead of the value. The daemon needs it only until its first admission. You can delete the file then, or leave it mounted. The agent's file tools cannot read it or, if its folder is a mount of its own, anything else on that mount. Commands can read it if the daemon's user can. |
| `LIGHTSPEED_ENVD_REGISTRATION_NAME` | Unset | Display name of the environment at its first registration. If an environment with this name is declared for the key, the daemon takes its place. Later changes have no effect: rename the environment in Lightspeed. |
| `LIGHTSPEED_ENVD_REGISTRATION_METADATA` | Unset | JSON object with text values, stored at the first registration: at most 32 entries, keys up to 64 bytes and values up to 256. Keys cannot start with `lightspeed.`. |
| `LIGHTSPEED_ENVD_REGISTRATION_RECEIPT` | Unset | File that the daemon writes after admission, with `environmentId`, `daemonId`, `controlConnectionId`, `identityMode` (`persistent` or `ephemeral`), and `admission` (`created` or `reconnected`). The daemon stops if it cannot write the file. |
| `LIGHTSPEED_ENVD_CA_FILE` | Unset | PEM file with more CA certificates, for a gateway with a certificate from a private CA. Also used for upgrades. |
| `LIGHTSPEED_ENVD_ALLOW_INSECURE_GATEWAY` | `false` | Allow `ws://` to another host, for example inside one trusted cluster. The registration key and all data then travel without encryption. |
| `LIGHTSPEED_ENVD_ON_CLOSED` | `exit` | What the daemon does after its environment is closed. `exit` ends it with status 4. `park` keeps the process but does nothing more, until a signal ends it with status 0. Use `park` where a supervisor, such as Kubernetes, restarts every process that ends. |
| `LIGHTSPEED_ENVD_LISTEN` | `127.0.0.1:19091`, if no gateway URL is set | Address to listen on: `host:port`, or `unix:///path` for a Unix socket that only the daemon's user can use. **The listener has no authentication.** |
| `LIGHTSPEED_ENVD_CWD` | The current folder | Working folder of commands and relative paths. |
| `LIGHTSPEED_ENVD_FS_ROOT` | The root of the file system | Folder that file and search tools cannot leave, and in which commands must start. It does not limit what a command can access. |
| `LIGHTSPEED_ENVD_STATE_DIR` | `$XDG_STATE_HOME/lightspeed-envd`, else `$HOME/.local/state/lightspeed-envd`. On Windows, `lightspeed-envd` in the user's local application data | Folder for the daemon's identity, files that are still arriving, and the secrets that [variables](../environments/variables.md#give-a-program-a-file) deliver as files. File tools never see it. The daemon does not start if the default would be inside the working folder. Keep the folder across restarts: without it, the daemon registers as a new machine. |
| `LIGHTSPEED_ENVD_DISCOVERY_URL` | `https://<gateway-host>/.well-known/lightspeed-envd` | Document that names the daemon build for this deployment, for upgrades. HTTPS, except on the same machine. |
| `LIGHTSPEED_ENVD_AUTO_UPGRADE` | `false` | Let a registered daemon replace its own program when the gateway speaks another protocol version. Leave it off in containers, and roll out a new image instead. |

Whether a daemon keeps its environment across disconnects (`persistent`) or not
(`ephemeral`) is a property of the registration key, not of the daemon.

The exit status tells why the daemon ended:

| Status | Meaning |
| --- | --- |
| `0` | It was stopped with SIGTERM or SIGINT. |
| `1` | Unexpected failure. |
| `2` | Wrong configuration, or a problem with the state folder or the receipt file. |
| `3` | The gateway refused the registration for good, or speaks another protocol version and no automatic upgrade succeeded. |
| `4` | The environment was closed. This identity cannot be used again. |
| `5` | Another process with the same identity took over. Run one daemon for each state folder. |

Lost connections never end the daemon. It connects again, with growing pauses.

`lightspeed-envd upgrade` installs the build that the discovery document names. It
checks the checksum, version, target, and protocol before it replaces the program. If it
cannot write to the program's folder, it prints the commands to do it by hand. An
automatic upgrade does the same once for each protocol version, then starts the new
program with the same arguments and identity.

### Incus provider

| Variable | Default | Purpose |
| --- | --- | --- |
| `LIGHTSPEED_INCUS_PROVIDER_CONFIG` | **Required**, unless `--config` is given | The provider's JSON configuration. Credentials, templates, and network rules are in that file. |

## Local development

`./dev.sh` and the scripts in `scripts/dev/` set the values that the development runtime
needs. Never use their passwords and keys on a server. The launcher reads `.env` and
passes on every variable of the runtime from above. See
[Local development](../development/local-development.md).

### Launcher

| Variable | Default | Purpose |
| --- | --- | --- |
| `OPENAI_API_KEY`, `ANTHROPIC_API_KEY` | Unset | The launcher stores these keys in the shared vault `development` and lets the development universe use it. A key that you remove from `.env` is removed from the vault at the next start. |
| `LIGHTSPEED_AUTH_MODE` | `authenticated` | `single` starts a runtime without tokens. |
| `LIGHTSPEED_API_TOKEN_CLI`, `LIGHTSPEED_API_TOKEN_CLI_FILE` | Generated and kept in `.lightspeed/cli/` | Token for `lightspeed connect dev`. |
| `LIGHTSPEED_DEV_ENVD` | `on` | `off` does not start the local environment daemon. Also `--no-envd`. |
| `LIGHTSPEED_DEV_ENVD_CWD` | `.lightspeed-dev/envd/workspace` | Working folder of that daemon. It listens on `LIGHTSPEED_ENVD_LISTEN`. |
| `LIGHTSPEED_DEV_DATABASES` | Empty | Names of more databases to create and reset next to the runtime's, separated by spaces. |

`source scripts/dev/env.sh` sets the same values in your shell, for example for live
tests. It includes a fixed `LIGHTSPEED_SECRETS_MASTER_KEY`, which is public. After you
change it, reset your development data with `./dev.sh reset`.

### Containers

| Variable | Default | Purpose |
| --- | --- | --- |
| `COMPOSE_PROJECT_NAME` | `lightspeed-dev` | Name of the Compose project. |
| `POSTGRES_IMAGE` | `postgres:17` | PostgreSQL image. |
| `POSTGRES_CONTAINER_NAME` | `lightspeed-postgres` | PostgreSQL container. |
| `POSTGRES_USER`, `POSTGRES_PASSWORD`, `POSTGRES_DB` | `lightspeed` | User, password, and database. |
| `POSTGRES_PORT` | `15432` | PostgreSQL port on your computer. |
| `PGADMIN_IMAGE` | `dpage/pgadmin4:8` | pgAdmin image. |
| `PGADMIN_CONTAINER_NAME` | `lightspeed-pgadmin` | pgAdmin container. |
| `PGADMIN_DEFAULT_EMAIL` | `admin@lightspeed.dev` | pgAdmin account. |
| `PGADMIN_DEFAULT_PASSWORD` | `lightspeed` | pgAdmin password. |
| `PGADMIN_PORT` | `15080` | pgAdmin port on your computer. |
| `MINIO_IMAGE` | `chainguard/minio:latest` | Object storage image. |
| `MINIO_MC_IMAGE` | `chainguard/minio-client:latest` | Image of its client. |
| `MINIO_CONTAINER_NAME` | `lightspeed-minio` | Object storage container. |
| `MINIO_ROOT_USER`, `MINIO_ROOT_PASSWORD` | `minioadmin` | Access key and secret key. |
| `MINIO_API_PORT` | `29000` | Object storage port on your computer. |
| `MINIO_CONSOLE_PORT` | `29001` | Port of its web console. |
| `TEMPORAL_IMAGE` | `temporalio/admin-tools:latest` | Temporal development server image. |
| `TEMPORAL_CONTAINER_NAME` | `lightspeed-temporal` | Temporal container. |
| `TEMPORAL_PORT` | `7233` | Temporal port on your computer. |
| `TEMPORAL_UI_PORT` | `8233` | Port of Temporal's web interface. |

## Tests and evaluations

Unit tests need none of these. They are for the ignored live tests and the evaluator,
which also read the root `.env`. See
[Testing and evaluation](../development/testing-and-evaluation.md).

### Infrastructure and machines

| Variable | Purpose |
| --- | --- |
| `LIGHTSPEED_TEST_POSTGRES_URL` | PostgreSQL for live store and runtime tests. |
| `LIGHTSPEED_TEST_POSTGRES_TLS_URL`, `LIGHTSPEED_TEST_POSTGRES_WRONG_CA_FILE`, `LIGHTSPEED_TEST_POSTGRES_WRONG_HOST` | A PostgreSQL server with TLS, and a CA and a host name that must be refused. |
| `LIGHTSPEED_TEST_AZURE_ACCOUNT`, `LIGHTSPEED_TEST_AZURE_CONTAINER`, `LIGHTSPEED_TEST_AZURE_ENDPOINT` | Azure Blob storage for its live test. The endpoint is optional. |
| `LIGHTSPEED_TEST_AZURE_AUTH_MODE`, `LIGHTSPEED_TEST_AZURE_ACCESS_KEY`, `LIGHTSPEED_TEST_AZURE_SAS_TOKEN` | How that test logs in: one of the two credentials, or the mode `workload_identity` with the `AZURE_*` settings. |
| `LIGHTSPEED_TEST_AZURE_POSTGRES_URL` | Azure Database for PostgreSQL for the test of workload identity. |
| `LIGHTSPEED_TEST_ENVD_BINARY` | Absolute path of the Windows daemon to test, instead of the one that Cargo built. |
| `LIGHTSPEED_TEST_ACP_ARGV` | Command of an installed ACP agent as a JSON array, such as `["opencode","acp"]`. |
| `LIGHTSPEED_TEST_PLAYWRIGHT_MCP_ARGV` | Command of an installed Playwright MCP server as a JSON array. |
| `LIGHTSPEED_KUBERNETES_CONTROLLER_URL`, `LIGHTSPEED_KUBERNETES_CREDENTIAL_FILE`, `LIGHTSPEED_KUBERNETES_WORKLOAD_NAMESPACE`, `LIGHTSPEED_KUBERNETES_TEMPLATE_ID`, `LIGHTSPEED_KUBERNETES_PERSISTENT_TEMPLATE_ID` | The Kubernetes provider under test. `scripts/ci/test-kubernetes-kind.sh` sets them. |
| `LIGHTSPEED_KUBERNETES_NETWORK_SERVERS`, `LIGHTSPEED_KUBERNETES_NETWORK_NAME` | For the test of restricted networks: two servers as `10.1.0.1:8080 10.1.0.2:8080`, and a host name of the first one. |
| `LIGHTSPEED_TEST_GATEWAY` | `1` turns on the Python SDK's test against a runtime, with `LIGHTSPEED_API_URL` and `LIGHTSPEED_UNIVERSE`. |
| `LIGHTSPEED_RUNTIME_TOKEN` | Runtime token for that test and for the SDK examples. |
| `LIGHTSPEED_TEST_MODEL_CONNECTION`, `LIGHTSPEED_TEST_CONNECTION_CONFIG` | A saved CLI connection for that test, instead of an address and token, and its folder. |
| `LIGHTSPEED_REGENERATE_CHECKPOINT_FIXTURE` | Any value makes the harness test write its checkpoint fixture again instead of comparing it. |

### Model providers

| Variable | Purpose |
| --- | --- |
| `OPENAI_API_KEY`, `ANTHROPIC_API_KEY` | Keys for live tests and evaluations. |
| `OPENAI_LIVE_MODEL` | Model for all OpenAI tests that have no more specific setting. Default `gpt-6.2-sol`. |
| `LIGHTSPEED_OPENAI_MODEL` | First choice for live tests of the runtime. |
| `OPENAI_RESPONSES_MODEL` | Model for the Responses API. |
| `OPENAI_RESPONSES_WEB_SEARCH_MODEL`, `OPENAI_RESPONSES_COMPACTION_MODEL`, `OPENAI_RESPONSES_PROMPTS_MODEL` | Models for single Responses tests. |
| `OPENAI_FAST_MODE_MODEL` | Model for tests of fast mode. Default `gpt-6.2-sol`, and `gpt-6.1-terra` for Chat Completions. |
| `OPENAI_COMPLETIONS_MODEL` | Model for what only OpenAI has in the Chat Completions API. Default `gpt-6.1-terra`. |
| `OPENAI_COMPLETIONS_API_KEY`, `OPENAI_COMPLETIONS_BASE_URL` | Another key and address for these tests. |
| `OPENAI_AUDIO_TRANSCRIPTION_MODEL` | Transcription model. Default `gpt-transcribe`. |
| `OPENAI_AUDIO_TRANSCRIPTION_FIXTURE`, `OPENAI_AUDIO_TRANSCRIPTION_FIXTURE_URL` | Audio file in the repository, or its address. The file wins. |
| `OPENAI_AUDIO_TRANSCRIPTION_EXPECT` | Text that the transcription must contain. |
| `ANTHROPIC_LIVE_MODEL` | Model for all Anthropic tests that have no more specific setting. Default `claude-opus-5-6`. |
| `ANTHROPIC_MESSAGES_MODEL` | Model for the Messages API. |
| `DEEPSEEK_API_KEY`, `DEEPSEEK_BASE_URL`, `DEEPSEEK_COMPLETIONS_MODEL` | DeepSeek, which also runs the general tests of the Chat Completions API. Default address `https://api.deepseek.com`, default model `deepseek-flash`. |
| `OPENROUTER_API_KEY`, `OPENROUTER_BASE_URL`, `OPENROUTER_QWEN_PROVIDER` | OpenRouter tests. |
| `QWEN_LIVE_API_KEY`, `QWEN_LIVE_BASE_URL`, `QWEN_LIVE_MODEL` | Qwen tests on a server of your own instead of OpenRouter. |

These tests also use the [provider addresses](#models-and-provider-addresses) of the runtime.

## Builds

These variables matter only when you build Lightspeed.

| Variable | Purpose |
| --- | --- |
| `LIGHTSPEED_GIT_SHA` | Commit that they report, instead of the one of the checkout. |
| `LIGHTSPEED_SOURCE_URL` | Repository address in the image labels. |
| `PROTOC_INCLUDE` | Folder with the Protocol Buffers include files, if they are in an unusual place. |

`release/metadata.env` holds the values that belong to the source: the versions of the
environments, the runtime and the packages, the Rust version and build image, the build
targets, the contract and protocol versions, and the required database schema. Change them
there and check them with `scripts/release/verify-metadata.sh`.
