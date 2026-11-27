"""ACP peer with one observable tool effect and controlled recovery boundaries."""

import json
import os
import signal
import sys
import time
from pathlib import Path
from uuid import uuid4


def send(**frame):
    print(json.dumps({"jsonrpc": "2.0", **frame}), flush=True)


def update(**fields):
    send(method="session/update", params={"sessionId": conversation, "update": fields})


mode = sys.argv[1]
can_load = mode == "resumable"
saved = Path("conversation-id")
effects = Path("effects")
conversation = None
for line in sys.stdin:
    frame = json.loads(line)
    method = frame["method"]
    params = frame["params"]
    if method == "initialize":
        send(id=frame["id"], result={"protocolVersion": 1, "agentCapabilities": {"loadSession": can_load}})
    elif method == "session/new":
        conversation = str(uuid4())
        with saved.open("x") as f:
            f.write(conversation)
        send(id=frame["id"], result={"sessionId": conversation})
    elif method == "session/load":
        conversation = saved.read_text()
        if not can_load or params["sessionId"] != conversation:
            raise ValueError("unexpected conversation restore")
        # ACP peers may replay the old tool trace before acknowledging session/load.
        update(sessionUpdate="tool_call", toolCallId="append", title="Append line", status="in_progress")
        send(id=frame["id"], result={})
    elif method == "session/prompt":
        if conversation is None or params["sessionId"] != conversation:
            raise ValueError("prompt has no matching conversation")
        prompt = params["prompt"][0]["text"]
        if prompt == "append one line":
            if mode == "ephemeral":
                # More than one 64-entry import page may remain when the peer exits.
                for n in range(80):
                    update(sessionUpdate="agent_thought_chunk", content={"type": "text", "text": f"{n},"})
            update(sessionUpdate="tool_call", toolCallId="append", title="Append line", status="in_progress")
            if mode == "gated-tool":
                deadline = time.monotonic() + 60
                while not Path("release-tool").exists():
                    if time.monotonic() >= deadline:
                        raise TimeoutError("test did not release the tool")
                    time.sleep(0.025)
            with effects.open("a") as f:
                f.write("one line\n")
            if mode == "gated-tool":
                update(sessionUpdate="tool_call_update", toolCallId="append", status="completed", rawOutput="applied")
                update(sessionUpdate="agent_message_chunk", content={"type": "text", "text": "Recorded once."})
                send(id=frame["id"], result={"stopReason": "end_turn"})
                Path("reported-result").touch()
            else:
                if mode == "ephemeral":
                    update(sessionUpdate="tool_call_update", toolCallId="append", status="completed", rawOutput="applied")
                os.kill(os.getpid(), signal.SIGKILL)
        elif prompt == "read the file":
            update(sessionUpdate="agent_message_chunk", content={"type": "text", "text": effects.read_text()})
            send(id=frame["id"], result={"stopReason": "end_turn"})
        else:
            raise ValueError("unexpected prompt")
    else:
        raise ValueError(f"unexpected method {method}")
