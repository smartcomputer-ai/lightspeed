# Models and credentials

Each session selects a model through three values: a provider ID, an API kind,
and a model name. Together they tell Lightspeed where and how to make model
requests. Credentials are stored separately, so a profile can refer to a
provider without containing its API key.

For example, `openai` identifies the built-in OpenAI connection, while
`openai:responses` selects the Responses wire format. The model name selects
a model available on that connection. An OpenAI-compatible service can use
the same wire format under its own provider ID and endpoint.

Provider connections belong to a universe or to a shared vault attached to
it. Use Operator or Owner access to configure a universe's providers on the
**Models** page. Once connected, select the model in a
[profile](profiles-and-instructions.md) or session setup.

## Connect OpenAI or Anthropic

1. Open **Models → Add provider**.
2. Choose **OpenAI (API key)** or **Anthropic (API key)**.
3. Enter the provider API key and choose **Save key**.
4. Check **Available models**, then choose **Done**.
5. Open a profile and select one of those models under **Model configuration
   → Model**. Save the profile and create a new session from it.

![Add model provider dialog offering OpenAI and Anthropic API keys and an OpenAI-compatible provider.](../images/model-providers.png)

*The demo's provider catalogue lists the connections session models can use.*

Run a small task to verify that generation works. Then test one capability the
profile actually needs, such as reading a workspace file. Model discovery
confirms that a model is selectable; it does not prove that every tool,
generation setting, or media input works with that model.

## Connect an OpenAI-compatible provider

Compatible providers let Lightspeed use a service implementing OpenAI-style
Responses, Chat Completions, or Audio Transcriptions endpoints. Compatibility
describes the request format; individual services and models can support
different features.

Open **Models → Add provider → OpenAI-compatible
provider**. Choose a **Provider** preset for DeepSeek, OpenRouter, Ollama, or
vLLM, or choose **Custom provider**. Configure:

| Field | What to enter |
| --- | --- |
| Custom provider ID | For a custom provider, a stable identifier used by model selections. Presets supply their IDs automatically; `deepseek` and `openrouter` select the corresponding compatibility rules. |
| Base URL | The API base URL advertised by the service, including its API path when required. |
| API key (optional) | The service's key, or leave it empty for an endpoint that does not require authentication. |
| API kinds | The endpoints the service actually implements: Chat Completions, Responses, and/or Audio Transcriptions. The form defaults to Chat Completions. |
| Extra headers | Service-specific headers, if required. Each is either **Plain text** or a **Credential**. |

Choose **Save provider**, check model discovery, and select a model in your
profile. If a provider does not list the model you need, use manual model
selection below.

The base URL must use HTTPS except for loopback addresses. It cannot contain
embedded credentials, a query, or a fragment.

### Extra headers

An extra header is sent with every request to the endpoint, model discovery
included, alongside the API key. Its value comes from one of two sources:

| Source | What is stored | Who can read it |
| --- | --- | --- |
| Plain text | The value, as written. | Everyone who can read the provider: the value is returned with the provider's settings. Use it for settings such as a title or a tenant name. |
| Credential | A reference to a token credential of this universe. | Nobody. The runtime resolves the credential's current token for each request and sends it as the header value, without a prefix. Reading the provider returns only which credential it uses. |

A service that authenticates with a header of its own, such as `api-key` or
`x-api-key`, takes that header as a **Credential**: create a token credential on
the **Credentials** page, then choose it for the header. The names `api-key`,
`x-api-key`, and `proxy-authorization` are refused as plain text, because a
plain value is shown to every reader of the provider.

Only a token credential can supply a header. A credential obtained through a
sign-in flow is refused, and a credential limited to an audience must cover
the endpoint's base URL. The credential does not need to be retrievable: the
runtime attaches it to its own request, and the value never reaches a machine
or a client. Replacing the credential's token takes effect on the next
request; revoking it fails requests to the provider until the header names a
usable credential.

Header names are case-insensitive and stored in lowercase. Extra headers
cannot replace the headers the connection itself owns: `Authorization`, which
carries the API key, and `Host`, `Content-Type`, `Cookie`, `Set-Cookie`,
`Connection`, and `Transfer-Encoding`. An endpoint takes at most 32 headers; a
plain value is 1 to 4,096 printable ASCII characters.

An MCP server's
[request headers](tools-and-mcp.md#authenticate-with-custom-request-headers)
follow the same rules; only the reserved names differ.

The runtime makes these requests. A URL containing `localhost` therefore
refers to the machine or container running that process, not the computer
running your browser. In a deployment with separate gateway and session
workers, both discovery and generation need access to the endpoint from their
respective processes.

When editing an authenticated compatible provider, leave **API key** empty
to keep the current key, or paste a replacement. The field says "Leave empty
to keep the current key".

## Set a key a provider is waiting for

A model provider can exist without its API key, for example when a
[configuration document](../deployment/configuration-as-code.md#leave-a-value-to-the-ui)
declares it and leaves the key to be set in the web app. On **Models**, such
a provider is marked **No API key yet**, and a callout at the top reads
"N model providers need an API key". For Operators and Owners, the **Models**
item in the sidebar shows the count.

Choose **Set key** in the callout or on the provider, paste the key, and save.
The provider keeps its display name and endpoint. Until a key is set, model
pickers do not offer its models, model discovery reports its credential as
`missing`, and runs that use it fail with
`model provider ID has no API key yet; set it under Models`. A provider with
the same ID in a shared vault is not used instead.

From the CLI, `lightspeed model provider list` shows such a provider as
`active (no API key)`. `lightspeed model provider put ID` with an API key
source sets the key and declares the provider's other settings too.

## Select the route explicitly

The model picker normally presents a single choice for a model even if the
provider advertises it through two API kinds. It prefers Responses when both
are available. Choose **Enter model manually** to specify the full route:

| Field | Meaning |
| --- | --- |
| **Provider id** | The universe connection to use, such as `openai`, `anthropic`, or a compatible provider ID. |
| **API kind** | `openai:responses`, `openai:completions`, or `anthropic:messages`, as supported by that connection. |
| **Model** | The exact model identifier accepted by the provider. |

Use manual entry when discovery omits a supported model, or when you need
Chat Completions instead of the picker's preferred Responses route. Select
an API kind implemented by that provider.

For an existing session, change model settings only while it is idle. Provider
identity and API kind are fixed for that session because its conversation can contain
provider-native state. Any model within that route is allowed. A switch sends the
retained reasoning and compaction state as it is: the provider decides whether the new
model uses it, and if the provider refuses, the run fails with its message and you can
switch back. Create a new session for a different route. A profile change can select
a different route for future sessions.

Leave optional reasoning and generation settings unset until you need them
and have verified the chosen model supports them. A provider can accept a
model name while refusing an incompatible parameter.

<a id="understand-deployment-defaults"></a>

## Choose universe defaults

Under **Models → Defaults**, an Operator or Owner can choose, change, or clear
two independent defaults:

| Default | Used for |
| --- | --- |
| **Agent runs** | New sessions whose setup and profile leave the model unset. |
| **Speech-to-text** | Transcription jobs without an explicit model, including web dictation. |

Choose **Choose model** or **Change**, select a discovered model or enter its
provider, API kind, and model name, then choose **Save default**. Manual models
do not need to appear in discovery. Adding a provider credential alone does
not choose a default.

For a new session, an explicit session model takes precedence over the
profile's model, followed by the universe's **Agent runs** default. If none is
set, creation fails with `modelDefaultUnset`; there is no deployment-wide
default, and Lightspeed does not assume an OpenAI route. An explicit model
works without a universe default.

A [template](../deployment/universe-templates.md) can set these defaults for
many universes. A default it set shows **From template** followed by the
template's name. You can still change it, but the template writes its own
choice again the next time it is applied.

The resolved model is saved in the session. Changing or clearing a default
does not retarget existing sessions or admitted work. Applying
a profile or replacing an existing session's configuration with the model
omitted preserves that session's current model. Other configuration fields
retain their replacement semantics.

The [CLI](cli.md#configure-universe-model-defaults) and
`models/defaults/read` and `models/defaults/put` APIs manage the same defaults.
Updates check a revision; if someone changes the defaults first, reload and
review their selection before saving again.

## Configure speech-to-text

To use web dictation, configure a provider that
supports `openai:audio-transcriptions`, then choose its transcription model
under **Models → Defaults → Speech-to-text**. The built-in OpenAI provider and
compatible endpoints use this protocol. A compatible endpoint uses its saved
URL, headers, and authentication, including an explicitly credentialless
configuration; it does not fall back to OpenAI if that setup fails.

Choose a discovered speech model or enter the exact model name manually.
Some providers omit transcription models from discovery. The speech default
is independent of **Agent runs**, so the conversational model does not need
to accept audio. Setting only a conversational default leaves dictation
unavailable.

The microphone in the [session composer](sessions-and-runs.md#dictate-a-message)
reports why dictation is unavailable. Check the selected speech route and its
credential, browser recording support, microphone permission, and a secure
browser origin.

## Understand shared vaults

A Platform Admin creates shared vaults under **Admin → Platform → Vaults** and
sets, on a vault's page under **Where it applies**, which universes it reaches.
A pipeline can manage them too, as a
[deployment workload](../deployment/configuration.md#manage-shared-vaults-and-templates-from-a-pipeline)
with the `manageVaults` permission. Each rule has one of these scopes:

| Scope | Reaches |
| --- | --- |
| All universes | Every universe the Platform manages. |
| An organization | The universes of that organization. |
| Personal organizations | The universes of every personal organization. |

Each rule is **required** or **offered**. A required vault is attached to every
universe it reaches and cannot be removed there. An offered vault is attached
only when a universe's Owner chooses it under **Settings → General → Shared
vaults**, where they also order and remove their choices. When a vault is both
required and offered for a universe, it is required.

A model provider is looked up by ID in this order, and the first record found
is used:

1. The universe's own providers.
2. Vaults the universe chose, in the order chosen.
3. Required vaults of its organization, then of personal organizations, then
   of all universes. A rule's position orders vaults of the same scope.

If the first record is disabled or has no usable key, the request fails rather
than using a later vault. **Models** shows providers from a shared vault as
read-only.

A universe uses at most seven shared vaults. A change is refused while it would
remove a vault that one of a universe's MCP servers or environment bindings
still uses, or give a universe more than seven; the refusal names those
universes. Deleting a vault removes its rules and detaches it everywhere, with
the same refusal.

Through the API, each vault's credentials and providers are managed under
`/api/v1/vaults/{vault}/…`. A universe's own vault is named by the universe's
UUID, and a shared vault by its UUID or handle.
`GET /api/v1/universes/{universe}/vaults` lists the vaults a universe uses,
in lookup order, with what each holds; it never returns a secret. On the
CLI, `--include-attached` on `credential list` and `model provider list`
shows the shared vaults' entries beside the universe's own.

`LIGHTSPEED_CHAT_PROVIDER` and `LIGHTSPEED_CHAT_MODEL` are retired. The runtime
refuses startup if either is set. Remove them and configure each universe's
model defaults instead. Provider transport settings remain deployment
options, as listed in the
[environment-variable reference](../reference/environment-variables.md).

The API also supports model OAuth records that refer to a suitable stored
credential and audience. The broker refreshes access tokens for those records.
Lightspeed has no model sign-in flow. An integration that obtains the tokens
itself stores them with `credentials/create`, passing the refresh settings in
its `oauth` field; see the
[API reference](../../../crates/api/contract/api-reference.md).

## Check capability compatibility

Model choice affects which tools Lightspeed can expose. Built-in web search
supports Responses and Anthropic Messages; Chat Completions supports page
fetching but not that search feature. Runtime MCP execution works across all
three API kinds, while provider-hosted MCP has additional restrictions.
[Tools and MCP](tools-and-mcp.md) explains those choices.

Media support also depends on the selected model. Connecting a chat account
that accepts an image does not make a text-only model able to interpret it.
Verify the input types used by your actual tasks.

## If model requests fail

| Symptom | What to check |
| --- | --- |
| Creating a session reports `modelDefaultUnset` | Choose the universe's Agent runs default, or select a model in the session or profile. |
| Runtime startup rejects `LIGHTSPEED_CHAT_PROVIDER` or `LIGHTSPEED_CHAT_MODEL` | Remove the retired variables and configure universe defaults through Models or the CLI. |
| The provider connects but the model is missing | Refresh discovery or enter the exact route manually. Confirm that the credential can access that model. |
| A run fails with `model provider ID has no API key yet` | The provider was created without its key. Choose **Set key** on **Models**. See [Set a key a provider is waiting for](#set-a-key-a-provider-is-waiting-for). |
| Authentication fails despite a provider in a shared vault | Check for a universe provider record with the same ID. Disabled or unusable records stop the lookup. |
| A compatible service is unreachable | Test reachability from the gateway and session-worker network, and check the base URL and API path. |
| A request rejects tools or generation parameters | Reduce the setup to the supported capabilities and leave optional parameters unset. Discovery alone does not establish feature compatibility. Some current Anthropic models refuse a forced tool choice. |
| The provider refuses a request after a model switch | The run failed with the provider's message and the session is still open. Switch back to the earlier model, or start a new session on the new one. |
| Updating a profile did not change the current session | Start a new session or update the idle session's setup explicitly. See [Profiles and instructions](profiles-and-instructions.md). |
