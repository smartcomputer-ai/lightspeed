# Profiles and instructions

A profile is a reusable configuration of an agent: instructions, a model, tools, and the files
or the machine that the agent may use. This page shows how to write one as a JSON
document, import it, and change it later, and what a change means for sessions that
already use it.

You can use the same profile for a chat, for a [bot](bots-and-triggers.md), and
for a [sub-agent](subagents-and-federation.md). Each profile belongs to one
universe.

## Create a profile for a job

This example adds a reviewer to the release editor from [Build your first
agent](../getting-started/first-agent.md). The reviewer reads the same workspace
but cannot change it. Save this as `release-reviewer.json`:

```json
{
  "profileId": "release-reviewer",
  "displayName": "Release reviewer",
  "description": "Checks release notes against a list of changes and reports unsupported claims. Does not edit files.",
  "instructions": "You review release notes against the source material you are given.\n\nRead the change list and the release notes before you reach a conclusion. For each unsupported or missing claim, name the file and explain the difference. Do not edit files. If the source is unclear, report that instead of guessing.",
  "workspaces": {
    "attached": [
      { "path": "/workspace", "workspaceId": "release-notes", "access": "read" }
    ]
  }
}
```

Check the document, import it, and give the agent a task:

```bash
lightspeed profile check release-reviewer.json
lightspeed profile import release-reviewer.json
lightspeed chat --profile release-reviewer "Compare changes.md with release-notes.md in /workspace."
```

`check` changes nothing. It reports mistakes in the document and workspaces, MCP
servers, or an environment that do not exist. `import` makes the same check, then
creates the profile, or updates it if the ID exists. It leaves a profile without
changes alone.

## Start a session from a profile

`lightspeed chat --profile ID` opens a chat with the profile. With a message, as
above, it prints one answer and exits. In the chat, `/new` starts another
session with the same profile. `lightspeed session start` takes the same options
and starts a session without opening a chat.

The profile alone decides what the agent may do. A chat without a profile gets
web access, timers, and support for files; a chat with a profile gets only what
the profile grants. `--bare`, `--no-web-search`, `--no-web-fetch`, `--workspace`,
and `--upload` are therefore refused together with a profile. These options go
with one:

| Option | Effect |
| --- | --- |
| `--follow`, `--revision N` | Use the latest revision from now on, or a certain one. See [Choose a profile or a configuration of its own](#choose-a-profile-or-a-configuration-of-its-own). |
| `--environment ID`, `--directory PATH` | Work there instead of where the profile says. See [Choose where a session works](../environments/using-environments.md#choose-where-a-session-works). |
| `--provider`, `--api-kind`, `--model` | Use this model for each run that this chat starts. Give all three. The provider and the API kind must be those of the profile. |
| `--effort`, `--max-tokens` | Apply to each run that this chat starts. |

The last two rows change nothing about the session, so it stays with its profile.

## What a profile contains

Only `profileId` is required. It has at most 128 letters, digits, `_`, `-`, `.`,
and `:`, and starts with a letter or a digit.

| Field | Purpose |
| --- | --- |
| `displayName` | The name that people see. |
| `description` | When to use the profile. An agent that delegates work chooses a profile by this text. |
| `instructions` | How the agent works. The text becomes part of the model's instructions. |
| `model` | The model as `providerId`, `apiKind`, and `model`, with `options` such as `reasoningEffort` and `maxOutputTokens`. Without it, a new session uses the [universe's default](models-and-credentials.md#choose-universe-defaults). |
| `environment`, `environmentUse` | The [machine](../environments/using-environments.md) that the agent works on, and what it may do there. |
| `workspaces` | The [workspaces](workspaces-and-skills.md) that the agent works in without a machine. |
| `mcpServers`, `agents`, `universe`, `tools` | What else the agent may use. See [Give access](#give-access). |
| `metadata` | Labels that new sessions get, such as `"project": "acorn"`. |
| `lifecycle` | When closed sessions are removed. See [Set defaults for new sessions](#set-defaults-for-new-sessions). |

This profile uses every section except `workspaces`, which cannot stand beside a
machine:

```json
{
  "profileId": "coder",
  "displayName": "Coder",
  "description": "Writes and tests code in the shop repository.",
  "instructions": "Write and test code. Keep changes small.",
  "model": {
    "providerId": "openai",
    "apiKind": "openai:responses",
    "model": "gpt-6-astra",
    "options": {
      "reasoningEffort": "high",
      "maxOutputTokens": 32000,
      "processingTier": "fast",
      "parallelToolUse": true,
      "inputLimitTokens": 400000,
      "compaction": {
        "mode": "providerStandalone",
        "compactThresholdTokens": 300000,
        "targetTokens": 60000
      }
    }
  },
  "environment": { "environmentId": "build", "directory": "shop" },
  "environmentUse": {
    "access": "exec",
    "instructions": true,
    "skills": true,
    "mcpServers": true
  },
  "mcpServers": ["github", "wiki-read"],
  "agents": {
    "profiles": ["reviewer"],
    "installed": "all",
    "reach": "all",
    "configure": true,
    "configureSelf": true,
    "maxDepth": 2,
    "maxConcurrent": 4,
    "runTimeoutMs": 1800000
  },
  "universe": {
    "environments": ["build", "devbox"],
    "mcpServers": "all",
    "workspaces": "all"
  },
  "models": ["openai/openai:decisions/gpt-6-luna"],
  "tools": {
    "webFetch": true,
    "webSearch": { "allowedDomains": ["docs.example.com"] },
    "timers": true,
    "codeMode": { "timeoutMs": 60000, "maxToolCalls": 128 }
  },
  "metadata": { "team": "shop" },
  "lifecycle": { "deleteAfterCloseMs": 2592000000 }
}
```

Leave a setting out unless the job needs it. The complete schema is
`AgentProfileInput` in [`api.schema.json`](../../api/contract/api.schema.json).

Never put secrets into a profile. It refers to a provider, a server, or an
environment by its ID, and the runtime keeps the credentials.

### Give access

Each of these gives the agent one group of tools. Without an entry, it does not
have them.

| Entry | What the agent can do |
| --- | --- |
| `environmentUse` | Work on a [machine](../environments/overview.md): files and commands. |
| `workspaces` | Read and edit files in [workspaces](workspaces-and-skills.md). |
| `mcpServers` | Call tools of [MCP servers](tools-and-mcp.md#register-an-mcp-server), named by their IDs. |
| `agents` | [Start other agents](subagents-and-federation.md) and work with them. |
| `universe` | [Look up](subagents-and-federation.md#let-an-agent-look-things-up) machines, MCP servers and workspaces, and choose from them for the agents that it starts. |
| `models` | [Ask other models](model-calls.md): `"all"` or a list. |
| `tools.webFetch`, `tools.webSearch` | [Fetch pages and search the web](tools-and-mcp.md#add-web-access). |
| `tools.codeMode` | Combine its tools in [JavaScript](code-mode.md). |
| `tools.timers` | Wait for a time within a run. |

`webFetch` and `timers` are `true` or `false`. For the others, `{}` turns them on
with their defaults.

Instructions and access do different things. "Do not edit files" tells the
reviewer how to work. The `read` access of the workspace makes sure of it, even
if the model tries to write. In the same way, instructions to search the web
have no effect without `webSearch`.

Files, machines, and MCP servers each have their own access setting. Give the
smallest one that the job needs. If the agent may delegate, look at the other
profiles too: a sub-agent uses the access of its own profile, not that of the
agent that called it. With `agents.configure` or `agents.configureSelf`, an agent can give
[anything in the universe](subagents-and-federation.md#let-an-agent-describe-other-agents) to
its children or itself.

## Import local files with the profile

A document can also name folders on your computer, as the release editor does.
`import` uploads each one into a workspace and attaches it to the profile:

```json
"provision": {
  "workspaces": [
    { "path": "files", "linkPath": "/workspace", "workspaceId": "release-notes" }
  ]
}
```

| Field of `provision.workspaces` | Meaning |
| --- | --- |
| `path` | The local folder, relative to the document. It cannot be a symbolic link. |
| `linkPath` | Where the agent sees the files. |
| `workspaceId` | The workspace that receives the files. If you leave it out, the CLI uses the one that the profile already attaches at `linkPath`, or makes an ID from the profile ID and the path. |

The agent gets `edit` access, unless the profile also lists `linkPath` under
`workspaces.attached` with another one. A profile with a machine cannot attach
workspaces. [Connect them to the
machine](../environments/connected-workspaces.md) instead.

**Each import replaces the complete content of the workspace with the local
folder.** Files that agents have written there disappear from it. After the
first import, remove `provision` and attach the workspace by its ID, as the
reviewer does, or download the agent's files first. See [Get files
out](workspaces-and-skills.md#get-files-out).

`provision` is an instruction for the CLI and not part of the stored profile.
One document can also hold a list of profiles. `import` checks all of them
before it writes the first one. To import a profile whose servers or
environment do not exist yet, add `--no-check`.

To get a stored profile back as a document that `import` accepts:

```bash
lightspeed profile export release-reviewer --output release-reviewer.json
```

It names workspaces by ID and does not contain their files. `profile list`,
`read`, and `delete` do the rest.

Programs can use the API operations `profiles/put`, `profiles/read`, and
`profiles/delete`. Send the `revision` that you read as `expectedRevision`, so
that you do not overwrite someone else's change.

### Look at earlier revisions

Every change of a profile adds a revision, and all of them are kept. Saving a
profile without a change adds none.

```bash
lightspeed profile revision list release-reviewer
lightspeed profile read release-reviewer --revision 3 --json
```

To go back, save the document of an earlier revision again. That makes a new
revision with the old content. Programs use `profiles/revisions/list`, and
`profiles/read` with a `revision`.

Deleting a profile hides it, so that no session can start with it. Sessions that
use one of its revisions continue. The revisions stay readable, and a new profile
with the same ID continues the numbering.

## Choose a profile or a configuration of its own

A session uses a profile, or it has a configuration of its own. It is never a mix of both.
Where it works is chosen beside that:

| | What it is |
| --- | --- |
| **Profile** | A saved agent. The session stays on one revision, or follows the latest. |
| **Configuration** | The same settings, but for this session alone: instructions, model, tools, and access. |
| **Environment** | The machine and the directory that the session works in. A profile can name them, and a session can [choose others](../environments/using-environments.md#choose-where-a-session-works). |

```bash
lightspeed session start --profile release-reviewer
lightspeed session start --profile release-reviewer --follow
lightspeed session start --profile release-reviewer --revision 3
lightspeed session start --config config.json
```

- **Without another option, a session stays on the revision that is current when it
  starts.** Changes of the profile do not reach it.
- **With `--follow`, it takes every new revision**, from its next run on. One saved
  change then reaches all sessions that follow the profile.
- **With `--config`, it has no profile.** The file has the fields of a profile from
  `instructions` to `limits`, but not `profileId`, `environment`, and the others that
  describe the profile itself. `lightspeed chat --config` works too.

`lightspeed session read SESSION_ID` shows the profile with its revision, and the **active
configuration**: what the runs really use, with all defaults filled in.
`lightspeed session list --profile ID` finds the sessions that use a profile.

### Change it later

```bash
lightspeed session config put SESSION_ID --profile release-reviewer
lightspeed session config put SESSION_ID --profile release-reviewer --follow
lightspeed session config put SESSION_ID --file config.json
```

The first command moves the session to the current revision. A session can go from a
profile to a configuration of its own and back, or to another profile, at any time.

**A change takes effect in the next run that starts.** You can save it while the agent
works. The active run ends as it began, and a run that already waits in the queue uses
the change.

`--environment ID` and `--directory PATH` also choose [where the session
works](../environments/using-environments.md#choose-where-a-session-works). Both changes are
checked and saved together. Without these options, the session keeps its own choice.

**To change one setting for one session only**, give it a configuration of its own. Start
with a copy of the profile:

```bash
lightspeed profile export release-reviewer \
  | jq 'del(.profileId, .displayName, .description, .environment, .metadata, .lifecycle)' > config.json
```

Edit the file, and save it with `session config put --file`. From then on, changes of the
profile do not reach this session. The configuration replaces everything that came from the
profile, also its machine. If the session should stay there, name the machine too, with
`--environment` and `--directory`. `lightspeed session config read SESSION_ID` shows what
somebody chose for a session, and whether a change waits or did not fit.

The provider and the API kind of a session are fixed. A profile or configuration with
others is refused; start a new session.

`metadata` and `lifecycle` apply only when a session starts. A later change of the profile
does not change them, so it never deletes a session that exists.

### If a new revision does not fit

If you change a session yourself, a mistake is refused at once and nothing is saved. A
session that follows gets a new revision without anybody waiting for the answer. If the
revision does not fit, for example because its model has another provider or it names a
workspace that does not exist, **the session keeps its active configuration and
continues**. `lightspeed session read` shows the reason as `Change refused`. Every run that
starts tries it again, so the session also takes the revision once the missing workspace is
there. Until then, you can choose another machine only together with a profile or configuration
that fits, with `session config put`.

**Removing something from a profile does not take it away everywhere.** Sessions on an
earlier revision keep it. To take access away from all of them, disable the MCP server or
revoke the credential.

If the instructions or the tools change, the model provider cannot reuse what it has
cached for the session, and the next request costs more. Do not let many busy sessions
follow a profile that changes every few minutes.

Bots follow their profile on their own. Before you change a profile, find out which bots
use it. See [Bots and triggers](bots-and-triggers.md).

### Use the API

`session/start` and `session/config/put` take either a `profile` or a `config`:

```json
{ "profile": { "profileId": "coder", "follow": true }, "environment": { "directory": "worktrees/release-4.2" } }
```

```json
{
  "config": { "instructions": "Help with quick questions.", "environmentUse": { "access": "read" } },
  "environment": { "environmentId": "staging" }
}
```

A profile takes `revision` or `follow`, and with neither the session stays on the current
revision. In `session/config/put`, leave `environment` out to keep the session's own choice,
or send `null` to remove it.
[`session/environment/put`](../environments/using-environments.md#choose-where-a-session-works)
changes only that. Both take an `expectedConfigRevision`, which refuses the change if
somebody else was faster.

`session/read` returns these parts:

| Field | What it says |
| --- | --- |
| `profile` or `config`, `environment` | What somebody chose, as it was sent. |
| `configRevision` | Goes up with each of these changes, but not with a new revision of the profile. |
| `startModel` | The model that the session started with. A profile or configuration without a model uses it. |
| `activeConfig` | What the runs really use, with all defaults filled in. It cannot be written. |
| `configStatus.applied` | The revisions that the active configuration was made from. |
| `configStatus.pending` | Something newer waits for the next run. |
| `configStatus.refused` | What did not fit, and why. |

## Combine profile text with workspace instructions

Use the profile's `instructions` for the role and the rules that always apply.
Put rules that belong to a project into files next to the work. The agent loads
them if `instructions` is on for its workspaces:

```json
"workspaces": {
  "attached": [
    { "path": "/workspace", "workspaceId": "release-notes", "access": "read" }
  ],
  "instructions": true
}
```

Lightspeed then reads the instruction files in `.agents/prompts` and
`.lightspeed/prompts` of each workspace and adds them after the profile's text.
On a machine, `"instructions": true` in `environmentUse` does the same. See [Add
project instructions](workspaces-and-skills.md#add-project-instructions).

- Whoever can write to these files steers the agent. That is why loading is off
  by default.
- Keep the sources consistent. If one text allows what another forbids, the
  order does not reliably decide which one the model follows.
- Without any instructions from you, the agent uses a short built-in text. It
  disappears as soon as one of these sources exists.

For a procedure that the agent needs only for some tasks, write a
[skill](workspaces-and-skills.md#add-a-skill) instead. The agent sees a short
description and reads the rest when it needs it.

## Set defaults for new sessions

`metadata` and `lifecycle` describe the session and do not reach the model:

```json
"metadata": { "project": "acorn" },
"lifecycle": { "deleteAfterCloseMs": 604800000 }
```

With this value, a session and its sub-agents are hidden seven days after
the session closes. Their history stays in storage until someone deletes it for
good. Without `lifecycle`, sessions stay. Conversations of bots ignore this
setting. See [Close and retain a
session](sessions-and-runs.md#close-and-retain-a-session).

## If a change does not take effect

| What you see | What to check |
| --- | --- |
| A changed profile has no effect | The session stays on the revision that it started with, unless it follows. Look at `lightspeed session read`, and move it with `session config put`. |
| `session read` says that a change waits | It takes effect in the next run. Send a message. |
| `session read` says that a change was refused | The message names the reason. Correct the profile, or give the session another one. |
| The agent talks about a tool that it cannot call | Instructions do not give access. Check the section for it and the access of the resource. |
| A configuration of its own removed a tool | It replaces everything from the profile. Add every section that you need. |
| The agent still follows instructions that you removed | They may come from an instruction file in a workspace or on the machine. |
| A bot's conversation uses the old version | The main session changes when it is idle. Other conversations stay as they are until they close. |
| `import` or `put` reports a conflict | Someone changed the profile in the meantime. Read it again and compare. |
