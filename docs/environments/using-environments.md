# Using environments

Attach a machine to a session or a profile, choose what the agent may do on it,
and decide which machine is active. This guide starts with an environment that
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

## Attach a machine through a profile

Attachments are part of the session configuration, under
`features.environments`. Save them in a profile to use them in new sessions:

```json
{
  "profileId": "release-builder",
  "config": {
    "features": {
      "environments": {
        "environments": [
          {
            "environmentId": "build-machine",
            "access": "exec",
            "default": true,
            "workingDirectory": "/workspace/acorn"
          },
          { "environmentId": "staging", "access": "read" }
        ],
        "selection": true
      }
    }
  }
}
```

```bash
lightspeed profile import release-builder.json
lightspeed chat --profile release-builder "Run the tests and summarize the failures."
```

| Field | Meaning |
| --- | --- |
| `access` | What the agent may do on this machine. See [Choose the access level](#choose-the-access-level). |
| `default` | Makes this machine active when a session starts from the profile. At most one attachment can be the default. |
| `workingDirectory` | Absolute directory for file tools, commands, jobs, prompt files and skills. Without it, the daemon's own working directory applies. |
| `selection` | Lets the agent switch between the attached machines. See [Choose the active machine](#choose-the-active-machine). |

A session can use only the machines that its configuration attaches.

The feature does not load instructions or skills from the machine by itself. Add
`"prompts": {}` or `"skills": {}` for that. See
[Discover skills installed on a machine](../using-lightspeed/workspaces-and-skills.md#discover-skills-installed-on-a-machine).

You can attach a machine that is still being created, sleeps, or has not
connected yet. Tools then wait until it is ready. For a registered machine, they
wait up to two minutes. An environment that is closed, closing or failed cannot be
used.

Prefer a persistent registration key for a machine that a profile names. An
environment with an ephemeral key closes when its daemon goes away, and its ID
cannot return.

## Choose the access level

Each attachment has its own access level. Choose the lowest one that the task
needs. Each level includes those before it:

| `access` | Adds |
| --- | --- |
| `read` | Read and list files, and search in them. |
| `edit` | Write, edit and patch files. |
| `exec` | Start commands and continue them. |
| `jobs` | Durable [jobs](processes-and-jobs.md#submit-jobs-with-dependencies). |

`exec` always includes editing, because a command can write files with the
permissions of the daemon's user.

**`read` reaches more than the working directory.** It covers every file under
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

The agent gets the tools for the highest access among its attachments. Each call
is then checked against the machine that is active. On a machine attached with
`read`, the agent can therefore see a command tool, but its calls are refused.

### How file tools behave

- Search and glob skip hidden entries, paths that `.gitignore` or `.ignore`
  exclude, and version-control folders such as `.git`. In patterns, `*` matches
  within one path segment and `**` across segments.
- One read returns at most 8 MiB. The agent can page through a larger file, but
  cannot edit it. Use [transfer tools](vfs-transfer.md) for large files.
- A write replaces the file in one step. An edit or patch fails if the file
  changed after the agent read it.
- A symbolic link is followed only if its target is inside the filesystem root.

## Choose the active machine

File and process tools work on the active machine. There are three ways to choose
it:

- **The default attachment** becomes active when a session starts from a profile.
  It also does when you apply a profile to a session without an active machine.
- **You** choose it for an idle session through the API:

  ```bash
  echo '{"sessionId":"SESSION_ID","environmentId":"staging"}' > activate.json
  lightspeed api session/environments/activate --params activate.json
  ```

  `session/environments/deactivate` takes only the `sessionId`, and leaves the
  session without an active machine.
- **The agent** chooses it, if the configuration has `"selection": true`. It then
  has tools to list, activate and deactivate the attached machines. It cannot
  create machines or use others.

`lightspeed session read SESSION_ID` shows the active environment. The agent can
always look at it with its `environment_read` tool.

Switching does not move files, and does not stop running work on the machine
used before. A job handle keeps pointing to the machine where the job runs. An
agent cannot switch and use the machine in the same step: it must switch first.

To the model, long environment IDs appear as short `env:` references. They work
only for the machines of that session. The API and profiles always use the full
ID.

## Change the machines of an open session

The session must be idle. Read its configuration, change it, and put it back:

```bash
lightspeed session config read SESSION_ID --json > session-config.json
lightspeed session config put SESSION_ID --file session-config.json
```

`put` replaces the whole configuration, so keep the features that you do not want
to lose. Its effect on the active machine:

- If the active machine is no longer attached, the session has none.
- If the session has none, and the new configuration names another default than
  before, that default becomes active. If it cannot be used, for example because it
  is closed, the request is refused.
- Otherwise, the active machine stays.

To apply a saved profile instead, use `lightspeed session profile apply
SESSION_ID --profile PROFILE_ID`. It keeps an active machine that is still
attached, and otherwise activates the profile's default.

## Create a machine from a template

```bash
lightspeed environment template list
lightspeed environment create --id build-machine --provider incus-local \
  --template dev-small-v1 --request-id build-machine --display-name "Build machine"
```

If you are not sure whether the request arrived, repeat it with the same
`--request-id`. You get the same environment, not a second one.

You can attach the environment at once. Its tools wait until the machine is
ready. `lightspeed environment read` shows the progress, or why it failed.

The machine stays until you close it or its idle policy does. To choose an idle
policy of your own, see
[Set an idle policy](power-and-cleanup.md#set-an-idle-policy).

## Share a machine

Several sessions and bots can use the same machine. This suits a shared checkout
or a long-running service. They also share its files, processes, installed tools
and [credentials](credentials.md), and Lightspeed does not coordinate their
changes. Use separate directories for independent tasks, and separate machines
when they must not see each other's files or credentials.

**Bots.** Mark a default environment in the bot's profile, and all its
conversations use that machine. An execution poll that names no environment also
runs on the profile's default. If the agent of a conversation switched to another
machine, name the environment on the poll. See
[Bots and triggers](../using-lightspeed/bots-and-triggers.md).

**Sub-agents.** A child's profile can use the machine of its parent, with an
access level of its own:

```json
{"features": {"environments": {"environments": [{"inherit": true, "access": "read"}]}}}
```

The child gets the machine that is active in the parent when the child starts. If
the parent has none, the child gets none. The child does not close the machine
when it ends. `inherit` works only in profiles for sub-agents. A child can also
attach other machines by ID. See
[Sub-agents and federation](../using-lightspeed/subagents-and-federation.md).

## If the machine cannot be used

| Symptom | What to check |
| --- | --- |
| The first tool call waits | The machine is being created or wakes up. Look at `lightspeed environment read`. |
| Tools fail because the machine is `away` | Start its daemon again with the same state directory. Lightspeed cannot power on your machine. |
| The session refuses an environment | It must be attached in the session's configuration, and open. |
| A file, command or job call is refused | The `access` of the active machine does not allow it. Raise it, or switch to another attached machine. |
| A profile names a closed environment | Put another one into the profile. Lightspeed never replaces it by itself. |
| A workspace file is missing on the machine | Workspaces and machines have separate files. [Transfer it](vfs-transfer.md). |
