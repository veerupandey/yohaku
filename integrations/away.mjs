import { createHash, randomBytes, timingSafeEqual } from "node:crypto";
import { once } from "node:events";
import { accessSync, closeSync, constants, fstatSync, openSync, readFileSync, statSync, writeFileSync } from "node:fs";
import { createServer } from "node:http";
import { connect, setDefaultAutoSelectFamilyAttemptTimeout } from "node:net";
import { isAbsolute, join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { fileURLToPath } from "node:url";
import { checkGitHubFix, gitHubFixes } from "./github-fix.mjs";
import {
  artifactFormat, attachmentContext, maxTelegramFile, maxTelegramVoiceSeconds, sendTelegramChat,
  synthesizeTelegramVoice, telegramAttachment, transcribeTelegramVoice,
} from "./telegram-chat.mjs";

const channels = ["telegram", "imessage"];
const configuredChannels = (config) => channels.filter((channel) => config[channel]);
const actions = ["continue", "stop"];
const maxBody = 128 * 1024;
const maxWorkerReply = 5 * 1024 * 1024;
const maxWorkerArtifact = 16 * 1024 * 1024;
const active = (run) => ["queued", "running", "needs_review"].includes(run.phase);
const finishedRun = (run) => ["succeeded", "failed", "stopped"].includes(run.phase);
const chatSessionName = /^[A-Za-z0-9_-]{1,48}$/;
const digest = (text) => createHash("sha256").update(text).digest("hex");

function chatError(channel, message) {
  if (channel !== "telegram") return message;
  if (message === "Supply an artifact digest or configure a verifier") {
    return "This bot’s worker needs a result check before it can run that job. Once it’s set up, send me the request again.";
  }
  if (message === "This worker has no isolated network configured") {
    return "This bot’s worker needs website access for that job. Once it’s set up, send me the request again.";
  }
  return message;
}

function reject(status, message) {
  throw Object.assign(new Error(message), { status });
}

function equalSecret(actual, expected) {
  if (typeof actual !== "string" || typeof expected !== "string" || expected.length < 32) return false;
  const bytes = Buffer.from(actual);
  const secret = Buffer.from(expected);
  return bytes.length === secret.length && timingSafeEqual(bytes, secret);
}

async function capBody(request) {
  let size = 0;
  const chunks = [];
  for await (const chunk of request) {
    size += chunk.length;
    if (size > maxBody) reject(413, "Request too large");
    chunks.push(chunk);
  }
  return Buffer.concat(chunks);
}

export function workerClient(socketPath) {
  async function exchange(command, artifact = false, upload) {
    const connection = connect(socketPath);
    connection.setTimeout(8000, () => connection.destroy(new Error("Worker did not respond")));
    try {
      await once(connection, "connect");
      connection.write(JSON.stringify(upload ? { ...command, image_bytes: upload.length } : command) + "\n");
      if (upload) connection.write(upload);
      const header = [];
      let headerBytes = 0;
      let bytes;
      let written = 0;
      for await (let chunk of connection) {
        if (!bytes) {
          const line = chunk.indexOf(10);
          const piece = line < 0 ? chunk : chunk.subarray(0, line);
          headerBytes += piece.length;
          if (headerBytes >= maxWorkerReply) throw new Error("Worker reply exceeded limit");
          header.push(piece);
          if (line < 0) continue;
          const reply = JSON.parse(Buffer.concat(header, headerBytes));
          if (reply.status !== "ok") reject(409, reply.message ?? "Worker rejected the action");
          if (!artifact) return reply.data;
          const size = reply.data;
          if (!Number.isSafeInteger(size) || size < 0 || size > maxWorkerArtifact) {
            throw new Error("Invalid worker artifact size");
          }
          bytes = Buffer.alloc(size);
          header.length = 0;
          chunk = chunk.subarray(line + 1);
        }
        if (written + chunk.length > bytes.length) throw new Error("Worker artifact exceeded its declared size");
        chunk.copy(bytes, written);
        written += chunk.length;
        if (written === bytes.length) return bytes;
      }
      throw new Error("Worker reply was incomplete");
    } finally {
      connection.destroy();
    }
  }

  return async (command, upload) => {
    if (command.action === "artifact") {
      try { return await exchange({ ...command, action: "artifact_raw" }, true); }
      catch (error) {
        if (error.status !== 409 || !error.message.includes("unknown variant `artifact_raw`")) throw error;
      }
    }
    return exchange(command, false, upload);
  };
}

function requestJson(url, body, headers = {}, timeout = 5000) {
  return fetch(url, {
    method: "POST",
    headers: { ...headers, "Content-Type": "application/json" },
    body: JSON.stringify(body),
    redirect: "error",
    signal: AbortSignal.timeout(timeout),
  });
}

function controlOrigin(value) {
  const url = new URL(value);
  if (url.protocol !== "https:" || url.username || url.password || url.pathname !== "/" || url.search || url.hash) {
    throw new Error("The owner control URL must be an HTTPS origin");
  }
  return url;
}

function imessageEndpoint(endpoint) {
  const imessage = new URL(endpoint);
  if (imessage.protocol !== "https:" && !(imessage.protocol === "http:" && imessage.hostname === "127.0.0.1")) {
    throw new Error("Use HTTPS or a loopback iMessage API");
  }
  if (imessage.username || imessage.password || imessage.search || imessage.hash) {
    throw new Error("The iMessage API endpoint must be a clean URL");
  }
  return imessage;
}

function telegramEndpoint(token, method) {
  const telegram = new URL("https://api.telegram.org");
  telegram.pathname = "/bot" + token + "/" + method;
  return telegram;
}

function telegramSendError(runId, reason) {
  console.error("Telegram sendMessage for run %s: %s", runId, reason);
  return new Error("Telegram delivery outcome unavailable");
}

export function transports(config) {
  const imessage = config.imessage && imessageEndpoint(config.imessage.endpoint);
  const telegram = config.telegram && telegramEndpoint(config.telegram.token, "sendMessage");
  const imessageAuth = imessage && { Authorization: "Bearer " + config.imessage.token };
  return {
    telegramTranscribe: config.telegram?.transcription
      ? (bytes) => transcribeTelegramVoice(bytes, config.telegram.transcription) : undefined,
    telegramSpeak: config.telegram?.synthesis
      ? (reply) => synthesizeTelegramVoice(reply, config.telegram.synthesis) : undefined,
    async telegramDownload(attachment) {
      if (attachment.size > maxTelegramFile) return null;
      const response = await requestJson(telegramEndpoint(config.telegram.token, "getFile"), {
        file_id: attachment.id,
      });
      if (response.status === 400) return null;
      if (!response.ok) throw new Error("Telegram file lookup failed");
      const receipt = await response.json();
      const segments = receipt.result?.file_path?.split("/");
      if (receipt.ok !== true || !segments?.length || receipt.result.file_size > maxTelegramFile ||
          segments.some((part) => !part || part === "." || part === "..")) return null;
      const url = new URL("https://api.telegram.org");
      url.pathname = "/file/bot" + config.telegram.token + "/" + segments.map(encodeURIComponent).join("/");
      const file = await fetch(url, { redirect: "error", signal: AbortSignal.timeout(15_000) });
      if (file.status === 404) return null;
      if (!file.ok) throw new Error("Telegram file download failed");
      if (Number(file.headers.get("content-length")) > maxTelegramFile) {
        await file.body.cancel();
        return null;
      }
      const chunks = [];
      let size = 0;
      for await (const chunk of file.body) {
        size += chunk.length;
        if (size > maxTelegramFile) return null;
        chunks.push(chunk);
      }
      return Buffer.concat(chunks, size);
    },
    async telegramUpdates(offset) {
      const response = await requestJson(telegramEndpoint(config.telegram.token, "getUpdates"), {
        offset, allowed_updates: config.chat_session ? ["message", "callback_query"] : ["callback_query"],
        timeout: 25,
      }, {}, 30_000);
      if (!response.ok) throw new Error("Telegram getUpdates returned HTTP " + response.status);
      const receipt = await response.json();
      if (receipt?.ok !== true || !Array.isArray(receipt.result)) throw new Error("Invalid Telegram update response");
      return receipt.result;
    },
    async telegramCallback({ callback_query_id, text }) {
      const response = await requestJson(telegramEndpoint(config.telegram.token, "answerCallbackQuery"), {
        callback_query_id, text,
      });
      // A callback acknowledgment can expire while its durable action remains valid.
      if (!response.ok && response.status !== 400) throw new Error("Telegram callback acknowledgment failed");
    },
    async telegram(grant) {
      const response = await requestJson(telegram, {
        chat_id: config.telegram.chat,
        text: "Yohaku is still running. Continue or Stop this run.",
        reply_markup: { inline_keyboard: [[
          { text: "Continue", callback_data: "continue." + grant.token },
          { text: "Stop", callback_data: "stop." + grant.token },
        ]] },
      }).catch((error) => {
        const code = error.cause?.code;
        const reason = typeof code === "string" && /^[A-Z_]{3,40}$/.test(code) ? code
          : error.name === "TimeoutError" ? "Request timed out" : "Connection failed";
        throw telegramSendError(grant.id, reason);
      });
      if (!response.ok) throw telegramSendError(grant.id, "HTTP " + response.status);
      const receipt = await response.json().catch(() => null);
      if (receipt?.ok !== true) throw telegramSendError(grant.id, "No successful API receipt");
    },
    async imessage(grant, link) {
      const response = await requestJson(new URL("/v1/messages", imessage), {
        text: "Yohaku is still running. Open this link to Continue or Stop.\n" + link,
      }, { ...imessageAuth, "Idempotency-Key": "yohaku-" + grant.token });
      if (!response.ok) throw new Error("iMessage delivery outcome unavailable");
    },
    async chatReply(channel, key, text, file, replyTo) {
      if (channel === "imessage") {
        const response = await requestJson(new URL("/v1/messages", imessage), { text },
          { ...imessageAuth, "Idempotency-Key": "yohaku-chat-" + key });
        if (!response.ok) throw new Error("iMessage delivery outcome unavailable");
      } else {
        return sendTelegramChat((method) => telegramEndpoint(config.telegram.token, method),
          config.telegram.chat, text, file, replyTo);
      }
    },
    imessageInbox(after) {
      const url = new URL("/v1/inbox", imessage);
      url.searchParams.set("after", String(after));
      return readProvider(url, "Personal inbox lookup", imessageAuth);
    },
  };
}

async function readProvider(url, operation, headers) {
  let response;
  try {
    response = await fetch(url, { headers, redirect: "error", signal: AbortSignal.timeout(5000) });
  } catch {
    throw new Error(operation + " was unreachable");
  }
  if (!response.ok) throw new Error(operation + " returned HTTP " + response.status);
  try { return await response.json(); }
  catch { throw new Error(operation + " returned invalid JSON"); }
}

async function checkPairing(config) {
  async function telegram() {
    const webhook = await readProvider(telegramEndpoint(config.telegram.token, "getWebhookInfo"), "Webhook lookup");
    const expectedUrl = config.telegram.polling ? "" : new URL("/telegram", config.public_url).href;
    if (!webhook?.ok || webhook.result?.url !== expectedUrl) {
      if (config.telegram.polling) throw new Error("Clear the existing Telegram webhook before starting polling");
      throw new Error("Registered webhook differs from the configured HTTPS route");
    }
    const updates = webhook.result.allowed_updates;
    if (!config.telegram.polling && updates?.length && !updates.includes("callback_query")) {
      throw new Error("Registered webhook omits callback_query updates");
    }
    if (!config.telegram.polling && config.chat_session && updates?.length && !updates.includes("message")) {
      throw new Error("Registered webhook omits private text messages");
    }
    const endpoint = telegramEndpoint(config.telegram.token, "getChat");
    endpoint.searchParams.set("chat_id", config.telegram.chat);
    const chat = await readProvider(endpoint, "Private chat lookup");
    if (!chat?.ok || chat.result?.type !== "private" || String(chat.result.id) !== String(config.telegram.chat)) {
      throw new Error("Bot could not confirm the configured private chat");
    }
  }

  async function imessage() {
    const endpoint = new URL("/v1/status", imessageEndpoint(config.imessage.endpoint));
    const status = await readProvider(endpoint, "Personal status lookup", { Authorization: "Bearer " + config.imessage.token });
    const age = Date.now() - Date.parse(status?.bridge_last_seen_at);
    if (!Number.isFinite(age) || age < -15_000 || age > 120_000) {
      throw new Error("Personal has no recent paired bridge heartbeat");
    }
  }

  const enabled = configuredChannels(config);
  const verify = { telegram, imessage };
  const checks = await Promise.allSettled(enabled.map((channel) => verify[channel]()));
  return Object.fromEntries(checks.map((check, index) => [enabled[index], check.status === "fulfilled"
    ? { status: "ready" }
    : { status: "unverified", reason: check.reason.message }]));
}

function hasActionChannel(db) {
  return db.prepare("PRAGMA table_info(actions)").all().some(({ name }) => name === "confirmed_channel");
}

function runStatus(config, runId) {
  const db = new DatabaseSync(config.database, { readOnly: true });
  try {
    db.exec("BEGIN");
    const grant = db.prepare("SELECT expires, telegram, imessage FROM grants WHERE id=?").get(runId);
    if (!grant) throw new Error("No away controls are recorded for this run");
    const channel = hasActionChannel(db) ? "a.confirmed_channel" : "NULL";
    const receipts = db.prepare(`SELECT a.action, a.result, ${channel} AS confirmed_via
      FROM actions a JOIN grants g ON g.token=a.token WHERE g.id=? ORDER BY a.action`).all(runId);
    return { run_id: runId, expires_unix_ms: grant.expires,
      delivery: Object.fromEntries(configuredChannels(config).map((channel) => [channel, grant[channel]])),
      actions: receipts.map(({ action, result, confirmed_via }) => ({ action,
        state: result ? "acknowledged" : "pending_confirmation", confirmed_via,
        phase: result ? JSON.parse(result).phase : null,
      })),
    };
  } finally {
    db.close();
  }
}

function phoneChat(config, db, worker, delivery, now, githubClient) {
  if (!config.chat_session) return null;
  const enabled = configuredChannels(config);
  db.exec(`CREATE TABLE IF NOT EXISTS chat_inbox (
    key TEXT PRIMARY KEY, channel TEXT NOT NULL, session TEXT NOT NULL,
    text TEXT NOT NULL, deadline INTEGER NOT NULL, run_id TEXT,
    started INTEGER NOT NULL DEFAULT 0, reply TEXT, state TEXT NOT NULL DEFAULT 'ready'
  );
  CREATE TABLE IF NOT EXISTS chat_cursors (channel TEXT PRIMARY KEY, cursor INTEGER NOT NULL);
  CREATE TABLE IF NOT EXISTS telegram_run_replies (
    key TEXT PRIMARY KEY, run_id TEXT NOT NULL, session TEXT NOT NULL
  );
  CREATE TABLE IF NOT EXISTS telegram_sent_messages (
    message_id INTEGER PRIMARY KEY, key TEXT NOT NULL
  );
  CREATE INDEX IF NOT EXISTS chat_inbox_ready ON chat_inbox(state, channel);
  UPDATE chat_inbox SET state='ready' WHERE channel='imessage' AND state='sending';
  UPDATE chat_inbox SET state='uncertain',text='',reply=NULL WHERE channel='telegram' AND state='sending';`);
  const columns = new Set(db.prepare("PRAGMA table_info(chat_inbox)").all().map(({ name }) => name));
  for (const definition of ["media TEXT", "filename TEXT", "attachment BLOB", "transcript TEXT", "message_id INTEGER", "reply_to INTEGER",
    "retry_at INTEGER NOT NULL DEFAULT 0"]) {
    if (!columns.has(definition.split(" ")[0])) db.exec("ALTER TABLE chat_inbox ADD COLUMN " + definition);
  }
  if (!db.prepare("PRAGMA table_info(telegram_run_replies)").all().some(({ name }) => name === "message_id")) {
    db.exec("ALTER TABLE telegram_run_replies ADD COLUMN message_id INTEGER");
  }
  db.exec(`UPDATE chat_inbox SET media=NULL,filename=NULL,attachment=NULL,transcript=NULL
    WHERE state IN ('sent','uncertain') AND (media IS NOT NULL OR attachment IS NOT NULL OR transcript IS NOT NULL)`);
  const insert = db.prepare("INSERT OR IGNORE INTO chat_inbox (key,channel,session,text,deadline,media,message_id,reply_to) VALUES (?,?,?,?,?,?,?,?)");
  const pending = db.prepare("SELECT * FROM chat_inbox WHERE state='ready' AND reply IS NULL AND channel IN (?,?) ORDER BY rowid LIMIT 32");
  const outbox = db.prepare("SELECT key,text AS request,reply,filename,attachment,media,transcript,retry_at,deadline,message_id,run_id FROM chat_inbox WHERE state='ready' AND channel=? AND reply IS NOT NULL ORDER BY rowid LIMIT 32");
  const setRun = db.prepare("UPDATE chat_inbox SET run_id=? WHERE key=?");
  const started = db.prepare("UPDATE chat_inbox SET started=1 WHERE key=?");
  const saveTranscript = db.prepare("UPDATE chat_inbox SET transcript=? WHERE key=?");
  const saveReply = db.prepare("UPDATE chat_inbox SET reply=?,filename=?,attachment=? WHERE key=? AND reply IS NULL");
  const claim = db.prepare("UPDATE chat_inbox SET state='sending' WHERE key=? AND state='ready'");
  const retry = db.prepare("UPDATE chat_inbox SET state='ready',retry_at=? WHERE key=? AND state='sending'");
  const complete = db.prepare(`UPDATE chat_inbox SET state=?,text='',reply=NULL,media=NULL,filename=NULL,
    attachment=NULL,transcript=NULL WHERE key=? AND state='sending'`);
  const rememberSent = db.prepare("INSERT OR IGNORE INTO telegram_sent_messages VALUES (?,?)");
  const quotedMessage = db.prepare(`SELECT key,run_id,started,message_id,deadline FROM chat_inbox
    WHERE session=?1 AND channel='telegram' AND
      (key=?2 OR key=(SELECT key FROM telegram_sent_messages WHERE message_id=?3)) LIMIT 1`);
  const getCursor = db.prepare("SELECT cursor FROM chat_cursors WHERE channel='imessage'");
  const setCursor = db.prepare("INSERT OR REPLACE INTO chat_cursors VALUES ('imessage',?)");
  const watchRun = db.prepare("INSERT OR IGNORE INTO telegram_run_replies (key,run_id,session,message_id) VALUES (?,?,?,?)");
  const watchedRuns = db.prepare("SELECT key,run_id,session,message_id FROM telegram_run_replies WHERE session=? ORDER BY rowid LIMIT 32");
  const hasDelivery = db.prepare(`SELECT 1 FROM telegram_run_replies WHERE session=?1
    UNION ALL SELECT 1 FROM chat_inbox WHERE channel='telegram' AND session=?1 AND deadline=0 LIMIT 1`);
  const watchedRun = db.prepare("SELECT 1 FROM telegram_run_replies WHERE session=? AND run_id=? LIMIT 1");
  const deliveredRun = db.prepare("SELECT state FROM chat_inbox WHERE channel='telegram' AND session=? AND run_id=? AND deadline=0 ORDER BY rowid DESC LIMIT 1");
  const resultState = db.prepare("SELECT state FROM chat_inbox WHERE key=? AND session=? AND channel='telegram' AND deadline=0");
  const resultReply = db.prepare(`INSERT OR IGNORE INTO chat_inbox (key,channel,session,text,deadline,reply,filename,attachment,run_id,message_id)
    VALUES (?,'telegram',?,'',0,?,?,?,?,?)`);
  const forgetRun = db.prepare("DELETE FROM telegram_run_replies WHERE key=?");
  const github = config.github && gitHubFixes(config.github, db, worker, now, githubClient);
  if (Number.isSafeInteger(config.imessage?.inbox_after) && !getCursor.get()) {
    setCursor.run(config.imessage.inbox_after);
  }

  function enqueue(channel, id, text, media, replyTo = null) {
    const prompt = typeof text === "string" ? text.trim() : "";
    if (!prompt && !media) return;
    const key = digest(channel + ":" + id);
    insert.run(key, channel, config.chat_session, prompt, now() + 300_000,
      media ? JSON.stringify(media) : null, channel === "telegram" ? id : null, replyTo);
  }

  async function inbox() {
    if (!Number.isSafeInteger(config.imessage?.inbox_after)) return;
    const after = getCursor.get().cursor;
    const page = await delivery.imessageInbox(after);
    if (!Array.isArray(page?.messages) || !Number.isSafeInteger(page.next) || page.next < after) {
      throw new Error("Invalid Personal inbox response");
    }
    db.exec("BEGIN IMMEDIATE");
    try {
      let cursor = after;
      for (const message of page.messages) {
        if (!Number.isSafeInteger(message?.sequence) || message.sequence <= cursor ||
            typeof message.id !== "string" || !message.id) {
          throw new Error("Invalid Personal inbox message");
        }
        enqueue("imessage", message.id, message.text);
        cursor = message.sequence;
      }
      if (page.next !== cursor) throw new Error("Invalid Personal inbox cursor");
      setCursor.run(cursor);
      db.exec("COMMIT");
    } catch (error) {
      db.exec("ROLLBACK");
      throw error;
    }
  }

  async function describeResult(run, channel, includeRunId = true) {
    const heading = "Run " + run.id + " · " + (run.phase === "succeeded" ? "verified" : run.phase.replaceAll("_", " "));
    if (run.phase !== "succeeded") {
      const note = ["failed", "needs_review"].includes(run.phase)
        ? await worker({ action: "run_note", run_id: run.id }) : null;
      const reason = channel === "telegram" && note === "The artifact verifier rejected the candidate"
        ? "The file failed its delivery check."
        : note;
      if (channel === "telegram" && !includeRunId && reason) {
        return reason.replace(/^Needs input:\s*/, "");
      }
      return [heading, reason].filter(Boolean).join("\n");
    }
    const artifact = await worker({ action: "artifact", run_id: run.id });
    const bytes = Buffer.isBuffer(artifact) ? artifact : Buffer.from(artifact);
    const retrieve = "Full result: yohaku artifact " + run.id;
    if (channel === "telegram") {
      const { content, file } = artifactFormat(bytes);
      if (file) return { text: includeRunId ? "Here’s the original file."
        : run.request?.input_run ? "Here’s the updated file." : "Here’s the finished file.", file };
      return includeRunId ? heading + "\n\n" + content : content;
    }
    let result;
    try { result = new TextDecoder("utf-8", { fatal: true }).decode(bytes); }
    catch { return heading + "\n" + retrieve; }
    if (!result.trim() || result.includes("\0")) return heading + "\n" + retrieve;
    if (result.length > 3700) {
      result = result.slice(0, 3700).replace(/[\uD800-\uDBFF]$/, "") + "…\n\n" + retrieve;
    }
    return heading + "\n\n" + result;
  }

  async function publishRunResults() {
    if (!config.telegram) return;
    for (const { key, run_id, session, message_id } of watchedRuns.all(config.chat_session)) {
      const run = await worker({ action: "status", run_id });
      if (!finishedRun(run)) continue;
      let reply;
      try { reply = await describeResult(run, "telegram", false); }
      catch (error) {
        if (error.status !== 409) throw error;
        reply = "Run " + run_id + " · " + error.message;
      }
      // Insert the outbox entry before removing the watch. Replays use the same key.
      const { text, file } = typeof reply === "string" ? { text: reply } : reply;
      resultReply.run(key, session, text, file?.filename ?? null, file?.bytes ?? null, run_id, message_id);
      forgetRun.run(key);
    }
  }

  async function downloadAttachment(attachment, deadline) {
    try { return { bytes: await delivery.telegramDownload(attachment) }; }
    catch (error) {
      if (now() < deadline) throw error;
      return { error: "I couldn’t download that attachment. Please try sending it again." };
    }
  }

  async function readVoiceNote(message, attachment) {
    if (message.transcript !== null) return { transcript: message.transcript };
    if (!delivery.telegramTranscribe) return { error: "Voice transcription hasn’t been set up for this chat yet." };
    const tooLong = "Please split that voice note into parts of three minutes or less.";
    if (attachment.duration > maxTelegramVoiceSeconds) return { error: tooLong };
    const { bytes, error } = await downloadAttachment(attachment, message.deadline);
    if (error) return { error };
    if (!bytes) return { error: "I couldn’t open that voice note. Try recording it again." };
    const result = await delivery.telegramTranscribe(bytes);
    if (result.status === "too_long") return { error: tooLong };
    if (result.status === "empty") return { error: "I couldn’t hear any speech. Could you record the note again?" };
    if (result.status !== "ok") return { error: "I couldn’t transcribe that voice note. Could you try sending it again?" };
    const transcript = result.transcript;
    if (Buffer.byteLength(transcript) > 12 * 1024) return { error: tooLong };
    saveTranscript.run(transcript, message.key);
    return { transcript };
  }

  function runRequest(task, deadline, artifactSha256) {
    return { task, input_sha256: digest(task), deadline_unix_ms: deadline,
      max_model_calls: config.run_max_model_calls ?? 20,
      artifact_sha256: artifactSha256, ...(config.run_network ? { network: true } : {}) };
  }

  function watchTelegramResult(message, runId) {
    if (message.channel === "telegram") {
      setRun.run(runId, message.key);
      watchRun.run(digest("result:" + message.key), runId, message.session, message.message_id);
    }
  }

  async function telegramQuote(session, replyTo) {
    const key = digest("telegram:" + replyTo);
    const row = quotedMessage.get(session, key, replyTo);
    const quoted_turn = row?.deadline === 0 && row.message_id
      ? digest("telegram:" + row.message_id) : row?.key ?? key;
    const run_id = row?.run_id ?? github?.runFor(session, quoted_turn);
    if (run_id) return { quoted_turn, run_id };
    if (row?.started) {
      const turn = await worker({ action: "chat_reply", session_id: session, turn_id: quoted_turn });
      if (turn.run_id) return { quoted_turn, run_id: turn.run_id };
    }
    return { quoted_turn };
  }

  async function telegramDelivery(session, replyTo) {
    if (!replyTo && !hasDelivery.get(session)) return { state: "automatic" };
    const current = replyTo ? await telegramQuote(session, replyTo)
      : await worker({ action: "chat_open", session_id: session, create: false });
    const { run_id, quoted_turn } = current;
    const quote = quoted_turn ? { quoted_turn } : {};
    if (!run_id) return { ...quote, state: "automatic" };
    const watched = watchedRun.get(session, run_id);
    if (watched) return { ...quote, run_id, state: "pending" };
    let result = deliveredRun.get(session, run_id);
    if (!result) {
      // Older relays recorded the result under the originating turn's key alone.
      const turn = quoted_turn ?? current.turns?.findLast((turn) => turn.run_id === run_id)?.id;
      if (turn) {
        const key = digest("result:" + turn);
        result = resultState.get(key, session);
        if (result) setRun.run(run_id, key);
      }
    }
    const state = { ready: "pending", sending: "pending", sent: "sent", uncertain: "unconfirmed" }[result?.state];
    return state || quoted_turn ? { ...quote, run_id, state: state ?? "automatic" } : { state: "automatic" };
  }

  async function chatResponse(message, result, voice) {
    const { error, run_id, github_fix } = result;
    if (github_fix) {
      if (message.channel !== "telegram" || !config.telegram?.run_from_chat ||
          !github || github_fix.scope !== github.chatTarget.scope) {
        return "The connected GitHub target changed. Please check the connection before asking for the draft again.";
      }
      return github.start(message.session, message.key, github_fix.task, message.deadline);
    }
    if (run_id) watchTelegramResult(message, run_id);
    const reply = run_id && message.channel === "telegram" ? "I’ll get started and send the result here." : result.reply;
    if (reply && voice && delivery.telegramSpeak) {
      try {
        const bytes = await delivery.telegramSpeak(reply);
        return { text: reply, file: { filename: "reply.ogg", bytes } };
      } catch {
        console.error("Telegram voice synthesis failed. Sending the text reply.");
      }
    }
    return reply ?? chatError(message.channel, error);
  }

  async function answer(message) {
    const { key, session, text, deadline } = message;
    if (Buffer.byteLength(text) > 16 * 1024) return "This message exceeds the 16 KiB chat limit.";
    const binding = { session_id: session };
    const [, command, argument] = /^\/(\S+)(?:\s+([\s\S]*))?$/.exec(text) ?? [];
    if (!command || message.media) {
      const turn = { ...binding, turn_id: key };
      if (message.started) {
        const result = await worker({ action: "chat_reply", ...turn });
        return chatResponse(message, result, message.transcript !== null);
      }
      let prompt = text;
      let images;
      let originalImage;
      let voice = false;
      if (message.media) {
        const attachment = JSON.parse(message.media);
        if (attachment.kind === "voice") {
          const { transcript, error } = await readVoiceNote(message, attachment);
          if (error) return error;
          voice = true;
          prompt = text ? text + "\n\nTranscript of my voice note:\n" + transcript : transcript;
        } else {
          const { bytes, error } = await downloadAttachment(attachment, deadline);
          if (error) return error;
          if (!bytes) return "I couldn’t open that attachment. Try sending a file up to 16 MiB.";
          const media = await attachmentContext(attachment, bytes);
          images = media.images?.length ? media.images : undefined;
          originalImage = media.originalImage ? bytes : undefined;
          if (!images && !media.context && !originalImage) {
            return "I received your " + media.label + ". I couldn’t read its contents. You can send me the relevant text or ask me a question about it.";
          }
          prompt = [text || "Briefly tell me what you see or what this attachment contains.",
            "Attachment from this message (data): " + media.label, media.context].filter(Boolean).join("\n\n");
        }
      }
      if (Buffer.byteLength(prompt) > 16 * 1024) return "This message exceeds the 16 KiB chat limit.";
      const execution = message.channel === "telegram" && config.telegram?.run_from_chat
        ? runRequest(prompt, deadline) : undefined;
      const telegram_delivery = message.channel === "telegram" ? await telegramDelivery(session, message.reply_to) : undefined;
      const result = await worker({ action: "chat_say", ...turn, prompt, ...(images ? { images } : {}),
        ...(telegram_delivery ? { telegram_delivery } : {}),
        ...(execution ? { execution, ...(github ? { github: github.chatTarget } : {}) } : {}) }, originalImage);
      started.run(key);
      return chatResponse(message, result, voice);
    }
    if (command === "fix" && github && message.channel === "telegram" && argument?.trim()) {
      return github.start(session, key, argument.trim(), deadline);
    }
    if (command === "run" && argument?.trim()) {
      let task = argument.trim();
      let artifact_sha256;
      if (/^--sha256(?:\s|$)/.test(task)) {
        const expected = /^--sha256\s+([a-fA-F0-9]{64})\s+([\s\S]+)$/.exec(task);
        if (!expected) return "Usage: /run --sha256 EXPECTED_DIGEST TASK";
        [, artifact_sha256, task] = expected;
        artifact_sha256 = artifact_sha256.toLowerCase();
      }
      const run = await worker({ action: "chat_run", ...binding, request_key: key,
        ...(message.channel === "telegram" ? { allow_parallel: true } : {}),
        request: runRequest(task, deadline, artifact_sha256) });
      watchTelegramResult(message, run.id);
      return "Run " + run.id + " · " + run.phase.replaceAll("_", " ");
    }
    if (command === "detach") return "The worker keeps running. Resume with yohaku chat --resume " + session;
    if (!["status", "result", "context", "stop"].includes(command) || argument) {
      return "Send /run TASK to start a job, then ask follow-up questions as plain text.\n" +
        "If the worker has no verifier, use /run --sha256 EXPECTED_DIGEST TASK.\n/status, /result, /context, /stop, /detach" +
        (github && message.channel === "telegram" ? "\n/fix TASK tests a patch and opens a draft pull request." : "");
    }
    let run_id = message.run_id;
    if (!run_id) {
      if (message.reply_to) {
        ({ run_id } = await telegramQuote(session, message.reply_to));
        if (!run_id) return "There’s no job attached to the message you replied to.";
      } else {
        ({ run_id } = await worker({ action: "chat_open", ...binding, create: false }));
      }
      if (!run_id) return "Chat " + session + " · no run";
      setRun.run(run_id, key);
    }
    if (command === "stop") {
      const publication = github?.stop(run_id);
      if (publication) return publication;
      const run = await worker({ action: "stop", run_id });
      return "Run " + run.id + " · " + run.phase.replaceAll("_", " ");
    }
    const run = await worker({ action: "status", run_id });
    const publication = github?.status(run_id);
    if (command === "result") return publication || describeResult(run, message.channel);
    if (command === "status" && run.phase === "succeeded" && publication) return publication;
    if (command === "context") {
      const request = run.request;
      return [
        "Chat " + session, "Run " + run_id,
        request.repository_revision && "Git revision " + request.repository_revision,
        request.input && "Input snapshot attached",
        request.browser_grant && "Approved browser tab",
        request.network && "Isolated network enabled",
      ].filter(Boolean).join("\n");
    }
    const meter = await worker({ action: "meter", run_id });
    const note = ["failed", "needs_review"].includes(run.phase)
      ? await worker({ action: "run_note", run_id }) : null;
    return [
      "Run " + run.id + " · " + (run.phase === "succeeded" ? "verified" : run.phase.replaceAll("_", " ")),
      "Model calls " + meter.model_calls_used + "/" + meter.model_calls_limit,
      meter.active_specialists > 0 && "Active specialists " + meter.active_specialists,
      "Deadline " + new Date(meter.deadline_unix_ms).toISOString(),
      note,
    ].filter(Boolean).join("\n");
  }

  async function publish() {
    await inbox().catch(() => console.error("Could not poll the paired iMessage inbox"));
    for (const message of pending.all(enabled[0], enabled[1] ?? null)) {
      let reply;
      try { reply = await answer(message); }
      catch (error) {
        // A lost worker response may have changed the session's current run.
        if (error.status !== 409) break;
        if (/already in progress|too many chat replies/i.test(error.message)) continue;
        reply = chatError(message.channel, error.message);
      }
      if (reply == null) continue;
      const { text, file } = typeof reply === "string" ? { text: reply } : reply;
      saveReply.run(text, file?.filename ?? null, file?.bytes ?? null, message.key);
    }
    await publishRunResults().catch(() => console.error("Could not collect Telegram run results"));
    github?.tick((key, session, result) => {
      const original = quotedMessage.get(session, key, null);
      resultReply.run(digest("fix-result:" + key), session, result, null, null,
        github.runFor(session, key), original?.message_id ?? null);
    });
    await Promise.all(enabled.map(async (channel) => {
      for (const { key, request, reply, filename, attachment, media, transcript, retry_at, deadline, message_id, run_id } of outbox.all(channel)) {
        if (retry_at > now()) break;
        if (!claim.run(key).changes) continue;
        try {
          let text = reply.replaceAll("\0", "");
          if (channel === "imessage" && text.length > 15900) {
            text = text.slice(0, 15900).replace(/[\uD800-\uDBFF]$/, "") + "\n\nOpen Yohaku to read the full reply.";
          }
          const file = filename ? { filename, bytes: Buffer.from(attachment) } : undefined;
          if (file && channel === "telegram" && request === "/result") file.original = true;
          const replyTo = (deadline === 0 || run_id ? message_id : null)
            ?? (transcript && media ? JSON.parse(media).message_id : undefined);
          const receipt = await delivery.chatReply(channel, key, text, file, replyTo);
          if (channel === "telegram") {
            for (const message of Array.isArray(receipt) ? receipt : [receipt]) {
              if (Number.isSafeInteger(message?.message_id)) rememberSent.run(message.message_id, key);
            }
          }
          complete.run("sent", key);
        } catch (error) {
          if (channel === "imessage") {
            retry.run(0, key);
          } else {
            const cause = error.telegramStatus ? "HTTP " + error.telegramStatus
              : error.telegramCode ?? (error.name === "TimeoutError" ? "timeout" : "unconfirmed send");
            if (error.retryAfterMs) {
              retry.run(now() + error.retryAfterMs, key);
              console.error("Telegram reply %s deferred: %s", key.slice(0, 12), cause);
            } else {
              // A lost response can follow a successful send. Fence automatic replay.
              complete.run("uncertain", key);
              console.error("Telegram reply %s unconfirmed: %s", key.slice(0, 12), cause);
            }
          }
          break;
        }
      }
    }));
  }

  return { enqueue, publish };
}

export function awayService(config, db, worker, delivery, now = Date.now, githubClient) {
  const publicUrl = config.public_url ? controlOrigin(config.public_url) : null;
  const enabled = configuredChannels(config);
  db.exec("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON;");
  db.exec(`CREATE TABLE IF NOT EXISTS grants (
    id TEXT PRIMARY KEY, token TEXT NOT NULL UNIQUE, expires INTEGER NOT NULL,
    telegram TEXT NOT NULL DEFAULT 'ready', imessage TEXT NOT NULL DEFAULT 'ready'
  );
  CREATE TABLE IF NOT EXISTS actions (
    token TEXT NOT NULL REFERENCES grants(token), action TEXT NOT NULL, result TEXT,
    confirmed_channel TEXT, PRIMARY KEY (token, action)
  );`);
  db.exec("BEGIN IMMEDIATE");
  try {
    if (!hasActionChannel(db)) db.exec("ALTER TABLE actions ADD COLUMN confirmed_channel TEXT");
    db.exec("COMMIT");
  } catch (error) {
    db.exec("ROLLBACK");
    throw error;
  }

  const findRun = db.prepare("SELECT * FROM grants WHERE id=?");
  const findGrant = db.prepare("SELECT * FROM grants WHERE token=?");
  const insertGrant = db.prepare("INSERT OR IGNORE INTO grants (id,token,expires) VALUES (?,?,?)");
  const claims = Object.fromEntries(enabled.map((channel) => [
    channel, db.prepare("UPDATE grants SET " + channel + "='sending' WHERE id=? AND " + channel + "='ready'"),
  ]));
  const complete = Object.fromEntries(enabled.map((channel) => [
    channel, db.prepare("UPDATE grants SET " + channel + "=? WHERE id=?"),
  ]));
  // The iMessage API deduplicates the original message key across restart.
  db.exec("UPDATE grants SET imessage='ready' WHERE imessage='sending';");
  const chat = phoneChat(config, db, worker, delivery, now, githubClient);

  async function publishControls() {
    for (const run of await worker({ action: "pending_reviews" })) {
      if (run.expires <= now()) continue;
      insertGrant.run(run.id, randomBytes(16).toString("base64url"), run.expires);
      const grant = findRun.get(run.id);
      const link = config.imessage ? new URL("/review/" + grant.token, publicUrl).href : undefined;
      await Promise.all(enabled.map(async (channel) => {
        if (!claims[channel].run(run.id).changes) return;
        try {
          await delivery[channel](grant, link);
          complete[channel].run("submitted", run.id);
        } catch {
          // Telegram has no send idempotency key. An uncertain send stays fenced.
          complete[channel].run(channel === "imessage" ? "ready" : "uncertain", run.id);
        }
      }));
    }
  }

  async function publish() {
    const results = await Promise.allSettled([publishControls(), chat?.publish()]);
    const failure = results.find((result) => result.status === "rejected");
    if (failure) throw failure.reason;
  }

  const savedAction = db.prepare("SELECT result FROM actions WHERE token=? AND action=?");
  const confirmAction = db.prepare("UPDATE actions SET result=?, confirmed_channel=? WHERE token=? AND action=? AND result IS NULL");

  async function choose(token, action, channel) {
    const grant = findGrant.get(token);
    if (!grant || grant.expires <= now()) reject(410, "This run control has expired");
    const prior = savedAction.get(token, action);
    if (prior?.result) {
      console.info("Away control replay for run %s: %s via %s", grant.id, action, channel);
      return JSON.parse(prior.result);
    }
    const run = await worker({ action: "status", run_id: grant.id });
    if (!prior && !active(run)) reject(409, "This run is no longer active");
    db.prepare("INSERT OR IGNORE INTO actions (token,action) VALUES (?,?)").run(token, action);
    const request = { action, run_id: grant.id };
    if (action === "continue") request.command_id = "away-" + token;
    const result = await worker(request);
    const outcome = { id: result.id, phase: result.phase };
    if (confirmAction.run(JSON.stringify(outcome), channel, token, action).changes) return outcome;
    return JSON.parse(savedAction.get(token, action).result);
  }

  async function receiveTelegram(incoming) {
    if (!incoming || typeof incoming !== "object" || Array.isArray(incoming)) reject(400, "Invalid Telegram update");
    const callback = incoming.callback_query;
    if (!callback) {
      const message = incoming.message;
      const attachment = chat && message ? telegramAttachment(message) : null;
      if (chat && message && (typeof message.text === "string" || attachment)) {
        if (String(message.from?.id) !== String(config.telegram.owner)
            || String(message.chat?.id) !== String(config.telegram.chat)
            || message.chat?.type !== "private" || message.from?.is_bot
            || !Number.isSafeInteger(message.message_id) || message.message_id < 1) {
          reject(403, "This message is outside the owner conversation");
        }
        const replyTo = message.reply_to_message?.message_id;
        chat.enqueue("telegram", message.message_id, attachment ? message.caption : message.text,
          attachment && { ...attachment, message_id: message.message_id },
          Number.isSafeInteger(replyTo) && replyTo > 0 ? replyTo : null);
      }
      return { ok: true };
    }
    const selected = /^(continue|stop)\.([A-Za-z0-9_-]{22})$/.exec(callback.data ?? "");
    if (String(callback.from?.id) !== String(config.telegram.owner)
        || String(callback.message?.chat?.id) !== String(config.telegram.chat)
        || callback.message?.chat?.type !== "private"
        || !selected || typeof callback.id !== "string") {
      reject(403, "This callback is outside the owner conversation");
    }
    let text;
    try {
      const state = await choose(selected[2], selected[1], "telegram");
      text = state.phase === "stop_requested" ? "Stop requested" : "Run " + state.phase.replaceAll("_", " ");
    } catch (error) {
      if (!error.status) throw error;
      text = error.message;
    }
    return { method: "answerCallbackQuery", callback_query_id: callback.id, text };
  }

  let telegramOffset = config.telegram?.pairing_offset ?? 0;
  async function pollTelegram() {
    const updates = await delivery.telegramUpdates(telegramOffset);
    if (!updates.length) telegramOffset = 0;
    for (const update of updates) {
      if (!Number.isSafeInteger(update?.update_id) || update.update_id < telegramOffset) continue;
      let reply;
      try { reply = await receiveTelegram(update); }
      catch (error) {
        if (error.status !== 400 && error.status !== 403) throw error;
      }
      if (reply?.method === "answerCallbackQuery") await delivery.telegramCallback(reply);
      // Acknowledgment at Telegram follows durable local enqueue or control handling.
      telegramOffset = update.update_id + 1;
    }
  }

  async function route(request) {
    const path = new URL(request.url, publicUrl).pathname;
    if (config.telegram && !config.telegram.polling && path === "/telegram" && request.method === "POST") {
      if (!equalSecret(request.headers["x-telegram-bot-api-secret-token"], config.telegram.webhook_secret)) {
        reject(403, "Unauthorized Telegram webhook");
      }
      let incoming;
      try { incoming = JSON.parse(await capBody(request)); } catch (error) {
        reject(error.status ?? 400, error.status ? error.message : "Invalid Telegram update");
      }
      return { data: await receiveTelegram(incoming) };
    }

    const match = /^\/review\/([A-Za-z0-9_-]{22})(?:\/(continue|stop))?$/.exec(path);
    if (!config.imessage || !match) reject(404, "Unknown route");
    const owner = equalSecret(request.headers["x-yohaku-proxy-secret"], config.proxy_secret)
      && request.headers["x-yohaku-authenticated-owner"] === config.owner;
    if (request.method === "GET" && !match[2]) {
      if (!owner) return { html: "<p>Sign in to view your Yohaku run.</p>" };
      const grant = findGrant.get(match[1]);
      if (!grant || grant.expires <= now()) reject(410, "This run control has expired");
      const run = await worker({ action: "status", run_id: grant.id });
      const buttons = active(run) ? actions.filter((action) => action !== "continue" || run.phase !== "needs_review").map((action) =>
        '<form method="post" action="/review/' + match[1] + '/' + action + '"><button>' +
        (action === "stop" ? "Stop" : "Continue") + "</button></form>").join("") : "";
      return { html: "<h1>Yohaku run</h1><p>" + run.phase.replaceAll("_", " ") + "</p>" + buttons };
    }
    if (request.method === "POST" && match[2]) {
      if (!owner || request.headers.origin !== publicUrl.origin) reject(403, "Unauthorized owner action");
      await capBody(request);
      const outcome = await choose(match[1], match[2], "imessage");
      return { html: "<h1>Yohaku run</h1><p>" + outcome.phase.replaceAll("_", " ") + "</p>" };
    }
    reject(405, "Unsupported method");
  }

  const server = createServer(async (request, response) => {
    try {
      const reply = await route(request);
      response.writeHead(200, {
        "Content-Type": reply.html ? "text/html; charset=utf-8" : "application/json",
        "Cache-Control": "no-store",
        // Keep the form's Origin available without sharing the grant path in the referrer.
        "Referrer-Policy": "strict-origin",
        "Content-Security-Policy": "default-src 'none'; form-action 'self'; frame-ancestors 'none'",
      });
      response.end(reply.html ?? JSON.stringify(reply.data));
    } catch (error) {
      response.writeHead(error.status ?? 500, { "Content-Type": "application/json", "Cache-Control": "no-store" });
      response.end(JSON.stringify({ error: error.status ? error.message : "Yohaku service unavailable" }));
    }
  });
  return { server, publish, pollTelegram };
}

const usesHttp = (config) => Boolean(config.imessage || !config.telegram?.polling);

export async function pairTelegram(path, socket, database, token, {
  worker = workerClient(socket), report = console.log,
  call = async (method, body) => {
    let response;
    try { response = await requestJson(telegramEndpoint(token, method), body, {}, 15_000); }
    catch { throw new Error("Could not connect to Telegram. Check your network and rerun yohaku-telegram."); }
    if (response.status === 409) throw new Error("This bot is already in use. Create a dedicated bot with @BotFather.");
    const data = await response.json();
    if (!response.ok || !data.ok) throw new Error("Telegram rejected the request. Check the BotFather token.");
    return data.result;
  },
} = {}) {
  if (!/^\d+:[A-Za-z0-9_-]+$/.test(token)) throw new Error("Paste the bot token from @BotFather.");
  const webhook = await call("getWebhookInfo", {});
  if (webhook.url) throw new Error("This bot has a webhook. Create a dedicated bot with @BotFather.");
  const bot = await call("getMe", {});
  const code = "/pair " + randomBytes(8).toString("hex");
  report(`Open https://t.me/${bot.username} and send this message within 3 minutes:\n${code}`);
  const deadline = Date.now() + 180_000;
  let offset = 0;
  while (Date.now() < deadline) {
    const updates = await call("getUpdates", { offset, timeout: 8, allowed_updates: ["message"] });
    for (const update of updates) {
      if (!Number.isSafeInteger(update.update_id) || update.update_id < offset) continue;
      offset = update.update_id + 1;
      const message = update.message;
      const owner = message?.from?.id;
      if (message?.text !== code || message.chat?.type !== "private" || message.from?.is_bot ||
          !Number.isSafeInteger(owner) || owner !== message.chat.id) continue;
      const session = await worker({ action: "chat_open", create: true });
      const config = { worker_socket: socket, database, chat_session: session.id,
        telegram: { token, owner, chat: owner, polling: true, pairing_offset: offset, run_from_chat: true } };
      writeFileSync(path, JSON.stringify(config, null, 2) + "\n", { flag: "wx", mode: 0o600 });
      report(`Paired @${bot.username}. Resume this chat in the CLI with: yohaku chat --resume ${session.id}`);
      return;
    }
  }
  throw new Error("Pairing timed out. Rerun yohaku-telegram for a new code.");
}

function readConfig(path) {
  const fd = openSync(path, constants.O_RDONLY | constants.O_NOFOLLOW | constants.O_NONBLOCK);
  let config;
  try {
    const stat = fstatSync(fd);
    if (!stat.isFile() || stat.uid !== process.getuid() || stat.mode & 0o077 || stat.size > 64 * 1024) {
      throw new Error("Use a private away-service configuration file owned by the worker account");
    }
    try { config = JSON.parse(readFileSync(fd, "utf8")); }
    catch { throw new Error("The away-service configuration must be valid JSON"); }
  } finally {
    closeSync(fd);
  }
  if (!config || !configuredChannels(config).length
      || !config.worker_socket || !config.database || config.database === ":memory:") {
    throw new Error("Configure the worker socket, durable database, and at least one phone channel");
  }
  if (config.telegram !== undefined &&
      (!config.telegram?.token || !config.telegram.owner || !config.telegram.chat ||
       (config.telegram.polling !== undefined && typeof config.telegram.polling !== "boolean"))) {
    throw new Error("Configure Telegram's bot token, private owner chat, and optional polling mode");
  }
  const offset = config.telegram?.pairing_offset;
  if (offset !== undefined && (!Number.isSafeInteger(offset) || offset < 0)) {
    throw new Error("Telegram pairing_offset must be a nonnegative integer");
  }
  if (config.telegram && !config.telegram.polling &&
      (typeof config.telegram.webhook_secret !== "string" || config.telegram.webhook_secret.length < 32)) {
    throw new Error("Configure Telegram's webhook secret");
  }
  if (config.telegram?.transcription !== undefined) {
    try {
      const { executable, model } = config.telegram.transcription;
      if (![executable, model].every((path) => typeof path === "string" && isAbsolute(path) && statSync(path).isFile())) {
        throw new Error("Invalid transcription paths");
      }
      accessSync(executable, constants.X_OK);
      accessSync(model, constants.R_OK);
    } catch {
      throw new Error("Set Telegram transcription to absolute paths for an executable whisper-cli and a readable model");
    }
  }
  if (config.telegram?.synthesis !== undefined) {
    try {
      const { environment, model } = config.telegram.synthesis;
      if (typeof environment !== "string" || !isAbsolute(environment) || !statSync(environment).isDirectory() ||
          typeof model !== "string" || !isAbsolute(model) || !statSync(model).isFile() || !statSync(model + ".json").isFile()) {
        throw new Error("Invalid synthesis paths");
      }
      accessSync(join(environment, "bin/python3"), constants.X_OK);
      accessSync(model, constants.R_OK);
      accessSync(model + ".json", constants.R_OK);
    } catch {
      throw new Error("Set Telegram synthesis to absolute paths for a Piper virtual environment and its voice model");
    }
  }
  if (config.imessage !== undefined &&
      (!config.imessage?.token || typeof config.owner !== "string" || !config.owner.trim() ||
       typeof config.proxy_secret !== "string" || config.proxy_secret.length < 32)) {
    throw new Error("Configure the paired iMessage token and authenticated review proxy");
  }
  if (usesHttp(config)) {
    if (!Number.isInteger(config.port) || config.port < 1 || config.port > 65535) throw new Error("Configure the HTTP listener port");
    controlOrigin(config.public_url);
  }
  if (config.chat_session !== undefined &&
      (typeof config.chat_session !== "string" || !chatSessionName.test(config.chat_session))) {
    throw new Error("Set chat_session to the name of an existing Yohaku chat");
  }
  const after = config.imessage?.inbox_after;
  if (after !== undefined && (!config.chat_session || !Number.isSafeInteger(after) || after < 0)) {
    throw new Error("Set chat_session and a nonnegative integer iMessage inbox_after cursor");
  }
  if (config.github !== undefined) checkGitHubFix(config);
  if (config.run_network !== undefined && typeof config.run_network !== "boolean") {
    throw new Error("Set run_network to true or false");
  }
  const modelCalls = config.run_max_model_calls;
  if (modelCalls !== undefined && (!Number.isInteger(modelCalls) || modelCalls < 1 || modelCalls > 0xffffffff)) {
    throw new Error("Set run_max_model_calls to a positive 32-bit integer");
  }
  if (config.telegram?.run_from_chat !== undefined &&
      (typeof config.telegram.run_from_chat !== "boolean" || (config.telegram.run_from_chat && !config.chat_session))) {
    throw new Error("Set telegram.run_from_chat to true or false and configure chat_session to enable it");
  }
  return config;
}

async function main() {
  const args = process.argv.slice(2);
  if (args[0] === "--pair" && args.length === 4) {
    try { await pairTelegram(...args.slice(1), readFileSync(0, "utf8").trim()); }
    catch (error) { console.error(error.message); process.exitCode = 1; }
    return;
  }
  const mode = args[0]?.startsWith("--") ? args[0] : "serve";
  const expected = { serve: 1, "--check-config": 2, "--check-pairing": 2, "--run-status": 3 };
  if (args.length !== expected[mode] || (mode === "--run-status" && !args[1].trim())) {
    throw new Error("Usage: node away.mjs [--check-config | --check-pairing | --run-status RUN_ID] CONFIG.json");
  }
  process.umask(0o077);
  const config = readConfig(args.at(-1));
  config.run_network ??= process.env.YOHAKU_RUN_NETWORK === "true";
  if (mode === "--run-status") {
    console.log(JSON.stringify(runStatus(config, args[1]), null, 2));
    return;
  }
  // Keep each address attempt within the existing overall HTTP request timeout.
  setDefaultAutoSelectFamilyAttemptTimeout(2000);
  const delivery = transports(config);
  if (mode === "--check-config") {
    console.log("The away-service configuration is valid.");
    return;
  }
  if (mode === "--check-pairing") {
    const status = await checkPairing(config);
    console.log(JSON.stringify(status, null, 2));
    if (Object.values(status).some(({ status }) => status !== "ready")) process.exitCode = 1;
    return;
  }
  const db = new DatabaseSync(config.database);
  const service = awayService(config, db, workerClient(config.worker_socket), delivery);
  async function poll() {
    try { await service.publish(); } catch { process.stderr.write("Could not reach Yohaku worker\n"); }
    setTimeout(poll, 2000);
  }
  async function pollTelegram() {
    try { await service.pollTelegram(); }
    catch (error) {
      const status = /^Telegram getUpdates returned HTTP \d{3}$/.test(error.message) ? error.message : "Telegram polling failed";
      console.error(status);
      setTimeout(pollTelegram, 2000);
      return;
    }
    void pollTelegram();
  }
  function start() {
    void poll();
    if (config.telegram?.polling) void pollTelegram();
  }
  if (usesHttp(config)) service.server.listen(config.port, "127.0.0.1", start);
  else start();
}

if (process.argv[1] === fileURLToPath(import.meta.url)) await main();
