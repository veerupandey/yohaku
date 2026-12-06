"""Workspace-bound MCP tool for OpenAI image generation and edits."""

import base64
import json
import os
from pathlib import Path
import re
import stat
import sys
import tempfile
import threading
import urllib.error
import urllib.request


MODEL = "gpt-image-2.6-flare"
ENDPOINT = "https://api.openai.com/v1/images/"
MAX_INPUT = 14 * 1024 * 1024
MAX_REPLY = 22 * 1024 * 1024
SIZES = ("1024x1024", "1024x1280", "1024x1536", "1536x1024")
QUALITIES = ("medium", "high")
IMAGE_TYPES = {"image/png": "png", "image/jpeg": "jpg", "image/webp": "webp"}
TOOL = {
    "name": "generate_image",
    "description": (
        "Generate new artwork or edit images with OpenAI GPT Image. Start with a prompt and a unique name. "
        "For edits, pass workspace image filenames or references/image-1.png for an original job attachment "
        "(use the extension shown by YOHAKU_REFERENCES). The request runs in the background. "
        "Continue other work, or wait for generated-NAME.* with shell. Call again with just the name to check its status. "
        "Open and inspect the actual image before composing or delivering it."
    ),
    "inputSchema": {
        "type": "object",
        "properties": {
            "name": {"type": "string", "description": "Unique output name containing letters, digits, hyphens or underscores"},
            "prompt": {"type": "string", "description": "Artwork brief or editing instructions. Omit to check status."},
            "references": {"type": "array", "items": {"type": "string"}, "maxItems": 3},
            "size": {"type": "string", "enum": list(SIZES)},
            "quality": {"type": "string", "enum": list(QUALITIES)},
        },
        "required": ["name"],
        "additionalProperties": False,
    },
}
JOBS = set()


def image_type(data):
    if data.startswith(b"\x89PNG\r\n\x1a\n"):
        return "image/png"
    if data.startswith(b"\xff\xd8\xff"):
        return "image/jpeg"
    if data[:4] == b"RIFF" and data[8:12] == b"WEBP":
        return "image/webp"
    raise ValueError("Use a PNG, JPEG, or WebP image.")


def reference(workspace, name):
    if not isinstance(name, str) or not re.fullmatch(r"(?:references/)?[A-Za-z0-9_.-]{1,180}", name):
        raise ValueError("Use a workspace image filename or references/image-N.EXT.")
    if name.startswith("references/"):
        path = workspace.parent / name
    else:
        path = workspace / name
    with os.fdopen(os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK), "rb") as source:
        info = os.fstat(source.fileno())
        if not stat.S_ISREG(info.st_mode) or info.st_size > MAX_INPUT:
            raise ValueError("Reference must be a regular image file within 14 MiB.")
        data = source.read(MAX_INPUT + 1)
    return image_type(data), data


def generate(key, prompt, images, size, quality):
    payload = {"model": MODEL, "prompt": prompt, "size": size, "quality": quality, "output_format": "png"}
    if images:
        payload["images"] = [{"image_url": f"data:{mime};base64,{base64.b64encode(data).decode()}"}
                             for mime, data in images]
    endpoint = ENDPOINT + ("edits" if images else "generations")
    request = urllib.request.Request(endpoint, json.dumps(payload).encode(),
                                     {"Content-Type": "application/json", "Authorization": f"Bearer {key}"})
    with urllib.request.urlopen(request, timeout=140) as response:
        raw = response.read(MAX_REPLY + 1)
    if len(raw) > MAX_REPLY:
        raise ValueError("The image response exceeded the artifact size limit.")
    for result in json.loads(raw).get("data", []):
        if result.get("b64_json"):
            data = base64.b64decode(result["b64_json"], validate=True)
            return IMAGE_TYPES[image_type(data)], data
    raise ValueError("OpenAI did not return an image.")


def perform(record, workspace, name, key, prompt, images, size, quality):
    try:
        extension, data = generate(key, prompt, images, size, quality)
        path = f"generated-{name}.{extension}"
        with tempfile.NamedTemporaryFile(dir=workspace) as output:
            output.write(data)
            output.flush()
            os.link(output.name, workspace / path)
        outcome = {"state": "ready", "path": path}
    except urllib.error.HTTPError as error:
        outcome = {"state": "failed", "message": f"OpenAI returned HTTP {error.code}. Check key access or quota."}
    except (urllib.error.URLError, TimeoutError):
        outcome = {"state": "uncertain", "message": "OpenAI did not confirm the result. A retry may incur another charge."}
    except (OSError, ValueError) as error:
        message = str(error) if isinstance(error, ValueError) else "The generated file could not be saved to its workspace."
        outcome = {"state": "failed", "message": message}
    try:
        with tempfile.NamedTemporaryFile(dir=record.parent, mode="w", delete=False) as saved:
            json.dump(outcome, saved)
        os.replace(saved.name, record)
    finally:
        JOBS.discard(record)


def call(arguments):
    workspace = Path(arguments.get("_yohaku_workspace", ""))
    name = arguments.get("name")
    if not workspace.is_absolute() or workspace.name != "workspace" or not isinstance(name, str) or not re.fullmatch(r"[A-Za-z0-9_-]{1,40}", name):
        raise ValueError("A run workspace and a valid output name are required.")
    folder = workspace.parent / "image-jobs"
    folder.mkdir(mode=0o700, exist_ok=True)
    record = folder / f"{name}.json"
    if record.exists():
        saved = json.loads(record.read_text())
        if saved["state"] == "pending" and record not in JOBS:
            return {"state": "uncertain", "message": "The image request lost its receipt. Check existing files before retrying."}
        return saved
    prompt = arguments.get("prompt")
    if prompt is None:
        return {"state": "not_started"}
    size, quality = arguments.get("size", "1024x1280"), arguments.get("quality", "medium")
    refs = arguments.get("references", [])
    if not isinstance(prompt, str) or not 1 <= len(prompt.strip()) <= 10000 or size not in SIZES or quality not in QUALITIES or not isinstance(refs, list) or len(refs) > 3:
        raise ValueError("Supply a prompt, up to three references, and a supported size and quality.")
    key = os.environ.get("OPENAI_API_KEY")
    if not key:
        raise ValueError("Set OPENAI_API_KEY for the image tool.")
    images = [reference(workspace, ref) for ref in refs]
    if sum(len(data) for _, data in images) > MAX_INPUT:
        raise ValueError("Combined reference images exceed 14 MiB.")
    status = {"state": "pending", "expected": f"generated-{name}.*"}
    with record.open("x") as output:
        json.dump(status, output)
    JOBS.add(record)
    threading.Thread(target=perform, args=(record, workspace, name, key, prompt, images, size, quality),
                     daemon=True).start()
    return status


def main():
    for line in sys.stdin:
        message = json.loads(line)
        if "id" not in message:
            continue
        method, params = message["method"], message.get("params", {})
        if method == "initialize":
            result = {"protocolVersion": params["protocolVersion"], "capabilities": {"tools": {}},
                      "serverInfo": {"name": "openai-image", "version": "1"}}
        elif method == "tools/list":
            result = {"tools": [TOOL]}
        elif method == "tools/call" and params.get("name") == TOOL["name"]:
            try:
                value = call(params["arguments"])
                result = {"content": [{"type": "text", "text": json.dumps(value)}]}
            except (ValueError, OSError) as error:
                detail = str(error) if isinstance(error, ValueError) else "Could not open the requested workspace image."
                result = {"isError": True, "content": [{"type": "text", "text": detail}]}
        else:
            result = {"isError": True, "content": [{"type": "text", "text": "Unknown image tool operation."}]}
        print(json.dumps({"jsonrpc": "2.0", "id": message["id"], "result": result}), flush=True)


if __name__ == "__main__":
    main()
