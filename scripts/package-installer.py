#!/usr/bin/env python3
"""Combine the checked Linux release archives into one downloadable installer."""

import argparse
from hashlib import sha256
from pathlib import Path
import tarfile
import tempfile

from release_layout import ROOT, checksum, release_name


def payload(directory, arch, manifest):
    name = release_name(arch, manifest)
    archive = directory / (name + ".tar.gz")
    data = archive.read_bytes()
    sidecar = archive.with_suffix(".gz.sha256")
    if sidecar.read_bytes() != checksum(data, archive.name):
        raise ValueError(f"Checksum does not match {archive.name}")
    with tarfile.open(archive, "r:gz") as bundle:
        source = bundle.extractfile(name + "/SOURCE_REVISION")
        if source is None:
            raise ValueError(f"Missing source revision in {archive.name}")
        revision = source.read()
    return name, data, revision


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--directory", type=Path, default=ROOT / "dist" / "release")
    parser.add_argument("--check", action="store_true", help="Compare the existing installer with the checked inputs")
    args = parser.parse_args()
    try:
        manifest = (ROOT / "Cargo.toml").read_bytes()
        arm_name, arm, arm_revision = payload(args.directory, "arm64", manifest)
        x86_name, x86, x86_revision = payload(args.directory, "x86_64", manifest)
        if arm_revision != x86_revision:
            raise ValueError("The Linux archives were built from different source revisions")
        header = (ROOT / "scripts" / "installer-stub.sh").read_text()
        for label, name, data in (("ARM", arm_name, arm), ("X86", x86_name, x86)):
            header = header.replace(f"@{label}_NAME@", name)
            header = header.replace(f"@{label}_BYTES@", str(len(data)))
            header = header.replace(f"@{label}_SHA@", sha256(data).hexdigest())
        installer = header.encode() + arm + x86
        destination = args.directory / "yohaku-linux.run"
        sidecar = destination.with_suffix(".run.sha256")
        expected = checksum(installer, destination.name)
        if args.check:
            if destination.read_bytes() != installer or sidecar.read_bytes() != expected:
                raise ValueError("The existing installer does not match the archives")
            print("PASS  Universal installer matches both checked Linux archives")
            return
        with tempfile.TemporaryDirectory(dir=args.directory) as temp:
            staging = Path(temp)
            (staging / destination.name).write_bytes(installer)
            (staging / destination.name).chmod(0o755)
            (staging / sidecar.name).write_bytes(expected)
            (staging / destination.name).replace(destination)
            (staging / sidecar.name).replace(sidecar)
        print(destination.resolve())
    except (OSError, ValueError, KeyError, tarfile.TarError) as error:
        parser.exit(1, f"Installer packaging failed: {error}\n")


if __name__ == "__main__":
    main()
