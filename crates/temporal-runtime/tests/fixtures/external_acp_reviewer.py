"""Persist the first delegated brief so a fresh process must load it by ID."""
import json
from pathlib import Path
import sys
import time
from uuid import uuid4

conversation = None
for line in sys.stdin:
    frame = json.loads(line)
    params = frame["params"]
    method = frame["method"]
    if method == "initialize":
        result = {"protocolVersion": 1, "agentCapabilities": {"loadSession": True}}
    elif method == "session/new":
        conversation = str(uuid4())
        result = {"sessionId": conversation}
    elif method == "session/load":
        conversation = params["sessionId"]
        assert Path(conversation).is_file()
        result = {}
    elif method == "session/prompt":
        assert params["sessionId"] == conversation
        brief = Path(conversation)
        blocks = [block["text"] for block in params["prompt"]]
        if blocks[-1].startswith("Session identity:\n"):
            identity = blocks.pop()
            assert "Parent session ID:" in identity
        prompt = "\n".join(blocks)
        if prompt == "CHECK_PRIOR_REVIEW":
            answer = "previous brief: " + brief.read_text()
        elif prompt == "HOLD_PROMPT":
            Path("in-flight").touch()
            deadline = time.monotonic() + 60
            while not Path("release-prompt").exists():
                if time.monotonic() > deadline:
                    raise TimeoutError("held prompt was never released")
                time.sleep(0.05)
            answer = "held prompt finished"
        elif "READ_SIBLING_NOTES" in prompt:
            answer = prompt
        else:
            with brief.open("x") as f:
                f.write(prompt)
            answer = "review recorded"
        print(json.dumps({"jsonrpc": "2.0", "method": "session/update", "params": {
            "sessionId": conversation, "update": {"sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": answer}}}}), flush=True)
        result = {"stopReason": "end_turn"}
    else:
        raise ValueError(method)
    print(json.dumps({"jsonrpc": "2.0", "id": frame["id"], "result": result}), flush=True)
