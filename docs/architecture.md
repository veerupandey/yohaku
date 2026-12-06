# Architecture

![Yohaku architecture](architecture.svg)

The Linux worker owns an admitted run. The CLI, Rust client, and optional owner controls submit commands through the worker’s private Unix socket. Closing a client leaves the worker free to continue within the original deadline and model-call budget.

## Run ownership

| Component | Responsibility |
| --- | --- |
| CLI and Rust client | Submit work, reconnect by run ID, replay events, and retrieve a verified artifact. |
| Linux worker | Admit requests, bind jobs to private workspaces, enforce budgets, and supervise execution built on Kageha’s Rust runtime. |
| Durable ledger | Record run state, effects, checkpoints, and event cursors across worker restarts. |
| Private knowledge | Keep preferences and verified workflow lessons in Kageha's local SQLite store. Load installed skill packages and expose the MCP tools granted to each run. |
| Isolated run | Execute agent-written Bash in a private workspace under a delegated cgroup. A run-owned browser shares that scope. |
| Result verifier | Check a fresh artifact against an expected digest or a read-only verifier and bind accepted bytes to the run. |
| Optional integrations | Send authenticated owner controls or grant a selected signed-in browser tab. |

Hosted model calls originate from the worker. The provider credential stays in the worker configuration. Run networking and signed-in tab access require their own configuration and run grants.

The model decides what to recall, which skill or tool to use, and whether a successful job taught a reusable procedure. The worker admits the configured capabilities, keeps memory for the paired operator across sessions, and records workflow lessons after result verification.

## Recovery and Stop

1. The worker records an effect’s intent before release and persists verified receipts as they arrive.
2. After restart, the worker adopts verified state and retains the original limits. If a released effect cannot be reconciled, the run enters **Needs review**.
3. Stop closes the durable release fence, tears down the run’s process scope, and waits for granted browser work to quiesce.
4. The candidate result becomes available through the artifact command after verification.

The [release evidence](verification.md) lists the exercised fault points and host profile. See [browser setup](browser-execution.md) for the separate browser grant lifecycle.
