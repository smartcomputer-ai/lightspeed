// @vitest-environment jsdom
import { act, createElement, type ReactNode } from "react";
import { createRoot } from "react-dom/client";
import { renderToString } from "react-dom/server";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { InteractionFieldView, InteractionView } from "@lightspeed-ai/sdk";
import type { TranscriptQuestion } from "@/lib/sessions/transcript";
import {
  InteractionCards,
  InteractionResponseContext,
  QuestionRow,
  interactionValues,
  type InteractionResponder,
} from "./interaction-cards";

Object.assign(globalThis, { IS_REACT_ACT_ENVIRONMENT: true });

const approval: InteractionView = {
  interactionId: "interaction_1", runId: "run_1", kind: "approval", blocking: true, requestedAtMs: 0,
  subject: {
    kind: "mcpToolCall", argumentsPreview: '{"query":"report"}', argumentsRef: "blob",
    serverId: "server", serverLabel: "Finance", toolName: "read_report",
  },
};

/// The runtime presents every question with the question as its message,
/// including Codex's async questions, whose own message is boilerplate.
function question(fields: InteractionFieldView[], blocking = false, message = "Which pattern should I test?"): InteractionView {
  return {
    interactionId: "interaction_2", runId: "run_1", kind: "input", blocking, requestedAtMs: 0,
    subject: { kind: "question", message }, fields,
  };
}

const askUser = question([{ id: "answer", title: "Which pattern should I test?", input: {
  type: "choice", allowOther: true, options: [{ value: "glider", label: "Glider" }, { value: "blinker" }],
} }]);

function row(interaction: InteractionView, settled: Partial<TranscriptQuestion> = {}): TranscriptQuestion {
  return { kind: "question", key: `interaction-${interaction.interactionId}`, runId: interaction.runId, interaction, status: "open", ...settled };
}

let root: ReturnType<typeof createRoot> | undefined;
let container: HTMLDivElement | undefined;
afterEach(async () => {
  await act(async () => root?.unmount());
  container?.remove();
  root = undefined;
});

function withResponder(responder: Partial<InteractionResponder>, child: ReactNode) {
  return createElement(InteractionResponseContext.Provider, {
    value: { responding: null, error: null, responded: new Map(), ...responder },
  }, child);
}

async function mount(child: ReactNode, responder: Partial<InteractionResponder> = {}) {
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
  const onRespond = vi.fn();
  const render = (next: ReactNode, more: Partial<InteractionResponder> = {}) =>
    act(async () => root!.render(withResponder({ onRespond, ...responder, ...more }, next)));
  await render(child);
  return { container, onRespond, render };
}

function buttonNamed(scope: HTMLElement, name: string): HTMLButtonElement {
  const button = [...scope.querySelectorAll("button")].find((item) =>
    item.textContent?.trim() === name || item.getAttribute("aria-label") === name);
  if (!button) throw new Error(`no button named ${name}`);
  return button;
}

async function typeInto(field: HTMLInputElement | HTMLTextAreaElement, value: string) {
  const prototype = field instanceof HTMLTextAreaElement ? HTMLTextAreaElement.prototype : HTMLInputElement.prototype;
  await act(async () => {
    Object.getOwnPropertyDescriptor(prototype, "value")!.set!.call(field, value);
    field.dispatchEvent(new Event("input", { bubbles: true }));
  });
}

async function click(element: HTMLElement) {
  await act(async () => element.click());
}

describe("approval cards", () => {
  it("preserves pending approval details without offering decisions to readers", () => {
    const card = document.createElement("div");
    card.innerHTML = renderToString(createElement(InteractionCards, { interactions: [approval] }));
    expect(card.textContent).toContain("read_report");
    expect(card.textContent).toContain("Waiting for the session controller to decide.");
    expect(card.textContent).toContain("Arguments preview");
    expect(card.querySelector("pre code")?.textContent).toBe('{"query":"report"}');
    expect([...card.querySelectorAll("button")].map((button) => button.getAttribute("aria-label"))).toEqual(["Copy"]);
  });

  it("shows a harness permission and its advertised options", () => {
    const html = renderToString(withResponder({ onRespond: () => {} }, createElement(InteractionCards, {
      interactions: [{ ...approval, subject: { kind: "externalAgent", title: "Read the repository?", options: ["Allow once", "Reject once"] } }],
    })));
    expect(html).toContain("Read the repository?");
    expect(html).toContain("Allow once / Reject once");
    expect(html).toContain("<button");
  });

  it("approves and rejects as accept and decline", async () => {
    const { container, onRespond } = await mount(createElement(InteractionCards, { interactions: [approval] }));
    await click(buttonNamed(container, "Approve"));
    await click(buttonNamed(container, "Reject"));
    expect(onRespond.mock.calls).toEqual([["interaction_1", "accept"], ["interaction_1", "decline"]]);
  });

  it("draws an open question the loaded history does not hold as a row in the tail", () => {
    const html = renderToString(createElement(InteractionCards, { interactions: [askUser] }));
    expect(html).toContain('data-question-row="interaction_2"');
    expect(html).toContain("Which pattern should I test?");
  });
});

describe("open question rows", () => {
  it("shows a question to readers without answer controls", () => {
    const html = renderToString(createElement(QuestionRow, { entry: row(askUser) }));
    expect(html).toContain("Which pattern should I test?");
    expect(html).toContain("Glider / blinker");
    expect(html).toContain("Waiting for the session controller to answer.");
    expect(html).not.toContain("<button");
    expect(html).not.toContain("The agent keeps working");
  });

  it("asks its question once and says the agent keeps working", async () => {
    const { container } = await mount(createElement(QuestionRow, { entry: row(askUser) }));
    // The field's title repeats the question, so it is not shown again.
    expect(container.textContent?.split("Which pattern should I test?").length).toBe(2);
    expect(container.textContent).toContain("The agent keeps working; your answer continues the conversation.");
  });

  it("labels a field whose title differs from the question, as Claude's short header", async () => {
    const claude = question([{ id: "question_0", title: "Test pick", input: {
      type: "choice", allowOther: true, options: [{ value: "Option A" }, { value: "Option B" }],
    } }], true, "Which option should I test?");
    const { container } = await mount(createElement(QuestionRow, { entry: row(claude) }));
    expect(container.textContent).toContain("Which option should I test?");
    expect(container.textContent).toContain("Test pick");
    expect(container.textContent).toContain("Option A");
    expect(container.textContent).toContain("Decline");
  });

  it("asks the interaction's own question when no field has a title", async () => {
    const plain = { ...askUser, subject: { kind: "question" as const, message: "Pick one" },
      fields: [{ id: "answer", input: { type: "text" as const } }] };
    const { container } = await mount(createElement(QuestionRow, { entry: row(plain, {}) }));
    expect(container.textContent).toContain("Pick one");
  });

  it("answers a single choice with one click or in the responder's own words", async () => {
    const { container, onRespond } = await mount(createElement(QuestionRow, { entry: row(askUser) }));
    await click(buttonNamed(container, "Glider"));
    expect(onRespond).toHaveBeenLastCalledWith("interaction_2", "accept", { answer: "glider" });

    const own = container.querySelector<HTMLInputElement>('input[aria-label="Answer in your own words"]')!;
    expect(own.placeholder).toBe("or answer in your own words");
    expect(buttonNamed(container, "Send answer").disabled).toBe(true);
    await typeInto(own, "  Gosper glider gun ");
    await click(buttonNamed(container, "Send answer"));
    expect(onRespond).toHaveBeenLastCalledWith("interaction_2", "accept", { answer: "Gosper glider gun" });
  });

  it("offers no free text when the choice does not allow it", async () => {
    const closed = question([{ id: "answer", input: { type: "choice", options: [{ value: "yes" }, { value: "no" }] } }]);
    const { container } = await mount(createElement(QuestionRow, { entry: row(closed) }));
    expect(container.querySelector("input")).toBeNull();
    expect(buttonNamed(container, "yes")).toBeTruthy();
  });

  it("answers free text on Enter in a line that grows", async () => {
    const text = question([{ id: "answer", title: "What should I name it?", input: { type: "text" } }]);
    const { container, onRespond } = await mount(createElement(QuestionRow, { entry: row(text) }));
    const field = container.querySelector("textarea")!;
    expect(field.rows).toBe(1);
    await typeInto(field, "Conway");
    await act(async () => { field.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true })); });
    expect(onRespond).toHaveBeenLastCalledWith("interaction_2", "accept", { answer: "Conway" });
  });

  it("dismisses a question that does not block and declines one that does", async () => {
    const { container, onRespond, render } = await mount(createElement(QuestionRow, { entry: row(askUser) }));
    await click(buttonNamed(container, "Dismiss"));
    expect(onRespond).toHaveBeenLastCalledWith("interaction_2", "decline");
    await render(createElement(QuestionRow, { entry: row(question(askUser.fields!, true)) }));
    expect(buttonNamed(container, "Decline")).toBeTruthy();
    expect(container.textContent).not.toContain("The agent keeps working");
  });

  it("locks while a response is in flight and shows its error", async () => {
    const { container } = await mount(createElement(QuestionRow, { entry: row(askUser) }), {
      responding: { interactionId: "interaction_2", action: "accept" },
      error: { interactionId: "interaction_2", message: "interaction already settled" },
    });
    expect(buttonNamed(container, "Glider").disabled).toBe(true);
    expect(buttonNamed(container, "Dismiss").disabled).toBe(true);
    expect(container.textContent).toContain("interaction already settled");
  });

  it("answers a form with each field type", async () => {
    const form = question([
      { id: "pattern", title: "Pattern", required: true, input: {
        type: "choice", allowOther: true, options: [{ value: "glider" }, { value: "blinker" }],
      } },
      { id: "sizes", title: "Sizes", input: { type: "choice", multiple: true, allowOther: true, options: [{ value: "small" }, { value: "large" }] } },
      { id: "steps", title: "Steps", input: { type: "number", integer: true, minimum: 1, maximum: 100 } },
      { id: "notes", title: "Notes", input: { type: "text" } },
      { id: "wrap", title: "Wrap edges", input: { type: "boolean" } },
    ]);
    const { container, onRespond } = await mount(createElement(QuestionRow, { entry: row(form) }));
    // The question leads; each field is labelled with its title.
    expect(container.textContent).toContain("Which pattern should I test?");
    expect(container.textContent).toContain("Wrap edges");
    const submit = buttonNamed(container, "Submit");
    expect(submit.disabled).toBe(true);

    await typeInto(container.querySelector<HTMLInputElement>('input[aria-label="Pattern: other"]')!, "Pulsar");
    const other = container.querySelector<HTMLInputElement>('input[type="radio"][aria-label="Other"]')!;
    expect(other.checked).toBe(true);
    await click(container.querySelector<HTMLInputElement>('input[type="radio"]:not([aria-label])')!);
    expect(other.checked).toBe(false);

    await click(container.querySelector<HTMLElement>('[role="checkbox"]')!);
    await typeInto(container.querySelector<HTMLInputElement>('input[aria-label="Sizes: other"]')!, "huge");
    const steps = container.querySelector<HTMLInputElement>('input[type="number"]')!;
    await typeInto(steps, "1000");
    expect(container.textContent).toContain("Enter a whole number from 1 to 100.");
    expect(submit.disabled).toBe(true);
    await typeInto(steps, "12");
    await typeInto(container.querySelector("textarea")!, "Run it twice");
    await click(container.querySelector<HTMLElement>('[role="checkbox"][aria-label="Wrap edges"]')!);

    expect(submit.disabled).toBe(false);
    await click(submit);
    expect(onRespond).toHaveBeenLastCalledWith("interaction_2", "accept", {
      pattern: "glider", sizes: ["small", "huge"], steps: 12, notes: "Run it twice", wrap: true,
    });
  });
});

describe("settled question rows", () => {
  const settledAtMs = Date.now() - 5 * 60_000;

  it("collapses an answer to one line with the option's label, and opens to every option with the chosen one", async () => {
    const { container } = await mount(createElement(QuestionRow, {
      entry: row(askUser, { status: "answered", values: { answer: "glider" }, note: "Start small", settledAtMs }),
    }));
    expect(container.querySelector("section")).toBeNull();
    const line = container.querySelector<HTMLButtonElement>("button[aria-expanded]")!;
    expect(line.textContent).toContain("Which pattern should I test?");
    expect(line.textContent).toContain("→ Glider");
    expect(container.textContent).toContain("5m ago");
    expect(container.textContent).not.toContain("blinker");

    await click(line);
    const chosen = [...container.querySelectorAll("li[aria-current]")].map((item) => item.textContent);
    expect(chosen).toEqual(["Glider"]);
    expect(container.textContent).toContain("blinker");
    expect(container.textContent).toContain("Note: Start small");
  });

  it("shows an own answer apart from the options", async () => {
    const { container } = await mount(createElement(QuestionRow, {
      entry: row(askUser, { status: "answered", values: { answer: "Pulsar" }, settledAtMs }),
    }));
    expect(container.textContent).toContain("→ Pulsar");
    await click(container.querySelector<HTMLButtonElement>("button[aria-expanded]")!);
    expect(container.textContent).toContain("Own answer: Pulsar");
  });

  it("shows the first answer and how many more for a form", () => {
    const form = question([
      { id: "pattern", title: "Pattern", input: { type: "choice", options: [{ value: "glider", label: "Glider" }] } },
      { id: "wrap", title: "Wrap edges", input: { type: "boolean" } },
      { id: "sizes", title: "Sizes", input: { type: "choice", multiple: true, options: [{ value: "s", label: "Small" }, { value: "l", label: "Large" }] } },
    ]);
    const html = renderToString(createElement(QuestionRow, {
      entry: row(form, { status: "answered", values: { pattern: "glider", wrap: false, sizes: ["s", "l"] }, settledAtMs }),
    }));
    expect(html).toContain("Pattern");
    expect(html).toContain("→ Glider +2");
  });

  it.each([["dismissed", "dismissed"], ["expired", "no answer"]] as const)("marks a %s question", (status, label) => {
    const html = renderToString(createElement(QuestionRow, { entry: row(askUser, { status, settledAtMs }) }));
    expect(html).toContain("Which pattern should I test?");
    expect(html).toContain(label);
    expect(html).not.toContain("→");
  });

  it("settles at once from a response this page sent", async () => {
    const { container } = await mount(createElement(QuestionRow, { entry: row(askUser) }), {
      responded: new Map([["interaction_2", { action: "accept", values: { answer: "blinker" }, atMs: Date.now() }]]),
    });
    expect(container.textContent).toContain("→ blinker");
    expect(container.querySelector("section")).toBeNull();
  });
});

describe("interactionValues", () => {
  it("leaves out empty answers and names missing required fields", () => {
    const fields: InteractionFieldView[] = [
      { id: "answer", required: true, input: { type: "text" } },
      { id: "count", input: { type: "number" } },
      { id: "flag", input: { type: "boolean" } },
    ];
    expect(interactionValues(fields, { answer: "  " }, {})).toEqual({
      values: { flag: false }, missing: ["answer"], invalid: [],
    });
    expect(interactionValues(fields, { answer: "x", count: "1.5" }, {}).values).toEqual({ answer: "x", count: 1.5, flag: false });
  });
});
