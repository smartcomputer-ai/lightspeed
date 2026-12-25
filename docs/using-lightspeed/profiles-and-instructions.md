# Profiles and instructions

A profile is a reusable agent setup: instructions, a model, tools, and the files
and machines that the agent may use. This page shows how to write one as a JSON
document, import it, and change it later.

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
  "instructions": {
    "type": "text",
    "text": "You review release notes against the source material you are given.\n\nRead the change list and the release notes before you reach a conclusion. For each unsupported or missing claim, name the file and explain the difference. Do not edit files. If the source is unclear, report that instead of guessing."
  },
  "config": {
    "features": {
      "vfs": {
        "workingDirectory": "/workspace",
        "workspaces": [
          { "path": "/workspace", "workspaceId": "release-notes", "access": "read" }
        ]
      }
    }
  }
}
```

Check the document, import it, and give the agent a task:

```bash
lightspeed profile check release-reviewer.json
lightspeed profile import release-reviewer.json
lightspeed chat --profile release-reviewer "Compare changes.md with release-notes.md."
```

`check` changes nothing. It reports mistakes in the document and workspaces, MCP
servers, or environments that do not exist. `import` makes the same check, then
creates the profile, or updates it if the ID exists. It leaves a profile without
changes alone.

## Start a session from a profile

`lightspeed chat --profile ID` opens a chat with the profile. With a message, as
above, it prints one answer and exits. In the chat, `/new` starts another
session with the same profile.

The profile alone decides what the agent may do. A chat without a profile gets
web access, timers, and support for files; a chat with a profile gets only what
the profile grants. `--bare`, `--no-web-search`, and `--no-web-fetch` are
therefore refused together with a profile. These options still work:

| Option | Effect |
| --- | --- |
| `--provider`, `--api-kind`, `--model` | Use this model instead of the profile's. Give all three. |
| `--effort`, `--max-tokens` | Apply to each run that this chat starts. |
| `--workspace`, `--upload` | Attach one more workspace, at `/workspace` or at `--workspace-path`. It replaces a workspace that the profile attaches at the same path. |

`--profile-json FILE` starts a chat with a profile from a file, without storing
it. The document has the same fields, but no `profileId` and no `provision`.
`lightspeed session start --profile ID` starts a session without opening a chat.

Programs call `session/start` with the profile. If the request also has a
`config`, each section in it replaces the profile's **whole** section. The
sections are `model`, `generation`, `limits`, `context`, and `features`. A
request that sends one feature thus removes all features of the profile. Leave a
section out to keep the profile's.

## What a profile contains

Only `profileId` is required. It has at most 128 letters, digits, `_`, `-`, `.`,
and `:`, and starts with a letter or a digit.

| Field | Purpose |
| --- | --- |
| `displayName` | The name that people see. |
| `description` | When to use the profile. An agent that delegates work chooses a profile by this text. |
| `instructions` | How the agent works. The text becomes part of the model's instructions. |
| `config.model` | The model as `providerId`, `apiKind`, and `model`. Without it, a new session uses the [universe's default](models-and-credentials.md#choose-universe-defaults). |
| `config.features` | What the agent may use. See [Give access with features](#give-access-with-features). |
| `config.generation` | Defaults for each model request, such as `reasoningEffort` and `maxOutputTokens`. |
| `config.limits` | `maxTurns`, the number of model turns that a run may start. |
| `config.context` | When a long conversation is compacted. See [Manage long conversations](sessions-and-runs.md#manage-long-conversations). |
| `metadata` | Labels that new sessions get, such as `"project": "acorn"`. |
| `retention` | When closed sessions are removed. See [Set limits and defaults for new sessions](#set-limits-and-defaults-for-new-sessions). |

Leave a setting out unless the job needs it. The complete schema is
`AgentProfileInput` in [`api.schema.json`](../../api/contract/api.schema.json).

Never put secrets into a profile. It refers to a provider, a server, or an
environment by its ID, and the runtime keeps the credentials.

### Give access with features

Each entry in `config.features` gives the agent one group of tools. An entry
that is missing gives nothing, and `{}` turns it on with its defaults.

| Feature | What the agent can do |
| --- | --- |
| `vfs` | Read and edit files in [workspaces](workspaces-and-skills.md). |
| `web` | [Fetch pages and search the web](tools-and-mcp.md#add-web-access). |
| `mcp` | Call tools of [MCP servers](tools-and-mcp.md#register-an-mcp-server). |
| `environments` | Work on [machines](../environments/overview.md): files, commands, and jobs. |
| `subagents` | [Delegate tasks](subagents-and-federation.md) to other profiles. |
| `codeMode` | Combine its tools in [JavaScript](code-mode.md). |
| `timers` | Wait for a time within a run. |

Instructions and features do different things. "Do not edit files" tells the
reviewer how to work. The `read` access of the workspace makes sure of it, even
if the model tries to write. In the same way, instructions to search the web
have no effect without the `web` feature.

Files, machines, and MCP servers each have their own access setting. Give the
smallest one that the job needs. If the agent may delegate, look at the other
profiles too: a sub-agent uses the access of its own profile, not that of the
agent that called it.

## Import local files with the profile

A document can also name folders on your computer, as the release editor does.
`import` uploads them and attaches them to the profile:

```json
"config": {
  "features": { "vfs": {} }
},
"provision": {
  "vfs": [
    { "path": "files", "linkPath": "/workspace", "workspaceId": "release-notes" }
  ]
}
```

The `vfs` feature must be there, because it gives the agent its files.

| Field of `provision.vfs` | Meaning |
| --- | --- |
| `path` | The local folder, relative to the document. It cannot be a symbolic link. |
| `linkPath` | Where the agent sees the files. |
| `workspaceId` | The workspace that receives the files. If you leave it out, the CLI uses the one that the profile already attaches at `linkPath`, or makes an ID from the profile ID and the path. |
| `mode` | `workspace`, the default, or `snapshot`. A snapshot is a fixed, read-only copy that belongs to this version of the profile. |

A folder that becomes a workspace has `edit` access, unless the profile also
lists `linkPath` under `config.features.vfs.workspaces` with another one.

**Each import replaces the complete content of the workspace with the local
folder.** Files that agents have written there disappear from it. After the
first import, remove `provision` and attach the workspace by its ID, as the
reviewer does, or download the agent's files first. See [Get files
out](workspaces-and-skills.md#get-files-out).

`provision` is an instruction for the CLI and not part of the stored profile.
One document can also hold a list of profiles. `import` checks all of them
before it writes the first one. To import a profile whose servers or
environments do not exist yet, add `--no-check`.

To get a stored profile back as a document that `import` accepts:

```bash
lightspeed profile export release-reviewer --output release-reviewer.json
```

It names workspaces by ID and does not contain their files. `profile list`,
`read`, and `delete` do the rest.

Programs can use the API operations `profiles/put`, `profiles/read`, and
`profiles/delete`. Send the `revision` that you read as `expectedRevision`, so
that you do not overwrite someone else's change.

## Combine profile text with workspace instructions

Use the profile's `instructions` for the role and the rules that always apply.
Put rules that belong to a project into files next to the work. The agent loads
them when `vfs` has a `prompts` entry:

```json
"vfs": {
  "workspaces": [
    { "path": "/workspace", "workspaceId": "release-notes", "access": "read" }
  ],
  "prompts": {}
}
```

Lightspeed then reads the instruction files in `.agents/prompts` and
`.lightspeed/prompts` of each workspace and adds them after the profile's text.
See [Add project
instructions](workspaces-and-skills.md#add-project-instructions).

- Whoever can write to these files steers the agent. That is why loading is off
  by default.
- Keep the sources consistent. If one text allows what another forbids, the
  order does not reliably decide which one the model follows.
- Without any instructions from you, the agent uses a short built-in text. It
  disappears as soon as one of these sources exists.

For a procedure that the agent needs only for some tasks, write a
[skill](workspaces-and-skills.md#add-a-skill) instead. The agent sees a short
description and reads the rest when it needs it.

## Apply changes deliberately

A session copies the profile when it starts. Later changes to the profile affect
new sessions only. To give an existing session the current version:

```bash
lightspeed session profile apply SESSION_ID --profile release-reviewer
```

The API operation is `session/profiles/apply`. The session must be open and have
no active or queued runs. Applying does not merge every field:

| In the profile | Effect on the session |
| --- | --- |
| `config` is present | Replaces the session's complete configuration. Include every feature that the session should keep. |
| `config` is missing | The configuration stays as it is. |
| `config.model` is missing | The session keeps its model. The universe's default is not used. |
| `instructions` | Replaces the profile's earlier text, or removes it if the profile has none. |
| A default environment | Becomes active only if no environment is active. |
| The active environment is no longer attached | No environment is active. |
| `metadata`, `retention` | No effect. They apply only when a session is created. |

The provider and the API kind of a session are fixed. A profile with a different
one cannot be applied; start a new session.

To change one session without a profile, edit its configuration:

```bash
lightspeed session config read SESSION_ID --json > config.json
lightspeed session config put SESSION_ID --file config.json
```

Bots follow their profile on their own. The bot's main session takes a new
version when it is idle. Its other open conversations keep their setup until
they close. Before you change a profile, find out which bots use it. See [Bots
and triggers](bots-and-triggers.md).

## Set limits and defaults for new sessions

`config.limits.maxTurns` stops a run that does not come to an end. A final
answer in the last allowed turn still counts. If the agent needs another turn,
the run fails with `limitExceeded`. A program can set another limit when it
starts a run, so this is a safeguard against long runs and not a security
boundary. Bots and sub-agents have
[limits](subagents-and-federation.md#bound-the-delegation-tree) of their own.

An environment with `"default": true` is active from the start of a session.
Without one, no machine is selected. A profile for sub-agents can use
`"inherit": true` instead of an environment ID, to work on the machine of the
agent that called it. See [Use
environments](../environments/using-environments.md).

`metadata` and `retention` describe the session and do not reach the model:

```json
"metadata": { "project": "acorn" },
"retention": { "deleteAfterCloseMs": 604800000 }
```

With this retention, a session and its sub-agents are hidden seven days after
the session closes. Their history stays in storage until someone deletes it for
good. Without `retention`, sessions stay. Conversations of bots ignore this
setting. See [Close and retain a
session](sessions-and-runs.md#close-and-retain-a-session).

## If the setup does not take effect

| What you see | What to check |
| --- | --- |
| A changed profile has no effect | The session still has the old version. Apply the profile, or start a new session. |
| The agent talks about a tool that it cannot call | Instructions do not give access. Check the feature and the access of the attached resource. |
| Applying a profile removed a tool | `config` replaces the complete configuration. Add every feature that you need. |
| The agent still follows instructions that you removed | They may come from an instruction file in a workspace or on the machine. |
| A bot's conversation uses the old version | The main session changes when it is idle. Other conversations keep their setup until they close. |
| `import` or `put` reports a conflict | Someone changed the profile in the meantime. Read it again and compare. |
