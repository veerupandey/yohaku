# Yohaku Reference

Complete CLI, Telegram, browser, secrets, scheduling, and session reference.

---

## Installer & Guided Setup

The one-line installer downloads the latest prebuilt release binary (skipping re-downloads if already up to date), verifies SHA-256, updates `PATH`, and walks through model, Telegram (with live owner pairing), Chrome CDP, `cloudflared` remote handoff, and background service setup without overwriting existing `config.env` settings.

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
```

## Model Configuration & Switching

`yohaku setup` writes `~/.config/yohaku/config.env` (`%APPDATA%\yohaku\config.env` on Windows) with `0600` permissions. For headless/scripted installs, set `YOHAKU_NO_SETUP=1` when running `install.sh` / `install.ps1` and configure env vars directly. No default model name is hardcoded.

| Protocol (`YOHAKU_MODEL_PROTOCOL`) | Required Env Vars |
| --- | --- |
| `openai_responses` | `OPENAI_API_KEY`, `OPENAI_MODEL` (or `YOHAKU_MODEL_NAME`) |
| `codex` | `OPENAI_MODEL` (or `YOHAKU_MODEL_NAME`) + `codex login` (`~/.codex/auth.json`) |
| `anthropic_compat` | `ANTHROPIC_API_KEY`, `ANTHROPIC_MODEL` (or `YOHAKU_MODEL_NAME`) |
| `gemini` | `GEMINI_API_KEY` (or `GOOGLE_API_KEY`), `GEMINI_MODEL` (or `YOHAKU_MODEL_NAME`) |
| `openai_compat` | `OPENAI_BASE_URL`, `OPENAI_MODEL` (or `YOHAKU_MODEL_NAME`), optional `OPENAI_API_KEY` |

Every model request carries a stable per-conversation `CommandCode-Session-Id: yohaku-<session>-<id>` header (persisted in `conversation-id.txt`, rotated on `/reset` and `--fresh`, and shared with the Responses `prompt_cache_key`), satisfying the Command Code Provider API session requirement (`/provider/v1`, enforced from 2026-12-23 00:00 UTC) and improving prompt-cache hits on MOAT (`/inference/v1`); other providers ignore it.

Optional model env vars: `YOHAKU_REASONING_EFFORT` (`none`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`, `default` — maps to Anthropic extended thinking `budget_tokens` on `anthropic_compat`, and automatically retries without effort if a model rejects reasoning/thinking), `YOHAKU_CONTEXT_WINDOW`, `YOHAKU_MAX_OUTPUT_TOKENS`, `YOHAKU_NO_STREAM=1`, `YOHAKU_ATIF_PATH`, and optional per-profile `[meter]` pricing (`YOHAKU_PRICE_IN`, `YOHAKU_PRICE_CACHED`, `YOHAKU_PRICE_OUT`, `YOHAKU_LONG_CTX_THRESHOLD`, `YOHAKU_LONG_CTX_MULT`).

**Multi-provider profiles & live switching:** add named provider profiles (1–64 chars, starting with a letter or digit) in `~/.config/yohaku/providers/<name>.env` (`0700` dirs, `0600` files) via `yohaku model add` (or `/model add` inside CLI chat), then switch mid-conversation without restarting. If an active saved profile is deleted externally, Yohaku refuses to send prompts rather than silently falling back to the base provider:

```sh
yohaku model [list|ls]                                   # Show active model, saved profiles & any active cooldowns
yohaku model health [--reset] [name]                     # Inspect or clear provider credit/quota/rate-limit cooldowns
yohaku model add [name]                                  # Interactive wizard (OpenAI, Anthropic, Gemini, Ollama/vLLM, Codex, OpenRouter)
yohaku model add ollama --protocol ollama --model llama3 # Scripted creation (--protocol, --model, --url, --effort, --api-key-stdin)
yohaku model rm <name>                                   # Remove a saved provider profile (aliases: remove, delete)
yohaku chat --model <model[@effort]>                     # Override model / reasoning effort for a run
yohaku chat --model <profile>[:<model>][@<effort>]       # Switch provider profile (and optional model/effort)
```

Live in **CLI chat** and **Telegram** (keeps the same conversation history across providers):
- `/model` or `/model list` (`ls`) — show active model & saved profiles
- `/model <profile|model> [effort]` · `/model @<effort>` · `/model default[:<model>]`
- CLI chat also supports `/model add [name]` and `/model rm <name>` in-place.

**Multi-pool credit/quota routing & trajectory control:** configure ordered fast and frontier provider pools so Yohaku automatically routes turns via hysteresis and fails over mid-turn when a provider runs out of credits or hits rate limits (`YOHAKU_ROUTE_MODE=auto`), while `YOHAKU_CONTROL=advise` enables non-invasive EPUC/CDTC advisories and provenance tracking:

```sh
# In ~/.config/yohaku/config.env
YOHAKU_CONTROL=advise
YOHAKU_ROUTE_FAST=cmd,codex,openai,gemini
YOHAKU_ROUTE_FRONTIER=codex:gpt-6.3-astra,openai:gpt-6.3-astra,gemini:gemini-4-neon
YOHAKU_ROUTE_MODE=auto

yohaku chat --route fast1|fast2,frontier1|frontier2 -p "Investigate flaky test"
yohaku audit [-s <session>] [--json]                     # Prefix-cache & EPUC trajectory audit
yohaku rewind [-s <session>] [--to <idx>] [--apply] [--json] # Provenance-safe epistemic rewind (dry-run by default)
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

## Always-On Background Service

```sh
yohaku service install    # Auto-starts daemon + Telegram on login (launchd / systemd / Task Scheduler)
yohaku service status     # Check live status
yohaku service logs       # View recent logs
yohaku service start      # Start or restart the background service
yohaku service stop       # Stop the background service
yohaku service uninstall  # Remove the background service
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
yohaku stop worker-1                       # Stops session + any child subagents it spawned (including detached)
yohaku stop --all                          # Stops all currently running sessions
```

## Autonomous Memory & Self-Learning

```sh
yohaku memory                          # View global + session memory & memory/ topic files
yohaku memory show -s <session>        # Inspect memory for a specific session
yohaku memory consolidate [-s <id>]    # Run an autonomous memory/skill consolidation pass now
```

Useful env overrides: `YOHAKU_MAX_ROUNDS` (default `1000`, clamped `1`–`10000`, hard per-turn cap on execution-enabled model rounds — same `1`–`10000` clamp as `--max-rounds`; exhausting the cap allows one final execution-disabled wrap-up inference), `YOHAKU_CHECKPOINT_ROUNDS` (default `50`, advisory self-check interval; `0` disables), `YOHAKU_CONSOLIDATE_MAX_ROUNDS` (default `50`, clamped `1`–`1000`, cap for both automatic and manual memory consolidation), `YOHAKU_CONTEXT_WINDOW` (overrides effective working window in `[meter]`), `YOHAKU_MAX_OUTPUT_TOKENS` (caps per-request output tokens), `YOHAKU_ATIF_PATH` (writes live `ATIF-v1.6` trajectory JSON), `YOHAKU_AUTO_CONSOLIDATE` (`0` disables idle daemon consolidation), `YOHAKU_MEMORY_MODEL`.

## Telegram Commands

`/start`, `/help`, `/model [profile|model [effort]|@effort|default]`, `/new [name]`, `/use <name>`, `/sessions`, `/memory`, `/consolidate`, `/skills`, `/schedules`, `/secrets`, `/handoff <secret NAME | browser>`, `/reset`, `/stop [session|all]`, `/meter`, `/cdp`

Distinct Telegram sessions run concurrently without blocking slash commands, and attachments are saved directly into `$YOHAKU_INBOX`.

## Session Layout

Each session lives in `~/.local/share/yohaku/sessions/<session>/` (`%LOCALAPPDATA%\yohaku\sessions\<session>\` on Windows):

| Path | Env Var | Purpose |
| --- | --- | --- |
| `workspace/` | `YOHAKU_WORKSPACE` | Persistent working directory for shell commands |
| `history.json` | `YOHAKU_HISTORY` | Live-editable conversation transcript (JSON; auto-reverts rejected edits, archives & trims on context overflow) |
| `memory.md` | `YOHAKU_MEMORY` | Persistent session notes (~4 KB inline budget) |
| `../memory.md` | `YOHAKU_GLOBAL_MEMORY` | Cross-session preferences & index (~4 KB inline budget) |
| `../memory/` | `YOHAKU_MEMORY_DIR` | Free-form agent-organized long-term topic files & journals |
| `../skills/` | `YOHAKU_SKILLS` | Self-learned markdown playbooks reused across sessions |
| `../schedules.json` | `YOHAKU_SCHEDULES` | Proactive one-shot reminders & recurring schedules |
| `../sessions/` | `YOHAKU_SESSIONS` | All past sessions (searchable via shell) |
| `../chrome-profile/` | `YOHAKU_CHROME_PROFILE` | Persistent signed-in Chrome profile |
| `inbox/` | `YOHAKU_INBOX` | Incoming Telegram/CLI attachments |
| `outbox/` | `YOHAKU_OUTBOX` | Files placed here are delivered automatically with your reply (transparent PNGs send as lossless documents on Telegram to preserve alpha) |
| `runs/<call-id>/` | `YOHAKU_RUN_DIR` | Immutable per-call redacted `stdout`, `stderr`, `meta.json`, and `observe.json` artifacts |
| `media/` | — | Content-addressed immutable image snapshots recorded via `yohaku see` |
| `events/` | — | Durable per-session wake event spool (`yohaku emit`, `handoff ask`, schedules) |
| `control.json` / `provenance.json` | — | Bounded CDTC evidence/nogood ledger & HMAC-authenticated EPUC provenance state (`0600`) |
| `../provider-health.json` | — | `flock`-locked provider credit/quota/rate-limit cooldown ledger (`0600`) |
