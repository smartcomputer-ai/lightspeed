# Universe templates

A template declares credentials, model defaults, MCP servers, profiles, and
workspaces with their files once. Platform writes them into every universe
the template is installed in and keeps them equal to the template: they
cannot be edited in the universe, they change when the template changes,
and they are removed when the template drops them or is uninstalled. Use
one when many universes need the same setup, such as a company MCP server, a ready profile, or a
default model. A [universe document](configuration-as-code.md) configures
one named universe; a template reaches every universe its rules select,
including ones created later.

Templates exist only in Platform. A Platform Admin writes them with the CLI
and decides where they apply, or a pipeline does as a
[deployment workload](configuration.md#manage-shared-vaults-and-templates-from-a-pipeline)
with `manageTemplates`. Required templates are always installed. A
universe's Owners install the templates offered to it. A universe created directly on the runtime is outside every template
until a Platform Admin adopts it.

A template never holds a secret. A credential it uses takes one of three
forms:

- **One value for everyone.** An MCP server names a credential in a
  [shared vault](../using-lightspeed/models-and-credentials.md#understand-shared-vaults),
  which holds the value. List the vault under `vaults` in the template, and
  give the vault rules that offer or require it where the template applies.
- **A value each universe sets.** The template declares the credential
  without a value. An Operator or Owner sets it once with **Set value** on
  **Credentials**.
- **Sign-in per universe.** The MCP server has an OAuth authentication
  policy and no credential. Someone in each universe signs in.

## Write a template document

Save this as `config/analyst-tools.yaml`. It shows each section and all three
credential forms.

```yaml
schemaVersion: 1
kind: template
handle: analyst-tools
displayName: Analyst tools
description: Warehouse, tracker and docs access with a ready analyst profile.
tags: [mcp, data]
metadata: { vendor: internal }

appliesTo:
  - { scope: organization, organization: data-team, mode: required }
  - { scope: personalOrganizations, mode: offered }

vaults: [analyst-keys]

credentials:
  # No value: each universe sets its own token.
  - credentialId: tracker-token
    displayName: Issue tracker (your own token)
    audience: https://tracker.example.com

modelDefaults:
  agentRun: { providerId: anthropic, apiKind: "anthropic:messages", model: claude-sonnet-5-5 }

mcpServers:
  # One key for everyone, held in the analyst-keys shared vault.
  - serverId: warehouse
    displayName: Data warehouse
    serverUrl: https://mcp.warehouse.example.com/mcp
    defaultServerLabel: warehouse
    allowedTools: [list_schemas, describe_table, run_query]
    headers:
      x-api-key: { type: credential, credentialId: warehouse-key, vault: analyst-keys }

  # Each universe's own token, from the credential above.
  - serverId: tracker
    displayName: Issue tracker
    serverUrl: https://tracker.example.com/mcp
    defaultServerLabel: tracker
    authPolicy: { type: requiredBearer }
    credential: { type: credential, credentialId: tracker-token }

  # Each universe signs in.
  - serverId: docs
    displayName: Company docs
    serverUrl: https://docs.example.com/mcp
    defaultServerLabel: docs
    authPolicy: { type: requiredOAuth, resource: https://docs.example.com/mcp }

profiles:
  - profileId: analyst
    displayName: Analyst
    instructions:
      type: text
      text: Answer data questions from the warehouse. Name the tables you used.
    config:
      features:
        mcp:
          servers:
            - serverId: warehouse
            - serverId: tracker
            - serverId: docs
```

The envelope describes the template:

| Field | Meaning |
| --- | --- |
| `handle` | Required. The template's deployment-wide name: 1 to 63 lowercase letters, digits, and hyphens, not starting or ending with a hyphen. |
| `displayName`, `description` | Shown to Owners and Platform Admins. |
| `tags` | Labels for grouping and filtering under **Admin → Platform → Templates**. |
| `metadata` | String facts about the template, with the same limits as a universe's metadata. `icon` and `iconColor` choose its picture; see [Give it a picture](#give-it-a-picture). |
| `appliesTo` | Where the template applies. See [Choose where it applies](#choose-where-it-applies). |
| `vaults` | Shared vaults the template attaches while it is installed, by handle or ID. A vault is attached only where one of its own rules offers or requires it for the universe; elsewhere the entry is reported and the install is incomplete. |

The sections `credentials`, `modelDefaults`, `mcpServers`, and `profiles`
take the same entries as in a
[universe document](configuration-as-code.md#sections). Every section is
optional. A profile can be an include such as `- file: profiles/analyst.json`;
the CLI reads it and stores the template with the profile inlined.

A template profile that attaches the template's MCP servers makes a new
universe usable at once. A template never changes profiles it does not own,
so a template that only adds a server leaves attaching it to the universe.

### Give it a picture

Owners see each template with a picture. Two `metadata` keys choose it,
from the illustrations and colors a universe's icon uses:

```yaml
metadata: { icon: data, iconColor: teal }
```

| Key | Value |
| --- | --- |
| `icon` | An illustration name, in lowercase with hyphens: `data`, `research`, `security`, `support`, `tool-chest`. The names are those under **Settings → General → Appearance** in any universe. |
| `iconColor` | `slate`, `red`, `orange`, `amber`, `green`, `teal`, `blue`, `violet`, or `pink`. `default`, or no key, leaves it uncolored. |

A missing or unknown name shows the default illustration. Platform does not
check these values, so look at the picture after a change.

Like any metadata change, a new picture does not apply the template again.

### Add workspaces and files

`workspaces` gives every universe the template is installed in a workspace
with files, such as skills, prompts, reference data, archives, or images.
Each workspace is owned whole by the template.

```yaml
workspaces:
  # The files are the whole workspace, kept equal to the template.
  - workspaceId: team-skills
    displayName: Team skills
    contents: managed
    files:
      - path: .agents/skills/review        # a folder, read from disk
        from: skills/review
      - path: .agents/prompts/style.md     # a file written inline
        content: |
          Write in plain English.
      - path: data/reference.zip           # any size
        from: data/reference.zip

  # Agents and people fill it; the files only seed it.
  - workspaceId: notes
    displayName: Notes
    files:
      - path: README.md
        content: Notes for this project.
```

`contents` says what the files are:

| `contents` | Meaning |
| --- | --- |
| `managed` | The files are the whole workspace. It is read-only, attached to profiles with `read` access only, and replaced when the template's files change. It is deleted when the template drops it or is uninstalled. |
| `open` (default) | The files seed a workspace that does not exist yet. After that, its contents belong to the universe and no apply changes them. When the template drops it or is uninstalled, the workspace stays as an ordinary one. |

Each `files` entry has a `path` relative to the workspace root and one of:

- `content`: the file's text.
- `contentBase64`: the file's bytes, base64 encoded.
- `from`: a file or folder on disk, relative to the document that holds the
  entry. For a workspace included with `- file: ...`, it is relative to the
  included file. A folder is read whole, and a link inside it is read as
  what it points to. A file keeps its executable bit.
- `directory`: a folder's files listed inline, each with a `path` relative
  to the folder and `content` or `contentBase64`.

Set `executable: true` on a file written inline to make it executable.

The CLI builds one snapshot per workspace. `config diff` uploads nothing.
`config apply` uploads the files to the template store, a hidden universe
that Platform maintains, then saves the template with each workspace's
snapshot reference.

When a workspace needs a new snapshot, Platform asks the runtime to copy
it into the target universe. The runtime transfers only the files the
target lacks. If the copy is interrupted, the next apply reuses any files
already stored there. The target owns an independent copy of the snapshot
under the same reference.

### What a template refuses

The CLI and Platform refuse the whole template, before anything is stored,
when it has:

- A credential with `secretFrom` or another secret value.
- A `literal` value under the header `api-key` or `x-api-key`. Use a
  `credential` reference instead.
- A `modelDefaults` slot that clears a model instead of setting one.
- An entry that a universe document would refuse, a reserved header, or
  the same ID twice in one section.

### Limits

| What | Limit |
| --- | --- |
| Entries in one template, each model default slot and each workspace counting as one | 200 |
| Size of one template, as stored, without its workspaces' files | 2 MiB |
| Files of one template's workspaces | 16 GiB and 100,000 files in total |
| Rules in one template | 50 |
| Tags | 16, each 1 to 32 characters, each listed once |
| `displayName` | 1 to 120 characters |
| `description` | 1 to 2,000 characters |
| `metadata` | 32 entries; keys 1 to 64 bytes and values 1 to 256 bytes; no `lightspeed.` prefix |
| Templates installed in one universe | 16 |

## Choose where it applies

`appliesTo` lists the template's rules. Each rule has a `scope` and a `mode`.

| Scope | Reaches |
| --- | --- |
| `deployment` | Every universe Platform manages. |
| `organization` | The universes of the organization named by `organization`, a handle or ID. |
| `personalOrganizations` | The universes of every personal organization. |

| Mode | Effect |
| --- | --- |
| `required` | The template is installed in every universe the rule reaches. Owners cannot uninstall it. |
| `offered` | The template is listed in the settings of the universes the rule reaches, for their Owners to install. |

When rules of both modes reach a universe, required wins. A rule reaches
existing universes as well as new ones.

A required rule can add `takeOver: true`. It lets the template replace a
resource that already uses one of its IDs, as long as no other template owns
it. See [Collisions and takeover](#collisions-and-takeover). An offered rule
cannot take over; the Owner decides that when installing it.

A rule with `starter: true` hands the template out as a copy instead of
installing it. The copy creates what is missing and nothing more: nothing
is managed afterwards, later template changes do not arrive, and the
universe can edit or delete what it got. A required starter rule copies
once per universe; an offered one copies when an Owner chooses **Add**. A
starter rule cannot take over. Use it for content meant to be tailored,
such as a profile people rewrite.

`appliesTo` replaces the template's rules when given. Leaving it out keeps
the stored rules. An empty list removes them all, which uninstalls the
template everywhere. A rule that is removed or narrowed uninstalls the
template from the universes it no longer reaches. Only a Platform Admin or a deployment workload with
`manageTemplates` can create or change a template.

To give a whole deployment a default model, write a template with
`modelDefaults` and a `{ scope: deployment, mode: required }` rule.

## Apply a template

Use a [Platform CLI connection](../using-lightspeed/cli.md#connect-to-platform)
as a Platform Admin, or as a deployment workload with `manageTemplates`. A
direct runtime connection refuses template documents.

```bash
lightspeed config diff -f config/analyst-tools.yaml
lightspeed config apply -f config/analyst-tools.yaml
```

`diff` shows the change to the template and, for each universe it changes,
whether the template is installed or uninstalled there and what each entry
would do:

```text
template analyst-tools
  create      template/analyst-tools
      data-research: installed, create credentials/tracker-token, create modelDefaults/agentRun, skip mcpServers/warehouse (held by a resource no template owns), create mcpServers/tracker, create mcpServers/docs, create profiles/analyst
  1 to change, 0 unchanged
```

The plan also names a universe that lacks a shared vault an entry refers to.
For a change that reaches many universes, it details the first ones and
counts the rest. Template documents can share a directory with organization,
vault, and universe documents; `apply` processes templates after vaults and
before universes.

Saving a template writes nothing to the runtime. Platform stores it, and a
background process applies it in each universe that needs it shortly
afterwards, usually within seconds. A runtime that is unavailable does not block the
save.

To check progress, open **Admin → Platform → Templates** and select the
template. **Where it applies** lists its rules. **Installed in** lists each
universe the template is installed in, with its status and **Report**. The
page shows the document read-only; change it with the CLI. **Apply to all**
writes the template into every universe it is installed in again.

To write a stored template back to a file:

```bash
lightspeed config export --kind template --template analyst-tools -o config/analyst-tools.yaml
```

A template whose workspaces have files also needs `--files-dir`. The export
writes each workspace's files to a folder of that directory named after the
workspace and names them in the document with `from`, so applying the
export gives the same files. A workspace's folder must be empty or missing.

```bash
lightspeed config export --kind template --template analyst-tools \
  -o config/analyst-tools.yaml --files-dir config/analyst-tools-files
```

To delete a template, open it and choose **Delete template**. It is
uninstalled from every universe, which removes what it manages there.
Choose **Unlink instead (keep copies)** to leave everything in each universe
as its own, editable resources. Copies made by a starter rule stay either
way.

## What an apply does

An apply writes one template into one universe. It works through
credentials, then model defaults, MCP servers, workspaces, and profiles, in
document order. Platform records which template owns each resource ID in the
universe.

- **Creates what is missing.** A resource with the entry's ID that does not
  exist is created, and the template owns it from then on.
- **Leaves other resources alone.** A resource that already exists under the
  same ID and that the template does not own is skipped and reported, unless
  takeover is on.
- **Locks what it manages.** Platform refuses to edit, delete, or revoke a
  managed resource, from the web app, the CLI, and the API alike, with a
  conflict that names the template. A universe can still set a managed
  credential's value, sign in on a managed MCP server, and use managed
  resources, for example by attaching a managed server to its own profile.
  To vary a managed profile, copy it under a new ID. A change made directly
  on the runtime, past Platform, lasts until the next apply.
- **Keeps credential values and sign-ins.** An apply never sets, replaces,
  or clears a credential's value. A universe's sign-in on an MCP server is
  kept, unless the template changes the server's URL or OAuth resource.
- **Leaves matching resources as they are.** An entry that has not changed
  since the last apply, and whose resource still matches it, changes
  nothing. A managed resource that is missing is created again.
- **Removes what the template drops.** An entry dropped from the template
  is removed at the next apply, in the reverse of the apply order: a
  credential is revoked, a model default slot is cleared, and a managed
  workspace is deleted. An open workspace is released and stays. Renaming
  an entry removes the old resource and creates the new one. Resources of
  the universe's own that use a removed one stop working; the plan names
  them.
- **Continues past problems.** A skipped or failed entry does not stop the
  entries after it.

A template is applied in a universe when it is installed there (a universe
is created or adopted, a rule starts reaching the universe, or an Owner
installs an offered template), when the template's sections or its takeover
setting in that universe change, when someone asks with **Apply now** or
**Apply to all**, when a Platform Admin uses **Recreate on engine** on the
universe, and when an earlier attempt could not reach the runtime. Nothing
else triggers an apply. There is no periodic repair, so a change made
directly on the runtime stays until one of these happens. Changing only the display name,
description, tags, or metadata does not apply the template again.

A template's status in a universe is **Applied**, **Pending** (waiting to be applied),
**Incomplete** (an entry was skipped or failed), or **Out of date** (applied
before the template last changed).

### Collisions and takeover

A universe already in use may hold an MCP server or profile under an ID the
template uses. By default the template skips it, and its status there shows
**Incomplete**. A model default collides when the universe has already set
that slot, so a universe that chose its model keeps it unless the template
takes over.

With takeover, the apply replaces such a resource with the template's entry,
and the template owns it from then on. Takeover never takes an ID from
another template. When two templates use one ID, the first to claim it keeps
it.

A skipped entry is claimed once its ID is free. After removing or renaming
the existing resource, use **Apply now**.

## Install templates in a universe

A universe's required templates are always installed and arrive with it.
When a universe is created, Platform applies them before it finishes, within
a short time limit, and completes the rest in the background. Owners install
offered templates in the universe's settings.

![Templates card in universe settings, showing the required Starter kit template as applied with its report expanded, the offered Sentry template with a Take over existing resources checkbox and an Install button, and the Apply now button.](../images/universe-templates.png)

*Demo data: a required template with its last report, and an offered
template the universe has not installed.*

1. Open **Settings → General → Templates**. Required templates show a lock
   and say where they are required. Offered templates show **Install** or
   **Uninstall**, and offered starter templates show **Add**.
2. To let an offered template replace resources that already use its IDs,
   select **Take over existing resources** before installing it.
3. Choose **Install**. Review what the change would do in this universe,
   then choose **Confirm**.
4. Open **Report** under a template to see what its last apply did with each
   entry.

**Uninstall** ends an offered install after a review that lists what will
be removed and what depends on it. It removes everything the template
manages in the universe. **Keep as editable copies** ends the install
instead and leaves everything as the universe's own, editable resources.
Changing **Take over existing resources** on an installed template applies
it again under the new setting. **Apply now** writes every installed
template again.

Managed resources show **Managed by template** followed by its name on
**MCP servers**, **Profiles**, **Credentials**, **Workspaces**, and the model
defaults under **Models**, and offer no edit or delete action.

## Install templates from a universe document

Through Platform, a universe document's `templates` lists the offered
templates the universe installs, by handle or ID:

```yaml
schemaVersion: 1
kind: universe
handle: research
organization: research-team
templates: [analyst-tools]
```

Required templates are always installed and are not listed. A template that
is required or not offered is left out with a warning; `--strict` turns the
warning into a conflict. Removing a template from the list uninstalls it,
which removes what it manages, and `templates: []` uninstalls every offered
template. A starter template removed from the list leaves its copy. Leaving
the field out leaves the installed templates alone. Takeover is chosen on the **Templates** card. Changing the
list needs an Owner.

A universe document and a template never manage the same resource. An entry
whose ID a template owns in the universe is reported as a conflict. Leave it
out of the document, or remove it from the template. Exporting a universe
through Platform leaves out resources a template owns and lists the offered
templates the universe installs under `templates`.

## Troubleshooting

| What you see | Cause and fix |
| --- | --- |
| **Incomplete**, an entry **Skipped**, held by a resource no template owns | The universe already had a resource with that ID. Remove or rename it and choose **Apply now**, or turn on takeover. |
| **Incomplete**, an entry **Skipped**, held by another template | Another template owns that ID in the universe. Change the ID in one of the templates. |
| **Incomplete**, an entry **Failed** | The runtime refused the entry; the report gives its message. A missing shared vault or a model the deployment does not allow are common causes. Fix the template or the universe, then apply again. A failed entry is not retried on its own. |
| **Pending** with "The runtime could not be reached" | Platform retries on its own, after 30 seconds and then at growing intervals of up to an hour. Check Platform's runtime connection. **Apply now** retries at once. |
| An MCP server shows **Needs sign-in** | It signs in per universe and nobody has signed in yet. Open it under **MCP servers** and choose **Connect**. |
| A server's requests fail with a template credential | The credential has no value in this universe yet. Set it with **Set value** on **Credentials**. |
| An edit is refused because a resource is managed by a template | Change it in the template. For an offered template, **Uninstall** with **Keep as editable copies** makes the resources the universe's own. |
| An install is **Incomplete** with a vault entry skipped | No rule of that shared vault offers or requires it for the universe. Give the vault a rule that reaches the universe. |
