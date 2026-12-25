# Get started

This guide runs Lightspeed on your computer and opens a chat with an agent in
your terminal.

## What you need

- macOS or Linux
- An API key from [OpenAI](https://platform.openai.com/api-keys) or
  [Anthropic](https://console.anthropic.com/settings/keys)
- [Docker](https://docs.docker.com/get-started/get-docker/) with Docker Compose,
  running
- [Node.js](https://nodejs.org/) 24 or newer
- [Rust](https://rustup.rs/), a C compiler, CMake, and the Protocol Buffers
  compiler: `brew install cmake protobuf` on macOS, or
  `apt install build-essential cmake pkg-config libssl-dev protobuf-compiler libprotobuf-dev`
  on Debian and Ubuntu

## Start the runtime

```bash
git clone https://github.com/smartcomputer-ai/lightspeed.git
cd lightspeed
cp .env.example .env
```

Open `.env` and set `OPENAI_API_KEY` or `ANTHROPIC_API_KEY`. Then start:

```bash
./dev.sh
```

This starts PostgreSQL, Temporal, and object storage in Docker, builds the
runtime, and runs it on your computer. The first build takes several minutes.
Lightspeed is ready when you see:

```text
CLI connection ready: lightspeed connect dev
```

Leave this terminal open.

## Chat with an agent

Open a second terminal in the same folder. Build the command line and connect it
to your runtime:

```bash
npm ci
npm run build --workspace @lightspeed-ai/cli
alias lightspeed="$PWD/cli/dist/lightspeed.js"
lightspeed connect dev
```

Now start a chat:

```bash
lightspeed chat
```

![The Lightspeed chat in a terminal: an agent reads files in its workspace and answers a question about them.](../images/chat.svg)

Ask something and press Enter. Type `/help` to see the commands and keys, and
press Ctrl+D to leave.

## Come back to it

The agent's session lives in the runtime, not in your terminal. Continue where
you stopped:

```bash
lightspeed chat --resume
```

You can close the chat in the middle of a task, or restart `./dev.sh`. The agent
continues its work, and you see it when you come back.

## Give the agent files

`--upload` gives the agent a copy of a folder. It can read and change the copy.
Your own files stay as they are.

```bash
lightspeed chat --upload ./docs "Which page explains sub-agents? Summarize it in two sentences."
```

With a message on the command line, `chat` prints the answer and ends. This also
works in scripts.

## Stop

Press Ctrl+C in the first terminal to stop the runtime. The databases keep
running in Docker, with your sessions in them. To stop those too:

```bash
./dev.sh down
```

`./dev.sh` starts everything again with the same data.

## If something fails

| What you see | What to do |
| --- | --- |
| Docker Compose is not available, or the Docker daemon cannot be reached | Start Docker and check `docker compose version`. |
| The build cannot find `protoc` or a `.proto` file | Install the Protocol Buffers compiler with its include files. If they are in an unusual place, set `PROTOC_INCLUDE` to that folder. |
| A port is already in use | Stop the other program, or choose [another port](../../scripts/dev/README.md#unified-supervisor). |
| A run fails because of a missing model or credential | Set a key in `.env` and restart `./dev.sh`, or [connect a provider](../using-lightspeed/models-and-credentials.md). |
| `lightspeed` is not found in a new terminal | Run the `alias` command again, or add it to your shell's profile with the full path. |

## Next

- [Build your first agent](first-agent.md) with its own instructions and files.
- [Core concepts](concepts.md) explains what you have just used.
- [Connect a machine](../environments/bring-your-own-compute.md) when the agent
  needs a shell.
