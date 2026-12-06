#!/usr/bin/python3
"""Check that a basic deliverable is readable before handing it to the owner."""

import re
import subprocess
import sys
from pathlib import Path


def check(path):
    with path.open("rb") as artifact:
        header = artifact.read(8)
    if header.startswith(b"%PDF-"):
        info = subprocess.check_output(["/usr/bin/pdfinfo", path], text=True,
                                       env={"LC_ALL": "C"})
        return bool(re.search(r"^Pages:\s+[1-9][0-9]*$", info, re.MULTILINE))
    if header.startswith((b"\x89PNG\r\n\x1a\n", b"\xff\xd8\xff", b"GIF87a", b"GIF89a")):
        from PIL import Image

        with Image.open(path, formats=["PNG", "JPEG", "GIF"]) as image:
            if image.width * image.height > 25_000_000:
                return False
            image.load()
        return True
    text = path.read_text(encoding="utf-8")
    return bool(text.strip()) and all(character.isprintable() or character in "\t\n" for character in text)


try:
    sys.exit(0 if check(Path(sys.argv[1])) else 1)
except (OSError, ValueError, ImportError, subprocess.SubprocessError):
    sys.exit(1)
