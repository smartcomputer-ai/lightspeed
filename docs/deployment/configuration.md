# Configure a deployment

This page explains the decisions behind the runtime's settings: tokens, addresses,
Temporal, storage, optional features, and the model catalog. For a first
installation, follow [Self-host Lightspeed](self-hosting.md) and come back when you
need more. The [environment variable reference](../reference/environment-variables.md)
has the exact names and defaults.

## Where settings belong

- **The deployment**: environment variables of `lightspeed-runtime`, or files that
  they name. The runtime reads them once, at startup. Restart it after a change.
- **A universe**: model providers, default models, credentials, profiles, MCP
  servers, and bots. You change them with the CLI or the API, without a restart.

Docker's `--env-file` takes plain `KEY=value` lines, without `export` or quotes. The
runtime also loads a `.env` file from its working directory or a folder above it. On a
server, start it in a folder where nobody else can put such a file.

If you run several runtime processes, give all of them the same values for:

| Settings | Why |
| --- | --- |
| PostgreSQL and object storage, with bucket or container and prefix | All processes read and write the same records. |
| Temporal address, namespace, credentials, and task queues | Processes hand work to each other through the queues. |
| `LIGHTSPEED_SECRETS_MASTER_KEY` | Each process must be able to decrypt stored credentials. |
| Runtime tokens | Each `gateway` process checks them itself. |
| `LIGHTSPEED_ENVIRONMENT_GATEWAY_URL` and `LIGHTSPEED_ENVIRONMENT_GATEWAY_TOKEN` | Workers reach machines through the environment gateway. |
| `LIGHTSPEED_MODEL_CATALOG_FILES` and other feature settings | A session must not behave differently in another process. |

Two deployments can share a Temporal service. Give each one its own namespace. If they
must share a namespace, give each one its own task queues with `LIGHTSPEED_TASK_QUEUE`,
`LIGHTSPEED_TASK_QUEUE_BOTS`, and `LIGHTSPEED_TASK_QUEUE_CODE`.

## Manage runtime tokens

In `authenticated` mode the runtime needs at least one token. Each has a name that
comes from its variable:

```dotenv
LIGHTSPEED_API_TOKEN_CLI=<token>
LIGHTSPEED_API_TOKEN_BACKEND_FILE=/run/secrets/lightspeed-backend-token
```

This defines the tokens `cli` and `backend`. The second one is read from a file, which
the runtime's user must be able to read. In the container that is user 65532.
`lightspeed token generate-secret` creates a suitable token. Any
printable ASCII text without spaces and with at least 32 characters works.

**All tokens have the same, full authority.** Names only help you to tell callers
apart and to replace one token without the others.

To replace a token without downtime:

1. Add the new token under another name, for example `LIGHTSPEED_API_TOKEN_BACKEND2`,
   and restart the runtime.
2. Change the clients to the new token.
3. Remove the old variable and restart the runtime again.

A service that works for several people can name the person in the
`x-lightspeed-actor` header. The runtime stores the name with sessions and changes. It
does not check it and does not limit what the person may do.

## Set the addresses

The runtime has three listeners, so that you can publish each one separately:

| Listener | Default | Who may reach it |
| --- | --- | --- |
| `LIGHTSPEED_GATEWAY_BIND`: the HTTP API | `127.0.0.1:18080` | Only your own services and administrators |
| `LIGHTSPEED_PUBLIC_BIND`: bot webhooks | `127.0.0.1:18082` | The internet, through a proxy |
| `LIGHTSPEED_ENVIRONMENT_GATEWAY_BIND`: environments | `127.0.0.1:18083` | The internet, through a proxy, but only for two paths |

In a container, bind to `0.0.0.0`, because the default is reachable only from inside
it. Limit access where you publish the ports. The self-hosting guide shows
[which paths to publish](self-hosting.md#configure-the-public-edge).

Three more settings tell the runtime its own addresses, as others see them:

| Setting | Example | Used for |
| --- | --- | --- |
| `LIGHTSPEED_PUBLIC_BASE_URL` | `https://lightspeed.example.com` | The webhook URLs that the runtime shows for bots |
| `LIGHTSPEED_ENVIRONMENT_PUBLIC_BASE_URL` | `https://lightspeed.example.com` | The address that daemons connect to and sign when they register |
| `LIGHTSPEED_ENVIRONMENT_GATEWAY_URL` | `http://lightspeed-runtime:18083` | The private address where workers reach the environment gateway |

A daemon that connects to any other address is refused. If machines inside your
network use another address than machines outside, list it in
`LIGHTSPEED_ENVIRONMENT_REGISTRATION_URLS`.

Always set `LIGHTSPEED_ENVIRONMENT_GATEWAY_URL` together with a public environment
address. Without it, workers would use the public address, where the private worker
routes are closed.

## Set up the Temporal server

**If you run your own Temporal server, change two of its settings.** With the defaults,
tool calls are slow, even when the server has almost nothing to do:

```yaml
history.transferProcessorMaxPollRPS:
  - value: 1000
    constraints: {}
system.enableActivityEagerExecution:
  - value: true
    constraints: {}
```

- **The first setting** is how many times per second the server takes up new work for each
  of its shards. The default is 20. A single tool call has several steps, so a session
  soon uses this up. From then on, every step waits for 50 ms.
- **The second setting** lets the server hand the next activity directly to the worker, so
  that the worker does not have to ask for it. It is off by default before server
  version 1.32.

In a test with server 1.29 and steps that work for 5 ms, each step took 101 ms with the
defaults and 14 ms with both settings.

Where you set them depends on how you run the server:

- **Temporal CLI, development server.** Add two arguments. `./dev.sh` already does this.

  ```bash
  temporal server start-dev \
    --dynamic-config-value history.transferProcessorMaxPollRPS=1000 \
    --dynamic-config-value system.enableActivityEagerExecution=true
  ```

- **Docker, with the image `temporalio/auto-setup` or `temporalio/server`.** Write the YAML
  above to a file, here `dynamicconfig/temporal.yaml`, and add these options to the
  container. If `DYNAMIC_CONFIG_FILE_PATH` is already set, add the YAML to that file
  instead. The server reads the file again every minute, so later changes need no restart.

  ```bash
  --volume "$PWD/dynamicconfig:/etc/temporal/lightspeed:ro" \
  --env DYNAMIC_CONFIG_FILE_PATH=/etc/temporal/lightspeed/temporal.yaml
  ```

- **Kubernetes, with Temporal's Helm chart.** Put the YAML under `server.dynamicConfig` in
  your values and run `helm upgrade`.
- **A managed Temporal service.** You cannot change these settings yourself. If the check
  below shows the waits, ask the provider.

To check the result, let an agent make several tool calls in one run. Then list when the
steps of its session started:

```bash
temporal workflow show --address temporal.internal.example:7233 --namespace lightspeed \
  --workflow-id "<universe-uuid>/<session-id>" --output json |
  jq -r '.events[] | select(.eventType | endswith("TASK_STARTED")) | "\(.eventTime) \(.eventType)"'
```

**Steps that start exactly 50 ms apart, one after the other, are the sign that the first
setting is missing.** With eager execution, an activity follows its workflow task at once,
and the workflow tasks start 50 ms apart. The first steps after a quiet second do not wait,
so look at the later ones too. With both settings, a short step takes between a few
milliseconds and a few tens of milliseconds.

With the higher limit, the server asks its database more often when many sessions are
busy. Watch the load of that database after the change.

## Secure the Temporal connection

Each runtime process opens its own connection to Temporal. Workflow inputs
and results travel over it, including prompts and tool output. Whoever can reach the
Temporal frontend can start, change, and read the workflows in the namespace.

With only `TEMPORAL_ADDRESS` and `TEMPORAL_NAMESPACE`, the connection has no
encryption and no login. Use that only on a private network that nobody else can
reach. Otherwise turn on TLS:

```dotenv
TEMPORAL_ADDRESS=temporal.internal.example:7233
TEMPORAL_NAMESPACE=lightspeed
TEMPORAL_TLS=true
TEMPORAL_TLS_SERVER_CA_FILE=/etc/lightspeed/temporal/ca.pem
TEMPORAL_TLS_CLIENT_CERT_FILE=/etc/lightspeed/temporal/client.pem
TEMPORAL_TLS_CLIENT_KEY_FILE=/etc/lightspeed/temporal/client.key
```

- **Server certificate.** It must come from the CA in the CA file, or from one that the
  operating system trusts if you set no file. It must also name the host in
  `TEMPORAL_ADDRESS`. If it names another host, set `TEMPORAL_TLS_SERVER_NAME`.
- **Client certificate.** Needed only for a frontend that requires mutual TLS. Set
  both files.
- **API key.** For a managed service that uses API keys, set `TEMPORAL_API_KEY`, or
  `TEMPORAL_API_KEY_FILE` for a mounted secret. A key turns TLS on. You need no CA file
  if the service has a publicly trusted certificate.

Mount the files read-only, readable for the runtime's user. The runtime reads them when it
connects, so restart it after you replace one. If the settings contradict each other or
a file is missing or wrong, the runtime stops at startup and names the variable. The
[reference](../reference/environment-variables.md#temporal-connection-security) has the
exact rules.

Your own [workflow workers](../integrating-and-extending/workflow-tools.md) connect
with their own Temporal client and need equivalent settings there.

## Protect stored credentials

`LIGHTSPEED_SECRETS_MASTER_KEY` encrypts model keys, tokens, and other secrets in the
database. It is 32 random bytes in base64:

```bash
openssl rand -base64 32
```

Create it once for the deployment and store it with your recovery material. There is
no command that changes it later: a new key cannot read what the old one encrypted.
Without a key, the runtime starts, but it refuses to store credentials, including the
keys of model providers.

## Connect to PostgreSQL

Use `sslmode=verify-full` in `LIGHTSPEED_POSTGRES_URL` for a database on another
host. It encrypts the connection and checks the server's name and certificate against
the authorities that the operating system trusts. For a private authority, mount its
certificate and add `sslrootcert=/path/to/ca.pem` to the URL.

Only `lightspeed-runtime migrate` changes the schema. A normal start checks the
schema and stops if it does not match.

If another system must create the tables, without Lightspeed's migration records, set
`LIGHTSPEED_ALLOW_UNLEDGERED_SCHEMA=true`. The runtime then starts with a warning, and
you are responsible for a schema that fits. `migrate` still refuses such a database.

### PostgreSQL workload identity

With Azure Database for PostgreSQL, the runtime can log in with a Microsoft Entra token
instead of a password. The URL names the managed identity as the user and has no
password:

```dotenv
LIGHTSPEED_POSTGRES_AUTH_MODE=workload_identity
LIGHTSPEED_POSTGRES_URL=postgres://<identity-name>@<server>.postgres.database.azure.com:5432/lightspeed?sslmode=verify-full

AZURE_CLIENT_ID=<client-id>
AZURE_TENANT_ID=<tenant-id>
AZURE_FEDERATED_TOKEN_FILE=<absolute-path-to-projected-token>
```

The user is the identity's name, not its client ID. `sslmode=verify-full` is
required, because the token is sent as a password.

On the database, an Entra administrator creates a role for the identity and gives it
the database:

```sql
SELECT * FROM pgaadauth_create_principal('<identity-name>', false, false);
GRANT CONNECT ON DATABASE lightspeed TO "<identity-name>";
ALTER DATABASE lightspeed OWNER TO "<identity-name>";
```

If the database already has tables, also give their ownership to the new role with
`REASSIGN OWNED`. Run `migrate` with the same identity as the runtime.

The runtime needs a valid token only to open a connection. It renews the token after
half of its lifetime. If Microsoft Entra fails later, open connections keep working,
and new ones work until the current token expires. A start needs Microsoft Entra.

## Choose the blob backend

Lightspeed stores files, attachments, tool results, and message contents as blobs.
Blobs up to 64 KiB always go to PostgreSQL. Larger ones need object storage. **Without
it, writes above 64 KiB fail**, so add it before you work with files.

For Amazon S3 or a compatible service:

```dotenv
LIGHTSPEED_OBJECT_STORE_BUCKET=lightspeed-content
LIGHTSPEED_OBJECT_STORE_REGION=us-east-1
LIGHTSPEED_OBJECT_STORE_PREFIX=production
AWS_ACCESS_KEY_ID=<access-key-id>
AWS_SECRET_ACCESS_KEY=<secret-access-key>
```

- For another service than Amazon S3, add `LIGHTSPEED_OBJECT_STORE_ENDPOINT`, and
  `LIGHTSPEED_OBJECT_STORE_FORCE_PATH_STYLE=true` if the service needs it, as MinIO does.
- On an EC2 instance whose role may use the bucket, leave out both `AWS_` keys.

For Azure Blob storage:

```dotenv
LIGHTSPEED_OBJECT_STORE_BACKEND=azure
LIGHTSPEED_OBJECT_STORE_AZURE_ACCOUNT=yourstorageaccount
LIGHTSPEED_OBJECT_STORE_AZURE_CONTAINER=lightspeed-content
LIGHTSPEED_OBJECT_STORE_PREFIX=production
LIGHTSPEED_OBJECT_STORE_AZURE_ACCESS_KEY=<access-key>
```

Set either `LIGHTSPEED_OBJECT_STORE_AZURE_ACCESS_KEY` or
`LIGHTSPEED_OBJECT_STORE_AZURE_SAS_TOKEN`, or use
[workload identity](#azure-workload-identity) if you may not use static keys. Do
not put a SAS token in an endpoint URL.

Create the bucket or container first. The identity must be able to read, write, list,
and delete objects in it.

Large files are uploaded in parts. If the runtime is killed during such an upload, the
parts stay in the bucket: they cost storage, and a normal listing does not show them. Give
an S3 bucket a
[lifecycle rule](https://docs.aws.amazon.com/AmazonS3/latest/userguide/mpu-abort-incomplete-mpu-lifecycle-config.html)
that ends incomplete multipart uploads after a few days. Azure removes such parts by
itself after a week. Do not let a rule delete finished objects: the runtime does that
when nothing uses them any more.

One variable of this group is enough to turn object storage on, even with an empty
value. The runtime then refuses to start until the settings are complete. To
store blobs only in PostgreSQL, remove the whole group.

**Do not switch the backend, bucket, or container of a deployment that has data.** The
database records where each object is, and the runtime does not copy objects. A new
prefix is safe: it applies to new objects, and the old ones stay where they
are.

### Azure workload identity

The runtime can use Blob storage with a projected Kubernetes service account token,
without any stored key:

```dotenv
LIGHTSPEED_OBJECT_STORE_BACKEND=azure
LIGHTSPEED_OBJECT_STORE_AZURE_AUTH_MODE=workload_identity
LIGHTSPEED_OBJECT_STORE_AZURE_ACCOUNT=yourstorageaccount
LIGHTSPEED_OBJECT_STORE_AZURE_CONTAINER=lightspeed-content

AZURE_CLIENT_ID=<client-id>
AZURE_TENANT_ID=<tenant-id>
AZURE_FEDERATED_TOKEN_FILE=<absolute-path-to-projected-token>
```

The Azure Workload Identity webhook normally sets the `AZURE_*` values and mounts the
token. Set `AZURE_AUTHORITY_HOST` only for another cloud than the public one. In
Azure, add a federated credential for the runtime's service account to the identity,
and give the identity a role such as Storage Blob Data Contributor on the container.

The runtime reads the token file again for each exchange, so a rotated token needs no
restart. It contacts Microsoft Entra when it first uses a blob. A wrong path or a missing
federated credential therefore shows up at the first blob operation and not at
startup. The error says whether the token file, the exchange (with its `AADSTS`
code), or the storage request failed.

## Reach private MCP servers

By default, the runtime calls MCP servers only at public addresses and over HTTPS. This
stops an agent's configuration from reaching your internal systems. To allow a
private server:

1. Add its host name or network to `LIGHTSPEED_MCP_PRIVATE_NETWORKS`, for example
   `mcp.internal.example` or `10.20.0.0/16`, and restart the runtime.
2. Allow private access on the server's record too. See
   [Tools and MCP](../using-lightspeed/tools-and-mcp.md).

List single hosts where you can. The list also applies to URLs that bots poll and to
servers that renew OAuth tokens, and it applies to every universe.

## Set up execution environments

- **Machines that register themselves** need the two public daemon routes and
  `LIGHTSPEED_ENVIRONMENT_PUBLIC_BASE_URL`. See
  [Bring your own compute](../environments/bring-your-own-compute.md).
- **Machines from a provider**: register the provider once for the deployment with
  `lightspeed environment provider put`, then allow it in each universe with
  `lightspeed environment binding put`. See [Incus VMs](../environments/incus-vms.md).
- **Daemons that the runtime dials** at an address that a user of the API
  supplies are refused unless you set `LIGHTSPEED_ALLOW_EXTERNAL_ENVIRONMENTS=true` on the
  processes with the `environment-gateway` role. Set it only if everyone with
  access to the API may make the runtime connect to any address that it can reach.

The daemon has settings of its own, on the machine where it runs. See the
[reference](../reference/environment-variables.md#environment-daemon).

## Describe models

The runtime has a catalog of what it knows about models: token limits, whether a model
reads text, images, PDFs, or audio, which APIs serve it, tool support, reasoning efforts,
and prices. Sessions use it to compact a conversation before it is too long and to send
only media that the model can read. `lightspeed model list` uses it to show each model for
what it can do, and to leave out models that are not recommended.

The catalog has three layers. Each one overrides the one before:

1. Built-in data for OpenAI, Anthropic, and DeepSeek.
2. What the provider reports in its model list.
3. Your own YAML files, named in `LIGHTSPEED_MODEL_CATALOG_FILES`.

Write a file for models that Lightspeed does not know, or to correct or forbid some. It
contains only what differs:

```yaml
version: 1

# Applies to a model at every provider.
models:
  acme-finetune:
    input: [text]
    limits: { context: 32000, output: 8000 }

# Applies to one provider, by the ID that you gave it.
providers:
  litellm:
    models:
      deepseek-v4-pro:
        limits: { context: 128000, output: 32000 }
      claude-opus-5-6:
        input: [text, image]   # this proxy drops PDFs
      studio-image-2:
        apiKinds: ["openai:images"]
        input: [text, image]
      text-embedder:
        apiKinds: []           # nothing that Lightspeed can call
  openrouter:
    deny: ["*:free"]
```

- A key matches the model ID itself, its versions with a date, and the ID behind a
  vendor prefix such as `deepseek/deepseek-v4-pro`. Upper and lower case are the
  same, and so are a dot and a hyphen between digits. `*` stands for any text. A
  `match` list adds more IDs.
- An entry under a provider wins over a general one, and an exact ID wins over one with
  `*`. Prices are allowed only under a provider.
- `apiKinds` says which [APIs of the provider](../using-lightspeed/models-and-credentials.md#connect-an-openai-compatible-provider)
  serve a model, and so whether it writes text, decides, makes images, or transcribes.
  Without it, the model is listed under every API of its provider. An empty list keeps it
  out of all lists. It is allowed only under a provider, and [replaces the built-in
  list](#restrict-the-apis-of-models).
- `visibility: hidden` says that a model is not recommended, such as an old one. It is left
  out of lists, but still works by name. `visibility: denied` and the lists `deny` and
  `allow` refuse it.
- A model with `tools: false` cannot run agents, but can still be asked directly.

### Restrict the APIs of models

An entry in your file wins over the built-in data, even if its key is less exact. With
`apiKinds` under `"*"`, you replace the API kinds of every model of the provider. Its image,
decision, and transcription models are then no longer found for these operations.

To restrict only models that run agents, name them:

```yaml
version: 1
providers:
  openai:
    models:
      "gpt-5*": { apiKinds: ["openai:responses"] }
```

### Load and check the files

`LIGHTSPEED_MODEL_CATALOG_FILES` takes files and folders, separated by commas. From a
folder, the runtime reads the `*.yaml` files in the order of their names. An invalid
file stops the runtime at startup with the file and the line.

The catalog does not choose a model. Each universe has its own
[default models](../using-lightspeed/models-and-credentials.md).

To see the merged catalog with the file that set each field:

```bash
lightspeed api deployment/model-catalog/read
```

## Check a change

A healthy listener does not prove that a new setting works. Restart the process, look at
its first log lines, and then use what you changed: open an old file after a storage
change, finish a run after a Temporal or provider change, run a harmless command
on a machine after a routing change.

| Symptom | What to check |
| --- | --- |
| A new value has no effect | Restart the process. For a container, create it again: `docker restart` keeps the old environment. |
| A process without the `environment-gateway` role does not start | Set `LIGHTSPEED_ENVIRONMENT_GATEWAY_URL` and `LIGHTSPEED_ENVIRONMENT_GATEWAY_TOKEN`. |
| The runtime asks for a bucket that you do not want | Remove every `LIGHTSPEED_OBJECT_STORE_*` variable, including empty ones. |
| New files work and old ones are missing | The backend, bucket, or container changed. Set the old one again. |
| Stored credentials cannot be decrypted | Use the master key that was set when they were stored. |
