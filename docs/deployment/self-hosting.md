# Self-host Lightspeed

This guide installs the Lightspeed runtime on one Linux server, connects it to
your PostgreSQL and Temporal services, and ends with a chat through the
`lightspeed` command. You build the runtime's container image from source.

Read the [deployment overview](overview.md) first if the parts are new to you. To
try Lightspeed on your own computer, use the
[quickstart](../getting-started/quickstart.md): it starts everything for you, but its
databases and secrets are not made for a server.

## What you need

- A Linux x86_64 server with [Docker](https://docs.docker.com/engine/install/), Git,
  curl, and OpenSSL.
- [Node.js](https://nodejs.org/) 24.21 or newer to build and run the command line.
  You can also do that part on another computer.
- An empty PostgreSQL database, called `lightspeed` here, and a user who may create
  tables in it.
- A Temporal service with a namespace for Lightspeed, called `lightspeed` here. With
  the Temporal CLI, you create one with
  `temporal operator namespace create --namespace lightspeed`. If you run the Temporal
  server yourself, also [change two of its
  settings](configuration.md#set-up-the-temporal-server). With the defaults, tool calls
  are slow.
- An API key for a model provider, such as OpenAI or Anthropic.
- A DNS name and an HTTPS reverse proxy, if you want bots with webhooks or machines
  that connect from outside. This guide uses `lightspeed.example.com`.

The containers must be able to reach PostgreSQL and Temporal. `localhost` in a
container means the container itself, so use a host name or a private address. If
one of the services runs in a container on the same server, add that container to
the Docker network `lightspeed` that you create below and use its name.

The runtime also needs outbound HTTPS to the model providers and MCP servers that
your agents use.

## Get the runtime

Choose a version `runtime-v…` from the
[releases](https://github.com/smartcomputer-ai/lightspeed/releases) and download its
image:

```bash
LIGHTSPEED_RUNTIME_IMAGE=ghcr.io/smartcomputer-ai/lightspeed/runtime:0.20.0
docker pull "$LIGHTSPEED_RUNTIME_IMAGE"
```

Keep using this terminal, or set `LIGHTSPEED_RUNTIME_IMAGE` again in a new one.

To build the image yourself, follow the next section. Otherwise continue with [the command
line](#build-the-command-line).

### Build the runtime

Clone the repository and name your image after the commit, so that you can tell versions
apart later. To run something other than the latest state, check out its commit before the
last command.

```bash
git clone https://github.com/smartcomputer-ai/lightspeed.git
cd lightspeed
LIGHTSPEED_RUNTIME_IMAGE="lightspeed-runtime:$(git rev-parse --short=12 HEAD)"
```

Build the container image that holds the Rust compiler and the other build tools:

```bash
docker build --platform linux/amd64 \
  --file release/build-env.Dockerfile --tag lightspeed-build .
```

Compile the runtime in it. The two volumes keep downloads and compiled code for the
next build. The first build takes a while.

```bash
mkdir -p dist/bin
docker run --rm --platform linux/amd64 \
  --volume lightspeed-cargo-registry:/usr/local/cargo/registry \
  --volume lightspeed-build-target:/build \
  --env CARGO_TARGET_DIR=/build \
  --volume "$PWD:/workspace" \
  lightspeed-build bash -c '
    cargo build --release --locked --package temporal-runtime &&
    install -m 0755 /build/release/lightspeed-runtime dist/bin/ &&
    strip dist/bin/lightspeed-runtime'
```

Put the program into an image that contains only what it needs to run:

```bash
docker build --platform linux/amd64 \
  --file release/runtime.Dockerfile \
  --build-arg LIGHTSPEED_GIT_SHA="$(git rev-parse HEAD)" \
  --tag "$LIGHTSPEED_RUNTIME_IMAGE" .
docker run --rm "$LIGHTSPEED_RUNTIME_IMAGE" --version
```

The last command prints the version, the commit, and the target.

## Build the command line

```bash
npm ci
npm run build
sudo install -m 0755 cli/dist/lightspeed.js /usr/local/bin/lightspeed
lightspeed --version
```

`lightspeed` is one file that needs only Node.js. You can build it on your own
computer instead, or copy it there.

## Configure the runtime

Create a private folder for the deployment, outside the source code:

```bash
mkdir -p "$HOME/lightspeed-deployment"
chmod 700 "$HOME/lightspeed-deployment"
cd "$HOME/lightspeed-deployment"
umask 077
```

Create the two secrets:

```bash
openssl rand -base64 32 > master-key
lightspeed token generate-secret > cli-token
```

- `master-key` encrypts the credentials that you store in Lightspeed. **Keep a copy in
  your secret manager.** If you lose or change it, the stored credentials cannot be
  read any more.
- `cli-token` is a runtime token. Whoever has it can do everything in this
  deployment.

Create the file `runtime.env` in this folder. Replace the values in angle
brackets:

```dotenv
LIGHTSPEED_POSTGRES_URL=postgres://<user>:<password>@<database-host>:5432/lightspeed?sslmode=verify-full
TEMPORAL_ADDRESS=<temporal-host>:7233
TEMPORAL_NAMESPACE=lightspeed

LIGHTSPEED_AUTH_MODE=authenticated
LIGHTSPEED_API_TOKEN_CLI=<content of cli-token>
LIGHTSPEED_SECRETS_MASTER_KEY=<content of master-key>

LIGHTSPEED_GATEWAY_BIND=0.0.0.0:18080
LIGHTSPEED_PUBLIC_BIND=0.0.0.0:18082
LIGHTSPEED_ENVIRONMENT_GATEWAY_BIND=0.0.0.0:18083
LIGHTSPEED_PUBLIC_BASE_URL=https://lightspeed.example.com
LIGHTSPEED_ENVIRONMENT_PUBLIC_BASE_URL=https://lightspeed.example.com
LIGHTSPEED_ENVIRONMENT_GATEWAY_URL=http://127.0.0.1:18083

LIGHTSPEED_LOG_FORMAT=json
```

Docker reads this file literally. Write `KEY=value` without `export` and without
quotes.

| Setting | What to know |
| --- | --- |
| `LIGHTSPEED_POSTGRES_URL` | Encode special characters in the password for a URL. `verify-full` checks the server's certificate against the usual public authorities. Leave `sslmode` out only for a database without TLS on a private network. |
| `TEMPORAL_ADDRESS` | With only an address and a namespace, the connection has no encryption and no login. If your Temporal service needs TLS, a client certificate, or an API key, see [Secure the Temporal connection](configuration.md#secure-the-temporal-connection). |
| `LIGHTSPEED_API_TOKEN_CLI` | You choose the part after `LIGHTSPEED_API_TOKEN_`. It names the token, here `cli`. Give each service that calls the runtime a token of its own. |
| The three `_BIND` settings | The addresses inside the container. The command that starts the container decides who can reach them. |
| The two `_PUBLIC_BASE_URL` settings | The address of your reverse proxy. Lightspeed builds webhook URLs from the first. Machines connect to the second and sign it, so it must be exact. The runtime does not start here without it, so set it even if you do not have the proxy yet. |
| `LIGHTSPEED_ENVIRONMENT_GATEWAY_URL` | How the runtime's workers reach their own environment gateway. This address is right as long as one container runs all roles. |

Blobs up to 64 KiB are stored in PostgreSQL. **Larger files and results fail until you
add object storage.** The chat at the end of this guide works without it. For real
use, [choose a blob backend](configuration.md#choose-the-blob-backend) and add its
settings to this file.

## Migrate and start the runtime

Create the network and the database schema:

```bash
docker network create lightspeed
docker run --rm --network lightspeed --env-file runtime.env \
  "$LIGHTSPEED_RUNTIME_IMAGE" migrate
```

`migrate` prints the schema revision before and after. The runtime never migrates by
itself. It refuses to start if the database does not match, so run `migrate`
again before you start a newer version.

Start the runtime:

```bash
docker run --detach --name lightspeed-runtime \
  --network lightspeed \
  --restart unless-stopped \
  --stop-timeout 30 \
  --env-file runtime.env \
  --publish 127.0.0.1:18080:18080 \
  --publish 127.0.0.1:18082:18082 \
  --publish 127.0.0.1:18083:18083 \
  "$LIGHTSPEED_RUNTIME_IMAGE"
```

The ports are open only on the server itself. **Keep `127.0.0.1:` in front of port
18080**: Docker opens a port without an address to every network, often past the
server's firewall.

Wait until the API answers `ok`:

```bash
curl --fail --retry 30 --retry-all-errors --retry-delay 2 http://127.0.0.1:18080/health
```

If it does not, read `docker logs lightspeed-runtime`. The last lines name the setting
or the service that is missing.

## Connect the command line

On the server, in the same folder:

```bash
lightspeed connect add production --url http://127.0.0.1:18080 --token-stdin < cli-token
lightspeed connect use production
```

To work from your own computer, open an SSH tunnel and leave it open. Then run the
same two commands there, with a copy of the token:

```bash
ssh -N -L 18080:127.0.0.1:18080 <user>@<server>
```

The CLI saves the token in a file that only you can read. You can delete `cli-token`
once `runtime.env` and your connection have it.

A new deployment is empty. Create a universe, which holds the sessions, files, and
credentials of one team, and select it:

```bash
lightspeed universe create --handle main --name "Main"
lightspeed universe use main
```

## Verify with a chat

Store the key of your model provider and see which models it offers:

```bash
read -rs OPENAI_API_KEY && export OPENAI_API_KEY    # paste the key, then press Enter
lightspeed model provider put openai --api-key-env OPENAI_API_KEY
lightspeed model list
```

For Anthropic, use `anthropic` and `ANTHROPIC_API_KEY`. Choose one of the listed
models as the default, with the provider and API from the same line:

```bash
lightspeed model defaults set agent-run \
  --provider openai --api-kind openai:responses --model MODEL_ID
```

Send a message:

```bash
lightspeed chat "Say hello in five languages."
```

An answer proves that the API, the database, Temporal, the workers, and the model
provider work together. Now check that the session survives a restart:

```bash
docker restart lightspeed-runtime
curl --fail --retry 30 --retry-all-errors --retry-delay 2 http://127.0.0.1:18080/health
lightspeed chat --resume "Which languages did you use?"
```

`lightspeed chat` without a message opens the interactive chat.

## Configure the public edge

You need this step for bots with webhook triggers, and for machines that
[register from outside](../environments/bring-your-own-compute.md). Skip it if you use
neither.

Let your HTTPS reverse proxy forward exactly these paths, and nothing else:

| Public path | Forward to | Used by |
| --- | --- | --- |
| Prefix `/ingress/webhooks/bots/` | `http://127.0.0.1:18082` | Systems that send events to bots |
| Exactly `/environments/connect` | `http://127.0.0.1:18083` | Environment daemons, WebSocket |
| Exactly `/environments/data` | `http://127.0.0.1:18083` | Environment daemons, WebSocket |
| Everything else | Refuse, for example with 404 | |

- Keep the path and the query as they are.
- Match the two daemon routes exactly. The prefix `/environments/` also has private
  routes of the runtime.
- Forward WebSocket upgrades, pass WebSocket pings on, allow messages of up to
  16 MiB, and do not close a quiet connection before 60 seconds.
- Allow webhook bodies of up to 1 MiB.
- Do not forward port 18080. See [Reach the API from other hosts](#reach-the-api-from-other-hosts).

With nginx on the same server:

```nginx
server {
  listen 443 ssl;
  server_name lightspeed.example.com;
  ssl_certificate     /etc/ssl/lightspeed/fullchain.pem;
  ssl_certificate_key /etc/ssl/lightspeed/privkey.pem;

  location /ingress/webhooks/bots/ {
    proxy_pass http://127.0.0.1:18082;
    proxy_set_header Host $host;
  }

  location = /environments/connect {
    proxy_pass http://127.0.0.1:18083;
    proxy_http_version 1.1;
    proxy_set_header Host $host;
    proxy_set_header Upgrade $http_upgrade;
    proxy_set_header Connection "upgrade";
    proxy_read_timeout 1h;
  }

  location = /environments/data {
    proxy_pass http://127.0.0.1:18083;
    proxy_http_version 1.1;
    proxy_set_header Host $host;
    proxy_set_header Upgrade $http_upgrade;
    proxy_set_header Connection "upgrade";
    proxy_read_timeout 1h;
  }

  location / {
    return 404;
  }
}
```

If the proxy runs in a container, add it to the network `lightspeed` and forward to
`http://lightspeed-runtime:18082` and `http://lightspeed-runtime:18083`.

Check from another computer that the API is not public:

```bash
curl --include https://lightspeed.example.com/api/v1/universes
```

The answer must be the proxy's 404. A 401 that asks for a token comes from the
runtime and means that the proxy forwards too much. To check the daemon routes, follow
[Bring your own compute](../environments/bring-your-own-compute.md) with
`wss://lightspeed.example.com/environments/connect`.

## Reach the API from other hosts

A runtime token has full authority over every universe. The runtime has no
accounts, no per-user permissions, and no rate limits. Treat port 18080 like the
port of a database:

- **One administrator**: use the SSH tunnel from above.
- **Your backend on the same server**: add its container to the network `lightspeed`
  and call `http://lightspeed-runtime:18080/api/v1`.
- **Your backend on other hosts**: publish the port on the server's private address,
  `--publish <private-address>:18080:18080`, and let the firewall admit only those
  hosts. The runtime itself speaks plain HTTP. If others can read traffic on that
  network, put a TLS proxy on the private address. The proxy must not buffer responses,
  because the API streams events, and must admit upload bodies of up to 512 MiB.
- **Browsers, mobile apps, and customers**: never directly. Your backend checks
  what the person may do and calls the runtime. See
  [Build with the API and SDKs](../integrating-and-extending/api-and-sdks.md).

## Next

- [Add object storage](configuration.md#choose-the-blob-backend) before you work with
  files.
- [Create your first agent](../getting-started/first-agent.md) with its own
  instructions and files.
- [Connect a machine](../environments/bring-your-own-compute.md) when agents need a
  shell.
- [Operate Lightspeed](operations.md) covers health, logs, scaling, and cleanup.
  [Upgrades and recovery](upgrades-and-recovery.md) covers new versions and backups.
  [Troubleshooting](troubleshooting.md) helps when something fails.
