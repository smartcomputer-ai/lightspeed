# Variables of an environment

Give the programs on a machine what they need for their work: settings, such as a
region, and secrets, such as a token for a release service. You set a variable once
on the environment. Lightspeed then supplies it to every command, MCP server
and agent that it starts there.

**Whoever may run commands on a machine has all of its variables.** That includes
every session with `exec` access, sub-agents, installed agents and MCP servers. Only a program that starts a
command itself can [ask for fewer secrets](commands.md#run-a-command-from-a-program). All programs run
as the same user, so Lightspeed cannot keep a variable from one of them. When work
needs different access, use separate environments.

## Set a variable

A plain setting needs only a value:

```bash
lightspeed environment variable set workstation AWS_REGION \
  --value eu-central-1 --description "Region of the build account"
```

Everyone who can read the environment can read this value, so never use `--value`
for a secret.

Store a secret as a credential that may leave the runtime, and let the variable refer
to it. This example reads the secret from a variable in your shell:

```bash
lightspeed credential put acorn-release-token \
  --display-name "Acorn release token" --secret-env ACORN_RELEASE_TOKEN --retrievable
lightspeed environment variable set workstation ACORN_RELEASE_TOKEN \
  --credential acorn-release-token --description "May publish releases of Acorn"
lightspeed environment variable list workstation
```

The list shows where a secret comes from, never the secret itself.

To test it, ask an agent with `exec` access to that machine to run this command.
It checks the variable without printing it:

```bash
test -n "$ACORN_RELEASE_TOKEN" && printf 'Release credential is available\n'
```

**Write the description for the agent too.** An agent that may run commands on the
machine is told the names of the variables, their descriptions, and which ones are
secret, but no values. "Read-only login for the ledger" can replace a paragraph of
instructions. A session learns about a change with its next run.

`variable set` replaces a variable of that name as a whole, with its description. Add
`--create-only` to refuse that, for example if other people or programs also set
variables there.

You can set variables before the machine is ready: while it is being created, or after
you [declared it](registered-daemons.md#declare-fixed-machines-before-their-daemons-register).
`lightspeed environment create` takes plain ones at once, with
`--variable NAME=VALUE`. A secret never goes on that command line, so set it afterwards.

### Rules

| | |
| --- | --- |
| Names | Start with a letter or an underscore, and contain only ASCII letters, digits and underscores, up to 128 characters. |
| Upper and lower case | Two variables of an environment cannot differ only in this, because Windows does not tell them apart. |
| Refused names | `PATH`, `HOME`, and everything that starts with `LIGHTSPEED_`. A wrong value there would break every command. A variable delivered [as a file](#give-a-program-a-file) cannot have the name of a Windows device either, such as `CON`, `AUX` or `COM1`. |
| A command sets the same variable itself | Its own value counts for this command. |
| The machine has the variable already | The value from Lightspeed counts. |
| Size | A plain value has up to 32 KiB. A secret of more than about 128 KiB has to be [a file](#give-a-program-a-file). |
| Number | Up to 500 for each environment. |

## Give a program a file

Some programs want a file, such as SSH for a key or a database client for a
certificate. With `--as file`, the variable holds the path of a private file with the
content:

```bash
lightspeed credential put deploy-key \
  --display-name "Deploy key" --secret-file ./deploy_key --retrievable
lightspeed environment variable set workstation SSH_KEY_FILE \
  --credential deploy-key --as file --description "SSH key file for build.example.com"
```

A command on the machine then uses the path:

```bash
ssh -i "$SSH_KEY_FILE" deploy@build.example.com uptime
```

- **The path stays the same.** After you replace the secret, the file gets the new
  content when the next command starts. A running program can then read it again.
- **The content ends with a line break.** Lightspeed adds a missing one, because SSH
  refuses a key without it.
- **Only programs can open the file.** The agent's file tools refuse it.
- **The file goes away** with the first command after you delete the variable.

A credential is text, which can have several lines. That suits SSH keys, certificates
and other PEM files. Binary files, such as a Java keystore, cannot be stored.

For a small configuration file, use `--value` together with `--as file`. This is a
plain setting. Its contents stay visible in command output and server messages.

## Choose a credential source

| Source | What the program receives |
| --- | --- |
| A token credential created with `--retrievable` | The stored value. |
| A GitHub App installation connected with `--retrievable` | An installation token that expires within an hour. |
| The API key of a model provider | The stored key, if the provider allows it. |

A credential is either **brokered** or **retrievable**. The runtime uses a
brokered credential only for its own requests, such as calls to an MCP server,
and never hands out its value. Only a retrievable credential can be used in a
variable. This is fixed when the credential is created, and brokered is the default.
To use the value of a brokered credential on a machine, store it again under a new ID
with `--retrievable`.

**GitHub.** Register your GitHub App, connect its installation, and use the
credential. Each new process gets a fresh token. The private key of the App cannot
be used in a variable.

```bash
lightspeed credential github app create --id acorn-app --app-id 123456 \
  --private-key-file ./acorn-app.pem
lightspeed credential github installation connect --app acorn-app \
  --credential-id acorn-github --retrievable
lightspeed environment variable set workstation GITHUB_TOKEN --credential acorn-github
```

**Model providers.** A command can use the same API key as your sessions:

```bash
lightspeed environment variable set workstation OPENAI_API_KEY --provider-id model:openai
```

Use the full ID with `model:`, as `lightspeed model provider list` shows it. A
provider in the universe's own vault allows this, unless you set `--no-bindable`
on it. A provider in a shared vault refuses it, unless you set `--bindable`. That
includes the keys that `./dev.sh` takes from `.env`. The variable does not affect
which model or key a Lightspeed session uses.

Lightspeed looks for the source in the universe's own vault first, and then in
its [shared vaults](../deployment/universes.md#share-credentials-between-universes).
`--vault` names one directly.

## Change or remove a variable

To change a secret, keep the credential and replace its value:

```bash
lightspeed credential replace acorn-release-token --secret-stdin
```

All variables that use the credential then supply the new value. A pipeline can repeat
the `credential put` command instead: it replaces the secret only if it differs.

To stop supplying a variable:

```bash
lightspeed environment variable delete workstation ACORN_RELEASE_TOKEN
```

The credential itself stays. `lightspeed credential revoke` ends it for all its
users, and its ID cannot be used again.

**A change applies only to commands that start later.** Running ones keep the
old value. A program may also have written the value into a file.
Lightspeed does not remove such copies.

## If a secret cannot be delivered

Lightspeed checks a credential each time it uses it: whether it is active, not
expired, and still allowed here. **If that fails, only this variable is left out, and
the command runs.** If a sign-in service does not answer, Lightspeed asks again first,
for up to ten seconds.

| Where | How you see it |
| --- | --- |
| Commands of an agent | The result says it, for example `Started without JIRA_TOKEN: credential jira has expired.` |
| [Commands of a program](commands.md#run-a-command-from-a-program) | The answer has `missingVariables`, with a name and a reason for each. |
| The environment | `lightspeed environment variable list` shows the reason under `PROBLEM`. |

**A program may then use another login that it finds on the machine**, such as one in
the home directory. If that must not happen, keep no other logins there.

MCP servers and agents that are installed on the machine also start without the
variable, and keep running like this. They get it when they are started again: after an
idle time, or when you restart the daemon.

## Use two accounts on one machine

Give the environment two variables with different names. A command can pass one of them
on under the name that its program reads:

```bash
GH_TOKEN="$GITHUB_TOKEN_SUPPORT" gh issue list --repo acorn/support
```

For [installed agents and MCP
servers](registered-daemons.md#offer-installed-agents-and-mcp-servers), `envFrom` in
the daemon's `servers.json` does the same. Here, each agent uses an account of its own:

```json
{
  "agentServers": {
    "claude-sales": {
      "command": "claude-agent-acp",
      "envFrom": { "CLAUDE_CODE_OAUTH_TOKEN": "CLAUDE_TOKEN_SALES" }
    },
    "claude-support": {
      "command": "claude-agent-acp",
      "envFrom": { "CLAUDE_CODE_OAUTH_TOKEN": "CLAUDE_TOKEN_SUPPORT" }
    }
  }
}
```

If the variable of an agent is missing, the agent starts without an account. It never
uses the other one by accident. See the [protocol
reference](../reference/environment-protocol.md#two-accounts-for-the-same-agent).

This only sorts out the names. Both agents can still read both variables, so accounts
that have to be kept apart need two environments.

## What stays secret

The secret does not appear in the agent's instructions, in tool arguments or in
session events. A secret with `--as file` is on the machine's disk, in the daemon's state
directory, where only the daemon's user can read it. In the output of commands,
Lightspeed masks the literal value.

This masking is not a protection against a command that wants to reveal the
secret. It does not cover encoded or split values, a single line of a longer secret,
files, or network requests. Give a secret only to a machine whose agents may use it.
Where the machine can send it, you can limit with its [network](network-access.md).

## Use the API

`environments/variables/put` sets one or several variables. Either all of them are set
or none, and those that you do not name stay as they are:

```json
{
  "environmentId": "workstation",
  "variables": {
    "AWS_REGION": {
      "source": { "type": "value", "value": "eu-central-1" },
      "description": "Region of the build account"
    },
    "SSH_KEY_FILE": {
      "source": { "type": "credential", "credentialId": "deploy-key" },
      "as": "file"
    }
  }
}
```

- For the key of a model provider, the source is
  `{"type": "providerKey", "providerId": "model:openai"}`.
- `"createOnly": true` refuses the request if one of the names exists.
- `metadata` holds texts for the program that wrote the variable. Lightspeed does not
  use them.

`environments/variables/list` returns the variables, with a `problem` for each one that
cannot be delivered at the moment. `environments/variables/delete` removes one.
`environments/create` takes the same `variables`, also secret ones, so that the first
command on a new machine has them. See the
[API reference](../../api/contract/api-reference.md).

## If a command does not get its variable

| Symptom | What to check |
| --- | --- |
| The result says that the command started without a variable | The reason beside it. If a credential is expired or has no value yet, set one with `lightspeed credential replace CREDENTIAL_ID --secret-stdin`. If it was revoked, store the secret under a new ID. |
| The variable is missing without a message | The exact name, the environment, and that the process started after you set the variable. |
| The variable has another value | The command, or a script that it runs, sets the variable itself. |
| Setting a variable is refused | The credential is brokered, or the provider is not bindable. See [Choose a credential source](#choose-a-credential-source). For other reasons, see the [rules](#rules). |
| The reason says that the daemon cannot write a variable to a file | The daemon needs an update, or the variable has to hold the value itself. |
| A running command uses an old token | It got its value when it started. Start it again. |
| An installed agent or MCP server uses an old token | It keeps what it had at its start. Restart it. |
| A program still signs in after you deleted the variable | It stored a copy of the secret. Remove that file, and stop running processes. |
