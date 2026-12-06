use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[cfg(target_os = "linux")]
mod artifact;
#[cfg(target_os = "linux")]
mod browser;
mod chat_input;
mod chat_terminal;
#[cfg(target_os = "linux")]
mod chat_worker;
#[cfg(target_os = "linux")]
mod chrome;
mod git_patch;
#[cfg(target_os = "linux")]
mod knowledge;
#[cfg(target_os = "linux")]
mod linux;
mod mcp_config;
#[cfg(target_os = "linux")]
mod mcp_worker;
#[cfg(target_os = "linux")]
mod model_provider;
mod review;
#[cfg(target_os = "linux")]
mod shell;
#[cfg(target_os = "linux")]
mod worker;
#[cfg(target_os = "linux")]
mod workspace;

use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use yohaku::{
    client::Client,
    ledger::{now_ms, Phase, Run, StartRequest, MAX_INPUT_BYTES},
};

#[derive(Parser)]
#[command(
    version,
    about = "A durable Linux agent runner built on Kageha",
    after_help = "Run yohaku without arguments to open chat. Use yohaku setup to connect a provider."
)]
struct Args {
    /// Print a readable summary for run controls. JSON is the default.
    #[arg(long, global = true)]
    human: bool,
    #[command(subcommand)]
    command: Option<Action>,
}

#[derive(Subcommand)]
enum Action {
    /// Connect a model provider and start the local worker.
    Setup,
    /// Start the independent Linux worker and its local control socket.
    Serve {
        #[arg(long)]
        state_dir: PathBuf,
        #[arg(long)]
        cgroup_root: Option<PathBuf>,
        #[cfg(feature = "test-fixture")]
        #[arg(long, hide = true)]
        fixture: bool,
        /// Read-only toolchain directory available to scripts running a private browser.
        #[arg(long)]
        browser_toolchain: Option<PathBuf>,
        /// Private operator grant for one existing signed-in Chromium tab.
        #[arg(long)]
        signed_in_browser: Option<PathBuf>,
        /// Enable opt-in isolated networking through RootlessKit.
        #[arg(long, env = "YOHAKU_RUN_NETWORK")]
        run_network: bool,
        /// Operator-supplied read-only verifier for runs without an expected digest.
        #[arg(long)]
        artifact_verifier: Option<PathBuf>,
        /// Operator-granted Git repository for revision-pinned runs.
        #[arg(long)]
        repository: Option<PathBuf>,
        /// Use this verifier for jobs pinned to the configured repository.
        #[arg(long, requires = "repository")]
        repository_verifier: Option<PathBuf>,
        /// Read MCP registrations from this file instead of the user config.
        #[arg(long)]
        mcp_config: Option<PathBuf>,
        /// Let the lead agent delegate independent analysis to parallel specialists.
        #[arg(long)]
        specialists: bool,
    },
    /// Admit work and return its durable run ID as JSON.
    Start {
        /// Worker socket, otherwise YOHAKU_SOCKET or the user service's socket.
        #[arg(long)]
        socket: Option<PathBuf>,
        /// Supply a stable key and absolute deadline for idempotent retries.
        #[arg(long, requires = "deadline_unix_ms")]
        request_key: Option<String>,
        #[arg(long)]
        task: String,
        #[command(flatten)]
        options: RunOptions,
    },
    /// Open or resume a chat on the worker. Run options apply to /run.
    Chat {
        /// Worker socket, otherwise YOHAKU_SOCKET or the user service's socket.
        #[arg(long)]
        socket: Option<PathBuf>,
        /// Open an existing chat session on this worker.
        #[arg(long, value_name = "SESSION")]
        resume: Option<String>,
        /// Give a new chat session a name.
        #[arg(long, conflicts_with = "resume", value_name = "SESSION")]
        name: Option<String>,
        /// Resume the conversation with the latest user message on this worker.
        #[arg(long, conflicts_with_all = ["resume", "name"])]
        last: bool,
        /// Copy completed messages into a new chat, with an optional --name.
        #[arg(long, conflicts_with_all = ["resume", "last"], value_name = "SESSION")]
        fork: Option<String>,
        /// Print recent session names, newest message first.
        #[arg(long, conflicts_with_all = ["resume", "name", "last", "fork", "prompt", "image"])]
        list: bool,
        /// Send one message and print its final reply. Use '-' to read stdin.
        #[arg(long, value_name = "TEXT")]
        prompt: Option<String>,
        /// Stream one-shot chat events as JSON Lines.
        #[arg(long, requires = "prompt")]
        json: bool,
        /// Let the model start verified jobs from plain messages using these run options.
        #[arg(long, conflicts_with = "list")]
        agent: bool,
        /// Attach a JPEG or PNG to the next message. Repeat for up to three.
        #[arg(short, long, value_name = "FILE")]
        image: Vec<PathBuf>,
        #[command(flatten)]
        options: RunOptions,
    },
    /// Show the current run state.
    Status {
        #[arg(long)]
        socket: Option<PathBuf>,
        run_id: String,
    },
    /// Wait for a run and return its outcome as the exit status.
    Wait {
        #[arg(long)]
        socket: Option<PathBuf>,
        run_id: String,
        #[arg(long, default_value_t = 120, value_parser = clap::value_parser!(u64).range(1..=7200))]
        timeout_s: u64,
    },
    /// Read the run's persisted model-call budget and wall clock.
    Meter {
        #[arg(long)]
        socket: Option<PathBuf>,
        run_id: String,
    },
    /// Read durable run events after a saved cursor.
    Events {
        #[arg(long)]
        socket: Option<PathBuf>,
        run_id: String,
        #[arg(long, default_value_t = 0)]
        after: i64,
    },
    /// Fence releases and request Stop.
    Stop {
        #[arg(long)]
        socket: Option<PathBuf>,
        run_id: String,
    },
    /// Acknowledge Continue for an active run.
    Continue {
        #[arg(long)]
        socket: Option<PathBuf>,
        run_id: String,
        #[arg(long)]
        command_id: Option<String>,
    },
    /// Write the verified artifact bytes to stdout.
    Artifact {
        #[arg(long)]
        socket: Option<PathBuf>,
        run_id: String,
    },
    /// Check or apply a verified run's patch to its pinned Git checkout.
    Apply {
        #[arg(long)]
        socket: Option<PathBuf>,
        /// The local Git checkout, or a path inside it.
        #[arg(short = 'C', long, default_value = ".")]
        directory: PathBuf,
        /// Show whether Git can apply the patch without changing files.
        #[arg(long)]
        check: bool,
        run_id: String,
    },
    /// Review a verified patch against its pinned Git revision.
    Review {
        #[arg(long)]
        socket: Option<PathBuf>,
        /// Extra instructions about what to inspect.
        #[arg(long)]
        focus: Option<String>,
        /// Admit the review and return its run without waiting.
        #[arg(long, conflicts_with = "json")]
        detach: bool,
        /// Print the review as JSON.
        #[arg(long)]
        json: bool,
        #[arg(long, default_value_t = 300, value_parser = clap::value_parser!(u64).range(1..=7200))]
        duration_s: u64,
        #[arg(long, default_value_t = 20)]
        max_model_calls: u32,
        run_id: String,
    },
    /// Manage the worker's MCP server registrations.
    Mcp {
        #[arg(long, global = true)]
        config: Option<PathBuf>,
        #[command(subcommand)]
        command: mcp_config::McpCommand,
    },
    /// Verify the worker's delegated cgroup and workspace sandbox.
    Preflight {
        /// An existing cgroup v2 directory delegated to the worker.
        #[arg(long)]
        cgroup_root: PathBuf,
    },
    /// Exercise verified Stop with a disposable browser-independent process fixture.
    VerifyStop {
        #[arg(long)]
        cgroup_root: PathBuf,
    },
    #[command(hide = true)]
    ProviderCheck,
    /// Generate a private Kageha adapter for a selected tab in an open Chrome profile.
    PrepareChrome {
        #[arg(long)]
        chrome_data_dir: PathBuf,
        #[arg(long)]
        tab_url: String,
        #[arg(long)]
        workspace: String,
        #[arg(long)]
        adapter: PathBuf,
    },
    /// Ask Chrome to approve the adapter and write a private grant for the selected tab.
    AttachChrome {
        #[arg(long)]
        daemon_state: PathBuf,
        #[arg(long)]
        tab_url: String,
        #[arg(long)]
        workspace: String,
        #[arg(long)]
        grant: PathBuf,
        /// Allow the run to read the tab without sending browser input.
        #[arg(long)]
        read_only: bool,
    },
}

#[derive(clap::Args, Default)]
struct RunOptions {
    #[arg(long)]
    deadline_unix_ms: Option<u64>,
    /// Run time limit in seconds. Defaults to 300 for a new run.
    #[arg(long, conflicts_with = "deadline_unix_ms", value_parser = clap::value_parser!(u64).range(1..=86400))]
    duration_s: Option<u64>,
    #[arg(long, default_value_t = 20)]
    max_model_calls: u32,
    #[arg(long)]
    artifact_sha256: Option<String>,
    #[arg(long)]
    browser_grant: Option<String>,
    /// Offer Continue and Stop through the configured owner notification service.
    #[arg(long)]
    away_controls: bool,
    /// Let this run's scripts use the worker's isolated network.
    #[arg(long)]
    network: bool,
    /// Import an immutable input snapshot of up to 48 KiB.
    #[arg(long)]
    input: Option<PathBuf>,
    /// Import the verified result of an earlier run on this worker (up to 48 KiB).
    #[arg(long, conflicts_with = "input", value_name = "RUN_ID")]
    from_run: Option<String>,
    /// Import the tracked files at this full Git commit ID.
    #[arg(long)]
    revision: Option<String>,
    /// Grant this run the configured tools for an MCP server. Repeat to grant more.
    #[arg(long = "mcp", value_name = "SERVER")]
    mcp_servers: Vec<String>,
}

impl RunOptions {
    fn request(&self, client: &Client, task: String) -> Result<StartRequest> {
        let input = if let Some(run_id) = &self.from_run {
            Some(
                client
                    .artifact(run_id)
                    .with_context(|| format!("Read verified result from run {run_id}"))?,
            )
        } else {
            self.input
                .as_deref()
                .map(|path| -> Result<_> {
                    let mut data = Vec::new();
                    let file = std::fs::File::open(path)?;
                    anyhow::ensure!(file.metadata()?.is_file(), "Input must be a regular file");
                    file.take((MAX_INPUT_BYTES + 1) as u64)
                        .read_to_end(&mut data)?;
                    Ok(data)
                })
                .transpose()?
        };
        anyhow::ensure!(
            input
                .as_ref()
                .is_none_or(|data| data.len() <= MAX_INPUT_BYTES),
            "Imported input exceeds 48 KiB"
        );
        Ok(StartRequest {
            input_sha256: format!(
                "{:x}",
                Sha256::digest(input.as_deref().unwrap_or(task.as_bytes()))
            ),
            task,
            deadline_unix_ms: match self.deadline_unix_ms {
                Some(deadline) => deadline,
                None => now_ms()? + self.duration_s.unwrap_or(300) * 1_000,
            },
            max_model_calls: self.max_model_calls,
            artifact_sha256: self.artifact_sha256.clone(),
            verifier_sha256: None,
            browser_grant: self.browser_grant.clone(),
            away_controls: self.away_controls,
            network: self.network,
            input,
            input_run: None,
            reference_images: Vec::new(),
            repository_revision: self.revision.clone(),
            repository_fingerprint: None,
            model_fingerprint: None,
            mcp_servers: self.mcp_servers.clone(),
            mcp_defaults: false,
            mcp_fingerprint: None,
            review_source: None,
        })
    }
}

fn main() -> Result<()> {
    let args = Args::parse();
    let human = args.human;
    let Some(command) = args.command else {
        return default_chat();
    };
    match command {
        Action::Setup => setup(),
        Action::Start {
            socket,
            request_key,
            task,
            options,
        } => {
            let client = worker_client(socket)?;
            let request = options.request(&client, task)?;
            print_run(
                &client.start(
                    request_key.unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
                    request,
                )?,
                human,
            )
        }
        Action::Chat {
            socket,
            resume,
            name,
            last,
            fork,
            list,
            prompt,
            json,
            agent,
            image,
            options,
        } => {
            let socket = socket.or_else(|| {
                std::env::var_os("YOHAKU_SOCKET")
                    .filter(|value| !value.is_empty())
                    .map(PathBuf::from)
            });
            let client = worker_client(socket.clone())?;
            if list {
                for id in client.chats()? {
                    println!("{id}");
                }
                return Ok(());
            }
            let resume =
                if last {
                    Some(client.chats()?.into_iter().next().context(
                        "No chat sessions on this worker. Use yohaku chat to start one.",
                    )?)
                } else {
                    resume
                };
            let create = resume.is_none();
            let images = chat_terminal::load_images(&image)?;
            let prompt = prompt.map(chat_terminal::read_prompt).transpose()?;
            let session = match fork {
                Some(source) => client.fork_chat(source, name)?,
                None => client.chat(resume.or(name), create)?,
            };
            match prompt {
                Some(prompt) => {
                    let execution = agent
                        .then(|| options.request(&client, prompt.clone()))
                        .transpose()?;
                    chat_terminal::reply_once(
                        &client,
                        &session.id,
                        &prompt,
                        &images,
                        execution,
                        json,
                    )
                }
                None => {
                    chat_terminal::open(client, session, socket.as_deref(), options, images, agent)
                }
            }
        }
        Action::Status { socket, run_id } => {
            print_run(&worker_client(socket)?.status(run_id)?, human)
        }
        Action::Wait {
            socket,
            run_id,
            timeout_s,
        } => {
            let Some(run) =
                worker_client(socket)?.wait(&run_id, std::time::Duration::from_secs(timeout_s))?
            else {
                if human {
                    println!("The wait window elapsed for run {run_id}.");
                } else {
                    print_json(&serde_json::json!({"run_id": run_id, "wait": "timed_out"}))?;
                }
                std::process::exit(124);
            };
            print_run(&run, human)?;
            std::process::exit(match run.phase {
                Phase::Succeeded => 0,
                Phase::NeedsReview => 2,
                Phase::Stopped => 130,
                _ => 1,
            });
        }
        Action::Meter { socket, run_id } => print_json(&worker_client(socket)?.meter(run_id)?),
        Action::Events {
            socket,
            run_id,
            after,
        } => print_json(&worker_client(socket)?.events(run_id, after)?),
        Action::Stop { socket, run_id } => print_run(&worker_client(socket)?.stop(run_id)?, human),
        Action::Continue {
            socket,
            run_id,
            command_id,
        } => print_run(
            &worker_client(socket)?.continue_run(
                run_id,
                command_id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
            )?,
            human,
        ),
        Action::Artifact { socket, run_id } => Ok(std::io::stdout()
            .lock()
            .write_all(&worker_client(socket)?.artifact(run_id)?)?),
        Action::Apply {
            socket,
            directory,
            check,
            run_id,
        } => git_patch::apply(&worker_client(socket)?, &run_id, &directory, check),
        Action::Review {
            socket,
            focus,
            detach,
            json,
            duration_s,
            max_model_calls,
            run_id,
        } => {
            let client = worker_client(socket)?;
            let source = client.status(&run_id)?;
            anyhow::ensure!(
                source.phase == Phase::Succeeded,
                "Run {run_id} has no verified patch"
            );
            let revision = source
                .request
                .repository_revision
                .context("The source run has no pinned Git revision")?;
            let options = RunOptions {
                from_run: Some(run_id.clone()),
                revision: Some(revision),
                max_model_calls,
                duration_s: Some(duration_s),
                ..RunOptions::default()
            };
            let mut task = format!(
                "Review the verified patch from run {run_id} for correctness and regressions."
            );
            if let Some(focus) = focus {
                task.push_str(&format!("\n\nReview focus:\n{focus}"));
            }
            let mut request = options.request(&client, task)?;
            request.review_source = Some(run_id);
            let run = client.start(uuid::Uuid::new_v4().to_string(), request)?;
            if detach {
                return print_run(&run, human);
            }
            review::wait(&client, &run, json)
        }
        Action::Mcp { config, command } => mcp_config::manage(config, command),
        #[cfg(target_os = "linux")]
        Action::Serve {
            state_dir,
            cgroup_root,
            #[cfg(feature = "test-fixture")]
            fixture,
            browser_toolchain,
            signed_in_browser,
            run_network,
            artifact_verifier,
            repository,
            repository_verifier,
            mcp_config,
            specialists,
        } => worker::serve(
            &state_dir,
            cgroup_root.as_deref(),
            #[cfg(feature = "test-fixture")]
            fixture,
            #[cfg(not(feature = "test-fixture"))]
            false,
            browser_toolchain.as_deref(),
            signed_in_browser.as_deref(),
            run_network,
            artifact_verifier.as_deref(),
            repository.as_deref(),
            repository_verifier.as_deref(),
            mcp_config.as_deref(),
            specialists,
        ),
        #[cfg(target_os = "linux")]
        Action::Preflight { cgroup_root } => linux::preflight(&cgroup_root),
        #[cfg(target_os = "linux")]
        Action::VerifyStop { cgroup_root } => linux::verify_stop(&cgroup_root),
        #[cfg(target_os = "linux")]
        Action::ProviderCheck => {
            println!("{}", model_provider::configured()?.protocol);
            Ok(())
        }
        #[cfg(target_os = "linux")]
        Action::PrepareChrome {
            chrome_data_dir,
            tab_url,
            workspace,
            adapter,
        } => chrome::prepare(&chrome_data_dir, &tab_url, &workspace, &adapter),
        #[cfg(target_os = "linux")]
        Action::AttachChrome {
            daemon_state,
            tab_url,
            workspace,
            grant,
            read_only,
        } => {
            println!(
                "{}",
                chrome::attach(&daemon_state, &tab_url, &workspace, &grant, read_only)?
            );
            Ok(())
        }
        #[cfg(not(target_os = "linux"))]
        Action::Serve { .. }
        | Action::ProviderCheck
        | Action::Preflight { .. }
        | Action::VerifyStop { .. }
        | Action::PrepareChrome { .. }
        | Action::AttachChrome { .. } => {
            anyhow::bail!("The worker requires Linux with a delegated cgroup v2")
        }
    }
}

fn setup() -> Result<()> {
    anyhow::ensure!(
        cfg!(target_os = "linux"),
        "Provider setup runs on the Linux worker"
    );
    let home = std::env::var_os("HOME").context("Set HOME to locate the Yohaku installation")?;
    let helper = PathBuf::from(home).join(".local/share/yohaku/setup.sh");
    let status = std::process::Command::new(helper)
        .status()
        .context("Open provider setup. Install Yohaku with yohaku-linux.run first")?;
    anyhow::ensure!(status.success(), "Provider setup did not finish");
    Ok(())
}

fn default_chat() -> Result<()> {
    let socket = std::env::var_os("YOHAKU_SOCKET")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    let client = worker_client(socket.clone())?;
    let session = match client.chat(None, true) {
        Err(error)
            if cfg!(target_os = "linux")
                && socket.is_none()
                && error.downcast_ref::<std::io::Error>().is_some_and(|cause| {
                    matches!(
                        cause.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                    )
                }) =>
        {
            setup()?;
            client.chat(None, true)?
        }
        result => result?,
    };
    chat_terminal::open(
        client,
        session,
        socket.as_deref(),
        RunOptions::default(),
        vec![],
        false,
    )
}

fn worker_client(socket: Option<PathBuf>) -> Result<Client> {
    if let Some(path) = socket.or_else(|| {
        std::env::var_os("YOHAKU_SOCKET")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    }) {
        return Ok(Client::new(path));
    }
    let state = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state")))
        .context("Set HOME, YOHAKU_SOCKET, or pass --socket to locate the Yohaku worker")?;
    Ok(Client::new(state.join("yohaku/worker.sock")))
}

fn print_json(value: &impl serde::Serialize) -> Result<()> {
    println!("{}", serde_json::to_string(value)?);
    Ok(())
}

fn print_run(run: &Run, human: bool) -> Result<()> {
    if !human {
        return print_json(run);
    }
    let phase = match run.phase {
        Phase::Queued => "queued",
        Phase::Running => "running",
        Phase::NeedsReview => "awaiting review",
        Phase::StopRequested => "stopping",
        Phase::Stopped => "stopped",
        Phase::Succeeded => "succeeded",
        Phase::Failed => "failed",
    };
    println!("Run {} is {phase}.", run.id);
    Ok(())
}
