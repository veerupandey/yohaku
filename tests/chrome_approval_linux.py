"""Exercise Chrome's actual permission dialog on a private Xvfb display."""
import argparse
import hashlib
from http.server import ThreadingHTTPServer
import json
import os
from pathlib import Path
import subprocess
import tempfile
import threading
import time

from PIL import ImageGrab

from signed_browser_linux import Site as FixtureSite, wait_for


class Site(FixtureSite):
    authenticated_pages = 0

    def do_GET(self):
        if self.path == "/login":
            self.send_response(303)
            self.send_header("Set-Cookie", "fixture=authenticated; HttpOnly; SameSite=Strict; Path=/")
            self.send_header("Location", "/")
            self.end_headers()
        else:
            if self.path == "/" and "fixture=authenticated" in self.headers.get("Cookie", ""):
                type(self).authenticated_pages += 1
            super().do_GET()


def exercise(binary, daemon, chrome, cgroup):
    assert os.environ.get("DISPLAY"), "Run on a private Xvfb display"
    with tempfile.TemporaryDirectory(prefix="yh-chrome-") as directory:
        root = Path(directory)
        chrome_config = root / "config"
        browser_state = root / "browser"
        browser_state.mkdir(mode=0o700)
        state = root / "worker"
        socket = state / "worker.sock"
        site = ThreadingHTTPServer(("127.0.0.1", 0), Site)
        sibling = ThreadingHTTPServer(("127.0.0.1", 0), Site)
        for server in (site, sibling):
            threading.Thread(target=server.serve_forever, daemon=True).start()
        url = f"http://127.0.0.1:{site.server_port}/"
        sibling_url = f"http://127.0.0.1:{sibling.server_port}/private"
        env = {**os.environ, "HOME": str(root), "XDG_CONFIG_HOME": str(chrome_config),
               "XDG_CACHE_HOME": str(root / "cache")}
        processes = []

        def launch(name, args, settings=None):
            with (root / (name + ".log")).open("w") as log:
                child = subprocess.Popen(args, env=settings, stdout=log, stderr=log)
            processes.append(child)
            return child

        def ui(*args, check=True):
            return subprocess.run(["xdotool", *args], capture_output=True, text=True, check=check).stdout.strip()

        def call(action, *args, check=True):
            return subprocess.run([binary, action, "--socket", str(socket), *args],
                                  capture_output=True, timeout=20, check=check)

        def worker(name):
            process = launch(name, [binary, "serve", "--fixture", "--state-dir", str(state),
                                    "--cgroup-root", cgroup, "--signed-in-browser", str(grant)])
            wait_for(lambda: b"Query returned no rows" in call("status", "missing", check=False).stderr,
                     "running Yohaku worker")
            return process

        def start_daemon(name):
            return launch(name, [daemon, "--state-dir", str(browser_state), "--instance-id", "fixture",
                                 "--application-id", "fixture", "--adapter-config", str(adapter), "--standalone", "on"])

        def start(key, task):
            deadline = str(time.time_ns() // 1_000_000 + 55_000)
            digest = hashlib.sha256(b"yohaku fixture\n").hexdigest()
            return json.loads(call("start", "--task", task, "--request-key", key, "--deadline-unix-ms", deadline,
                                   "--artifact-sha256", digest, "--browser-grant", grant_digest).stdout)["id"]

        def wait(run, code):
            result = call("wait", "--timeout-s", "15", run, check=False)
            assert result.returncode == code, (result.stdout, result.stderr, call("events", run).stdout)

        def ordinary_approval_visible():
            screenshot = ImageGrab.grab(xdisplay=os.environ["DISPLAY"])
            return screenshot.getpixel((367, 98))[0] > 230 and screenshot.getpixel((1100, 700))[0] < 180

        def attach(grant_path):
            child = subprocess.Popen([binary, "attach-chrome", "--daemon-state", str(browser_state),
                                      "--tab-url", url, "--workspace", "fixture", "--grant", str(grant_path)],
                                     stdout=subprocess.PIPE, stderr=subprocess.PIPE)
            processes.append(child)
            wait_for(ordinary_approval_visible, "Chrome's native connection approval", timeout=8)
            assert child.poll() is None and not grant_path.exists()
            return child

        try:
            browser = launch("chrome", [chrome, "--no-sandbox", "--no-first-run", "--no-default-browser-check",
                             "--ozone-platform=x11", "--disable-gpu", "--disable-background-networking",
                             "--disable-sync", "--lang=en-US", "--window-position=0,0", "--window-size=1150,875",
                             url + "login"], env)
            wait_for(lambda: Site.authenticated_pages == 1, "signed-in fixture tab")
            window = next(window for window in ui("search", "--onlyvisible", "--name", ".").split()
                          if "Google Chrome" in ui("getwindowname", window))
            ui("windowfocus", window)
            ui("key", "ctrl+t")
            ui("type", sibling_url)
            ui("key", "Return")
            ui("key", "ctrl+t")
            ui("type", "chrome://inspect/#remote-debugging")
            ui("key", "Return")
            wait_for(lambda: "Inspect with Chrome" in ui("getwindowname", window), "Chrome inspect settings")
            profile = chrome_config / "google-chrome"
            assert not (profile / "DevToolsActivePort").exists()
            time.sleep(0.4)
            screenshot = ImageGrab.grab(xdisplay=os.environ["DISPLAY"])
            # Chrome's first tab may show an additional startup info bar. Find the
            # checkbox outline in the consent panel instead of assuming its y offset.
            check_y = next((y for y in range(142, 290) if all(
                screenshot.getpixel((x, y))[0] < 170 and screenshot.getpixel((x, y + 2))[0] > 230
                for x in range(208, 214)
            )), None)
            assert check_y is not None, "The remote-debugging checkbox was not visible"
            ui("mousemove", "211", str(check_y + 5), "click", "1")
            wait_for((profile / "DevToolsActivePort").exists, "approval-mode debugger endpoint")

            adapter = root / "adapter.json"
            subprocess.run([binary, "prepare-chrome", "--chrome-data-dir", str(profile), "--tab-url", url,
                            "--workspace", "fixture", "--adapter", str(adapter)], check=True, timeout=5)
            assert (adapter.stat().st_mode & 0o777) == 0o600
            native = start_daemon("daemon")
            descriptor = browser_state / "daemon.json"
            wait_for(descriptor.exists, "Kageha browser daemon")

            rejected_grant = root / "rejected.json"
            denied = attach(rejected_grant)
            ui("windowfocus", window)
            ui("key", "Escape")
            wait_for(lambda: not ordinary_approval_visible(), "Chrome rejected the debugger connection", timeout=5)
            _, reason = denied.communicate(timeout=10)
            assert denied.returncode != 0 and not rejected_grant.exists(), reason

            grant = root / "grant.json"
            permission = attach(grant)
            time.sleep(1.3)
            assert permission.poll() is None
            ui("windowfocus", window)
            ui("key", "Tab")
            ui("key", "Return")
            digest, error = permission.communicate(timeout=15)
            assert permission.returncode == 0, (digest, error)
            grant_digest = digest.decode().strip()
            assert grant_digest == hashlib.sha256(grant.read_bytes()).hexdigest()
            assert (grant.stat().st_mode & 0o777) == 0o600

            process = worker("first-worker")
            first = start("first", "fixture-signed")
            wait(first, 0)
            assert Site.effects == 1
            assert call("artifact", first).stdout == b"yohaku fixture\n"
            assert not ordinary_approval_visible()
            ui("key", "ctrl+1")
            ui("key", "ctrl+r")
            wait_for(lambda: Site.authenticated_pages == 2, "operator reload of the approved tab")

            resumed = start("restart", "fixture-signed-restart")
            wait_for((state / "fixture-checkpoint").exists, "verified browser checkpoint")
            assert Site.effects == 2
            process.kill()
            process.wait(timeout=4)
            worker("restarted-worker")
            wait(resumed, 0)
            assert call("artifact", resumed).stdout == b"yohaku fixture\n"
            assert json.loads(call("status", resumed).stdout)["attempt_id"] != resumed
            assert Site.effects == 2 and not ordinary_approval_visible()

            stopping = start("stop", "fixture-signed-stop")
            wait_for((state / "runs" / stopping / "workspace" / "browser-ready").exists,
                     "signed-in script before Stop")
            call("stop", stopping)
            wait(stopping, 130)
            assert browser.poll() is None and Site.effects == 2

            old_epoch = json.loads(descriptor.read_text())["service_epoch"]
            native.terminate()
            native.wait(timeout=4)
            start_daemon("replacement-daemon")

            def replacement_ready():
                try:
                    return json.loads(descriptor.read_text())["service_epoch"] != old_epoch
                except FileNotFoundError:
                    return False

            wait_for(replacement_ready, "replacement Kageha browser daemon")
            without_approval = start("new-daemon", "fixture-signed")
            wait(without_approval, 1)
            assert Site.effects == 2 and not ordinary_approval_visible()
            assert browser.poll() is None
            print("Chrome denied one attach and approved the next after a deliberate delay.")
            print("One approved connection covered two verified clicks, a worker restart, and Stop.")
            print("Replacing the browser daemon required another operator approval.")
        except Exception:
            if screenshot_path := os.environ.get("YOHAKU_CHROME_FAILURE_SCREENSHOT"):
                ImageGrab.grab(xdisplay=os.environ["DISPLAY"]).save(screenshot_path)
            for path in root.glob("*.log"):
                print(path.name, path.read_text()[-2500:])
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
            for server in (site, sibling):
                server.shutdown()
                server.server_close()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary")
    parser.add_argument("daemon")
    parser.add_argument("chrome")
    parser.add_argument("cgroup")
    args = parser.parse_args()
    exercise(args.binary, args.daemon, args.chrome, args.cgroup)
