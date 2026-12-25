"""ACP peer whose model controls its effort menu. Each process starts at defaults."""
import json
import sys
import time
from pathlib import Path

model = "small"
effort = "normal"
flag = False


def send(**frame):
    print(json.dumps({"jsonrpc": "2.0", **frame}), flush=True)


def choice(value):
    return {"value": value, "name": value}


def menu():
    return [
        {"type": "select", "id": "backend", "category": "model", "name": "Backend",
         "currentValue": model, "options": [{"group": "installed", "name": "Installed",
                                              "options": [choice("small"), choice("large"), choice("unavailable")]}]},
        {"type": "select", "id": "custom-effort", "name": "Depth", "currentValue": effort,
         "options": [choice("normal")] + ([choice("deep")] if model == "large" else [])},
        {"type": "boolean", "id": "preview", "name": "Preview", "currentValue": flag},
    ]


for line in sys.stdin:
    request = json.loads(line)
    method, params, rid = request["method"], request["params"], request["id"]
    if method == "initialize":
        assert params["clientCapabilities"]["session"]["configOptions"]["boolean"] == {}
        send(id=rid, result={"protocolVersion": 1, "agentCapabilities": {"loadSession": True}})
    elif method in ("session/new", "session/load"):
        if method == "session/load":
            assert params["sessionId"] == "conversation"
        send(id=rid, result={"sessionId": "conversation", "configOptions": menu()})
    elif method == "session/set_config_option":
        assert params["sessionId"] == "conversation"
        key, value = params["configId"], params["value"]
        if key == "backend" and value == "unavailable":
            send(id=rid, error={"code": -32602, "message": "backend temporarily unavailable"})
            continue
        if key == "backend":
            assert value in ("small", "large")
            model, effort = value, "normal"
        elif key == "custom-effort":
            assert value == "normal" or (value == "deep" and model == "large")
            effort = value
        elif key == "preview":
            assert params["type"] == "boolean" and isinstance(value, bool)
            flag = value
        else:
            raise ValueError(key)
        send(id=rid, result={"configOptions": menu()})
    elif method == "session/prompt":
        deadline = time.monotonic() + 30
        while not Path("release").exists():
            if time.monotonic() >= deadline:
                raise TimeoutError("test did not release the run")
            time.sleep(0.025)
        send(method="session/update", params={"sessionId": "conversation", "update": {
            "sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": f"{model}/{effort}/{flag}"}
        }})
        send(id=rid, result={"stopReason": "end_turn"})
    else:
        raise ValueError(method)
