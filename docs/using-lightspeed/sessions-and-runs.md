# Sessions and runs

Start work in a session, follow it, and change its course while the agent
works. This page also covers failed runs, long conversations, agents that are
installed on a machine, and closing a session.

A **session** holds an agent's conversation and its configuration. A **run** is one
attempt to carry out a task in that session. It can contain many model turns and
tool calls, and it ends when the agent finishes, fails, or is cancelled. The next
message starts another run, which knows the conversation so far.

Sessions live in the runtime. If you close the terminal, the agent continues.

## Start a session

```bash
lightspeed chat
```

This opens a new session in the terminal. Its agent can fetch and search the web,
set timers, and work with files once you attach a [workspace](workspaces-and-skills.md).
`--no-web-search` and `--no-web-fetch` take web access away. `--bare` starts an
agent without any tools. With `--environment ID`, the agent works on that
[machine](../environments/using-environments.md), where it can run commands, and not with
workspaces.

To start with a saved [profile](profiles-and-instructions.md), name it:

```bash
lightspeed chat --profile release-editor
```

The profile alone then decides what the agent may do. The three options that take tools
away do not work together with it. `--config` takes a file or JSON text with a
[configuration for this session alone](profiles-and-instructions.md#choose-a-profile-or-a-configuration-of-its-own)
instead of a saved profile. `--environment` and `--directory` choose [where the agent
works](../environments/using-environments.md#choose-where-a-session-works).

`--provider`, `--api-kind`, and `--model` choose another model, and `--effort` and
`--max-tokens` how it answers. With a profile, these options apply to each run that you
send, and the session stays with its profile.

`lightspeed session start` creates a session without opening it, and prints its ID:

```bash
lightspeed session start --profile release-editor --display-name "Acorn 1.2"
```

A program starts a session with `session/start` and a run with
`session/runs/start`. See [API and SDKs](../integrating-and-extending/api-and-sdks.md).

## Return to a session

| Command | What it does |
| --- | --- |
| `lightspeed chat --resume` | Opens the open session that was active last. |
| `lightspeed chat --list` | Lists the ten most recent sessions. |
| `lightspeed chat --session ID` | Opens this session. If the ID is unused, creates a session with it. Options such as `--profile`, `--config`, and `--environment` are only for a new session. |
| `lightspeed session list` | Lists all sessions, including those of bots and sub-agents. |
| `lightspeed session list --profile ID` | Lists the sessions that use this profile. |
| `lightspeed session read ID` | Shows a session's state, active run, profile, and active configuration. |

`--resume` and `--list` leave out the sessions of bots and sub-agents.

An agent can name its session as it works. To choose the name yourself, set
`--display-name` at the start or call `session/rename`:

```bash
echo '{"sessionId": "SESSION_ID", "displayName": "Acorn 1.2 review"}' > rename.json
lightspeed api session/rename --params rename.json
```

Metadata helps you find sessions later. It does not reach the model and gives no
access.

```bash
lightspeed session start --metadata project=acorn --metadata purpose=release
lightspeed session list --metadata project=acorn
```

`session metadata put` replaces all metadata of a session.

## Use the terminal chat

Press Enter to send and Shift+Enter or Alt+Enter for a new line. Everything else
is a command that starts with `/`. `/help` lists them.

| Command | What it does |
| --- | --- |
| `/steer MESSAGE` | Sends the active run an instruction. |
| `/interrupt` | Stops a run. Ctrl+C does the same while the agent works. |
| `/approve`, `/reject`, `/answer` | Respond to what the agent asks. |
| `/model`, `/effort`, `/max-tokens` | Choose the model, how much it thinks, and the length of its responses. |
| `/skill` | Asks the agent to use one of the session's skills. |
| `/sessions`, `/new` | Open another session, or start one with the same profile as this chat. |
| `/details` | Shows what each tool was given and returned. |
| `/stats` | Shows the time and token use of each run. |
| `/status` | Shows the server, universe, session, model, profile, and machine. |
| `/refresh` | Loads the session again. |
| `/quit` | Leaves the chat. Ctrl+D does the same. |

The chat shows each tool call as it runs. Start it with `--tool-details` or
`--stats` to see the details from the beginning.

The model, effort, and token limit that you choose here apply to the runs you send
from this chat. They do not change the session, which can stay with its profile.

### Send one message from a script

With a message, `chat` waits for the run and prints only the agent's answer to
standard output. Progress and errors go to standard error.

```bash
lightspeed chat --session SESSION_ID "Check the release notes again."
```

| Exit code | Meaning |
| --- | --- |
| 0 | The run completed. |
| 1 | The run failed or was cancelled, or the command failed. |
| 2 | The command line was wrong. |
| 3 | The run waits for an approval or an answer. Open the session to respond. |

`--json` prints the run ID, status, reply, and transcript entries instead.
`lightspeed chat --session SESSION_ID --json` without a message prints the
session's recent transcript.

## Queue, steer, or stop work

A session works on one run at a time.

| You want to | In the chat | In the API |
| --- | --- | --- |
| Add a second task | Send a message. It waits for its turn. | `session/runs/start` |
| Change the current task | `/steer MESSAGE` | `session/runs/steer` |
| Stop a run | `/interrupt` or Ctrl+C | `session/runs/cancel` |

Suppose the agent checks a long document. "After this, write a short summary" is a
second task, so queue it. "Look only at the compatibility claims" changes the task
that is already running, so steer.

**Steering.** The agent reads the instruction before its next model turn. A tool
call or response in progress finishes first. An agent that waits for background
work with its `await` tool continues at once, and the background work goes on. A
run that waits for an approval, or for a tool that has not returned, reads the
instruction afterwards.

**Stopping.** `/interrupt` first cancels the newest queued message. When nothing is
queued, it stops the active run. Cancelling does not undo what has already
happened, such as a saved file or a message that a tool sent. The next queued run
starts after a cancelled one. Commands that the run started on a machine are stopped,
unless the agent [detached them](../environments/commands.md#keep-a-command-running).

In the API:

- Give each run start and steering request a `submissionId`. If the response is
  lost, repeat the request with the same ID, and nothing happens twice.
- `operationPending` means that the session could not take the request yet, for
  example because it compacts its context. The request can still take effect.
  Retry with the same `submissionId`.
- `enqueueIfFinished: true` starts a new run if the steered run has just ended.
- `queuedRunId` turns a queued message into steering for the active run.

## Respond to the agent

An agent can ask you for two things:

- **Approval.** A tool call needs permission, for example from an
  [MCP server that requires it](tools-and-mcp.md#require-approval-for-tool-calls)
  or an installed agent. The run waits until you decide.
- **Question.** The agent needs information. It usually keeps working and leaves
  the question open, even after the run has ended. Your answer reaches the active
  run, or starts a new one.

The chat shows the request above the input line. Press Enter while the input is
empty to choose a response, or use a command:

```text
/approve
/reject Use the staging project instead.
/answer 12 March
```

If several requests are open, name one: `/approve interaction_3`.

The chat can answer a question with one field. For a question with several fields,
or from a program, read the open requests from `pendingInteractions` in
`session/read` and respond with `session/interactions/respond`:

```json
{
  "sessionId": "SESSION_ID",
  "responses": [
    {
      "interactionId": "interaction_3",
      "action": "accept",
      "values": { "date": "2026-03-12", "notify": true }
    }
  ]
}
```

`values` holds one entry for each field of the question, by the field's `id`. An
approval needs no values. `decline` rejects a call or dismisses a question, and
`note` can give the reason.

A sub-agent can ask too. Answer in [its own
session](subagents-and-federation.md#understand-the-child-boundary), not in that of its
parent. The sessions of bots do not ask you questions. They report to the bot.

## Give the agent files, images, and documents

For files that the agent reads and changes, attach a workspace. From a terminal,
upload a folder:

```bash
lightspeed chat --upload ./docs
```

A program can also attach images and documents to a message. Store the content
first, then name it in the run's input:

```ts
import { readFile } from "node:fs/promises";

const blobRef = await client.putBlob(await readFile("chart.png"));
await client.startRun(sessionId, [
  { type: "text", text: "What does this chart show?" },
  { type: "media", kind: "image", mime: "image/png", name: "chart.png", blobRef },
]);
```

| Kind | Types | Size |
| --- | --- | --- |
| `image` | PNG, JPEG, WebP, GIF | 10 MiB |
| `document` | PDF | 10 MiB |
| `document` | Plain text, Markdown, CSV, JSON | 1 MiB |

A message can carry up to eight of them. The model must be able to read images or
PDF files. If it cannot read one that you sent as steering, the run goes on, and the agent
sees a note instead. Turn a recording into text with `transcriptions/start` before you send
it. See [API and SDKs](../integrating-and-extending/api-and-sdks.md).

The agent can return files as well. See
[Workspaces and skills](workspaces-and-skills.md).

## When a run fails

A failed run reports a kind and a message. The session stays open, and you can
usually send the next task.

| Kind | What happened |
| --- | --- |
| `contextFailure` | The conversation does not fit the model and could not be made smaller, or it has too many entries. See [Manage long conversations](#manage-long-conversations). |
| `modelFailure` | The provider failed, also after several attempts. |
| `requestRejected` | The provider or Lightspeed refused the request, for example a setting that this model does not accept, or an image for a model that reads only text. |
| `outputTruncated` | The answer reached the limit for one response. Raise `/max-tokens` or lower `/effort`. |
| `contentFiltered` | The provider refused to answer. |
| `limitExceeded` | The run needed more turns than `maxTurns` allows. |
| `internal` | Lightspeed refused a step. The message says why. |
| `agentInterrupted` | The process of an installed agent was interrupted. It may have done part of the work, so check the transcript before you repeat the task. |
| `conversationLost` | An installed agent can no longer load its conversation. See [Keep the agent's conversation](#keep-the-agents-conversation). |

If a request is rejected before the model has answered your message, the message
is taken out of the conversation. The chat marks it **Not added to the
conversation**. Send it again without the part that was refused. With every other
failure, your message stays.

Other content can make every new run fail in the same way, for example a tool
result that the provider refuses. Replace that entry as described in
[Repair rejected context](cli.md#repair-rejected-context). When the provider says
which entries it means, `session/runs/read` lists them in `failure.entryIds`.

When a session switches to a model that is known to read only text, it sees
earlier images and documents as short notes. A model that can read them gets them
again.

A run can take as many turns as it needs. A program can [give a single run a
limit](#choose-options-for-a-single-run).

## Manage long conversations

A model can read only a limited amount of text. When a conversation comes close to
that limit, Lightspeed replaces its older part with a much shorter version. This
is called **compaction**. The full transcript stays readable, but the model may
forget details, so keep important material in files that the agent can read again.

By default, compaction starts at 80% of the model's limit, between two turns of a
run or at the start of one. An idle session is not compacted, so the first message
after a long pause can take longer. If the limit is not known, Lightspeed compacts
when the provider reports a full context, and then continues the same run.

Change this with the `options` of the model, in a profile or in a session's own
configuration:

```json
{
  "model": {
    "providerId": "openai",
    "apiKind": "openai:responses",
    "model": "MODEL",
    "options": {
      "inputLimitTokens": 200000,
      "compaction": { "mode": "providerStandalone", "compactThresholdTokens": 150000 }
    }
  }
}
```

| `mode` | Effect |
| --- | --- |
| `providerStandalone` | Lightspeed compacts between turns. This is the usual default. |
| `providerTriggered` | The provider compacts while it answers. Works with `openai:responses` and `anthropic:messages`. |
| `disabled` | No automatic compaction. |

`inputLimitTokens` replaces the limit that the provider reports.

The number of entries counts too. At 1,500 entries, every mode except `disabled`
compacts, whatever their size. At 2,000 entries, a run makes one more attempt and
then fails. With `disabled`, every run fails at that point.

You can compact a session at any time, in every mode:

```bash
echo '{"sessionId": "SESSION_ID"}' > compact.json
lightspeed api session/context/compact --params compact.json
```

If one entry is too large, the failure names it, and you can
[replace it](cli.md#repair-rejected-context). A message that could never fit is
refused when you send it.
[Context and storage](../how-it-works/context-and-storage.md) explains the
details.

## Configure a session

A session uses a [profile](profiles-and-instructions.md), or has a configuration of its
own. You can change this at any time, also while the agent works. The change takes effect in
the next run that starts:

```bash
lightspeed session config put SESSION_ID --profile release-editor
lightspeed session config put SESSION_ID --profile release-editor --follow
lightspeed session config put SESSION_ID --file config.json
lightspeed session environment set SESSION_ID build-machine --directory acorn
```

With `--follow`, the session takes every new revision of the profile. Without it, it stays
on the one that it has. [Choose a profile or a configuration of its
own](profiles-and-instructions.md#choose-a-profile-or-a-configuration-of-its-own) explains the
difference, and [Choose where a session
works](../environments/using-environments.md#choose-where-a-session-works) the last command.

### Choose options for a single run

A program can give one run another model of the session's provider, other options, or
a limit. They change nothing about the session:

```json
{
  "sessionId": "SESSION_ID",
  "source": { "type": "input", "items": [{ "type": "text", "text": "Check the notes again." }] },
  "config": {
    "model": { "providerId": "openai", "apiKind": "openai:responses", "model": "MODEL" },
    "options": { "reasoningEffort": "high", "maxOutputTokens": 8000 },
    "limits": { "maxTurns": 20 }
  }
}
```

`maxTurns` is the number of model turns that the run may start. A final answer in the last one still
counts. If the agent needs another turn, the run fails with `limitExceeded`.

`options` also takes `processingTier` and `parallelToolUse`. What you leave out comes from
the session.

### Keep the provider

The provider and API kind of a session never change, because the conversation can
contain data that only this provider can read. You can switch between the models of
that provider at any time. If the provider refuses a particular switch, the run
fails and you can switch back. For another provider, start a new session.

## Run an installed agent on an environment

A session can also run an agent that is installed on a machine, such as Codex or
Claude Code. It must support the Agent Client Protocol (ACP). Whoever runs the
machine installs the agent and
[adds it to the environment daemon](../reference/environment-protocol.md#configured-servers).
The agent signs in with what it finds on the machine, or with a
[variable](../environments/variables.md) of the environment, such as an API key.

```bash
lightspeed environment agents devbox
lightspeed chat --agent codex --environment devbox --directory shop
```

The first command lists the agents that the environment `devbox` offers. If the
machine sleeps, this can wake it. `--directory` is where the agent works. A relative path
starts at the root directory of the machine. `lightspeed session external start` takes the
same three options and starts the session without opening a chat. Such a session is called an
**external session**.

Queueing, approvals, and closing work as in any session. These things differ:

- The agent brings its own model, tools, and instructions. Profiles, configurations, workspaces,
  `/model`, and `/effort` do not apply.
- It takes text only, no images or documents.
- Steering works only if the agent supports it. Otherwise, queue a message.

### Keep the agent's conversation

Lightspeed keeps the transcript that you read. The agent keeps its own memory of
the conversation, and only some agents can load it again in a new process.

- If the agent can, Lightspeed stops its process after about one minute without
  work. The next run takes a little longer, because the agent loads the
  conversation first.
- If it cannot, Lightspeed keeps the process for up to 15 idle minutes. After that,
  or when the machine or its daemon restarts, the conversation is lost.

A session with a lost conversation fails its queued runs and refuses new ones with
`conversationLost`. You can still read and close it. Start a new session and tell
the agent what it needs to know.

### Choose external agent settings

The agent decides which settings it has. Read them while the session is idle:

```bash
lightspeed session external read SESSION_ID
```

This lists each setting's ID, its current value, and its choices under `Available`, and what
somebody set under `Options`. It can start the agent. Save the values that you want to fix by
their IDs:

```bash
lightspeed session external put SESSION_ID --file '{"model": "MODEL_ID"}'
```

This replaces all saved values. A setting that you leave out is managed by
the agent again. If `read` shows `Requires confirmation: true`, an
earlier change was applied only in part. Save your values again before the next
run.

`session external start` takes the same values with `--options`. The environment, the agent,
and the directory cannot change after the start.

## If a session's workflow stops

A session runs as a workflow in Temporal. If that workflow ends unexpectedly, the
history is intact, but new runs are refused with `sessionExecutionStopped`, and
`session read` shows an execution failure. Look at the reason, and restart the session:

```bash
lightspeed session restart SESSION_ID
```

A run that was in progress fails, so that no tool call happens twice. A run that
waited for an approval or a result keeps waiting, and queued runs start afterwards.
An installed agent must be able to load its conversation again.

If the failure is `missing`, Temporal doesn't know the workflow, for example after a move to
another namespace. Then just go on: the next message restarts the session in the same way. See
[Upgrades and recovery](../deployment/upgrades-and-recovery.md) for what a restart
cannot bring back.

## Close and retain a session

Closing is permanent. A closed session takes no more work and cannot be opened
again, but you can still read it.

```bash
lightspeed session close SESSION_ID
```

The command refuses while work is active or queued. `--force` cancels that work and
also closes a session whose workflow has stopped. Closing a session closes its
sub-agents too. It does not close environments or delete workspaces. If the daemon
of an installed agent cannot be reached, the agent's process can continue until its
[lease expires](../reference/environment-protocol.md#instance-lifetime).

A closed session stays until you delete it:

| Command | Effect |
| --- | --- |
| `session delete ID` | Deletes the session and its history permanently. |
| `session delete ID --soft-delete` | Hides the session and keeps its history. |
| `session delete ID --cascade` | Includes its sub-agents, which must be closed too. Required if it has any. |
| `session retention ID --delete-after 7d` | Hides the session and its sub-agents seven days after it closes. `--off` turns this off. |

`session start --delete-after 7d` sets the same rule at the start. `session close`
and `session delete` take `--metadata key=value` instead of an ID to handle many
sessions at once.

Nothing brings a hidden session back. To remove its history as well, call
`deployment/sessions/purge` with the `universe` and `sessionId`.
`deployment/sessions/deleted/list` shows the hidden sessions of a universe.

A [bot](bots-and-triggers.md) manages its own sessions. Reset them through the bot
instead of closing them.

## If a session behaves unexpectedly

| What you see | What to check |
| --- | --- |
| Your message waits while the agent works | It is queued. Use `/steer` for an instruction about the current task. |
| Steering has no visible effect | The agent reads it before its next model turn. An installed agent decides itself when it reads it. |
| Work starts again after you stopped it | Another run was queued. Stop it too. |
| A change to the configuration has no effect yet | It takes effect in the next run that starts. |
| A change to the configuration is refused | The message names the reason, such as another provider or a workspace that does not exist. |
| The agent does not have the tools or files of a profile | The session was started without the profile, or stays on an earlier revision. [Move it, or let it follow](profiles-and-instructions.md#change-it-later). |
| The agent forgot an early detail | The conversation was compacted. Repeat the fact, or name the file that contains it. |
| Every run fails with the same provider error | Something in the conversation is refused. [Repair the context](cli.md#repair-rejected-context). |
| A run fails because of too many context entries | Compact the session, or turn compaction on. |
| The first message after a long pause is slow | The session is compacted, or an installed agent loads its conversation. |
