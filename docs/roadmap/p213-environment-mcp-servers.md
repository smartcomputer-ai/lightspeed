# P213 — Environment MCP servers over envd stdio

**Status** — Implemented, 2026-12-01, on `feature/environment-agent-protocol`
(uncommitted). Unit and integration tests pass, including the runtime client
against a real environment daemon and a stdio MCP server. Not yet run through
a live session with a model: see [Verification](#verification).

## Servers that only run next to the workspace

Native sessions reach MCP servers only through the universe catalog, and only
over Streamable HTTP (`RemoteMcpTransport::StreamableHttp` in
[crates/mcp/src/lib.rs](../../crates/mcp/src/lib.rs)). Many widely used
servers, such as Playwright or database servers, are mostly run over stdio.
They also hold state in their process: a browser with open pages, a database
connection with its session and transaction. And they are useful where the
work happens: on the machine with the checkout, the installed browser and the
database route.

External agents do not need this. An ACP agent already runs inside the
environment and can be handed servers in `session/new` `mcpServers`. This
document is about native Lightspeed sessions.

## What existed before

**envd supervised line-framed stdio processes.** The `agent/*` methods, now
`server/*`
([crates/environment-protocol/src/data/server.rs](../../crates/environment-protocol/src/data/server.rs)),
start an operator-defined launch, write whole lines to stdin, journal whole
stdout lines durably, drain stderr into a bounded tail and apply
backpressure. envd never parses the lines. The advertised `driver` tells the
runtime how to interpret them. Only `acp` existed, and the runtime ignored
other drivers
([environments/sources.rs](../../crates/temporal-runtime/src/environments/sources.rs),
[external_session.rs](../../crates/temporal-runtime/src/worker/activities/external_session.rs)).

The surface already had these properties:

- **Reads do not consume.** Re-reading a retained position returns the same
  entries. Only an explicit acknowledgement releases them.
- **Sends are idempotent per instance and operation id.** The same operation
  id and bytes return the recorded outcome and never write to stdin again.
- **Starts are idempotent per instance id.**
- **A running instance is work.** It keeps the environment's idle clock at
  zero. envd stops an instance after 30 minutes without a read or send.

**MCP stdio matches that framing.** The MCP stdio transport sends each
JSON-RPC message as one line without embedded newlines, forbids anything but
MCP messages on stdout, and leaves stderr for logging.

**The runtime MCP path is transport-neutral above the wire.** Approval,
search (`mcp_find_tools`, `mcp_call`), argument validation, media extraction
and result rendering live in the worker's MCP executor
([worker/mcp.rs](../../crates/temporal-runtime/src/worker/mcp.rs)). The wire is
rmcp over a Lightspeed-owned Streamable HTTP client
([mcp_discovery.rs](../../crates/temporal-runtime/src/gateway/service/mcp_discovery.rs)).

## ACP agents and MCP servers need different consumers

ACP agents keep their external session workflow. It is the session's
controller:
- It imports the journal into the transcript in order, and acknowledges only
  after the import commits.
- It admits, steers and cancels runs.
- It holds permission requests.
- It chooses the process lifetime from conversation state: a restorable agent
  retires after 60 idle seconds and a non-restorable one after 15 minutes.

An ordered stream with durable import needs exactly that single consumer.

MCP calls are independent requests and responses. Any activity can send one
and pick its own response out of the journal by JSON-RPC id. Nothing has to be
imported in order, and nothing about the process lifetime depends on
conversation state. MCP servers therefore need no workflow, provided envd
manages the process for a key, as described below. The new envd behavior is
opt-in per start, and ACP keeps working as it does today.

## Decision

### One surface: `server/*`

Both ecosystems already call these processes servers: MCP servers, and the
agent servers that ACP clients configure. In both protocols Lightspeed is the
client. The `agent/*` surface becomes `server/*` and carries both, told apart
by `driver`.

| Today | After |
| --- | --- |
| `agent/start`, `agent/send`, `agent/read`, `agent/stop` | `server/start`, `server/send`, `server/read`, `server/stop` |
| `capabilities.agent.agents[]` | `capabilities.server.servers[]` |
| `limits.agent.*` | `limits.server.*` |
| `agentId` | `driver` and `name` |
| `agents.json` | `servers.json` |
| `AgentId`, `AgentInstanceId`, `AgentDriverId`, `AgentOperationId` | `ServerName`, `ServerInstanceId`, `ServerDriverId`, `ServerOperationId` |

A server is identified by its driver and name: `acp` and `opencode`, or `mcp`
and `browser`. No MCP server carries an agent id. A descriptor in the
handshake is `{ driver, name, displayName }`.

The public API does not change. An environment still lists its `agents` with
an `agentId`, which is the name of an `acp` server. External sessions keep
accepting only those. The surface has not shipped, so the rename lands in this
branch's protocol version 6 with no aliases and no compatibility reader.

Other names were considered (`peer/*`, `service/*`, `sidecar/*`, `stdio/*`,
`pipe/*`, and keeping `agent/*`). A separate `mcp/*` route family was also
considered and would have duplicated the protocol for the sake of a name.

### Launch file: `servers.json`

The operator defines servers in `servers.json` in envd's private state
directory. It has one section per kind, each a map from name to definition:

```json
{
  "agentServers": {
    "opencode": {
      "displayName": "OpenCode",
      "command": "opencode",
      "args": ["acp"]
    }
  },
  "mcpServers": {
    "browser": {
      "command": "npx",
      "args": ["@playwright/mcp"]
    }
  }
}
```

The section sets the driver: `agentServers` are `acp`, `mcpServers` are `mcp`.

`mcpServers` is the standard MCP stdio definition, so operators paste the
snippet a server's documentation gives. A file that contains only a standard
`mcpServers` object is a valid `servers.json`. Agent servers use the same
definition shape.

| Field | Meaning |
| --- | --- |
| `command` | Required. An absolute path, or a program name resolved at startup through `env.PATH` or the daemon's `PATH`, as today. |
| `args` | Optional arguments. |
| `env` | Optional string map of environment variables. Values are literal; `${VAR}` is not expanded. |
| `type` | Optional. Only `"stdio"` is accepted. |
| `displayName` | Optional Lightspeed addition. Defaults to the name. |

envd refuses to start on a definition it cannot honor, and names the entry
and key. That covers a `url` or a non-stdio `type` (HTTP servers belong in the
universe catalog) and any unknown key, such as another client's `disabled`
flag. Silently ignoring such a key would run a server the operator switched
off.

The top-level `maxMessageBytes` and `maxUnacknowledgedBytes` stay. envd never
starts a server by itself. Starting at boot would hold the environment awake.

### envd: keyed servers

Additions to `server/*`, each opt-in. They are generic supervision features;
envd still does not parse MCP.

**Keyed start.** A start addresses its instance by id, as before, or by key.
For a key, envd returns the live instance for that server and key, or starts
the key's next generation. A stopping instance is awaited first, so two
generations never overlap. The request carries a `startId`, and the response
reports the instance id, the generation and `startedBy`: the `startId` that
created that generation.

**Idle stop.** A keyed start sets `idleStopMs`, bounded by
`limits.server.maxIdleStopMs`. envd stops the instance after that long without
a send or a read. An in-flight read counts as use for its whole wait, as the
read lease does. A keyed start that finds the instance running renews it.

**Sends deduplicated per key.** For keyed instances, envd records operation
ids per server and key, across generations. A send whose operation is
recorded on another generation is not written. Its response names that
generation in `recordedOn` and returns its receipt. Every receipt carries
`writtenAfter`, the journal end from before the line was written, so a reader
knows where a reply can start. It also carries `replayed`, which is false for
exactly one request of an operation. An operation can therefore serve as a
claim.

**Timed release.** A start chooses `release: "acknowledged"` (the default) or
`"timed"`. Under timed release envd releases entries
`limits.server.timedRetentionMs` after they are written (five minutes), and
refuses acknowledgements. A position read after its release is a gap with
reason `expired`.

ACP starts by instance id with acknowledged release, unchanged.

### Runtime: one call

Each environment MCP call is one stateless exchange on the existing MCP
execution path. Approval, search, validation, media and rendering are shared
with catalog servers. The session workflow does not change.

1. **Start.** Keyed `server/start` with the session id as key, a 15-minute
   idle window and timed release.
2. **Initialize.** Send the `initialize` request and the `initialized`
   notification under fixed per-instance operation ids. envd writes each
   once. Nobody waits for the `initialize` reply: the server reads the
   handshake before any request, in the order envd wrote the lines. The bytes
   are built only from constants, so every sender produces the same ones.
3. **Send.** Send `tools/call` with an id derived from the tool call's
   identity (session, run, turn, batch and call) as both the JSON-RPC id and
   the operation id.
4. **Read.** Read from the receipt's `writtenAfter` and keep only the
   response with the call's id.

A repeat of the same call repeats the steps. The deduplicated send returns the
original receipt, and the read finds the response from that position. If the
receipt is on another generation, the call reads that generation's retained
journal. A response found there is the result. Otherwise the call reports
that its outcome is unknown. A call is never sent to a new process after its
first send, since a repeated click or statement could change state twice.

Runtime MCP calls are not retried by their activity today, so a repeat
happens only when a worker is replaced mid-call.

### Lifetime

One server process serves one session on one environment, keyed by the
session. Every call renews it. After 15 minutes without a call, envd stops
it. The next call starts a fresh process at a new generation. State never
outlives the process.

The window matches non-restorable external agents. Idle is measured from the
last call, not from the end of the run. A run whose gap between two calls to
the same server exceeds the window loses that server's state. A daemon
restart, a suspended environment, an oversized line or a crash also end the
process.

The first call on a replacement process tells the model that earlier pages,
connections or transactions are gone. Listing tools may have started that
process, so "which caller started it" does not identify that call. Instead,
each call on a generation after the first sends an MCP `ping` under a fixed
per-instance operation id. The one caller whose send was not a replay carries
the note.

Ending a session or switching environments needs no action. The old
process stops at its idle window.

### State on disk per session

Every session runs its own process of a server from one definition. An
exclusive resource named in the definition, such as a browser profile
directory, a lock file or a port, is therefore contended as soon as two
sessions use the server at once.

envd adds one thing: a keyed process finds its key in the
`LIGHTSPEED_SERVER_KEY` environment variable. The key is the session's id. A
definition cannot set the variable, and an instance started by id does not
have it.

Everything else is the operator's launch script. It can derive a directory
from the key, so each session has its own browser profile and its logins
survive the idle stop, or use a temporary directory per process when nothing
has to survive. Creating and removing those directories is the script's job.
The environment protocol reference has both scripts.

envd deliberately does not manage state directories or expand variables in
definitions.

### Wire details

- A stdout line that is not JSON-RPC is logged and skipped, not treated as a
  failure. Wrappers such as `npx` sometimes print banners to stdout.
- A line above `maxMessageBytes` fails the instance in envd. The call reports
  that its outcome is unknown, and the next call starts a new generation.
- The server's stderr never reaches the model.
- The client advertises no capabilities, so a compliant server sends it no
  requests. Roots are left out on purpose. Playwright, offered roots, asks
  for them as it starts and holds its first tool call until it is answered.
  That request lands in the journal before any call's own read position, so
  no call would see it. The process already runs in the working directory
  that roots would name.
- A request that still arrives while a call is reading is answered by that
  call, under an operation id derived from the request id, so duplicate
  answers are dropped. `roots/list` returns the working directory, `ping` is
  answered, and anything else is refused. A request that arrives while no
  call is reading is never answered. See [P212](p212-interactions.md) for
  where elicitation could go.
- A call waits 100 seconds for its reply, inside the deadline of a remote
  tool call. On timeout it sends `notifications/cancelled` and reports that
  its outcome is unknown.

### Session configuration

`McpFeature` has an optional `environment` setting. When it is absent, no
environment server is offered. It requires the `environments` feature.
`exposure` defaults to `search` and `approval` to `never`.

```jsonc
"mcp": {
  "servers": [ /* catalog attachments, unchanged */ ],
  "environment": {
    "exposure": "search",           // "search" | "inject"
    "approval": "never",            // "never" | "always"
    "servers": ["browser"]          // optional subset of the installed servers
  }
}
```

- **Environment.** The setting applies to the active environment, the way
  environment prompts and skills resolve on the selected machine. Switching
  environments changes the tool set from the next turn.
- **Access.** The attachment needs `exec` access or more (`jobs` includes
  it). A server runs arbitrary code with the environment's credentials, so a
  lower level would be a false limit.
- **Execution.** The servers run on the environment and are always called by
  the Lightspeed runtime, never by a model provider. They work on every
  provider kind, including Completions.
- **Approval.** Catalog servers take approval from their record. Environment
  servers have no record, so the setting carries it.

### Inventory

The model sees the environment as one MCP server named `environment`. A tool
of an installed server is named `<server>__<tool>`, such as
`browser__navigate`. Search and injection then work as they do for a catalog
server, and a session with several installed servers still has one entry.

Tool lists are fetched with `tools/list` on the session's keyed instance, so
listing never starts a second browser or database connection. They are cached
for five minutes by environment, daemon instance and server, so a restarted
daemon is listed again. A `notifications/tools/list_changed` seen by a call
drops that server's list. Checking one call's arguments lists only the server
the call names.

`search` fetches a list only when the model searches or calls a server. An
environment that is asleep, unreachable or not active is a line in the search
result, and the catalog servers' tools are still returned. `inject` needs
the list when a request is built, which wakes the environment and starts
every offered server on each turn whose cache is stale. `search` is the
default.

### Tool specs

One harness tool spec stands for the environment's servers. It is built from
the session's setting alone, so preparing a toolset never dials an
environment. It names no environment in session state.

The reducer binds it when it is used. A model request carries the spec only
when an environment is active and attached with `exec` access, and then names
that environment and its working directory. A dispatched call carries the
same binding. Switching environments therefore changes the tools from the
next request, and nothing has to be prepared again. The session is known to
the adapter and the executor from their own request, and is the key of the
server process.

An attached catalog server named `environment` collides with this spec, and
the toolset is refused with that reason.

## Left out

- **Keeping a server for the whole run.** A run-scoped lifetime needs
  someone who knows when runs end. That would be a controller workflow per
  session and server, renewing the process while the run that used it is
  active. Revisit if gaps longer than the idle window turn out to matter.
- **A configurable idle window.** It is 15 minutes for every session.
- **Cancelling with the run.** A cancelled run does not send
  `notifications/cancelled` for its calls in flight. Only a timeout does.
- **Sharing across sessions.** A sub-agent gets its own process, not its
  parent's browser.
- **Code mode.** A script cannot call environment MCP tools. Its tool scope
  is prepared without the session that owns the server process.
- **Per-server approval.** One approval setting covers every environment
  server of a session.
- **Workspace-declared servers.** A `.mcp.json` in the working directory
  would let a repository declare its own servers. It needs a start variant
  that takes a command from the caller, allowed only with `exec` access.
- **Runtime-supplied credentials.** Credentials stay in the launch file.
  Injecting catalog secrets at start would need secret environment on
  `server/start`.
- **HTTP servers inside the environment.** Reaching a server listening on the
  machine's localhost needs a tunnel through envd.
- **ACP on keyed servers.** External sessions could later use keyed starts and
  idle stop in place of their own instance and timer bookkeeping. Their
  restorability rule still needs the workflow.
- **State directories managed by envd.** envd passes the key and nothing
  more. A directory per session that envd creates, hands over and removes
  with the key was considered and left to launch scripts.
- **The working directory in the key.** A session that changes its working
  directory keeps its running process in the old one until the idle stop.
  Adding the directory to the key would start a fresh process at once, and
  would also change the key a launch script derives its state from.
- **A server picker in the web editor.** The session editor takes server
  names as text. The environment page lists the installed servers.

## Delivery

All five steps are implemented.

1. **Rename and launch file.** `agent/*` is `server/*` across the protocol,
   envd, the environment client, the runtime and the contracts. envd reads
   `servers.json`. The envd state database moved to schema 2, so an older one
   is set aside at startup. The environment protocol and registered daemon
   docs are updated. The development `agents.json` was converted to
   `servers.json` beside it.
2. **Keyed servers in envd.** Protocol version 6.
3. **Wire.** `crates/temporal-runtime/src/worker/mcp_environment.rs`. It
   speaks the four MCP messages it needs directly. rmcp's client owns a
   connection for its lifetime, which a stateless exchange per call has not.
4. **Session surface.** `mcp.environment` in the API and harness, the bound
   tool spec, materialization, and regenerated contracts and clients.
   `environments/agents/list` also returns `mcpServers`.
5. **Web.** The MCP section of the session and profile editor has the
   environment setting. The environment page lists installed MCP servers
   beside agents.

## Verification

Run on 2026-12-01:

- `cargo test --workspace`: passes except
  `schema_export::tests::method_manifest_has_compact_operational_documentation`,
  which fails on the committed code because the `session/start` description
  is 489 bytes against a limit of 360.
- `cargo clippy --workspace --all-targets --locked -- -D warnings`: clean.
- `npm run typecheck`, `npm run check:openapi` and `npm run test:consumers`:
  pass.

What the tests cover:

- **Launch file.** A standard `mcpServers` file loads unchanged, sections set
  the driver, and a `url`, a non-stdio `type`, an unknown key or a definition
  that sets `LIGHTSPEED_SERVER_KEY` stops startup and names the entry.
- **envd store and daemon.** Keyed starts share one instance and count
  generations, an idle keyed process stops, a send repeated on a later
  generation is answered from the earlier receipt, and a timed journal
  releases by age and refuses acknowledgements.
- **Runtime client**, against a real daemon and a Python stdio MCP server
  that counts calls in its process
  (`worker/mcp_environment/tests.rs`, needs `python3`):
  - tools are listed as `<server>__<tool>` and the session's subset applies
  - a session keeps one stateful process per server, and another session
    gets its own
  - concurrent first calls share one process that was initialized once
  - a repeated call is answered from its first attempt
  - a replacement process is announced once and never runs an old call
  - a process that dies mid-call leaves the outcome unknown
  - a `roots/list` request is answered with the working directory
  - each process finds its session in `LIGHTSPEED_SERVER_KEY`
- **Playwright**, opt-in
  (`an_installed_playwright_server_keeps_a_page_per_session`, ignored unless
  `LIGHTSPEED_TEST_PLAYWRIGHT_MCP_ARGV` names an installed server). Run once
  with `@playwright/mcp` 0.0.86 and headless Chrome, through a real daemon:
  the tools are listed, a page opened by one call is seen by the next, and
  another session has its own browser. An earlier direct run found the roots
  problem described under wire details.
- **Executor.** Search and call through `mcp_find_tools` and `mcp_call`, an
  injected call, argument validation, approval, and a search while no
  environment is active.
- **Harness.** A model request carries environment tools only for an active
  environment with `exec` access, and session state stays unbound.

Found in the first live session (2026-12-01): an environment attached with
`jobs` access offered no servers, because the check accepted only exactly
`exec`. It now accepts `exec` or more, and a test covers every access level.

Windows envd now loads both sections of `servers.json` and exposes the same
server RPCs and journals. Launch uses the native non-breakaway, kill-on-close
Job Object, and restart reconciles previously live instances as interrupted.
Windows packaged release acceptance exercises both catalog sections, send
replay, and cleanup of a server descendant after abrupt daemon exit.

Not verified:

- **A live session.** No run with a model has used an environment MCP server
  end to end, on any provider. The live Temporal suites were not run.
- **A database server.** None was tried.
- **The launch scripts in the protocol reference.** Their shell mechanics
  were checked with a stand-in command, not with Playwright.
- **Idle stop at 15 minutes.** The daemon test uses a 400 ms window.

## Decisions taken

The four open decisions were settled with the recommended option:

1. **Placement.** `mcp.environment`.
2. **Idle window.** A fixed 15 minutes.
3. **Approval granularity.** One setting for all environment servers.
4. **Timed retention.** Five minutes.
