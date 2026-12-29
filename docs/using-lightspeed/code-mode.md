# Code mode

With code mode, the model can combine its tools in JavaScript. One `code_execute`
call can use several tools, repeat a step for each item in a list, run independent
work in parallel, and pass the output of one tool to the next.

This helps when the steps of a task are clear: collect records from an MCP server,
filter and add them up, and save a report. The script handles the steps in between
and selects what the model sees. The model needs fewer turns, and large
intermediate results stay out of the conversation.

## Enable code mode

Add `codeMode` to the `tools` of a [profile](profiles-and-instructions.md), next to the
sections that supply the other tools:

```json
{
  "tools": { "codeMode": {} },
  "workspaces": {
    "attached": [
      { "path": "/workspace", "workspaceId": "reports", "access": "edit" }
    ]
  }
}
```

A script can call every tool that the session has. Code mode adds no others. The
model can still call each tool directly and decides which way fits.

Two fields of `codeMode` limit a script:

| Field | Default | Meaning |
| --- | --- | --- |
| `timeoutMs` | 60,000 | Total time for one script, including tool calls and waits. At most 600,000. |
| `maxToolCalls` | 128 | Calls that one script can make. At most 1,024. |

The model can give a single script a shorter `timeout_ms`, but not a longer one.
Memory, the size of data, and the number of calls that wait at the same time are limited
too, with the same values for every session.

The runtime must run its `code` role. It does so unless you
[select roles yourself](../deployment/overview.md).

## Combine tools in a script

The model writes the body of an async function and passes it as `code`. It can use
`await`, loops, conditions, `Promise.all`, and `Promise.allSettled`. Each
`tools.tool_name(arguments)` returns a promise for that tool's result.

In this example, a workspace holds two JSON reports with the numeric fields
`revenue` and `cost`. The script reads both at once, calculates the profit, and
publishes a file:

```js
const paths = [
  "/workspace/january.json",
  "/workspace/february.json",
];

const reports = await Promise.all(paths.map(async (path) => {
  const result = await tools.read_file({ path });
  const report = JSON.parse(result.text);
  return { path, profit: report.revenue - report.cost };
}));

const totalProfit = reports.reduce((sum, report) => sum + report.profit, 0);
text({ totalProfit, unprofitable: reports.filter((report) => report.profit < 0) });
await file({ json: reports }, { name: "profit-report.json" });
```

You do not write these scripts. The model writes them from the definitions of its
tools. Names and arguments follow the
[tool format](tools-and-mcp.md) of the model: with an Anthropic model, the tool that
reads a file is `Read`.

Scripts have no access to files, the network, or modules of their own. TypeScript is
not supported.

- **MCP.** Scripts can call the tools of a server that Lightspeed connects to, which
  is `execution: runtime`, the default. For servers with tools on demand, they use
  `mcp_find_tools` and `mcp_call`.
- **Sub-agents.** `agent_run` waits for the result. `agent_delegate` returns a
  `promise` that a script can wait for with `tools.await`.

## Wait for commands and sub-agents

JavaScript's `await` waits for a tool call. `tools.await` waits for the work behind it,
such as a [command that is still running](../environments/commands.md#continue-with-a-running-command).
This script starts three commands and shows how each of them ended:

```js
const commands = ["npm test", "npm run lint", "npm run build"];
const started = await Promise.all(commands.map((cmd) =>
  tools.exec_command({ cmd, yield_time_ms: 0 })));

// A command that has already ended has no promise. Its result is complete.
const promises = started.flatMap(({ promise }) => promise ? [promise] : []);
const { results } = promises.length ? await tools.await({ promises }) : { results: [] };
text({ started, results });
```

Commands and sub-agents belong to the run, not to the script. If something takes longer
than a script may run, the script returns the promise, and the agent waits for it
afterwards.

## Select the output

The model does not see the results of tool calls inside a script. The script
selects what to show:

| Helper | Purpose |
| --- | --- |
| `text(value)` | Shows a string or a JSON value, such as a summary. |
| `await media(source)` | Shows a supported image or PDF file to the model. |
| `await file(source, options)` | Publishes a file that people can download. |
| `return value` | Returns a final JSON value. |

`source` is a reference to stored content: a tool's file or media descriptor, a full
`sha256:` reference, or a `media:` or `file:` handle. It can also be new content:
`{ text: "..." }`, `{ json: value }`, or `{ bytes: [...] }`. A plain string is always
read as a reference, never as text.

This shows the model an image from a workspace:

```js
const image = await tools.read_file({ path: "/workspace/chart.png" });
await media(image.media);
```

These helpers use ordinary tools, so they count as tool calls.

Variables exist only during one script. To keep data for a later call, save it in a
workspace.

## When a script fails

A failed tool call rejects its promise. The script can handle that with `try` and
`catch`, or with `Promise.allSettled`.

If the script itself fails, the model gets the error, the outcome of each finished
tool call, and the output that was selected before the failure where possible.
Lightspeed does not undo finished calls and does not run the script again. The
model reads the report and decides how to continue.

Calls that the script does not await are cancelled when it ends.

To see what a script did, open the chat with `--tool-details` or use `/details`.
See [Sessions and runs](sessions-and-runs.md#use-the-terminal-chat).
