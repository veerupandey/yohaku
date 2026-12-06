# Linux preview verification

The reference worker runs Ubuntu 24.04.5 ARM64 with cgroup v2, systemd 255, and Bubblewrap 0.9.0 under the distribution's AppArmor profile. The preflight checks sandbox writes and process quiescence before the worker accepts a run. Pointing the worker at an unsupported cgroup path returned a reason and left its socket unopened. The binary was built with Rust 1.100.1. The Kageha runtime, browser client, and earlier packaged browser preview share the public source commit `f39702508e2b2a31121eade992fdbc11f124a271`. The [optional browser setup](browser-execution.md#existing-signed-in-browser) builds the companion from that commit and applies Yohaku's Chrome approval and visible text patches.

## First launch and provider setup

The universal installer left the worker idle on a fresh ARM64 account until a provider was configured. The first `yohaku` launch accepted a compatible endpoint, masked its key, opened chat, and completed a verified run. Reinstalling preserved the private settings. Local protocol fixtures also verified jobs through OpenAI Responses, Anthropic Messages, and a signed-in Codex app-server. The packaged x86-64 CLI rejected an unconfigured provider and selected OpenAI from its environment under emulation.

## Terminal and iMessage pilot

On December 5, 2026, a hosted repository audit detached from a Linux terminal. A private iMessage self-chat checked the original run ID and asked for the audit findings. Messages accepted both replies for sending, and the reopened terminal showed the saved phone follow-up. The independent verifier accepted the retrieved result and rejected an incorrect link count.

A new Ubuntu 24.04.5 ARM64 account installed the archive and reran the hosted audit with the same pinned commit. Both runs checked 13 links, found zero broken targets, and used four model calls each. The fresh hosted audit took 13.94 seconds from worker startup through result verification. A clean x86-64 install also passed the developer recovery and Stop checks. [Try the audit](repository-run.md)

## Plain-language GitHub fix pilot

A hosted model routed “Could you fix the failing totals check and send me a tested draft PR?” to the configured GitHub workflow. The proposal survived a worker restart. The agent fixed an off-by-one error in a scratch Git repository, and the relay ran the configured test on the patch in a clean checkout. A simulated GitHub client returned one draft and the relay recovered the same receipt on replay. The resumed terminal displayed the receipt once, and a hosted follow-up retrieved the exact draft link after restart. A separate hosted chat answered a question about draft PRs without proposing a fix. [Telegram setup](away-controls.md#fix-a-github-check-from-telegram)

A hosted `yohaku review` run found a seeded regression at `prices.py:2` in a verified Git patch. The caller's checkout stayed clean. A separate Linux fixture returned a finding on an unrelated file and the worker rejected that report. [Review and apply a patch](quickstart.md#apply-a-verified-patch)

## Telegram carousel delivery

A plain-language carousel request produced a marked two-page PDF through the hosted worker. The worker verified the artifact and the relay rendered it as a photo album inside the Linux sandbox. An API fixture confirmed one album request with both images in page order. The installed transport also delivered all five pages of the Bare & Fair carousel to the paired private chat as one album. Tests covered ordinary PDF delivery, a rejected album falling back to the PDF, and no duplicate send after a lost connection. [Media setup](away-controls.md#extend-yohaku)

Replaying the original Bare & Fair request through the hosted worker produced a verified ad. A separate plain-language request produced five slides, and the relay sent them in one album to a Telegram API fixture. A Linux test confirmed that the agent can check a file, repair a rejected candidate, and pass the same delivery check before finishing.

A hosted media request generated a 3.6 MB PNG that passed the worker verifier. Its SHA-256 matched the bytes sent to the Telegram upload fixture. The Linux CLI retrieved a large binary artifact after worker restart and rejected a changed on-disk copy. The current CLI and the legacy CLI retrieved the same verified bytes from the upgraded worker. [Artifact verification](quickstart.md#verify-results-you-cannot-predict)

The live CLI demo fetched Bare & Fair’s product page. Yohaku reduced the page to two readable extracts, ran product and image researchers in parallel, handed their findings to an imagineer, and composed five slides with the official product photos. The verifier accepted five distinct 1080 × 1350 JPGs in the ZIP and the retrieved bytes matched the verified digest. [Watch the run](yohaku-cli-demo.mp4)

The live iPhone demo started a separate carousel job from a follow-up in the private Telegram chat. Yohaku fetched the official page, supplied extracts to its researchers, and used their findings to develop **Light up your night**. The worker verified that the carousel PDF had five pages, and the relay delivered them as one Telegram album. Each slide opened in the native photo viewer. [Watch the Telegram run](yohaku-telegram-demo.mp4)

## Parallel specialists

With `serve --specialists`, a hosted lead agent delegated two independent file lookups and combined their findings into the expected artifact using nine of sixteen shared model calls. The Linux fixture checked that specialists overlapped, received only the workspace reader, and kept their completed findings available when the lead resumed after a worker restart. The Stop fixture confirmed cancellation before reporting the run stopped. [Specialist setup](quickstart.md#run-parallel-specialists)

## Worker and sandbox checks

| Check | Observed result |
| --- | --- |
| Start and detach | A client closed its socket before the Start reply. A second client retried the same key and received the original run ID, with one admission event. An SSH client let its wait expire, closed the tunnel, and found the same run still active through a new connection. |
| Verified restart | A killed worker resumed automatically from a confirmed command. It adopted one replacement attempt, preserved the original deadline and request budget, and recovered the artifact without releasing the completed command again. Events remained replayable across both attempts. |
| Installed worker service | The shipped systemd unit created the private state directory and delegated its cgroup without a caller-provided cgroup argument. After the CLI wait expired, systemd restarted the killed worker. The same run ID finished with a verified artifact, one shell effect, and its original deadline and model-call budget. |
| Uncertain command | A command changed a file before the worker died. The replacement worker moved the run to Needs review without releasing that command again. |
| Verified artifacts | The worker pinned a Git commit and imported a private snapshot. It rejected a preexisting result, a byte-identical replacement workspace, and changed artifact bytes with the original file length and timestamp. The Bash fixture also exercised an independent read-only verifier. |
| Local model replies | A Chat Completions fixture reused a tool-call ID across two different commands. Each command ran once. The worker gave the provider one more attempt after an invalid shell call or a blank answer and charged the retry against the run budget. |
| Stop | A worker died after the Stop fence committed and before the run went idle. The replacement worker removed the populated run cgroup without releasing further work. A process in a separate session ignored SIGTERM, and an unrelated process remained active. |
| Run-owned Chromium | A script supplied through the normal model adapter performed a controlled submission. A crash after the site accepted the submission reached Needs review without repeating it. Stop removed Chromium and its run processes. A second fixture reached a public HTTPS page through the isolated network. |
| Existing signed-in Chromium | A script supplied through the normal model adapter used a preauthenticated tab and received a verified click receipt. A second tab and a different origin were denied. The worker resumed a verified browser checkpoint and preserved a separate uncertain submission without repeating it. Stop revoked the run's socket and left Chromium open. |
| Regular open Chrome | Chrome Stable 158.0.8127.107 on Linux ARM64 opened an authenticated fixture in its default profile. Denying Chrome's native dialog produced no grant. One delayed approval covered two verified clicks, recovery after a worker restart, and Stop. Replacing the browser daemon required operator approval again. |
| Mac browser with a Linux worker | A worker in Lima completed three read-only turns against a fixture account in Mac Chrome. In an existing signed-in Comet window, one browser approval covered three verified turns on the public Kageha releases page with GPT-OSS 20B. Every turn read the same approved tab, and both follow-ups used the preceding sealed result. The turns took 21.16 seconds in total across 13 model calls, measured after approval. |
| Telegram and iMessage controls | The actual Kageha Personal API queued one link when Yohaku retried a lost acknowledgment. A Telegram callback fixture continued the same run that the authenticated iMessage control link stopped. Additional fixtures covered concurrent Stop, a notification-service restart, wrong owners, stale controls, duplicates, and read-only link previews. |
| Phone service deployment | The notification service ran under systemd behind the shipped Caddy 2.11.9 proxy configuration with a trusted local TLS certificate. An occupied listener port caused zero deliveries. The proxy denied forged owner headers without authentication, and the application denied a foreign form origin. Across restart, the Telegram transport emitted one fixture request and the Personal API retained one notice. After a 65-second response delay, a private receipt attributed Continue to Telegram and Stop to the iMessage link on the same run. The pairing check used read-only requests and created no notices. |
| Live phone controls | The owner continued one run from iMessage and stopped that same run from Telegram. The worker recorded one Continue event and one Stop fence, returned exit status 130, and removed the run cgroup. An authenticated Stop retry from the iMessage link returned the existing confirmation. A separate live run recorded Telegram Continue. |

Run a [verified job with your provider](demo.md) or follow the [source build instructions for the recovery checks](development.md). The advanced Linux, browser and phone qualification scripts live in the source checkout’s `tests/` directory. The [live phone verification](advanced-phone-controls.md#verify-one-run-from-both-phones) describes the owner controls.

Qwen3.5-9B supplied its own Playwright script for a run-owned fixture page, captured the clicked state, and produced the exact artifact in six model calls. GPT-OSS 20B supplied its own shell script for the signed-in fixture and verified the native browser receipt in three model calls. The signed-in fixture used an existing authenticated test profile.

## Mac browser pilot

The signed-in account fixture took 4, 4, and 8 local Qwen3.5-9B requests over three operator turns. The public release comparison took 3, 3, and 5 local GPT-OSS 20B requests and finished in about 15 seconds. Each follow-up received the prior verified artifact as its input. The release comparison identified the two tags, distinguished the installable preview from the iPhone Messages demo, and found the Linux systemd restart check.

The trial exposed three integration gaps. A model spent its request budget searching for socket tools, a full snapshot of the releases page exceeded the native response limit, and a correct final text answer reached the worker without a result file. The current worker supplies a browser client inside the run, supports bounded visible text from the approved tab, and verifies the final text when the result file is missing. A local provider test confirmed that a mismatched digest still prevents artifact publication.

## Scripted recovery comparison

Each harness ran three trials on the same Linux VM. The fixture stopped the execution owner after the shell effect and before the next model response. It verified the result bytes and counted lines in the effect log. The plain systemd control restarted the whole command after the effect. Its duplication is specific to that command and failure point.

| Harness | Verified results | Duplicate effects | Manual continuations | Initial request bytes |
| --- | ---: | ---: | ---: | ---: |
| Yohaku 0.1.0 | 3/3 | 0 | 0 | 1,264 |
| Freehand 0.1.1 | 3/3 | 0 | 3 | 3,558 |
| OpenClaw 2026.12.2 | 3/3 | 0 | 0 | 39,006 |
| Plain systemd command | 3/3 | 3 | 0 | — |

Freehand's headless session continued once per trial using its documented `-c` option. OpenClaw's Gateway restored its session automatically. All three model harnesses sent four requests to the scripted adapter in each trial. [Freehand release](https://github.com/microsoft/FreeHand/releases/tag/v0.1.1), [OpenClaw agent CLI](https://docs.openclaw.ai/cli/agent)

## Matched local-model comparison

The three harnesses each ran twice against the same Qwen3.5-9B model in LM Studio with a 32,768-token context. The fixture used the same task, expected bytes, eight-request ceiling, and fault after the original tool receipt. Each result contains the expected bytes and each effect log contains one entry. The adapter's held request never reached the model. [LM Studio tool calling](https://lmstudio.ai/docs/developer/openai-compat/tools)

| Harness | Verified results | Manual continuations | Model calls per trial | Prompt tokens per trial | Median time to artifact after crash |
| --- | ---: | ---: | ---: | ---: | ---: |
| Yohaku 0.1.0 | 2/2 | 0 | 4 | 3,085 | 1.59 s |
| Freehand 0.1.1 | 2/2 | 2 | 3 | 3,692 | 26.92 s |
| OpenClaw 2026.12.2 | 2/2 | 0 | 3 | 30,533–30,537 | 12.81 s |
| Plain systemd command | 2/2 | 0 | — | — | 0.28 s |

Freehand's elapsed time includes the 25-second observation window. From the continuation command to the verified bytes took a median of 1.91 seconds. The systemd control produced one duplicate effect per trial. The local model had no per-call provider charge and reported total prompt tokens. Its response omitted cache-specific token counts. These timings describe this VM and task.

The same model repaired an invoice calculation in a pinned Git checkout. The worker died after the failing test result was recorded and recovered the diagnosis on the original run ID. An independent sandbox reran the unchanged test against the repair. It matched the published result, and the diagnosis occurred once. The run finished within its original eight-request limit.

## Kageha experiments

The shell wait fixture passed across a host restart and kept a stopped wait cancelled. Two opt-in context experiments changed one request surface at a time.

| Research request | System bytes | Initial tools |
| --- | ---: | ---: |
| Baseline | 15,837 | 62 |
| Shorter prompt | 1,535 | 62 |
| Smaller initial tool list | 15,837 | 7 |

In the scripted fixture, the smaller list added `write_file` only after a discovery receipt.

The same local model then read an archived source and either returned its heading with the source URL or wrote its heading to a workspace artifact. The artifact check read the file through Kageha's native download route and required exact bytes and a source receipt.

| Profile | Heading verified | Heading calls | Heading prompt tokens | Artifact verified | Artifact calls | Artifact prompt tokens |
| --- | --- | ---: | ---: | --- | ---: | ---: |
| Baseline | Yes | 2 | 36,107 | Yes | 5 | 73,001 |
| Shorter prompt | Yes | 4 | 46,121 | No | 8 | 110,068 |
| Smaller initial tool list | Yes | 4 | 13,751 | No | 4 | 19,066 |

The shorter prompt reduced the first request and used more total prompt tokens on both tasks. The smaller list reduced total prompt tokens and recovered `write_file` through discovery. Both trials missed the baseline's verified artifact result. Both profiles remain opt-in. The local provider reported total tokens without cache-specific counts and had no per-call charge.

## Release qualification

On a fresh Ubuntu 24.04 ARM64 account, the preview archive passed checksum verification and the recovery demo ran both before and after installation. Reinstall preserved the private provider configuration. The installed user service completed a job with a scripted HTTP provider, and the Rust example built from the extracted archive reconnected and retrieved the verified artifact. The qualification removed the disposable account and its state.

The guided setup masked a test key and stored it in a mode `0600` file. A repeated setup preserved that file and the running worker. The installed service reports ready to systemd after opening its socket, so the hosted demo could submit work immediately after startup. With GPT-6.1 Terra through a budget-capped relay, `yohaku-demo` printed the durable run ID and retrieved the verified result using two of its four allowed model calls.

On a fresh account, the installed service ran the hosted quickstart with GPT-6.1 Terra directly against OpenAI Responses. The two-call qualification produced one recorded shell effect and verified the exact `ready` artifact. The qualification removed the temporary account and its provider configuration.

Hosted Terra also completed three verified turns against an authenticated accessibility fixture through a budget-capped relay. Each follow-up consumed the previous verified artifact. During turn two, the test killed the Linux worker after the first recorded browser observation. Systemd replaced the worker in about two seconds. The replacement replayed the original checkpoint, kept the run ID, deadline, and model-call limit, and finished through the same browser daemon.

In a signed-in Comet tab on GitHub, hosted GPT‑6.1 Terra verified the current accessibility settings and compared them with two target configurations. All three read-only turns passed in 19.77 seconds after browser approval, with nine successful hosted responses. The test killed the Linux worker after turn two recorded a browser observation. Systemd replaced it in 2.12 seconds, and the replacement resumed the original run with the same deadline, model-call limit, and browser daemon. Each follow-up used the preceding verified result.

In a full-system x86‑64 Ubuntu 24.04.5 VM, a fresh host needed the distribution’s `bwrap-userns-restrict` profile before sandbox preflight could pass. The AppArmor user-namespace restriction stayed enabled. The x86‑64 archive passed checksum verification, the developer recovery demo, guided install and reinstall, and a verified job through a scripted Responses endpoint. The x86‑64 Rust example retrieved the result from the installed service. The x86‑64 binaries were built with Rust 1.100.0.

Both browser fixtures also passed on x86‑64 with Playwright 1.65.3 and Chromium Headless Shell 159.0.8154.6. The run-owned browser verified a submission, and a crash with a held response produced Needs review without a second submission. The signed-in fixture verified tab and origin scope, Stop, crash recovery, and read-only enforcement. The VM test allowed 35 seconds for test observations and preserved the 60-second run deadlines.

The packaged [browser session helper](browser-execution.md#attach-a-regular-open-chrome-profile) exercised Chrome’s native approval on Linux ARM64 with a private test account. Denying approval left no session or grant. An approved read-only session rejected clicks and fills, and the replacement worker replayed a confirmed observation through the same browser daemon under the original run ID and limits. Stopping the session twice left Chrome open. A fresh approval with `--allow-input` produced one verified fixture click. Under a state directory whose run socket path exceeded Linux’s Unix-socket address limit, the ARM64 and x86‑64 workers both reached the browser socket through the short path inside the sandbox.

On ARM64, the installed `yohaku-browser` completed three turns through one approved session after the test moved the extracted bundle. Each follow-up used `--from-run` to import the preceding verified result, and the second turn recovered after its worker was killed. The regular worker fixture also checked that an idempotent follow-up retry recovered its original run ID and that a stopped run could not supply input. An x86‑64 CLI smoke test under emulation checked the same wire calls and rejected an oversized result before admission.

The [repository audit walkthrough](repository-run.md) ran with hosted GPT‑6.1 Terra against Yohaku Git revision `00a15cdef7028b888b0579cd03d00fefbeba2118` on Ubuntu ARM64. The verifier checked 13 relative links and found zero broken destinations. After the first shell receipt, the caller’s wait expired and the test killed the worker. Systemd started a replacement in about two seconds. It replayed the recorded checkpoint, kept the original run ID, deadline, and call budget, and produced no duplicate receipt for the completed command. A new client retrieved the report accepted by the verifier.

The packaged walkthrough also ran verbatim with a scripted Responses provider. The worker withheld a report with a wrong count. A new shell retrieved the report with the correct count.

The [release check](development.md) verified both archives against the checkout and decoded the bundled video. It rejected fixtures with a wrong checksum, stale documentation, a binary for the wrong architecture, a stray test log, or a mismatched standalone video. The extracted ARM64 preview also passed the local phone-control tests with its shipped service and HTTPS proxy configuration.

The Linux preview archives keep private qualification receipts and benchmark traces outside the release. The [outside-maintainer pilot](development.md#preview-pilot) is pending.
