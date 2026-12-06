"""Generate a result verifier for the pinned repository link audit."""

import argparse
import json
import posixpath
import re
import subprocess
import tarfile
import tempfile
from urllib.parse import unquote


LINK = re.compile(r"\]\(([^\s()<>]+)\)")
FENCE = re.compile(r"^\s*(`{3,}|~{3,})")
CODE_SPAN = re.compile(r"(?<![`\\])((?:\\\\)*)(`+)(?!`).*?(?<!`)\2(?!`)", re.DOTALL)
SCHEME = re.compile(r"^[a-zA-Z][a-zA-Z0-9+.-]*:")


def prose_blocks(text):
    lines = []
    fence = None
    for line in text.splitlines():
        marker = FENCE.match(line)
        if (marker or not line.strip()) and lines:
            yield "\n".join(lines)
            lines.clear()
        if marker:
            token = marker[1]
            if fence is None:
                fence = token
            elif token.startswith(fence):
                fence = None
        elif fence is None and line.strip():
            lines.append(line)
    if lines:
        yield "\n".join(lines)


def local_links(text):
    for block in prose_blocks(text):
        for target in LINK.findall(CODE_SPAN.sub(r"\1 ", block)):
            if target.startswith(("/", "#")) or SCHEME.match(target):
                continue
            path = unquote(target.split("#", 1)[0].split("?", 1)[0])
            if path:
                yield target, path


def audit(repository, revision):
    checked = set()
    broken = set()
    with tempfile.TemporaryFile() as snapshot:
        subprocess.run(["git", "-C", repository, "archive", "--format=tar", revision],
                       stdout=snapshot, check=True, timeout=30)
        snapshot.seek(0)
        with tarfile.open(fileobj=snapshot) as archive:
            members = archive.getmembers()
            paths = {member.name for member in members} | {"."}
            for member in members:
                source = member.name
                is_doc = source == "README.md" or (source.startswith("docs/") and source.endswith(".md"))
                if not member.isfile() or not is_doc:
                    continue
                text = archive.extractfile(member).read().decode("utf-8")
                for target, path in local_links(text):
                    checked.add((source, target))
                    resolved = posixpath.normpath(posixpath.join(posixpath.dirname(source), path))
                    if resolved not in paths:
                        broken.add((source, target))
    return {"checked": len(checked),
            "broken": [{"source": source, "target": target} for source, target in sorted(broken)]}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("repository")
    parser.add_argument("revision")
    args = parser.parse_args()
    if not re.fullmatch(r"[0-9a-fA-F]{40}|[0-9a-fA-F]{64}", args.revision):
        parser.error("Provide the full Git commit ID")
    expected = audit(args.repository, args.revision)
    print(f'''#!/usr/bin/python3
import json
from pathlib import Path
import sys

candidate = json.loads(Path(sys.argv[1]).read_text())
manifest = json.loads(Path(sys.argv[2]).read_text())
expected = {expected!r}
revision = {args.revision!r}
accepted = (manifest["request"]["repository_revision"] == revision
            and candidate == expected and type(candidate["checked"]) is int)
sys.exit(0 if accepted else 1)
''', end="")


if __name__ == "__main__":
    main()
