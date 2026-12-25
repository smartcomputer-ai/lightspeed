# Development launcher

`./dev.sh` runs Lightspeed from a checkout. This page describes the launcher
itself: its options, tokens, ports, and services, and how to start parts of the
stack without it.

To set up a checkout and work on the code, read
[Local development](../../docs/development/local-development.md). For tests, read
[Testing and evaluation](../../docs/development/testing-and-evaluation.md).

## Unified supervisor

| Command | What it does |
| --- | --- |
| `./dev.sh` | Starts the profile `runtime`: infrastructure, migrations, the runtime, and a local environment daemon. |
| `./dev.sh infra` | Starts PostgreSQL, pgAdmin, MinIO, and Temporal, and returns. |
| `./dev.sh --plan runtime` | Prints the processes, ports, and checks of a profile, and starts nothing. |
| `./dev.sh status` | Shows the launcher and the Docker services. |
| `./dev.sh stop` | Stops the launcher from another terminal, as Ctrl+C does. The Docker services keep running. |
| `./dev.sh down [--volumes]` | Also stops the Docker services. `--volumes` deletes their data. |
| `./dev.sh reset` | Creates an empty, migrated database, deletes the objects of Lightspeed in MinIO, and deletes the saved tokens. The launcher must be stopped. |

Options for a start:

| Option | Effect |
| --- | --- |
| `--no-envd` | Does not start the environment daemon. `LIGHTSPEED_DEV_ENVD=off` does the same. |
| `--require-api-keys` | Fails if `.env` has neither `OPENAI_API_KEY` nor `ANTHROPIC_API_KEY`, for example in CI. |
| `--no-token-bootstrap` | Fails if there is no token, instead of generating one. |
| `--debug` | Adds the launcher's stack traces to errors. |

The launcher runs PostgreSQL, MinIO, and Temporal in Docker, and the Rust
processes with `cargo run` on your computer. It reads `.env` in the root of the
checkout. It keeps its state in `.lightspeed/`, and the daemon's files in
`.lightspeed-dev/`. Git ignores both.

If the runtime stops while the launcher runs, the launcher starts it again, for
example after your computer slept. It gives up when that happens too often. The
exit of any other process stops the launcher.

### Ports

| Listener | Default | Variable |
| --- | --- | --- |
| HTTP API | `127.0.0.1:18080` | `LIGHTSPEED_GATEWAY_BIND` |
| Public webhooks of bots | `127.0.0.1:18082` | `LIGHTSPEED_PUBLIC_BIND` |
| Environment gateway | `127.0.0.1:18083` | `LIGHTSPEED_ENVIRONMENT_GATEWAY_BIND` |
| Environment daemon | `127.0.0.1:19091` | `LIGHTSPEED_ENVD_LISTEN` |

If you move the API, also set `LIGHTSPEED_API_URL`. The launcher checks that all
ports are free before it starts anything.

Behind a reverse proxy, set `LIGHTSPEED_PUBLIC_BASE_URL` for the URLs of
webhooks and `LIGHTSPEED_ENVIRONMENT_PUBLIC_BASE_URL` for the address that
daemons register with. Keep the HTTP API private.

The
[environment-variable reference](../../docs/reference/environment-variables.md)
lists all variables.

### Tokens and the CLI

The runtime requires a token. On the first start, the launcher generates one for
the CLI and saves it, readable only by you, in `.lightspeed/cli/cli.token`. It
keeps the token until you run `reset`. `lightspeed connect dev` finds it from
any folder of the checkout.

To use your own token of at least 32 characters, set `LIGHTSPEED_API_TOKEN_CLI`
or `LIGHTSPEED_API_TOKEN_CLI_FILE`. To run without tokens on your own computer:

```bash
LIGHTSPEED_AUTH_MODE=single ./dev.sh
```

### Model keys and defaults

The launcher creates a universe with the handle `development`. It stores
`OPENAI_API_KEY` and `ANTHROPIC_API_KEY` from `.env` in a shared vault, also
named `development`, and attaches the vault to the universe. A key that you
remove from `.env` is removed from the vault at the next start. No process gets
the keys in its environment.

The launcher also sets the default models of this universe, for OpenAI if both
keys are there. It does so only as long as nobody has chosen others: a default
that you set or clear stays as it is. Without a key, use
`lightspeed model provider put` and `lightspeed model defaults set`.

### Environment daemon

The local `lightspeed-envd` runs commands as your own user. Its working
directory is `.lightspeed-dev/envd/workspace`, which is not a sandbox. The
launcher does not add it to a universe;
[attach it](../../docs/environments/bring-your-own-compute.md#direct-attachment-for-local-development)
when you need it.

### Startup errors

An error names the step that failed, shows the last output of the process or the
last result of the health check, and suggests what to do next. The launcher then
stops its processes and leaves Docker running. A failed migration is no reason to
reset your database: read the error first.

## Services

| Service | Address | Login |
| --- | --- | --- |
| PostgreSQL | `localhost:15432`, database `lightspeed` | `lightspeed` / `lightspeed` |
| pgAdmin | `http://localhost:15080` | none |
| MinIO, S3-compatible API | `http://localhost:29000` | `minioadmin` / `minioadmin` |
| MinIO console | `http://localhost:29001` | the same |
| Temporal | `localhost:7233` | none |
| Temporal UI | `http://localhost:8233` | none |

To see the database in pgAdmin, register a server there with the host name
`postgres`, port `5432`, database `lightspeed`, and the login above. pgAdmin runs
inside the Docker network, so `localhost:15432` does not work there. From your
computer, use:

```text
postgres://lightspeed:lightspeed@localhost:15432/lightspeed
```

The launcher uses the Temporal namespace `default`, or the one in
`TEMPORAL_NAMESPACE`, which must exist. It registers the search attributes
`LightspeedUniverseId`, `LightspeedBotTriggerId`, and `LightspeedBotId` there.
No workflow sets them.

## Manual runtime roles

Start parts by hand to use a debugger or to test roles in separate processes.
Stop the launcher first, because both use the same ports:

```bash
./dev.sh infra
source scripts/dev/env.sh
export LIGHTSPEED_AUTH_MODE=single    # no token; only on your own computer
cargo run -p temporal-runtime -- migrate
cargo run -p temporal-runtime
```

`env.sh` sets the addresses, the local credentials, and a key for stored secrets,
and prints most of them. It works in Bash and Zsh. This key is public. Never use
it outside development.

Without options, the runtime runs all its roles in one process:

| Role | Work |
| --- | --- |
| `gateway` | The HTTP API and the public webhooks |
| `environment-gateway` | Connections to daemons and providers, and the lifecycle of environments |
| `sessions` | Workflows and activities of sessions |
| `bots` | Workflows and activities of bots |
| `code` | JavaScript of code mode |

To split them, start each group in its own terminal. Run the lines with
`env.sh` and `LIGHTSPEED_AUTH_MODE` in each:

```bash
cargo run -p temporal-runtime -- --roles gateway,environment-gateway
```

```bash
cargo run -p temporal-runtime -- --roles sessions,bots,code
```

The second process reaches environments through
`LIGHTSPEED_ENVIRONMENT_GATEWAY_URL`, which `env.sh` sets.

Connect the CLI to a runtime in single mode, and chat:

```bash
lightspeed connect add local --single --url http://127.0.0.1:18080/api/v1
lightspeed --connection local chat
```

These live tests show that the parts work together. They share the state of the
services, so run one at a time:

```bash
source scripts/dev/env.sh

# A session with a fake model
cargo test -p temporal-runtime --test sessions_live \
  temporal_live_session_start_then_run_start_completes_fake_runs \
  -- --ignored --test-threads=1 --nocapture

# A session with OpenAI: needs OPENAI_API_KEY, and costs money
cargo test -p temporal-runtime --test sessions_live \
  temporal_live_session_start_then_run_start_completes_openai_run \
  -- --ignored --test-threads=1 --nocapture

# The lifecycle of environments with a fake provider
cargo test -p temporal-runtime --test environment_provider_live \
  -- --ignored --test-threads=1 --nocapture

# Storage
cargo test -p store-pg --test store_pg_live -- --ignored
```

The test with OpenAI uses the model in `LIGHTSPEED_OPENAI_MODEL`,
`OPENAI_RESPONSES_MODEL`, or `OPENAI_LIVE_MODEL`, if one is set.

## Files

| File | Purpose |
| --- | --- |
| `stack.mjs` | The entry point behind `./dev.sh`. |
| `launcher.mjs` | Profiles, processes, and commands. A product built on the runtime can pass its own to `launch()`. |
| `cli-connection.mjs` | Tokens, the development vault, and default models. |
| `docker-compose.yaml` | The Docker services. |
| `env.sh`, `lib/common.sh` | Variables and their defaults. |
| `infra/` | The steps behind `infra`, `down`, and `reset`. Use `./dev.sh` instead of calling them. |
