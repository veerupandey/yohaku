<p align="center">
  <img src="docs/hero-banner.png" alt="Yohaku (余白) — When AI is already this capable, stop caging it — give it room to work.">
</p>

<p align="center">
  <a href="https://github.com/veerupandey/yohaku/releases/latest"><img src="https://img.shields.io/badge/release-v0.4.6-f59e0b?style=for-the-badge" alt="Release v0.4.6"></a>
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

## Start on Telegram (60 seconds)

### 1. Install Yohaku

The installer downloads the release binary, verifies its SHA-256 checksum, adds it to `PATH`, and launches `yohaku setup` automatically (set `YOHAKU_NO_SETUP=1` for headless/scripted installs):

**macOS & Linux**
```sh
curl -fsSL https://raw.githubusercontent.com/veerupandey/yohaku/main/install.sh | sh
```

**Windows (PowerShell)**
```powershell
irm https://raw.githubusercontent.com/veerupandey/yohaku/main/install.ps1 | iex
```

### 2. Create your private bot (optional)
- Open **[@BotFather](https://t.me/BotFather)** in Telegram and send `/newbot`.
- Choose a name and username — BotFather replies with your **bot token**.

### 3. Configure model & service (`yohaku setup`)
`yohaku setup` prompts for your provider (`OpenAI`, `Anthropic`, `Google Gemini`, `OpenAI-compatible`, or `OpenAI Codex`), API key (or `codex login`), model name, optional reasoning effort, and optional BotFather token, then starts the background service. Afterwards verify everything with:
```sh
yohaku doctor
```

Open your bot in Telegram and send `Hi` — your first message locks you in as the sole owner. See [Model Configuration & Switching](docs/reference.md#model-configuration--switching) for env vars and live `/model` provider profiles.

> **Prefer the terminal?** Skip the BotFather token during setup and run `yohaku`. Terminal and Telegram always share the same live sessions.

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
