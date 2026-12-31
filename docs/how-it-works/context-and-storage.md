# Context and storage

A session can remember something without sending it to the model on every
turn. Suppose the release editor has already written three drafts of the
Acorn release notes. Its history records the requests, tool calls, and results
that produced them. The next request may need the current instructions and a
compacted account of the work, with the latest draft available in a workspace
for the agent to read.

Lightspeed keeps three things distinct: the event history records what
happened, active context determines what the next turn will consume, and
content-addressed storage holds the immutable bytes those records refer to.
This distinction explains how the conversation can remain inspectable while
its model context changes over time.

## Give content an identity independent of its current use

A content descriptor, `ContentRef`, identifies immutable bytes by their
SHA-256 hash, media type, and optional provider encoding. The same bytes can
serve as a context input, a historical message, or a run's final output without
being copied or converted into display text.

A context entry adds how that content is used: its role, source, position, and
an optional preview. The preview helps people inspect an entry; the model
receives the referenced content. Provenance can link to source material, such
as the original audio behind a transcript or a report of how instructions
were assembled. These source labels describe content; they grant no access.

Active context has a revision and ordered entries. Adding, removing, or
rewriting entries happens through events. An entry removed from the active
set still has the event that introduced it in session history. Replaying that
history reconstructs both the earlier state and the later removal.

`session/context/replace` lets an authorized caller repair an active user message or
tool result by entry ID. Replacement retains its ID, kind, and position, and
a tool result remains paired with its call. The operation is refused during
an active run and reports an outcome for each entry. Redaction through the
CLI and the web session chat's **Repair** use this same operation with a
placeholder; original events and blobs remain retained. See [Repair rejected context](../using-lightspeed/cli.md#repair-rejected-context).

A rejected request withdraws the user input it was the first to carry: the run's input
and any steering first sent with it. Whether the provider rejected the request or
Lightspeed refused it before calling the provider, those entries leave the active
context with a `contextEntriesRemoved` event whose reason is `inputRejected`, joined to
the run and the rejected turn, and the run then fails as `requestRejected`. The event
log and the run record keep the input. Input a model already answered stays, and
steering no request has carried yet is written for the next run. Other failures leave
the context unchanged. The failure's `entryIds` name the entries the rejection is about
when the provider's error or Lightspeed's own refusal identifies them; those entries
may already have been withdrawn.

Provider adapters can also transform media for a particular request without
changing active entries. Image normalization sends a bounded copy; request
media budgeting replaces older items with notes that keep their references. On a
route known to accept text only, images and PDFs that the current run did not
bring are replaced with the same kind of note, and media the current run brought
is refused before any provider call.
Stored references, previews, and downloads still identify the originals.
[Tool media](../using-lightspeed/tools-and-mcp.md#see-images-and-documents-from-tools)
describes those limits.

## Keep provider-native material at the provider boundary

Provider responses contain more than visible text. They can include tool calls,
citations, reasoning signatures, opaque continuation data, and other structures
needed for a subsequent request. Flattening every response into a generic
message would require inventing a common representation for all of that data,
then reconstructing the provider's representation later.

Lightspeed keeps the native payload and extracts the smaller facts needed by
the core. The harness needs to know that generation completed, which tool calls
were admitted, and what context entries resulted. The provider adapter owns
the decoding and request construction.

The supported routes preserve their data in different ways:

| Route | Stored assistant material |
| --- | --- |
| OpenAI Responses | The original native message item, with native reasoning and tool items represented by their appropriate semantic entries. |
| Anthropic Messages | Consecutive text blocks form one native message, retaining block data and citations; reasoning and other native content retain their required continuation material. |
| Chat Completions | Assistant content, refusal, and annotations stay together; separately recorded tool calls and reasoning entries fold back into the corresponding assistant turn. |

API projections derive visible text and citations from these bytes. They do
not replace the native payload with a second authoritative text copy. Opaque
reasoning data can therefore remain intact while the UI shows only the visible
reasoning text the provider exposed.

Each adapter rebuilds requests according to its provider's format and allowed
fields. Keeping native material does not make histories interchangeable across
API kinds. A session's provider and API kind are fixed; start a new session to change
them. Within that route any model is allowed, and retained reasoning and native
compaction state are sent as they are. Whether the new model makes use of them is
the provider's call. If a provider refuses a combination, the run fails as
`requestRejected` with the provider's message, and the session stays open so the
user can switch back.

Because each request carries its whole input, nothing depends on the provider
keeping a copy. OpenAI Responses requests are sent with `store: false`, which
asks the provider not to keep the response for later retrieval. No session or
profile setting turns storage on.

Durable model selection contains the provider ID, API kind, and model name.
The endpoint, authentication, and transport headers are resolved outside the
harness immediately before provider I/O. This allows credentials to change
without storing their secret values in the session's deterministic state.
See [Models and credentials](../using-lightspeed/models-and-credentials.md)
for the resolution rules.

## Assemble a turn from recorded inputs

When a run starts, and before its first turn, the session workflow refreshes
material derived from its attached workspaces or its machine. That
includes enabled instruction files, skill catalogs, the environment catalog, and
the sub-agent menu. One lookup brings all of it, together with the run's tools and
the facts about its model, and one append records it. A run that waited in the
queue therefore sees what changed meanwhile. Submitting a run looks nothing up.
The same step takes up a changed [profile or
configuration](architecture.md#start-with-a-session). Explicit skill reads retain their own refresh
path.

Discovery of instructions reads the attached VFS workspaces or, on a machine, the
session's directory, the home directory, and every connected workspace. It records an assembly report so readers can see where the
instructions came from and which sources were omitted. An oversized source
is omitted whole instead of becoming truncated instructions.

Skill discovery supplies a catalog of available skills. The model reads the
chosen skill's document when it needs the procedure. Its body then follows
ordinary conversation retention and compaction; the current catalog remains
available. [Workspaces and skills](../using-lightspeed/workspaces-and-skills.md)
explains the source locations and how to turn discovery on.

Once the refreshed inputs are admitted, the turn freezes the context revision
it uses. Instructions are ordered first by key; other entries follow their
recorded positions, except that a tool group renders together: each result follows
its call, and anything that arrived inside the group, such as a note or a result's
media, goes behind its last result. The log keeps arrival order, so the transcript
can differ from the request in that case. The adapter reads the referenced bytes,
builds the native request, and sends it with the effective model and tool catalog.
New steering can be admitted while that call is in flight, but it applies at a later
turn boundary, after any open tool batch, rather than changing a request already
sent.

For the release editor, editing workspace instructions can change a later
request. It cannot change the request already sent to the model. Reading a
workspace file produces a tool result that records what the agent saw at that
point in time.

## Preserve useful request prefixes

Providers can reuse a cached request prefix when the same material appears at
the start of later requests. Lightspeed keeps ordering stable and appends
catalog updates so they do not rewrite an otherwise reusable prefix.

A catalog tells the model what is available: workspaces, skills, environments,
or sub-agents. Its rendered text is stored in CAS along with a structured
source snapshot. Replaying an old catalog uses the stored text, so a change
to the renderer cannot change an earlier request. Runtime catalogs are managed
by the session workflow; clients can publish their own catalogs under separate
keys through the [context API](../../api/contract/api-reference.md).

When a keyed catalog's title or rendered content changes, the new version is
appended at the context tail. Earlier versions remain in their original
positions, with their bytes unchanged. The new entry identifies which catalog
it supersedes. A metadata-only refresh instead records an in-place replacement
that preserves the entry ID, position, text, and supersession link. Replay
reconstructs either path, so fresh discovery diagnostics need not append an
identical message or disrupt a cached prefix.

Catalog text describes available resources rather than constantly changing
status. The environment catalog has the session's machine, with its display name, access,
and the folders of connected workspaces. After a move, it says that the session left another
machine and that earlier paths meant that one. The lifecycle state and the state of the
folders come from `environment_read`. Skills list names, descriptions, and `SKILL.md` paths,
sorted by visible path. VFS mounts describe the storage and
access without printing internal IDs or snapshot hashes. Revisions and
discovery details remain structured provenance.

Failed environment skill discovery can retain a matching prior catalog as
stale, with API warnings, while leaving its rendered paths unchanged. Matching
requires the same environment and discovery scope; another machine, directory, or access
invalidates that fallback.

Active context retains at most five superseded versions per catalog. They follow
conversation retention, so compaction removes only those inside the prefix it covers.
Instructions and other ordinary keyed entries replace their earlier version, so
editing instructions can change the beginning of the next request. A replaced
non-instruction entry goes last under a new ID.

Tool definitions also keep a stable order. Reordering an otherwise identical
set of tools can change the prefix the provider sees.

The adapters then use each provider's cache controls. OpenAI Responses and
Chat Completions generation supply a stable session-derived `prompt_cache_key`.
Anthropic generation places ephemeral cache markers on the assembled system
prompt, the last eligible non-deferred tool, and the last eligible message
block. Supported provider parameters can configure the marker TTL.

The provider decides whether a request hits its cache. Stable ordering and
cache controls improve the opportunity for reuse without guaranteeing a hit.

## Compact the active conversation

Compaction replaces part of the active conversation with a smaller account
that can support later turns. It is a lossy context transformation. The original
session events and output descriptors remain in history, so this is separate
from deleting stored data.

Automatic policy and an individual compaction operation are separate:

| Setting | Automatic behavior |
| --- | --- |
| **Engine default** (omitted policy) | The default of the model, else harness-managed standalone compaction. |
| `providerStandalone` | The harness schedules standalone work at safe boundaries between generations, including during an active run. |
| `providerTriggered` | Supported OpenAI Responses and Anthropic Messages routes compact inside generation. Chat Completions rejects this mode. |
| `disabled` | No automatic compaction or context-limit recovery. Explicit API compaction remains available. |

An explicit `compactThresholdTokens` controls the proactive trigger. Otherwise it uses
80% of known usable input capacity. `inputLimitTokens` in the options of the model can
supply an explicit capacity; without one, the capacity the provider reports for
the run's model is resolved when each run is prepared. A failed lookup leaves that run
on error-driven recovery, without inventing a numeric limit. Request occupancy and the
effective model's capacity are recorded facts for the deterministic harness;
cumulative billed tokens are not window occupancy.

Proactive compaction works for a run. It fires at a safe boundary of an active run,
including the start of a new run before its input is written, and never on an idle
session. So a session nobody returns to pays nothing, and a user's next message can
wait behind a compaction.

Two more rules keep long sessions loadable, because every generation's activity input
and reduced state carry metadata for each active entry, whatever the token count:

- At 1,500 active entries compaction fires on every enabled policy. That includes
  `providerTriggered`, which runs a standalone compaction here.
- At 2,000 active entries a run does not go on with no compaction tried. It gets one
  attempt, which covers the whole settled window, and fails as `contextFailure` if the
  count stays over. A session on `disabled` fails each run at its next turn boundary
  from that point. The way out is to enable compaction or call
  `session/context/compact`. A run stopped before its first turn has its input only in
  the log, so the next run's model does not see it. The limit exists because reduced
  state crosses the size a session can load near 3,000 entries.

A failed proactive attempt backs off: either trigger waits for about 10% growth past
the point that failed, and any success clears that. Overflow recovery and manual
compaction are not held back.

When an enabled session reaches a typed provider context-length failure, the
harness can compact and resume the same run using already-recorded tool
results. Recovery is bounded to two attempts per consecutive overflow
sequence. Authentication failures and unrelated request rejections do not
trigger this path. If protected input cannot fit, or recovery cannot produce
a usable replacement, the run fails with the source context retained. When the
smallest chunk still overflows, the failure names the largest entry and its rough
size, so a user can replace it by ID with
[context repair](../using-lightspeed/cli.md#repair-rejected-context) or start a new
session.

Where a limit is known, run start and steering refuse a single text entry that could
never fit, with `invalidRequest`, rather than admit a message that fails every run
after it. The check counts 4 bytes per token, so it is an estimate, and it does not
cover images, PDFs, or `session/context/append`.

`session/context/compact` requests one standalone operation in any mode,
including Disabled, without changing automatic policy. Active work queues it
until the current generation and tool work reach a safe boundary. The harness
records the covered prefix and context revision, then commits a validated
replacement atomically. Failed or stale results cannot erase newer context.

The standalone adapter depends on the route and its supported capabilities:

| Route | Standalone operation |
| --- | --- |
| OpenAI Responses | The Responses compact endpoint; retain the complete returned native window, including its encrypted state. |
| Anthropic Messages | Native on-demand compaction on supported models; retain the signed block unchanged. Older models use a Lightspeed-authored summary generation. |
| Chat Completions | A Lightspeed-authored summary generation. |

An explicitly unavailable native operation can fall back to summarization on
the same provider, endpoint, and model. Ordinary invalid requests do not
authorize that fallback. Summary adapters use `targetTokens` as guidance and
an output budget; native operations do not guarantee that output size.

A retained Anthropic on-demand signed block requires subsequent compactions
to use standalone execution, even if the requested policy was provider
triggered. The effective strategy reflects that transition.

Instructions and current catalogs survive compaction. The harness protects
unconsumed input and unanswered tool exchanges, and normally keeps the two
newest settled exchanges with their preceding user input while compacting an
older prefix. Manual compaction without an older prefix and repeated overflow
recovery can cover more settled history. Skill reads and superseded catalogs
follow conversation retention. The adapter processes bounded chunks, but only
the complete validated replacement changes active context. Its size estimates only
choose where to cut: a chunk with no smaller cut goes to the provider, and the
provider's typed overflow decides.

Session settings and the API's active-context projection report effective
mode, threshold source, queued or pending work, and recovery attempts. See
[Sessions and runs](../using-lightspeed/sessions-and-runs.md#manage-long-conversations)
for the user controls.

## Keep large bytes outside Temporal history

Temporal records activity inputs and results as part of durable execution.
Passing a full conversation, file, or provider response across that boundary
every time would make its history grow with payload size as well as with the
number of operations.

Activities instead write payloads to CAS and return references plus the facts
needed for branching. A later activity loads the content when constructing
its request. Both directions use the same principle:

```mermaid
flowchart LR
  Workflow[Workflow: ids, state, and references] -->|small request| Activity[Activity: load bytes and perform I/O]
  Activity -->|facts and content references| Workflow
  Activity <--> CAS[(Immutable content)]
  Activity <--> Provider[Provider or tool]
  Workflow --> History[(Temporal history)]
```

Equal bytes share a logical content reference within one universe. Catalog
rows and external object keys are universe-scoped even when tenants share
PostgreSQL and object storage. A known hash is not an authorization to read
another tenant's content.

In the hosted store, blobs up to and including 64 KiB remain inline in
PostgreSQL. Larger blobs require configured object storage. Without it, writes
above that limit fail. PostgreSQL continues to hold their catalog entries and
physical object keys. [Deployment configuration](../deployment/configuration.md#choose-the-blob-backend)
explains this operational choice.

Each external upload has its own physical object key. If content is collected
and later uploaded again, delayed cleanup of the old object cannot delete the
new copy.

## Build persistent files from immutable content

The VFS uses the same storage primitive. Each folder has a list, stored under its
hash, that names its files' immutable content and the lists of the folders in it.
A snapshot is the hash of the top list. Editing one file creates new content and
new lists from its folder up to the top, while everything else is reused. This is
similar to the useful part of a versioned source tree: a snapshot identifies a
particular view without requiring every file to be copied again. If two lists have
the same hash, everything below them is equal, so comparing two snapshots reads
only what differs.

A workspace adds a named, mutable head over those snapshots. Updating that
head uses a revision check so a writer does not silently overwrite another
writer's move. An attached workspace resolves its current head at the relevant operation
boundary.

Each move of the head is recorded as a revision, with its snapshot, its time, and
who made it. A revision retains its snapshot, so an earlier state can be restored
until 30 days after another one has replaced it.

None of this overlays a machine filesystem. A workspace that is [connected to a
machine](../environments/connected-workspaces.md) is an ordinary folder there. The runtime
compares both sides with the last state that they had in common, file by file, and
brings changes over as new revisions of the workspace and as changed files on the
machine. All other files of a machine remain distinct from VFS files. [Workspaces and
skills](../using-lightspeed/workspaces-and-skills.md)
describes their user-facing behavior.

## Retain bytes through recorded ownership

Immutability makes content reusable, but it also raises a practical question:
when can storage reclaim it? Lightspeed answers through durable holders and
explicit parent-to-child edges.

Appending session events records the references held in their typed fields as
session roots in the same database transaction. Missing referenced blobs reject the
append, and constraints protect references attached concurrently with cleanup.
Bot events, reducer checkpoints, and VFS records also retain the content they
own.

A container also records which content it retains: a folder list keeps its files
and the lists below it, and an instruction assembly report keeps its sources. Formats must
declare these relationships. A hash-shaped string in arbitrary payload bytes
is not enough to keep the referenced content alive.

The collector can remove an old blob only when no durable holder or incoming
edge protects it. Removing a parent can release its children for a later pass.

An elected collector runs hourly with bounded scanning. The default grace is
seven days since the last put, or since an API request or an agent's tool last used the
content; a download does not renew that grace. Permanent session deletion releases
its roots; soft deletion retains them. Compaction also leaves roots intact
because session history still records the original content. Reducing a model window and reclaiming disk
space are therefore separate operations.

Workflow state alone is not a holder. Ordinary uncommitted activity
handoffs rely on the grace period; a handoff stalled beyond it can lose content
and require resubmission. [Operations](../deployment/operations.md#manage-retention-and-blob-collection)
documents the collection bounds and diagnostics.

## Read the view that answers the question

The transcript shows what happened by reading and projecting a range of
historical events. It can page through old work while live updates continue
from the current session head.

`session/read` answers from the store and needs no worker. It uses a reducer
checkpoint and the authoritative event tail, falling back to full replay when a
checkpoint is unusable. Incomplete required history fails explicitly in both paths.
For a session that is not closed it also asks Temporal whether the execution is
running, and reports `executionFailure` if not. If Temporal cannot answer, the read
logs a warning and reports stored state, so a session can read as healthy during an
outage.

`session/list` reads a small projection maintained in the event append
transaction. `sessions` holds the catalog, lifecycle, log head and visible
revision. `session_summary` holds activity and its start time, the last run,
a bounded message preview, the profile with its applied revision, the environment and
attachment IDs. The summary
persists when idle; lists do not replay events or load message blobs. A history
fork projects its inherited prefix, while a configuration clone starts from its
own opening events.

The list revision advances for visible changes, including name, metadata,
access and retention changes; log-only appends advance only the event head and
append timestamp. Execution failures are stored observations: the reaper and
session reads record them conditionally, and a confirmed restart or later run
transition clears them. A delayed failure observation cannot overwrite a newer
revision. These observations are not part of deterministic event replay.

After a committed change, the store publishes an identifier-only invalidation.
Runtime processes share these through PostgreSQL `LISTEN`/`NOTIFY`. Waiters
subscribe before reading and retain fallback timers because notifications can
be lost. Event long-polls fall back after five seconds; command waits retain
500 ms checks for workflow refusals that produce no event. Each runtime process
uses one listening connection, requiring a direct database connection or a
session-mode pooler.

Bot lists combine controller facts stored on `bots` with session activity and
pending bot events. `bots/list` and `bots/read` do not query Temporal;
`bots/state/read` still queries the controller for its detailed state.

Run summaries come from reduced state for the last 256 finished runs and from the
log for older ones. `session/runs/read` projects one run from its events. A run past
the server's detail limit keeps its opening and its latest whole turns and sets
`earlierEventsOmitted`; `session/events/read` serves the rest.

Detailed run reads also retain a terminal output descriptor independently of
active context. A completed native message can still supply its full projected
text after context compaction removes it from the next model request. Visible
reasoning and message text are projected in full; tool and catalog previews
remain bounded, and the original bytes remain available through blob reads.
An output can describe media without inventing a text representation for it.

Images and PDFs use content descriptors too, whether they arrive as user
input or a tool result.

**Models and people name stored content by one reference**, such as
`ref:3f9a2c1d4e7b5a60/report.pdf`. The characters are the start of the content's hash, and the
store finds it by a range of its primary key. So a reference needs no registration, works in
every session, script and message of the universe, and stays the same in every model request.
What follows the slash is a label: it gives a download its name, and a type to content whose
bytes don't show one. Two contents whose hashes start the same are both refused.

A tool that creates or uses content records its full hash as a child of the call's result.
That keeps the content for the session, whichever session created it. **A reference in prose
keeps nothing.** If no session has used the content and the one that made it is deleted,
the reference stops working after the grace period.

`blobs/read` takes references, so that clients can follow the links in an answer. Everything
else in the API takes and returns full hashes: what is stored must not depend on whether a
short form is still unique.

Together, these views let the model work with a manageable context while
people inspect retained history and the runtime reconstructs execution state.


## Live list updates

A universe watch streams changes to session, bot, environment, and workspace
list rows. For example, when a run finishes, a client can update the session's
row without loading the whole list again.

The gateway coalesces changes before sending the latest row. Treat those
updates as hints, and refetch the current list when the stream starts or
sends `watch/reset`. To follow one session's recorded history, use its event
feed. See [API and SDKs](../integrating-and-extending/api-and-sdks.md)
for the HTTP route and client examples.
