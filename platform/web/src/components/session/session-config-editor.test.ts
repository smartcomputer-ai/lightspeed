import { describe, expect, it } from "vitest";
import { createElement } from "react";
import { renderToString } from "react-dom/server";
import {
  compareModelOptions,
  modelPickerOptions,
  normalizeSessionConfig,
  SessionConfigEditor,
  type ModelOption,
  workspaceAttachmentsError,
  configError,
  mcpAttachmentError,
  workspaceAttachmentsFromConfig,
} from "./session-config-editor";

describe("provider-triggered compaction", () => {
  const model = { providerId: "anthropic", apiKind: "anthropic:messages", model: "claude-opus-5" };

  it.each([undefined, 50_000, 150_000])("accepts Anthropic threshold %s", (compactThresholdTokens) => {
    expect(configError({ model, context: { compaction: { mode: "providerTriggered", compactThresholdTokens } } })).toBeNull();
  });

  it.each([0, 1_000, 49_999])("rejects Anthropic threshold %s before saving", (compactThresholdTokens) => {
    expect(configError({ model, context: { compaction: { mode: "providerTriggered", compactThresholdTokens } } })).toContain("50,000");
  });

  it("rejects Chat Completions and preserves standalone's lower threshold", () => {
    expect(configError({ model: { ...model, apiKind: "openai:completions" }, context: { compaction: { mode: "providerTriggered" } } })).toContain("requires OpenAI Responses or Anthropic Messages");
    expect(configError({ model, context: { compaction: { mode: "providerStandalone", compactThresholdTokens: 1_000 } } })).toBeNull();
  });
});

describe("specific tool choice", () => {
  it.each([
    { providerId: "openai", apiKind: "openai:responses", model: "gpt-6.2-sol" },
    { providerId: "anthropic", apiKind: "anthropic:messages", model: "claude-opus-5" },
    { providerId: "deepseek", apiKind: "openai:completions", model: "deepseek-v4-pro" },
  ])("preserves registry IDs when saving a $apiKind configuration", (model) => {
    for (const toolId of ["env.run_process", "vfs.read_file", "custom_function"]) {
      expect(normalizeSessionConfig({
        model,
        generation: { toolChoice: { type: "specific", toolId: ` ${toolId} ` } },
      })).toEqual({
        model,
        generation: { toolChoice: { type: "specific", toolId } },
      });
    }
  });
});

describe("model picker ordering", () => {
  const option = (
    model: string,
    createdAtMs?: number,
    apiKind = "openai:responses",
  ): ModelOption => ({
    providerId: "openai",
    apiKind,
    model,
    displayName: model,
    createdAtMs,
    capabilities: {},
  });

  it("puts provider-dated models newest first and unknown dates last", () => {
    expect(
      [
        option("unknown"),
        option("older", 1_700_000_000_000),
        option("newer", 1_800_000_000_000),
      ]
        .sort(compareModelOptions)
        .map((model) => model.model),
    ).toEqual(["newer", "older", "unknown"]);
  });

  it("sorts by release date before the provider's creation time", () => {
    const released = (model: string, releasedAt: string, createdAtMs?: number): ModelOption => ({ ...option(model, createdAtMs), releasedAt });
    expect(
      [
        option("created-late", Date.UTC(2026, 0, 1)),
        released("released-mid", "2025-06-01", Date.UTC(2027, 0, 1)),
        released("released-late", "2026-06-01"),
        option("unknown"),
      ]
        .sort(compareModelOptions)
        .map((model) => model.model),
    ).toEqual(["released-late", "created-late", "released-mid", "unknown"]);
  });

  it("rejects manual route changes in an existing session", () => {
    const model = { providerId: "deepseek", apiKind: "openai:completions", model: "model-b" };
    expect(configError({ model }, "openai:completions", false, "deepseek")).toBeNull();
    expect(configError({ model: { ...model, providerId: "glm" } }, "openai:completions", false, "deepseek")).toContain("fixed");
    expect(configError({ model: { ...model, apiKind: "openai:responses" } }, "openai:completions", false, "deepseek")).toContain("fixed");
    expect(configError({}, "openai:completions", false, "deepseek")).toContain("fixed");
  });

  it("pins provider identity as well as API kind, but allows aggregator model changes", () => {
    const deepseek = { ...option("deepseek-model", 1), providerId: "deepseek", apiKind: "openai:completions" };
    const glm = { ...option("glm-model", 2), providerId: "glm", apiKind: "openai:completions" };
    expect(modelPickerOptions([deepseek, glm], undefined, "openai:completions", "deepseek")).toEqual([deepseek]);
    const aggregator = [deepseek, glm].map((model) => ({ ...model, providerId: "openrouter" }));
    expect(modelPickerOptions(aggregator, undefined, "openai:completions", "openrouter")).toHaveLength(2);
    expect(modelPickerOptions(aggregator, undefined, "openai:responses", "openrouter")).toEqual([]);
  });

  it("excludes transcription routes from the agent model picker", () => {
    const agent = option("agent", 1);
    const speech = option("speech", 2, "openai:audio-transcriptions");
    expect(modelPickerOptions([speech, agent])).toEqual([agent]);
  });

  it("collapses API-kind variants while preserving an existing or pinned route", () => {
    const responses = option("gpt-6.2-sol", 1_800_000_000_000);
    const completions = option(
      "gpt-6.2-sol",
      1_800_000_000_000,
      "openai:completions",
    );

    expect(modelPickerOptions([completions, responses])).toEqual([responses]);
    expect(modelPickerOptions([responses, completions], completions)).toEqual([
      completions,
    ]);
    expect(
      modelPickerOptions(
        [responses, completions],
        undefined,
        "openai:completions",
      ),
    ).toEqual([completions]);
  });
});

describe("OpenAI processing tier config", () => {

  it("persists the tier in generation defaults for built-in OpenAI", () => {
    expect(normalizeSessionConfig({
      model: {
        providerId: "openai",
        apiKind: "openai:responses",
        model: "gpt-6.2-sol",
      },
      generation: { processingTier: "fast" },
    })).toEqual({
      model: {
        providerId: "openai",
        apiKind: "openai:responses",
        model: "gpt-6.2-sol",
      },
      generation: { processingTier: "fast" },
    });
  });

  it("drops the OpenAI-only tier when the configured provider changes", () => {
    expect(normalizeSessionConfig({
      model: {
        providerId: "deepseek",
        apiKind: "openai:completions",
        model: "deepseek-chat",
      },
      generation: { processingTier: "fast" },
    })).toEqual({
      model: {
        providerId: "deepseek",
        apiKind: "openai:completions",
        model: "deepseek-chat",
      },
    });
  });
});

describe("workspace attachment config", () => {
  it("round-trips links inside the VFS feature", () => {
    const config = normalizeSessionConfig({
      features: {
        vfs: {
          workspaces: [
            {
              path: "/workspace",
              access: "edit",
              workspaceId: "primary" ,
            },
            {
              path: "/skills",
              access: "read",
              snapshotRef: "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" ,
            },
          ],
        },
      },
    });

    expect(workspaceAttachmentsFromConfig(config)).toEqual([
      {
        path: "/workspace",
        access: "edit",
        workspaceId: "primary" ,
      },
      {
        path: "/skills",
        access: "read",
        snapshotRef: "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" ,
      },
    ]);
  });

  it("keeps an empty attachment list without granting tools", () => {
    expect(normalizeSessionConfig({
      features: { vfs: { workspaces: [] } },
    })).toEqual({ features: { vfs: { workspaces: [] } } });
  });

  it("rejects overlapping paths and writable snapshots", () => {
    expect(workspaceAttachmentsError([
      {
        path: "/workspace",
        access: "edit",
        workspaceId: "primary" ,
      },
      {
        path: "/workspace/docs",
        access: "read",
        snapshotRef: "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" ,
      },
    ])).toContain("cannot overlap");

    expect(workspaceAttachmentsError([{
      path: "/archive",
      access: "edit",
      snapshotRef: "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" ,
    }])).toContain("must be read only");
  });
});

describe("environment feature config", () => {
  it("preserves each attachment's access, default, and working directory", () => {
    const environments = { selection: true, environments: [
      { environmentId: "runner", access: "jobs", default: true, workingDirectory: "/project" },
      { environmentId: "logs", access: "read", workingDirectory: "/var/log" },
    ] };
    expect(normalizeSessionConfig({ features: { environments } })).toEqual({ features: { environments } });
  });

  it("keeps setup collapsed for an initially enabled capability", () => {
    const marker = "Choose the session environment here";
    const html = renderToString(createElement(SessionConfigEditor, {
      value: { features: { environments: {} } },
      onChange: () => {},
      environmentSetup: createElement("p", null, marker),
    }));

    expect(html).toContain("Environments");
    expect(html).not.toContain("Allowed providers");
    expect(html).not.toContain(marker);
    expect(html).toContain('aria-expanded="false"');
  });

  it("keeps Model run controls collapsed when optional settings already exist", () => {
    const html = renderToString(createElement(SessionConfigEditor, {
      value: { generation: { parallelToolUse: true, reasoningEffort: "high" }, limits: { maxTurns: 4 } },
      onChange: () => {},
    }));

    expect(html).toContain('aria-label="Customize model run controls"');
    expect(html).toContain("1 generation setting · 1 run limit");
    expect(html).toContain('aria-expanded="false"');
    expect(html).not.toContain("Run limits");
  });

  it("opens Model run controls on its own while a specific tool choice lacks its id", () => {
    const html = renderToString(createElement(SessionConfigEditor, {
      value: { generation: { toolChoice: { type: "specific", toolId: "" } } },
      onChange: () => {},
    }));

    expect(html).toContain('aria-expanded="true"');
    expect(html).toContain("Tool ID");
  });

});

describe("model defaults", () => {
  const route = { providerId: "openai", apiKind: "openai:responses", model: "gpt-6-sol" };
  const models: ModelOption[] = [{
    ...route, displayName: "GPT-6 Sol",
    capabilities: { maxInputTokens: 922_000, maxOutputTokens: 128_000 },
    inputTypes: ["text", "image", "pdf"], pricing: { input: "2", output: "10" }, releasedAt: "2026-06-01",
    defaults: { reasoningEffort: "medium", maxOutputTokens: 32_000, compaction: { mode: "providerTriggered" } },
  }];
  const apiKinds = [{ apiKind: "openai:responses", reasoningEfforts: ["none", "low", "medium", "high"] }];
  // A specific tool choice without its id opens the run controls.
  const open = { generation: { toolChoice: { type: "specific", toolId: "" } } };

  it("shows the model's defaults as placeholders without writing them into the config", () => {
    const changes: unknown[] = [];
    const html = renderToString(createElement(SessionConfigEditor, {
      value: { model: route, ...open }, models, apiKinds, onChange: (config) => changes.push(config),
    }));
    expect(html).toContain('placeholder="Model default: medium"');
    expect(html).toContain('placeholder="Model default: 32,000"');
    expect(html).toContain('placeholder="Model limit: 922,000"');
    expect(html).toContain('max="128000"');
    expect(html).toContain("released Jun 2026");
    expect(html).toContain("images and PDFs");
    expect(html).toContain("$2/$10 per 1M tokens");
    expect(changes).toEqual([]);
    expect(normalizeSessionConfig({ model: route })).toEqual({ model: route });
  });

  it("uses the default model's defaults when the config leaves the model unset", () => {
    const html = renderToString(createElement(SessionConfigEditor, {
      value: open, models, apiKinds, defaultModel: route, defaultModelLabel: "Universe default · OpenAI · gpt-6-sol", onChange: () => {},
    }));
    expect(html).toContain("Universe default · OpenAI · gpt-6-sol");
    expect(html).toContain('placeholder="Model default: medium"');
    expect(html).toContain('placeholder="Model default: 32,000"');
    expect(html).toContain('placeholder="Model limit: 922,000"');
  });

  it("offers the API kind's efforts when the model's own are unknown", () => {
    const html = renderToString(createElement(SessionConfigEditor, {
      value: { model: route }, models: [{ ...models[0]!, defaults: {} }], apiKinds, onChange: () => {},
    }));
    expect(html).toContain('placeholder="Provider default"');
    for (const effort of ["none", "low", "medium", "high"]) expect(html).toContain(`<option value="${effort}">`);
    expect(html).toContain("these are what its API accepts");
  });
});

describe("sub-agent feature config", () => {
  it("preserves API-shaped profile selections across editor normalization", () => {
    const config = {
      features: {
        subagents: {
          agents: [{ profileId: "primary" }],
          maxDepth: 3,
          maxConcurrent: 6,
          runTimeoutMs: 7_200_000,
        },
      },
    };

    expect(normalizeSessionConfig(normalizeSessionConfig(config))).toEqual(config);
  });

  it("leaves a blank run timeout out, which means no time limit", () => {
    for (const runTimeoutMs of [undefined, "", null, 0]) {
      expect(normalizeSessionConfig({
        features: {
          subagents: {
            agents: [{ profileId: "primary" }],
            runTimeoutMs,
          },
        },
      })).toEqual({
        features: {
          subagents: {
            agents: [{ profileId: "primary" }],
          },
        },
      });
    }
  });

  it("converts profile ids selected by the editor to the API shape", () => {
    expect(normalizeSessionConfig({
      features: {
        subagents: {
          agents: ["primary"],
        },
      },
    })).toEqual({
      features: {
        subagents: {
          agents: [{ profileId: "primary" }],
        },
      },
    });
  });
});

describe("MCP feature config", () => {
  it.each([{}, { servers: [] }])("preserves an enabled MCP feature without attachments: %j", (mcp) => {
    const config = normalizeSessionConfig({ features: { mcp } });
    expect(config).toEqual({ features: { mcp: { servers: [] } } });
    expect(configError(config!)).toBeNull();
  });

  it("keeps only server selection", () => {
    expect(normalizeSessionConfig({
      features: {
        mcp: {
          servers: [{
            serverId: "github",
            allowedTools: ["search"],
            approval: "never",
            deferLoading: true,
          }],
        },
      },
    })).toEqual({
      features: {
        mcp: {
          servers: [{
            serverId: "github",
          }],
        },
      },
    });
  });

  it("spells out how environment servers are offered and keeps a named subset", () => {
    const environments = { environments: [{ environmentId: "devbox", access: "exec" }] };
    const normalized = (environment: unknown) =>
      (normalizeSessionConfig({ features: { environments, mcp: { environment } } }) as { features: { mcp: unknown } }).features.mcp;
    expect(normalized({})).toEqual({ servers: [], environment: { exposure: "search", approval: "never" } });
    expect(normalized({ exposure: "inject", approval: "always", servers: [" browser ", "", "postgres"] })).toEqual({
      servers: [],
      environment: { exposure: "inject", approval: "always", servers: ["browser", "postgres"] },
    });
    // A list left with no name offers every installed server.
    expect(normalized({ servers: ["", " "] })).toEqual({
      servers: [],
      environment: { exposure: "search", approval: "never" },
    });
    expect(normalizeSessionConfig({ features: { mcp: { servers: [] } } })).toEqual({ features: { mcp: { servers: [] } } });
  });

  it("needs the Environments feature and distinct server names", () => {
    const environments = { environments: [{ environmentId: "devbox", access: "exec" }] };
    const environment = { exposure: "search", approval: "never" };
    expect(configError({ features: { environments, mcp: { servers: [], environment } } })).toBeNull();
    expect(configError({ features: { mcp: { servers: [], environment } } })).toContain("Environments feature");
    expect(configError({
      features: { environments, mcp: { servers: [], environment: { ...environment, servers: ["browser", " browser"] } } },
    })).toContain("only once");
    // A separator typed before the next name is not an error yet.
    expect(configError({
      features: { environments, mcp: { servers: [], environment: { ...environment, servers: ["browser", ""] } } },
    })).toBeNull();
  });
});

describe("attachment validation and source discovery", () => {
  it("keeps source roots and per-environment directories independent", () => {
    const environments = { environments: [{ environmentId: "runner", access: "exec", workingDirectory: "/project" }], skills: { roots: ["/team"] } };
    for (const skills of [{}, { roots: [] }, { roots: ["/workspace/skills"] }]) {
      expect(normalizeSessionConfig({ features: { vfs: { skills }, environments } }))
        .toEqual({ features: { vfs: { workspaces: [], skills }, environments } });
    }
  });
  it.each(["read", "edit", "exec", "jobs"])("preserves %s access without separate tool switches", (access) => {
    const environments = { environments: [{ environmentId: "machine", access }] };
    expect(normalizeSessionConfig({ features: { environments } })).toEqual({ features: { environments } });
  });
  it("rejects duplicate defaults and ids and restricts inherit to profiles", () => {
    const attachment = { environmentId: "one", access: "read", default: true };
    expect(configError({ features: { environments: { environments: [attachment, { ...attachment, environmentId: "two" }] } } })).toContain("one default");
    expect(configError({ features: { environments: { environments: [attachment, { ...attachment, default: false }] } } })).toContain("only once");
    const config = { features: { environments: { environments: [{ inherit: true, default: true, access: "exec" }] } } };
    expect(configError(config)).toContain("sub-agent profiles");
    expect(configError(config, undefined, true)).toBeNull();
  });
  it("keeps incomplete MCP drafts while requiring a nonempty permitted subset", () => {
    for (const tools of [[], ["search"]]) {
      const config = { features: { mcp: { servers: [{ serverId: "catalog", tools }] } } };
      expect(normalizeSessionConfig(config)).toEqual(config);
      if (tools.length) expect(configError(config)).toBeNull();
      else expect(configError(config)).toContain("at least one tool");
      expect(mcpAttachmentError(config, [{ serverId: "catalog", allowedTools: ["search"] }])).toBeNull();
    }
    expect(mcpAttachmentError({ features: { mcp: { servers: [{ serverId: "catalog", tools: ["delete"] }] } } }, [{ serverId: "catalog", allowedTools: ["search"] }])).toContain("not allowed");
  });
});


describe("compaction capacity", () => {
  it("preserves the capacity override when the mode is default or disabled", () => {
    for (const mode of ["default", "disabled"]) {
      const context = { inputLimitTokens: 128000, compaction: { mode } };
      expect(normalizeSessionConfig({ context })).toEqual({ context: mode === "default" ? { inputLimitTokens: 128000 } : context });
    }
  });
  it.each([0, -1, 1.5])("rejects invalid input capacity %s", (inputLimitTokens) => {
    expect(configError({ context: { inputLimitTokens } })).toContain("positive integer");
  });
});
