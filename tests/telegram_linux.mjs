// Run real Telegram relay paths against a Linux worker, substituting the remote APIs.
import assert from "node:assert/strict";
import { once } from "node:events";
import { readFileSync, writeFileSync, existsSync } from "node:fs";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { setTimeout as delay } from "node:timers/promises";
import { awayService, workerClient } from "../integrations/away.mjs";
import { sendTelegramChat } from "../integrations/telegram-chat.mjs";

const [root, socket, checkout, revision, id, stage, prompt, attachment] = process.argv.slice(2);
const db = new DatabaseSync(join(root, "telegram.sqlite"));
const receipt = join(root, "draft.json");
const url = "https://github.com/owner/fixture/pull/2";
const config = {
  public_url: "https://controls.example.test",
  chat_session: "telegram-knowledge",
  telegram: { owner: 42, chat: 42, webhook_secret: "fixture".repeat(5), run_from_chat: true },
  github: { repo: "owner/fixture", base: "main", checkout, token: "fixture",
    check: ["grep", "-qx", "Release ready", "notes.txt"] },
};
let commit;
const github = {
  async pin() { return revision; },
  async push(cwd, sha) {
    assert.ok(sha);
    commit = sha;
  },
  async find() { return existsSync(receipt) ? JSON.parse(readFileSync(receipt, "utf8")) : null; },
  async create() {
    assert.ok(commit, "The clean checkout check must pass before publication");
    writeFileSync(receipt, JSON.stringify({ head: { sha: commit }, html_url: url }), { flag: "wx" });
    throw new Error("The draft was created but the API reply was lost");
  },
};
const replies = [];
let album = 0;
const fetchLocal = globalThis.fetch;
globalThis.fetch = async (url, options) => {
  const endpoint = new URL(url);
  if (endpoint.hostname !== "telegram.fixture") return fetchLocal(url, options);
  assert.equal(endpoint.pathname, "/sendMediaGroup");
  const media = JSON.parse(options.body.get("media"));
  assert.equal(media.length, 5);
  const frames = await Promise.all(media.map(async ({ type, media }) => {
    assert.equal(type, "photo");
    const bytes = Buffer.from(await options.body.get(media.slice("attach://".length)).arrayBuffer());
    assert.equal(bytes.subarray(1, 4).toString(), "PNG");
    assert.equal(Math.max(bytes.readUInt32BE(16), bytes.readUInt32BE(20)), 1800);
    return bytes.toString("base64");
  }));
  assert.equal(new Set(frames).size, 5);
  album += 1;
  return Response.json({ ok: true, result: media.map((_, i) => ({ message_id: i + 10 })) });
};
const service = awayService(config, db, workerClient(socket), {
  async telegramDownload({ id }) {
    assert.equal(id, "test-reference");
    return readFileSync(attachment);
  },
  async chatReply(channel, key, text, file) {
    assert.equal(channel, "telegram");
    replies.push(text);
    if (file) await sendTelegramChat((method) => "https://telegram.fixture/" + method, 42, text, file);
  },
}, () => Date.now() + (stage === "recover" ? 16_000 : 0), github);

try {
  service.server.listen(0, "127.0.0.1");
  await once(service.server, "listening");
  const response = await fetch("http://127.0.0.1:" + service.server.address().port + "/telegram", {
    method: "POST", headers: { "X-Telegram-Bot-Api-Secret-Token": config.telegram.webhook_secret },
    body: JSON.stringify({ message: { message_id: Number(id), from: { id: 42 },
      chat: { id: 42, type: "private" },
      ...(attachment ? { caption: prompt,
        document: { file_id: "test-reference", file_name: "reference.png", mime_type: "image/png" },
      } : { text: prompt }) } }),
  });
  assert.equal(response.status, 200);
  // The fixture writes the draft receipt before the publisher records its retry.
  const awaitingRetry = db.prepare("SELECT 1 FROM github_fixes WHERE retry_after > ?");
  for (let attempt = 0; attempt < 240; ++attempt) {
    await service.publish();
    if ((stage === "correct" && replies.length) || (stage === "carousel" && album) ||
        (stage === "first" && replies.some((text) => text.startsWith("## Shipment checklist"))) ||
        (stage === "create" && existsSync(receipt) && awaitingRetry.get(Date.now())) ||
        (stage === "recover" && replies.some((text) => text.includes(url)))) {
      await service.publish();
      console.log(JSON.stringify({ replies, album }));
      process.exitCode = 0;
      break;
    }
    await delay(50);
  }
  assert.equal(process.exitCode, 0, JSON.stringify({ stage, replies }));
} finally {
  service.server.close();
  db.close();
}
