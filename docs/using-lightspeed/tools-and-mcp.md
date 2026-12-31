# Tools and MCP

Tools let an agent do things: read files, fetch pages, run commands, and call
other services. This page shows how to turn on the built-in tools, connect an
MCP server, limit what an agent may call, and ask for approval first.

An agent has only the tools that its [profile](profiles-and-instructions.md), or its
session's own configuration, grants. Start with the smallest set that does the job, and add tools
when the job grows.

## Choose built-in capabilities

Each group of tools has an entry in the profile:

| Entry | Use it to |
| --- | --- |
| `workspaces` | Read and edit files in [workspaces](workspaces-and-skills.md), in a session without a machine. |
| `environmentUse` | Work on a [machine](../environments/overview.md). Commands need `exec` access. |
| `mcpServers` | Call tools of external MCP servers. |
| `agents` | [Start other agents](subagents-and-federation.md) and work with them. |
| `universe` | [Look up](subagents-and-federation.md#let-an-agent-look-things-up) machines, MCP servers and workspaces. |
| `models` | [Ask other models](model-calls.md), for example to decide something quickly or to make an image. |
| `tools.webFetch`, `tools.webSearch` | Fetch pages and search the web. |
| `tools.codeMode` | Combine tools in [JavaScript](code-mode.md), with loops and parallel calls. |
| `tools.timers` | Wait for a time within a run. For repeated work, use a [bot's schedule](bots-and-triggers.md). |

After you change a profile, sessions that [follow
it](profiles-and-instructions.md#choose-a-profile-or-a-configuration-of-its-own) use the change in
their next run. Move other sessions to the new revision, or start a new one.

## Built-in tool formats

Models work best with tools in the form that they were trained on, so the names
in a transcript depend on the API kind:

| API kind | Edit files | Run commands |
| --- | --- | --- |
| `openai:responses` | `apply_patch`, `write_file` | `exec_command`, `write_stdin` |
| `openai:completions` | `edit_file`, `write_file` | `exec_command`, `write_stdin` |
| `anthropic:messages` | `Edit`, `Write` | `Bash`, `BashOutput`, `KillShell` |

Tools to read, list, and search files come with them. `apply_patch` changes
parts of files with a patch, `edit_file` and `Edit` replace an exact text, and
`write_file` and `Write` write a whole file.

The file tools have the same names on a machine and in attached workspaces. In [code
mode](code-mode.md), patch tools always take an object with a `patch` string.

A command that takes long returns the output so far and a promise, such as
`promise_7`. With it, the agent waits for the result, reads on, sends input, or stops
the command. See [Commands](../environments/commands.md).

## Add web access

```json
"tools": {
  "webFetch": true,
  "webSearch": { "allowedDomains": ["docs.example.com"] }
}
```

`webFetch` opens a page whose address is known. `webSearch` finds pages. Grant one or
both.

| API kind | Search | Fetch |
| --- | --- | --- |
| `openai:responses` | The provider's search, with cached results | Lightspeed fetches public addresses |
| `anthropic:messages` | The provider's search | The provider's fetch tool |
| `openai:completions` | Not available | Lightspeed fetches public addresses |

`allowedDomains` and `blockedDomains` limit the search results. Anthropic
accepts only one of the two lists. They do not limit `webFetch` or MCP tools. If a
task depends on recent facts, check the pages that the search returned, because
cached results can be old.

## Register an MCP server

An MCP server offers tools of another system, such as an issue tracker. First
register the server in the universe with its address and credential. Then name
it in each profile that may use it. Registering alone gives its tools to no
agent.

This server takes a bearer token:

```bash
lightspeed credential put tracker-token --secret-env TRACKER_TOKEN \
  --audience https://tracker.example.com/mcp

lightspeed mcp put tracker --url https://tracker.example.com/mcp --label tracker \
  --display-name "Issue tracker" \
  --auth-policy required-bearer --credential tracker-token

lightspeed mcp tools tracker
```

`mcp tools` connects to the server and lists what it offers, without calling a
tool. Use it to check the address and the credential.

- `--url` is the server's Streamable HTTP address. It must use HTTPS, except in
  a [private network](#reach-servers-in-a-private-network) that you allow. A
  server that runs as a local command belongs [on a
  machine](#use-mcp-servers-installed-on-a-machine).
- `--label` is the name that the model sees. It has letters, digits, `_`, and
  `-`.
- `--auth-policy` is `none` by default, for a server that needs no token. With
  `required-bearer`, the runtime sends `Authorization: Bearer TOKEN`.
- `--audience` makes sure that the token is sent only to this address.

**`mcp put` replaces all settings of the server.** Give every option again when
you change one. `mcp list`, `mcp read`, and `mcp delete` do the rest, and
`mcp credential set tracker --credential ID` changes only the credential.

Sessions do not copy the address or the credential. Each call uses the current
record, so a change also applies to sessions that are already running.

### Servers that use OAuth

Signing in to a server with OAuth in a browser needs the [Lightspeed
Platform](../platform.md). Without it, use a token if the server has one, or let
your own program do the sign-in and store the result. Save the tokens as
`tracker-oauth.json`:

```json
{
  "vault": "UNIVERSE_UUID",
  "credentialId": "tracker-oauth",
  "secret": "ACCESS_TOKEN",
  "audience": "https://tracker.example.com/mcp",
  "expiresAtMs": 1798765200000,
  "oauth": {
    "kind": "mcp",
    "refreshToken": "REFRESH_TOKEN",
    "clientId": "CLIENT_ID",
    "authorizationEndpoint": "https://login.example.com/authorize",
    "tokenEndpoint": "https://login.example.com/token"
  }
}
```

```bash
lightspeed api credentials/create --params tracker-oauth.json
lightspeed mcp put tracker --url https://tracker.example.com/mcp --label tracker \
  --auth-policy required-oauth --credential tracker-oauth
```

The runtime refreshes the access token before it expires. Delete the file
afterwards. `lightspeed universe status` shows the universe's UUID.

## Authenticate with custom request headers

Some servers, for example behind a gateway, take their credential in a header of
their own:

```bash
lightspeed credential put gateway-key --secret-env GATEWAY_KEY \
  --audience https://gateway.example.com/mcp

lightspeed mcp put tracker --url https://gateway.example.com/mcp --label tracker \
  --header X-Upstream=tracker \
  --header-credential X-Api-Key=gateway-key
```

`--header` stores a plain value that everyone who can read the server sees.
Never put a secret there. `--header-credential` names a token credential, and
the runtime sends its value without a prefix. Leave `--auth-policy` at `none` if
the header is the only credential: the policy controls only the `Authorization`
header.

The headers go with every request to the server. These rules apply:

- `Api-Key` and `X-Api-Key` are accepted only as a credential.
- `Authorization`, `Proxy-Authorization`, `Host`, `Content-Type`, `Accept`,
  other headers of the connection, `Mcp-Session-Id`, and names that start with
  `X-Lightspeed-` cannot be set.
- A server has at most 32 headers. A plain value has 1 to 4,096 printable ASCII
  characters. Names are not case-sensitive.
- The credential must be active. If it has an audience, the audience must cover
  the server's address. Otherwise the request fails before anything is sent.
- Headers need `runtime` execution, which is the default.

To change the value, use `lightspeed credential replace gateway-key` with a new
secret. The next request uses it.

## Select tools and grant the server

Name the server in the profile, by its ID:

```json
"mcpServers": ["tracker"]
```

The agent then has every tool that the server's record allows. Which tools these are, and
whether calls need approval, is set there and nowhere else: repeat `--allowed-tool NAME` in
`mcp put` for each allowed tool. Without `--allowed-tool`, the server allows all its
tools, also ones that it adds later. To be safe from such additions, name the
tools.

**To give agents different tools of one server, register it more than once**, for example
as `tracker-read` and `tracker-write`. Both can have the same address and the same
credential. The name in a profile then says what an agent can do.

Names and descriptions of tools come from the server, and so do hints such as
"read only". They are claims, not guarantees. Your list and the approval
setting are what Lightspeed enforces.

Start a session and ask for a small lookup of something that you know. Check the
arguments and the result in the transcript.

If a server is disabled or deleted, sessions that use it continue without its
tools, and the model is told why. A server that does not answer keeps its last
known tools, or none, and Lightspeed waits 60 seconds before it tries again.

## Choose how MCP executes

By default, Lightspeed connects to the server and calls its tools.
`--execution provider` lets the model provider do it.

| `--execution` | Who calls the server | What it needs |
| --- | --- | --- |
| `runtime` (default) | Lightspeed. Each call runs once, and the credential stays with the runtime. | The runtime can reach the server. Works with every API kind. |
| `provider` | The model provider, while it generates the answer. | A public address and a model that supports it. Not with `openai:completions` or extra headers. |

With `provider`, a call can run more than once: if the connection to the model
fails, Lightspeed sends the request again. Use `runtime` for tools whose effects
must not repeat. For Anthropic, `provider` also needs the runtime variable
`ANTHROPIC_BETA=mcp-client-2025-11-20`. A service that is compatible with OpenAI
does not have to support this.

With `runtime`, `--exposure` decides how the model learns about the tools:

- **`inject`** (default) puts every allowed tool into each request. This suits a
  small number of tools. A request can hold at most 256 MCP tools.
- **`search`** gives the model one tool to find others and one to call them. Use
  it for servers with many tools.

The model sees at most 64 KiB of a tool's result. The complete output stays
stored.

### Reach servers in a private network

The runtime refuses private addresses until two settings allow them: register
the server with `--allow-private-network`, and add its host name or address
range to the runtime variable `LIGHTSPEED_MCP_PRIVATE_NETWORKS`. If an OAuth
token is refreshed at an internal address, add that one as well. See
[Environment variables](../reference/environment-variables.md).

### Use MCP servers installed on a machine

A server that runs as a local command, over standard input and output, can run
on the session's [machine](../environments/overview.md). Add it to the
[machine's configuration](../environments/registered-daemons.md), then turn
these servers on in the profile:

```json
"environmentUse": { "access": "exec", "mcpServers": true }
```

The agent gets every server of the machine that the session works on. It finds their tools
by searching, and their calls need no approval. Lightspeed always calls these servers
itself. The process of a server keeps its state between calls until it has not been used
for a while.

## See images and documents from tools

If a tool reads a PNG, JPEG, GIF, or WebP image or a PDF, the model can see it.
MCP servers can return such files too. To give people a file, ask
the agent for a [file
link](workspaces-and-skills.md#share-an-immutable-file-in-an-answer) instead.

| Limit | Value |
| --- | --- |
| Images and PDFs in one tool result | 8, each up to 10 MiB |
| Images and PDFs in one model request | 100, and 24 MiB after encoding |
| Image size that the model gets | 2,000 pixels per side and 3.75 MiB; larger images are scaled down |

If a request has too many, the oldest ones are replaced by a note with their
reference, so the agent can open them again. The stored files do not change.

A model that reads only text, or no PDFs, gets a note instead of the file. If
Lightspeed does not know what a model reads and the provider refuses the
request, Lightspeed sends it once more without the earlier files. Describe such
a model in a [model catalog file](../deployment/configuration.md) to avoid the
second request. Files that you attach to the current message are never left out
silently: the run fails with an explanation. If a stored file keeps causing
errors, see [Repair rejected context](cli.md#repair-rejected-context).

## Require approval for tool calls

With `--approval always`, each call to the server waits for a person's decision:

```bash
lightspeed mcp put tracker --url https://tracker.example.com/mcp --label tracker \
  --auth-policy required-bearer --credential tracker-token --approval always
```

The terminal chat shows the tool and its arguments and asks you to approve or
reject. `/approve` and `/reject` do the same; you can add a reason, as in
`/reject wrong project`. A single message sent with `lightspeed chat "..."` ends
with exit code 3 and prints how to open the session. Programs answer with
`session/interactions/respond`.

- The run continues when every waiting call has a decision. Calls that were
  already running finish first.
- Approval applies to this server only. Other tools are not affected. Limit them
  with their own access settings.
- It works with every API kind under `runtime` execution. Under `provider`
  execution it works with `openai:responses` but not with `anthropic:messages`.
- An approved call can still fail on the server. Cancelling a run does not undo
  a call that is complete.

## If a tool is missing or fails

| What you see | What to check |
| --- | --- |
| The agent has no tools of the server | The profile must name the server, and the session must use the revision that does. Check with `lightspeed session read SESSION_ID`. |
| The model has only a search tool and a call tool | The server uses `--exposure search`. Give the agent a task, and it finds the tool that it needs. |
| `needsAuthConfig` in `mcp list` | The server requires a token and has none. Set it with `mcp credential set`. |
| `credential ID has no value yet` | Set the value with `lightspeed credential replace ID`. |
| A private address cannot be reached | Both settings for [private networks](#reach-servers-in-a-private-network) must allow it, and `--execution` must be `runtime`. |
| A run does not continue | A call may wait for approval. Open the session with `lightspeed chat --session SESSION_ID`. |
| The provider refuses the web or MCP settings | Compare them with the tables for the session's API kind above. |
| The server lists a tool, but the call is refused | Check `--allowed-tool` and the rights of the credential in the other system. |
