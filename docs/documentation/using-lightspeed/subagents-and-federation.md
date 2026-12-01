# Sub-agents and federation

An agent can split a task into work for specialists, or send an event to
another bot with its own ongoing job. Lightspeed provides separate mechanisms
for those relationships because they have different ownership and lifetimes.

A **sub-agent** is a child session. The parent can give the same child another
assignment and build on the earlier conversation. Each assignment has its own
run and result. **Bot federation** sends a durable event to an independently
configured bot in the same universe. That bot owns its inbox, routing,
conversations, and future work.

| Need | Use |
| --- | --- |
| Review a draft and return findings to the current task | A sub-agent. |
| Run several independent checks and combine their results | Multiple sub-agents, with joined calls or promises. |
| Notify an ongoing release bot that a review is ready | A federation event. |
| Ask another bot to handle work on its own schedule and report later | Federation with a requested reply receipt. |

Enable sub-agents in the parent profile, and bot messaging in the sending
and receiving bots' settings. Use Operator or Owner access to configure
them. These settings determine the agent's tools;
[Agent and tool access](../access-and-security/agent-and-tool-access.md) explains
the runtime boundaries.

## Delegate a release review

First create the `release-reviewer` profile from
[Profiles and instructions](profiles-and-instructions.md#create-a-profile-for-a-job).
It should have a clear description and its own read-only attachment to the
`release-notes` workspace at `/workspace`.

Open the parent `release-editor` profile and enable **Sub-agents**. In
**Lightspeed profiles**, select `release-reviewer`. Under **Customize limits**,
set small limits for this task, for example **Max depth** `1`, **Max concurrent**
`2`, and **Run timeout (ms)** `300000`. Save and start a new session from the
parent profile, or apply it to an existing idle session.

Ask the parent:

```text
Ask the release-reviewer sub-agent to compare /workspace/release-notes.md
with /workspace/changes.md. Give it both paths and ask for unsupported claims,
missing changes, and uncertainties. Wait for its result. Check its findings
against the files, then report the changes you recommend. Do not edit yet.
```

The child receives the supplied brief and its own profile. It does not receive
the parent's conversation or inherit its tool grants. Include the facts,
paths, and expected result the child needs in the brief. In this example,
both profiles attach the same workspace, so both agents can read
the files without copying them into the child conversation.

Inspect the parent's tool activity and follow the **Sub-agents** link to the
child transcript. The reviewer's run shows its reads and its findings. To
find the reviewer again in the session list, open **Filter sessions → Include**
and select **Sub-agent sessions**. Include **Closed sessions** to see children
whose sessions have since closed.

## Understand the child boundary

A child started from a Lightspeed profile runs with that profile's full
grants. Allowing a profile that can write to a database delegates that
authority even if the parent cannot call the database tool directly.

To delegate to an [environment agent](sessions-and-runs.md#run-an-installed-agent-on-an-environment)
such as Codex or Claude, attach its environment to the parent with **Exec**
or **Jobs** access, enable **Sub-agents**, and turn on **Allow agents from
attached environments**. The switch defaults off. You can leave **Lightspeed
profiles** empty. The parent discovers the agents advertised by each eligible
attachment, including machines other than its active environment. An agent
runs with the credentials configured for it on that environment.

Attach the same live workspace to both Lightspeed profiles to share files.
Give a reviewer **Read only** access, or use a snapshot when it must review
a fixed version while another agent continues editing.

The child can use its own attached machine or share its parent's. The child
profile's **Inherit parent environment**
attachment resolves to the parent's active machine when the child is created,
with the child attachment's chosen access. If the parent has no active
machine, that attachment is omitted. Sharing a machine shares its filesystem
and process credentials. See [Environments](../environments/overview.md).

A sub-agent created by a bot starts with its own conversation and a brief.
The bot keeps its history, inbox, and controller tools.

## Join a result or use a promise

The parent uses `agent_run` when it needs a result before moving on. Several
calls in the same model turn can run concurrently and return together. When
work can proceed in the background, `agent_delegate` immediately returns the
child session ID and a promise the parent can await later.

Both tools accept the same arguments. To start the Lightspeed reviewer,
the parent supplies the profile ID and the brief.

```json
{
  "agent": "release-reviewer",
  "input": "Compare /workspace/release-notes.md with /workspace/changes.md. Report unsupported claims, omitted changes, and uncertainty. Do not edit files.",
  "label": "Review Acorn release notes"
}
```

For an environment reviewer, replace `agent` with an `environment_agent`
object containing the catalog's `environment_id` and `agent_id`.

An environment operator can advertise `codex-fast` for quick checks and
`codex-review` for deeper reviews on the same `devbox` environment. Each ID
can launch the same installed agent with its own model and reasoning defaults.
See [Configured servers](../reference/environment-protocol.md#configured-servers).

For a deeper review, the parent passes this brief to `agent_run` or
`agent_delegate`.

```json
{
  "environment_agent": {
    "environment_id": "devbox",
    "agent_id": "codex-review"
  },
  "input": "Compare release-notes.md with changes.md in your working directory. Report unsupported claims and omissions.",
  "label": "Review Acorn release notes"
}
```

A new child uses the selected agent's defaults. Operators and Owners can
change the options the agent exposes while the child is idle. Those changes
apply to later assignments. See [External agent settings](sessions-and-runs.md#choose-external-agent-settings).

For an asynchronous review, the parent passes the returned promise ID to `await`.

```json
{
  "promises": ["promise_1"],
  "mode": "all",
  "timeout_ms": 300000
}
```

Use the actual returned ID. `mode: "any"` resumes when any listed promise is
ready. An await timeout leaves the assignment running. To stop the assignment,
the parent passes its promise to `cancel`. The child stays available for a
later brief.

Pending delegated work normally belongs to the parent run and is canceled when
that run ends. `detach` allows an assignment to continue across parent runs.
Closing the parent session closes its children.

The result includes the child session ID, the assignment's status, and its
output or error. Check the status before treating the output as a completed
review. Images and documents referenced in the answer can also pass back to
the parent.

To ask the same reviewer to check a fix, pass its `session_id` as
`child_session_id` to either tool. The parent can find the ID in the original
result or its sub-agent catalog on a later run.

```json
{
  "child_session_id": "agent_…",
  "input": "I fixed the release date you flagged. Check that paragraph again."
}
```

An environment child can take a follow-up while the parent still has **Exec**
or **Jobs** access to its environment and **Allow agents from attached
environments** is on. The same
[conversation rules](sessions-and-runs.md#keep-the-agents-conversation) apply
between assignments as in any external session.

When the parent no longer needs the reviewer, it passes the same
`child_session_id` to `agent_close`. The tool closes a direct child and its
descendants. Await or cancel the child's outstanding assignments before
closing it. The transcript stays readable.

A Lightspeed session can call `agent_list` to find related sessions and see
which are working. For example, the reviewer can use `agent_message` with
`to` set to `parent` to flag a problem before its review is finished. It can
also address a sibling or a direct child by session ID.

Sending a note leaves the recipient's current work in place. A Lightspeed
session sees it at the next model step, so a parent waiting in `agent_run`
sees it after the assignment finishes. An external session queues the note
for its next explicitly started prompt.

## Return file attachments

A child can deliver a file even when its parent cannot access the child's
workspace. Ask it to save the deliverable, call `vfs_reference`, and cite the
returned `file:` link in its successful final answer. Both joined `agent_run`
results and awaited `agent_delegate` results carry descriptors for the known attachments
referenced in that answer. Intermediate files that are not cited stay with
the child. A parent handing the result to its own parent follows the same rule.

The descriptor identifies immutable bytes. A later workspace edit or deletion
does not retarget the attachment, and the receiving session retains the
referenced content. A digest written only in prose does not establish an
attachment or keep its bytes alive. Access to downloads still follows the
universe's blob permissions.

Image and PDF media use the existing `media:` links and native-media admission
rules. File references preserve a downloadable attachment without loading it
as model input. Either `[label](file:HANDLE)` or image Markdown for a returned
image handle can select an attachment for handoff. See
[Workspaces and skills](workspaces-and-skills.md#share-an-immutable-file-in-an-answer)
for creating references and capturing outputs from a machine.

## Bound the delegation tree

The defaults allow a depth of `2` and up to `8` outstanding assignments
across the delegation tree. **Max concurrent** counts queued follow-ups as
well as active runs. An idle child uses no slot, and a finished assignment
frees one. At the limit, the parent must wait for a slot to submit more work.

Set **Run timeout (ms)** when a child should finish within a fixed time. It
has no time limit by default. Further delegation can narrow the inherited
limits, so a child uses the shortest timeout set anywhere above it.

The child records its profile revision, parent, and root, so its execution can
be inspected against the setup it received. Changing the saved profile does
not rewrite a child already running.

## Connect two independent bots

Suppose `release-watch` should ask a separate review bot for help. Create a
bot with ID `release-reviewer` using the shared profile of the same name,
following [Bots and triggers](bots-and-triggers.md). The bot and profile are
different records even when their IDs match. Give the bot a brief describing
how to review incoming requests and resolve their events with findings.

Open `release-watch` and choose **Settings → Other bots**. Enable **Can
message other bots** and save. Review **Accepts messages from** at the same
time; enabling sending can also open an otherwise disabled inbox.

On the receiving `release-reviewer` bot, set **Accepts messages from → Only
these bots**, select `release-watch`, and save. **Nobody** disables acceptance;
**Any bot here** accepts senders in this universe. The recipient owns its
inbox's **Routing & batching…** settings. Keep queue delivery for a review
that needs its own completed run.

Give each bot a useful description. The sender's directory lists enabled bots
in the same universe whose inboxes accept it. Sending permission takes effect
at the sender's next idle boundary; receiving policy applies to the next
event.

Send a test event to `release-watch` asking it to request a review from
`release-reviewer` and request a reply. Its `bot_emit` tool can submit:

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

The receiving profile must independently have access to those paths. Event
data supplies references and facts; it does not mount the sender's files or
grant its capabilities.

## Follow admission and replies

`bot_emit` returns the destination bot and admitted event sequence number.
That means the recipient accepted the event, not that the review finished.
Inspect the recipient's Activity and the conversation that handled the event
to follow its work.

With `reply: true`, the controller can later send a `bot.reply` receipt to the
original logical sender conversation. The receipt is correlated by bot and
event sequence. The recipient should resolve the event with a useful outcome
and summary; the sender handles that later receipt as another event. There
is no cross-bot promise to await like a sub-agent result. When the sender's
current event depends on that reply, it can resolve the event as `deferred`
and handle `bot.reply` in a later run. Deferral itself does not schedule a retry.

Receipts follow the recipient's delivery semantics. Append or steer delivery
can acknowledge that disposition rather than a completed answer. Receipts
can also be skipped when the requester is disabled or closed, or the hop
limit is reached. Design the bot's brief to handle missing or deferred replies
without claiming the requested work completed.

Federation is confined to one universe. Rate limits and an eight-hop ceiling
bound chains between bots. A send can be refused because the target is
unavailable, has no accepting inbox, filters the event, or reaches a rate or
loop limit. Messaging permission does not let one bot create or configure
its neighbors.

## If delegated work is missing

| Symptom | What to check |
| --- | --- |
| The parent cannot find a specialist | Add the named profile to **Sub-agents → Lightspeed profiles** and give it a useful description. |
| The child cannot read the parent's files | Link the workspace in the child profile; the brief alone grants no access. |
| A delegation is refused | Check that the parent still has the delegate grant, then check depth and outstanding assignments across the tree. |
| An assignment is canceled when the parent run ends | Await the promise before finishing the parent run, or detach it to continue across runs. |
| `agent_close` is refused | Await or cancel the child's outstanding assignments first. |
| A follow-up to an environment child fails because its conversation was lost | Its agent could not restore the conversation. Delegate to a new child and close the old one. |
| A bot is absent from the federation directory | Check sending permission, target state, and the recipient's enabled inbox allowlist. |
| A send succeeded but there is no answer | Admission and completion are separate. Inspect receiver delivery, outcome, pause/budget state, and requested-reply limits. |
