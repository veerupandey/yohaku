"""Check unresolved shell dispatch and accepted Stop across a worker crash."""
import hashlib
import json
import os
from pathlib import Path
import signal
import sqlite3
import subprocess
import sys
import tempfile
import time

from recovery_comparison_linux import ModelFixture, await_condition


class FaultProvider(ModelFixture):
    def complete(self, body, size):
        self.requests.append(size)
        return {"role": "assistant", "content": None, "tool_calls": [{
            "id": "fixture-release", "type": "function",
            "function": {"name": "shell", "arguments": json.dumps({
                "command": "printf 'released\\n' >> effect.log; setsid sleep 60 & wait",
                "timeout_s": 45,
            })},
        }]}


def exercise(binary, cgroup, root, accepted_stop):
    state = root / "state"
    root.mkdir()
    socket = str(state / "worker.sock")
    provider = FaultProvider()
    env = {**os.environ, "YOHAKU_MODEL_URL": provider.base + "/chat/completions",
           "YOHAKU_MODEL_KEY": "local-fixture", "YOHAKU_MODEL_NAME": "fixture-model",
           "YOHAKU_MODEL_PROTOCOL": "openai_compat"}
    workers = []
    scope_state = None
    control = subprocess.Popen(["sleep", "60"])

    def call(action, *args):
        return subprocess.run([binary, action, "--socket", socket, *args],
                              capture_output=True, timeout=6)

    def launch():
        worker = subprocess.Popen([binary, "serve", "--state-dir", str(state), "--cgroup-root", cgroup], env=env)
        workers.append(worker)
        await_condition(lambda: b"Query returned no rows" in call("status", "missing").stderr,
                        10, "The worker never became ready")
        return worker

    def populated(path):
        return path.exists() and "populated 1" in path.read_text().splitlines()

    try:
        worker = launch()
        sha = hashlib.sha256(b"fixture result").hexdigest()
        deadline = time.time_ns() // 1_000_000 + 60_000
        started = call("start", "--request-key", "fault", "--task", "Run the contained fixture",
                       "--deadline-unix-ms", str(deadline), "--artifact-sha256", sha)
        started.check_returncode()
        run = json.loads(started.stdout)
        run_id = run["id"]
        effect = state / "runs" / run_id / "workspace" / "effect.log"
        scope_state = Path(cgroup) / ("yohaku-" + run_id) / "cgroup.events"
        await_condition(lambda: effect.is_file() and populated(scope_state), 10,
                        "The shell never released its contained command")
        if accepted_stop:
            acknowledged = call("stop", run_id)
            acknowledged.check_returncode()
            assert json.loads(acknowledged.stdout)["phase"] == "stop_requested"
            os.kill(worker.pid, signal.SIGSTOP)
            # Establish the precise fault boundary from the durable state and cgroup.
            with sqlite3.connect(state / "runs.sqlite") as database:
                phase = database.execute("SELECT json_extract(record, '$.phase') FROM runs WHERE id=?", (run_id,)).fetchone()[0]
            if phase != "stop_requested" or not populated(scope_state):
                return False
        worker.kill()
        worker.wait(timeout=4)
        launch()
        phase = "stopped" if accepted_stop else "needs_review"
        await_condition(lambda: json.loads(call("status", run_id).stdout)["phase"] == phase,
                        10, f"Recovery did not reach {phase}")
        if not accepted_stop:
            result = call("stop", run_id)
            result.check_returncode()
            await_condition(lambda: json.loads(call("status", run_id).stdout)["phase"] == "stopped",
                            10, "The uncertain command could not be stopped")
        assert not scope_state.exists()
        assert control.poll() is None
        assert effect.read_text() == "released\n"
        assert len(provider.requests) == 1
        assert call("artifact", run_id).returncode != 0
        events = json.loads(call("events", run_id).stdout)
        fence = next(event["cursor"] for event in events if event["kind"] == "phase"
                     and event["data"]["phase"] == "stop_requested")
        assert not any(event["kind"] == "effect_intent" and event["cursor"] > fence for event in events)
        return True
    finally:
        provider.close()
        for worker in reversed(workers):
            if worker.poll() is None:
                # A fixture may stop the process at the boundary before it kills it.
                worker.kill()
                worker.wait(timeout=4)
        if scope_state is not None and scope_state.exists():
            scope_state.with_name("cgroup.kill").write_text("1")
        control.terminate()
        control.wait(timeout=4)


if __name__ == "__main__":
    binary, cgroup = sys.argv[1:]
    with tempfile.TemporaryDirectory(prefix="yh-fault-") as directory:
        root = Path(directory)
        assert exercise(binary, cgroup, root / "unknown", False)
        print("A real command interrupted between release and receipt entered Needs review without replay.")
        for iteration in range(5):
            if exercise(binary, cgroup, root / f"stopping-{iteration}", True):
                break
        else:
            raise AssertionError("Could not observe a live run after accepted Stop and before quiescence")
        print("Accepted Stop survived a crash before quiescence and left no descendants or later releases.")
