# Build your first agent

In this guide you build a release editor: an agent that reads a list of changes
and writes release notes. It gets its instructions from a **profile** and its
files from a **workspace**, so you can start the same agent again and again.

You need a running Lightspeed and the `lightspeed` command from
[Get started](quickstart.md). The agent works only with files, so it needs no
machine.

## Write the source material

Create a folder with one file. The product in it is fictional.

```bash
mkdir -p release-editor/files
cat > release-editor/files/changes.md <<'EOF'
# Changes for Acorn 1.2

- Added a CSV export button to the activity page.
- Fixed a bug that showed completed tasks as overdue.
- Renamed the "Members" settings page to "Team".
- Existing API requests and saved data are unchanged by this release.
EOF
```

## Describe the agent

A profile says how an agent starts: its instructions, what it may use, and the
files it sees. Save this as `release-editor/profile.json`:

```json
{
  "profileId": "release-editor",
  "displayName": "Release editor",
  "instructions": {
    "type": "text",
    "text": "You write release notes from the source material in /workspace. Use only the facts in that material. Do not invent benefits or compatibility claims. Write short, clear paragraphs for people who use the product. Save the result as a file, then report its path and anything that needs a review."
  },
  "config": {
    "features": { "vfs": { "workingDirectory": "/workspace" } }
  },
  "provision": {
    "vfs": [
      { "path": "files", "linkPath": "/workspace", "workspaceId": "release-notes" }
    ]
  }
}
```

- `instructions` describe the work. They do not give the agent any access.
- `config.features` gives access. `vfs` is the virtual file system, which holds
  files without a machine. The agent starts in its `workingDirectory`. Web search
  and other features stay off because the profile does not name them.
- `provision` uploads the local folder `files` into the workspace
  `release-notes`. The agent sees it at `/workspace` and may change it.

The profile names no model, so the agent uses the default of your universe. To
choose one, see [Models and credentials](../using-lightspeed/models-and-credentials.md).

Import the profile:

```bash
lightspeed profile import release-editor/profile.json
```

## Give it a task

```bash
lightspeed chat --profile release-editor --tool-details
```

Send this message:

```text
Read changes.md and write release notes to release-notes.md. Use the headings
"New", "Fixed", and "What to expect", and at most 150 words. Read the saved file
again to check it.
```

You see each file that the agent reads and writes, and then its answer. With
`--tool-details`, the chat also shows what each tool was given and returned, so
you do not have to rely on the agent's own report.

## Look at the result

The file is in the workspace, not on your computer. Leave the chat with Ctrl+D
and ask for the workspace's snapshot, a frozen copy of its files:

```bash
lightspeed workspace read release-notes
```

Download the files with the snapshot reference from the output, which starts
with `sha256:`:

```bash
lightspeed workspace snapshot download SNAPSHOT_REF ./result
cat result/release-notes.md
```

Check that the text contains the export button, the corrected overdue status,
and the renamed page, and nothing that `changes.md` does not say.

## Ask for a change

Open the same session again:

```bash
lightspeed chat --resume
```

```text
Address the reader as "you" in release-notes.md. Keep the headings and all
facts.
```

This starts another **run** in the same **session**. The agent still knows the
conversation.

`lightspeed chat --profile release-editor` without `--resume` starts a new
session: the same instructions and the same workspace, but no memory of this
conversation. If two sessions must not share files, give each its own workspace.

## Change the agent

Edit `profile.json` and import it again. New sessions use the new version.
Existing sessions keep their setup until you apply the profile to them.

The import also uploads the folder `files` again and replaces what is in the
workspace, including the agent's `release-notes.md`. To change only the
instructions, remove `provision` and name the workspace instead:

```json
"config": {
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

## If the result is missing

| What you see | What to check |
| --- | --- |
| The agent writes the release notes into the chat, but not into a file | Ask for a saved file, and check that the attachment has `edit` access. |
| The agent cannot find `changes.md` | The agent sees it as `/workspace/changes.md`. Check `linkPath` in the profile. |
| A changed profile has no effect | The session still has the old setup. Start a new one. |
| The file contains claims that are not in the source | Make the instructions stricter, or ask for a correction. A successful tool call only means that a file was written. |

## Next

- [Sessions and runs](../using-lightspeed/sessions-and-runs.md): steer an agent
  while it works, queue messages, and answer its questions.
- [Workspaces and skills](../using-lightspeed/workspaces-and-skills.md): add
  project instructions and reusable procedures.
- [Environments](../environments/overview.md): let the agent run commands.
- [API and SDKs](../integrating-and-extending/api-and-sdks.md): start this agent
  from a program.
