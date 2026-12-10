import { readFileSync } from "node:fs";
import { parse } from "yaml";
import { z } from "zod";
import { organizationCreateSchema, serviceUserCreateSchema, WORKLOAD_DEPLOYMENT_ACTIONS, type WorkloadDeploymentAction } from "@lightspeed-ai/platform-shared";

const nonempty = z.string().min(1);
export const keySourceUrl = z.string().url().refine(value => {
  const url = new URL(value);
  return !url.username && !url.password && !url.hash && !url.search &&
    (url.protocol === "https:" || (url.protocol === "http:" && ["localhost", "127.0.0.1", "[::1]"].includes(url.hostname)));
}, "Use HTTPS, or HTTP on loopback");

const sources = z.union([
  z.strictObject({ jwksFile: nonempty }),
  z.strictObject({
    discoveryUrl: keySourceUrl.optional(), jwksUrl: keySourceUrl.optional(),
    caFile: nonempty.optional(), bearerTokenFile: nonempty.optional(),
  }),
]);
const issuer = z.strictObject({
  name: nonempty, issuer: keySourceUrl, audiences: z.array(nonempty).min(1),
  algorithms: z.array(z.enum(["RS256", "RS384", "RS512", "PS256", "PS384", "PS512", "ES256", "ES384", "ES512", "EdDSA", "Ed25519"])).min(1).default(["RS256"]),
  keys: sources.default({}), maxTokenLifetimeSeconds: z.int().positive().optional(),
  clockSkewSeconds: z.int().min(0).max(300).default(60),
});
const rule = z.strictObject({
  issuer: nonempty, subjectPattern: nonempty.max(512), maxOrganizations: z.int().nonnegative(),
  handlePattern: nonempty.optional().transform(value => value === undefined ? undefined : new RegExp(value, "u")),
  organization: organizationCreateSchema.pick({ universeQuota: true }).default({}),
  serviceUser: z.strictObject({ name: serviceUserCreateSchema.shape.name, role: z.literal("admin") })
    .default({ name: "deployer", role: "admin" }),
});

/** A signed subject the Platform can store and compare exactly, as `WorkloadFederation.verify` accepts it. */
function storableSubject(value: string) {
  return !/[\p{Cs}\u0000]/u.test(value) && Buffer.byteLength(value) <= 1024;
}

/** A pipeline identity that holds deployment permissions: one exact subject of
 * one trusted issuer, never a pattern. It has no database row; the file is
 * the record. */
const deploymentWorkload = z.strictObject({
  // A service user's name, in printable ASCII: it travels in the actor id the
  // runtime receives as an HTTP header.
  name: serviceUserCreateSchema.shape.name.regex(/^[\x20-\x7e]+$/, "A deployment workload's name is printable ASCII"),
  issuer: nonempty,
  subject: nonempty.refine(storableSubject, "A workload subject is at most 1024 bytes of valid text"),
  serviceAccountUid: nonempty.optional(),
  actions: z.array(z.string()),
}).transform((workload, ctx) => {
  const allowed: readonly string[] = WORKLOAD_DEPLOYMENT_ACTIONS;
  const refused = workload.actions.filter(action => !allowed.includes(action));
  if (!workload.actions.length || refused.length) {
    ctx.addIssue({ code: "custom", message: `Deployment workload ${workload.name}: actions must be a non-empty list of ${WORKLOAD_DEPLOYMENT_ACTIONS.join(", ")}${refused.length ? `; ${refused.join(", ")} cannot be given to a deployment workload` : ""}` });
    return z.NEVER;
  }
  return { ...workload, actions: [...new Set(workload.actions)] as WorkloadDeploymentAction[] };
});

export type TrustedIssuer = z.infer<typeof issuer>;
export type EnrollmentRule = z.infer<typeof rule>;
export type DeploymentWorkload = z.infer<typeof deploymentWorkload>;

/** Match the full subject. Only '*' is special, and all other characters are literal. */
export function matchesSubject(pattern: string, subject: string) {
  const [prefix, ...parts] = pattern.split("*");
  if (!parts.length) return subject === prefix;
  const suffix = parts.pop()!;
  if (!subject.startsWith(prefix!) || !subject.endsWith(suffix)) return false;
  let offset = prefix!.length;
  for (const part of parts) {
    const index = subject.indexOf(part, offset);
    if (index < 0) return false;
    offset = index + part.length;
  }
  return offset <= subject.length - suffix.length;
}

export const federationConfig = z.strictObject({
  issuers: z.array(issuer).min(1), enrollment: z.array(rule).default([]),
  deploymentWorkloads: z.array(deploymentWorkload).default([]),
}).superRefine(({ issuers, enrollment, deploymentWorkloads }, ctx) => {
  const names = new Set(issuers.map(i => i.name));
  if (names.size !== issuers.length || new Set(issuers.map(i => i.issuer)).size !== issuers.length)
    ctx.addIssue({ code: "custom", message: "Trusted issuer names and identifiers must be unique" });
  const patterns = new Set<string>();
  for (const r of enrollment) {
    const key = JSON.stringify([r.issuer, r.subjectPattern]);
    if (!names.has(r.issuer) || patterns.has(key))
      ctx.addIssue({ code: "custom", message: "Enrollment rules must identify a trusted issuer and a unique subject pattern" });
    patterns.add(key);
  }
  // One identity is either an organization's pipeline or a deployment workload, never both.
  const workloadNames = new Set<string>();
  const identities = new Map<string, string>();
  for (const workload of deploymentWorkloads ?? []) {
    const { name, issuer: issuerName, subject } = workload;
    if (workloadNames.has(name)) ctx.addIssue({ code: "custom", message: `Deployment workload ${name} is declared more than once` });
    workloadNames.add(name);
    if (!names.has(issuerName)) ctx.addIssue({ code: "custom", message: `Deployment workload ${name} names issuer ${issuerName}, which is not a trusted issuer` });
    // Deployment-wide write must not accept a token of unbounded lifetime.
    else if (issuers.find(i => i.name === issuerName)?.maxTokenLifetimeSeconds === undefined)
      ctx.addIssue({ code: "custom", message: `Deployment workload ${name} names issuer ${issuerName}, which sets no maxTokenLifetimeSeconds; a deployment workload's issuer must bound its tokens' lifetime` });
    const key = JSON.stringify([issuerName, subject]);
    const other = identities.get(key);
    if (other !== undefined && other !== name) ctx.addIssue({ code: "custom", message: `Deployment workloads ${other} and ${name} declare the same issuer and subject` });
    identities.set(key, name);
    const enrolling = enrollment.find(r => r.issuer === issuerName && matchesSubject(r.subjectPattern, subject));
    if (enrolling) ctx.addIssue({ code: "custom", message: `Deployment workload ${name}: enrollment rule ${enrolling.subjectPattern} also matches its subject; an identity is an organization's pipeline or a deployment workload, never both` });
  }
});

export function readFederationConfig(path: string) {
  return federationConfig.parse(parse(readFileSync(path, "utf8")));
}
