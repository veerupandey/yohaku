"""Run a Playwright submission and crash after the site acts but before it replies."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import tempfile
import time

from recovery_comparison_linux import ModelFixture, await_condition


ARTIFACT = b"Browser recorded the submission.\n"
SITE = r'''
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import sys
import threading

class Site(BaseHTTPRequestHandler):
    def do_GET(self):
        self.reply("""<button>Submit fixture</button><output></output><script>
          document.querySelector('button').onclick = async () => {
            const response = await fetch('/submit', {method: 'POST'});
            if (response.ok) document.querySelector('output').textContent = await response.text();
          };
        </script>""")

    def do_POST(self):
        assert self.path == "/submit"
        with Path("site-effects").open("a") as effects:
            effects.write("submitted\n")
        if "hold-reply" in sys.argv:
            threading.Event().wait(60)
        else:
            self.reply("Browser recorded the submission.")

    def reply(self, text):
        self.send_response(200)
        self.send_header("Content-Type", "text/html")
        self.end_headers()
        self.wfile.write(text.encode())
'''

SCRIPT = SITE + r'''
from playwright.sync_api import expect, sync_playwright

with ThreadingHTTPServer(("127.0.0.1", 0), Site) as site, sync_playwright() as playwright:
    threading.Thread(target=site.serve_forever, daemon=True).start()
    browser = playwright.chromium.launch()
    page = browser.new_page()
    page.goto(f"http://127.0.0.1:{site.server_port}/")
    page.get_by_role("button", name="Submit fixture").click()
    output = page.locator("output")
    expect(output).to_have_text("Browser recorded the submission.", timeout=45_000)
    Path("result").write_text(output.inner_text() + "\n")
    browser.close()
    site.shutdown()
'''

LIVE_TASK = ("Use the shell tool now to write and run a Playwright script with "
             '\"$YOHAKU_BROWSER_TOOLCHAIN/bin/python\". The toolchain already includes Chromium Headless Shell. '
             "Launch it with playwright.chromium.launch(headless=True) using the default executable and no channel option. "
             "Use page.set_content "
             "to create a button labeled Submit fixture and an empty output element. The button's "
             'onclick handler must set the exact text "Browser recorded the submission.", including the period. '
             "Use Playwright to click the button. Write the artifact using "
             "Path('result').write_text(page.locator('output').inner_text().strip() + chr(10)). "
             "Save a screenshot as browser-proof.png after the click. Close Chromium "
             "inside the sync_playwright context. Run the script and check its output before answering.")


class BrowserProvider(ModelFixture):
    def complete(self, body, size):
        self.requests.append(body)
        messages = body["messages"]
        if any(message["role"] == "tool" for message in messages):
            return {"role": "assistant", "content": "The browser confirmed the submission."}
        assert "YOHAKU_BROWSER_TOOLCHAIN" in messages[0]["content"]
        task = next(message["content"] for message in messages if message["role"] == "user")
        mode = "hold-reply" if task.endswith("withhold the response") else "reply"
        command = f'''cat > browser.py <<'PY'
{SCRIPT}
PY
"$YOHAKU_BROWSER_TOOLCHAIN/bin/python" browser.py {mode}'''
        return {"role": "assistant", "content": None, "tool_calls": [{
            "id": "browser-submission", "type": "function", "function": {
                "name": "shell", "arguments": json.dumps({"command": command, "timeout_s": 50}),
            },
        }]}


def run(binary, toolchain, cgroup, live):
    with tempfile.TemporaryDirectory(prefix="yh-browser-") as directory:
        state = Path(directory) / "state"
        socket = str(state / "worker.sock")
        provider = BrowserProvider()
        env = {**os.environ, "YOHAKU_MODEL_URL": provider.base + "/chat/completions",
               "YOHAKU_MODEL_KEY": "local-fixture", "YOHAKU_MODEL_NAME": "fixture-model",
               "YOHAKU_MODEL_PROTOCOL": "openai_compat"}
        workers = []
        scopes = []

        def cli(action, *args, check=True):
            return subprocess.run([binary, action, "--socket", socket, *args],
                                  capture_output=True, check=check, timeout=12)

        def launch(model=None):
            settings = ({**env, "YOHAKU_MODEL_URL": model[0], "YOHAKU_MODEL_NAME": model[1], "YOHAKU_MODEL_KEY": ""}
                        if model else env)
            process = subprocess.Popen([binary, "serve", "--state-dir", str(state),
                                        "--cgroup-root", cgroup, "--browser-toolchain", toolchain], env=settings)
            workers.append(process)
            await_condition(lambda: b"Query returned no rows" in cli("status", "missing", check=False).stderr,
                            10, "The worker never became ready")
            return process

        def start(key, task):
            deadline = str(time.time_ns() // 1_000_000 + (120_000 if live else 60_000))
            reply = cli("start", "--request-key", key, "--task", task, "--deadline-unix-ms", deadline,
                        "--artifact-sha256", hashlib.sha256(ARTIFACT).hexdigest(), "--max-model-calls", "8")
            run_id = json.loads(reply.stdout)["id"]
            scopes.append(Path(cgroup) / f"yohaku-{run_id}")
            effects = state / "runs" / run_id / "workspace" / "site-effects"
            return run_id, scopes[-1], effects

        def wait(run_id, expected, timeout="10"):
            reply = subprocess.run([binary, "wait", "--socket", socket, "--timeout-s", timeout, run_id],
                                   capture_output=True, timeout=int(timeout) + 2)
            if reply.returncode != expected:
                with sqlite3.connect(state / "runs.sqlite") as database:
                    rows = database.execute("SELECT receipt FROM effects WHERE run_id=?", (run_id,))
                    receipts = [json.loads(receipt) for receipt, in rows if receipt]
                for receipt in receipts:
                    print(json.dumps({key: str(receipt.get(key, ""))[-500:]
                                      for key in ("stdout", "stderr", "exit_code")}), flush=True)
                status = json.loads(cli("status", run_id).stdout)
                last = json.loads(cli("events", run_id).stdout)[-1]
                candidate = state / "runs" / run_id / "workspace" / "result"
                if candidate.is_file():
                    print(f"Candidate bytes: {candidate.read_bytes()[:80]!r}", flush=True)
                raise AssertionError(f"Run {run_id} reached {status['phase']} with wait exit {reply.returncode}: {last['data']}")

        try:
            worker = launch(live)
            task = LIVE_TASK if live else "Run a browser and submit the local fixture"
            run_id, scope, effects = start("verified", task)
            wait(run_id, 0, "55" if live else "10")
            assert cli("artifact", run_id).stdout == ARTIFACT
            assert not scope.exists()
            if live:
                proof = effects.with_name("browser-proof.png")
                assert proof.read_bytes().startswith(b"\x89PNG\r\n\x1a\n")
                model_calls = json.loads(cli("meter", run_id).stdout)["model_calls_used"]
                print(f"{live[1]} authored the Playwright script and verified the run-owned submission in {model_calls} model calls.")
                worker.terminate()
                worker.wait(timeout=4)
                worker = launch()
            else:
                assert effects.read_text() == "submitted\n"

            run_id, scope, effects = start("uncertain", "Submit the local fixture and withhold the response")
            await_condition(effects.is_file, 10, "The browser never submitted the fixture")
            pids = (scope / "cgroup.procs").read_text().splitlines()
            commands = [Path(f"/proc/{pid}/cmdline").read_bytes() for pid in pids
                        if Path(f"/proc/{pid}/cmdline").exists()]
            assert any(b"chrome-headless-shell" in command for command in commands)
            assert effects.read_text() == "submitted\n"
            worker.kill()
            worker.wait(timeout=4)
            launch()
            wait(run_id, 2)
            assert cli("artifact", run_id, check=False).returncode != 0
            cli("stop", run_id)
            wait(run_id, 130)
            assert not scope.exists()
            assert effects.read_text() == "submitted\n"
            assert len(provider.requests) == (1 if live else 3)
            events = json.loads(cli("events", run_id).stdout)
            assert sum(event["kind"] == "effect_intent" for event in events) == 1
            print("Run-owned Chromium verified the result. A held site response entered Needs review without replay, and Stop emptied the browser scope.")
        finally:
            for worker in workers:
                if worker.poll() is None:
                    worker.kill()
                    worker.wait(timeout=4)
            for scope in scopes:
                if scope.exists():
                    (scope / "cgroup.kill").write_text("1")
            provider.close()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary")
    parser.add_argument("toolchain")
    parser.add_argument("cgroup")
    parser.add_argument("--live-endpoint")
    parser.add_argument("--live-model")
    args = parser.parse_args()
    if bool(args.live_endpoint) != bool(args.live_model):
        parser.error("--live-endpoint and --live-model must be specified together")
    run(args.binary, args.toolchain, args.cgroup, (args.live_endpoint, args.live_model) if args.live_endpoint else None)
