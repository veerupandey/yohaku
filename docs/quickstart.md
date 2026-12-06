# Start Yohaku

Download `yohaku-linux.run` from the preview release and open a regular Ubuntu 24.04 user session. The installer selects ARM64 or x86-64, verifies its archive, and uses sudo for missing host prerequisites.

~~~sh
bash yohaku-linux.run
~/.local/bin/yohaku
~~~

On first launch, choose a provider. For OpenAI or Anthropic, paste a key at the masked prompt. For a compatible endpoint, enter its base URL, model ID, and key if required. Yohaku saves the settings privately and starts the worker.

To use your ChatGPT subscription, install Codex on the Linux worker and choose **Sign in with ChatGPT through Codex**. Yohaku can reuse an existing sign-in for the same Linux user or open Codex’s device sign-in. Enable device-code login in your ChatGPT security settings when prompted. [Install Codex](https://learn.chatgpt.com/docs/cli) · [Codex authentication](https://learn.chatgpt.com/docs/auth?surface=cli)

Run `yohaku setup` to configure and start the worker on its own. Run `yohaku-demo` to send a small job through your provider and check that the result verifies. [Verified first job](demo.md)

## Use environment variables

Export your settings before installing or starting Yohaku for the first time. Yohaku saves the selected settings to `~/.config/yohaku/worker.env` with mode `0600`. Reinstalls reuse that file.

| Provider | Settings |
| --- | --- |
| OpenAI | `OPENAI_API_KEY` and optional `OPENAI_MODEL` (defaults to `gpt-6.1-terra`) |
| OpenAI-compatible | `OPENAI_BASE_URL` ending in `/v1` and `OPENAI_MODEL`. Set `OPENAI_API_KEY` if the endpoint requires authentication. |
| Anthropic | `ANTHROPIC_API_KEY` and optional `ANTHROPIC_MODEL` (defaults to `claude-sonnet-5-5`) |
| ChatGPT through Codex | Run `codex login` as the worker’s Linux user. Optionally set `CODEX_MODEL` to a model in your account’s catalog. |

Yohaku checks the saved Codex login through the local app-server. API settings take precedence when both are present. Set `YOHAKU_MODEL_PROTOCOL=codex_app_server` to choose Codex explicitly. [Codex authentication](https://learn.chatgpt.com/docs/auth?surface=cli)

## Ubuntu host setup

The universal installer handles the common Ubuntu setup automatically. If you are using an extracted architecture-specific archive, you can run `./install.sh --setup-host`. An administrator can also prepare the host manually.

~~~sh
sudo apt update
sudo apt install bubblewrap python3
~~~

If installation reports `bwrap: loopback: Failed RTM_NEWADDR: Operation not permitted`, check how AppArmor handles `/usr/bin/bwrap`. On a fresh Ubuntu 24.04 host without a Bubblewrap profile, an administrator can enable Ubuntu’s packaged profile for restricted user namespaces.

~~~sh
sudo apt install apparmor-profiles
profile=/etc/apparmor.d/bwrap-userns-restrict
if [ ! -e "$profile" ] && [ ! -L "$profile" ]; then
  sudo install -m 0644 /usr/share/apparmor/extra-profiles/bwrap-userns-restrict "$profile" &&
    sudo apparmor_parser -r "$profile"
fi
~~~

If the host already has a Bubblewrap profile, ask its administrator to check that profile before loading another. Rerun the installer after setup. The Ubuntu profile lets Bubblewrap set up the sandbox and denies capabilities to the commands inside it.

## Change the saved provider

Use the private environment file when you need to change the saved provider or add advanced settings.

Open `~/.config/yohaku/worker.env` in a local editor. You can use the same environment variable names listed above. For a full endpoint or an explicit protocol, set the following values.

| Setting | Value |
| --- | --- |
| `YOHAKU_MODEL_URL` | Complete API endpoint. For OpenAI Responses, use `https://api.openai.com/v1/responses`. Omit it to use the selected provider’s default. |
| `YOHAKU_MODEL_PROTOCOL` | Use `openai_responses`, `openai_compat`, `anthropic_compat`, or `codex_app_server`. |
| `YOHAKU_MODEL_NAME` | A model your provider account can use, such as `gpt-6.1-terra` on OpenAI. |
| `YOHAKU_MODEL_KEY` | API credential. Keep it in the private environment file. Codex uses its own saved sign-in. |

After your active jobs finish, restart the worker to load the new settings.

~~~sh
systemctl --user restart yohaku.service
~~~

Run `yohaku-demo` for a verified first job through the configured provider.

## Keep jobs running after logout

For jobs that should continue after you log out, enable lingering for the service account if your Linux host allows it. [systemd loginctl](https://www.freedesktop.org/software/systemd/man/latest/loginctl.html#enable-linger%20%5BUSER%E2%80%A6%5D)

~~~sh
loginctl enable-linger "$USER"
~~~

## Chat from the terminal

After starting the worker, open a named conversation. Yohaku uses the worker's configured model and shows reply text as it arrives when the provider supports streaming.

~~~sh
~/.local/bin/yohaku chat --name first-run
~~~

Type a question or one of these commands.

Use ↑ and ↓ to recall messages and Tab to complete a slash command. Paste multiple lines to send them together. Ctrl+C cancels a streamed reply or clears the draft. Ctrl+D on an empty prompt detaches from the session.

| Command | Behavior |
| --- | --- |
| `/run TASK` | Start a verified job and show its run ID. Use a worker with a configured verifier, or pass `--artifact-sha256` when opening the chat. |
| `/status` | Show the run state, deadline, and model calls used. |
| `/context` | Show the job's input and resource scope. |
| `/result` | Read the latest verified result or get the command to download it. |
| `/attach IMAGE` | Add a JPEG or PNG to the next message. `/attach --clear` removes pending attachments. |
| `/sessions` | Show recent conversations on this worker and mark the current one. |
| `/new [NAME]` | Start another conversation in the same terminal. |
| `/resume SESSION` | Switch to a saved conversation. |
| `/fork [NAME]` | Continue from a copy of the finished conversation. |
| `/cancel` | Cancel an in-progress chat reply. |
| `/detach` | Return to the shell while the worker continues. |
| `/stop` | Request Stop for the active run. |

Reopen a conversation by name with `yohaku chat --resume first-run`, or use `yohaku chat --last` for the latest conversation with a message. Run `yohaku chat --list` from the shell to discover session names. Use the same worker socket if you forwarded it over SSH. The worker stores chat history alongside its runs, so [paired phone channels](away-controls.md) can open the same session.

Use `yohaku chat --fork first-run --name alternate` to try a new direction with the completed messages and images. The fork starts with its own run history.

Use `/attach path/to/image.png` in an open conversation, or `--image` when starting or reopening it. Attach up to three small images with a combined data URL limit of 200 KiB. Combine `--image` with `--prompt` for a single reply on stdout. Use `--prompt -` to read the message from stdin.

~~~sh
yohaku chat --last --image preview.jpg --prompt 'Describe this image.'
printf 'Make that shorter.\n' | yohaku chat --last --prompt -
~~~

For a known result, supply its digest when opening the session.

~~~sh
digest=$(printf 'ready\n' | sha256sum | cut -d ' ' -f1)
~/.local/bin/yohaku chat --name ready-demo --artifact-sha256 "$digest"
~~~

Then enter `/run Write ready followed by one newline to the file result.` You can leave and come back by session name. A run can execute independent steps concurrently within its existing sandbox, deadline, and model-call budget. If an essential input is missing, the agent can tell you what it needs through `/status`.

Add `--agent` to let the model decide when a plain message calls for a verified job. It uses the run options you supplied when opening the chat. Keep a verifier configured on the worker, or supply `--artifact-sha256` for a known result. For example, launch the session below and type “Could you write ready followed by one newline to the result file?”

~~~sh
digest=$(printf 'ready\n' | sha256sum | cut -d ' ' -f1)
yohaku chat --name agent-demo --agent --artifact-sha256 "$digest"
~~~

`--agent --prompt` prints the verified artifact for a job or the reply for a question. The CLI reports the run ID on stderr so a script can find accepted work after disconnecting.

For scripts, add `--json` to `--prompt` to stream events on stdout.

~~~sh
yohaku chat --last --json --prompt 'What did we decide?'
~~~

`chat.started` includes the session and turn IDs. A text reply streams `chat.delta` fragments and ends with the full text in `chat.completed`. An agent job emits `run.started` with its ID, followed by `run.finished` with the final phase. Fetch a successful job's bytes with `yohaku artifact RUN_ID`.

## Apply a verified patch

With a [repository and verifier configured on the worker](#verify-results-you-cannot-predict), open a conversation pinned to the local checkout's current commit. Ask the agent for the change and request a Git diff as the result.

~~~sh
base=$(git rev-parse HEAD)
yohaku chat --agent --revision "$base" --name repo-change
~~~

After the worker returns a run ID, have the agent review the patch in a fresh snapshot of its pinned commit. Then check whether Git can apply it to your local checkout.

~~~sh
yohaku review RUN_ID
yohaku apply --check RUN_ID
yohaku apply RUN_ID
git status --short
git diff
~~~

Use `review --focus 'Look for regressions in the parser' RUN_ID` to guide the review. The worker checks the report format and requires every finding to name a file in the patch. `--json` prints the report for scripts, and `--detach` returns a separate review run ID that accepts the normal `wait`, `artifact`, and `stop` commands. Reviews use the worker's existing 48 KiB snapshot input limit.

Use `--directory` to select a different checkout. Git checks the patch against the pinned commit and leaves changes unstaged. Its applicability check covers the affected paths, and the worker’s verifier determines what else the patch must pass before delivery.

## Connect MCP tools

Register servers on the Linux worker host. List the tools that the agent may use from each server.

~~~sh
yohaku mcp add notes --read-tool search_notes --write-tool append_note -- /usr/local/bin/notes-mcp
yohaku mcp add issues --shared --url https://mcp.example.com/mcp --bearer-token-env ISSUES_TOKEN --read-tool list_issues
yohaku mcp list
yohaku mcp get notes
~~~

The stdio executable runs as the worker user. Use `--env NAME` to pass a named variable from the worker environment to that executable. For an authenticated HTTPS server, put the token in the specified worker environment variable. The registration stores the variable name. If a variable is missing, only jobs that request that server are rejected.

Restart the worker to load registrations from `~/.config/yohaku/mcp.json`. When launching a worker manually, use `serve --mcp-config PATH` to select another file. Use `yohaku mcp remove NAME` to remove a registration before restarting.

Use `--shared` for a server that should be available to your CLI and Telegram jobs by default. The agent can search the allowed tools and load a schema when it needs one. An explicit `--mcp` list selects the servers for that run. Repeat the flag to select multiple servers.

~~~sh
yohaku chat --agent --mcp notes --name notes-work
~~~

MCP results use the worker's normal verification and delivery flow. If the worker loses the reply to a tool call, the run surfaces the uncertain result for review.

### Generate and edit images with GPT Image

Add `OPENAI_API_KEY` to the worker's private `~/.config/yohaku/worker.env` file and register the bundled image tool. OpenAI bills image calls to the configured API account. Your chat provider can stay the same.

~~~sh
yohaku mcp add openai-image --shared --workspace --env OPENAI_API_KEY \
  --write-tool generate_image -- /usr/bin/python3 "${XDG_DATA_HOME:-$HOME/.local/share}/yohaku/integrations/openai-image.py"
systemctl --user restart yohaku.service
~~~

Ask Yohaku to create or edit a graphic in Telegram or an agent-enabled terminal chat. In Telegram, attach reference artwork as a file to preserve the original bytes. Yohaku can choose the image tool, inspect its output, and compose the final file. [OpenAI image generation](https://developers.openai.com/api/docs/guides/image-generation)

## Give Yohaku skills and preferences

Put a skill directory containing `SKILL.md` under `~/.config/yohaku/skills/` and restart the worker. For a custom skill, give the Markdown file YAML front matter with a `name` and `description`. The agent can search installed skills and read their instructions or accompanying text resources during a job.

Tell Yohaku what to remember in the terminal or in your paired Telegram chat. For example, say “Remember to use warm gold for Bare & Fair holiday carousels.” You can correct that preference or ask Yohaku to forget it in either channel, including in a new chat. The same private worker stores your notes locally. It can also remember a reusable procedure after its run passes verification.

## Run parallel specialists

Add `--specialists` to the worker's `serve` command and restart the worker when it is idle. In your terminal chat or a paired Telegram chat, ask for the outcome as usual. The lead agent can hand independent investigations to concurrent specialists and use their findings to finish the job. For example, ask it to review a change for correctness and test coverage in parallel.

Specialists read files in the run's workspace and return their findings to the lead. The lead owns commands, changes, and final verification. All specialists count against the same run deadline and model-call budget. Use `/status` to see how many are active.

## Submit a verified run from a script

The demo wraps these CLI commands. Use the same pattern when your script knows the expected result.

~~~sh
expected=$(printf 'ready\n' | sha256sum | cut -d ' ' -f1)
run_id=$(
  yohaku start \
    --task 'Write ready followed by exactly one newline to the file result.' \
    --duration-s 90 \
    --max-model-calls 4 \
    --artifact-sha256 "$expected" |
    python3 -c 'import json, sys; print(json.load(sys.stdin)["id"])'
)
printf 'Run ID %s\n' "$run_id"
yohaku --human wait --timeout-s 95 "$run_id"
yohaku artifact "$run_id"
~~~

Save the run ID before closing the terminal. Use it again with `yohaku --human status "$run_id"`, `yohaku events --after 0 "$run_id"`, or `yohaku artifact "$run_id"`. Run controls use the local service socket by default. Override it with `--socket` or `YOHAKU_SOCKET`.

Use `yohaku start --from-run "$run_id"` with the next task and its expected result or verifier. This imports up to 48 KiB of verified result bytes from the same worker. The new run reads the snapshot at `$YOHAKU_INPUT`. You can also import a local file with `--input`.

A new CLI run gets a five-minute deadline and 20 model calls by default. Use `--duration-s` and `--max-model-calls` to change those limits. For idempotent submission, supply the same `--request-key`, `--deadline-unix-ms`, and task parameters on every retry.

| Wait status | Meaning |
| --- | --- |
| `0` | Verified result |
| `1` | Run failed |
| `2` | Needs review |
| `124` | Caller’s wait expired. The run keeps going within its own limits. |
| `130` | Run stopped |

## Verify results you cannot predict

The installed worker checks for readable text, and can open PNG, JPEG, GIF, and PDF files with the tools installed by `yohaku-telegram --web`. This checks delivery format. Use a task-specific verifier when success requires a test, expected contents, or evidence of an external change.

Start the worker with `--artifact-verifier` pointing to an executable that you control. It receives two read-only paths, the fresh candidate result and the run manifest. A successful verifier exit accepts the candidate. The worker pins the verifier to the run and records the submitted bytes’ SHA‑256. Current clients retrieve verified results up to 16 MiB, including through a forwarded worker socket. The legacy JSON byte-array response supports up to 1 MiB.

Use `--repository` on the worker and `--revision` on the run to bind the result to a full Git commit. Each run receives a private copy of the tracked tree. Use `--input` to import a small immutable input directly.

For a complete example, [audit a repository’s documentation links](repository-run.md) and retrieve the independently verified report from a new terminal.

## Connect over SSH

Forward the user’s private worker socket. Substitute the actual socket path for the remote service account and give the CLI the local endpoint.

~~~sh
socket_dir=$(mktemp -d)
ssh -N -o ExitOnForwardFailure=yes \
  -L "$socket_dir/worker.sock:/absolute/worker/state/worker.sock" worker-host
~~~

In a second terminal, set `YOHAKU_SOCKET` to that local socket path, or pass it with `--socket`. A closed tunnel leaves accepted work with the worker. A fresh tunnel can reconnect to the same run ID. The [Rust client](../src/client.rs) uses the same protocol.

## Troubleshooting

- **User service unavailable.** Run under a signed-in Linux user with a working systemd user manager. Use `systemctl --user status yohaku.service` to inspect it.
- **Host preflight fails.** Run `./install.sh --setup-host` from the extracted archive to see the failing check. For the Bubblewrap loopback error, see [Ubuntu host setup](#ubuntu-host-setup).
- **Provider request fails.** Check endpoint, protocol, model and credentials in `worker.env`, then restart the service. Read `journalctl --user -u yohaku.service -n 40 --no-pager` for the failure reason.
- **Needs review.** Inspect the run and event history. Verify the outcome of the uncertain work in the underlying system before deciding what to do next.
