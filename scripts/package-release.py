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
    BROWSER_PATCHES,
    ENTRYPOINTS,
    KAGEHA_BROWSER_REVISION,
    KAGEHA_REPOSITORY,
    ROOT,
    VIDEOS,
    binary_names,
    browser_source,
    check_elf,
    checkout_files,
    checksum,
    release_name,
    source_revision,
)


def build_binary(workspace, target_dir, target, binary):
    subprocess.run([
        "cargo", "build", "--locked", "--release", "--target", target,
        "--target-dir", str(target_dir), "--package", binary, "--bin", binary,
    ], cwd=workspace, check=True)
    return (target_dir / target / "release" / binary).read_bytes()


def build_from_source(arch, sources):
    if sys.platform != "linux":
        raise ValueError("Run the source build on Linux")
    target = f"{ARCHITECTURES[arch][0]}-unknown-linux-gnu"
    with tempfile.TemporaryDirectory(prefix="yohaku-build-") as scratch:
        work = Path(scratch)
        worker = work / "yohaku"
        browser = work / "kageha"
        for name, contents in sources.items():
            path = worker / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(contents)
        subprocess.run(["git", "init", "--quiet", str(browser)], check=True)
        subprocess.run([
            "git", "fetch", "--quiet", "--no-tags", "--depth=1", KAGEHA_REPOSITORY, KAGEHA_BROWSER_REVISION,
        ], cwd=browser, check=True)
        subprocess.run(["git", "checkout", "--quiet", "--detach", "FETCH_HEAD"], cwd=browser, check=True)
        for _, patch in BROWSER_PATCHES:
            subprocess.run(["git", "apply", "-"], cwd=browser, input=sources[patch], check=True)
        target_dir = work / "target"
        worker_binary = build_binary(worker, target_dir, target, "yohaku")
        browser_binary = build_binary(browser, target_dir, target, "kageha-browser")
        return worker_binary, browser_binary, (browser / "LICENSE").read_bytes()


def create_release(arch, output, sources, revision, worker, browser, license_bytes):
    name = release_name(arch, sources["Cargo.toml"])
    worker_name, browser_name = binary_names(arch)
    executables = {*ENTRYPOINTS, worker_name, browser_name}
    check_elf(worker[:20], arch, worker_name)
    check_elf(browser[:20], arch, browser_name)
    entries = {
        **sources,
        worker_name: worker,
        browser_name: browser,
        "KAGEHA_BROWSER_SOURCE": browser_source(sources),
        "KAGEHA-LICENSE": license_bytes,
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
    parser.add_argument("--build", action="store_true", help="Build both binaries from their pinned source")
    parser.add_argument("--worker", type=Path)
    parser.add_argument("--browser", type=Path)
    parser.add_argument("--browser-source", type=Path)
    parser.add_argument("--kageha-license", type=Path)
    parser.add_argument("--output", type=Path, default=ROOT / "dist" / "release")
    args = parser.parse_args()
    machine = platform.machine()
    arch = args.arch or {suffix: name for name, (suffix, _) in ARCHITECTURES.items()}.get(machine, machine)
    if arch not in ARCHITECTURES:
        parser.error("Use --arch to select arm64 or x86_64")
    prebuilt = (args.worker, args.browser, args.browser_source, args.kageha_license)
    if args.build and any(prebuilt):
        parser.error("Choose --build by itself or supply the prebuilt files")
    if not args.build and not all(prebuilt):
        parser.error("Use --build or supply --worker, --browser, --browser-source and --kageha-license")
    try:
        sources = {name: path.read_bytes() for name, path in checkout_files().items()}
        revision = source_revision(sources)
        if args.build:
            worker, browser, license_bytes = build_from_source(arch, sources)
        else:
            if args.browser_source.read_bytes() != browser_source(sources):
                raise ValueError("Browser source metadata does not match the pinned commit and patches")
            worker = args.worker.read_bytes()
            browser = args.browser.read_bytes()
            license_bytes = args.kageha_license.read_bytes()
        create_release(arch, args.output, sources, revision, worker, browser, license_bytes)
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        parser.exit(1, f"Package failed: {error}\n")


if __name__ == "__main__":
    main()
