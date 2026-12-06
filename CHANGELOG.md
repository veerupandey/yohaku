# Release notes

## 0.2.0

- Ask Yohaku to remember, correct, or forget a standing preference from Telegram or the CLI. The private worker carries it across sessions and restarts.
- Install a `SKILL.md` package or register an MCP server with `--shared`. The agent can find relevant capabilities during a job and load the instructions or schema it needs.
- The agent can save short workflow lessons from verified runs and reuse them on later work.
- Ask for a text deliverable in a new Telegram pairing and get the result back in the same chat. Pair with `yohaku-telegram --web` for website research and images or PDFs.
- The relay retries Telegram rate limits and connection failures known to occur before sending. GitHub fixes can start from shallow checkouts.
- Independent Telegram jobs can overlap. Reply to an original request to check its progress and receive its result in the same thread.
- Carousel previews render at a higher resolution in Telegram. Reply with `/result` to download the original file.
- Telegram keeps full-resolution image references for jobs. Enable the optional GPT Image tool to generate or edit artwork with an OpenAI API key.
- The default installer focuses on terminal and Telegram workflows. Signed-in browser and advanced phone integrations have their own setup.
- The installer shows how to load the upgraded worker and Telegram relay with a single restart command.
- Ask for edits to a file or carousel in the same conversation. Yohaku reopens the last verified result and can reuse its working files.
- Chat jobs receive their selected reference images as files. Retries preserve the user's brief and avoid treating old attachments or failure reports as new requirements.
- Telegram delivers requests for missing input in plain language. When a file verifier rejects a job's text reply, the result preserves the agent's explanation.
- Telegram job results reply to the original request. Follow-up answers use the relay's scheduled or confirmed delivery state.

## 0.1.0

Yohaku’s first open-source Linux preview runs on Ubuntu 24.04 with a systemd user session. The installer supports ARM64 and x86-64.

- Start a conversation in Telegram or the terminal and pick up where you left off in either. The CLI streams replies and supports image attachments, session forks, and JSON Lines output.
- Ask for a job in plain language. The agent can research, run independent work in parallel, and check its result before delivery. Configure a repository and its test command to get tested draft PRs in Telegram.
- Disconnect while a job runs or restart the worker. Yohaku resumes from verified checkpoints and asks for review when an action’s outcome is uncertain.

Run `bash yohaku-linux.run`, then `~/.local/bin/yohaku`. Use a saved provider, set environment variables, or choose ChatGPT sign-in via Codex, OpenAI, Anthropic, or an OpenAI-compatible endpoint on first launch. Run `~/.local/bin/yohaku-telegram` to pair a private bot.

This preview is designed for a single operator on a dedicated Linux worker. Jobs use the tools, network access, and output verification configured by that operator.
