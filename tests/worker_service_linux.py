"""Qualify the shipped systemd unit against a local model and a worker crash."""
import hashlib
import json
from pathlib import Path
import stat
import subprocess
import sys
import tempfile
import time
import uuid

from recovery_comparison_linux import ARTIFACT, TASK, ModelFixture, await_condition


def systemctl(*args, check=True):
    return subprocess.run(["systemctl", "--user", "--no-ask-password", *args],
                          check=check, capture_output=True, text=True, timeout=15)


def run(binary, fixture):
    service = "yohaku-worker-qualification-" + uuid.uuid4().hex[:12]
    unit = service + ".service"
    state_home = subprocess.check_output(["systemd-path", "user-state-private"], text=True).strip()
    state = Path(state_home) / service
    assert not state.exists()

    def command(action, *args, check=True):
        return subprocess.run([binary, action, "--socket", str(state / "worker.sock"), *args],
                              check=check, capture_output=True, timeout=12)

    with tempfile.TemporaryDirectory(prefix="yh-service-") as directory:
        directory = Path(directory)
        model_env = directory / "worker.env"
        model_env.write_text(f"YOHAKU_MODEL_URL={fixture.base}/chat/completions\n"
                             "YOHAKU_MODEL_NAME=fixture-model\nYOHAKU_MODEL_KEY=local-fixture\n"
                             "YOHAKU_MODEL_PROTOCOL=openai_compat\n")
        model_env.chmod(0o600)
        template = Path(__file__).resolve().parent.parent / "deploy" / "yohaku.service"
        unit_path = directory / unit
        # Isolate the unit name, file paths and state directory. Keep its execution policy.
        unit_path.write_text(template.read_text()
                             .replace("StateDirectory=yohaku\n", f"StateDirectory={service}\n")
                             .replace("--state-dir=%S/yohaku", f"--state-dir=%S/{service}")
                             .replace("%h/.config/yohaku/worker.env", str(model_env))
                             .replace("%h/.config/yohaku/web.env", str(directory / "web.env"))
                             .replace("--artifact-verifier=%h/.local/share/yohaku/result-verifier.py",
                                      '"--artifact-verifier=' + str(template.with_name("result-verifier.py")) + '"')
                             .replace("%h/.local/bin/yohaku", '"' + binary + '"'))
        systemctl("link", str(unit_path))
        try:
            systemctl("start", unit)
            await_condition(lambda: b"Query returned no rows" in command("status", "missing", check=False).stderr,
                            10, "The installed worker did not open its control socket")
            assert stat.S_IMODE(state.stat().st_mode) == 0o700
            assert stat.S_IMODE((state / "worker.sock").stat().st_mode) == 0o600
            first_pid = int(systemctl("show", "-p", "MainPID", "--value", unit).stdout)
            service_cgroup = systemctl("show", "-p", "ControlGroup", "--value", unit).stdout.strip()
            assert first_pid > 0 and service_cgroup.endswith("/" + unit)
            bound = (state / "delegation").read_text()
            assert bound == "/sys/fs/cgroup" + service_cgroup

            deadline = time.time_ns() // 1_000_000 + 60_000
            original = json.loads(command("start", "--request-key", "service-recovery", "--task", TASK,
                                          "--deadline-unix-ms", str(deadline), "--max-model-calls", "8",
                                          "--artifact-sha256", hashlib.sha256(ARTIFACT).hexdigest()).stdout)
            run_id = original["id"]
            assert fixture.ready_to_crash.wait(10), "The model did not receive the first verified effect"
            assert command("wait", "--timeout-s", "1", run_id, check=False).returncode == 124
            effect = state / "runs" / run_id / "workspace" / "effect.log"
            assert effect.read_bytes() == b"effect\n"
            fixture.fault_injected.set()
            systemctl("kill", "--kill-whom=main", "--signal=KILL", unit)
            fixture.release_original_handler.set()

            def replacement_ready():
                pid = int(systemctl("show", "-p", "MainPID", "--value", unit).stdout)
                return pid and pid != first_pid and command("status", run_id, check=False).returncode == 0

            await_condition(replacement_ready, 12, "systemd did not automatically restart the worker")
            completed = json.loads(command("wait", "--timeout-s", "8", run_id).stdout)
            assert completed["id"] == run_id and completed["phase"] == "succeeded"
            assert completed["attempt_id"] != original["attempt_id"]
            assert completed["request"] == original["request"]
            assert command("artifact", run_id).stdout == ARTIFACT
            assert effect.read_bytes() == b"effect\n"
            assert (state / "delegation").read_text() == bound
            assert not (Path(bound) / ("yohaku-" + run_id)).exists()
            events = json.loads(command("events", run_id).stdout)
            assert sum(event["kind"] == "resumed" for event in events) == 1
            meter = json.loads(command("meter", run_id).stdout)
            assert meter["model_calls_limit"] == 8 and meter["deadline_unix_ms"] == deadline
            assert meter["model_calls_used"] == len(fixture.requests) == 4
            print("The shipped worker unit delegated its own cgroup and loaded its private provider configuration.")
            print("systemd restarted a killed worker and the original run verified its artifact with one effect.")
        except (AssertionError, RuntimeError, subprocess.CalledProcessError, subprocess.TimeoutExpired):
            subprocess.run(["journalctl", "--user", "--unit", unit, "--lines", "35", "--no-pager"], check=False)
            raise
        finally:
            systemctl("stop", unit, check=False)
            systemctl("clean", "--what=state", unit, check=False)
            systemctl("reset-failed", unit, check=False)
            systemctl("disable", unit)
            assert not state.exists(), "The disposable service left its private fixture state behind"


if __name__ == "__main__":
    fixture = ModelFixture()
    try:
        run(str(Path(sys.argv[1]).resolve(strict=True)), fixture)
    finally:
        fixture.close()
