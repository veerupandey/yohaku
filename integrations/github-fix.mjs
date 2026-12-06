import { execFile } from "node:child_process";
import { createHash } from "node:crypto";
import { mkdtemp, mkdir, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { isAbsolute, join } from "node:path";
import { promisify } from "node:util";

const exec = promisify(execFile);
const sha = /^[0-9a-f]{40,64}$/;
const finished = new Set(["succeeded", "failed", "stopped", "needs_review"]);
const gitEnv = {
  PATH: "/usr/bin:/bin", GIT_CONFIG_NOSYSTEM: "1", GIT_CONFIG_GLOBAL: "/dev/null",
  GIT_TERMINAL_PROMPT: "0", GIT_NO_REPLACE_OBJECTS: "1",
};

export function checkGitHubFix(config) {
  const { repo, base, checkout, token, check } = config.github ?? {};
  if (!config.telegram || !config.chat_session || !/^[\w][\w.-]*\/[\w][\w.-]*$/.test(repo) ||
      typeof base !== "string" || !/^[\w][\w./-]{0,199}$/.test(base) || base.includes("..") ||
      typeof checkout !== "string" || !isAbsolute(checkout) || typeof token !== "string" || !token ||
      !Array.isArray(check) || !check.length || !check.every((arg) => typeof arg === "string" && arg.length)) {
    throw new Error("Configure github.repo, github.base, github.checkout, github.token, and github.check for a paired Telegram chat");
  }
}

function git(cwd, args, env = gitEnv) {
  return exec("git", ["-c", "core.hooksPath=/dev/null", "-C", cwd, ...args], {
    env, timeout: 60_000, maxBuffer: 1024 * 1024,
  }).then(({ stdout }) => stdout.trim());
}

function gitHubClient(config) {
  const { repo, base, checkout, token } = config;
  const remote = `https://github.com/${repo}.git`;
  const authenticated = { ...gitEnv, GIT_CONFIG_COUNT: "1",
    GIT_CONFIG_KEY_0: "http.https://github.com/.extraHeader",
    GIT_CONFIG_VALUE_0: "Authorization: Basic " + Buffer.from("x-access-token:" + token).toString("base64") };
  async function api(path, options = {}) {
    const response = await fetch(`https://api.github.com/repos/${repo}${path}`, {
      ...options, signal: AbortSignal.timeout(15_000), redirect: "error",
      headers: { Authorization: `Bearer ${token}`, Accept: "application/vnd.github+json", "Content-Type": "application/json" },
    });
    if (!response.ok) throw Object.assign(new Error(`GitHub returned HTTP ${response.status}`), { httpStatus: response.status });
    return response.json();
  }
  return {
    async pin() {
      const { object } = await api("/git/ref/heads/" + base.split("/").map(encodeURIComponent).join("/"));
      if (!sha.test(object?.sha)) throw new Error("GitHub did not return a base commit");
      await git(checkout, ["fetch", "--no-tags", "--no-write-fetch-head", remote, object.sha], authenticated);
      return object.sha;
    },
    async find(head) {
      const query = new URLSearchParams({ head: repo.split("/")[0] + ":" + head, base, state: "all" });
      const pulls = await api("/pulls?" + query);
      return pulls.find((pr) => pr.head?.repo?.full_name?.toLowerCase() === repo.toLowerCase() &&
        pr.head.ref === head && pr.base?.ref === base);
    },
    async push(cwd, commit, head) {
      const ref = "refs/heads/" + head;
      const previous = await git(cwd, ["ls-remote", "--heads", remote, ref], authenticated);
      if (previous) {
        if (previous.split(/\s+/)[0] !== commit) throw new Error("The GitHub branch already has another commit");
        return;
      }
      await git(cwd, ["push", `--force-with-lease=${ref}:`, remote, `${commit}:${ref}`], authenticated);
    },
    async create(head, runId, revision) {
      return api("/pulls", { method: "POST", body: JSON.stringify({ head, base, draft: true,
        title: "Fix the failing check", body: `Yohaku run \`${runId}\` applied and tested this patch against \`${revision}\` in a clean checkout.` }) });
    },
  };
}

async function testedCommit(config, root, run, patch) {
  await git(root, ["init", "--quiet"]);
  await git(root, ["fetch", "--quiet", "--no-tags", "--update-shallow", config.checkout, run.request.repository_revision]);
  await git(root, ["checkout", "--quiet", "--detach", "FETCH_HEAD"]);
  await writeFile(join(root, ".git/yohaku.patch"), patch);
  await git(root, ["apply", "--index", "--", ".git/yohaku.patch"]);
  const tree = await git(root, ["write-tree"]);
  if (tree === await git(root, ["rev-parse", "HEAD^{tree}"])) throw new Error("The patch makes no changes");
  const work = join(root, ".git/check");
  await mkdir(work);
  await git(root, ["checkout-index", "--all", "--prefix=" + work + "/"]);
  await exec("bwrap", ["--unshare-all", "--die-with-parent", "--clearenv", "--setenv", "PATH", "/usr/bin:/bin",
    "--ro-bind", "/usr", "/usr", "--symlink", "usr/bin", "/bin", "--symlink", "usr/lib", "/lib",
    "--symlink", "usr/lib64", "/lib64", "--dev", "/dev", "--proc", "/proc", "--tmpfs", "/tmp",
    "--bind", work, "/work", "--chdir", "/work", "--", ...config.check], {
    env: gitEnv, timeout: 180_000, killSignal: "SIGKILL", maxBuffer: 1024 * 1024,
  });
  const date = new Date(run.request.deadline_unix_ms - 300_000).toISOString();
  return git(root, ["commit-tree", tree, "-p", "HEAD", "-m", "Fix the failing check"], {
    ...gitEnv, GIT_AUTHOR_NAME: "Yohaku", GIT_AUTHOR_EMAIL: "yohaku@users.noreply.github.com",
    GIT_COMMITTER_NAME: "Yohaku", GIT_COMMITTER_EMAIL: "yohaku@users.noreply.github.com",
    GIT_AUTHOR_DATE: date, GIT_COMMITTER_DATE: date,
  });
}

export function gitHubFixes(config, db, worker, now, client = gitHubClient(config)) {
  db.exec(`CREATE TABLE IF NOT EXISTS github_fixes (
    key TEXT PRIMARY KEY, session TEXT NOT NULL, target TEXT NOT NULL, revision TEXT NOT NULL,
    run_id TEXT UNIQUE, commit_id TEXT, result TEXT, retry_after INTEGER NOT NULL DEFAULT 0
  )`);
  const find = db.prepare("SELECT * FROM github_fixes WHERE key=?");
  const runRow = db.prepare("SELECT * FROM github_fixes WHERE run_id=?");
  const save = db.prepare("INSERT OR IGNORE INTO github_fixes (key, session, target, revision) VALUES (?,?,?,?)");
  const target = JSON.stringify([config.repo, config.base, config.check]);
  const chatTarget = { label: `${config.repo} (${config.base})`, scope: createHash("sha256").update(target).digest("hex") };
  const active = new Set();
  const publicationErrors = new Map();
  const finish = db.prepare("UPDATE github_fixes SET result=? WHERE key=? AND result IS NULL");

  function status(runId) {
    const row = runRow.get(runId);
    return row && (row.result || ["GitHub fix " + runId + " · pending", publicationErrors.get(runId)].filter(Boolean).join("\n"));
  }

  return {
    chatTarget,
    status,
    runFor(session, key) {
      const fix = find.get(key);
      return fix?.session === session ? fix.run_id : null;
    },
    async start(session, key, goal, deadline) {
      let fix = find.get(key);
      if (!fix) {
        let revision;
        try { revision = await client.pin(); }
        catch (error) {
          if ([401, 403, 404].includes(error.httpStatus)) {
            return "GitHub could not read the configured base branch. Check the repository, branch, and token permissions.";
          }
          throw error;
        }
        save.run(key, session, target, revision);
        fix = find.get(key);
      }
      if (fix.target !== target) return "The GitHub target for this fix changed. Restore it or start a new fix.";
      if (fix.run_id) return status(fix.run_id);
      const task = `${goal}\n\nInvestigate this Git snapshot and make the changes needed for the check to pass. ` +
        `Use any available tools and run the check from this workspace: ${JSON.stringify(config.check)}. ` +
        `To produce a patch, initialize a local Git index and stage the original snapshot before making changes. ` +
        `Write the full Git diff (including new files) to result. Leave out scratch files and result itself. ` +
        `The relay applies this patch to a clean checkout and runs the check independently before opening a draft PR.`;
      const run = await worker({ action: "chat_run", session_id: session, request_key: key, request: {
        task, input_sha256: createHash("sha256").update(task).digest("hex"), deadline_unix_ms: deadline,
        max_model_calls: 20, repository_revision: fix.revision,
      } });
      db.prepare("UPDATE github_fixes SET run_id=? WHERE key=?").run(run.id, key);
      return "I’ll look into the failing check and send the draft here if the fix passes.\n\nRun " + run.id;
    },
    stop(runId) {
      const row = runRow.get(runId);
      if (!row || row.result) return null;
      if (row.commit_id) return "GitHub publication has started. Use /result to check its outcome.";
      finish.run("GitHub fix stopped before publication.", row.key);
      return null;
    },
    tick(deliver) {
      for (const fix of db.prepare(`SELECT * FROM github_fixes WHERE run_id IS NOT NULL AND result IS NULL
          AND retry_after<=? AND target=? ORDER BY rowid LIMIT 8`).all(now(), target)) {
        if (active.has(fix.key)) continue;
        active.add(fix.key);
        void (async () => {
          const run = await worker({ action: "status", run_id: fix.run_id });
          if (!finished.has(run.phase) || find.get(fix.key).result) return;
          if (run.phase !== "succeeded") {
            const note = await worker({ action: "run_note", run_id: run.id });
            return ["GitHub fix " + run.id + " · " + run.phase.replaceAll("_", " "), note].filter(Boolean).join("\n");
          }
          if (run.request.repository_revision !== fix.revision) throw new Error("GitHub fix revision changed");
          const head = "yohaku/fix-" + run.id;
          const existing = await client.find(head);
          if (existing) {
            if (!fix.commit_id || existing.head.sha !== fix.commit_id) throw new Error("GitHub pull request has another commit");
            return { draft: existing.html_url };
          }
          const patch = Buffer.from(await worker({ action: "artifact", run_id: run.id }));
          const root = await mkdtemp(join(tmpdir(), "yohaku-fix-"));
          try {
            let commit;
            try { commit = await testedCommit(config, root, run, patch); }
            catch (error) {
              const detail = String(error.stderr || error.stdout || "").trim().slice(-900);
              return ["The patch did not pass the clean-checkout check. Candidate run " + run.id, detail].filter(Boolean).join("\n");
            }
            if (find.get(fix.key).result) return;
            if (fix.commit_id && fix.commit_id !== commit) throw new Error("GitHub publication commit changed");
            db.prepare("UPDATE github_fixes SET commit_id=? WHERE key=?").run(commit, fix.key);
            await client.push(root, commit, head);
            const pr = await client.find(head) ?? await client.create(head, run.id, fix.revision);
            if (pr.head?.sha !== commit || typeof pr.html_url !== "string") throw new Error("Could not verify the GitHub receipt");
            return { draft: pr.html_url };
          } finally {
            await rm(root, { recursive: true, force: true });
          }
        })().then(async (outcome) => {
          if (outcome && !find.get(fix.key).result) {
            const result = typeof outcome === "string" ? outcome : await worker({ action: "chat_github_draft",
              session_id: fix.session, request_key: fix.key, run_id: fix.run_id, url: outcome.draft });
            deliver(fix.key, fix.session, result);
            finish.run(result, fix.key);
            publicationErrors.delete(fix.run_id);
          }
        }).catch((error) => {
          publicationErrors.set(fix.run_id, error.httpStatus ? `GitHub returned HTTP ${error.httpStatus}. Publication will retry.` :
            "Waiting to confirm the GitHub outcome. Publication will retry.");
          db.prepare("UPDATE github_fixes SET retry_after=? WHERE key=?").run(now() + 15_000, fix.key);
        }).finally(() => active.delete(fix.key));
      }
    },
  };
}
