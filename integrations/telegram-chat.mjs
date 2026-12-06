import { execFile } from "node:child_process";
import { mkdtemp, readFile, rm, stat, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { promisify } from "node:util";

export const maxTelegramFile = 16 * 1024 * 1024;
export const maxTelegramVoiceSeconds = 180;
const exec = promisify(execFile);
const decoder = new TextDecoder("utf-8", { fatal: true });

function readableJson(source) {
  let value;
  try { value = JSON.parse(source); }
  catch { return null; }
  if (!value || typeof value !== "object") return null;

  const label = (key) => {
    const name = key.replace(/([a-z\d])([A-Z])/g, "$1 $2").replace(/[_-]+/g, " ");
    return name.charAt(0).toUpperCase() + name.slice(1);
  };
  function lines(item, depth) {
    const indent = "  ".repeat(depth);
    if (depth > 6) return [indent + "…"];
    return Object.entries(item).flatMap(([key, value], index) => {
      if (index >= 30) return index === 30 ? [indent + "…"] : [];
      const prefix = indent + (Array.isArray(item) ? "•" : label(key));
      if (value && typeof value === "object") return [prefix, ...lines(value, depth + 1)];
      const detail = value == null ? "—" : String(value);
      return [prefix + (Array.isArray(item) ? " " : ": ") + detail];
    });
  }
  return lines(value, 0).join("\n");
}

/** Convert chat Markdown into Telegram text and explicit UTF-16 entities. */
export function telegramText(source, limit = 4096) {
  const input = source.replaceAll("\0", "").replaceAll("\r\n", "\n").trim();
  const structured = readableJson(input);
  const entities = [];
  let text = "";

  function entity(type, append, extra = {}) {
    const offset = text.length;
    append();
    if (text.length > offset) entities.push({ type, offset, length: text.length - offset, ...extra });
  }

  function inline(line, depth = 0) {
    if (depth >= 4) { text += line; return; }
    const tokens = /\\([\\`*_~[\]])|`([^`\n]+)`|!?\[([^\]\n]+)\]\((https?:\/\/[^)\s]+)\)|(\*\*\*|___|\*\*|__|~~)(?=\S)(.+?)\5|(?<!\w)(\*|_)(?=\S)(.+?)\7(?!\w)/g;
    let from = 0;
    for (const match of line.matchAll(tokens)) {
      text += line.slice(from, match.index);
      const [raw, escaped, code, label, url, marker, marked, emphasis, italic] = match;
      if (escaped) text += escaped;
      else if (code) entity("code", () => { text += code; });
      else if (url) {
        const target = URL.parse(url);
        if (target && !target.username && !target.password) {
          entity("text_link", () => inline(label, depth + 1), { url: target.href });
        } else inline(label, depth + 1);
      }
      else entity(marker === "~~" ? "strikethrough" : emphasis ? "italic" : "bold",
        () => inline(marked ?? italic, depth + 1));
      from = match.index + raw.length;
    }
    text += line.slice(from);
  }

  if (structured !== null) text = structured;
  else {
    const lines = input.split("\n");
    const cells = (line) => line.trim().replace(/^\||\|$/g, "").split(/(?<!\\)\|/).map((cell) => cell.trim());
    for (let index = 0; index < lines.length; index++) {
      if (index) text += "\n";
      const line = lines[index];
      const opening = /^\s*(```+|~~~+)\s*([a-z\d_+.-]*)\s*$/i.exec(line);
      if (opening) {
        const [, fence, language] = opening;
        const body = [];
        while (++index < lines.length && lines[index].trim() !== fence) body.push(lines[index]);
        const code = body.join("\n");
        const data = (!language || language.toLowerCase() === "json") && readableJson(code);
        if (data) text += data;
        else if (code) entity("pre", () => { text += code; }, language ? { language } : {});
        continue;
      }
      if (line.includes("|") && lines[index + 1]?.includes("|") &&
          cells(lines[index + 1]).every((cell) => /^:?-{3,}:?$/.test(cell))) {
        const headings = cells(line);
        let rows = 0;
        index++;
        while (lines[index + 1]?.includes("|") && cells(lines[index + 1]).length === headings.length) {
          const [name, ...values] = cells(lines[++index]);
          if (rows++) text += "\n";
          entity("bold", () => inline(name));
          for (const [column, value] of values.entries()) {
            text += "\n";
            inline(headings[column + 1] + ": " + value);
          }
        }
        continue;
      }
      const heading = /^\s*#{1,6}\s+(.+?)(?:\s+#+)?$/.exec(line);
      const data = /^[{[]/.test(line.trim()) ? readableJson(line) : null;
      if (data !== null) text += data;
      else if (heading) entity("bold", () => inline(heading[1]));
      else inline(line.replace(/^(\s*)[-*+]\s+/, "$1• ").replace(/^>\s?/, "")
        .replace(/^(\s*•\s+)\[([ xX])\]\s+/, (_, list, checked) => list + (checked === " " ? "☐ " : "☑ ")));
    }
  }
  if (!text.trim()) text = "I didn’t have any text to send.";
  if (text.length > limit) {
    text = text.slice(0, limit - 1).replace(/[\uD800-\uDBFF]$/, "") + "…";
  }
  const code = entities.filter(({ type }) => type === "code" || type === "pre");
  return {
    text,
    entities: entities.filter(({ offset, length }) => offset + length <= text.length)
      .filter((entry) => code.includes(entry) || code.every(({ offset, length }) =>
        entry.offset >= offset + length || offset >= entry.offset + entry.length))
      .sort((a, b) => a.offset - b.offset || b.length - a.length),
  };
}

export function telegramAttachment(message) {
  const photo = message.photo?.at?.(-1);
  const fields = { photo, animation: message.animation, video: message.video, video_note: message.video_note,
    audio: message.audio, voice: message.voice, document: message.document };
  for (const [kind, file] of Object.entries(fields)) {
    if (typeof file?.file_id !== "string" || !file.file_id) continue;
    const filename = typeof file.file_name === "string"
      ? file.file_name.replace(/[\x00-\x1F\x7F/\\]/g, " ").trim().slice(0, 180) : "";
    return { kind, id: file.file_id, size: file.file_size, duration: file.duration, filename, mime: file.mime_type };
  }
  return null;
}

function startsWith(bytes, signature) {
  return bytes.subarray(0, signature.length).equals(Buffer.from(signature));
}

function mediaType(bytes, filename = "") {
  if (startsWith(bytes, [255, 216, 255])) return ["photo", "jpg", "image/jpeg"];
  if (startsWith(bytes, [137, 80, 78, 71, 13, 10, 26, 10])) return ["photo", "png", "image/png"];
  if (startsWith(bytes, "GIF87a") || startsWith(bytes, "GIF89a")) return ["animation", "gif", "image/gif"];
  if (startsWith(bytes, "%PDF-")) return ["document", "pdf", "application/pdf"];
  if (bytes.subarray(4, 8).toString() === "ftyp") {
    return /^(M4A |M4B )/.test(bytes.subarray(8, 12).toString()) || /\.m4a$/i.test(filename)
      ? ["audio", "m4a", "audio/mp4"] : ["video", "mp4", "video/mp4"];
  }
  if (startsWith(bytes, "OggS")) {
    return bytes.subarray(0, 96).includes("OpusHead") ? ["voice", "ogg", "audio/ogg"] : ["document", "ogg", "audio/ogg"];
  }
  if (startsWith(bytes, "ID3") || /\.mp3$/i.test(filename)) return ["audio", "mp3", "audio/mpeg"];
  if (startsWith(bytes, "RIFF") && bytes.subarray(8, 12).toString() === "WAVE") {
    return ["document", "wav", "audio/wav"];
  }
  if (startsWith(bytes, "RIFF") && bytes.subarray(8, 12).toString() === "WEBP") {
    return ["document", "webp", "image/webp"];
  }
  if (startsWith(bytes, [0x1a, 0x45, 0xdf, 0xa3])) return ["document", "webm", "video/webm"];
  if (startsWith(bytes, [80, 75, 3, 4])) {
    const sheets = { "word/": "docx", "xl/": "xlsx", "ppt/": "pptx" };
    const extension = Object.keys(sheets).find((prefix) => bytes.includes(prefix));
    return ["document", sheets[extension] ?? "zip", "application/zip"];
  }
  return null;
}

export function artifactFormat(bytes) {
  const media = mediaType(bytes);
  if (media) return { file: { filename: "result." + media[1], bytes }, content: null };
  let content;
  try { content = decoder.decode(bytes); } catch { content = ""; }
  if (!content.trim() || /[\x00-\x08\x0B\x0C\x0E-\x1F]/.test(content)) {
    return { file: { filename: "result.bin", bytes }, content: null };
  }
  if (readableJson(content.trim()) !== null) {
    return { file: { filename: "result.json", bytes }, content: null };
  }
  const rows = content.trim().split(/\r?\n/);
  const firstColumns = rows[0].split(",").length;
  if (rows.length > 1 && firstColumns > 1 && rows.every((row) => row.split(",").length === firstColumns)) {
    return { file: { filename: "result.csv", bytes }, content: null };
  }
  return { content, file: content.length > 3700 ? { filename: "result.txt", bytes } : null };
}

const telegramMediaMethods = { photo: "sendPhoto", video: "sendVideo", voice: "sendVoice",
  animation: "sendAnimation", audio: "sendAudio", document: "sendDocument" };

function telegramSendFailure(status, message) {
  const error = new Error(status ? `${message} (HTTP ${status})` : message);
  if (status) error.telegramStatus = status;
  return error;
}

export async function sendTelegramChat(endpoint, chatId, text, file, replyTo) {
  const replyParameters = Number.isSafeInteger(replyTo) && replyTo > 0
    ? { message_id: replyTo, allow_sending_without_reply: true } : undefined;
  async function send(method, body, headers) {
    let response;
    try {
      response = await fetch(endpoint(method), {
        method: "POST", headers, body, redirect: "error", signal: AbortSignal.timeout(file ? 30_000 : 6000),
      });
    } catch (error) {
      const code = error.cause?.code;
      // These failures happen before an HTTP request can be sent.
      if (["EAI_AGAIN", "ENOTFOUND", "ECONNREFUSED", "UND_ERR_CONNECT_TIMEOUT"].includes(code)) {
        throw Object.assign(new Error("Could not connect to Telegram"), { retryAfterMs: 5000, telegramCode: code });
      }
      throw error;
    }
    if (response.status === 429) {
      const seconds = (await response.json().catch(() => null))?.parameters?.retry_after;
      const retryAfterMs = Number.isSafeInteger(seconds * 1000) && Number.isInteger(seconds)
        ? Math.max(1000, seconds * 1000) : 5000;
      throw Object.assign(telegramSendFailure(429, "Telegram rate limit"), { retryAfterMs });
    }
    if (!response.ok) return { status: response.status };
    const receipt = await response.json();
    if (receipt?.ok !== true) throw new Error("Telegram did not confirm delivery");
    return receipt.result;
  }

  if (!file) {
    const formatted = telegramText(text);
    const body = { chat_id: chatId, ...formatted, reply_parameters: replyParameters,
      link_preview_options: { is_disabled: true } };
    const headers = { "Content-Type": "application/json" };
    let result = await send("sendMessage", JSON.stringify(body), headers);
    if (result?.status === 400 && formatted.entities.length) {
      result = await send("sendMessage", JSON.stringify({ ...body, entities: [] }), headers);
    }
    if (!result || result.status) throw telegramSendFailure(result?.status, "Telegram rejected the message");
    return result;
  }

  const [kind, extension, mime] = mediaType(file.bytes, file.filename) ??
    ["document", "", ({ json: "application/json", csv: "text/csv", txt: "text/plain" })[file.filename.split(".").at(-1)] ??
      "application/octet-stream"];
  if (!file.original && extension === "pdf") {
    const pages = await carouselPages(file.bytes);
    if (pages) {
      const caption = telegramText(text + "\n\nReply with /result for the original PDF.", 1024);
      const form = new FormData();
      form.set("chat_id", String(chatId));
      if (replyParameters) form.set("reply_parameters", JSON.stringify(replyParameters));
      const media = pages.map((bytes, i) => {
        const field = `slide${i + 1}`;
        form.set(field, new Blob([bytes], { type: "image/jpeg" }), `${field}.jpg`);
        return { type: "photo", media: "attach://" + field,
          ...(i === 0 ? { caption: caption.text, caption_entities: caption.entities } : {}) };
      });
      form.set("media", JSON.stringify(media));
      const receipt = await send("sendMediaGroup", form);
      if (Array.isArray(receipt) && receipt.length === pages.length) return receipt;
      if (receipt?.status !== 400) throw telegramSendFailure(receipt?.status, "Telegram did not confirm the full carousel");
      console.error("Telegram rejected the carousel preview; sending its original PDF.");
    }
  }
  async function upload(field) {
    const preview = ["photo", "animation", "video"].includes(field);
    const caption = telegramText(preview ? text + "\n\nReply with /result for the original file." : text, 1024);
    const form = new FormData();
    form.set("chat_id", String(chatId));
    form.set(field, new Blob([file.bytes], { type: mime }), file.filename);
    form.set("caption", caption.text);
    if (caption.entities.length) form.set("caption_entities", JSON.stringify(caption.entities));
    if (replyParameters) form.set("reply_parameters", JSON.stringify(replyParameters));
    if (file.original) form.set("disable_content_type_detection", "true");
    if (field === "video") form.set("supports_streaming", "true");
    return send(telegramMediaMethods[field], form);
  }
  const field = file.original ? "document" : kind;
  let result = await upload(field);
  if (field !== "document" && [400, 413].includes(result?.status)) result = await upload("document");
  if (!result || result.status) throw telegramSendFailure(result?.status, "Telegram rejected the attachment");
  return result;
}

function clipAttachmentText(value) {
  return value.slice(0, 2600).replace(/[\uD800-\uDBFF]$/, "").trim();
}

async function runMediaTool(dir, executable, args, { mounts = [], timeout = 10_000, maxBuffer = 1024 * 1024 } = {}) {
  const output = await exec("/usr/bin/bwrap", [
    "--unshare-all", "--die-with-parent", "--new-session", "--clearenv",
    "--ro-bind", "/usr", "/usr", "--ro-bind-try", "/lib", "/lib", "--ro-bind-try", "/lib64", "/lib64",
    "--ro-bind-try", "/etc/ld.so.cache", "/etc/ld.so.cache", "--ro-bind-try", "/etc/alternatives", "/etc/alternatives",
    "--dev", "/dev", "--proc", "/proc", "--tmpfs", "/tmp", "--setenv", "HOME", "/tmp",
    "--ro-bind", dir, "/input", ...mounts, "--chdir", "/tmp", "--", executable, ...args,
  ], { timeout, maxBuffer, encoding: "buffer" });
  return output.stdout;
}

function convertMedia(dir, name, args) {
  return runMediaTool(dir, "/usr/bin/" + name, args);
}

async function carouselPages(bytes) {
  const dir = await mkdtemp(join(tmpdir(), "yohaku-carousel-"));
  try {
    await writeFile(join(dir, "carousel.pdf"), bytes, { mode: 0o600 });
    const info = (await convertMedia(dir, "pdfinfo", ["/input/carousel.pdf"])).toString("utf8");
    const count = Number([...info.matchAll(/^Pages:[ \t]+(\d+)$/gm)].at(-1)?.[1]);
    if (!/^Subject:[ \t]+Yohaku image carousel$/m.test(info) || !(count >= 2 && count <= 10)) {
      return null;
    }
    await runMediaTool(dir, "/usr/bin/pdftoppm", [
      "-f", "1", "-l", String(count), "-scale-to", "1800", "-jpeg", "-jpegopt", "quality=97,optimize=y",
      "/input/carousel.pdf", "/output/slide",
    ], { mounts: ["--bind", dir, "/output"] });
    const width = String(count).length;
    const pages = await Promise.all(Array.from({ length: count }, (_, i) =>
      readFile(join(dir, `slide-${String(i + 1).padStart(width, "0")}.jpg`))));
    return pages.every((page) => startsWith(page, [255, 216, 255])) ? pages : null;
  } catch {
    // Rendering is local and precedes delivery. A verified PDF is still usable.
    return null;
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
}

export async function transcribeTelegramVoice(bytes, { executable, model }) {
  const dir = await mkdtemp(join(tmpdir(), "yohaku-voice-"));
  try {
    await writeFile(join(dir, "voice"), bytes, { mode: 0o600 });
    await runMediaTool(dir, "/usr/bin/ffmpeg", [
      "-hide_banner", "-loglevel", "error", "-nostdin", "-protocol_whitelist", "file,pipe",
      "-threads", "1", "-i", "/input/voice", "-vn", "-map", "0:a:0",
      "-t", String(maxTelegramVoiceSeconds + 1), "-ac", "1", "-ar", "16000", "-c:a", "pcm_s16le",
      "/output/voice.wav",
    ], { mounts: ["--bind", dir, "/output"] });
    const { size } = await stat(join(dir, "voice.wav"));
    if (size > maxTelegramVoiceSeconds * 32000 + 1024) return { status: "too_long" };
    const result = await runMediaTool(dir, "/whisper-cli", [
      "-m", "/voice-model.bin", "-f", "/input/voice.wav", "-ng", "-t", "4",
      "-l", "auto", "-nt", "-np", "-sns",
    ], { mounts: ["--ro-bind", executable, "/whisper-cli", "--ro-bind", model, "/voice-model.bin"],
      timeout: 90_000 });
    const transcript = decoder.decode(result).replace(/\[(?:BLANK_AUDIO|NO_SPEECH|SILENCE)\]/gi, "").trim();
    return transcript ? { status: "ok", transcript } : { status: "empty" };
  } catch {
    return { status: "failed" };
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
}

export async function synthesizeTelegramVoice(reply, { environment, model }) {
  const dir = await mkdtemp(join(tmpdir(), "yohaku-speech-"));
  try {
    const { text } = telegramText(reply, 16 * 1024);
    await writeFile(join(dir, "reply.txt"), text, { mode: 0o600 });
    await runMediaTool(dir, "/piper/bin/python3", [
      "-m", "piper_tts", "-m", "/speech.onnx", "--input-file", "/input/reply.txt",
      "-f", "/output/reply.wav", "--sentence-silence", "0.12",
    ], { mounts: ["--ro-bind", environment, "/piper", "--ro-bind", model, "/speech.onnx",
      "--ro-bind", model + ".json", "/speech.onnx.json", "--bind", dir, "/output"], timeout: 60_000 });
    const voice = await runMediaTool(dir, "/usr/bin/ffmpeg", [
      "-hide_banner", "-loglevel", "error", "-nostdin", "-protocol_whitelist", "file,pipe",
      "-threads", "1", "-i", "/input/reply.wav", "-vn", "-ac", "1", "-ar", "48000",
      "-c:a", "libopus", "-application", "voip", "-b:a", "28k", "-f", "ogg", "pipe:1",
    ], { maxBuffer: 5 * 1024 * 1024 });
    if (mediaType(voice)?.[0] !== "voice") throw new Error("Speech synthesis did not produce an Opus voice note");
    return voice;
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
}

export async function attachmentContext(file, bytes) {
  const kind = mediaType(bytes, file.filename);
  const extension = kind?.[1] || file.filename?.split(".").at(-1)?.toLowerCase();
  const isPdf = extension === "pdf";
  const isVideo = ["video", "video_note", "animation"].includes(file.kind)
    || ["mp4", "webm", "gif"].includes(extension);
  const isImage = file.kind === "photo" || ["jpg", "jpeg", "png", "webp"].includes(extension);
  const originalImage = !isVideo && ["jpg", "png", "webp"].includes(kind?.[1]);
  const format = isPdf ? "PDF" : isVideo ? "video" : isImage ? "image"
    : ["audio", "voice"].includes(file.kind) || ["mp3", "m4a", "wav", "ogg"].includes(extension) ? "audio file" : "file";
  const label = file.filename ? format + " named “" + file.filename + "”" : format;
  if (!isPdf && !isVideo && !isImage) {
    const textFile = /^(text\/|application\/(json|xml))/i.test(file.mime ?? "") ||
      ["txt", "md", "csv", "tsv", "json", "xml", "log"].includes(extension);
    if (textFile) {
      let content;
      try { content = clipAttachmentText(decoder.decode(bytes)); } catch { return { label }; }
      if (content && !content.includes("\0")) return { label, context: "Text excerpt:\n" + content };
    }
    return { label };
  }

  const dir = await mkdtemp(join(tmpdir(), "yohaku-media-"));
  try {
    await writeFile(join(dir, "attachment"), bytes, { mode: 0o600 });
    if (isPdf) {
      const extracted = clipAttachmentText((await convertMedia(dir, "pdftotext",
        ["-f", "1", "-l", "12", "-enc", "UTF-8", "/input/attachment", "-"])).toString("utf8"));
      if (extracted) return { label, context: "PDF text excerpt:\n" + extracted };
      const page = await convertMedia(dir, "pdftoppm",
        ["-f", "1", "-l", "1", "-scale-to", "520", "-jpeg", "-singlefile", "/input/attachment"]);
      return { label, context: "Image of the PDF’s first page.", images: imageUrls([page]) };
    }
    const duration = isVideo ? Number((await convertMedia(dir, "ffprobe", [
      "-v", "error", "-protocol_whitelist", "file,pipe", "-show_entries", "format=duration",
      "-of", "default=noprint_wrappers=1:nokey=1", "/input/attachment",
    ])).toString().trim()) : 0;
    const positions = Number.isFinite(duration) && duration >= 1
      ? [0, duration / 2, Math.max(duration * 0.85, duration - 1)] : [0];
    const frames = [];
    for (const seconds of positions) {
      const jpeg = await convertMedia(dir, "ffmpeg", [
        "-hide_banner", "-loglevel", "error", "-protocol_whitelist", "file,pipe",
        "-threads", "1", "-ss", seconds.toFixed(3), "-i", "/input/attachment",
        "-vf", "scale=520:520:force_original_aspect_ratio=decrease", "-frames:v", "1",
        "-threads", "1", "-q:v", "8", "-f", "image2pipe", "-vcodec", "mjpeg", "pipe:1",
      ]);
      if (jpeg.length) frames.push(jpeg);
    }
    const images = imageUrls(frames);
    return { label, images, originalImage,
      context: isVideo ? "These are sampled video frames. The audio was not analyzed." : undefined };
  } catch {
    return { label, originalImage };
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
}

function imageUrls(frames) {
  let total = 0;
  const urls = [];
  for (const jpeg of frames) {
    if (!startsWith(jpeg, [255, 216, 255]) || total + jpeg.length > 145 * 1024) continue;
    urls.push("data:image/jpeg;base64," + jpeg.toString("base64"));
    total += jpeg.length;
  }
  return urls;
}
