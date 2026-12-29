# Commands

Agents work on a machine with commands, such as `git status` or `npm test`. Three
rules cover them:

- **A command that finishes in time returns its output.** Nothing more is needed.
- **A command that is still running has a promise**, such as `promise_7`. With it, the
  agent waits for the result, reads on, types, or stops the command.
- **A run owns its commands.** They are stopped when the run ends, unless the agent
  detaches them.

The agent does not have to know in advance how long something takes. Commands run
with the permissions of the daemon's user.

People do not run commands on a machine through Lightspeed. They ask an agent in a
session. A program can also run a command [without a
session](#run-a-command-from-a-program), for example to check whether a machine is set up.

## Give the agent access

Connect the workspace that the agent needs to the machine. It is then a folder there:

```bash
lightspeed environment workspace connect workstation release-notes --access edit
```

Then name the machine in a profile, with `exec` access:

```json
{
  "profileId": "release-checker",
  "environment": { "environmentId": "workstation" },
  "environmentUse": { "access": "exec" }
}
```

The workspace `release-notes` comes from
[Build your first agent](../getting-started/first-agent.md), and `workstation`
from [Bring your own compute](bring-your-own-compute.md). Import the profile and
start a chat:

```bash
lightspeed profile import release-checker.json
lightspeed chat --profile release-checker --tool-details
```

## Run a check

The folder `release-notes` is in the directory that commands start in. Ask the agent what it
finds there:

```text
List the files in the folder release-notes, and tell me its absolute path.
```

Then ask it to save this script as `check-release.sh` in that folder, and to run it there
with `sh check-release.sh`:

```bash
set -eu
test -s release-notes.md
for title in "New" "Fixed" "What to expect"; do
  if ! grep -Eq "^#{1,6}[[:space:]]+$title[[:space:]]*$" release-notes.md; then
    printf 'Missing heading: %s\n' "$title" >&2
    exit 1
  fi
done
printf 'Release-note structure passed\n'
```

The chat shows the command, its output and its exit status. The script is in the workspace
a moment later, because the folder is [connected](connected-workspaces.md), and it stays there
when the machine goes away. From other folders, the agent can [link a file](files.md) in its
answer.

## Command tools

The names of the tools depend on the model's API. They all do the same on the
machine:

| Model API | Start | Read on or type | Stop |
| --- | --- | --- | --- |
| OpenAI Responses, Chat Completions | `exec_command` | `write_stdin` | `cancel`, or Ctrl+C through `write_stdin` |
| Anthropic Messages | `Bash` | `BashOutput` | `KillShell` or `cancel` |

For example, a model calls `exec_command` with:

```json
{
  "cmd": "sh check-release.sh",
  "workdir": "<absolute task directory>",
  "yield_time_ms": 1000
}
```

- **`cmd`** is text for the machine's shell. `Bash` calls it `command`.
- **`workdir`** is a directory on the machine. Without it, the [directory of the
  session](using-environments.md#choose-where-a-session-works) applies. A `cd` in one command has no
  effect on the next. `Bash` has no such field, so the command changes the directory
  itself.
- **`yield_time_ms`** is how long the tool waits, 10 seconds by default and 30 minutes
  at most. With 0, it returns at once.
- **`Bash`** waits for 60 seconds, or for its `timeout` of up to 30 minutes. With
  `run_in_background`, it returns at once.

**The end of the wait does not stop the command.** It goes on, and the agent gets its
promise. If a command must not run for longer than some time, say so in the task. The
agent can then use the means of the machine, such as `timeout 600 npm test` on Linux.

**Several commands of one answer run at the same time**, up to eight. Commands that
depend on each other belong in one command, for example `npm install && npm test`. An
edit of a file, or input for a running command, waits for everything before it, and
everything after waits for it.

Input after the start needs a terminal (`tty: true`), which `Bash` does not offer.
Without one, a command gets its input at the start and then the end of the
input.

Every command also gets the [variables](variables.md) of the environment. A variable
that the command sets itself counts before one of the same name there.

## Continue with a running command

The result of a command that is still running names its promise:

```text
Wall time: 10.0 seconds
Process running as promise_7
Output:
Running tests...
[Read on with write_stdin, or await promise_7 for the result. It ends with this run unless you detach it.]
```

| The agent wants to | It uses |
| --- | --- |
| Wait for the result | `await`. It takes several promises, also those of [sub-agents](../using-lightspeed/subagents-and-federation.md#join-a-result-or-use-a-promise) and timers. With the `mode` `any`, it continues with the first result. |
| See what was printed since | `write_stdin` without input, or `BashOutput` |
| Type something | `write_stdin` |
| Stop it | `cancel` or `KillShell` |
| Keep it beyond the answer | [`detach`](#keep-a-command-running) |

- **Waiting with `await` costs no model calls**, however long the command takes.
- **The promise also names the machine.** After the session [moved to another
  one](using-environments.md#choose-where-a-session-works), the agent still gets the result
  and can stop the command. It cannot read its output or type into it meanwhile.
- **If a command ends while the agent does something else**, the agent is told before
  its next model turn, once for each command.
- **In [code mode](../using-lightspeed/code-mode.md#wait-for-commands-and-sub-agents)**,
  a script can start several commands and wait for all of them.

An interrupt with Ctrl+C is a signal that the command may ignore. `cancel` asks the
command to stop, and ends it by force if it does not. `KillShell` ends it by force at
once. Both also end the processes that the command has started.

### Output

- A dropped connection loses no output. If a wait is interrupted, the agent continues
  with the promise.
- If a command printed more than the tool shows, the result has the beginning and the
  end, and says how much is missing in between. The daemon keeps about 1 MiB of a
  command between two reads. Write a log file when you need everything.
- When a command ends, the session keeps its result. The agent can still read it when
  the machine is gone. A command that was detached with `notify: false` is the
  exception: its result stays on the machine for two hours.

**If nobody can tell how a command ended**, its promise fails and says why, for example
because the environment was closed. That never counts as a success. Let the agent
check the machine before it repeats a command that changes something.

If the connection breaks while a command starts, Lightspeed asks the machine again.
The command still runs only once.

## Keep a command running

**When a run ends, its unfinished commands are stopped**, as are its sub-agents and
timers. That includes a run that you interrupt.

If commands are still running when the agent has finished its answer, Lightspeed asks
it once about them. This takes one more model call. The agent can detach a command, or
let it end. What was stopped is noted in the session, for you and for the next run.
If the machine is away at that moment, the command is stopped once the machine is back,
as long as the session is open.

| The agent should | It |
| --- | --- |
| Run the tests and do something else meanwhile | Starts them, and waits for them later. |
| Run something long, and report on it afterwards | Detaches it. The result starts a new run. |
| Start a server for development | Detaches it with `notify: false`. No run starts when it ends. |

You can say in the task what you expect, for example:

```text
Start the development server and keep it running after your answer.
```

A detached command belongs to the session. It ends when the session closes, or when the
agent cancels its promise in a later run. Until then, it also
[keeps the machine awake](power-and-cleanup.md#set-an-idle-policy). Taking the machine
away from the session does not stop a command that already runs there.

**What should outlive the session is a service of the machine.** Ask the agent to set
one up with the means of the system, such as systemd. A command can also leave a
process behind when it ends. The result then lists it, and Lightspeed does not stop
it.

## Know what survives a restart

- **The runtime or your client restarts**: commands keep running, and the session
  continues to follow them.
- **The daemon restarts**: running commands are stopped, and their promises fail with
  the reason. A service that a finished command left behind goes on.
- **The machine is deleted**: everything on it is gone. Results that a session already
  has stay in the session.

## Run a command from a program

`environments/commands/start` runs one command, without a session and without an agent.
Whoever may use the environment may call it. Save this as `check.json`:

```json
{
  "environmentId": "workstation",
  "commandId": "driver-check-1",
  "argv": ["sh", "-c", "command -v git || { echo 'git is missing'; exit 1; }"],
  "secrets": "none",
  "waitMs": 10000
}
```

```bash
lightspeed api environments/commands/start --params check.json
```

The answer comes when the command has ended, or after `waitMs`, which is at most 30
seconds. Wait longer with `environments/commands/read`, which takes `waitMs` as well.
`environments/commands/cancel` stops the command, with `"force": true` at once.

**Look at `status` first.** Only `exited` has a result:

| `status` | Meaning | `reason` |
| --- | --- | --- |
| `running` | It has not ended yet. | |
| `exited` | It has ended, and `exit` says how. `stoppedBy` says if it did not end by itself. | |
| `notStarted` | It never ran. | `commandNotFound`, `notExecutable`, `workingDirectory`, or none |
| `lost` | It was started, and nobody knows how it ended. Never take that for a success. | `expired`, `daemonRestarted`, or none |
| `unavailable` | The machine cannot be asked. A start has started nothing. | `asleep`, `away` |

- **Choose a `commandId` for every command.** If you repeat a start with the same ID and
  the same command, you get the command that is already there. It never runs twice. That
  is how to go on after `operationPending`, or if you did not get an answer.
- **Fetch the result.** Only the machine has it, for two hours, or for one minute once you
  have read the end and all output with `environments/commands/read`. A restart of the
  daemon loses it. After that, the command is `lost`.
- **Output is base64**, in `output.chunks`. If `output.next` is less than `output.end`,
  read on with `after`, or get the last bytes with `tailBytes`.
- **`argv` is not read by a shell.** For pipes and variables, start one, as above. On
  Windows, name a program that is there, such as `powershell.exe`. The field `os` of
  `environments/read` says what a machine runs.
- **`secrets` says which secrets of the machine the command gets:** `"all"`, which is the
  default, `"none"`, or a list of names. Plain [variables](variables.md) are always there.
  A secret that cannot be delivered is in `missingVariables`, with the reason, and the
  command runs without it.
- **With `"wake": false`**, a sleeping machine stays asleep. Otherwise it wakes up, and the
  answer is `environmentNotReady` until it is there. Repeat the request then. Each start and
  read begins the [idle time](power-and-cleanup.md#set-an-idle-policy) of a machine again.
- **[Connected workspaces](connected-workspaces.md)** are up to date when the command starts.
  When the answer says `exited`, its changes are in the workspace. If not,
  `workspaceNotices` says so.
- **What the command leaves running stays**, and keeps the machine awake. `leftRunning`
  says that there is something.

An agent does not see these commands, and its own cannot be read or stopped this way. See
the [API reference](../../api/contract/api-reference.md) for all fields.

## If a command does not finish as expected

| Symptom | What to check |
| --- | --- |
| The tool returned, but the command still runs | The wait ended, not the command. The agent continues with the promise. |
| The command takes no input | It needs `tty: true` at the start, which `Bash` does not offer. |
| Output is missing | Look for the note about omitted output, and write a log file. |
| A command or server stopped after the agent answered | It ended with its run. Ask the agent to [keep it running](#keep-a-command-running). |
| A new run starts by itself when a server ends | The agent detached it without `notify: false`. |
| The promise failed with a lost result | The daemon restarted, or the environment was closed. Check what the command had done before you start it again. |
| The result says that it started without a variable | The credential of this [variable](variables.md#if-a-secret-cannot-be-delivered). The command ran without it. |
