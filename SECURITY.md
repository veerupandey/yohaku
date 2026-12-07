# Security Policy

Report a vulnerability privately through GitHub's **Security → Report a vulnerability**. If the form is unavailable, use a private contact listed on [Rakesh Pandey's GitHub profile](https://github.com/veerupandey).

Include the version or commit, OS and architecture, a minimal reproduction, and the boundary affected. Strip API keys, bot tokens, secrets, and private files before sharing reports.

## Trust Model (v0.3)

Yohaku is designed for a **single operator** running a direct-host autonomous agent on their own workstation, VM, or container:

- **Direct-host execution**: The agent runs shell commands directly under your user account (`bash` on macOS/Linux, PowerShell on Windows) with no sandbox wrapper. Run Yohaku only on a machine/account you trust the agent to operate.
- **Blind secrets**: Credentials stored via `yohaku secret` or `/handoff secret` are saved in macOS Keychain, Windows DPAPI, 1Password (`op://`), or a `chmod 600` vault—never in `history.json`, `memory.md`, Telegram chat, or LLM prompts. Values are injected as `YOHAKU_SECRET_*` env vars and automatically scrubbed (`[REDACTED]`) from tool stdout/stderr.
- **One-time handoff links**: `/handoff` URLs use random 256-bit single-use tokens, expire after 5 minutes (or immediately on first submit/done), and disable Telegram link previews. Prefer private Tailscale HTTPS over public tunnels when available.
- **Local daemon & state**: `yohaku serve` binds strictly to `127.0.0.1` and requires a per-start random bearer token stored in `<state_dir>/daemon.json` (`0600` on Unix). Keep `<config_dir>/config.env` and `<state_dir>` private.
- **Telegram ownership**: The built-in Telegram poller accepts private messages only from the paired `TELEGRAM_OWNER_ID` and strips `TELEGRAM_BOT_TOKEN` from agent shell environments.
