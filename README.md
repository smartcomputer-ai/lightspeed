<p align="center">
  <a href="https://ls.bot/"><img src="docs/images/ls-logo-2026-v1-ls.svg" alt="Lightspeed logo" width="92"></a>
</p>

# Lightspeed

<p align="center"><strong>Run thousands of AI agents. Durable, efficient, secure.</strong></p>

<p align="center">
  <a href="https://ls.bot/">Website</a> ·
  <a href="https://ls.bot/docs/">Documentation</a> ·
  <a href="docs/getting-started/quickstart.md">Get started</a>
</p>

Lightspeed is an open source runtime for AI agents that work for minutes or for
months. You run it on your own infrastructure and use it from the terminal, over
HTTP, or with the TypeScript and Python SDKs.

Most agent harnesses live inside the machine they work on, so every agent needs
one. Lightspeed separates the two. The agent loop, its context, and its history
run as a durable workflow on [Temporal](https://temporal.io/). An agent gets a
real machine only when a task needs a shell. One worker can run hundreds of
agents, and they all continue after a restart.

<p align="center">
  <img src="docs/images/readme-why-overview.png" alt="On the left, one agent per virtual machine with a full operating system. On the right, one Lightspeed worker with many agents, four of which use a machine or sandbox." width="720">
</p>

## Quick start

You need Docker, Node.js 24, Rust, `protoc`, and an OpenAI or Anthropic API key.

```bash
git clone https://github.com/smartcomputer-ai/lightspeed.git
cd lightspeed
cp .env.example .env    # add your API key
./dev.sh                # starts the runtime; the first build takes several minutes
```

In a second terminal:

```bash
npm ci
npm run build --workspace @lightspeed-ai/cli
alias lightspeed="$PWD/cli/dist/lightspeed.js"
lightspeed connect dev
lightspeed chat
```

<p align="center">
  <img src="docs/images/chat.svg" alt="The Lightspeed chat in a terminal: an agent reads files in its workspace and answers a question about them" width="780">
</p>

[Get started](docs/getting-started/quickstart.md) explains each step. Then
[build your first agent](docs/getting-started/first-agent.md).

## What it does

- **Durable sessions.** Agents survive crashes and deployments. Follow, steer,
  queue, or stop their work at any time.
- **Many models.** OpenAI, Anthropic, and compatible servers such as OpenRouter,
  DeepSeek, vLLM, and Ollama.
- **Tools.** Files without a machine, web search, MCP servers, approvals, skills,
  JavaScript code mode, and your own Temporal workflows.
- **Machines on demand.** Connect any computer with a small daemon, or provision
  VMs through Incus. Idle machines pause. Commands get the secrets they need
  without having them in the prompt.
- **Installed agents.** Run Codex or Claude Code on a machine, as sessions like
  all others.
- **Bots.** Agents that wake up for schedules, webhooks, polled data, and events
  from other bots.
- **Sub-agents.** Agents delegate work to other agents, within limits you set.
- **Isolation.** Universes separate teams or customers on one deployment.
  Credentials are encrypted.

## How it works

The core is a deterministic state machine. It reads the session's event log and
decides the next step, but does no I/O itself. Temporal activities call the
models and tools and record the results, so any worker can continue where another
one stopped. Large content is stored once, by its hash, outside the workflow
history. [Architecture](docs/how-it-works/architecture.md) has the details.

| Folder | Content |
| --- | --- |
| [`harness/`](harness/) | The agent loop, model clients, tools, and files |
| [`runtime/`](runtime/) | The server: API, workflows, database, bots, and credentials |
| [`environments/`](environments/) | The machine protocol, the daemon, and the providers |
| [`api/`](api/) | The public contract and its [reference](api/contract/api-reference.md) |
| [`sdks/`](sdks/), [`cli/`](cli/) | TypeScript and Python clients, and the command line |
| [`docs/`](docs/index.md) | The manual |

## For teams

[Lightspeed Platform](docs/platform.md) is a separate product on top of this
runtime, with a web app, company sign-in, and roles. Try its
[demo](https://ls.bot/demo).

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md) and
[local development](docs/development/local-development.md).

## License

[Apache 2.0](LICENSE)
