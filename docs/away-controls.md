# Use Yohaku from your phone

Pass --away-controls when starting a run to offer controls through the separate notification service. The run keeps going within its original budget while it waits for the owner. Continue acknowledges the current run. Stop uses the same durable fence as the local CLI. You can also use either command from the terminal.

The service sends Telegram inline buttons to a configured private chat and sends an owner control link through Kageha Personal's paired iMessage API. The iMessage link opens a read-only view until the signed-in owner submits a form. The link preview sends no command to the worker.

## Set up Telegram

1. Install Yohaku on Ubuntu 24.04 and connect a live model provider. [Provider setup](quickstart.md)
2. Create a dedicated bot with [@BotFather](https://t.me/BotFather). Run `~/.local/bin/yohaku-telegram`, paste the bot token at the hidden prompt, and send the displayed pairing code to that bot. The setup command installs its relay runtime when needed and starts the user service.
3. Send “Create a short Markdown checklist for getting a shipment ready and send it here.” Yohaku starts the job and returns the checklist. Ask a follow-up in the same conversation or resume the terminal session printed at pairing time.

To give jobs web access and enable image and PDF tools, use `~/.local/bin/yohaku-telegram --web` in step 2. The command can also update an existing pairing after active jobs finish. It uses sudo for missing Ubuntu packages and enables isolated networking for Telegram jobs. Then try “Read the public product page at bareandfair.ca and turn it into a five-slide Instagram carousel.”

## Run a task and follow up in Telegram

Describe the outcome in your own words or use `/run TASK` to start a job directly. The installed worker checks that text is readable and that supported images and PDFs can open when their tools are installed. For task-specific checks, [configure a verifier](quickstart.md#verify-results-you-cannot-predict) or use `/run --sha256 EXPECTED_DIGEST TASK` when you know the exact result bytes. Use `/status` while Yohaku works. Reply to an image, animation, or carousel with `/result` to download its original file at full quality.

Yohaku posts the outcome as a reply to the original Telegram request when the job finishes. It keeps that delivery scheduled if you leave the chat or restart the relay.

Ask for a revision in plain text, such as “Make the carousel more polished.” Yohaku can reopen the exact file it last delivered in that conversation, even after a failed revision. It can also read the earlier working files when the two jobs have matching access. Attach a photo with your direction to give the job a read-only copy of the image preview. Earlier attachments stay associated with their original messages.

For a manually configured pairing without chat jobs, set `"run_from_chat": true` in the `telegram` section of the relay configuration and restart the relay. If you configured a GitHub repository, ask “Can you fix the failing check and open a draft PR?” `/fix TASK` starts the same workflow directly.

## Send and receive attachments in Telegram

Send a photo, video, PDF, or text-based file in the private chat. Add your question as the caption, or send the file by itself for a brief description. The worker uses the most recent image or sampled video frames for follow-ups. Install `ffmpeg` and `poppler-utils` on the relay host for media and PDF reading. Files are limited to 16 MiB.

Videos are sampled visually without audio transcription. For PDFs Yohaku uses a text excerpt, or the first page image if the file is scanned. CSV, JSON, Markdown, and plain text files provide text excerpts. Other files are acknowledged by name. Media that a Telegram client cannot render inline arrives as a downloadable file.

### Talk to Yohaku with voice notes

Send a Telegram voice note of up to three minutes and Yohaku replies in the same chat. Follow up by voice or text. The relay transcribes the recording locally and adds the transcript to the chat context used by the configured model.

To enable voice notes, install FFmpeg, Bubblewrap, and a CPU build of `whisper-cli` with a Whisper model on the relay host. Set `telegram.transcription.executable` and `telegram.transcription.model` to their absolute paths in `away.json`, run `--check-config`, and restart the relay. A multilingual model supports automatic language detection. [whisper.cpp CLI](https://github.com/ggml-org/whisper.cpp/tree/master/examples/cli)

For spoken replies, install `piper-tts` in a Python virtual environment and download a voice for your preferred language. Set `telegram.synthesis.environment` to the absolute path of the virtual environment and `telegram.synthesis.model` to the absolute path of the voice's `.onnx` file. Keep its `.onnx.json` next to it. Yohaku then replies to voice notes with a playable voice note and a text caption. Typed messages receive text replies, and text is also used if synthesis fails. [Piper CLI](https://github.com/OHF-Voice/piper1-gpl/blob/main/docs/CLI.md)

## Configure the service

Use Node.js 24 on the worker host. Save the configuration below as `~/.config/yohaku/away.json` with mode `0600`. The user service runs under the same account as the worker. Configure Telegram, iMessage, or both.

| Key | Value |
| --- | --- |
| worker_socket | Absolute path to the worker's private socket |
| database | Absolute path to the durable SQLite database, such as `~/.local/state/yohaku-away/away.sqlite` with the home directory expanded |
| port | Loopback listener port |
| public_url | HTTPS origin that serves the owner controls |
| owner | For iMessage review links, the account identifier supplied by your authenticated reverse proxy |
| proxy_secret | For iMessage review links, a secret of at least 32 characters shared only with that proxy |
| telegram | Bot token, numeric IDs in `owner` and `chat`, and either `polling: true` or a `webhook_secret` |
| imessage | Kageha Personal API endpoint and its paired one-conversation API token |

Install the service from the preview directory.

~~~sh
install -d "$HOME/.local/share/yohaku/integrations" "$HOME/.config/systemd/user"
install -m 644 integrations/{away,telegram-chat,github-fix}.mjs "$HOME/.local/share/yohaku/integrations/"
install -m 644 deploy/yohaku-away.service "$HOME/.config/systemd/user/yohaku-away.service"
node integrations/away.mjs --check-config "$HOME/.config/yohaku/away.json"
~~~

The configuration check validates the file and URLs without contacting the worker or delivery services. When using an HTTP listener, the service begins polling after the listener binds successfully.

After configuring polling or the HTTPS proxy, start the notification service.

~~~sh
systemctl --user daemon-reload
systemctl --user enable --now yohaku-away.service
systemctl --user status yohaku-away.service
~~~

## Use Telegram polling

Set `"polling": true` in the `telegram` object and clear any existing webhook for that bot before starting the service. With Telegram alone, the service makes outbound requests and does not need `port`, `public_url`, or an HTTPS proxy. Run `--check-pairing` to check that the bot can see the private chat and has no webhook. [Telegram Bot API polling](https://core.telegram.org/bots/api#getupdates)

## Fix a GitHub check from Telegram

Pair your private Telegram chat and configure the worker for one GitHub checkout. Start it with `--repository /absolute/path/to/checkout` and `--repository-verifier ~/.local/share/yohaku/github-patch.sh`. The GitHub verifier handles jobs pinned to the checkout. Keep the installed `--artifact-verifier` for other jobs in the same conversation. The extracted release contains the verifier scripts at its root, and the source checkout keeps them under `deploy/`.

Add a `github` entry to your private relay configuration.

~~~json
"github": {
  "repo": "OWNER/REPO",
  "base": "main",
  "checkout": "/absolute/path/to/checkout",
  "token": "REPOSITORY_SCOPED_GITHUB_TOKEN",
  "check": ["python3", "-m", "unittest", "discover"]
}
~~~

Grant the token Contents and Pull requests write access to this repository. Set `check` to the command that proves the fix. The same command is available to the agent and runs again in a clean sandbox with the patch applied. Install its dependencies in the host toolchain before use. For a check the patch should be unable to change, put its assertions in the operator-configured command. [GitHub App permissions](https://docs.github.com/en/apps/creating-github-apps/registering-a-github-app/choosing-permissions-for-a-github-app)

Send `/fix Investigate and fix the failing check`. Yohaku pins the base commit, lets the agent investigate and prepare a patch, and opens a draft pull request once the clean check passes. `/result` shows the link or the current publication status. The relay records the validated commit before writing and finds an existing PR by the same branch and commit after a restart. The draft link stays in the saved conversation, so you can retrieve it from Telegram or ask for it again after resuming in the terminal. `/stop` can cancel before publication starts.

## Extend Yohaku

- **Research.** Run `yohaku-telegram --web` or configure [isolated network access](browser-execution.md#run-owned-browser) manually and set `"run_network": true` in the relay config. Give the agent a question and the sources or kind of evidence you need. The agent decides what to look up and how to divide the work.
- **Media.** Give the worker tools such as FFmpeg and Poppler. Start it with `--artifact-verifier ~/.local/share/yohaku/media-verifier.sh` to check a visual stream or a PDF with pages. Ask for an image, GIF, MP4, PDF, or image carousel. For a carousel of two to ten slides, the agent can mark a PDF with the subject `Yohaku image carousel`. The relay renders it as one photo album and keeps the verified PDF available through `yohaku artifact`. Ordinary PDFs arrive as documents. Add any checks specific to your task in your own verifier.
- **Parallel work.** The lead agent can run independent commands in its workspace and delegate analysis to read-only specialists. Set `"run_max_model_calls": 44` in the relay configuration if your jobs need more than the default 20 calls. [Specialist setup](quickstart.md#run-parallel-specialists)
- **Your own integration.** Start a job, read its events, and retrieve the result through the [CLI](quickstart.md#submit-a-verified-run-from-a-script) or the [Rust client](../examples/preview.rs). Use the same request key and deadline when retrying admission.

## Connect the HTTPS proxy and Telegram webhook

For iMessage review links, you can use your existing sign-in proxy. Route `/review/*` through authentication, replace any client-supplied `X-Yohaku-Authenticated-Owner` and `X-Yohaku-Proxy-Secret`, and pass the authenticated account and configured secret. The origin check also binds form submissions to the configured HTTPS origin.

The bundled [Caddy site](../deploy/away.Caddyfile) provides a single-owner HTTPS setup. Import it into your Caddy configuration and supply the following environment variables to Caddy. Generate the password hash with `caddy hash-password`. [Caddy authentication](https://caddyserver.com/docs/caddyfile/directives/basic_auth)

| Variable | Value |
| --- | --- |
| `YOHAKU_CONTROL_HOST` | Hostname for the HTTPS control site |
| `YOHAKU_AWAY_PORT` | The configured loopback listener port |
| `YOHAKU_OWNER` | The same owner account as in `away.json` |
| `YOHAKU_OWNER_PASSWORD_HASH` | The owner's password hash |
| `YOHAKU_PROXY_SECRET` | The same private shared secret as in `away.json` |

Route `/telegram` directly to the loopback listener and register its public HTTPS URL as the bot webhook with the corresponding `webhook_secret`. Telegram sends `X-Telegram-Bot-Api-Secret-Token`. The service checks it alongside the callback owner and private chat. [Telegram Bot API](https://core.telegram.org/bots/api#setwebhook)

Check the pairing after opening the private chat with the bot and starting the paired Personal bridge.

~~~sh
node integrations/away.mjs --check-pairing "$HOME/.config/yohaku/away.json"
~~~

This looks up the Telegram webhook and private chat if configured. For iMessage, it checks for a recent heartbeat from the Personal bridge. It sends zero messages. Each configured channel should report `ready`. Actual delivery and owner actions are verified by the live test below. [Telegram webhook and chat lookups](https://core.telegram.org/bots/api#getwebhookinfo)

The iMessage API receives the same Idempotency-Key across retries. Telegram replies stay queued through rate limits and failures to connect. If Telegram may have received a reply before the response was lost, use `/result` to retrieve the verified job result. Run controls have their own durable identities, so a retried phone action cannot stop a different run.

## Continue a terminal chat by phone

Create a named terminal chat with `yohaku chat --name work` on the worker. Add `"chat_session": "work"` to your existing private `away.json`. The terminal and paired phone channels then send turns to the same worker session. Reopen the transcript with `yohaku chat --resume work`.

The paired operator's [skills and preferences](quickstart.md#give-yohaku-skills-and-preferences) are available even when the terminal and phone use different sessions on the same worker.

- **Telegram.** With a webhook, include both `message` and `callback_query` in its allowed updates. Polling mode subscribes to both automatically. The service checks the sender and conversation before accepting a message.
- **iMessage.** Set `inbox_after` inside the existing `imessage` config. Read the paired API’s `GET /v1/inbox?after=0` with its API bearer token and use the current `next` cursor to start after existing messages. If there are 100 entries in a page, follow `next` until you reach the end. Use 0 for a fresh empty inbox. The service keeps advancing this cursor in its database. In a paired self-chat, use the bridge’s configured input prefix.

Send a plain message to add a chat turn. Use `/run TASK` to submit a job with the worker’s configured artifact verifier, `/status` to check its progress, `/result` to fetch the latest result, `/context` to see its input scope, and `/stop` to stop it. Phone replies arrive in the originating channel when the reply completes. Reopen the terminal chat to read a recent reply in full if the phone channel shortened it.

The service keeps its inbound message IDs and delivery receipts in the away database. Keep that database with the same pairings across restarts and use a new away database when changing the paired accounts.

The local tests exercise both phone routes against the Linux worker. They cover a delivery failure while the run keeps going and simultaneous Stop requests that produce one durable Stop. The Personal integration test uses Kageha Personal's actual HTTP API and SQLite queue. The deployment test runs the notification service under systemd behind Caddy with a trusted local TLS certificate. It verifies owner authentication, same-origin checks, and delivery deduplication after restart. Live delivery requires a configured Telegram bot and paired Kageha Personal iMessage service.

## Verify one run from both phones

Use the approved private recipients, a dedicated fixture worker and a fresh away database. From a source checkout, build the developer fixture binary and choose the path for the private test configuration.

~~~sh
cargo build --locked --features test-fixture
away_config=/absolute/private/path/phone-proof.json
worker="$PWD/target/debug/yohaku"
worker_state=$(mktemp -d "$HOME/yohaku-phone-proof.XXXXXX")
worker_socket="$worker_state/worker.sock"
printf 'Use worker socket %s in the test configuration\n' "$worker_socket"
~~~

Set `worker_socket` to that path in the test configuration. Connect the test HTTPS origin and loopback port using the steps above. When both channels report `ready`, start the fixture worker.

~~~sh
node integrations/away.mjs --check-pairing "$away_config"
systemd-run --user --unit=yohaku-phone-proof --collect --property=Delegate=yes \
  --property=Type=notify "$worker" serve --fixture --state-dir "$worker_state"
~~~

Start the away service in a second terminal with `node integrations/away.mjs /absolute/private/path/phone-proof.json`. Back in the first terminal, start one run. It has a 15-minute deadline so the owner can respond from both conversations.

~~~sh
deadline=$(($(date +%s%3N) + 900000))
digest=$(printf 'yohaku fixture\n' | sha256sum | cut -d ' ' -f 1)
run_id=$("$worker" start --socket "$worker_socket" \
  --request-key "phone-proof-$deadline" --task fixture-stop --away-controls \
  --deadline-unix-ms "$deadline" --artifact-sha256 "$digest" |
  python3 -c 'import json, sys; print(json.load(sys.stdin)["id"])')
printf 'Run ID %s\n' "$run_id"
~~~

Confirm one notice arrived in each conversation. In Telegram, tap **Continue**. After it replies with the current phase, open the iMessage link, sign in, and tap **Stop**.

Read the private receipt using the same config and run ID. Then verify that the worker reports the run as stopped and its cgroup is gone.

~~~sh
node integrations/away.mjs --run-status "$run_id" "$away_config"
status=0
"$worker" wait --socket "$worker_socket" --timeout-s 10 "$run_id" || status=$?
cgroup=$(systemctl --user show -p ControlGroup --value yohaku-phone-proof.service)
test "$status" -eq 130 && test -n "$cgroup" && test ! -e "/sys/fs/cgroup$cgroup/yohaku-$run_id"
~~~

Expect `continue` acknowledged via `telegram`, `stop` acknowledged via `imessage`, and exit status 130 from `wait`. A delivery status of `submitted` records that Telegram accepted the request or that Kageha Personal accepted the message into its queue. The owner actions verify that both controls reached the phone and operated on the same run. Older acknowledged actions can have a `null` channel. The receipt reads only the private local database and excludes credentials and control links.

After collecting the receipt, stop the foreground away process and run `systemctl --user stop yohaku-phone-proof.service`.
