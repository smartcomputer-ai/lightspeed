# P211 — Reusable sub-agent sessions

**Status** — Reusable native and external child sessions, sibling discovery and
passive note delivery verified on the feature branch. Environment delegation
uses the advertised agents on executable attachments.

## Same reviewer on a later turn

A parent asks a reviewer to check a migration. The reviewer identifies a rollback
risk and its run completes. After the user fixes the migration, a later parent
run finds that child and asks it to check the patch. The reviewer keeps its
conversation. Each assignment has its own run, cancellation and result.

The **parent session owns the child session**. The initiating parent run owns
the individual assignment under the existing promise and detach rules. A
session's engine can be native or external. An external process can retire and
later restore its conversation where the adapter supports that operation.
Sub-agents created internally by a harness belong to that harness.

## Tool and lifecycle contract

- `agent_run` and `agent_delegate` accept a brief and exactly one target. An
  allowed native `agent` profile or an advertised `environment_agent` pair
  creates a fresh child. A `child_session_id` continues an
  existing direct child. Two reviewers of the same profile have distinct IDs.
  Pin the child's engine and environment at creation. Check ownership, current
  delegation grants and work limits again on every follow-up.
- `agent_run` returns the assignment's terminal outcome. `agent_delegate` gives
  the parent a child ID and a promise at acceptance. A fresh child accepts
  follow-ups once its session opens. Awaiting the promise returns that
  assignment's outcome, including setup failures. A wait timeout leaves the work running.
  An intermediate finding never settles an assignment.
- Expose reusable children with their IDs and labels when a parent starts a
  later run, including after context compaction. Submission retries must reuse
  the same assignment. Separate follow-up submissions to a busy child are
  queued under ordinary session run admission.
- Completing or cancelling one assignment leaves its child available for
  another. Cancellation targets the specific child run. Parent closure retires
  its owned children. Retain transcripts under the existing retention policy.
  Charge concurrency against outstanding assignments across the tree. Idle
  conversations consume no work slots. Keep the existing depth and time limits.
- With `allowEnvironmentAgents` enabled, the parent can delegate to advertised
  agents on every attached environment with `exec` or `jobs` access. The switch
  defaults off. A launch specifies `environment_id` and `agent_id`. The working
  directory comes from the attachment or the daemon default. Changes to the
  active environment leave the child bound to its original machine. Recovery
  must preserve the native conversation binding or report that the conversation
  cannot resume.

## External session configuration

The session list identifies external sessions by their environment agent.
The universe's **External sessions** switch defaults off and controls
creation from the web session dialog. Existing sessions remain accessible.
Native sessions can delegate to environment agents under their own
`allowEnvironmentAgents` grant.

Native and external sessions use the same start, read and configuration
replacement operations. An external session stores explicit overrides by
harness option ID. A settings read prepares the ACP conversation on demand and
returns the current catalog of select and boolean controls alongside the saved
overrides and their revision. A regular session read is independent of the
agent process. Options belong to the individual conversation, including when
the session is a delegated child. A parent delegates work under its existing
grant. Users with configuration access can edit the child's settings while idle.

The Session settings dialog shows the saved overrides to readers. Operators
can choose Configure agent to discover live controls. The composer provides
shortcuts for the advertised model and reasoning controls. Both surfaces
update the same session configuration and use its revision to guard writes.

ACP returns a full options snapshot after each change. The workflow checks
the harness's effective selections before accepting a replacement, and checks
saved overrides before dispatching a prompt after restoration. Harnesses own
their model IDs, custom controls and defaults. Clearing an override gives
control of its value back to the harness.

## Storage and recovery

The child session's origin records its parent, the invocation that created it
and its pinned delegate. Later assignments append ordinary runs to that same
session. Their inputs, tool calls, results and transcripts use the existing
session event log. The parent receives the result for the particular run to
which its promise is subscribed.

A small assignment table ties a workflow execution to its child and submission
ID. Reserving a slot and checking the tree's limit happen in one transaction.
Releasing the slot leaves a record so a late activity cannot reserve it again.
Run admission checks that record when it appends the run. The workflow can
therefore retry after a crash, or cancel a queued assignment, without starting
an extra run. A workflow rollover keeps the same child and assignment.
A parent close walks its owned descendants
and reports any close failure. Retrying the close resumes the sweep, including
through parents that have already closed.

## Messages and questions

A native session can use `agent_message({to, text})` to reach its parent
with `parent`, or an open direct child or sibling by session ID. For siblings,
the gateway checks both pinned delegate bindings against the shared parent's
current grant. Only parents assign work or cancel an assignment. User steering
stays in the addressed parent run, including while it waits in `agent_run`.

Users can also steer a run directly from its external session. The ACP
driver negotiates active-prompt steering with each new adapter process.
The workflow targets the current prompt and records an accepted instruction
in the session transcript after the adapter acknowledges delivery. A late
instruction cannot start another run. Enter in the composer queues a
separate run on every adapter.

The agent catalog lists stable session IDs, labels, delegates and relationships
in ID order. It omits closed sessions on refresh. Native leaves also receive
the directory. The scoped `agent_list` tool reads current activity and can
discover siblings created after a run started.

As with the skills and VFS catalogs, a changed directory appends a new
catalog entry at the tail of the model's history. Every version stays in place
through subsequent refreshes. Compaction can discard superseded versions in
the prefix it covers and keeps the current directory. An unchanged directory
adds nothing. The active environment catalog uses the same pattern for
capabilities. A temporary connection failure preserves the last observation
for the same environment and grant. Switching environments or changing access
invalidates that observation. Use `environment_read` for current status and
working directory.

The recipient records the attributed note in its session event log. Retries
acknowledge the original note, including after native context compaction.
A native recipient sees the note at its next model step. An external recipient
receives pending notes with its next explicitly started ACP prompt. The receipt
reports that timing. A note arriving after prompt dispatch waits for the next
prompt, including across idle process retirement. Prompt dispatch records the
notes included, defers excess notes in order and reports any that cannot fit a
frame. A note never prevents a valid explicit brief from running. External
sessions publish `externalAgentMessageAccepted` when they record the note, so
the transcript can show who sent it before the harness receives it. Their
internal agents belong to the harness.

For user questions, explore showing the originating child in the root UI and
letting the user answer there. A terminal answer containing a question can
already be followed by a new assignment once the session is reusable. A
blocking input request needs a correlated reply to the live interaction.
Permission decisions retain their authorization policy.

## Delivery and verification

- [x] Introduce durable child identity, follow-up targeting and discovery for
  native children.
- [x] Account for concurrent assignments and release their slots on all terminal
  paths. Exercise cancellation, parent close and recovery.
- [x] Discover advertised agents on executable attachments when the parent
  enables environment delegation. Keep agent identities distinct across
  environments and check the current grant again for follow-up assignments.
- [x] Verify two distinct parent runs address the same child, with one result
  per assignment, against native and external children. Verify refusal of
  foreign children and revoked grants, and reuse after idle process retirement.
- [x] Exercise two-way native messages while a parent is waiting in
  `agent_run`. The child sends a finding and keeps working. The user steers
  the parent. After the child finishes, the parent sends the part it chooses.
  The idle child sees that note on its next run.
- [x] Verify concurrent sends, retried acknowledgements and receipts after
  compaction. Check that an intervening note appears after its tool result
  in OpenAI Responses, Chat Completions and Anthropic Messages requests.
- [x] Verify a native leaf can discover an external sibling and send a note
  while that sibling has an ACP prompt in flight. The next explicit prompt
  received that note and an idle note once each. A subsequent prompt received
  neither. The external harness started only the five requested runs.
- [x] Verify that activity changes appear in `agent_list` and preserve the
  published catalog. Check grant revocation, stable pagination, profile
  revision changes and recovery after an environment connection failure.

Live tests used Temporal, PostgreSQL and envd. The native test found the child
from a later parent run, read its earlier answer and submitted two more briefs
together. Both produced distinct results on the same child. The external
test used a scripted ACP reviewer that stored its first brief on disk. After
observed process retirement, a later parent run found the child and its new
process loaded the original conversation and returned the earlier brief.

A credentialed trial with the installed Codex ACP adapter used a scripted
native parent with no native profiles and no active environment. It selected
the advertised target from the catalog, assigned a review, then reused the
same child on a later turn. Codex recalled the migration ID from the first
review. Detaching the environment rejected the next assignment, and the child
transcript still contained exactly two runs.

This cut requires database migration `010_session_subagent_delegations.sql`. It uses
the branch's existing environment protocol version 6.

The previous [delegation design](archive/p134-subagents.md) documents the
one-shot workflow and promise model. The [external harness design](archive/p185-external-harness-sessions.md)
describes the environment-owned process and session controller.
