# Use Yohaku from Telegram

## Set up Telegram

1. Install Yohaku on Ubuntu 24.04 and connect a live model provider. [Provider setup](quickstart.md)
2. Create a dedicated bot with [@BotFather](https://t.me/BotFather). Run `~/.local/bin/yohaku-telegram`, paste the bot token at the hidden prompt, and send the displayed pairing code to that bot. The setup command installs its relay runtime when needed and starts the user service.
3. Send “Create a short Markdown checklist for getting a shipment ready and send it here.” Yohaku starts the job and returns the checklist. Ask a follow-up in the same conversation or resume the terminal session printed at pairing time.

To give jobs web access and enable image and PDF tools, use `~/.local/bin/yohaku-telegram --web` in step 2. The command can also update an existing pairing after active jobs finish. It uses sudo for missing Ubuntu packages and enables isolated networking for Telegram jobs. Then try “Read the public product page at bareandfair.ca and turn it into a five-slide Instagram carousel.”

## Run a task and follow up in Telegram

Describe the outcome in your own words or use `/run TASK` to start a job directly. The installed worker checks that text is readable and that supported images and PDFs can open when their tools are installed. For task-specific checks, [configure a verifier](quickstart.md#verify-results-you-cannot-predict) or use `/run --sha256 EXPECTED_DIGEST TASK` when you know the exact result bytes. Use `/status` while Yohaku works. Reply to an image, animation, or carousel with `/result` to download its original file at full quality.

Yohaku posts the outcome as a reply to the original Telegram request when the job finishes. It keeps that delivery scheduled if you leave the chat or restart the relay.

Ask for a revision in plain text, such as “Make the carousel more polished.” Yohaku can reopen the exact file it last delivered in that conversation, even after a failed revision. It can also read the earlier working files when the two jobs have matching access. Attach a PNG, JPEG, or WebP as a file to keep the original quality on upload. Chat uses a smaller preview, and jobs get a read-only copy of the image Telegram delivered. Earlier attachments stay associated with their original messages.

For a manually configured pairing without chat jobs, set `"run_from_chat": true` in the `telegram` section of the relay configuration and restart the relay. If you configured a GitHub repository, ask “Can you fix the failing check and open a draft PR?” `/fix TASK` starts the same workflow directly.

## Send and receive attachments in Telegram

Send a photo, video, PDF, or text-based file in the private chat. Add your question as the caption, or send the file by itself for a brief description. The worker uses the most recent image or sampled video frames for follow-ups. Install `ffmpeg` and `poppler-utils` on the relay host for media and PDF reading. Files are limited to 16 MiB.

Videos are sampled visually without audio transcription. For PDFs Yohaku uses a text excerpt, or the first page image if the file is scanned. CSV, JSON, Markdown, and plain text files provide text excerpts. Other files are acknowledged by name. Media that a Telegram client cannot render inline arrives as a downloadable file.

## Fix a GitHub check from Telegram

Pair your private Telegram chat and configure the worker for one GitHub checkout. Start it with `--repository /absolute/path/to/checkout` and `--repository-verifier ~/.local/share/yohaku/github-patch.sh`. The GitHub verifier handles jobs pinned to the checkout. Keep the installed `--artifact-verifier` for other jobs in the same conversation. The extracted release contains the verifier scripts at its root, and the source checkout keeps them under `deploy/`.

Add a `github` entry to your private relay configuration.

~~~json
"github": {
  "repo": "OWNER/REPO",
  "base": "main",
  "checkout": "/absolute/path/to/checkout",
  "token": "REPOSITORY_SCOPED_GITHUB_TOKEN",
  "check": ["python3", "-m", "unittest", "discover"]
}
~~~

Grant the token Contents and Pull requests write access to this repository. Set `check` to the command that proves the fix. The same command is available to the agent and runs again in a clean sandbox with the patch applied. Install its dependencies in the host toolchain before use. For a check the patch should be unable to change, put its assertions in the operator-configured command. [GitHub App permissions](https://docs.github.com/en/apps/creating-github-apps/registering-a-github-app/choosing-permissions-for-a-github-app)

Send `/fix Investigate and fix the failing check`. Yohaku pins the base commit, lets the agent investigate and prepare a patch, and opens a draft pull request once the clean check passes. `/result` shows the link or the current publication status. The relay records the validated commit before writing and finds an existing PR by the same branch and commit after a restart. The draft link stays in the saved conversation, so you can retrieve it from Telegram or ask for it again after resuming in the terminal. `/stop` can cancel before publication starts.

## Extend Yohaku

- **Research.** Run `yohaku-telegram --web` or configure [isolated network access](browser-execution.md#run-owned-browser) manually and set `"run_network": true` in the relay config. Give the agent a question and the sources or kind of evidence you need. The agent decides what to look up and how to divide the work.
- **Media.** Give the worker tools such as FFmpeg and Poppler. Start it with `--artifact-verifier ~/.local/share/yohaku/media-verifier.sh` to check a visual stream or a PDF with pages. Ask for an image, GIF, MP4, PDF, or image carousel. For a carousel of two to ten slides, the agent can mark a PDF with the subject `Yohaku image carousel`. The relay renders it as one photo album and keeps the verified PDF available through `yohaku artifact`. Ordinary PDFs arrive as documents. Add any checks specific to your task in your own verifier.
- **Parallel work.** The lead agent can run independent commands in its workspace and delegate analysis to read-only specialists. Set `"run_max_model_calls": 44` in the relay configuration if your jobs need more than the default 20 calls. [Specialist setup](quickstart.md#run-parallel-specialists)
- **Your own integration.** Start a job, read its events, and retrieve the result through the [CLI](quickstart.md#submit-a-verified-run-from-a-script) or the [Rust client](../examples/preview.rs). Use the same request key and deadline when retrying admission.

## Continue a terminal chat in Telegram

Use the session name printed at pairing time to reopen your Telegram conversation with `yohaku chat --resume SESSION`. To pair a named terminal conversation, set `"chat_session": "SESSION"` in your existing private `~/.config/yohaku/away.json` and restart the relay. Your [skills and preferences](quickstart.md#give-yohaku-skills-and-preferences) stay available across sessions on the same worker.

Keep the relay database with its pairing across restarts. It stores message IDs and delivery receipts so Yohaku can keep a result tied to the right request.

For voice notes, an existing webhook, or a Kageha Personal iMessage bridge, see [advanced phone setup](advanced-phone-controls.md).
