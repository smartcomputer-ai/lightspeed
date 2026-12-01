# P212 — Interactions: one request for approvals and questions

**Status** — Implemented, 2026-11-30, uncommitted on the feature branch.
Unit suites pass; the live suites have not been run since the change. The
open decisions were settled as proposed; see
[Implementation notes](#implementation-notes).

## A question that looked like ordinary output

In an external Codex session the agent asked which Game of Life pattern to
test and offered choices. Its run then completed. The web showed the question
as ordinary assistant text. Replying in the composer works, but nothing marks
the question as open, offers its choices, or records that it was answered.

Codex asked through its async-question tool. Its ACP adapter turns such a
question into a form when the client advertises form support, and Lightspeed
does not advertise it (`AcpDriver::initialize` in
[crates/acp/src/lib.rs](../../crates/acp/src/lib.rs)). Native sessions cannot
ask at all: the model can only write its question into its answer.

## What agents send

Requests to someone outside the run differ in two independent ways: whether
they hold a call until answered, and whether the response carries content.

| | Response is a decision | Response carries content |
| --- | --- | --- |
| **Holds a call** | MCP tool approval, ACP permission | Codex Plan-mode question, MCP server form |
| **Holds nothing** | rare | Codex async question, a native question tool |

Today's approvals cover the top-left cell only. They belong to a run and
accept approve or reject with a note (`ApprovalDecision`,
`session/runs/approvals/decide`).

Advertising ACP form support (`elicitation.form`) turns on three behaviors in
the Codex adapter at once
([async questions](https://github.com/agentclientprotocol/codex-acp/blob/main/docs/async-questions.md),
`CodexElicitationHandler.ts`):

- **Async questions.** The agent posts the question as text and continues its
  turn. The adapter also opens a form for the conversation, and the form stays
  open after the turn ends. An answer during the turn joins that turn. An
  answer while the conversation is idle makes the adapter start a turn by
  itself. Lightspeed uses ACP v1, where no message reports the end of such a
  turn, and it does not read an idle process.
- **Plan-mode questions.** The form holds the turn until it is answered.
- **MCP server forms.** A form requested by an MCP server the agent uses also
  holds the turn.

The second and third are the top-right cell: they need approval parking and a
structured answer. A separate question system beside approvals would leave
them without a home. The protocols already treat these as one thing. An MCP
form response is `accept`, `decline` or `cancel` with optional content, and
Codex sends its own MCP tool approvals as a form without fields.

ACP form requests are in the protocol's unstable surface. Their wire details
stay inside `crates/acp`.

## Decision

Approvals and questions become one record, the **interaction**: a request
that a run raises for a response from outside the run. Approvals are
refactored into it. Nothing in the record, the API or the event log assumes
that a person responds.

### The record

| Field | Meaning |
| --- | --- |
| `interactionId` | Unique in the session. |
| `kind` | `approval` or `input`. See [Approval and input](#approval-and-input). |
| `runId` | The run that raised it. |
| `blocking` | Whether it holds that run. |
| `subject` | What it is about: an MCP tool call, an external agent permission, or a question with its text. |
| `fields` | The requested content. Empty for a plain approval. |
| `status` | `open`, `accepted`, `declined` or `expired`. |
| `respondedBy` | The existing `Attribution` of the responder. |

A field is text, a number, a boolean, or a choice from listed options. This
is the flat form that MCP and ACP allow. A form outside it is refused at the
protocol boundary and never becomes an interaction. Field count, text sizes
and the number of open interactions in a session are bounded.

A blocking interaction ends with its run: cancelling or losing the run expires
it. A non-blocking interaction stays open until it is answered, dismissed, or
the session closes.

### Responding

One method replaces `session/runs/approvals/decide`:

```
POST /sessions/{sessionId}/interactions/respond
{ "responses": [
    { "interactionId": "interaction_7", "action": "accept",
      "values": { "pattern": "Glider" }, "note": "…" } ] }
```

`action` is `accept` or `decline`. The server validates `values` against the
fields, so a program can respond as reliably as the web form. Valid responses
in one call apply independently, as approval decisions do today. The first
valid response settles an interaction; a later one gets a conflict.

The session view lists open interactions and replaces `pendingApprovals`. A
run view lists the interactions that hold it.

### How a response takes effect

The engine keeps two paths, chosen by `blocking`.

- **Blocking.** The response resumes the held call. This is the current
  park and unpark logic in
  [approval.rs](../../crates/harness/src/core/components/approval.rs), with
  the response able to carry values.
- **Non-blocking.** An accepted response becomes input to the session. It
  steers the active run where steering is available; otherwise it starts a
  run under ordinary admission, attributed to the responder. The input quotes
  each question followed by its answer. A decline reaches only a run that is
  still active; otherwise it only closes the interaction.

### Approval and input

`kind` stays explicit because the two differ in authority. Approving grants
permission to act. Answering supplies information. Both require
`ControlSession` in this cut, which is what approvals, steering and starting a
run require today. The field lets a later policy separate them, for example
to let a parent agent answer its child's questions without letting it approve
the child's tool calls. The web gives an approval more visual weight.

### Who responds

Anyone the access check allows can respond. The record has no addressee and
the runtime does no routing. Whatever watches open interactions decides whom
to tell: the Platform notifies people, and a bot could post to a channel.
Each responds through the same method, and `Attribution` already names actors,
tokens and internal components.

A parent agent answering its child is a later feature on this base. It needs
the child's open interaction shown to the parent and a parent tool that calls
respond. This is the follow-up on unattended children recorded in
[reusable sub-agent sessions](p211-reusable-subagent-sessions.md#follow-up-work).

## External sessions

- `crates/acp` advertises form support, never URL forms. It parses
  `elicitation/create`, tracks the pending request, and reports whether the
  request holds the turn.
- A request that holds the turn becomes a blocking interaction. The response
  is the reply to the adapter's request. It expires on cancel or interrupt,
  as a permission does.
- An async question becomes a non-blocking interaction. While the run that
  raised it is active, the response is the reply to the adapter's request.
  When that run ends, the workflow cancels the adapter's request and keeps the
  interaction open in the session log. A later answer follows the
  non-blocking path above.

Lightspeed therefore owns every turn, and the adapter never starts one. An
answer also works after the idle process has retired, when the adapter no
longer holds the form. The adapter documents that it ignores a cancellation
once the turn has ended; the live test must confirm it.

Codex reads answers best in its own reply envelope, which only changes how it
replays history. The generic quoted form is used for every agent.

## Native sessions

A built-in tool, `ask_user`, raises a non-blocking interaction. The call
returns a receipt with the interaction ID at once. The model can continue or
end its turn, and the answer arrives as input. The tool is defined beside
[agent_message.rs](../../crates/tools/src/agent_message.rs) and performs no
I/O in the harness.

Native questions do not block. A run waiting on a person keeps its environment
awake for as long as the person takes. A run that ends and a later run that
starts with the answer cost nothing in between and keep the full context.

Sessions without anyone to answer do not get the tool: bot-routed sessions
and sub-agent children. A child uses `agent_message` to reach its parent.

## Web

The approval card in
[transcript-view.tsx](../../platform/web/src/components/session/transcript-view.tsx)
becomes an interaction card. It shows accept and decline for an approval and
form fields for an input request. An open non-blocking interaction stays
answerable after its run ends and can be dismissed. A settled card shows the
response and who gave it. The browser demo stubs follow.

## Left out

- "Always allow" permission options. External permissions keep today's
  one-time mapping.
- URL forms.
- Addressees, routing and notification rules in the runtime.
- Parent agents answering children.
- MCP server forms in native sessions. The record fits them; the native MCP
  client does not accept form requests yet.
- A blocking native question.

## Delivery

| Slice | Content | Estimate |
| --- | --- | --- |
| 1 | Rename and widen approvals into interactions with no new behavior: harness events and records, API view and method, generated contract and SDKs, external log, web card. | 2–3 days |
| 2 | ACP form support and blocking form interactions. | 1.5 days |
| 3 | Non-blocking interactions for external sessions: input delivery, cancellation at run end, survival across idle retirement. | 1.5 days |
| 4 | Native `ask_user`. | 1–2 days |
| 5 | Web form card and demo stubs. | 1–1.5 days |

Slice 1 touches the approval path for MCP calls, which is verified against
live providers. Its live suites run again before slice 2.

## Verification

- `crates/acp` unit tests: form parsing and refusal, expiry on cancel and
  interrupt, an async request surviving the end of its prompt.
- Harness replay coverage for interaction events, including a response with
  values on a parked run and state bounds for open interactions.
- A live external test with the Codex adapter: answer an async question after
  the run that raised it has ended, and again after idle retirement. Each
  produces exactly one new run.
- Live MCP approval suites unchanged in behavior.
- Native: a question answered during the run steers it; answered afterwards
  starts one run.

## Implementation notes

Decisions taken:

- **Stored logs.** The event types were renamed
  (`lightspeed.core.interaction.*`, `lightspeed.external.interaction.responded`)
  and interaction ids are `interaction_<n>`. Logs holding the old approval
  events no longer replay, and the checkpoint format version moved to 3.
- **Name.** "Interaction" throughout.
- **A plain reply** leaves an open question open; it can be dismissed.
- **Tool name.** `ask_user`, logical id `interaction.ask_user`.

Details the proposal left open:

- MCP-specific names stay: provider approval requests, `McpApprovalResponse`,
  `NeedsApproval` and the MCP server approval policy are approvals, one kind of
  interaction.
- Non-blocking native interactions live in session state beside the active
  run's blocking ones. `ask_user` returns a receipt and a tool effect; the
  harness raises the interaction in the same append as the call, or fails the
  call when the session already holds 16 open interactions.
- A response to a non-blocking interaction is joined to the run that raised
  it, so that run's events show it settled. The gateway builds the delivery
  input (the question quoted, then the answer) under submission id
  `answer-<interaction id>`, and the result names the run that received it.
- `ask_user` is installed for core root sessions without a lifecycle
  controller. Toolset preparation now reads the session record for that.
- External sessions keep the agent's request id only while the agent holds
  the form. A new or forgotten process releases every request; open forms keep
  their fields so a later answer reaches the session as input. Forms Lightspeed
  cannot present, and async forms beyond the open limit, are cancelled.
- The session summary records open external questions with their run, so a
  session view lists them without scanning old runs.
- Option values share the 4,000-byte text limit, because agents send labels as
  values. Field ids keep the 128-byte limit.
- An accepted form answer travels inline in the ACP command, which the
  transport activity carries in workflow history. Values are bounded by the
  field limits and are also recorded in the session log.

Presentation, after a first test with Codex:

- Questions render inline in the transcript, where they were asked, as one
  row: the question while open, then `question → answer` once settled.
  Approvals keep their card. A pill above the composer leads to open
  questions.
- The row replaces what would repeat it: the `ask_user` tool call (named by the
  request event's tool call join), the agent's own question message for an
  external agent (the assistant message of the same run that starts with the
  question title), and the delivered answer message, whose origin is
  `interaction:<id>`.
- Agents give a question an own-answer box beside its choice field. The ACP
  client recognises Codex's note (`_meta.codex.role: "user_note"`), the
  JetBrains AIR marker (`_meta.jetbrains.air.customAnswer`) and Claude's
  `<question>_custom` box. The external workflow folds the box, and Codex's
  "None of the above" option, into one choice that accepts an own answer, and
  sends own answers back through the box. Lightspeed does not advertise the
  AIR extension, which would switch on unrelated agent behaviour.
- A question's message is the question. Codex's async form carries delivery
  boilerplate instead, so the workflow uses its field title, or "Please answer
  these questions." for several. A field's title shows as a label only when
  it adds to the message, as Claude's short header does.

Open:

- Live suites: external sessions with the Codex adapter (answer after the run
  ended and after idle retirement), MCP approvals, restart.
- `session/start`'s method description exceeds the manifest's 360-byte limit;
  the API unit test fails on that independently of this change.
