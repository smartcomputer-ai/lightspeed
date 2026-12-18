# Pre-provision company users

Create company users before they first sign in, so their organization
memberships and universe access are ready on day one. A directory sync job
writes each person once, keyed by a stable directory ID. The person's first
[company sign-in](single-sign-on.md) binds their identity to that record.
Lightspeed doesn't sync your directory on a schedule. Your job decides when to
call it.

Provisioning prepares an account. It never admits anyone. Every sign-in still
needs the user or admin entitlement from your provider. Provisioning also
can't make anyone a Platform Admin. Company sign-in must be configured before
you provision.

To [prepare a personal universe before first sign-in](../deployment/configuration-as-code.md#prepare-a-personal-universe-before-first-sign-in),
put a personal organization document alongside your universe documents.
You can also call `platform/organizations/ensure-personal` through
`ensurePersonalOrganization` in TypeScript or `ensure_personal_organization`
in Python. Pass `dryRun: true` to preview the operation. Use the returned
`organizationId` for universe creation after applying. A preview returns
`null` for that ID when the organization doesn't exist yet.

This operation requires a Platform Admin or a deployment workload with
`managePersonalUniverses`. If your directory job already provisions users,
pass their Platform `userId` so the workload preparing universes doesn't
need `provisionCompanyUsers` as well. The operation never resets a person's
sign-in identity or transfers their organization.

## How a provisioned user signs in

`platform/users/put` creates or updates a company user by `externalId`. Use
an identifier your directory never reassigns, such as an immutable object ID
or employee number. Don't use an email address or display name. External IDs
are case-sensitive. Emails are stored in lowercase and must be unique across
all accounts. If email is the only shared attribute, have the bridge generate
and persist an opaque ID for each person. The provider doesn't need to know
that ID. Configure the Platform as follows and restart it:

```text
LIGHTSPEED_PLATFORM_OIDC_BINDING_MODE=email
LIGHTSPEED_PLATFORM_OIDC_AUTO_CREATE=true
```

This lets existing clients keep automatic sign-up while the bridge provisions
specific people ahead of time. Do not transfer an old bridge ID to a new
employee who inherits an address.

Each user is in one of these binding states. **Admin → Platform → Users**
shows the state in its **Binding** column.

| State | Meaning |
| --- | --- |
| `local` | A local password account. Provisioning doesn't manage local accounts or emergency administrators. |
| `unbound` | A company user waiting for its first matching sign-in from `expectedIssuer`. Shown as **Awaiting first sign-in**. |
| `bound` | A company user tied to an exact issuer and subject. Later sign-ins match on that pair. |

To bind the identity in advance, pass `identity` with the configured issuer
and the exact subject your provider will put in the ID token. The user is then
`bound` before the first sign-in. In `claim` mode the additional directory
claim check still applies.
Otherwise the user stays `unbound`, and the binding mode decides which first
sign-in can claim the record:

| `LIGHTSPEED_PLATFORM_OIDC_BINDING_MODE` | First sign-in claims an unbound user when |
| --- | --- |
| `exact` (default) | Never. Provision each user with `identity`, or set it later with an identity reset. |
| `email` | The ID token's email equals the provisioned email, ignoring case. A token with `email_verified: false` is refused. A token that omits `email_verified` is accepted. |
| `claim` | The claim named by `LIGHTSPEED_PLATFORM_OIDC_BINDING_CLAIM` equals `externalId` exactly. |

A sign-in is refused, and creates nothing, when its email belongs to a local
account, an emergency administrator, or a different company user, or when it
matches an unbound user that the binding mode doesn't let it claim.

Choose `email` only when your provider controls every email it issues and
never reassigns one. In this mode, if the ID token omits `email_verified`,
Lightspeed treats the address as verified for all company users, including
those created at sign-in. This grants [memberships declared by email](../deployment/configuration-as-code.md#configure-organizations-and-access)
and reports `email_verified: true` to connected apps that request the email
claim. Prefer `claim` with an immutable directory attribute, or `exact` when
your job knows each person's subject.

In `claim` mode, a provisioned user's later sign-ins must still carry the same
claim value. A missing or changed value refuses the sign-in and ends the
user's sessions.

`LIGHTSPEED_PLATFORM_OIDC_AUTO_CREATE` is independent of the binding mode.
With the default `true`, an entitled person with no matching user gets a new
account at sign-in. Set it to `false` so that only provisioned people and
people who already have accounts can sign in.

After binding, sign-in owns the user's name and email. A `put` can't change
the bound profile. A different email returns `409`; reconcile it with the
provider before retrying. See the [environment-variable
reference](../reference/environment-variables.md#platform-backend) for every
company sign-in setting.

## Give the job permissions

Run the sync job as a [deployment
workload](../deployment/configuration.md#manage-shared-vaults-and-templates-from-a-pipeline).
It authenticates with a short-lived workload token, and it holds only the
permissions you list for it in the federation file:

| Permission | What it allows |
| --- | --- |
| `provisionCompanyUsers` | List and read all users. Create and update company users by external ID, adopt existing company users, and suspend and restore company users. |
| `resetCompanyIdentities` | Clear a company user's identity, or replace it with a new subject from the configured issuer. |
| `manageMemberships` | List, add, change, and remove members of shared organizations, and explicit grants on their active and archived universes. It can list every shared organization's ID, handle, and name. It can't read anything inside a universe, and it can't reach personal organizations or organization settings. |

Platform Admins hold all three. The CLI exposes the directory operations
under `lightspeed platform user`: `list`, `show`, `put`, `reset-identity`,
`suspend`, and `restore`. Use `list --all` to follow every page.

```yaml
deploymentWorkloads:
  - name: directory-sync
    issuer: cluster
    subject: "system:serviceaccount:lightspeed-directory:sync"
    actions: [provisionCompanyUsers, manageMemberships]
  - name: identity-migration
    issuer: cluster
    subject: "system:serviceaccount:lightspeed-directory:migrate"
    actions: [resetCompanyIdentities]
```

Give `resetCompanyIdentities` to a separate workload that runs only during a
migration. Remove it from the file afterward. See [Understand the
risks](#understand-the-risks).

## Write a sync job

Install the TypeScript SDK as described in [Build with the API and
TypeScript client](../integrating-and-extending/api-and-typescript.md#prepare-an-endpoint-and-a-profile).
This job reads the workload token for each request, so a rotated projected
token is picked up automatically.

```ts
import { readFile } from "node:fs/promises";
import { LightspeedApiError, LightspeedClient } from "@lightspeed-ai/sdk";

const client = new LightspeedClient({
  endpoint: process.env.LIGHTSPEED_API_URL!,
  token: async () => (await readFile(process.env.LIGHTSPEED_API_TOKEN_FILE!, "utf8")).trim(),
});

interface DirectoryPerson {
  externalId: string;
  name: string;
  email: string;
  active: boolean;
  teams: { organizationId: string; role: "member" | "creator" | "admin" }[];
}

async function syncPerson(person: DirectoryPerson): Promise<void> {
  const { user } = await client.platform.putPlatformUser({
    externalId: person.externalId,
    name: person.name,
    email: person.email,
  });

  if (!person.active) {
    if (!user.suspended) {
      await client.platform.suspendPlatformUser({
        userId: user.id, expectedRevision: user.revision, reason: "Left the company directory",
      });
    }
    return;
  }

  for (const team of person.teams) {
    await client.platform.putOrganizationMember({
      organizationId: team.organizationId, userId: user.id, role: team.role,
    });
  }
}
```

The job can grant access as soon as `putPlatformUser` returns the user ID,
before the person signs in. To give access to one universe only, set the
organization's default universe access to **None** and add a grant:

```ts
await client.platform.putUniverseGrant({
  universe: "release-review",
  principal: { kind: "user", id: user.id },
  role: "contributor",
});
```

Remove access with `removeOrganizationMember` and `removeUniverseGrant`. The
rules in [Remove or change access](people-and-roles.md#remove-or-change-access)
apply. Suspended users can't be added to an organization. An unbound or
suspended user doesn't count as the organization's remaining Admin or a
universe's remaining Owner. Keep an active, bound Admin in each organization
before you hand it to provisioned users. To manage access by company group
instead, declare it in an [organization
document](../deployment/configuration-as-code.md#configure-organizations-and-access).

## Retry safely

Reconcile the desired state after an interrupted run:

- `putPlatformUser` creates the user once per `externalId`. Repeating it with
  the same values changes nothing and returns `created: false`. To change
  a pending email, pass the latest `expectedRevision`: changing the address
  changes who can claim an email-bound account.
- Membership and grant puts set the role. Repeating one leaves it unchanged.
- Suspend and restore change nothing when the user is already in that state.

Pass `expectedRevision` from a read whenever your write depends on what you
read. If someone else changed the user in between, including a sign-in that
bound the user or changed their email, the call fails with `409` and writes
nothing. A `409` also means an email, external ID, or identity is already
assigned to someone else. Read the user again and decide from the new state.

Retry a `LightspeedTransportError` when its `transient` property is true.
Treat a `LightspeedApiError` as final for that person. Log it and continue
with the next person.

```ts
for (const person of directory) {
  try {
    await syncPerson(person);
  } catch (error) {
    if (!(error instanceof LightspeedApiError)) throw error;
    console.error(person.externalId, error.status, error.message);
  }
}
```

## Adopt existing accounts

People who signed in before you started provisioning and people prepared
through an email-only personal organization can have company accounts
without an external ID. A `put` with their new `externalId` fails
with `409` because the email is taken. Adopt the existing account instead:

```ts
const { users } = await client.platform.listPlatformUsers({
  identitySource: "company", email: person.email,
});
const existing = users.find((u) => u.externalId === null);
if (existing) {
  await client.platform.putPlatformUser({
    externalId: person.externalId, name: person.name, email: person.email,
    adoptUserId: existing.id, expectedRevision: existing.revision,
  });
}
```

Adoption keeps the account's identity, memberships, sessions, and keys. Where
you can, also compare `identity.subject` with the directory. A wrong adoption
attaches someone else's account to that directory entry. Local accounts and
emergency administrators can't be adopted.

Before setting `LIGHTSPEED_PLATFORM_OIDC_AUTO_CREATE=false`, provision
everyone who should keep signing in. Existing accounts keep working without
adoption, but a person with no account is refused.

## Suspend and revoke access

Suspend a user when they leave the directory. `suspendPlatformUser` blocks
their requests and sign-ins and records your `reason` in the audit log. It
also removes their Platform role and ends everything they're signed in with:

- Browser and CLI sessions, and pending CLI device approvals.
- Personal API keys, which are deleted.
- Access granted to OAuth apps on their behalf.

Suspension doesn't stop running work, delete the account, or remove
memberships and grants. Cancel or close their running work separately.
Suspension and reset can take the last working Admin or Owner offline;
neither operation waits for a replacement. Arrange backup administrators
before a planned change. Don't delay offboarding to transfer ownership.

`restorePlatformUser` lifts the suspension. The person must sign in again,
and the provider must still grant an entitlement. Deleted keys and app access
don't come back. The person creates new keys.

Suspending a company user from **Admin → Platform → Users** has the same
effect. To end sessions without suspending the account, choose **Sign out
all sessions**.

## Migrate to another provider

A company identity is the pair of issuer and subject, so a new provider or
issuer means a new identity for everyone. Reset the identities instead of
creating new accounts, so people keep their work, personal universes, and
explicit grants. A reset accepts only the issuer that Platform is configured with, so
reset users after the switch.

1. Save the output of `listPlatformUsers` for company users. You need each
   user's `identity` to roll back. The list returns at most 500 users per
   page. Follow `nextCursor` until it's `null`, or use the TypeScript
   `client.iteratePlatformUsers()` or Python `client.iterate_platform_users()`
   async iterator. Review policies that name
   the old issuer, subjects or groups; these declarations won't migrate with
   user IDs. Adopt users missing an external ID before switching to `claim`.
2. Register the application with the new provider. The provider ID in the
   redirect URL changes with the issuer. After the switch, read the new ID
   from `GET /api/login-config` and register that redirect URL.
3. In a maintenance window, change `LIGHTSPEED_PLATFORM_OIDC_ISSUER` and the
   client settings. Temporarily disable automatic creation so a changed
   email can't create a second account. Restart every Platform replica.
   Company users can't sign in until you reset them.
4. Reset each user. If you know their new subject, pass it as `identity`. The
   user is bound to it right away. Otherwise, omit `identity`. The user
   becomes `unbound` and waits for the new issuer. This requires the `email`
   or `claim` binding mode. Reset pending users too, to replace their
   `expectedIssuer`. Re-enable automatic creation after verifying the cutover
   if it was previously enabled.
5. Sign in as an ordinary user and as a company administrator. Check that
   each one reaches their existing account.

```ts
for (const user of exported) {
  await client.platform.resetPlatformUserIdentity({
    userId: user.id,
    expectedRevision: user.revision,
    // In email or claim mode, let the next matching login bind the subject.
    reason: "Move to new identity provider",
  });
}
```

A reset ends the user's sessions, deletes their personal API keys and app
access, and removes their Platform role until they sign in again. Tell people
to create new keys after the migration. Use the same reset to repair a single
person whose provider account was recreated with a new subject.

If a retried reset fails with `409`, read the user again. A reset that
already succeeded has increased the revision.

### Roll back a migration

No operation undoes a reset. To roll back, restore the old issuer
configuration and restart every replica. Then reset each user to the
identity you saved in step 1, using their current revision. Users who signed
in through the new provider keep any work they did there, because it belongs
to the same account. Emergency administrators use local passwords and aren't
affected. Verify emergency access before you start.

## Understand the risks

The provisioning permissions control who an account belongs to and what it
can reach. Give each one to as few workloads as possible.

- `resetCompanyIdentities` can point any company account, including a
  Platform Admin's, at a different identity. Whoever then signs in as that
  identity takes over the account's work, personal universes, and
  memberships. Admin rights still come from the provider's entitlement. Use a
  separate workload and remove it from the federation file after the
  migration.
- `provisionCompanyUsers` decides which email or external ID can claim an
  unbound user. With `email` or `claim` binding, a wrong value lets someone
  else claim the user and the access prepared for them. Adoption has the
  same effect on an existing account. It can also suspend any company user,
  including a Platform Admin. Keep your emergency administrator verified.
- `manageMemberships` can make anyone an Organization Admin of any shared
  organization, which includes Owner access to every universe there. A
  workload that holds both this and `provisionCompanyUsers` can prepare a
  user and give them that access before anyone signs in.

Restrict who can obtain each workload's token, as described in [Restrict who
can act as it](../deployment/configuration.md#restrict-who-can-act-as-it).
**Admin → Platform → Audit log** records each change under the workload's
name, together with the user's new revision and the `reason` you passed.

## Verify provisioning

1. Provision a test user and add them to a shared organization. Sign in as
   that person and check that the organization and universe appear
   immediately.
2. Check that the user's state is now `bound` and that their identity matches
   the provider's issuer and subject.
3. With `LIGHTSPEED_PLATFORM_OIDC_AUTO_CREATE=false`, sign in as an entitled
   person who isn't provisioned and check that the sign-in is refused.
4. Suspend the test user and check that their session and keys stop working.
   Restore them and sign in again.
5. Run the sync twice and check that the second run changes no revisions.
