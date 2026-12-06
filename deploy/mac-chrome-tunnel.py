#!/usr/bin/env python3
"""Forward one Mac Chrome debugger and an optional model server into a Lima guest."""

import argparse
import json
import os
from pathlib import Path
import re
import shlex
import signal
import stat
import subprocess
import tempfile
import time
import uuid


def debugger(directory):
    try:
        fd = os.open(directory / "DevToolsActivePort", os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    except FileNotFoundError:
        raise ValueError("Enable remote debugging in Chrome at chrome://inspect/#remote-debugging.") from None
    with os.fdopen(fd, "rb") as marker:
        info = os.fstat(marker.fileno())
        if not stat.S_ISREG(info.st_mode) or info.st_uid != os.getuid():
            raise ValueError("Chrome's debugger marker must belong to the current user.")
        value = marker.read(1025).decode("ascii").splitlines()
    if len(value) != 2 or not value[0].isdecimal() or not 0 < int(value[0]) <= 65535:
        raise ValueError("Chrome's debugger marker has an invalid port or endpoint.")
    prefix = "/devtools/browser/"
    if not value[1].startswith(prefix):
        raise ValueError("Chrome's debugger marker does not identify a browser endpoint.")
    endpoint = prefix + str(uuid.UUID(value[1][len(prefix):]))
    return int(value[0]), endpoint


def run(args):
    if not re.fullmatch(r"[a-zA-Z0-9][a-zA-Z0-9_-]*", args.vm):
        raise ValueError("Use a Lima instance name.")
    if not args.chrome_only and not 0 < args.model_port <= 65535:
        raise ValueError("The model port must be between 1 and 65535.")
    chrome_port, endpoint = debugger(args.chrome_data_dir)
    ssh_config = subprocess.check_output(
        ["limactl", "list", "--format", "{{.SSHConfigFile}}", args.vm], text=True
    ).strip()
    if not ssh_config or not Path(ssh_config).is_file():
        raise ValueError("Start the Lima instance before connecting Chrome.")
    destination = "lima-" + args.vm
    with tempfile.TemporaryDirectory(prefix="yh-ssh-", dir="/tmp") as room:
        ssh = ["ssh", "-F", ssh_config, "-S", room + "/control", "-o", "BatchMode=yes",
               "-o", "ConnectTimeout=5", "-o", "ServerAliveInterval=10"]

        def command(*parts, text=None, check=True):
            return subprocess.run([*ssh, *parts], input=text, capture_output=True,
                                  text=True, timeout=10, check=check)

        def guest(*parts, **options):
            return command(destination, shlex.join(parts), **options)

        def forward(port):
            result = command("-O", "forward", "-R", f"127.0.0.1:0:127.0.0.1:{port}", destination)
            return int(result.stdout.strip())

        master = subprocess.Popen([*ssh, "-MTN", "-o", "ControlPersist=no", destination],
                                  stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        directory = None
        try:
            for _ in range(50):
                if command("-O", "check", destination, check=False).returncode == 0:
                    break
                if master.poll() is not None:
                    raise ValueError("Could not connect to the Lima instance.")
                time.sleep(0.1)
            else:
                raise ValueError("The Lima SSH tunnel did not start.")
            guest_chrome_port = forward(chrome_port)
            directory = guest("mktemp", "-d", "/tmp/yh-chrome.XXXXXXXX").stdout.strip()
            guest("/bin/sh", "-c", 'umask 077; cat > "$1/DevToolsActivePort"', "write-debugger", directory,
                  text=f"{guest_chrome_port}\n{endpoint}\n")
            endpoints = {"vm": args.vm, "chrome_data_dir": directory}
            if not args.chrome_only:
                guest_model_port = forward(args.model_port)
                endpoints["model_url"] = f"http://127.0.0.1:{guest_model_port}/v1/chat/completions"
            print(json.dumps(endpoints), flush=True)
            return master.wait()
        finally:
            if directory:
                try:
                    guest("python3", "-c", "from pathlib import Path; import sys; d=Path(sys.argv[1]); "
                          "(d/'DevToolsActivePort').unlink(missing_ok=True); d.rmdir()", directory, check=False)
                except subprocess.SubprocessError:
                    pass
            if master.poll() is None:
                master.terminate()
                try:
                    master.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    master.kill()
                    master.wait()


def interrupt(_signum, _frame):
    raise KeyboardInterrupt


if __name__ == "__main__":
    signal.signal(signal.SIGTERM, interrupt)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--vm", default="yohaku-linux")
    parser.add_argument("--chrome-data-dir", type=Path,
                        default=Path.home() / "Library/Application Support/Google/Chrome")
    model = parser.add_mutually_exclusive_group()
    model.add_argument("--model-port", type=int, default=1234)
    model.add_argument("--chrome-only", action="store_true", help="Use the Linux guest’s configured provider")
    try:
        raise SystemExit(run(parser.parse_args()))
    except KeyboardInterrupt:
        raise SystemExit(130) from None
    except (ValueError, OSError, subprocess.SubprocessError) as error:
        parser.exit(1, f"Mac Chrome tunnel: {error}\n")
