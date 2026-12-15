import json

import httpx
import pytest

from lightspeed import AsyncLightspeedClient, LightspeedApiError, LightspeedTransportError


async def test_native_platform_uses_shared_credentials_and_preserves_path_prefix():
    async def handle(request):
        assert request.method == "POST"
        assert request.url.raw_path == b"/lightspeed/api/v1/platform/organizations/organization%2Fone/universes"
        assert request.headers["authorization"] == "Bearer personal-key"
        assert json.loads(request.content) == {"name": "Sandbox", "protected": False}
        return httpx.Response(200, json={"universe": {"id": "u"}})

    async with httpx.AsyncClient(transport=httpx.MockTransport(handle)) as http:
        async with AsyncLightspeedClient("https://host/lightspeed/api/v1", token="personal-key", http_client=http) as client:
            assert await client.call("platform/universes/create", {"organizationId": "organization/one", "name": "Sandbox", "protected": False}) == {"universe": {"id": "u"}}


async def test_native_platform_refuses_path_traversal_and_preserves_denial():
    calls = []
    async def handle(request):
        calls.append(request)
        return httpx.Response(403, json={"type": "about:blank", "title": "Forbidden", "status": 403, "kind": "forbidden", "detail": "Outside key scope"})

    async with httpx.AsyncClient(transport=httpx.MockTransport(handle)) as http:
        async with AsyncLightspeedClient("https://host/api/v1", http_client=http) as client:
            with pytest.raises(ValueError, match="Invalid path"):
                await client.call("platform/organizations/read", {"organizationId": ".."})
            assert calls == []
            with pytest.raises(LightspeedApiError) as caught:
                await client.call("platform/organizations/read", {"organizationId": "organization"})
            assert caught.value.kind == "forbidden"


async def test_native_helpers_and_unified_call_share_the_same_transport():
    calls = []
    async def handle(request):
        calls.append((request.method, request.url.path, json.loads(request.content) if request.content else None))
        if request.url.path.endswith("/organizations"):
            return httpx.Response(200, json={"organizations": [], "canCreate": True})
        return httpx.Response(200, json={"organization": {"id": "organization"}})
    async with httpx.AsyncClient(transport=httpx.MockTransport(handle)) as http:
        async with AsyncLightspeedClient("https://host/deployment/", http_client=http) as client:
            assert await client.platform.list_organizations() == await client.call("platform/organizations/list")
            await client.platform.read_organization({"organizationId": "organization"})
            assert not hasattr(client, "call_platform")
    assert calls == [("GET", "/deployment/api/v1/platform/organizations", None), ("GET", "/deployment/api/v1/platform/organizations", None), ("GET", "/deployment/api/v1/platform/organizations/organization", None)]


async def test_native_platform_read_sends_its_other_parameters_in_the_query_string():
    calls = []
    async def handle(request):
        calls.append((request.method, request.url.raw_path, request.content))
        return httpx.Response(200, json={"templates": []})
    async with httpx.AsyncClient(transport=httpx.MockTransport(handle)) as http:
        async with AsyncLightspeedClient("https://host/base", http_client=http) as client:
            await client.platform.list_templates({"tag": "team a&b"})
            await client.platform.list_templates()
            await client.call("platform/templates/list", {"tag": None})
    assert calls == [
        ("GET", b"/base/api/v1/platform/templates?tag=team+a%26b", b""),
        ("GET", b"/base/api/v1/platform/templates", b""),
        ("GET", b"/base/api/v1/platform/templates", b""),
    ]


async def test_native_platform_delete_sends_its_options_in_a_json_body():
    calls = []
    async def handle(request):
        calls.append((request.method, request.url.raw_path, json.loads(request.content) if request.content else None))
        return httpx.Response(200, json={})
    async with httpx.AsyncClient(transport=httpx.MockTransport(handle)) as http:
        async with AsyncLightspeedClient("https://host", http_client=http) as client:
            await client.platform.delete_template({"template": "a/b", "dryRun": True})
            await client.platform.delete_template({"template": "a"})
    assert calls == [
        ("DELETE", b"/api/v1/platform/templates/a%2Fb", {"dryRun": True}),
        ("DELETE", b"/api/v1/platform/templates/a", None),
    ]


def _user(user_id):
    return {"id": user_id, "name": user_id, "email": f"{user_id}@example.com", "emailVerified": True, "role": "user",
            "emergencyAdmin": False, "identitySource": "company", "externalId": user_id, "bindingState": "unbound",
            "suspended": False, "identity": None, "expectedIssuer": None, "revision": 0,
            "createdAt": "2026-12-14T00:00:00.000Z", "provisionedAt": None}


async def test_user_provisioning_puts_by_external_id_and_keeps_user_ids_in_change_paths():
    calls = []
    async def handle(request):
        calls.append((request.method, request.url.raw_path, json.loads(request.content) if request.content else None))
        return httpx.Response(200, json={"user": _user("a"), "created": True})
    async with httpx.AsyncClient(transport=httpx.MockTransport(handle)) as http:
        async with AsyncLightspeedClient("https://host/base", token="workload", http_client=http) as client:
            await client.platform.put_platform_user({"externalId": "dir/42", "name": "Ada", "email": "ada@example.com",
                                                     "identity": {"issuer": "https://id.example.com", "subject": "s"}})
            await client.platform.get_platform_user({"externalId": "dir/42"})
            await client.platform.reset_platform_user_identity({"userId": "user/a", "expectedRevision": 2, "reason": "Lost device"})
            await client.platform.suspend_platform_user({"userId": "user/a", "reason": "Left"})
            await client.platform.restore_platform_user({"userId": "user/a", "reason": "Back", "expectedRevision": 3})
    assert calls == [
        ("PUT", b"/base/api/v1/platform/users", {"externalId": "dir/42", "name": "Ada", "email": "ada@example.com",
                                                "identity": {"issuer": "https://id.example.com", "subject": "s"}}),
        ("GET", b"/base/api/v1/platform/users/lookup?externalId=dir%2F42", None),
        ("POST", b"/base/api/v1/platform/users/user%2Fa/reset-identity", {"expectedRevision": 2, "reason": "Lost device"}),
        ("POST", b"/base/api/v1/platform/users/user%2Fa/suspend", {"reason": "Left"}),
        ("POST", b"/base/api/v1/platform/users/user%2Fa/restore", {"reason": "Back", "expectedRevision": 3}),
    ]


async def test_iterating_users_follows_every_page_with_the_same_filter():
    calls = []
    async def handle(request):
        calls.append(request.url.raw_path)
        if request.url.params.get("cursor") == "c1":
            return httpx.Response(200, json={"users": [_user("b")], "nextCursor": None})
        return httpx.Response(200, json={"users": [_user("a")], "nextCursor": "c1"})
    async with httpx.AsyncClient(transport=httpx.MockTransport(handle)) as http:
        async with AsyncLightspeedClient("https://host", http_client=http) as client:
            ids = [user["id"] async for user in client.iterate_platform_users({"status": "active", "limit": 1})]
            with pytest.raises(ValueError, match="omit cursor"):
                async for _ in client.iterate_platform_users({"cursor": "c1"}):
                    pass
    assert ids == ["a", "b"]
    assert calls == [b"/api/v1/platform/users?status=active&limit=1", b"/api/v1/platform/users?status=active&limit=1&cursor=c1"]


async def test_iterating_users_refuses_a_repeated_cursor():
    async def handle(request):
        return httpx.Response(200, json={"users": [], "nextCursor": "same"})
    async with httpx.AsyncClient(transport=httpx.MockTransport(handle)) as http:
        async with AsyncLightspeedClient("https://host", http_client=http) as client:
            with pytest.raises(LightspeedTransportError, match="same user list cursor"):
                async for _ in client.iterate_platform_users():
                    pass
