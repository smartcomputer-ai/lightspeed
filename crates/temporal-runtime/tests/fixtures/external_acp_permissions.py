"""ACP peer for the external session permission/cancellation integration test."""

import json
import sys


def send(**frame):
    print(json.dumps({"jsonrpc": "2.0", **frame}), flush=True)


def message(text):
    send(method="session/update", params={"sessionId": session, "update": {
        "sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}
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
        message("approved")
        send(id=prompt_id, result={"stopReason": "end_turn"})
    elif frame.get("id") == "permission-2":
        if frame["result"]["outcome"] != {"outcome": "cancelled"}:
            raise ValueError("pending permission was not cancelled")
        permission_cancelled = True
    if cancel_seen and permission_cancelled:
        message("cancelled")
        send(id=prompt_id, result={"stopReason": "cancelled"})
        cancel_seen = permission_cancelled = False
