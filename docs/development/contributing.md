# Contributing

This page takes a change from an idea to a pull request that is easy to review.
[CONTRIBUTING.md](../../CONTRIBUTING.md) has the license and the sign-off that
every commit needs.

## Before you write code

For a bug, open an [issue](https://github.com/smartcomputer-ai/lightspeed/issues)
or go directly to a pull request with a test that shows it. For a larger change,
such as a new operation or a new dependency between components, open an issue
first, so that we can agree on the design before you invest your time.

Find the layer that should decide the new behavior.
[Architecture](../how-it-works/architecture.md) explains the layers, and
[AGENTS.md](../../AGENTS.md) has the rules in short form. They hold for people
and for coding agents. The most important ones:

- The harness is deterministic. It does no I/O, and emits intents that others
  carry out.
- Clients use the public API, never the internals of the harness.
- Requests to a model stay in the provider's own format.
- Workspaces and environments are separate file systems.

## Make the change

1. Fork the repository and create a branch.
2. [Set up your checkout](local-development.md).
3. Write the smallest test that shows the new behavior, then the change.
4. Do what the kind of change needs:

| Change | It also needs |
| --- | --- |
| A decision of the agent loop | A test that replays the events. |
| The HTTP API or the workflow contract | The [generated files](changing-contracts.md), in the same pull request. |
| Stored events, checkpoints, or the database | The rules for [stored state](changing-contracts.md#change-stored-session-events-and-state) and [migrations](changing-contracts.md#database-migrations). |
| Behavior that a user or an operator notices | The page of the manual that describes it. |

Keep unrelated edits out of the pull request.

## Run the checks

While you work, test the component that you change. Before you open the pull
request, run the wider checks for the languages you touched:

```bash
# Rust
cargo fmt --all -- --check
CARGO_BUILD_WARNINGS=deny cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked

# TypeScript
npm install
npm run check

# Documentation
npm run check:docs
```

[Testing and evaluation](testing-and-evaluation.md) explains these checks, and the
live tests that need real services.

On a pull request, the [CI workflow](../../.github/workflows/ci.yml) runs two
jobs:

| Job | What it runs |
| --- | --- |
| `rust` | Formatting, Clippy, all tests that need no services, the database migrations against PostgreSQL, the release metadata, and the Helm chart and Kubernetes operator. |
| `clients` | `npm run check`, the checks of the Python SDK, a build of its packages, and the quickstarts of both SDKs. |

## Open the pull request

Sign off each commit:

```bash
git commit -s
```

This adds the line `Signed-off-by` with your name and email address. Read the
[certificate](../../CONTRIBUTING.md#developer-certificate-of-origin) that you
confirm with it.

Begin the description with the problem and the new behavior. For a bug, a short
example of before and after says more than a list of the changed files. Then add:

- What the change means for existing callers, open sessions, and stored data.
- The checks you ran, and those you could not run, such as a test that needs a
  provider's key.

A maintainer reviews the pull request and brings an accepted change into `main`.
The commit on `main` may be a different one than yours. In that case, the pull
request is closed with a link to it.
