from lightspeed import run_timeline


def test_timeline_merges_call_entries_and_preserves_in_flight_calls():
    call = {"kind": {"type": "toolCall", "callId": "first", "name": "read"}}
    result = {"kind": {"type": "toolResult", "callId": "first"}}
    message = {"kind": {"type": "message", "role": "assistant"}, "text": "done"}
    details = {"callId": "first", "toolName": "read", "status": "succeeded"}
    pending = {"callId": "second", "toolName": "write", "status": "running"}
    assert run_timeline({"entries": [call, result, message], "toolBatches": [
        {"id": "batch", "calls": [details, pending]},
    ]}) == [
        {"type": "tool", "callId": "first", "name": "read", "batchId": "batch", "call": details,
         "callEntry": call, "resultEntry": result, "step": None},
        {"type": "message", "role": "assistant", "entry": message},
        {"type": "tool", "callId": "second", "name": "write", "batchId": "batch", "call": pending,
         "callEntry": None, "resultEntry": None, "step": None},
    ]


def test_timeline_takes_an_external_tool_step_from_its_result():
    step = {"toolName": "Run tests", "status": "running", "summary": {"group": "execute", "verb": "Run"}}
    final = {**step, "status": "failed", "isError": True, "durationMs": 40}
    call = {"kind": {"type": "toolCall", "callId": "i-1-call", "name": "Run tests"}, "display": step}
    result = {"kind": {"type": "toolResult", "callId": "i-1-call", "isError": True}, "display": final}
    orphan = {"kind": {"type": "toolResult", "callId": "i-9-call", "isError": False}, "display": step}
    [tool, lost] = run_timeline({"entries": [call, result, orphan]})
    assert tool["call"] is None and tool["step"] == final and tool["name"] == "Run tests"
    assert lost["name"] == "Run tests" and lost["callEntry"] is None
