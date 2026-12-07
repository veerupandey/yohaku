# Yohaku

**One self-contained binary. Zero Node.js, Docker, or VM required. Works on macOS, Linux, and Windows.**

Inspired by Microsoft Research’s *Freehand: The Bitter Lesson Comes to Agent Harnesses*, Yohaku gives frontier models structural freedom instead of rigid cages:

- **One tool (`bash` / PowerShell)** in a persistent workspace — background browsers stay alive across user replies.
- **Self-managed memory & compounding skills** — editable `history.json`, `memory.md`, and `$YOHAKU_SKILLS` playbooks that get smarter every day.
- **Live resource & cost meter** — context tokens, cached tokens, wall time, and estimated cost reported after each tool call (with frozen per-turn prompts for ~80–95% KV cache hit rates).
- **Full browser autonomy** — signed-in Chrome (`yohaku browser` or your personal Chrome via CDP), plus headless, private/incognito, or persistent Chromium/Playwright scripts written directly by the agent.
- **Blind secrets & 1-time phone handoffs** — passwords never touch Telegram or LLM APIs. Stored in macOS Keychain, Windows DPAPI, 1Password (`op://`), or `chmod 600` vault, injected as `YOHAKU_SECRET_*`, and auto-redacted from tool outputs.
- **Built-in Telegram & always-on service** — one binary runs both the local daemon and Telegram poller cleanly via `launchd`, `systemd`, or Windows Task Scheduler.

---

## Install (1 Line)

### macOS & Linux
```sh
curl -fsSL https://raw.githubusercontent.com/veerupandey/yohaku/main/install.sh | sh
```

### Windows (PowerShell)
```powershell
irm https://raw.githubusercontent.com/veerupandey/yohaku/main/install.ps1 | iex
```

### Build from source
```sh
cargo build --release
cp target/release/yohaku ~/.local/bin/yohaku
```

---

## 60-Second Quick Start

```sh
yohaku setup              # Choose provider, optional Telegram bot, browser & auto-start service
yohaku doctor             # Verify model, daemon, Telegram, Chrome CDP, and tools
yohaku                    # Start chatting (shares live sessions with Telegram)
```

### Connect Accounts (1 Command)
```sh
yohaku connect browser    # Launches persistent Yohaku Chrome (CDP port 9222)
yohaku connect linkedin   # Opens LinkedIn sign-in + saves linkedin.md playbook
yohaku connect gmail      # Connects Gmail via blind App Password (IMAP) or Chrome
yohaku connect 1password  # Verifies 1Password CLI (`op://` blind secret references)
```

### Manage Secrets & 1-Time Handoffs
```sh
yohaku secret set workday_pass      # Hidden prompt -> Keychain / DPAPI / chmod 600 vault
yohaku secret list                  # Lists YOHAKU_SECRET_* names only (never values)
yohaku handoff secret workday_pass  # 1-time mobile link (Tailscale -> cloudflared -> localhost)
yohaku handoff browser              # 1-time live browser view for passkeys / SSO / 2FA
```

### Always-On Background Service & Self-Upgrade
```sh
yohaku service install    # Auto-starts daemon + Telegram on login (launchd / systemd / Task Scheduler)
yohaku service status     # Check live status
yohaku service logs       # View recent logs
yohaku upgrade            # Download latest release, verify SHA-256, swap binary & restart
```

### Proactive Schedules & Telegram Helpers
```sh
yohaku schedule add --in 2h "Check Gmail for interview reply"
yohaku schedule add --every 24h "Scan LinkedIn for Senior AI Engineer roles in Vancouver"
yohaku schedule list
yohaku notify "Applied to #1, starting #2..."   # Mid-task Telegram progress ping
yohaku react "🔥"                               # Native emoji reaction on latest message
```

### Telegram Commands
`/start`, `/help`, `/new [name]`, `/use <name>`, `/sessions`, `/skills`, `/schedules`, `/secrets`, `/handoff <secret NAME | browser>`, `/reset`, `/stop`, `/meter`, `/cdp` (plus automatic voice-note transcription)

---

## Session Layout

Each session lives in `~/.local/share/yohaku/sessions/<session>/` (`%LOCALAPPDATA%\yohaku\sessions\<session>\` on Windows):

| Path | Env Var | Purpose |
| --- | --- | --- |
| `workspace/` | `YOHAKU_WORKSPACE` | Persistent working directory for shell commands |
| `history.json` | `YOHAKU_HISTORY` | Self-managed conversation transcript (editable JSON) |
| `memory.md` | `YOHAKU_MEMORY` | Persistent session notes |
| `../memory.md` | `YOHAKU_GLOBAL_MEMORY` | Cross-session preferences & autonomy rules |
| `../skills/` | `YOHAKU_SKILLS` | Self-learned markdown playbooks reused across sessions |
| `../schedules.json` | `YOHAKU_SCHEDULES` | Proactive one-shot reminders & recurring scheduled prompts |
| `../sessions/` | `YOHAKU_SESSIONS` | All past sessions (searchable via shell) |
| `../chrome-profile/` | `YOHAKU_CHROME_PROFILE` | Persistent signed-in Chrome profile |
| `inbox/` | `YOHAKU_INBOX` | Incoming Telegram/CLI attachments |
| `outbox/` | `YOHAKU_OUTBOX` | Files placed here are delivered automatically with your reply |

---

Yohaku is maintained by [Rakesh Pandey](https://github.com/veerupandey). [MIT License](LICENSE) · [Security policy](SECURITY.md)
