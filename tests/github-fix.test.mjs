import assert from "node:assert/strict";
import { DatabaseSync } from "node:sqlite";
import { setTimeout as delay } from "node:timers/promises";
import test from "node:test";
import { checkGitHubFix, gitHubFixes } from "../integrations/github-fix.mjs";

const revision = "a".repeat(40);
const commit = "b".repeat(40);
const config = { repo: "owner/project", base: "main", checkout: "/repo", token: "fixture", check: ["make", "test"] };

test("a replay keeps its pinned revision and recovers the existing draft after restart", async () => {
  const db = new DatabaseSync(":memory:");
  const run = { id: "run-1", phase: "succeeded", request: { repository_revision: revision } };
  const url = "https://github.com/owner/project/pull/1";
  const draftReply = "The fix passed the check in a clean checkout. Here’s the draft PR.\n" + url;
  let pinCalls = 0;
  let now = 0;
  const requests = [];
  const receipts = [];
  const worker = async (message) => {
    if (message.action === "chat_run") {
      requests.push(message);
      if (requests.length === 1) throw new Error("lost admission reply");
    } else if (message.action === "chat_github_draft") {
      receipts.push(message);
      if (receipts.length === 1) throw new Error("lost chat receipt acknowledgment");
      return draftReply;
    } else assert.equal(message.action, "status");
    return run;
  };
  const client = {
    async pin() { pinCalls += 1; return revision; },
    async find(head) {
      assert.equal(head, "yohaku/fix-run-1");
      return { head: { sha: commit }, html_url: url };
    },
    async create() { assert.fail("A recovered draft must not be created again"); },
  };
  let relay = gitHubFixes(config, db, worker, () => 0, client);
  await assert.rejects(relay.start("work", "update-1", "Fix the tests", 420000), /lost admission/);
  relay = gitHubFixes(config, db, worker, () => 0, client);
  assert.match(await relay.start("work", "update-1", "Fix the tests", 420000), /send the draft here/);
  assert.equal(pinCalls, 1);
  assert.deepEqual(requests[0], requests[1]);
  db.prepare("UPDATE github_fixes SET commit_id=? WHERE run_id=?").run(commit, run.id);

  const replies = [];
  relay = gitHubFixes(config, db, worker, () => now, client);
  relay.tick(() => assert.fail("The result should wait for the conversation receipt"));
  for (let i = 0; i < 30 && !receipts.length; i += 1) await delay(5);
  assert.equal(receipts.length, 1);
  now = 15_000;
  relay = gitHubFixes(config, db, worker, () => now, client);
  relay.tick((key, session, text) => replies.push([key, session, text]));
  for (let i = 0; i < 30 && !replies.length; i += 1) await delay(5);
  assert.deepEqual(replies, [["update-1", "work", draftReply]]);
  assert.deepEqual(receipts, Array(2).fill({ action: "chat_github_draft", session_id: "work",
    request_key: "update-1", run_id: run.id, url }));
  assert.equal(relay.status(run.id), replies[0][2]);
  relay.tick(() => assert.fail("A recovered result must not be delivered twice"));
  db.close();
});

test("a durable Stop cancels publication before the relay writes to GitHub", async () => {
  const db = new DatabaseSync(":memory:");
  const worker = async ({ action }) => {
    assert.equal(action, "chat_run");
    return { id: "run-2", phase: "queued" };
  };
  const client = { async pin() { return revision; } };
  const relay = gitHubFixes(config, db, worker, () => 0, client);
  await relay.start("work", "update-2", "Fix the check", 420000);
  assert.equal(relay.stop("run-2"), null);
  assert.match(relay.status("run-2"), /stopped before publication/);
  relay.tick(() => assert.fail("Stopped fixes must not publish"));
  db.close();
});

test("GitHub fixes require an explicitly paired owner and a narrow repository target", () => {
  const paired = { telegram: { chat: 1 }, chat_session: "work", github: config };
  assert.doesNotThrow(() => checkGitHubFix(paired));
  assert.throws(() => checkGitHubFix({ ...paired, github: { ...config, repo: "owner/.." } }), /Configure github/);
  assert.throws(() => checkGitHubFix({ ...paired, telegram: undefined }), /Configure github/);
});
