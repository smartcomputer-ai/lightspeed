import { describe, expect, it } from "vitest";
import { computeSharedVaults, nameList, sharedVaultsWithTemplate, templateVaultChoices, templateVaultsOf, type TemplateVaults, type VaultChoice, type VaultRule, type VaultState } from "./vault-attachments.js";
import type { ManagedUniverse } from "./universe-reach.js";

const vaults = new Map(["alpha", "beta", "gamma", "delta", "epsilon", "zeta"].map((handle, index) => [`v${index}-${handle}`, { handle }]));
const [alpha, beta, gamma, delta, epsilon, zeta] = [...vaults.keys()] as [string, string, string, string, string, string];
const research = { organizationId: "research", personal: false };
const personal = { organizationId: "personal-ada", personal: true };
const other = { organizationId: "other", personal: false };

function rule(vaultId: string, scope: VaultRule["scope"], mode: VaultRule["mode"], options: { organizationId?: string; position?: number } = {}): VaultRule {
  return { vaultId, scope, mode, organizationId: options.organizationId ?? null, position: options.position ?? 0 };
}

describe("where a rule reaches", () => {
  it.each([
    ["deployment", undefined, [true, true, true]],
    ["organization", "research", [true, false, false]],
    ["personalOrganizations", undefined, [false, true, false]],
  ] as const)("a required %s rule reaches exactly its universes", (scope, organizationId, expected) => {
    const rules = [rule(alpha, scope, "required", { organizationId })];
    expect([research, personal, other].map(universe => computeSharedVaults(rules, [], universe, vaults).list.length === 1)).toEqual(expected);
  });

  it.each(["deployment", "organization", "personalOrganizations"] as const)("an offered %s rule attaches nothing until the universe chooses it", scope => {
    const universe = scope === "personalOrganizations" ? personal : research;
    const rules = [rule(alpha, scope, "offered", { organizationId: scope === "organization" ? "research" : undefined })];
    expect(computeSharedVaults(rules, [], universe, vaults)).toEqual({ list: [], entries: [{ vaultId: alpha, mode: "offered", scope, chosen: false, attached: false, position: null, templates: [] }], denied: [] });
    expect(computeSharedVaults(rules, [{ vaultId: alpha, position: 0 }], universe, vaults)).toEqual({ list: [alpha], entries: [{ vaultId: alpha, mode: "offered", scope, chosen: true, attached: true, position: 1, templates: [] }], denied: [] });
    expect(computeSharedVaults(rules, [{ vaultId: alpha, position: 0 }], other, vaults).list).toEqual(scope === "deployment" ? [alpha] : []);
  });
});

describe("a universe's shared vaults", () => {
  it("makes a vault required when any reaching rule requires it, with the most specific scope of that mode", () => {
    const rules = [rule(alpha, "organization", "offered", { organizationId: "research" }), rule(alpha, "deployment", "required"), rule(alpha, "personalOrganizations", "required")];
    expect(computeSharedVaults(rules, [], research, vaults).entries).toEqual([{ vaultId: alpha, mode: "required", scope: "deployment", chosen: false, attached: true, position: 1, templates: [] }]);
    expect(computeSharedVaults(rules, [], personal, vaults).entries[0]).toMatchObject({ mode: "required", scope: "personalOrganizations" });
  });

  it("orders chosen vaults first, then required ones by organization, personal and deployment scope, position, handle and id", () => {
    const rules = [
      rule(alpha, "deployment", "required", { position: 1 }),
      rule(beta, "deployment", "required"),
      rule(gamma, "organization", "required", { organizationId: "personal-ada", position: 5 }),
      rule(delta, "personalOrganizations", "required"),
      rule(epsilon, "deployment", "offered"),
      rule(zeta, "organization", "offered", { organizationId: "personal-ada" }),
    ];
    const result = computeSharedVaults(rules, [{ vaultId: epsilon, position: 1 }, { vaultId: zeta, position: 0 }], personal, vaults);
    expect(result.list).toEqual([zeta, epsilon, gamma, delta, beta, alpha]);
    expect(result.entries.map(entry => entry.position)).toEqual([1, 2, 3, 4, 5, 6]);
    // Equal positions fall back to the handle, then the id.
    const tied = computeSharedVaults([rule(beta, "deployment", "required"), rule(alpha, "deployment", "required")], [], research, vaults);
    expect(tied.list).toEqual([alpha, beta]);
    const sameHandle = new Map([["b", { handle: "same" }], ["a", { handle: "same" }]]);
    expect(computeSharedVaults([rule("b", "deployment", "required"), rule("a", "deployment", "required")], [], research, sameHandle).list).toEqual(["a", "b"]);
  });

  it("lists offered vaults not chosen after the attached ones, by handle", () => {
    const rules = [rule(gamma, "deployment", "offered"), rule(beta, "deployment", "offered"), rule(alpha, "deployment", "required")];
    expect(computeSharedVaults(rules, [], research, vaults).entries.map(entry => [entry.vaultId, entry.attached])).toEqual([[alpha, true], [beta, false], [gamma, false]]);
  });

  it("ignores stale choices, and a choice of a now-required vault without listing it twice", () => {
    const rules = [rule(alpha, "deployment", "required"), rule(beta, "organization", "offered", { organizationId: "other" })];
    const result = computeSharedVaults(rules, [{ vaultId: alpha, position: 0 }, { vaultId: beta, position: 1 }, { vaultId: gamma, position: 2 }], research, vaults);
    expect(result.list).toEqual([alpha]);
    expect(result.entries).toEqual([{ vaultId: alpha, mode: "required", scope: "deployment", chosen: false, attached: true, position: 1, templates: [] }]);
  });

  it("leaves out a vault the runtime no longer has", () => {
    expect(computeSharedVaults([rule("gone", "deployment", "required"), rule(alpha, "deployment", "required")], [], research, vaults).list).toEqual([alpha]);
  });

  it("computes a list longer than the limit, which callers refuse", () => {
    const many = new Map(Array.from({ length: 8 }, (_, index) => [`v${index}`, { handle: `h${index}` }]));
    expect(computeSharedVaults([...many.keys()].map(vaultId => rule(vaultId, "deployment", "required")), [], research, many).list).toHaveLength(8);
  });
});

function template(templateId: string, vaultReferences: string[]): TemplateVaults {
  return { templateId, handle: `${templateId}-handle`, displayName: null, vaults: vaultReferences };
}
const shown = (templateId: string) => ({ templateId, handle: `${templateId}-handle`, displayName: null });

describe("the vaults of installed templates", () => {
  it("attaches the offered vaults they list between the chosen and required ones, in link order and once each", () => {
    const rules = [rule(alpha, "deployment", "offered"), rule(beta, "deployment", "offered"), rule(gamma, "deployment", "offered"), rule(delta, "deployment", "required")];
    // By handle or by id in any case; a chosen vault stays in the chosen part, a required one in the required part.
    const result = computeSharedVaults(rules, [{ vaultId: gamma, position: 0 }], research, vaults, [template("t1", ["beta", gamma]), template("t2", [alpha.toUpperCase(), "beta", "delta"])]);
    expect(result.list).toEqual([gamma, beta, alpha, delta]);
    expect(result.denied).toEqual([]);
    expect(result.entries).toEqual([
      { vaultId: gamma, mode: "offered", scope: "deployment", chosen: true, attached: true, position: 1, templates: [shown("t1")] },
      { vaultId: beta, mode: "offered", scope: "deployment", chosen: false, attached: true, position: 2, templates: [shown("t1"), shown("t2")] },
      { vaultId: alpha, mode: "offered", scope: "deployment", chosen: false, attached: true, position: 3, templates: [shown("t2")] },
      { vaultId: delta, mode: "required", scope: "deployment", chosen: false, attached: true, position: 4, templates: [shown("t2")] },
    ]);
  });

  it("denies a vault no rule offers the universe, an unknown one, and those beyond the limit, without exceeding it", () => {
    const many = new Map(Array.from({ length: 9 }, (_, index) => [`v${index}`, { handle: `h${index}` }]));
    const rules = [
      ...["v0", "v1", "v2", "v3", "v4"].map(vaultId => rule(vaultId, "deployment", "required")),
      ...["v5", "v6", "v7"].map(vaultId => rule(vaultId, "deployment", "offered")),
      rule("v8", "organization", "offered", { organizationId: "other" }),
    ];
    const result = computeSharedVaults(rules, [{ vaultId: "v5", position: 0 }], research, many, [template("t1", ["h6", "h8", "nowhere"]), template("t2", ["h7", "h6"])]);
    expect(result.list).toEqual(["v5", "v6", "v0", "v1", "v2", "v3", "v4"]);
    expect(result.denied).toEqual([
      { templateId: "t1", vault: "h8", reason: "notOffered" },
      { templateId: "t1", vault: "nowhere", reason: "unknown" },
      { templateId: "t2", vault: "h7", reason: "limit" },
    ]);
    expect(result.entries.find(entry => entry.vaultId === "v7")).toEqual({ vaultId: "v7", mode: "offered", scope: "deployment", chosen: false, attached: false, position: null, templates: [shown("t2")] });
    // With no room at all, every template vault is denied and the list is what the choices and rules give.
    const full = computeSharedVaults([...rules, rule("v6", "deployment", "required"), rule("v7", "deployment", "required")], [{ vaultId: "v5", position: 0 }], research, many, [template("t1", ["h5"])]);
    expect(full.list).toHaveLength(8);
    expect(full.denied).toEqual([]);
  });

  it("orders a universe's templates as they are applied, then those no rule links any more", () => {
    const at = new Date(0);
    const universe = { id: "u1", ...research };
    const installed = (templateId: string, handle: string, deleted = false) => [templateId, { templateId, handle, displayName: null, vaults: [alpha], deleted }] as const;
    const state: Pick<VaultState, "templates" | "templateLinks" | "templateRules" | "templateChoices"> = {
      templates: new Map([installed("t-offered", "aa"), installed("t-required", "zz"), installed("t-removing", "mm", true), installed("t-elsewhere", "bb")]),
      templateLinks: ["t-offered", "t-required", "t-removing"].map(templateId => ({ universeId: "u1", templateId })).concat({ universeId: "u2", templateId: "t-elsewhere" }),
      templateRules: [
        { id: "r1", templateId: "t-offered", scope: "deployment", organizationId: null, mode: "offered", takeOver: false, starter: false, createdAt: at, updatedAt: at },
        { id: "r2", templateId: "t-required", scope: "organization", organizationId: "research", mode: "required", takeOver: false, starter: false, createdAt: at, updatedAt: at },
        { id: "r3", templateId: "t-removing", scope: "deployment", organizationId: null, mode: "required", takeOver: false, starter: false, createdAt: at, updatedAt: at },
      ],
      templateChoices: [{ universeId: "u1", templateId: "t-offered", takeOver: false, createdAt: at }],
    };
    expect(templateVaultsOf(state, universe).map(entry => entry.handle)).toEqual(["zz", "aa", "mm"]);
    expect(templateVaultsOf(state, { ...universe, id: "u3" })).toEqual([]);
  });
});

it("names at most ten, then says how many more", () => {
  expect(nameList(["a", "b"])).toBe("a, b");
  expect(nameList(Array.from({ length: 12 }, (_, index) => `u${index}`))).toBe("u0, u1, u2, u3, u4, u5, u6, u7, u8, u9 and 2 more");
});

describe("a template's vaults as the universe's own choices", () => {
  const at = new Date(0);
  const ten = new Map(Array.from({ length: 10 }, (_, index) => [`v${index}`, { handle: `h${index}` }]));
  const universe: ManagedUniverse = { id: "u1", lightspeedUniverseId: "l1", handle: "work", ...research };
  /// v0 and v1 are required everywhere, every other vault is offered; each
  /// template is required everywhere (installed or, with `starter`, copied)
  /// and linked unless `linked` is false.
  function state(chosen: readonly string[], templates: ReadonlyArray<{ id: string; handle: string; vaults: string[]; starter?: boolean; linked?: boolean }>): VaultState {
    return {
      rules: [...ten.keys()].map(vaultId => ({ ...rule(vaultId, "deployment", vaultId === "v0" || vaultId === "v1" ? "required" : "offered"), organizationHandle: null })),
      choices: chosen.map((vaultId, position) => ({ universeId: universe.id, vaultId, position })),
      templates: new Map(templates.map(({ id, handle, vaults: listed }) => [id, { templateId: id, handle, displayName: null, vaults: listed, deleted: false }])),
      templateLinks: templates.filter(template => template.linked !== false).map(template => ({ universeId: universe.id, templateId: template.id })),
      templateRules: templates.map(({ id, starter }) => ({ id: `rule-${id}`, templateId: id, scope: "deployment" as const, organizationId: null, mode: "required" as const, takeOver: false, starter: starter ?? false, createdAt: at, updatedAt: at })),
      templateChoices: [],
    };
  }
  const listOf = (current: VaultState) => computeSharedVaults(current.rules, current.choices, universe, ten, templateVaultsOf(current, universe)).list;
  const withChoices = (current: VaultState, added: readonly VaultChoice[]): VaultState => ({ ...current, choices: [...current.choices, ...added] });

  it("moves only the vaults an ended link had attached, so the list keeps every vault it had", () => {
    // Three chosen and two required vaults leave room for a and b; c is denied.
    const both = state(["v2", "v3", "v4"], [{ id: "a", handle: "a", vaults: ["h5", "h6"] }, { id: "b", handle: "b", vaults: ["h7"] }]);
    const attached = listOf(both);
    expect(attached).toEqual(["v2", "v3", "v4", "v5", "v6", "v0", "v1"]);

    // B unlinked: its denied vault never was attached, so it does not push A's out.
    const withoutB = state(["v2", "v3", "v4"], [{ id: "a", handle: "a", vaults: ["h5", "h6"] }, { id: "b", handle: "b", vaults: ["h7"], linked: false }]);
    expect(templateVaultChoices(withoutB, universe, ten, "b", ["h7"], attached)).toEqual([]);
    // Nor while its link still exists, as when a template deleted with unlink converts first.
    expect(templateVaultChoices(both, universe, ten, "b", ["h7"], attached)).toEqual([]);

    // A unlinked: its attached vaults move from the template part to the chosen part.
    const withoutA = state(["v2", "v3", "v4"], [{ id: "a", handle: "a", vaults: ["h5", "h6"], linked: false }, { id: "b", handle: "b", vaults: ["h7"] }]);
    const moved = templateVaultChoices(withoutA, universe, ten, "a", ["h5", "h6"], attached);
    expect(moved).toEqual([{ universeId: "u1", vaultId: "v5", position: 3 }, { universeId: "u1", vaultId: "v6", position: 4 }]);
    expect(listOf(withChoices(withoutA, moved))).toEqual(attached);
  });

  it("moves the vaults the install has, not those of content it has not applied", () => {
    const ended = state([], [{ id: "a", handle: "a", vaults: ["h9"], linked: false }]);
    // The runtime still has the vault the previous content listed.
    expect(templateVaultChoices(ended, universe, ten, "a", ["h9"], ["v5", "v0", "v1"])).toEqual([]);
    expect(templateVaultChoices(ended, universe, ten, "a", ["h5"], ["v5", "v0", "v1"])).toEqual([{ universeId: "u1", vaultId: "v5", position: 0 }]);
  });

  it("gives a starter copy only the room the installs leave, without pushing out what they attached", () => {
    // The copy's handle sorts first, but a copy comes after every install.
    const templates = [{ id: "s", handle: "0-starter", vaults: ["h8"], starter: true }, { id: "a", handle: "a", vaults: ["h5", "h6"] }];
    expect(templateVaultsOf(state([], templates), universe).map(template => template.templateId)).toEqual(["a", "s"]);
    const full = state(["v2", "v3", "v4"], templates);
    expect(computeSharedVaults(full.rules, full.choices, universe, ten, templateVaultsOf(full, universe)).denied).toEqual([{ templateId: "s", vault: "h8", reason: "limit" }]);
    expect(templateVaultChoices(full, universe, ten, "s", ["h8"], listOf(full))).toEqual([]);
    // Even when the runtime has not attached A's vaults yet, and with room the copy's vault is chosen.
    expect(templateVaultChoices(full, universe, ten, "s", ["h8"], ["v2", "v3", "v4", "v0", "v1"])).toEqual([]);
    const room = state(["v2", "v3"], templates);
    expect(templateVaultChoices(room, universe, ten, "s", ["h8"], listOf(room))).toEqual([{ universeId: "u1", vaultId: "v8", position: 2 }]);
  });

  it("never pushes out an attached vault, even one the computed state no longer holds", () => {
    // Drift: the runtime has v6, which the ended link listed along with v5, but the room fits one.
    const ended = state(["v2", "v3", "v4", "v7"], [{ id: "a", handle: "a", vaults: ["h5", "h6"], linked: false }, { id: "b", handle: "b", vaults: ["h8"] }]);
    expect(listOf(ended)).toEqual(["v2", "v3", "v4", "v7", "v8", "v0", "v1"]);
    expect(templateVaultChoices(ended, universe, ten, "a", ["h5", "h6"], ["v2", "v3", "v4", "v7", "v8", "v0", "v1", "v5"])).toEqual([]);
  });

  it("shows a plan what an install would get, denying a vault the limit leaves no room for", () => {
    const current = state(["v2", "v3", "v4", "v5", "v6"], []);
    const shared = sharedVaultsWithTemplate(current, universe, ten, { templateId: "x", handle: "x", displayName: null, vaults: ["h7", "h0"], reach: { mode: "required", scope: "deployment", starter: false } });
    expect(shared.list).toEqual(["v2", "v3", "v4", "v5", "v6", "v0", "v1"]);
    expect(shared.denied).toEqual([{ templateId: "x", vault: "h7", reason: "limit" }]);
    expect(sharedVaultsWithTemplate(state(["v2"], []), universe, ten, { templateId: "x", handle: "x", displayName: null, vaults: ["h7"] }).list).toEqual(["v2", "v7", "v0", "v1"]);
    // Linked already, the plan's content replaces what the link lists.
    const linked = state([], [{ id: "x", handle: "x", vaults: ["h7"] }]);
    expect(sharedVaultsWithTemplate(linked, universe, ten, { templateId: "x", handle: "x", displayName: null, vaults: ["h8"] }).list).toEqual(["v8", "v0", "v1"]);
  });
});
