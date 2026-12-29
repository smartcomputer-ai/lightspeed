# AGENTS.md

Guidance for coding agents that work on Lightspeed's core: the harness, the
runtime, environments, the SDKs and the CLI. Keep this file short and durable:
product behavior and feature-level design belong in the code and the
documentation, not in an ever-growing list of historical decisions.

## Start Here

| Folder | What it is |
| --- | --- |
| `api/` | The public contract: types, operations, HTTP routes and their generated exports |
| `environments/` | The environment protocol, the daemon and the providers |
| `harness/` | The agent loop, model clients, tools, code mode and file snapshots |
| `runtime/` | The hosted runtime: API service, workflows, database, bots, credentials and MCP |
| `sdks/`, `cli/` | The TypeScript and Python clients and the command line |
| `docs/` | The manual, in plain Markdown |

A folder uses only folders above it in this list, also in tests. A Rust package has
the name of its folder. Read what the change needs:

- `docs/how-it-works/` — the agent loop, context and storage, and workflows.
- `scripts/dev/README.md` — the development launcher and its services.
- `api/contract/api-reference.md` — generated public API reference.

When documentation disagrees with executable code or generated contracts,
verify the intended behavior and correct the documentation as part of the
change.

## Architecture Boundaries

- `harness/harness` is deterministic and event-sourced. It must not perform
  network, provider, shell, filesystem, database, or workflow I/O. It emits
  intents that effectful adapters execute.
- Keep provider request and response structures native to each provider. The
  harness may retain only the provider-neutral facts needed for deterministic
  branching; wire materialization and transport configuration belong outside
  the harness and outside durable session state.
- Public clients depend on `api`, never reducer internals. Keep public
  wire documentation on the Rust manifest and DTOs so generated consumers stay
  aligned.
- Side effects belong in runtime adapters, Temporal activities, stores, or tool
  packages. Domain crates such as `bots` and `environments` define
  records, validation, and policy without taking on infrastructure I/O.
- The Incus environment provider depends only on the environment protocol
  boundary. It must not depend on Lightspeed stores, API internals, the harness,
  or Temporal runtime.
- The hosted runtime remains one binary with selectable roles. Cross-subsystem
  work uses workflow starts and signals, not activities dispatched onto another
  role's queue.
- Managed sessions and workflow-backed tools use the generic workflow-tool
  protocol. Do not introduce feature-specific transports into the stable
  session worker.
- A workspace can be connected to an environment and is then a synchronized
  folder there. Only the environment gateway synchronizes; never overlay the
  two.
- Preserve the existing crate-local `thiserror` style.

## Build and Test

Prefer checks scoped to the component you changed (`cargo test -p <crate>`,
`npm run test --workspace <workspace>`), then widen when the change crosses
boundaries. `npm run check` is the full TypeScript gate; its `check:generated`
step fails while regenerated files are uncommitted, so run the remaining steps
directly until they are committed.

Before opening or updating a PR with Rust changes, run the exact CI Clippy
command, including test targets and treating warnings as errors:

```bash
CARGO_BUILD_WARNINGS=deny cargo clippy --workspace --all-targets --locked -- -D warnings
```

Testing rules:

- Unit tests live beside the code in `mod tests`; use integration tests for
  crate boundaries or I/O.
- Async Rust tests use Tokio's current-thread flavor unless concurrency is the
  behavior under test.
- Tests must fail clearly when prerequisites or behavior are missing. External
  and credentialed suites use `#[ignore]`; do not silently skip them behind
  runtime environment checks.
- Prefer typed error assertions to brittle message matching, and keep tests
  parallel-safe with unique state and temporary paths.

### Live tests

Do not run live or credentialed tests unless the task requires them.
Live suites are marked `#[ignore]` under the relevant crate's `tests/` directory.

Temporal live tests share local Temporal and PostgreSQL state. Source the local
environment and always serialize them, including filtered runs:

```bash
source scripts/dev/env.sh
cargo test -p temporal-runtime --test <suite> [test_name] -- --ignored --test-threads=1
```

Avoid running `runs_live_slow`: it waits out production activity budgets and
takes roughly 30 minutes. Ask for confirmation first if a change affects it
directly, and then run it by itself.

## Generated Artifacts

After changing public API wire types or method metadata, regenerate the
committed API contract and every client:

```bash
cargo run -p api --bin export-schema
npm run generate --workspace @lightspeed-ai/sdk
(cd sdks/python && uv run python scripts/generate.py)
```

After changing the workflow integration contract, regenerate it:

```bash
cargo run -p temporal-workflow --bin export-workflow-contract
```

The relevant Rust tests intentionally fail when committed generated artifacts
are stale. Never hand-edit generated contract or client files.

## Database and Development Runtime

Use `./dev.sh` as the supported local entry point; `./dev.sh --help` lists its
profiles and commands.

The Rust server never migrates PostgreSQL implicitly. Before manual startup
against a new or upgraded database, run `cargo run -p temporal-runtime -- migrate`.

When adding, removing, or renumbering Rust schema migrations, keep
`runtime/store-pg`'s `REQUIRED_SCHEMA_REVISION` and
`LIGHTSPEED_SCHEMA_REVISION` in `release/metadata.env` aligned. Verify the
release boundary with `scripts/release/verify-metadata.sh`.

## Maintenance

- Keep changes focused and preserve unrelated work in a dirty worktree.
- Preserve concise Cargo dependency ranges such as `"1"` and `"0.1"`;
  `Cargo.lock` records the exact tested versions. Change manifest ranges for
  breaking upgrades or when a required API or fix needs a higher minimum,
  rather than expanding every range to the latest full version.
- Keep the documentation current: when a change affects the architecture or
  something people use, update its pages in the same change. Fix, move or
  remove pages where that helps the reader. Try out the commands you write.
- `docs/` is for people who have the runtime, the CLI, the API and the SDKs.
  Pages say how to do a task with those.
- Do not edit the main `README.md` on your own: suggest the change, because that
  page easily grows too long. It introduces the project; details belong in
  `docs/`.
- Never cite letter-P numeric roadmap identifiers in source comments, symbols,
  API documentation, test names/data, or durable documentation.
  Roadmap numbering is unstable; explain the current invariant or rationale in
  self-contained domain language instead.
- Add or update tests for behavioral changes. For deterministic harness changes,
  include replay coverage or vectors where appropriate.
- When asked for repository line counts, use `cloc $(git ls-files)`.
