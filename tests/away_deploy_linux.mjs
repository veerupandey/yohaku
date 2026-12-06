// Exercise the installed notification entry point and the shipped TLS proxy rules.
import assert from "node:assert/strict";
import { execFile, spawn } from "node:child_process";
import { createHash, randomBytes } from "node:crypto";
import { once } from "node:events";
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { request } from "node:https";
import { createServer } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";

const [binary, cgroup, personalApi, caddy, mode] = process.argv.slice(2);
assert(binary && cgroup && personalApi && caddy,
  "Pass the worker binary, delegated cgroup, Personal imessage-api.mjs, and Caddy binary");
assert(mode === undefined || mode === "--slow-owner", "The optional mode is --slow-owner");
const ownerDelayMs = mode === "--slow-owner" ? 65_000 : 0;
const root = mkdtempSync(join(tmpdir(), "yh-away-deploy-"));
const node = process.execPath;
const call = promisify(execFile);
const entry = fileURLToPath(new URL("../integrations/away.mjs", import.meta.url));
const unit = "yohaku-away-fixture-" + randomBytes(5).toString("hex") + ".service";
const unitFile = join(root, unit);
const state = join(root, "worker");
const socket = join(state, "worker.sock");
const cli = (action, ...args) => call(binary, [action, "--socket", socket, ...args]);
const systemctl = (...args) => call("systemctl", ["--user", ...args]);
const children = [];
let linked = false;
let runId;
let occupied;

function launch(command, args, env = process.env) {
  const child = spawn(command, args, { env, stdio: ["ignore", "pipe", "pipe"] });
  const record = { child, exit: once(child, "exit"), log: "" };
  children.push(record);
  for (const stream of [child.stdout, child.stderr]) stream.on("data", (data) => {
    record.log = (record.log + data).slice(-3500);
  });
  return record;
}

async function reserve() {
  const socket = createServer().listen(0, "127.0.0.1");
  await once(socket, "listening");
  return socket;
}

const close = (server) => new Promise((resolve) => server.close(resolve));

async function until(check, explanation) {
  for (let attempt = 0; attempt < 100; attempt += 1) {
    try { if (await check()) return; } catch { /* Wait for startup. */ }
    await delay(50);
  }
  throw new Error(explanation);
}

function tlsRequest(origin, route, ca, options = {}) {
  return new Promise((resolve, reject) => {
    const client = request(new URL(route, origin), { ca, ...options, timeout: 4000 }, (response) => {
      const chunks = [];
      response.on("data", (chunk) => chunks.push(chunk));
      response.on("error", reject);
      response.on("end", () => resolve({ status: response.statusCode, text: Buffer.concat(chunks).toString("utf8") }));
    });
    client.on("error", reject);
    client.on("timeout", () => client.destroy(new Error("The owner-control HTTPS request timed out")));
    client.end(options.body);
  });
}

try {
  occupied = await reserve();
  const personalPort = await reserve();
  const edgePort = await reserve();
  const awayPort = occupied.address().port;
  const origin = `https://127.0.0.1:${edgePort.address().port}`;
  const personal = `http://127.0.0.1:${personalPort.address().port}`;
  const pairedPort = personalPort.address().port;
  await close(personalPort);
  await close(edgePort);

  const owner = "fixture-owner";
  const proxySecret = randomBytes(32).toString("base64url");
  const webhookSecret = randomBytes(32).toString("base64url");
  const apiToken = randomBytes(32).toString("base64url");
  const bridgeToken = randomBytes(32).toString("base64url");
  const apiConfig = join(root, "personal.json");
  const awayConfig = join(root, "away.json");
  const awayDb = join(root, "away.sqlite");
  const capture = join(root, "telegram.jsonl");
  const preloader = join(root, "telegram-fixture.mjs");
  writeFileSync(apiConfig, JSON.stringify({ port: pairedPort, owner, apiToken, bridgeToken,
    database: join(root, "personal.sqlite") }), { mode: 0o600 });
  writeFileSync(awayConfig, JSON.stringify({ owner, proxy_secret: proxySecret, port: awayPort,
    worker_socket: socket, database: awayDb, public_url: origin,
    telegram: { token: "local-fixture", owner: 1, chat: 1, webhook_secret: webhookSecret },
    imessage: { endpoint: personal, token: apiToken } }), { mode: 0o600 });
  writeFileSync(preloader, `import { appendFileSync } from 'node:fs';
const realFetch = globalThis.fetch;
globalThis.fetch = (address, options) => {
  const url = new URL(address);
  if (url.origin === ${JSON.stringify(personal)}) return realFetch(address, options);
  if (options.method === undefined && url.href === 'https://api.telegram.org/botlocal-fixture/getWebhookInfo') {
    const route = process.env.YOHAKU_FIXTURE_WEBHOOK_BAD ? 'https://unexpected.invalid/telegram' : ${JSON.stringify(origin + "/telegram")};
    return Promise.resolve(Response.json({ ok: true, result: { url: route, allowed_updates: ['callback_query'] } }));
  }
  if (options.method === undefined && url.href === 'https://api.telegram.org/botlocal-fixture/getChat?chat_id=1') {
    return Promise.resolve(Response.json({ ok: true, result: { id: 1, type: 'private' } }));
  }
  if (url.href !== 'https://api.telegram.org/botlocal-fixture/sendMessage') throw new Error('Unexpected fixture endpoint');
  appendFileSync(${JSON.stringify(capture)}, options.body + ${JSON.stringify("\n")}, { mode: 0o600 });
  return Promise.resolve(Response.json({ ok: true, result: { message_id: 1 } }));
};
`, { mode: 0o600 });

  const dealer = (route, body) => fetch(personal + "/bridge/" + route, { method: "POST",
    headers: { Authorization: "Bearer " + bridgeToken, "Content-Type": "application/json" },
    body: JSON.stringify(body) });
  launch(node, [personalApi, apiConfig]);
  await until(async () => (await dealer("poll", {})).status === 200, "Personal fixture did not start");
  launch(binary, ["serve", "--fixture", "--state-dir", state, "--cgroup-root", cgroup]);
  await until(() => existsSync(socket), "Worker fixture did not start");
  const digest = createHash("sha256").update("yohaku fixture\n").digest("hex");
  runId = JSON.parse((await cli("start", "--task", "fixture-stop", "--request-key", "away-deploy", "--away-controls",
    "--deadline-unix-ms", String(Date.now() + 75_000 + ownerDelayMs), "--artifact-sha256", digest)).stdout).id;
  await until(async () => JSON.parse((await cli("status", runId)).stdout).phase === "running", "Run did not start");

  const injected = { ...process.env, NODE_OPTIONS: "--import=" + preloader };
  await call(node, [entry, "--check-config", awayConfig], { env: injected });
  const pair = (env) => call(node, [entry, "--check-pairing", awayConfig], { env });
  assert.deepEqual(JSON.parse((await pair(injected)).stdout), {
    telegram: { status: "ready" }, imessage: { status: "ready" },
  });
  await assert.rejects(pair({ ...injected, YOHAKU_FIXTURE_WEBHOOK_BAD: "1" }), (error) => {
    assert.equal(error.code, 1);
    const checks = JSON.parse(error.stdout);
    assert.equal(checks.telegram.status, "unverified");
    assert.equal(checks.imessage.status, "ready");
    assert(!error.stdout.includes("unexpected.invalid"));
    return true;
  });
  assert(!existsSync(awayDb) && !existsSync(capture));
  const failedBind = launch(node, [entry, awayConfig], injected);
  assert.equal((await failedBind.exit)[0], 1);
  assert.match(failedBind.log, /EADDRINUSE/);
  assert(!existsSync(capture));
  assert.deepEqual((await (await dealer("poll", {})).json()).messages, []);
  await close(occupied);
  occupied = undefined;

  const shippedUnit = readFileSync(new URL("../deploy/yohaku-away.service", import.meta.url), "utf8");
  writeFileSync(unitFile, shippedUnit.replace(/^Wants=yohaku\.service\n|^After=yohaku\.service\n|^StateDirectory.*\n/gm, "")
    .replaceAll("/usr/bin/env node", node)
    .replaceAll("%h/.local/share/yohaku/integrations/away.mjs", entry)
    .replaceAll("%h/.config/yohaku/away.json", awayConfig)
    .replace("UMask=0077\n", `UMask=0077\nEnvironment="NODE_OPTIONS=--import=${preloader}"\n`));
  await systemctl("link", unitFile);
  linked = true;
  await systemctl("start", unit);
  await until(() => existsSync(capture), "The systemd service did not enqueue Telegram delivery");
  let link;
  await until(async () => {
    const { messages } = await (await dealer("poll", {})).json();
    if (!messages.length) return false;
    assert.equal(messages.length, 1);
    const message = messages[0];
    link = new URL(message.text.split("\n").at(-1));
    assert.equal(link.origin, origin);
    assert.equal((await dealer("receipt", { id: message.id, kind: "message", state: "sent" })).status, 200);
    return true;
  }, "Personal did not enqueue the same run's link");

  const { stdout: passwordHash } = await call(caddy, ["hash-password", "--plaintext", "fixture credential"]);
  const proxyConfig = join(root, "Caddyfile");
  writeFileSync(proxyConfig, `{\n  admin off\n  auto_https disable_redirects\n  skip_install_trust\n  local_certs\n  default_bind 127.0.0.1\n}\n${readFileSync(new URL("../deploy/away.Caddyfile", import.meta.url), "utf8")}`);
  const data = join(root, "caddy-data");
  launch(caddy, ["run", "--config", proxyConfig, "--adapter", "caddyfile"], { ...process.env,
    XDG_DATA_HOME: data, XDG_CONFIG_HOME: join(root, "caddy-config"), YOHAKU_CONTROL_HOST: origin,
    YOHAKU_AWAY_PORT: String(awayPort), YOHAKU_OWNER: owner, YOHAKU_OWNER_PASSWORD_HASH: passwordHash.trim(),
    YOHAKU_PROXY_SECRET: proxySecret,
  });
  const caPath = join(data, "caddy", "pki", "authorities", "local", "root.crt");
  await until(() => existsSync(caPath), "The local TLS certificate was not issued");
  const ca = readFileSync(caPath);
  await until(async () => (await tlsRequest(origin, link.pathname, ca)).status === 401, "The owner TLS route did not start");

  const spoof = { "X-Yohaku-Authenticated-Owner": owner, "X-Yohaku-Proxy-Secret": proxySecret };
  assert.equal((await tlsRequest(origin, link.pathname, ca, { headers: spoof })).status, 401);
  const auth = owner + ":fixture credential";
  const owned = await tlsRequest(origin, link.pathname, ca, { auth, headers: {
    "X-Yohaku-Authenticated-Owner": "wrong-owner", "X-Yohaku-Proxy-Secret": "wrong-secret",
  } });
  assert.equal(owned.status, 200);
  assert.match(owned.text, /<button>Stop<\/button>/);
  assert.equal((await tlsRequest(origin, link.pathname + "/stop", ca, { method: "POST", auth,
    headers: { Origin: "https://different-origin.invalid" } })).status, 403);

  await systemctl("restart", unit);
  await until(async () => (await tlsRequest(origin, link.pathname, ca, { auth })).status === 200,
    "The restarted systemd owner service did not recover");
  await delay(2150 + ownerDelayMs);
  assert.equal(JSON.parse((await cli("status", runId)).stdout).phase, "running");
  const outbound = readFileSync(capture, "utf8").trim().split("\n").map(JSON.parse);
  assert.equal(outbound.length, 1);
  assert.deepEqual((await (await dealer("poll", {})).json()).messages, []);
  const callback = JSON.stringify({ callback_query: { id: "tls-fixture", from: { id: 1 },
    message: { chat: { id: 1, type: "private" } }, data: outbound[0].reply_markup.inline_keyboard[0][0].callback_data } });
  const webhook = await tlsRequest(origin, "/telegram", ca, { method: "POST", body: callback,
    headers: { "X-Telegram-Bot-Api-Secret-Token": webhookSecret, "Content-Length": Buffer.byteLength(callback) } });
  assert.equal(webhook.status, 200);
  assert.match(JSON.parse(webhook.text).text, /running/);
  const stopped = await tlsRequest(origin, link.pathname + "/stop", ca, { method: "POST", auth, headers: { Origin: origin } });
  assert.equal(stopped.status, 200);
  await assert.rejects(cli("wait", "--timeout-s", "10", runId), (error) => error.code === 130);
  assert(!existsSync(join(cgroup, "yohaku-" + runId)));
  const events = JSON.parse((await cli("events", runId)).stdout);
  assert.equal(events.filter((event) => event.kind === "continue_acknowledged").length, 1);
  await systemctl("stop", unit);
  const { stdout: receipt } = await call(node, [entry, "--run-status", runId, awayConfig]);
  const { expires_unix_ms, ...record } = JSON.parse(receipt);
  assert(expires_unix_ms > Date.now());
  assert.deepEqual(record, { run_id: runId, delivery: { telegram: "submitted", imessage: "submitted" }, actions: [
    { action: "continue", state: "acknowledged", confirmed_via: "telegram", phase: "running" },
    { action: "stop", state: "acknowledged", confirmed_via: "imessage", phase: "stop_requested" },
  ] });
  for (const secret of [link.pathname.split("/").at(-1), proxySecret, webhookSecret, apiToken, "local-fixture"]) {
    assert(!receipt.includes(secret));
  }
  console.log("The installed notification service survived a systemd restart behind the shipped HTTPS proxy rules.");
  console.log("An occupied port caused zero deliveries. The proxy rejected forged owner headers and a foreign origin.");
  console.log("Telegram's fixture webhook continued the same real run that the authenticated iMessage link stopped.");
  console.log("Read-only pairing checks sent zero notifications. The private run receipt persisted both channel acknowledgments.");
  if (ownerDelayMs) console.log("Both phone controls worked after a 65-second owner response delay.");
} catch (error) {
  for (const child of children) process.stderr.write(child.log + "\n");
  if (linked) {
    const { stdout } = await call("journalctl", ["--user", "-u", unit, "-n", "30", "--no-pager"]);
    process.stderr.write(stdout);
  }
  throw error;
} finally {
  if (occupied) await close(occupied);
  if (linked) await systemctl("disable", "--now", unit);
  if (runId) await cli("stop", runId).catch(() => {});
  for (const { child, exit } of children.reverse()) {
    child.kill("SIGTERM");
    await exit;
  }
  rmSync(root, { recursive: true, force: true });
}
