# Advanced phone setup

Pass --away-controls when starting a run to offer controls through the separate notification service. The run keeps going within its original budget while it waits for the owner. Continue acknowledges the current run. Stop uses the same durable fence as the local CLI. You can also use either command from the terminal.

The service sends Telegram inline buttons to a configured private chat and sends an owner control link through Kageha Personal's paired iMessage API. The iMessage link opens a read-only view until the signed-in owner submits a form. The link preview sends no command to the worker.

## Talk to Yohaku with voice notes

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

Install the service from the source checkout.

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

## Connect the HTTPS proxy and Telegram webhook

For iMessage review links, you can use your existing sign-in proxy. Route `/review/*` through authentication, replace any client-supplied `X-Yohaku-Authenticated-Owner` and `X-Yohaku-Proxy-Secret`, and pass the authenticated account and configured secret. The origin check also binds form submissions to the configured HTTPS origin.

The [Caddy site in the source checkout](https://github.com/veerupandey/yohaku/blob/main/deploy/away.Caddyfile) provides a single-owner HTTPS setup. Import it into your Caddy configuration and supply the following environment variables to Caddy. Generate the password hash with `caddy hash-password`. [Caddy authentication](https://caddyserver.com/docs/caddyfile/directives/basic_auth)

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
