# Connect a workspace to a machine

A workspace that is connected to an environment is an ordinary folder on that machine.
Lightspeed keeps both sides the same. Commands and programs use the files like any
others, and nobody copies anything.

Use it for:

- **Files that a machine needs**, such as scripts, templates and instructions. Change
  them once in the workspace, and every connected machine gets them.
- **Skills with scripts.** The skill is a folder on the machine, so its scripts run
  there.
- **Results.** What an agent writes into the folder is in the workspace a moment later,
  and stays there when the machine goes away.
- **A shared library** that agents on several machines read and improve.

The connection belongs to the machine, like its [variables](variables.md). Every
session and bot that uses the machine finds the folder there.

## Connect one

```bash
lightspeed environment workspace connect workstation release-notes \
  --access edit --description "Release notes of Acorn"
lightspeed environment workspace list workstation
```

```text
WORKSPACE      FOLDER                           ACCESS  STATE       SINCE                     REVISION  DESCRIPTION
release-notes  /home/agent/work/release-notes   edit    up to date  2026-03-02T09:14:07.000Z  12        Release notes of Acorn
```

**The folder has to be new or empty.** Without `--path`, it has the name of the
workspace and is in the directory that commands start in. `--path` takes another folder
below that directory, or an absolute path such as `/srv/library`. Two folders cannot
overlap. To use another path later, disconnect the workspace and connect it again.

**Write the description for the agent too.** An agent that uses the machine is told
which folders are workspaces, what they are for, and whether it may change them.

A new machine can have its workspaces from the start. Its first command waits until the
folders are complete:

```bash
lightspeed environment create --id build-machine --provider incus-local \
  --template dev-small-v1 --request-id build-machine \
  --workspace scripts --edit-workspace release-notes=notes
```

`--workspace` connects with `read` and `--edit-workspace` with `edit`. A path can follow
after `=`.

To change the access, the description or what is left out, run `connect` again. It
replaces all settings except the path, so repeat those that you want to keep.

**Before `edit` becomes `read`**, the changes on the machine are saved a last time. If that
is not possible, because the machine is away or a file is too large, the folder stays
editable and the error says why. `--force` switches anyway. The machine can then never
change the workspace again. When it is back, its versions of the workspace's files are kept
as a revision, and files that exist only there stay in the folder.

## Choose read or edit

| Access | What happens |
| --- | --- |
| `read` | Changes in the workspace go to the machine. If somebody changes such a file on the machine, the change is undone. Files that exist only on the machine are left alone. |
| `edit` | Changes on the machine go to the workspace as well. |

`read` is the default. Use it for scripts and instructions that agents should follow but
not change. Before you use `edit`, remember two things:

- **Whoever can read the workspace sees everything in the folder**, also a password that
  a program writes into a file there.
- **Other machines get the changes too.** If a manipulated web page makes one agent
  change a skill, the agents on all connected machines follow it.

The access of a connection is not a limit for commands. A command runs with all
permissions of the daemon's user, so with `read` it can still write into the folder. The
change just never reaches the workspace.

## When changes arrive

About a second after nothing more is written, a change is on its way to the other side.
At two moments, Lightspeed waits for it:

- **A command starts with the latest files.** If the workspace has changed, the command
  waits until the folder has it. The agent's file tools, calls of MCP servers on
  the machine, and each turn of an [installed agent](../using-lightspeed/sessions-and-runs.md#run-an-installed-agent-on-an-environment) do the same.
- **When a run ends**, its changes go to the workspace first. All changes of one moment become
  one [revision](../using-lightspeed/workspaces-and-skills.md#look-at-earlier-states-and-restore-one).

**Nobody waits longer than about ten seconds.** After that, the command runs with the
files as they are, its result says so, and the sync goes on. The next commands do not
wait for the same sync again. So after a very large change, or without a connection to
the machine, the files can be older for a while.

A program that is already running sees files change one by one, each as a whole.

**A machine that sleeps is not woken** because a workspace changes. It catches up when
it is used.

**If a sync fails, commands still run.** Their result says which folder is not up to
date, since when and why. If the machine cannot write some of the files, for example
because of their permissions, commands run too, and `workspace list` names the files.
Only a folder that has to be filled first holds commands back: a new one, or one on a
new disk.

| State | Meaning |
| --- | --- |
| `up to date` | Both sides are the same, apart from [what stays on the machine](#what-is-not-synced). |
| `syncing` | Changes are on their way. |
| `waiting` | The machine sleeps or cannot be reached, or something failed that is tried again. `REASON` says what. If the machine cannot write a file, it names the file, and somebody has to repair the permissions there. |
| `stopped` | Somebody has to change something first. `REASON` says what, for example that the folder is not empty, that nothing can be written into it, or that the daemon needs an update. |

## If both sides change a file

Lightspeed remembers the last version of each file that both sides had. What counts is
who has changed it since, and not which copy is newer.

| Since then | Result |
| --- | --- |
| Only the workspace has changed the file | The machine gets it. |
| Only the machine has changed it | The workspace gets it. |
| Both have changed it | **The workspace's version counts.** The machine's is kept as a revision of its own. |

Deleting a file is a change like any other.

- **Nothing is lost.** `lightspeed workspace revision list` shows the machine's version as
  `kept version`. You can download it or restore it.
- **The agent is told.** The result of its next command names the files that were
  replaced, and the revision with its own version. It can [open that
  version](#what-the-agent-knows) and bring its change into the new one.
- **With several machines**, each one only compares itself with the workspace. The first
  change that arrives there counts.
- **A machine that was away** gets the current files when it is used again. Its old
  copies never replace newer ones.

Lightspeed compares files, not lines, and never merges two versions of a file.

## What is not synced

Some files stay on the machine only:

| What | Why |
| --- | --- |
| `.git`, `node_modules`, `__pycache__`, Python environments, and folders that are marked as a cache with `CACHEDIR.TAG` | Programs generate them. |
| What `.gitignore` or `.lightspeedignore` in the folder excludes | You said so. |
| What the patterns of the connection exclude | You said so. |
| A folder with more than 5,000 new files or 2 GiB of new data at once, and a new file of more than 1 GiB | It is probably not meant for the workspace. |
| Links, devices, and names that the other side cannot store | A workspace holds only files and folders. |

This applies to files that the workspace does not have yet. A file that it already has is
always synced, unless it becomes larger than the limit or cannot be read.

`workspace list` names what is left out:

```text
Only on the machine, not saved in release-notes:
  .venv: 12,431 files (generated by a program)
  data: more than 5,000 files (too many new files at once; exclude them, or let them through with --exclude '!pattern' or a higher limit)
```

**To change what is left out**, write a `.lightspeedignore` into the folder. It works like
a `.gitignore`, comes after it, and a line that starts with `!` brings something back.
Or give the connection its own patterns, which count last:

```bash
lightspeed environment workspace connect workstation release-notes --access edit \
  --exclude '*.log' --exclude '!data'
```

As in Git, nothing comes back from below a folder that is excluded. Bring back the folder
first. `--max-new-files`, `--max-new-bytes` and `--max-file-bytes` change the limits.

**A new disk is not a deletion.** If the folder is gone as a whole, or the daemon has lost
its state directory, the folder is filled from the workspace again. Commands wait until it
is complete, like for a new connection.

## What the agent knows

An agent is told only what it cannot know and needs at once:

- **A file was replaced** by somebody else's version. Each session on the machine hears it
  once.
- **A folder is not up to date**, with every command as long as that is so.
- **Something is not saved although it looks like work**, for example because a file is too
  large, or the machine could not write a file. Each session hears once that this happened,
  and where to look it up. Generated and excluded files are not mentioned.

**It looks up the rest with `environment_read`**: the state of all connected folders, what
stays only on the machine, what the machine could not write, and the files that were
replaced during the last day. With a `path`, the tool says whether something there will be
saved:

```json
{ "path": "release-notes/data/raw.bin" }
```

```json
{
  "path": "/home/agent/work/release-notes/data/raw.bin",
  "connected_folder": "/home/agent/work/release-notes",
  "answer": "Not saved, it exists only on this machine: too large."
}
```

An ordinary folder gets an answer too: what is in it exists only on the machine. The tool
goes by the last sync and by the names. It does not wake the machine and does not follow
links.

**It opens an earlier version of a file** with the `revision` of its file tool:

```json
{ "path": "release-notes/2026-03.md", "revision": 12 }
```

This works for files in connected folders, for every
[revision](../using-lightspeed/workspaces-and-skills.md#look-at-earlier-states-and-restore-one)
that is still kept. `read` access to the machine is enough.

## Run a skill's scripts

Put the skills into `.agents/skills` of a workspace, each in a folder with its `SKILL.md`
and its scripts, and connect the workspace:

```bash
lightspeed environment workspace connect workstation team-skills \
  --description "Skills of the team"
```

Lightspeed looks for skills and instructions in the folder of every connected workspace,
wherever it is on the machine and in whichever directory a session works. Sessions find
them if their profile has `skills` or `instructions` in `environmentUse`. See [Use
instructions and skills on a
machine](../using-lightspeed/workspaces-and-skills.md#use-instructions-and-skills-on-a-machine).
A folder that is still being filled is left out. The agent is told so, and a run that starts
after the folder is complete finds them.

**Whoever may edit such a workspace instructs every agent on the machine** whose profile
loads them. Connect it with `read` where agents should only follow it.

## What it is not good for

- **Code repositories.** Keep a checkout on the machine and use Git. `.git` is not synced,
  and Lightspeed does not merge.
- **Databases and other files that a program writes all the time.** A copy from the middle
  of a write can be useless.
- **A file that programs on two machines keep rewriting**, such as an index with a time in
  it. A file that changes too often is synced about once a minute.

## Limits

| | |
| --- | --- |
| Files in one connected workspace | 100,000 |
| Workspaces of one environment | 64 |
| Patterns of one connection | 200 |

There is no limit for the number of machines with the same workspace, with `read` or with
`edit`. A changed file is always sent as a whole.

## Disconnect

```bash
lightspeed environment workspace disconnect workstation release-notes
```

Changes on the machine are saved a last time. The folder then stays there as an ordinary
one, and the workspace stays as it is.

If the machine is asleep or gone, or a file of the workspace has changes there that cannot
be saved, this last sync is not possible. The workspace then stays connected, and the
error names the reason. `--force` disconnects it anyway. Changes that were not saved then stay only on
the machine, and it can never send them later.

Closing an environment ends its connections, without a last sync. A workspace cannot be deleted
while it is connected.

## Use the API

`environments/workspaces/put` connects one or several workspaces. Either all of them are
connected or none, and those that you do not name stay as they are:

```json
{
  "environmentId": "workstation",
  "workspaces": {
    "release-notes": { "access": "edit", "description": "Release notes of Acorn" },
    "scripts": { "access": "read", "path": "/srv/scripts", "patterns": ["*.tmp"] }
  }
}
```

- `"createOnly": true` refuses the request if one of them is connected already.
- `"force": true` switches from `edit` to `read` without the last sync, also while the
  machine is away. It can then never change the workspace again. When it is back, the
  files of the workspace are replaced there, and the machine's versions are kept as a
  revision. Files that exist only on the machine stay in the folder.
- `environments/workspaces/list` returns the state of each connection under `sync`, with
  `leftBehind` for what stays on the machine.
- `vfs/workspaces/environments/list` returns the environments of one workspace.
- `environments/workspaces/delete` disconnects, and takes `force`.
- `environments/create` takes the same `workspaces`.

See the [API reference](../../api/contract/api-reference.md).

## If a file does not arrive

| Symptom | What to check |
| --- | --- |
| The state is `stopped` | `REASON` in `workspace list`. A folder that is not empty has to be emptied, or choose another path. |
| It says that the daemon needs an update | Install the daemon from the current release. |
| A file is on the machine but not in the workspace | The access has to be `edit`. Then look for the file under "Only on the machine". |
| A change on the machine disappears | The access is `read`, or somebody else changed the file at the same time. The agent's next command says which, and `environment_read` for a day. |
| The agent does not know about the folder | A session learns about a new connection with its next run. |
