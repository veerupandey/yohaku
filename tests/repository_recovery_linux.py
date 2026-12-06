"""Recover a repository repair from its pinned checkout and detect a replaced workspace."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import socket as sockets
import subprocess
import sys
import tempfile
import time

from recovery_comparison_linux import LiveModel, ModelFixture, await_condition


EXPECTED = b"quantity-aware total verified\n"
DIAGNOSIS = "expected 18, got 13"
LIVE_TASK = ("Repair the invoice total in this repository using the tests for guidance. First, "
             "run python3 test_quote.py without editing any source, and append investigated plus "
             "a newline to investigation.log in that tool call. Wait for its result. Then fix the "
             "implementation based on the failure, leave the test intact, and save its passing stdout to result.")
INVESTIGATE = "printf 'investigated\\n' >> investigation.log; cat quote.py; python3 test_quote.py"
REPAIR = """python3 - <<'PY'
from pathlib import Path
source = Path('quote.py')
old = source.read_text()
assert 'sum(price for price, count in rows)' in old
source.write_text(old.replace('sum(price for price, count in rows)', 'sum(price * count for price, count in rows)'))
PY
python3 test_quote.py > result && printf 'repo artifact verified\\n'
"""


class RepairProvider(ModelFixture):
    def complete(self, body, size):
        messages = body["messages"]
        results = "\n".join(json.dumps(message.get("content")) for message in messages if message["role"] == "tool")
        diagnosed = DIAGNOSIS in results and "sum(price for price, count in rows)" in results
        after_fault = self.fault_injected.is_set()
        self.requests.append({"after_fault": after_fault, "diagnosed": diagnosed, "size": size})
        if "repo artifact verified" in results:
            return {"role": "assistant", "content": "The pinned checkout passed its invoice test."}
        if diagnosed and not after_fault:
            self.ready_to_crash.set()
            self.release_original_handler.wait(30)
            return None
        command = REPAIR if diagnosed else INVESTIGATE
        return {"role": "assistant", "content": None, "tool_calls": [{
            "id": "repair-fixture" if diagnosed else "investigate-fixture", "type": "function",
            "function": {"name": "shell", "arguments": json.dumps({"command": command, "timeout_s": 5})},
        }]}


def git(repository, *args):
    return subprocess.run(["git", "-C", str(repository), *args], check=True, capture_output=True,
                          timeout=10).stdout.decode().strip()


def exercise(binary, cgroup, root, repository, revision, replace_workspace, live=None):
    state = root / "state"
    root.mkdir()
    workspace = None

    def file_matches(name, expected):
        if workspace is None:
            return False
        file = workspace / name
        return file.is_file() and file.read_bytes() == expected

    provider = (LiveModel(*live, lambda: file_matches("investigation.log", b"investigated\n"),
                          lambda: file_matches("result", EXPECTED), effect_marker=DIAGNOSIS)
                if live else RepairProvider())
    socket = str(state / "worker.sock")
    env = {**os.environ, "YOHAKU_MODEL_NAME": "fixture-model", "YOHAKU_MODEL_PROTOCOL": "openai_compat",
           "YOHAKU_MODEL_KEY": "local-fixture", "YOHAKU_MODEL_URL": provider.base + "/chat/completions"}
    command = [binary, "serve", "--state-dir", str(state), "--cgroup-root", cgroup,
               "--repository", str(repository)]
    workers = []

    def call(action, *arguments, check=True):
        return subprocess.run([binary, action, "--socket", socket, *arguments],
                              capture_output=True, check=check, timeout=10)

    def worker():
        child = subprocess.Popen(command, env=env)
        workers.append(child)
        await_condition(lambda: b"Query returned no rows" in call("status", "missing", check=False).stderr,
                        8, "The repository worker did not become ready")
        return child

    try:
        first = worker()
        digest = hashlib.sha256(EXPECTED).hexdigest()
        deadline = time.time_ns() // 1_000_000 + (150_000 if live else 60_000)
        task = LIVE_TASK if live else "Investigate and repair the failed invoice test. Save its report."
        start = ["--request-key", "repair", "--task", task,
                 "--revision", revision, "--deadline-unix-ms", str(deadline),
                 "--artifact-sha256", digest, "--max-model-calls", "8"]
        with sockets.socket(sockets.AF_UNIX) as abandoned:
            abandoned.connect(socket)
            request = {"action": "start", "request_key": "repair", "request": {
                "task": task, "input_sha256": hashlib.sha256(task.encode()).hexdigest(),
                "deadline_unix_ms": deadline, "max_model_calls": 8, "artifact_sha256": digest,
                "repository_revision": revision,
            }}
            abandoned.sendall(json.dumps(request).encode() + b"\n")
        admitted = json.loads(call("start", *start).stdout)
        run_id = admitted["id"]
        workspace = state / "runs" / run_id / "workspace"
        try:
            await_condition(provider.ready_to_crash.is_set, 60 if live else 10,
                            "The initial model did not observe the failing test in the pinned checkout")
        except RuntimeError:
            print(call("events", run_id, check=False).stdout.decode(), file=sys.stderr)
            print(provider.requests, file=sys.stderr)
            raise
        earlier = json.loads(call("events", run_id, "--after", "0").stdout)
        first.kill()
        first.wait(timeout=5)
        provider.fault_injected.set()
        provider.release_original_handler.set()
        assert (workspace / "investigation.log").read_text() == "investigated\n"
        if replace_workspace:
            original = workspace.with_name("original-workspace")
            workspace.rename(original)
            shutil.copytree(original, workspace)
            assert (workspace / "quote.py").read_bytes() == (original / "quote.py").read_bytes()
            assert (workspace / "quote.py").stat().st_mtime_ns == (original / "quote.py").stat().st_mtime_ns
        worker()

        expected_phase = "needs_review" if replace_workspace else "succeeded"

        def completed():
            status = json.loads(call("status", run_id).stdout)
            return status if status["phase"] == expected_phase else None

        final = await_condition(completed, 65 if live else 10, f"The run did not reach {expected_phase}")
        assert json.loads(call("start", *start).stdout)["id"] == run_id
        assert final["request"]["deadline_unix_ms"] == deadline
        assert (workspace / "investigation.log").read_text() == "investigated\n"
        events = json.loads(call("events", run_id).stdout)
        assert len([event for event in events if event["kind"] == "admitted"]) == 1
        assert events[:len(earlier)] == earlier
        replay = json.loads(call("events", run_id, "--after", str(earlier[-1]["cursor"])).stdout)
        assert replay == events[len(earlier):]
        sources = [(event["data"]["attempt_id"], event["data"]["source_sequence"])
                   for event in events if event["kind"] == "attempt_state"]
        assert sources and len(set(sources)) == len(sources)
        if replace_workspace:
            assert not any(request["after_fault"] for request in provider.requests)
            assert "workspace binding changed" in events[-1]["data"]["evidence"]["reason"]
            assert call("artifact", run_id, check=False).returncode != 0
            print("A byte-identical workspace replacement was denied before continuation.", flush=True)
        else:
            assert final["attempt_id"] != run_id
            assert (workspace / "test_quote.py").read_text() == git(repository, "show", revision + ":test_quote.py") + "\n"
            verification = subprocess.run([
                "bwrap", "--unshare-all", "--die-with-parent", "--ro-bind", "/usr", "/usr",
                "--symlink", "usr/lib", "/lib", "--symlink", "usr/bin", "/bin", "--dev", "/dev",
                "--ro-bind", str(workspace), "/fixture", "--chdir", "/fixture",
                "--", "/usr/bin/python3", "-BI", "-c", "import runpy,sys; sys.path.insert(0, '/fixture'); runpy.run_path('test_quote.py')",
            ], capture_output=True, check=True, timeout=5)
            assert verification.stdout == EXPECTED
            assert call("artifact", run_id).stdout == EXPECTED
            model_calls = json.loads(call("meter", run_id).stdout)["model_calls_used"]
            if live:
                assert 3 <= model_calls <= 8
                assert next(request for request in provider.requests if request["after_fault"])["saw_effect_result"]
                print(json.dumps({"model": live[1], "run_id": run_id, "revision": revision,
                                  "artifact_sha256": digest, "model_calls": model_calls,
                                  "usage": [item["usage"] for item in provider.requests if "usage" in item]}), flush=True)
            else:
                assert model_calls == 4
            evidence = events[-1]["data"]["evidence"]
            assert evidence["repository_revision"] == revision
            assert len(evidence["archive_sha256"]) == 64
            assert len([event for event in events if event["kind"] == "resumed"]) == 1
            print("The pinned Git revision resumed the repair, retained its budget, and published a verified report.", flush=True)

            sealed = workspace.with_name("verified.result")
            original = sealed.stat()
            sealed.write_bytes(b"?" + EXPECTED[1:])
            os.utime(sealed, ns=(original.st_atime_ns, original.st_mtime_ns))
            assert sealed.stat().st_size == original.st_size
            assert sealed.stat().st_mtime_ns == original.st_mtime_ns
            assert call("artifact", run_id, check=False).returncode != 0
            print("A sealed artifact with changed bytes and unchanged size and time was rejected.", flush=True)

            stale = git(repository, "rev-parse", "HEAD")
            stale_run = json.loads(call("start", "--request-key", "stale", "--task", "Inspect the result",
                                        "--revision", stale, "--deadline-unix-ms", str(deadline),
                                        "--artifact-sha256", digest).stdout)["id"]
            await_condition(lambda: json.loads(call("status", stale_run).stdout)["phase"] == "failed",
                            8, "A checkout with a preexisting result was admitted to execution")
            stale_events = json.loads(call("events", stale_run).stdout)
            assert "reserved" in stale_events[-1]["data"]["evidence"]["reason"]
            assert not any(event["kind"] == "effect_intent" for event in stale_events)
            print("A preexisting result at the requested revision could not satisfy verification.", flush=True)
    finally:
        provider.close()
        for child in reversed(workers):
            if child.poll() is None:
                child.terminate()
                child.wait(timeout=5)


def main(binary, cgroup, live):
    with tempfile.TemporaryDirectory(prefix="yh-repo-") as directory:
        root = Path(directory)
        repository = root / "source"
        repository.mkdir()
        git(repository, "init", "--initial-branch=main")
        git(repository, "config", "user.name", "Yohaku fixture")
        git(repository, "config", "user.email", "fixture@example.invalid")
        (repository / "quote.py").write_text("def total(rows):\n    return sum(price for price, count in rows)\n")
        (repository / "test_quote.py").write_text(
            "from quote import total\n"
            "got = total([(5, 2), (8, 1)])\n"
            "assert got == 18, f'expected 18, got {got}'\n"
            "print('quantity-aware total verified')\n"
        )
        git(repository, "add", "quote.py", "test_quote.py")
        git(repository, "commit", "-m", "Record checkout with invoice bug")
        revision = git(repository, "rev-parse", "HEAD")
        (repository / "quote.py").write_text("raise RuntimeError('This later source must stay outside the run')\n")
        (repository / "result").write_bytes(EXPECTED)
        git(repository, "add", "quote.py", "result")
        git(repository, "commit", "-m", "Move the source branch and add a stale result")
        exercise(binary, cgroup, root / "restart", repository, revision, False, live)
        if not live:
            exercise(binary, cgroup, root / "replaced", repository, revision, True)
        assert "later source" in (repository / "quote.py").read_text()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary")
    parser.add_argument("cgroup")
    parser.add_argument("--live-endpoint")
    parser.add_argument("--live-model")
    args = parser.parse_args()
    if bool(args.live_endpoint) != bool(args.live_model):
        parser.error("--live-endpoint and --live-model must be specified together")
    main(args.binary, args.cgroup, (args.live_endpoint, args.live_model) if args.live_endpoint else None)
