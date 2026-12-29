# Command line

The `lightspeed` command opens a chat with an agent and manages everything in a
runtime: sessions, profiles, files, models, machines, and universes. It is one
JavaScript file that runs wherever Node.js 24 or newer does.

## Install

Build it from a checkout of the repository:

```bash
npm ci
npm run build --workspace @lightspeed-ai/cli
alias lightspeed="$PWD/cli/dist/lightspeed.js"
```

The file has no other dependencies. You can copy `cli/dist/lightspeed.js` to a
folder on your `PATH` on any computer and name it `lightspeed`.

## Connect

To the development runtime of the checkout, started with `./dev.sh`:

```bash
lightspeed connect dev
```

The connection survives restarts of the launcher. After `./dev.sh reset`, run
`connect dev` again.

To any other runtime, with its address and a runtime token:

```bash
lightspeed connect add production --url https://runtime.example/api/v1 --token-file /protected/runtime.token
lightspeed connect use production
```

The CLI reads that file for every request, so you can replace the token in it.
Without `--token-file`, the command asks for the token and saves it. It can also read it from
an environment variable with `--token-env`, or from standard input with
`--token-stdin`. **A runtime token has full authority over the deployment**, so
give it only to people who administer it. [Self-hosting](../deployment/self-hosting.md)
explains how to create tokens with `lightspeed token generate-secret` and where
to configure them.

`--single` connects to a private development runtime that runs with
`LIGHTSPEED_AUTH_MODE=single` and needs no token.

## Manage connections and universes

```bash
lightspeed connect list
lightspeed connect status
lightspeed universe list
lightspeed universe use my-universe
lightspeed --connection production --universe staging session list
```

`connect use` selects a saved connection, and `connect remove` forgets it with
the secret that the CLI stored. It does not make the token invalid on the
runtime.

`universe use` saves the UUID for the selected connection. You can supply a
UUID or a handle. A saved UUID survives a handle rename, while URLs and scripts
that use the old handle need updating. `--universe` overrides the selection
for one command. `--connection` selects a saved endpoint and credential
and takes precedence over the environment. Without it,
`LIGHTSPEED_API_URL`, `LIGHTSPEED_API_TOKEN`, and `LIGHTSPEED_UNIVERSE` can
override saved settings. The CLI also reads a checkout's root `.env` file.

Connections are stored under `LIGHTSPEED_CONFIG_DIR`, or under
`$XDG_CONFIG_HOME/lightspeed` or `$HOME/.config/lightspeed`. The
[SDKs can reuse a saved connection](../integrating-and-extending/api-and-sdks.md#reuse-a-saved-cli-connection).

## Connect a model and chat

A provider needs its own credential. This OpenAI example reads it from your
environment. Use `model list` to find the available routes.

```bash
lightspeed model provider put openai --api-key-env OPENAI_API_KEY
lightspeed model list
lightspeed chat --provider openai --api-kind openai:responses --model MODEL_ID
```

For a compatible endpoint, also give `model provider put` its `--base-url`
and one or more `--api-kind` values. Use `--no-auth` for a service that needs
no primary credential. Without a key source, `model provider put` keeps the
stored key, and creates a missing provider without one. `--clear-secret`
removes the stored key. See [Models and credentials](models-and-credentials.md)
for choosing providers and configuring headers.

`lightspeed chat` uses the selected profile's model, if supplied, or the
universe's agent-run default. Pass a message to send one turn and exit. Omit
it to open the interactive terminal.

```bash
lightspeed chat --list
lightspeed chat --resume
lightspeed chat --session SESSION_ID
```

`--list` shows up to ten recent standalone root sessions. `--resume` opens
the most recent open one. Use `--session` to open a
specific one. See [Sessions and runs](sessions-and-runs.md) for conversation
controls and slash commands.

To bring files to a session, upload a local directory or attach an existing
workspace.

```bash
lightspeed chat --upload .
lightspeed chat --workspace WORKSPACE_ID --workspace-path /repo --workspace-access read
```

`--upload` creates a workspace from a one-time snapshot of the local files.
Later changes are made in Lightspeed. To keep a folder on a machine the same as a
workspace, [connect it to the
machine](../environments/connected-workspaces.md). Both options default to `/workspace` with
edit access.

A session with a profile takes its workspaces from there, so these two options are for chats
without one.

To change the access of a connected workspace from `edit` to `read` while the machine is
away, add `--force` to `environment workspace connect`.

## Set default models

Set an agent-run default so new sessions can start without having to choose
a route. The speech-to-text default is separate.

```bash
lightspeed model defaults read
lightspeed model defaults set agent-run --provider openai --api-kind openai:responses --model MODEL_ID
lightspeed model defaults set speech-to-text --provider openai --api-kind openai:audio-transcriptions --model TRANSCRIPTION_MODEL_ID
lightspeed model defaults clear speech-to-text
```

Pass `--expected-revision` to reject a write if the defaults changed since you
read them. Existing sessions keep their configured model. See
[Choose universe defaults](models-and-credentials.md#choose-universe-defaults).

## Commands

Commands are grouped by resource. Use `--help` on the command you need for
its flags. Many commands support `--json` for scripts.

| Command group | Purpose |
| --- | --- |
| `session`, `chat`, `profile` | Inspect, configure, and run sessions, and manage reusable profiles. |
| `workspace` | Work with persistent VFS files, snapshots, and earlier revisions. |
| `model`, `credential`, `mcp`, `vault` | Connect model providers and MCP servers, and manage the credentials for them. |
| `environment` | Provision or register machines, manage their lifecycle, and set their [variables](../environments/variables.md), [connected workspaces](../environments/connected-workspaces.md) and [network](../environments/network-access.md). |
| `universe` | Select, create, protect, and delete [universes](../deployment/universes.md). |
| `connect`, `token` | Save connections to runtimes, and generate runtime tokens. |
| `api` | Call a generated operation with `api OPERATION --params params.json`. Use dedicated commands for streams and files. |

For example, to configure a session, give it a profile or a configuration of its own. The
next run that starts uses it:

```bash
lightspeed session config read SESSION_ID
lightspeed session config put SESSION_ID --profile PROFILE_ID --follow
lightspeed session config put SESSION_ID --file config.json
```

To choose the machine or the directory that it works in:

```bash
lightspeed session environment set SESSION_ID ENVIRONMENT_ID --directory acorn
lightspeed session environment clear SESSION_ID
```

`lightspeed session read` shows the active configuration, which is what the runs really use.
See [Choose a profile or a configuration of its
own](profiles-and-instructions.md#choose-a-profile-or-a-configuration-of-its-own).

## Repair rejected context

A provider can refuse a request because of something in it, such as an image that
it does not accept.

If the model has not answered your message yet, the message is taken out of the
conversation. The chat shows "Not added to the conversation." below it. Send it
again without what was refused.

Other content stays and can be refused again and again: a message that the model
already answered, a tool result, or an image from an earlier run after a model
switch. Wait until the run has stopped, then replace or redact that entry:

```bash
lightspeed session context list SESSION_ID
lightspeed session context replace SESSION_ID item_12 "The command failed. Its diagnostic output was removed."
lightspeed session context redact SESSION_ID item_16
```

The list shows the ID of each entry. `replace` changes the text, and `redact` puts
a standard note in its place. Only user messages and tool results can be replaced.
If the provider named the entries, the failed run lists them as
`failure.entryIds`: put `{"sessionId": "SESSION_ID", "runId": "RUN_ID"}` into a file
and call `lightspeed api session/runs/read --params FILE`.

The original stays in the session's history. If the problem is the size of the full context
window, see [Manage long conversations](sessions-and-runs.md#manage-long-conversations).
