# Sessions and runs

A session holds an agent's conversation and setup. A run is one attempt to
carry out a task in that session: it can contain several model turns and tool
calls before the agent finishes, fails, or is canceled. Sending another task
starts another run with the conversation that came before it.

This distinction gives you two kinds of control. You can ask for more work
after the current task, or change what the agent is doing now. The session
retains both the work and its history when you leave the page.

Use Contributor, Operator or Owner access in the universe for the web
procedures below. To control an existing private session, you must be its
creator or an Owner; shared sessions can be controlled by Contributors and
above. A session's creator with Contributor access can switch its model and
reasoning effort; changing the rest of its setup requires an Operator or Owner.
If you haven't completed a task yet, start with
[Build your first agent](../getting-started/first-agent.md).

## Start and continue a session

Open **Sessions → New session** and start typing. The first time you press
**Enter** or choose **Send message**, Lightspeed creates the session and
starts a run. You can leave an unsent draft and return to **New session**
in the same browser. Each universe keeps one such draft per user.

The profile picker below the message box starts with your personal default,
then the universe default if you haven't chosen one. Choose another profile
or **No profile** for this session. To use that choice next time, select
**Make this my default**.

Operators and Owners can open **Session settings** in the upper right,
adjust the setup, and choose **Apply setup**. This changes only the draft.
Once the session starts, later edits to the profile leave the session's
setup unchanged.

To include a file, drop it in the session pane, paste it, or choose
**Attach files**. Uploads start immediately. If you send while a file is
uploading, the composer waits for it to finish. Only completed uploads
stay with the draft when you leave. If an upload fails, retry it or remove
the file before sending. The browser saves a reference to the uploaded file.
If you return after the [storage grace period](../deployment/operations.md#manage-retention-and-blob-collection)
(seven days by default), you may need to attach the file again.

For example, choose the **Release editor** profile from the first-agent
walkthrough and send this task.

```text
Read /workspace/changes.md and /workspace/release-notes.md.
Check every release-note claim against the change list.
Report any mismatch, but leave the files unchanged.
```

When the answer arrives, send a follow-up in the same session. The agent can
use the earlier conversation and its linked files. Starting a new session
from the same profile gives you a fresh conversation; workspace attachments may
still point to the same shared files.

## Run an installed agent on an environment

An external session runs an agent already installed in an execution
environment. The environment operator sets up the agent's credentials and
configures the environment daemon to advertise it. Lightspeed supports
agents that connect through the Agent Client Protocol (ACP). See
[Configured servers](../reference/environment-protocol.md#configured-servers).

An Owner can enable **External sessions** for the web session creator under
**Settings → General → Features**. The switch defaults off. Existing external
sessions remain available in the session list regardless of this setting.

With the feature enabled, an Operator or Owner can open **Sessions → New
session** and turn on **External agent** below the message box. Choose an
environment and an agent. Selecting a sleeping environment can wake it to
look up its agents.

![New session composer with External agent on and the CI runner environment and Echo agent selected.](../images/external-session.png)

*The demo shows the environment and agent pickers below the message box.*

To set a working directory, open **Session settings**, enter an absolute
path on that environment and choose **Apply setup**. Send a text message
to start the session. External agents cannot receive file attachments.
Send follow-ups and answer permission requests in the session transcript.

From the CLI, list the agents on your environment and use one of the
returned IDs to start a chat.

```bash
lightspeed env agents devbox
lightspeed chat --env devbox --agent codex
```

Use `lightspeed session start --env devbox --agent codex` to create a session
for later, then open it with `lightspeed chat --session <session-id>`. Both
launch commands take `--cwd` with an absolute path on the environment. For
programmatic access, see
[Start and configure an environment agent](../integrating-and-extending/api-and-typescript.md#start-and-configure-an-environment-agent).

### Keep the agent's conversation

Lightspeed keeps the transcript you can read. The agent keeps the conversation
it needs to answer follow-ups, and only some agents can load it into a fresh
process.

- If the agent can load the conversation, Lightspeed stops its process after
  about a minute of idle time. The next run can take longer to start while the
  agent loads the conversation again.
- Otherwise, Lightspeed keeps the agent running for up to 15 minutes while
  idle. Stopping the process ends the conversation. Restarting its environment
  or daemon can also end it.

If the agent loses the conversation or fails to load it, queued work fails and
the session refuses new runs with `conversationLost`. You can still read or
close it. Start a new session and carry over any context the agent needs.

### Choose external agent settings

Open **Session settings**, or select the agent's name in the session header.
The **Agent** section names the agent, its environment, and its working
directory. These are chosen when the session is created and cannot be changed
afterward.

**Saved overrides** lists the settings this session pins, by the agent's own
setting IDs. Any setting not listed follows the agent's own configuration.

While the session is idle, an Operator or Owner can choose **Configure agent**
to load the agent's current settings. The live controls replace the saved
list. Each change is saved immediately and applies to later runs. Choose
**Remove override** to let the agent manage that setting again.

The composer's model picker shows the model and reasoning choices the agent
offers. A selection applies to later runs in the same session. Opening the
picker or choosing **Configure agent** can start the agent and load its
conversation.

If the agent only applies part of a change, return to **Configure agent** to
see what took effect. Reapply the saved overrides or remove them to keep the
agent's current settings before starting another run.

Under **Session data**, an Operator or Owner can edit **Session metadata**, and
an Owner can set **Automatic deletion**, the same as in a Lightspeed session.
Choose **Save session data** to store both. Saving them does not contact the
agent.

## Share a session with the universe

New standalone sessions are private: through the Platform, only their creator
and Owners can read them. To share a review with the team, open
**Session actions**, choose **Share with universe…**, and confirm with **Share**. This
also shares its sub-agents. The creator or an Owner can make it private again
with **Make private…** in the same menu.

Everyone with universe access can then read the conversation, and Contributors and above can
continue runs, steer, cancel work, or decide tool approvals. Sharing requires
the creator with at least the Contributor role, or an Owner. Bot conversations
are always shared; delegated sessions follow their root's visibility.

Files written into an attached shared workspace remain visible through that
workspace even while the conversation is private. Platform API keys inherit
their principal's session visibility and may narrow it further through their
restrictions. Direct runtime infrastructure tokens have full deployment
authority and belong only to trusted components.
See [Private and shared work](../access-and-security/private-and-shared-work.md)
for the access model.

## Queue, steer, or stop work

Only one run is active in a session at a time. The composer changes its
behavior while that run is working:

| Action | Effect |
| --- | --- |
| Send while idle | Starts a run. |
| Send while a run is active | Queues a separate run after the current work. Queued runs execute in order. |
| **Cmd+Enter** on macOS, **Ctrl+Enter** elsewhere | Steers the active run if the agent supports steering. |
| **Shift+Enter** | Adds a newline in the composer. |
| **Stop run** | Requests cancellation of the active run. |
| Cancel an item in the queued-runs bar | Removes that queued task without stopping the active one. |

Suppose the release editor is checking a long document. Queue
“After this, write a short summary” when that is a second task. Steer with
“Focus the current review on compatibility claims” when you want to change
the review already in progress.

In a Lightspeed session, the agent reads steering at its next model turn.
An in-progress tool call or model response continues. A run waiting for a
promise reads the instruction after it resumes.

An external agent that supports steering can receive the instruction during
its current prompt. If the agent only accepts new prompts, press Enter to
queue the instruction as a follow-up.

Cancellation stops further work and requests cancellation of active model and
tool activities. It does not undo effects that have already happened, such as
a saved file or a message sent by a tool. Wait for the run to reach its
canceled state before treating it as stopped. Other queued runs remain queued
and can start afterward, so cancel them separately if you want the session to
remain idle.

For environment commands, cancellation terminates a command that has not yet
returned a handle. One that already yielded keeps running until it is stopped or the
environment closes. Inspect and stop that process explicitly as described in
[Processes and jobs](../environments/processes-and-jobs.md#collect-output-and-stop-a-process).

Some tools pause for approval. Review their arguments and choose **Approve**
or **Reject** for each pending call. The run continues once every pending
decision has been made. Calls already running beside a gated call finish first, and
calls later in that batch wait for the decision. See
[Tools and MCP](tools-and-mcp.md) for configuring that policy.

## When a run fails

A failed run reports a failure kind and an explanation. You can usually
send the next task in the same session. If an external agent loses the
conversation, start a new session.

| Kind | What happened |
| --- | --- |
| `contextFailure` | The context would not fit and could not be compacted, or the session is at its [entry limit](#manage-long-conversations). |
| `modelFailure` | The provider failed, or its response could not be read, after the retries a transient failure gets. |
| `requestRejected` | The provider or Lightspeed refused the request, for example a parameter this model does not accept or an image sent to a text-only model. |
| `outputTruncated` | The answer was cut off by the provider's output limit. |
| `contentFiltered` | The provider refused the response. |
| `limitExceeded` | The run needed another turn past **Max turns**. |
| `internal` | Check the error message. For an external agent, it can report that the agent refused a prompt or a saved setting. |
| `agentInterrupted` | An external agent's prompt was interrupted. Check the transcript before retrying, since the agent may already have acted. |
| `conversationLost` | An external agent can no longer load its conversation. See [Keep the agent's conversation](#keep-the-agents-conversation). |

When a request is rejected before the model has answered your message, the message is
not added to the conversation. It stays in the transcript marked **Not delivered**, and
the next run starts without it. In an open session where you can send messages, choose **Edit
and resend** below it to put its text and attachments back in the composer, change what
was refused, and send it again. The action is unavailable while the composer holds a
draft, and a steering message is marked without it. A message the model has already
answered stays in the context, and every other failure kind, such as a provider outage
or a filtered response, leaves the run's input in place.

On a model Lightspeed knows accepts text only, images and documents from earlier
messages and from tools reach the model as a short note, so the session keeps working.
Switching to a model that reads them sends them again. An attachment in the message you
send is refused with an error saying the model accepts text only, and the message is not
added.

Content still in the context can keep failing every run, for example a tool result the
provider refuses, or an earlier image after you switch to a model that Lightspeed does
not know is text-only. When the latest run has failed and nothing is running or queued,
a Contributor or above can see **Repair** below it in the session chat. It lists
the entries the error names first. For each one, choose **Redact** to replace it with
the standard placeholder, **Replace with text** to write what the model sees instead,
or **Keep**. The transcript still shows the original; only the active context changes.
Send your next message once the repair is done; the card then goes away. The CLI does
the same with [context repair](cli.md#repair-rejected-context).

**Max turns** under the model setup's run controls limits the turns a run may start. It
is unset by default, so a run can take as long as it needs. A set limit counts every
turn, including recovery turns and turns delivering steering.

## If a session's workflow stops

A banner saying the session's workflow has stopped means its history is intact but
new messages fail until the workflow restarts. In a Lightspeed session, an
Operator or Owner can choose **Restart**. A run that was in progress fails
so it doesn't repeat work it may already have done. A run waiting on an
approval or a result keeps waiting, and queued runs start afterwards. See
[Restart a stopped session](../deployment/upgrades-and-recovery.md#restart-a-stopped-session)
for what a restart cannot recover.

To restart a stopped external session, use
`lightspeed session restart "<session-id>"` or `session/restart`. The active
run fails and any pending permissions expire. Queued runs can resume if the
agent [can load its conversation](#keep-the-agents-conversation).

## Inspect what happened

The transcript shows messages and tool activity. Each tool row names the
operation, its target, and how long it took. Open a row to inspect its
**Arguments**, **Result**, **Error**, and any reported **Effects**. For example,
after the agent says it saved a file, inspect the write result and open the
file to verify the change.

Images and documents appear as thumbnails and document links beside the
message or tool result that supplied them. Click one to open it at full size.
The agent can also reference those items inline in its answer.

The transcript can show a reply or reasoning as the agent writes it, and
tool output as it arrives from an external agent. The finished entry
replaces this preview.

When a run finishes, its thinking, tool calls, and interim notes fold behind
one strip that names the outcome and number of tool calls; the final reply
stays visible below it. Click the strip to open the run, or turn off
**Collapse completed runs** in the session title menu to keep runs open.
Events delivered to a bot appear as bands headed by their sender and kind.

![Expanded tool activity showing a completed search command, Arguments and Result tabs, and the matching file and line in its result.](../images/session-tool-result.png)

*Demo mode: an expanded tool call in “Fix flaky scheduler test.” The result
shows what the command found; **Arguments** shows the submitted request.*

Click a finished run's context and usage figures for a breakdown, or hide them
with **Show run statistics** in the session title menu. Context describes the
last model request; cumulative tokens describe the whole run. A missing
measurement means it was unavailable.

Long conversations load a recent window first. Scroll upward to load older
history. Context compaction can reduce what the model carries into future
calls while leaving the retained transcript available to inspect. It does
not mean that the agent will reproduce every earlier detail from memory; keep
important source material in files it can read again.

## Manage long conversations

New sessions use automatic standalone compaction by default. It reduces older
conversation at safe boundaries between model turns while a run is active, and at
the start of a new run. An idle session stays as it is, so your next message can wait
behind a compaction. When input capacity is known, the default trigger is 80% of that
capacity; otherwise Lightspeed can recover when the provider reports a full context
window. Recovery resumes the same run with completed tool results retained.
It can still fail when the protected input is too large or its bounded
attempts cannot make enough room. The failure then names the largest entry, so you
can [replace it](cli.md#repair-rejected-context) or start a new session. After a
failed attempt, automatic compaction waits for the context to grow by about 10%
before trying again.

Compaction also runs at 1,500 active context entries, whatever the token count, on any
enabled setting. At 2,000 entries a run makes one more attempt and fails if the count
stays over, because a session much larger than that can no longer load. A session with
compaction **Disabled** fails each run at that point. Enable compaction or request one
to continue.

A message that could never fit is refused when you send it, if the limit is known,
rather than failing every run after it.

As an Operator or Owner, open **Customize run controls → Context compaction**
in the profile or idle session's model setup. **Engine default** and **Engine managed standalone**
enable standalone compaction; **Provider triggered** uses supported OpenAI
Responses or Anthropic Messages generation compaction. **Disabled** turns off
automatic compaction and recovery. **Input limit tokens** overrides usable
input capacity; leave it blank to use reported capacity or error-driven recovery.
Session settings show the effective mode, threshold, queued or pending state,
and recovery attempts.

An API caller can request one `session/context/compact` operation in any mode;
active work queues it until a safe boundary.

Compaction can summarize away details, so keep important source material in
workspaces. It preserves retained history and original blobs. The
[context guide](../how-it-works/context-and-storage.md#compact-the-active-conversation)
explains provider behavior and protected input. For a specific rejected entry,
use [context repair](cli.md#repair-rejected-context) instead.

## Dictate a message

With a [speech-to-text default](models-and-credentials.md#configure-speech-to-text)
configured, choose the composer's microphone (**Dictate message**) and allow
microphone access. Choose **Stop recording** to transcribe and insert the text
into your draft. Review or edit it, then send normally. Recording stops
automatically after ten minutes; dictation audio is limited to 25 MiB.

You can keep editing while transcription runs. Recording or stopping alone
does not start a run. If you choose **Send** or press **Enter** while recording
or transcribing, the composer waits for the transcript and then submits the
message. During an active run, that action queues the next run; choosing
steering instead sends it to the active run when ready.

**Cancel dictation** or **Esc** discards the recording or pending transcription
and clears any send waiting for it. Failures preserve your existing draft;
use **Retry transcription** when available. The microphone control explains
unavailable recording or model configuration. Browsers require microphone
permission and a secure origin, such as HTTPS or localhost.

## Find and change a session

Open **Filter sessions** in the session list. Under **Include**, select
**Closed sessions**, **Sub-agent sessions**, or **Managed sessions** to show
those conversations. **Metadata filters** accept `key=value` pairs, and
**Metadata keys to show** adds useful values to the list.

An unnamed session appears as **New session** until it receives a name.
A Lightspeed agent can name its session as it works. To pick a name yourself, open
**Session actions** and choose **Rename…**. Leave the field empty to clear
the name. Contributors and Operators can rename their own and shared
sessions, and Owners can rename any session.

Metadata is a descriptive map, for example `project=acorn` and
`purpose=release-review`. It does not grant access or instruct the model.
In a Lightspeed session, open **Session settings** to inspect metadata, custom
instructions, model configuration, and attached resources. Viewers and
Contributors can expand sections in the read-only form. An external session
shows its agent, saved overrides, and metadata instead; see
[Choose external agent settings](#choose-external-agent-settings).

Operators and Owners can edit the setup and choose **Apply setup**. Changes to
the agent's working setup require an open session with no active or queued
runs. The composer's per-message model and reasoning choices, including saving
a model choice as the session default, are available to the session's creator
with Contributor access, and to Operators and Owners. They pick from models on
the session's existing route.

A Lightspeed session keeps its provider and API kind for its entire lifetime,
including before its first run. You can switch to any model within
that route, such as between OpenAI models, and switch back later. Changing
provider or API kind requires a new session because conversation context may
contain provider-native opaque data. If a provider refuses a particular switch, the
run fails with its message and the session stays open, so you can switch back. An
aggregator such as OpenRouter counts as one configured provider; the underlying
vendor name alone does not determine compatibility.

Existing ordinary sessions keep the setup they received at creation. Editing
their source profile does not update them automatically. See
[Profiles and instructions](profiles-and-instructions.md) for explicit profile
application and the different behavior of bot conversations.

To start a fresh conversation with the same setup, create another session
from the same profile.

## Continue from the CLI

For saved connections, `connect dev`, terminal-only provider setup and universe
switching, see [Use Lightspeed from the terminal](cli.md).

The CLI can open the same session as the web app. On Linux x86_64,
[download the prebuilt CLI](../deployment/self-hosting.md#download-standalone-binaries)
from the release matching your server. You can also build it from the repository:

```bash
cargo build --locked -p cli
```

The examples use `lightspeed` on your executable path. Use `./lightspeed`
for a release binary in the current directory, or `target/debug/lightspeed`
for the source build above.

For a Platform installation, sign in with the CLI and select the universe
that contains the session. The chat client sends its own run settings, so
use Operator or Owner access to a session you can control.

```bash
lightspeed connect login --url https://lightspeed.example --name work
lightspeed universe use my-universe
lightspeed chat --session "<session-id>"
```

Copy **Session ID** from **Session actions** in the web app. For a local
checkout, you can also import the development launcher's direct connection.

```bash
lightspeed connect dev
lightspeed chat --session "<session-id>"
```

For other CLI connections and credential options, see
[Use Lightspeed from the terminal](cli.md).

For a Lightspeed session, `lightspeed chat` uses the profile model or
universe default for a new session and the stored model for an existing one.
To choose a route for a new session, supply `--provider`, `--api-kind`, and
`--model` together. When reopening a Lightspeed session, those flags can select
another model within the session's existing provider and API kind.

In a Lightspeed session, `/model` selects a model for later runs and
`/provider` shows the available providers. Switching sessions with `/sessions`
discards the previous session's model override. `/refresh` retries failed
transcript reads. Incomplete transcripts are reported as errors, including
in one-shot and JSON output.

Inside the terminal interface, `/help` lists commands. Use `/steer` when the
agent supports steering. `/approve` or `/reject` decides a pending
approval by ID. `/interrupt` cancels the newest queued run first, or the active
run when no queued run exists. `/quit` exits the interface and leaves the
session available to reopen.

At startup, the TUI header shows the full session ID, universe and connection mode,
then the runtime endpoint and useful slash commands. Model and effort remain
in the footer; `lightspeed --version` shows the build version.
The TUI shows live tool activity as calls run and finish, including individual
running, done, failed and cancelled states. An animated thinking/working
indicator stays below the latest tool activity, just above the composer.
Live and completed tools use the same compact layout; `--show-tool-details`
adds arguments and results. Execution-group numbers are not displayed. Session refreshes preserve
observed tool activity while the model continues; completed run details provide
the final transcript. Following a run also leaves chat commands available, and
opening an already-active session resumes live updates.

Run statistics (timing, token/cache usage, call counts and context details)
are hidden by default. Start with `lightspeed chat --show-stats` to show
them, or use `/stats` inside chat to toggle them. `/stats on` and
`/stats off` set visibility explicitly, including statistics already in the
transcript. This preference lasts for the current chat process. The flag also
applies to one-shot text output; JSON output retains all run data.

Applications can use `session/runs/start`, `session/runs/read`,
`session/runs/steer`, and `session/runs/cancel` from the
[API reference](../../../crates/api/contract/api-reference.md). Starting a run
acknowledges admission; follow its state and events to obtain the final result.
Use a stable `submissionId` when retrying the same submission. A call that answers
`operationPending` was held, usually behind a compaction, and can still land, so retry
it with the same ID rather than a new one.

## Close and retain a session

Leaving a browser tab or quitting the CLI has no effect on session lifecycle.
**Close session** is a separate, permanent action: a closed session cannot
accept more work or be reopened. Its retained history is still inspectable.
**Force close session** also cancels outstanding work, including queued runs,
and works even when the session's workflow has stopped. When you close an
external session, Lightspeed asks the daemon to stop the agent. If the daemon
is unreachable, the process can run until its
[lease expires](../reference/environment-protocol.md#instance-lifetime).

If setup fails after you send the first message in the web app, the draft
stays available. Retry the unchanged draft to continue the same attempt.
If the session already opened but sending the message failed, retry from
that session's message box. You may see a session in the list even if
setup failed. You can close it if you no longer need it.

Deleting a closed session in Platform **soft-deletes** it: it disappears from
ordinary session views for everyone, including Owners, while its history remains stored.
**Also delete delegated children** includes its retention descendants, which must
also be closed. Without that option, the session must have no retention descendants.
Closing and deletion have different [role requirements](../access-and-security/private-and-shared-work.md#what-each-person-may-do).

Owners can set **Delete after close (days)** to automatically soft-delete a
closed session tree; a blank value keeps it until manual deletion. The root
owns this policy for its retention tree, and deletion waits until all descendants
are closed. This policy never permanently removes stored history. Bot conversations
are kept until deleted, whatever their profile sets.

Within Platform, only Platform admins can permanently delete retained session
history. In the delete dialog, select **Also permanently delete retained history** to soft-delete
and then purge. For already deleted sessions, open the universe's **Settings →
General → Deleted sessions**, select sessions and choose **Purge selected…**, or use
**Purge all…**, then confirm removal of their deleted history trees. There is
no automatic purge or restore action.
Permanent deletion through Platform is recorded in the
[audit log](../access-and-security/overview.md#what-is-recorded-today).

On a direct runtime connection, `session/delete` and
`lightspeed session delete` permanently delete by default. To retain hidden
history, use `softDelete: true` in the API or `--soft-delete` in the CLI.
Platform requests soft deletion for both API and CLI calls and uses its
separate purge action for permanent deletion. Both modes require closed sessions
and use `cascade` for retention descendants. Automatic retention soft-deletes
closed sessions.

Bot conversations have a lifecycle controller. Their session
inspector identifies what manages them; use that controller's reset or close
actions. If you enable direct input in a managed-session inspector, you bypass
the controller's normal event admission, routing, and delivery policies. Use
the [bot conversation](bots-and-triggers.md) or connected chat for normal work.

## If a session behaves unexpectedly

| Symptom | What to check |
| --- | --- |
| A message is waiting while the agent works | It may be a queued run. If the agent supports steering, use it for an instruction intended for the current task. |
| Steering has no immediate visible effect | A Lightspeed session reads steering on its next model turn. An external agent decides when it reads steering during its prompt. |
| Work starts again after stopping | Check for other queued runs. Stopping one run leaves those tasks in place. |
| Setup changes are refused | Confirm you have an Operator or Owner role. Wait for active work to finish and drain or cancel queued runs. Reload settings if another editor changed them. |
| A finished child or closed conversation is missing | Under **Filter sessions → Include**, select **Closed sessions** and **Sub-agent sessions**, or follow the child link from the parent transcript. |
| The agent lost a detail from much earlier | Inspect the retained history and restate the needed fact or point it to the source file. The current model context can be smaller than the transcript. |
| A banner says the workflow has stopped | [Restart the session](#if-a-sessions-workflow-stops) if you want to continue it. |
| Every run fails with the same provider error after you sent an attachment | The failed input is still in context. Use **Repair** below the failed run, see [When a run fails](#when-a-run-fails). |
| A run fails with a message about too many context entries | Enable compaction or request one. The session is at its [entry limit](#manage-long-conversations). |
| Your first message after a long idle takes a while to start | The session may be compacting before the run. An external agent may be loading its conversation in a fresh process. |
| An external session refuses new runs with `conversationLost` | [Start a fresh conversation](#keep-the-agents-conversation) and carry over any context the agent needs. |
