/** Only an opaque ingress ticket or the device review screen can resume. Never
 * accept an arbitrary external URL or interpret a login link as approval. */
export function loginReturnPath(search: string): string {
  const target = new URLSearchParams(search).get("returnTo");
  if (target && /^\/api\/ingress\/login\/[A-Za-z0-9_-]{43}$/.test(target)) return target;
  if (!target?.startsWith("/device")) return "/";
  const parsed = new URL(target, "https://platform.invalid");
  if (parsed.origin !== "https://platform.invalid" || parsed.pathname !== "/device") return "/";
  const code = parsed.searchParams.get("user_code");
  return `/device${code ? `?${new URLSearchParams({ user_code: code }).toString()}` : ""}`;
}
export function deviceLoginPath(search: string, automatic = false): string {
  const code = new URLSearchParams(search).get("user_code");
  const target = `/device${code ? `?${new URLSearchParams({ user_code: code }).toString()}` : ""}`;
  return `/login?${new URLSearchParams({ returnTo: target, ...(automatic ? { auto: "1" } : {}) }).toString()}`;
}
export function appReturnUrl(search: string, origin: string, base = import.meta.env.BASE_URL): string {
  const path = loginReturnPath(search);
  return new URL(path.startsWith("/api/") ? path : `${base.replace(/\/$/, "")}${path}`, origin).href;
}

/** The signed request of an app the person is signing in to, as the sign-in
 * endpoints take it back. Only the signed parameters are kept, so markers the
 * login page adds itself, such as `auto` or `error`, leave the signature valid. */
export function appAuthorizationQuery(search: string): string | null {
  const params = new URLSearchParams(search);
  if (params.getAll("sig").length !== 1 || !params.get("client_id")) return null;
  const signed = new Set(params.getAll("ba_param"));
  if (!signed.size) return params.toString();
  const query = new URLSearchParams();
  for (const [key, value] of params) if (key === "sig" || key === "ba_param" || signed.has(key)) query.append(key, value);
  return query.toString();
}
