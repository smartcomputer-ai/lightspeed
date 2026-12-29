// What the benchmark measures: the tool calls of the model, and how the times are read.

const RESPONSES = "openai:responses";

/**
 * Each case runs in a session of its own. The model repeats `round`, a list of steps,
 * and each step is one answer of the model. A row of the report adds up the first
 * `steps` times of a round, all of them if it names no number. `commandMs` is what the
 * commands themselves take, if that is more than a few milliseconds.
 */
export const CASES = [
  ...[RESPONSES, "openai:completions", "anthropic:messages"].map((api) => ({
    id: `short-${api.replace(":", "-")}`, api, machine: "near",
    rows: [{ name: "Short command" }],
    round: [run(api, "true")],
  })),
  {
    id: "distant", api: RESPONSES, machine: "distant",
    rows: [{ name: "Short command, distant machine" }],
    round: [run(RESPONSES, "true")],
  },
  {
    id: "registered", api: RESPONSES, machine: "registered",
    rows: [{ name: "Short command, machine that registered itself" }],
    round: [run(RESPONSES, "true")],
  },
  {
    id: "three", api: RESPONSES, machine: "near",
    rows: [{ name: "Three times `sleep 1` in one answer", commandMs: 1_000 }],
    round: [run(RESPONSES, "sleep 1", "sleep 1", "sleep 1")],
  },
  {
    id: "output", api: RESPONSES, machine: "near",
    rows: [{ name: "Command with 1 MB of output" }],
    round: [run(RESPONSES, "yes 0123456789 | head -c 1000000")],
  },
  {
    id: "background", api: RESPONSES, machine: "near",
    rows: [
      { name: "Start `sleep 1` with a waiting time of 0 ms", steps: 1 },
      { name: "The same, and read until it has ended", commandMs: 1_000 },
    ],
    round: [
      {
        calls: () => [["exec_command", { cmd: "sleep 1", yield_time_ms: 0 }]],
        check: ([text]) => void runningId(text),
      },
      {
        calls: ([text]) => [["write_stdin", { promise: runningId(text), chars: "", yield_time_ms: 10_000 }]],
        check: succeeded,
      },
    ],
  },
];

/** The case that Temporal's history is read for, and those whose difference is the distance. */
export const NEAR = CASES[0].id;
export const DISTANT = "distant";

function run(api, ...commands) {
  return {
    calls: () => commands.map((command) => api === "anthropic:messages"
      ? ["Bash", { command }]
      : ["exec_command", { cmd: command }]),
    check: succeeded,
  };
}

/** Refuses everything else, because an error can be faster than a command. */
export function succeeded(results) {
  for (const text of results) {
    if (!/exited with code 0\b/.test(text)) throw new Error(`A command did not succeed. The model got:\n${text.slice(0, 2_000)}`);
  }
}

/** The ID of a command that is still running, whatever it looks like. */
export function runningId(text) {
  const id = /Process running as ([^\s,]+)/.exec(text)?.[1];
  if (!id) throw new Error(`The command should still be running. The model got:\n${text.slice(0, 2_000)}`);
  return id;
}

/** The rows of a case, from the times between the model's answers. */
export function caseRows({ id, api, rows, round }, times, warmup) {
  const rounds = Array.from({ length: times.length / round.length }, (_, index) => times.slice(index * round.length, (index + 1) * round.length));
  return rows.map(({ name, steps = round.length, commandMs = 0 }) => ({
    case: id, name, api, commandMs,
    samplesMs: rounds.slice(warmup).map((each) => each.slice(0, steps).reduce((total, time) => total + time, 0)),
  }));
}
