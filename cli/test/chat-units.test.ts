import type { InteractionView, ModelListResponse, SkillCatalogView } from "@lightspeed-ai/sdk";
import { describe, expect, it } from "vitest";
import { answerValues } from "../src/chat/answers.js";
import { CommandCompletions, parseCommand } from "../src/chat/commands.js";
import { effortChoices, modelChoices, responseChoices, tokenChoices } from "../src/chat/pickers.js";
import { chatSettings, defaultConfig, parseEffort, parseMaxTokens, runConfig } from "../src/chat/settings.js";
import { skillMessage } from "../src/chat/skills.js";
import { checkSessionId, newSessionId } from "../src/chat/session.js";
import { clean, duration, elapsed, hanging } from "../src/chat/ui/text.js";

describe("settings", () => {
  it("prefers flags to the environment and leaves out what nobody chose", () => {
    const env = { LIGHTSPEED_CHAT_REASONING_EFFORT: "high", LIGHTSPEED_CHAT_MAX_TOKENS: "4096" };
    expect(chatSettings({}, {})).toEqual({ webSearch: true, webFetch: true, bare: false });
    expect(chatSettings({}, env)).toMatchObject({ effort: "high", maxTokens: 4096 });
    expect(chatSettings({ effort: "low", maxTokens: "100" }, env)).toMatchObject({ effort: "low", maxTokens: 100 });
    expect(chatSettings({ effort: "default" }, env)).not.toHaveProperty("effort");
    expect(() => chatSettings({ model: "m" }, {})).toThrow("belong together");
  });

  it("reads effort and token limits as people write them", () => {
    expect(["", " Default ", "off", "MED", "xhigh"].map(parseEffort)).toEqual([undefined, undefined, "none", "medium", "xhigh"]);
    expect(() => parseEffort("very high")).toThrow("Invalid effort");
    expect(["", "none", "2048"].map(parseMaxTokens)).toEqual([undefined, undefined, 2048]);
    for (const value of ["0", "-1", "1.5", "lots"]) expect(() => parseMaxTokens(value), value).toThrow("Invalid token limit");
  });

  it("grants files, web and timers, or nothing at all", () => {
    const model = (apiKind: string) => ({ provider: "p", apiKind, model: "m" });
    const config = (flags = {}, onEnvironment = false) => defaultConfig(chatSettings(flags, {}), onEnvironment);
    expect(config()).toEqual({ workspaces: { instructions: true }, tools: { timers: true, webFetch: true, webSearch: {} } });
    expect(config({}, true)).toMatchObject({ environmentUse: { access: "exec", instructions: true, skills: true } });
    expect(config({}, true)).not.toHaveProperty("workspaces");
    expect(config({ bare: true, effort: "high" })).toEqual({});
    // Only these providers host a search.
    expect(config(model("openai:completions")).tools).toEqual({ timers: true, webFetch: true });
    expect(config(model("anthropic:messages"))).toMatchObject({ model: { providerId: "p", apiKind: "anthropic:messages", model: "m" }, tools: { webSearch: {} } });
    expect(config({ webFetch: false, webSearch: false }).tools).toEqual({ timers: true });
  });

  it("sends with a run only what somebody chose", () => {
    expect(runConfig(chatSettings({}, {}))).toBeUndefined();
    expect(runConfig(chatSettings({ provider: "p", apiKind: "k", model: "m", effort: "high", maxTokens: "9" }, {}))).toEqual({ model: { providerId: "p", apiKind: "k", model: "m" }, options: { reasoningEffort: "high", maxOutputTokens: 9 } });
  });
});

describe("commands", () => {
  it("tells commands from messages", () => {
    expect(parseCommand("hello")).toBeUndefined();
    expect(parseCommand("/tmp/file is broken")).toBeUndefined();
    expect(parseCommand("/")).toBeUndefined();
    expect(parseCommand(" /Model  gpt x ")).toMatchObject({ command: { name: "model" }, args: "gpt x" });
    expect(parseCommand("/stop")).toMatchObject({ command: { name: "interrupt" }, args: "" });
    expect(parseCommand("/steer two\nlines")).toMatchObject({ args: "two\nlines" });
    expect(() => parseCommand("/modle")).toThrow("Unknown command /modle");
  });

  it("completes names and aliases only while the name is typed on the first line", async () => {
    const completions = new CommandCompletions();
    const names = async (line: string, row = 0) => (await completions.getSuggestions([line], row, line.length))?.items.map(({ value }) => value);
    expect(await names("/s")).toEqual(expect.arrayContaining(["sessions", "skill", "steer", "stats", "status", "interrupt"]));
    expect(await names("/model g")).toBeUndefined();
    expect(await names("see /mo")).toBeUndefined();
    expect(await names("/mo", 1)).toBeUndefined();
    expect(completions.applyCompletion(["/mo"], 0, 3, { value: "model", label: "" }, "/mo")).toEqual({ lines: ["/model "], cursorLine: 0, cursorCol: 7 });
  });
});

describe("answers", () => {
  const question = (input: unknown, more: unknown[] = []) => ({ kind: "input", fields: [{ id: "f", input }, ...more] }) as unknown as InteractionView;
  const choice = { type: "choice", options: [{ value: "eu", label: "Europe" }, { value: "us" }] };

  it("reads a line as the field's type", () => {
    expect(answerValues(question({ type: "text" }), " free text ")).toEqual({ f: "free text" });
    expect(answerValues(question({ type: "boolean" }), "Y")).toEqual({ f: true });
    expect(answerValues(question({ type: "number" }), "2.5")).toEqual({ f: 2.5 });
    expect(answerValues(question(choice), "europe")).toEqual({ f: "eu" });
    expect(answerValues(question({ ...choice, multiple: true }), "US, Europe")).toEqual({ f: ["us", "eu"] });
    expect(answerValues(question({ ...choice, allowOther: true }), "Mars")).toEqual({ f: "Mars" });
  });

  it("refuses what the question does not allow", () => {
    expect(() => answerValues(question(choice), "Mars")).toThrow("Europe, us");
    expect(() => answerValues(question({ type: "boolean" }), "maybe")).toThrow("yes or no");
    expect(() => answerValues(question({ type: "number" }), "ten")).toThrow("number");
    expect(() => answerValues(question({ type: "text" }), "  ")).toThrow("empty");
    expect(() => answerValues(question({ type: "text" }, [{ id: "g", input: { type: "text" } }]), "x")).toThrow("session/interactions/respond");
  });

  it("offers the ways to respond that fit", () => {
    const labels = (interaction: InteractionView) => responseChoices(interaction).map(({ label }) => label);
    expect(labels({ kind: "approval" } as InteractionView)).toEqual(["Approve", "Reject"]);
    expect(labels(question({ type: "boolean" }))).toEqual(["Yes", "No", "Dismiss"]);
    expect(labels(question(choice))).toEqual(["Europe", "us", "Dismiss"]);
    expect(labels(question({ ...choice, multiple: true }))).toEqual(["Write an answer", "Dismiss"]);
    expect(responseChoices(question({ type: "text" }, [{ id: "g", input: { type: "text" } }]))[0]).toHaveProperty("disabled");
  });
});

describe("pickers", () => {
  const model = (name: string, capabilities = {}, defaults = {}) => ({ providerId: "p", apiKind: "k", model: name, displayName: name, capabilities, defaults });
  const current = { providerId: "p", apiKind: "k", model: "a" };
  const list = { models: [model("a", { reasoningEfforts: ["low"], maxOutputTokens: 3000 }, { reasoningEffort: "low" }), { ...model("b"), providerId: "other" }], apiKinds: [{ apiKind: "k", reasoningEfforts: ["low", "max"] }] } as unknown as ModelListResponse;

  it("keeps a choice that the provider does not list", () => {
    expect(modelChoices(list, current).map(({ label }) => label)).toEqual(["a"]);
    expect(modelChoices(list, { ...current, model: "secret" })).toMatchObject([{ label: "secret", current: true }, { label: "a", current: false }]);
    expect(effortChoices(list, current, "odd").map(({ label }) => label)).toEqual(["default", "low", "odd"]);
    expect(effortChoices(list, { ...current, model: "secret" }, undefined).map(({ label }) => label)).toEqual(["default", "low", "max"]);
    expect(tokenChoices(list, current, 500).map(({ label }) => label)).toEqual(["default", "500", "1024", "2048", "3000"]);
  });
});

describe("skills", () => {
  const skill = (id: string, more = {}) => ({ skillId: id, name: "Notes", description: "", enabled: true, location: { skillDocPath: "/s/SKILL.md", skillDirPath: "/s" }, ...more });
  const catalog = (skills: unknown[], more = {}) => ({ availability: "available", source: { type: "vfs" }, skills, warnings: [], ...more }) as unknown as SkillCatalogView;

  it("points the agent at the instructions, wherever they are", () => {
    expect(skillMessage([catalog([skill("a")])], "a")).toBe('Use the "Notes" skill ("a"). Read its SKILL.md through the VFS file tool at "/s/SKILL.md" before following its instructions. Resolve supporting files relative to the VFS directory "/s".');
    expect(skillMessage([catalog([skill("a")], { source: { type: "environment", environmentId: "dev" } })], "a")).toContain('on environment "dev"');
  });

  it("refuses unknown, ambiguous and unusable skills", () => {
    expect(() => skillMessage([], "a")).toThrow("not available");
    expect(() => skillMessage([catalog([skill("a")]), catalog([skill("a")])], "a")).toThrow("more than one");
    expect(() => skillMessage([catalog([skill("a", { enabled: false })])], "a")).toThrow("disabled");
    expect(() => skillMessage([catalog([skill("a")], { availability: "unavailable" })], "a")).toThrow("unavailable");
  });
});

describe("text", () => {
  it("removes what could control the terminal and keeps lines", () => {
    expect(clean("a\x1b[31mb\x1b[0m\r\nc\td\x07\x1b]8;;http://x\x07link\x9b2J")).toBe("ab\nc    dlink2J");
  });

  it("aligns wrapped lines behind the marker", () => {
    expect(hanging("> ", "one two three", 9)).toEqual(["> one two", "  three"]);
  });

  it("writes durations short", () => {
    expect([12, 1_234, 75_000, 3_720_000].map(duration)).toEqual(["12ms", "1.2s", "1m 15s", "1h 2m"]);
    expect([0, 1_999, 75_000].map(elapsed)).toEqual(["0s", "1s", "1m 15s"]);
  });
});

it("makes and checks session IDs", () => {
  expect(newSessionId()).not.toBe(newSessionId());
  expect(newSessionId(true)).toMatch(/^session_ext_/);
  expect(checkSessionId(newSessionId())).toMatch(/^session_/);
  for (const id of ["", "-a", "a/b", "x".repeat(129)]) expect(() => checkSessionId(id)).toThrow("Invalid session ID");
});
