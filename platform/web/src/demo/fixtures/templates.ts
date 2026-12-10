/// Templates in the demo: a starter kit every universe gets as its own,
/// editable copy, a baseline the organization requires, and a shelf of
/// templates each universe's Owners may install (managed) or add (as a
/// starter copy), each with its own illustration and tags. Some are already
/// installed, so every state shows somewhere: applied, copied, and one
/// incomplete because the universe already has a server with its ID. Seeded
/// last, so each seeded universe has the starter kit copied as a new one
/// would.
import type { TemplateContent } from "@lightspeed-ai/platform-shared";
import { DEFAULT_MODEL } from "../engine";
import type { DemoStore, DemoTemplate } from "../store";
import { syncLinks, templateHash } from "../templates";
import { PERSONAL_ASSISTANT_UNIVERSE_ID } from "./personal-assistant";
import { SOFTWARE_FACTORY_UNIVERSE_ID } from "./software-factory";
import { TECHNICAL_SUPPORT_UNIVERSE_ID } from "./technical-support";

export const STARTER_TEMPLATE_ID = "template-starter";
export const SENTRY_TEMPLATE_ID = "template-sentry";

const ORGANIZATION = "demo-organization";

const STARTER: TemplateContent = {
  displayName: "Starter kit",
  description: "The default model, a docs MCP server and a profile that uses it.",
  tags: ["starter", "mcp"],
  metadata: { vendor: "lightspeed", icon: "layers", iconColor: "violet" },
  modelDefaults: { agentRun: { ...DEFAULT_MODEL } },
  mcpServers: [{
    serverId: "lightspeed-docs",
    displayName: "Lightspeed docs",
    description: "Searches the Lightspeed documentation.",
    serverUrl: "https://docs.lightspeed.demo/mcp",
    defaultServerLabel: "docs",
    allowedTools: ["search_docs", "read_page"],
  }],
  profiles: [{
    profileId: "starter",
    displayName: "Starter",
    description: "A general assistant that can look things up in the Lightspeed docs.",
    instructions: { type: "text", text: "You are a helpful assistant. Check the Lightspeed docs before answering questions about Lightspeed." },
    config: { features: { mcp: { servers: [{ serverId: "lightspeed-docs" }] } } },
  }],
};

const SENTRY: TemplateContent = {
  displayName: "Sentry",
  description: "Error tracking: issues, events and releases.",
  tags: ["engineering"],
  metadata: { vendor: "sentry", icon: "risk-management", iconColor: "red" },
  mcpServers: [{
    serverId: "sentry",
    displayName: "Sentry",
    description: "Reads issues, events and releases.",
    serverUrl: "https://mcp.sentry.demo/mcp",
    defaultServerLabel: "sentry",
    allowedTools: ["search_issues", "get_issue", "list_releases"],
    approval: "never",
  }],
};

/// An MCP server entry with the fields every one needs.
function server(serverId: string, displayName: string, description: string, host: string): Record<string, unknown> {
  return { serverId, displayName, description, serverUrl: `https://${host}/mcp`, defaultServerLabel: serverId };
}

/// A profile entry with plain instructions, attaching the servers named.
function profile(profileId: string, displayName: string, instructions: string, servers: string[] = []): Record<string, unknown> {
  return {
    profileId, displayName, instructions: { type: "text", text: instructions },
    ...(servers.length ? { config: { features: { mcp: { servers: servers.map((serverId) => ({ serverId })) } } } } : {}),
  };
}

const SECURITY_BASELINE: TemplateContent = {
  displayName: "Security baseline",
  description: "A security reviewer profile and the organization's security policies, read-only in every universe.",
  tags: ["security"],
  metadata: { icon: "security", iconColor: "slate" },
  workspaces: [{
    workspaceId: "security-policies",
    displayName: "Security policies",
    contents: "managed",
    files: [
      { path: "README.md", content: "# Security policies\n\nThe organization's rules for agents. Read-only: change them in the template.\n" },
      { path: "data-handling.md", content: "# Data handling\n\n- Never paste customer data into prompts that leave the universe.\n- Redact secrets from logs and transcripts.\n" },
    ],
  }],
  profiles: [profile("security-reviewer", "Security reviewer", "Review changes against the security policies workspace. Flag anything that handles secrets or customer data.")],
};

const GITHUB_ENGINEERING: TemplateContent = {
  displayName: "GitHub engineering",
  description: "The GitHub MCP server, a pull request reviewer and the shared GitHub apps vault, kept the same across engineering universes.",
  tags: ["engineering"],
  metadata: { vendor: "github", icon: "mobius", iconColor: "blue" },
  credentials: [{ credentialId: "github-token", displayName: "GitHub token", audience: "https://api.github.com" }],
  mcpServers: [server("github", "GitHub", "Repositories, issues and pull requests.", "api.githubcopilot.demo")],
  profiles: [profile("pr-reviewer", "PR reviewer", "Review pull requests for correctness, tests and readability. Comment, never merge.", ["github"])],
  vaults: ["github-apps"],
};

const DATA_WAREHOUSE: TemplateContent = {
  displayName: "Data warehouse",
  description: "Query the analytics warehouse from any session, with an analyst profile and read-only credentials.",
  tags: ["data"],
  metadata: { icon: "data", iconColor: "teal" },
  credentials: [{ credentialId: "warehouse-token", displayName: "Warehouse token", audience: "https://warehouse.demo" }],
  mcpServers: [server("warehouse", "Warehouse", "Runs read-only SQL against the analytics warehouse.", "warehouse.demo")],
  profiles: [profile("analyst", "Analyst", "Answer questions with SQL against the warehouse. Show the query with every number.", ["warehouse"])],
  vaults: ["analytics-keys"],
};

const RESEARCH_ASSISTANT: TemplateContent = {
  displayName: "Research assistant",
  description: "Web search and page reading, a researcher profile and a shared notes workspace.",
  tags: ["research"],
  metadata: { icon: "research", iconColor: "violet" },
  mcpServers: [
    server("web-search", "Web search", "Searches the web.", "search.demo"),
    server("web-reader", "Web reader", "Reads a page as text.", "reader.demo"),
  ],
  workspaces: [{ workspaceId: "research-notes", displayName: "Research notes", files: [{ path: "README.md", content: "# Research notes\n\nOne file per question.\n" }] }],
  profiles: [profile("web-researcher", "Web researcher", "Research the question from several sources and cite each one.", ["web-search", "web-reader"])],
  vaults: ["research-apis"],
};

const INCIDENT_RESPONSE: TemplateContent = {
  displayName: "Incident response",
  description: "Paging and log search tools, with an on-call profile that summarises what happened and what to do next.",
  tags: ["engineering", "operations"],
  metadata: { icon: "resilience", iconColor: "orange" },
  credentials: [
    { credentialId: "pager-token", displayName: "Pager token", audience: "https://pager.demo" },
    { credentialId: "logs-token", displayName: "Log search token", audience: "https://logs.demo" },
  ],
  mcpServers: [
    server("pager", "Pager", "Pages, acknowledges and resolves incidents.", "pager.demo"),
    server("log-search", "Log search", "Searches production logs.", "logs.demo"),
  ],
  profiles: [profile("on-call", "On-call", "Summarise the incident from the pages and logs, then propose the next step.", ["pager", "log-search"])],
};

const SUPPORT_DESK: TemplateContent = {
  displayName: "Support desk",
  description: "Helpdesk tools and two profiles: one triages new tickets, one drafts replies for a person to send.",
  tags: ["support"],
  metadata: { icon: "support", iconColor: "green" },
  credentials: [{ credentialId: "helpdesk-token", displayName: "Helpdesk token", audience: "https://helpdesk.demo" }],
  mcpServers: [server("helpdesk", "Helpdesk", "Reads and updates tickets.", "helpdesk.demo")],
  profiles: [
    profile("ticket-triage", "Ticket triage", "Label and route each new ticket.", ["helpdesk"]),
    profile("reply-drafter", "Reply drafter", "Draft a reply for a person to review. Never send.", ["helpdesk"]),
  ],
  vaults: ["support-integrations"],
};

const RELEASE_NOTES: TemplateContent = {
  displayName: "Release notes",
  description: "A writer profile and a workspace of note templates. Copied once, then yours to adapt to your release process.",
  tags: ["writing", "engineering"],
  metadata: { icon: "journal", iconColor: "amber" },
  workspaces: [{
    workspaceId: "release-templates",
    displayName: "Release templates",
    files: [
      { path: "minor.md", content: "# {version}\n\n## New\n\n## Fixed\n" },
      { path: "major.md", content: "# {version}\n\n## Highlights\n\n## Breaking changes\n\n## Upgrading\n" },
    ],
  }],
  profiles: [profile("release-writer", "Release writer", "Write release notes from the merged pull requests, using the release templates workspace.")],
};

const VOICE_NOTES: TemplateContent = {
  displayName: "Voice notes",
  description: "A speech-to-text model default and a profile that turns recordings into tidy notes.",
  tags: ["productivity"],
  metadata: { icon: "dialogue", iconColor: "pink" },
  modelDefaults: { speechToText: { providerId: "openai", apiKind: "openai:audio-transcriptions", model: "gpt-transcribe" } },
  profiles: [profile("note-taker", "Note taker", "Turn the transcript into notes: decisions, actions with owners, open questions.")],
};

const DESIGN_REVIEW: TemplateContent = {
  displayName: "Design review",
  description: "Profiles that review screenshots and specs, with a workspace of review checklists to adapt.",
  tags: ["design"],
  metadata: { icon: "design", iconColor: "orange" },
  workspaces: [{
    workspaceId: "design-checklists",
    displayName: "Design checklists",
    files: [
      { path: "accessibility.md", content: "# Accessibility\n\n- Contrast 4.5:1 for text\n- Every control reachable by keyboard\n" },
      { path: "copy.md", content: "# Copy\n\n- Sentence case\n- Say what happens, not what to click\n" },
    ],
  }],
  profiles: [
    profile("design-critic", "Design critic", "Review the design against the checklists. Be specific and kind."),
    profile("accessibility-checker", "Accessibility checker", "Check the design for accessibility problems, worst first."),
  ],
};

const SALES_PIPELINE: TemplateContent = {
  displayName: "Sales pipeline",
  description: "CRM tools and a profile that researches accounts before a call.",
  tags: ["sales"],
  metadata: { icon: "sales", iconColor: "green" },
  credentials: [{ credentialId: "crm-token", displayName: "CRM token", audience: "https://crm.demo" }],
  mcpServers: [server("crm", "CRM", "Accounts, contacts and opportunities.", "crm.demo")],
  profiles: [profile("account-researcher", "Account researcher", "Brief me on the account before a call: who, what they bought, what is open.", ["crm"])],
};

const COMPLIANCE_REVIEW: TemplateContent = {
  displayName: "Compliance review",
  description: "A reviewer that checks documents against the policies workspace, which the template keeps current.",
  tags: ["security"],
  metadata: { icon: "approval", iconColor: "slate" },
  workspaces: [{
    workspaceId: "compliance-policies",
    displayName: "Compliance policies",
    contents: "managed",
    files: [{ path: "retention.md", content: "# Retention\n\nCustomer records are kept for seven years, then deleted.\n" }],
  }],
  profiles: [profile("compliance-reviewer", "Compliance reviewer", "Check the document against the compliance policies workspace and list every gap.")],
};

const LOGISTICS_PLANNER: TemplateContent = {
  displayName: "Logistics planner",
  description: "Fleet and route tools with a dispatcher profile that plans the day's deliveries.",
  tags: ["operations"],
  metadata: { icon: "logistics", iconColor: "blue" },
  mcpServers: [server("fleet", "Fleet", "Vehicles, drivers and routes.", "fleet.demo")],
  profiles: [profile("dispatcher", "Dispatcher", "Plan the day's deliveries: fewest miles, every window met.", ["fleet"])],
};

const MARKETING_STUDIO: TemplateContent = {
  displayName: "Marketing studio",
  description: "A campaign writer and a brand voice guide to start from. Copied once; edit the guide to sound like you.",
  tags: ["marketing", "writing"],
  metadata: { icon: "marketing", iconColor: "pink" },
  workspaces: [{ workspaceId: "brand-voice", displayName: "Brand voice", files: [{ path: "voice.md", content: "# Brand voice\n\nPlain, warm, specific. No hype.\n" }] }],
  profiles: [profile("campaign-writer", "Campaign writer", "Write campaign copy in the brand voice. Offer three options.")],
};

function template(id: string, handle: string, content: TemplateContent, rules: DemoTemplate["rules"]): DemoTemplate {
  return { id, handle, content, contentHash: templateHash(content), rules, updatedBy: "ada@lightspeed.demo", updatedAt: "2026-08-14T10:00:00.000Z" };
}

const offered: DemoTemplate["rules"] = [{ scope: "deployment", organizationId: null, mode: "offered", takeOver: false, starter: false }];
const offeredCopy: DemoTemplate["rules"] = [{ scope: "deployment", organizationId: null, mode: "offered", takeOver: false, starter: true }];

const SHELF: Array<[handle: string, content: TemplateContent, rules: DemoTemplate["rules"]]> = [
  ["security-baseline", SECURITY_BASELINE, [{ scope: "organization", organizationId: ORGANIZATION, mode: "required", takeOver: false, starter: false }]],
  ["github-engineering", GITHUB_ENGINEERING, offered],
  ["data-warehouse", DATA_WAREHOUSE, offered],
  ["research-assistant", RESEARCH_ASSISTANT, offered],
  ["incident-response", INCIDENT_RESPONSE, offered],
  ["support-desk", SUPPORT_DESK, offered],
  ["release-notes", RELEASE_NOTES, offeredCopy],
  ["voice-notes", VOICE_NOTES, offeredCopy],
  ["design-review", DESIGN_REVIEW, offeredCopy],
  ["sales-pipeline", SALES_PIPELINE, offered],
  ["compliance-review", COMPLIANCE_REVIEW, offered],
  ["logistics-planner", LOGISTICS_PLANNER, offered],
  ["marketing-studio", MARKETING_STUDIO, offeredCopy],
];

const templateId = (handle: string) => `template-${handle}`;

/// What each seeded universe installed or added from the shelf. The
/// software factory already has a GitHub server of its own, which the
/// GitHub template skips: its install is incomplete until it takes it over.
const CHOSEN: Array<[universeId: string, handles: string[]]> = [
  [SOFTWARE_FACTORY_UNIVERSE_ID, ["github-engineering", "release-notes"]],
  [TECHNICAL_SUPPORT_UNIVERSE_ID, ["support-desk"]],
  [PERSONAL_ASSISTANT_UNIVERSE_ID, ["research-assistant", "voice-notes"]],
];

export function seedTemplates(store: DemoStore, { catalogue }: { catalogue: boolean }): void {
  store.templates.set(STARTER_TEMPLATE_ID, template(STARTER_TEMPLATE_ID, "starter", STARTER, [
    { scope: "deployment", organizationId: null, mode: "required", takeOver: false, starter: true },
  ]));
  store.templates.set(SENTRY_TEMPLATE_ID, template(SENTRY_TEMPLATE_ID, "sentry", SENTRY, offered));
  // The support team installed Sentry.
  store.universe(TECHNICAL_SUPPORT_UNIVERSE_ID)?.templateChoices.set(SENTRY_TEMPLATE_ID, { takeOver: false });
  if (catalogue) for (const [handle, content, rules] of SHELF) store.templates.set(templateId(handle), template(templateId(handle), handle, content, rules));
  for (const [universeId, handles] of catalogue ? CHOSEN : []) {
    const state = store.universe(universeId);
    for (const handle of handles) state?.templateChoices.set(templateId(handle), { takeOver: false });
  }
  for (const state of store.universes.values()) {
    // A seeded universe's default for agent runs is the starter kit's, which
    // the kit copied when the universe was created. Left in place, the copy
    // would find the slot taken and report it present.
    if (JSON.stringify(state.modelDefaults.agentRun) === JSON.stringify(STARTER.modelDefaults?.agentRun)) state.modelDefaults = { ...state.modelDefaults, agentRun: null };
    syncLinks(store, state);
  }
}
