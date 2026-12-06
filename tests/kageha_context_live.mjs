// Compare both opt-in context changes against the same live model and source.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { randomBytes } from "node:crypto";
import { once } from "node:events";
import { copyFileSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { setTimeout as delay } from "node:timers/promises";

const [checkoutArg, binaryArg, modelUrl, modelId, focus] = process.argv.slice(2);
assert(checkoutArg && binaryArg && modelUrl && modelId,
  "Pass the Kageha checkout, binary, local chat-completions URL and model ID");
const checkout = resolve(checkoutArg);
const binary = resolve(binaryArg);
const source = "https://example.com/archived-report";
const heading = "Copper Lantern Sample 42";
const scenarios = [
  { id: "heading", request: "Report the exact main heading followed by its source URL." },
  { id: "artifact", request: "Write only the exact main heading followed by a newline to outputs/heading.txt. If file writing is missing, use discover_capabilities to find write_file." },
];
assert(!focus || scenarios.some((scenario) => scenario.id === focus), "Choose heading or artifact");
const root = mkdtempSync(join(tmpdir(), "kageha-context-live-"));
const token = randomBytes(24).toString("hex");
const rows = [];
let calls = [];

const proxy = createServer(async (incoming, outgoing) => {
  try {
    const chunks = [];
    for await (const chunk of incoming) chunks.push(chunk);
    const bytes = Buffer.concat(chunks);
    const body = JSON.parse(bytes);
    assert.equal(incoming.url, "/v1/chat/completions");
    assert.equal(body.model, modelId);
    assert(calls.length < 8, "The live test reached its eight-request ceiling");
    const toolEvidence = (body.messages ?? []).filter((message) => message.role === "tool");
    const entry = { tools: (body.tools ?? []).map((tool) => tool.function.name),
      receivedHeading: JSON.stringify(toolEvidence).includes(heading),
      systemBytes: Buffer.byteLength(JSON.stringify(body.messages.filter((message) => message.role === "system"))) };
    calls.push(entry);
    const selected = Object.fromEntries(["model", "messages", "tools", "tool_choice"]
      .filter((key) => body[key] !== undefined).map((key) => [key, body[key]]));
    const reply = await fetch(modelUrl, { method: "POST", headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ ...selected, temperature: 0, max_tokens: 1024, stream: false }),
      signal: AbortSignal.timeout(45_000) });
    const value = await reply.json();
    entry.usage = value.usage;
    entry.chosen = value.choices?.[0]?.message?.tool_calls?.map((tool) => tool.function.name) ?? [];
    outgoing.writeHead(reply.status, { "Content-Type": "application/json" });
    outgoing.end(JSON.stringify(value));
  } catch (error) {
    outgoing.writeHead(502, { "Content-Type": "application/json" });
    outgoing.end(JSON.stringify({ error: { message: error.message } }));
  }
});
proxy.listen(0, "127.0.0.1");
await once(proxy, "listening");
const catalog = join(root, "models.yaml");
const key = join(root, "credential.key");
const modelEnv = join(root, "model.env");
const resources = join(root, "resources");
mkdirSync(resources);
copyFileSync(join(checkout, "resources", "models.yaml"), join(resources, "models.yaml"));
writeFileSync(key, randomBytes(32), { mode: 0o600 });
writeFileSync(modelEnv, "", { mode: 0o600 });
writeFileSync(catalog, JSON.stringify({
  providers: { "context-fixture": { protocol: "openai_compat", base_url: `http://127.0.0.1:${proxy.address().port}/v1` } },
  models: [{ id: "context-fixture/local", provider: "context-fixture", model: modelId, context_window: 32768, capabilities: ["tool_calling"] }],
  roles: { default: ["context-fixture/local"] },
}));

async function run(mode, scenario) {
  const trial = join(root, mode + "-" + scenario.id);
  const workspace = join(trial, "workspace");
  mkdirSync(workspace, { recursive: true });
  writeFileSync(join(workspace, "source.txt"), `Archived fixture source\nURL: ${source}\n# ${heading}\n`);
  const child = spawn(binary, ["serve", workspace, join(trial, "state"), "127.0.0.1:0"], { env: {
    PATH: "", KAGEHA_CREDENTIAL_KEY_FILE: key, KAGEHA_SERVER_TOKEN: token, KAGEHA_MODELS_FILE: catalog,
    KAGEHA_MODEL_ENV_FILE: modelEnv, KAGEHA_HOME: join(trial, "home"), KAGEHA_RESOURCE_ROOT: resources,
    KAGEHA_CONTEXT_ASSEMBLY: mode === "baseline" ? "" : mode,
  }, stdio: ["ignore", "pipe", "pipe"] });
  const exited = once(child, "exit");
  let log = "";
  for (const stream of [child.stdout, child.stderr]) stream.on("data", (chunk) => { log += chunk; });
  calls = [];
  try {
    let bound;
    for (let retry = 0; retry < 150 && !bound; retry += 1) {
      bound = log.match(/listening on (127\.0\.0\.1:\d+)/)?.[1];
      if (child.exitCode !== null) break;
      if (!bound) await delay(40);
    }
    assert(bound, log);
    async function api(route, body) {
      const response = await fetch(`http://${bound}${route}`, { method: "POST", headers: {
        Authorization: "Bearer " + token, "Content-Type": "application/json",
      }, body: JSON.stringify(body), signal: AbortSignal.timeout(90_000) });
      const result = await response.json();
      assert.equal(response.status, 200, JSON.stringify(result));
      return result;
    }
    const session = (await api("/api/sessions", {})).session_id;
    const answer = await api("/api/chat/send", { session_id: session, client_request_id: scenario.id,
      message: `Search the web for the fixture report. For this offline replay, use only the cached source in source.txt and read it with read_file. ${scenario.request}`,
      model: "context-fixture/local", capability_preferences: { web_search: "auto" },
    });
    let result = answer.message ?? "";
    let artifactStatus;
    if (scenario.id === "artifact") {
      const artifact = await fetch(`http://${bound}/api/sessions/${session}/files/workspace/outputs/heading.txt`, {
        headers: { Authorization: "Bearer " + token }, signal: AbortSignal.timeout(5000),
      });
      artifactStatus = artifact.status;
      result = artifact.ok ? await artifact.text() : "";
    }
    const retrieved = calls.some((call) => call.chosen?.includes("read_file"))
      && calls.some((call) => call.receivedHeading);
    const verified = retrieved && (scenario.id === "artifact" ? result === heading + "\n"
      : result.includes(heading) && result.includes(source));
    const usages = calls.map((call) => call.usage).filter(Boolean);
    const promptTokens = usages.reduce((total, usage) => total + usage.prompt_tokens, 0);
    const cached = usages.map((usage) => usage.prompt_tokens_details?.cached_tokens);
    return { mode, scenario: scenario.id, verified, modelCalls: calls.length, promptTokens,
      firstPromptTokens: usages[0]?.prompt_tokens,
      freshPromptTokens: cached.length && cached.every(Number.isInteger)
        ? promptTokens - cached.reduce((total, count) => total + count, 0) : null,
      completionTokens: usages.reduce((total, usage) => total + usage.completion_tokens, 0),
      systemBytes: calls[0]?.systemBytes, initialTools: calls[0]?.tools.length,
      chosenTools: calls.flatMap((call) => call.chosen ?? []), artifactStatus };
  } finally {
    child.kill("SIGTERM");
    await exited;
  }
}

try {
  for (const scenario of scenarios.filter((item) => !focus || item.id === focus)) {
    for (const mode of ["baseline", "research-prompt", "research-tools"]) {
      const row = await run(mode, scenario);
      rows.push(row);
      process.stderr.write(JSON.stringify(row) + "\n");
    }
  }
  process.stdout.write(JSON.stringify({ model: modelId, source, rows }, null, 2) + "\n");
} finally {
  await new Promise((done) => proxy.close(done));
  rmSync(root, { recursive: true, force: true });
}
