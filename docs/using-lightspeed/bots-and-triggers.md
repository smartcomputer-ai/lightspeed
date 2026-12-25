# Bots and triggers

A bot is an agent with an ongoing job. It reacts to events from schedules, webhooks,
polled sources, or other bots, without someone who opens a session and types a
message.

A bot consists of a [profile](profiles-and-instructions.md) with the agent's setup, a
**brief** that describes the job, and **triggers** that bring events. A controller in
the runtime receives each event, chooses the conversation for it, and starts a run.
Every bot has a **main session**. Triggers can also open separate sessions, for
example one per pull request.

You manage bots through the API. All examples use `lightspeed api`, which takes the
name of an operation and a JSON file with its parameters. The
[API reference](../../api/contract/api-reference.md) lists the operations, and
[`api.schema.json`](../../api/contract/api.schema.json) all fields. The runtime must
run its `bots` role, which it does by default.

## Create a bot

This example builds `release-watch`, which reviews the release notes from
[Build your first agent](../getting-started/first-agent.md). It uses the read-only
`release-reviewer` profile from
[Profiles and instructions](profiles-and-instructions.md#create-a-profile-for-a-job).

Save this as `release-watch.json`:

```json
{
  "bot": {
    "botId": "release-watch",
    "displayName": "Release watch",
    "description": "Checks Acorn release notes against the change list.",
    "profileId": "release-reviewer",
    "brief": "Review the Acorn release notes when an event asks for it. The change list and the notes are in /workspace. Report unsupported claims, missing changes, and anything unclear. Resolve each event with a short summary of the result.",
    "runsPerDay": 20
  }
}
```

```bash
lightspeed api bots/create --params release-watch.json
```

| Field | Meaning |
| --- | --- |
| `botId` | Lowercase letters, digits, and dashes. It cannot change. |
| `profileId` | The agent's setup. The brief is added to the profile's instructions. |
| `description` | One line that other bots read. |
| `runsPerDay` | Most runs per UTC day, including those of sub-agents. More work waits for the next day. No limit if missing. |
| `breaker` | Flood protection. `{ "fires": 50, "windowMs": 60000 }` turns off a trigger that brings more than 50 events in a minute. |
| `routedSessionCloseAfterMs` | Closes separate sessions after this idle time. Without it, they stay open. |
| `selfConfig` | Lets the bot change its own brief and triggers. Off by default. |
| `emit` | Lets the bot [send events to other bots](subagents-and-federation.md#connect-two-independent-bots). Off by default. |
| `enabled` | `false` pauses the bot. |

You can create triggers in the same request, in a list called `triggers`.

## Send a first event

Test the bot before you add a trigger. Save this as `event.json`:

```json
{
  "botId": "release-watch",
  "event": {
    "kind": "release.candidate",
    "summary": "Review the Acorn 1.2 release notes against the change list.",
    "data": { "release": "1.2" }
  }
}
```

```bash
lightspeed api bots/events/admit --params event.json
```

The answer contains the event's number, `seq`. The event goes to the bot's main
session. Read what came of it:

```bash
echo '{"botId": "release-watch", "limit": 10}' > events.json
lightspeed api bots/events/list --params events.json
```

`outcome` is missing while the work is in progress. Afterwards, it holds the agent's
decision, and `outcomeDetail` its summary.

## Watch what a bot does

| To see | Use |
| --- | --- |
| All bots with their status, waiting events, and last event | `lightspeed api bots/list` |
| The events of a bot, newest first | `bots/events/list` |
| One event with its full content | `bots/events/read` with `botId` and `seq` |
| The current state: sessions, work in progress, runs today, last error | `bots/state/read` with `botId` |
| The bot's sessions | `lightspeed session list --metadata bot=release-watch` |
| A conversation | `lightspeed chat --session SESSION_ID` |

The `status` in the list is `idle`, `working`, `waiting` for a decision such as an
approval, `budget` when work waits for the next day, `attention` after an error or a
failed or blocked event, `paused`, or `closed`.

`mainSessionId` in the state names the main session. If you type a message in it, the
agent answers, but the message is not an event: it has no number and no outcome. Use
`bots/events/admit` to give the bot work.

## Add a schedule

Add or replace a trigger with `bots/triggers/put`. This one asks for a review at nine
on every weekday:

```json
{
  "botId": "release-watch",
  "trigger": {
    "triggerId": "weekday-review",
    "kind": "schedule",
    "cron": "0 9 * * 1-5",
    "timezone": "Europe/Zurich",
    "summary": "Review the current Acorn release files. Report unsupported or missing claims."
  }
}
```

```bash
lightspeed api bots/triggers/put --params weekday-review.json
```

`cron` has five fields, or is a short form such as `@daily`. The time zone is UTC if
you leave it out. For a single event, use `atMs` instead, a time in Unix milliseconds
at least 30 seconds from now. The trigger turns itself off after it has fired.

Scheduled events always go to the main session. If the runtime is down at the planned
time, it catches up within five minutes. After that, the event is skipped.

A schedule starts new work. To wait within a task, an agent uses a timer.

## Receive a webhook

```json
{
  "botId": "release-watch",
  "trigger": { "triggerId": "release-events", "kind": "webhook" }
}
```

The answer to `bots/triggers/put` contains `secrets.ingestPath`. Put the public address
of your runtime (`LIGHTSPEED_PUBLIC_BASE_URL`) before it to get the full URL. The
development runtime uses `http://127.0.0.1:18082`.

```bash
curl --fail-with-body "http://127.0.0.1:18082$INGEST_PATH" \
  -H 'Content-Type: application/json' \
  --data '{"kind": "release.candidate", "release": "1.2"}'
```

**The URL is a secret.** Whoever has it can send events. `bots/triggers/secrets/read`
shows it again. It stays the same when you edit the trigger. To replace it, delete the
trigger and create it again. A bot that creates a webhook itself gets the URL once, in
its main session.

The whole body becomes the event's `data`, and its `kind` field the event's kind. A
body that was already received does not create a second event, because it is compared
byte by byte. Add a field that differs when the same thing happens again.

| Answer | Meaning |
| --- | --- |
| 202 | Accepted. `duplicate` says whether the event existed, `filtered` whether the filter refused it. |
| 400, 413 | The body is not JSON, or is larger than 1 MiB. |
| 401 | The signature is missing or wrong. |
| 404 | No such address. |
| 409, 410 | The bot is paused or the trigger is off; the bot is closed. |
| 429 | Flood protection has turned the trigger off. |
| 503 | The credential for the signature cannot be read. |

### Check a signature

If the sender can sign its requests with HMAC-SHA256, let the runtime check that. Store
the shared secret as a retrievable credential, and name it in the trigger:

```bash
lightspeed credential put github-webhook --secret-env WEBHOOK_SECRET --retrievable
```

```json
{
  "botId": "release-watch",
  "trigger": {
    "triggerId": "github",
    "kind": "webhook",
    "preset": "github",
    "verification": {
      "scheme": "hmac-sha256",
      "credentialId": "github-webhook",
      "header": "x-hub-signature-256",
      "prefix": "sha256="
    },
    "filter": "event.kind == 'pull_request.opened'",
    "route": { "policy": "perKey" }
  }
}
```

The preset `github` understands GitHub's events. It names them `pull_request.opened` or
`issues.closed`, recognizes repeated deliveries by GitHub's own ID, and supplies the
routing keys `pr-42` and `issue-7`. For other senders, leave `preset` out and set the
header and prefix that they use.

## Poll a system that cannot send events

A poll trigger reads JSON at an interval and turns new items into events.

```json
{
  "botId": "release-watch",
  "trigger": {
    "triggerId": "release-feed",
    "kind": "poll",
    "source": { "kind": "http", "url": "https://acorn.example/releases.json" },
    "intervalMs": 300000,
    "items": "releases",
    "cursor": { "kind": "idSet", "id": "id" }
  }
}
```

- `items` is the path to the list in the answer. Leave it out if the answer is the
  list.
- `cursor` says how to find new items: `idSet` by a field that identifies an item, or
  `{ "kind": "watermark", "field": "updated_at" }` by a field that only increases.
- `intervalMs` is at least one minute.

**The first poll creates no events.** It records what exists. A change to the source or
cursor starts over in the same way. After ten failures in a row, the trigger turns
itself off.

An address must be public, use HTTPS, and not redirect. Private hosts must be listed in
[`LIGHTSPEED_MCP_PRIVATE_NETWORKS`](../reference/environment-variables.md). If the
source needs a token, add `"auth": { "credentialId": "acorn-feed" }` with a retrievable
credential. It is sent as a bearer token unless you set `header` and `scheme`. If the
credential has an audience, the audience must cover the address.

A command can also be the source. It runs on an environment and prints JSON:

```json
"source": {
  "kind": "exec",
  "environmentId": "devbox",
  "argv": ["gh", "release", "list", "--json", "tagName"]
}
```

Without `environmentId`, it runs on the default environment of the bot's profile, even
if the agent works on another one.

## Choose where and when events run

Webhooks, polls, and [inboxes](subagents-and-federation.md#connect-two-independent-bots)
take these settings. Schedules do not.

| Setting | Effect |
| --- | --- |
| `filter` | Accepts only events that match. |
| `route` | Chooses the session. |
| `coalesce` | Collects events and delivers them together. |
| `deliver.whenBusy` | Says what happens while the session works. |
| `sessionCloseAfterMs` | Replaces the bot's `routedSessionCloseAfterMs`. `0` keeps the sessions open. |

**Filter.** An expression in [CEL](https://cel.dev/) with the variables `event`, `data`,
and `headers`. An event that does not match is not stored, and neither is one for
which the expression fails. Test an expression before you use it:

```json
{
  "botId": "release-watch",
  "filter": "event.kind == 'release.candidate' && data.release.startsWith('1.')",
  "payload": { "kind": "release.candidate", "data": { "release": "1.2" } }
}
```

```bash
lightspeed api bots/filters/test --params filter.json
```

Without `payload`, the test uses the bot's recent events.

**Route.**

| `policy` | Session |
| --- | --- |
| `bot` | The main session. This is the default. |
| `perKey` | One session for each key. `key` is a CEL expression, such as `data.release`. A preset can supply it. Events without a key share one session. |
| `perEvent` | A fresh session for every event. |

A bot keeps at most 200 separate sessions open and then closes the one that was idle for
the longest time.

**Coalesce.** With `{ "debounceMs": 30000, "maxWaitMs": 300000, "maxCount": 20 }`,
events for the same session are delivered together after 30 quiet seconds, after five
minutes, or when there are 20.

**When busy.**

| `whenBusy` | Effect |
| --- | --- |
| `queue` | Waits until the session is idle, then starts a run. This is the default. |
| `steer` | Adds the event to the active run. If the session is idle, starts a run. |
| `append` | Adds the event to the conversation and never starts a run. |

## Read outcomes and replay work

The agent decides what came of an event and records it with a summary:

| `outcome` | Meaning |
| --- | --- |
| `handled` | The work is done. |
| `deferred` | Something is missing. Nothing repeats the event by itself. |
| `ignored` | No work was needed. |
| `blocked` | The agent could not continue. |
| `unresolved` | The run ended without a decision. |
| `runFailed` | The run failed or could not start. |
| `steered`, `appended` | The event was added to a run or to the conversation. |
| `archived` | The bot was closed before it could deliver the event. |

To repeat an event, call `bots/events/replay` with `botId` and `seq`. This creates a new
event for the same session. The agent works again, so effects outside Lightspeed can
happen twice.

An event that waits for a busy session has no time limit. If a run cannot start because
of a temporary problem, the bot tries again for about 20 minutes. A request that the
runtime refuses fails at once.

## Change or pause a bot

`bots/put` replaces the bot's whole configuration. Read it, change it, and send it
back with its revision, so that you do not overwrite somebody else's change. With `jq`,
this pauses the bot:

```bash
echo '{"botId": "release-watch"}' > bot.json
lightspeed api bots/read --params bot.json \
  | jq '{bot: (.bot + {enabled: false}), expectedRevision: .bot.revision}' > change.json
lightspeed api bots/put --params change.json
```

A paused bot delivers no events. Schedules and polls stop, and webhooks answer with 409.
Events that were already accepted wait, and a run in progress continues. Use
`{enabled: true}` to resume.

The main session takes a new configuration, and a new version of the profile, when it is
idle. Other open sessions keep their setup until they close. If the main session
cannot be updated, the bot's status is `attention`, `bots/state/read` shows the error,
and the bot keeps trying.

Change a trigger with `bots/triggers/put` and its complete new definition. A trigger that
turned itself off shows the reason in `bots/triggers/list` and starts again when you
put it with `enabled` set to `true`. `bots/triggers/delete` removes one. Its events stay.

## Start a fresh conversation

`bots/sessions/rotate` with `botId` and `sessionId` closes one of the bot's sessions as
soon as it is idle. The bot continues without the earlier context: in the main session
at once, for a routing key with its next event.

The bot also moves on by itself if one of its sessions stops or is closed. An event
whose run had not started is tried once more in the new session. An event whose run was
in progress ends as `runFailed`. A run may take as long as it needs, so a run that never
ends blocks its session until you close it with
`lightspeed session close SESSION_ID --force`.

## Close or delete a bot

Both cannot be undone. Each takes the `botId`:

- `bots/close` cancels the bot's work, closes its sessions, archives waiting events, and
  removes its schedules. The bot and its events stay readable.
- `bots/delete` closes the bot if necessary and removes it with its triggers and events.
  Its ID can be used again.

The conversations stay in both cases, whatever retention the profile sets. Delete them
[like other sessions](sessions-and-runs.md#close-and-retain-a-session). Environments and
workspaces are not touched.

## If an event does not produce the expected work

| What you see | What to check |
| --- | --- |
| An event is stored, but no run starts | Is the bot paused or at its daily limit? Is the session busy, or `whenBusy` set to `append`? |
| A webhook does not create an event | The status of the answer, the filter, and the signature. |
| The same webhook works only once | An identical body is a repetition. |
| A poll finds nothing | The first poll only records what exists. Wait for a new item. |
| A trigger has stopped | `bots/triggers/list` shows the reason: `breaker`, `pollFailed`, `oneShot`, `operator`, or `botClosed`. |
| A run was successful, but the event is `unresolved` | Say in the brief that the agent must resolve each event. |
| Events pile up | One of the sessions may be stuck in a run. Look at it, and force it to close if necessary. |
| The bot has forgotten the conversation | Its session ended, and it continues in a new one. `lightspeed session list --metadata bot=ID` shows both. |
