"""ACP peer that reads and writes the folder `library` of its working directory."""
import json
import sys
from pathlib import Path

library = Path("library")
held = None


def send(**frame):
    print(json.dumps({"jsonrpc": "2.0", **frame}), flush=True)


for line in sys.stdin:
    request = json.loads(line)
    method, params, rid = request["method"], request["params"], request.get("id")
    if method == "initialize":
        send(id=rid, result={"protocolVersion": 1, "agentCapabilities": {"loadSession": True}})
    elif method in ("session/new", "session/load"):
        send(id=rid, result={"sessionId": "conversation"})
    elif method == "session/cancel":
        send(id=held, result={"stopReason": "cancelled"})
    elif method == "session/prompt":
        action, _, argument = params["prompt"][0]["text"].partition(" ")
        if action == "read":
            text = (library / argument).read_text()
            send(method="session/update", params={"sessionId": "conversation", "update": {
                "sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}}})
            send(id=rid, result={"stopReason": "end_turn"})
            continue
        (library / argument).write_text(action)
        if action == "write":
            send(id=rid, result={"stopReason": "end_turn"})
        elif action == "fail":
            send(id=rid, error={"code": -32000, "message": "scripted failure"})
        elif action == "hold":
            held = rid
            Path("holding").touch()
        else:
            raise ValueError(action)
    else:
        raise ValueError(f"unexpected method {method}")
