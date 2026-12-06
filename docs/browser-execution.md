# Browser execution in Yohaku

Yohaku runs on Linux and supports two browser modes. In either mode, the agent writes and runs its own scripts through the shell, chooses how to inspect the page, and decides how to batch its work.

## Run-owned browser

The agent can start Chromium inside its run sandbox with a private profile and drive it directly with Playwright, CDP, or another installed library. Save scripts and browser state under the current workspace to reuse them across shell calls. Each shell call has its own `/tmp`. Chromium and its descendants stay in the run's cgroup. Stop fences new work and waits for that cgroup to become empty. A browser restart can recover only the state Chromium or the task persisted.

Pass a dedicated read-only browser toolchain with --browser-toolchain when starting the worker. To allow a run to reach the web, enable --run-network on the worker and specify --network when starting the run. The worker uses a RootlessKit network namespace with host loopback access disabled. [RootlessKit network drivers](https://github.com/rootless-containers/rootlesskit/blob/master/docs/network.md)

The Linux fixture uses Playwright Python 1.65.3 and Chromium Headless Shell. On Ubuntu, install the driver and Chromium libraries, then prepare the toolchain under the worker account. Use `playwright.chromium.launch(headless=True)` to launch the toolchain’s browser. [Playwright browser installation](https://playwright.dev/python/docs/browsers)

~~~sh
sudo apt install python3-venv libatomic1
toolchain="$HOME/.local/share/yohaku-browser"
python3 -m venv "$toolchain"
"$toolchain/bin/pip" install playwright==1.65.3
PLAYWRIGHT_BROWSERS_PATH="$toolchain/browsers" \
  "$toolchain/bin/python" -m playwright install --with-deps --only-shell chromium
# Add --browser-toolchain "$toolchain" to the worker's serve arguments.
~~~

## Existing signed-in browser

Signed-in browser access is an optional source setup. Existing installations can keep their installed helper and browser companion. To add it to a fresh installation, run the following on Linux from a Yohaku source checkout. Install Rust and Git first.

~~~sh
yohaku_source="$PWD"
browser_source=$(mktemp -d)
git -C "$browser_source" init
git -C "$browser_source" fetch --depth=1 https://github.com/veerupandey/kageha.git \
  f39702508e2b2a31121eade992fdbc11f124a271
git -C "$browser_source" switch --detach FETCH_HEAD
git -C "$browser_source" apply "$yohaku_source/deploy/kageha-chrome-approval.patch"
git -C "$browser_source" apply "$yohaku_source/deploy/kageha-visible-text.patch"
cargo build --locked --release --manifest-path "$browser_source/Cargo.toml" \
  --package kageha-browser --bin kageha-browser
install -Dm755 "$browser_source/target/release/kageha-browser" "$HOME/.local/share/yohaku/kageha-browser"
install -Dm755 deploy/browser-session.sh "$HOME/.local/bin/yohaku-browser"
~~~

The operator chooses an existing Chromium session and grants one named run access to a tab. The grant pins the browser binding, tab, permitted origins, and expiry. The script drives the tab through a small Yohaku client. Yohaku connects to Kageha's browser daemon and supplies the approved binding on each call. The daemon credential, browser debugger and profile directory stay on the host side of the sandbox.

Use Kageha's native input and receipts for this mode. Admit browser operations by method, bind each operation to the approved tab and current document, and fail closed if the daemon cannot enforce the binding at dispatch. The shell client cannot switch profiles, read another tab, or ask the daemon to evaluate unrestricted browser code. Chromium's private connection stays available to the operator after the grant ends. [Kageha browser client](https://github.com/veerupandey/kageha/tree/f39702508e2b2a31121eade992fdbc11f124a271/crates/kageha-browser-client)

### Attach a regular open Chrome profile

Open the signed-in tab first. In Chrome 144 or newer, open `chrome://inspect/#remote-debugging` and enable remote debugging. Copy the full URL of the tab you want to grant. Use a URL that appears in one tab. Chrome prompts for approval when the native adapter connects. [Chrome DevTools connection options](https://developer.chrome.com/docs/devtools/agents/get-started/configuration#connect-to-an-existing-browser-session)

Install Yohaku and configure a provider with the [quickstart](quickstart.md). Set `tab_url` to the tab’s exact URL and start a session.

~~~sh
export PATH="$HOME/.local/bin:$PATH"
yohaku-browser start "$tab_url"
~~~

Click **Allow** in Chrome. The helper starts a separate worker and prints the session ID. Save that ID to start runs and reconnect. The browser daemon keeps the approved connection available across worker restarts.

The session starts read-only. Add `--allow-input` when you intend to let a run click or fill controls on the approved tab. Use `--chrome-data-dir` for a different Chrome profile directory, `--worker-env` for another provider configuration, or `--artifact-verifier` for jobs that need an independent verifier.

Set `session` to the printed session ID and `heading` to a heading you can verify on the tab. The helper selects the session’s worker and tab grant.

~~~sh
session=tab.REPLACE_ME  # Set this to the ID printed during approval.
heading='Expected heading on the approved tab'
expected=$(printf '%s\n' "$heading" | sha256sum | cut -d ' ' -f 1)
yohaku-browser run "$session" start --human \
  --task 'Read the main heading from the approved tab. Write that heading and one newline to the file result.' \
  --artifact-sha256 "$expected"
~~~

The first command prints a run ID. Save it as `run_id`, then wait for and retrieve the verified result. For a follow-up, pass the previous run ID with `--from-run`. The new run can read the verified result at `$YOHAKU_INPUT` and has its own deadline and budget.

~~~sh
yohaku-browser run "$session" wait --human "$run_id"
yohaku-browser run "$session" artifact "$run_id"
yohaku-browser run "$session" start --human --from-run "$run_id" \
  --task 'Check the heading saved in $YOHAKU_INPUT against the current tab and write it to result.' \
  --artifact-sha256 "$expected"
~~~

Use `yohaku-browser run "$session" stop "$run_id"` to stop an individual run. When you finish, use `yohaku-browser stop "$session"` to stop the session’s worker and daemon and leave Chrome open. If Chrome or the daemon closes the connection, start a new session and approve it in the browser.

If the connection returns `cdp_unavailable`, check that remote debugging is enabled in the chosen profile. Retry the attachment with that browser window visible so you can approve the connection promptly.

### Use Mac Chrome with a local ARM64 Lima worker

Start the Linux VM and complete [provider setup](quickstart.md) and the signed-in browser source setup in the guest. On the Mac, enable Chrome remote debugging in `chrome://inspect/#remote-debugging` and open the exact tab you want to share. Run the tunnel from the source checkout mounted in Lima. Keep it open while using the attached tab.

~~~sh
python3 deploy/mac-chrome-tunnel.py --vm yohaku-linux --chrome-only
~~~

The tunnel prints `chrome_data_dir` for the guest. For Comet, add `--chrome-data-dir "$HOME/Library/Application Support/Comet"` to the Mac command. The browser profile stays on the Mac, and the worker uses the provider configured in Linux.

In a second terminal, enter the guest from the source checkout. Set `chrome_data` to the reported guest path and `tab_url` to the exact URL of the open tab.

~~~sh
limactl shell --workdir "$PWD" yohaku-linux
~~~

~~~sh
~/.local/bin/yohaku-browser start "$tab_url" --chrome-data-dir "$chrome_data"
~~~

Approve the connection in the Mac browser. Use the printed session ID as in the [Linux example](#attach-a-regular-open-chrome-profile). Use `--from-run` to pass a verified result to the next turn.

When you finish, stop the session in Linux with `yohaku-browser stop SESSION_ID`, then close the Mac tunnel. Maintainers can use `tests/mac_signed_browser.py` to reproduce the three-turn release comparison with a fixture model endpoint.

### Attach a dedicated debugger profile

For Chromium launched with a loopback debug port, sign in before granting access. Identify the selected tab at `/json/list` on its local debugger endpoint. The `id` of the chosen `page` is the target ID.

Give Kageha's standalone browser daemon an adapter config with `workspace_id`, `endpoints.embedded` set to the loopback debugger URL, and `embedded_target` set to the selected target ID. Pass the worker a mode `0600` JSON grant with `daemon_state`, `workspace`, `target`, and `origin` using `--signed-in-browser`. Select the grant when starting the run with `--browser-grant` and the file's SHA‑256. A changed grant file cannot replace an existing run's grant.

The shell receives `YOHAKU_BROWSER_SOCKET` and `YOHAKU_BROWSER_CLIENT` for a run with that grant. Run `python3 "$YOHAKU_BROWSER_CLIENT"` to observe and get JSON back. When the browser exposes a control's checked or selected state, the observation includes it. For larger pages, send `read_text` with a CSS selector to read a section of the main document. Add `include_control_states` to include checkbox and radio states and button labels from that section. The response reports when it truncates the result. A script can also send one newline-delimited JSON request per connection. Use observe to get control references, then click or fill with a unique action ID and the current observation ID. The native click contract takes a selector and text to check after input.

~~~json
{"operation":"observe"}
{"operation":"read_text","selector":"main"}
{"operation":"click","action_id":"save-report","observation_id":"…","target":"e3","expected_selector":"#status","expected_text":"Saved"}
~~~

## Recovery and Stop

- Save the run ID and browser action ID before release. Record the daemon's receipt against that action. A connection drop, daemon restart, or cancelled wait can leave a click with an unknown outcome.
- Reconcile an interrupted action against its original receipt and, for a site submission, independent site evidence. Resume from a verified checkpoint. Show `Needs review` while the outcome is uncertain.
- Accept Stop by durably closing the release fence. Revoke the tab grant, wait for dispatched work to quiesce, and return control of the signed-in tab. Report unresolved site outcomes with the run record.

## Release tests

1. An agent-written Playwright or CDP script reaches a fixture site in a run-owned browser and produces an independently verified artifact.
2. An agent-written script uses an already authenticated fixture tab. A second tab and a different origin are denied, and the original browser stays open after Stop.
3. Kill the worker after a fixture submission and before its response is recorded. A verified site receipt permits continuation. Withhold that receipt in a second case and verify the run enters `Needs review` without a second submission.
4. Race Stop against a shell launch and a signed-in browser action. Record zero new releases after the Stop fence commits and verify that browser control returns to the operator.
