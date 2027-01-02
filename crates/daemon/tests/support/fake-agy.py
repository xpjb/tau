#!/usr/bin/env python3
import json
import os
from pathlib import Path
import select
import subprocess
import sys
import time
import urllib.request
import uuid

assert sys.argv[1] == "acp"
assert sys.argv[2] in ("--sandbox", "--dangerously-skip-permissions")
assert sys.argv[3] == "--disable-telemetry"
host_tools = sys.argv[2] == "--dangerously-skip-permissions"
gemini_dir = None
if len(sys.argv) == 6:
    assert sys.argv[4] == "--gemini-dir"
    gemini_dir = sys.argv[5]
else:
    assert len(sys.argv) == 4


def log_wire(frame):
    with open("wire.jsonl", "a") as log:
        log.write(json.dumps(frame) + "\n")


def send(**frame):
    print(json.dumps(dict(jsonrpc="2.0", **frame)), flush=True)


log_wire({"method": "process/start", "pid": os.getpid(), "home": os.environ.get("HOME", ""), "gemini_dir": gemini_dir})

session = None
model = "default"
thought = "low"
prompt_id = None
mcp_server = None


def mcp_call(method, params, call_id=1):
    headers = {"Content-Type": "application/json"}
    for h in mcp_server.get("headers", []):
        headers[h["name"]] = h["value"]
    req = urllib.request.Request(
        mcp_server["url"],
        data=json.dumps({"jsonrpc": "2.0", "id": call_id, "method": method, "params": params}).encode(),
        headers=headers,
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=5) as resp:
        return json.loads(resp.read().decode())


def thought_choices():
    if model == "gemini-fixture":
        return [
            {"value": "low", "name": "Low"},
            {"value": "medium", "name": "Medium"},
            {"value": "high", "name": "High"},
            {"value": "xhigh", "name": "Extra High"},
        ]
    if model == "gemini-minimal-fixture":
        return [
            {"value": "minimal", "name": "Minimal"},
            {"value": "low", "name": "Low"},
        ]
    return [{"value": "low", "name": "Low"}]


def options():
    return {
        "configOptions": [
            {
                "id": "model",
                "category": "model",
                "currentValue": model,
                "options": [
                    {"value": "default", "name": "Default"},
                    {"value": "gemini-fixture", "name": "Fixture Gemini"},
                    {"value": "gemini-minimal-fixture", "name": "Minimal Gemini"},
                ],
            },
            {
                "id": "thought_level",
                "category": "thought_level",
                "currentValue": thought,
                "options": thought_choices(),
            },
        ],
    }


def update(update_type, **data):
    send(method="session/update", params={"sessionId": session, "update": {"sessionUpdate": update_type, **data}})


for line in sys.stdin:
    request = json.loads(line)
    log_wire(request)
    method = request.get("method")
    params = request.get("params", {})
    call = request.get("id")
    if method == "initialize":
        assert params["protocolVersion"] == 1
        send(id=call, result={
            "protocolVersion": 1,
            "agentCapabilities": {
                "sessionCapabilities": {"resume": {}, "close": {}},
                "_meta": {"antigravity": {"tier": True, "systemPrompt": {"append": True}}},
            },
        })
    elif method in ("session/new", "session/resume"):
        assert Path(params["cwd"]) == Path.cwd()
        servers = params["mcpServers"]
        assert isinstance(servers, list)
        mcp_server = servers[0] if servers else None
        if Path("needs-login").exists():
            send(id=call, error={"code": -32000, "message": "Authentication required"})
        elif method == "session/resume" and Path("missing-cache").exists():
            send(id=call, error={"code": -32603, "message": "Failed to read session fixture; retry, or load it with session/load"})
        else:
            session = params.get("sessionId") or str(uuid.uuid4())
            send(id=call, result=dict(sessionId=session, **options()))
    elif method == "session/set_config_option":
        assert params["sessionId"] == session
        if params["configId"] == "model":
            model = params["value"]
            thought = "high" if model == "gemini-fixture" else "low"
        elif params["configId"] == "thought_level":
            thought = params["value"]
        else:
            raise AssertionError(params)
        send(id=call, result=options())
    elif method == "session/prompt":
        assert params["sessionId"] == session
        prompt_id = call
        text = params["prompt"][-1]["text"]
        if text == "steer hold":
            update("agent_thought_chunk", content={"type": "text", "text": "Pre-steer thought"})
            update("agent_message_chunk", content={"type": "text", "text": "Working before steer"})
            update("tool_call", toolCallId="carried-1", name="run_command", title="Long step", status="in_progress", kind="execute")
            deadline = time.monotonic() + 10
            steers = 0
            while time.monotonic() < deadline:
                ready, _, _ = select.select([sys.stdin], [], [], 0.01)
                if not ready:
                    continue
                next_line = sys.stdin.readline()
                if not next_line:
                    break
                incoming = json.loads(next_line)
                log_wire(incoming)
                if incoming.get("method") == "session/prompt":
                    steers += 1
                    old_id = prompt_id
                    prompt_id = incoming["id"]
                    steer_text = incoming["params"]["prompt"][-1]["text"]
                    result = {"stopReason": "end_turn"}
                    if steers == 1:
                        result["usage"] = {"totalTokens": 30}
                    send(id=old_id, result=result)
                    if steer_text == "steer hold again":
                        continue
                    update("tool_call_update", toolCallId="carried-1", status="completed",
                           rawOutput={"exit_code": 0, "output": "Carried tool output"})
                    update("agent_message_chunk", content={"type": "text", "text": f"Steered: {steer_text}"})
                    update("usage_update", used=42, size=1048576)
                    send(id=prompt_id, result={"stopReason": "end_turn", "usage": {"totalTokens": 42}})
                    break
                elif incoming.get("method") == "session/cancel":
                    update("tool_call_update", toolCallId="carried-1", status="failed", rawOutput={"output": ""})
                    send(id=prompt_id, result={"stopReason": "cancelled"})
                    break
                else:
                    raise AssertionError(incoming)
            continue
        update("agent_thought_chunk", content={"type": "text", "text": "Thinking π"})
        update("tool_call", toolCallId="read-1", name="read_file", title="Read config", status="pending", kind="read")
        update("tool_call_update", toolCallId="read-1", status="completed")
        update("tool_call", toolCallId="fixture", name="run_command", title="Run fixture", status="pending", kind="execute")
        if not host_tools:
            send(id="permission", method="session/request_permission", params={"sessionId": session, "options": [
                {"optionId": "allow", "kind": "allow_always"}, {"optionId": "deny", "kind": "reject_once"},
            ]})
    elif call == "permission":
        assert not host_tools and request["result"]["outcome"] == {"outcome": "selected", "optionId": "deny"}
    elif method == "session/close":
        assert params["sessionId"] == session
        send(id=call, result={})
    elif method == "session/cancel":
        assert params["sessionId"] == session
        # Deliberately do not reply. Tau still has to stop and settle the chat.
    else:
        raise AssertionError(request)
    if (method == "session/prompt" and host_tools) or call == "permission":
        if text == "silent turn":
            time.sleep(1.2)
            update("agent_message_chunk", content={"type": "text", "text": "Finished silent turn"})
            send(id=prompt_id, result={"stopReason": "end_turn"})
            continue
        if text == "exit with leaked stdout":
            subprocess.Popen(["sleep", "30"], stdout=sys.stdout)
            sys.stderr.write("boom\n")
            sys.stderr.flush()
            os._exit(1)
        if host_tools:
            update("tool_call_update", toolCallId="fixture", status="completed", rawOutput={"exit_code": 0, "output": "Fixture shell output\nExit code: 0"})
        else:
            update("tool_call_update", toolCallId="fixture", status="failed")
        update("agent_message_chunk", content={"type": "text", "text": f"Streamed {text} with {model}"})
        if text == "hold first":
            deadline = time.monotonic() + 10
            while not Path("release-first").exists() and time.monotonic() < deadline:
                time.sleep(0.01)
            assert Path("release-first").exists()
        if text == "queued second" and mcp_server is not None and Path("deliver.txt").exists():
            init = mcp_call("initialize", {"protocolVersion": "2025-11-25"}, 1)
            assert init["result"]["serverInfo"]["name"] == "tau"
            tools = mcp_call("tools/list", {}, 2)["result"]["tools"]
            assert [t["name"] for t in tools] == ["send_file"]
            called = mcp_call("tools/call", {"name": "send_file", "arguments": {"path": "deliver.txt", "caption": "Fixture artifact"}}, 3)
            assert called["result"]["isError"] is False
        if text != "wait for stop":
            update("agent_message_chunk", content={"type": "text", "text": " — done"})
            update("usage_update", used=24, size=1048576)
            send(id=prompt_id, result={"stopReason": "end_turn"})
