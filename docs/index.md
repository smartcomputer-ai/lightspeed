# Lightspeed documentation

Lightspeed runs long-lived AI agents as durable workflows. An agent keeps its
conversation and its work when a server restarts, and needs no server of its
own while it waits. It gets a machine only when a task needs one.

You run the Lightspeed runtime on your own infrastructure and work with it from
the terminal, over HTTP, or with the TypeScript and Python SDKs.

## Start here

1. [Get started](getting-started/quickstart.md) runs Lightspeed on your
   computer and opens a chat with an agent.
2. [Core concepts](getting-started/concepts.md) explains sessions, runs,
   profiles, workspaces, environments, and bots.
3. [Build your first agent](getting-started/first-agent.md) gives an agent
   instructions and files, and lets it save its work.

## Work with agents

| You want to | Read |
| --- | --- |
| Chat, and manage everything from the terminal | [Command line](using-lightspeed/cli.md) |
| Follow, steer, and stop an agent's work | [Sessions and runs](using-lightspeed/sessions-and-runs.md) |
| Connect a model provider | [Models and credentials](using-lightspeed/models-and-credentials.md) |
| Reuse the configuration of an agent | [Profiles and instructions](using-lightspeed/profiles-and-instructions.md) |
| Give an agent files and procedures | [Workspaces and skills](using-lightspeed/workspaces-and-skills.md) |
| Give an agent tools | [Tools and MCP](using-lightspeed/tools-and-mcp.md) |
| Let an agent react to events and schedules | [Bots and triggers](using-lightspeed/bots-and-triggers.md) |
| Let agents share work | [Sub-agents and federation](using-lightspeed/subagents-and-federation.md) |
| Give an agent a machine | [Environments](environments/overview.md) |

## Run it for others

[Deployment](deployment/overview.md) describes the services you need, and
[Self-hosting](deployment/self-hosting.md) installs them on one server.
[Operations](deployment/operations.md) covers monitoring, scaling, and cleanup.
[Upgrades and recovery](deployment/upgrades-and-recovery.md) covers backups and
new releases. If something does not work, start with
[Troubleshooting](deployment/troubleshooting.md).

## Build on it

[API and SDKs](integrating-and-extending/api-and-sdks.md) shows how a program
submits a task and gets its result. The
[HTTP API reference](../api/contract/api-reference.md) lists every operation.
To extend Lightspeed, add
[tools and model providers](integrating-and-extending/custom-tools-and-model-providers.md),
connect your own [Temporal workflows](integrating-and-extending/workflow-tools.md),
or supply machines through an
[environment provider](integrating-and-extending/environment-providers.md).

[Architecture](how-it-works/architecture.md) explains how the parts work
together. To change Lightspeed itself, read
[Local development](development/local-development.md).

A web app, sign-in, and access control for teams are part of
[Lightspeed Platform](platform.md), a separate product built on this runtime.
