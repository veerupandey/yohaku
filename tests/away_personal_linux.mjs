import assert from "node:assert/strict";
import { execFile, spawn } from "node:child_process";
import { createHash, randomBytes } from "node:crypto";
import { once } from "node:events";
import { existsSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { createServer } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { setTimeout as delay } from "node:timers/promises";
import { promisify } from "node:util";
import { awayService, transports, workerClient } from "../integrations/away.mjs";

const [binary, cgroup, personalApi] = process.argv.slice(2);
assert(binary && cgroup && personalApi, "Pass the Yohaku binary, delegated cgroup, and Personal imessage-api.mjs");
const root = mkdtempSync(join(tmpdir(), "yh-personal-"));
const state = join(root, "worker");
const socket = join(state, "worker.sock");
const cli = (action, ...args) => promisify(execFile)(binary, [action, "--socket", socket, ...args]);
const worker = workerClient(socket);
const database = join(root, "personal.sqlite");
const apiToken = randomBytes(32).toString("base64url");
const bridgeToken = randomBytes(32).toString("base64url");
const owner = "paired-test@example.invalid";
const children = [];
const nativeFetch = globalThis.fetch;
const telegramRequests = [];

function launch(command, args) {
  const child = spawn(command, args, { stdio: "inherit" });
  children.push({ child, exit: once(child, "exit") });
  return child;
}

async function until(check) {
  for (let attempt = 0; attempt < 100; attempt += 1) {
    try { if (await check()) return; } catch { /* Wait for the local service. */ }
    await delay(50);
  }
  throw new Error("The local fixture did not become ready");
}

let away;
let db;
let runId;
try {
  const reservation = createServer().listen(0, "127.0.0.1");
  await once(reservation, "listening");
  const port = reservation.address().port;
  await new Promise((resolve) => reservation.close(resolve));
  const personal = `http://127.0.0.1:${port}`;
  const configuration = join(root, "personal.json");
  writeFileSync(configuration, JSON.stringify({ port, owner, database, apiToken, bridgeToken }), { mode: 0o600 });
  launch(process.execPath, [personalApi, configuration]);
  await until(async () => (await fetch(personal + "/v1/status", {
    headers: { Authorization: "Bearer " + apiToken },
  })).status === 200);

  launch(binary, ["serve", "--fixture", "--state-dir", state, "--cgroup-root", cgroup]);
  await until(() => existsSync(socket));
  const digest = createHash("sha256").update("yohaku fixture\n").digest("hex");
  const start = await cli("start", "--task", "fixture-stop", "--request-key", "paired-personal",
    "--deadline-unix-ms", String(Date.now() + 45_000), "--artifact-sha256", digest, "--away-controls");
  runId = JSON.parse(start.stdout).id;
  await until(async () => (await worker({ action: "status", run_id: runId })).phase === "running");

  const config = { public_url: "https://owner.example.invalid", owner, proxy_secret: "s".repeat(32),
    telegram: { token: "fixture", owner: "1", chat: "1", webhook_secret: "t".repeat(32) },
    imessage: { endpoint: personal, token: apiToken } };
  globalThis.fetch = (endpoint, options) => {
    const target = new URL(endpoint);
    if (target.origin !== "https://api.telegram.org") return nativeFetch(endpoint, options);
    assert.equal(target.pathname, "/botfixture/sendMessage");
    telegramRequests.push(JSON.parse(options.body));
    return Promise.resolve(Response.json({ ok: true, result: { message_id: 1 } }));
  };
  const delivery = transports(config);
  const filename = join(root, "away.sqlite");
  db = new DatabaseSync(filename);
  away = awayService(config, db, worker, { ...delivery, imessage: async (...args) => {
    await delivery.imessage(...args);
    throw new Error("Fixture dropped the acknowledgement after the real API accepted delivery");
  } });
  await away.publish();
  const bridge = (route, payload) => fetch(personal + "/bridge/" + route, {
    method: "POST", headers: { Authorization: "Bearer " + bridgeToken, "Content-Type": "application/json" },
    body: JSON.stringify(payload),
  });
  const polled = await (await bridge("poll", {})).json();
  assert.equal(polled.messages.length, 1);
  const [{ id, text }] = polled.messages;
  const link = new URL(text.split("\n").at(-1));
  assert.equal(link.origin, config.public_url);
  assert.equal((await bridge("receipt", { id, kind: "message", state: "sent" })).status, 200);
  db.close();

  db = new DatabaseSync(filename);
  away = awayService(config, db, worker, delivery);
  await away.publish();
  assert.equal(telegramRequests.length, 1);
  assert.equal(telegramRequests[0].chat_id, "1");
  assert.deepEqual((await (await bridge("poll", {})).json()).messages, []);
  const evidence = new DatabaseSync(database, { readOnly: true });
  try {
    assert.deepEqual(evidence.prepare("SELECT id,state FROM outgoing").all().map((row) => ({ ...row })),
      [{ id, state: "submitted" }]);
  } finally { evidence.close(); }

  away.server.listen(0, "127.0.0.1");
  await once(away.server, "listening");
  const control = "http://127.0.0.1:" + away.server.address().port + link.pathname;
  const [approve, stop] = telegramRequests[0].reply_markup.inline_keyboard[0];
  const token = link.pathname.split("/").at(-1);
  assert.deepEqual([approve.callback_data, stop.callback_data], ["continue." + token, "stop." + token]);
  const telegram = await fetch(new URL("/telegram", control), { method: "POST",
    headers: { "X-Telegram-Bot-Api-Secret-Token": config.telegram.webhook_secret },
    body: JSON.stringify({ callback_query: { id: "fixture", from: { id: 1 },
      message: { chat: { type: "private", id: 1 } }, data: approve.callback_data } }),
  });
  assert.match((await telegram.json()).text, /running/);
  assert.match(await (await fetch(control)).text(), /Sign in/);
  const headers = { Origin: link.origin, "X-Yohaku-Proxy-Secret": config.proxy_secret,
    "X-Yohaku-Authenticated-Owner": owner };
  assert.equal((await fetch(control + "/stop", { method: "POST", headers })).status, 200);
  await assert.rejects(cli("wait", "--timeout-s", "10", runId), (error) => error.code === 130);
  assert(!existsSync(join(cgroup, "yohaku-" + runId)));
  console.log("The real Kageha Personal API queued one link across duplicate delivery. Telegram's fixture callback continued the run. The authenticated link stopped that same run.");
} finally {
  globalThis.fetch = nativeFetch;
  if (away?.server.listening) await new Promise((resolve) => away.server.close(resolve));
  db?.close();
  if (runId) await cli("stop", runId).catch(() => {});
  for (const { child, exit } of children.reverse()) {
    child.kill("SIGTERM");
    await exit;
  }
  rmSync(root, { recursive: true, force: true });
}
