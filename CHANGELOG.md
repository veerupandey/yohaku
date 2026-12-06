# Release notes

## 0.1.0

Yohaku’s first open-source Linux preview runs on Ubuntu 24.04 with a systemd user session. The installer supports ARM64 and x86-64.

- Start a conversation in Telegram or the terminal and pick up where you left off in either. The CLI streams replies and supports image attachments, session forks, and JSON Lines output.
- Ask for a job in plain language. The agent can research, run independent work in parallel, and check its result before delivery. Configure a repository and its test command to get tested draft PRs in Telegram.
- Disconnect while a job runs or restart the worker. Yohaku resumes from verified checkpoints and asks for review when an action’s outcome is uncertain.

Run `bash yohaku-linux.run`, then `~/.local/bin/yohaku`. Use a saved provider, set environment variables, or choose ChatGPT sign-in via Codex, OpenAI, Anthropic, or an OpenAI-compatible endpoint on first launch. Run `~/.local/bin/yohaku-telegram` to pair a private bot.

This preview is designed for a single operator on a dedicated Linux worker. Jobs use the tools, network access, and output verification configured by that operator.
