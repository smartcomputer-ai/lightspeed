# Changing contracts

Read this page before you change something that other programs or stored data
depend on: the HTTP API, a workflow message, the session log, the environment
protocol, or the database. It names the source to edit, the files to generate,
and the tests to run.

A contract change is complete when both sides agree on the shape of the data and
on its meaning. Generated types take care of the shape. Tests have to show that
the meaning is right.

## Find the source

| Contract | Source | Generated from it, or kept in line with it |
| --- | --- | --- |
| HTTP API | Types, operation catalogs, and HTTP bindings in `api/src/` | `api/contract/`: JSON Schema, HTTP routes, OpenAPI, and the [API reference](../../api/contract/api-reference.md). From these, the TypeScript and Python SDKs. |
| Workflow integration | The emission types of the harness, and the recipes and recovery types in `runtime/temporal-workflow/src/workflow_contract.rs` | `runtime/temporal-workflow/contract/`: schema, manifest, test vectors, and the [workflow contract](../../runtime/temporal-workflow/contract/workflow-contract.md). From these, the workflow types of both SDKs. |
| Session log and checkpoints | Events and state in `harness/harness` | The recorded log and the checkpoint in `harness/harness/tests/fixtures/`. |
| Environment protocol | Types and method manifest in `environments/environment-protocol` | Schemas, OpenRPC documents, fixtures, the daemon, the client, the providers, the version numbers, and the [protocol reference](../reference/environment-protocol.md). |
| Database | SQL files in `runtime/store-pg/migrations/`, registered in `runtime/store-pg/src/migrations.rs` | The required schema revision and the list of tables in the same file, and the revision in `release/metadata.env`. |

Generated files are committed, so that a review shows the whole contract. Never
edit them. Edit the source and run the generator, or your change is lost with
the next export.

## Change the public API

Clients depend on the crate `api`, not on types of the harness. Describe a field
in the documentation comment of its Rust type, and an operation in its method
metadata. The API reference and the SDKs take their text from there.

For a new operation, follow a neighboring one:

1. Add its types and method constant, and its entry in the
   [operation catalog](../../api/src/operations.rs). Operations of the
   deployment are in [`deployment.rs`](../../api/src/deployment.rs), and those of
   shared vaults in [`vaults.rs`](../../api/src/vaults.rs).
2. Declare its scope and the action it performs. The runtime lets every token
   call every operation. This metadata is for a gateway in front of it that
   checks the permissions of users.
3. Implement the service in `runtime/temporal-runtime`, and test the result as
   well as the requests that must be refused.
4. Name its helper for both SDKs in
   [`helpers.mjs`](../../sdks/typescript/scripts/helpers.mjs), and add the name to
   the table in the README of the TypeScript SDK. The generator fails without
   the first, and a test without the second.

### Keep the meaning of an omitted field

Existing callers do not send your new field. Decide what its absence means. For
example, `session/events/read` once read only forward:

```json
{ "sessionId": "session_1", "after": { "seq": 100 }, "limit": 50 }
```

Reading backward came later:

```json
{
  "sessionId": "session_1",
  "direction": "backward",
  "before": { "seq": 100 },
  "limit": 50
}
```

In [the Rust type](../../api/src/sessions.rs), `direction` defaults to forward,
and serialization omits the default. The first request therefore still means
what it always meant, and still looks the same.

The meaning needs its own decisions and tests: both directions return events in
chronological order, and the `nextCursor` of a backward page is the next
`before`. The [schema tests](../../api/tests/schema_artifacts.rs) check the
shapes. Tests of the service check the pages.

Ask the same questions for every new field. What does an old caller mean by
leaving it out? What can a new caller ask for? What does an old client do with
the response? A client that compiles answers only part of this.

## Regenerate the public API and consumers

Export from Rust first. Then generate the clients from the export:

```bash
cargo run -p api --bin export-schema
npm install
npm run generate --workspace @lightspeed-ai/sdk
(cd sdks/python && uv sync --locked && uv run python scripts/generate.py)
```

| Generator | Writes |
| --- | --- |
| `export-schema` | `api.schema.json`, `http.json`, `openapi.json`, and `api-reference.md` in `api/contract/` |
| TypeScript | `sdks/typescript/src/generated/` and copies of the schemas in `sdks/typescript/schema/` |
| Python, which needs [uv](https://docs.astral.sh/uv/) and Node.js | `types.py`, `_generated.py`, `_http.py`, `workflow_types.py`, and `_workflow_manifest.py` in `sdks/python/src/lightspeed/`, and the table of helpers in its README |

The HTTP routes and the OpenAPI document come from the declarations that also
become the runtime's handlers. Do not copy a route into a client.

Then check the result:

```bash
cargo test -p api --test schema_artifacts
npm run check:openapi
npm run check
cd sdks/python
uv run python scripts/generate.py --check
uv run mypy
uv run pytest
```

`npm run check` generates the TypeScript SDK again and runs `git diff` on it. It
fails as long as your change is not committed, even if the output is right. Look
at the diff: if it follows from your source change, commit it with the source.
Do not discard it to make the check pass.

Update the manual when readers need to do something in a different way. The API
reference is part of the manual, so descriptions in the source are enough for
the fields themselves.

## Change a workflow contract

The workflow contract is what workflows outside the runtime use to talk to a
session: names of signals and queries, start and recovery payloads, tool
emissions, replies, and the derivation of IDs. Export it and generate the
clients:

```bash
cargo run -p temporal-workflow --bin export-workflow-contract
npm run generate --workspace @lightspeed-ai/sdk
(cd sdks/python && uv run python scripts/generate.py)
```

If you change the API as well, run both exporters before you generate the
clients.

A schema can say that an ID is a string. It cannot say that Rust, TypeScript,
and Python hash the same bytes in the same order. The manifest therefore holds
test vectors, and each language is tested against them:

```bash
cargo test -p temporal-workflow --test workflow_contract
npm run test --workspace @lightspeed-ai/sdk -- test/workflow.test.ts
(cd sdks/python && uv run pytest tests/test_workflow.py)
```

`WORKFLOW_CONTRACT_VERSION` is the version of the manifest's layout. It does not
make old Temporal histories work with new code.

### Workflow code and retained histories

Temporal rebuilds an open workflow by replaying its history with the code that
runs now. A different order of commands, a renamed signal, or a changed ID
breaks this. The harness counts as workflow code here, because it decides the
next activity.

The rule is therefore that an open execution does not have to survive a change
to workflow code. Compare your branch with the last release:

```bash
scripts/release/workflow-compat.sh LAST_RELEASE_TAG
```

The script compares the workflow crate, the crates it depends on, and the
version of the Temporal SDK. `breaking` means that they changed. Operators then
start the release on a new Temporal namespace and restart open sessions from
their log; see
[Upgrades and recovery](../deployment/upgrades-and-recovery.md#decide-whether-the-release-breaks-open-work).
Say in your pull request which result you got.

A few changes carry a `patched()` marker, which keeps older executions on the
old path. No test replays the history of an earlier release, so a marker does
not change the rule. The live tests that replay a history use one that the same
build has just recorded. They find code that is not deterministic.

Payloads in a history are decoded again on every replay, so decode them
leniently:

- A new field on start arguments, a continuation, a bootstrap result, or a carry
  gets a default.
- A container gets `#[serde(default)]` if an empty value is honest for every
  field. If it holds an identity, the identity stays required: with an invented
  ID, real work would run under it.
- A rename needs no alias, because a breaking release leaves the old history
  behind.

If the running build cannot read a result at session bootstrap, in the bot
controller, or in a conversation, the workflow task fails and is retried. A
build that can read it repairs the execution. Later activities of a session, and
the firing of a trigger, treat such a result as a failed activity.

[Agent loop and durability](../how-it-works/agent-loop-and-durability.md)
explains how the session log and the Temporal history work together.
[Workflow tools](../integrating-and-extending/workflow-tools.md) explains the
contract for workflows outside the runtime.

## Change stored session events and state

The session log and its checkpoints are in the database, and the database
survives every release.

The log has no fallback. If it cannot be read, the session cannot load:

- A new field on an event gets a serde default.
- Removing a field is harmless.
- Never rename or remove a kind of event while logs contain it.
- An unknown event stays an error. A session with missing history must not load
  as if it were complete.

`harness/harness/tests/recorded_log.rs` checks this with a recorded log. That log
has no events of promises, approvals, workflow tools, or code tools, so it does
not notice a rename of those.

A checkpoint can always be built again from the log. The runtime ignores a
checkpoint with another `SESSION_CHECKPOINT_FORMAT_VERSION` and replays the log,
once per session. Raise this version if an old checkpoint would load with a
different value than a replay would produce: a new field that events already in
the log fill, a changed reduction, or a removed field that something still
needs. A field that only a new kind of event can fill needs no new version.

The test `stored_state_keeps_its_committed_shape` fails when the shape changes,
to make you think about this. When you have decided, update the committed copy:

```bash
LIGHTSPEED_REGENERATE_CHECKPOINT_FIXTURE=1 \
  cargo test -p harness --lib stored_state_keeps_its_committed_shape
```

The test cannot see a changed meaning with the same shape. Explain such a change
in the pull request.

## Change the environment protocol

Runtime, daemons, and providers talk to each other with the protocol in
`environments/environment-protocol`. Its types carry the documentation of the
fields. The
[manifest](../../environments/environment-protocol/src/manifest.rs) connects
each method with its parameters, response, plane, capability, and whether it
counts as activity. A method without an entry there does not exist. Each method
also has a fixture in `fixtures/<plane>/` with valid parameters, a response, and
a typed error.

Follow the conventions in the
[documentation of the crate](../../environments/environment-protocol/src/lib.rs):
strict requests and tolerant answers, typed errors, no `null`, and names as they
are on the wire in documentation comments.

### Decide between an addition and a breaking change

[`version.rs`](../../environments/environment-protocol/src/version.rs) has a
version and a revision for the data plane and the registration of daemons
(`ENVD_PROTOCOL_VERSION`, `ENVD_PROTOCOL_REVISION`), and another pair for the
controllers of providers (`CONTROLLER_PROTOCOL_VERSION`,
`CONTROLLER_PROTOCOL_REVISION`). The
[protocol reference](../reference/environment-protocol.md#planes-and-versions)
has a table that tells the two kinds of change apart:

- **You only add something:** raise the revision. Peers with different revisions
  work together, so nobody has to update.
- **You change or remove something:** raise the version, and set the revision
  to 0. Older daemons or providers then cannot connect, so say how to roll the
  change out.

Prefer an addition, and make it one that an older peer can do without:

1. Add a capability for a new method or a new member of a request. The other
   side sends it only if the capability is there. Test both cases in the
   [conformance suites](../reference/environment-protocol.md#conformance).
2. Make a new member of an answer optional, and don't expect anyone to read it.
3. Give an enum in an answer a variant with `#[serde(other)]` if it may grow, and
   `x-lightspeed-unknown-value` in its schema. Otherwise, each new value is a
   breaking change.

Three things are read before the versions are compared, so only add members to
them, also with a new version: the notification `registration/challenge`, the
discovery document of the daemon, and the output of `--print-build`.

Put the same numbers into `release/metadata.env`, under the same names with
`LIGHTSPEED_` in front.

### Regenerate the protocol's contract and check it

Generate the contract documents, then run the fixtures and the checks:

```bash
cargo run -p environment-protocol --features schema --bin export-contract
cargo test -p environment-protocol
scripts/release/verify-metadata.sh
```

Compare the result with the last release. The check lists what was added, and
fails if something was changed or removed although the version is the same, or
if there are additions and the revision was not raised:

```bash
git fetch --tags
node scripts/release/check-protocol-compatibility.mjs
```

It uses the newest tag `environments-v*`. To compare with something else, name a
commit. Two questions remain for you and the review: whether everything still
means the same, and whether something new is only sent to a peer that offers it.

Update the [protocol reference](../reference/environment-protocol.md) when a rule
changes.
[Environment providers](../integrating-and-extending/environment-providers.md)
explains what the controller, the daemon, and the gateway are responsible for.

## Database migrations

A released migration never changes. The runtime records the name and checksum of
each migration it applied, and refuses to run if an applied file differs. To
change the schema:

1. Add the next file in `runtime/store-pg/migrations/`, and register it in
   `runtime/store-pg/src/migrations.rs`.
2. Raise `REQUIRED_SCHEMA_REVISION` in the same file, and
   `LIGHTSPEED_SCHEMA_REVISION` in `release/metadata.env`.
3. If you add or remove a table, update `LIGHTSPEED_TABLES`, in alphabetical
   order.

Check the registration without a database:

```bash
cargo test -p store-pg --lib migrations::tests
scripts/release/verify-metadata.sh
```

Then run the SQL against a real PostgreSQL:

```bash
./dev.sh infra
source scripts/dev/env.sh
cargo test -p store-pg --test migrations_live -- --ignored --test-threads=1
```

The runtime does not migrate at startup. It checks the revision and stops if a
migration is missing. `./dev.sh` migrates for you. By hand:

```bash
source scripts/dev/env.sh
cargo run -p temporal-runtime -- migrate
cargo run -p temporal-runtime -- schema-version
```

`schema-version` only prints the revisions.

A migration that works on an empty database can still fail on rows that exist.
Test it with data, and explain what an operator has to know. `./dev.sh reset` is
fine for your own data, but it is no upgrade path for anyone else's.

## Review the whole change

Read the source and the generated diff together before you open the pull request.
Defaults, scope, behavior, and examples must say the same. For stored data, also
think of the callers, histories, and rows from before your change.

The version of the product, the revision of the HTTP contract, the versions
and revisions of the protocol, and the schema revision are independent of each other.
`scripts/release/verify-metadata.sh` checks that `release/metadata.env` agrees
with the code. Then [prepare the pull request](contributing.md).
