import { beforeEach, expect, it, vi } from "vitest";
import { lookupPerson } from "./people";

const mocks = vi.hoisted(() => ({ api: vi.fn() }));
vi.mock("@/api", async (original) => ({ ...await original<typeof import("@/api")>(), api: mocks.api }));

beforeEach(() => {
  mocks.api.mockReset().mockImplementation(async (_method: string, path: string) => {
    const ids = new URL(path, "http://test").searchParams.get("ids")!.split(",");
    return { people: ids.filter((id) => id !== "user-gone").map((id) => ({ id, name: `Name ${id}`, kind: "user" })) };
  });
});

const requested = () => mocks.api.mock.calls.map(([, path]) => decodeURIComponent(String(path)));

it("names the authors looked up in one tick with one request per universe", async () => {
  const lookups = Promise.all([
    lookupPerson("universe-1", "user-a"),
    lookupPerson("universe-1", "user-b"),
    lookupPerson("universe-1", "user-a"),
    lookupPerson("universe-1", "user-gone"),
    lookupPerson("universe-2", "user-a"),
  ]);
  const [a, b, again, gone, elsewhere] = await lookups;
  expect(requested()).toEqual([
    "/api/ui/universes/universe-1/people?ids=user-a,user-b,user-gone",
    "/api/ui/universes/universe-2/people?ids=user-a",
  ]);
  expect([a?.name, b?.name, again?.name, gone, elsewhere?.name]).toEqual(["Name user-a", "Name user-b", "Name user-a", null, "Name user-a"]);
});

it("splits a large batch at the server's cap", async () => {
  const ids = Array.from({ length: 150 }, (_, index) => `user-${index}`);
  const people = await Promise.all(ids.map((id) => lookupPerson("universe-1", id)));
  expect(mocks.api).toHaveBeenCalledTimes(2);
  expect(requested().map((path) => path.split("=")[1]!.split(",").length)).toEqual([100, 50]);
  expect(people.every((person) => person !== null)).toBe(true);
});

it("fails every lookup in a request that fails", async () => {
  mocks.api.mockRejectedValue(new Error("offline"));
  await expect(Promise.all([lookupPerson("universe-1", "user-a"), lookupPerson("universe-1", "user-b")])).rejects.toThrow("offline");
});
