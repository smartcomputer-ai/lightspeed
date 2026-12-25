"""Requests outside the operation catalog share the client's transport and stay below its API base."""
import json

import httpx
import pytest

from lightspeed import AsyncLightspeedClient, LightspeedApiError, LightspeedTransportError


class Server:
    """Records what reaches the network and answers each request the same way."""

    def __init__(self, *args, **kwargs):
        self.answer = args, kwargs
        self.requests = []

    async def handle(self, request):
        self.requests.append(request)
        args, kwargs = self.answer
        return httpx.Response(*args, **kwargs)

    def client(self, endpoint="https://host", **options):
        http = httpx.AsyncClient(transport=httpx.MockTransport(self.handle), follow_redirects=True)
        return AsyncLightspeedClient(endpoint, http_client=http, **options)


async def test_request_keeps_the_path_prefix_credential_and_encoded_identifiers():
    server = Server(200, json={"items": []})
    client = server.client("https://host/lightspeed/api/v1", token="personal-key", actor="ada")
    assert await client.request("GET", "/example/dir%2F42/items", headers={"x-request-id": "one"}) == {"items": []}
    [request] = server.requests
    assert (request.method, request.url.raw_path, request.content) == ("GET", b"/lightspeed/api/v1/example/dir%2F42/items", b"")
    assert request.headers["authorization"] == "Bearer personal-key"
    assert request.headers["x-lightspeed-actor"] == "ada"
    assert request.headers["accept"] == "application/json"
    assert request.headers["x-request-id"] == "one"


@pytest.mark.parametrize("query, encoded", [
    ({"tag": "team a&b", "limit": 5, "ratio": 0.5, "all": True, "archived": False, "cursor": None}, b"?tag=team+a%26b&limit=5&ratio=0.5&all=true&archived=false"),
    ({"cursor": None}, b""),
    ({}, b""),
    (None, b""),
])
async def test_request_encodes_query_values_and_drops_none(query, encoded):
    server = Server(200, json={})
    await server.client().request("GET", "/example", query=query)
    assert [request.url.raw_path for request in server.requests] == [b"/api/v1/example" + encoded]


async def test_request_refuses_a_query_value_without_one_encoding():
    server = Server(200, json={})
    with pytest.raises(ValueError, match="tags"):
        await server.client().request("GET", "/example", query={"tags": ["a", "b"]})
    assert server.requests == []


@pytest.mark.parametrize("method", ["POST", "PUT", "PATCH", "DELETE"])
@pytest.mark.parametrize("body", [{"dryRun": True}, {}, [], False])
async def test_request_sends_a_json_body(method, body):
    server = Server(200, json={})
    await server.client().request(method, "/example", body=body)
    [request] = server.requests
    assert request.method == method
    assert request.headers["content-type"] == "application/json"
    assert json.loads(request.content) == body


@pytest.mark.parametrize("method", ["GET", "POST", "PUT", "PATCH", "DELETE"])
async def test_request_without_a_body_sends_none(method):
    server = Server(200, json={})
    await server.client().request(method, "/example")
    [request] = server.requests
    assert request.content == b""
    assert "content-type" not in request.headers


async def test_an_empty_response_is_none():
    assert await Server(204).client().request("DELETE", "/example") is None


@pytest.mark.parametrize("path", [
    "", "example", "https://other.test/example", "/", "//other.test/example", "/example/", "/example//items",
    "/example?tag=a", "/example#items", "/example\\items", "/example items", "/example\u00a0items",
    "/example\n", "/example\x00", "/example\x7f", "/example\x85",
    "/.", "/..", "/example/.", "/example/../items", "/example/%2e", "/example/%2E%2e/items", "/example/.%2e", "/example/%2E./items",
])
async def test_request_refuses_paths_that_could_leave_the_api_base(path):
    server = Server(200, json={})
    with pytest.raises(ValueError, match="path"):
        await server.client().request("GET", path)
    assert server.requests == []


@pytest.mark.parametrize("path", ["/...", "/.example", "/example..", "/%2Fexample", "/%252e%252e", "/example:run@1"])
async def test_request_accepts_unusual_segments_unchanged(path):
    server = Server(200, json={})
    await server.client().request("GET", path)
    assert [request.url.raw_path for request in server.requests] == [b"/api/v1" + path.encode()]


async def test_request_refuses_a_get_body_and_unsupported_methods():
    server = Server(200, json={})
    client = server.client()
    with pytest.raises(ValueError, match="no body"):
        await client.request("GET", "/example", body={})
    for method in ("get", "HEAD"):
        with pytest.raises(ValueError, match="method"):
            await client.request(method, "/example")
    assert server.requests == []


async def test_request_cannot_override_the_universe_by_header():
    server = Server(200, json={})
    with pytest.raises(ValueError, match="universe"):
        await server.client().request("GET", "/example", headers={"x-lightspeed-universe": "other"})
    assert server.requests == []


async def test_request_preserves_a_structured_denial():
    problem = {"type": "about:blank", "title": "Forbidden", "status": 403, "kind": "forbidden", "detail": "Outside key scope"}
    with pytest.raises(LightspeedApiError) as caught:
        await Server(403, json=problem).client().request("GET", "/example")
    assert (caught.value.kind, caught.value.status, caught.value.payload) == ("forbidden", 403, problem)


@pytest.mark.parametrize("status, transient", [(200, False), (404, False), (503, True)])
async def test_request_reports_an_unusable_response(status, transient):
    with pytest.raises(LightspeedTransportError) as caught:
        await Server(status, text="<html>").client().request("GET", "/example")
    assert (caught.value.status, caught.value.body, caught.value.transient) == (status, "<html>", transient)


async def test_request_reports_a_network_failure():
    async def fail(request):
        raise httpx.ConnectError("refused", request=request)
    async with httpx.AsyncClient(transport=httpx.MockTransport(fail)) as http:
        with pytest.raises(LightspeedTransportError) as caught:
            await AsyncLightspeedClient("https://host", http_client=http).request("POST", "/example", body={})
    assert caught.value.transient
    assert isinstance(caught.value.__cause__, httpx.ConnectError)


async def test_request_refuses_a_redirect_before_accepting_a_renewed_token():
    server = Server(307, headers={"location": "https://other.test/steal", "set-auth-token": "renewed"})
    client = server.client(token="secret")
    accepted = []
    async def accept(request, response):
        accepted.append(response.headers["set-auth-token"])
    client._response_hook = accept
    with pytest.raises(LightspeedTransportError, match="redirect"):
        await client.request("GET", "/example")
    assert [request.url.host for request in server.requests] == ["host"]
    assert accepted == []
