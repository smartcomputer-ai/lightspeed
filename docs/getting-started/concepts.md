# Core concepts

Lightspeed runs an agent as a durable session. The session holds the agent's
conversation and configuration, and the runtime does the work needed to advance
it. When a task needs a real filesystem or a shell, the session can select an
execution environment. The session and the machine have separate lifetimes,
so keeping an agent around does not require keeping a machine running for it.

Consider an agent that helps a team investigate incidents. It reads an incident
report, keeps notes, and proposes an explanation. Later, it might need to run a
diagnostic script. Eventually, the team might want it to react to alerts on its
own. The same few concepts cover each stage.

## A universe groups the team's resources

A universe contains the sessions, profiles, bots, workspaces, environments,
and credentials for a body of work. For example, the incident response team
could keep live investigations in one universe and practice drills in another.

Each universe has its own resources. A session running a drill can use only
resources from the drill universe. The development runtime starts with one
universe, and you can [create more](../deployment/universes.md).

## A session continues across runs

A session is the agent's ongoing conversation and execution state. When you
send the incident report, you start a run in that session. During the run, the
model may read files, call tools, and make several model requests before it
produces an answer. One run can therefore contain much more than a single model
response.

When the answer is ready, the run finishes and the session remains available.
You can return later, add another observation, and start another run using the
same session. While a run is active, you can steer it, queue another message,
or cancel it. Canceling a run does not delete the session.

```mermaid
flowchart TB
  Report["You send an incident report"] --> First
  subgraph Session["One continuing session"]
    First["Run 1: investigate the report<br/>Model requests and tool calls"]
    First --> Between["Run finishes<br/>Conversation and configuration remain"]
    Between --> Second["Run 2: follow up<br/>Use the earlier conversation"]
  end
  Observation["You send another observation"] --> Second
```

Lightspeed records the events that make up the session in persistent storage.
The runtime can reconstruct its state after a worker restart, and Temporal
coordinates the outstanding work. Your terminal only shows that work: closing
it does not end the agent's session.

The visible conversation history and the model's active context are related
but different. A long session can compact older context to fit subsequent
model requests while retaining its recorded history. Persistence does not
mean sending the entire conversation to the model on every turn.

## A profile gives sessions a reusable configuration

A profile describes how to start an agent: its model, instructions,
capabilities, limits, and the workspaces or the machine it works with. The
incident response team could create an `incident-reviewer` profile that asks
the agent to distinguish evidence from speculation and gives it access to a
workspace for notes.

Starting two sessions from that profile gives them the same configuration and
separate conversations. Every change of the profile makes a new revision. A session stays on
its revision, or follows the latest one, as you choose. It can also leave the profile
and get a configuration of its own. See [Profiles and instructions](../using-lightspeed/profiles-and-instructions.md).

Capabilities determine which tools a session can use. Giving an agent
instructions to search the web or run a command does not grant the corresponding
capability. Those abilities must be granted in its profile or configuration. A bare
session can converse with a model without any optional tool capabilities.

## Workspaces hold files; environments run processes

A VFS workspace stores persistent files in Lightspeed's virtual filesystem.
The incident reviewer can write notes there without an operating system
attached. A session uses files through workspace attachments, and several sessions
can link to the same workspace. Those sessions still have separate
conversations even though they can work with shared files.

Instructions and skills can also come from linked VFS content. A skill is a
documented procedure that the agent can discover, read, and follow for relevant
work. It adds guidance; the session's granted capabilities still determine
which tools are available.

Running the diagnostic script needs something else: an execution environment.
An environment provides a real machine or container filesystem and the ability
to execute processes. Lightspeed can use an existing machine through its
`lightspeed-envd` daemon or provision compute through an environment provider.

The VFS and the environment filesystem are separate. A report saved in the VFS
does not automatically appear on the machine, even if both files have the same
path. So a session works in one of the two: on its machine, or in its attached
workspaces. Connect the workspace to the machine if the script needs the files. See
[Environments](../environments/overview.md) for how to choose and share machines, and
how long they live.

```mermaid
flowchart TB
  Writer["Session without a machine"] -->|File tools| Notes
  Reviewer["Incident reviewer session"] -->|File tools and commands| Folder
  subgraph VFS["VFS workspace"]
    Notes["Incident report and notes"]
  end
  subgraph Machine["Execution environment"]
    Folder["Folder of the workspace"] --> Script["Diagnostic script"]
  end
  Notes <-.->|Connected| Folder
```

A workspace is enough to read and write notes; running a script also needs a
machine. The dotted arrow shows the connection: both sides stay the same, and the
script finds the notes in an ordinary folder.

## Bots react to events

A bot adds ongoing behavior around managed sessions. Instead of waiting for a
person to send every message, the incident reviewer could wake when an alert
arrives through a webhook or when a schedule fires.

Triggers determine which events a bot receives and how they reach its
sessions. A bot can maintain several conversations, so a bot and a session are
not interchangeable terms. The bot coordinates the ongoing work; each session
holds a particular conversation and executes its runs.

```mermaid
flowchart TB
  Schedule["Schedule"] --> Triggers
  Webhook["Alert webhook"] --> Triggers
  Triggers["Configured triggers<br/>Admit and route events"] --> Routing
  subgraph Bot["Incident response bot"]
    Routing["Choose the conversation"]
    Routing --> Main["Main session<br/>Routine summaries"]
    Routing --> IncidentA["Session for incident A"]
    Routing --> IncidentB["Session for incident B"]
  end
```

This bot is configured to keep incident conversations separate and routine
summaries in Main. Later events for the same incident can return to its
existing session; routing is a choice in the trigger configuration.

## Sub-agents delegate a task

A session can delegate a bounded task to a sub-agent using an allowed profile.
The child has its own session and returns a result. It can take more work until the
parent closes it or closes itself. Limits control how much delegation the parent can create.

For example, the incident reviewer might ask one sub-agent to examine logs and
another to inspect a configuration change. Bot federation serves a different
lifetime: independent, ongoing bots send each other events to coordinate work.

These relationships fit together as follows:

```mermaid
flowchart LR
  subgraph Universe
    Profile[Profile] -->|configures| Session[Session]
    Bot[Bot] -->|starts and manages| Session
    Session -->|executes| Run[Runs]
    Session -->|links to| Workspace[VFS workspace]
    Session -->|works on| Environment[Execution environment]
  end
```

You can begin with a session and add these pieces as the work calls for them.
The [quickstart](quickstart.md) gets the runtime running. Then
[build your first agent](first-agent.md), which works with files that persist.
