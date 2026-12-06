# Operate a private Yohaku worker

Run Yohaku under a dedicated Ubuntu 24.04 login or on a private VM. Give its operator only the provider credentials, repositories, and browser grants required for the work. Keep the Unix socket and state directory private. [Architecture](architecture.md) · [Phone controls](away-controls.md)

## Check health and recover a run

Use the run ID to read the job state, budget, and latest events. Save the verified result before removing old state.

~~~sh
systemctl --user status yohaku.service
journalctl --user -u yohaku.service -n 40 --no-pager
yohaku --human status "$run_id"
yohaku meter "$run_id"
yohaku events --after 0 "$run_id"
~~~

Restarting the worker lets it inspect the saved checkpoint and resume eligible runs. When a run needs review, check its recorded effects against the system it touched before deciding whether to retry. For long-lived deployments, monitor disk space under the worker's state directory and keep runs within a deadline and model-call budget.

## Back up and upgrade

Let active runs settle or stop them through the CLI before installing a new worker. Record the version and archive checksum. Stop the service while making a byte-for-byte backup of the full state directory, including the SQLite databases, private memory, and run workspaces. Keep the backup private and store the provider, MCP, and skill configuration separately. For phone controls, keep the relay database with the same pairing.

Rerun the installer to upgrade. If the worker or Telegram relay is running, the installer prints one restart command for the active services. Run it to load the new code. Reopen your existing chat to check that its history and last result are available.

~~~sh
systemctl --user stop yohaku.service
state=$(systemd-path user-state-private)/yohaku
backup=$(mktemp "$HOME/yohaku-state.XXXXXXXX.tar.gz")
(umask 077; tar -C "$(dirname "$state")" -czf "$backup" "$(basename "$state")")
systemctl --user start yohaku.service
~~~

Rehearse the restore on an offline copy of the VM using the original Linux account and systemd service name. The saved state is bound to that service's delegated cgroup. Use the backed-up binary version and recorded provider configuration. Before putting a restore into service, confirm that it can read a previous run ID and retrieve the same verified bytes.
