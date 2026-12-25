# Workspaces and skills

A workspace holds files that agents can read and edit without a machine. This
page shows how to get files in and out, how to give an agent access to them, and
how to keep project instructions and reusable procedures next to the work.

The files live in Lightspeed's **virtual file system** (VFS). They stay when a
session ends, and several sessions can work on the same workspace.

The examples continue the `release-notes` workspace from [Build your first
agent](../getting-started/first-agent.md).

## Get files in

The CLI uploads a folder as a **snapshot**: a fixed copy of all its files with a
reference that starts with `sha256:`. A **workspace** points at a snapshot. When
an agent changes a file, the workspace moves on to a new snapshot.

```bash
lightspeed workspace snapshot upload ./release-notes
lightspeed workspace create SNAPSHOT_REF --id release-notes --display-name "Release notes"
lightspeed workspace list
```

Use the snapshot reference that `upload` prints. In a script, take it from the
JSON output:

```bash
ref=$(lightspeed workspace snapshot upload ./release-notes --json | jq -r .snapshotRef)
lightspeed workspace create "$ref" --id release-notes
```

`workspace create` without a reference makes an empty workspace. Create or
update the workspace soon after the upload: the runtime removes files that
nothing refers to after a grace period, seven days by default.

Two shortcuts do the same in one step:

- `lightspeed chat --upload ./release-notes` starts a chat with a new workspace
  that has a copy of the folder. Nothing is written back to your computer.
- A [profile
  document](profiles-and-instructions.md#import-local-files-with-the-profile)
  can name a folder that `profile import` uploads.

What an upload contains:

- **All files, also hidden ones.** `.git`, `.env`, and `node_modules` are
  included, and `.gitignore` has no effect. Upload a clean copy if the folder
  contains secrets or generated files.
- Symbolic links and special files are left out, with a warning.
- At most 10,000 files, 1 TiB in total, and 64 levels of folders. `--max-files`,
  `--max-total-bytes`, `--max-file-bytes`, and `--max-depth` change these
  limits.
- Files that the universe already has are not sent again. If an upload stops,
  repeat the command, and it continues with the missing parts.

## Get files out

`workspace read` shows the current snapshot. Download it into a folder:

```bash
ref=$(lightspeed workspace read release-notes --json | jq -r .headSnapshotRef)
lightspeed workspace snapshot download "$ref" ./result
```

The folder is created if it does not exist. Files that already match are kept,
and other files in the folder stay as they are.

A program can read a single file without a snapshot:

```bash
curl --fail-with-body --get \
  -H "Authorization: Bearer $LIGHTSPEED_API_TOKEN" \
  --data-urlencode "path=/release-notes.md" \
  "$LIGHTSPEED_API_URL/api/v1/universes/$LIGHTSPEED_UNIVERSE/vfs/workspaces/release-notes/files/content"
```

The TypeScript SDK has `readWorkspaceFile` for this.

## Replace the content of a workspace

Upload the changed folder, then point the workspace at the new snapshot:

```bash
lightspeed workspace read release-notes
lightspeed workspace snapshot upload ./release-notes
lightspeed workspace update release-notes SNAPSHOT_REF --expected-revision REVISION
```

The new snapshot replaces the **complete** content. To change a few files,
download the current snapshot first, edit the files, and upload the folder
again.

Use the `revision` from `workspace read`. If an agent has changed the workspace
since then, the update is refused and nothing is lost. Without
`--expected-revision`, your content replaces the agent's.

`lightspeed workspace delete release-notes` deletes the workspace. Remove it
from the profiles that attach it as well.

## Attach files to a session

A profile or a session configuration names the workspaces that the agent sees:

```json
{
  "features": {
    "vfs": {
      "workingDirectory": "/workspace",
      "workspaces": [
        { "path": "/workspace", "workspaceId": "release-notes", "access": "edit" }
      ]
    }
  }
}
```

| Setting | Meaning |
| --- | --- |
| `path` | Where the agent sees the files. Each path is absolute, and two attachments cannot overlap. |
| `workspaceId` | The workspace to attach. |
| `snapshotRef` | A fixed snapshot instead of a workspace. It needs `read` access. |
| `access` | `read` lets the agent list, read, and search files. `edit` also lets it write, edit, and patch them. |
| `workingDirectory` | Where relative paths start. The default is `/`. |

The attachment gives the agent the file tools. Access is checked for each path,
so an `edit` attachment does not open a `read` attachment beside it.

For a chat, use options instead. They replace an attachment that the session has
at the same path:

```bash
lightspeed chat --workspace release-notes --workspace-path /workspace --workspace-access read
```

Sessions that attach the same workspace share its files. A change by one session
is visible to the others the next time they read the file. Give sessions
separate workspaces when their results must not mix, and attach a snapshot when
a task must keep reading the same version.

To move files between a workspace and a machine, see [Transfer between VFS and
an environment](../environments/vfs-transfer.md). An attached workspace does not
appear on the machine by itself.

## Update files and handle concurrent edits

An edit fails with a conflict if the file has changed since the agent read it.
Changes to other files do not matter. Lightspeed never merges two edits. The
agent has to read the file again and repeat the change.

`apply_patch` checks the whole patch before it writes, so a patch that does not
fit changes nothing. The writes themselves are not one transaction. If a file
changes in between, the result lists what was written and what was not. A move
between two workspaces writes the new file first, so a failure can leave both.

Edits and moves keep a file's executable flag.

## Share an immutable file in an answer

A file in a workspace can change after the agent has answered. To hand over the
exact version, ask the agent to create a reference with its `vfs_reference`
tool:

```text
Save the finished notes to /workspace/release-notes.md. Use vfs_reference for that
file, then include the returned link in your final answer.
```

The answer then contains a link such as `[Release notes](file:HANDLE)`. The link
belongs to this version of the file, even after the file is changed, moved, or
deleted. `![Preview](file:HANDLE)` marks an image that a client can display.

The terminal chat prints the link as text. A program finds the file in the
`attachments` of the tool call: the entry with the same `handle` has the name
and the `blobRef`, whose content you get with `blobs/read`.

- Writing or reading a file does not create a reference. The agent has to ask
  for it.
- For a file on a machine, the agent first copies it into a workspace with
  `vfs_capture`.
- A sub-agent's file reaches the agent that called it only if the sub-agent
  links it in its final answer. See [Return file
  attachments](subagents-and-federation.md#return-file-attachments).

## Add project instructions

Instruction files hold the rules of a project, next to its files. Create
`.lightspeed/prompts/instructions.md` in the folder that you upload:

```markdown
# Acorn release documentation

The change list in /workspace/changes.md is the source for release claims.
Use "Acorn 1.2" as the release name. If the change list says nothing about
compatibility, do not claim compatibility.
```

Turn loading on with `prompts` in the profile, then upload the folder and import
the profile:

```json
"vfs": {
  "workspaces": [
    { "path": "/workspace", "workspaceId": "release-notes", "access": "edit" }
  ],
  "prompts": {}
}
```

- Lightspeed looks in `.agents/prompts` and `.lightspeed/prompts` of each
  attached workspace. It loads every `.md` and `.txt` file directly in these
  folders, but not in subfolders.
- Files are ordered by name. No name is special. Prefixes such as `010-` and
  `020-` set the order.
- A file with more than 65,536 characters is left out. So is a file that would
  bring the total above 262,144 characters.
- `"prompts": { "roots": ["/workspace/team-prompts"] }` searches other folders
  **instead of** the default ones. Each root is an absolute path inside an
  attachment.
- Remove `prompts` to stop loading.

The files are read again before the next run starts, while the session is idle.
[Combine profile text with workspace
instructions](profiles-and-instructions.md#combine-profile-text-with-workspace-instructions)
explains how they work together with the profile's text.

## Add a skill

A skill is a procedure for a certain kind of task. The agent sees only its name
and description, and reads the rest when a task calls for it. Each skill is a
folder with a `SKILL.md` file. Create
`.lightspeed/skills/release-review/SKILL.md`:

```markdown
---
name: release-review
description: Use when checking release notes against a supplied change list.
---

# Review release notes

Read /workspace/changes.md and /workspace/release-notes.md.

For each claim in the release notes, find the entry in the change list.
Report unsupported claims, missing changes, and unclear source material.
Quote enough text to make each difference easy to find.

Finish with a short assessment and the changes that need a person's review.
Ask before you edit either file.
```

The workspace now looks like this:

```text
release-notes/
├── changes.md
├── release-notes.md
└── .lightspeed/
    ├── prompts/
    │   └── instructions.md
    └── skills/
        └── release-review/
            └── SKILL.md
```

Turn discovery on with `"skills": {}` beside `prompts`. Lightspeed looks in
`.agents/skills` and `.lightspeed/skills` of each attached workspace, for
folders directly below them that contain `SKILL.md`.
`"skills": { "roots": [...] }` replaces these folders, as for `prompts`.

The frontmatter needs `name` and `description`. `short_description` is optional.

| Field | Longest value |
| --- | --- |
| `name` | 128 characters |
| `description` | 2,048 characters |
| `short_description` | 256 characters |

A description can have several lines. Lightspeed joins them into one and then
counts the characters. A field that is too long, or that contains control
characters, makes the skill invalid. It is left out with a warning that names
the file, and the other skills still load. The text below the frontmatter has no
limit.

A skill gives no access. If it tells the agent to run a script, the session also
needs a machine with `exec` access.

## Use a skill

The agent chooses skills by their description. You can also ask for one:

```text
Use the release-review skill to check the Acorn release notes.
Report what you find without editing files.
```

In the terminal chat, `/skills` lists the skills of the session and lets you
choose one. `/skill SKILL_ID` selects one directly. The ID can differ from the
name. This sends a message that asks the agent to read and follow the skill.
While a run is active, the message goes to that run.

The transcript shows whether the agent read `SKILL.md`. In a long conversation,
the text can be compacted like everything else, and the agent can read it again.
Use instruction files for rules that must always be present.

For programs, `session/skills/list` returns the skills, where they are, and the
warnings.

## Discover skills installed on a machine

Skills and instructions can also come from the machine that the session works
on. Turn them on for environments:

```json
{
  "features": {
    "environments": {
      "environments": [
        {
          "environmentId": "ENVIRONMENT_ID",
          "default": true,
          "access": "read",
          "workingDirectory": "/workspace/project"
        }
      ],
      "skills": {},
      "prompts": { "roots": ["./team-prompts"] }
    }
  }
}
```

By default, Lightspeed looks in `.agents` and `.lightspeed` below the working
directory and below the home directory of the user that runs the commands. It
does not look in parent folders. `roots` replaces all of these. A root can be
absolute or relative to the working directory, for example `./.claude/skills`.

The files have the same format as in a workspace. Files larger than 64 KiB are
left out, here also `SKILL.md`. If the instruction files on the machine have
more than 262,144 characters together, none of them is used. If a skill exists
in a workspace and on the machine, both are listed.

- **When:** Lightspeed looks only while the session is idle. A skill that is
  installed during a run appears before the next one. After a switch to another
  machine, only the new machine's skills are listed.
- **The machine must be online.** The search does not wake a machine, and it
  does not keep one awake.
- **If the search fails**, Lightspeed can keep the last list for the same
  machine and settings. The API marks it as `stale` and adds a warning. The list
  then does not prove that a file still exists.
- A folder that cannot be read, or a `SKILL.md` that is too large, produces a
  warning. Other skills still appear.

## If files or instructions are missing

| What you see | What to check |
| --- | --- |
| The agent cannot find a file | The agent sees `path` from the attachment plus the path in the workspace. Check the session's configuration. |
| Writing fails | The attachment needs `edit` access, and a snapshot never accepts writes. |
| An instruction file has no effect | Check that `prompts` is on and that the file is `.md` or `.txt`, directly in the folder. It is read before the next run. |
| A skill is not listed | Check that `skills` is on, the folder is directly below the root, the file is named `SKILL.md`, and the frontmatter is complete. `session/skills/list` returns a warning for each file that was left out. |
| The agent does not follow a skill | Check in the transcript whether the agent read it. Choose it with `/skill`. |
| An update reports a conflict | Someone changed the workspace. Download the current files, add your change, and upload again. |
| Your upload replaced an agent's files | The old snapshot can still exist for a while. If you know its reference, try to point the workspace back at it with `workspace update`. |
