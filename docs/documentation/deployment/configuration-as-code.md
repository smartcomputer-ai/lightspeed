# Configuration as code

Keep universe and organization configuration in YAML or JSON. Review
changes with `lightspeed config diff`, then apply the same files to each
deployment with its own secrets. For process settings such as storage and
Temporal, see [Configure a deployment](configuration.md).

## Before you start

Use a [Platform CLI connection](../using-lightspeed/cli.md#connect-to-platform)
for organizations, memberships, universe grants, and templates. For a
pipeline, use a Platform service-user key for shared organization resources.
A pipeline that prepares personal universes or manages shared vaults and
templates can run as a
[deployment workload](configuration.md#manage-shared-vaults-and-templates-from-a-pipeline),
with no stored key. A direct runtime connection can
apply universe resources. Keep the runtime token in your infrastructure
secret store.

### Platform permissions

| Work | Who can do it |
| --- | --- |
| Create a shared organization or set its universe quota | Platform Admin |
| Set organization policy or manage service users and their keys | Organization Admin |
| Register or update an organization app | Organization Admin using a human session, a service-user API key, or a federated service-user identity |
| Create a universe in an organization | Organization Creator or Admin |
| Change universe settings or access | Universe Owner |
| Choose the offered templates a universe installs | Universe Owner |
| Create or change a shared vault | Platform Admin, or a deployment workload with `manageVaults` |
| Create or change a template | Platform Admin, or a deployment workload with `manageTemplates` |
| Declare a personal organization | Platform Admin, or a deployment workload with `managePersonalUniverses`. A workload also needs `provisionCompanyUsers` unless it supplies an existing Platform user ID. |
| Create or configure a personal organization's universes | Its person, a Platform Admin, or a deployment workload with `managePersonalUniverses` |
| Create company users or suspend and restore them | Platform Admin, or a deployment workload with `provisionCompanyUsers` |
| Reset a company user's identity | Platform Admin, or a deployment workload with `resetCompanyIdentities` |
| Set shared organization members or universe grants | Organization Admin, universe Owner for grants, Platform Admin, or a deployment workload with `manageMemberships` |
| Write ordinary universe resources such as profiles, credentials, or MCP servers | Universe Operator or Owner |
| Bind a deployment provider limited to selected universes | Platform Admin |

When a Platform Admin creates a universe in a shared organization they don't belong to, pass
`--owner-user USER_ID` or `--owner-service-user SERVICE_USER_ID` to name its
first Owner. The principal must already belong to the target organization.
An Organization Admin can also use these flags to appoint someone else.

A key's restrictions apply alongside the principal's role. Allow discovery,
the reads needed for planning, and the writes needed for applying. A key
restricted to existing universe UUIDs cannot create another universe. See
[API keys and service access](../access-and-security/api-keys-and-service-access.md).

## Write a universe document

Save this as `config/release-review.yaml`. It defines a review profile in a
universe named `release-review`.

```yaml
schemaVersion: 1
kind: universe
handle: release-review
displayName: Release Review

profiles:
  - profileId: reviewer
    displayName: Reviewer
    instructions: { type: text, text: "Review the change and report risks." }
```

Lightspeed finds the universe by its deployment-wide handle and creates it
when absent. With a Platform connection, set `organization` to the
organization's handle or select an organization with `--organization
ORGANIZATION_ID` when creating the universe. The selected organization is
only a creation default. To check that an existing universe belongs to the
expected organization, put `organization` in the document.

### Sections

Add sections for the resources you want to manage. Each entry uses the
corresponding [HTTP API](../../../crates/api/contract/api-reference.md) fields.
Use [the generated configuration schema](#validate-a-document-as-you-write-it)
to see exact types for each section.

| Section | What it configures |
| --- | --- |
| `credentials`, `providers`, `modelDefaults` | External credentials, providers, and models for agent runs and speech-to-text. |
| `mcpServers` | MCP connections. |
| `profiles` | Agent profiles. Write instructions as text or include an entry with `file: profiles/reviewer.json`, relative to the document. |
| `registrationKeys`, `environments` | Registration keys and registered, provisioned, or external environments. |
| `environmentProviders` | Bindings to deployment providers that are limited to selected universes. |
| `workspaces` | Workspaces the document owns, each with `contents` (`managed` or `open`) and its `files`, written inline or read from disk with `from`. The CLI uploads the files straight into the universe. See [Add workspaces and files](universe-templates.md#add-workspaces-and-files). |
| `vaults` | Through Platform, the offered shared vaults the universe chooses, in order; required vaults are not listed. On a direct runtime connection, the universe's complete list of shared vaults. See [Declare a shared vault](#declare-a-shared-vault). |
| `templates` | Platform only. The offered templates the universe installs, by handle or ID, at most 16; required templates are always installed and are not listed. Removing one uninstalls it and keeps what it added. See [Declare a template](#declare-a-template). |

A template owns the resources it writes in a universe. A `credentials`,
`modelDefaults`, `mcpServers`, or `profiles` entry whose ID a template owns
in that universe is reported as a conflict, and nothing is written. Leave the
entry out of the document, or remove it from the template.

In `providers[]`, a model provider can use the same ID as its model
selection, such as `openai`. The spelling `model:openai` also works.
Both resolve to the same credential record, which plans and exports
identify as `model:openai`. Use that full ID for an environment's
`providerKey` reference.

### Declare a shared vault

A `vault` document declares a shared vault's credentials and providers, in the
same entry shapes as a universe document, and through Platform where it
applies. Applying it through Platform needs a Platform Admin or a deployment
workload with `manageVaults`.

```yaml
schemaVersion: 1
kind: vault
handle: research-keys
displayName: Research keys
appliesTo:
  - { scope: organization, organization: research-team, mode: required }
  - { scope: personalOrganizations, mode: offered }
providers:
  - providerId: openai
    config: { type: modelApiKey }
    secretFrom: { env: OPENAI_API_KEY }
```

`appliesTo` replaces the vault's rules when given and keeps them when left
out. Each rule has a `scope` (`deployment`, `organization` with its handle or
ID, or `personalOrganizations`), a `mode` (`required` or `offered`), and an
optional `position`. The plan names the universes that gain or lose the vault.
A direct runtime connection has no rules and refuses `appliesTo`.

A universe document's `vaults` lists the offered vaults it chooses:

```yaml
kind: universe
handle: release-review
organization: research-team
vaults: [design-tools]
```

`apply` processes organization documents, then vault documents, then template
documents, then universe documents, so a vault and the universes that use it
can live in one directory.

### Declare a template

A `template` document declares universe resources that the Platform writes
into every universe the template is installed in. It has a universe document's
`credentials`, `modelDefaults`, `mcpServers`, `profiles`, and `workspaces`
sections, in the same entry shapes, and never a secret.

```yaml
schemaVersion: 1
kind: template
handle: triage-tools
displayName: Triage tools
description: A shared profile for sorting new issues.
appliesTo:
  - { scope: organization, organization: research-team, mode: offered }
profiles:
  - profileId: triage
    displayName: Triage
    instructions: { type: text, text: "Sort new issues by severity." }
```

Templates exist only in the Platform. Applying a template document needs a
Platform connection and a Platform Admin or a deployment workload with
`manageTemplates`; for anyone else the plan reports a conflict. `appliesTo` works as a vault's does, without `position`; a
required rule can also set `takeOver: true`. The plan lists each universe
that would change and what the template would write there.

A universe document's `templates` lists the offered templates the universe
installs:

```yaml
kind: universe
handle: release-review
organization: research-team
templates: [triage-tools]
```

When `apply` creates a universe, the Platform applies its required templates
first. If they own entries of the document, `apply` stops after creating the
universe. Remove those entries and run `apply` again. See
[Universe templates](universe-templates.md) for what a template can hold, how
it reaches universes, and what it writes.

### Environment provider allocation

A deployment provider serves every universe by default. To use one,
declare a provisioned environment with its `providerId` and `templateId`.
When a Platform Admin restricts a provider to selected universes, the
universe needs a binding. A Platform Admin can declare that binding as an
`environmentProviders` entry with the `providerId`. Leaving one out keeps
its existing binding.

### Environment entries

An environment entry names its `environmentId` and its `source`.

| Source type | Fields |
| --- | --- |
| `registered` | `registrationKeyId` and daemon `name`. See [Declare fixed machines](../environments/registered-daemons.md#declare-fixed-machines-before-their-daemons-register). |
| `provisioned` | `providerId`, `templateId`, and optional `idle` settings. |
| `external` | `endpoint`. |

A profile can refer to one of these environments by ID. To pass an external
token to processes there, create the credential with `exposure: retrievable`
before binding it. See [Environment credentials](../environments/credentials.md).

### Give a model endpoint or an MCP server a header

Headers can be a `literal` visible to readers of the endpoint or a
`credential` whose token the runtime attaches to its requests. Use a
credential for secret values.

```yaml
credentials:
  - credentialId: tracker-token
    displayName: Issue tracker
    secretFrom: { env: TRACKER_TOKEN }

mcpServers:
  - serverId: tracker
    serverUrl: https://tracker.example.com/mcp
    defaultServerLabel: tracker
    headers:
      x-api-key: { type: credential, credentialId: tracker-token }
```

The default `brokered` exposure keeps the token available to runtime
requests. For model endpoints, put the same header form under
`providers[].config.endpoint.headers`.

### Validate a document as you write it

Generate the schema with the CLI version you use to apply the files:

```bash
lightspeed config schema > lightspeed-configuration.schema.json
```

For the YAML language server, add
`# yaml-language-server: $schema=./lightspeed-configuration.schema.json`
and adjust the path relative to the YAML file. Unknown fields are errors.

## Configure organizations and access

With a Platform connection, declare a shared organization alongside its
universes. Save this example as `config/research-team.yaml`.

```yaml
schemaVersion: 1
kind: organization
handle: research-team
displayName: Research
baseUniverseRole: viewer
defaultProtected: true
membershipPolicy:
  directoryGroupMappings:
    - { issuer: https://login.example.com, group: research, role: member }
serviceUsers:
  - name: deployer
    role: member
    keys:
      - name: ci
        secretFrom: { file: /run/secrets/deployer-key }
        expiresAt: "2027-12-31T00:00:00Z"
```

Earlier documents spell `displayName` as `name`; that spelling still works,
and export writes `displayName`. An organization document can set the
default universe role for people (`baseUniverseRole: null` means grants
only), deletion protection defaults
(`defaultProtected`, `requireProtected`), and an organization quota
(`universeQuota: null` follows the deployment default). Its
`membershipPolicy` can name people or company groups. See
[People and roles](../access-and-security/people-and-roles.md).

Add an `access` section to the universe document to give the deployer access.

```yaml
organization: research-team
access:
  serviceUsers:
    - { name: deployer, role: operator }
```

Service users get their universe access from explicit grants or organization
Admin authority. A universe can also declare `access.members` and
`access.directoryGroupMappings` in the shape of `membershipPolicy`, using
universe roles. The people referenced there need organization membership.

### Identify a person

Use one of these four references in `membershipPolicy.members`,
`access.members`, or `personal`. For membership, add a `role` to the same
entry, for example `{ externalId: "Employee-42", role: member }`.

| Reference | Matches |
| --- | --- |
| `{ email: ada@example.com }` | A verified address, ignoring case. |
| `{ issuer: https://login.example.com, subject: "42" }` | An exact OIDC issuer and subject pair. |
| `{ externalId: "Employee-42" }` | The stable, case-sensitive directory ID stored on a company account. |
| `{ userId: "u-42" }` | The exact Platform account ID in this deployment. |

Membership entries grant roles when a person matches. They never create
accounts. Use a directory ID that will never be reassigned. A value in a
sign-in token alone does not set the account's `externalId`. Use
[company user provisioning](../access-and-security/company-user-provisioning.md)
to assign it. For a group, use `directoryGroupMappings` instead.

Email entries in `membershipPolicy.members` and `access.members` match
verified addresses, ignoring case. If the ID token omits `email_verified`,
Lightspeed treats the address as verified only when the person signs in with
[`LIGHTSPEED_PLATFORM_OIDC_BINDING_MODE=email`](../access-and-security/company-user-provisioning.md#how-a-provisioned-user-signs-in).
An explicit `false` never grants access by email. After an upgrade or a change
of binding mode, users keep their stored verification status until they sign
in again. Reapplying the configuration does not refresh identity claims.

`apply` processes organization documents before universe documents, so both
can live in one directory. It replaces the declared organization
`membershipPolicy` when supplied, or each part of the universe's people or
group policy when supplied. Other manually assigned grants and memberships
stay in place. Leaving out a service user, its key, or its universe grant
keeps it.

### Prepare a personal universe before first sign-in

Save two files in the same directory. The first, `ada.yaml`, identifies the
person. This example assumes [company sign-in with email binding](../access-and-security/company-user-provisioning.md#how-a-provisioned-user-signs-in)
and a provider that controls email assignment.

```yaml
schemaVersion: 1
kind: organization
handle: personal-ada
personal:
  email: ada@example.com
```

The second, `office.yaml`, is an ordinary universe document. Use a provider
and template available to this universe. You can add profiles, workspaces,
vaults and templates as usual.

```yaml
schemaVersion: 1
kind: universe
handle: ada-office
displayName: Office
organization: personal-ada
environments:
  - environmentId: office
    source: { type: provisioned, providerId: pods, templateId: default }
```

Run `lightspeed config diff --strict -f DIRECTORY` and review the plan.
Then run `lightspeed config apply --strict -f DIRECTORY`. The person becomes
the organization's Admin and the universe's first Owner. Their first sign-in
still requires the provider's application entitlement. Environment creation
can take longer than the apply. Check the environment's status before
promising a machine is ready.

Use any of the [four person references](#identify-a-person) to find an
existing account. Omit `role` because the person owns the organization.
Groups cannot own a personal organization. To prepare a new company account
in the same document, supply the fields for your binding mode.

| Fields | When to use them |
| --- | --- |
| `email` | Prepare a company user in email binding mode. |
| `email`, `externalId` | Supply the directory's immutable identifier. In claim mode it must match the binding claim. |
| `email`, `identity: { issuer, subject }` | Pre-bind an exact company identity. Required for a new user in exact mode. You can also supply `externalId`. |

For a new company user, `name` is optional and defaults to the email address
until first sign-in. Omitting `externalId` leaves the account without a
directory ID. A directory job can [adopt the account](../access-and-security/company-user-provisioning.md#adopt-existing-accounts)
later.

The handle must be unique across the deployment. Keep it stable. If the
person already has a personal organization, Platform keeps its original
handle. Other documents in the same run can use the declared handle as an
alias. Include the declaration on later runs that use the alias.

A personal organization document accepts only `schemaVersion`, `kind`,
`handle`, and `personal`. Reapplying it preserves the existing user profile
and ownership. A handle that belongs to another person or a shared
organization causes a conflict. Leave out `--enroll` and the initial Owner
flags. Declare each person once per run. To prepare several universes for
one person, reference the same organization from each universe document.

### Register an organization app

Add `apps` to the organization document to provision an OAuth client for a
server-side application. The handle identifies the registration within this
organization. Users sign in through Lightspeed and the app can act with their
current access inside the selected universes.

```yaml
schemaVersion: 1
kind: organization
handle: research-team
apps:
  - handle: user-guide
    name: User Guide
    redirectUris: [https://guide.example.com/auth/lightspeed/callback]
    universes:
      kind: selected
      universeIds: [11111111-1111-4111-8111-111111111111]
    tokenEndpointAuthMethod: client_secret_basic
    secretFrom: { file: /run/secrets/user-guide-client-secret }
```

Generate the client secret once, for example with
`python -c 'import secrets; print("lsc_" + secrets.token_urlsafe(48))'`,
and supply it from your secret store to the pipeline and the app. The
selected universe IDs must already exist in this organization. Use
`universes: { kind: organization }` for access across its universes.

Run `lightspeed config diff -f config` and `lightspeed config apply -f config`
with an organization admin service user's API key or federated workload
identity. The installer can also call `platform/organizations/apps/put`
directly with the handle, desired settings, and `clientSecret`. Its response
includes the client ID for the app's login configuration. The Apps page also
shows the ID, and `platform/organizations/apps/list` returns managed apps
with their handles and client IDs. Reapplying the same settings preserves the ID, secret, and
active grants. Changing the supplied secret replaces it in place. Adding
a redirect URI, widening the universe scope, or setting `enabled: false`
revokes existing grants. Keep app declarations in source control. As with
service-user keys, organization exports omit their secret-backed declarations.

### Manage a declared service-user key

Generate the secret with `lightspeed platform api-key generate-secret` and
save it in your secret store. Refer to it with `secretFrom`. The key's
`restrictions` and `expiresAt` describe its full desired state. Omit
`restrictions` for an unrestricted key acting within the service user's
authority. Omit `expiresAt` for a key that does not expire, where deployment
policy permits it.

Declaring a key needs a person's `lightspeed connect login` session, or a
key created with `--allow-service-user-keys` by an Organization Admin of that
organization. Any other key is reported as a conflict before anything is
written, so an unattended pipeline uses such a key.

Changing the secret in the store and applying replaces the key in place.
Its ID stays the same and the old secret stops working immediately. Use a
second key when consumers must switch without interruption. Exports omit key
entries, so keep declared keys in the source documents you maintain.

## Supply secrets

Use `{ env: NAME }` or `{ file: PATH }` in a secret source. The CLI reads
the value, resolving relative paths from the document. Credentials,
providers, and registration keys use `secretFrom`.
When a key is shared with a daemon, supply the same value on both sides.

Check that the pipeline can read each mounted secret. A missing source stops
planning before writes. Changing a supplied secret appears as `(secret)`
in the diff. The report never prints the value.

### Leave a value to the UI

A token credential or a `modelApiKey` provider may leave out `secretFrom`.
The document then sets up everything except the value, and someone sets the
value later. One apply can prepare a new universe whose secrets are not in
your pipeline:

```yaml
credentials:
  - credentialId: tracker-token
    displayName: Issue tracker

providers:
  - providerId: openai
    displayName: OpenAI
    config: { type: modelApiKey }

mcpServers:
  - serverId: tracker
    serverUrl: https://tracker.example.com/mcp
    defaultServerLabel: tracker
    headers:
      x-api-key: { type: credential, credentialId: tracker-token }
```

The plan names what still needs a value:

```text
  create      credentials/tracker-token: no value; set it in the UI or with `lightspeed credential replace tracker-token`
  create      providers/model:openai: no API key; set it under Models
```

The credential is created active, without a value. The provider is created
without its API key. Both can be referenced like any other, but every use
fails until the value is set:

- An Operator or Owner sets the credential's value with **Set value** on
  **Credentials**, or with `lightspeed credential replace tracker-token
  --secret-stdin`.
- An Operator or Owner sets the provider's key with **Set key** on
  **Models**.

A credential's `exposure` is fixed when it is created, so declare
`exposure: retrievable` in the first apply if an environment or bot needs
the value. A provider that needs no key at all is a `modelEndpoint`
provider, not a `modelApiKey` provider without a key.

Choose one owner for each value. With `secretFrom`, apply
replaces a value set in the UI whenever it differs. Without them, apply
never writes or removes the value. A document cannot clear a provider's key;
use `lightspeed model provider put ID --clear-secret` for that.

## Check and apply

```bash
lightspeed config diff -f config/
lightspeed config apply -f config/
```

`-f` accepts files or directories. The CLI looks in subdirectories for
YAML and JSON files with a `kind`, skipping hidden files and directories.
`diff` exits with 0 for no changes, 2 for planned changes, and 1 for errors
or conflicts. Run it again after applying to check that the deployment
matches your files.

A name that does not resolve does not stop the run. A vault in `vaults` or a
template in `templates` that does not exist or is not offered to the
universe, a template in `templates` that is required there and so always
installed, and a rule naming an organization that does not exist are skipped
with a warning step that names them; everything else applies. A reference to
a credential in a skipped vault is still an error, because the record would
point at nothing. Add `--strict`
to `diff` or `apply` to treat warnings as conflicts, for example in a
pipeline.

The CLI checks all documents for conflicts before making any writes, then
applies changes in dependency order. If a write fails midway, fix the
cause and rerun. Earlier successful changes are already in place. If universe
creation was interrupted, reuse the provisioning UUID in the report with
`config apply --universe-id UUID -f FILE`.

### What apply changes, and what it leaves alone

`apply` reconciles the resources it names, including changes someone made
in the UI to those resources. Unlisted resources stay in place. When you
supply an environment's `credentials` list, it replaces that environment's
bindings. Omit the list to leave those bindings unmanaged. A credential
or provider without `secretFrom` keeps its stored value: apply updates its
other settings and never writes or removes the value. See
[Leave a value to the UI](#leave-a-value-to-the-ui).

Through Platform, a universe document manages its `credentials`,
`modelDefaults`, `mcpServers`, `workspaces`, and `profiles` as an installed
[template](universe-templates.md#what-an-apply-does) does: they show
**Managed by the universe document** and cannot be edited in the universe,
and an entry dropped from one of these sections is removed at the next
apply. An empty section removes everything the document managed there; a
section left out stops managing it and leaves its resources in place. A
document with `starter: true` only creates what is missing and manages
nothing.

Some values are fixed after creation, including an environment's source, a
registration key's identity mode, and a credential's exposure. Use a new ID
when changing one of those. To rename a universe, use
`lightspeed universe set-handle`, then update the document's handle before
applying again.

New universes created by a document are protected by default. For existing
universes, leaving out `protected` preserves their current setting. To
clear it through Platform, an Organization Admin or Platform Admin must set
`protected: false` and organization policy must permit it. See
[Managing universes](multi-tenancy.md#archive-and-delete-a-universe).

## Export a universe

```bash
lightspeed --universe release-review config export -o config/release-review.yaml
lightspeed --organization research-team config export --kind organization -o config/research-team.yaml
lightspeed config export --kind template --template triage-tools -o config/triage-tools.yaml
```

Exporting a template needs a Platform connection. Export it as a Platform
Admin to get all of its rules; anyone else can export only a template installed
in or offered to their universes, with the rules that reach those. A template
holds no secrets, so its export has no secret sources to bind.
Through Platform, a universe export lists the offered templates the universe
installs under `templates` and leaves out the resources templates own there.

Review the export before applying it to another deployment. It records
secret sources as placeholders, which you must bind in the target. A
credential or provider that has no value yet is exported without a secret
source, so applying the export leaves it waiting for its value. A
Platform export can include declared access and service-user grants when
the caller can read them. Manually granted roles for people, issued keys,
and credentials created through sign-in stay out of the export. Use
`--profiles-dir` to write profiles as separate files. A managed workspace's
files, and a template's workspace files, need `--files-dir`: each
workspace's files are written to a folder of that directory and named in
the document with `from`.

## Run it from a pipeline

Use the matching runtime image and invoke `/usr/local/bin/lightspeed`
explicitly as the job command. Set `LIGHTSPEED_API_URL` to the Platform's
`/api/v1` base and inject the service-user key as `LIGHTSPEED_API_TOKEN`.
Mount the configuration and its secret sources so the container user can
read them. A scheduled apply can detect and reconcile drift, or run apply
only when the configuration changes.

The credential that runs the pipeline must already exist. To bootstrap
the example organization and its first service-user key, apply the documents
as a Platform Admin, then use the new key to manage ordinary resources in
that universe. Use the admin connection later for access changes.

For registered daemons, apply their registration keys before starting the
daemon processes. See [Run registered daemons](../environments/registered-daemons.md).

## Limits

Organization, vault, template, and universe documents cover configuration
and access policy. Manage deployment settings,
provider registration, bots, and session retention through their own tools
or APIs. A document declares workspaces and their files; what agents and
people write into an open workspace stays outside it.
