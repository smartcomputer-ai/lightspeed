import assert from "node:assert/strict";
import test from "node:test";
import { summarizeHistory } from "./history.mjs";

/** Builds a history in which every step takes a known time. */
function historyBuilder() {
  const events = [];
  let now = 0;
  const add = (type, attributes = {}, after = 0) => {
    now += after;
    const eventTime = `2026-01-01T00:00:${(now / 1_000).toFixed(9).padStart(12, "0")}Z`;
    events.push({ eventId: String(events.length + 1), eventTime, eventType: `EVENT_TYPE_${type}`, ...attributes });
    return String(events.length);
  };
  return {
    events,
    activity(name, waitMs, workMs) {
      const scheduledEventId = add("ACTIVITY_TASK_SCHEDULED", { activityTaskScheduledEventAttributes: { activityType: { name: `WorkflowActivities::${name}` } } });
      add("ACTIVITY_TASK_STARTED", { activityTaskStartedEventAttributes: { scheduledEventId } }, waitMs);
      add("ACTIVITY_TASK_COMPLETED", { activityTaskCompletedEventAttributes: { scheduledEventId } }, workMs);
    },
    workflowTask(waitMs, workMs) {
      add("WORKFLOW_TASK_SCHEDULED");
      add("WORKFLOW_TASK_STARTED", {}, waitMs);
      add("WORKFLOW_TASK_COMPLETED", {}, workMs);
    },
    marker(markerName, data) {
      const details = { data: { payloads: [{ data: Buffer.from(JSON.stringify(data)).toString("base64") }] } };
      add("MARKER_RECORDED", { markerRecordedEventAttributes: { markerName, details } });
    },
  };
}

test("a command is everything between two calls of the model", () => {
  const history = historyBuilder();
  history.activity("prepare", 100, 100);
  history.activity("llm_generate", 1, 1);
  for (const waitMs of [500, 50, 50]) { // The first command is slower and does not count.
    history.workflowTask(1, 2);
    history.marker("core_patch", { id: "something" });
    history.marker("core_local_activity", { activity_type: "WorkflowActivities::append_events" });
    history.activity("tool_invoke_call", waitMs, 10.5);
    history.workflowTask(1, 2);
    history.activity("llm_generate", 0.5, 4);
  }
  history.activity("append_events", 100, 100);

  const { steps, ...summary } = summarizeHistory(history.events, { skip: 1 });
  for (const field of ["waitingMs", "workMs"]) summary[field] = Number(summary[field].toFixed(3));
  assert.deepEqual(summary, {
    commands: 2, events: 14, activities: 2, localActivities: 1, workflowTasks: 2, waitingMs: 52.5, workMs: 18.5,
  });
  const tool = steps.find(({ name }) => name === "tool_invoke_call");
  assert.equal(tool.count, 1);
  assert.equal(tool.waitMs.toFixed(3), "50.000");
  assert.equal(tool.workMs.toFixed(3), "10.500");
  assert.equal(steps.find(({ name }) => name === "append_events").kind, "local activity");
});

test("a history without commands is an error", () => {
  const history = historyBuilder();
  history.activity("llm_generate", 1, 1);
  assert.throws(() => summarizeHistory(history.events), /does not contain/);
});
