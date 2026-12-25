import { expect, it } from "vitest";
import { tokenCommand } from "../src/commands/token.js";
import { run } from "./deployment.js";

it("makes a runtime token without a connection", async () => {
  const token = () => run(tokenCommand, ["token", "generate-secret"], { env: {} });
  const secret = await token();
  expect(secret).toMatch(/^lsr_[\w-]{43}\n$/);
  expect(await token()).not.toBe(secret);
});
