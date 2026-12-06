# Try a verified job

After you [connect a provider](quickstart.md), run a small job through the installed worker.

~~~sh
~/.local/bin/yohaku-demo
~~~

Yohaku prints a run ID, waits for the result, and prints `ready` when the bytes match the expected digest. Use the run ID with `yohaku status` or `yohaku artifact` to retrieve it again.

[Watch the Telegram demo](telegram-demo.md) or [try a verified job on your own checkout](repository-run.md).
