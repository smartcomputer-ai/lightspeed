// Reads from Temporal's history of a session what one command cost.
import { median } from "./report.mjs";

/** The activity that asks the model. A command takes from the end of one to the end of the next. */
const MODEL_CALL = "llm_generate";

/**
 * `events` is the history as the Temporal CLI prints it. The first `skip` commands do not
 * count. All numbers are medians over the commands that do.
 *
 * Waiting is the time until a worker takes a step up, work is the time until it is done.
 * If steps overlap, their sum can be longer than the command.
 */
export function summarizeHistory(events, { skip = 0 } = {}) {
  const commands = splitCommands(events).slice(skip);
  if (!commands.length) throw new Error(`Temporal's history does not contain two calls of ${MODEL_CALL} after the warm-up.`);
  const middle = (value) => median(commands.map(value));
  const names = [...new Set(commands.flatMap(({ steps }) => steps.map(({ name }) => name)))];
  return {
    commands: commands.length,
    events: middle(({ events: count }) => count),
    activities: middle(({ steps }) => steps.filter(({ kind }) => kind === "activity").length),
    localActivities: middle(({ steps }) => steps.filter(({ kind }) => kind === "local activity").length),
    workflowTasks: middle(({ steps }) => steps.filter(({ kind }) => kind === "workflow task").length),
    waitingMs: middle(({ steps }) => sum(steps, "waitMs")),
    workMs: middle(({ steps }) => sum(steps, "workMs")),
    steps: names.map((name) => {
      const all = commands.flatMap(({ steps }) => steps.filter((step) => step.name === name));
      return {
        name,
        kind: all[0].kind,
        count: middle(({ steps }) => steps.filter((step) => step.name === name).length),
        waitMs: median(all.map(({ waitMs }) => waitMs)),
        workMs: median(all.map(({ workMs }) => workMs)),
      };
    }).sort((left, right) => right.count - left.count),
  };
}

/** One entry for each command: how many events it added, and its finished steps. */
function splitCommands(events) {
  const commands = [];
  const scheduled = new Map();
  let command;
  let task;
  for (const event of events) {
    const at = milliseconds(event.eventTime);
    if (command) command.events += 1;
    const attributes = (name) => event[`${name}EventAttributes`];
    switch (event.eventType) {
      case "EVENT_TYPE_WORKFLOW_TASK_SCHEDULED":
        task = { scheduledAt: at };
        break;
      case "EVENT_TYPE_WORKFLOW_TASK_STARTED":
        if (task) task.startedAt = at;
        break;
      case "EVENT_TYPE_WORKFLOW_TASK_COMPLETED":
        if (task?.startedAt) command?.steps.push(step("workflow task", "(workflow task)", task, at));
        break;
      case "EVENT_TYPE_ACTIVITY_TASK_SCHEDULED":
        scheduled.set(event.eventId, { name: shortName(attributes("activityTaskScheduled").activityType.name), scheduledAt: at });
        break;
      case "EVENT_TYPE_ACTIVITY_TASK_STARTED":
        scheduled.get(attributes("activityTaskStarted").scheduledEventId).startedAt = at;
        break;
      case "EVENT_TYPE_ACTIVITY_TASK_COMPLETED": {
        const activity = scheduled.get(attributes("activityTaskCompleted").scheduledEventId);
        command?.steps.push(step("activity", activity.name, activity, at));
        if (activity.name === MODEL_CALL) {
          if (command) commands.push(command);
          command = { events: 0, steps: [] };
        }
        break;
      }
      case "EVENT_TYPE_MARKER_RECORDED":
        // The time of a local activity is part of the workflow task that runs it.
        if (attributes("markerRecorded").markerName === "core_local_activity") {
          command?.steps.push({ kind: "local activity", name: localActivityName(attributes("markerRecorded")), waitMs: 0, workMs: 0 });
        }
        break;
    }
  }
  return commands;
}

function step(kind, name, { scheduledAt, startedAt }, completedAt) {
  return { kind, name, waitMs: startedAt - scheduledAt, workMs: completedAt - startedAt };
}

function localActivityName({ details }) {
  const payload = details?.data?.payloads?.[0]?.data;
  const marker = payload ? JSON.parse(Buffer.from(payload, "base64").toString()) : {};
  return shortName(marker.activity_type ?? marker.activityType ?? "(local activity)");
}

const shortName = (name) => name.split("::").at(-1);
const sum = (steps, field) => steps.reduce((total, step) => total + step[field], 0);

/** `Date.parse` cuts the time off after milliseconds. Steps are often shorter. */
function milliseconds(time) {
  const [, seconds, fraction = ""] = /^([^.Z]+)(\.\d+)?Z$/.exec(time);
  return Date.parse(`${seconds}Z`) + Number(`0${fraction}`) * 1_000;
}
