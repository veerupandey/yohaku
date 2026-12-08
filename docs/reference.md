# Yohaku Reference

Complete CLI, Telegram, browser, secrets, scheduling, and session reference.

---

## Build from Source

```sh
cargo build --release
cp target/release/yohaku ~/.local/bin/yohaku
```

## Signed-In Browser & Isolated Profiles

```sh
yohaku browser [url]                                        # Launch persistent signed-in Yohaku Chrome (CDP port 9222)
yohaku browser --profile worker-1 --port 0 --headless --json # Isolated parallel browser instance
```

## Blind Secrets & 1-Time Handoffs

Passwords never touch Telegram or LLM APIs. Values live in macOS Keychain, Windows DPAPI, 1Password (`op://`), or a `chmod 600` vault, are injected as `YOHAKU_SECRET_*`, and are automatically redacted from tool outputs.

```sh
yohaku secret set workday_pass      # Hidden prompt -> OS keychain / vault
yohaku secret list                  # Lists YOHAKU_SECRET_* names only (never values)
yohaku secret delete workday_pass   # Remove stored secret
yohaku handoff secret workday_pass  # 1-time mobile link (Tailscale -> cloudflared -> localhost)
yohaku handoff browser [filter]     # 1-time live browser view (click/drag/scroll/tab switcher) for CAPTCHA / SSO / 2FA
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

## Proactive Schedules & Telegram Helpers

```sh
yohaku schedule add --in 2h "Check Gmail for interview reply"
yohaku schedule add --every 24h "Scan LinkedIn for Senior AI Engineer roles in Vancouver"
yohaku schedule list
yohaku schedule remove <id>
yohaku notify "Applied to #1, starting #2..."   # Mid-task Telegram progress ping
yohaku react "🔥"                               # Native emoji reaction on latest message
```

## Parallel Subagents, Isolated Browsers & Stop Control

```sh
yohaku chat -s worker-1 --fresh --max-rounds 8 -p "Research Acme" --json
yohaku browser --profile worker-1 --port 0 --headless --json
yohaku stop worker-1          # Stops session + any child subagents it spawned
yohaku stop --all             # Stops all currently running sessions
```

## Autonomous Memory & Self-Learning

```sh
yohaku memory                          # View global + session memory & memory/ topic files
yohaku memory show -s <session>        # Inspect memory for a specific session
yohaku memory consolidate [-s <id>]    # Run an autonomous memory/skill consolidation pass now
```

Useful env overrides: `YOHAKU_CONTEXT_WINDOW` (overrides effective working window in `[meter]`), `YOHAKU_AUTO_CONSOLIDATE` (`0` disables idle daemon consolidation), `YOHAKU_MEMORY_MODEL`.

## Telegram Commands

`/start`, `/help`, `/new [name]`, `/use <name>`, `/sessions`, `/memory`, `/consolidate`, `/skills`, `/schedules`, `/secrets`, `/handoff <secret NAME | browser>`, `/reset`, `/stop [session|all]`, `/meter`, `/cdp`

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
