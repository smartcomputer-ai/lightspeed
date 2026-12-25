# harness

The deterministic core of the agent harness. It holds the commands, events, and
state of a session, decides what happens next, and emits that as an intent. It
does not call models, run tools, access the network or files, or store anything.
The code around it does this and reports the result as an event.

The same core runs in memory for tests and evaluations, and inside Temporal
workflows in the hosted runtime.

How it works:

- [Agent loop and durability](../../docs/how-it-works/agent-loop-and-durability.md)
- [Context and storage](../../docs/how-it-works/context-and-storage.md)
- [Architecture](../../docs/how-it-works/architecture.md)

Before you change events or state, read
[Change stored session events and state](../../docs/development/changing-contracts.md#change-stored-session-events-and-state).

```bash
cargo test -p harness
```
