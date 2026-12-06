# Development and release checks

Build and run the development tests on the supported Linux host with Rust and the system packages from the [README](../README.md).

~~~sh
cargo build --locked
cargo test --locked
~~~

When reporting a problem, include the version, Linux distribution, architecture, and commands needed to reproduce it. Remove private task contents and credentials. Use the [security policy](../SECURITY.md) for vulnerability reports.

To run the core recovery proof, build with the developer-only test fixture and execute it in a delegated systemd user scope.

~~~sh
cargo build --locked --features test-fixture
systemd-run --user --scope --collect --expand-environment=no --property=Delegate=yes \
  bash -euc '
    scope=$(cut -d: -f3 /proc/self/cgroup)
    cgroup="/sys/fs/cgroup$scope"
    ./target/debug/yohaku preflight --cgroup-root "$cgroup"
    ./target/debug/yohaku verify-stop --cgroup-root "$cgroup"
    bash tests/worker_linux.sh "$PWD/target/debug/yohaku" "$cgroup"
    python3 tests/chat_linux.py "$PWD/target/debug/yohaku" "$cgroup"
  '
~~~

Use `cargo run --locked --example preview -- SOCKET RUN_ID` to retrieve a verified artifact over the preview Rust API. The example also supports admission with `--start` and explicit idempotency inputs.

## Build a preview archive

On Ubuntu 24.04, use Python 3.11 or newer, Git, a C compiler, and a current Rust toolchain. The tested toolchains were Rust 1.100.1 on ARM64 and 1.100.0 on x86‑64. From the Yohaku checkout, build the archive for this host and check it.

~~~sh
python3 scripts/package-release.py --build
python3 scripts/check-release.py --arch arm64 --decode-video  # Use x86_64 on 64-bit Intel or AMD.
~~~

The build captures the packaged source files, builds Yohaku with `Cargo.lock`, and fetches and patches the pinned Kageha browser companion. It writes the archive, checksum, and demo videos to `dist/release`. The archive records the base Git commit and a digest of the packaged source files. Build from a clean tagged checkout for a public release.

The packager also accepts existing Linux binaries and their browser source metadata. Both binaries must match `--arch`, and the source record must match the pinned Kageha commit and bundled patches.

~~~sh
python3 scripts/package-release.py \
  --arch arm64 \
  --worker /path/to/yohaku \
  --browser /path/to/kageha-browser \
  --browser-source /path/to/KAGEHA_BROWSER_SOURCE \
  --kageha-license /path/to/KAGEHA-LICENSE
~~~

Release qualification includes an install under a clean Linux account, provider setup, and a verified run. See [verification](verification.md) for what has been exercised.

Build both archives from the same checkout before handing them to pilot users. Collect them in one directory with the demo videos, then check the pair.

~~~sh
python3 scripts/check-release.py --decode-video
~~~

The check matches both archives to the checkout, verifies their checksums and ELF architectures, checks local documentation links and shell examples, and compares the standalone videos with the bundled copies. `--decode-video` asks FFmpeg to decode both videos.

On GitHub, the Linux workflow checks changes on both architectures. A manual run or version tag builds both archives and runs the packaged worker on each runner. The release jobs exercise provider transport, chat, restart recovery, and phone relay fixtures before assembling the universal installer. Run live provider and phone delivery checks on a private qualification host.

Once both archives pass, assemble and check the single download used by the quickstart.

~~~sh
python3 scripts/package-installer.py
python3 scripts/package-installer.py --check
~~~

## Prepare a GitHub release

Push the version tag from the reviewed release commit. Download the `yohaku-release-candidate` artifact from that tag’s successful Linux workflow into `dist/release`. Run the release and installer checks above from the same commit. Use the [release notes](../CHANGELOG.md) as the draft body.

~~~sh
tag=$(git describe --tags --exact-match HEAD)
gh release create "$tag" --draft --verify-tag --title "Yohaku ${tag#v}" \
  --notes-file CHANGELOG.md \
  dist/release/yohaku-linux.run dist/release/yohaku-linux.run.sha256 \
  dist/release/yohaku-telegram-demo.mp4 dist/release/yohaku-cli-demo.mp4
~~~

Open the draft in GitHub to confirm the notes and downloads before publishing. [GitHub CLI release documentation](https://cli.github.com/manual/gh_release_create)

## Preview pilot

Give each participant the installer, its checksum, and the [quickstart](quickstart.md). Record host setup time and time to the first verified result. Ask participants to choose an outcome they can check independently, disconnect after admission, then reconnect by run ID to retrieve it.

The pilot targets 8–10 Linux maintainers, a five-minute median from download to a passing demo on prepared hosts, six verified first jobs, and three second jobs within seven days. Record which step blocked a participant and whether they needed help. Keep credentials, account contents, and task artifacts on the participant’s machine.
