# Yohaku

**Give the agent a goal. Let it figure out how to get there.**

Yohaku is an open-source agent runner for Telegram and the terminal. Describe the outcome in plain language. The agent investigates, runs independent steps in parallel, and can repair a result that fails its check. The Linux worker keeps the job running after you disconnect and verifies the result before delivery.

[Download Yohaku](https://github.com/veerupandey/yohaku/releases/latest) · [Quick start](#quick-start) · [Provider settings](docs/quickstart.md#use-environment-variables) · [Terminal demo](#chat-from-your-terminal)

<a href="https://github.com/veerupandey/yohaku/releases/download/v0.1.0/yohaku-telegram-carousel.mp4"><img src="docs/telegram-demo.gif" width="290" alt="Yohaku delivers five Instagram slides in a native Telegram album on iPhone"></a>

A creative brief in Telegram becomes a five-slide Instagram carousel. Yohaku researches Bare & Fair’s product, develops the campaign, and sends the finished album back to the same chat. [Download the iPhone demo (MP4)](https://github.com/veerupandey/yohaku/releases/download/v0.1.0/yohaku-telegram-carousel.mp4) · [Demo details and GitHub pilot](docs/telegram-demo.md)

## Quick start

Download `yohaku-linux.run` from the latest release. On Ubuntu 24.04, run these commands as your regular Linux user. [Linux installer](https://github.com/veerupandey/yohaku/releases/latest/download/yohaku-linux.run)

~~~sh
bash yohaku-linux.run
~/.local/bin/yohaku
~~~

Choose your ChatGPT sign-in through Codex, an OpenAI or Anthropic API key, or an OpenAI-compatible endpoint. Yohaku uses a saved Codex login or exported provider settings automatically. Run `yohaku setup` to connect a provider and start the worker without opening chat. [Provider setup](docs/quickstart.md)

To chat and run jobs in Telegram, create a bot and run `~/.local/bin/yohaku-telegram`. Paste the token at the hidden prompt and send the pairing code to your bot. Add `--web` for website research and carousels. [BotFather](https://t.me/BotFather) · [Telegram and GitHub setup](docs/away-controls.md)

With chat jobs and a repository connected, try “Can you fix the failing check and open a draft PR?” Yohaku checks the patch in a clean checkout and posts the draft link in the same conversation. Reopen that chat in your terminal to pick up where you left off.

## Chat from your terminal

![Yohaku researches Bare & Fair, hands the findings to an imagineer, and delivers five verified Instagram slides](docs/cli-chat.gif)

A live brief becomes a five-slide Instagram carousel. Yohaku researches the product and its official photos in parallel, turns the findings into a festive campaign, and returns five verified JPGs. [Download the CLI demo (MP4)](https://github.com/veerupandey/yohaku/releases/latest/download/yohaku-cli-demo.mp4)

~~~sh
~/.local/bin/yohaku chat --name launch
~/.local/bin/yohaku chat --last
~~~

Replies stream as they arrive. Use `/attach` to add an image mid-chat, `/status` to check a job, and `/detach` to leave it running. Open chat with `--agent` and a configured verifier to let Yohaku decide when your message calls for a job. Pick up the same conversation from Telegram or the terminal. [CLI guide](docs/quickstart.md#chat-from-the-terminal)

## What Yohaku handles

- **Keep the work.** Reopen a conversation or run and recover its history and result.
- **Remember how you work.** In v0.2, preferences and lessons from verified jobs follow you between the CLI and Telegram. [Skills and preferences](docs/quickstart.md#give-yohaku-skills-and-preferences)
- **Recover after a restart.** Resume from verified state. Surface uncertain actions for review.
- **Stop a run.** Fence new work and confirm the run’s processes and granted browser activity have stopped.
- **Check the result.** Verify the output with a digest or a read-only verifier you provide.

![Yohaku architecture showing clients, the Linux worker, its durable ledger, the isolated run, and result verification](docs/architecture.svg)

## Integrate Yohaku

- Audit links in a pinned Git checkout. [Repository walkthrough](docs/repository-run.md)
- Have the agent write and review a patch, then apply it after a local Git check. [Review and apply a verified patch](docs/quickstart.md#apply-a-verified-patch)
- Let the lead agent hand independent investigations to specialists working in parallel. [Run parallel specialists](docs/quickstart.md#run-parallel-specialists)
- Connect stdio or HTTP MCP tools and let the agent find the ones it needs. [Connect MCP tools](docs/quickstart.md#connect-mcp-tools)
- Use the [Rust example](examples/preview.rs) or [forward the worker socket over SSH](docs/quickstart.md#connect-over-ssh).
- Give a run its own browser for public-web research. [Browser setup](docs/browser-execution.md#run-owned-browser)
- Give an agent your own scripts and return images, animations, or videos to Telegram. [Extend Yohaku](docs/away-controls.md#extend-yohaku)
- Operate and back up a private worker. [Operations guide](docs/operations.md)
- Build and test a source checkout. [Development and release checks](docs/development.md)

Yohaku is maintained by [Rakesh Pandey](https://github.com/veerupandey). [MIT License](LICENSE) · [Security policy](SECURITY.md)
