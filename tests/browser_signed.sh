set -eu
python3 - <<'PY'
import json
import os
from pathlib import Path
import socket
import subprocess
import sys
import time

def browser(**operation):
    with socket.socket(socket.AF_UNIX) as sock:
        sock.settimeout(10)
        sock.connect(os.environ["YOHAKU_BROWSER_SOCKET"])
        sock.sendall(json.dumps(operation).encode() + b"\n")
        with sock.makefile() as reply:
            return json.loads(reply.readline())

outside_tab = browser(operation="observe", target_id="other-tab")
assert outside_tab["status"] == "error", outside_tab
mode = os.environ["YOHAKU_FIXTURE_MODE"]
if mode == "read-only":
    response = json.loads(subprocess.check_output([sys.executable, os.environ["YOHAKU_BROWSER_CLIENT"]]))
else:
    response = browser(operation="observe")
if mode == "origin":
    assert response["status"] == "error" and "outside the granted origin" in response["message"], response
else:
    assert response["status"] == "ok", response
    observed = response["data"]
    assert "private sibling tab" not in json.dumps(observed)
    target = next(control["ref"] for control in observed["controls"] if control["name"] == "Create signed-in fixture")
    section = browser(operation="read_text", selector="button")
    assert section["status"] == "ok" and section["data"]["text"] == "Create signed-in fixture", section
    if mode == "stop":
        Path("browser-ready").touch()
        time.sleep(60)
    elif mode == "read-only":
        preferences = browser(operation="read_text", selector="#preferences", include_control_states=True)
        assert preferences["status"] == "ok", preferences
        assert preferences["data"]["controls"] == [
            {"role": "checkbox", "name": "Fixture checkbox", "checked": True},
            {"role": "radio", "name": "Fixture unselected radio", "checked": False},
        ], preferences
        assert "omitted-fixture-secret" not in json.dumps(preferences), preferences
        for action, fields in (("click", {"expected_selector": "h1", "expected_text": "Site saved fixture"}),
                               ("fill", {"text": "fixture value"})):
            result = browser(operation=action, action_id="denied-" + action,
                             observation_id=observed["observation_id"], target=target, **fields)
            assert result["status"] == "error" and "read-only" in result["message"], result
    else:
        response = browser(operation="click", action_id="fixture-click", observation_id=observed["observation_id"],
                           target=target, expected_selector="h1", expected_text="Site saved fixture")
        assert response["status"] == "ok", response
        assert response["data"]["state"] == "verified", response
Path("result").write_text("yohaku fixture\n")
PY
