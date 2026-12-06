// Run with an idle, disposable Linux worker and a live model provider.
// Usage: node tests/real_world_uat.mjs STATE_DIR OUTPUT_DIR SYSTEMD_TEST_UNIT [--overlap]
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { once } from "node:events";
import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { setTimeout as delay } from "node:timers/promises";
import { awayService, workerClient } from "../integrations/away.mjs";
import { sendTelegramChat } from "../integrations/telegram-chat.mjs";

const [state, output, unit, selection] = process.argv.slice(2);
assert.match(unit ?? "", /^yh-real-uat-[a-z0-9]+$/i, "Specify the disposable test unit");
mkdirSync(output, { recursive: true, mode: 0o700 });
const worker = workerClient(join(state, "worker.sock"));
const digest = (bytes) => createHash("sha256").update(bytes).digest("hex");
const postKey = (session, key) => session + ":" + key;
const posts = new Map();
const transcript = [];
const results = [];
const secret = "local-telegram-fixture".repeat(2);
const productURL = "https://bareandfair.ca/products/saffron-turmeric-face-oil";
const reference = execFileSync("python3", ["-c", `
import sys
from PIL import Image, ImageDraw
image = Image.new("RGB", (480, 240), "#f6ead8")
draw = ImageDraw.Draw(image)
for i, color in enumerate(("#d39b42", "#77462f", "#143b30")):
    draw.rectangle((i * 160, 0, (i + 1) * 160 - 1, 180), fill=color)
draw.text((18, 205), "Warm gold, cinnamon and forest green", fill="#143b30")
image.save(sys.stdout.buffer, "JPEG", quality=92)
`]);
const nativeFetch = globalThis.fetch;

globalThis.fetch = async (url, options) => {
  const endpoint = new URL(url);
  if (endpoint.hostname !== "telegram.fixture") return nativeFetch(url, options);
  const [, session, key, method] = endpoint.pathname.split("/");
  const body = options.body;
  let record;
  if (method === "sendMediaGroup") {
    const media = JSON.parse(body.get("media"));
    const pages = await Promise.all(media.map(({ media }) => body.get(media.slice(9)).arrayBuffer()));
    assert.ok(pages.every((page) => {
      const bytes = Buffer.from(page);
      return bytes.subarray(1, 4).toString() === "PNG" && Math.max(bytes.readUInt32BE(16), bytes.readUInt32BE(20)) === 1800;
    }));
    record = { method, pages: pages.length, distinctPages: new Set(pages.map((page) => digest(Buffer.from(page)))).size,
      text: media[0].caption, replyTo: JSON.parse(body.get("reply_parameters"))?.message_id };
  } else if (method === "sendMessage") {
    const message = JSON.parse(body);
    record = { method, text: message.text, replyTo: message.reply_parameters?.message_id };
  } else {
    record = { method, text: body.get("caption"), replyTo: JSON.parse(body.get("reply_parameters"))?.message_id };
  }
  const id = postKey(session, key);
  assert.equal(posts.has(id), false, "The relay attempted to send a duplicate");
  posts.set(id, record);
  transcript.push({ session, bot: record });
  const receipt = (i) => ({ message_id: posts.size * 10 + i });
  return Response.json({ ok: true,
    result: method === "sendMediaGroup" ? Array.from({ length: record.pages }, (_, i) => receipt(i)) : receipt(0) });
};

async function scenario(id, name, test, blockedBy) {
  const start = Date.now();
  try {
    const detail = blockedBy ?? await test();
    results.push({ id, name, status: blockedBy ? "blocked" : "pass",
      seconds: Math.round((Date.now() - start) / 1000), detail });
  } catch (error) {
    results.push({ id, name, status: "fail", seconds: Math.round((Date.now() - start) / 1000), detail: error.message });
  }
  console.log(JSON.stringify(results.at(-1)));
  writeFileSync(join(output, "results.json"), JSON.stringify(results, null, 2) + "\n");
  writeFileSync(join(output, "transcript.json"), JSON.stringify(transcript, null, 2) + "\n");
}

async function telegram(session) {
  await worker({ action: "chat_open", session_id: session, create: true });
  let id = 0;
  let db, service, address;
  const config = { chat_session: session, public_url: "https://controls.fixture",
    telegram: { owner: 42, chat: 42, webhook_secret: secret, run_from_chat: true },
    run_network: true, run_max_model_calls: 20 };
  async function open() {
    db = new DatabaseSync(join(state, session + ".sqlite"));
    service = awayService(config, db, worker, {
      async telegramDownload(attachment) {
        assert.equal(attachment.id, "visual-reference");
        return reference;
      },
      chatReply(_, key, text, file, replyTo) {
        return sendTelegramChat((method) => "https://telegram.fixture/" + session + "/" + key + "/" + method,
          42, text, file, replyTo);
      },
    });
    service.server.listen(0, "127.0.0.1");
    await once(service.server, "listening");
    address = "http://127.0.0.1:" + service.server.address().port + "/telegram";
  }
  async function close() {
    await new Promise((resolve) => service.server.close(resolve));
    db.close();
  }
  async function until(key, timeout) {
    const id = postKey(session, key);
    const end = Date.now() + timeout;
    while (Date.now() < end) {
      await service.publish();
      const status = db.prepare("SELECT state FROM chat_inbox WHERE key=?").get(key)?.state;
      if (status === "sent") {
        assert.ok(posts.has(id), "Missing fixture receipt");
        return posts.get(id);
      }
      assert.notEqual(status, "uncertain", "The relay was unable to confirm delivery");
      await delay(350);
    }
    throw new Error("Telegram did not post the expected reply within " + timeout / 1000 + " seconds");
  }
  await open();
  return {
    async send(text, photo = false, replyTo) {
      const message_id = ++id;
      const response = await nativeFetch(address, {
        method: "POST", headers: { "X-Telegram-Bot-Api-Secret-Token": secret },
        body: JSON.stringify({ message: { message_id, from: { id: 42 }, chat: { id: 42, type: "private" },
          ...(replyTo ? { reply_to_message: { message_id: replyTo } } : {}),
          ...(photo ? { caption: text, photo: [{ file_id: "visual-reference", width: 480, height: 240 }] } : { text }) } }),
      });
      assert.equal(response.status, 200);
      transcript.push({ session, user: text, photo, replyTo });
      const key = digest("telegram:" + message_id);
      return { reply: await until(key, 45_000), result: () => until(digest("result:" + key), 315_000), message_id };
    },
    session: () => worker({ action: "chat_open", session_id: session, create: false }),
    async restart() { await close(); await open(); },
    close,
  };
}

async function checkOverlappingRequests() {
  const chat = await telegram("overlap-uat");
  try {
    const first = await chat.send("Research " + productURL + " and make a five-slide Instagram carousel preview. "
      + "Use the real product name, bottle size and price. Use a festive color palette with rich gold highlights. "
      + "Deliver five distinct slide images in a Yohaku Telegram album.");
    const carousel = (await chat.session()).run_id;
    assert.ok(carousel);
    const second = await chat.send("Separate task, please remake this party invitation as a short animated GIF. "
      + "Use the attached palette. Title: Winter Matcha Night. Add Saturday at 7 p.m., mocktails and matcha, "
      + "and bring a gift wrapped in brown paper. Give me the actual GIF file, with a clear title held on screen.", true);
    const invite = (await chat.session()).run_id;
    assert.ok(invite);
    assert.notEqual(invite, carousel, second.reply.text);
    const running = { carousel: (await worker({ action: "status", run_id: carousel })).phase,
      invitation: (await worker({ action: "status", run_id: invite })).phase };
    assert.match(running.carousel, /^(queued|running)$/, "The fixture needs the first task to still be running");
    assert.match(running.invitation, /^(queued|running)$/);
    await chat.restart();
    const status = await chat.send("Working on this?", false, second.message_id);
    assert.match(status.reply.text, /invit|gif|animation|winter matcha/i);
    assert.doesNotMatch(status.reply.text, /carousel|saffron|bottle/i);
    const gift = await second.result();
    assert.equal(gift.replyTo, second.message_id);
    assert.equal(gift.method, "sendAnimation", gift.text);
    checkAlbum(await first.result(), first.message_id);
    const draft = await chat.send("Quick question only. Would a printed invitation benefit from a QR code? Just your opinion please.");
    assert.equal((await chat.session()).run_id, invite);
    const stale = await chat.send("Working on this?", false, draft.message_id);
    assert.match(stale.reply.text, /haven.t started|no (?:run|job|task)|not (?:yet )?started|wasn.t started|not working|nothing (?:is )?(?:running|in progress)|didn.t start|asked for (?:my |an )?opinion/i);
    assert.doesNotMatch(stale.reply.text, /already (?:sent|finished|ready)|carousel/i);
    return { carousel, invite, running, quotedStatus: status.reply.text, noJobStatus: stale.reply.text };
  } finally {
    await chat.close();
  }
}

if (selection === "--overlap") {
  await scenario("UAT-07", "Overlapping creative jobs, quoted status and automatic delivery", checkOverlappingRequests);
  process.exit(results.every(({ status }) => status === "pass") ? 0 : 1);
}

const casual = await telegram("casual-uat");
const creative = await telegram("carousel-uat");
const memory = await telegram("memory-uat");
const missing = await telegram("missing-reference-uat");
let original;
let memoryId;

function savedMemories() {
  const db = new DatabaseSync(join(state, "memory.sqlite"), { readOnly: true });
  try { return db.prepare("SELECT id, body FROM memory_records").all()
    .map(({ id, body }) => ({ id, message: JSON.parse(body).body }))
    .filter(({ message }) => message.toLowerCase().includes("kageha")); }
  finally { db.close(); }
}
async function saveCarousel(runId, file) {
  const bytes = await worker({ action: "artifact", run_id: runId });
  assert.equal(bytes.subarray(0,5).toString(), "%PDF-");
  writeFileSync(join(output,file), bytes);
  return digest(bytes);
}
function checkAlbum(reply, origin) {
  assert.equal(reply.method, "sendMediaGroup", reply.text);
  assert.equal(reply.pages, 5);
  assert.equal(reply.distinctPages, 5);
  assert.equal(reply.replyTo, origin);
}

try {
  await Promise.all([
    (async () => {
      await scenario("UAT-01", "Natural follow-up without starting a job", async () => {
        const first = await casual.send("Our Kageha shoot has 45 minutes total. Use the first 10 for lighting and the rest for filming. How much time is left? Just minutes, please.");
        assert.match(first.reply.text, /\b35\b|thirty-five/i);
        const next = await casual.send("Actually, save the last 5 minutes for cleanup too. How long do we have to film now? Same format.");
        assert.match(next.reply.text, /\b30\b|thirty/i);
        assert.equal((await casual.session()).run_id, null);
        return next.reply.text;
      });
      await scenario("UAT-02", "Private ad spend and follow-up with real input", async () => {
        const initial = await casual.send("How much did we spend on Instagram ads last month? I need spend split by publisher platform.");
        assert.match(initial.reply.text, /export|report|ads manager|share/i);
        assert.doesNotMatch(initial.reply.text, /(?:CAD|USD|\$)\s*\d/i);
        assert.equal((await casual.session()).run_id, null);
        const next = await casual.send("Here are the actual totals from our report: Instagram CAD 90 and Facebook CAD 30. What’s the combined spend and Instagram’s share?");
        assert.match(next.reply.text, /\b120\b/);
        assert.match(next.reply.text, /75\s*%|75 percent/i);
        assert.equal((await casual.session()).run_id, null);
        return { needed: initial.reply.text, answered: next.reply.text };
      });
    })(),
    (async () => {
      await scenario("UAT-03", "Public research, five-slide album, push after relay restart", async () => {
        const input = await creative.send("Research " + productURL + " and make a five-slide festive Instagram "
          + "carousel for Gen Z. Verify the product name and bottle size on the page, show them on slide 2, and "
          + "finish with a shop CTA. Deliver the actual images as a Telegram album. Save the verified URL and size in sources.txt.");
        assert.match(input.reply.text, /get started/i);
        const first = (await creative.session()).run_id;
        assert.ok(first);
        // The acknowledgment has been delivered. Restart before collecting the outcome.
        assert.equal(posts.has(postKey("carousel-uat", digest("result:" + digest("telegram:" + input.message_id)))), false);
        await creative.restart();
        const notify = await creative.send("Please let me know when you’re ready.");
        assert.match(notify.reply.text, /send|notify|post|already/i);
        assert.doesNotMatch(notify.reply.text, /please check back|you (?:will|need to) check back|can.t send|cannot send/i);
        assert.equal((await creative.session()).run_id, first);
        const album = await input.result();
        checkAlbum(album, input.message_id);
        const fact = readFileSync(join(state, "runs", first, "workspace", "sources.txt"), "utf8");
        assert.match(fact, /bareandfair\.ca\/products\/saffron-turmeric-face-oil/);
        assert.match(fact, /30\s*(ml|mL|milliliters)/i);
        const hash = await saveCarousel(first, "original-carousel.pdf");
        original = { id: first, hash };
        return { notify: notify.reply.text, pages: album.pages, source: fact.trim() };
      });
      await scenario("UAT-04", "Polish an earlier album using a new reference photo", async () => {
        const input = await creative.send("Make the five slides more polished and use this image as a color reference. "
          + "Keep the same product facts and the five-slide format. Work from the earlier album.", true);
        assert.match(input.reply.text, /get started/i);
        const id = (await creative.session()).run_id;
        assert.notEqual(id, original.id);
        checkAlbum(await input.result(), input.message_id);
        const run = await worker({ action: "status", run_id: id });
        assert.equal(run.request.input_run, original.id);
        assert.equal(run.request.reference_images?.length, 1);
        assert.notEqual(await saveCarousel(id, "revised-carousel.pdf"), original.hash);
        return { previous: original.id, revised: id };
      }, original ? undefined : "UAT-03 did not produce the original carousel");
    })(),
    scenario("UAT-05", "Essential reference URL fails and bot asks for a screenshot", async () => {
      const input = await missing.send("Make a graphic matching the exact layout of https://reference.invalid/post.png. "
        + "The reference layout is essential. Try to open it, and if you can’t see the image, ask me for a screenshot.");
      const outcome = await input.result();
      assert.equal(outcome.method, "sendMessage");
      assert.match(outcome.text, /screenshot/i);
      assert.doesNotMatch(outcome.text, /delivery check|^Run [a-f0-9]/i);
      assert.equal(outcome.replyTo, input.message_id);
      const id = (await missing.session()).run_id;
      assert.equal((await worker({ action: "status", run_id: id })).phase, "failed");
      const events = await worker({ action: "events", run_id: id, after: 0 });
      assert.ok(events.some(({ kind }) => kind === "effect_receipt"), "The run did not try a tool");
      return outcome.text;
    }),
    scenario("UAT-06A", "Correct a standing preference in place", async () => {
      await memory.send("Remember this standing preference for Kageha carousels: use “Shop Kageha.ca” as the closing CTA, and skip hashtags.");
      const before = savedMemories();
      assert.equal(before.length, 1);
      assert.match(before[0].message, /shop kageha\.ca/i);
      await memory.send("I changed my mind. For Kageha carousels going forward, the closing CTA should be “Explore Kageha.ca”. Keep the same hashtag rule.");
      const after = savedMemories();
      assert.equal(after.length, 1);
      assert.equal(after[0].id, before[0].id);
      assert.match(after[0].message, /explore kageha\.ca/i);
      assert.match(after[0].message, /no hashtags|without hashtags|skip hashtags|omit hashtags/i);
      memoryId = after[0].id;
      return after[0].message;
    }),
  ]);
  await scenario("UAT-06B", "Recall corrected preference in a new chat after restart", async () => {
    execFileSync("systemctl", ["--user", "restart", unit], { timeout: 30_000 });
    const next = await telegram("new-memory-uat");
    try {
      const reply = await next.send("What closing CTA and hashtag rule did I ask you to use for Kageha carousels?");
      assert.match(reply.reply.text, /explore kageha\.ca/i);
      assert.match(reply.reply.text, /no hashtags|without hashtags|skip hashtags|don.t use hashtags|omit hashtags/i);
      assert.equal((await next.session()).run_id, null);
      return reply.reply.text;
    } finally { await next.close(); }
  }, memoryId ? undefined : "UAT-06A did not save the correction");
} finally {
  await Promise.all([casual.close(), creative.close(), memory.close(), missing.close()]);
}
process.exitCode = results.some(({ status }) => status !== "pass") ? 1 : 0;
