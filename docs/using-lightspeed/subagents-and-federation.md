# Sub-agents and federation

An agent can give parts of its task to sub-agents, or send work to another bot that
has a job of its own. This page shows how to set up both.

A **sub-agent** is a child session. It gets an assignment, returns a result, and can
take further assignments in the same conversation. It belongs to the session that
started it, and closes with it.

**Federation** connects independent [bots](bots-and-triggers.md). One bot sends an
event to the other, which decides itself when and how to handle it.

| You want to | Use |
| --- | --- |
| Review a draft and use the findings in the current task | A sub-agent |
| Run several independent checks and combine the results | Several sub-agents |
| Tell a bot that something is ready | Federation |
| Ask another bot for work and hear the result later | Federation with a reply |

## Delegate a release review

In this example, the release editor from
[Build your first agent](../getting-started/first-agent.md) asks the
`release-reviewer` from
[Profiles and instructions](profiles-and-instructions.md#create-a-profile-for-a-job)
to check its work. Import both profiles first. Then export the editor's profile:

```bash
lightspeed profile export release-editor -o release-editor.json
```

Add the reviewer to that file, and import it again with
`lightspeed profile import release-editor.json`:

```json
"agents": {
  "profiles": ["release-reviewer"],
  "maxDepth": 1,
  "maxConcurrent": 2,
  "runTimeoutMs": 300000
}
```

Start a chat with the profile and give it the task:

```bash
lightspeed chat --profile release-editor
```

```text
Ask the release-reviewer sub-agent to compare /workspace/release-notes.md with
/workspace/changes.md. Give it both paths and ask for unsupported claims, missing
changes, and uncertainties. Wait for its result, check its findings against the
files, and tell me which changes you recommend. Do not edit anything yet.
```

The editor finds the reviewer in a list of the profiles that it may use, with the
name and description of each. Write descriptions that say when to choose a
profile. With `"profiles": "all"`, it can use every profile of the universe and searches
them itself.

A sub-agent is an ordinary session, so you can look at its work. `/status` in the
chat shows the ID of the parent's session.

```bash
lightspeed session list --parent SESSION_ID
lightspeed chat --session CHILD_SESSION_ID
```

`--tree SESSION_ID` also lists the sub-agents of sub-agents.

## Understand the child boundary

A sub-agent knows only its own profile and the brief that it gets. It does not see
the parent's conversation, and it does not get the parent's tools. The brief must
contain the facts, paths, and expected result.

The child has the full access of its own profile, even if the parent has less. If
an agent may delegate to a profile that writes to a database, it can cause such
writes. Consider this before you add a profile to the list.

- **Files.** Attach the same workspace to both profiles. Give a reviewer `read`
  access.
- **Machine.** The parent can choose the machine and the directory of a child, see [Let an
  agent look things up](#let-an-agent-look-things-up). Without a choice, the child works on
  the machine that its own profile names. If the profile has `environmentUse` but names none,
  the child gets the machine and the directory of its parent, with the access of its own
  profile. If the parent has none, the child has none. Both share the machine's files and its
  [variables](../environments/variables.md), secrets included.
- **People.** A child can wait for an approval, and it can ask a question. Answer in the
  child's session. An approval holds up its assignment until then, or until `runTimeoutMs`. A
  question ends the assignment, and the parent gets what the child said so far. Your answer
  then starts a run of the child that the parent does not hear about.

### Delegate to an installed agent

A parent can also delegate to an agent that is
[installed on an environment](sessions-and-runs.md#run-an-installed-agent-on-an-environment),
such as Codex. List it under `installed` in the parent's profile, or write `"all"`:

```json
{
  "environment": { "environmentId": "devbox" },
  "environmentUse": { "access": "exec" },
  "agents": { "installed": ["codex"] },
  "universe": { "environments": ["devbox", "build"] }
}
```

The parent can start the agent on its own machine and on the environments under
`universe`. The limits in `agents` hold for it too. Such an agent works with the credentials
that it has on that machine, whatever `access` the parent has there, and with
the [variables](../environments/variables.md) of the environment. An environment can offer the same agent several times with different settings, for example
`codex-fast` and `codex-review`, or with [different
accounts](../environments/variables.md#use-two-accounts-on-one-machine). See
[Configured servers](../reference/environment-protocol.md#configured-servers).

## Refer to sessions, environments and workspaces

Agents see short handles for sessions (`@s12`), environments (`@e2`) and workspaces
(`@w3`). Each handle always refers to the same ID within one universe. An agent
can pass a handle to another agent in a message. The receiver still needs access
to the resource. Promise IDs belong to the session that made the call.

Agent tools accept either the handle or the full ID, including inside a
configuration. For example, an agent can take `@w3` from `universe_list` and use
it as `config.workspaces.attached[0].workspaceId` in `agent_start`. The runtime
saves the full ID. Use full IDs in API calls, SDKs and profile documents.

## Join a result or use a promise

The model starts a child with `agent_start`. It supplies `input` and exactly one of
`profile`, `config` or `installed_agent`. The call returns at once with the child's
session ID and a **promise**, a handle for the result. The parent can wait for it with
`await`, or go on and collect the result later. Several children work at the same time.

```json
{
  "profile": "release-reviewer",
  "input": "Compare /workspace/release-notes.md with /workspace/changes.md. Report unsupported claims and omitted changes. Do not edit files.",
  "label": "Review Acorn release notes"
}
```

For an installed agent, `installed_agent` replaces `profile`. `environment` chooses where
the child works, and `options` are the settings that this agent offers:

```json
{
  "installed_agent": "codex-review",
  "environment": { "environment_id": "devbox", "directory": "shop" },
  "options": { "mode": "read-only" },
  "input": "Compare release-notes.md with changes.md in your working directory.",
  "label": "Review Acorn release notes"
}
```

If an option is wrong, the assignment fails, and its error names the possible ones.

| The parent wants to | It uses |
| --- | --- |
| Wait for promises | `await` with their IDs. `mode` `any` continues at the first result, `all` waits for every one. A `timeout_ms` ends only the wait. The promises of [running commands](../environments/commands.md#continue-with-a-running-command) can be in the same call. |
| Stop an assignment | `cancel` with its promise. The child stays available. |
| Let work continue after the run ends | `detach`. The result starts a new run later, unless `notify` is `false`. Without `detach`, open assignments are cancelled with the run. |
| Give the same child more work | `agent_assign`. The child still knows the earlier conversation. |
| Close a child | `agent_close`, after its assignments have ended. Its transcript stays readable. |
| See open sessions in its tree, their current names and activity | `agent_list` |
| Know what a child did, or what it asks | `agent_read`. It shows the state of a session and its conversation, newest first, and can search it. With `self`, an agent finds what is no longer in its own context. |
| Leave a note for the parent, a sibling, or a child | `agent_message`. It starts no work and interrupts nothing. The receiver reads it before its next model turn, an installed agent with its next task. |

A child stays open until the parent closes it or is closed itself. A follow-up looks
like this:

```json
{
  "session_id": "@s12",
  "input": "I fixed the release date that you flagged. Check that paragraph again."
}
```

Only the parent can give a child work. An installed agent can take a follow-up as long as it
[can load its conversation](sessions-and-runs.md#keep-the-agents-conversation), also after
the parent has moved to another machine.

A result contains the child's session ID, the status of the assignment, and its
output or error.

## Let an agent look things up

With `universe`, an agent can find out what the universe has, and choose from it for the
children that it starts:

```json
"agents": { "profiles": "all" },
"universe": {
  "environments": "all",
  "mcpServers": ["github"],
  "workspaces": ["release-notes"]
}
```

Each list holds IDs or is `"all"`. What is left out, the agent does not see. It gets the
tools `universe_list` and `universe_read`, which never show secrets or the addresses of
servers. An ID that does not exist is no error.

An agent can start children only on its own machine and on those under `environments`. This
way, one agent can give the same task to several machines.

## Let an agent describe other agents

If no profile fits, an agent can write the configuration of a child itself. Two switches in
`agents` allow this:

| Field | What the agent may do |
| --- | --- |
| `configure` | Start a child with a configuration that it writes, and change its children later |
| `configureSelf` | Change its own configuration |

With `configure`, the parent can start a child with the universe's default model
and no optional capabilities by passing an empty `config`. For example,
`{"input": "What is the sum of 1 through 20?", "config": {}}` is a complete
`agent_start` call. To choose a machine with `environment`, include
`environmentUse` in the custom configuration.

For an example configuration, call `universe_read` with `kind` set to `profile` and
the `id` of an allowed profile. Adapt `value.config` and pass it as `config` to
`agent_start` or `agent_configure`. A profile only shows the fields it uses.
If a section has the wrong shape, the error includes that section's schema.

For a native agent, pass `session_id` and either `profile` or a complete replacement
`config` to `agent_configure`. To keep existing settings, start from the configuration shown by
`agent_read` or look up the agent's profile. For an idle installed agent, pass only
the `options` to change. Those changes apply immediately. Omitted options keep
their current values.

`config_revision` is optional. Pass the revision from `agent_read` to protect an
edit based on what you read. If the revision has changed, read again before retrying.
Without it, a replacement can overwrite edits made since you last read the agent.

A native change takes effect with the next run. Until then, `agent_read` shows the saved
choice, including the machine and directory for that run. Leaving out `environment`
keeps that choice if the new configuration uses a machine. The model provider stays
the same.

**With `configure`, an agent can give a child anything that the universe has**, also what is
not on its own lists. `configureSelf` lets it give itself the same. Only the limits
[below](#bound-the-delegation-tree) hold in any case. The lists give an agent its focus,
they do not protect the universe from it.

## Work with sessions outside the tree

An agent sees its own tree: the session that everything started from, and all below it.
With `"reach": "all"` in `agents`, it can also list, read and message the sessions that are
shared with the universe. Pass `"scope": "all"` to `agent_list` to include those sessions.
Private sessions of others stay hidden. It can't give them work,
change them or close them.

## Pass files between agents

Agents pass each other files by reference, even if they share no workspace. Ask the child to
save its file, call `file_reference`, and link the result in its final answer. The parent
can then read the file, write it to its own workspace or machine, or link it for you. It
works the same way in the other direction: a parent puts references into the `input` of a
child, and any agent can put them into a message.

- The reference belongs to the file as it was. Later changes to the file do not affect it.
- **An agent sees an image only when it opens it**, with `blob_read`. A link in a child's
  answer does not show the image to the parent.
- Installed agents such as Codex can't open references. Give them a path on their machine.

See [Workspaces and skills](workspaces-and-skills.md#share-an-immutable-file-in-an-answer) and
[Move single files](../environments/files.md) for how an agent creates such references.

## Bound the delegation tree

These limits in `agents` hold for a session and everything below it:

| Field | Default | Meaning |
| --- | --- | --- |
| `maxDepth` | 2 | How many levels of sub-agents are possible. |
| `maxConcurrent` | 8 | Assignments that may be open at the same time, including queued ones. |
| `runTimeoutMs` | No limit | How long one assignment may take. |

An idle child does not count as an assignment. A child that delegates further can
only make the limits smaller.

A child stays on the revision of the profile that it started with. Later changes to the
profile do not affect it. Changed lists and limits of the parent hold for what it starts
from then on.

## Connect two independent bots

Suppose the bot `release-watch` from [Bots and triggers](bots-and-triggers.md) should
ask a second bot for reviews. Create a bot with the ID `release-reviewer` in the same
way, with a brief that says how to review requests. A bot and a profile can have the
same ID. Give both bots a `description`, because the sender chooses by it.

**The receiver needs an inbox.** This is a trigger of the kind `bot`. Save it as
`inbox.json`:

```json
{
  "botId": "release-reviewer",
  "trigger": {
    "triggerId": "inbox",
    "kind": "bot",
    "from": ["release-watch"]
  }
}
```

```bash
lightspeed api bots/triggers/put --params inbox.json
```

`from` names the bots that may write. Without it, every bot in the universe may. A
bot can have one inbox. It takes the same filter, routing, and batching settings as
[other triggers](bots-and-triggers.md#choose-where-and-when-events-run).

**The sender needs permission to send.** Set `emit` to `true` in its configuration, as
described in [Change or pause a bot](bots-and-triggers.md#change-or-pause-a-bot). It
gets the `bot_emit` tool, and a directory of the bots that accept its messages, when
it is idle the next time.

Now ask `release-watch` for a review with a test event. It calls `bot_emit` like this:

```json
{
  "to": "release-reviewer",
  "kind": "release.review",
  "summary": "Review the Acorn 1.2 release notes against the change list.",
  "data": {
    "changes": "/workspace/changes.md",
    "notes": "/workspace/release-notes.md"
  },
  "reply": true
}
```

The event carries only text. The receiver needs its own access to the files that it
names.

## Follow admission and replies

`bot_emit` returns the number of the event at the receiver. This means that the
receiver has stored it, not that the work is done. Read the receiver's
[events](bots-and-triggers.md#read-outcomes-and-replay-work) to follow it.

With `"reply": true`, the sender later gets an event of the kind `bot.reply` with the
outcome and summary that the receiver recorded. It arrives in the conversation that
asked. There is no promise to wait for: the sender ends its current run, usually with
the outcome `deferred`, and handles the reply in a later one.

A reply can also report only that the event was added to a run or to the context, if
the receiver's inbox [steers or appends](bots-and-triggers.md#choose-where-and-when-events-run).
It does not arrive if the sender is paused or closed in the meantime. Write briefs
that do not claim success before a reply has come.

`bot_emit` can refuse with one of these codes:

| Code | Reason |
| --- | --- |
| `unknown_bot`, `bot_disabled`, `bot_closed` | The receiver does not exist, is paused, or is closed. |
| `no_inbox`, `not_accepted`, `trigger_disabled` | The receiver has no inbox, does not accept this sender, or has turned its inbox off. |
| `filtered` | The filter of the inbox did not match. |
| `rate_limited` | The sender has sent too much: 60 events per hour, or the rate in its own `breaker`. |
| `breaker_tripped` | The inbox got too many events and was turned off. |
| `loop_cut` | The event would travel more than eight times from bot to bot. |

Bots can reach only bots in their own universe. They cannot create or change each
other.

## If delegated work is missing

| What you see | What to check |
| --- | --- |
| The parent does not find a profile | Add it to `agents.profiles`, and give it a description. |
| The parent does not find a machine | Add it to `universe.environments`. |
| The child cannot read the parent's files | Attach the workspace to the child's profile. The brief gives no access. |
| A child is not started, or its promise fails at once | Check `maxDepth`, `maxConcurrent`, and whether the profile, agent and machine are on the parent's lists. |
| A child does not go on | It can wait for an approval. Open its session and answer. |
| An assignment is cancelled when the parent's run ends | The parent must wait for it or call `detach`. |
| `agent_close` is refused | An assignment is still open. Wait for it or cancel it. |
| A follow-up to an installed agent fails | It could not load its conversation. Start a new child. |
| A bot does not find another bot | The sender needs `emit`, and the receiver an active inbox that accepts it. |
| A message was accepted, but no answer comes | Look at the receiver: its events, whether it is paused, and its daily limit. |
