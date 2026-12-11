/**
 * End-to-end test proving the single-binary Yohaku Freehand stack (zero Node.js bridge!):
 *   Mock Telegram Bot API <-> `yohaku serve` (built-in Rust Telegram + loopback TCP daemon)
 *   <-> bash <-> REAL Chrome + Playwright CDP
 *
 * Verifies:
 *   1. Turn 1: Incoming Telegram PDF saved to $YOHAKU_INBOX, typing indicator sent, NO canned ack,
 *      agent launches background Chrome over CDP, fills form, writes a new skill to $YOHAKU_SKILLS,
 *      and pauses for the 8-digit verification code.
 *   2. Turn 2: User replies "12345678" -> agent reconnects to SAME open Chrome tab, confirms form
 *      state survived, submits code, puts receipt.txt in $YOHAKU_OUTBOX, updates $YOHAKU_MEMORY,
 *      and replies in clean Telegram HTML.
 *   3. KV cache stability across Turn 1 rounds + compounding skill appearance in Turn 2's prompt.
 *   4. Blind secret injection + stdout redaction ([REDACTED]).
 */

import test from "node:test";
import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import { createServer } from "node:http";
import { mkdtemp, readFile, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";

const BINARY = resolve("target/debug/yohaku");

function listen(server) {
  return new Promise((r) => server.listen(0, "127.0.0.1", () => r(server.address().port)));
}

async function readBody(req) {
  const chunks = [];
  for await (const c of req) chunks.push(c);
  return Buffer.concat(chunks);
}

test("Single-binary E2E: built-in Telegram + live Chromium CDP persistence + skills + blind secrets + KV cache", async () => {
  const stateDir = await mkdtemp(join(tmpdir(), "yh-e2e-"));
  let daemon = null;

  // Seed one blind secret before starting daemon
  execFileSync(BINARY, ["--state-dir", stateDir, "secret", "set", "demo_pass", "--stdin"], {
    input: "UltraSecret#99",
    env: { ...process.env, YOHAKU_SECRET_BACKEND: "file" },
  });

  // 1. Local verification-form web app
  const formHtml = `<!doctype html><html><body>
    <input id="name" /><input id="code" />
    <button id="submit" onclick="document.getElementById('status').textContent='SUBMITTED:'+document.getElementById('name').value+':'+document.getElementById('code').value">Submit</button>
    <div id="status">WAITING</div>
  </body></html>`;
  const siteServer = createServer((_, res) => {
    res.writeHead(200, { "Content-Type": "text/html" });
    res.end(formHtml);
  });
  const sitePort = await listen(siteServer);

  // 2. Local mock Telegram Bot API (serves getUpdates + records sendMessage/sendDocument/sendChatAction)
  const pendingUpdates = [
    {
      update_id: 1,
      message: {
        message_id: 101,
        from: { id: 42, is_bot: false },
        chat: { id: 42, type: "private" },
        caption: "Audit bareandfair.ca with my attached launch brief",
        document: { file_id: "file_brief_1", file_name: "launch-brief.pdf", mime_type: "application/pdf", file_size: 24 },
      },
    },
  ];
  const tgCalls = [];
  let turn2Queued = false;
  let resolveDone;
  const donePromise = new Promise((r) => { resolveDone = r; });

  const tgServer = createServer(async (req, res) => {
    const body = await readBody(req);
    const url = req.url || "";
    if (url.startsWith("/file/bot")) {
      res.writeHead(200, { "Content-Type": "application/pdf" });
      res.end(Buffer.from("%PDF-1.4\nSample Launch Brief\n"));
      return;
    }
    const method = url.split("/").pop();
    const isJson = (req.headers["content-type"] || "").includes("application/json");
    const parsed = isJson ? JSON.parse(body.toString("utf8")) : { multipart: body.toString("utf8") };
    if (method !== "getUpdates") tgCalls.push({ method, body: parsed });

    res.writeHead(200, { "Content-Type": "application/json" });
    if (method === "getUpdates") {
      if (pendingUpdates.length > 0) {
        res.end(JSON.stringify({ ok: true, result: pendingUpdates.splice(0) }));
      } else {
        setTimeout(() => res.end(JSON.stringify({ ok: true, result: [] })), 120);
      }
      return;
    }
    if (method === "getFile") {
      res.end(JSON.stringify({ ok: true, result: { file_path: "docs/launch-brief.pdf" } }));
      return;
    }
    res.end(JSON.stringify({ ok: true, result: { message_id: tgCalls.length } }));

    // Trigger Turn 2 as soon as Turn 1's final reply arrives (skip mid-turn notify!)
    const sentMsgs = tgCalls.filter((c) => c.method === "sendMessage");
    if (sentMsgs.some((m) => m.body.text.includes("Kageha")) && !turn2Queued) {
      turn2Queued = true;
      pendingUpdates.push({
        update_id: 2,
        message: {
          message_id: 102,
          from: { id: 42, is_bot: false },
          chat: { id: 42, type: "private" },
          text: "12345678",
          reply_to_message: { text: sentMsgs.at(-1).body.text },
        },
      });
    }
    if (tgCalls.some((c) => c.method === "sendDocument") && sentMsgs.some((m) => m.body.text.includes("Scheduled check complete"))) {
      resolveDone();
    }
  });
  const tgPort = await listen(tgServer);

  // 3. Local mock OpenAI-compatible LLM server
  let llmStep = 0;
  const capturedSystems = [];
  const capturedToolOutputs = [];
  const llmServer = createServer(async (req, res) => {
    const reqJson = JSON.parse((await readBody(req)).toString("utf8"));
    capturedSystems.push(reqJson.messages[0]?.content || "");
    const lastMsg = reqJson.messages.at(-1);
    if (lastMsg?.role === "tool") capturedToolOutputs.push(lastMsg.content);

    llmStep++;
    let message;
    if (llmStep === 1) {
      const script = `
set -e
test -z "$TELEGRAM_BOT_TOKEN"
"${BINARY}" react "👨‍💻"
"${BINARY}" notify "Working on your **storefront audit** now..."
"${BINARY}" schedule add --id "followup-1" --in 1s "Check status"
ls "$YOHAKU_INBOX"
echo "SIGNED_IN_CDP=$YOHAKU_CHROME_CDP_URL"
test "$YOHAKU_SECRET_DEMO_PASS" = "UltraSecret#99" && echo "SECRET_CHECK=ok leaked=$YOHAKU_SECRET_DEMO_PASS"
CHROME="/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"
PORT=$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()')
echo "$PORT" > cdp_port.txt
nohup "$CHROME" --headless=new --no-first-run --disable-gpu --remote-debugging-port="$PORT" --user-data-dir="$PWD/chrome-profile" about:blank </dev/null >/tmp/yh-e2e-chrome.log 2>&1 &
echo $! > chrome.pid
python3 - <<'PY'
import time, urllib.request
from playwright.sync_api import sync_playwright
port = open("cdp_port.txt").read().strip()
for _ in range(50):
    try:
        urllib.request.urlopen(f"http://127.0.0.1:{port}/json/version", timeout=0.5)
        break
    except Exception:
        time.sleep(0.1)
with sync_playwright() as p:
    b = p.chromium.connect_over_cdp(f"http://127.0.0.1:{port}")
    page = b.contexts[0].pages[0]
    page.goto("http://127.0.0.1:${sitePort}/")
    page.fill("#name", "Ada Lovelace")
    print("TURN1_FILLED=" + page.input_value("#name"))
    b.close()
PY
echo "# Site Audit" > "$YOHAKU_SKILLS/site-audit.md"
`;
      message = {
        role: "assistant",
        content: null,
        tool_calls: [{ id: "call_1", type: "function", function: { name: "bash", arguments: JSON.stringify({ command: script, timeout_s: 30 }) } }],
      };
    } else if (llmStep === 2) {
      message = { role: "assistant", content: "Updated **Kageha** form and kept tab open. Reply with the 8-digit verification code." };
    } else if (llmStep === 3) {
      const script = `
set -e
python3 - <<'PY'
from playwright.sync_api import sync_playwright
port = open("cdp_port.txt").read().strip()
with sync_playwright() as p:
    b = p.chromium.connect_over_cdp(f"http://127.0.0.1:{port}")
    page = b.contexts[0].pages[0]
    assert page.input_value("#name") == "Ada Lovelace"
    page.fill("#code", "12345678")
    page.click("#submit")
    status = page.text_content("#status")
    print("TURN2_STATUS=" + status)
    open("receipt.txt", "w").write(status + "\\n")
    b.close()
PY
cp receipt.txt "$YOHAKU_OUTBOX/receipt.txt"
echo "- Kageha submitted with 12345678" >> "$YOHAKU_MEMORY"
kill "$(cat chrome.pid)" 2>/dev/null || true
`;
      message = {
        role: "assistant",
        content: null,
        tool_calls: [{ id: "call_2", type: "function", function: { name: "bash", arguments: JSON.stringify({ command: script, timeout_s: 30 }) } }],
      };
    } else if (llmStep === 4) {
      message = { role: "assistant", content: "Done — entered **12345678** into the open tab and submitted. Receipt attached." };
    } else {
      message = { role: "assistant", content: "Scheduled check complete!" };
    }

    res.writeHead(200, { "Content-Type": "application/json" });
    res.end(
      JSON.stringify({
        choices: [{ message }],
        usage: { prompt_tokens: 400, completion_tokens: 60, prompt_tokens_details: { cached_tokens: 200 } },
      })
    );
  });
  const llmPort = await listen(llmServer);

  try {
    daemon = spawn(
      BINARY,
      [
        "--state-dir", stateDir,
        "--chrome-cdp", "ws://127.0.0.1:9222/devtools/browser/test-signed-in",
        "serve",
      ],
      {
        env: {
          ...process.env,
          YOHAKU_CONFIG_DIR: stateDir,
          YOHAKU_SECRET_BACKEND: "file",
          YOHAKU_SCHEDULE_POLL_MS: "250",
          OPENAI_BASE_URL: `http://127.0.0.1:${llmPort}/v1`,
          OPENAI_MODEL: "mock-frontier",
          TELEGRAM_BOT_TOKEN: "TEST_TOKEN",
          TELEGRAM_OWNER_ID: "42",
          TELEGRAM_API_BASE: `http://127.0.0.1:${tgPort}`,
          YOHAKU_TELEGRAM_SESSION: "kageha-e2e",
        },
        stdio: ["ignore", "pipe", "pipe"],
      }
    );

    await Promise.race([
      donePromise,
      new Promise((_, reject) => {
        const t = setTimeout(() => reject(new Error("E2E timed out after 30s")), 30_000);
        t.unref();
      }),
    ]);

    const sentMsgs = tgCalls.filter((c) => c.method === "sendMessage");
    assert.ok(sentMsgs.length >= 4, `expected notify + turn1 + turn2 + scheduled reply, got ${sentMsgs.length}`);
    assert.ok(sentMsgs.some((m) => m.body.parse_mode === "HTML" && /Working on your <b>storefront audit<\/b>/.test(m.body.text)));
    assert.ok(sentMsgs.some((m) => /<b>Kageha<\/b>/.test(m.body.text)));
    assert.ok(!sentMsgs.some((m) => m.body.text.includes("get started")), "No canned ack");
    assert.ok(sentMsgs.some((m) => /<b>12345678<\/b>/.test(m.body.text)));
    assert.ok(sentMsgs.some((m) => m.body.text.includes("Scheduled check complete!")));
    assert.ok(tgCalls.some((c) => c.method === "sendChatAction" && c.body.action === "typing"));

    const docCalls = tgCalls.filter((c) => c.method === "sendDocument");
    assert.equal(docCalls.length, 1);
    assert.match(docCalls[0].body.multipart, /SUBMITTED:Ada Lovelace:12345678/);

    // Native Telegram reaction triggered by the agent via `yohaku react 👨‍💻`!
    const reactCalls = tgCalls.filter((c) => c.method === "setMessageReaction");
    assert.ok(reactCalls.length >= 1, `expected agent reaction, got ${reactCalls.length}`);
    assert.ok(
      reactCalls.some((c) => c.body.message_id === 101 && c.body.reaction?.[0]?.emoji === "👨‍💻"),
      `expected agent reaction 👨‍💻 on msg 101, got ${JSON.stringify(reactCalls)}`
    );

    // Blind secret injected & redacted from output!
    assert.match(capturedToolOutputs[0], /SECRET_CHECK=ok leaked=\[REDACTED\]/);
    assert.ok(!capturedToolOutputs[0].includes("UltraSecret#99"));
    assert.match(capturedToolOutputs[0], /TURN1_FILLED=Ada Lovelace/);
    assert.match(capturedToolOutputs[1], /TURN2_STATUS=SUBMITTED:Ada Lovelace:12345678/);

    // Frozen per-turn KV cache stability + Turn 2 skill compounding!
    assert.equal(capturedSystems[0], capturedSystems[1]);
    assert.ok(capturedSystems[0].includes("YOHAKU_SECRET_DEMO_PASS"));
    assert.ok(!capturedSystems[0].includes("UltraSecret#99"));
    assert.ok(capturedSystems[2].includes("site-audit.md"));

    // Persisted memory & history (2 user turns + 1 scheduled turn = 10 msgs)
    const sessionDir = join(stateDir, "sessions", "kageha-e2e");
    assert.match(await readFile(join(sessionDir, "memory.md"), "utf8"), /Kageha submitted with 12345678/);
    const history = JSON.parse(await readFile(join(sessionDir, "history.json"), "utf8"));
    assert.equal(history.length, 10);
  } finally {
    if (daemon) daemon.kill("SIGTERM");
    siteServer.close();
    tgServer.close();
    llmServer.close();
    await rm(stateDir, { recursive: true, force: true });
  }
});
