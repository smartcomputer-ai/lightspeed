# Tools and controller workflows

A tool call starts as a request from the model, but the model does not decide
which infrastructure should receive it. Lightspeed first resolves the call to
an admitted operation. That operation determines how arguments are interpreted,
which adapter can execute them, and how the result returns to the session.

A VFS file read can return immediately from an activity. A long-running job
or delegated task needs its own workflow. Bots coordinate ongoing work around sessions. The agent loop records each request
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
`Exclusive` call runs alone in batch order. Reads can therefore overlap, while an
edit or process operation takes its own exclusive position.

Each terminal call result is committed independently. If one read completes
and another is slow or retried, the first result is already durable; progress
does not require repeating the completed read. Losing a worker fails only the calls
it held. When the batch has the results needed for continuation, the agent can plan
its next model turn.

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
a list of jobs. Its destination, delivery mode, and completion behavior come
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

A single call can produce several keyed promises, useful when submitting
several compute jobs together. The [workflow-tool integration guide](../integrating-and-extending/workflow-tools.md)
explains the supported combinations and required deadlines.

Because the declaration fixes the destination, model arguments cannot redirect
a tool to another workflow or task queue. An ordinary session configuration
edit cannot change an admitted binding either.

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
kind of external system. The [generated workflow contract](../../../crates/temporal-workflow/contract/workflow-contract.md)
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
resources. A job workflow can therefore cancel one submitted job without
cancelling its siblings merely because they were started by the same call.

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

## Reuse the same mechanism for delegation and compute

A parent session owns its child sessions. Each assignment starts a run in
the child and has its own delegation workflow. Both `agent_run` and
`agent_delegate` accept a brief with exactly one target. An allowed native
profile ID in `agent` or an advertised `environment_agent` pair creates a
child. A `child_session_id` gives an existing direct child
another assignment in the same conversation.

`agent_run` waits for the assignment's terminal outcome. `agent_delegate`
returns the child session ID and a promise at acceptance. The parent can
await that promise later. A native child can send its parent an interim
finding with `agent_message`. The finding enters the parent's context, and a
parent waiting in `agent_run` continues waiting for the assignment to finish.
Open siblings of a native child can also receive notes directly. A native
recipient sees the note at its next model step. An external recipient sees it
with the next explicitly started prompt. The sender's receipt records the
delivery timing. `agent_list` reads the current scoped directory and activity.

The runtime checks the parent's delegation grant, depth limit and available
capacity for each assignment. A follow-up also checks the child's owner and
pinned delegate.
Every outstanding assignment occupies one slot in the tree, including a
queued assignment on a busy child. An idle child occupies no slot.
The slot is released when the assignment finishes, is cancelled or reaches
its configured run timeout.
Cancellation targets that assignment's run. The child remains available for
a later assignment until it closes. Closing the parent closes its descendants.

A native child starts its own transcript with its own profile. The parent
includes the context the child needs in its brief. Workspace sharing and
environment inheritance require the relevant attachments. An `inherit`
environment attachment resolves to the parent's active machine at admission
and stays pinned on the child. Enabling `allowEnvironmentAgents` lets the
parent select an advertised agent on any attached environment with `exec` or
`jobs` access. The child keeps that agent and environment for later runs.

An independent bot contacted through federation is a different relationship.
The sender puts an event into that bot's independently configured inbox and
routing policy. The receiver is not a child session and does not inherit the
sender's task lifetime. A requested reply receipt is a later event.
[Sub-agents and federation](../using-lightspeed/subagents-and-federation.md)
explains when to choose each relationship.

Compute jobs provide another example of the same protocol. An environment-job
workflow starts and polls actual daemon jobs, returns terminal outcomes for
their completion keys, and routes cancellation to the corresponding jobs.
The session deals with admitted tool calls and durable promises rather than
implementing daemon polling itself.

The job still runs on a real machine. Its operating-system process cannot be
replayed, and restarting the daemon has different consequences from restarting
a session worker. [Processes and jobs](../environments/processes-and-jobs.md)
explains what survives each kind of failure.

Environment tools check access against the machine selected for the batch.
Switching machines keeps the same advertised tools, but a call can be refused
if the newly selected machine lacks the required access. VFS tools operate on
workspace files independently of that machine.
