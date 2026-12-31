# Models and credentials

Before an agent can work, a universe needs a model provider and its API key.
This page shows how to connect OpenAI, Anthropic, or a compatible service, how
to choose the model that sessions use, and how to store other secrets that
agents need.

A session finds its model with three values:

| Value | Example | Meaning |
| --- | --- | --- |
| Provider ID | `openai` | Which connection to use. |
| API kind | `openai:responses` | Which request format to use. |
| Model | The provider's model name | Which model to ask for. |

Together they are the model's **route**. The API key is stored with the provider
and never appears in a profile or a session.

## Connect OpenAI or Anthropic

The command reads the key from an environment variable. `--api-key-file` and
`--api-key-stdin` read it from a file or from standard input. A key is never an
argument, so it does not appear in your shell history.

```bash
lightspeed model provider put openai --api-key-env OPENAI_API_KEY
lightspeed model provider put anthropic --api-key-env ANTHROPIC_API_KEY
lightspeed model list
```

`model list` asks each provider for its models and prints the three values of
each route. It has the models that run agents and those that transcribe speech.
For other models, name what you need:

```bash
lightspeed model list --operation image
```

| Operation | Models that |
| --- | --- |
| `generate` | Write text or JSON, also those that can't run an agent. |
| `decide` | Answer bounded questions with probabilities. |
| `image` | Make and edit images. |
| `transcribe` | Turn speech into text. |

Both lists leave out models that are not recommended, such as older ones. Add
`--all` to see them too.

Set one of the first list as the [universe
default](#choose-universe-defaults), or name it when you start a chat:

```bash
lightspeed chat --provider openai --api-kind openai:responses --model MODEL
```

The list shows that the key works. It does not show that a model supports every
tool, setting, or file type. Test what your agent needs with a small task.

The runtime encrypts the key and never returns it. To replace the key, repeat
the command with a new one. `put` declares the provider with all its settings:
what you leave out is cleared, except the key, which stays until you give
another one.

| Command | Effect |
| --- | --- |
| `model provider list` | List the providers and their status. |
| `model provider read ID` | Show a provider's settings, without its key. |
| `model provider put ID --clear-secret` | Remove the key and keep the provider. |
| `model provider delete ID` | Delete the provider and its key. |

A provider without a key is listed as `active (no API key)`. Its models are not
listed, and runs that use it fail until you set one.

## Connect an OpenAI-compatible provider

Lightspeed works with services that implement OpenAI's Chat Completions,
Responses, Decisions, Images, or Audio Transcriptions API, and with OpenRouter's
own APIs for decisions and images. Give the service an ID, its address, and the
APIs that it serves:

```bash
lightspeed model provider put openrouter \
  --base-url https://openrouter.ai/api/v1 \
  --api-kind openai:completions \
  --api-kind openrouter:decisions \
  --api-kind openrouter:images \
  --api-kind openai:audio-transcriptions \
  --api-key-env OPENROUTER_API_KEY

lightspeed model provider put ollama \
  --base-url http://localhost:11434/v1 \
  --api-kind openai:completions \
  --no-auth
```

- **ID**: you choose it, and sessions use it to select the provider. Use
  `deepseek` and `openrouter` for these two services, because Lightspeed then
  applies their own rules for requests.
- **`--base-url`**: the API address, with its path. It must use HTTPS, except
  for loopback addresses such as `localhost`. It cannot contain a user name, a
  password, a query, or a fragment.
- **`--api-kind`**: one of the kinds below. Repeat the option for each API that
  the service really implements. Models are only found and called through the
  kinds that you name.
- **`--no-auth`**: for a service that needs no key.

| API kind | Operation |
| --- | --- |
| `openai:completions`, `openai:responses` | `generate`, and running agents |
| `openai:decisions`, `openrouter:decisions` | `decide` |
| `openai:images`, `openrouter:images` | `image` |
| `openai:audio-transcriptions` | `transcribe` |

The built-in `openai` provider has all kinds of OpenAI. OpenRouter reports for
each model which API serves it. Other services don't, so their models appear
under every kind of the provider. If a service has several, a [model catalog
file](../deployment/configuration.md#describe-models) can say which model
belongs where.

When you change one setting, give `--base-url`, `--api-kind`, and all headers
again.

The runtime sends the requests, so `localhost` is the machine or container in
which the runtime runs, not your computer. In a deployment with separate
processes, both the gateway and the session workers must reach the address.

Services differ in what they support. If a model is missing from `model list`,
you can still use it by its name.

### Extra headers

Some services need more headers, or take their key in a header of their own.
Store such a key as a credential first:

```bash
lightspeed credential put gateway-key --secret-env GATEWAY_KEY
lightspeed model provider put gateway \
  --base-url https://models.example.com/v1 \
  --api-kind openai:completions \
  --no-auth \
  --header X-Title=Acorn \
  --header-credential X-Api-Key=gateway-key
```

The headers go with every request to the service, including the model list:

| Option | What is stored | Who can read it |
| --- | --- | --- |
| `--header NAME=VALUE` | The value as written. | Everyone who can read the provider. Never put a secret here. |
| `--header-credential NAME=CREDENTIAL_ID` | A reference to a token credential. | Nobody. The runtime adds the credential's value to its own requests, without a prefix such as `Bearer`. |

These rules apply:

- `Api-Key`, `X-Api-Key`, and `Proxy-Authorization` carry secrets, so they are
  accepted only as a credential.
- `Authorization`, `Host`, `Content-Type`, `Cookie`, `Set-Cookie`, `Connection`,
  and `Transfer-Encoding` cannot be set. The runtime uses `Authorization` for
  the API key.
- The credential must be a token credential in the same vault as the provider.
  If it has an audience, the audience must cover the base URL.
- A provider has at most 32 extra headers. A plain value has 1 to 4,096
  printable ASCII characters. Names are not case-sensitive.

A new value for the credential applies from the next request. After you revoke
the credential, requests to the provider fail until the header names another
one.

## Choose universe defaults

A default is used when nothing else names a model:

```bash
lightspeed model defaults set agent-run --provider openai --api-kind openai:responses --model MODEL
lightspeed model defaults read
lightspeed model defaults clear agent-run
```

| Default | Used for |
| --- | --- |
| `agent-run` | New sessions whose profile or configuration names no model. |
| `speech-to-text` | Transcriptions that name no model. |

For a new session, the model of its profile or its own configuration comes first, then
the universe's `agent-run` default. If none is set, the session is
refused with `modelDefaultUnset`. A connected provider alone does not set a
default, and the deployment has none of its own.

A session whose profile names no model keeps the default that applied when it started.
Changing a default does not change existing sessions.

`defaults set` does not ask the provider whether the model exists. Add
`--expected-revision` with the revision from `defaults read` if several people
or scripts change the defaults. The update is then refused if someone else was
faster.

## Change the model of a session

You can switch to another model of the same provider and API kind at any time. In
the terminal chat, use `/model`. Through the API, name the [model of a single
run](sessions-and-runs.md#choose-options-for-a-single-run) in `session/runs/start`. To
keep another model, change the profile, or give the session a [configuration
of its own](profiles-and-instructions.md#choose-a-profile-or-a-configuration-of-its-own).

The provider and the API kind are fixed for the life of a session, because its
conversation contains data in the provider's own format. Start a new session to
change them.

After a switch, the new model receives the reasoning and the compacted context
of the earlier one. The provider decides whether to use them. If it refuses, the
run fails with the provider's message and the session stays open: switch back,
or start a new session.

## Know what a model can do

The API kind and the model decide which features work:

- Built-in web search needs `openai:responses` or `anthropic:messages`. Page
  fetching works with every API kind.
- MCP servers that Lightspeed calls itself work with every API kind. Servers
  that the model provider calls do not. See [Tools and MCP](tools-and-mcp.md).
- Images and PDFs need a model that reads them.

Leave reasoning and generation settings unset until you need them. A provider
can know the model and still refuse a parameter.

The runtime knows limits, file types, and default settings for many models. An
operator can add facts about other models in a model catalog file, and can
forbid models there. See [Configure a
deployment](../deployment/configuration.md).

## Configure speech-to-text

Lightspeed can transcribe audio with a provider that serves
`openai:audio-transcriptions`. The built-in `openai` provider does.

```bash
lightspeed model defaults set speech-to-text \
  --provider openai --api-kind openai:audio-transcriptions --model MODEL
```

Some services do not list their transcription models. You can still name one.
Lightspeed uses exactly this provider and does not fall back to OpenAI if it
fails.

Your application uploads the audio and starts a transcription:

```ts
import { openAsBlob } from "node:fs";
import { createClientFromConnection } from "@lightspeed-ai/sdk/node";

const client = await createClientFromConnection();
const { blobRef } = await client.uploadFile(await openAsBlob("note.mp3"));
let { transcription } = await client.startTranscription({
  idempotencyKey: "note-1",
  audio: { blobRef, mime: "audio/mpeg", name: "note.mp3" },
});
while (["pending", "running"].includes(transcription.status)) {
  await new Promise((resolve) => setTimeout(resolve, 1000));
  ({ transcription } = await client.readTranscription(transcription.transcriptionId));
}
console.log(transcription.text ?? transcription.failure?.message);
```

The audio can have at most 25 MiB and ten minutes. Repeating the request with
the same `idempotencyKey` returns the same transcription. No session or run is
created.

## Store other credentials

Agents also use secrets for MCP servers, bots, and machines. Store each one once
as a credential and refer to it by its ID:

```bash
lightspeed credential put tracker-token --secret-env TRACKER_TOKEN \
  --display-name "Issue tracker" --audience https://tracker.example.com
lightspeed credential list
lightspeed credential replace tracker-token --secret-file ./new-token
lightspeed credential revoke tracker-token
```

- `put` declares the credential with all its settings. Settings that you leave
  out are cleared.
- `replace` changes only the value. Everything that uses the credential takes
  the new value from its next request.
- `revoke` makes the credential unusable. Every use of it fails from then on.
- `--audience` limits the credential to this address and the paths below it.
- `--retrievable` allows the plain value to leave the runtime, for example in a
  [variable of an environment](../environments/variables.md). Without it, only the
  runtime uses the value, for its own requests. You cannot change this later.

The runtime never returns a stored value.

For GitHub, `lightspeed credential github` registers a GitHub App and connects
its installations. The runtime then creates short-lived tokens when they are
needed.

### Use OAuth tokens that you obtained yourself

The runtime can store an OAuth access token and refresh it, but it does not sign
anyone in. If your own program gets the tokens, store them with
`credentials/create`. The `oauth` field holds the refresh token and the address
of the token endpoint. [Servers that use
OAuth](tools-and-mcp.md#servers-that-use-oauth) shows an example. A model
provider uses such a credential in place of an API key:

```bash
lightspeed model provider put openai --credential CREDENTIAL_ID --audience https://api.openai.com
```

## Understand shared vaults

Credentials and model providers are kept in a **vault**. Each universe has its
own, and the commands on this page use it. Several universes can also use a
**shared vault**, for example for one company-wide API key.

The runtime looks for a provider in the universe's own vault first, and then in
its shared vaults in order. It uses the first record with the ID. If that record
is disabled or has no key, the request fails: the runtime does not look further.

`--include-attached` also lists what the shared vaults hold, and `--vault VAULT`
changes a shared vault:

```bash
lightspeed model provider list --include-attached
lightspeed credential list --include-attached
lightspeed model provider put openai --vault team-keys --api-key-env OPENAI_API_KEY
```

[Universes](../deployment/universes.md#share-credentials-between-universes)
explains how to create a shared vault and give it to a universe.

## If model requests fail

| What you see | What to check |
| --- | --- |
| `modelDefaultUnset` when a session starts | Set the `agent-run` default, or name a model in the session or the profile. |
| `model provider ID has no API key yet` | Set the key with `lightspeed model provider put ID` and a key option. For a compatible provider, include its `--base-url` and `--api-kind`. |
| `credential ID has no value yet` | A header or a server uses a credential that was declared without a value. Set it with `lightspeed credential replace ID`. |
| The provider works, but a model is missing from the list | Check that the key can use the model, then name the model yourself. `lightspeed model list --all` also shows models that the catalog hides. |
| Authentication fails although a shared vault has a valid key | The universe has its own provider with the same ID, which comes first. |
| A compatible service cannot be reached | Test the address from the runtime's network, and check the API path. |
| The provider refuses tools or parameters | Leave optional settings unset and grant fewer tools. Some Anthropic models refuse a forced tool choice. |
| The provider refuses a request after a model switch | Switch back to the earlier model, or start a new session. |
| A changed profile has no effect on a session | The session stays on the revision that it started with. Move it to the new one, or let it follow. See [Profiles and instructions](profiles-and-instructions.md#change-it-later). |
