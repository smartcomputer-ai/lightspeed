import { createHash } from "node:crypto";
import { and, eq, or, sql } from "drizzle-orm";
import { createRemoteJWKSet, decodeJwt, jwtVerify, type JWTPayload } from "jose";
import { z } from "zod";
import { schema, type Db } from "@lightspeed-ai/platform-db";
import type { OidcConfig } from "./env.js";
import { auditIdentity } from "./identity-audit.js";
import { PERSONAL_KEY_CONFIG } from "./api-key-config.js";

/** With the user locked, invalidate credentials that would otherwise start
 * working again on the next successful admission. Service keys are unrelated. */
export async function revokeCompanyCredentials(tx: Pick<Db, "delete">, id: string) {
  await tx.delete(schema.session).where(eq(schema.session.userId, id));
  await tx.delete(schema.deviceCode).where(eq(schema.deviceCode.userId, id));
  await tx.delete(schema.apikey).where(and(eq(schema.apikey.configId, PERSONAL_KEY_CONFIG), eq(schema.apikey.referenceId, id)));
  await tx.delete(schema.oauthAccessToken).where(eq(schema.oauthAccessToken.userId, id));
  await tx.delete(schema.oauthRefreshToken).where(eq(schema.oauthRefreshToken.userId, id));
  await tx.delete(schema.oauthConsent).where(eq(schema.oauthConsent.userId, id));
  await tx.delete(schema.oauthAppGrants).where(eq(schema.oauthAppGrants.userId, id));
}

export function companyProviderId(config: OidcConfig): string {
  // Better Auth keys accounts by provider id + subject. Pin that namespace
  // to the exact issuer so changing deployments cannot take over accounts.
  return `company-${createHash("sha256").update(config.issuer).digest("hex").slice(0, 24)}`;
}

export interface LoginIdentity {
  userId: string;
  accessVersion: number;
  checkedAt: Date;
  source: "company" | "password";
  // Browser callbacks span the admission transaction and Better Auth session creation.
  binding?: { subject: string; revision: number };
}

export function applicationAccess(claims: JWTPayload, config: OidcConfig) {
  const value = claims[config.groupsClaim];
  const groups = typeof value === "string" ? [value] : value;
  // Claim names and values are opaque. No splitting, prefixes or role parsing.
  if (!Array.isArray(groups) || !groups.every((group) => typeof group === "string")) {
    return { admitted: false, admin: false };
  }
  const admin = groups.includes(config.adminGroup);
  return { admitted: admin || groups.includes(config.userGroup), admin };
}

export function companyClaimsReader(config: OidcConfig) {
  let accessKeys: ReturnType<typeof createRemoteJWKSet> | undefined;
  return async (tokens: { idToken?: string; accessToken?: string }) => {
    // Generic OAuth calls this only after its signature, issuer, audience and
    // nonce verification. Requiring the token closes its UserInfo fallback.
    if (!tokens.idToken) throw new Error("missing_id_token");
    const identity = decodeJwt(tokens.idToken);
    if (identity.iss !== config.issuer || typeof identity.sub !== "string" || !identity.sub ||
        typeof identity.exp !== "number" || typeof identity.iat !== "number" || identity.iat > Date.now() / 1000 + 30 ||
        identity.exp <= Date.now() / 1000 ||
        (Array.isArray(identity.aud) && identity.aud.length > 1 && identity.azp === undefined) ||
        (identity.azp !== undefined && identity.azp !== config.clientId)) throw new Error("invalid_identity");
    let claims = identity;
    if (config.claimsToken === "access") {
      if (!tokens.accessToken || !config.audience) throw new Error("missing_access_token");
      if (!accessKeys) {
        const response = await fetch(config.discoveryUrl, { signal: AbortSignal.timeout(10000), redirect: "error" });
        if (!response.ok) throw new Error("discovery_unavailable");
        const metadata = await response.json() as { issuer?: unknown; jwks_uri?: unknown };
        if (metadata.issuer !== config.issuer || typeof metadata.jwks_uri !== "string") throw new Error("invalid_discovery");
        const url = new URL(metadata.jwks_uri);
        if (url.protocol !== "https:" && !(url.protocol === "http:" && ["localhost", "127.0.0.1", "[::1]"].includes(url.hostname))) throw new Error("invalid_jwks_url");
        accessKeys = createRemoteJWKSet(url);
      }
      const verified = await jwtVerify(tokens.accessToken, accessKeys, {
        issuer: config.issuer, audience: config.audience,
        algorithms: ["RS256", "RS384", "RS512", "PS256", "PS384", "PS512", "ES256", "ES384", "ES512"],
        requiredClaims: ["sub", "exp", "iat"],
      });
      if (verified.payload.sub !== identity.sub || typeof verified.payload.iat !== "number" || verified.payload.iat > Date.now() / 1000 + 30) throw new Error("invalid_access_identity");
      claims = verified.payload;
    }
    const rawGroups = claims[config.groupsClaim];
    const values = typeof rawGroups === "string" ? [rawGroups] : rawGroups;
    const directoryGroups = Array.isArray(values) && values.length <= 10000 && values.every(g => typeof g === "string" && g.length <= 2048) ? [...new Set(values as string[])] : [];
    return { identity, access: { ...applicationAccess(claims, config), directoryGroups } };
  };
}

// Email binding trusts the configured issuer when it omits the claim.
export function companyEmailVerified(config: OidcConfig, identity: JWTPayload): boolean {
  return identity.email_verified === true || (config.bindingMode === "email" && identity.email_verified === undefined);
}

export async function admitCompanyIdentity(
  db: Db, config: OidcConfig, identity: JWTPayload,
  access: { admitted: boolean; admin: boolean; directoryGroups?: string[] },
): Promise<LoginIdentity | null> {
  const subject = identity.sub;
  if (!subject || identity.iss !== config.issuer) return null;
  const now = new Date();
  const mode = config.bindingMode ?? "exact";
  const claim = mode === "claim" && config.bindingClaim ? identity[config.bindingClaim] : undefined;
  const externalId = typeof claim === "string" && claim.length > 0 ? claim : undefined;
  const email = z.email().safeParse(identity.email).data?.toLowerCase();
  const emailVerified = companyEmailVerified(config, identity);
  const providerId = companyProviderId(config);
  const { user, account } = schema;
  return db.transaction(async (tx) => {
    // Resolve every key together. A conflicting row must never turn into a
    // fresh signup, even when another callback is binding or renaming it.
    const matches = await tx.select().from(user).where(or(
      and(eq(user.oidcIssuer, config.issuer), eq(user.oidcSubject, subject)),
      email ? eq(sql`lower(${user.email})`, email) : undefined,
      externalId ? eq(user.externalId, externalId) : undefined,
    )).orderBy(user.id).for("update");
    const existing = matches.find(row => row.oidcIssuer === config.issuer && row.oidcSubject === subject);
    const target = existing ?? matches[0];
    if (target && (target.identitySource !== "company" || target.emergencyAdmin)) return null;

    // A changed or missing pinned claim cannot renew a previous admission.
    const pinMismatch = existing?.provisionedAt && mode === "claim" && (!externalId || existing.externalId !== externalId);
    if (!access.admitted || pinMismatch) {
      if (existing) {
        await tx.update(user).set({ directoryGroups: [], companyAdmitted: false, role: "user", accessVersion: sql`${user.accessVersion} + 1` })
          .where(eq(user.id, existing.id));
        await tx.delete(schema.session).where(eq(schema.session.userId, existing.id));
        await auditIdentity(tx, { actorId: existing.id, action: "company.access", targetId: existing.id, outcome: "denied", details: { admitted: false, admin: false } });
      }
      return null;
    }
    if (target?.banned) return null;
    if (!email || matches.length > 1) {
      // A failed profile refresh must still remove an obsolete admin grant.
      if (existing?.role === "admin" && !access.admin) {
        await tx.update(user).set({ role: "user", directoryGroups: access.directoryGroups ?? [] }).where(eq(user.id, existing.id));
        await auditIdentity(tx, { actorId: existing.id, action: "company.access", targetId: existing.id, details: { admitted: true, admin: false } });
      }
      return null;
    }
    if (!existing && target) {
      if (!target.provisionedAt || target.oidcIssuer !== null || target.oidcSubject !== null ||
          (target.expectedIssuer !== null && target.expectedIssuer !== config.issuer)) return null;
      const byEmail = mode === "email" && target.email.toLowerCase() === email && emailVerified;
      const byClaim = mode === "claim" && externalId !== undefined && target.externalId === externalId;
      if (!byEmail && !byClaim) return null;
    }
    if (!target && config.autoCreate === false) return null;

    const accounts = await tx.select({ userId: account.userId, providerId: account.providerId, accountId: account.accountId })
      .from(account).where(or(
        and(eq(account.providerId, providerId), eq(account.accountId, subject)),
        target ? eq(account.userId, target.id) : undefined,
      ));
    if (existing) {
      if (accounts.length !== 1 || accounts[0]?.userId !== existing.id ||
          accounts[0].providerId !== providerId || accounts[0].accountId !== subject) return null;
    } else if (accounts.length) return null;

    const id = target?.id ?? crypto.randomUUID();
    const name = typeof identity.name === "string" && identity.name.trim() ? identity.name :
      typeof identity.preferred_username === "string" && identity.preferred_username ? identity.preferred_username : email;
    const profile = {
      name, email, emailVerified, directoryGroups: access.directoryGroups ?? [],
      role: access.admin ? "admin" : "user", companyAdmitted: true, providerCheckedAt: now, updatedAt: now,
      oidcIssuer: config.issuer, oidcSubject: subject, expectedIssuer: null,
    };
    let revision = 0;
    if (target) {
      const changed = !existing || target.name !== name || target.email !== email || target.emailVerified !== profile.emailVerified;
      revision = target.provisioningRevision + (changed ? 1 : 0);
      await tx.update(user).set({ ...profile, provisioningRevision: revision }).where(eq(user.id, id));
    } else {
      await tx.insert(user).values({ id, ...profile, identitySource: "company", createdAt: now });
    }
    if (!existing) {
      await tx.insert(account).values({
        id: crypto.randomUUID(), userId: id, providerId, accountId: subject, createdAt: now, updatedAt: now,
      });
      if (target) await auditIdentity(tx, { actorId: id, action: "company.bind", targetId: id, details: { mode } });
    }
    if (!existing?.companyAdmitted || (existing.role === "admin") !== access.admin) {
      await auditIdentity(tx, { actorId: id, action: "company.access", targetId: id, details: { admitted: true, admin: access.admin } });
    }
    return { userId: id, accessVersion: target?.accessVersion ?? 0, checkedAt: now, source: "company", binding: { subject, revision } };
  }, { isolationLevel: "repeatable read" });
}
