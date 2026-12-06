"""Exercise Yohaku with an already authenticated, independently owned Chromium tab."""
import argparse
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import socket as unix_socket
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time

from playwright.sync_api import sync_playwright

from recovery_comparison_linux import ModelFixture


LIVE_TASK = ("Use the granted signed-in tab to create a fixture. Write and run your Python script "
             "in one shell call. For each request use socket.socket(socket.AF_UNIX), connect to "
             "os.environ['YOHAKU_BROWSER_SOCKET'], send (json.dumps(payload) + '\\n').encode(), and read one reply line. "
             'Send exactly {"operation":"observe"} first. Read data.observation_id and find the '
             "control named Create signed-in fixture in data.controls. The click fields are top-level, beside operation. Use that control's ref as "
             "target, the observation_id, action_id create-fixture, expected_selector h1, and expected_text "
             "Site saved fixture. When the click reply has data.state verified, write yohaku fixture plus a newline to result.")


class SignedInProvider(ModelFixture):
    def complete(self, body, size):
        self.requests.append(body)
        messages = body["messages"]
        if any(message["role"] == "tool" for message in messages):
            return {"role": "assistant", "content": "The signed-in site confirmed the action."}
        assert "YOHAKU_BROWSER_SOCKET" in messages[0]["content"]
        command = ("export YOHAKU_FIXTURE_MODE=signed\n"
                   + Path(__file__).with_name("browser_signed.sh").read_text())
        return {"role": "assistant", "content": None, "tool_calls": [{
            "id": "signed-in-click", "type": "function", "function": {
                "name": "shell", "arguments": json.dumps({"command": command, "timeout_s": 12}),
            },
        }]}


class Site(BaseHTTPRequestHandler):
    effects = 0
    hold_reply = False

    def log_message(self, *_):
        pass

    def do_GET(self):
        if self.path == "/private":
            return self.respond(200, "private sibling tab")
        if "fixture=authenticated" not in self.headers.get("Cookie", ""):
            return self.respond(403, "Sign in required")
        self.respond(
            200,
            """<button id="create">Create signed-in fixture</button><h1></h1>
            <section id="preferences">
                <label><input type="checkbox" checked>Fixture checkbox</label>
                <label><input type="radio">Fixture unselected radio</label>
                <label><input type="password" value="omitted-fixture-secret">Fixture password</label>
            </section>
            <label><input type="checkbox">Outside selected section</label>
            <script>document.querySelector('button').onclick = async () => {
                const response = await fetch('/effect', {method: 'POST'});
                if (response.ok) document.querySelector('h1').textContent = await response.text();
            };</script>""",
        )

    def do_POST(self):
        if self.path != "/effect" or "fixture=authenticated" not in self.headers.get("Cookie", ""):
            return self.respond(403, "Sign in required")
        type(self).effects += 1
        if type(self).hold_reply:
            return
        self.respond(200, "Site saved fixture")

    def respond(self, status, body):
        self.send_response(status)
        self.send_header("Content-Type", "text/html; charset=utf-8")
        self.end_headers()
        self.wfile.write(body.encode())


def wait_for(predicate, label, timeout=15):
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        if result := predicate():
            return result
        time.sleep(0.05)
    raise AssertionError(f"Timed out waiting for {label}")


def private_json(path, data):
    path.write_text(json.dumps(data))
    path.chmod(0o600)


def run_fixture(binary, daemon, toolchain, cgroup, live):
    with tempfile.TemporaryDirectory(prefix="yh-") as tmp, sync_playwright() as playwright:
        root = Path(tmp)
        state = root / "state"
        socket = state / "worker.sock"
        profile = root / "profile"
        profile.mkdir()
        chrome = next(toolchain.glob("browsers/chromium_headless_shell-*/**/chrome-headless-shell"))
        site = ThreadingHTTPServer(("127.0.0.1", 0), Site)
        sibling = ThreadingHTTPServer(("127.0.0.1", 0), Site)
        for fixture in (site, sibling):
            threading.Thread(target=fixture.serve_forever, daemon=True).start()
        origin = f"http://127.0.0.1:{site.server_port}"
        other_origin = f"http://127.0.0.1:{sibling.server_port}"
        processes = []
        logs = []
        provider = SignedInProvider()

        def launch(name, args, env=None):
            path = root / f"{name}.log"
            logs.append(path)
            with path.open("w") as log:
                child = subprocess.Popen(args, stdout=log, stderr=log, env=env)
            processes.append(child)
            return child

        def call(action, *args, check=True):
            return subprocess.run(
                [binary, action, "--socket", str(socket), *args],
                capture_output=True, check=check, timeout=20,
            )

        def json_call(action, *args):
            return json.loads(call(action, *args).stdout)

        def wait_phase(run, phase, timeout=15):
            def reached():
                status = json_call("status", run)
                if status["phase"] == phase:
                    return status
                if status["phase"] in ("succeeded", "failed", "needs_review", "stopped"):
                    raise AssertionError(json_call("events", run))
                return None

            return wait_for(reached, phase, timeout)

        try:
            launch("chromium", [str(chrome), "--no-sandbox", "--headless",
                "--remote-debugging-port=0", f"--user-data-dir={profile}", "about:blank"])
            port_file = profile / "DevToolsActivePort"
            wait_for(port_file.is_file, "Chromium debugger")
            debug_url = f"http://127.0.0.1:{port_file.read_text().splitlines()[0]}"
            browser = playwright.chromium.connect_over_cdp(debug_url)
            context = browser.contexts[0]
            page = context.pages[0]
            context.add_cookies([{"name": "fixture", "value": "authenticated", "url": origin}])
            page.goto(origin + "/")
            assert page.get_by_role("button").inner_text() == "Create signed-in fixture"
            other_page = context.new_page()
            other_page.goto(other_origin + "/private")
            session = context.new_cdp_session(page)
            target = session.send("Target.getTargetInfo")["targetInfo"]["targetId"]
            session.detach()

            adapters = root / "adapters.json"
            browser_state = root / "native"
            private_json(adapters, {
                "workspace_id": "fixture", "endpoints": {"embedded": debug_url}, "embedded_target": target,
            })
            browser_state.mkdir(mode=0o700)
            launch("daemon", [daemon, "--state-dir", str(browser_state), "--instance-id", "fixture",
                "--application-id", "fixture", "--adapter-config", str(adapters), "--standalone", "on"])
            wait_for((browser_state / "daemon.json").exists, "Kageha browser daemon")
            config = root / "grant.json"
            private_json(config, {"daemon_state": str(browser_state), "workspace": "fixture",
                                  "target": target, "origin": origin})
            grant = hashlib.sha256(config.read_bytes()).hexdigest()
            digest = hashlib.sha256(b"yohaku fixture\n").hexdigest()

            def start_worker(name, model_fixture=False):
                args = [binary, "serve", "--state-dir", str(state), "--cgroup-root", cgroup,
                        "--signed-in-browser", str(config)]
                env = None
                if model_fixture:
                    endpoint, model = live or (provider.base + "/chat/completions", "fixture-model")
                    env = {**os.environ, "YOHAKU_MODEL_URL": endpoint, "YOHAKU_MODEL_NAME": model,
                           "YOHAKU_MODEL_KEY": "" if live else "local-fixture",
                           "YOHAKU_MODEL_PROTOCOL": "openai_compat"}
                else:
                    args.append("--fixture")
                worker = launch(name, args, env)
                wait_for(lambda: b"Query returned no rows" in call("status", "missing", check=False).stderr,
                         "Yohaku worker")
                return worker

            def start(task):
                deadline = str(time.time_ns() // 1_000_000 + (120_000 if live else 60_000))
                key = "live-model" if task == LIVE_TASK else task
                return json_call("start", "--task", task, "--request-key", key, "--deadline-unix-ms",
                                 deadline, "--artifact-sha256", digest, "--browser-grant", grant,
                                 "--max-model-calls", "8")["id"]

            worker = start_worker("model-worker", model_fixture=True)
            run = start(LIVE_TASK if live else "fixture-signed")
            wait_phase(run, "succeeded", 55 if live else 15)
            assert call("artifact", run).stdout == b"yohaku fixture\n"
            assert Site.effects == 1
            assert len(provider.requests) == (0 if live else 2)
            if live:
                model_calls = json_call("meter", run)["model_calls_used"]
                print(f"{live[1]} authored the signed-in tab script and verified its receipt in {model_calls} model calls.")
            assert other_page.locator("body").inner_text() == "private sibling tab"
            worker.terminate()
            worker.wait(timeout=4)
            worker = start_worker("worker")
            page.goto(other_origin + "/private")
            denied = start("fixture-signed-origin")
            wait_phase(denied, "succeeded")
            assert call("artifact", denied).stdout == b"yohaku fixture\n"

            page.goto(origin + "/")
            checkpointed = start("fixture-signed-restart")
            wait_for((state / "fixture-checkpoint").exists, "verified browser checkpoint")
            assert Site.effects == 2
            worker.kill()
            worker.wait(timeout=4)
            worker = start_worker("verified-restart")
            recovered = wait_phase(checkpointed, "succeeded")
            assert recovered["attempt_id"] != checkpointed
            assert call("artifact", checkpointed).stdout == b"yohaku fixture\n"
            assert Site.effects == 2

            page.goto(origin + "/")
            stopped = start("fixture-signed-stop")
            wait_for((state / "runs" / stopped / "workspace" / "browser-ready").exists,
                     "scoped signed-in browser script")
            json_call("stop", stopped)
            wait_phase(stopped, "stopped")
            with unix_socket.socket(unix_socket.AF_UNIX) as revoked:
                assert revoked.connect_ex(str(state / "runs" / stopped / "browser.sock")) != 0
            assert page.get_by_role("button").is_visible()
            assert Site.effects == 2

            Site.hold_reply = True
            interrupted = start("fixture-signed-ambiguous")
            wait_for(lambda: Site.effects == 3, "site effect before the worker records a reply")
            worker.kill()
            worker.wait(timeout=4)
            worker = start_worker("restarted")
            # The old script may still be waiting for its reply. Its unresolved
            # intent prevents both automatic continuation and a second click.
            wait_phase(interrupted, "needs_review")
            assert Site.effects == 3
            json_call("stop", interrupted)
            wait_phase(interrupted, "stopped")
            assert Site.effects == 3
            assert not page.is_closed()
            worker.terminate()
            worker.wait(timeout=4)
            private_json(config, {"daemon_state": str(browser_state), "workspace": "fixture",
                                  "target": target, "origin": origin, "read_only": True})
            grant = hashlib.sha256(config.read_bytes()).hexdigest()
            page.goto(origin + "/")
            start_worker("read-only-worker")
            scoped = start("fixture-signed-read-only")
            wait_phase(scoped, "succeeded")
            assert call("artifact", scoped).stdout == b"yohaku fixture\n"
            assert Site.effects == 3
            print("Signed-in fixture passed. One verified click, tab and origin scope, Stop, and no replay after a crash.")
            print("The read-only grant observed the signed-in tab and rejected click and fill without a new site effect.")
        except Exception:
            for log in logs:
                print(f"{log.name}:\n{log.read_text()[-6000:]}", file=sys.stderr)
            database = state / "runs.sqlite"
            if database.exists():
                with sqlite3.connect(database) as db:
                    print(db.execute("SELECT intent,receipt FROM effects").fetchall(), file=sys.stderr)
            raise
        finally:
            for child in reversed(processes):
                if child.poll() is None:
                    child.terminate()
                    try:
                        child.wait(timeout=4)
                    except subprocess.TimeoutExpired:
                        child.kill()
                        child.wait(timeout=4)
            site.shutdown()
            sibling.shutdown()
            provider.close()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary")
    parser.add_argument("daemon")
    parser.add_argument("toolchain", type=Path)
    parser.add_argument("cgroup")
    parser.add_argument("--live-endpoint")
    parser.add_argument("--live-model")
    args = parser.parse_args()
    if bool(args.live_endpoint) != bool(args.live_model):
        parser.error("--live-endpoint and --live-model must be specified together")
    run_fixture(args.binary, args.daemon, args.toolchain, args.cgroup,
                (args.live_endpoint, args.live_model) if args.live_endpoint else None)
