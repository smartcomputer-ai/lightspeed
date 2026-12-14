import { expect, it } from "vitest";
import { appAuthorizationQuery, appReturnUrl, deviceLoginPath, loginReturnPath } from "./login-return";
it("preserves the device code through authentication without approving it", () => {
  const login = deviceLoginPath("?user_code=ABCD-EFGH", true);
  expect(loginReturnPath(new URL(login, "https://platform.test").search)).toBe("/device?user_code=ABCD-EFGH");
  expect(appReturnUrl(new URL(login, "https://platform.test").search, "https://platform.test", "/app/")).toBe("https://platform.test/app/device?user_code=ABCD-EFGH");
});
it.each(["https://attacker.test/device", "//attacker.test/device", "/device/other", "/deviceevil", "/api/auth/admin", "/device\\\\attacker.test"])("does not redirect authentication to %s", target => {
  expect(loginReturnPath(`?${new URLSearchParams({ returnTo: target })}`)).toBe("/");
});
it("recognises an app authorization request by its signature and client", () => {
  expect(appAuthorizationQuery("?returnTo=%2Fdevice")).toBeNull();
  expect(appAuthorizationQuery("?client_id=app&exp=1")).toBeNull();
  expect(appAuthorizationQuery("?sig=abc&exp=1")).toBeNull();
  expect(appAuthorizationQuery("?client_id=app&scope=openid&exp=1&ba_iat=2&sig=abc")).toBe("client_id=app&scope=openid&exp=1&ba_iat=2&sig=abc");
});
it("keeps only the signed parameters of an app authorization request", () => {
  const signed = "client_id=app&exp=1&ba_param=ba_param&ba_param=client_id&ba_param=exp&sig=abc";
  expect(appAuthorizationQuery(`?auto=1&${signed}&error=company_sign_in_failed`)).toBe(signed);
  expect(loginReturnPath(`?${signed}`)).toBe("/");
});
it("resumes only exact same-origin ingress tickets outside the SPA", () => {
  const path = `/api/ingress/login/${"a".repeat(43)}`;
  const search = (target: string) => `?${new URLSearchParams({ returnTo: target })}`;
  expect(appReturnUrl(search(path), "https://platform.test", "/app/")).toBe(`https://platform.test${path}`);
  for (const invalid of [path.slice(0, -1), `${path}?next=https://elsewhere.test`, `${path}/..`, `//evil.test${path}`]) {
    expect(loginReturnPath(search(invalid))).toBe("/");
  }
});
