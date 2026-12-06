import assert from "node:assert/strict";
import { execFile, spawn } from "node:child_process";
import { createHash } from "node:crypto";
import { once } from "node:events";
import { existsSync, mkdtempSync, readFileSync, rmSync, statSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { createServer as createSocketServer } from "node:net";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { test } from "node:test";
import { setTimeout as delay } from "node:timers/promises";
import { promisify } from "node:util";
import { awayService, pairTelegram, workerClient } from "../integrations/away.mjs";
import { artifactFormat, sendTelegramChat, telegramText } from "../integrations/telegram-chat.mjs";

test("Worker client receives binary artifacts and falls back to a legacy worker", async (t) => {
  const dir = mkdtempSync(join(tmpdir(), "yohaku-artifact-rpc-"));
  const socket = join(dir, "worker.sock");
  const bytes = Buffer.alloc(6 * 1024 * 1024);
  bytes.fill(Buffer.from([255, 10, 0, 1]));
  const actions = [];
  const server = createSocketServer(connection => {
    let request = "";
    connection.on("data", chunk => {
      request += chunk;
      if (!request.endsWith("\n")) return;
      const command = JSON.parse(request);
      actions.push([command.run_id, command.action]);
      if (command.action === "artifact") return connection.end('{"status":"ok","data":[5,6,7]}\n');
      assert.equal(command.action, "artifact_raw");
      if (command.run_id === "legacy") {
        return connection.end(JSON.stringify({ status: "error", message: "unknown variant `artifact_raw`" }) + "\n");
      }
      if (command.run_id === "truncated") {
        return connection.end('{"status":"ok","data":5}\nabc');
      }
      if (command.run_id === "oversized") {
        return connection.end(JSON.stringify({ status: "ok", data: 16 * 1024 * 1024 + 1 }) + "\n");
      }
      connection.write('{"status":"ok",');
      connection.write(Buffer.concat([Buffer.from(`"data":${bytes.length}}\n`), bytes.subarray(0, 10)]));
      connection.end(bytes.subarray(10));
    });
  });
  server.listen(socket);
  await once(server, "listening");
  t.after(() => new Promise(resolve => server.close(() => { rmSync(dir, { recursive: true, force: true }); resolve(); })));
  const worker = workerClient(socket);
  assert.deepEqual(await worker({ action: "artifact", run_id: "large" }), bytes);
  assert.deepEqual(await worker({ action: "artifact", run_id: "legacy" }), [5, 6, 7]);
  await assert.rejects(worker({ action: "artifact", run_id: "truncated" }), /incomplete/);
  await assert.rejects(worker({ action: "artifact", run_id: "oversized" }), /Invalid worker artifact size/);
  assert.deepEqual(actions, [["large", "artifact_raw"], ["legacy", "artifact_raw"],
    ["legacy", "artifact"], ["truncated", "artifact_raw"], ["oversized", "artifact_raw"]]);
});

test("Telegram setup pairs a private challenge and skips the pairing message on first poll", async (t) => {
  const temporary = mkdtempSync(join(tmpdir(), "yohaku-pair-"));
  t.after(() => rmSync(temporary, { recursive: true, force: true }));
  const path = join(temporary, "away.json");
  let code;
  let polled = false;
  const requests = [];
  await pairTelegram(path, "/worker.sock", join(temporary, "away.sqlite"), "42:test-token", {
    report(text) { code ??= text.split("\n").at(-1); },
    async worker(request) { requests.push(request); return { id: "paired-session" }; },
    async call(method, body) {
      if (method === "getWebhookInfo") return { url: "" };
      if (method === "getMe") return { username: "fixture_bot" };
      assert.equal(method, "getUpdates");
      assert.equal(body.offset, 0);
      assert.equal(polled, false);
      polled = true;
      return [
        { update_id: 10, message: { text: code, chat: { id: 44, type: "group" }, from: { id: 44 } } },
        { update_id: 11, message: { text: "/pair wrong", chat: { id: 77, type: "private" }, from: { id: 77 } } },
        { update_id: 12, message: { text: code, chat: { id: 42, type: "private" }, from: { id: 42 } } },
      ];
    },
  });
  assert.deepEqual(requests, [{ action: "chat_open", create: true }]);
  assert.equal(statSync(path).mode & 0o777, 0o600);
  const config = JSON.parse(readFileSync(path, "utf8"));
  assert.equal(config.chat_session, "paired-session");
  assert.equal(config.telegram.owner, 42);
  assert.equal(config.telegram.run_from_chat, true);
  const db = new DatabaseSync(":memory:");
  t.after(() => db.close());
  const service = awayService(config, db, async () => assert.fail("Unexpected worker request"), {
    async telegramUpdates(offset) { assert.equal(offset, 13); return []; },
  });
  await service.pollTelegram();
});

test("phone controls bind to one owner and run, survive restart, and preserve read-only link previews", async (t) => {
  const temporary = mkdtempSync(join(tmpdir(), "yohaku-away-"));
  t.after(() => rmSync(temporary, { recursive: true, force: true }));
  const database = join(temporary, "away.sqlite");
  const config = { public_url: "https://control.example.test", owner: "operator",
    telegram: { owner: 42, chat: 42, webhook_secret: "t".repeat(32) }, imessage: {}, proxy_secret: "p".repeat(32) };
  const fromProxy = { "X-Yohaku-Proxy-Secret": config.proxy_secret,
    "X-Yohaku-Authenticated-Owner": config.owner, Origin: config.public_url };
  const issued = 1000;
  let now = issued;
  let run = { id: "fixture-run", phase: "running" };
  const workerCalls = [];
  const delivery = [];
  const worker = async (command) => {
    workerCalls.push(command);
    assert(command.action === "pending_reviews" || command.run_id === "fixture-run");
    if (command.action === "pending_reviews") return [{ id: run.id, expires: issued + 5000 }];
    if (command.action === "stop") run = { ...run, phase: "stop_requested" };
    return run;
  };
  const send = (channel) => async (grant, link) => delivery.push({ channel, grant, link });
  const transports = { telegram: send("telegram"), imessage: send("imessage") };

  async function launch() {
    const db = new DatabaseSync(database);
    const service = awayService(config, db, worker, transports, () => now);
    service.server.listen(0, "127.0.0.1");
    await once(service.server, "listening");
    return { ...service, base: "http://127.0.0.1:" + service.server.address().port,
      close: () => new Promise((resolve) => service.server.close(() => { db.close(); resolve(); })) };
  }
  let service = await launch();
  t.after(async () => { await service.close(); });
  await service.publish();
  await service.publish();
  assert.deepEqual(delivery.map(({ channel }) => channel).sort(), ["imessage", "telegram"]);
  const { grant, link } = delivery[0];
  const route = new URL(link).pathname;
  const beforePreview = workerCalls.length;
  assert.match(await (await fetch(service.base + route)).text(), /Sign in/);
  assert.equal(workerCalls.length, beforePreview);
  const ownerPage = await fetch(service.base + route, { headers: fromProxy });
  assert.equal(ownerPage.headers.get("referrer-policy"), "strict-origin");
  assert.match(await ownerPage.text(), /Continue/);
  assert.equal((await fetch(service.base + route + "/stop", {
    method: "POST", headers: { ...fromProxy, "X-Yohaku-Authenticated-Owner": "different-owner" },
  })).status, 403);

  const callback = (action, owner = 42) => fetch(service.base + "/telegram", {
    method: "POST", headers: { "X-Telegram-Bot-Api-Secret-Token": config.telegram.webhook_secret },
    body: JSON.stringify({ callback_query: { id: "fixture-callback", from: { id: owner },
      message: { chat: { id: 42, type: "private" } }, data: action + "." + grant.token } }),
  });
  const beforeQueuedMessage = workerCalls.length;
  const queuedMessage = await fetch(service.base + "/telegram", {
    method: "POST", headers: { "X-Telegram-Bot-Api-Secret-Token": config.telegram.webhook_secret },
    body: JSON.stringify({ message: { text: "/start" } }),
  });
  assert.equal(queuedMessage.status, 200);
  assert.equal(workerCalls.length, beforeQueuedMessage);
  assert.equal((await callback("stop", 43)).status, 403);
  assert.match((await (await callback("continue")).json()).text, /running/);
  assert.equal(workerCalls.filter(({ action }) => action === "continue").length, 1);

  await service.close();
  const legacy = new DatabaseSync(database);
  legacy.exec("ALTER TABLE actions DROP COLUMN confirmed_channel");
  legacy.close();
  service = await launch();
  await service.publish();
  assert.equal(delivery.length, 2);
  assert.match((await (await callback("continue")).json()).text, /running/);
  assert.equal(workerCalls.filter(({ action }) => action === "continue").length, 1);
  assert.equal((await fetch(service.base + route + "/stop", { method: "POST", headers: fromProxy })).status, 200);
  assert.match((await (await callback("stop")).json()).text, /Stop requested/);
  assert.equal(workerCalls.filter(({ action }) => action === "stop").length, 1);
  const observer = new DatabaseSync(database, { readOnly: true });
  try {
    const read = observer.prepare("SELECT confirmed_channel FROM actions WHERE token=? AND action=?");
    assert.equal(read.get(grant.token, "continue").confirmed_channel, null);
    assert.equal(read.get(grant.token, "stop").confirmed_channel, "imessage");
  } finally {
    observer.close();
  }
  now = issued + 5001;
  assert.equal((await fetch(service.base + route + "/stop", { method: "POST", headers: fromProxy })).status, 410);
  assert.equal(workerCalls.filter(({ action }) => action === "stop").length, 1);
});

const fixtureBinary = process.env.YOHAKU_TEST_BINARY;
const fixtureCgroup = process.env.YOHAKU_TEST_CGROUP;

test("private Telegram and paired iMessage share chat turns and deduplicate retries", async (t) => {
  const db = new DatabaseSync(":memory:");
  const config = {
    public_url: "https://control.example.test", chat_session: "work",
    telegram: { owner: 42, chat: 42, webhook_secret: "t".repeat(32) },
    imessage: { inbox_after: 4 },
  };
  const calls = [];
  const replies = [];
  const turn = new Map();
  const inbox = [];
  let missAcknowledgement = true;
  let retryDelivery = true;
  const worker = async (command) => {
    calls.push(command);
    if (command.action === "pending_reviews") return [];
    if (command.action === "chat_say") {
      assert.equal(command.session_id, "work");
      turn.set(command.turn_id, command.prompt);
      return { reply: null };
    }
    if (command.action === "chat_reply") {
      assert.equal(command.session_id, "work");
      return { reply: "Reply to " + turn.get(command.turn_id) };
    }
    if (command.action === "chat_run") {
      assert.equal(command.session_id, "work");
      assert.equal(command.request.input_sha256, createHash("sha256").update("Check this").digest("hex"));
      if (missAcknowledgement) {
        missAcknowledgement = false;
        throw new Error("Lost run acknowledgement");
      }
      return { id: "run-1", phase: "running" };
    }
    if (command.action === "chat_open") return { id: "work", run_id: "run-1" };
    assert.equal(command.run_id, "run-1");
    if (command.action === "status") return { id: "run-1", phase: "running", request: { browser_grant: "private-grant" } };
    if (command.action === "meter") return { model_calls_used: 3, model_calls_limit: 20, deadline_unix_ms: 500_000 };
    if (command.action === "stop") return { id: "run-1", phase: "stop_requested" };
    assert.fail("Unexpected worker call");
  };
  const service = awayService(config, db, worker, {
    async imessageInbox(after) {
      const messages = inbox.filter(({ sequence }) => sequence > after);
      return { messages, next: messages.at(-1)?.sequence ?? after };
    },
    async chatReply(channel, key, reply) {
      replies.push({ channel, key, reply });
      if (channel === "imessage" && retryDelivery) {
        retryDelivery = false;
        throw new Error("Lost delivery acknowledgement");
      }
    },
  });
  service.server.listen(0, "127.0.0.1");
  await once(service.server, "listening");
  t.after(async () => {
    await new Promise((resolve) => service.server.close(resolve));
    db.close();
  });
  const url = "http://127.0.0.1:" + service.server.address().port + "/telegram";
  const submit = (text, id = 1, owner = 42) => fetch(url, {
    method: "POST", headers: { "X-Telegram-Bot-Api-Secret-Token": config.telegram.webhook_secret },
    body: JSON.stringify({ message: { message_id: id, from: { id: owner }, chat: { id: 42, type: "private" }, text } }),
  });
  assert.equal((await submit("unauthorized", 1, 99)).status, 403);
  assert.equal((await submit("first")).status, 200);
  assert.equal((await submit("first")).status, 200);
  await service.publish();
  await service.publish();
  assert.deepEqual(replies.map(({ channel, reply }) => [channel, reply]), [["telegram", "Reply to first"]]);

  inbox.push({ sequence: 4, id: "old", text: "old message" }, { sequence: 5, id: "new", text: "follow-up" });
  await service.publish();
  await service.publish();
  await service.publish();
  assert.deepEqual([...turn.values()], ["first", "follow-up"]);
  assert.deepEqual(replies.slice(1).map(({ channel, reply }) => [channel, reply]),
    [["imessage", "Reply to follow-up"], ["imessage", "Reply to follow-up"]]);
  assert.equal(replies[1].key, replies[2].key);

  for (const [id, text] of [[2, "/run Check this"], [3, "/context"], [4, "/status"], [5, "/stop"]]) {
    assert.equal((await submit(text, id)).status, 200);
  }
  await service.publish();
  assert(!calls.some(({ action }) => action === "chat_open"));
  await service.publish();
  const runCalls = calls.filter(({ action }) => action === "chat_run");
  assert.equal(runCalls.length, 2);
  assert.deepEqual(runCalls[0], runCalls[1]);
  assert(replies.some(({ reply }) => reply.includes("Approved browser tab") && !reply.includes("private-grant")));
  assert(replies.some(({ reply }) => reply.includes("Model calls 3/20")));
  assert(replies.some(({ reply }) => reply.includes("stop requested")));
});

test("Telegram posts one verified result after a relay restart and accepts follow-ups", async (t) => {
  const root = mkdtempSync(join(tmpdir(), "yh-telegram-chat-"));
  const config = { public_url: "https://controls.example.test", chat_session: "work",
    telegram: { owner: 42, chat: 42, webhook_secret: "t".repeat(32) } };
  let phase = "running";
  let admissions = 0;
  let artifactReads = 0;
  const replies = [];
  const files = [];
  const worker = async (command) => {
    switch (command.action) {
      case "pending_reviews": return [];
      case "chat_run":
        assert.equal(command.session_id, "work");
        assert.equal(command.request.task, "Write a fixture result");
        return { id: "run-" + ++admissions, phase };
      case "chat_open": return { id: "work", run_id: "run-" + admissions };
      case "status": return { id: command.run_id, phase };
      case "run_note": return "Needs input: Attach the fixture file.";
      case "artifact":
        assert.equal(phase, "succeeded");
        artifactReads += 1;
        return [...Buffer.from("a".repeat(3699) + "😀tail")];
      case "chat_say":
        assert.equal(command.session_id, "work");
        assert.equal(command.prompt, "What did the job produce?");
        assert.equal(command.execution, undefined);
        return { reply: "A fixture result." };
      default: assert.fail(`Unexpected worker action ${command.action}`);
    }
  };

  async function launch() {
    const db = new DatabaseSync(join(root, "away.sqlite"));
    const service = awayService(config, db, worker, {
      async chatReply(channel, key, reply, file) {
        assert.equal(channel, "telegram");
        replies.push(reply);
        files.push(file);
      },
    });
    service.server.listen(0, "127.0.0.1");
    await once(service.server, "listening");
    const url = "http://127.0.0.1:" + service.server.address().port + "/telegram";
    return { publish: service.publish,
      close: () => new Promise((resolve) => service.server.close(() => { db.close(); resolve(); })),
      submit: (message_id, text, chat = 42) => fetch(url, {
        method: "POST", headers: { "X-Telegram-Bot-Api-Secret-Token": config.telegram.webhook_secret },
        body: JSON.stringify({ message: { message_id, from: { id: 42 }, chat: { id: chat, type: "private" }, text } }),
      }),
    };
  }

  let service = await launch();
  t.after(async () => {
    await service.close();
    rmSync(root, { recursive: true, force: true });
  });
  const task = "/run Write a fixture result";
  assert.equal((await service.submit(1, task, 43)).status, 403);
  assert.equal((await service.submit(1, "/start")).status, 200);
  assert.equal((await service.submit(2, task)).status, 200);
  await service.publish();
  assert.match(replies[0], /Send \/run TASK/);
  assert.equal(replies[1], "Run run-1 · running");
  assert.equal(artifactReads, 0);

  await service.close();
  service = await launch();
  phase = "succeeded";
  assert.equal((await service.submit(2, task)).status, 200);
  await service.publish();
  await service.publish();
  assert.equal(admissions, 1);
  assert.equal(artifactReads, 1);
  assert.equal(replies.length, 3);
  assert.equal(replies[2], "Here’s the finished file.");
  assert.equal(files[2].filename, "result.txt");
  assert.equal(files[2].bytes.toString(), "a".repeat(3699) + "😀tail");

  assert.equal((await service.submit(3, "What did the job produce?")).status, 200);
  assert.equal((await service.submit(4, "/result")).status, 200);
  await service.publish();
  assert.deepEqual(replies.slice(3), ["A fixture result.", "Here’s the original file."]);
  assert.equal(files[4].original, true);

  phase = "failed";
  assert.equal((await service.submit(5, task)).status, 200);
  await service.publish();
  assert.equal(replies.at(-1), "Attach the fixture file.");
  assert.equal((await service.submit(6, "/result")).status, 200);
  await service.publish();
  assert.match(replies.at(-1), /^Run run-2 · failed\nNeeds input: Attach the fixture file\.$/);
  assert.equal(artifactReads, 2);
});

test("A paired Telegram request can start a job in chat and deliver it after a relay restart", async () => {
  const root = mkdtempSync(join(tmpdir(), "yh-telegram-agent-"));
  const config = { public_url: "https://controls.example.test", chat_session: "work", run_network: true,
    run_max_model_calls: 44,
    telegram: { owner: 42, chat: 42, webhook_secret: "t".repeat(32), run_from_chat: true } };
  const prompt = "Could you check bareandfair.ca and make a five-slide ad for the saffron oil?";
  const notify = "Please let me know when you’re ready.";
  const replies = [];
  const replyTargets = [];
  let phase = "running";
  const worker = async (command) => {
    switch (command.action) {
      case "pending_reviews": return [];
      case "chat_say":
        if (command.prompt === notify) {
          assert.deepEqual(command.telegram_delivery, { run_id: "natural-1",
            state: phase === "succeeded" ? "sent" : "pending" });
          return { reply: phase === "succeeded" ? "I’ve already sent it here." : "I’ll send it here when it’s ready." };
        }
        assert.equal(command.prompt, prompt);
        assert.deepEqual(command.telegram_delivery, { state: "automatic" });
        assert.equal(command.execution.task, prompt);
        assert.equal(command.execution.network, true);
        assert.equal(command.execution.max_model_calls, 44);
        return {};
      case "chat_reply": return { reply: "I started run natural-1.", run_id: "natural-1" };
      case "chat_open": return { run_id: "natural-1" };
      case "status": return { id: command.run_id, phase };
      case "artifact": return [...Buffer.from("The carousel is ready.")];
      default: assert.fail(`Unexpected worker action ${command.action}`);
    }
  };

  async function launch() {
    const db = new DatabaseSync(join(root, "away.sqlite"));
    const service = awayService(config, db, worker, {
      async chatReply(channel, key, reply, file, replyTo) {
        assert.equal(channel, "telegram");
        replies.push(reply);
        replyTargets.push(replyTo);
      },
    });
    service.server.listen(0, "127.0.0.1");
    await once(service.server, "listening");
    const url = "http://127.0.0.1:" + service.server.address().port + "/telegram";
    return {
      publish: service.publish,
      recordOtherDelivery: () => db.prepare(`INSERT INTO chat_inbox
        (key,channel,session,text,deadline,run_id,state) VALUES ('other','telegram','work','',0,'other-run','sent')`).run(),
      send: (text = prompt, id = 1) => fetch(url, { method: "POST",
        headers: { "X-Telegram-Bot-Api-Secret-Token": config.telegram.webhook_secret },
        body: JSON.stringify({ message: { message_id: id, from: { id: 42 },
          chat: { id: 42, type: "private" }, text } }),
      }),
      close: () => new Promise((resolve) => service.server.close(() => { db.close(); resolve(); })),
    };
  }

  let service = await launch();
  try {
    assert.equal((await service.send()).status, 200);
    await service.publish();
    assert.deepEqual(replies, []);
    await service.close();
    service = await launch();
    await service.publish();
    assert.deepEqual(replies, ["I’ll get started and send the result here."]);
    assert.equal((await service.send(notify, 2)).status, 200);
    await service.publish();
    assert.equal(replies.at(-1), "I’ll send it here when it’s ready.");
    phase = "succeeded";
    await service.publish();
    await service.publish();
    assert.deepEqual(replies, ["I’ll get started and send the result here.", "I’ll send it here when it’s ready.",
      "The carousel is ready."]);
    assert.equal(replyTargets.at(-1), 1);
    service.recordOtherDelivery();
    assert.equal((await service.send(notify, 3)).status, 200);
    await service.publish();
    assert.equal(replies.at(-1), "I’ve already sent it here.");
    assert.equal((await service.send("/result", 4)).status, 200);
    await service.publish();
    assert.equal(replies.at(-1), "Run natural-1 · verified\n\nThe carousel is ready.");
  } finally {
    await service.close();
    rmSync(root, { recursive: true, force: true });
  }
});

test("Telegram keeps overlapping requests and quoted status replies attached to the right job", async (t) => {
  const db = new DatabaseSync(":memory:");
  t.after(() => db.close());
  const config = { chat_session: "work",
    telegram: { owner: 42, chat: 42, polling: true, run_from_chat: true } };
  const updates = [];
  const replies = [];
  const phases = new Map();
  const invitation = Buffer.from("GIF89a original artwork");
  const digest = (id) => createHash("sha256").update("telegram:" + id).digest("hex");
  let latest;
  let expectedScope;
  const worker = async (message) => {
    const { action, turn_id, prompt, run_id } = message;
    switch (action) {
      case "pending_reviews": return [];
      case "chat_say":
        if (prompt === "Working on this?") {
          assert.deepEqual(message.telegram_delivery, expectedScope);
          return { reply: expectedScope.run_id
            ? expectedScope.run_id + " · " + expectedScope.state : "That request never started." };
        }
        if (prompt === "Make an invitation") return {};
        assert.equal(prompt, "Make the matcha carousel");
        assert.equal(turn_id, digest(10));
        phases.set("carousel", "running");
        latest = "carousel";
        return { run_id: "carousel" };
      case "chat_run":
        assert.equal(message.allow_parallel, true);
        assert.equal(message.request.task, "Remake the party invitation as a short animation");
        assert.equal(phases.get("carousel"), "running");
        phases.set("invitation", "running");
        latest = "invitation";
        return { id: latest, phase: "running" };
      case "chat_reply":
        assert.equal(turn_id, digest(14));
        return { error: "This chat already has an active run" };
      case "chat_open": return { run_id: latest };
      case "status": return { id: run_id, phase: phases.get(run_id) };
      case "artifact": return run_id === "invitation" ? invitation : Buffer.from("Finished " + run_id);
      default: assert.fail(`Unexpected worker action ${action}`);
    }
  };
  const service = awayService(config, db, worker, {
    async telegramUpdates() { return updates.splice(0); },
    async chatReply(channel, key, reply, file, replyTo) {
      const message_id = 1000 + replies.length;
      replies.push({ message_id, reply, replyTo, file });
      return { message_id };
    },
  });
  async function send(id, text, replyTo) {
    updates.push({ update_id: id, message: { message_id: id, text,
      from: { id: 42 }, chat: { id: 42, type: "private" },
      ...(replyTo ? { reply_to_message: { message_id: replyTo } } : {}) } });
    await service.pollTelegram();
    await service.publish();
    return replies.at(-1).reply;
  }
  assert.match(await send(10, "Make the matcha carousel"), /send the result/);
  assert.match(await send(11, "/run Remake the party invitation as a short animation"), /invitation · running/);
  expectedScope = { quoted_turn: digest(10), run_id: "carousel", state: "pending" };
  assert.equal(await send(12, "Working on this?", 10), "carousel · pending");
  expectedScope = { quoted_turn: digest(11), run_id: "invitation", state: "pending" };
  assert.equal(await send(13, "Working on this?", 11), "invitation · pending");
  await send(14, "Make an invitation");
  phases.set("carousel", "succeeded");
  await service.publish();
  assert.equal(replies.at(-1).replyTo, 10);
  const carouselReply = replies.at(-1).message_id;
  expectedScope = { quoted_turn: digest(14), state: "automatic" };
  assert.equal(await send(15, "Working on this?", 14), "That request never started.");
  assert.equal(await send(16, "/result", 14), "There’s no job attached to the message you replied to.");
  expectedScope = { quoted_turn: digest(10), run_id: "carousel", state: "sent" };
  assert.equal(await send(17, "Working on this?", carouselReply), "carousel · sent");
  assert.match(await send(18, "/result", 10), /Finished carousel/);
  phases.set("invitation", "succeeded");
  await service.publish();
  const animation = replies.at(-1);
  await service.publish();
  assert.equal(replies.at(-1), animation);
  assert.equal(animation.replyTo, 11);
  assert.equal(animation.file.original, undefined);
  assert.equal(await send(19, "/result", animation.message_id), "Here’s the original file.");
  assert.deepEqual(replies.at(-1).file, { filename: "result.gif", bytes: invitation, original: true });
});

test("Telegram retries a deferred result after restart and fences an unconfirmed send", async (t) => {
  const root = mkdtempSync(join(tmpdir(), "yh-telegram-retry-"));
  const path = join(root, "away.sqlite");
  let db = new DatabaseSync(path);
  t.after(() => {
    db.close();
    rmSync(root, { recursive: true, force: true });
  });
  const config = { chat_session: "work", telegram: { owner: 42, chat: 42, polling: true, run_from_chat: true } };
  const updates = [];
  const delivered = [];
  let now = 1000;
  let attempts = 0;
  let unconfirmedAttempts = 0;
  t.mock.method(globalThis, "fetch", async (url, { body }) => {
    const { text } = JSON.parse(body);
    if (text === "Here’s your finished brief.") {
      attempts += 1;
      if (attempts === 1) return Response.json({ ok: false, parameters: { retry_after: 2 } }, { status: 429 });
      if (attempts === 2) throw new TypeError("fetch failed", { cause: { code: "EAI_AGAIN" } });
    }
    if (text === "A later reply.") {
      unconfirmedAttempts += 1;
      throw new DOMException("Timed out", "TimeoutError");
    }
    delivered.push(text);
    return Response.json({ ok: true, result: { message_id: delivered.length } });
  });
  const launch = () => awayService(config, db, async ({ action, prompt }) => {
    switch (action) {
      case "pending_reviews": return [];
      case "chat_say": return prompt === "Make a brief" ? { run_id: "brief" } : { reply: "A later reply." };
      case "chat_open": return { run_id: "brief" };
      case "status": return { id: "brief", phase: "succeeded" };
      case "artifact": return Buffer.from("Here’s your finished brief.");
      default: assert.fail(`Unexpected worker call ${action}`);
    }
  }, {
    async telegramUpdates() { return updates.splice(0); },
    chatReply: (_, __, text, file) =>
      sendTelegramChat((method) => "https://telegram.example.test/" + method, 42, text, file),
  }, () => now);
  function enqueue(id, text) {
    updates.push({ update_id: id, message: { message_id: id, text,
      from: { id: 42 }, chat: { id: 42, type: "private" } } });
  }
  let service = launch();
  enqueue(1, "Make a brief");
  await service.pollTelegram();
  await service.publish();
  assert.equal(attempts, 1);
  db.close();
  db = new DatabaseSync(path);
  service = launch();
  enqueue(2, "Hello again");
  await service.pollTelegram();
  await service.publish();
  assert.equal(attempts, 1);
  now += 2000;
  await service.publish();
  assert.equal(attempts, 2);
  now += 5000;
  await service.publish();
  await service.publish();
  assert.equal(attempts, 3);
  assert.equal(unconfirmedAttempts, 1);
  assert.deepEqual(delivered, ["I’ll get started and send the result here.", "Here’s your finished brief."]);
  assert.equal(db.prepare("SELECT count(*) AS n FROM chat_inbox WHERE state='uncertain'").get().n, 1);
});

test("Telegram explains when an explicit job needs worker setup", async (t) => {
  const db = new DatabaseSync(":memory:");
  t.after(() => db.close());
  const replies = [];
  const config = { chat_session: "work", telegram: { owner: 42, chat: 42, polling: true } };
  const service = awayService(config, db, async (command) => {
    if (command.action === "pending_reviews") return [];
    assert.equal(command.action, "chat_run");
    throw Object.assign(new Error("Supply an artifact digest or configure a verifier"), { status: 409 });
  }, {
    async telegramUpdates() {
      return [{ update_id: 1, message: { message_id: 1, from: { id: 42 },
        chat: { id: 42, type: "private" }, text: "/run Make a carousel" } }];
    },
    async chatReply(_, __, reply) { replies.push(reply); },
  });
  await service.pollTelegram();
  await service.publish();
  assert.deepEqual(replies, ["This bot’s worker needs a result check before it can run that job. Once it’s set up, send me the request again."]);
});

test("The paired Telegram chat routes a saved GitHub proposal through the same fix once", async (t) => {
  const db = new DatabaseSync(":memory:");
  const config = { public_url: "https://controls.example.test", chat_session: "work",
    telegram: { owner: 42, chat: 42, webhook_secret: "t".repeat(32), run_from_chat: true },
    github: { repo: "owner/project", base: "main", checkout: "/fixture", token: "fixture", check: ["make", "test"] } };
  const target = JSON.stringify([config.github.repo, config.github.base, config.github.check]);
  const hash = (text) => createHash("sha256").update(text).digest("hex");
  const revision = "a".repeat(40);
  const prompt = "Can you get the failing check passing and open a draft PR?";
  const replies = [];
  const admissions = [];
  const service = awayService(config, db, async (command) => {
    switch (command.action) {
      case "pending_reviews": return [];
      case "chat_say":
        assert.equal(command.prompt, prompt);
        assert.deepEqual(command.github, { label: "owner/project (main)", scope: hash(target) });
        return {};
      case "chat_reply":
        return { github_fix: { task: prompt,
          scope: command.turn_id === hash("telegram:1") ? hash(target) : "b".repeat(64) } };
      case "chat_run":
        admissions.push(command);
        return { id: "fix-1", phase: "queued" };
      case "status": return { id: "fix-1", phase: "running" };
      default: assert.fail(`Unexpected worker action ${command.action}`);
    }
  }, { async chatReply(channel, key, reply) { replies.push(reply); } });
  // Resume immediately after the relay has pinned the base, before worker admission.
  db.prepare("INSERT INTO github_fixes (key,session,target,revision) VALUES (?,?,?,?)")
    .run(hash("telegram:1"), "work", target, revision);
  service.server.listen(0, "127.0.0.1");
  await once(service.server, "listening");
  t.after(() => new Promise((resolve) => service.server.close(() => { db.close(); resolve(); })));
  const submit = (message_id) => fetch(`http://127.0.0.1:${service.server.address().port}/telegram`, {
    method: "POST", headers: { "X-Telegram-Bot-Api-Secret-Token": config.telegram.webhook_secret },
    body: JSON.stringify({ message: { message_id, from: { id: 42 }, chat: { id: 42, type: "private" }, text: prompt } }),
  });
  for (const id of [1, 1, 2]) {
    assert.equal((await submit(id)).status, 200);
    await service.publish();
    await service.publish();
  }
  assert.equal(admissions.length, 1);
  assert.equal(admissions[0].request.repository_revision, revision);
  assert.ok(admissions[0].request.task.startsWith(prompt));
  assert.match(replies[0], /send the draft here/);
  assert.match(replies[1], /GitHub target changed/);
  assert.equal(replies.length, 2);
});

test("Telegram renders readable chat and uses native media methods", async (t) => {
  const formatted = telegramText("🙂 **Verified**\n## Details\n- _Sample_\n- `x = 4`\n\n```json\n{\"sampleTotal\":4}\n```");
  assert.equal(formatted.text, "🙂 Verified\nDetails\n• Sample\n• x = 4\n\nSample Total: 4");
  assert.deepEqual(formatted.entities.map(({ type, offset, length }) =>
    [type, formatted.text.slice(offset, offset + length)]),
  [["bold", "Verified"], ["bold", "Details"], ["italic", "Sample"], ["code", "x = 4"]]);
  const table = telegramText("| Item | Count |\n| --- | --- |\n| Juniper | 7 |\n| Sage | 4 |");
  assert.equal(table.text, "Juniper\nCount: 7\nSage\nCount: 4");
  assert.equal(telegramText("***Ready***\n- [x] Checked").text, "Ready\n• ☑ Checked");
  const requests = [];
  t.mock.method(globalThis, "fetch", async (url, options) => {
    requests.push({ method: new URL(url).pathname, body: options.body });
    return new Response(JSON.stringify({ ok: true, result: { message_id: requests.length } }));
  });
  const endpoint = (method) => "https://api.example.test/" + method;
  await sendTelegramChat(endpoint, 42, "**Hello**");
  assert.deepEqual(JSON.parse(requests[0].body).entities, [{ type: "bold", offset: 0, length: 5 }]);
  const fixtures = [
    [Buffer.from([255, 216, 255, 0]), "sendPhoto", "photo", "result.jpg"],
    [Buffer.from("\0\0\0\0ftypisom"), "sendVideo", "video", "result.mp4"],
    [Buffer.from("%PDF-1.7"), "sendDocument", "document", "result.pdf"],
    [Buffer.from("Name,Count\nMint,4\n"), "sendDocument", "document", "result.csv"],
    [Buffer.from('{"name":"mint"}'), "sendDocument", "document", "result.json"],
    [Buffer.from("ID3fixture"), "sendAudio", "audio", "result.mp3"],
    [Buffer.from("OggS\0\0OpusHeadfixture"), "sendVoice", "voice", "result.ogg"],
  ];
  for (const [bytes, method, field, filename] of fixtures) {
    await sendTelegramChat(endpoint, 42, "**Verified result**", artifactFormat(bytes).file,
      field === "voice" ? 17 : undefined);
    const request = requests.at(-1);
    assert.equal(request.method, "/" + method);
    assert.equal(request.body.get(field).name, filename);
    assert.deepEqual(Buffer.from(await request.body.get(field).arrayBuffer()), bytes);
    assert.equal(request.body.get("caption"), ["photo", "video"].includes(field)
      ? "Verified result\n\nReply with /result for the original file." : "Verified result");
    if (field === "voice") assert.deepEqual(JSON.parse(request.body.get("reply_parameters")),
      { message_id: 17, allow_sending_without_reply: true });
  }
  const gif = Buffer.from("GIF89a original artwork");
  await sendTelegramChat(endpoint, 42, "Original", { ...artifactFormat(gif).file, original: true });
  assert.equal(requests.at(-1).method, "/sendDocument");
  assert.equal(requests.at(-1).body.get("disable_content_type_detection"), "true");
  assert.deepEqual(Buffer.from(await requests.at(-1).body.get("document").arrayBuffer()), gif);
});

test("Telegram sends marked slides as one album and preserves ordinary PDFs", {
  skip: !["bwrap", "pdfinfo", "pdftoppm"].every((tool) => existsSync("/usr/bin/" + tool)),
}, async (t) => {
  function pdf(subject) {
    const objects = ["<< /Type /Catalog /Pages 2 0 R >>",
      "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>",
      "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 120] /Contents 5 0 R >>",
      "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 120] /Contents 6 0 R >>",
      ...["1 0 0 rg 0 0 100 120 re f\n", "0 0 1 rg 0 0 100 120 re f\n"].map((content) =>
        `<< /Length ${content.length} >>\nstream\n${content}endstream`),
      `<< /Subject (${subject}) >>`];
    let output = "%PDF-1.4\n";
    const offsets = objects.map((value, i) => {
      const start = output.length;
      output += `${i + 1} 0 obj\n${value}\nendobj\n`;
      return `${String(start).padStart(10, "0")} 00000 n \n`;
    });
    return Buffer.from(output + `xref\n0 8\n0000000000 65535 f \n${offsets.join("")}trailer\n` +
      `<< /Size 8 /Root 1 0 R /Info 7 0 R >>\nstartxref\n${output.length}\n%%EOF\n`);
  }
  const calls = [];
  let albumResponse = () => new Response(JSON.stringify({ ok: true, result: [{ message_id: 1 }, { message_id: 2 }] }));
  t.mock.method(globalThis, "fetch", async (url, options) => {
    const method = new URL(url).pathname;
    calls.push({ method, body: options.body });
    return method === "/sendMediaGroup" ? albumResponse()
      : new Response(JSON.stringify({ ok: true, result: { message_id: 3 } }));
  });
  const endpoint = (method) => "https://api.example.test/" + method;
  const carousel = artifactFormat(pdf("Yohaku image carousel")).file;
  await sendTelegramChat(endpoint, 42, "**Your slides**", carousel, 17);
  assert.deepEqual(calls.map(({ method }) => method), ["/sendMediaGroup"]);
  const form = calls[0].body;
  assert.deepEqual(JSON.parse(form.get("media")), [{ type: "photo", media: "attach://slide1",
    caption: "Your slides\n\nReply with /result for the original PDF.",
    caption_entities: [{ type: "bold", offset: 0, length: 11 }] }, { type: "photo", media: "attach://slide2" }]);
  assert.deepEqual(JSON.parse(form.get("reply_parameters")), { message_id: 17, allow_sending_without_reply: true });
  const [first, second] = await Promise.all(["slide1", "slide2"].map(async (field) =>
    Buffer.from(await form.get(field).arrayBuffer())));
  for (const slide of [first, second]) {
    assert.equal(slide.subarray(1, 4).toString(), "PNG");
    assert.equal(slide.readUInt32BE(16), 1500);
    assert.equal(slide.readUInt32BE(20), 1800);
  }
  assert.notDeepEqual(first, second);

  await sendTelegramChat(endpoint, 42, "Original slides", { ...carousel, original: true }, 17);
  assert.equal(calls.at(-1).method, "/sendDocument");
  assert.deepEqual(Buffer.from(await calls.at(-1).body.get("document").arrayBuffer()), carousel.bytes);

  await sendTelegramChat(endpoint, 42, "Document", artifactFormat(pdf("Ordinary PDF")).file);
  assert.equal(calls.at(-1).method, "/sendDocument");
  albumResponse = () => new Response("rejected", { status: 400 });
  await sendTelegramChat(endpoint, 42, "Your slides", carousel);
  assert.deepEqual(calls.slice(-2).map(({ method }) => method), ["/sendMediaGroup", "/sendDocument"]);
  albumResponse = () => { throw new Error("connection lost"); };
  await assert.rejects(sendTelegramChat(endpoint, 42, "Your slides", carousel), /connection lost/);
  assert.deepEqual(calls.slice(-2).map(({ method }) => method), ["/sendDocument", "/sendMediaGroup"]);
});

test("Telegram forwards attachment text as chat context and deduplicates delivery", async (t) => {
  const db = new DatabaseSync(":memory:");
  t.after(() => db.close());
  const turns = [];
  const replies = [];
  const message = { update_id: 12, message: { message_id: 12, from: { id: 42 },
    chat: { id: 42, type: "private" }, caption: "How many?",
    document: { file_id: "example", file_name: "summary.csv", mime_type: "text/csv" } } };
  const service = awayService({ chat_session: "work", telegram: { polling: true, owner: 42, chat: 42 } },
    db, async (command) => {
      if (command.action === "pending_reviews") return [];
      assert.equal(command.action, "chat_say");
      turns.push(command);
      return { reply: "There were **seven**." };
    }, {
      async telegramUpdates() { return [message]; },
      async telegramDownload(file) {
        assert.equal(file.id, "example");
        return Buffer.from("name,count\nJuniper,7\n");
      },
      async chatReply(channel, key, reply) { replies.push([channel, reply]); },
    });
  await service.pollTelegram();
  await service.pollTelegram();
  await service.publish();
  assert.equal(turns.length, 1);
  assert.match(turns[0].prompt, /^How many\?[\s\S]+summary\.csv[\s\S]+Juniper,7$/);
  assert.deepEqual(replies, [["telegram", "There were **seven**."]]);
});

test("Telegram replies to voice notes with voice and preserves the context for follow-ups", async (t) => {
  const db = new DatabaseSync(":memory:");
  t.after(() => db.close());
  const turns = new Map();
  const replies = [];
  const updates = [];
  let downloads = 0;
  let transcriptions = 0;
  let lostAcknowledgement = true;
  const heard = "Please remember that the launch is Thursday at nine fifteen.";
  const followUp = "Which day and what time?";
  const spoken = [];
  const audio = Buffer.from("OggS\0\0OpusHeadreply");
  const note = (id, owner, duration, file_id = "voice-fixture") => ({ update_id: id, message: {
    message_id: id, from: { id: owner }, chat: { id: 42, type: "private" },
    voice: { file_id, duration },
  } });
  const service = awayService({ chat_session: "work", telegram: { polling: true, owner: 42, chat: 42 } },
    db, async (command) => {
      if (command.action === "pending_reviews") return [];
      if (command.action === "chat_reply") {
        assert.equal(turns.get(command.turn_id), heard);
        return { reply: "Got it. The launch is Thursday." };
      }
      assert.equal(command.action, "chat_say");
      assert.equal(command.session_id, "work");
      if (turns.has(command.turn_id)) assert.equal(turns.get(command.turn_id), command.prompt);
      turns.set(command.turn_id, command.prompt);
      if (command.prompt === heard && lostAcknowledgement) {
        lostAcknowledgement = false;
        throw new Error("Worker response was lost");
      }
      if (command.prompt === heard) return { reply: null };
      if (command.prompt === followUp) {
        assert.equal([...turns.values()][0], heard);
        return { reply: "Thursday at 9:15." };
      }
      assert.equal(command.prompt, "What time is it?");
      assert.equal([...turns.values()][0], heard);
      return { reply: "It’s at 9:15." };
    }, {
      async telegramUpdates(offset) { return updates.filter(({ update_id }) => update_id >= offset); },
      async telegramDownload(file) {
        downloads++;
        return Buffer.from(file.id);
      },
      async telegramTranscribe(bytes) {
        transcriptions++;
        return { status: "ok", transcript: bytes.toString() === "voice-fixture" ? heard : followUp };
      },
      async telegramSpeak(reply) { spoken.push(reply); return audio; },
      async chatReply(channel, key, reply, file, replyTo) { replies.push([channel, reply, file, replyTo]); },
    });
  updates.push(note(20, 99, 12), note(21, 42, 12));
  await service.pollTelegram();
  await service.publish();
  assert.equal(replies.length, 0);
  await service.publish();
  assert.equal(replies.length, 0);
  await service.publish();
  assert.equal(downloads, 1);
  assert.equal(transcriptions, 1);
  assert.equal(db.prepare("SELECT COUNT(*) AS count FROM chat_inbox WHERE transcript IS NOT NULL").get().count, 0);
  updates.push(note(22, 42, 8, "voice-follow-up"), { update_id: 23, message: { message_id: 23, from: { id: 42 },
    chat: { id: 42, type: "private" }, text: "What time is it?" } }, note(24, 42, 181));
  await service.pollTelegram();
  await service.publish();
  assert.equal(downloads, 2);
  assert.equal(transcriptions, 2);
  assert.deepEqual(spoken, ["Got it. The launch is Thursday.", "Thursday at 9:15."]);
  const file = { filename: "reply.ogg", bytes: audio };
  assert.deepEqual(replies, [["telegram", spoken[0], file, 21], ["telegram", spoken[1], file, 22],
    ["telegram", "It’s at 9:15.", undefined, undefined],
    ["telegram", "Please split that voice note into parts of three minutes or less.", undefined, undefined]]);
});

test("iMessage alone continues a chat without exposing a Telegram handler", async (t) => {
  const db = new DatabaseSync(":memory:");
  const config = {
    public_url: "https://control.example.test", chat_session: "work", imessage: { inbox_after: 0 },
  };
  const sent = [];
  const service = awayService(config, db, async (command) => {
    if (command.action === "pending_reviews") return [];
    assert.equal(command.action, "chat_say");
    assert.equal(command.session_id, "work");
    return { reply: "hello from Yohaku" };
  }, {
    async imessageInbox(after) {
      return { messages: after ? [] : [{ sequence: 1, id: "message", text: "hello" }], next: 1 };
    },
    async chatReply(channel, key, reply) { sent.push([channel, reply]); },
  });
  service.server.listen(0, "127.0.0.1");
  await once(service.server, "listening");
  t.after(async () => {
    await new Promise((resolve) => service.server.close(resolve));
    db.close();
  });
  await service.publish();
  await service.publish();
  assert.deepEqual(sent, [["imessage", "hello from Yohaku"]]);
  assert.equal((await fetch("http://127.0.0.1:" + service.server.address().port + "/telegram", {
    method: "POST",
  })).status, 404);
});

test("Telegram polling accepts only the paired owner and advances after enqueue", async (t) => {
  const db = new DatabaseSync(":memory:");
  t.after(() => db.close());
  const calls = [];
  const offsets = [];
  const replies = [];
  const expected = "ab".repeat(32);
  const update = (update_id, owner, text) => ({ update_id, message: {
    message_id: update_id, from: { id: owner }, chat: { id: 42, type: "private" }, text,
  } });
  const updates = [update(12, 99, "/run Unauthorized"), update(13, 42, "/run --sha256 wrong Task"),
    update(14, 42, `/run --sha256 ${expected.toUpperCase()} Fixture task`)];
  const service = awayService({ chat_session: "work", telegram: { polling: true, owner: 42, chat: 42 } },
    db, async (command) => {
      if (command.action === "pending_reviews") return [];
      if (command.action === "status") return { id: "poll-run", phase: "queued" };
      assert.equal(command.action, "chat_run");
      calls.push(command);
      return { id: "poll-run", phase: "queued" };
    }, {
      async telegramUpdates(offset) {
        offsets.push(offset);
        return offset ? [] : updates;
      },
      async chatReply(channel, key, reply) { replies.push([channel, reply]); },
    });
  await service.pollTelegram();
  await service.pollTelegram();
  await service.pollTelegram();
  await service.publish();
  assert.deepEqual(offsets, [0, 15, 0]);
  assert.equal(calls.length, 1);
  assert.equal(calls[0].request.artifact_sha256, expected);
  assert.equal(calls[0].request.task, "Fixture task");
  assert.deepEqual(replies, [["telegram", "Usage: /run --sha256 EXPECTED_DIGEST TASK"],
    ["telegram", "Run poll-run · queued"]]);
});

test("both phone routes use the same real worker for chat and durable Stop", {
  skip: !fixtureBinary || !fixtureCgroup, timeout: 20_000,
}, async () => {
  const root = mkdtempSync(join(tmpdir(), "yh-away-worker-"));
  const state = join(root, "worker");
  const socket = join(state, "worker.sock");
  const verifier = join(root, "verify");
  writeFileSync(verifier, "#!/bin/sh\nset -eu\nprintf 'yohaku fixture\\n' | cmp - \"$1\"\n", { mode: 0o700 });
  const process = spawn(fixtureBinary, ["serve", "--fixture", "--state-dir", state,
    "--cgroup-root", fixtureCgroup, "--artifact-verifier", verifier], { stdio: "inherit" });
  const exited = once(process, "exit");
  const worker = workerClient(socket);
  const cli = (...args) => promisify(execFile)(fixtureBinary, [args[0], "--socket", socket, ...args.slice(1)]);
  const durable = new DatabaseSync(join(root, "away.sqlite"));
  const config = { public_url: "https://controls.example.test", owner: "operator", chat_session: "phone-worker",
    proxy_secret: "p".repeat(32), telegram: { owner: 42, chat: 42, webhook_secret: "t".repeat(32) },
    imessage: { inbox_after: 0 } };
  const delivered = {};
  const inbox = [];
  const replies = [];
  const service = awayService(config, durable, worker, {
    telegram: async (grant) => { delivered.telegram = grant; },
    imessage: async (grant, link) => {
      if (!delivered.attempted) {
        delivered.attempted = true;
        throw new Error("fixture delivery failure");
      }
      delivered.imessage = { grant, link };
    },
    async imessageInbox(after) {
      const messages = inbox.filter(({ sequence }) => sequence > after);
      return { messages, next: messages.at(-1)?.sequence ?? after };
    },
    async chatReply(channel, key, reply) { replies.push({ channel, reply }); },
  });

  let run;
  try {
    for (let retry = 0; !existsSync(socket) && retry < 100; retry += 1) await delay(50);
    const digest = createHash("sha256").update("yohaku fixture\n").digest("hex");
    const started = await cli("start", "--request-key", "phone-worker-fixture", "--task", "fixture-stop",
      "--deadline-unix-ms", String(Date.now() + 45_000), "--artifact-sha256", digest, "--away-controls");
    run = JSON.parse(started.stdout).id;
    for (let retry = 0; !delivered.telegram && retry < 100; retry += 1) {
      await service.publish();
      if (!delivered.telegram) await delay(50);
    }
    assert.equal(delivered.telegram.id, run);
    assert.equal((await worker({ action: "status", run_id: run })).phase, "running");
    assert.equal(delivered.imessage, undefined);
    await service.publish();
    assert.equal(delivered.imessage.grant.token, delivered.telegram.token);

    service.server.listen(0, "127.0.0.1");
    await once(service.server, "listening");
    const address = "http://127.0.0.1:" + service.server.address().port;
    const route = new URL(delivered.imessage.link).pathname;
    const ownerHeaders = { "X-Yohaku-Proxy-Secret": config.proxy_secret,
      "X-Yohaku-Authenticated-Owner": config.owner, Origin: config.public_url };
    const telegram = (action) => fetch(address + "/telegram", {
      method: "POST", headers: { "X-Telegram-Bot-Api-Secret-Token": config.telegram.webhook_secret },
      body: JSON.stringify({ callback_query: { id: "fixture-callback", from: { id: 42 },
        message: { chat: { id: 42, type: "private" } }, data: action + "." + delivered.telegram.token } }),
    });
    assert.match(await (await fetch(address + route)).text(), /Sign in/);
    assert.match((await (await telegram("continue")).json()).text, /running/);
    const outcomes = await Promise.all([telegram("stop"), fetch(address + route + "/stop", {
      method: "POST", headers: ownerHeaders,
    })]);
    assert.deepEqual(outcomes.map((reply) => reply.status), [200, 200]);
    await assert.rejects(cli("wait", "--timeout-s", "8", run), (error) => error.code === 130);
    assert(!existsSync(join(fixtureCgroup, "yohaku-" + run)));
    const events = await worker({ action: "events", run_id: run, after: 0 });
    assert.equal(events.filter((event) => event.kind === "continue_acknowledged").length, 1);
    assert.equal(events.filter((event) => event.kind === "phase" && event.data.phase === "stop_requested").length, 1);

    await worker({ action: "chat_open", session_id: "phone-worker", create: true });
    const sendTelegram = (message_id, text) => fetch(address + "/telegram", {
      method: "POST", headers: { "X-Telegram-Bot-Api-Secret-Token": config.telegram.webhook_secret },
      body: JSON.stringify({ message: { message_id, from: { id: 42 }, chat: { id: 42, type: "private" }, text } }),
    });
    assert.equal((await sendTelegram(1, "/run Write the fixture result")).status, 200);
    await service.publish();
    const { run_id: phoneRun } = await worker({ action: "chat_open", session_id: "phone-worker", create: false });
    await cli("wait", "--timeout-s", "8", phoneRun);
    await service.publish();
    assert.deepEqual(replies.map(({ channel }) => channel), ["telegram", "telegram"]);
    assert.match(replies[0].reply, new RegExp("Run " + phoneRun));
    assert.equal(replies[1].reply, "yohaku fixture\n");

    assert.equal((await sendTelegram(2, "What did the run produce?")).status, 200);
    inbox.push({ sequence: 1, id: "follow-up", text: "phone next" });
    for (let retry = 0; replies.length < 4 && retry < 80; retry += 1) {
      await service.publish();
      if (replies.length < 4) await delay(50);
    }
    const session = await worker({ action: "chat_open", session_id: "phone-worker", create: false });
    assert.equal(session.run_id, phoneRun);
    assert.deepEqual(session.turns.map(({ prompt }) => prompt), ["What did the run produce?", "phone next"]);
    assert.deepEqual(replies.slice(2).map(({ channel }) => channel), ["telegram", "imessage"]);
    assert.deepEqual(replies.slice(2).map(({ reply }) => reply), session.turns.map(({ reply }) => reply));
  } finally {
    if (service.server.listening) await new Promise((resolve) => service.server.close(resolve));
    durable.close();
    if (run) {
      try { await cli("stop", run); await cli("wait", "--timeout-s", "3", run); } catch { /* Stopped */ }
    }
    process.kill();
    await exited;
    rmSync(root, { recursive: true, force: true });
  }
});
