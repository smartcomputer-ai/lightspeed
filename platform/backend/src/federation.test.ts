import { createServer } from "node:http";
import { once } from "node:events";
import type { AddressInfo } from "node:net";
import { writeFile } from "node:fs/promises";
import { join } from "node:path";
import { afterAll, beforeAll, expect, it, vi } from "vitest";
import { workloadIssuer } from "../test/workload-issuer.js";
import { federationConfig, readFederationConfig } from "./federation-config.js";
import { WorkloadFederation } from "./federation.js";

let source: Awaited<ReturnType<typeof workloadIssuer>>;
beforeAll(async () => { source = await workloadIssuer(); });
afterAll(async () => { await source.close(); });

it("verifies configured issuer, signature, audience, time claims and lifetime before accepting the subject", async () => {
  const { mint, federation, issuer, audience, subject } = source;
  expect(await federation.verify(await mint({ aud: ["other", audience] }))).toEqual({ issuer, subject });
  const now = Math.floor(Date.now() / 1000);
  for (const claims of [{ iss: issuer.slice(0, -1) }, { aud: "other" }, { iat: undefined }, { exp: undefined },
    { exp: now }, { sub: "" }, { sub: "\uD800" }, { iat: now + 90 }, { nbf: now + 90 }, { exp: now + 800 }]) {
    expect(await federation.verify(await mint(claims))).toBeNull();
  }
  const other = await workloadIssuer();
  try { expect(await federation.verify(await other.mint())).toBeNull(); } finally { await other.close(); }
  expect(await federation.verify(await mint({}, "absent"))).toBeNull();
  expect(await federation.verify(await mint({ extra: "x".repeat(16384) }))).toBeNull();
  expect(await federation.verify("malformed")).toBeNull();

  const skew = new WorkloadFederation(federationConfig.parse({ issuers: [{ ...source.trusted, clockSkewSeconds: 60 }] }));
  expect(await skew.verify(await mint({ iat: now - 300, exp: now - 20 }))).toEqual({ issuer, subject });
  const otherAlgorithm = new WorkloadFederation(federationConfig.parse({ issuers: [{ ...source.trusted, algorithms: ["RS256"] }] }));
  expect(await otherAlgorithm.verify(await mint())).toBeNull();
});

it("loads YAML at startup and refuses ambiguous issuer trust and invalid enrollment rules", async () => {
  const path = join(source.dir, "federation.yaml");
  await writeFile(path, 'issuers:\n  - name: cluster\n    issuer: https://issuer.test\n    audiences: [platform]\n');
  expect(readFederationConfig(path).issuers[0]?.algorithms).toEqual(["RS256"]);
  for (const config of [
    { issuers: [source.trusted, source.trusted] },
    { issuers: [{ ...source.trusted, algorithms: ["HS256"] }] },
    { issuers: [{ ...source.trusted, keys: { jwksFile: "keys", jwksUrl: source.issuer } }] },
    { issuers: [source.trusted], enrollment: [{ issuer: "missing", subjectPattern: "*", maxOrganizations: 2 }] },
  ]) expect(federationConfig.safeParse(config).success).toBe(false);
});

it("declares deployment workloads by exact subject and refuses ambiguous or overlapping declarations, naming the entry", () => {
  const issuers = [source.trusted];
  const enrollment = [{ issuer: "cluster", subjectPattern: "system:serviceaccount:team-*:apply", maxOrganizations: 5 }];
  const pipeline = { name: "config-pipeline", issuer: "cluster", subject: "system:serviceaccount:lightspeed-config:apply", actions: ["manageVaults", "manageTemplates"] };
  const parsed = federationConfig.parse({ issuers, enrollment, deploymentWorkloads: [pipeline, { ...pipeline, name: "vaults", subject: "vaults", actions: ["manageVaults", "manageVaults"], serviceAccountUid: "uid" }] });
  expect(parsed.deploymentWorkloads).toEqual([pipeline, { ...pipeline, name: "vaults", subject: "vaults", actions: ["manageVaults"], serviceAccountUid: "uid" }]);
  expect(federationConfig.parse({ issuers }).deploymentWorkloads).toEqual([]);
  const federation = new WorkloadFederation(parsed);
  expect(federation.declaredWorkload({ issuer: source.issuer, subject: pipeline.subject })?.name).toBe("config-pipeline");
  // The file names the issuer; a token carries its identifier.
  expect(federation.declaredWorkload({ issuer: "cluster", subject: pipeline.subject })).toBeUndefined();
  expect(federation.declaredWorkload({ issuer: source.issuer, subject: `${pipeline.subject}-other` })).toBeUndefined();

  const refusals: Array<[object, string]> = [
    [{ ...pipeline, issuer: "elsewhere" }, "Deployment workload config-pipeline names issuer elsewhere, which is not a trusted issuer"],
    [{ ...pipeline, actions: ["configureDeployment"] }, "Deployment workload config-pipeline: actions must be a non-empty list of manageVaults, manageTemplates, managePersonalUniverses, provisionCompanyUsers, resetCompanyIdentities, manageMemberships; configureDeployment cannot be given to a deployment workload"],
    [{ ...pipeline, actions: ["invented"] }, "invented cannot be given to a deployment workload"],
    [{ ...pipeline, actions: [] }, "Deployment workload config-pipeline: actions must be a non-empty list"],
    [{ ...pipeline, subject: "system:serviceaccount:team-research:apply" }, "Deployment workload config-pipeline: enrollment rule system:serviceaccount:team-*:apply also matches its subject"],
    [{ ...pipeline, subjectPattern: "system:*" }, "subjectPattern"],
    [{ ...pipeline, subject: "a\u0000b" }, "at most 1024 bytes of valid text"],
    [{ ...pipeline, name: "pipeline\u00e9" }, "printable ASCII"],
  ];
  for (const [workload, message] of refusals) {
    const result = federationConfig.safeParse({ issuers, enrollment, deploymentWorkloads: [workload] });
    expect(result.success, message).toBe(false);
    expect(JSON.stringify(result.error?.issues), message).toContain(message);
  }
  const { maxTokenLifetimeSeconds: _, ...unbounded } = source.trusted;
  const unboundedIssuer = federationConfig.safeParse({ issuers: [unbounded], deploymentWorkloads: [pipeline] });
  expect(unboundedIssuer.error?.issues.map(issue => issue.message)).toContain("Deployment workload config-pipeline names issuer cluster, which sets no maxTokenLifetimeSeconds; a deployment workload's issuer must bound its tokens' lifetime");
  // An issuer only organizations' pipelines use may still leave it out.
  expect(federationConfig.safeParse({ issuers: [unbounded], enrollment }).success).toBe(true);
  const duplicateName = federationConfig.safeParse({ issuers, deploymentWorkloads: [pipeline, { ...pipeline, subject: "other" }] });
  expect(duplicateName.error?.issues.map(issue => issue.message)).toContain("Deployment workload config-pipeline is declared more than once");
  const duplicateSubject = federationConfig.safeParse({ issuers, deploymentWorkloads: [pipeline, { ...pipeline, name: "second" }] });
  expect(duplicateSubject.error?.issues.map(issue => issue.message)).toContain("Deployment workloads config-pipeline and second declare the same issuer and subject");
});

it("coalesces discovery, rotates the projected fetch credential and bounds stale-key use", async () => {
  let requests = 0;
  let expected = "first";
  let servedIssuer = source.issuer;
  let key = source.jwk;
  const server = createServer((req, res) => {
    requests++;
    if (req.headers.authorization !== `Bearer ${expected}`) { res.writeHead(403).end(); return; }
    res.end(JSON.stringify(req.url === "/keys" ? { keys: [key] } : { issuer: servedIssuer, jwks_uri: origin + "/keys" }));
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  const origin = `http://127.0.0.1:${(server.address() as AddressInfo).port}`;
  const path = join(source.dir, "token");
  const rotated = await workloadIssuer();
  const clock = vi.spyOn(Date, "now");
  try {
    await writeFile(path, expected);
    const federation = new WorkloadFederation(federationConfig.parse({ issuers: [
      { ...source.trusted, keys: { discoveryUrl: origin + "/discovery", bearerTokenFile: path } },
    ] }));
    const first = await source.mint();
    const second = await rotated.mint({}, "second");
    const start = Date.now();
    expect(await Promise.all([federation.verify(first), federation.verify(first)])).toEqual([
      { issuer: source.issuer, subject: source.subject }, { issuer: source.issuer, subject: source.subject },
    ]);
    expect(await federation.verify(second)).toBeNull();
    expect(requests).toBe(2);
    clock.mockReturnValue(start + 31_000);
    key = { ...rotated.jwk, kid: "second" };
    expected = "rotated";
    await writeFile(path, expected);
    expect(await federation.verify(second)).toBeTruthy();
    expect(await federation.verify(first)).toBeNull();
    expect(requests).toBe(4);
    servedIssuer = "https://other.example.test/";
    clock.mockReturnValue(start + 2 * 3600_000);
    expect(await federation.verify(second)).toBeTruthy();
    expect(requests).toBe(5);
    clock.mockReturnValue(start + 25 * 3600_000);
    expect(await federation.verify(second)).toBeNull();
  } finally {
    clock.mockRestore();
    await rotated.close();
    server.close();
    await once(server, "close");
  }
});
