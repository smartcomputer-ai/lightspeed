# Environment credentials

Give the commands on a machine a secret, such as a token for a release service,
without putting it into the agent's instructions. You bind a stored credential to
an environment variable of the environment. Lightspeed supplies the value when it
starts a process or a job there.

**A bound secret can be read.** Every process that Lightspeed starts on the
machine receives the plain value: for any session that uses the machine, for its
sub-agents, for bot polls that run commands, for jobs started through the API,
and for installed agents and MCP servers when they start. Whoever may run commands
on the machine can read the secret. Use separate environments when work needs
different credentials.

## Bind a secret

Store the secret as a credential that may leave the runtime. This example reads
it from a variable in your shell:

```bash
lightspeed credential put acorn-release-token \
  --display-name "Acorn release token" --secret-env ACORN_RELEASE_TOKEN --retrievable
```

Bind it to a variable of the environment:

```bash
lightspeed environment credential bind workstation \
  --env-name ACORN_RELEASE_TOKEN --credential acorn-release-token
lightspeed environment credential list workstation
```

To test it, ask an agent with `exec` access to that machine to run this command.
It checks the variable without printing it:

```bash
test -n "$ACORN_RELEASE_TOKEN" && printf 'Release credential is available\n'
```

A variable name starts with a letter or an underscore and contains only ASCII
letters, digits and underscores, up to 128 characters. If you bind a name again,
the new source replaces the old one.

A command must not set the same variable itself. Lightspeed refuses such a
request instead of choosing one of the values.

A secret can have several lines, so it can also be a private SSH key. Binding
supplies only the variable. The program that needs a file must create it.

## Choose a credential source

| Source | What the process receives |
| --- | --- |
| A token credential created with `--retrievable` | The stored value. |
| A GitHub App installation connected with `--retrievable` | An installation token that expires within an hour. |
| The API key of a model provider | The stored key, if the provider allows it. |

A credential is either **brokered** or **retrievable**. The runtime uses a
brokered credential only for its own requests, such as calls to an MCP server,
and never hands out its value. Only a retrievable credential can be bound. This
is fixed when the credential is created, and brokered is the default. To use the
value of a brokered credential on a machine, store it again under a new ID with
`--retrievable`.

**GitHub.** Register your GitHub App, connect its installation, and bind the
credential. Each new process gets a fresh token. The private key of the App cannot
be bound.

```bash
lightspeed credential github app create --id acorn-app --app-id 123456 \
  --private-key-file ./acorn-app.pem
lightspeed credential github installation connect --app acorn-app \
  --credential-id acorn-github --retrievable
lightspeed environment credential bind workstation \
  --env-name GITHUB_TOKEN --credential acorn-github
```

**Model providers.** A command can use the same API key as your sessions:

```bash
lightspeed environment credential bind workstation \
  --env-name OPENAI_API_KEY --provider-id model:openai
```

Use the full ID with `model:`, as `lightspeed model provider list` shows it. A
provider in the universe's own vault allows this, unless you set `--no-bindable`
on it. A provider in a shared vault refuses it, unless you set `--bindable`. That
includes the keys that `./dev.sh` takes from `.env`. The binding does not affect
which model or key a Lightspeed session uses.

Lightspeed looks for the source in the universe's own vault first, and then in
its [shared vaults](../deployment/universes.md#share-credentials-between-universes).
`--vault` names one directly.

## Change or remove a secret

To change the value, keep the credential and replace its secret:

```bash
lightspeed credential replace acorn-release-token --secret-stdin
```

All bindings of the credential then supply the new value. A pipeline can repeat
the `credential put` command instead: it replaces the secret only if it differs.

To stop supplying the variable:

```bash
lightspeed environment credential unbind workstation --env-name ACORN_RELEASE_TOKEN
```

The credential itself stays. `lightspeed credential revoke` ends it for all its
users, and its ID cannot be used again.

**A change applies only to processes and jobs that start later.** Running
processes keep the old value, and so do jobs that already wait on the machine for
a dependency or a queue. A program may also have written the value into a file.
Lightspeed does not remove such copies.

Lightspeed checks a credential each time it uses it: whether it is active, not
expired, and still allowed here. If that fails, the command does not run, and the
error names the variable and the credential.

## What stays secret

The secret does not appear in the agent's instructions, in tool arguments or in
session events. The daemon stores the names of the variables with a job, not their
values. In the output of commands, Lightspeed masks the literal value.

This masking is not a protection against a command that wants to reveal the
secret. It does not cover encoded or split values, files, or network requests.
Grant a secret only to a machine whose agents may use it.

## Use the API

The operations are `environments/credentials/bind`, `list` and `unbind`. A source
is either a credential or a model provider:

```json
{
  "environmentId": "workstation",
  "envName": "ACORN_RELEASE_TOKEN",
  "source": { "type": "credential", "credentialId": "acorn-release-token" }
}
```

For a provider, use `{"type": "providerKey", "providerId": "model:openai"}`. See
the [API reference](../../api/contract/api-reference.md).

## If a command cannot use its credential

| Symptom | What to check |
| --- | --- |
| The variable is missing | The binding, the exact name, and that the process started after you made the binding. |
| The bind command is refused | The credential is brokered, or the provider is not bindable. See [Choose a credential source](#choose-a-credential-source). |
| A request is refused because a variable is set twice | Leave the variable out of the command or job. |
| The error says that the credential has no value yet | Set one with `lightspeed credential replace CREDENTIAL_ID --secret-stdin`. |
| A command fails before it starts | The credential is revoked, expired or needs attention. Look at `lightspeed credential read CREDENTIAL_ID`. |
| A job uses an old token | It got its value when it was submitted. Submit it again. |
| A program still signs in after you removed the binding | It stored a copy of the secret. Remove that file, and stop running processes. |
