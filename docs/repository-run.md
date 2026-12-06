# Audit a Git repository’s documentation links

Use the installed helper to find broken local Markdown links at a pinned Git commit. It requires Git and a provider configured through the [quickstart](quickstart.md).

## Start the audit

From the Git checkout, run the following command.

~~~sh
~/.local/bin/yohaku-audit start .
~~~

Copy the printed audit ID, which starts with `yohaku-audit.`. The job runs in a separate systemd user service, so you can disconnect after admission. If you use SSH, [enable lingering](quickstart.md#keep-jobs-running-after-logout) for the Linux user to keep the service running after logout.

## Retrieve the verified report

Replace the example audit ID with the one you received. Run these commands on the same Linux host as the same user.

~~~sh
audit_id=yohaku-audit.REPLACE1
~/.local/bin/yohaku-audit status "$audit_id"
~/.local/bin/yohaku-audit wait "$audit_id"
~~~

`wait` prints the verified JSON report to stdout, saves it in the private audit directory, and stops the dedicated worker. Run it again to read the saved report. Use `yohaku-audit stop AUDIT_ID` to stop work in progress.

## What gets verified

The worker pins the current commit and gives the agent a private copy of its tracked files. A separate verifier builds the expected report from `git archive` before the agent starts. It checks the report and the commit recorded in the run manifest.

The audit covers relative inline links and images in `README.md` and Markdown files under `docs/`. It checks whether targets exist and skips heading anchors, inline code spans, and fenced code blocks. The checkout must contain regular tracked files and directories, and the Git archive must fit within 256 MiB. The run has a three-minute deadline and an eight-call model budget.
