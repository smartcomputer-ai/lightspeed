# Processes and jobs

Agents run commands on their active machine in two ways. A **process** is a
command that the agent starts and follows itself. A **job** is a command with a
stored record, dependencies on other jobs, and a result that the agent can
collect later. Both run on the machine with the permissions of the daemon's
user.

People do not run commands on a machine through Lightspeed. They ask an agent in
a session, or an application starts jobs through the
[API](#start-jobs-through-the-api).

## Give the agent access

Attach the machine with `exec` access for processes, or `jobs` for processes and
jobs. This profile allows both, and attaches a workspace:

```json
{
  "profileId": "release-checker",
  "config": {
    "features": {
      "vfs": {
        "workspaces": [
          { "workspaceId": "release-notes", "path": "/workspace", "access": "edit" }
        ]
      },
      "environments": {
        "environments": [
          { "environmentId": "workstation", "access": "jobs", "default": true }
        ]
      }
    }
  }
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

The workspace file is not on the machine yet, so let the agent copy it:

```text
Create a new task directory with a unique name in the working directory of the
environment. Copy /workspace/release-notes.md there with vfs_materialize, and
tell me the absolute path of the directory.
```

Then ask it to save this script as `check-release.sh` in that directory, and to
run it with `sh check-release.sh`:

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

The chat shows the command, its output and its exit status. The directory stays
on the machine. To keep a result beyond the life of the machine, the agent must
[save it into a workspace](vfs-transfer.md).

## Process tools

The names of the tools depend on the model's API. They all do the same on the
machine:

| Model API | Start | Read output or continue | Stop |
| --- | --- | --- | --- |
| OpenAI Responses | `exec_command` | `write_stdin` | An interrupt through `write_stdin` |
| Anthropic Messages | `Bash` | `BashOutput` | `KillShell` |
| Chat Completions | `run_process` | `continue_process` | A signal through `continue_process` |

For example, a model calls `run_process` with:

```json
{
  "argv": ["sh", "check-release.sh"],
  "cwd": "<absolute task directory>",
  "yield_ms": 1000,
  "timeout_ms": 60000
}
```

- **`argv`** is a list of arguments. It has no pipes or redirection unless the
  command is a shell. `exec_command` and `Bash` take a shell command instead.
- **`cwd`** is a directory on the machine. Without it, the `workingDirectory` of
  the attachment applies, or else the daemon's. A `cd` in one command has no
  effect on the next.
- **`yield_ms`** is how long the tool waits. If the command still runs then, the
  tool returns the output so far and a handle, and the status `running`. That is
  not a successful exit.
- **`timeout_ms`** ends the command, after 30 minutes at most. `Bash` has a
  default of 60 seconds in the foreground. Other starts have none, so name one in
  the task if it matters.

Input after the start needs a terminal (`tty: true`), which `Bash` does not offer.
Without one, a command gets its input at the start and then the end of the
input.

## Collect output and stop a process

The agent reads new output with the handle, while the same machine is active.

- Output is never lost between reads because of a dropped connection. If a wait
  is interrupted, the tool returns the handle, and the agent continues with it.
- If a finished command printed more than the tool shows, the result has the
  beginning and the end and says how much is missing in between. The daemon keeps
  about 1 MiB per process between reads. Write a log file when you need
  everything.
- A finished process stays readable for 60 seconds after its output was read to
  the end, and for two hours otherwise. After a restart of the daemon, its
  handles no longer work.

An interrupt is a signal that the command may ignore. A kill ends the whole
process group. The final state names the exit code or the signal.

If you interrupt the run, a command that has not returned a handle yet is ended:
first with a request to stop, and then by force. A command with a handle keeps
running, until the agent stops it or the machine is closed. A command that has
ended can also leave a service running. Ask the agent to stop what it no longer
needs.

After any other failure, it is not certain whether the command ran. Let the agent
check the machine before it repeats a command that changes something.

## Submit jobs with dependencies

With `jobs` access, the agent also has these tools:

| Tool | Use |
| --- | --- |
| `job_run` | Run one job and wait for its result. The timeout is 30 minutes, or up to 60 on request. |
| `job_submit` | Submit several jobs and get a promise for each. |
| `job_read` | Read the status and output of a job. |

With `job_submit`, a job can depend on others in the same request. Here, the
report runs only if the check succeeds:

```json
{
  "jobs": [
    {
      "job_id": "release-check-1",
      "name": "check",
      "argv": ["sh", "check-release.sh"],
      "cwd": "<absolute task directory>",
      "timeout_ms": 60000
    },
    {
      "job_id": "release-report-1",
      "name": "report",
      "argv": ["sh", "-c", "printf 'Release-note structure passed\\n' > check-result.txt"],
      "cwd": "<absolute task directory>",
      "depends_on": [{"name": "check"}],
      "timeout_ms": 60000
    }
  ]
}
```

If the check fails, the report ends as `dependencyFailed`. With
`"dependency_policy": "allTerminal"`, a job runs after the others have ended in
any way, for example to clean up. Jobs without dependencies run at the same time.
Jobs with the same `queue_key` run one after another on that machine, also from
different requests.

A `job_id` names one run of a job on the machine and cannot be used again. A job
has no terminal and takes its input only at the start.

### Wait, detach or cancel

The agent waits for a promise with its `await` tool. If the wait times out, the
job continues. The `cancel` tool asks for the end of the job. The promise can end
before the process does, so `job_read` tells whether it has stopped.

**When the run ends, its unfinished jobs are canceled.** If a job should continue
beyond the current answer, tell the agent to detach its promise. Detached jobs
belong to the session, and are canceled when the session closes. See
[Join a result or use a promise](../using-lightspeed/subagents-and-federation.md#join-a-result-or-use-a-promise).

A job handle names its machine. The agent can read or cancel the job after it
switched to another machine, as long as the first one is still attached.

## Know what survives a restart

- **The runtime or your client restarts**: jobs and processes keep running, and
  the session continues to follow its jobs.
- **The daemon restarts**: running jobs become `interrupted`, and the daemon ends
  what is left of them. Finished jobs keep their record and output for seven
  days, if the state directory survives. Process handles stop working.
- **The machine is deleted**: everything on it is gone, with the job records.

A job keeps the beginning and the end of its output, 1 MiB each.

A job ends as `succeeded`, `failed`, `cancelled`, `timedOut`, `dependencyFailed`
or `interrupted`. If the machine does not know a job, `job_read` reports it as not
found, and its promise ends as `lost`. That does not mean that it succeeded.

When a job's main process ends, the daemon also stops the processes that it left
behind, and reports them.

## Start jobs through the API

An application can run jobs on a machine without a session. Save this as
`job.json`:

```json
{
  "environmentId": "workstation",
  "requestId": "release-smoke-1",
  "jobs": [
    {
      "name": "smoke",
      "argv": ["sh", "-c", "printf 'Environment job ran\\n'"],
      "timeoutMs": 60000
    }
  ]
}
```

```bash
lightspeed api environments/jobs/create --params job.json
```

The response has a handle for each job, with its `environmentId` and `jobId`. Read
the job with it, using `environments/jobs/read` and
`{"jobs": [{"environmentId": "workstation", "jobId": "JOB_ID"}]}` as the
parameters. API fields are in camelCase, unlike the fields of the model's tools.

- **Retry safely.** Repeat an uncertain request with the same `requestId` and the
  same jobs. The machine returns the jobs that it already started. Use a new
  `requestId` for new work.
- **Read output in parts.** Output is base64. Pass `outputNext` as `after` in the
  next read, or set `tailBytes` for the last bytes. `outputEnd` is the size so
  far, and `outputGaps` names what is no longer available. An entry with an
  `error` and no summary is a job that the machine does not know.
- **Cancel** with `environments/jobs/cancel`, for the job alone or with its
  dependents. The job gets time to stop unless you set `force`. Keep reading until
  its status is final.
- **Expect `environmentNotReady`** while the machine is created, wakes up or
  reconnects. Wait and repeat the same request.

These jobs belong to the machine, not to a session. There is no API operation to
start a process. See the [API reference](../../api/contract/api-reference.md) for
all fields.

## If a command does not finish as expected

| Symptom | What to check |
| --- | --- |
| The tool returned, but the command still runs | The wait ended, not the command. Continue with the handle. |
| The process takes no input | It needs `tty: true` at the start, which `Bash` does not offer. |
| Output is missing | Look for the note about omitted output, and write a log file. |
| A job stops when the agent answers | Let the agent wait for it, or detach its promise. |
| A job never starts | The result of the jobs that it depends on, its dependency policy, and other jobs with the same queue key. |
| A job is `interrupted` | The daemon restarted. Check what the job had done before you start it again. |
| A variable is refused | A [bound credential](credentials.md) has the same name. Leave the variable out of the request. |
