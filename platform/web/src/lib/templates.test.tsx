// @vitest-environment jsdom
import { act, type ReactNode } from "react";
import { createRoot, type Root } from "react-dom/client";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { PENDING_LINK_POLL_MS, PLAN_ACTION_LABELS, planEntriesSummary, templateOwnership, useTemplate, useUniverseTemplates, workspaceOwnerLabel } from "./templates";

const mocks = vi.hoisted(() => ({ platformApi: vi.fn() }));
vi.mock("@/lib/platform-api", () => ({ platformApi: mocks.platformApi }));

let container: HTMLDivElement;
let root: Root;
let client: QueryClient;
let statuses: string[];

const link = (status: string) => ({
  universeId: "u", universeHandle: "factory", organizationId: "team", templateId: "t", templateHandle: "sentry", mode: "offered", takeOver: false,
  status, upToDate: status !== "pending", appliedAt: null, nextAttemptAt: null, attempts: 0, report: null,
});

function UniverseProbe() {
  const templates = useUniverseTemplates("u");
  statuses.push(templates.data?.templates[0]?.link?.status ?? "loading");
  return null;
}
function TemplateProbe() {
  const template = useTemplate("sentry");
  statuses.push(template.data?.links[0]?.status ?? "loading");
  return null;
}
async function show(probe: ReactNode) {
  await act(async () => root.render(<QueryClientProvider client={client}>{probe}</QueryClientProvider>));
  await act(async () => { await vi.advanceTimersByTimeAsync(1); });
}
const last = () => statuses[statuses.length - 1];
const reads = (operation: string) => mocks.platformApi.mock.calls.filter(([called]) => called === operation).length;

beforeEach(() => {
  vi.useFakeTimers();
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  client = new QueryClient({ defaultOptions: { queries: { retry: false, gcTime: Infinity, staleTime: 30_000 } } });
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
  statuses = [];
});
afterEach(async () => {
  await act(async () => root.unmount());
  client.clear();
  container.remove();
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

it("reads a universe's templates again while a link is pending, and then its resources", async () => {
  // The background loop applies the link between the second and third read.
  const answers = ["pending", "pending", "applied"];
  mocks.platformApi.mockReset().mockImplementation(async () => ({ templates: [{ templateId: "t", handle: "sentry", mode: "offered", linked: true, link: link(answers.shift() ?? "applied") }], resources: [] }));
  client.setQueryData(["mcp-servers", "u"], []);
  await show(<UniverseProbe />);
  expect(last()).toBe("pending");
  expect(client.getQueryState(["mcp-servers", "u"])?.isInvalidated).toBe(false);

  await act(async () => { await vi.advanceTimersByTimeAsync(PENDING_LINK_POLL_MS); });
  expect(last()).toBe("pending");
  expect(client.getQueryState(["mcp-servers", "u"])?.isInvalidated).toBe(false);

  await act(async () => { await vi.advanceTimersByTimeAsync(PENDING_LINK_POLL_MS); });
  expect(last()).toBe("applied");
  // The apply wrote the universe's resources: their reads are out of date.
  expect(client.getQueryState(["mcp-servers", "u"])?.isInvalidated).toBe(true);

  // Nothing pending: no more reads.
  const settled = reads("platform/universes/templates/read");
  await act(async () => { await vi.advanceTimersByTimeAsync(PENDING_LINK_POLL_MS * 3); });
  expect(reads("platform/universes/templates/read")).toBe(settled);
});

it("reads a template's links again while one is pending", async () => {
  const answers = ["pending", "incomplete"];
  mocks.platformApi.mockReset().mockImplementation(async () => ({ template: { id: "t", handle: "sentry" }, links: [link(answers.shift() ?? "incomplete")] }));
  client.setQueryData(["templates"], []);
  await show(<TemplateProbe />);
  expect(last()).toBe("pending");

  await act(async () => { await vi.advanceTimersByTimeAsync(PENDING_LINK_POLL_MS); });
  expect(last()).toBe("incomplete");
  expect(client.getQueryState(["templates"])?.isInvalidated).toBe(true);

  const settled = reads("platform/templates/read");
  await act(async () => { await vi.advanceTimersByTimeAsync(PENDING_LINK_POLL_MS * 3); });
  expect(reads("platform/templates/read")).toBe(settled);
});

it("finds a workspace's owner with its contents, open when the declaration does not say", () => {
  const owned = (resourceId: string, contents?: "managed" | "open") => ({
    kind: "workspace" as const, resourceId, ...(contents ? { contents } : {}), owner: "template" as const,
    templateId: "t-docs", templateHandle: "docs", templateDisplayName: "Team docs",
  });
  const ownership = templateOwnership([owned("skills", "managed"), owned("notes"), { ...owned("ops"), kind: "profile" }]);
  expect(ownership.workspaceOwner("skills")?.contents).toBe("managed");
  expect(ownership.workspaceOwner("notes")?.contents).toBe("open");
  expect(ownership.workspaceOwner("ops")).toBeUndefined();
  expect(workspaceOwnerLabel(ownership.workspaceOwner("skills")!)).toBe("Managed by template Team docs");
  expect(workspaceOwnerLabel(ownership.workspaceOwner("notes")!)).toBe("Created by template Team docs");
});

it("counts releases in a plan's summary", () => {
  expect(PLAN_ACTION_LABELS.release).toBe("Will release");
  expect(planEntriesSummary([
    { kind: "workspace", resourceId: "skills", action: "remove" },
    { kind: "workspace", resourceId: "notes", action: "release" },
  ])).toBe("1 to remove, 1 to release");
});
