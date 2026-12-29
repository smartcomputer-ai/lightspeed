# Tools and controller workflows

A tool call starts as a request from the model, but the model does not decide
which infrastructure should receive it. Lightspeed first resolves the call to
an admitted operation. That operation determines how arguments are interpreted,
which adapter can execute them, and how the result returns to the session.

A VFS file read can return immediately from an activity. A command on a machine can
outlast the call that started it, and a delegated task needs its own workflow. Bots
coordinate ongoing work around sessions. The agent loop records each request
and result; adapters and controllers manage the work outside it.

## Give an operation a stable identity

The tool registry gives each operation a logical identity, such as
`env.run_process`. The model sees names and argument formats chosen for its
provider. For example, `env.continue_process` appears as `BashOutput` and
`KillShell` in the Claude-style presentation normally used for Anthropic.

When the model calls a tool, the runtime maps the advertised name back to its
logical operation. Only tools advertised for that request can be called, and
each exposed name must be unique. Changing presentation therefore does not
grant a new operation. The native conversation still retains the original
name, arguments, and call ID so the provider sees a consistent continuation.

Built-in definitions live in runtime code. External declarations are loaded
from CAS, and MCP inventories are resolved from connected servers. The runtime
assembles the catalog for the turn's effective model, including run overrides.

There is no archive of every historical built-in implementation. Replay
reduces recorded results without rerunning adapters. An activity execution or
retry uses the deployed implementation with the original admitted settings,
turn model, and presentation variant. Release compatibility still matters at
that boundary.

## Execute effects and record progress

Suppose the release editor asks to read both `changes.md` and an existing
`release-notes.md`. The generation result records the two admitted calls. The
core can then request tool execution without knowing how the VFS loads a file.

The hosted workflow schedules one activity per call. Consecutive calls marked
`ParallelSafe` can run together, with a current window of up to eight in flight. An
`Exclusive` call runs alone in batch order. Reads and new commands can therefore
overlap, while an edit, or input for a running command, takes its own exclusive
position.

Each terminal call result is committed independently. If one read completes
and another is slow or retried, the first result is already durable; progress
does not require repeating the completed read. Losing a worker affects only the calls
it held, and those that can be repeated safely run again. That includes the start of a
command: its ID comes from the tool call, so the machine recognizes a command that it
has already started. When the batch has the results needed for continuation, the agent
can plan its next model turn.

This policy orders work within a batch. It is not a transaction over a shared
workspace or machine. Another session may still operate on the same resource,
so revision checks and the resource's own concurrency rules remain relevant.

`await` and workflow-backed calls are the exception. They run together in one batch
activity after the batch's other calls, because their waiting and invocation order
is shared. That activity can return a durable suspension rather than remain occupied
until all outside work finishes. The session workflow then owns the wait. So a batch
holding a `sleep` and an `agent_delegate` takes both paths, and it stays one logical
batch to the model.

Web and MCP tools make the execution boundary particularly visible. Hosted
web search and Anthropic web fetch run inside the model provider's turn;
other fetch paths use Lightspeed's guarded HTTP adapter. MCP calls can run
through Lightspeed or through a supporting model provider. A large inventory
can be discovered on demand instead of placing every definition in each
request. These choices belong to runtime presentation and transport, and
neither requires attaching an execution environment.
[Tools and MCP](../using-lightspeed/tools-and-mcp.md) explains the supported
combinations.

## Distinguish an approval from an outstanding result

An approval asks whether a particular operation may proceed. A promise records
a result that has not arrived yet. Both can park a run, but they represent
different facts and resume for different reasons.

The current approval system represents MCP tool-call approvals. An approval
records its subject, arguments reference, and runtime or provider continuation.
It belongs to the run and accepts a single decision. The run resumes once its
pending approval set has decisions; cancellation closes pending approvals.
This is not a universal human-approval layer around every built-in tool.

A gated call does not interrupt its siblings. The calls in flight beside it finish
and commit, and the run then parks once for every call waiting on a decision. Calls
later in the batch, including `agent_delegate` or anything in the batch activity, wait
for the decision.

A durable promise records an outstanding result in session state. It is
different from an in-memory future: its identity, ownership, scope, deadline,
and terminal outcome can survive replay. A parked batch records the promises
and continuations it needs, so another workflow execution can reconstruct the
wait after rollover.

An `await` timeout ends one waiting interval. It does not by itself cancel or
fail the underlying promise. The promise's own hard deadline has a different
job: it terminates that outstanding result through the normal resolution path.
Keeping those deadlines separate lets an agent check for progress without
necessarily abandoning the work.

## Bind workflow tools through trusted declarations

A workflow-backed tool connects an ordinary typed function to a workflow
relationship. The model supplies business arguments such as a task brief or
a list of documents. Its destination, delivery mode, and completion behavior come
from a trusted admitted declaration.

There are two destination lifecycles:

| Destination | How it receives work |
| --- | --- |
| Existing receiver | An admitted endpoint receives pushed invocations or pulls accepted invocations from the session log. |
| New execution for the invocation | A trusted CAS-backed recipe starts an execution with a stable derived identity. |

The completion behavior is another independent choice:

| Completion | What the calling agent receives |
| --- | --- |
| `accepted` | An acknowledgment that the invocation was accepted, without a result promise. |
| `joined` | The final tool reply after the batch waits on a runtime-owned promise. |
| `promises` | Model-visible keyed promise handles that can be awaited later. |

A custom workflow tool can return several keyed promises in a single call.
The [workflow-tool integration guide](../integrating-and-extending/workflow-tools.md)
explains the supported combinations and required deadlines.

Because the declaration fixes the destination, model arguments cannot redirect
a tool to another workflow or task queue. A change of the session's profile or
configuration cannot change an admitted binding either.

## Follow a joined call across workflows

For a pushed joined call, the session records the invocation and its argument
reference, emits the request to the bound receiver, and parks the batch. The
receiver does its work and returns a correlated reply. The session validates
the reply, records the promise's terminal result, and resumes the tool batch.

```mermaid
sequenceDiagram
  participant Model
  participant Session as Session workflow
  participant Log as Session log via activities
  participant Receiver as Bound receiver workflow
  Model->>Session: Advertised tool call and arguments
  Session->>Log: Commit invocation and completion promise
  Session->>Receiver: deliver_emission request
  Note over Session: Batch waits on recorded promise
  Receiver->>Receiver: Work through its own state and activities
  Receiver->>Session: deliver_emission correlated reply
  Session->>Log: Commit validated terminal resolution
  Session->>Model: Continue with the tool result
```

Requests, replies, and cancellation notices use the `deliver_emission`
envelope. Started executions also expose a recovery query, allowing the
session to recover a terminal result whose delivery was missed. Existing
receivers must arrange their own reliable reply delivery.

The reply must match the stored producer workflow identity and completion
correlation. An optional immutable reply schema is checked in an activity.
The session records one terminal outcome, so a late success cannot revive an
already cancelled promise.

This protocol keeps feature-specific transports out of the stable session
worker. Adding a workflow tool does not require teaching the harness a new
kind of external system. The [generated workflow contract](../../runtime/temporal-workflow/contract/workflow-contract.md)
defines the actual envelopes and signals.

There is a useful ownership rule for joined calls: the receiver must answer
from its own state and activities. If it requires another model turn from the
session waiting for its reply, both sides wait on each other. A deadline can
end that wait, but it cannot make the circular dependency productive.

## Put cancellation where the work is owned

Cancelling a promise tells its producer that the caller no longer needs the
corresponding result. For a bound receiver, this is a best-effort notice for
that completion key. It does not cancel the shared receiver workflow, which
may be serving other callers.

A started execution also receives per-key cancellation. Once all of its keyed
promises are terminal, the session requests cancellation of that particular
execution. The execution owns cleanup of its activities and external
resources. It can therefore cancel the work behind one promise without cancelling
its siblings merely because they were started by the same call.

Stable identities let the session recognize repeated deliveries. The producer
still needs to avoid repeating external effects and clean up its resources,
as described in
[The agent loop and durability](agent-loop-and-durability.md#make-retries-converge-at-explicit-boundaries).

## Give lifecycle ownership to a controller

A session can have one lifecycle controller. When present, the controller
receives run-terminal notifications and owns the surrounding session lifecycle. The
same session can have several tool receivers, because providing an operation
does not require owning the whole conversation. Merely admitting workflow-tool
bindings does not impose a lifecycle controller.

A terminal notification goes to a running controller, which may hear it more than
once. Force close sends it too. A controller that was not running does not hear it
later, and reconciles through `session/runs/read`.

### Bots own their sessions

A bot controller owns the continuing policy around an agent: its durable
inbox, event routing, coalescing, budgets, session creation and rotation, and
delivery lanes. It turns an admitted business event into work for a session
and receives the terminal outcome. Different target sessions can make progress
independently under that controller's policy.

For the release-watch bot, an incoming release event is first a bot event.
The controller decides how it should reach the release-editor session. The
session handles the model conversation; the controller remains responsible
for what should happen to later events and when that session should be rotated.
This is why a bot's lifetime is not just the duration of one active run.

A run may take as long as it needs, and the controller does not time it out. If the
target session's workflow stops or the session closes, the controller moves that
conversation to a next generation with no earlier context. An event whose run had not
started is retried there once. An event whose run was under way ends as `runFailed`.

## Reuse the same mechanism for delegation

Suppose the release editor asks a reviewer to check a claim. The runtime
checks the editor's delegation grant and available capacity, then starts a
run in a child session. The child can use a Lightspeed profile or an agent on
the parent's machine. Its delegation workflow returns the result through
the same tool protocol in either case. `agent_run` waits for that result.
`agent_delegate` returns the child session ID and a promise the editor can
await later.

The child starts with the configuration of its own profile and a brief from the parent. It can read
shared workspace files if both sessions have the attachments. If its profile allows work
on a machine but names none, it gets the machine and directory of the parent when the first
assignment is admitted, and keeps them. When the editor asks
the reviewer to check a fix, the runtime rechecks the grant and starts
another run in the same child conversation.

Each outstanding assignment takes a slot. An idle reviewer can stay open for
follow-ups without using one. Cancellation targets the assigned run, and the
parent can close the child when it no longer needs it. Closing the parent
closes its descendants.

An independent bot contacted through federation is a different relationship.
The sender puts an event into that bot's independently configured inbox and
routing policy. The receiver is not a child session and does not inherit the
sender's task lifetime. A requested reply receipt is a later event.
[Sub-agents and federation](../using-lightspeed/subagents-and-federation.md)
explains when to choose each relationship.

## Follow commands on a machine

A command that ends within the waiting time of its tool call is one tool call, and
nothing else is recorded. Only a command that is still running gets a promise, together
with the machine and the process it stands for. No workflow is started for it.

The session's own workflow watches these promises. It keeps one request open for each
machine, which returns as soon as one of the commands there ends. The session then
stores the result and settles the promise. The requests wait on a task queue of their
own, so they never take the place of a model or tool call. If a worker is lost, the
request is made again, because what to watch follows from the recorded promises.

A run owns its promises. If it has its answer while commands still run, the harness
records `runRunningCommandsRaised` and asks the model once whether they should go on.
When the run ends, promises that are not detached are cancelled, and the session tells
the machines to stop those commands. The harness writes down for the model what it
stopped, and which commands ended while the model did something else. These notes are
context entries with a `runtime` source, not messages of a person.

The command itself runs on a real machine. Its operating-system process cannot be
replayed, and restarting the daemon has different consequences from restarting
a session worker. [Commands](../environments/commands.md#know-what-survives-a-restart)
explains what survives each kind of failure.

A program can start such a process without a session. The API hands the request to the
machine and stores nothing about it: no workflow and no promise are involved, and only the
machine has the result.

Environment tools check access against the machine selected for the batch.
Switching machines keeps the same advertised tools, but a call can be refused
if the newly selected machine lacks the required access. VFS tools operate on
workspace files independently of that machine.
