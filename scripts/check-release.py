#!/usr/bin/env python3
"""Check packaged Linux previews against this checkout without extracting them."""

import argparse
from pathlib import Path
import posixpath
import re
import subprocess
import tarfile
from urllib.parse import unquote

from release_layout import (
    ARCHITECTURES, ENTRYPOINTS, ROOT, VIDEOS, binary_names, browser_source, check_elf, checkout_files, checksum, release_name, source_revision,
)


FENCE = re.compile(r"^\s*(`{3,}|~{3,})(.*)$")
LINK = re.compile(r"\]\(([^)\s]+)\)")
HEADING = re.compile(r"^#{1,6} (.+)$", re.MULTILINE)
SCHEME = re.compile(r"^[a-zA-Z][a-zA-Z0-9+.-]*:")


def markdown(doc):
    prose, shell_blocks = [], []
    fence = None
    for line in doc.decode().splitlines():
        marker = FENCE.match(line)
        if fence is None:
            if marker:
                fence = marker[1]
                language = marker[2].strip()
                block = []
            else:
                prose.append(line)
        elif marker and marker[1].startswith(fence) and not marker[2].strip():
            if language in ("sh", "bash"):
                shell_blocks.append("\n".join(block) + "\n")
            fence = None
        else:
            block.append(line)
    return "\n".join(prose), shell_blocks


def check_docs(entries):
    docs = {path: markdown(data) for path, data in entries.items() if path.endswith(".md")}
    for path, (prose, shell_blocks) in docs.items():
        for target in LINK.findall(prose):
            if SCHEME.match(target) or target.startswith("//"):
                continue
            destination, _, anchor = target.partition("#")
            destination = unquote(destination.split("?", 1)[0])
            ref = posixpath.normpath(posixpath.join(posixpath.dirname(path), destination)) if destination else path
            if ref not in entries and not any(name.startswith(ref + "/") for name in entries):
                raise ValueError(f"{path} links to missing package path {target}")
            if anchor and ref in docs:
                headings = HEADING.findall(docs[ref][0])
                slugs = {re.sub(r"[^\w -]", "", heading.lower()).replace(" ", "-") for heading in headings}
                if unquote(anchor) not in slugs:
                    raise ValueError(f"{path} links to a missing heading at {target}")
        for block in shell_blocks:
            result = subprocess.run(["bash", "-n"], input=block, text=True, capture_output=True)
            if result.returncode:
                raise ValueError(f"Invalid shell example in {path}: {result.stderr.strip()}")


def read_archive(path, name, allowed, executables):
    entries = {}
    with tarfile.open(path, "r:gz") as archive:
        for member in archive:
            directory, _, file = member.name.partition("/")
            if directory != name or file not in allowed or not member.isfile():
                raise ValueError(f"Unexpected archive member {member.name}")
            if file in entries:
                raise ValueError(f"Duplicate archive member {file}")
            mode = 0o755 if file in executables else 0o644
            if member.mode != mode:
                raise ValueError(f"Expected mode {mode:04o} for {file}")
            entries[file] = archive.extractfile(member).read()
    if missing := allowed - entries.keys():
        raise ValueError(f"Missing archive files: {', '.join(sorted(missing))}")
    return entries


def check_archive(directory, arch, sources, revision):
    name = release_name(arch, sources["Cargo.toml"])
    archive = directory / (name + ".tar.gz")
    sidecar = archive.with_suffix(".gz.sha256")
    if sidecar.read_bytes() != checksum(archive.read_bytes(), archive.name):
        raise ValueError(f"Checksum does not match {archive.name}")

    binaries = binary_names(arch)
    metadata = {"SOURCE_REVISION", "SHA256SUMS", "KAGEHA_BROWSER_SOURCE", "KAGEHA-LICENSE"}
    allowed = set(sources) | set(binaries) | metadata
    executables = {*ENTRYPOINTS, *binaries}
    entries = read_archive(archive, name, allowed, executables)
    manifest = b"".join(checksum(entries[file], file) for file in sorted(allowed - {"SHA256SUMS"}))
    if manifest != entries["SHA256SUMS"]:
        raise ValueError(f"Internal checksums do not match {archive.name}")
    for file, data in sources.items():
        if entries[file] != data:
            raise ValueError(f"{archive.name} contains a stale {file}")
    if entries["SOURCE_REVISION"] != revision:
        raise ValueError(f"{archive.name} records a different source revision")
    for binary in binaries:
        check_elf(entries[binary][:20], arch, binary)
    if entries["KAGEHA_BROWSER_SOURCE"] != browser_source(sources):
        raise ValueError("Kageha browser source record does not match the pinned commit and patches")
    check_docs(entries)
    print(f"PASS  {archive.name} · checksums, {len(entries)} files, {arch} binaries, docs and media")
    return entries["KAGEHA_BROWSER_SOURCE"], entries["KAGEHA-LICENSE"]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--directory", type=Path, default=ROOT / "dist" / "release")
    parser.add_argument("--arch", choices=ARCHITECTURES, help="Check one architecture (defaults to both)")
    parser.add_argument("--decode-video", action="store_true", help="Decode the verified video with FFmpeg")
    args = parser.parse_args()
    try:
        sources = {name: path.read_bytes() for name, path in checkout_files().items()}
        revision = source_revision(sources)
        architectures = (args.arch,) if args.arch else ARCHITECTURES
        browser_sources = {check_archive(args.directory, arch, sources, revision) for arch in architectures}
        if len(browser_sources) != 1:
            raise ValueError("The archives record different Kageha browser sources or licenses")
        for name in VIDEOS:
            video = args.directory / name
            if video.read_bytes() != sources[f"docs/{name}"]:
                raise ValueError(f"Standalone {name} differs from the bundled video")
            print(f"PASS  Standalone {name} matches the checked archives")
            if args.decode_video:
                subprocess.run(["ffmpeg", "-nostdin", "-v", "error", "-i", str(video), "-f", "null", "-"], check=True)
                print(f"PASS  FFmpeg decoded {name}")
    except (OSError, ValueError, subprocess.CalledProcessError, tarfile.TarError) as error:
        parser.exit(1, f"Release check failed: {error}\n")


if __name__ == "__main__":
    main()
