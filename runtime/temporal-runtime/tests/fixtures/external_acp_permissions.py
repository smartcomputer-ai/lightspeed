"""ACP peer for the external session permission/cancellation integration test."""

import json
import sys
import time
from pathlib import Path


def send(**frame):
    print(json.dumps({"jsonrpc": "2.0", **frame}), flush=True)


def message(text, kind="agent_message_chunk"):
    send(method="session/update", params={"sessionId": session, "update": {
        "sessionUpdate": kind, "_meta": {"language": "en"}, "content": {"type": "text", "text": text}
    }})


session = "scripted-conversation"
prompt_id = None
turn = 0
cancel_seen = permission_cancelled = False
for line in sys.stdin:
    frame = json.loads(line)
    method = frame.get("method")
    if method == "initialize":
        send(id=frame["id"], result={"protocolVersion": 1, "agentCapabilities": {}})
    elif method == "session/new":
        send(id=frame["id"], result={"sessionId": session})
    elif method == "session/prompt":
        turn += 1
        prompt_id = frame["id"]
        if turn == 1:
            message("I will ")
            message("inspect")
            deadline = time.monotonic() + 30
            while not Path("release-draft").exists():
                if time.monotonic() > deadline:
                    raise TimeoutError("follow client did not observe the draft")
                time.sleep(0.05)
            message(" it.")
            message("Checking ", "agent_thought_chunk")
            message("locally.", "agent_thought_chunk")
            send(method="session/update", params={"sessionId": session, "update": {
                "sessionUpdate": "tool_call", "toolCallId": "local-review", "title": "Review draft",
                "status": "in_progress", "rawInput": {"path": "note"},
            }})
        send(id=f"permission-{turn}", method="session/request_permission", params={
            "sessionId": session,
            "toolCall": {"toolCallId": "local-review", "title": "Review a local draft"},
            "options": [
                {"optionId": "once", "kind": "allow_once", "name": "Allow once"},
                {"optionId": "decline", "kind": "reject_once", "name": "Decline"},
            ],
        })
    elif method == "session/cancel":
        cancel_seen = True
    elif frame.get("id") == "permission-1":
        if frame["result"]["outcome"] != {"outcome": "selected", "optionId": "once"}:
            raise ValueError("unexpected permission decision")
        send(method="session/update", params={"sessionId": session, "update": {
            "sessionUpdate": "tool_call_update", "toolCallId": "local-review", "status": "completed",
            "rawOutput": "ready",
        }})
        message("app")
        message("roved " + "é" * 5000)
        send(id=prompt_id, result={"stopReason": "end_turn"})
    elif frame.get("id") == "permission-2":
        if frame["result"]["outcome"] != {"outcome": "cancelled"}:
            raise ValueError("pending permission was not cancelled")
        permission_cancelled = True
    if cancel_seen and permission_cancelled:
        message("cancelled")
        send(id=prompt_id, result={"stopReason": "cancelled"})
        cancel_seen = permission_cancelled = False
