"""Exercise the normal Kageha HTTP model adapter with a local provider fixture."""
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import time


class Provider(BaseHTTPRequestHandler):
    model_requests = 0
    direct_requests = 0
    proposed_invalid_call = False
    direct_task = "Return the verified report as your final answer"
    direct_result = "provider final answer"

    def log_message(self, *_):
        pass

    def do_POST(self):
        assert self.path == "/v1/chat/completions"
        assert self.headers.get("Authorization") == "Bearer yohaku-local-fixture"
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        assert body["model"] == "preview-fixture"
        type(self).model_requests += 1
        results = [message for message in body["messages"] if message["role"] == "tool"]
        calls = [call for message in body["messages"] for call in message.get("tool_calls", [])]
        assert [call["id"] for call in calls] == [result["tool_call_id"] for result in results]
        commands = ("printf 'provider\\n' > result", "printf 'fixture\\n' >> result")
        if any(message["role"] == "user" and message["content"] == self.direct_task for message in body["messages"]):
            type(self).direct_requests += 1
            content = self.direct_result if self.direct_requests % 2 == 0 else ""
            message = {"role": "assistant", "content": content}
        elif len(results) == len(commands):
            assert len({call["id"] for call in calls}) == len(commands)
            message = {"role": "assistant", "content": "The report is ready."}
        else:
            assert {tool["function"]["name"] for tool in body["tools"]} == {
                "shell", "check_result", "memory_get", "memory_search",
            }
            arguments = {"command": commands[len(results)], "timeout_s": 5}
            if len(results) == 1 and not self.proposed_invalid_call:
                type(self).proposed_invalid_call = True
                arguments = {"command": "printf 'invalid call ran\\n' >> result"}
            message = {"role": "assistant", "content": None, "tool_calls": [{
                "id": "write-report", "type": "function", "function": {
                    "name": "shell",
                    "arguments": json.dumps(arguments),
                },
            }]}
        reply = {"choices": [{"message": message}], "usage": {"prompt_tokens": 100, "completion_tokens": 20}}
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.end_headers()
        self.wfile.write(json.dumps(reply).encode())


def run(binary, cgroup):
    with tempfile.TemporaryDirectory(prefix="yh-provider-") as directory:
        state = Path(directory) / "state"
        socket = state / "worker.sock"
        provider = ThreadingHTTPServer(("127.0.0.1", 0), Provider)
        threading.Thread(target=provider.serve_forever, daemon=True).start()
        env = {key: value for key, value in os.environ.items() if not key.startswith("YOHAKU_MODEL_")}
        env.update(OPENAI_API_KEY="yohaku-local-fixture", OPENAI_MODEL="preview-fixture", XDG_CONFIG_HOME=directory,
                   OPENAI_BASE_URL=f"http://127.0.0.1:{provider.server_port}/v1")
        worker = subprocess.Popen([binary, "serve", "--state-dir", str(state), "--cgroup-root", cgroup], env=env)

        def call(action, *args, check=True):
            return subprocess.run([binary, action, "--socket", str(socket), *args],
                                  capture_output=True, check=check, timeout=8)

        try:
            for _ in range(120):
                if b"Query returned no rows" in call("status", "missing", check=False).stderr:
                    break
                time.sleep(0.05)
            digest = hashlib.sha256(b"provider\nfixture\n").hexdigest()
            reply = call("start", "--request-key", "provider-fixture", "--task", "Generate a fixture report",
                         "--deadline-unix-ms", str(time.time_ns() // 1_000_000 + 60_000),
                         "--artifact-sha256", digest)
            run_id = json.loads(reply.stdout)["id"]
            for _ in range(200):
                status = json.loads(call("status", run_id).stdout)
                if status["phase"] == "succeeded":
                    break
                time.sleep(0.05)
            assert status["phase"] == "succeeded", call("events", run_id).stdout
            assert call("artifact", run_id).stdout == b"provider\nfixture\n"
            events = json.loads(call("events", run_id).stdout)
            assert sum(event["kind"] == "effect_receipt" for event in events) == 2
            assert Provider.model_requests == 4
            assert json.loads(call("meter", run_id).stdout)["model_calls_used"] == 4
            answer_digest = hashlib.sha256(Provider.direct_result.encode()).hexdigest()
            for label, sha, expected_exit in (("verified", answer_digest, 0), ("rejected", digest, 1)):
                direct = call("start", "--request-key", "direct-" + label, "--task", Provider.direct_task,
                              "--deadline-unix-ms", str(time.time_ns() // 1_000_000 + 30_000),
                              "--artifact-sha256", sha)
                direct_id = json.loads(direct.stdout)["id"]
                assert call("wait", "--timeout-s", "5", direct_id, check=False).returncode == expected_exit
                assert json.loads(call("meter", direct_id).stdout)["model_calls_used"] == 2
                if expected_exit == 0:
                    assert call("artifact", direct_id).stdout == Provider.direct_result.encode()
                    events = json.loads(call("events", direct_id).stdout)
                    assert events[-1]["data"]["evidence"]["artifact_source"] == "answer"
                else:
                    assert call("artifact", direct_id, check=False).returncode != 0
            print("Two distinct commands ran once each despite a repeated provider tool-call ID.")
            print("The provider repaired a malformed shell call before dispatch.")
            print("A blank final answer was retried once within the model-call budget.")
            print("A final answer can be an artifact candidate. A mismatched digest still prevents publication.")
        finally:
            worker.terminate()
            worker.wait(timeout=5)
            provider.shutdown()


if __name__ == "__main__":
    run(sys.argv[1], sys.argv[2])
