# Using environments

Say in a profile what an agent may do on a machine, and choose the machine and the
directory that a session works in. This guide starts with an environment that
already exists: [your own machine](bring-your-own-compute.md) or one from a
[provider](incus-vms.md).

## Find the environment

```bash
lightspeed environment list
lightspeed environment read ENVIRONMENT_ID
```

`read` shows the status, the source, the daemon's version, and for provisioned
machines what the provider last reported.
[Power and cleanup](power-and-cleanup.md#interpret-state-and-status) explains
the values. Profiles and sessions refer to the environment by its ID. The display
name is only for people, and `lightspeed environment update` changes it.

## Give an agent a machine

A session works on one machine at a time. Two sections of a profile belong to it.
`environment` says where the agent works, and `environmentUse` how:

```json
{
  "profileId": "release-builder",
  "environment": { "environmentId": "build-machine", "directory": "acorn" },
  "environmentUse": { "access": "exec", "instructions": true, "skills": true }
}
```

```bash
lightspeed profile import release-builder.json
lightspeed chat --profile release-builder "Run the tests and summarize the failures."
```

| Field of `environmentUse` | Meaning |
| --- | --- |
| `access` | What the agent may do on the machine. Required. See [Choose the access level](#choose-the-access-level). |
| `instructions`, `skills` | Load the instructions and skills that the machine has. See [Use instructions and skills on a machine](../using-lightspeed/workspaces-and-skills.md#use-instructions-and-skills-on-a-machine). |
| `mcpServers` | Offer the [MCP servers that are installed there](../using-lightspeed/tools-and-mcp.md#use-mcp-servers-installed-on-a-machine). Needs `exec`. |

Agents that are installed on a machine can work as
[sub-agents](../using-lightspeed/subagents-and-federation.md#delegate-to-an-installed-agent). The
profile lists them under `agents`.

Except for `access`, all of these are off unless they are `true`. **Nothing in
`environmentUse` belongs to a certain machine**, so it also holds when a session chooses
another one. A profile with `exec` gives `exec` there too.

**`environment` is optional.** Without it, each session names its machine. A session
whose profile has `environmentUse` but that has no machine runs without the tools for one.
Without `environmentUse`, a session cannot have a machine. If a later revision of the
profile removes the section, the session keeps its choice, but it has no effect.

You can name a machine that is still being created, sleeps, or has not
connected yet. Tools then wait until it is ready. For a registered machine, they
wait up to two minutes. An environment that is closed, closing or failed cannot be
used.

Prefer a persistent registration key for a machine that a profile names. An
environment with an ephemeral key closes when its daemon goes away, and its ID
cannot return.

## Choose where a session works

A session can work somewhere else than its profile says. Choose the machine, the
directory, or both, at the start or later:

```bash
lightspeed chat --profile release-builder --environment staging
lightspeed session start --profile release-builder --directory worktrees/release-4.2
lightspeed session environment set SESSION_ID staging --directory acorn
lightspeed session environment set SESSION_ID --directory worktrees/release-4.3
lightspeed session environment clear SESSION_ID
```

Each `set` replaces the earlier choice completely. `clear` removes it, so that the profile
counts again. Programs use `session/environment/put`, with `null` to clear.

| | What counts |
| --- | --- |
| **Machine** | The session's, else the profile's, else none. |
| **Directory** | The session's, else the profile's. The one of the profile counts only on the profile's own machine. Else the root directory of the machine. |

- **A session that sets only a directory stays on the machine of its profile.** Many
  sessions can so work side by side on one machine, each in a directory of its own, such as
  a Git worktree. Create the directories yourself.
- **A relative directory starts at the root directory of the machine**, which is the
  working directory of its daemon. An absolute one is possible too.
- **The directory has to exist.** Otherwise the tools fail with an error that names it.
  Lightspeed does not fall back to another.

File tools, commands, instructions and skills start in this directory. It is not a
boundary: with its access level, the agent can reach other directories too.
[Connected workspaces](connected-workspaces.md) stay where they are, whatever directory a
session has.

**The choice takes effect in the next run that starts.** Then the agent is told that it
works on another machine now, and that earlier paths meant the old one. Files do not move
with it. A command that still runs on the former machine goes on there. The agent gets its
result and can stop it, but cannot read its output or type into it meanwhile.

**A profile that names another machine moves every session that
[follows](../using-lightspeed/profiles-and-instructions.md#choose-a-profile-or-a-configuration-of-its-own)
it** and has not chosen a machine itself. This helps when a machine was replaced.

**Lightspeed never chooses another machine by itself.** If the one of a session is closed or
away, its tools fail and say so. The conversation can go on.

`lightspeed session read SESSION_ID` shows the machine and the directory. The agent looks at
its machine with its `environment_read` tool, which also knows [what is saved in connected
workspaces](connected-workspaces.md#what-the-agent-knows).
It cannot switch to another machine itself.

## Choose the access level

Choose the lowest level that the task needs. Each level includes those before it:

| `access` | Adds |
| --- | --- |
| `read` | Read and list files, and search in them. |
| `edit` | Write, edit and patch files. |
| `exec` | Run [commands](commands.md), and let them go on for as long as they are needed. |

`exec` always includes editing, because a command can write files with the
permissions of the daemon's user.

**`read` reaches more than the session's directory.** It covers every file under
the daemon's filesystem root that the daemon's user can read. The root is the
whole machine unless you started the daemon with a narrower one
(`--fs-root`). That includes other projects, home directories, and files with
credentials. File tools refuse only three places, at every level:

- the daemon's state directory, which holds its private key;
- its registration key file, and the whole volume if the file is in a volume
  mounted for it;
- on Linux, the `/proc` and `/sys` file systems, which would show the environment
  variables and memory of running processes.

Commands can read all three, because they run as the daemon's user.

### How file tools behave

- Search and glob skip hidden entries, paths that `.gitignore` or `.ignore`
  exclude, and version-control folders such as `.git`. In patterns, `*` matches
  within one path segment and `**` across segments.
- One read returns at most 8 MiB. The agent can page through a larger file, but
  cannot edit it. It can still [refer to it, or write a large file from a
  reference](files.md).
- A write replaces the file in one step. An edit or patch fails if the file
  changed after the agent read it.
- A symbolic link is followed only if its target is inside the filesystem root.

## Create a machine from a template

```bash
lightspeed environment template list
lightspeed environment create --id build-machine --provider incus-local \
  --template dev-small-v1 --request-id build-machine --display-name "Build machine"
```

If you are not sure whether the request arrived, repeat it with the same
`--request-id`. You get the same environment, not a second one.

What the machine should have from the start, you can add to the request:

| Option | Effect |
| --- | --- |
| `--variable NAME=VALUE` | A plain [variable](variables.md) for its commands. Secrets follow with `lightspeed environment variable set`. |
| `--workspace ID`, `--edit-workspace ID` | A [workspace](connected-workspaces.md) that is a folder on it, with `read` or with `edit`. |
| `--restrict-network` | Its programs reach only the listed destinations. Not every template can do this. See [Limit what a machine can reach](network-access.md). |
| `--allow NAME=HOST:PORT` | A destination. |

You can use the environment at once. Its tools wait until the machine is
ready. `lightspeed environment read` shows the progress, or why it failed.

The machine stays until you close it or its idle policy does. To choose an idle
policy of your own, see
[Set an idle policy](power-and-cleanup.md#set-an-idle-policy).

## Share a machine

Several sessions and bots can use the same machine. This suits a shared checkout
or a long-running service. They also share its files, [connected
workspaces](connected-workspaces.md), processes, installed tools,
[variables](variables.md) and [network](network-access.md), and Lightspeed does not
coordinate their changes. Use separate directories for independent tasks, and separate
machines when they must not see each other's files or secrets.

**Bots.** Name the environment in the bot's profile, and all its conversations use that
machine. An execution poll that names no environment also runs there. See
[Bots and triggers](../using-lightspeed/bots-and-triggers.md).

**Sub-agents.** The parent can choose the machine of a child, from its own and those in
[`universe.environments`](../using-lightspeed/subagents-and-federation.md#let-an-agent-look-things-up).
Otherwise the child works on the machine that its own profile names. If the profile has
`environmentUse` but names no machine, the child gets the machine and the directory of its
parent, with the access of its own profile:

```json
{ "profileId": "release-checker", "environmentUse": { "access": "read" } }
```

If the parent has no machine, the child has none. The child does not close the machine
when it ends. See
[Sub-agents and federation](../using-lightspeed/subagents-and-federation.md).

## If the machine cannot be used

| Symptom | What to check |
| --- | --- |
| The first tool call waits | The machine is being created or wakes up. Look at `lightspeed environment read`. |
| Tools fail because the machine is `away` | Start its daemon again with the same state directory. Lightspeed cannot power on your machine. |
| The session refuses an environment | It must be open, and the profile or configuration needs `environmentUse`. |
| An error names a directory that does not exist | Create it on the machine, or choose another with `lightspeed session environment set`. |
| The agent has no tool to edit files or run commands | `access` in the profile does not allow it. Raise it, and make sure that the session [uses the changed profile](../using-lightspeed/profiles-and-instructions.md#choose-a-profile-or-a-configuration-of-its-own). |
| A profile names a closed environment | Put another one into the profile. Sessions that follow it move there. |
| A workspace file is missing on the machine | Workspaces and machines have separate files, unless you [connect the workspace](connected-workspaces.md) to the machine. |
