from typing import Any, assert_type
from collections.abc import AsyncIterator
from lightspeed import types as Api

from lightspeed import AsyncLightspeedClient
from lightspeed.types import (
    CredentialPutResponse,
    McpServerPutResponse,
    RunReadResponse,
    SessionEventKindViewRunFailed,
    SessionEventView,
    SessionStartResponse,
)


async def use_client(client: AsyncLightspeedClient) -> None:
    assert_type(await client.steer_run("s", "1", "more", enqueue_if_finished=True), Api.RunSteerResponse)
    assert_type(await client.steer_run("s", "1", queued_run_id="2"), Api.RunSteerResponse)
    assert_type(await client.start_session(display_name="SDK", delete_after_close_ms=None), SessionStartResponse)
    assert_type(await client.call("session/runs/read", {"sessionId": "s", "runId": "r"}), RunReadResponse)


async def configure_mcp_server(client: AsyncLightspeedClient) -> None:
    assert_type(
        await client.call("mcp/servers/put", {
            "server": {
                "serverId": "example",
                "serverUrl": "https://mcp.example.test/mcp",
                "defaultServerLabel": "Example",
                "headers": {
                    "X-Workspace": {"type": "literal", "value": "demo"},
                    "Authorization": {"type": "credential", "credentialId": "credential"},
                },
            },
        }),
        McpServerPutResponse,
    )
    assert_type(
        await client.call("credentials/put", {"vault": "vault", "credentialId": "credential", "secret": "fixture-token"}),
        CredentialPutResponse,
    )


async def set_variables(client: AsyncLightspeedClient) -> None:
    # A field whose name is a Python keyword stays usable as a key.
    key_file: Api.EnvironmentVariableInput = {"source": {"type": "credential", "credentialId": "deploy-key"}, "as": "file"}
    assert_type(await client.put_environment_variables("machine", variables={"SSH_KEY_FILE": key_file}, create_only=True), Api.EnvironmentVariablePutResponse)


def failure_message(event: SessionEventView) -> str | None:
    kind = event["kind"]
    if kind["type"] == "runFailed":
        assert_type(kind, SessionEventKindViewRunFailed)
        return kind["message"]
    return None


async def typed_discovery(client: AsyncLightspeedClient) -> None:
    assert_type(await client.initialize(), Api.ConnectionResponse)
    assert_type(await client.call("initialize"), Api.ConnectionResponse)
    assert_type(await AsyncLightspeedClient.from_connection("work", universe="universe"), AsyncLightspeedClient)


async def request_outside_the_catalog(client: AsyncLightspeedClient) -> None:
    assert_type(await client.request("GET", "/example/items", query={"tag": "a", "limit": 5, "all": True, "cursor": None}), Any)
    assert_type(await client.request("POST", "/example/items", body={"name": "Example"}, headers={"x-request-id": "1"}), Any)
    await client.request("HEAD", "/example/items")  # type: ignore[arg-type]


async def complete_named_helper_types(
    client: AsyncLightspeedClient,
    source: Api.RunStartSource,
    bot: Api.BotInput,
    provider: Api.CredentialProviderConfigInput,
    stream: AsyncIterator[bytes],
) -> None:
    assert_type(await client.list_universes(metadata={"team": "build"}), Api.DeploymentUniverseListResponse)
    assert_type(await client.create_universe("uuid", protected=True), Api.DeploymentUniverseCreateResponse)
    assert_type(await client.put_universe_configuration("uuid", protected=False, display_name=None), Api.DeploymentUniverseReadResponse)
    assert_type(await client.put_universe_expiry("uuid", expires_at_ms=None), Api.DeploymentUniverseReadResponse)
    assert_type(await client.put_environment_provider("provider", controller_endpoint="https://controller.example"), Api.DeploymentEnvironmentProviderPutResponse)
    assert_type(await client.list_environment_registration_keys(), Api.EnvironmentRegistrationKeyListResponse)
    assert_type(await client.put_credential("vault", "credential", secret="token", expires_at_ms=None), Api.CredentialPutResponse)
    assert_type(await client.put_provider("vault", "provider", config=provider), Api.CredentialProviderPutResponse)
    assert_type(await client.create_bot(bot=bot), Api.BotCreateResponse)
    assert_type(await client.read_bot_event("bot", seq=4), Api.BotEventReadResponse)
    assert_type(await client.list_universe_vaults(), Api.UniverseVaultListResponse)
    assert_type(await client.start_run("session", source, notify_on_terminal={"token": "terminal"}), Api.RunStartResponse)
    assert_type(await client.read_events("session", direction="backward", before={"seq": 5}), Api.SessionEventsReadResponse)
    assert_type(await client.upload_blob("sha256:blob", stream, content_length=3), Api.BlobPutResult)
    assert_type(await client.read_workspace_file("workspace", "/file"), bytes)
    assert_type(await client.read_blob_bytes("sha256:blob"), bytes)
    assert_type(client.watch(), AsyncIterator[Api.AgentNotification])
