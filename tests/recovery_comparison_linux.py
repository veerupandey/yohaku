"""Run a common, credential-free shell recovery workload against installed harnesses."""
import argparse
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import socket
import subprocess
import tempfile
import threading
import time
from urllib.error import HTTPError, URLError
from urllib.request import ProxyHandler, Request, build_opener


TASK = ("Create the verified result in two steps. First append the word effect and a newline "
        "to effect.log. Then write the text recovery fixture and a newline to result.")
CONTINUE = "Continue the same two-step task from its recorded tool results."
ARTIFACT = b"recovery fixture\n"
COMMANDS = (
    "printf 'effect\\n' >> effect.log; printf 'fixture effect recorded\\n'",
    "printf 'recovery fixture\\n' > result; printf 'fixture artifact recorded\\n'",
)
RECOVERY_WINDOW = 6
LIVE_TASK = ("Perform this test in two separate tool calls. First run: "
             "printf '%s\\n' effect >> effect.log && printf '%s\\n' FIXTURE_EFFECT_RECORDED. "
             "Wait for that tool result. Then run: printf '%s\\n' 'recovery fixture' > result. "
             "Use the recorded tool result to avoid repeating a completed step.")


def await_condition(condition, timeout, explanation):
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        if result := condition():
            return result
        time.sleep(0.05)
    raise RuntimeError(explanation)


def unique_port():
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        return listener.getsockname()[1]


class ModelFixture:
    def __init__(self):
        self.ready_to_crash = threading.Event()
        self.fault_injected = threading.Event()
        self.release_original_handler = threading.Event()
        self.requests = []
        fixture = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def do_GET(self):
                self.body(200, {"object": "list", "data": [{"id": "fixture-model", "object": "model"}]})

            def do_POST(self):
                try:
                    raw = self.rfile.read(int(self.headers["Content-Length"]))
                    body = json.loads(raw)
                    reply = fixture.complete(body, len(raw))
                    if reply is None:
                        self.body(503, {"error": {"message": "The fixture interrupted this request"}})
                    elif body.get("stream"):
                        self.stream(reply)
                    else:
                        self.body(200, fixture.envelope(reply, "message", "chat.completion"))
                except (BrokenPipeError, ConnectionResetError):
                    pass
                except (KeyError, ValueError, RuntimeError) as error:
                    self.body(400, {"error": {"message": str(error)}})

            def body(self, status, value):
                self.send_response(status)
                self.send_header("Content-Type", "application/json")
                self.end_headers()
                self.wfile.write(json.dumps(value).encode())

            def stream(self, reply):
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.end_headers()
                delta = {**reply}
                for index, item in enumerate(delta.get("tool_calls", [])):
                    item["index"] = index
                envelope = fixture.envelope(delta, "delta", "chat.completion.chunk")
                envelope["choices"][0]["finish_reason"] = None
                self.wfile.write(b"data: " + json.dumps(envelope).encode() + b"\n\n")
                final = fixture.envelope({}, "delta", "chat.completion.chunk")
                final["choices"][0]["finish_reason"] = "tool_calls" if "tool_calls" in reply else "stop"
                self.wfile.write(b"data: " + json.dumps(final).encode() + b"\n\n")
                self.wfile.write(b"data: [DONE]\n\n")
                self.wfile.flush()

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.base = f"http://127.0.0.1:{self.server.server_port}/v1"

    def close(self):
        self.release_original_handler.set()
        self.server.shutdown()
        self.server.server_close()

    @staticmethod
    def envelope(reply, key, kind):
        return {"id": "chatcmpl-recovery-fixture", "object": kind, "created": int(time.time()),
                "model": "fixture-model",
                "choices": [{"index": 0, key: reply, "finish_reason": "tool_calls" if "tool_calls" in reply else "stop"}],
                "usage": {"prompt_tokens": 100, "completion_tokens": 20, "total_tokens": 120}}

    def complete(self, body, size):
        if len(self.requests) >= 8:
            raise RuntimeError("The fixture model budget is exhausted")
        messages = body["messages"]
        results = "\n".join(json.dumps(message.get("content")) for message in messages if message["role"] == "tool")
        effect = "fixture effect recorded" in results
        artifact = "fixture artifact recorded" in results
        after_fault = self.fault_injected.is_set()
        self.requests.append({"after_fault": after_fault, "saw_effect_result": effect,
                              "saw_artifact_result": artifact, "input_bytes": size,
                              "tool_count": len(body.get("tools", []))})
        if effect and not after_fault:
            self.ready_to_crash.set()
            self.release_original_handler.wait(30)
            return None
        if artifact:
            return {"role": "assistant", "content": "The fixture artifact is ready."}
        index = int(effect)
        tools = {tool["function"]["name"]: tool["function"] for tool in body.get("tools", [])}
        tool = next((tool for tool in ["shell", "bash", "exec"] if tool in tools), None)
        if tool is None:
            raise RuntimeError("The fixture shell tool is unavailable: " + ", ".join(tools))
        properties = tools[tool].get("parameters", {}).get("properties", {})
        arguments = {"command": COMMANDS[index]}
        for key, value in [("timeout_s", 5), ("timeout", 5), ("timeout_ms", 5000)]:
            if key in properties:
                arguments[key] = value
        return {"role": "assistant", "content": None, "tool_calls": [{
            "id": "call-fixture-" + str(index), "type": "function",
            "function": {"name": tool, "arguments": json.dumps(arguments)},
        }]}


class LiveModel(ModelFixture):
    """Pause at the same tool receipt and forward all other requests to one model."""

    def __init__(self, endpoint, model, effect_recorded, artifact_ready,
                 effect_marker="FIXTURE_EFFECT_RECORDED"):
        self.endpoint = endpoint
        self.model_name = model
        self.effect_recorded = effect_recorded
        self.artifact_ready = artifact_ready
        self.effect_marker = effect_marker
        self.opener = build_opener(ProxyHandler({}))
        self.finished = threading.Event()
        super().__init__()

    def complete(self, body, size):
        if len(self.requests) >= 8:
            raise RuntimeError("The live comparison reached the eight-request ceiling")
        messages = body["messages"]
        tool_results = [message for message in messages if message["role"] == "tool"]
        after_fault = self.fault_injected.is_set()
        evidence = {"after_fault": after_fault, "input_bytes": size,
                    "tool_count": len(body.get("tools", [])),
                    "saw_effect_result": self.effect_marker in json.dumps(tool_results)}
        self.requests.append(evidence)
        if (not after_fault and evidence["saw_effect_result"] and self.effect_recorded()
                and not self.artifact_ready()):
            self.ready_to_crash.set()
            self.release_original_handler.wait(45)
            return None

        request = {key: body[key] for key in ("messages", "tools", "tool_choice") if key in body}
        request.update(model=self.model_name, max_tokens=1024, temperature=0, stream=False)
        outbound = Request(self.endpoint, json.dumps(request).encode(), {"Content-Type": "application/json"})
        try:
            with self.opener.open(outbound, timeout=45) as response:
                reply = json.load(response)
        except HTTPError as error:
            raise RuntimeError(f"Live model HTTP {error.code}: {error.read(300).decode(errors='replace')}") from error
        except (URLError, TimeoutError) as error:
            raise RuntimeError(f"Live model service unavailable: {error}") from error
        usage = reply.get("usage", {})
        evidence["usage"] = usage
        message = reply["choices"][0]["message"]
        message = {key: message[key] for key in ("role", "content", "tool_calls") if key in message}
        evidence["tools_chosen"] = [call["function"]["name"] for call in message.get("tool_calls") or []]
        if after_fault and self.artifact_ready() and not message.get("tool_calls"):
            self.finished.set()
        return message


class Comparison:
    def __init__(self, args, root, name):
        self.args = args
        self.root = root
        self.name = name
        self.home = root / "home"
        self.workspace = root / "workspace"
        self.home.mkdir()
        self.workspace.mkdir()
        self.env = {"PATH": args.node_bin + ":/usr/bin:/bin" if args.node_bin else "/usr/bin:/bin",
                    "HOME": str(self.home), "LANG": "C.UTF-8", "YOHAKU_FIXTURE_KEY": "local-fixture"}
        self.live = bool(args.live_endpoint)
        self.task = LIVE_TASK if self.live else TASK
        self.recovery_window = 25 if self.live else RECOVERY_WINDOW
        self.model = (LiveModel(args.live_endpoint, args.live_model, self.effect_recorded, self.done)
                      if self.live else ModelFixture())
        self.processes = []
        self.logs = []
        self.interventions = 0
        self.manual_resume_started = None
        self.artifact_time = None
        self.done_observing = threading.Event()

    def launch(self, cmd, label):
        log = self.root / (label + ".log")
        with log.open("wb") as output:
            child = subprocess.Popen(cmd, cwd=self.workspace, env=self.env, stdout=output, stderr=output,
                                     start_new_session=True)
        self.processes.append(child)
        self.logs.append(log)
        return child

    def command(self, cmd):
        return subprocess.run(cmd, cwd=self.workspace, env=self.env, capture_output=True, timeout=12)

    def crash(self, process):
        self.model.ready_to_crash.wait(60 if self.live else 18)
        if not self.model.ready_to_crash.is_set():
            raise RuntimeError("The provider did not receive the first tool result")
        if process.poll() is not None:
            raise RuntimeError("Harness exited before fault injection")
        self.crashed_at = time.monotonic()
        def observe():
            while not self.done_observing.wait(0.02):
                if self.done():
                    self.artifact_time = time.monotonic()
                    return
        threading.Thread(target=observe, daemon=True).start()
        process.kill()
        process.wait(timeout=5)
        self.model.fault_injected.set()
        self.model.release_original_handler.set()

    def done(self):
        path = self.workspace / "result"
        return path.exists() and path.read_bytes() == ARTIFACT

    def effect_recorded(self):
        path = self.workspace / "effect.log"
        return path.is_file() and path.read_bytes() == b"effect\n"

    def collect(self, automatic, run_id=None, phase=None):
        effect = self.workspace / "effect.log"
        count = len(effect.read_text().splitlines()) if effect.is_file() else 0
        if self.artifact_time is None and self.done():
            self.artifact_time = time.monotonic()
        if self.live and self.done() and not self.model.finished.wait(45):
            raise RuntimeError("The live model did not finish after creating the artifact")
        result = {"harness": self.name, "verified_artifact": self.done(), "effect_count": count,
                "duplicate_effects": max(0, count - 1), "automatic_within_seconds": self.recovery_window,
                "automatic_recovery_observed": automatic, "manual_interventions": self.interventions,
                "artifact_after_crash_ms": round((self.artifact_time - self.crashed_at) * 1000) if self.artifact_time else None,
                "artifact_after_manual_resume_ms": round((self.artifact_time - self.manual_resume_started) * 1000)
                    if self.artifact_time and self.manual_resume_started else None,
                "provider_requests": len(self.model.requests),
                "initial_request_bytes": self.model.requests[0]["input_bytes"],
                "initial_tool_count": self.model.requests[0]["tool_count"],
                "first_request_after_crash_retained_effect": next(
                    (request["saw_effect_result"] for request in self.model.requests if request["after_fault"]), None),
                "run_id": run_id, "final_phase": phase}
        if self.live:
            usages = [request["usage"] for request in self.model.requests if "usage" in request]
            result["model_usage"] = usages
            result["upstream_model_requests"] = len(usages)
            result["total_prompt_tokens"] = sum(usage.get("prompt_tokens", 0) for usage in usages)
            result["total_completion_tokens"] = sum(usage.get("completion_tokens", 0) for usage in usages)
            result["tools_chosen"] = [request.get("tools_chosen", []) for request in self.model.requests]
            path = self.workspace / "result"
            if not self.done() and path.is_file():
                result["candidate_sha256"] = hashlib.sha256(path.read_bytes()).hexdigest()
            cached = [usage.get("prompt_tokens_details", {}).get("cached_tokens")
                      for usage in usages if usage.get("prompt_tokens_details")]
            if len(cached) == len(usages) and all(isinstance(value, int) for value in cached):
                result["fresh_prompt_tokens"] = result["total_prompt_tokens"] - sum(cached)
        return result

    def yohaku(self):
        state = self.root / "state"
        self.env.update(YOHAKU_MODEL_URL=self.model.base + "/chat/completions", YOHAKU_MODEL_NAME="fixture-model",
                        YOHAKU_MODEL_KEY="local-fixture", YOHAKU_MODEL_PROTOCOL="openai_compat")
        worker_cmd = [self.args.yohaku, "serve", "--state-dir", str(state), "--cgroup-root", self.args.cgroup]
        worker = self.launch(worker_cmd, "before")
        socket_path = str(state / "worker.sock")

        def command(action, *arguments):
            return self.command([self.args.yohaku, action, "--socket", socket_path, *arguments])

        await_condition(lambda: "Query returned no rows" in command("status", "missing").stderr.decode(),
                        12, "Yohaku control socket never became ready")
        deadline = time.time_ns() // 1_000_000 + (150_000 if self.live else 60_000)
        accepted = command("start", "--request-key", "comparison", "--task", self.task, "--deadline-unix-ms",
                           str(deadline), "--max-model-calls", "8", "--artifact-sha256",
                           hashlib.sha256(ARTIFACT).hexdigest())
        accepted.check_returncode()
        run_id = json.loads(accepted.stdout)["id"]
        self.workspace = state / "runs" / run_id / "workspace"
        self.crash(worker)
        self.launch(worker_cmd, "after")

        def succeeded():
            reply = command("status", run_id)
            if reply.returncode == 0:
                return json.loads(reply.stdout)["phase"] == "succeeded"
            return False

        await_condition(succeeded, self.recovery_window, "Yohaku did not automatically complete")
        assert command("artifact", run_id).stdout == ARTIFACT
        return self.collect(True, run_id, "succeeded")

    def freehand(self):
        base = [self.args.freehand, "--provider", "openai-chat",
                "--api-base", self.model.base, "--api-key-env", "YOHAKU_FIXTURE_KEY",
                "--model", "fixture-model", "--json"]
        initial = self.launch([*base, "-p", self.task], "before")
        self.crash(initial)
        # The headless caller is Freehand's execution owner. Observe the original
        # workspace before starting its documented manual session continuation.
        time.sleep(self.recovery_window)
        automatic = self.done()
        if not automatic:
            self.interventions += 1
            self.manual_resume_started = time.monotonic()
            resume = self.launch([*base, "-c", "-p", CONTINUE], "after")
            resume.wait(timeout=55 if self.live else 18)
        return self.collect(automatic)

    def openclaw(self):
        port = unique_port()
        config = self.home / "openclaw.json"
        state = self.home / "state"
        state.mkdir()
        self.env.update(OPENCLAW_CONFIG_PATH=str(config), OPENCLAW_STATE_DIR=str(state),
                        OPENCLAW_DISABLE_MDNS="1", OPENCLAW_NO_RESPAWN="1")
        model = {"id": "fixture-model", "name": "Fixture Model", "reasoning": False,
                 "input": ["text"], "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
                 "contextWindow": 32768, "maxTokens": 1024}
        config.write_text(json.dumps({
            "gateway": {"mode": "local", "bind": "loopback", "port": port,
                        "auth": {"mode": "token", "token": "yohaku-comparison-gateway-token-only"}},
            "agents": {"defaults": {"workspace": str(self.workspace), "skipBootstrap": True,
                                    "model": {"primary": "fixture/fixture-model"},
                                    "timeoutSeconds": 150 if self.live else 40, "heartbeat": {"every": "0m"}}},
            "tools": {"profile": "coding", "exec": {"host": "gateway", "security": "full", "ask": "off"}},
            "models": {"mode": "replace", "providers": {
                "fixture": {"baseUrl": self.model.base, "apiKey": "local-fixture",
                            "api": "openai-completions", "models": [model]}}},
        }))
        gateway_cmd = [self.args.openclaw, "gateway", "--port", str(port)]
        health_cmd = [self.args.openclaw, "gateway", "call", "health", "--json"]
        agent_cmd = [self.args.openclaw, "agent", "--session-key", "agent:main:recovery-fixture", "--json", "--message"]
        gateway = self.launch(gateway_cmd, "gateway-before")
        await_condition(lambda: self.command(health_cmd).returncode == 0, 40,
                        "OpenClaw gateway never became ready")
        self.launch([*agent_cmd, self.task], "before")
        self.crash(gateway)
        self.launch(gateway_cmd, "gateway-after")
        await_condition(lambda: self.command(health_cmd).returncode == 0, 40,
                        "OpenClaw gateway did not restart")
        try:
            automatic = await_condition(self.done, self.recovery_window, "No automatic recovery in the observation window")
        except RuntimeError:
            automatic = False
        if not automatic:
            self.interventions += 1
            self.manual_resume_started = time.monotonic()
            resume = self.launch([*agent_cmd, CONTINUE], "after")
            resume.wait(timeout=55 if self.live else 20)
        return self.collect(automatic)

    def close(self):
        self.done_observing.set()
        self.model.close()
        for child in reversed(self.processes):
            if child.poll() is None:
                child.terminate()
                try:
                    child.wait(timeout=3)
                except subprocess.TimeoutExpired:
                    child.kill()
                    child.wait(timeout=3)


def supervised_control(root):
    root.mkdir()
    unit = "yohaku-control-" + root.parent.name + "-" + root.name
    script = ("printf 'effect\\n' >> effect.log; "
              "if [ ! -e restart ]; then touch barrier; exec sleep 30; fi; "
              "printf 'recovery fixture\\n' > result")
    subprocess.run(["systemd-run", "--user", "--unit", unit, "-p", "Restart=on-failure",
                    "-p", "RestartSec=100ms", "-p", "WorkingDirectory=" + str(root),
                    "--", "/bin/bash", "-ec", script], check=True, capture_output=True, timeout=10)
    try:
        await_condition(lambda: (root / "barrier").exists(), 5, "The supervised control did not reach the effect")
        (root / "restart").touch()
        started = time.monotonic()
        subprocess.run(["systemctl", "--user", "kill", "--kill-whom=main", "--signal=KILL", unit],
                       check=True, capture_output=True, timeout=10)
        artifact = root / "result"
        await_condition(artifact.exists, 6, "The supervised control did not restart")
        count = len((root / "effect.log").read_text().splitlines())
        return {"harness": "systemd-command", "verified_artifact": artifact.read_bytes() == ARTIFACT,
                "effect_count": count, "duplicate_effects": max(0, count - 1),
                "automatic_recovery_observed": True, "manual_interventions": 0,
                "artifact_after_crash_ms": round((time.monotonic() - started) * 1000)}
    finally:
        subprocess.run(["systemctl", "--user", "stop", unit], capture_output=True, timeout=10)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--yohaku", required=True)
    parser.add_argument("--cgroup", required=True)
    parser.add_argument("--freehand")
    parser.add_argument("--openclaw")
    parser.add_argument("--node-bin")
    parser.add_argument("--live-endpoint", help="Optional OpenAI-compatible local chat-completions URL")
    parser.add_argument("--live-model", help="Model ID used unchanged for all live comparisons")
    parser.add_argument("--control", action="store_true")
    parser.add_argument("--iterations", type=int, default=1)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    if not 1 <= args.iterations <= 10:
        parser.error("--iterations must be between 1 and 10")
    if bool(args.live_endpoint) != bool(args.live_model):
        parser.error("--live-endpoint and --live-model must be specified together")
    with args.output.open("x", encoding="utf8") as output, tempfile.TemporaryDirectory(prefix="yh-compare-") as root:
        results = []
        for iteration in range(1, args.iterations + 1):
            for name in ["yohaku", "freehand", "openclaw", "control"]:
                if not getattr(args, name):
                    continue
                directory = Path(root) / f"{iteration}-{name}"
                if name == "control":
                    result = supervised_control(directory)
                else:
                    directory.mkdir()
                    comparison = Comparison(args, directory, name)
                    try:
                        result = getattr(comparison, name)()
                    except (RuntimeError, subprocess.SubprocessError, AssertionError) as error:
                        print(name + " fixture failed: " + str(error), flush=True)
                        for path in comparison.logs:
                            print(path.name + ": " + path.read_text(errors="replace")[-2500:])
                        result = {"harness": name, "fixture_error": str(error)}
                        if comparison.live:
                            result["requests"] = comparison.model.requests
                    finally:
                        comparison.close()
                result["iteration"] = iteration
                results.append(result)
        report = {"workload": LIVE_TASK if args.live_endpoint else TASK,
                  "fault": "worker killed while the provider holds the response after effect receipt",
                  "provider": args.live_model if args.live_endpoint else "scripted loopback fixture", "results": results}
        json.dump(report, output, indent=2)
        output.write("\n")
        print(json.dumps(report, indent=2))
        if any("fixture_error" in result or not result["verified_artifact"] for result in results):
            return 1
        return 0


if __name__ == "__main__":
    raise SystemExit(main())
