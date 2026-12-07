# Changelog

## 0.3.0

Complete Freehand-philosophy rewrite into a **single self-contained cross-platform binary** (macOS, Linux, Windows) with zero Kageha, bubblewrap, cgroup, or Node.js dependencies.

- **Lean Freehand harness**: One shell tool (`bash` on Unix, PowerShell on Windows), a frozen ~195-word runtime description for ~80–95% KV prompt cache hit rates, self-managed `history.json` / `memory.md`, and a live token/cache/time/cost meter after every tool call.
- **Compounding self-learning (`$YOHAKU_SKILLS`)**: Yohaku distills reusable markdown playbooks into `<state_dir>/skills/` and loads available skill names on future turns.
- **Full browser autonomy**: Removed the single-tab browser wrapper. `yohaku browser` launches a persistent signed-in Chrome profile (CDP port 9222), auto-discovers personal Chrome `DevToolsActivePort`, and lets the agent write its own Playwright/CDP scripts for signed-in, headless, or private browsers that survive across user replies.
- **Blind secrets & 1-time phone handoffs**: Passwords never touch Telegram or LLM APIs. Stored in macOS Keychain, Windows DPAPI, 1Password `op://`, or `chmod 600` vault, injected as `YOHAKU_SECRET_*` with automatic stdout/stderr redaction. Built-in `yohaku handoff secret|browser` spins up burn-after-use mobile links via Tailscale, `cloudflared`, or `localhost`.
- **Single-binary Telegram & always-on service**: Built-in Rust Telegram poller (Markdown→HTML, typing indicator, native photo albums, no canned acks) runs inside `yohaku serve`. Added `yohaku setup`, `yohaku connect`, `yohaku service` (`launchd` / `systemd` / Windows Task Scheduler), `yohaku doctor`, 1-line installers (`install.sh` / `install.ps1`), and 5-target GitHub Actions releases.

## 0.2.0

- Added cross-session preferences, skills, MCP sharing, parallel Telegram jobs, carousel previews, and image generation support on the legacy Linux worker.

## 0.1.0

- Initial open-source Linux preview using a systemd user worker, bubblewrap sandbox, and Telegram relay.
