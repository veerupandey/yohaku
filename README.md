<p align="center">
  <img src="docs/hero-banner.png" alt="Yohaku (余白) — When AI is already this capable, stop caging it — give it room to work.">
</p>

<p align="center">
  <a href="https://github.com/veerupandey/yohaku/releases/latest"><img src="https://img.shields.io/github/v/release/veerupandey/yohaku?color=f59e0b&style=for-the-badge&label=release" alt="Latest Release"></a>
  <img src="https://img.shields.io/badge/platforms-macOS%20%C2%B7%20Linux%20%C2%B7%20Windows-10b981?style=for-the-badge" alt="macOS · Linux · Windows">
  <img src="https://img.shields.io/badge/runtime-Single%20Rust%20Binary-0ea5e9?style=for-the-badge" alt="Single Rust Binary">
  <a href="https://t.me/BotFather"><img src="https://img.shields.io/badge/interface-Telegram%20%2B%20CLI-26A5E4?style=for-the-badge&logo=telegram&logoColor=white" alt="Telegram + CLI"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-8b5cf6?style=for-the-badge" alt="MIT License"></a>
</p>

<br>

Frontier AI is already remarkably capable. Yet most agent frameworks spend thousands of lines trying to cage it — rigid workflows, brittle tool wrappers, and narrow guardrails for every single step.

**Yohaku gets out of the way.**

It is a single, quiet binary that gives frontier models a real shell, a real browser, persistent memory, and the room to choose their own approach. Describe the outcome you want from Telegram or your terminal. When you stop caging capable AI and let it work, you get extraordinary results.

<p align="center">
  <a href="https://github.com/veerupandey/yohaku/releases/download/v0.4.0/yohaku-iphone-demo.mp4">
    <img src="docs/yohaku-iphone-demo.gif" width="290" alt="Real iPhone Telegram capture of Yohaku auditing bareandfair.ca, creating two studio visuals, and delivering a 4-page Q2 Launch Brief PDF">
  </a>
</p>

<p align="center">
  <sub>
    One message on iPhone → live desktop &amp; mobile audit of <a href="https://bareandfair.ca">bareandfair.ca</a>, two studio product visuals, and a 4-page executive PDF in 2m 37s.<br>
    <a href="docs/iphone-demo.md">Read the walkthrough</a> · <a href="https://github.com/veerupandey/yohaku/releases/download/v0.4.0/yohaku-iphone-demo.mp4">Watch HD MP4</a>
  </sub>
</p>

---

## What it is

<p align="center">
  <img src="docs/capabilities.png" alt="Yohaku capabilities: One Quiet Binary, Real Shell & Browsers, Compounding Skills, Blind Secrets & Handoffs">
</p>

---

## Architecture

<p align="center">
  <img src="docs/architecture.png" alt="Yohaku system architecture: single Rust binary with local execution, persistent Chrome CDP browsers, blind secrets vault, and redacted model API boundary">
</p>

---

## Install & Start (60 seconds)

**macOS & Linux**
```sh
curl -fsSL https://raw.githubusercontent.com/veerupandey/yohaku/main/install.sh | sh
```

**Windows (PowerShell)**
```powershell
irm https://raw.githubusercontent.com/veerupandey/yohaku/main/install.ps1 | iex
```

One guided script downloads the SHA-256 verified release binary (no Rust required) and sets up everything in a single pass:

| Step | What the installer handles |
| --- | --- |
| **Binary & PATH** | Detects your OS/arch, skips re-downloading if already on the latest release, and adds `yohaku` to `PATH`. |
| **Model provider** | Configures OpenAI, Anthropic, Google Gemini, OpenAI-compatible (vLLM/Ollama/OpenRouter), OpenAI Codex, or Antigravity CLI (`agy`) — replacing only provider keys while preserving Telegram, routing, and other settings. |
| **Telegram bot** | Guides `@BotFather` creation, verifies your token live, and pairs your owner account via a single-use `/start <code>` link (optional). |
| **Signed-in browser** | Detects or installs Chrome/Chromium and launches Yohaku's persistent CDP browser. |
| **Remote handoffs** | Detects Tailscale or installs `cloudflared` so 1-time mobile `/handoff` links work out of the box. |
| **Background service** | Starts Yohaku (`launchd`, `systemd`, Windows Scheduled Task, or detached fallback when no service manager is available) and verifies with `yohaku doctor`. |

Re-run any single step later without touching your other settings (and offers a service restart if the running daemon's config changed):
```sh
curl -fsSL https://raw.githubusercontent.com/veerupandey/yohaku/main/install.sh | sh -s -- --only telegram
```
<sub>Available sections: `model`, `telegram`, `browser`, `handoff`, `service` (PowerShell: `.\install.ps1 -Only telegram`).</sub>

### Manual setup

Prefer configuring pieces yourself or installing headlessly? Pass `--no-setup` (or pipe `YOHAKU_NO_SETUP=1 sh`) to install the binary only, then run what you need:

1. **Create a private Telegram bot (optional)** — open **[@BotFather](https://t.me/BotFather)**, send `/newbot`, and copy the bot token.
2. **Configure model & Telegram** — run `yohaku setup` (or `yohaku setup --only model`), or write `~/.config/yohaku/config.env` (see [Model Configuration & Switching](docs/reference.md#model-configuration--switching)). To pair Telegram, run `yohaku telegram` (or `/telegram` inside chat), paste your BotFather token, and open the generated link or send `/start <code>` privately to your bot (single-use code expires in 10 minutes).
3. **Start persistent Chrome CDP** — run `yohaku browser` (auto-switches to headless mode on Linux servers without a display).
4. **Enable 1-time mobile handoffs** — install `cloudflared` or Tailscale so `/handoff browser` and `/handoff secret` produce reachable HTTPS links.
5. **Start the background service & verify** — run `yohaku service install` (or `yohaku serve` in containers without `systemd`) and verify everything with:
   ```sh
   yohaku doctor          # fast offline health check
   yohaku doctor --live   # optional zero-token live model & Telegram check
   ```

> **Prefer the terminal?** Skip Telegram during setup and just run `yohaku` inside any project directory — first launch detects existing logins/keys or Ollama, binds a dedicated session to your repo root (with `AGENTS.md`/`CLAUDE.md` discovery), and drops you straight into chat. Switch directories anytime with `yohaku -w <dir>` or `/workspace <dir>`, add providers with `/model add`, or pair your phone with `/telegram` (and join the same project session via `/use <project>`).

> [!TIP]
> **Recommended for always-on deployment:** Because Yohaku gives your agent full shell and browser freedom, consider hosting it on a dedicated Linux cloud VM (Hetzner, DigitalOcean, AWS, GCP, etc.) or an isolated machine for clean blast-radius separation. The static Linux binary installs in one line with zero dependencies, requires no open inbound ports, and stays reachable 24/7 from Telegram and 1-time mobile handoffs.

---

<p align="center">
  <a href="docs/reference.md">CLI &amp; Session Reference</a> ·
  <a href="docs/iphone-demo.md">iPhone Demo</a> ·
  <a href="CHANGELOG.md">Changelog</a> ·
  <a href="SECURITY.md">Security</a> ·
  <a href="LICENSE">MIT License</a>
</p>
