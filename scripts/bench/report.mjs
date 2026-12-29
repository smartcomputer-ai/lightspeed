// Numbers and tables of the benchmark.

export function median(values) {
  const sorted = values.toSorted((left, right) => left - right);
  const middle = sorted.length >> 1;
  return sorted.length % 2 ? sorted[middle] : (sorted[middle - 1] + sorted[middle]) / 2;
}

/** The smallest value that at least 90 % of the values do not exceed. */
export function p90(values) {
  return values.toSorted((left, right) => left - right)[Math.ceil(values.length * 0.9) - 1];
}

/**
 * Aligned columns. The first row is the header. Numbers go to the right, and so does
 * everything from the column `rightFrom` on.
 */
export function table(rows, rightFrom = Infinity) {
  const widths = rows[0].map((_, column) => Math.max(...rows.map((row) => String(row[column]).length)));
  const line = (row) => row.map((cell, column) => {
    const right = column >= rightFrom || typeof rows[1]?.[column] === "number";
    return right ? String(cell).padStart(widths[column]) : String(cell).padEnd(widths[column]);
  }).join("  ").trimEnd();
  return [line(rows[0]), widths.map((width) => "-".repeat(width)).join("  "), ...rows.slice(1).map(line)].join("\n");
}

/** Everything that a run of the benchmark found, for the terminal. */
export function formatReport({ temporalSettings, temporalOnDisk, loadAverage, distanceMs, cases, roundTrips, history }) {
  const settings = temporalSettings.length ? temporalSettings.join(", ") : "the server's defaults";
  return [
    `Temporal: ${settings}, database ${temporalOnDisk ? "on disk" : "in memory"}`,
    `Load average during the measurement: ${loadAverage.map((load) => load.toFixed(1)).join(" to ")}`,
    "",
    table([
      ["Case", "API", "Median ms", "p90 ms", "Fastest ms", "Median without the command ms"],
      ...cases.map((each) => [each.name, each.api, Math.round(each.medianMs), Math.round(each.p90Ms), Math.round(Math.min(...each.samplesMs)), Math.round(each.medianMs - each.commandMs)]),
    ]),
    "",
    ...(roundTrips === undefined ? [] : [`${distanceMs} ms in each direction cost ${roundTrips.toFixed(1)} round trips for each command.`, ""]),
    `One short command in Temporal's history, median of ${history.commands}:`,
    `  ${history.activities} activities, ${history.localActivities} local activities, ${history.workflowTasks} workflow tasks, ${history.events} events`,
    `  ${history.waitingMs.toFixed(0)} ms waiting for a worker, ${history.workMs.toFixed(0)} ms work`,
    "",
    table([
      ["Step", "Times", "Waits ms", "Works ms"],
      ...history.steps.map(({ name, count, waitMs, workMs }) => [name, count, Number(waitMs.toFixed(1)), Number(workMs.toFixed(1))]),
    ]),
  ].join("\n");
}
