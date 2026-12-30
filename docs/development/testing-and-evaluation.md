# Testing and evaluation

Choose the tests that give evidence for your change. A change can affect the
decisions an agent makes, whether they survive a restart, or how well a model
uses a tool, and each needs a different test. Start with the smallest test of
the changed behavior, then check the components that use it.

| Check | What it establishes |
| --- | --- |
| Unit and reducer tests | A local rule produces the expected state, decision, or error. |
| Replay and checkpoint tests | Recorded facts reconstruct the expected state, including when recovery starts from a checkpoint. |
| In-process runner tests | The core and fake adapters cooperate, including recording failures and continuing execution. |
| Live integration tests | Real services agree across a PostgreSQL, Temporal, daemon, or provider boundary. |
| Prompt evaluations | A selected model completes a case with the available tools under the tested conditions. |

For example, an evaluation can show that a model finds a piece of information in
a file. It cannot show that a run continues correctly after a worker restarts. A
replay test can show that without a single model call.

## Start with a focused check

[Set up the checkout](local-development.md#set-up-a-checkout), then run tests
from the root of the repository. Rust tests can select a crate, a test target,
and a name:

```bash
cargo test -p harness
cargo test -p temporal-workflow --lib every_checkpoint_cut_reduces_to_the_same_state
cargo test -p temporal-runtime --lib checkpoint_plus_tail_matches_full_replay
```

The two named tests use local fixtures and in-memory state; they don't need
Temporal or PostgreSQL. `--lib` selects unit tests, while `--test <suite>`
selects a file under a crate's `tests/` directory. Add `-- --nocapture` when
test output will help diagnose a failure.

The TypeScript packages use Vitest:

```bash
npm run test --workspace @lightspeed-ai/sdk
npm run test --workspace @lightspeed-ai/cli -- test/profile.test.ts
npm run typecheck --workspace @lightspeed-ai/cli
```

The transcript of the terminal chat is the package
`@lightspeed-ai/transcript`. The CLI's chat tests run the real interface against
a small HTTP server and read the result from a terminal emulator.

The Python SDK in `sdks/python` is not an npm package. Its tests and type check
run through [uv](https://docs.astral.sh/uv/):

```bash
cd sdks/python
uv run pytest
uv run mypy
```

## Test the rule and its consequences

Unit tests live beside their implementation in `mod tests`. Integration tests
belong under `tests/` when they exercise a crate boundary or I/O. Keep test
state distinct: use unique identifiers and temporary paths so unrelated tests
can run in parallel. Async Rust tests use Tokio's current-thread flavor unless
concurrency is the behavior being tested.

Assert the behavior that matters. Prefer a typed error to matching incidental
message wording. If a prerequisite is missing, fail with a useful explanation;
external and credentialed tests should be explicitly `#[ignore]`, rather
than silently returning success when an environment variable is absent.

For deterministic harness changes, include replay coverage. A useful pattern
is to apply commands, retain the committed events, reconstruct state from
those events, and compare it with the original result. When checkpoints are
involved, compare a full reduction with checkpoint-plus-tail recovery. The
existing [rehydration test](../../runtime/temporal-workflow/src/rehydrate.rs)
checks every cut in a small opened/closed fixture. That demonstrates the
technique; a new behavior needs a history that actually exercises it.

The harness's
[native-output replay test](../../harness/harness/src/core/drive.rs) also
checks that recorded provider-neutral facts reconstruct the result without
reading provider blobs. The
[checkpoint tests](../../runtime/temporal-runtime/src/checkpoint.rs) cover
equivalent recovery and falling back to the authoritative log when a
checkpoint is malformed. [Agent loop and durability](../how-it-works/agent-loop-and-durability.md)
explains the model behind them.

When the behavior needs an execution loop, use the
[test-support runner](../../harness/test-support/src/lib.rs). Its fake
adapters and in-memory stores let tests exercise failures such as an LLM I/O
error being recorded before the drive continues. Hosted transport and workflow
behavior need their own tests.

## Check contracts and the wider build

Generated contracts have their own freshness and compatibility tests:

```bash
cargo test -p api --test schema_artifacts
cargo test -p temporal-workflow --test workflow_contract
```

These compare exports with the committed artifacts and validate serialized
examples or protocol vectors. Follow [Changing contracts](changing-contracts.md)
when one fails after an intentional API or workflow change. Fix the authored
source and regenerate its consumers; don't repair a generated file by hand.

For a broader Rust change, run what CI runs:

```bash
cargo fmt --all -- --check
CARGO_BUILD_WARNINGS=deny cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
scripts/release/verify-metadata.sh
```

`cargo test` does not run ignored tests. CI also runs one of them, the
migration test in `runtime/store-pg/tests/migrations_live.rs`, against a real
PostgreSQL.

For TypeScript, the scripts in the root `package.json` cover different amounts
of work:

| Command | What it checks |
| --- | --- |
| `npm run check` | The generated SDK, the OpenAPI document, the builds of the SDK and the CLI, and the next three rows. |
| `npm run typecheck` and `npm run test` | All TypeScript packages. |
| `npm run check:dev` | The launcher and its shell scripts, and the scripts of the benchmark. |
| `npm run test:scripts` | The scripts of CI and the release. These tests also need Cargo. |
| `npm run check:docs` | That every relative link in the Markdown files leads to a file. `npm run check` does not run it. |

`npm run check` generates the SDK again and compares the result with Git. It
therefore reports an intended change as a failure until you commit it. Read the
source and the generated change together.
[Changing contracts](changing-contracts.md#regenerate-the-public-api-and-consumers)
explains this.

The quickstarts in the README files of the SDKs are tested too. After a change
to them or to the clients, run them against a small local server. This needs uv:

```bash
node scripts/ci/check-sdk-quickstarts.mjs
```

The Kubernetes operator has a test of its Helm chart, which needs Helm 3, and a
test on a disposable [Kind](https://kind.sigs.k8s.io/) cluster, which also needs
Docker, Kind, and kubectl:

```bash
uv run --no-project --with PyYAML==6.0.3 python scripts/ci/test-kubernetes-operator.py
scripts/ci/test-kubernetes-kind.sh
```

## Run live tests

Live suites are marked `#[ignore]` and name their prerequisites. Before
running one, establish that the selected local services and credentials are
appropriate for that test. Some tests create or modify durable state; real
provider tests also make billable model calls.

For example, this hosted-session test uses real Temporal and PostgreSQL with
a fake model provider:

```bash
./dev.sh infra
source scripts/dev/env.sh
cargo test -p temporal-runtime --test sessions_live \
  temporal_live_session_start_then_run_start_completes_fake_runs \
  -- --ignored --test-threads=1 --nocapture
```

It doesn't need a model key. The
[development service guide](../../scripts/dev/README.md#manual-runtime-roles)
also gives commands for real provider execution and environment lifecycle
tests. The `environment_provider_live` suite uses the runtime's fake
controller, served on loopback with a bearer credential, with the real
database and reconciler; it does not require Incus. The same fake controller
runs the client's controller conformance suite in the ordinary test run.

The native Windows daemon suite launches the built `lightspeed-envd.exe` on
ephemeral loopback WebSocket ports. It needs no hosted server, database,
registration credentials or model provider. Run from a Visual Studio Developer
PowerShell with Rust/MSVC available, PowerShell 7 on PATH, Windows PowerShell
5.1, Git for Windows in a standard installation, and permission to create
symbolic links (Developer Mode or the corresponding account privilege):

```powershell
cargo test -p environment-daemon --test windows_live --locked -- --ignored --nocapture
cargo test -p tools --test daemon_round_trip --locked model_tools_with_powershell_seven_and_git_bash -- --ignored
```

The live suite covers shared data conformance against the real executable,
installed shell selection, direct argv and binary pipe reconnection, ConPTY
input/interruption, read-only capabilities, files in parts, and daemon death. Tests use separate
temporary workspaces/state and own their daemon processes, so they may run in
parallel. The additional model-tool test exercises edit, build, and test through
the shell adapters. Neither suite covers service installation or upgrades.

The tests for large files use real Temporal, PostgreSQL, MinIO, and an envd that
registers with a temporary local gateway. Its scripted model exercises each
provider's tool presentation without a model key. On Linux or macOS, run:

```bash
source scripts/dev/env.sh
cargo test -p temporal-runtime --test file_contents_live -- --ignored --test-threads=1
cargo test -p store-pg --test store_pg_live \
  pg_live_streamed_blobs_verify_ranges_reuse_and_reject_corruption \
  -- --ignored --test-threads=1
```

These tests cover the permissions of a profile, large binary files from a machine into
the store and back, prompts and skills from both places, and the integrity of streamed
blobs.

Temporal live tests share the local Temporal and PostgreSQL state. Always use
`--test-threads=1`, including filtered runs, and don't run these suites
concurrently in separate terminals. Run `runs_live_slow` by itself and allow
roughly half an hour: it deliberately waits out production activity budgets.

The migration tests are isolated. `migrations_live` creates its own schema in
the database that `LIGHTSPEED_TEST_POSTGRES_URL` names, and drops it afterwards.
See [Database migrations](changing-contracts.md#database-migrations) for the
checks around them.

To check that both SDKs agree on a submission, start `./dev.sh` with a model key
and build the TypeScript SDK. The test starts a run in TypeScript and continues
it in Python, so it makes a model call:

```bash
source scripts/dev/env.sh
export LIGHTSPEED_RUNTIME_TOKEN="$(cat .lightspeed/cli/cli.token)"
export LIGHTSPEED_UNIVERSE="$LIGHTSPEED_PG_UNIVERSE_ID"
cd sdks/python
LIGHTSPEED_TEST_GATEWAY=1 uv run pytest tests/test_gateway_live.py
```

### Test agent coordination with a model

Most `agents_live` tests use scripted models. To run both a parent and a
child through OpenAI, set `OPENAI_API_KEY` and start the local services with
`./dev.sh infra`. This test makes billable calls. Set `LIGHTSPEED_OPENAI_MODEL`
to choose a different model for both sessions.

```bash
source scripts/dev/env.sh
cargo test -p temporal-runtime --test agents_live \
  session_tools::openai_starts_waits_for_and_reads_a_child \
  -- --ignored --test-threads=1
```

The test checks that the parent starts a child, waits for its answer and
reads that child's conversation. It checks both answers as well.

### Test ACP sessions

On Linux or macOS, the scripted ACP cases in `external_sessions_live` and
`agents_live` use a local `python3` fixture. The installed-agent cases
require an authenticated ACP adapter. Set `LIGHTSPEED_TEST_ACP_ARGV` to its
command and arguments as a JSON array. The adapter uses model turns when a
test sends prompts. To run the full `external_sessions_live` suite, choose an
adapter that can reload a saved conversation and offers at least two models.

The compatibility test starts its own temporary daemon. The other commands
use local Temporal and PostgreSQL services.

```bash
export LIGHTSPEED_TEST_ACP_ARGV='["opencode","acp"]'
cargo test -p acp --test installed_agent -- --ignored
source scripts/dev/env.sh
cargo test -p temporal-runtime --test external_sessions_live -- --ignored --test-threads=1
cargo test -p temporal-runtime --test agents_live \
  external::parent_discovers_and_reuses_an_installed_environment_reviewer \
  -- --ignored --test-threads=1
```

## Measure the speed

Two [benchmarks](../../scripts/bench/README.md) use real services and a scripted model.
One measures the time that the runtime adds to an agent's command, the other connected
workspaces with 50,000 files. Run them before and after a change to one of these paths,
on the same computer:

```bash
cargo build --release -p temporal-runtime -p environment-daemon
node scripts/bench/commands.mjs
node scripts/bench/workspaces.mjs
```

They need no model key, and remove everything that they start.

## Evaluate model and tool behavior

The `eval` crate runs prompt cases through the in-process agent harness. Each
attempt gets fresh in-memory session and blob stores, a temporary VFS root,
a separate temporary environment root, and an inline tool executor. It calls
the model provider directly; the hosted server, Temporal, PostgreSQL, and
`lightspeed-envd` are not required.

List the cases with:

```bash
cargo run -p eval -- list
```

Listing reads and validates case files without making provider calls. The
harness loads `.env` files before processing commands, including `list`.
`case` and `all` perform live calls. Choose an explicit API kind and model
when comparing a change; replace `YOUR_MODEL` below with an accessible model:

```bash
cargo run -p eval -- --provider openai --model YOUR_MODEL case read-file --runs 3
```

| Provider option | API and credential |
| --- | --- |
| `openai` | OpenAI Responses, using `OPENAI_API_KEY`. This is the default provider. |
| `openai-completions` | OpenAI Chat Completions, using `OPENAI_API_KEY`. |
| `anthropic` | Anthropic Messages, using `ANTHROPIC_API_KEY`. |

Without `--model`, the harness uses the provider's model environment variables
and then its compiled default. OpenAI Responses checks
`OPENAI_RESPONSES_MODEL`, Completions checks `OPENAI_COMPLETIONS_MODEL`, and
both fall back to `OPENAI_LIVE_MODEL`. Anthropic checks
`ANTHROPIC_MESSAGES_MODEL`, then `ANTHROPIC_LIVE_MODEL`. Universe model
defaults do not configure this evaluation harness. Provider base
URL overrides are honored too; record them with a comparison.

### Add a case with observable assertions

Cases are JSON files under `harness/eval/cases/`. A case supplies a prompt,
initial files, the allowed tools, and assertions. This case checks that a model
reads a file before it reports what the file says:

```json
{
  "id": "read-release-change",
  "description": "Read the release source before reporting a change.",
  "prompt": "Read changes.md with the file-reading tool. Report the new export capability in Acorn 1.2.",
  "setup": {
    "files": [
      {
        "path": "changes.md",
        "content": "Acorn 1.2 adds CSV export.\n"
      }
    ]
  },
  "expect": {
    "tool_called": ["vfs.read_file"],
    "assistant_contains": ["CSV"],
    "tool_output_contains": ["Acorn 1.2 adds CSV export."]
  },
  "eval": {
    "runs": 3,
    "min_pass_rate": 1.0
  },
  "run": {
    "max_tokens": 768,
    "allowed_tools": ["vfs.read_file"]
  }
}
```

Save it as `harness/eval/cases/13-read-release-change.json`, then select
`case read-release-change`. Use `all` to run all supported cases, or
`--cases-dir /path/to/cases` to use a separate case directory. The CLI's
`--runs` overrides a case's attempt count.

`tool_called` checks logical IDs such as `vfs.read_file`, so the case does not
depend on a provider's lowered function name. Assistant and tool-output
assertions are ASCII case-insensitive substring checks. The example checks
that the model read the source and mentioned CSV; it doesn't grade the
quality of a complete release note. File assertions can check existence,
exact contents, or a case-sensitive substring when the resulting artifact is
what matters.

Use `setup.files` and `expect.files` for VFS, and `environment_files` under
each object for machine files. These domains remain separate even when they
contain the same relative path. Setup and assertion paths must be relative
and contain no `..`. The existing
[domain-edit case](../../harness/eval/cases/10-domain-edit-isolation.json)
demonstrates independent edits in both domains.

A case can restrict `providers` to `openai` or `anthropic`. The `openai`
identity covers both OpenAI API kinds. `all` skips cases outside that
allowlist; directly requesting an unsupported case fails. An explicit empty
`allowed_tools` list also fails, so omit that field when the normal tool
surface is intended.

### Interpret and retain a result

Output reports each attempt, tools called, assertion failures, and the case's
pass ratio against its threshold. A threshold failure or execution error
returns a nonzero exit status. There is no persistent results directory or
JSON report; capture terminal output if you need a comparison. Diagnostic
previews can include case prompts, requests, and outputs. Temporary working
directories are removed when the invocation exits.

Record the source revision, case files, provider/API kind, explicit model,
endpoint settings, and attempt count. Repeated attempts estimate behavior
under those conditions. There is no seed or temperature CLI option, and a
hosted model can change between runs. Treat a pass-rate change as evidence to
investigate alongside the actual tool calls and failed assertions.
