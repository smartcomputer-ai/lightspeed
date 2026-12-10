import { expect, it } from "vitest";
import { defaultModelChoiceLabel, resolveCreationModel } from "./model-defaults";

const universe = { providerId: "openai", apiKind: "openai:responses", model: "universe-model" };

it("resolves a new session's model from the universe default last", () => {
  const explicit = { ...universe, model: "explicit" };
  const profile = { ...universe, model: "profile" };
  const defaults = { revision: 1, agentRun: universe };
  expect(resolveCreationModel(explicit, profile, defaults)).toEqual({ model: explicit, source: "Session model" });
  expect(resolveCreationModel(null, profile, defaults)).toEqual({ model: profile, source: "Profile model" });
  expect(resolveCreationModel(null, null, defaults)).toEqual({ model: universe, source: "Universe default" });
  expect(resolveCreationModel(null, null, { revision: 0 })).toEqual({ model: null, source: "Universe default" });
});

it("labels the unset-model choice with the universe default", () => {
  expect(defaultModelChoiceLabel({ revision: 1, agentRun: universe })).toBe("Universe default · OpenAI · universe-model");
  expect(defaultModelChoiceLabel({ revision: 1, agentRun: null })).toBe("Universe default");
  expect(defaultModelChoiceLabel(undefined)).toBe("Universe default");
});
