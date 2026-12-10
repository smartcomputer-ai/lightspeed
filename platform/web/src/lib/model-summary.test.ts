import { expect, it } from "vitest";
import { formatInputTypes, formatModelPrice, formatReleasedAt, formatTokenCount, modelReleaseMs, modelSummary } from "./model-summary";

it("shortens token counts for picker rows", () => {
  expect(formatTokenCount(922_000)).toBe("922k");
  expect(formatTokenCount(1_000_000)).toBe("1M");
  expect(formatTokenCount(1_048_576)).toBe("1.05M");
  expect(formatTokenCount(512)).toBe("512");
});

it("formats catalog prices without arithmetic on them", () => {
  expect(formatModelPrice({ input: "2", output: "10" })).toBe("$2/$10");
  expect(formatModelPrice({ input: "0.044", output: "0.1", cacheRead: "0.011" }, { long: true })).toBe("$0.044/$0.1 per 1M tokens, cached input $0.011");
  expect(formatModelPrice({ cacheRead: "1" })).toBeUndefined();
  expect(formatModelPrice(undefined)).toBeUndefined();
});

it("describes input types, and nothing when unknown", () => {
  expect(formatInputTypes(["text"])).toBe("text only");
  expect(formatInputTypes(["text", "image"])).toBe("images, no PDFs");
  expect(formatInputTypes(["text", "image", "pdf"])).toBe("images and PDFs");
  expect(formatInputTypes(undefined)).toBeUndefined();
});

it("reads release dates as UTC days and prefers them to creation times", () => {
  expect(formatReleasedAt("2026-06-01")).toBe("Jun 2026");
  expect(formatReleasedAt("June 2026")).toBeUndefined();
  expect(modelReleaseMs({ releasedAt: "2026-06-01", createdAtMs: 5 })).toBe(Date.UTC(2026, 5, 1));
  expect(modelReleaseMs({ createdAtMs: 5 })).toBe(5);
  expect(modelReleaseMs({})).toBeUndefined();
});

it("summarizes a model in one line, naming only its limitations", () => {
  expect(modelSummary({ capabilities: { maxInputTokens: 922_000 }, pricing: { input: "2", output: "10" }, inputTypes: ["text", "image", "pdf"] }))
    .toBe("922k input · $2/$10");
  expect(modelSummary({ capabilities: {}, inputTypes: ["text"] })).toBe("text only");
  expect(modelSummary({ capabilities: {} })).toBe("");
});
