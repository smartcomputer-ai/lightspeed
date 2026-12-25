"""A stateful stdio MCP server for tests.

It counts calls in its process, so a reply shows whether the process that
answered still holds what earlier calls left. It refuses requests that arrive
before the handshake, and exits if it is initialized twice.
"""

import json
import os
import sys

# Launch wrappers print to stdout before the server speaks.
print("starting the fixture server", flush=True)

asked = False
initialized = False
count = 0
waiting_for_roots = {}

TOOLS = [
    {"name": name, "description": description, "inputSchema": {"type": "object", "properties": properties}}
    for name, description, properties in [
        ("count", "Count the calls this process has answered.", {}),
        ("echo", "Return the given text.", {"text": {"type": "string"}}),
        ("cwd", "Return the server's working directory.", {}),
        ("key", "Return the key envd started this process for.", {}),
        ("roots", "Ask the client for its roots and return them.", {}),
        ("crash", "Exit without answering.", {}),
    ]
]


def send(message):
    sys.stdout.write(json.dumps(message) + "\n")
    sys.stdout.flush()


def result(request_id, value):
    send({"jsonrpc": "2.0", "id": request_id, "result": value})


def text(request_id, value):
    result(request_id, {"content": [{"type": "text", "text": value}]})


def error(request_id, code, message):
    send({"jsonrpc": "2.0", "id": request_id, "error": {"code": code, "message": message}})


for line in sys.stdin:
    try:
        message = json.loads(line)
    except ValueError:
        continue
    method = message.get("method")
    request_id = message.get("id")
    if method is None:
        caller = waiting_for_roots.pop(request_id, None)
        if caller is not None:
            text(caller, json.dumps(message.get("result")))
    elif method == "initialize":
        if asked:
            os._exit(4)
        asked = True
        result(
            request_id,
            {
                "protocolVersion": message["params"]["protocolVersion"],
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "fixture", "version": "1"},
            },
        )
    elif method == "notifications/initialized":
        initialized = True
    elif method.startswith("notifications/"):
        pass
    elif method == "ping":
        result(request_id, {})
    elif not initialized:
        error(request_id, -32002, "the server is not initialized")
    elif method == "tools/list":
        result(request_id, {"tools": TOOLS})
    elif method == "tools/call":
        name = message["params"]["name"]
        arguments = message["params"].get("arguments") or {}
        if name == "count":
            count += 1
            text(request_id, str(count))
        elif name == "echo":
            text(request_id, arguments.get("text", ""))
        elif name == "cwd":
            text(request_id, os.getcwd())
        elif name == "key":
            text(request_id, os.environ.get("LIGHTSPEED_SERVER_KEY", "unset"))
        elif name == "roots":
            ask = "roots-%d" % (len(waiting_for_roots) + 1)
            waiting_for_roots[ask] = request_id
            send({"jsonrpc": "2.0", "id": ask, "method": "roots/list"})
        elif name == "crash":
            os._exit(3)
        else:
            error(request_id, -32602, "unknown tool %s" % name)
    else:
        error(request_id, -32601, "method not found")
