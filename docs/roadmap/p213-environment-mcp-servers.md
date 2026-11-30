# P213 — Environment MCP servers over envd stdio

**Status** — Proposed, 2026-11-30. The `agent/*` surface becomes `server/*`
with a `servers.json` launch file. The rest needs the
[open decisions](#open-decisions) answered before work starts.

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

## What already exists

**envd supervises line-framed stdio processes.** The `agent/*` methods
([crates/environment-protocol/src/data/agent.rs](../../crates/environment-protocol/src/data/agent.rs))
start an operator-defined launch, write whole lines to stdin, journal whole
stdout lines durably, drain stderr into a bounded tail and apply
backpressure. envd never parses the lines. The advertised `driver` tells the
runtime how to interpret them. Today only `acp` exists, and the runtime ignores
other drivers
([environments/sources.rs](../../crates/temporal-runtime/src/environments/sources.rs),
[external_session.rs](../../crates/temporal-runtime/src/worker/activities/external_session.rs)).

The surface already has these properties:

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
      "args": ["@playwright/mcp", "--user-data-dir", "/var/lib/browser"]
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

Four additions, each opt-in on `server/start`. They are generic supervision
features; envd still does not parse MCP.

**Keyed start.** A start names either an `instanceId`, as today, or a `key`.
For a key, envd returns the live instance for that server and key, or starts a
new one. The response carries the instance id, a per-key generation and
whether this start replaced an ended generation. Concurrent keyed starts
receive the same instance.

**Idle stop.** A keyed start sets `idleStopMs`, bounded by
`limits.server.maxIdleStopMs`. envd stops the instance after that long without
a send or a read. An in-flight read counts as use for its whole wait, as the
read lease does today.

**Sends deduplicated per key.** For keyed instances, envd records operation
ids per server and key, across generations. A send whose operation id was
recorded against an earlier generation is not written. It returns that
generation's instance id and receipt instead. Each send receipt also records
the journal end at the moment of the write, `writtenAfter`, so a reader knows
where the response can start.

**Timed release.** A start chooses `release: "acknowledged"` (today's
behavior) or `"timed"`. Under timed release envd releases entries
`limits.server.timedRetentionMs` after they are written, and rejects
acknowledgements. A position read after its release is a gap, which the
journal already represents.

ACP starts with an `instanceId` and acknowledged release, unchanged.

### Runtime: one call

Each environment MCP call is one stateless activity on the existing MCP
execution path. Approval, search, validation, media and rendering are shared
with catalog servers. The session workflow does not change.

1. **Start.** Keyed `server/start` with the session id as key, the session's
   idle window and timed release.
2. **Initialize.** Send the `initialize` request and the `initialized`
   notification under fixed per-instance operation ids, then read until the
   `initialize` reply. envd writes each once, and concurrent first calls get
   the recorded outcome. The bytes are built only from configuration, so every
   sender produces the same ones.
3. **Send.** Send `tools/call` with the tool call id as both the JSON-RPC id
   and the operation id.
4. **Read.** Read from the receipt's `writtenAfter` and keep only the
   response with the call's id.

A retried activity repeats the same steps. The deduplicated send returns the
original receipt, and the read finds the response from that position. If the
receipt belongs to an ended generation, the activity reads that generation's
retained journal. A response found there is the result. Otherwise the call
reports **outcome unknown**. A call is never sent to a new process after its
first send, since a repeated click or statement could change state twice.

### Lifetime

One server process serves one session on one environment, keyed by the
session. Every call renews it. After the idle window without a call, envd
stops it. The next call starts a fresh process at a new generation. State
never outlives the process.

The default window is 15 minutes, matching non-restorable external agents.
Idle is measured from the last call, not from the end of the run. A run whose
gap between two calls to the same server exceeds the window loses that
server's state. A daemon restart, a suspended environment, an oversized line
or a crash also end the process.

When a start replaced an ended generation, the call result tells the model
that earlier pages, connections or transactions are gone. Server
descriptions say that state lasts while the server is in use and for a short
idle window. Operators can keep durable state on disk where the server
supports it. For example, Playwright's `--user-data-dir` keeps cookies and
logins across restarts, and only open pages are lost.

Ending a session or switching environments needs no action. The old
process stops at its idle window.

### Wire details

- A stdout line that is not JSON-RPC is logged and skipped, not treated as a
  failure. Wrappers such as `npx` sometimes print banners to stdout.
- A line above `maxMessageBytes` fails the instance in envd. The call reports
  the size error, and the next call starts a new generation.
- The stderr tail goes to worker diagnostics, not to the model.
- Requests from the server are answered by whichever call activity reads
  them, under the operation id `reply:<request id>`, so duplicate answers are
  dropped. `roots/list` returns the attachment's working directory. Sampling
  and elicitation are declined until interactions exist (see
  [P212](p212-interactions.md)). A request that arrives while no call is in
  flight waits for the next call.
- Cancelling a run sends `notifications/cancelled` for its in-flight request
  ids. Those calls report outcome unknown.

### Session configuration

`McpFeature` gains an optional `environment` setting. When it is absent, no
environment server is exposed.

```jsonc
"mcp": {
  "servers": [ /* catalog attachments, unchanged */ ],
  "environment": {
    "exposure": "search",           // "search" | "inject"
    "approval": "never",            // "never" | "always"
    "servers": ["browser"]          // optional allowlist of advertised ids
  }
}
```

- **Environment.** The setting applies to the active environment, the way
  environment prompts and skills resolve on the selected machine. Switching
  environments changes the tool set from the next turn.
- **Access.** The attachment needs `exec` access. A server runs arbitrary code
  with the environment's credentials, so a lower level would be a false
  limit.
- **Execution.** These servers always run in the Lightspeed worker, never at
  the provider. They work on every provider kind, including Completions.
- **Approval.** Catalog servers take approval from their record. Environment
  servers have no record, so the setting carries it.

### Inventory

The environment handshake lists advertised servers without waking the machine,
which is enough to name the servers in search mode. Tool lists are fetched
with `tools/list` on the session's keyed instance, so listing never starts a
second browser or database connection. Lists are cached by environment, server
and daemon instance, so a restarted daemon is listed again. A
`notifications/tools/list_changed` seen by any call invalidates the cache.

`search` fetches a list only when the model searches or calls a server.
`inject` needs the list when the tool set is built, which starts the process
at turn start whenever the cache is stale. `search` is the recommended
exposure.

### Tool specs

The harness tool spec records where a server comes from. Catalog servers keep
their record id and revision. Environment servers record the environment id
and server name. Model-facing server names carry a prefix that cannot collide
with a catalog server id. The harness branches only on these facts.
Generations and connection details stay in the runtime and envd.

## Left out

- **Keeping a server for the whole run.** A run-scoped lifetime needs
  someone who knows when runs end. That would be a controller workflow per
  session and server, renewing the process while the run that used it is
  active. Revisit if gaps longer than the idle window turn out to matter.
- **Sharing across sessions.** A sub-agent gets its own process, not its
  parent's browser.
- **Workspace-declared servers.** A `.mcp.json` in the working directory
  would let a repository declare its own servers. It needs a start variant
  that takes an argv from the caller, allowed only with `exec` access.
- **Runtime-supplied credentials.** Credentials stay in the launch file.
  Injecting catalog secrets at start would need secret environment on
  `server/start`.
- **HTTP servers inside the environment.** Reaching a server listening on the
  machine's localhost needs a tunnel through envd.
- **ACP on keyed servers.** External sessions could later use keyed starts and
  idle stop in place of their own instance and timer bookkeeping. Their
  restorability rule still needs the workflow.

## Delivery

1. **Rename and launch file.** `agent/*` becomes `server/*` across the
   protocol, envd, the environment client, the runtime and the contracts.
   envd reads `servers.json` with both sections and advertises `mcp` servers.
   The environment protocol and registered daemon docs are updated. Existing
   `agents.json` files are rewritten by hand, including the development one.
   Behavior for agents is unchanged.
2. **Keyed servers in envd.** Keyed start with generations, idle stop, per-key
   send deduplication with `writtenAfter`, timed release, the new limits and
   the regenerated protocol contract. This uses version 6 if it lands with
   this branch, otherwise a version bump.
3. **Wire.** The worker gets an rmcp transport over `server/*` with the call
   steps, initialization, server-request answers and the wire rules above.
4. **Session surface.** `McpFeature.environment`, the tool-spec source, access
   checks, inventory caching, search and inject materialization, the
   restarted and outcome-unknown results, and regenerated API contracts and
   TypeScript consumers.
5. **Web.** The MCP section of session and profile configuration shows the
   environment setting and lists the active environment's advertised servers.

## Verification

- Launch file tests:
  - a standard `mcpServers` file loads unchanged
  - both sections are advertised with their drivers
  - a `url`, a non-stdio `type` or an unknown key stops startup and names the
    entry
- envd tests:
  - an agent server started by instance id behaves as before
  - concurrent keyed starts get one instance
  - idle stop fires after the window and not during an in-flight read
  - a stopped key starts the next generation
  - an operation sent to an ended generation is not written again
  - timed release turns old positions into gaps and rejects acknowledgements
- Transport tests over a scripted journal: a non-JSON line is skipped,
  concurrent initializers produce one `initialize`, two calls read
  interleaved responses by id, and a server request is answered once.
- Worker tests against a stateful stdio fixture that counts calls in its
  process:
  - state persists across calls and across turns inside the idle window
  - a stop yields the restarted note
  - a retried activity finds its response without sending twice
  - a mid-call exit yields outcome unknown
- Configuration tests: rejected without `exec` access, resolved against the
  active environment, and no tools when no environment is active.
- Live: the fixture on a registered daemon, called from native sessions on
  Anthropic and Completions, including a daemon restart between turns.

## Open decisions

1. **Placement.** `mcp.environment` (recommended; exposure and approval sit
   with catalog servers) or `environments.mcp`, next to environment prompts
   and skills.
2. **Idle window.** A fixed 15 minutes (recommended for version 1), or an
   `idleStopMs` on the setting, bounded by envd's maximum.
3. **Approval granularity.** One approval for all environment servers
   (recommended for version 1), or per-server overrides in the allowlist.
4. **Timed retention.** How long envd keeps entries under timed release.
   About five minutes (recommended) covers activity retries without holding
   much output.
