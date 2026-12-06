#!/usr/bin/env python3
"""Build or assemble a Linux Yohaku preview and its checksums."""
import argparse
import gzip
import io
from pathlib import Path
import platform
import subprocess
import sys
import tarfile
import tempfile

from release_layout import (
    ARCHITECTURES,
    ENTRYPOINTS,
    ROOT,
    VIDEOS,
    check_elf,
    checkout_files,
    checksum,
    release_name,
    source_revision,
    worker_name,
)


def build_from_source(arch, sources):
    if sys.platform != "linux":
        raise ValueError("Run the source build on Linux")
    target = f"{ARCHITECTURES[arch][0]}-unknown-linux-gnu"
    with tempfile.TemporaryDirectory(prefix="yohaku-build-") as scratch:
        work = Path(scratch)
        worker = work / "yohaku"
        for name, contents in sources.items():
            path = worker / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(contents)
        target_dir = work / "target"
        subprocess.run([
            "cargo", "build", "--locked", "--release", "--target", target,
            "--target-dir", str(target_dir), "--bin", "yohaku",
        ], cwd=worker, check=True)
        return (target_dir / target / "release" / "yohaku").read_bytes()


def create_release(arch, output, sources, revision, worker):
    name = release_name(arch, sources["Cargo.toml"])
    binary = worker_name(arch)
    executables = {*ENTRYPOINTS, binary}
    check_elf(worker[:20], arch, binary)
    entries = {
        **sources,
        binary: worker,
        "SOURCE_REVISION": revision,
    }
    entries["SHA256SUMS"] = b"".join(checksum(entries[path], path) for path in sorted(entries))
    output.mkdir(parents=True, exist_ok=True)
    destination = output / f"{name}.tar.gz"
    sidecar = destination.with_suffix(".gz.sha256")
    with tempfile.TemporaryDirectory(prefix="yohaku-release-", dir=output) as temp:
        staged = Path(temp) / destination.name
        with staged.open("wb") as raw:
            with gzip.GzipFile(filename="", fileobj=raw, mode="wb", mtime=0) as compressed:
                with tarfile.open(fileobj=compressed, mode="w") as archive:
                    for relative, data in sorted(entries.items()):
                        item = tarfile.TarInfo(f"{name}/{relative}")
                        item.size = len(data)
                        item.mode = 0o755 if relative in executables else 0o644
                        archive.addfile(item, io.BytesIO(data))
        prepared_checksum = Path(temp) / sidecar.name
        prepared_checksum.write_bytes(checksum(staged.read_bytes(), destination.name))
        for name in VIDEOS:
            (Path(temp) / name).write_bytes(sources[f"docs/{name}"])
        staged.replace(destination)
        prepared_checksum.replace(sidecar)
        for name in VIDEOS:
            (Path(temp) / name).replace(output / name)
    print(destination.resolve())
    print(sidecar.resolve())


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--arch", choices=ARCHITECTURES, help="Target architecture (defaults to the current machine)")
    build = parser.add_mutually_exclusive_group(required=True)
    build.add_argument("--build", action="store_true", help="Build the Linux worker")
    build.add_argument("--worker", type=Path, help="Use a prebuilt Linux worker")
    parser.add_argument("--output", type=Path, default=ROOT / "dist" / "release")
    args = parser.parse_args()
    machine = platform.machine()
    arch = args.arch or {suffix: name for name, (suffix, _) in ARCHITECTURES.items()}.get(machine, machine)
    if arch not in ARCHITECTURES:
        parser.error("Use --arch to select arm64 or x86_64")
    try:
        sources = {name: path.read_bytes() for name, path in checkout_files().items()}
        revision = source_revision(sources)
        worker = build_from_source(arch, sources) if args.build else args.worker.read_bytes()
        create_release(arch, args.output, sources, revision, worker)
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        parser.exit(1, f"Package failed: {error}\n")


if __name__ == "__main__":
    main()
