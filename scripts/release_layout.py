"""File layout and architecture rules shared by the release tools."""

from hashlib import sha256
from pathlib import Path
import struct
import subprocess
import tomllib


ROOT = Path(__file__).resolve().parent.parent
ARCHITECTURES = {"arm64": ("aarch64", 183), "x86_64": ("x86_64", 62)}
KAGEHA_REPOSITORY = "https://github.com/veerupandey/kageha.git"
KAGEHA_BROWSER_REVISION = "f39702508e2b2a31121eade992fdbc11f124a271"
BROWSER_PATCHES = (
    ("Chrome approval", "deploy/kageha-chrome-approval.patch"),
    ("Visible text", "deploy/kageha-visible-text.patch"),
)
ENTRYPOINTS = ("install.sh", "setup.sh", "demo.sh", "browser-session.sh", "repo-audit.sh",
               "github-patch.sh", "telegram-setup.sh", "media-verifier.sh", "result-verifier.py")
VIDEOS = ("yohaku-telegram-demo.mp4", "yohaku-cli-demo.mp4")
FILES = (
    "README.md", "CHANGELOG.md", "Cargo.toml", "Cargo.lock", "LICENSE", "SECURITY.md",
    "docs/architecture.md", "docs/architecture.svg", "docs/away-controls.md", "docs/cli-chat.gif",
    "docs/browser-execution.md", "docs/demo.md", "docs/development.md",
    "docs/operations.md", "docs/quickstart.md", "docs/repository-run.md", "docs/verification.md",
    "docs/telegram-demo.md", "docs/telegram-demo-poster.webp", "docs/telegram-demo.gif",
    *(f"docs/{name}" for name in VIDEOS),
    "deploy/away.Caddyfile", "deploy/kageha-chrome-approval.patch",
    "deploy/kageha-visible-text.patch", "deploy/mac-chrome-tunnel.py",
    "deploy/worker.env.example", "deploy/yohaku-away.service", "deploy/yohaku.service",
    "examples/preview.rs", "examples/repo-link-verifier.py", "examples/repo-audit-task.txt", "integrations/away.mjs",
    "integrations/telegram-chat.mjs", "integrations/github-fix.mjs",
    "tests/browser_owned.sh", "tests/browser_signed.sh", "tests/browser_web.sh",
    "tests/mac_signed_browser.py", "tests/worker_linux.sh",
)


def checkout_files():
    paths = {file: ROOT / file for file in FILES}
    paths.update({f"src/{path.name}": path for path in (ROOT / "src").iterdir()
                  if path.is_file() and path.suffix in (".rs", ".py")})
    paths.update({script: ROOT / "deploy" / script for script in ENTRYPOINTS})
    return paths


def release_name(arch, manifest):
    version = tomllib.loads(manifest.decode())["package"]["version"]
    return f"yohaku-{version}-linux-{arch}"


def binary_names(arch):
    suffix, _ = ARCHITECTURES[arch]
    return f"yohaku-linux-{suffix}", f"kageha-browser-linux-{suffix}"


def check_elf(header, arch, name):
    _, machine = ARCHITECTURES[arch]
    if (len(header) < 20 or header[:6] != b"\x7fELF\x02\x01"
            or struct.unpack_from("<H", header, 18)[0] != machine):
        raise ValueError(f"Expected a little-endian Linux {arch} ELF binary at {name}")


def source_revision(sources):
    git = ["git", "-C", str(ROOT)]
    revision = subprocess.check_output(git + ["rev-parse", "HEAD"], text=True).strip()
    changes = subprocess.check_output(git + ["status", "--porcelain"], text=True)
    manifest = b"".join(checksum(sources[name], name) for name in sorted(sources))
    return (f"base_commit={revision}\nsource={'working-tree' if changes else 'commit'}\n"
            f"source_manifest_sha256={sha256(manifest).hexdigest()}\n").encode()


def browser_source(sources):
    lines = [f"Kageha {KAGEHA_BROWSER_REVISION}"]
    lines.extend(f"{label} patch SHA-256 {sha256(sources[name]).hexdigest()}" for label, name in BROWSER_PATCHES)
    return ("\n".join(lines) + "\n").encode()


def checksum(data, name):
    return f"{sha256(data).hexdigest()}  {name}\n".encode()
