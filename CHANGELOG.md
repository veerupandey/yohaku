# Changelog

## 0.4.0

Leaner, faster, first-class parallel execution across tools, browsers, subagents, and Telegram, plus cross-platform polish and static Linux releases.

- **Codebase trim & hot-path speedups**: Trimmed `src/*.rs` by ~45% (down to ~3.4k production lines) with zero feature loss; added pooled HTTP keep-alive clients, cached blind secret resolution (mtime + 60s TTL), adaptive 2ms `bash` polling, and reduced per-round disk/CDP overhead (~3–4ms cold CLI latency).
- **First-class parallelism & hierarchical cancellation**:
  - Non-blocking multi-session Telegram dispatch: slash commands (`/new`, `/use`, `/sessions`, `/stop [session|all]`, `/meter`, `/cdp`, `/handoff`) never block behind active turns, and distinct Telegram sessions execute concurrently in per-session FIFO queues.
  - Subagent fan-out & controls: added `--fresh`, `--model`, `--max-rounds` to `yohaku chat`, `yohaku stop [session | --all]`, automatic `parent_session` tracking with recursive parent→child cancellation, TCP client-disconnect abort detection, and daemon-enforced subagent recursion depth (`YOHAKU_MAX_SUBAGENT_DEPTH`, default `1`) and concurrency (`YOHAKU_MAX_SUBAGENTS`, default `6`) guardrails to prevent nested fork bombs.
  - Parallel isolated browsers: added `--profile <name|path>`, `--port 0` (auto-assign free port), and `--json` to `yohaku browser`.
- **Reliable, instant phone handoffs (`HandoffHub`)**: Fixed `cloudflared` `SIGPIPE` crash and `trycloudflare.com` `NXDOMAIN` caching by draining stderr, verifying authoritative DNS (`kevin.ns.cloudflare.com:53`) + `/_health`, handling concurrent Safari connections, and keeping one warm daemon tunnel so `/handoff` links return in milliseconds.
- **Resilience, fresh-user polish & cross-platform fixes**: Auto-recovery with backup for corrupted `history.json`, automatic binary `PATH` propagation inside agent `bash` calls and Linux systemd / Windows services, non-blocking `stdin` on macOS Keychain & DPAPI secret CLIs, Windows `LOCALAPPDATA` browser auto-discovery without `HOME`, OS-aware PowerShell prompts, hidden auto-restarting Windows Task Scheduler service with logs, batched Windows DPAPI reads, `/bin/sh` Unix fallback, interactive `install.sh` PATH + setup support, statically linked `musl` Linux releases (`x86_64` & `arm64`), and a new end-to-end iPhone Telegram demo (`docs/iphone-demo.md`).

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
