# Yohaku Reference

Complete CLI, Telegram, browser, secrets, scheduling, and session reference.

---

## Installer & Guided Setup

The one-line installer downloads the latest prebuilt release binary (skipping re-downloads if already up to date; targeted `--only` runs reuse an existing installed binary unless `--force` is set), enforces SHA-256 checksum verification on downloads, updates `PATH`, and walks through model, Telegram (with single-use `/start <code>` owner pairing), Chrome CDP, `cloudflared` remote handoff, and background service setup while preserving unrelated `config.env` settings.

```sh
# Full install + guided setup (macOS & Linux)
curl -fsSL https://raw.githubusercontent.com/veerupandey/yohaku/main/install.sh | sh

# Re-run a single setup section without re-downloading
curl -fsSL https://raw.githubusercontent.com/veerupandey/yohaku/main/install.sh | sh -s -- --only telegram
curl -fsSL https://raw.githubusercontent.com/veerupandey/yohaku/main/install.sh | sh -s -- --only browser,handoff

# Binary-only / scripted install
curl -fsSL https://raw.githubusercontent.com/veerupandey/yohaku/main/install.sh | sh -s -- --no-setup
```

Supported flags: `--only <model|telegram|browser|handoff|service>` (PowerShell: `-Only`), `--no-download` (`-NoDownload`), `--force` (`-Force`), `--no-setup` (`-NoSetup`). Optional env overrides: `YOHAKU_INSTALL_DIR`, `YOHAKU_CONFIG_DIR`, `YOHAKU_STATE_DIR`, `YOHAKU_NO_MODIFY_PATH=1`, `YOHAKU_NO_SETUP=1`.

## Build from Source

```sh
cargo build --release
cp target/release/yohaku ~/.local/bin/yohaku

# Optional: minimal binary without the interactive line editor (plain stdin fallback)
cargo build --release --no-default-features
```

## Interactive CLI Chat

Run `yohaku` (or `yohaku chat`) to start an interactive terminal session. If a background daemon is running, CLI chat connects to it automatically so terminal and Telegram share the same live sessions; otherwise it runs locally in-process.

- **Project directory workspaces:** launching `yohaku` (or `yohaku chat`) inside a project directory automatically infers its git root (or current folder), opens a dedicated per-project session (e.g. `kageha_rust`), and remembers the directory in `sessions/<id>/workspace.txt` so every `bash` command runs there, `AGENTS.md`/`CLAUDE.md` is detected, and Telegram can join the same project workspace via `/use <project>`. Pass `yohaku -w <dir>` (or `-w .` to pin a subdirectory) or switch in-chat with `/workspace <dir>`. Launching from `/`, `$HOME`, or the state directory uses the `default` session; non-existent or deleted workspace directories fail cleanly instead of being silently created.
- **Session discovery & resume:** run `yohaku resume [query]` to pick a recent session by number or keyword (showing relative time, turn count, bound workspace, and a title preview preferring the newest ≥3-word prompt, with bounded heuristic hiding of empty and automated worker sessions) or `yohaku sessions [query]` (rich table searching IDs + bounded prompt previews on a TTY; bare ID-filtered names when piped). Resuming an existing session shows a 2-line recap of the last exchange when available in the recent tail, and exiting after chatting prints a `Resume: yohaku resume <session>` hint. Inside chat, use `/sessions [filter]`, `/resume [n|query]`, strict `/use <session>`, or `/new [name]` (auto-named `<project>-2`, `chat-2`, etc.).
- **Zero-config onboarding:** running `yohaku` before configuring a model detects local logins (`codex login`, `agy`), provider API keys in your environment, and running Ollama instances, saves `~/.config/yohaku/config.env` (`0600` on Unix), and launches straight into chat. Re-run any section later with `yohaku setup --only <model|telegram|browser|service>` (`--advanced` shows reasoning effort and unattended permission options).
- **Line editing & completion:** Tab completes `/commands`, `/model` profiles and `@effort`, and `/use`/`/resume` sessions, with inline hints for slash commands. Interactive readline history is kept in memory only (seeded on startup from persisted `history.json`, skipping secret-like prompts).
- **Multi-line prompts:** wrap multi-line text in `"""` fences on their own lines (works in both default and `--no-default-features` builds), paste multi-line text directly via bracketed paste (default `line-editor` feature), or run `/compose` to draft in `$VISUAL` / `$EDITOR`.
- **Literal slashes & typo guard:** prefix with `//` to send a literal `/word` (e.g. `//model` sends `/model`). File paths (`/etc/hosts`), multi-line blocks, and multi-word prose (`/use the foo tool`, `/workspace is broken, fix it`) pass straight through to the model; close command typos (`/modle`) suggest the match without auto-executing.
- **Live progress & turn cancellation:** interactive terminals show a single-row status line (active round, tool progress, elapsed time). On Unix, press `Ctrl-C` during a turn to cancel only that turn and stay in chat; press `Ctrl-C` twice at an empty prompt (or type `/quit`) to exit.
- **Uncaged parity:** interactive UX operates strictly in the terminal/command layer — ordinary user prompts and model requests are byte-identical across `yohaku`, `yohaku chat -p`, and `--json`.

| Group | CLI Chat Commands |
| --- | --- |
| **Chat** | `/help` · `/new [name]` · `/use <session>` · `/resume [n\|query]` · `/sessions [filter]` · `/workspace [dir]` · `/status [session]` · `/reset` · `/stop [session\|all]` |
| **Model** | `/model [profile\|model\|@effort\|add\|rm\|default]` · `/meter` |
| **Memory** | `/memory` · `/consolidate [session\|all]` · `/skills` |
| **Connect** | `/telegram [status\|unpair]` · `/cdp` · `/handoff <secret NAME \| browser>` |
| **Tools** | `/schedules` · `/secrets` · `/doctor` · `/image <path>` · `/compose` |
| **Exit** | `/quit` (`/exit`) |

## Model Configuration & Switching

`yohaku setup` writes `~/.config/yohaku/config.env` (`%APPDATA%\yohaku\config.env` on Windows; `0600` on Unix). For headless/scripted installs, set `YOHAKU_NO_SETUP=1` when running `install.sh` / `install.ps1` and configure env vars directly. No default model name is hardcoded.

| Protocol (`YOHAKU_MODEL_PROTOCOL`) | Required Env Vars |
| --- | --- |
| `openai_responses` | `OPENAI_API_KEY`, `OPENAI_MODEL` (or `YOHAKU_MODEL_NAME`) |
| `codex` | `OPENAI_MODEL` (or `YOHAKU_MODEL_NAME`) + `codex login` (`~/.codex/auth.json`) |
| `agy` | `YOHAKU_MODEL_NAME` (or `AGY_MODEL`) + `agy login` (`agy` on `PATH`; optional `YOHAKU_AGY_PERMISSIONS=skip`, `YOHAKU_AGY_BIN`) |
| `anthropic_compat` | `ANTHROPIC_API_KEY`, `ANTHROPIC_MODEL` (or `YOHAKU_MODEL_NAME`) |
| `gemini` | `GEMINI_API_KEY` (or `GOOGLE_API_KEY`), `GEMINI_MODEL` (or `YOHAKU_MODEL_NAME`) |
| `openai_compat` | `OPENAI_BASE_URL`, `OPENAI_MODEL` (or `YOHAKU_MODEL_NAME`), optional `OPENAI_API_KEY` |

Every model request carries a stable per-conversation `CommandCode-Session-Id: yohaku-<session>-<id>` header (persisted in `conversation-id.txt`, rotated on `/reset` and `--fresh`, and shared with the Responses `prompt_cache_key`), satisfying the Command Code Provider API session requirement (`/provider/v1`, enforced from 2026-12-23 00:00 UTC) and improving prompt-cache hits on MOAT (`/inference/v1`); other providers ignore it.

Optional model env vars: `YOHAKU_REASONING_EFFORT` (`none`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`, `default` — maps to Anthropic extended thinking `budget_tokens` on `anthropic_compat`, and automatically retries without effort if a model rejects reasoning/thinking), `YOHAKU_CONTEXT_WINDOW`, `YOHAKU_MAX_OUTPUT_TOKENS`, `YOHAKU_NO_STREAM=1`, `YOHAKU_ATIF_PATH`, and optional per-profile `[meter]` pricing (`YOHAKU_PRICE_IN`, `YOHAKU_PRICE_CACHE_WRITE`, `YOHAKU_PRICE_CACHED`, `YOHAKU_PRICE_OUT`, `YOHAKU_LONG_CTX_THRESHOLD`, `YOHAKU_LONG_CTX_MULT`).

**Multi-provider profiles & live switching:** add named provider profiles (1–64 chars, starting with a letter or digit) in `~/.config/yohaku/providers/<name>.env` (`0700` dirs, `0600` files on Unix) via `yohaku model add` (or `/model add` inside CLI chat), then switch mid-conversation without restarting. Inside CLI chat, `/model add` runs a best-effort zero-token credential/model check when supported and switches onto the new profile immediately (or stays on your current model if no API key was entered for a keyed provider). When an active saved profile is deleted externally, daemon/Telegram turns and effort switches refuse to fall back silently to the base provider:

```sh
yohaku model [list|ls]                                   # Show active model, saved profiles & any active cooldowns
yohaku model health [--reset] [name]                     # Inspect or clear provider credit/quota/rate-limit cooldowns
yohaku model add [name]                                  # Interactive wizard (OpenAI, Anthropic, Gemini, Ollama/vLLM/OpenAI-compat, Codex, OpenRouter, agy)
yohaku model add my-vllm --protocol openai_compat \
  --url https://api.example.com/v1 --model my-model --api-key-stdin
yohaku model add ollama --protocol ollama --model llama3 # Scripted creation (--protocol, --model, --url, --effort, --api-key-stdin)
yohaku model add agy --protocol agy --model gemini-4-neon-high --agy-skip-permissions
yohaku model default <name>                              # Promote a saved profile to the persistent default in config.env
yohaku model rm <name>                                   # Remove a saved provider profile (aliases: remove, delete)
yohaku chat --model <model[@effort]>                     # Override model / reasoning effort for a run
yohaku chat --model <profile>[:<model>][@<effort>]       # Switch provider profile (and optional model/effort)
```

Live in **CLI chat** and **Telegram** (keeps the same conversation history across providers):
- `/model` or `/model list` (`ls`) — show active model & saved profiles
- `/model <profile|model> [effort]` · `/model @<effort>` · `/model default[:<model>]`
- CLI chat also supports `/model add [name]` (interactive wizard; switches immediately when credentials are present) and `/model rm <name>` in-place. Named presets (`groq`, `deepseek`, `together`, `fireworks`, `mistral`, `xai`) pre-fill the endpoint URL automatically; for any other OpenAI-compatible server (LiteLLM, vLLM, llama.cpp, Ollama, custom URL), pick option `4` and enter the base URL (e.g. `https://.../v1`), optional API key, and model name.

**Multi-pool credit/quota routing & instant mid-turn failover:** configure ordered fast and frontier provider pools so Yohaku automatically routes turns via hysteresis and fails over mid-turn when a provider runs out of credits or hits rate limits (`YOHAKU_ROUTE_MODE=auto`):

```sh
# In ~/.config/yohaku/config.env
YOHAKU_ROUTE_FAST=cmd,codex,openai,gemini
YOHAKU_ROUTE_FRONTIER=codex:gpt-6.3-astra,openai:gpt-6.3-astra,gemini:gemini-4-neon
YOHAKU_ROUTE_MODE=auto

yohaku chat --route 'fast1|fast2,frontier1|frontier2' --route-mode auto -p "Investigate flaky test"
```

## Signed-In Browser & Isolated Profiles

```sh
yohaku browser [url]                                        # Launch persistent signed-in Yohaku Chrome (CDP port 9222)
yohaku browser --profile worker-1 --port 0 --headless --json # Isolated parallel browser instance
yohaku browser ls [--json]                                  # List live Yohaku-managed browsers
yohaku browser tabs [--profile worker-1] [--json]           # List open page tabs via CDP
yohaku browser stop <profile> | --all                       # Gracefully close managed Chrome via CDP Browser.close
```

## Blind Secrets, 1-Time Handoffs & Human Decisions

Passwords never touch Telegram or LLM APIs. Values live in macOS Keychain (saved via stdin), Windows DPAPI, 1Password (`op://`, fail-closed), or a `chmod 600` vault, are injected as `YOHAKU_SECRET_*`, and are automatically redacted across chunk boundaries from tool outputs. Provider API keys (`OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, `GEMINI_API_KEY`, `GOOGLE_API_KEY`) are stripped from spawned shells by default (set `YOHAKU_EXPOSE_PROVIDER_KEYS=1` to opt in). Handoff tunnels start lazily on demand and idle-reap automatically.

```sh
yohaku secret set store_api_key     # Hidden prompt -> OS keychain / vault
yohaku secret list                  # Lists YOHAKU_SECRET_* names only (never values)
yohaku secret delete store_api_key  # Remove stored secret
yohaku handoff secret store_api_key # 1-time mobile link (auto-resumes session on save)
yohaku handoff browser [filter]     # 1-time live browser view (click/drag/scroll/select picker/tab switcher; auto-resumes on Done — Hand Back)
yohaku handoff ask "Publish v0.5?" --opt Ship --opt Hold  # Non-blocking Telegram inline buttons (zero tunnel) or 1-time web link; wakes session via events/
```

## Always-On Background Service & Diagnostics

```sh
yohaku service install    # Auto-starts daemon + Telegram on login (launchd / systemd / Task Scheduler)
yohaku service status     # Check live status
yohaku service ping       # Silent exit-code check (0 if daemon is reachable, 1 otherwise)
yohaku service logs       # View recent logs
yohaku service start      # Start or restart the background service
yohaku service stop       # Stop the background service
yohaku service uninstall  # Remove the background service

yohaku doctor             # Fast offline config, daemon, browser & tool check
yohaku doctor --live      # Also runs zero-token live model & Telegram API checks
```

## Proactive Schedules, Events & Telegram Helpers

```sh
yohaku schedule add --in 2h "Check kageha.ca uptime and inbox alerts"
yohaku schedule add --every 15m --when "./check-inbox.sh" "Process new messages"   # Zero-token gate (exit 0 wakes, exit 1 silent)
yohaku schedule list
yohaku schedule remove <id>
yohaku emit -s research --from ci "Build #42 failed" [-f build.log]                # Durable event spool (steers active or wakes idle session)
yohaku see screenshot.png [--note "Check header alignment"]                        # Snapshot & attach local image(s) at tool boundary
yohaku notify "Finished auditing kageha.ca, starting bareandfair.ca..."            # Mid-task Telegram progress ping
yohaku notify -f report.pdf "Audit PDF attached"                                   # Immediate file/media push (repeatable -f)
yohaku react "🔥"                                                                  # Native emoji reaction on latest message
```

## Parallel Detached Subagents, Observability & Stop Control

```sh
yohaku chat -s worker-1 --fresh --max-rounds 8 -p "Audit kageha.ca" --json
yohaku chat -s worker-1 --fresh --detach --workspace ./worktree-a -p "Run migration"
yohaku status [-s worker-1] [--json]       # Live active turns, turn-state, and last-turn result
yohaku tail [-s worker-1] [-n 30]          # Recent daemon round/tool/event log
yohaku stop worker-1                       # Stops running session + any child subagents it spawned (including detached)
yohaku stop --all                          # Stops all running and queued sessions
```

## Autonomous Memory & Self-Learning

```sh
yohaku memory                          # View global + session memory & memory/ topic files
yohaku memory show -s <session>        # Inspect memory for a specific session
yohaku memory consolidate [-s <id>]    # Run an autonomous memory/skill consolidation pass now
```

Useful env overrides: `YOHAKU_MAX_ROUNDS` (default `1000`, clamped `1`–`10000`, hard per-turn cap on execution-enabled model rounds — same `1`–`10000` clamp as `--max-rounds`; exhausting the cap allows one final execution-disabled wrap-up inference), `YOHAKU_CHECKPOINT_ROUNDS` (default `50`, advisory self-check interval; `0` disables), `YOHAKU_CONSOLIDATE_MAX_ROUNDS` (default `50`, clamped `1`–`10000`, cap for both automatic and manual memory consolidation), `YOHAKU_CONTEXT_WINDOW` (overrides effective working window in `[meter]`), `YOHAKU_MAX_OUTPUT_TOKENS` (caps per-request output tokens), `YOHAKU_ATIF_PATH` (writes live `ATIF-v1.6` trajectory JSON), `YOHAKU_AUTO_CONSOLIDATE` (`0` disables idle daemon consolidation), `YOHAKU_MEMORY_MODEL`.

## Telegram Pairing & Commands

Connect or manage your Telegram bot anytime from the shell or directly inside CLI chat without restarting:

```sh
yohaku telegram           # Guided @BotFather setup, live token check, daemon hot-reload & 10-minute /start <code> pairing
yohaku telegram status    # Show paired bot username, owner status, and daemon bridge health
yohaku telegram unpair    # Unpair owner and clear owner binding (keeps bot token until replaced)
```

Inside CLI chat, `/telegram`, `/telegram status`, and `/telegram unpair` run the same guided flow in-place and immediately sync your sessions with your phone. Pressing `Ctrl-C` while waiting stops the terminal wait without invalidating the 10-minute pairing link.

**Telegram chat commands:** `/start`, `/help`, `/model [profile|model [effort]|@effort|default]`, `/new [name]`, `/use <name>`, `/sessions`, `/memory`, `/consolidate`, `/skills`, `/schedules`, `/secrets`, `/handoff <secret NAME | browser>`, `/reset`, `/stop [session|all]`, `/meter`, `/cdp`

Distinct Telegram sessions run concurrently without blocking slash commands, and attachments are saved directly into `$YOHAKU_INBOX`. Swiping to reply to any tracked message (including proactive alerts, albums, ask keyboards, or your own earlier messages) automatically switches the active Telegram session to that message's originating session (while replied `/reset`, `/stop`, `/meter`, `/memory`, and `/consolidate` target the replied session without changing the active session). Routes persist across restarts (bounded to 512 messages) and clear automatically on unpair, re-pair, or bot switch.

## Session Layout

State lives under `~/.local/share/yohaku/` (`%LOCALAPPDATA%\yohaku\` on Windows), with each session under `sessions/<session>/`:

| Path | Env Var | Purpose |
| --- | --- | --- |
| `sessions/<id>/workspace/` | `YOHAKU_WORKSPACE` | Persistent working directory for shell commands (or bound project directory recorded in `workspace.txt`) |
| `sessions/<id>/workspace.txt` | — | Optional canonical path binding this session to a project directory |
| `sessions/<id>/history.json` | `YOHAKU_HISTORY` | Live-editable conversation transcript (JSON; auto-reverts rejected edits, archives & trims on context overflow) |
| `sessions/<id>/memory.md` | `YOHAKU_MEMORY` | Persistent session notes (~4 KB inline budget) |
| `sessions/<id>/inbox/` | `YOHAKU_INBOX` | Incoming Telegram attachments (CLI `--image` / `/image` reads and encodes local files directly) |
| `sessions/<id>/outbox/` | `YOHAKU_OUTBOX` | Files placed here are delivered automatically with your reply and moved to `sent/` (PNGs with alpha < 250 send as lossless documents on Telegram) |
| `sessions/<id>/runs/<call-id>/` | `YOHAKU_RUN_DIR` | Immutable per-call redacted `stdout`, `stderr`, `meta.json`, and `observe.json` artifacts |
| `sessions/<id>/media/` | — | Content-addressed immutable image snapshots recorded via `yohaku see` |
| `sessions/<id>/events/` | — | Durable per-session wake event spool (`yohaku emit`, `handoff ask`, schedules; failed unrecoverable batches quarantine to `events/failed/`) |
| `sessions/<id>/control.json` | — | Compact adaptive router state (`0600` on Unix; created only when multi-pool routing is configured) |
| `sessions/<id>/meter.json`, `turn-state.json`, `last-turn.json`, `conversation-id.txt`, `.session.lock` | — | Per-session usage totals, live turn progress, last turn receipt, provider cache session ID, and cross-process flock |
| `memory.md` | `YOHAKU_GLOBAL_MEMORY` | Cross-session preferences & index (~4 KB inline budget) |
| `memory/` | `YOHAKU_MEMORY_DIR` | Free-form agent-organized long-term topic files & journals |
| `skills/` | `YOHAKU_SKILLS` | Self-learned markdown playbooks reused across sessions |
| `schedules.json` | `YOHAKU_SCHEDULES` | Proactive one-shot reminders & recurring schedules |
| `sessions/` | `YOHAKU_SESSIONS` | All past sessions (searchable via shell or `yohaku resume` / `yohaku sessions`) |
| `chrome-profile/` | `YOHAKU_CHROME_PROFILE` | Persistent signed-in Chrome profile |
| `telegram.json`, `daemon.json`, `provider-health.json`, `.projects.lock` | — | Telegram v2 pairing state, active daemon endpoint/PID, provider cooldown ledger (`0600` on Unix), and project-allocation lock |
