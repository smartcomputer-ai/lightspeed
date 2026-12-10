# AGENTS.md

Repository-specific guidance for coding agents. Keep this file short and
durable: product behavior and feature-level design belong in the code and the
linked documentation, not in an ever-growing list of historical decisions.

## Start Here

Read only the material relevant to the change:

- `README.md` — product overview, current capabilities, and basic setup.
- `docs/documentation/how-it-works/architecture.md` — architecture overview and
  links to the agent loop, context/storage, and controller workflow design.
- `docs/documentation/development/local-development.md` — local edit loops;
  neighboring guides cover tests, contracts, and releases. `scripts/dev/README.md`
  retains launcher and service details.
- `docs/documentation/reference/environment-variables.md` — authoritative environment-variable reference.
- `platform/README.md` — TypeScript management server, web UI, demo backend,
  connectors, and Configurator MCP.
- `crates/api/contract/api-reference.md` — generated public API reference.
- `private/roadmap/` — detailed decisions and historical context. `private/`
  exists only in the private development repository and is never published.

When documentation disagrees with executable code or generated contracts,
verify the intended behavior and propose the documentation fix as part of the
change (see Maintenance for sign-off).

## Architecture Boundaries

- `crates/harness` is deterministic and event-sourced. It must not perform
  network, provider, shell, filesystem, database, or workflow I/O. It emits
  intents that effectful adapters execute.
- Keep provider request and response structures native to each provider. The
  harness may retain only the provider-neutral facts needed for deterministic
  branching; wire materialization and transport configuration belong outside
  the harness and outside durable session state.
- Public clients depend on `crates/api`, never reducer internals. Keep public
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
- VFS workspaces and execution environments are distinct filesystem domains.
  Do not overlay or implicitly synchronize them.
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
cargo clippy --workspace --all-targets --locked -- -D warnings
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

## Branches

Every branch, whether a person or automation creates it, is named one of:

- `fix/<topic>` for a bug fix.
- `feat/<topic>` for any other change, including refactoring, documentation,
  and CI.
- `release/<version>` for preparing a versioned release, such as
  `release/0.14.0`.

The topic is lowercase kebab-case: a few words naming the outcome, with no
roadmap numbers. `main` and `released` are reserved; only the release workflow
writes `released`.

## Generated Artifacts

After changing public API wire types or method metadata, regenerate the
committed API contract and every TypeScript consumer, following
[Regenerate the public API and consumers](docs/documentation/development/changing-contracts.md#regenerate-the-public-api-and-consumers).

After changing the workflow integration contract, regenerate it:

```bash
cargo run -p temporal-workflow --bin export-workflow-contract
```

The relevant Rust tests intentionally fail when committed generated artifacts
are stale. Never hand-edit generated contract or client files.

## Database and Development Runtime

Use `./dev.sh` as the supported local entry point; profiles and lifecycle
commands are in `docs/documentation/development/local-development.md`.

The Rust server never migrates PostgreSQL implicitly. Before manual startup
against a new or upgraded database, run `cargo run -p temporal-runtime -- migrate`.

When adding, removing, or renumbering Rust schema migrations, keep
`crates/store-pg`'s `REQUIRED_SCHEMA_REVISION` and
`LIGHTSPEED_SCHEMA_REVISION` in `release/metadata.env` aligned. Verify the
release boundary with `scripts/release/verify-metadata.sh`.

## Maintenance

- Keep changes focused and preserve unrelated work in a dirty worktree.
- Preserve concise Cargo dependency ranges such as `"1"` and `"0.1"`;
  `Cargo.lock` records the exact tested versions. Change manifest ranges for
  breaking upgrades or when a required API or fix needs a higher minimum,
  rather than expanding every range to the latest full version.
- Edit the root `README.md` only with explicit user permission. General requests
  to update documentation do not authorize changes to that file.
- Never cite letter-P numeric roadmap identifiers in source comments, symbols,
  API documentation, test names/data, or durable documentation.
  Roadmap numbering is unstable; explain the current invariant or rationale in
  self-contained domain language instead. Roadmap files may reference one
  another inside `private/roadmap/`.
- Update the relevant design or roadmap document when a high-level architecture
  or public capability changes, but check with the user before changing any
  documentation: the user validates and quality-checks every documentation
  change.
- Record implementation progress in an active roadmap document, but do not
  promote completed roadmap detail into this file.
- Add or update tests for behavioral changes. For deterministic harness changes,
  include replay coverage or vectors where appropriate.
- When asked for repository line counts, use `cloc $(git ls-files)`.

## GitHub Issues

A triaged issue has an issue type and exactly one area label. An issue without
an area label has not been triaged yet.

- **Type** is GitHub's native issue type, not a label: `Bug`, `Feature`, or
  `Task`.
- **Area** names where the fix lands, not who asked for it:
  - `area:runtime` — the Rust side: API, sessions, bots, MCP, environments,
    workflows.
  - `area:web` — Platform web UI and backend, including the demo.
  - `area:sdk` — TypeScript and Python clients, the CLI, config documents.
  - `area:ops` — deployment, releases, CI, packaging, the website.
- **`security`** is added next to the area for security-relevant work.
- **Priority** is `now` (blocks a client, or gets more expensive later; keep
  this list short) or `next`. No priority label means backlog. Set or change
  priority only when asked.
- **Assignee** is whoever holds the next step; reassign when that changes.
- **Titles** name the feature and the outcome, such as "Workspaces: show upload
  progress". Do not prefix them with a discipline such as UI or DevOps.
- **Bodies** follow Problem / Proposal / Pointer, where Pointer names the
  files or symbols involved.

Every other label (`engineer`, `developer`, `shepherd`, and their variants)
authorizes or routes automation. Never add or remove one unless asked.
