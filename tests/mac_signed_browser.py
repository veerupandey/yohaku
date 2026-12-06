"""Exercise three operator turns through Chrome on a Mac and Yohaku in Lima."""

import argparse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import secrets
import shlex
import subprocess
import sys
import tempfile
from threading import Thread
import time
from urllib.parse import urldefrag


TOKEN = secrets.token_hex(16)
PUBLIC_RELEASES = "https://github.com/veerupandey/kageha/releases"
RESULT_CONTRACT = " Use no blank lines."

ACCOUNT_TURNS = [
    ("Read the signed-in tab once. Write two lines to result, one for each plan in page order. "
     "Use the format 'Name amount', with no dollar sign.", "Harbor 29\nSummit 41\n"),
    ("Read the previous verified result supplied as input. Find the cheaper plan and the "
     "difference. Write one line to result in the format 'Name difference', with a bare integer.",
     "Harbor 12\n"),
    ("Read the previous result supplied as input and read the signed-in tab again for original prices. "
     "Apply a $15 discount to Summit only. Compare Summit's new monthly price with Harbor's unchanged "
     "monthly price. Write the cheaper plan, its monthly price, and the absolute difference between "
     "the two final prices on one line in result. Use bare integers.", "Summit 26 3\n"),
]

RELEASE_TURNS = [
    ("Read the main content of the open Kageha releases page. Find the published tag for the entry titled "
     "'Kageha 0.1.1 Preview 1' and the published tag for 'Kageha Personal on iPhone'. Write exactly those two tags "
     "to result, one per line, desktop preview first.",
     "0.1.1-preview.1\npersonal-mobile-preview\n"),
    ("Read the previous tags supplied as input and the release descriptions in the tab's main content. "
     "Which one provides desktop archives and which is a Messages demo? Write exactly two lines "
     "in result: 'installable <tag>' and 'messages-demo <tag>'.",
     "installable 0.1.1-preview.1\nmessages-demo personal-mobile-preview\n"),
    ("Use the prior result supplied as input to identify the installable release. Read that release's "
     "qualification in the tab's main content and identify the extra packaged verification reported only for Linux. "
     "Write two lines to result: the installable tag, then two lowercase words naming the service manager "
     "and the action tested.", "0.1.1-preview.1\nsystemd restart\n"),
]


class Account(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_GET(self):
        if self.path == "/sign-in":
            self.send_response(303)
            self.send_header("Location", "/items")
            self.send_header("Set-Cookie", f"account={TOKEN}; HttpOnly; SameSite=Strict; Path=/")
            self.end_headers()
            return
        if self.path != "/items" or self.headers.get("Cookie") != f"account={TOKEN}":
            self.send_error(401)
            return
        self.send_response(200)
        self.send_header("Content-Type", "text/html; charset=utf-8")
        self.end_headers()
        self.wfile.write(b"<title>Fixture account</title><h1>Private account plans</h1>"
                         b"<p>Harbor costs $29 per month.</p><p>Summit costs $41 per month.</p>")


def until(condition, timeout, reason):
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        if condition():
            return
        time.sleep(0.1)
    raise RuntimeError(reason)


def run(args):
    repo = Path(__file__).resolve().parents[1]
    ssh_config = subprocess.check_output(
        ["limactl", "list", "--format", "{{.SSHConfigFile}}", args.vm], text=True
    ).strip()
    ssh = ["ssh", "-F", ssh_config, "-o", "BatchMode=yes", "lima-" + args.vm]

    def vm(*command, data=None, check=True, timeout=25):
        return subprocess.run([*ssh, shlex.join(command)], input=data,
                              capture_output=True, text=True, check=check, timeout=timeout)

    guest_root = vm("mktemp", "-d", "/tmp/yh-mac-test.XXXXXXXX").stdout.strip()
    unit = Path(guest_root).name
    units = []

    def start_service(label, *command, delegate=False):
        name = unit + "-" + label
        delegation = ["--property=Delegate=yes"] if delegate else []
        vm("systemd-run", "--user", "--unit=" + name, "--collect", *delegation, "--", *command)
        units.append(name + ".service")

    socket = guest_root + "/worker/worker.sock"

    def call(action, *options, **kwargs):
        return vm(args.worker, action, "--socket", socket, *options, **kwargs)

    server = None
    if args.public_releases:
        initial_url = tab_url = args.tab_url or PUBLIC_RELEASES
    else:
        server = ThreadingHTTPServer(("127.0.0.1", 0), Account)
        Thread(target=server.serve_forever, daemon=True).start()
        origin = f"http://127.0.0.1:{server.server_port}"
        initial_url, tab_url = origin + "/sign-in", origin + "/items"
    children = []
    profile_directory = tempfile.TemporaryDirectory(prefix="yh-chrome-test-")
    try:
        folder = profile_directory.name
        if args.existing_chrome:
            profile = args.chrome_data_dir
            if not (profile / "DevToolsActivePort").is_file():
                raise ValueError("Enable remote debugging and open the Kageha releases tab in Chrome.")
        else:
            profile = Path(folder) / "chrome"
            child = subprocess.Popen([args.chrome, "--headless", "--no-first-run", "--disable-background-networking",
                "--remote-debugging-port=0", "--user-data-dir=" + str(profile), initial_url],
                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            children.append(child)
            until((profile / "DevToolsActivePort").is_file, 15, "Chrome did not create its debugger marker")
        tunnel = subprocess.Popen([sys.executable, str(repo / "deploy/mac-chrome-tunnel.py"),
            "--vm", args.vm, "--chrome-data-dir", str(profile), "--model-port", str(args.model_port)],
            stdout=subprocess.PIPE, text=True)
        children.append(tunnel)
        forwarded = json.loads(tunnel.stdout.readline())
        native = guest_root + "/browser"
        vm("mkdir", "-m", "700", native)
        adapter = guest_root + "/adapter.json"
        vm(args.worker, "prepare-chrome", "--chrome-data-dir", forwarded["chrome_data_dir"],
           "--tab-url", tab_url, "--workspace", "mac-trial", "--adapter", adapter)
        start_service("browser", args.daemon, "--state-dir", native, "--instance-id", "mac-trial",
                      "--application-id", "mac-trial", "--adapter-config", adapter, "--standalone", "on")
        until(lambda: vm("test", "-s", native + "/daemon.json", check=False).returncode == 0,
              12, "Kageha did not open the browser daemon")
        grant_path = guest_root + "/grant.json"
        if args.existing_chrome:
            print("Approve the prompted connection in your browser now.", flush=True)
        attachment = vm(args.worker, "attach-chrome", "--daemon-state", native, "--tab-url", tab_url,
                        "--workspace", "mac-trial", "--grant", grant_path, "--read-only", check=False, timeout=75)
        if attachment.returncode:
            raise RuntimeError(attachment.stderr.strip() or "Chrome did not grant access to the selected tab")
        grant = attachment.stdout.strip()
        turns = RELEASE_TURNS if args.public_releases else ACCOUNT_TURNS
        checks = {task + RESULT_CONTRACT: [expected.removesuffix("\n")] for task, expected in turns}
        if args.public_releases:
            last_task, last_expected = turns[-1]
            checks[last_task + RESULT_CONTRACT].append("installable " + last_expected.removesuffix("\n"))
        script = ("#!/usr/bin/python3\nfrom pathlib import Path\nimport json, sys\n"
                  f"checks = {checks!r}\n"
                  "task = json.loads(Path(sys.argv[2]).read_text())['request']['task']\n"
                  "candidate = Path(sys.argv[1]).read_text().removesuffix('\\n')\n"
                  "sys.exit(0 if candidate in checks.get(task, ()) else 1)\n")
        check_file = guest_root + "/verify-comparison"
        vm("/bin/sh", "-c", 'umask 077; cat > "$1"; chmod 700 "$1"', "write-verifier", check_file, data=script)
        start_service("worker", "env", "YOHAKU_MODEL_URL=" + forwarded["model_url"],
                      "YOHAKU_MODEL_NAME=" + args.model, "YOHAKU_MODEL_PROTOCOL=openai_compat", args.worker,
                      "serve", "--state-dir", guest_root + "/worker", "--signed-in-browser", grant_path,
                      "--artifact-verifier", check_file,
                      delegate=True)
        until(lambda: "Query returned no rows" in call("status", "missing", check=False).stderr,
              12, "Yohaku did not open the worker socket")

        prior = None
        for i, task in enumerate(checks, 1):
            start = time.monotonic()
            options = []
            if prior is not None:
                snapshot = guest_root + "/prior.txt"
                vm("/bin/sh", "-c", 'umask 077; cat > "$1"', "snapshot", snapshot, data=prior)
                options = ["--input", snapshot]
            request = call("start", "--task", task,
                "--request-key", f"turn-{i}", "--browser-grant", grant, "--max-model-calls", "8",
                "--deadline-unix-ms", str(time.time_ns() // 1_000_000 + 180_000),
                *options)
            run_id = json.loads(request.stdout)["id"]
            finished = call("wait", "--timeout-s", "160", run_id, timeout=170, check=False)
            if finished.returncode:
                print(call("events", run_id).stdout, file=sys.stderr)
                raise AssertionError(f"Turn {i} did not verify, exit {finished.returncode}")
            prior = call("artifact", run_id).stdout
            assert prior.removesuffix("\n") in checks[task]
            meter = json.loads(call("meter", run_id).stdout)
            print(json.dumps({"turn": i, "model_calls": meter["model_calls_used"],
                              "elapsed_s": round(time.monotonic() - start, 2), "verified": True}), flush=True)
    finally:
        for service in reversed(units):
            vm("systemctl", "--user", "stop", service, check=False)
        for child in reversed(children):
            if child.poll() is None:
                child.terminate()
                try:
                    child.wait(timeout=6)
                except subprocess.TimeoutExpired:
                    child.kill()
                    child.wait()
        profile_directory.cleanup()
        if server:
            server.shutdown()
            server.server_close()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--vm", default="yohaku-linux")
    parser.add_argument("--chrome", default="/Applications/Google Chrome.app/Contents/MacOS/Google Chrome")
    parser.add_argument("--worker", required=True, help="Absolute worker path in the Lima guest")
    parser.add_argument("--daemon", required=True, help="Absolute browser-daemon path in the Lima guest")
    parser.add_argument("--model", default="yohaku-browser-gptoss")
    parser.add_argument("--model-port", type=int, default=1234)
    parser.add_argument("--public-releases", action="store_true", help="Compare the public Kageha releases")
    parser.add_argument("--existing-chrome", action="store_true", help="Attach the releases comparison to the open Mac Chrome tab")
    parser.add_argument("--tab-url", help="Exact releases tab URL, optionally with a unique fragment")
    parser.add_argument("--chrome-data-dir", type=Path,
                        default=Path.home() / "Library/Application Support/Google/Chrome")
    args = parser.parse_args()
    if args.existing_chrome and not args.public_releases:
        parser.error("--existing-chrome requires --public-releases")
    if args.tab_url and (not args.existing_chrome or urldefrag(args.tab_url).url != PUBLIC_RELEASES):
        parser.error("--tab-url requires the existing Kageha releases page URL")
    run(args)
