# Extend tools and model providers

Lightspeed can connect to an external tool or model service through a configured
endpoint. A new built-in tool or model wire protocol requires runtime code.
Start with the extension path that fits the work:

| Requirement | Extension path |
| --- | --- |
| Call an external service through ordinary tool requests | Register an MCP server on the runtime path and grant it to the profile/session. |
| Start or coordinate durable external work | Declare a workflow tool and run its receiver or execution on a custom worker. |
| Add a built-in runtime capability | Implement and register a compiled tool, including its admission and execution paths. |
| Use another service speaking Responses or Chat Completions | Configure an OpenAI-compatible provider connection and select its model route. |
| Support another model wire protocol | Implement a native client and request materializer, then add its API kind to the runtime. |

The runtime has no general plugin-directory loader or public API for installing
an arbitrary Rust handler. A compiled extension becomes part of a new runtime
build. MCP and [workflow tools](workflow-tools.md) let an implementation run
in its own service or worker.

## Add an external tool through MCP

An MCP server on the runtime path is the usual starting point for an external
request/reply tool. Lightspeed handles discovery, tool admission, credentials, and execution
through the stored server connection. The session or profile must also grant
the MCP feature and select the server; registering an endpoint does not expose
its tools to every agent.

Runtime execution, the default, supports the existing Responses, Chat Completions, and
Anthropic Messages routes. Provider-hosted MCP has different reachability and
capability constraints. Test discovery, one valid
call, an argument error, and the expected approval behavior. For private
endpoints, both the record and the deployment network allowlist must permit
access. See [Tools and MCP](../using-lightspeed/tools-and-mcp.md).

If the service owns work that must outlive a request or coordinate durable
steps, use the workflow-tool contract. Its declared receiver and completion
policy let the session track the work without adding a feature-specific
transport to the stable session worker.

## Add a compiled tool

A compiled tool needs more than a function that performs the operation.
Lightspeed must know its stable identity, how to expose it to the selected
model API, which sessions may call it, and how to execute it safely under
retry and cancellation.

The [web-fetch implementation](../../../crates/tools/src/web/fetch.rs)
illustrates a small complete tool: typed arguments and output, a function
definition and input schema, argument decoding, bounded effectful execution,
and both structured output and model-visible text. Follow that separation
when adding an operation such as a release artifact validator.

The main implementation steps are:

1. Define a durable logical tool ID, input schema, output shape, and execution
   policy. Decide whether the operation reads, mutates, or starts external work.
2. Add definition registration and resolution so the model-facing function
   maps back to that logical tool and its binding.
3. Implement the operation in an effectful adapter. Return structured results
   and an appropriate model-visible representation; bound inputs and output.
4. Add the hosted dispatch path and derive availability from explicit session
   capability grants. Verify that removing the grant removes the installed tool.
5. Test admission, execution, errors, cancellation/retry behavior, and each
   supported provider-facing representation before building the release.

These code locations explain how the existing paths fit together:

| Source | Responsibility |
| --- | --- |
| [Tool definitions](../../../crates/tools/src/definitions.rs) | Register and resolve stable logical identities, function definitions, and bindings. |
| [Toolset](../../../crates/tools/src/toolset.rs) | Construct the selected tool surface and provider-specific presentation. |
| [Tool runtime interfaces](../../../crates/tools/src/runtime/mod.rs) | Typed invocation/output helpers and runtime contracts. |
| [Inline dispatch](../../../crates/tools/src/runtime/inline.rs) | Execute supported compiled operations with the correct context. |
| [Session tool preparation](../../../crates/temporal-runtime/src/gateway/service/session_preparation.rs) | Materialize the desired tools from session capabilities and current registry records. |
| [Workflow preparation](../../../crates/temporal-workflow/src/workflows/session/preparation.rs) | Order preparation and publish tool changes at safe session boundaries. |
| [Hosted tool execution](../../../crates/temporal-runtime/src/worker/session_tools.rs) | Assemble runtime adapters for session tool batches. |

The provider-facing function name is not necessarily the logical ID. Existing
tool presentations differ by model API, and returned model calls must resolve
back to the admitted registry entry. Test both the rendered definition and
the reverse mapping. A model inventing a plausible function name does not
grant access to an operation that was not installed.

Keep VFS and machine operations in their respective contexts. A VFS tool uses
workspace storage; an environment tool uses the selected environment's
filesystem and processes. Avoid making an adapter silently copy files
or execute on the runtime host because its intended context is missing.

<a id="decide-retry-behavior-explicitly"></a>

### Design for retries

Tool execution policy includes an execution class and whether the operation
is retry-safe. Those are trusted implementation facts, not fields the model
can use to authorize its own retries. Read operations may be safe to repeat;
creating a process or mutating a remote system needs downstream idempotency
before automatic repetition is appropriate.

Design the domain operation around a stable idempotency key when retries are
necessary. Cancellation can stop waiting or interrupt an activity without
undoing effects already completed. Return enough structured information for
the caller to reconcile an ambiguous outcome.

The deterministic harness records facts and emits intents; it performs no
network, shell, filesystem, database, or workflow I/O. If a new capability
requires reducer-visible state or branching, keep that state provider-neutral
and add replay coverage. A tool that can use existing execution semantics
does not need a new harness-specific transport.

## Configure another compatible model service

For a service that implements an existing OpenAI-style API, configure an
endpoint. Its provider record supplies the connection and credentials.
The session selects the provider ID, API kind, and model name. On Platform,
use a caller with `configureResource` in the universe and permission to call
`providers/create`.

These parameters register a loopback service that needs no credential in the
universe's own vault, which `vault` names by the universe's UUID. On a direct
runtime connection, a shared vault's handle in `vault` registers it for every
universe attached to that vault instead.

```json
{
  "vault": "<universe UUID>",
  "providerId": "local-models",
  "displayName": "Local models",
  "config": {
    "type": "modelEndpoint",
    "endpoint": {
      "baseUrl": "http://127.0.0.1:11434/v1",
      "apiKinds": ["openai:completions"]
    }
  }
}
```

Register the provider as `local-models` or `model:local-models`. Both
spellings address the same credential record. Use the registry ID returned
by the API, `model:local-models`, for generic provider reads and deletes.

Select the provider in a session or profile with its model provider ID,
`local-models`.

```json
{
  "model": {
    "providerId": "local-models",
    "apiKind": "openai:completions",
    "model": "<installed-model-id>"
  }
}
```

Replace the model placeholder with one served by the endpoint. Loopback refers
to the host or container of the process making the request. Gateway model
discovery and worker generation can originate from different processes, so
both need the intended route.

The base URL includes the API path when the service requires it. The client
appends the appropriate Responses or Chat Completions path. Hosted endpoint
validation requires HTTPS except for loopback and rejects embedded credentials,
queries, and fragments. Each extra header is a tagged value: `{"type":
"literal", "value": "..."}` for a plain setting that reads return, or
`{"type": "credential", "credentialId": "..."}` for the token of a static-token
credential, which the runtime resolves for each request and never returns.
`api-key`, `x-api-key`, and `proxy-authorization` accept only the credential
form. Extra headers cannot replace `Authorization` or the transport's own
headers. This is the `RequestHeader` type of the API, which the `headers` of
an MCP server use as well.

For an authenticated endpoint, use the API's `modelApiKey` configuration and
`secret` field, or configure it through the Platform. Keep the secret out
of endpoint URLs and profile documents. A custom provider needs a stored
connection in the universe or one of its shared vaults. See
[Models and credentials](../using-lightspeed/models-and-credentials.md)
for the UI flow and lookup order.

Lightspeed requests `stream: true` for generation. An endpoint can also
return one JSON response, which works without a live preview. A Chat
Completions stream must report a finish reason for each choice. A Responses
stream must send a terminal response event. If the stream ends early,
Lightspeed retries the whole attempt. Chat Completions requests ask for usage via
`stream_options.include_usage`. Without a usage chunk, Lightspeed records no
usage for that generation.

Compatibility still needs validation. A service can accept one model request
while rejecting tool schemas, media, or reasoning settings. The runtime also
has targeted request adjustments for exact provider IDs such as `deepseek`
and `openrouter`; assigning an arbitrary alias does not select those rules.

## Add a native model integration

A provider ID names a configured connection. An API kind identifies its wire
protocol. Adding another provider ID does not add a new protocol, and a new
wire format requires a coordinated compiled change.

Use the existing implementation layers as the source map:

| Layer | What a native integration supplies |
| --- | --- |
| [Native clients](../../../crates/llm-clients/README.md) | Provider request/response types, transport, streaming where supported, and provider error handling. |
| [Runtime executor](../../../crates/llm-runtime/src/executor.rs) | Generation and compaction adapter implementations and retry classification. |
| [Provider credentials](../../../crates/llm-runtime/src/provider_keys.rs) and [endpoint admission](../../../crates/credentials/src/providers.rs) | Admit supported endpoint/API kinds and resolve the configured connection and credentials at the effectful boundary. |
| [Tool catalog materialization](../../../crates/llm-runtime/src/tool_catalog.rs) | Render admitted tool definitions and map model calls back to their identities. |
| [API route conversion](../../../crates/temporal-runtime/src/gateway/service/api_config.rs) | Validate the public model route against supported kinds. |
| [Hosted adapter assembly](../../../crates/temporal-runtime/src/worker/activities/state.rs) | Register generation and compaction implementations used by workers. |

The compiled `ProviderApiKind` and public/generated consumers must agree with
the new kind. Custom endpoint admission currently permits only Responses and
Chat Completions, so extend endpoint/credential validation where the new kind
needs it. Update model discovery and selection surfaces too, so a route
the UI offers can actually be materialized and executed. Within an existing
kind, a provider-specific request adjustment may be sufficient; avoid adding
a new kind solely for another service endpoint.

Preserve native assistant, tool, and reasoning payloads in CAS. The runtime
loads context and tool definitions, builds the provider request, sends it,
stores native output, and returns only the facts the deterministic harness
needs to branch. Endpoints, keys, and transport headers belong outside durable
session state and provider-neutral harness facts.

Define behavior for tool results, multimodal input, usage, prompt caching,
compaction, streaming, and failures. Reject configuration for unsupported
features. Classify provider errors reported in a stream the same way you
would classify their HTTP equivalents. Retry known transient failures.

<a id="regenerate-and-verify-the-changed-boundary"></a>

## Regenerate and verify the integration

If public wire types or method metadata change, regenerate the API contract
and TypeScript consumers through the existing exporters. Do the same for a
workflow-contract change. Never hand-edit generated schemas, clients, or
Configurator tools. The [repository guidance](../../../AGENTS.md#generated-artifacts)
lists the required commands.

For a tool, test rejected arguments, missing grants, bounded output, retry
policy, and provider name mapping. For a model integration, use captured
request/response fixtures to check native payload preservation, tool-call
admission, endpoint selection, credential isolation, and failure classification.
Add harness replay coverage if deterministic behavior changes.

The existing tool-definition, provider-key, catalog-parity, materialization,
and endpoint-override tests provide focused starting points. Use local fixtures
first, then test against the target service with an appropriate test account
and credentials.
