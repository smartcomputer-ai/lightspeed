"""ACP peer with detached answers delivered by a prompt or active steering."""

import json
import sys


def send(**frame):
    print(json.dumps({"jsonrpc": "2.0", **frame}), flush=True)


def message(text):
    send(method="session/update", params={"sessionId": conversation, "update": {
        "sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text},
    }})


conversation = "detached-form-test"
restored = False
prompt_id = None
refused = False
for line in sys.stdin:
    frame = json.loads(line)
    method = frame.get("method")
    params = frame.get("params", {})
    if method == "initialize":
        assert params["clientCapabilities"]["elicitation"]["form"] == {}
        send(id=frame["id"], result={
            "protocolVersion": 1,
            "agentCapabilities": {"loadSession": True},
            "_meta": {"steering": {"supported": True, "idleBehaviors": ["promptRequired"]}},
        })
    elif method == "session/new":
        send(id=frame["id"], result={"sessionId": conversation})
    elif method == "session/load":
        assert params["sessionId"] == conversation
        restored = True
        send(id=frame["id"], result={})
    elif method == "session/prompt":
        assert params["sessionId"] == conversation
        text = params["prompt"][0]["text"]
        if text in ("Ask for a project name", "Ask for a project name while working"):
            assert not restored
            send(id="project-form", method="elicitation/create", params={
                "sessionId": conversation,
                "mode": "form",
                "message": "Answer the question about the project.",
                "requestedSchema": {
                    "type": "object",
                    "properties": {"project": {"type": "string", "title": "What should we call the project?"}},
                    "required": ["project"],
                },
                "_meta": {"codex": {"delivery": "async"}},
            })
            if text == "Ask for a project name while working":
                prompt_id = frame["id"]
                continue
            message("I'll use the name you choose.")
        else:
            assert restored, "received the answer before loading the conversation"
            message("Received " + text)
        send(id=frame["id"], result={"stopReason": "end_turn"})
    elif method == "_session/steering":
        assert prompt_id is not None and params["sessionId"] == conversation
        assert params["_meta"]["steering"]["idleBehavior"] == "promptRequired"
        text = params["prompt"][0]["text"]
        if not refused:
            assert text == "> What should we call the project?\n\nCedar"
            refused = True
            send(id=frame["id"], error={"code": -32000, "message": "scripted steering refusal"})
        else:
            assert text == "> What should we call the project?\n\nOrchid"
            send(id=frame["id"], result={"outcome": "injected"})
            message("Received " + text)
            send(id=prompt_id, result={"stopReason": "end_turn"})
            prompt_id = None
    elif method is None and frame["id"] == "project-form":
        assert frame["result"]["action"] == "cancel", "received a direct ACP answer"
    else:
        raise ValueError(f"unexpected frame: {frame}")
