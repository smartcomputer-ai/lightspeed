# P211 — Reusable sub-agent sessions

**Status** — Implemented and verified on the feature branch. Parents can reuse
and close native or external children. Native sessions can discover siblings
and send notes to related sessions. Open questions are listed under
[Follow-up work](#follow-up-work).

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
  The child's engine and environment are fixed at creation. The runtime checks
  ownership, current delegation grants, and work limits on each follow-up.
- `agent_run` returns the assignment's terminal outcome. `agent_delegate` gives
  the parent a child ID and a promise at acceptance. A fresh child accepts
  follow-ups once its session opens. Awaiting the promise returns that
  assignment's outcome, including setup failures. A wait timeout leaves the
  work running. An intermediate finding never settles an assignment.
- The parent sees reusable children and their IDs on a later run, including
  after context compaction. A retry reuses the same assignment. A distinct
  follow-up to a busy child queues under ordinary session admission.
- Completing or cancelling one assignment leaves its child available for
  another. Cancellation targets the specific child run. Parent closure retires
  its owned children. `agent_close({child_session_id})`, installed with the
  delegation grant, retires one direct child and its descendants. It refuses
  while that child has an outstanding assignment and succeeds again for a
  closed child. Transcripts follow the existing retention policy. The tree's
  concurrency limit counts outstanding assignments of open children, including
  queued work. Idle and closed conversations consume no slots.
- With `allowEnvironmentAgents` enabled, the parent can delegate to advertised
  agents on every attached environment with `exec` or `jobs` access. The switch
  defaults off. A launch specifies `environment_id` and `agent_id`. The working
  directory comes from the attachment or the daemon default. Changes to the
  active environment leave the child bound to its original machine.

## External session configuration

External settings belong to the individual conversation, including for a
delegated child. A regular session read returns stored overrides without
contacting the agent. Discovering the agent's current options can start its
process or restore the conversation. The workflow checks the agent's effective
selections before saving overrides and again before sending a prompt after
restoration. Users with configuration access can edit an idle child's
[agent settings](../documentation/using-lightspeed/sessions-and-runs.md#choose-external-agent-settings).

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
The tree's count skips closed children, so closing a child frees any slot its
delegation workflow left behind. Closing a parent walks its descendants and
reports close failures. A retry resumes the walk through already closed parents.

## Messages and questions

A native session can use `agent_message({to, text})` to reach its parent
with `parent`, or an open direct child or sibling by session ID. For siblings,
the gateway checks both pinned delegate bindings against the shared parent's
current grant. Only parents assign work or cancel an assignment. User steering
stays in the addressed parent run, including while it waits in `agent_run`.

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

## Delivery and verification

Live tests with Temporal, PostgreSQL, and envd reused the same child across
parent runs. The native child produced separate results for two follow-ups
submitted together. The scripted ACP reviewer recovered its earlier brief
after idle process retirement. In a credentialed trial, Codex recalled a
migration ID from its first assignment. Detaching its environment blocked the
next assignment. Tests also covered grant revocation and foreign children.

Messaging tests covered concurrent sends, retry receipts after compaction,
and note ordering after tool results for OpenAI Responses, Chat Completions,
and Anthropic Messages. A native sibling's note sent during an ACP prompt
arrived once with the recipient's next requested prompt. Directory tests
covered activity changes, pagination, profile revisions, and reconnects.

Lifecycle tests covered cancellation and closing a child and its descendants.
A store test verified that a closed child frees a slot left by a terminated
delegation workflow.

This cut requires database migration `010_session_subagent_delegations.sql`. It uses
the branch's existing environment protocol version 6.

## Follow-up work

- `agent_close` refuses an open child whose terminated delegation workflow left
  an assignment unreleased. Force closing the child frees the slot.
- Revisit the scope of `agent_message` and how users answer permission requests
  from unattended external children. A question in a terminal answer can be
  addressed with a follow-up assignment. A blocking request needs a reply tied
  to the live interaction and the existing authorization policy.

The previous [delegation design](archive/p134-subagents.md) documents the
one-shot workflow and promise model. The [external harness design](archive/p185-external-harness-sessions.md)
describes the environment-owned process and session controller.
