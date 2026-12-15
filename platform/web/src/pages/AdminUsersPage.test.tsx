// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { selectOption } from "@/test/select-option";
import { settleQueries } from "@/test/settle-queries";
import type { PlatformUserView } from "@lightspeed-ai/platform-shared";
import { AdminUsersPage } from "./AdminUsersPage";
const mocks = vi.hoisted(() => ({ api: vi.fn(), banUser: vi.fn(), unbanUser: vi.fn(), revokeUserSessions: vi.fn() }));
vi.mock("@/api", () => ({ api: mocks.api }));
vi.mock("@/auth", () => ({
  useLoginConfig: () => ({ data: { sso: true, password: "break-glass" } }),
  authClient: { admin: mocks },
}));
const company: PlatformUserView = {
  id: "company-user", name: "Company User", email: "user@example.test", role: "user",
  identitySource: "company", bindingState: "bound", externalId: "hr-123", suspended: false,
  createdAt: "2026-09-27T12:00:00Z", provisionedAt: null, providerCheckedAt: "2026-09-28T12:00:00Z", revision: 1, emergencyAdmin: false,
  emailVerified: true, expectedIssuer: null, identity: { issuer: "https://example.test", subject: "123" },
};
const local: PlatformUserView = {
  ...company, id: "local-user", name: "Local User", email: "local@example.test", role: "admin",
  identitySource: "local", providerCheckedAt: null, bindingState: "local", externalId: null, identity: null, emergencyAdmin: true,
};
let root: Root; let client: QueryClient; let container: HTMLDivElement;
beforeEach(() => {
  vi.useFakeTimers(); vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true); vi.stubGlobal("PointerEvent", MouseEvent);
  mocks.api.mockReset().mockImplementation((_method, path: string) => path.includes("/lookup")
    ? { user: company } : { users: [company], nextCursor: null });
  mocks.unbanUser.mockReset().mockResolvedValue({});
  mocks.revokeUserSessions.mockReset().mockResolvedValue({});
  mocks.banUser.mockReset().mockResolvedValue({});
  client = new QueryClient({ defaultOptions: { queries: { retry: false, gcTime: Infinity } } });
  container = document.createElement("div"); document.body.append(container); root = createRoot(container);
});
afterEach(async () => { await act(async () => root.unmount()); client.clear(); container.remove(); vi.useRealTimers(); vi.unstubAllGlobals(); });
async function settle() { await settleQueries(client); }
async function show() {
  await act(async () => root.render(<QueryClientProvider client={client}><AdminUsersPage currentUser={{ id: "admin", name: "Admin", email: "admin@example.test" }} /></QueryClientProvider>));
  await settle();
}
it("shows company access and provides suspension without local role or password changes", async () => {
  await show();
  const row = container.querySelector("tbody tr")!;
  expect(row.textContent).toContain("Bound");
  expect(row.textContent).toContain("hr-123");
  expect(row.textContent).toContain("Active");
  expect(row.querySelectorAll("button")).toHaveLength(1);
  expect(container.textContent).not.toContain("Recent audit events");
  await act(async () => (row.querySelector("td") as HTMLElement).click());
  await settle();
  const dialog = document.querySelector('[role="dialog"]')!;
  expect(dialog.textContent).toContain("managed by the company");
  expect(dialog.textContent).toContain("company-user");
  expect(mocks.api).toHaveBeenCalledWith("GET", "/api/v1/platform/users/lookup?userId=company-user");
  expect(dialog.textContent).toContain("hr-123");
  expect(dialog.querySelector<HTMLInputElement>("#edit-user-email")!.disabled).toBe(true);
  expect(dialog.querySelector('input[type="password"]')).toBeNull();
  expect(dialog.textContent).toContain("Last company check");
  expect(dialog.textContent).toContain(new Date(company.providerCheckedAt!).toLocaleString());
  const suspend = [...dialog.querySelectorAll("button")].find((b) => b.textContent?.trim() === "Suspend access")!;
  await act(async () => suspend.click());
  await settle();
  const alert = document.querySelector('[role="alertdialog"]')!;
  expect(alert.textContent).toContain("personal API keys");
  const confirm = alert.querySelector<HTMLButtonElement>('[data-slot="alert-dialog-action"]')!;
  expect(confirm.disabled).toBe(true);
  await enterReason("  Departure  ");
  const suspended = { ...company, suspended: true, revision: 2, providerCheckedAt: null };
  mocks.api.mockImplementation((_method, path: string) => path.endsWith("/users?limit=50")
    ? { users: [suspended], nextCursor: null } : { user: suspended });
  await act(async () => confirm.click());
  await settle();
  expect(mocks.api).toHaveBeenCalledWith("POST", "/api/v1/platform/users/company-user/suspend", {
    expectedRevision: 1, reason: "Departure",
  });
  expect(mocks.banUser).not.toHaveBeenCalled();
  expect(button("Restore access")).toBeTruthy();
  await act(async () => button("Sign out all sessions").click());
  await settle();
  expect(mocks.revokeUserSessions).toHaveBeenCalledWith({ userId: company.id });
});

async function enterReason(reason: string) {
  const input = document.querySelector<HTMLInputElement>("#access-reason")!;
  await act(async () => {
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!.call(input, reason);
    input.dispatchEvent(new Event("input", { bubbles: true }));
  });
}

it("restores company access with the reviewed revision and requires fresh company admission", async () => {
  const suspended = { ...company, suspended: true, revision: 7, providerCheckedAt: null };
  mocks.api.mockResolvedValueOnce({ users: [suspended], nextCursor: null }).mockResolvedValueOnce({ user: suspended });
  await show();
  await act(async () => container.querySelector<HTMLElement>("tbody td")!.click());
  await settle();
  await act(async () => button("Restore access").click());
  await settle();
  expect(document.querySelector('[role="alertdialog"]')!.textContent).toContain("pass the company access check");
  await enterReason("Return from leave");
  await act(async () => document.querySelector<HTMLButtonElement>('[data-slot="alert-dialog-action"]')!.click());
  await settle();
  expect(mocks.api).toHaveBeenCalledWith("POST", "/api/v1/platform/users/company-user/restore", {
    expectedRevision: 7, reason: "Return from leave",
  });
  expect(mocks.unbanUser).not.toHaveBeenCalled();
  expect(button("Suspend access")).toBeTruthy();
});

it("blocks confirmation when the reviewed company account changes", async () => {
  await show();
  await act(async () => container.querySelector<HTMLElement>("tbody td")!.click());
  await settle();
  await act(async () => button("Suspend access").click());
  await enterReason("Review");
  await act(async () => {
    client.setQueryData(["admin", "user", company.id], { user: { ...company, revision: 2 } });
  });
  await settle();
  expect(document.querySelector('[role="alert"]')!.textContent).toContain("account changed");
  expect(document.querySelector<HTMLButtonElement>('[data-slot="alert-dialog-action"]')!.disabled).toBe(true);
});

function button(label: string) {
  const match = [...document.querySelectorAll("button")].find((item) => item.textContent?.trim() === label);
  if (!match) throw new Error(`Missing button ${label}`);
  return match;
}

it("pages through the directory and resets the cursor for combined server filters", async () => {
  const pending = { ...company, bindingState: "unbound", suspended: true, identity: null };
  mocks.api.mockResolvedValue({ users: [pending], nextCursor: "second/+" })
    .mockResolvedValueOnce({ users: [local], nextCursor: "second/+" });
  await show();
  expect(mocks.api).toHaveBeenCalledWith("GET", "/api/v1/platform/users?limit=50");
  expect(button("Previous").disabled).toBe(true);
  await act(async () => button("Next").click());
  await settle();
  expect(mocks.api).toHaveBeenLastCalledWith("GET", "/api/v1/platform/users?limit=50&cursor=second%2F%2B");
  const row = container.querySelector("tbody tr")!;
  expect(row.textContent).toContain("Awaiting first sign-in");
  expect(row.textContent).toContain("Suspended");
  await selectOption(container.querySelector('[aria-label="Binding"]')!, "Awaiting first sign-in");
  await settle();
  expect(container.textContent).toContain("Page 1");
  expect(mocks.api).toHaveBeenLastCalledWith("GET", "/api/v1/platform/users?bindingState=unbound&limit=50");
  await selectOption(container.querySelector('[aria-label="Status"]')!, "Suspended");
  await settle();
  mocks.api.mockResolvedValue({ users: [], nextCursor: null });
  const input = container.querySelector<HTMLInputElement>('input[type="search"]')!;
  await act(async () => {
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!.call(input, " hr+100 ");
    input.dispatchEvent(new Event("input", { bubbles: true }));
  });
  await act(async () => vi.advanceTimersByTimeAsync(300));
  await settle();
  expect(mocks.api).toHaveBeenLastCalledWith("GET", "/api/v1/platform/users?bindingState=unbound&status=suspended&search=hr%2B100&limit=50");
  expect(container.textContent).toContain("No matching users.");
});

it("uses the current detail record for local password, reinstatement and session actions", async () => {
  mocks.api.mockResolvedValueOnce({ users: [local], nextCursor: null })
    .mockResolvedValueOnce({ user: { ...local, suspended: true } })
    .mockImplementation((_method, path: string) => path.includes("/lookup")
      ? { user: local } : { users: [], nextCursor: null });
  await show();
  expect(container.querySelector("tbody")!.textContent).toContain("Local");
  await act(async () => container.querySelector<HTMLElement>("tbody td")!.click());
  await settle();
  expect(document.querySelector<HTMLInputElement>("#edit-user-email")!.disabled).toBe(false);
  expect(document.querySelector("#edit-user-password")).toBeTruthy();
  await act(async () => button("Reinstate access").click());
  await settle();
  expect(mocks.unbanUser).toHaveBeenCalledWith({ userId: local.id });
  expect(container.textContent).toContain("No matching users.");
  await act(async () => button("Suspend access").click());
  await settle();
  expect(document.querySelector("#access-reason")).toBeNull();
  await act(async () => document.querySelector<HTMLButtonElement>('[data-slot="alert-dialog-action"]')!.click());
  await settle();
  expect(mocks.banUser).toHaveBeenCalledWith({ userId: local.id });
  await act(async () => button("Sign out all sessions").click());
  await settle();
  expect(mocks.revokeUserSessions).toHaveBeenCalledWith({ userId: local.id });
});
