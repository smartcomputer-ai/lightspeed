# Local development

Run the runtime from your checkout, change the code, and see the result.
PostgreSQL, object storage, and Temporal run in Docker. The Rust processes run
on your computer, so you can rebuild and restart them without losing data.

If you have not run Lightspeed before, start with
[Get started](../getting-started/quickstart.md). It lists the tools you need.
This page continues from there.

## Set up a checkout

Run all commands from the root of the repository. Besides the tools of the
quickstart, you need:

- Node.js 24.21.0 or newer with npm, for the TypeScript SDK and the CLI.
- [uv](https://docs.astral.sh/uv/), if you change the Python SDK or the public
  API.

[`rust-toolchain.toml`](../../rust-toolchain.toml) selects the Rust version, and
rustup installs it on the first build.

Start the runtime:

```bash
cp .env.example .env    # set OPENAI_API_KEY or ANTHROPIC_API_KEY
./dev.sh
```

In a second terminal, build the CLI and connect it to this runtime:

```bash
npm install
npm run build
alias lightspeed="$PWD/cli/dist/lightspeed.js"
lightspeed connect dev
lightspeed chat
```

The launcher stores the keys from `.env` in a shared vault for its development
universe, and chooses default models for that provider. You can also start
without a key and add one later with
`lightspeed model provider put openai --api-key-env OPENAI_API_KEY`.

## Choose what to run

| Command | What it starts |
| --- | --- |
| `./dev.sh` or `./dev.sh runtime` | The infrastructure, the runtime, and a local environment daemon. |
| `./dev.sh infra` | Only PostgreSQL, pgAdmin, MinIO, and Temporal. Use it for live tests, or to start the runtime by hand. The command returns when they are ready. |

`./dev.sh --plan runtime` prints what a profile would do without starting it.
Only one launcher can run in a checkout. The
[launcher guide](../../scripts/dev/README.md) describes its options, tokens,
and ports, and how to run
[each role of the runtime by hand](../../scripts/dev/README.md#manual-runtime-roles).

The runtime profile serves:

| Service | Address |
| --- | --- |
| HTTP API | `http://127.0.0.1:18080/api/v1` |
| Public webhooks of bots | `http://127.0.0.1:18082/ingress/webhooks/bots/…` |
| Environment gateway, for daemons and workers | `http://127.0.0.1:18083` |
| Local environment daemon | `ws://127.0.0.1:19091/` |
| Temporal UI | `http://localhost:8233` |
| pgAdmin | `http://localhost:15080` |
| MinIO console | `http://localhost:29001` |

The daemon runs commands as your own user. Its working directory,
`.lightspeed-dev/envd/workspace`, is not a sandbox. A session cannot use it
until you
[attach it](../environments/bring-your-own-compute.md#direct-attachment-for-local-development).
Pass `--no-envd` when you do not need a machine.

## Find the code that owns a behavior

Decide first which layer makes the decision. The CLI, the API, and the runtime
may all take part in one user action, but each has its own responsibility.

| If you change | Start in |
| --- | --- |
| What an agent does next, scheduling, or replayed session state | `harness/harness`. Decisions are deterministic, and effects are emitted as intents. |
| Names of operations, request fields, or responses | `api`. Follow [Changing contracts](changing-contracts.md) for the generated clients. |
| How a request to a model looks | `harness/llm-clients` for the provider's API, `harness/llm-runtime` for how a session uses it. |
| What a tool does | `harness/tools`, and `harness/codemode` for JavaScript. |
| Durable execution, retries, or activities | `runtime/temporal-workflow` for workflow decisions, `runtime/temporal-runtime` for the work itself. |
| Storage | `runtime/store-pg`. |
| Bots, credentials, MCP servers, or profiles | The crate of that name in `runtime/` for records and rules, `runtime/temporal-runtime` for I/O. |
| Machines | The protocol, daemon, client, and providers in `environments/`. See [Environment providers](../integrating-and-extending/environment-providers.md). |
| The command line and terminal chat | `cli`, with the transcript in `sdks/transcript`. |

[Architecture](../how-it-works/architecture.md) explains these responsibilities.

For example, if a command of the CLI behaves wrongly, call the same operation
with `lightspeed api`. If the result is right, the fault is in the CLI. If it is
wrong, follow the request to the command that the session admits, the decision
of the reducer, and its effect. The layer that decides wrongly is also the place
for the regression test.

## Edit, check, and restart

### Rust

The launcher does not watch Rust files. Run the focused test first. Then stop
the launcher with Ctrl+C and start it again:

```bash
cargo test -p harness
./dev.sh
```

A restart rebuilds what changed and applies new migrations. Sessions, files,
and Temporal keep their state. The CLI stays connected.

### TypeScript

Run the CLI from its source, without a build:

```bash
npm run dev --workspace @lightspeed-ai/cli -- chat
```

The CLI uses the built SDK. After a change in `sdks/typescript/src`, build it
with `npm run build --workspace @lightspeed-ai/sdk`. Check your change with:

```bash
npm run test --workspace @lightspeed-ai/cli
npm run typecheck --workspace @lightspeed-ai/cli
```

### Python

```bash
cd sdks/python
uv sync --locked
uv run pytest
uv run mypy
```

[Testing and evaluation](testing-and-evaluation.md) explains which wider checks
a change needs.

## Inspect and reset local state

`./dev.sh status` shows the launcher and the Docker services. If a start fails,
the last error names the step, shows recent output, and says what to check next.
Temporal's UI shows the workflows behind sessions and bots. pgAdmin
[needs the connection settings](../../scripts/dev/README.md#services) once.

Stopping the runtime and deleting its data are separate commands:

| Command | Effect |
| --- | --- |
| Ctrl+C, or `./dev.sh stop` | Stops the processes on your computer. The Docker services keep running. |
| `./dev.sh down` | Also stops the Docker services. Their data stays. |
| `./dev.sh down --volumes` | Also deletes the data. |
| `./dev.sh reset` | Creates an empty, migrated database and deletes the stored objects and the launcher's saved tokens. Stop the launcher first. |

After a reset, start `./dev.sh` and run `lightspeed connect dev` again.

A reset does not change Temporal. If your change breaks the replay of
[retained workflow histories](changing-contracts.md#change-a-workflow-contract),
use a new Temporal namespace as well. Create it while the services run:

```bash
docker exec lightspeed-temporal temporal operator namespace create --namespace my-change
```

Set `TEMPORAL_NAMESPACE=my-change` in `.env` and restart. The launcher does not
create the namespace for you.

If the runtime refuses a migration because its checksum changed, the database was
migrated with an earlier version of that file. Deleting rows does not repair it.
See [Database migrations](changing-contracts.md#database-migrations).

## Change the documentation

The manual is the Markdown in `docs/`. It must read well on GitHub, and
<https://ls.bot/docs/> is built from the same files. Start a page with one
`# Title` and a short paragraph that says what the page is for: they become the
title and the description on the site. Use relative links between files.

Check that every link leads to a file:

```bash
npm run check:docs
```

`api/contract/api-reference.md` and
`runtime/temporal-workflow/contract/workflow-contract.md` are generated. Change
the documentation comments in Rust, and
[regenerate them](changing-contracts.md#regenerate-the-public-api-and-consumers).
