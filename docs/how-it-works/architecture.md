# Architecture

At the heart of an agent is a state machine that manages a conversation with
a model. It decides which context to send, records what the model returned,
requests tool execution, and uses the results to decide the next step.
A useful agent may repeat that cycle many times, wait for outside work, and
return to the same conversation days later.

Lightspeed starts with that core and layers persistence, durable execution,
bots, and connections to machines around it. The session owns the conversation and its
execution state. A machine supplies operating-system access when a task needs
it. Keeping those responsibilities separate lets the conversation outlive both
the worker processing it and the machine on which a command happened to run.

This page follows those layers from the core to a running deployment. The
other pages in this section examine the [agent loop](agent-loop-and-durability.md),
[context and storage](context-and-storage.md), and
[tools and controller workflows](tools-and-controller-workflows.md) in more detail.

## Start with a session

Consider the release editor from the [first-agent walkthrough](../getting-started/first-agent.md).
It reads `changes.md`, writes `release-notes.md`, and answers the user. The
session needs to remember the request, the tool calls, their results, and the
answer. If the user returns to ask for a revision, those facts provide the
continuity between the two tasks.

A **session** is that continuing conversation and execution state. A **run**
is one admitted task within it. Completing a run does not discard the session;
another task can use the same configuration, workspace attachments, and accumulated
context. A **profile** supplies a reusable configuration for sessions. It is resolved by the
hosted runtime, outside the deterministic core.

What a session should have is stored beside its log: a profile at one revision, a profile
that it follows, or a configuration of its own, and the environment that it chose. When a run
starts, the workflow compares the revision numbers of that with those that its
active configuration was made from. Only if they differ, it loads the document, resolves and
checks it, and records the complete new active configuration before the first turn. A run
only knows that one. If the new one does not fit, the refusal is recorded,
and the session continues with the last one that did.
In the same step, the workflow reads the current tool configuration and
grants, so a run that waited in the queue sees what changed meanwhile.

Environments have independent lifecycles. A session's active configuration has
at most one machine, the directory to work in, and what the agent may do there. Use checks
readiness; the
connection to a sleeping provisioned machine wakes it, and a disconnected
registered machine must reconnect. Closing or deleting the session leaves
the environment available for other work. Lightspeed decides only when a
provisioned machine is created and closed; its provider runs power and idle
policy in between.

The `harness` crate is the deterministic agent core. It represents a session
as events reduced into state. Admission checks
whether a command is valid against that state. Planning decides which fact or
effect comes next. The effect might be a model request, a tool invocation, or
context compaction. The core emits an intent describing the work; an adapter
performs it and returns facts for the next state transition.

Because the core performs no I/O, replaying those recorded facts does not send
another model request or run another shell command. Replaying a recorded tool
result reconstructs the state from which the next decision was made. This also makes it
possible to test the agent loop with controlled effect results, independently
of a provider or workflow service.

The [core drive machine](../../harness/harness/src/core/drive.rs) expresses
this separation in code: it asks the host to append events or execute effects,
then resumes from the committed entries or results.

## Give payloads a home outside the workflow

The core needs to know that a model asked for two tools, which tools they were,
and whether their results permit another turn. It does not need to interpret
every byte of the provider's response to make those decisions.

Lightspeed therefore keeps a small set of decision facts in deterministic
state and stores larger payloads in content-addressed storage, or **CAS**.
A content reference identifies immutable bytes. The provider adapter can read
those bytes and reconstruct a request; the core can carry their reference
through its state transitions.

This serves two purposes. Provider-native messages, reasoning data, and tool
results can retain the information their provider needs. At the same time,
workflow commands and results can pass references instead of repeatedly
carrying complete conversations and files through the workflow history.

The event log, current context, and payload bytes are related but distinct.
The log records what happened. Current context selects what the next model
request should see. CAS holds the immutable material those records refer to.
Compacting current context can reduce the next request without erasing the
historical answer that a client shows. The
[storage page](context-and-storage.md) follows that relationship through
provider assembly, compaction, workspace files, and collection.

## Put the loop inside durable execution

The production runtime hosts the session in Temporal. Workflow code drives
the core, schedules activities for effects, and waits for signals, timers, or
activity results. Worker processes execute both workflow code and activities;
the Temporal service coordinates their tasks and retains workflow history.

The following diagram shows the main ownership boundaries. Database and
provider I/O is performed by activities or gateway services. The arrows through
Temporal represent durable scheduling and delivery.

```mermaid
flowchart TD
  Client[CLI, SDK or HTTP client] --> Gateway[Runtime API gateway]
  Gateway -->|start, signal, query| Temporal[Temporal service]
  Temporal <--> Workflows[Session and controller workflow code]
  Workflows --> Core[Deterministic session core]
  Core -->|next action| Workflows
  Temporal <--> Activities[Runtime activities and adapters]
  Gateway --> Records[(Runtime PostgreSQL)]
  Activities --> Records
  Activities --> Content[(CAS: inline bytes and object storage)]
  Activities --> Models[Model providers and MCP services]
  Activities --> Routing[Environment gateway or provider endpoint]
  Routing <--> Machine[Environment daemon and machine]
```

There are two histories in this arrangement. Lightspeed's session log records
the facts that define the agent. Temporal's history records the orchestration
that delivered work and results. They solve different recovery problems and
both matter to a running deployment. A PostgreSQL session backup is not, by
itself, a replacement for lost Temporal state.

An idle or waiting session needs no dedicated worker process or VM. Temporal
retains the work needed to resume it, and shared workers process the next
available tasks. Durable storage, workflow history, and any machines kept
running still have a cost.

The supported hosted runtime uses Temporal and PostgreSQL. Local execution
and tests can drive the same core through other adapters, including the
filesystem store.

## Build bots and integrations around sessions

A bot adds continuing behavior around the session loop. It receives events,
applies routing and admission policy, and creates or drives sessions for work.

Controllers communicate with sessions through workflow starts and signals.
Workflow-backed tools let a session ask another workflow to do work and receive
its result through an admitted protocol. Sub-agents use the same separation:
a delegation workflow owns a child session's creation, result, and cleanup,
while the parent sees a tool operation and its outcome.

That arrangement is why a session can remain a general agent harness as bots and
integrations evolve. The
[controller page](tools-and-controller-workflows.md) explains the bindings,
promises, and ownership that make these relationships durable.

## Decide who may call the runtime

The runtime authenticates a deployment token and trusts its holder with every
universe. It has no user accounts. An application that serves several people
checks their access itself, then calls the runtime with its token and names the
person as the *actor*. The runtime records the actor for attribution and works
in the requested universe. Once work is admitted, it continues after the
requester leaves. See [Universes](../deployment/universes.md) for what separates
one universe from another.

## Attach compute when the task needs it

The release editor can read and write VFS files without an execution
environment. Suppose it now needs to run a test script over the notes. That
requires a machine with a real filesystem and processes. The session selects
an environment, and the runtime routes the process tool to its daemon.

The **VFS** stores persistent agent files through snapshots and workspace
heads. The **execution environment** exposes the files and processes of a
machine. These are separate filesystem domains. Selecting an environment does
not copy the workspace onto it, and writing a machine file does not update the
VFS, unless the workspace is connected to the machine. A session works in one of
the two.

An environment can be a directly reachable daemon, a machine registered
outbound through the environment gateway, or compute managed through a provider
such as Incus. The daemon supplies the data operations. A provider additionally
supplies the supported machine lifecycle operations. The Incus provider depends
on the public environment protocol, so it can perform that job without access
to Lightspeed's database or agent internals.

This separation also defines a failure boundary. A session workflow can resume
after a worker restart without implying that a process on a failed machine is
still running. Machine storage and daemon identity have their own
lifecycle. [Environments](../environments/overview.md) explains how to choose
and operate those resources.

<a id="share-infrastructure-through-explicit-roles"></a>

## Share infrastructure through runtime roles

The hosted runtime remains one executable, `lightspeed-runtime`, with selectable
roles. Combining roles in one process is convenient for a first installation;
separating them lets the deployment give different work different capacity.

| Role | Responsibility |
| --- | --- |
| `gateway` | Public API admission and reads, and bot webhooks. |
| `sessions` | Session and sub-agent workflows and their activities, waiting for commands on machines, plus session and blob maintenance. |
| `bots` | Bot controllers, trigger workflows, and related activities. |
| `code` | Code Mode workflows and JavaScript execution activities. |
| `environment-gateway` | Live outbound daemon connections, worker routes, and the reconciliation that creates and closes provisioned environments. |

The session, bot, and code roles poll their own task queues. The session role also
polls a second one, with `-watch` at the end of its name, for requests that only wait
until a command on a machine has ended. They can wait for a long time, and must not
take capacity from model and tool calls. Cross-subsystem
work uses workflow starts and signals rather than relying on one role executing
another role's activities.

Environment gateways share a PostgreSQL registry of leased process identities
and daemon connection ownership. Sockets stay local to each process. The
replica accepting a worker route asks the daemon's owner to open a stream;
if the daemon's dial-back lands elsewhere, that receiver relays it to the
acceptor. A data stream crosses at most two gateway processes. Ownership
checks prevent a stale connection from modifying or serving its successor.
Background environment loops each have one PostgreSQL advisory-lock leader.
See [Operations](../deployment/operations.md) for scaling and shutdown behavior.

Runtime traffic uses three listeners. The `gateway` role serves the private
HTTP API on one listener and bot webhooks on another. The `environment-gateway` role serves machine traffic on a third.
The listeners stay separate when all roles run in one process. See
[Configure the public edge](../deployment/self-hosting.md#configure-the-public-edge).

A deployment can serve several universes over shared processes, database
connections, and provider clients. Universe-bound queries, object references,
and workflow identities keep tenant resources distinct. This is logical data
isolation over shared infrastructure: the processes, database, and master key
are common to all universes of a deployment.

## Read the implementation by responsibility

The important source boundaries follow the same model:

| Responsibility | Starting point |
| --- | --- |
| Deterministic state and decisions | [Harness](../../harness/harness/README.md) |
| Durable orchestration and effect execution | [Workflow code](../../runtime/temporal-workflow/src/lib.rs) and [runtime composition](../../runtime/temporal-runtime/src/main.rs) |
| Provider-native requests and results | [LLM runtime](../../harness/llm-runtime/src/lib.rs) and [provider clients](../../harness/llm-clients/README.md) |
| External agents in environments | [ACP client](../../harness/acp/src/lib.rs) and [external session workflow](../../runtime/temporal-workflow/src/workflows/external/mod.rs) |
| Persistent records and payloads | [PostgreSQL store](../../runtime/store-pg/src/lib.rs) and [VFS](../../harness/vfs/src/lib.rs) |
| Client contracts and display projections | [API crate](../../api/src/lib.rs) and [API projections](../../harness/api-projection/src/lib.rs) |
| Command line and terminal chat | [CLI](../../cli/README.md) and [transcripts](../../sdks/transcript/src/transcript.ts) |
| Compute boundary | [Environment protocol](../../environments/environment-protocol/src/lib.rs) and [Incus provider](../../environments/environment-provider-incus/README.md) |

The [workspace manifest](../../Cargo.toml) lists every crate. Follow [The agent loop and durability](agent-loop-and-durability.md)
next to see how a decision is recorded and recovered.
