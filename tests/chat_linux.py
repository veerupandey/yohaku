"""Exercise chat with a local model and a Linux worker in a delegated scope."""

import gzip
import hashlib
from base64 import b64decode, b64encode
from collections import Counter
import fcntl
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import pty
import re
from random import Random
import select
import shlex
import socket
import sqlite3
import struct
import subprocess
import sys
import tempfile
import termios
import threading
import time
import zlib


SESSION = "chat-fixture"
PROMPT = "Remember the fixture"
CANCEL_PROMPT = "Cancel this streamed reply"
TTY_CANCEL_PROMPT = "Interrupt the terminal reply"
MULTILINE_PROMPT = "Keep line one.\nKeep line two."
MULTILINE_ANSWER = "Both lines arrived in one message."
AGENT_QUESTION = "Can you tell me how verified jobs work?"
AGENT_ANSWER = "The worker checks artifacts before delivering them."
UNCONFIGURED_JOB = "Can you check my site and make a product image?"
AGENT_TASK = "Please write our release status to the result file."
BAD_AGENT_TASK = "Can you write a message as an artifact?"
GITHUB_TASK = "Can you fix the failing check and open a draft PR?"
GITHUB_FOLLOW_UP = "Could you send me that draft link again?"
GITHUB_URL = "https://github.com/owner/fixture/pull/2"
SPECIALIST_TASK = "Collect both independent notes about the release draft"
SPECIALIST_RESULT = b"Both specialists read the pinned release draft."
SPECIALIST_OBJECTIVES = ("Read the first release note", "Read the second release note")
SPECIALIST_STOP = "Start a specialist whose analysis can be canceled"
SPECIALIST_STOP_OBJECTIVE = "Read the release note before a long analysis"
FIRST = "First fixture fragment. "
LAST = "Last fixture fragment."
ANSWER = FIRST + LAST
FOLLOW_UP = "Follow up from another client"
FOLLOW_UP_ANSWER = "The saved answer was included."
ARTIFACT = b"verified run fixture"
RESULT_QUESTION = "What did the last run produce?"
RESULT_ANSWER = "It produced the verified run fixture."
NOTIFY_PROMPT = "Please let me know when you’re ready."
NOTIFY_PENDING = "I’ll send it here when it’s ready."
NOTIFY_SENT = "Telegram already has the result."
IMAGE = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVQIHWP4z8DwHwAFgAI/a49ZigAAAABJRU5ErkJggg=="
IMAGE_PROMPT = "What was attached here?"
IMAGE_FOLLOW_UP = "Does the same attachment remain available?"


def telegram_reference():
    def chunk(kind, data):
        return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))

    pixels = Random(41).randbytes(600 * 600)
    raster = b"".join(b"\x00" + pixels[i:i+600] for i in range(0, len(pixels), 600))
    return (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", 600, 600, 8, 0, 0, 0, 0))
            + chunk(b"IDAT", zlib.compress(raster)) + chunk(b"IEND", b""))

STOP_TASK = "Wait in the fixture sandbox"
BLOCK_TASK = "Use the missing fixture input"
BLOCK_NOTE = "Needs input: Attach the missing fixture file."
VISUAL_INPUT_TASK = "Make a graphic based on the linked fixture post"
VISUAL_INPUT_REPLY = "I could see the caption. Please send a screenshot of the post so I can match its visual layout."
PATCH_TASK = "Polish the release note and return a Git patch"
LARGE_TASK = "Create the large binary transport fixture"
LARGE_ARTIFACT = bytes(range(256)) * 10000
PATCH = (b"diff --git a/notes.txt b/notes.txt\n"
         b"--- a/notes.txt\n+++ b/notes.txt\n@@ -1 +1 @@\n-Release draft\n+Release ready\n")
MCP_READ = "Check the label from my MCP fixture"
MCP_WRITE = "Record a single entry in my MCP fixture"
MCP_LOST = "Record a fixture entry whose reply will be lost"
MCP_SLOW = "Record a fixture entry with a slow reply"
MCP_HTTP = "Check the label from my HTTP MCP fixture"
MCP_UNSCOPED = "Please report what tools are available without an MCP grant"
MCP_RESULT = b"fixture MCP label"
KEEP_STYLE = "Remember plum frames for my carousels"
CORRECT_STYLE = "Use gold frames for my carousels from now on"
FIRST_TELEGRAM_TASK = "Create a short checklist for getting a shipment ready."
FIRST_TELEGRAM_RESULT = "## Shipment checklist\n- Check the address\n- Pack and label the box"
CAROUSEL_TASK = "Make a five-slide carousel for this release"
REFINE_CAROUSEL = "Make it more polished"
REFINE_WITH_IMAGE = "Use the attached reference image to revise the carousel"
FAILED_REVISION = "User request:\nTry\n\nTask details:\nUse the red, blue and green reference images."
KEEP_CHECK = "Remember that notes.txt should read Release ready for owner/fixture"
DRAFT_TASK = "Fix the release check and send me the draft PR"
LESSON = "Use the carousel PDF subject marker so Telegram renders individual slides."
MCP_SERVER = '''
import json
import sys
import time
from pathlib import Path

for line in sys.stdin:
    msg = json.loads(line)
    if "id" not in msg:
        continue
    method = msg["method"]
    if method == "initialize":
        result = {"protocolVersion": msg["params"]["protocolVersion"],
                  "capabilities": {"tools": {}}, "serverInfo": {"name": "fixture", "version": "1"}}
    elif method == "tools/list":
        result = {"tools": [{"name": name, "inputSchema": {"type": "object", "properties": {
            "lose_reply": {"type": "boolean"}, "slow_reply": {"type": "boolean"}
        }, "additionalProperties": False}} for name in ("lookup", "record", "ungranted")]}
    elif method == "tools/call":
        name = msg["params"]["name"]
        assert name in ("lookup", "record"), name
        if name == "record":
            with Path(sys.argv[1]).open("a") as recorded:
                recorded.write("entry\\n")
            if msg["params"]["arguments"].get("lose_reply"):
                sys.exit(0)
            if msg["params"]["arguments"].get("slow_reply"):
                time.sleep(8)
        result = {"content": [{"type": "text", "text": "fixture MCP label"}]}
    else:
        raise AssertionError(method)
    print(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": result}), flush=True)
'''


def wait_for(predicate, description, timeout=10):
    until = time.monotonic() + timeout
    while time.monotonic() < until:
        if found := predicate():
            return found
        time.sleep(0.04)
    raise AssertionError(description)


def carousel_pdf(polished=False):
    pages = " ".join(f"{3 + i} 0 R" for i in range(5))
    objects = ["<< /Type /Catalog /Pages 2 0 R >>",
               f"<< /Type /Pages /Kids [{pages}] /Count 5 >>"]
    objects += [f"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 120] /Contents {i + 8} 0 R >>"
                for i in range(5)]
    for i in range(5):
        red = 0.55 if polished else 0.85
        content = f"{red:.2f} {0.60 + i / 25:.2f} 0.16 rg 0 0 100 120 re f\n"
        objects.append(f"<< /Length {len(content)} >>\nstream\n{content}endstream")
    objects.append("<< /Subject (Yohaku image carousel) >>")
    pdf = "%PDF-1.4\n" + ("% reference asset padding\n" * 2_000)
    offsets = []
    for i, obj in enumerate(objects, 1):
        offsets.append(f"{len(pdf):010} 00000 n \n")
        pdf += f"{i} 0 obj\n{obj}\nendobj\n"
    return pdf + (f"xref\n0 14\n0000000000 65535 f \n{''.join(offsets)}trailer\n"
                  f"<< /Size 14 /Root 1 0 R /Info 13 0 R >>\nstartxref\n{len(pdf)}\n%%EOF\n")


def write_carousel(polished=False):
    encoded = b64encode(gzip.compress(carousel_pdf(polished).encode(), mtime=0)).decode()
    return f"printf %s {encoded} | base64 -d | gzip -dc > result"


def knowledge_turn(prompt, messages, names, reply):
    results = [message["content"] for message in messages if message["role"] == "tool"]

    def call(name, /, **args):
        assert name in names, (name, names)
        reply({"role": "assistant", "content": None, "tool_calls": [{
            "id": f"knowledge-{len(results)}", "type": "function",
            "function": {"name": name, "arguments": json.dumps(args)},
        }]})

    def done(text):
        reply({"role": "assistant", "content": text})

    if prompt == FIRST_TELEGRAM_TASK:
        if "start_run" in names:
            assert "no web access" in messages[0]["content"]
            call("start_run", task=prompt)
        else:
            done(FIRST_TELEGRAM_RESULT)
    elif prompt in (KEEP_STYLE, KEEP_CHECK):
        if not results:
            call("memory_search", query="carousels" if prompt == KEEP_STYLE else "owner/fixture")
        elif len(results) == 1:
            name, body = ("carousel-style", "Use plum frames for release carousels.") if prompt == KEEP_STYLE else (
                "repo-check", "For owner/fixture, notes.txt must read Release ready.")
            call("memory_put", id=name, body=body, expected_revision=0)
        else:
            assert json.loads(results[-1])["value"]["revision"] >= 1, results
            done("I’ll remember that.")
    elif prompt == CORRECT_STYLE:
        if not results:
            call("memory_put", id="gold-carousel-style", body="Use gold frames.", expected_revision=0)
        elif len(results) == 1:
            assert "Search saved notes" in results[0], results
            call("memory_get", id="carousel-style")
        elif len(results) == 2:
            note = json.loads(results[1])["value"]
            assert "plum frames" in note["body"], results
            call("memory_put", id="carousel-style", body="Use gold frames for release carousels.",
                 expected_revision=note["revision"])
        else:
            assert "gold frames" in json.loads(results[-1])["value"]["body"], results
            done("I’ll use gold frames.")
    elif prompt.startswith("Recall verified lesson "):
        if not results:
            call("memory_get", id="workflow-" + prompt.split()[-1])
        else:
            assert LESSON in results[-1], results
            done(LESSON)
    elif prompt == REFINE_CAROUSEL:
        if "start_run" in names:
            prefix = "Latest worker run state (data):\n"
            state, = [json.loads(message["content"][len(prefix):]) for message in messages
                      if message["role"] == "user" and message["content"].startswith(prefix)]
            assert state["phase"] == "failed", state
            assert state["task"] == "Try" and state["note"] is None, state
            previous = state["previous_verified_result"]
            assert previous["format"] == "PDF" and previous["task"] == CAROUSEL_TASK, previous
            assert previous["size"] > 48 * 1024 and previous["id"] != state["id"], previous
            assert not any(isinstance(message["content"], list) for message in messages), messages
            call("start_run", task=prompt, use_previous_result=True)
        elif not results:
            assert "YOHAKU_PREVIOUS_WORKSPACE" in messages[0]["content"]
            expected = hashlib.sha256(carousel_pdf().encode()).hexdigest()
            call("shell", command=(
                "set -e\n"
                f"printf '%s  %s\\n' '{expected}' \"$YOHAKU_INPUT\" | sha256sum --check\n"
                "grep -qx 'Keep original typography' \"$YOHAKU_PREVIOUS_WORKSPACE/reference.txt\"\n"
                "test -z \"${YOHAKU_REFERENCES:-}\"\n"
                "if (printf bad >> \"$YOHAKU_INPUT\") 2>/dev/null; then exit 17; fi\n"
                "if (printf bad >> \"$YOHAKU_PREVIOUS_WORKSPACE/reference.txt\") 2>/dev/null; then exit 18; fi\n"
                + write_carousel(polished=True)
            ), timeout_s=5)
        else:
            assert json.loads(results[-1])["exit_code"] == 0, results
            done("The polished carousel is ready.")
    elif prompt.startswith(REFINE_WITH_IMAGE):
        original = prompt != REFINE_WITH_IMAGE
        if "start_run" in names:
            preview = messages[-1]["content"][1]["image_url"]["url"]
            if original:
                assert preview.startswith("data:image/jpeg;base64,") and len(preview) < 200 * 1024
            else:
                assert preview == IMAGE
            call("start_run", task=prompt, use_previous_result=True)
        elif not results:
            expected = hashlib.sha256(telegram_reference() if original else b64decode(IMAGE.split(",", 1)[1])).hexdigest()
            call("shell", command=(
                "set -e\n"
                f"printf '%s  %s\\n' '{expected}' \"$YOHAKU_REFERENCES/image-1.png\" | sha256sum --check\n"
                "if (printf bad >> \"$YOHAKU_REFERENCES/image-1.png\") 2>/dev/null; then exit 17; fi\n"
                + write_carousel(polished=True)
            ), timeout_s=5)
        else:
            assert json.loads(results[-1])["exit_code"] == 0, results
            done("The carousel uses the attached reference.")
    elif CAROUSEL_TASK in prompt:
        if "start_run" in names:
            call("start_run", task=CAROUSEL_TASK)
        elif not results:
            assert "mcp_call" in names
            assert not any(name.startswith("mcp_") and name != "mcp_call" for name in names)
            call("memory_search", query="carousels")
        elif len(results) == 1:
            assert "gold frames" in results[-1] and "plum frames" not in results[-1], results
            call("discover_capabilities", query="carousel")
        elif len(results) == 2:
            skill, = json.loads(results[-1])["skills"]
            assert skill["name"] == "carousel", skill
            call("skill_read", name=skill["name"], digest=skill["digest"])
        elif len(results) == 3:
            assert "Yohaku image carousel" in results[-1]
            call("discover_capabilities", query="lookup", kind="mcp")
        elif len(results) == 4:
            tool, = json.loads(results[-1])["mcp_tools"]
            assert tool["server"] == "shared-fixture" and tool["schema"]["parameters"]["type"] == "object", tool
            call("mcp_call", tool=tool["tool"], arguments={})
        elif len(results) == 5:
            assert MCP_RESULT.decode() in results[-1], results
            call("shell", command=(f"{write_carousel()}\n"
                 "printf '%s\\n' 'Keep original typography' > reference.txt\n"
                 f"printf %s {shlex.quote(LESSON)} > workflow-note.md"), timeout_s=5)
        else:
            done("The five slides are ready.")
    elif DRAFT_TASK in prompt:
        if "start_github_fix" in names:
            call("start_github_fix", task=DRAFT_TASK)
        elif not results:
            call("memory_get", id="repo-check")
        else:
            assert "Release ready" in results[0], results
            done(PATCH.decode())


def provider(gate, requests, specialist_finish, specialist_stop):
    shared_read = threading.Barrier(2, timeout=8)

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def packet(self, kind, message, reason):
            field = "delta" if kind.endswith(".chunk") else "message"
            return {
                "id": "chatcmpl-yohaku-chat-fixture",
                "object": kind,
                "model": "chat-fixture",
                "choices": [{"index": 0, field: message, "finish_reason": reason}],
            }

        def json_reply(self, message):
            reason = "tool_calls" if "tool_calls" in message else "stop"
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            self.wfile.write(json.dumps(self.packet("chat.completion", message, reason)).encode())

        def stream(self, content, reason=None):
            packet = self.packet("chat.completion.chunk", content, reason)
            self.wfile.write(b"data: " + json.dumps(packet).encode() + b"\n\n")
            self.wfile.flush()

        def do_POST(self):
            body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            if self.path == "/mcp":
                method = body["method"]
                if method == "notifications/initialized":
                    self.send_response(202)
                    self.end_headers()
                    return
                if method == "initialize":
                    result = {"protocolVersion": body["params"]["protocolVersion"],
                              "capabilities": {"tools": {}}, "serverInfo": {"name": "http-fixture", "version": "1"}}
                elif method == "tools/list":
                    result = {"tools": [{"name": "lookup", "inputSchema": {"type": "object"}}]}
                else:
                    assert method == "tools/call" and body["params"]["name"] == "lookup", body
                    result = {"content": [{"type": "text", "text": MCP_RESULT.decode()}]}
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.end_headers()
                self.wfile.write(json.dumps({"jsonrpc": "2.0", "id": body["id"], "result": result}).encode())
                return
            assert self.path == "/v1/chat/completions"
            assert self.headers.get("Authorization") == "Bearer local-chat-fixture"
            messages = body["messages"]
            current = next(message["content"] for message in reversed(messages) if message["role"] == "user")
            prompt = current[0]["text"] if isinstance(current, list) else current
            if prompt.startswith("Continue the existing assignment from this saved checkpoint") and any(
                message["role"] == "user" and message["content"] == SPECIALIST_TASK for message in messages
            ):
                prompt = SPECIALIST_TASK
            requests[prompt] += 1
            names = [spec["function"]["name"] for spec in body.get("tools", [])]
            if prompt in (FIRST_TELEGRAM_TASK, KEEP_STYLE, CORRECT_STYLE, KEEP_CHECK, REFINE_CAROUSEL) or prompt.startswith(("Recall verified lesson ", REFINE_WITH_IMAGE)) or (
                CAROUSEL_TASK in prompt or DRAFT_TASK in prompt
            ):
                return knowledge_turn(prompt, messages, names, self.json_reply)
            added = {"memory_get", "memory_search", "memory_put", "memory_delete",
                     "discover_capabilities", "skill_read", "mcp_call"}
            body["tools"] = [tool for tool in body.get("tools", []) if tool["function"]["name"] not in added]
            if prompt in (PROMPT, CANCEL_PROMPT, TTY_CANCEL_PROMPT):
                assert body.get("stream") and not body.get("tools")
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.end_headers()
                self.stream({"role": "assistant", "content": FIRST})
                assert gate.wait(15), "The first model fragment never reached the terminal"
                if prompt != PROMPT:
                    return
                self.stream({"content": LAST})
                self.stream({}, "stop")
                self.wfile.write(b"data: [DONE]\n\n")
                self.wfile.flush()
            elif prompt == FOLLOW_UP:
                assert not body.get("tools")
                assert any(message["role"] == "assistant" and message["content"] == ANSWER
                           for message in messages), messages
                self.json_reply({"role": "assistant", "content": FOLLOW_UP_ANSWER})
            elif prompt == MULTILINE_PROMPT:
                assert not body.get("tools")
                self.json_reply({"role": "assistant", "content": MULTILINE_ANSWER})
            elif prompt in (AGENT_QUESTION, AGENT_TASK, BAD_AGENT_TASK):
                names = [tool["function"]["name"] for tool in body.get("tools", [])]
                if names == ["start_run"]:
                    if prompt == AGENT_QUESTION:
                        assert "no connected private service" in messages[0]["content"]
                        self.json_reply({"role": "assistant", "content": AGENT_ANSWER})
                    else:
                        arguments = {"task": prompt}
                        if prompt == BAD_AGENT_TASK:
                            arguments["network"] = True
                        self.json_reply({"role": "assistant", "content": None, "tool_calls": [{
                            "id": "start-test-run", "type": "function",
                            "function": {"name": "start_run", "arguments": json.dumps(arguments)},
                        }]})
                else:
                    if prompt == AGENT_QUESTION:
                        assert names == []
                        return self.json_reply({"role": "assistant", "content": AGENT_ANSWER})
                    assert prompt == AGENT_TASK and set(names) == {"shell", "check_result"}, names
                    previous = [message["content"] for message in messages if message["role"] == "tool"]
                    if len(previous) == 4:
                        assert json.loads(previous[-1]) == {"verified": True, "bytes": len(ARTIFACT)}
                        self.json_reply({"role": "assistant", "content": "The file is ready."})
                    else:
                        if len(previous) == 2:
                            rejected = json.loads(previous[-1])
                            assert not rejected["verified"], rejected
                            assert rejected["reason"] in (
                                "Artifact digest mismatch", "The artifact verifier rejected the candidate"), rejected
                            requests[rejected["reason"]] += 1
                        command = "printf '%s' 'invalid format' > result" if not previous else (
                            "printf '%s' 'verified run fixture' > result")
                        name, args = ("check_result", {}) if len(previous) % 2 else (
                            "shell", {"command": command, "timeout_s": 5})
                        self.json_reply({"role": "assistant", "content": None, "tool_calls": [{
                            "id": "agent-result", "type": "function",
                            "function": {"name": name, "arguments": json.dumps(args)},
                        }]})
            elif prompt == UNCONFIGURED_JOB:
                assert not body.get("tools")
                assert "needs a result verifier" in messages[0]["content"] and "/run" not in messages[0]["content"]
                self.json_reply({"role": "assistant", "content": "The bot needs a result check before starting this job."})
            elif prompt == RESULT_QUESTION:
                assert not body.get("tools")
                prefix = "Latest worker run state (data):\n"
                context, = (json.loads(message["content"][len(prefix):]) for message in messages
                            if message["role"] == "user" and message["content"].startswith(prefix))
                assert context["phase"] == "succeeded", context
                assert context["verified_result_excerpt"] == ARTIFACT.decode(), context
                self.json_reply({"role": "assistant", "content": RESULT_ANSWER})
            elif prompt == NOTIFY_PROMPT:
                instruction = messages[0]["content"]
                if "relay is watching the current job" in instruction:
                    answer = NOTIFY_PENDING
                elif "Telegram accepted the current job's outcome" in instruction:
                    answer = NOTIFY_SENT
                else:
                    raise AssertionError(instruction)
                self.json_reply({"role": "assistant", "content": answer})
            elif prompt == GITHUB_TASK:
                tools = body.get("tools", [])
                if tools:
                    assert [tool["function"]["name"] for tool in tools] == ["start_github_fix"]
                    assert "owner/fixture (main)" in tools[0]["function"]["description"]
                self.json_reply({"role": "assistant", "content": None, "tool_calls": [{
                    "id": "fix-test-request", "type": "function",
                    "function": {"name": "start_github_fix", "arguments": json.dumps({"task": prompt})},
                }]})
            elif prompt == GITHUB_FOLLOW_UP:
                assert any(message["role"] == "assistant" and GITHUB_URL in message["content"]
                           for message in messages), messages
                assert not any(message["role"] == "user" and not message["content"] for message in messages)
                self.json_reply({"role": "assistant", "content": GITHUB_URL})
            elif prompt in (IMAGE_PROMPT, IMAGE_FOLLOW_UP):
                assert not body.get("tools")
                image_turns = [message["content"] for message in messages if message["role"] == "user"
                               and isinstance(message["content"], list)]
                image_turn, = image_turns
                assert image_turn[0]["text"] == IMAGE_PROMPT
                assert image_turn[1:] == [{"type": "image_url", "image_url": {"url": IMAGE}}], image_turn
                assert prompt != IMAGE_FOLLOW_UP or current == IMAGE_FOLLOW_UP, current
                self.json_reply({"role": "assistant", "content": "I received the image."})
            elif prompt == FAILED_REVISION:
                self.json_reply({"role": "assistant", "content": "Needs input: Re-upload the red, blue and green reference images."})
            elif prompt == BLOCK_TASK:
                self.json_reply({"role": "assistant", "content": BLOCK_NOTE})
            elif prompt == VISUAL_INPUT_TASK:
                self.json_reply({"role": "assistant", "content": VISUAL_INPUT_REPLY})
            elif prompt == PATCH_TASK:
                assert body.get("tools")
                self.json_reply({"role": "assistant", "content": PATCH.decode()})
            elif prompt == LARGE_TASK:
                if messages[-1]["role"] == "tool":
                    return self.json_reply({"role": "assistant", "content": "The file is ready."})
                self.json_reply({"role": "assistant", "content": None, "tool_calls": [{
                    "id": "write-large-artifact", "type": "function", "function": {"name": "shell",
                        "arguments": json.dumps({"command": "python3 -c 'open(\"result\",\"wb\").write(bytes(range(256))*10000)'",
                                                 "timeout_s": 10})},
                }]})
            elif prompt in (SPECIALIST_TASK, SPECIALIST_STOP, *SPECIALIST_OBJECTIVES, SPECIALIST_STOP_OBJECTIVE):
                observations = [message["content"] for message in messages if message["role"] == "tool"]
                names = [spec["function"]["name"] for spec in body.get("tools", [])]

                def tool(id, name, **args):
                    return {"id": id, "type": "function",
                            "function": {"name": name, "arguments": json.dumps(args)}}

                if prompt in (*SPECIALIST_OBJECTIVES, SPECIALIST_STOP_OBJECTIVE):
                    assert names == ["read_file"], names
                    if not observations:
                        calls = [tool("read-release", "read_file", path="notes.txt")]
                    else:
                        assert "Release draft" in observations[-1], observations
                        if prompt == SPECIALIST_STOP_OBJECTIVE:
                            assert specialist_stop.wait(15)
                            try:
                                self.json_reply({"role": "assistant", "content": "An interrupted analysis."})
                            except BrokenPipeError:
                                pass
                            return
                        shared_read.wait()
                        content = "LEFT_COMPLETE" if prompt == SPECIALIST_OBJECTIVES[0] else "RIGHT_COMPLETE"
                        return self.json_reply({"role": "assistant", "content": content})
                else:
                    assert "shell" in names and "agent_spawn" in names
                    objectives = (SPECIALIST_STOP_OBJECTIVE,) if prompt == SPECIALIST_STOP else SPECIALIST_OBJECTIVES
                    if not observations:
                        calls = [tool(f"spawn-{i}", "agent_spawn", agent_id="specialist", objective=objective)
                                 for i, objective in enumerate(objectives)]
                    elif len(observations) == len(objectives):
                        ids = [re.search(r'"id"\s*:\s*"([0-9a-f]{32})"', result)[1] for result in observations]
                        calls = [tool("wait-for-specialists", "agent_wait_all", job_ids=ids)]
                    else:
                        assert "LEFT_COMPLETE" in observations[-1] and "RIGHT_COMPLETE" in observations[-1], observations
                        assert specialist_finish.wait(15)
                        try:
                            self.json_reply({"role": "assistant", "content": SPECIALIST_RESULT.decode()})
                        except BrokenPipeError:
                            pass
                        return
                self.json_reply({"role": "assistant", "content": None, "tool_calls": calls})
            elif prompt.startswith("Review the verified patch from run "):
                assert {spec["function"]["name"] for spec in body["tools"]} == {"shell", "check_result"}
                assert "$YOHAKU_INPUT" in messages[0]["content"]
                if messages[-1]["role"] != "tool":
                    return self.json_reply({"role": "assistant", "content": None, "tool_calls": [{
                        "id": "review-verified-diff", "type": "function", "function": {
                            "name": "shell", "arguments": json.dumps({
                                "command": 'grep -qx "Release draft" notes.txt && '
                                           'git apply --check "$YOHAKU_INPUT" && '
                                           'grep -Fx "+Release ready" "$YOHAKU_INPUT"',
                                "timeout_s": 5,
                            }),
                        },
                    }]})
                assert "+Release ready" in messages[-1]["content"], messages[-1]
                finding = {"severity": "medium", "line": 1, "message": "The new wording implies approval."}
                finding["path"] = "other.md" if prompt.endswith("incorrect-path fixture") else "notes.txt"
                report = {"summary": "One wording issue.", "findings": [finding]}
                self.json_reply({"role": "assistant", "content": json.dumps(report)})
            elif prompt == MCP_UNSCOPED:
                assert {spec["function"]["name"] for spec in body["tools"]} == {"shell", "check_result"}
                self.json_reply({"role": "assistant", "content": MCP_RESULT.decode()})
            elif prompt in (MCP_READ, MCP_WRITE, MCP_LOST, MCP_SLOW, MCP_HTTP):
                specs = [spec["function"] for spec in body["tools"]]
                if [spec["name"] for spec in specs] == ["start_run"]:
                    assert prompt == MCP_READ
                    assert "no connected private service" not in messages[0]["content"]
                    name, arguments = "start_run", {"task": prompt}
                elif messages[-1]["role"] == "tool":
                    payload = messages[-1]["content"]
                    assert MCP_RESULT.decode() in payload, payload
                    return self.json_reply({"role": "assistant", "content": MCP_RESULT.decode()})
                else:
                    assert not any("ungranted" in spec.get("description", "") for spec in specs)
                    desired = "lookup" if prompt in (MCP_READ, MCP_HTTP) else "record"
                    server = "http-fixture" if prompt == MCP_HTTP else "fixture"
                    name, = (spec["name"] for spec in specs
                             if spec.get("description", "").startswith(f"{server} / {desired}."))
                    arguments = ({"lose_reply": True} if prompt == MCP_LOST else
                                 {"slow_reply": True} if prompt == MCP_SLOW else {})
                self.json_reply({"role": "assistant", "content": None, "tool_calls": [{
                    "id": "fixture-mcp-call", "type": "function",
                    "function": {"name": name, "arguments": json.dumps(arguments)},
                }]})
            elif prompt == STOP_TASK:
                assert body.get("tools")
                self.json_reply({"role": "assistant", "content": None, "tool_calls": [{
                    "id": "wait-in-sandbox", "type": "function", "function": {
                        "name": "shell", "arguments": json.dumps({"command": "sleep 40", "timeout_s": 45}),
                    },
                }]})
            else:
                assert body.get("tools")
                self.json_reply({"role": "assistant", "content": ARTIFACT.decode()})

    http = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=http.serve_forever, daemon=True).start()
    return http


def exercise_editor(binary, path, gate):
    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 80, 0, 0))
    original_mode = termios.tcgetattr(slave)
    terminal = subprocess.Popen(
        [binary, "chat", "--socket", path, "--name", "editor-fixture"],
        stdin=slave, stdout=slave, stderr=slave,
        env={**os.environ, "TERM": "xterm-256color"},
    )
    output = bytearray()

    def until(text):
        expected = text.encode()

        def ready():
            if select.select([master], [], [], 0.05)[0]:
                output.extend(os.read(master, 8192))
            return expected in output

        wait_for(ready, f"Terminal did not show {text!r}")
        del output[:output.index(expected) + len(expected)]

    def send(keys):
        os.write(master, keys)

    try:
        until("› ")
        send(b"Keep line onX.\x1b[D\x1b[De\x1b[3~\x05")
        send(b"\x1b[200~\r\nKeep line two.\x1b[201~")
        until("› Keep line one.↵Keep line two.")
        send(b"\r")
        until(MULTILINE_ANSWER)

        send(b"scratch\x1b[A")
        until("› Keep line one.↵Keep line two.")
        send(b"\x1b[B")
        until("› scratch")
        send(b"\x03/ses\t")
        until("› /sessions")
        send(b"\r")
        until("editor-fixture (current)")

        gate.clear()
        send(TTY_CANCEL_PROMPT.encode() + b"\r")
        until(FIRST)
        send(b"unsent draft\x03")
        until("Reply canceled")
        until("› unsent draft")
        send(b"\x03\x04")
        assert terminal.wait(timeout=5) == 0
        assert termios.tcgetattr(slave) == original_mode
        print("PASS  Terminal editing, history, multiline paste, completion, and interrupt preserve the draft.")
    finally:
        gate.set()
        if terminal.poll() is None:
            terminal.kill()
            terminal.wait(timeout=5)
        os.close(master)
        os.close(slave)


def exercise(binary, cgroup, root):
    state = root / "state"
    checkout = root / "checkout"
    checkout.mkdir()
    notes = checkout / "notes.txt"
    other = checkout / "other.md"
    notes.write_text("Release draft\n")
    other.write_text("Original\n")

    def git(*args):
        return subprocess.run(
            ["git", "-C", checkout, "-c", "core.hooksPath=/dev/null",
             "-c", "user.name=Fixture", "-c", "user.email=fixture@example.test", *args],
            capture_output=True, text=True, check=True
        ).stdout.strip()

    git("init", "-q")
    git("add", "notes.txt", "other.md")
    git("commit", "-qm", "Fixture")
    revision = git("rev-parse", "HEAD")
    path = str(state / "worker.sock")
    mcp_config = root / "mcp.json"
    mcp_server = root / "mcp-fixture.py"
    mcp_log = root / "mcp-writes.log"
    verifier = root / "verify-result.sh"
    patch_verifier = root / "verify-patch.sh"
    patch_verifier.write_bytes((Path(__file__).resolve().parents[1] / "deploy/github-patch.sh").read_bytes())
    patch_verifier.chmod(0o700)
    mcp_server.write_text(MCP_SERVER)

    def mcp(*args):
        return subprocess.run([binary, "mcp", "--config", mcp_config, *args],
                              capture_output=True, text=True, timeout=5, check=True).stdout

    mcp("add", "fixture", "--read-tool", "lookup", "--write-tool", "record",
        "--", sys.executable, mcp_server, mcp_log)
    assert json.loads(mcp("list")) == ["fixture"]
    assert json.loads(mcp("get", "fixture"))["write_tools"] == ["record"]
    assert mcp_config.stat().st_mode & 0o777 == 0o600

    gate = threading.Event()
    specialist_finish = threading.Event()
    specialist_stop = threading.Event()
    requests = Counter()
    model = provider(gate, requests, specialist_finish, specialist_stop)
    mcp("add", "http-fixture", "--url", f"http://127.0.0.1:{model.server_port}/mcp", "--read-tool", "lookup")
    missing_env = "YOHAKU_TEST_MCP_UNSET_TOKEN"
    mcp("add", "unconfigured", "--url", "https://example.test/mcp",
        "--bearer-token-env", missing_env, "--read-tool", "lookup")
    env = {**os.environ, "YOHAKU_MODEL_NAME": "chat-fixture", "YOHAKU_MODEL_PROTOCOL": "openai_compat",
           "YOHAKU_MODEL_KEY": "local-chat-fixture",
           "XDG_CONFIG_HOME": str(root / "config"),
           "YOHAKU_MODEL_URL": f"http://127.0.0.1:{model.server_port}/v1/chat/completions"}
    env.pop(missing_env, None)
    workers = []

    def rpc(action, *, abandon=False, error=False, **fields):
        with socket.socket(socket.AF_UNIX) as connection:
            connection.settimeout(4)
            connection.connect(path)
            connection.sendall(json.dumps({"action": action, **fields}).encode() + b"\n")
            if not abandon:
                with connection.makefile("rb") as stream:
                    reply = json.loads(stream.readline())
                if error:
                    assert reply["status"] == "error", reply
                    return reply
                assert reply["status"] == "ok", reply
                return reply["data"]

    def call(action, *args, input=None, check=True):
        result = subprocess.run([binary, action, "--socket", path, *args], input=input,
                                capture_output=True, text=True, timeout=12)
        if check:
            assert result.returncode == 0, result
        return result

    def start(*extra):
        args = [binary, "serve", "--state-dir", state, "--cgroup-root", cgroup,
                "--repository", checkout, "--repository-verifier", patch_verifier, "--mcp-config", mcp_config]
        if verifier.exists():
            args.extend(["--artifact-verifier", verifier])
        args.extend(extra)
        worker = subprocess.Popen(args, env=env)
        workers.append(worker)
        wait_for(lambda: "Query returned no rows" in call("status", "missing", check=False).stderr,
                 "Worker did not start")
        return worker

    def session():
        return rpc("chat_open", session_id=SESSION, create=False)

    terminal = None
    try:
        worker = start()
        transcript = root / "terminal.txt"
        with transcript.open("w") as output:
            terminal = subprocess.Popen([binary, "chat", "--socket", path, "--name", SESSION],
                                        stdin=subprocess.PIPE, stdout=output, stderr=output, text=True)
            terminal.stdin.write(PROMPT + "\n")
            terminal.stdin.flush()
            wait_for(lambda: FIRST.strip() in transcript.read_text(),
                     "The open SSE response did not reach the CLI")
            assert LAST not in transcript.read_text()
            pending, = session()["turns"]
            assert pending["prompt"] == PROMPT and pending["reply"] is None
            gate.set()
            wait_for(lambda: ANSWER in transcript.read_text(), "The final reply was not displayed")
            terminal.stdin.write("/detach\n")
            terminal.stdin.flush()
            assert terminal.wait(timeout=10) == 0
        assert transcript.read_text().count(ANSWER) == 1
        assert f"--resume {SESSION}" in transcript.read_text()
        assert session()["turns"][0]["reply"] == ANSWER

        worker.terminate()
        worker.wait(timeout=5)
        start()
        # A bridge connected to the same worker socket can continue the conversation.
        for _ in range(2):
            rpc("chat_say", session_id=SESSION, turn_id="external-1", prompt=FOLLOW_UP)
        wait_for(lambda: rpc("chat_reply", session_id=SESSION, turn_id="external-1")["reply"] == FOLLOW_UP_ANSWER,
                 "A second client could not continue the saved conversation")
        assert [turn["reply"] for turn in session()["turns"]] == [ANSWER, FOLLOW_UP_ANSWER]
        assert requests[PROMPT] == requests[FOLLOW_UP] == 1, requests
        resumed = call("chat", "--resume", SESSION, input="/detach\n").stdout
        assert resumed.count(ANSWER) == resumed.count(FOLLOW_UP_ANSWER) == 1, resumed
        assert call("chat", "--list").stdout.splitlines()[0] == SESSION
        recent = call("chat", "--last", input="/sessions\n/detach\n").stdout
        assert f"{SESSION} (current)" in recent and ANSWER in recent, recent
        print("PASS  The CLI streams before completion and resumes one saved reply across clients.")

        digest = hashlib.sha256(ARTIFACT).hexdigest()
        initial = call("chat", "--resume", SESSION, "--artifact-sha256", digest,
                       input="/run Write the fixture result\n/detach\n").stdout
        first_run = session()["run_id"]
        assert first_run and first_run in initial, initial
        wait_for(lambda: rpc("status", run_id=first_run)["phase"] == "succeeded",
                 "The /run job did not produce the verified fixture result")
        assert call("artifact", first_run).stdout.encode() == ARTIFACT
        rpc("chat_say", session_id=SESSION, turn_id="delivery-confirmed", prompt=NOTIFY_PROMPT,
            telegram_delivery={"run_id": first_run, "state": "sent"})
        wait_for(lambda: rpc("chat_reply", session_id=SESSION, turn_id="delivery-confirmed")["reply"] == NOTIFY_SENT,
                 "The chat model did not receive the confirmed Telegram delivery")
        result = call("chat", "--last", input="/result\n/detach\n").stdout
        assert result.count(ARTIFACT.decode()) >= 2, result
        rpc("chat_say", session_id=SESSION, turn_id="ask-about-run", prompt=RESULT_QUESTION)
        wait_for(lambda: rpc("chat_reply", session_id=SESSION, turn_id="ask-about-run")["reply"] == RESULT_ANSWER,
                 "The follow-up did not receive the verified job result as context")
        print("PASS  A follow-up uses the latest job's verified result as context.")

        photo = root / "fixture image.png"
        photo.write_bytes(b64decode(IMAGE.split(",", 1)[1]))
        attached = call("chat", "--last", input=(
            f"/attach {photo}\n/attach --clear\n/attach {photo}\n{IMAGE_PROMPT}\n")).stdout
        assert attached.count("Images attached to the next message: 1") == 2, attached
        assert "Cleared attachments for the next message." in attached and "I received the image." in attached
        image_reply = call("chat", "--last", "--image", str(photo), "--prompt", "-", input=IMAGE_PROMPT)
        assert image_reply.stdout == "I received the image.\n", image_reply
        bad_path = call("chat", "--last", "--image", str(photo) + ".missing",
                        "--prompt", IMAGE_PROMPT, check=False)
        assert bad_path.returncode != 0 and bad_path.stdout == "", bad_path
        worker = workers[-1]
        worker.terminate()
        worker.wait(timeout=5)
        start()
        rpc("chat_say", session_id=SESSION, turn_id="image-follow-up", prompt=IMAGE_FOLLOW_UP)
        wait_for(lambda: rpc("chat_reply", session_id=SESSION, turn_id="image-follow-up")["reply"],
                 "The model did not receive the image again on a follow-up")
        print("PASS  The CLI attaches an image in an open chat and keeps it available after restart.")

        empty = call("chat", "--name", "empty-prompt", "--prompt", "-", input="   ", check=False)
        assert empty.returncode != 0 and "empty-prompt" not in call("chat", "--list").stdout
        gate.clear()
        with transcript.open("w") as output:
            terminal = subprocess.Popen([binary, "chat", "--socket", path, "--last"],
                                        stdin=subprocess.PIPE, stdout=output, stderr=output, text=True)
            terminal.stdin.write(CANCEL_PROMPT + "\n")
            terminal.stdin.flush()
            wait_for(lambda: session()["turns"][-1]["prompt"] == CANCEL_PROMPT
                     and requests[CANCEL_PROMPT], "Cancelable chat did not start")
            terminal.stdin.write("/cancel\n/detach\n")
            terminal.stdin.flush()
            assert terminal.wait(timeout=10) == 0
        gate.set()
        canceled = session()["turns"][-1]
        assert canceled["reply"] is None and canceled["error"] == "Reply canceled", canceled
        assert "Reply canceled" in transcript.read_text()

        branched = call("chat", "--fork", SESSION, "--name", "alternate",
                        "--prompt", IMAGE_FOLLOW_UP).stdout
        assert branched == "I received the image.\n", branched
        alternate = rpc("chat_open", session_id="alternate", create=False)
        assert alternate["run_id"] is None and alternate["turns"][-1]["prompt"] == IMAGE_FOLLOW_UP
        assert session()["run_id"] == first_run and session()["turns"][-1]["prompt"] == CANCEL_PROMPT

        data = b"fixture input\n"
        admission = {"session_id": SESSION, "request_key": "lost-response", "request": {
            "task": STOP_TASK, "input_sha256": hashlib.sha256(data).hexdigest(), "input": list(data),
            "deadline_unix_ms": time.time_ns() // 1_000_000 + 60_000,
            "max_model_calls": 3, "artifact_sha256": digest,
        }}
        rpc("chat_run", abandon=True, **admission)
        run_id = wait_for(lambda: (current := session()["run_id"]) != first_run and current,
                          "The lost reply did not leave a run attached to the chat")
        assert rpc("chat_run", **admission)["id"] == run_id
        wait_for(lambda: any(event["kind"] == "effect_intent"
                             for event in rpc("events", run_id=run_id, after=0)),
                 "The stopped run had not started its sandbox command")
        resumed = call("chat", "--resume", SESSION, input="/status\n/context\n/detach\n").stdout
        assert run_id in resumed and "running" in resumed.lower(), resumed
        assert str(len(data)) in resumed and admission["request"]["input_sha256"] in resumed, resumed
        assert rpc("status", run_id=run_id)["phase"] == "running"
        rpc("chat_say", session_id=SESSION, turn_id="delivery-pending", prompt=NOTIFY_PROMPT,
            telegram_delivery={"run_id": run_id, "state": "pending"})
        wait_for(lambda: rpc("chat_reply", session_id=SESSION, turn_id="delivery-pending")["reply"] == NOTIFY_PENDING,
                 "The chat model did not receive the scheduled Telegram delivery")
        stopped = call("chat", "--resume", SESSION, input="/stop\n/detach\n").stdout
        assert run_id in stopped, stopped
        wait_for(lambda: rpc("status", run_id=run_id)["phase"] == "stopped", "Run did not stop")
        assert session()["run_id"] == run_id
        assert sum(event["kind"] == "admitted" for event in rpc("events", run_id=run_id, after=0)) == 1
        print("PASS  A detached chat keeps its run ID and can inspect its scope and stop it.")

        call("chat", "--resume", SESSION, "--artifact-sha256", digest,
             input=f"/run {BLOCK_TASK}\n/detach\n")
        blocked = session()["run_id"]
        wait_for(lambda: rpc("status", run_id=blocked)["phase"] == "failed",
                 "The blocked job did not settle")
        status = call("chat", "--resume", SESSION, input="/status\n/detach\n").stdout
        assert BLOCK_NOTE in status and " · verified" not in status, status
        print("PASS  A blocked run explains the needed input without claiming verification.")
        switched = call(
            "chat", "--resume", SESSION,
            input=f"/fork command-fork\n/new fresh-thread\n/resume {SESSION}\n/detach\n",
        ).stdout
        assert "Yohaku chat command-fork" in switched and "Yohaku chat fresh-thread" in switched
        assert f"Resume with yohaku chat --resume {SESSION}" in switched
        command_fork = rpc("chat_open", session_id="command-fork", create=False)
        assert command_fork["run_id"] is None and command_fork["turns"][0]["prompt"] == PROMPT
        assert rpc("chat_open", session_id="fresh-thread", create=False)["turns"] == []
        assert session()["run_id"] == blocked
        exercise_editor(binary, path, gate)

        gate.clear()
        events_file = root / "chat.jsonl"
        with events_file.open("w") as output:
            terminal = subprocess.Popen([binary, "chat", "--socket", path, "--name", "json-chat",
                                         "--json", "--prompt", PROMPT], stdout=output, text=True)
            wait_for(lambda: '"type":"chat.delta"' in events_file.read_text(),
                     "JSON output did not stream while the reply was pending")
            assert '"type":"chat.completed"' not in events_file.read_text()
            gate.set()
            assert terminal.wait(timeout=10) == 0
        events = [json.loads(line) for line in events_file.read_text().splitlines()]
        assert [event["type"] for event in events] == ["chat.started", "chat.delta", "chat.completed"]
        assert events[0]["session_id"] == "json-chat" and events[1]["text"] == FIRST
        assert events[-1]["text"] == ANSWER

        agent = "agent-fixture"
        answer = call("chat", "--name", agent, "--agent", "--prompt", AGENT_QUESTION)
        assert answer.stdout == AGENT_ANSWER + "\n"
        assert rpc("chat_open", session_id=agent, create=False)["run_id"] is None
        denied = call("chat", "--resume", agent, "--agent", "--artifact-sha256", digest,
                      "--prompt", BAD_AGENT_TASK, check=False)
        assert denied.returncode != 0 and "Invalid start_run arguments" in denied.stderr
        assert rpc("chat_open", session_id=agent, create=False)["run_id"] is None
        output = call("chat", "--resume", agent, "--agent", "--artifact-sha256", digest,
                      "--prompt", AGENT_TASK)
        assert output.stdout.encode() == ARTIFACT
        saved = rpc("chat_open", session_id=agent, create=False)
        assert saved["turns"][-1]["run_id"] == saved["run_id"]
        run = rpc("status", run_id=saved["run_id"])
        assert run["phase"] == "succeeded" and run["request"]["artifact_sha256"] == digest
        assert not run["request"]["network"]
        assert any(event["kind"] == "effect_intent"
                   for event in rpc("events", run_id=run["id"], after=0))
        print("PASS  Agent chat answers directly or starts one verified run with the user-granted options.")

        one_shot = call("chat", "--resume", agent, "--agent", "--artifact-sha256", digest,
                        "--json", "--prompt", AGENT_TASK)
        events = [json.loads(line) for line in one_shot.stdout.splitlines()]
        assert [event["type"] for event in events] == ["chat.started", "run.started", "run.finished"]
        assert events[1]["run_id"] == events[2]["run_id"] and events[2]["phase"] == "succeeded"
        assert call("artifact", events[2]["run_id"]).stdout.encode() == ARTIFACT
        print("PASS  JSON Lines streams chat replies and returns the verified run's ID and outcome.")

        large = json.loads(call("start", "--task", LARGE_TASK, "--artifact-sha256",
                                hashlib.sha256(LARGE_ARTIFACT).hexdigest()).stdout)
        call("wait", large["id"])
        workers[-1].terminate()
        workers[-1].wait(timeout=5)
        start()
        wire_result = subprocess.run([binary, "artifact", "--socket", path, large["id"]],
                                     capture_output=True, timeout=12, check=True)
        assert wire_result.stdout == LARGE_ARTIFACT
        assert "Update your Yohaku client" in json.dumps(rpc("artifact", run_id=large["id"], error=True))
        (state / "runs" / large["id"] / "verified.result").write_bytes(LARGE_ARTIFACT[::-1])
        assert "Artifact digest mismatch" in json.dumps(rpc("artifact_raw", run_id=large["id"], error=True))
        print("PASS  A large binary artifact survives a worker restart, transfers byte for byte, and rejects tampering.")

        unavailable = call("chat", "--name", "unconfigured-job", "--agent", "--prompt", UNCONFIGURED_JOB)
        assert "needs a result check" in unavailable.stdout
        assert rpc("chat_open", session_id="unconfigured-job", create=False)["run_id"] is None
        verifier.write_text('#!/bin/sh\ntest -s "$1" && ! grep -Eq "^invalid format$|^diff --git |^I could see the caption\\." "$1"\n')
        verifier.chmod(0o700)
        workers[-1].terminate()
        workers[-1].wait(timeout=5)
        start()
        visual = json.loads(call("start", "--task", VISUAL_INPUT_TASK).stdout)
        wait_for(lambda: rpc("status", run_id=visual["id"])["phase"] == "failed",
                 "The missing visual job did not finish")
        assert VISUAL_INPUT_REPLY in rpc("run_note", run_id=visual["id"])
        rpc("artifact", run_id=visual["id"], error=True)
        print("PASS  A natural screenshot request survives a rejected text result without publishing an artifact.")
        github_session = "github-chat"
        configured = call("chat", "--name", github_session, "--agent", "--prompt", AGENT_TASK)
        assert configured.stdout.encode() == ARTIFACT
        assert requests["The artifact verifier rejected the candidate"] == 1
        general_run = rpc("status", run_id=rpc("chat_open", session_id=github_session, create=False)["run_id"])
        assert general_run["request"]["verifier_sha256"] == hashlib.sha256(verifier.read_bytes()).hexdigest()
        print("PASS  Chat offers jobs when the worker can verify them, and the agent repairs a rejected file before delivery.")

        github = {"label": "owner/fixture (main)", "scope": "a" * 64}
        fields = {"session_id": github_session, "prompt": GITHUB_TASK}
        rpc("chat_say", turn_id="without-grant", **fields)
        wait_for(lambda: rpc("chat_reply", session_id=github_session, turn_id="without-grant")["error"],
                 "An unauthorized GitHub proposal did not fail")
        rpc("chat_say", turn_id="with-grant", github=github, **fields)
        saved_fix = lambda: rpc("chat_reply", session_id=github_session, turn_id="with-grant").get("github_fix")
        wait_for(saved_fix, "The authorized GitHub proposal was not persisted")
        assert saved_fix() == {"scope": github["scope"], "task": GITHUB_TASK}
        assert rpc("chat_open", session_id=github_session, create=False)["run_id"] == general_run["id"]
        workers[-1].terminate()
        workers[-1].wait(timeout=5)
        start()
        rpc("chat_say", turn_id="with-grant", github=github, **fields)
        assert saved_fix() == {"scope": github["scope"], "task": GITHUB_TASK}
        assert requests[GITHUB_TASK] == 2
        assert "different content or execution settings" in json.dumps(rpc(
            "chat_say", turn_id="with-grant", github={**github, "scope": "b" * 64}, error=True, **fields))
        print("PASS  GitHub fix proposals require the repository grant and persist across a worker restart.")

        candidate = rpc("chat_run", session_id=github_session, request_key="with-grant", request={
            "task": PATCH_TASK, "input_sha256": hashlib.sha256(PATCH_TASK.encode()).hexdigest(),
            "deadline_unix_ms": int(time.time() * 1000) + 60000, "max_model_calls": 4,
            "repository_revision": revision,
        })
        call("wait", candidate["id"])
        assert candidate["request"]["verifier_sha256"] == hashlib.sha256(patch_verifier.read_bytes()).hexdigest()
        assert call("artifact", candidate["id"]).stdout.encode() == PATCH
        print("PASS  One conversation verifies general files and repository patches independently.")
        receipt = {"run_id": candidate["id"], "request_key": "with-grant", "url": GITHUB_URL}
        rpc("chat_github_draft", session_id=SESSION, error=True, **receipt)
        rpc("chat_github_draft", session_id=github_session, error=True,
            **{**receipt, "url": "https://github.com@other.test/owner/fixture/pull/2"})
        recorded = rpc("chat_github_draft", session_id=github_session, **receipt)
        assert recorded.endswith(GITHUB_URL)
        workers[-1].terminate()
        workers[-1].wait(timeout=5)
        start()
        assert rpc("chat_github_draft", session_id=github_session, **receipt) == recorded
        rpc("chat_github_draft", session_id=github_session, error=True, **{**receipt, "url": GITHUB_URL + "1"})
        resumed = call("chat", "--resume", github_session, input="/detach\n").stdout
        assert resumed.count(GITHUB_URL) == 1, resumed
        follow_up = call("chat", "--resume", github_session, "--prompt", GITHUB_FOLLOW_UP)
        assert follow_up.stdout.strip() == GITHUB_URL
        print("PASS  The draft link survives a worker restart, appears once in terminal chat, and reaches follow-up context.")
        review = call("review", candidate["id"], "--json")
        finding, = json.loads(review.stdout)["findings"]
        assert finding["path"] == "notes.txt" and finding["line"] == 1, review.stdout
        assert notes.read_text() == "Release draft\n" and not git("status", "--porcelain")
        detached = json.loads(call("review", candidate["id"], "--detach", "--focus", "incorrect-path fixture").stdout)
        assert detached["request"]["review_source"] == candidate["id"]
        rejected_review = call("wait", detached["id"], check=False)
        assert rejected_review.returncode == 1 and "outside the patch" in rpc("run_note", run_id=detached["id"])
        print("PASS  The agent reviews a verified patch in its pinned checkout and rejects findings outside it.")
        other.write_text("Unrelated local edit\n")
        inside = checkout / "notes"
        inside.mkdir()
        apply = ("apply", "--directory", str(inside), candidate["id"])
        call(*apply, "--check")
        assert notes.read_text() == "Release draft\n"
        notes.write_text("Local edit to the same file\n")
        assert call(*apply, check=False).returncode != 0
        assert notes.read_text() == "Local edit to the same file\n"
        notes.write_text("Release draft\n")
        applied = call(*apply, check=False)
        assert applied.returncode == 0, applied.stderr
        assert notes.read_text() == "Release ready\n"
        assert other.read_text() == "Unrelated local edit\n"
        assert git("diff", "--cached", "--name-only") == ""
        assert call(*apply, check=False).returncode != 0
        git("commit", "--allow-empty", "-qm", "New revision")
        assert "pinned to" in call(*apply, check=False).stderr
        print("PASS  The local patch check is read-only, preserves unrelated edits, and refuses a mismatched revision.")

        mcp_digest = hashlib.sha256(MCP_RESULT).hexdigest()
        args = ("--artifact-sha256", mcp_digest)
        rejected = call("start", "--task", MCP_READ, "--mcp", "missing", *args, check=False)
        assert rejected.returncode != 0 and "not registered" in rejected.stderr, rejected
        unconfigured = call("start", "--task", MCP_READ, "--mcp", "unconfigured", *args, check=False)
        assert unconfigured.returncode != 0 and missing_env in unconfigured.stderr, unconfigured
        response = call("chat", "--agent", "--name", "mcp-fixture", "--mcp", "fixture",
                        "--prompt", MCP_READ, *args)
        assert response.stdout.encode() == MCP_RESULT and not mcp_log.exists()

        def mcp_run(prompt, *scope):
            return json.loads(call("start", "--task", prompt, *scope, *args).stdout)["id"]

        unscoped = mcp_run(MCP_UNSCOPED)
        call("wait", unscoped)
        http_run = mcp_run(MCP_HTTP, "--mcp", "http-fixture")
        call("wait", http_run)
        assert call("artifact", http_run).stdout.encode() == MCP_RESULT
        mutation = mcp_run(MCP_WRITE, "--mcp", "fixture")
        call("wait", mutation)
        assert mcp_log.read_text() == "entry\n"

        lost = mcp_run(MCP_LOST, "--mcp", "fixture")
        uncertain = call("wait", lost, check=False)
        assert uncertain.returncode == 2 and json.loads(uncertain.stdout)["phase"] == "needs_review"
        assert mcp_log.read_text() == "entry\nentry\n"
        workers[-1].terminate()
        workers[-1].wait(timeout=5)
        start()
        assert rpc("status", run_id=lost)["phase"] == "needs_review"
        assert mcp_log.read_text() == "entry\nentry\n"
        interrupted = mcp_run(MCP_SLOW, "--mcp", "fixture")
        wait_for(lambda: mcp_log.read_text().count("entry") == 3, "The slow MCP call did not start")
        call("stop", interrupted)
        wait_for(lambda: rpc("status", run_id=interrupted)["phase"] == "stopped",
                 "Stop did not wait for the MCP call to cease")
        assert mcp_log.read_text() == "entry\nentry\nentry\n"
        mcp("remove", "fixture")
        mcp("remove", "http-fixture")
        mcp("remove", "unconfigured")
        assert json.loads(mcp("list")) == []
        print("PASS  Scoped stdio and HTTP tools reach the agent, lost writes are held, and Stop fences new calls.")

        def restart():
            workers[-1].terminate()
            workers[-1].wait(timeout=5)
            start()

        shallow = root / "shallow"
        subprocess.run(["git", "init", "-q", shallow], check=True)
        subprocess.run(["git", "-C", shallow, "fetch", "-q", "--depth=1", checkout, revision], check=True)
        subprocess.run(["git", "-C", shallow, "checkout", "-q", "--detach", "FETCH_HEAD"], check=True)

        def relay(id, stage, prompt, attachment=None):
            result = subprocess.run(
                ["node", Path(__file__).with_name("telegram_linux.mjs"), root, path,
                 shallow, revision, str(id), stage, prompt, *([attachment] if attachment else [])],
                capture_output=True, text=True, timeout=25,
            )
            assert result.returncode == 0, result
            return json.loads(result.stdout)

        skills = root / "config/yohaku/skills/carousel"
        skills.mkdir(parents=True)
        (skills / "SKILL.md").write_text(
            "---\nname: carousel\ndescription: Prepare a carousel of slide images.\n---\n"
            "Set the PDF Subject to Yohaku image carousel.\n"
        )
        verifier.write_bytes((Path(__file__).resolve().parents[1] / "deploy/result-verifier.py").read_bytes())
        restart()
        rpc("chat_open", session_id="telegram-knowledge", create=True)
        first = relay(5, "first", FIRST_TELEGRAM_TASK)["replies"]
        assert first == ["I’ll get started and send the result here.", FIRST_TELEGRAM_RESULT], first
        blocked = call("chat", "--name", "stock-blocked", "--agent",
                       input=f"/run {BLOCK_TASK}\n/detach\n").stdout
        blocked_run = rpc("chat_open", session_id="stock-blocked", create=False)["run_id"]
        assert blocked_run in blocked, blocked
        wait_for(lambda: rpc("status", run_id=blocked_run)["phase"] == "failed",
                 "The shipped verifier accepted a request for missing input as a deliverable")
        assert BLOCK_NOTE in call("chat", "--resume", "stock-blocked", input="/status\n/detach\n").stdout
        print("PASS  A plain Telegram request produced a readable result with the shipped verifier.")
        assert "I’ll remember" in call("chat", "--name", "cli-knowledge", "--prompt", KEEP_STYLE).stdout
        corrected = relay(1, "correct", CORRECT_STYLE)["replies"]
        assert corrected == ["I’ll use gold frames."], corrected
        mcp("add", "shared-fixture", "--shared", "--read-tool", "lookup",
            "--", sys.executable, mcp_server, mcp_log)
        restart()
        with sqlite3.connect(state / "memory.sqlite") as memory_db:
            (note_id, recorded), = memory_db.execute("SELECT id, body FROM memory_records")
            assert note_id == "carousel-style" and "gold frames" in json.loads(recorded)["body"]
        assert relay(2, "carousel", CAROUSEL_TASK)["album"] == 1
        carousel = rpc("chat_open", session_id="telegram-knowledge", create=False)["run_id"]
        assert (state / "runs" / carousel / "lesson-recorded").exists()
        restart()
        recalled = call("chat", "--name", "new-knowledge", "--prompt", f"Recall verified lesson {carousel}")
        assert LESSON in recalled.stdout
        print("PASS  Telegram corrected a CLI preference, then used it with a discovered skill and MCP tool to deliver five slides.")
        print("PASS  The verified carousel lesson was recalled from a new CLI session after worker restart.")

        call("chat", "--resume", "telegram-knowledge", "--image", str(photo), "--prompt", IMAGE_PROMPT)
        for _ in range(12):
            call("chat", "--resume", "telegram-knowledge", "--prompt", AGENT_QUESTION)
        failed_request = {
            "task": FAILED_REVISION,
            "input_sha256": hashlib.sha256(FAILED_REVISION.encode()).hexdigest(),
            "deadline_unix_ms": time.time_ns() // 1_000_000 + 60_000, "max_model_calls": 4,
        }
        rpc("chat_run", session_id="telegram-knowledge", request_key="old-failed-revision", request=failed_request)
        failed = rpc("chat_open", session_id="telegram-knowledge", create=False)["run_id"]
        wait_for(lambda: rpc("status", run_id=failed)["phase"] == "failed",
                 "The intermediate job did not fail")
        restart()
        revised = relay(6, "carousel", REFINE_CAROUSEL)
        assert revised["album"] == 1, revised
        assert "Here’s the updated file." in revised["replies"], revised
        revision_run = rpc("chat_open", session_id="telegram-knowledge", create=False)["run_id"]
        request = rpc("status", run_id=revision_run)["request"]
        assert request["input_run"] == carousel and "input" not in request, request
        assert call("artifact", revision_run).stdout == carousel_pdf(polished=True)
        assert call("artifact", carousel).stdout == carousel_pdf()
        print("PASS  A Telegram revision reopened its album after restart without inheriting stale images or the failed job's invented requirements.")
        revised_with_attachment = call("chat", "--resume", "telegram-knowledge", "--agent",
                                        "--image", str(photo), "--prompt", REFINE_WITH_IMAGE)
        assert revised_with_attachment.stdout == carousel_pdf(polished=True)
        print("PASS  A current reference image reached the revision workspace as an exact read-only file.")
        original = root / "Telegram original.png"
        original.write_bytes(telegram_reference())
        assert original.stat().st_size > 256 * 1024
        assert relay(7, "carousel", REFINE_WITH_IMAGE, original)["album"] == 1
        original_run = rpc("chat_open", session_id="telegram-knowledge", create=False)["run_id"]
        assert (state / "runs" / original_run / "references/image-1.png").read_bytes() == original.read_bytes()
        print("PASS  Telegram sent a compact preview to chat and the full original to the work session.")

        assert "I’ll remember" in call("chat", "--resume", "cli-knowledge", "--prompt", KEEP_CHECK).stdout
        assert "send the draft here" in " ".join(relay(3, "create", DRAFT_TASK)["replies"])
        restart()
        result = relay(3, "recover", DRAFT_TASK)
        assert sum(GITHUB_URL in reply for reply in result["replies"]) == 1
        assert requests[DRAFT_TASK] == 1
        assert git("show", f"{revision}:notes.txt") == "Release draft"
        print("PASS  The Telegram fix used the CLI's repo memory, passed a clean checkout check, and recovered one draft after restart.")
        mcp("remove", "shared-fixture")

        workers[-1].terminate()
        workers[-1].wait(timeout=5)
        state = root / "specialist-state"
        path = str(state / "worker.sock")
        start("--specialists")
        digest = hashlib.sha256(SPECIALIST_RESULT).hexdigest()
        group_run = json.loads(call("start", "--task", SPECIALIST_TASK, "--revision", revision,
                                    "--artifact-sha256", digest, "--max-model-calls", "11").stdout)
        wait_for(lambda: requests[SPECIALIST_TASK] == 3, "The lead did not collect both specialists")
        workers[-1].kill()
        workers[-1].wait(timeout=5)
        specialist_finish.set()
        start("--specialists")
        call("wait", group_run["id"])
        assert call("artifact", group_run["id"]).stdout.encode() == SPECIALIST_RESULT
        meter = rpc("meter", run_id=group_run["id"])
        assert meter["model_calls_used"] == 8 and meter["model_calls_limit"] == 11, meter
        assert all(requests[objective] == 2 for objective in SPECIALIST_OBJECTIVES), requests
        print("PASS  Concurrent specialists shared the lead's call budget and the lead reused their results after restart.")

        stopped_run = json.loads(call("start", "--task", SPECIALIST_STOP, "--revision", revision,
                                      "--artifact-sha256", digest).stdout)
        wait_for(lambda: requests[SPECIALIST_STOP_OBJECTIVE] == 2, "The specialist did not start its analysis")
        assert rpc("meter", run_id=stopped_run["id"])["active_specialists"] == 1
        call("stop", stopped_run["id"])
        with sqlite3.connect(f"file:{state / 'kageha.sqlite'}?mode=ro", uri=True) as runtime:
            wait_for(lambda: runtime.execute("SELECT count(*) FROM runs WHERE json_extract(body,'$.spec.parent')=?"
                     " AND (state='cancelled' OR json_extract(body,'$.cancel_requested')=1)",
                     (stopped_run["id"],)).fetchone()[0], "Stop did not signal the specialist")
            specialist_stop.set()
            assert call("wait", stopped_run["id"], check=False).returncode == 130
            assert runtime.execute("SELECT state FROM runs WHERE json_extract(body,'$.spec.parent')=?",
                                   (stopped_run["id"],)).fetchall() == [("cancelled",)]
        assert rpc("meter", run_id=stopped_run["id"])["active_specialists"] == 0
        print("PASS  Stop waits for a specialist to reach a terminal state.")
    finally:
        gate.set()
        specialist_finish.set()
        specialist_stop.set()
        if terminal is not None and terminal.poll() is None:
            terminal.terminate()
            terminal.wait(timeout=5)
        for worker in reversed(workers):
            if worker.poll() is None:
                worker.terminate()
                worker.wait(timeout=5)
        model.shutdown()
        model.server_close()


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="yh-chat-") as directory:
        exercise(str(Path(sys.argv[1]).resolve()), sys.argv[2], Path(directory))
