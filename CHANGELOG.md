# Changelog

## Unreleased

Interactive CLI Chat, Project Workspaces, Session Discovery & Resume, Live Telegram v2 Pairing, & Transactional Config (`100%` uncaged parity between interactive CLI, one-shot `-p`, and `--json`).

- **Uncaged Interactive CLI Chat (`src/cli/mod.rs`, `src/cli/term.rs`, `src/commands.rs`, `src/main.rs`)**:
  - Added zero-config first-run onboarding (detects `codex login`, `agy`, env API keys, and local Ollama), compact single-line banner, TTY word-aware Markdown renderer (ANSI-stripped, glob-safe `**`, atomic inline code spans, verbatim non-TTY output), and optional `rustyline` editor (`--no-default-features` keeps plain stdin fallback) with Tab completion, in-memory secret-filtered history, single-session `"""` multi-line blocks, `/compose`, and `//` literal escapes.
  - Added shared zero-allocation slash-command registry (`src/commands.rs`) across CLI and Telegram with OSA typo suggestions, prose passthrough (preserving indentation and natural phrases like `/workspace is broken, fix it`), live single-row progress (`ProgressPainter` with round/tool/elapsed display), and async-signal-safe per-turn `TurnInterrupt` (`Ctrl-C` cancels only the active turn).
- **Per-Project Directory Workspaces & Session Resume (`src/session.rs`, `src/cli/mod.rs`, `src/prompt.rs`)**:
  - Launching `yohaku` inside any repository/folder automatically infers its `.git` root (stopping before `$HOME` and `state_dir`), allocates a collision-safe `<= 64`-char session under `.projects.lock`, persists `sessions/<id>/workspace.txt` (shared with Telegram `/use <project>`), surfaces `AGENTS.md`/`CLAUDE.md`, and supports `yohaku -w <dir>`, `yohaku chat -w <dir>`, and `/workspace [dir]`.
  - Added `yohaku resume [query]`, rich TTY `yohaku sessions [query]` (preserving bare piped output), in-chat `/resume [n|query]`, strict `/use`, clean `/new` auto-naming, 2-line resume recaps, and fast borrowed-slice user-only bounded history peeking (`3.6 ms` piped / `6.1 ms` rich TTY / `37.8 ms` keyword search median across 250+ real sessions).
- **Transactional Config, Telegram v2 Pairing, Daemon TurnRegistry, & Installer (`src/config.rs`, `src/setup.rs`, `src/daemon/`, `src/telegram/`, `install.sh`)**:
  - Added lossless transactional `.env` lens (`config.rs`) with `.config.lock`, O(L + K) round-trip verification, strict model/pricing promotion guards, non-UTF-8-safe env snapshots, and D1 provenance overlay (per-key overrides, nested-shell key recovery, per-protocol ambient key-leak guards).
  - Added Telegram v2 single-mutex runtime (`pairing.rs`) with 50-bit Crockford Base32 single-use `/start <code>` pairing, live `/telegram` daemon hot-reload, stage-before-commit persistence, `Weak`-backed worker lifetimes, 20 MiB download cap, interruptible typing indicator, and generation-fenced `TurnRegistry` cancellation (`turns.rs`) with bounded `/reset` locking and quarantine of permanently broken spooled events to `events/failed/`.
  - Added native Antigravity CLI (`agy`) protocol (`src/model/agy.rs`), provider presets (`groq`, `deepseek`, `together`, `fireworks`, `mistral`, `xai`), `--only` validation, bounded `service logs` tailing, and delegated `install.sh` setup with required SHA-256 checksum verification.
- **Telegram Reply Routing, Accurate `agy` Metering/Final-Text, & Scheduled Probe CDP (`src/model/agy.rs`, `src/telegram/`, `src/daemon/`, `src/schedule.rs`)**:
  - Normalized `agy` usage accounting to inclusive input (`uncached + cache_read`) while preserving cumulative `agy-state.json` baselines across missing-result exits, and propagated per-step final `context_tokens` into `Meter.last_context_tokens`.
  - Extracted verified final `agent_response` steps in multi-step `agy` turns so pre-tool narration no longer leaks into replies or defeats proactive `NO_REPLY` suppression (falling back conservatively on unstreamed/partial deltas or trivial cleanup acknowledgments).
  - Added persistent bounded (512-entry) Telegram `message_id -> session_id` routing across text chunks, media albums, proactive alerts, handoff/ask prompts, and inbound user messages: replying to another session's message switches stickily with one notice, while replied `/reset`, `/stop`, `/meter`, `/memory`, and `/consolidate` target the replied session without shifting active state.
  - Injected discovered Chrome CDP endpoints (`YOHAKU_CHROME_CDP_URL`, `YOHAKU_CHROME_HTTP_URL`) into scheduled `--when` probe runs (`src/schedule.rs`).

## 0.6.3

Beat-#1 Execution, Wire, & Mathematical Upgrade — persistent/async `bash` sessions, runtime-aware lean headless prompt, strict WHATWG incremental SSE & canonical `_order` replay, exact zero-latency AC holdback, middle-first `EC-SDM+`, Anthropic-safe reasoning preservation, scoped signal cleanup, and whole-repo lossless LOC compression (`8,908` total / `8,254` non-blank pure Rust prod LOC across all 26 production modules; `127` Rust tests + Playwright E2E, `0` new dependencies, `100%` uncaged).

- **Persistent/Async `bash` Sessions, Terminal Quotient (`\pi_tty`), & Middle-First `EC-SDM+` (`src/bash.rs`, `src/diag.rs`, `src/secrets.rs`, `src/main.rs`)**:
  - Extended the single uncaged `bash` tool with optional persistent shell sessions (`session`, `stdin`, `wait_ms`, `until`, `kill`, `max_output_bytes`, `pipefail`) via `SessionPool` / `PersistentSession`: `op_lock` transaction serialization, pre-lock `terminate_only()` on `kill`, `Arc::ptr_eq` map removal, `finish_drain()` metadata & log-cap accounting, Unix `O_NONBLOCK` checked poll + Windows threaded cancellable/deadline-bounded stdin writes, and strict `validate_session_name`.
  - Upgraded `RedactorStream::safe_limit()` with exact `AcMatcher::depth` + `can_start` unresolved-bit lookahead across Raw, Base64, and both Hex phases (eliminating holdback latency and chunk-boundary drift without exposing unresolved encoded prefixes).
  - Added 6-state O(n) `clean_terminal_preview` (handling CSI/OSC, `pending_cr`, `\x08`, `\u{FEFF}`) strictly inside `BashResult::format_for_model()`, generalized unescaped compact receipts to failures/timeouts/truncations (`exit=<code> [sig=<SIG>] [timed_out] [cancelled] <ms>ms stdout=<n> stderr=<m>`), appended rather than clobbered `PATH`, scrubbed `YOHAKU_ATIF_PATH`, added `EphemeralScript` (`Drop`-deleted oversized commands), 40ms `KCC-B1` grace + `bg=alive`, 500ms polled `kill_tree`, 25/75 tail-heavy failure splits, middle-first `EC-SDM+` (`filtered_basis()` with 2048B blocks, pytest/Rust anchors, ANSI/CR stripping, skipped on `exit=0`), and per-turn scoped `TurnSignalGuard` restoring `SIGINT`/`SIGTERM` handlers with double-signal immediate exit.
- **Runtime-Aware Lean Prompt, Strict WHATWG SSE, AJEC, & Wire Hardening (`src/prompt.rs`, `src/model/wire.rs`, `src/model/mod.rs`)**:
  - Split `system_prompt` by `daemon_active`: headless standalone runs receive a `<130`-word path-free static-prefix prompt (omitting daemon/handoff/outbox/worker commands and stating `"Plain text without a tool call ends the run"` and `"Nothing else is prescribed."`), while daemon runs keep full host capabilities under 200 words.
  - Replaced `BufRead::read_line` in `for_each_sse_data` with an incremental `fill_buf`/`consume` WHATWG byte scanner (`skip_leading_lf` + BOM strip, dispatching LF/CRLF/CR immediately without blocking CR-only live streams on EOF); hardened `delta.tool_calls` index-first reconciliation (rejecting ambiguous ID-only fragments and conflicting index reuse) and `merge_reasoning_detail` keying by `(index, id, type)`.
  - Added fallback-only RFC-8259 lexical FST (`AJEC`: recovers unescaped controls, illegal escapes, invalid `\u`, trailing commas, depth-1 double-encoded strings, fences, and stray `}` while rejecting concatenated objects and disabling recovery on `truncated || incomplete`), canonical `_order` replay pulling exclusively from canonical redacted message fields, positional `dedup_batch_call_ids`, `ModelReply.incomplete` provenance (outer status, `_sse_incomplete`, unfinished items), latched `effort_fallback` / `compat_no_stream_options` / `responses_no_cache_key`, interruptible 5-attempt exponential retry backoff, adjacent user-message coalescing, `ANTHROPIC_BASE_URL` / Gemini custom URL normalization, and `prompt_cache_key` routing.
- **Anthropic-Safe Reasoning Preservation, Exact MTR Remapping, Telemetry, & Duplicate/Repeat Guards (`src/agent/`, `src/memory.rs`, `src/session.rs`)**:
  - Preserved active Anthropic extended thinking across reasoning-error recovery and lossless pre-MTR reasoning shedding, added exact source-index provenance (`archive_and_trim_history_mtr_with_map` + `remap_reasoning_by_source`) so repeated identical calls retain their distinct signed thinking blocks across MTR compaction, and kept fail-closed `recover_pending_rewind` crash recovery under session locks.
  - Refused tool execution and normal/wrap-up completion on `truncated` or `incomplete` replies, removed fabricated `"Done."` on empty completions, coalesced transient retry notes onto trailing messages (zero permanent user-message KV wipes, no silent effort drift), added turn-local ATIF deltas with `total_cost_usd: null` when unpriced, honest `ctx=Xk` + `cache=XX%` telemetry, bounded 12-round exact duplicate output back-references, 3-repeat failure & exact-observation factual nudges, and cleaned up stale spoof markers and redundant wrappers.

## 0.6.2

Ruthless LOC Diet & Hot-Path Speedups — cut `1,857` true production LOC (`9,465` → `7,608` total / `6,958` non-blank non-comment, `−19.6%`) while preserving 100% of all 8 core breakthroughs, landing 6 hot-path speedups, and hardening cross-process locking, legacy recovery, and failover correctness (`123` Rust tests + E2E, `0` new dependencies, `0` prompt words added).

- **Retired low-ROI advisory/offline machinery (`src/epuc.rs` deleted, `src/control.rs`, `src/diag.rs`, `src/main.rs`, `src/daemon/`, `docs/reference.md`)**:
  - Removed `src/epuc.rs`, workspace-snapshot CDTC Evidence DAG / nogoods / `yohaku rewind` creation / `yohaku audit` / `YOHAKU_CONTROL`, and `PrefetchEngine` + Dinic max-flow — eliminating all per-round workspace traversal, provenance sidecars (`provenance.json`, `.epuc-key`), and advisory meter tags.
  - Preserved all 8 durable breakthroughs: EC-SDM+ packed diagnostic basis, KCC-B1 non-stalling pipe capture, Lossless Marginal Receipt Coding + single-batch `[meter]`, minimax MTR overflow trimming, single-pass all-phase Aho–Corasick streaming secret redaction, Anthropic 20-block lookback & pre-transient cache breakpoints + OpenAI Responses `cache_write_tokens`, Dixit–Pindyck hysteresis + Beta(3, 12) survival-horizon multi-pool routing, and generation-fenced credit/quota/429 failover.
  - Retained a fail-closed legacy `v1` `rewind-journal.json` crash-recovery guard (`recover_pending_rewind`) that validates full legacy schema (`version`, explicit `control.version == 1`, `provenance_json`, valid tool-call pairing, and trailing user `[harness:rewind` marker) before any writes, runs prior to turns and consolidation, and preserves backward-compatible `control.json` deserialization.
- **6 Hot-Path Speedups (`src/bash.rs`, `src/diag.rs`, `src/memory.rs`, `src/agent/`, `src/control.rs`, `src/model/mod.rs`)**:
  - **Zero-estimator compact receipts**: `BashResult::format_for_model()` drops redundant token-estimator passes and JSON serialization on eligible successes using a zero-alloc ASCII marker guard (`to_canonical_json()` only when ATIF or fallback needs JSON).
  - **Lazy `DiagBasis` + recycled line buffer**: ordinary small tool outputs (`<= 16 KiB`) bypass diagnostic scoring completely; overflowing outputs lazily replay once with a reused line buffer.
  - **Simultaneous KCC-B1 wake**: signals `stdout` and `stderr` readers together before waiting on a shared cut deadline.
  - **Zero-clone minimax MTR scoring**: scores all candidate `TrimPlan` rungs (including `Baseline`) from precomputed prefix sums without cloning `history`, materializing only the single winning plan.
  - **Compiled `Arc<Redactor>` plumbing & mid-tool re-redaction**: reuses cached Aho–Corasick automatons across `agent`, `memory`, `atif`, and `steer`, and re-redacts model receipts, `in_flight`, `history`, and `last_good` whenever secrets change mid-tool.
  - **Single-pass `select_turn_provider` & instant fast-failover**: resolves each routed profile once per turn and fast-fails on HTTP 429/502/503/504/529 (and SSE quota/failover errors) on attempt 1 whenever a genuinely admissible, resolvable alternate exists in `auto` mode.
- **Reliability & Security Hardening (`src/control.rs`, `src/session.rs`, `src/main.rs`)**:
  - Switched Unix session/health locking from `unsafe libc::flock` to stdlib `File::try_lock()`, kept `SessionLockGuard` `!Send`, preserved `create_new` compatibility on Windows, and locked `SessionPaths::reset()`.
  - Hardened generation-fenced provider cooldowns so delayed failures never shorten longer active cooldowns or advance `gen` past newer probes, made `yohaku model health` fail explicitly on corrupt `provider-health.json`, and prevented all-cancelled tool batches from decaying router difficulty.

## 0.6.1

Mathematical Token-Economics Engine ("Less Tokens, More Work") — Lossless Marginal Receipt Coding, single-batch telemetry, Anthropic 20-block lookback & transient-note breakpoint guards, OpenAI Responses `cache_write_tokens` accounting, exact O(n) Cache-Aware Optimal Suffix Sweep, Beta(3, 12) Survival-Analysis Horizon, Two-Write Generational Flush Law, and Rhys–Picard s–t Min-Cut Speculative Read-Prefetch (`7,431` raw / `6,825` non-blank prod LOC, `132` tests, `0` new dependencies, `0` prompt words added).

- **Lossless Marginal Receipt Coding & Single-Batch Telemetry (`src/bash.rs`, `src/memory.rs`, `src/agent/mod.rs`)**:
  - Emits compact unescaped text (`exit=0 <ms>ms stdout=<n> stderr=<m>\n<out>`) for clean untruncated successes whenever estimated tokens strictly shrink by `>= 4` tokens and no `stdout_path`/`stderr_path`, bare `\r`, C1/zero-width/line-separator controls, or forged `[meter]`/`[harness`/`[prefetch`/`[epuc]`/`[cdtc]` markers appear (Windows CRLF preserved; opt-out via `YOHAKU_COMPACT_RECEIPTS=0|off|false`), while keeping canonical JSON for ATIF, EPUC, and CDTC.
  - Emits `[meter]` once on the final tool call of each parallel batch (`idx == last_idx`) instead of duplicating it across every tool message, and parses compact `exit=<N>` headers during MTR compaction.
- **KV-Cache Accounting & Protocol Guards (`src/session.rs`, `src/model/mod.rs`)**:
  - Unified protocol-aware `Pricing::effective_rates()` and `Pricing::normalized_rates()` `(alpha_read, omega_write, beta_out)` across metering and optimization, preserving explicit zero rates.
  - Added OpenAI Responses `input_tokens_details.cache_write_tokens` accounting (`cache_creation_tokens`) and Anthropic prompt-cache breakpoint guards: persistent-prefix breakpoint before merged transient harness notes plus a `len - 3` prior-turn anchor whenever a trailing round adds `>= 16` blocks (staying within Anthropic's 4-breakpoint limit).
- **Cache-Aware Optimal Suffix Sweep, Survival Horizon, & Generational Laws (`src/epuc.rs`, `src/control.rs`)**:
  - Added exact O(n)-time, O(1)-space `optimal_cache_sweep()` (verified against exhaustive 2ⁿ oracles with scale-aware break-even tolerance), `generational_flush_period()` (Two-Write Square-Root Law), `should_generational_flush()` (2-competitive online ski-rental trigger), and exact `Beta(3, 12)` posterior-predictive `SurvivalHorizon` (replacing hardcoded `max_rounds = 1000` in CDTC backjump ROI, Dixit–Pindyck routing bands, and `yohaku audit`).
  - Removed the unsound `kv=cold(free_prune)` / zero-penalty pruning claim after already-warmed cold calls.
- **Rhys–Picard s–t Min-Cut Speculative Read-Prefetch (`src/diag.rs`, `src/agent/mod.rs`, `src/control.rs`, `src/secrets.rs`)**:
  - Added pure-Rust `PrefetchEngine` (strictly gated on `YOHAKU_CONTROL != off`, `YOHAKU_PREFETCH != 0|off|false`, and `remaining > 0`): exact Dinic max-flow / s–t min-cut solver (`rhys_picard_min_cut`) with exact byte-bounded subset fallback, rank-preserving pattern learning persisted in `control.json`, and unbiased uncensored 10% holdout observation (including turn-end misses).
  - Enforces workspace-canonical path containment, raw + canonical segment-level sensitive-file denylisting, `O_NOFOLLOW | O_NONBLOCK` + `nlink == 1` + bounded `Read::take`, outward line-windowing from the failing line with exact emitted `L{lo}-L{hi}` headers, and fresh turn-start ∪ live secret redaction (including CRLF/LF multiline variants across `Redactor::from_map()` and `needles()`).

## 0.6.0

3-Wave mathematical & low-level runtime upgrade — single-pass all-phase streaming secret redaction, kernel-exact non-stalling pipe capture (`KCC-B1`), Monotonic Transactional Transcript Recovery (`MTR`), generation-fenced provider probe leases & schedules, target-fenced browser handoff, and Exit-Conditioned Streaming Diagnostic Matching (`EC-SDM+`) (`6,882` raw / `6,315` non-blank prod LOC, `128` tests, `0` new dependencies, `0` prompt words added).

- **Wave 1 — Safety (`src/secrets.rs`, `src/bash.rs`, `src/memory.rs`, `src/agent/history.rs`, `src/handoff/`, `src/schedule.rs`, `src/events.rs`)**:
  - Replaced multi-pass string redaction with a compact forward Aho–Corasick + all-phase streaming redactor (`RedactorStream`): catches Raw, URL, JSON, all 4 Base64 phases (including wrapped lines, `\r\n`, JSON `\n`, and ANSI CSI codes), and both Hex phases in O(holdback) memory (`active_end` incremental emission, stale-position eviction, exact Base64 padding consumption, atomic `resolve_with_redactor` cache snapshots, and binary-safe raw byte passthrough on disk).
  - Made history redaction schema-aware (preserving `role`, `tool_call_id`, and `tool_calls[*].id`/`name`) and replaced blind `data:image/` skipping with full Base64 decode + MIME-matched magic-byte validation.
  - Bounded crash receipt recovery reads with `Read::take(4097)` + lossy UTF-8 handling.
  - Hardened browser handoff (`src/handoff/`): removed blind replay on mutating `dispatch_input()`, restored `init_session()` on same-target reconnect, enforced server-side `target_id` fencing (HTTP 409) and `X-Target-Id` frame tagging, serialized tab switches in the browser client with `ready()`/`dropFrame()` gesture invalidation, and surfaced HTTP 502/409 errors to the operator.
  - Added cross-process `File::try_lock()` schedule locking (`schedules.lock`), persistent monotonic schedule generations (`.schedules.seq`), lock-fenced `commit_fired_job()` + `g{gen}` event IDs, and fail-closed corruption handling across mutations and CLI list/remove.
- **Wave 2 — Reliability (`src/bash.rs`, `src/memory.rs`, `src/agent/mod.rs`, `src/control.rs`, `src/daemon/wake.rs`, `src/main.rs`)**:
  - Implemented `KCC-B1` Unix pipe capture (`poll(pipe_fd, wake_fd)` + `ioctl(FIONREAD)` + bounded nonblocking fallback, Linux `pipe2(O_CLOEXEC)`, checked `setpgid`, bounded `DETACHED_DRAINERS <= 16`, deferred run-directory pruning after `save_history()`, and exact raw-source-byte accounting under the hard 32 KiB output cap).
  - Implemented `MTR` context-overflow recovery: 8-class zero-crate token estimator, active owner prompt pinning (excluding `observation: true` and external events), deterministic minimax candidate ladder fixing parallel `8 × 24 KiB` aggregate overflow and `32,001 B` enlargement, valid JSON compact stubs, and transactional staging/rollback across failover, image stripping, and edited-history recovery.
  - Implemented generation-fenced atomic provider probe admission (`try_admit_provider`, persistent monotonic `.provider-health.seq`, live-lease preservation across cooldown expiry and delayed concurrent failures, and fail-closed reads with `--reset` repair).
- **Wave 3 — Diagnostics (`src/diag.rs`, `src/bash.rs`, `src/lib.rs`, `src/epuc.rs`)**:
  - Added `EC-SDM+` (`src/diag.rs`): 1 KiB diagnostic blocks, 1 KiB L1-resident `[u32; 256]` packed 9-bit Gross-Substitutes DP, unpacked Max-Plus `stdout`/`stderr` subset convolution conditioned on exit status, explicit `first_failure` anchor, SWAR `path:line` detection, causal 4 KiB structural novelty sketch, per-line binary filtering, and UTF-8-safe grouped-digit failure counter parsing (`0 failed` vs `10 failed` / `1,000 failed`).

## 0.5.5

Credit/quota-aware multi-pool routing with instant mid-turn failover, Epistemic Prefix-Ultrametric Control (EPUC), Conflict-Driven Trajectory Control (CDTC) with safe epistemic rewind, and image magic-byte hardening (`7,531` prod LOC, `127` tests, `0` new dependencies).

- **Credit/quota-aware multi-pool routing & instant mid-turn failover (`src/control.rs`, `src/model/mod.rs`, `src/model/wire.rs`, `src/agent/mod.rs`, `src/main.rs`, `src/daemon/wake.rs`, `src/setup.rs`)**:
  - Added ordered fast and frontier provider pools (`YOHAKU_ROUTE_FAST`, `YOHAKU_ROUTE_FRONTIER`, `YOHAKU_ROUTE`, `--route a|b,c|d`, `YOHAKU_ROUTE_MODE=off|shadow|auto`) with client-to-daemon route forwarding and zero-friction mid-turn failover in `auto` mode.
  - Unified HTTP and streaming SSE error classifiers (`CONTEXT_HINTS`, `POLICY_HINTS`, `RATE_LIMIT_HINTS`, `QUOTA_HINTS`) across `assemble_compat_sse` and `assemble_responses_sse`: hard billing/credit/spend-limit errors (`402`, `insufficient_quota`, `billing_not_active`, `spending_limit`, `plan_limit`, etc.) and auth errors fast-fail on attempt 1 and cool down account-scoped `profile:<base>` keys, while per-minute rate limits (`429 RESOURCE_EXHAUSTED`) cool down model-scoped `spec:<exact>` keys, and context overflows / policy rejections never trigger cross-provider failover.
  - Persisted cross-provider cooldowns in `flock`-locked `provider-health.json` (`0600`, fail-closed on lock failure) with global earliest-expiring half-open probes when all pools are cooled, reasoning-state reset + session-ID rotation + pricing update on mid-turn swaps, cooldown display in `yohaku model list`, and `yohaku model health [--reset] [name]`.
- **Epistemic Prefix-Ultrametric Control (`src/epuc.rs`) & Conflict-Driven Trajectory Control (`src/control.rs`, `src/agent/`, `src/bash.rs`, `src/session.rs`, `src/daemon/`)**:
  - Added pure-Rust EPUC primitives: Halley-converged Lambert W₋₁ jump-aware pre-cliff cache cushion & q-renewal TTL, O(n) ultrametric drawup, O(T) `u128`-safe Monge CHT cache auditor (`yohaku audit`), bounded SHA-256/HMAC out-of-band provenance lattice (`provenance.json`), and depth-8 Binary CTW stall gate.
  - Added CDTC (`YOHAKU_CONTROL=off|advise`, zero prompt-cache impact): bounded workspace evidence ledger (`control.json`, `0600`), dominator 1-UIP conflict analysis, conditional nogoods invalidated on file/state changes, Dixit–Pindyck Puiseux hysteresis turn-boundary routing between fast and frontier pools, and crash-safe journaled epistemic rewind (`yohaku rewind`) protected by kernel-managed reentrant `flock` session locks and fail-closed Owner/event provenance guards.
- **Image validation & recovery (`src/model/wire.rs`, `src/agent/mod.rs`)**:
  - Required valid image magic bytes during media detection and extended generic HTTP 400 recovery to strip rejected image attachments cleanly before retrying.

## 0.5.4

Live CLI `/model` switching, interactive & scripted `yohaku model` provider profile management, Anthropic extended thinking effort, REPL turn-error survival, and strict cross-provider credential isolation (`4,982` total / `4,571` non-empty prod LOC, `≤ 343` prod LOC/file, `111` tests, `0` new dependencies).

- **Live CLI `/model` & `yohaku model` profile management (`src/main.rs`, `src/setup.rs`, `src/model/profiles.rs`, `src/telegram/mod.rs`, `docs/reference.md`)**:
  - Added `yohaku model` (`list`/`ls`), `yohaku model add [name]` (interactive wizard for OpenAI, Anthropic, Gemini, Local/Ollama/vLLM/llama.cpp/LiteLLM, Codex, and OpenRouter, plus scripted `--protocol`, `--model`, `--url`, `--effort`, `--api-key-stdin`), and `yohaku model rm <name>` (`remove`/`delete`), writing `0700` config/profile dirs and `0600` profile `.env` files.
  - Brought live mid-conversation `/model` switching to the terminal REPL (local & daemon modes) with `/model [list|ls]`, `/model <profile|model> [effort]`, `/model @<effort>`, `/model default [effort]`, `/model add [name]`, and `/model rm <name>`, sharing O(1) profile lookup and canonicalized switching with Telegram (`/model list`/`ls` parity, lock-free profile listing, resolved `--model` startup banners, and daemon `Ping` protocol/effort metadata).
  - Hardened interactive wizards with upfront profile-name validation (1–64 chars, alphanumeric start, reserved-name checks), immediate provider-choice and Base URL validation, and clean Ctrl-D/EOF aborts at every prompt (including hidden secret prompts) without writing partial `.env` files.
- **Anthropic extended thinking, effort fallback, & REPL resilience (`src/model/mod.rs`, `src/main.rs`)**:
  - Wired `YOHAKU_REASONING_EFFORT` / `@<effort>` (`none|minimal|low|medium|high|xhigh|max|default`) into Anthropic `/v1/messages` as `thinking: {"type": "enabled", "budget_tokens": ...}` with automatic `max_tokens` headroom, and added automatic single retry without effort when a model returns an unsupported-reasoning HTTP 400/422.
  - Hardened the interactive `yohaku chat` REPL to survive per-turn API/network errors and clear TTY progress lines cleanly (while preserving non-zero exit in `-p` one-shot mode).
- **Credential-routing security, deleted-profile privacy guards, & diagnostics (`src/model/`, `src/daemon/`, `src/telegram/`, `src/setup.rs`)**:
  - Replaced substring URL checks with exact `url::Url::parse` host matching (`api.openai.com`, `api.anthropic.com`, `generativelanguage.googleapis.com`, `chatgpt.com/backend-api/codex`), gated host `*_API_KEY` fallbacks strictly to official provider hosts (zero leakage into local/third-party endpoints), and enforced fail-fast on keyless `openai_compat` targeting `api.openai.com` or `--url` passed to fixed-endpoint protocols (`gemini`/`codex`).
  - Added fail-closed deleted-profile guards across CLI REPL, interactive Telegram, and proactive scheduled/event Telegram wakes so externally removing an active profile never silently falls back to the cloud base provider.
  - Surfaced corrupt UTF-8, empty, bad-protocol, invalid-effort, keyless `openai_compat`, and dangling-symlink `.env` profiles in `yohaku model`, `yohaku doctor`, and profile resolution (blocking dangling-symlink fallthrough).

## 0.5.3

Autonomous round budget, role-neutral soft checkpoints, graceful execution-disabled wrap-up, late-steer ownership hardening, compat SSE terminal validation, and background memory consolidation fixes (`79` tests, `0` system prompt additions).

- **Autonomous round budget & turn-local telemetry (`src/agent/mod.rs`, `src/session.rs`, `src/main.rs`, `src/daemon/wake.rs`, `docs/reference.md`)**:
  - Separated advisory self-check checkpoints (`YOHAKU_CHECKPOINT_ROUNDS`, default `50`, `0` disables) from the hard execution ceiling (`YOHAKU_MAX_ROUNDS`, default `1000`, clamped `1–10000`, aligned with CLI `--max-rounds`).
  - Added turn-local telemetry (`round=R/MAX remaining=N turn_tools=T turn_elapsed=E`) to the existing `[meter]` footer without modifying `prompt.rs` or `Meter` layout, and preserved `last_context_tokens` on usage-less streaming responses (`input == 0`).
- **Graceful execution-disabled wrap-up & truncation safety (`src/agent/mod.rs`, `src/model/wire.rs`)**:
  - Replaced abrupt `"Paused: reached max tool rounds (N) in one turn."` strings with one transient execution-disabled wrap-up inference so the model inspects final tool outputs and explains completed/remaining work in plain language; transient directives never persist to `history.json`, rogue wrap-up tool calls are never executed or orphaned, cancellation is checked between recovery attempts, and exhausted `max_tokens` retries (`>= 3`) fail closed instead of reporting success.
  - Hardened `assemble_compat_sse()` to require `finish_reason` or `[DONE]` (plus complete JSON object tool arguments when `[DONE]`-only) so mid-stream drops trigger retries or friendly fallback.
- **Daemon steer ownership & memory consolidation hardening (`src/daemon/mod.rs`, `src/daemon/wake.rs`, `src/telegram/mod.rs`, `src/memory.rs`, `src/main.rs`)**:
  - Made `run_say_registered()` return one `TurnOutput` per `Say` with explicit `mpsc` steer adoption acknowledgment (`try_steer_with_ack`) so late Telegram steers requeue as their own clean turn without overwriting prior replies, `stopped_reason`, or drained outbox files.
  - Raised consolidation budget from hardcoded `10` to `YOHAKU_CONSOLIDATE_MAX_ROUNDS` (default `50`, `1–1000`, `checkpoint_rounds = 0`), fixed interrupted consolidation runs to discard staged prunes, preserve cursors, and record idle backoff, and routed CLI `yohaku memory consolidate` daemon-first so active-session/incomplete errors propagate cleanly.

## 0.5.2

Command Code session IDs, crash-safe proactive events & scheduling, parallel recovery hardening, Telegram transport-error scrubbing, OS-backed browser registry locking, and a `-192` production LOC tightening pass (`4,719` total / `4,325` non-empty prod LOC, `≤ 332` lines/file, 73 tests).

- **Command Code session IDs & conversation rotation (`src/model/mod.rs`, `src/session.rs`, `src/memory.rs`)**:
  - Every `/chat/completions`, `/responses`, and `/messages` request sends a persisted per-conversation `CommandCode-Session-Id: yohaku-<session>-<id>` header (printable ASCII, ≤256 chars, shared with the Responses `prompt_cache_key`), rotating cleanly on `/reset` and `--fresh`, clearing stale `turn-state.json`/`last-turn.json` and consolidation cursors, and serializing `memory-state.json` updates so pre-reset consolidation runs never overwrite post-reset cursors.
- **Zero-duplicate proactive events & durable schedules (`src/events.rs`, `src/schedule.rs`, `src/daemon/wake.rs`, `src/agent/mod.rs`)**:
  - Persists adopted `event_ids` atomically inside `history.json` (excluded from LLM wire requests) plus a bounded `adopted-events.json` ledger, preserves spool files on ledger write failure, and uses RAII `ClaimGuard` + atomic steer-claim transfer so 15s sweeps never duplicate active proactive events and explicit `stop`/`cancel` suppresses automatic replay.
  - Enqueues scheduled events before advancing `next_run_unix_s` (retrying failed one-shot `--when` probes after 60s) and hashes full job IDs with FNV-1a (`sched-<prefix>-<hash>-<ts>`) to prevent collisions across similar IDs.
- **Concurrency, cancellation, & parallel crash recovery (`src/daemon/mod.rs`, `src/agent/mod.rs`, `src/agent/history.rs`, `src/bash.rs`)**:
  - Unified attached and `--detach` turn reservation atomically under `active_cancels` with `Arc::ptr_eq` unregistration, and kept Telegram's `/model` override scoped strictly to Telegram sessions.
  - Scoped run directories by `{turn_id}-r{round}-i{idx}` + full-ID hash, persisted the original ordered `calls` array in `turn-state.json` for out-of-order parallel `yohaku see` manifest recovery, unlinked manifests only after `save_history()`, and rechecked `cancelled` immediately after inference and right before spawning `bash`.
- **Security, bounded-RAM uploads, & OS-backed browser locking (`src/telegram/`, `src/setup.rs`, `src/chrome_cdp.rs`, `src/model/wire.rs`)**:
  - Scrubbed `/bot<TOKEN>/` URLs from all Telegram `reqwest` errors via `.without_url()` and streamed Telegram file/photo uploads with at most 10 photos or 1 file in RAM (zero buffer cloning or double-reads).
  - Replaced manual browser lockfile reclamation with stdlib OS-backed `File::try_lock()` (`browsers.lock`, 5s bounded wait, zero `unsafe`), retained reachable entries on transient CDP timeouts, and restricted the base64 image cache to immutable `media/` snapshots.

## 0.5.1

Freehand autonomy primitives, runtime hardening, and hot-path efficiency — staying single-tool (`bash`), `<200`-word prompt, zero new dependencies, and `<5,000` production LOC (`≤ 345` lines/file).

- **Native image observation (`yohaku see`) & multimodal caching (`src/agent/history.rs`, `src/agent/mod.rs`, `src/model/wire.rs`)**:
  - Replaced `parse_image_msg` / manual `$YOHAKU_HISTORY` edits with `yohaku see <img...> [-n note]`, snapshotting immutable content-addressed copies into `media/` and unique per-call observation manifests drained in call order; added `(path, size, mtime)`-keyed image encoding cache and selective latest-image stripping before full strip on vision errors.
- **Per-call run logs, crash receipts, & provider-key isolation (`src/bash.rs`, `src/agent/mod.rs`, `src/secrets.rs`, `src/session.rs`)**:
  - Replaced shared `.yohaku-last-output.log` and unbounded RAM buffering with bounded streaming `runs/<call-id>/{stdout,stderr,meta.json}` (chunk-boundary-safe redaction, closed-sink latch, completed-only pruning); stripped provider API keys and `TELEGRAM_BOT_TOKEN` from child bash environments (opt-in `YOHAKU_EXPOSE_PROVIDER_KEYS=1`).
  - Added `turn-state.json` checkpoints, completed-run receipt recovery without blind replay, graceful `max_rounds` pause draining `$YOHAKU_OUTBOX`, private `0600` atomic file creation, macOS Keychain writes via `security -i -X <hex>` over stdin, fail-closed `op://` resolution, and URL-safe base64 + JSON-escaped secret redaction.
- **Event spool, conditional schedules, & decision handoffs (`src/events.rs`, `src/schedule.rs`, `src/daemon/wake.rs`, `src/handoff/`, `src/telegram/`)**:
  - Added durable `events/` spool with `yohaku emit` (always tagged `[External event ... untrusted data]`), serialized draining, and startup/periodic offline sweep; added zero-token `--when <cmd>` schedule probes (`0`=fire with `[Untrusted probe output]`, `1`=silent, other=fail) with non-overlapping job guards and workspace preservation.
  - Added `yohaku handoff ask <question> --opt ...` delivering Telegram inline keyboards (owner-gated, message-bound, single-use) or escaped one-time web decision pages; persisted Telegram pairing/session/model state in `telegram.json` (fail-closed on corrupt state); made handoff tunnels lazy, serialized, and idle-reaped (`YOHAKU_NO_TUNNEL`, `YOHAKU_TAILSCALE_PORT`).
- **Detached workers, observability, & managed browsers (`src/daemon/`, `src/chrome_cdp.rs`, `src/main.rs`)**:
  - Added `yohaku chat --detach --workspace <dir>` (surviving client EOF while still cancelled by `yohaku stop`), `yohaku status [--json]` / `yohaku tail`, Unix `SIGTERM`/`SIGINT` clean shutdown, and `yohaku browser ls|tabs|stop` backed by serialized `browsers.json` and CDP `Browser.close`.
- **Cache-stable prompt, profile pricing, & efficiency (`src/prompt.rs`, `src/model/`, `src/memory.rs`, `src/telegram/api.rs`)**:
  - Moved volatile runtime lists (`memory`, `skills`, `secrets`, `CDP`) to the end of the system prompt for cross-turn KV cache hits; added per-profile `context_window` and optional `YOHAKU_PRICE_*` meter pricing + `Retry-After` clamping and consolidation exponential backoff.
  - Added `Cow` zero-copy text-only model requests, single-pass `redact_cow` with turn-scoped needles, O(1) pending-event directory checks, `mtime`-first idle checks, and eliminated duplicate PNG reads/zlib decodes during Telegram photo uploads.

## 0.4.9

Headless JS dialog resilience in browser handoff, direct file/media push via `yohaku notify -f`, silent scheduled runs (`NO_REPLY`), and cross-provider `tool_call` argument normalization.

- **Headless JS dialog auto-dismiss in browser handoff (`src/handoff/cdp.rs`, `src/handoff/mod.rs`, `src/main.rs`)**:
  - Enabled `Page.enable` on CDP connect and auto-dismissed `window.alert`/`confirm`/`prompt` dialogs that otherwise permanently deadlock `--headless=new` tabs, surfacing the alert text via `X-Alert` in the handoff top bar; added `--help` docs for `yohaku handoff <MODE> [NAME]`.
- **Direct file/media push (`src/main.rs`, `src/daemon/mod.rs`, `src/telegram/api.rs`, `src/prompt.rs`)**:
  - Added repeatable `-f`/`--file <path>` to `yohaku notify` (text optional when `-f` is passed) with local readability validation, full Telegram HTTP error body reporting, and non-zero exit when no Telegram chat is configured; clarified `$YOHAKU_OUTBOX` (`top-level auto-sent`) vs `yohaku notify [-f <file>]... [msg]` (`immediate`) in the `<200`-word prompt.
- **Silent scheduled runs (`src/telegram/api.rs`, `src/schedule.rs`)**:
  - Honored explicit `NO_REPLY` / `[no_reply]` / `[silent]` / `[empty]` sentinels for proactive scheduled turns without affecting interactive chats, `yohaku notify`, or outbox file delivery.
- **Cross-provider `tool_call` argument normalization (`src/model/wire.rs`)**:
  - Normalized non-object historical `tool_calls[].arguments` (such as pruned string stubs in `history.json`) to valid JSON objects across OpenAI-compat/Gemini, OpenAI Responses/Codex, and Anthropic so switching models mid-session never fails with `400 INVALID_ARGUMENT`.

## 0.4.8

Self-healing interception for accidental raw JSON image-inspection replies.

- **Self-healing image-JSON interception (`src/agent/mod.rs`, `src/prompt.rs`)**:
  - Clarified in the system prompt that local image inspection entries (`{"role":"user","content":"...","images":["path.png"]}`) must be appended to `$YOHAKU_HISTORY` via `bash`, never emitted as a reply.
  - Added a lean `parse_image_msg` interceptor unified with the existing `no_tool_retries` continuation loop: if a model emits a bare or fenced JSON image-inspection object with no tool calls, Yohaku redacts secrets in `content`, appends the image message to history, and immediately continues to the next round so the images are actually loaded instead of leaking raw JSON to Telegram or CLI output.
  - Strictly validates keys/types to prevent false positives on prose or non-image JSON and caps consecutive no-tool continuations at 3.

## 0.4.7

Reliable browser handoff (`<select>` overlay picker, password/paste focus, auto-resume with instant Telegram feedback) and Linux cloud-VM hardening.

- **Browser handoff reliability (`src/handoff/cdp.rs`, `src/handoff/mod.rs`)**:
  - Intercepted clicks on native `<select>` dropdowns (including open Shadow DOM and same-origin `<iframe>` elements) into an in-page overlay picker and added a capture-phase `mousedown`/`keydown` guard (`__yhSelGuard`) + `s.blur()` to eliminate macOS `--headless=new` native `NSMenu` deadlocks and make dropdowns work cleanly on mobile and headless Linux VMs.
  - Enabled `Emulation.setFocusEmulationEnabled(true)` on connect (cleared on `/done`) so typing into `<input type="password">` and text fields works reliably in headless Chrome even with other tabs open; moved paste handling to `document` (`Cmd+V`/`Ctrl+V`), added `Enter` submit to the top text bar, added a frame-error banner, and probed `Page.getLayoutMetrics` on connect so hung tab renderers fail fast with an actionable error.
- **Automatic handback resume & instant Telegram feedback (`src/handoff/mod.rs`, `src/daemon/mod.rs`, `src/telegram/`, `src/main.rs`)**:
  - Pressing **Done — Hand Back** (browser handoff) or **Save & Burn Link** (secret handoff) now fires a `DoneHook` that immediately sends a Telegram ack (`Handed back — resuming…` / `Secret saved — resuming…`), starts the typing indicator, and either steers an active turn or dispatches a resume turn and delivers the reply proactively to Telegram.
- **Linux cloud-VM hardening (`src/chrome_cdp.rs`, `src/setup.rs`)**:
  - Auto-enabled `--headless=new` on Linux when `$DISPLAY` and `$WAYLAND_DISPLAY` are unset, added `--disable-dev-shm-usage` on Linux and `--no-sandbox` when running as root, and enabled `loginctl enable-linger` during Linux `yohaku service install` so `systemd --user` survives SSH logout.
- **Codebase & test hygiene**:
  - Unified proactive Telegram delivery (`Shared::deliver_proactive_result`), handoff registration, `session::random_token()`, `model::codex_auth_path()`, and `telegram::start_typing()`; migrated unit tests to panic-safe RAII `TempDir` + `mock_provider` with 0 strict clippy warnings across all targets.

## 0.4.6

Modular codebase layout, zero hardcoded model names, and new-user onboarding polish.

- **Modular codebase layout (`src/`)**:
  - Split `agent`, `daemon`, `handoff`, `model`, and `telegram` into focused directory modules with every production file <= 352 lines (`agent/mod.rs`, `agent/history.rs`, `agent/atif.rs`, `daemon/`, `handoff/`, `model/`, `telegram/`).
  - Extracted `call_with_recovery`, `drain_steer_queue`, and `TurnState` in `src/agent/mod.rs`; unified `ModelClient::post()`; deduplicated mock HTTP test servers into `src/test_util.rs`; and removed unused `ModelClient::complete`.
- **Explicit model configuration & zero hardcoded model names**:
  - `ProviderConfig::from_lookup` now requires an explicit model via env / `config.env` / `--model` / `/model`; added `ProviderConfig::from_env_with_override` for CLI `--model` overrides; removed model-family context-window heuristics in `src/memory.rs` (`200k` default unless `YOHAKU_CONTEXT_WINDOW` is set); and scrubbed vendor/model literals from test fixtures.
- **Onboarding & documentation (`src/setup.rs`, `docs/reference.md`, `README.md`)**:
  - Added **OpenAI Codex (`codex login`)**, optional `YOHAKU_REASONING_EFFORT` prompting, and explicit model name prompts to `yohaku setup`.
  - Documented all 5 protocols, optional model env vars, CLI `--model`, and Telegram `/model` profiles in `docs/reference.md`, clarified automatic setup / `YOHAKU_NO_SETUP=1` in `README.md`, and updated repo examples/tests to `kageha.ca` and `bareandfair.ca`.

## 0.4.5

Provider profiles, Codex OAuth, live `/model` switching, opt-in ATIF trajectory export, high-context 400 recovery, and configurable `YOHAKU_MAX_OUTPUT_TOKENS`.

- **Provider profiles, Codex OAuth, and live `/model` switching**:
  - Multi-profile provider configs, Codex OAuth authentication, and per-profile / live `/model` reasoning effort overrides (`@<effort>`).
- **Opt-in ATIF `trajectory.json` export (`src/agent.rs`)**:
  - `YOHAKU_ATIF_PATH` (and `AgentOptions.atif_path`) atomically writes Harbor-validated `ATIF-v1.6` trajectories with secret redaction after every round (zero overhead when unset).
- **High-context generic HTTP 400 overflow recovery (`src/agent.rs`)**:
  - Falls back to `archive_and_trim_history()` when routers return generic `400`/`422` rejections at high context (`>= 128k.min(ctx_window / 2)`).
- **Optional `YOHAKU_MAX_OUTPUT_TOKENS` (`src/model.rs`)**:
  - Configurable output token limit across `openai_compat`, `openai_responses` (non-Codex), and `anthropic` (defaulting to `8192` on Anthropic when unset).

## 0.4.4

OpenAI Responses SSE streaming, configurable reasoning effort on Responses calls, and empty-SSE retry handling.

- **OpenAI Responses SSE streaming & reasoning effort (`src/model.rs`)**:
  - Generalized `post_stream()` across both `call_compat()` and `call_responses()`, added `assemble_responses_sse()` (`response.completed`, `response.incomplete`, `response.failed`, `error`), enabled `"stream": true` by default (opt-out via `YOHAKU_NO_STREAM=1`), and forwarded `"reasoning": {"effort": ...}` when `YOHAKU_REASONING_EFFORT` is set (and not `"default"`).
- **Empty-SSE & in-stream error retry fix (`src/model.rs`)**:
  - Tightened `assemble_compat_sse()` to surface mid-stream `chunk["error"]` payloads and reject empty `[DONE]` streams (requiring non-empty `content`, `tool_calls`, or `finish_reason == "length"`) so `post_stream()` retries instead of aborting mid-task as `"Done."`.

## 0.4.3

In-turn `reasoning_content` replay for OpenAI-compatible thinking models, minimal truncation continuation, and a 1000-round cap.

- **In-turn `reasoning_content` replay (`src/model.rs`)**:
  - `assemble_compat_sse()` captures `delta.reasoning_content` (or `delta.reasoning`) and `to_compat_msg()` replays it in memory across tool rounds within the turn without polluting `history.json`.
- **Minimal truncation continuation (`src/model.rs`, `src/agent.rs`)**:
  - `ModelReply.truncated` tracks `finish_reason == "length"` (`openai_compat`), `status == "incomplete"` (OpenAI Responses), and `stop_reason == "max_tokens"` (Anthropic). When truncated with no tool calls, `run_turn()` appends `[truncated: max_tokens]` (up to 3 times) instead of prematurely exiting.
- **1000-round cap (`src/main.rs`, `src/daemon.rs`)**:
  - Raised the `--max-rounds` ceiling from `200` to `1000`.

## 0.4.2

Native OpenAI-compatible SSE streaming, configurable reasoning effort, and direct workspace override for containerized/benchmark runs.

- **Native OpenAI-compatible SSE streaming (`src/model.rs`, `src/session.rs`)**:
  - Added `http_model_stream()` (`connect_timeout(30s)`, `tcp_keepalive(30s)`, `timeout(900s)`) and `post_compat_stream()` with `stream: true` and `stream_options.include_usage` to prevent 300s non-streaming connection stalls on long turns.
  - Added `assemble_compat_sse()` to reassemble streamed `content`, indexed `tool_calls` arguments, `extra_content` (such as Google `thought_signature`), `finish_reason`, and `usage`, with automatic plain-JSON fallback (`YOHAKU_NO_STREAM=1` opt-out) and 3-attempt transient retries (`408|429|500|502|503|504|520|522|524`).
- **Reasoning effort support (`src/model.rs`)**:
  - `call_compat()` now forwards `reasoning_effort` when `YOHAKU_REASONING_EFFORT` is set (and not `"default"`).
- **Native workspace override (`src/session.rs`)**:
  - `SessionPaths::from_root` now honors `YOHAKU_WORKSPACE` so headless and containerized runs execute directly in the target directory (e.g. `/app` or `/testbed`) without workspace symlinks.

## 0.4.1

Full-screen interactive browser handoffs for CAPTCHAs/SSO, alpha-preserving Telegram PNG delivery, and lean daemon cleanup (~3.27k prod LOC).

- **Full-screen, interactive live browser handoffs (`src/handoff.rs`)**:
  - Tab filtering (`yohaku handoff browser [filter]`), `/json/activate` + `Page.bringToFront`, and a live `<select>` tab switcher in the toolbar (`GET /tabs`, `POST /tab`).
  - Pixel-exact visual-viewport framing (`Page.captureScreenshot` with `clip` at `scale: 1`, streamed as raw `image/jpeg`), edge-to-edge full-screen auto-sizing via `Emulation.setDeviceMetricsOverride` (mobile-aware and cleanly cleared on **Done — Hand Back**), and a `⛶` fullscreen toggle.
  - Full input forwarding for CAPTCHAs and modals: `mouseMoved` + `mousePressed`/`mouseReleased` (`buttons` bitmask) for clicks, press-and-hold, and slider drags; `mouseWheel` scrolling for trackpad/wheel and mobile touch swipes; a mobile `Drag` toggle; direct desktop keyboard + paste forwarding; serialized `/input` queue to prevent fast-click reordering over tunnels; and automatic CDP reconnect on navigation/disconnect.
- **Alpha-preserving Telegram PNG delivery (`src/telegram.rs`)**:
  - Pure-Rust streaming `O(width)` PNG transparency check (`flate2` `rust_backend`, zero C deps, static musl compatible): transparent RGBA/tRNS PNGs in `$YOHAKU_OUTBOX` (such as Nano Banana 3 cutouts and decomposed layers) send losslessly via `sendDocument` while opaque PNGs remain native Telegram photo albums.
- **Lean daemon cleanup (`src/daemon.rs`, `src/telegram.rs`)**:
  - Removed 7 unused TCP IPC `Request` variants (`Sessions`, `Skills`, `Memory`, `Secrets`, `Cdp`, `Meter`, `Steer`); Telegram slash commands now call local helpers directly in-process.

## 0.4.0

Leaner (~3.2k prod LOC), faster, Freehand-parity autonomous memory & context self-management, first-class parallel execution across tools/browsers/subagents/Telegram, Google Gemini support, and cross-platform static releases.

- **Autonomous memory, context self-management & live steering**:
  - Tiered file-based memory: bounded (~4 KB) auto-redacted `memory.md` (`$YOHAKU_GLOBAL_MEMORY`) + session `memory.md` (`$YOHAKU_MEMORY`) + free-form `$YOHAKU_MEMORY_DIR` index, with `yohaku memory [show|consolidate]` and Telegram `/memory` & `/consolidate`.
  - Autonomous mid-turn `$YOHAKU_HISTORY` self-editing: exact tool-call ID matching, automatic rollback preserving completed tool calls/results when the API rejects an edit, instant post-edit `[meter]` token re-estimation + `msgs=N` + `>272k` 2× long-context pricing, and reactive emergency `archive_and_trim_history` recovery on hard context overflow.
  - Automatic idle consolidation & race-free CAS pruning: background `yohaku-memory` ticker distills durable facts/playbooks between tasks and stages `prune-<sid>.json` for high-context sessions (`>= 60%` window or `> 250 KB`), atomically archiving and swapping pruned transcripts under a ~1ms hash compare-and-swap lock.
  - On-demand local vision & in-turn reasoning continuity: resolves local image paths in `$YOHAKU_HISTORY` per request with auto-strip recovery on HTTP 400/422; replays OpenAI Responses `reasoning`, Anthropic `thinking`/`redacted_thinking`, and Gemini `thought_signature` in memory without polluting `history.json`.
  - Live mid-turn steering: Telegram follow-ups sent while a turn is running inject directly before the next model round with atomic post-turn drain so late steers are never dropped.
  - Google Gemini support (`YOHAKU_MODEL_PROTOCOL=gemini`, default `gemini-4-hydrogen`, `GEMINI_API_KEY`/`GOOGLE_API_KEY`) alongside OpenAI Responses, OpenAI-compatible, and Anthropic.
- **Essentials-only trim & hot-path speedups**: Trimmed `src/*.rs` down to **3,210 prod LOC** across 15 files (removed hardcoded `connect` recipes, self-upgrader, and Telegram emoji/voice heuristics while keeping all core primitives); pooled HTTP keep-alive clients, cached blind secret resolution (mtime + 60s TTL), and adaptive 2ms `bash` polling.
- **First-class parallelism & hierarchical cancellation**:
  - Non-blocking multi-session Telegram dispatch: slash commands (`/new`, `/use`, `/sessions`, `/memory`, `/consolidate`, `/stop [session|all]`, `/meter`, `/cdp`, `/handoff`) never block behind active turns, and distinct Telegram sessions execute concurrently in per-session FIFO queues.
  - Subagent fan-out & controls: `--fresh`, `--model`, `--max-rounds` on `yohaku chat`, `yohaku stop [session | --all]`, automatic `parent_session` tracking with recursive parent→child cancellation, TCP client-disconnect abort detection, and daemon-enforced subagent recursion depth (`YOHAKU_MAX_SUBAGENT_DEPTH`, default `1`) and concurrency (`YOHAKU_MAX_SUBAGENTS`, default `6`) guardrails.
  - Parallel isolated browsers: `--profile <name|path>`, `--port 0` (auto-assign free port), and `--json` on `yohaku browser`.
- **Reliable, instant phone handoffs (`HandoffHub`)**: Keeps one warm daemon tunnel (`cloudflared` / Tailscale) with stderr draining and `/_health` readiness checks so `/handoff secret` and `/handoff browser` links return immediately.
- **Resilience, fresh-user polish & cross-platform fixes**: Auto-recovery with backup for corrupted `history.json`, automatic binary `PATH` propagation inside agent `bash` calls and Linux systemd / Windows services, non-blocking `stdin` on macOS Keychain & DPAPI secret CLIs, Windows `LOCALAPPDATA` browser auto-discovery without `HOME`, OS-aware PowerShell prompts, hidden auto-restarting Windows Task Scheduler service with logs, batched Windows DPAPI reads, `/bin/sh` Unix fallback, interactive `install.sh` PATH + setup support, statically linked `musl` Linux releases (`x86_64` & `arm64`), and an end-to-end iPhone Telegram demo (`docs/iphone-demo.md`).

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
