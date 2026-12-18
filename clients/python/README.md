# Lightspeed Python SDK

The Python SDK is a typed, async client for the Lightspeed API. A session
holds your conversation with an agent. To give the agent a task, you start
a run in that session. You can follow its messages and tool calls as it
works, or wait for its reply and send a follow-up in the same session.

## Install

With Python 3.12 or newer, install the SDK from PyPI.

```bash
python -m pip install lightspeed-ai-sdk
```

## Connect

Use your Lightspeed deployment URL and the UUID or handle of the universe
where you want to work. Choose a universe with an agent model set up for
new sessions.

To get a personal API key, open the account menu in Lightspeed and choose
**Settings → API keys → New key**. Copy the secret when it appears and use it
for `LIGHTSPEED_API_TOKEN` below. [API key guide](https://ls.bot/docs/access-and-security/api-keys-and-service-access/#create-a-platform-api-key)

```bash
export LIGHTSPEED_API_URL="https://lightspeed.example"
export LIGHTSPEED_API_TOKEN="your-token"
export LIGHTSPEED_UNIVERSE="your-universe"
```

## Run an agent

Save this as `release_notes.py`. The script opens a client, starts a session,
and gives the agent two changes to turn into release notes.

```python
import asyncio
import os

from lightspeed import AsyncLightspeedClient

changes = "Search now includes archived projects. CSV exports keep the column order."
prompt = f"Write one release-note bullet for each change.\n{changes}"


async def main() -> None:
    async with AsyncLightspeedClient(
        os.environ["LIGHTSPEED_API_URL"],
        token=os.environ["LIGHTSPEED_API_TOKEN"],
        universe=os.environ["LIGHTSPEED_UNIVERSE"],
    ) as client:
        started = await client.start_session(display_name="Release notes")
        session_id = started["session"]["id"]
        submitted = await client.start_run(session_id, prompt)
        run_id = submitted["run"]["id"]
        print(f"Session {session_id}, run {run_id}")

        result = await client.await_run(session_id, run_id)
        run = result["run"]
        if run["status"] == "completed":
            print(run.get("outputText") or "Completed without text output")
        else:
            print(run["status"])
            if failure := run.get("failure"):
                print(failure["message"])


asyncio.run(main())
```

Run `python release_notes.py`. The IDs print as soon as Lightspeed accepts the
task. While the agent writes the notes, `await_run` reads the session's events.
When the run finishes, the script prints the draft or the run's status and
failure details. To revise the draft, start another run in the same session
with `await client.start_run(session_id, "Shorten each bullet to one line.")`.
To display the reply as it arrives, [stream the agent's response](#stream-the-agents-response).

### If the script disconnects

Lightspeed executes the run on the server. If you close the script after it
prints the IDs, open a client to the same universe and call
`await client.await_run(session_id, run_id)` again. You can put a time limit
on the wait with `asyncio.timeout` and come back later. To stop the work
itself, call `await client.cancel_run(session_id, run_id)`.

There's a different problem if the connection drops just as you submit the
task. Lightspeed may have accepted it before you received the run ID. For a
release job you'll retry, choose a session ID and a submission ID before the
first request and keep them with the job.

```python
session_id = "release-1.4"
await client.start_session(session_id=session_id, display_name="Release 1.4")
submitted = await client.start_run(session_id, prompt, submission_id="draft-notes")
```

Retry with the same IDs and input. While Lightspeed remembers the submission,
it returns the original run. Lightspeed keeps a bounded number of recent
submissions, so save the run ID once you receive it. Any client with access
to the session can then read the run, including the
[TypeScript SDK](https://github.com/smartcomputer-ai/lightspeed/tree/main/clients/typescript).

### Inspect a run

To see how the agent arrived at its answer, pass the run to `run_timeline`.
It puts messages in order and pairs each tool call with its result.

```python
from lightspeed import run_timeline

run = (await client.read_run(session_id, run_id))["run"]
for item in run_timeline(run):
    if item["type"] == "message":
        print(item["role"], item["entry"].get("text"))
    elif item["type"] == "tool":
        print(item["name"], item["resultEntry"])
```

To report progress as the run happens, pass an `on_event` callback to
`await_run`. It receives events for that run. The returned `result["cursor"]`
marks how far the client read in the session. Pass it as `after` on the next
wait in the same session to continue from there.

<a id="follow-a-session-live"></a>

## Stream the agent's response

Use `client.follow_session(session_id)` to stream the agent's response as it
writes. Each update contains the current drafts and any newly committed
events. When a message is committed, the same update adds the event and
removes its draft. Render both together so the reader sees the message once.

```python
transcript = []
async for frame in client.follow_session(session_id):
    transcript.extend(frame.events)
    render(transcript, frame.state.drafts)
```

Here `render` is your UI's drawing function. The SDK reconnects after a
transient failure and rebuilds the drafts. To resume after closing the UI,
save `frame.state.cursor` with the transcript and pass it as `after` when you
open the stream again. To page through committed history, use `read_events`.

## Connection options

Use a Platform API key with your Platform URL, or a runtime token with a
direct runtime URL. Through Platform, a personal key acts as you and a
service-user key acts as that service user. Platform checks the permissions
of that identity and any restrictions on the key. It also supplies the actor,
so omit `actor` from the client.

### Connect with a saved login

If you've already signed in with the Lightspeed CLI and selected a universe,
a local script can reuse that connection. It gets the endpoint, credential,
and selections together, and the SDK renews a CLI login while it's valid.
Omit the name to use the CLI's current connection.
[Connect to Platform with the CLI](https://ls.bot/docs/using-lightspeed/cli/#connect-to-platform)

```python
async with await AsyncLightspeedClient.from_connection("work") as client:
    sessions = await client.list_sessions()
    for session in sessions.get("sessions", []):
        print(session["id"])
```

### Connect directly to the runtime

A runtime token can call every method in every universe, including reading
private sessions, so keep it on your server.

For a trusted service calling the runtime on behalf of several users, check each
user's access in the service. You can then use `client.with_actor(user_id)`
to record which user requested the work.

## Call other operations

Runtime helpers take target IDs as positional arguments and options as
Python keywords. You can also call an operation by its API name. These two
calls read the same session with up to five recent runs.

```python
session = await client.read_session(session_id, run_limit=5)
session = await client.call("session/read", {"sessionId": session_id, "runLimit": 5})
```

Both return ordinary dictionaries typed with `TypedDict`. Response keys keep
the API's spelling, such as `outputText`. Use `.get()` for optional fields.
The runtime types live in `lightspeed.types`.

For Platform operations such as listing organizations or creating a universe,
use `client.platform`. Its helpers take a single dictionary with API field
names. For example, `await client.platform.read_organization({"organizationId": org_id})`
reads the organization you specify. The types live in `lightspeed.platform_types`.

A structured error from the API raises `LightspeedApiError`. Its `kind`
identifies the problem (for example, `notFound`), and `payload` holds the
server's explanation. A network failure or an unusable response raises
`LightspeedTransportError`. Its `transient` flag tells you whether the
request may succeed on retry.

### Transfer files

A blob reference identifies stored bytes by their contents. Use `put_blob`
for text or bytes already in memory. Given a reference from a tool result,
`read_blob_text` decodes UTF-8 and `read_blob_bytes` returns the original bytes.

For a file on disk, `await client.upload_file(path)` uploads it in parts and
returns its `blobRef` and byte count. If the transfer is interrupted, run it
again with the same file. The SDK checks which parts Lightspeed already has
and sends the missing ones.

Use `client.open_download("blobs/read", {"blobRef": ref}, offset=offset)` as
an async context manager to resume a download. Append to the local file only
when the response is HTTP 206 and its `Content-Range` starts at the requested
offset. An HTTP 200 response contains the file from byte zero.

## Write workflow code

Suppose the release notes need a review before they go out. A Lightspeed tool
can hand that work to a Temporal workflow. The workflow receives a reference
to the review arguments. Your activity reads the arguments, performs the
review, and stores the result. The workflow then sends the result reference
back to the waiting session.

The example below implements the workflow for the `request-review` tool.
Register the workflow and your `review_release` activity with your Temporal
worker. Import `lightspeed.workflow` and `lightspeed.workflow_types` as
pass-throughs in Temporal's Python sandbox. The tool definition, worker
setup, and reply protocol are in the [workflow tools guide](https://ls.bot/docs/integrating-and-extending/workflow-tools/#implement-the-started-workflow).

<details>
<summary>Python implementation of the release review workflow</summary>

```python
from datetime import timedelta

from temporalio import workflow
from temporalio.exceptions import ApplicationError

with workflow.unsafe.imports_passed_through():
    from lightspeed.workflow import (
        DELIVER_EMISSION_SIGNAL,
        REPLY_COMPLETION_KEY,
        WORKFLOW_TOOL_RECOVERY_QUERY,
        reply_promise_id,
        source_resolution_envelope,
    )
    from lightspeed.workflow_types import (
        PromiseResolution,
        WorkflowToolRecoveryResult,
        WorkflowToolStartArgs,
    )


@workflow.defn
class ReleaseReviewWorkflow:
    def __init__(self) -> None:
        self.resolutions: dict[str, PromiseResolution] = {}

    @workflow.query(name=WORKFLOW_TOOL_RECOVERY_QUERY)
    def recovery(self) -> WorkflowToolRecoveryResult:
        return {"resolutions": self.resolutions}

    @workflow.run
    async def run(self, args: WorkflowToolStartArgs) -> WorkflowToolRecoveryResult:
        invocation = args["invocation"]
        workflow_id = f"{args['universe_id']}/{args['execution_id']}"
        if (
            workflow.info().workflow_id != workflow_id
            or args["universe_id"] != invocation["session_universe_id"]
            or invocation["workflow_tool_id"] != "request-review"
            or invocation["semantic_type"] != "release.review.v1"
            or invocation["schema_revision"] != 1
        ):
            raise ApplicationError("Unexpected review invocation", non_retryable=True)
        promise_id = reply_promise_id(invocation)

        result_ref: str = await workflow.execute_activity(
            "review_release",
            {
                "universe_id": args["universe_id"],
                "arguments_ref": invocation["arguments_ref"],
                "invocation_id": invocation["invocation_id"],
            },
            start_to_close_timeout=timedelta(minutes=2),
        )
        resolution: PromiseResolution = {"kind": "resolved", "payload_ref": result_ref}
        self.resolutions[REPLY_COMPLETION_KEY] = resolution

        reply = source_resolution_envelope(
            universe_id=args["universe_id"],
            producer_workflow_id=workflow_id,
            holder_workflow_id=args["holder_workflow_id"],
            promise_id=promise_id,
            resolution=resolution,
        )
        holder = workflow.get_external_workflow_handle(args["holder_workflow_id"])
        await holder.signal(DELIVER_EMISSION_SIGNAL, reply)
        return {"resolutions": self.resolutions}
```

</details>

The workflow saves the resolution under its completion key before sending the
signal. If the workflow finishes successfully and the signal is missed,
Lightspeed can recover the same reply through the workflow's recovery query.

## API reference

In a Python shell, `help(AsyncLightspeedClient.read_session)` shows the
helper's signature and explains its arguments.
For routes, request fields, and access requirements, see the
[HTTP API reference](https://ls.bot/docs/reference/api/).

<details>
<summary>Python helpers by area</summary>

<!-- BEGIN GENERATED HELPERS -->
| Runtime area | Named helpers |
| --- | --- |
| Connection | `initialize` |
| Session | `start_session`, `read_session`, `list_sessions`, `rename_session`, `put_session_metadata`, `get_session_config_options`, `put_session_config`, `share_session`, `unshare_session`, `restart_session`, `close_session`, `delete_session`, `list_runs`, `read_run`, `cancel_run`, `respond_interactions`, `append_context`, `compact_context`, `apply_profile`, `list_session_skills`, `activate_environment`, `deactivate_environment`, `put_session_retention`, `remove_context`, `replace_context`, `follow_session`, `start_run`, `steer_run`, `read_events` |
| Profiles | `create_profile`, `read_profile`, `list_profiles`, `put_profile`, `delete_profile` |
| Models | `list_models`, `read_model_defaults`, `put_model_defaults` |
| Environments | `create_environment`, `read_environment`, `list_environment_agents`, `list_environments`, `close_environment`, `list_environment_templates`, `bind_environment_credential`, `list_environment_credentials`, `unbind_environment_credential`, `update_environment`, `create_external_environment`, `put_registered_environment`, `release_registered_environment`, `put_environment_ingress`, `put_environment_power`, `list_available_environment_providers`, `read_available_environment_provider`, `read_environment_template`, `create_environment_jobs`, `read_environment_jobs`, `cancel_environment_jobs`, `create_environment_registration_key`, `put_environment_registration_key`, `read_environment_registration_key`, `list_environment_registration_keys`, `update_environment_registration_key`, `rotate_environment_registration_key`, `revoke_environment_registration_key` |
| Vfs | `create_workspace`, `read_workspace`, `list_workspaces`, `delete_workspace`, `read_workspace_file`, `commit_snapshot`, `read_snapshot`, `update_workspace` |
| Mcp | `read_mcp_server`, `list_mcp_servers`, `put_mcp_server`, `discover_mcp_server_tools`, `delete_mcp_server` |
| Bots | `read_bot`, `list_bots`, `list_bot_events`, `admit_bot_event`, `create_bot`, `put_bot`, `close_bot`, `delete_bot`, `read_bot_state`, `rotate_bot_session`, `put_bot_trigger`, `read_bot_trigger`, `list_bot_triggers`, `read_bot_trigger_secrets`, `delete_bot_trigger`, `replay_bot_event`, `read_bot_event`, `test_bot_filter` |
| Transcriptions | `start_transcription`, `read_transcription`, `cancel_transcription` |
| Blobs | `put_blobs`, `has_blobs`, `compose_blob`, `read_blob_bytes`, `upload_blob` |
| Vaults | `list_universe_vaults` |
| Credentials | `lease_credential`, `create_credential`, `list_credentials`, `read_credential`, `put_credential`, `revoke_credential` |
| Providers | `create_provider`, `list_providers`, `read_provider`, `put_provider`, `delete_provider`, `list_provider_installations`, `connect_provider_installation` |
| Deployment | `list_deleted_universes`, `list_deleted_sessions`, `purge_session`, `list_deployment_environment_provider_bindings`, `copy_blobs`, `copy_vfs_snapshot`, `create_universe`, `list_universes`, `read_universe`, `put_universe_configuration`, `put_universe_expiry`, `put_universe_handle`, `delete_universe`, `put_universe_vaults`, `create_vault`, `list_vaults`, `read_vault`, `put_vault`, `delete_vault`, `put_environment_provider`, `list_environment_providers`, `read_environment_provider`, `delete_environment_provider`, `put_universe_environment_provider_binding`, `replace_universe_environment_provider_bindings`, `delete_universe_environment_provider_binding`, `read_model_catalog` |
| Universe | `watch` |

| Native Platform area | `client.platform` helpers |
| --- | --- |
| Session | `read_current_session`, `revoke_current_session` |
| Credentials | `list_personal_api_keys`, `create_personal_api_key`, `replace_personal_api_key`, `revoke_personal_api_key` |
| Organizations | `list_organization_api_keys`, `put_organization_app`, `list_organization_apps`, `create_organization_app`, `read_organization_app`, `update_organization_app`, `rotate_organization_app_secret`, `delete_organization_app`, `list_organizations`, `enroll_organization`, `create_organization`, `ensure_personal_organization`, `read_organization`, `update_organization`, `list_organization_members`, `put_organization_member`, `remove_organization_member`, `list_service_users`, `create_service_user`, `update_service_user` |
| Service-Users | `list_service_user_api_keys`, `create_service_user_api_key`, `replace_service_user_api_key`, `put_service_user_api_key`, `revoke_service_user_api_key`, `list_federated_credentials`, `put_federated_credential`, `delete_federated_credential` |
| Users | `list_platform_users`, `get_platform_user`, `put_platform_user`, `reset_platform_user_identity`, `suspend_platform_user`, `restore_platform_user` |
| Settings | `list_platform_settings`, `put_platform_setting` |
| Universes | `adopt_universe`, `create_universe`, `update_universe`, `list_universe_grants`, `put_universe_grant`, `remove_universe_grant`, `read_platform_universe`, `read_universe_access_policy`, `put_universe_access_policy`, `read_universe_environment_provider_choices`, `put_universe_environment_provider_choices`, `read_universe_vault_choices`, `put_universe_vault_choices`, `read_universe_templates`, `put_universe_templates`, `apply_universe_templates`, `read_universe_document`, `put_universe_document`, `delete_universe_document` |
| Environment-Providers | `list_environment_provider_rules`, `read_environment_provider_rules`, `put_environment_provider_rules` |
| Vaults | `list_vault_rules`, `read_vault_rules`, `put_vault_rules` |
| Templates | `list_templates`, `read_template`, `put_template`, `delete_template`, `apply_template` |
<!-- END GENERATED HELPERS -->

</details>

## Install a specific release

The SDK's types follow the Lightspeed release. Pin `lightspeed-ai-sdk` to your
deployment's version in your application's dependencies. For a release that
predates the PyPI package, install from its Git tag and use the import shown
in that tag's README.

```bash
python -m pip install "git+https://github.com/smartcomputer-ai/lightspeed@v<release-version>#subdirectory=clients/python"
```

## Develop this package

With uv and Node.js installed, run the package checks from `clients/python`.

```bash
uv sync --locked
uv run python scripts/generate.py --check
uv run mypy
uv run pytest
```

When a contract changes, run `uv run python scripts/generate.py` to update the
Python types, helpers, and reference tables. See the [contract guide](https://ls.bot/docs/development/changing-contracts/#regenerate-the-public-api-and-consumers).

The [cross-SDK test instructions](https://github.com/smartcomputer-ai/lightspeed/blob/main/platform/README.md#testing--visual-tests)
cover running Python and TypeScript against a local Platform deployment. The
test revokes the credentials it exercises, so create dedicated fixtures for
each run.

## License

Apache-2.0
