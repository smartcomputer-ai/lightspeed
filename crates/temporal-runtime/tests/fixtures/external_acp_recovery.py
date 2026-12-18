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


def wait_for_release():
    deadline = time.monotonic() + 30
    while not Path("release").exists():
        if time.monotonic() >= deadline:
            raise TimeoutError("test did not release the peer")
        time.sleep(0.025)


mode = sys.argv[1]
queued = mode in ("queued-steering", "unsupported-steering")
steering = mode in ("steering", "queued-steering")
# "load-fails" advertises session/load but refuses every load.
can_load = mode in ("resumable", "load-fails", "queued-steering")
saved = Path("conversation-id")
effects = Path("effects")
conversation = None
restored = False
prompt_id = None
for line in sys.stdin:
    frame = json.loads(line)
    method = frame["method"]
    params = frame["params"]
    if method == "initialize":
        result = {"protocolVersion": 1, "agentCapabilities": {"loadSession": can_load}}
        if steering:
            result["_meta"] = {"steering": {"supported": True, "idleBehaviors": ["promptRequired"]}}
        send(id=frame["id"], result=result)
    elif method == "session/new":
        conversation = str(uuid4())
        with saved.open("x") as f:
            f.write(conversation)
        send(id=frame["id"], result={"sessionId": conversation})
    elif method == "session/load":
        if mode == "load-fails":
            send(id=frame["id"], error={"code": -32603, "message": "conversation store unavailable"})
            continue
        conversation = saved.read_text()
        restored = True
        if not can_load or params["sessionId"] != conversation:
            raise ValueError("unexpected conversation restore")
        # ACP peers may replay the old tool trace before acknowledging session/load.
        if not queued:
            update(sessionUpdate="tool_call", toolCallId="append", title="Append line", status="in_progress")
        send(id=frame["id"], result={})
    elif method == "session/prompt":
        if conversation is None or params["sessionId"] != conversation:
            raise ValueError("prompt has no matching conversation")
        prompt = params["prompt"][0]["text"]
        if mode == "identity":
            with Path("prompts").open("a") as log:
                print(json.dumps([block["text"] for block in params["prompt"]]), file=log)
            if prompt == "first":
                wait_for_release()
            send(id=frame["id"], result={"stopReason": "end_turn"})
        elif (steering or queued) and prompt == "wait for my instruction":
            prompt_id = frame["id"]
            Path("awaiting-steer").touch()
            if not steering:
                wait_for_release()
                send(id=prompt_id, result={"stopReason": "end_turn"})
                prompt_id = None
        elif queued:
            with Path("ordinary-prompts").open("a") as log:
                print(prompt, file=log)
            update(sessionUpdate="agent_message_chunk", content={"type": "text", "text": "Prompted " + prompt})
            send(id=frame["id"], result={"stopReason": "end_turn"})
        elif prompt == "append one line":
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
        elif prompt == "hold":
            # Never answers: the test stops this process with its controller.
            Path("holding").touch()
            deadline = time.monotonic() + 120
            while time.monotonic() < deadline:
                time.sleep(0.05)
            raise TimeoutError("held prompt was never stopped")
        elif prompt == "recall":
            answer = f"{conversation} restored={restored}"
            update(sessionUpdate="agent_message_chunk", content={"type": "text", "text": answer})
            send(id=frame["id"], result={"stopReason": "end_turn"})
        elif prompt == "read the file":
            update(sessionUpdate="agent_message_chunk", content={"type": "text", "text": effects.read_text()})
            send(id=frame["id"], result={"stopReason": "end_turn"})
        else:
            raise ValueError("unexpected prompt")
    elif steering and method == "_session/steering":
        assert params["sessionId"] == conversation
        assert params["_meta"]["steering"]["idleBehavior"] == "promptRequired"
        text = params["prompt"][0]["text"]
        with effects.open("a") as f:
            f.write(text + "\n")
        if queued and text == "inject once":
            Path("before-ack").touch()
            wait_for_release()
        if queued and text == "reject this injection":
            send(id=frame["id"], error={"code": -32000, "message": "scripted steering refusal"})
            wait_for_release()
            send(id=prompt_id, result={"stopReason": "end_turn"})
            prompt_id = None
            continue
        if text == "lose the acknowledgement":
            send(id=prompt_id, result={"stopReason": "end_turn"})
            os.kill(os.getpid(), signal.SIGKILL)
        if prompt_id is None:
            send(id=frame["id"], result={"outcome": "promptRequired", "reason": "noRunningTurn"})
        else:
            # No user echo or message IDs. Feed both sides of the ACK in one burst.
            update(sessionUpdate="agent_message_chunk", content={"type": "text", "text": "Working."})
            send(id=frame["id"], result={"outcome": "injected"})
            update(sessionUpdate="agent_message_chunk", content={"type": "text", "text": "Received " + text})
            send(id=prompt_id, result={"stopReason": "end_turn"})
            prompt_id = None
    else:
        raise ValueError(f"unexpected method {method}")
