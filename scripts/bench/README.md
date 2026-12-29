# Benchmarks

Two programs measure what people and agents wait for, both with the real runtime and
daemon, PostgreSQL, Temporal and MinIO. Only the model is a script. They need Docker and
Node.js, but no model key and no running `./dev.sh`.

- [`commands.mjs`](#commands): what the runtime adds to a command of an agent
- [`workspaces.mjs`](#connected-workspaces): connected workspaces with many files

Build optimized programs first:

```bash
cargo build --release -p temporal-runtime -p environment-daemon
```

Everything is started on free ports with names of its own and is removed at the end, also
after Ctrl+C. Your development services and their data are not touched.

**Compare only runs on the same computer**, one after the other, and keep it awake: a
laptop that sleeps in between spoils the times or ends the run (`caffeinate -ims node …`
on macOS, with the lid open). The report shows the load average: measure again if it is
not well below the number of processors.

## Commands

`commands.mjs` measures the time that the runtime adds to a command of an agent: from
the end of the model's answer, which contains the tool call, to the next request to
the model, which contains the result. Nothing of it is time of a real model.

```bash
node scripts/bench/commands.mjs
```

It takes one to two minutes, and longer with `--temporal-defaults`.

| Option | |
| --- | --- |
| `--runtime`, `--daemon` | Other binaries, for example those of an earlier commit |
| `--rounds` | Measured rounds of each case, 12 by default. Three more come first to warm up. |
| `--distance` | Milliseconds to the distant machine in each direction, 20 by default |
| `--temporal-defaults` | The default settings of the Temporal server. Otherwise it has those in [`docker-compose.yaml`](../dev/docker-compose.yaml). |
| `--temporal-on-disk` | Temporal writes its database to a file, as in `./dev.sh`. Otherwise it keeps it in memory, so that the disk doesn't hide the time of the runtime. |
| `--json` | A file for all numbers, with every single time |

### Read the result

- **Median without the command** leaves out the time that `sleep` takes. A short command
  takes a few milliseconds itself, which stay included.
- **On a busy computer**, compare the fastest times, which suffer least.
- **The numbers of activities and events don't depend on the computer.** They come from
  Temporal's history of the first case. One activity is the call of the model.
- **Waiting** is the time until a worker takes up a step. If it is about 50 ms for every
  step, the Temporal server has its default settings.
- **Round trips** are the additional time of the distant machine, divided by the time
  there and back. The distance is only a delay: it limits no bandwidth. The report leaves
  them out with `--temporal-defaults`, because the waiting of the server hides them.

The commands run with an empty home folder. A shell profile that takes long therefore
doesn't show here, but does on a real machine.

## Connected workspaces

`workspaces.mjs` connects a workspace with 50,000 files of 3 KB in 1,000 folders to two
machines, one of them 20 ms away in each direction.

```bash
node scripts/bench/workspaces.mjs
node scripts/bench/workspaces.mjs --only first,large --json after.json
```

All parts together take about 20 minutes, need 10 GB of free disk space, and `npm` with
its registry for one of them.

| Part | What it measures |
| --- | --- |
| `first` | The first sync of a new connection, and a command that waits for it |
| `idle` | What the connections cost when nobody uses them |
| `commands` | Commands and ends of runs when nothing has changed, with and without a connected workspace |
| `changes` | One changed file, in both directions, and a command right after it |
| `ends` | The end of a run after 1 and after 1,000 changed files |
| `many` | A program that writes 200,000 files into the folder, and everything else meanwhile |
| `npm` | `npm install` in a connected folder and in an ordinary one |
| `large` | One file of 1 GB, in both directions |

Each part also checks that it did what it should: that a command sees the change it
waited for, that nothing of `node_modules` is in the workspace, that the large file is
undamaged. `--files 2000 --rounds 1 --first 1` is a quick try. With `--log`, the runtime
notes each sync with its messages, bytes and time.

- **One file from the machine** includes the second in which nothing more may be written
  before it is sent, and the time until the system reports the change.
- **Processor time** adds up all processors, so it can be longer than the time itself.
- **Memory** is what the process holds before, at most, and at the end. Part of it can be
  free already: macOS keeps large blocks for the process until something else needs them.
  `vmmap -summary <pid>` shows them as `Malloc Large (empty)`.

## Files

| File | Purpose |
| --- | --- |
| `commands.mjs`, `workspaces.mjs` | The entry points: options, sessions and the report |
| `cases.mjs` | The commands of each case of `commands.mjs` |
| `library.mjs` | The workspace with many files, and what an agent and a person do with it |
| `usage.mjs` | Processor time and memory of the processes |
| `stack.mjs` | Starts and removes the services, the runtime and the daemons |
| `model.mjs` | The scripted model, for OpenAI Responses, Chat Completions and Anthropic Messages |
| `proxy.mjs` | Adds the distance |
| `history.mjs` | Reads Temporal's history |
| `report.mjs` | Medians and tables |

`npm run check:dev` tests them without starting anything.
