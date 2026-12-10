/// GENERATED — do not edit by hand.
/// Source: crates/api/contract/api.schema.json (SessionConfig).
/// Regenerate with: node platform/scripts/generate-config-reference.mjs

export const PROFILE_CONFIG_REFERENCE = `// Every field is optional — omit anything to keep harness defaults.
// Union values are written a | b — pick one.
{
  "context": {
    // Omitted, the run's model default applies, else harness-managed standalone compaction, resolved for each run. Disabled permits explicit API compaction but never automatic compaction or context-limit recovery.
    "compaction": // one of:
      { "mode": "disabled" } |
      { "compactThresholdTokens": 0, "mode": "providerTriggered" } |
      { "compactThresholdTokens": 0, "mode": "providerStandalone", "targetTokens": 0 },
    // Optional input capacity override for this model route. Omission uses the limit known for the run's model (built-in data, the provider, or the deployment); unknown limits recover from context-length errors. Where a limit is known, a run start or steering holding one text entry over it is refused with \`invalidRequest\`.
    "inputLimitTokens": 0,
  },
  // Capability grants. An absent feature is not granted; \`{}\` grants it with defaults. Every block carries a behavior \`version\` that pins semantics.
  "features": {
    // Grants JavaScript composition through \`code_execute\`. Available script tools are the session's ordinary callable tools, optionally narrowed by allowedTools. TypeScript, ambient filesystem/network access, and recursive code execution are unavailable. An empty allowedTools list grants pure computation only.
    "codeMode": {
      // Logical tool ids (for example vfs.read_file), not provider wire names. Absent permits every currently callable grant; an empty list permits none.
      "allowedTools": ["string"],
      // Pinned callable catalog bytes, at most 8 MiB.
      "maxCatalogBytes": 0,
      // Interpreter heap, at most 512 MiB.
      "maxMemoryBytes": 0,
      // Combined text() output and return value, at most 8 MiB.
      "maxOutputBytes": 0,
      // Concurrent pending calls, at most 64 and no greater than maxToolCalls.
      "maxOutstandingToolCalls": 0,
      // Serialized arguments per tool request, at most 8 MiB.
      "maxRequestBytes": 0,
      // Serialized completion per tool request, at most 8 MiB.
      "maxResultBytes": 0,
      // UTF-8 source bytes, at most 1 MiB.
      "maxSourceBytes": 0,
      // Interpreter native stack, at most 8 MiB.
      "maxStackBytes": 0,
      // Calls per script, at most 1,024.
      "maxToolCalls": 0,
      // Total attempt time including input loading, interpreter capacity waits, JavaScript evaluation, and tool waits; at most 600,000 milliseconds.
      "timeoutMs": 0,
      "version": 0,
    },
    // Grants session environments. The \`environments\` list is the allowed set: the session can select, read, and run work only on a listed machine, each with its own access grant and working directory. The installed tool surface is the union of every attachment's grant; a call the active machine's grant does not cover fails at execution, so switching machines never changes the toolset. \`{}\` grants the feature with no reachable machine.
    "environments": {
      // The environments this session may use; unique ids, at most one default, at most one \`inherit\` (profiles only).
      "environments": [{
        // Per-attachment environment access, an ordered ladder: \`edit\` adds file editing to \`read\`, \`exec\` adds processes, \`jobs\` adds durable jobs. Processes can write files regardless of the file-tool level, so read-only files with commands is deliberately not expressible.
        // (required when this object is present)
        "access": "read" | "edit" | "exec" | "jobs",
        // Activated when a profile is applied while the session has no active environment; creation is the trivial case. A \`session/config/put\` that changes the default activates it when the put leaves nothing active, and refuses a default that cannot be selected. Never overrides a live selection, and an unchanged default never undoes a deliberate deactivation.
        "default": true | false,
        "environmentId": "string",
        "inherit": true | false,
        // Absolute machine working directory for file tools, commands, jobs, and sources; absent uses the machine's advertised default.
        "workingDirectory": "string",
      }],
      // Independent environment prompt loading; absent disables sourced instructions.
      "prompts": {
        // Optional source directories, absolute or relative to the environment working directory. Explicit nonempty lists replace all defaults, including home roots. Defaults are .agents/prompts and .lightspeed/prompts under working directory and execution home.
        "roots": ["string"],
      },
      // Exposes \`environment_list\`, \`environment_activate\`, and \`environment_deactivate\` over the attached environments. \`environment_read\` is available whenever environments are enabled, and external API/profile activation remains available when this is false.
      "selection": true | false,
      // Independent environment skill discovery. Absent disables discovery.
      "skills": {
        // Optional source directories, absolute or relative to the environment working directory. Explicit nonempty lists replace all defaults, including home roots. Defaults are .agents/skills and .lightspeed/skills under working directory and execution home.
        "roots": ["string"],
      },
      "version": 0,
    },
    // Grants remote MCP tools by declaring attached servers from the universe MCP catalog. Server ids must be unique; an empty list grants no MCP tools.
    "mcp": {
      // Offers the MCP servers installed on the session's active environment. Absent offers none. Requires the \`environments\` feature.
      "environment": {
        "approval": "…",
        // \`search\`, the default, lets the model find tools on demand and starts a server only when one is used. \`inject\` puts every tool into each request, which starts the servers when a turn begins.
        "exposure": "…",
        // Non-empty subset of the advertised server names offered to this session; absent offers every advertised server.
        "servers": ["string"],
      },
      "servers": [{
        // (required when this object is present)
        "serverId": "string",
        // Non-empty subset of the record's allowed tools exposed to this session, under both injection and search; absent exposes the record's full allowlist.
        "tools": ["string"],
      }],
      "version": 0,
    },
    // Grants \`agent_run\` and \`agent_delegate\` over the listed profiles and environment agents. Every outstanding assignment counts against the root session's concurrency limit. Nested grants can further narrow the limits.
    "subagents": {
      // Native delegates available by profile ID.
      "agents": [{
        // (required when this object is present)
        "profileId": "string",
      }],
      // Allow delegation to agents advertised by attached environments with exec or jobs access.
      "allowEnvironmentAgents": true | false,
      // Maximum outstanding assignments across the delegation tree.
      "maxConcurrent": 0,
      // A child at depth \`d\` may spawn only while \`d + 1 <= maxDepth\`.
      "maxDepth": 0,
      // Per-child run deadline in milliseconds. Omit it for no time limit.
      "runTimeoutMs": 0,
      "version": 0,
    },
    // Grants timer promises through the sleep tool plus the base concurrency tools (await/cancel/detach).
    "timers": {
      "version": 0,
    },
    // Grants the session virtual filesystem. Workspace attachments declare the session-visible namespace and the VFS catalog is surfaced. The file tool surface is derived from the attachments: any attachment installs the read tools, any \`edit\` attachment adds the write tools, and with the environments feature granted the matching transfer tools appear. \`{}\` grants a VFS with no attachments, no tools, and no sourcing.
    "vfs": {
      // Prompt-instruction sourcing from the VFS. Absent disables loading; an empty block discovers conventional attached roots.
      "prompts": {
        // Absent searches .agents/prompts and .lightspeed/prompts beneath each workspace attachment. Explicit roots replace these defaults and must be non-empty absolute paths contained in workspace attachments.
        "roots": ["string"],
      },
      // Independent VFS skill discovery. Absent disables discovery and removes its runtime catalog; an empty block discovers conventional attached roots.
      "skills": {
        // Absent searches .agents/skills and .lightspeed/skills beneath each workspace attachment. Explicit roots replace these defaults and must be non-empty absolute paths contained in workspace attachments.
        "roots": ["string"],
      },
      "version": 0,
      // Absolute VFS tool working directory; absent uses /.
      "workingDirectory": "string",
      // Catalog resources exposed in the session's workspace namespace at disjoint absolute paths.
      "workspaces": [{
        // Per-attachment VFS access; \`edit\` implies \`read\`.
        // (required when this object is present)
        "access": "read" | "edit",
        // (required when this object is present)
        "path": "string",
        "snapshotRef": "string",
        "workspaceId": "string",
      }],
    },
    // Grants network access through the web toolset; \`fetch\` and \`search\` are independently granted, and a web block granting neither is rejected.
    "web": {
      "fetch": {
      },
      "search": {
        // Absent means all domains; an explicit list must be non-empty.
        "allowedDomains": ["string"],
        "blockedDomains": ["string"],
      },
      "version": 0,
    },
  },
  // Turn-shaping defaults applied to every LLM generation. Per-run overrides ride \`session/runs/start\`.
  "generation": {
    // Omitted, the model's default applies, else the adapter's.
    "maxOutputTokens": 0,
    // Whether the model may call several tools in one turn; absent leaves the provider default.
    "parallelToolUse": true | false,
    // Provider processing class. In session/profile config this becomes the default for every run; in run config it overrides that run. Currently supported only by the built-in OpenAI provider.
    "processingTier": "standard" | "fast" | "flex",
    // Reasoning effort tier as a provider-native string (e.g. "none", "high", "xhigh", "max"); validated against the model's \`reasoningEfforts\` when known, else the API kind's vocabulary. Omitted, the model's default applies, else the provider's.
    "reasoningEffort": "string",
    "toolChoice": // one of:
      { "type": "auto" } |
      { "type": "none" } |
      { "type": "requiredAny" } |
      { "toolId": "string", "type": "specific" },
  },
  // Limits applied to every run of the session unless the run sets its own.
  "limits": {
    // Model turns a run may start, at least 1. A run that needs another turn past this fails with \`limitExceeded\` once its tool calls have results; a final answer on the last allowed turn completes normally. Each run counts from zero, and omission means no limit.
    "maxTurns": 0,
  },
  // At creation, omission uses the profile model or universe agentRun default. On configuration replacement or profile application to an existing session, omission preserves its current model. Documents read back from a session always carry the model. Provider identity and API kind are fixed for the session lifetime. The model name may change at any time: retained reasoning and compaction state goes to the new model unchanged, and the provider keeps or drops it. A combination the provider refuses fails that run as \`requestRejected\`, and the session stays open.
  "model": {
    // (required when this object is present)
    "apiKind": "string",
    // (required when this object is present)
    "model": "string",
    // (required when this object is present)
    "providerId": "string",
  },
}
`;
