use anyhow::{ensure, Context, Result};
use clap::Subcommand;
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashSet},
    fs::{self, OpenOptions},
    io::{self, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

pub(crate) type Registry = BTreeMap<String, Server>;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Server {
    pub transport: Transport,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub shared: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub workspace: bool,
    #[serde(default)]
    pub read_tools: Vec<String>,
    #[serde(default)]
    pub write_tools: Vec<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Transport {
    Stdio {
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: Vec<String>,
    },
    Http {
        url: String,
        #[serde(default)]
        bearer_token_env: Option<String>,
    },
}

#[derive(Subcommand)]
pub(crate) enum McpCommand {
    /// Register a stdio or Streamable HTTP server and its allowed tools.
    Add {
        name: String,
        /// Streamable HTTP endpoint, instead of a local command.
        #[arg(long, conflicts_with = "command")]
        url: Option<String>,
        /// Worker environment variable supplying the HTTPS bearer token.
        #[arg(long, requires = "url")]
        bearer_token_env: Option<String>,
        /// Worker environment variable passed to the stdio server.
        #[arg(long, requires = "command")]
        env: Vec<String>,
        /// Name of a read-only tool on the server. Repeat for multiple tools.
        #[arg(long)]
        read_tool: Vec<String>,
        /// Name of a mutation tool on the server. Repeat for multiple tools.
        #[arg(long)]
        write_tool: Vec<String>,
        /// Make these allowed tools discoverable from jobs on this private worker.
        #[arg(long)]
        shared: bool,
        /// Give this trusted local adapter the current run's workspace path.
        #[arg(long, requires = "command")]
        workspace: bool,
        /// Local executable and arguments following '--'.
        #[arg(last = true, required_unless_present = "url", value_name = "COMMAND")]
        command: Vec<String>,
    },
    /// List registered server names.
    List,
    /// Print one server registration.
    Get { name: String },
    /// Remove a server registration.
    Remove { name: String },
}

pub(crate) fn default_path() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .map(|base| base.join("yohaku/mcp.json"))
}

pub(crate) fn load(path: &Path) -> Result<Registry> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Registry::new()),
        result => ensure!(result?.is_file(), "The MCP config must be a regular file"),
    }
    let registry: Registry = serde_json::from_slice(&fs::read(path)?)
        .with_context(|| format!("Read MCP config {}", path.display()))?;
    for (name, server) in &registry {
        validate(name, server)?;
    }
    Ok(registry)
}

fn validate(name: &str, server: &Server) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name.len() <= 64
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')),
        "Use 1–64 letters, digits, dots, hyphens, or underscores for the MCP server name"
    );
    let mut tools = HashSet::new();
    for name in server.read_tools.iter().chain(&server.write_tools) {
        ensure!(
            !name.is_empty()
                && name.len() <= 256
                && !name.chars().any(char::is_control)
                && tools.insert(name),
            "Use unique, nonempty MCP tool names"
        );
    }
    ensure!(
        (1..=128).contains(&tools.len()),
        "Grant at least one MCP tool and at most 128"
    );
    let env_names: &[String] = match &server.transport {
        Transport::Stdio { command, env, .. } => {
            ensure!(
                !command.is_empty() && !command.contains('\0'),
                "MCP command is empty or invalid"
            );
            env
        }
        Transport::Http {
            url,
            bearer_token_env,
        } => {
            ensure!(
                !server.workspace,
                "Only a local MCP server can access a run workspace"
            );
            let endpoint = url::Url::parse(url).context("Invalid MCP endpoint")?;
            ensure!(
                matches!(endpoint.scheme(), "http" | "https")
                    && endpoint.host().is_some()
                    && endpoint.username().is_empty()
                    && endpoint.password().is_none()
                    && endpoint.fragment().is_none(),
                "Use an HTTP or HTTPS MCP endpoint without embedded credentials or a fragment"
            );
            ensure!(
                bearer_token_env.is_none() || endpoint.scheme() == "https",
                "MCP bearer tokens require HTTPS"
            );
            bearer_token_env.as_slice()
        }
    };
    ensure!(
        env_names.iter().all(|name| {
            let mut bytes = name.bytes();
            bytes
                .next()
                .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
                && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
        }),
        "Use environment variable names without values"
    );
    Ok(())
}

pub(crate) fn manage(config: Option<PathBuf>, command: McpCommand) -> Result<()> {
    let path = config
        .or_else(default_path)
        .context("Set HOME or supply --config")?;
    match command {
        McpCommand::List => {
            println!(
                "{}",
                serde_json::to_string(&load(&path)?.keys().collect::<Vec<_>>())?
            );
        }
        McpCommand::Get { name } => {
            let registry = load(&path)?;
            let server = registry
                .get(&name)
                .context("MCP server is not registered")?;
            println!("{}", serde_json::to_string_pretty(server)?);
        }
        McpCommand::Add {
            name,
            url,
            bearer_token_env,
            env,
            read_tool,
            write_tool,
            shared,
            workspace,
            command,
        } => {
            let transport = match url {
                Some(url) => Transport::Http {
                    url,
                    bearer_token_env,
                },
                None => {
                    let (command, args) = command
                        .split_first()
                        .context("Supply a stdio command or --url")?;
                    Transport::Stdio {
                        command: command.clone(),
                        args: args.to_vec(),
                        env,
                    }
                }
            };
            let server = Server {
                transport,
                shared,
                workspace,
                read_tools: read_tool,
                write_tools: write_tool,
            };
            validate(&name, &server)?;
            update(&path, |registry| {
                ensure!(
                    !registry.contains_key(&name),
                    "MCP server is already registered"
                );
                registry.insert(name, server);
                Ok(())
            })?;
        }
        McpCommand::Remove { name } => update(&path, |registry| {
            ensure!(
                registry.remove(&name).is_some(),
                "MCP server is not registered"
            );
            Ok(())
        })?,
    }
    Ok(())
}

fn update(path: &Path, change: impl FnOnce(&mut Registry) -> Result<()>) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(path.with_extension("lock"))?;
    FileExt::lock_exclusive(&lock)?;
    let mut registry = load(path)?;
    change(&mut registry)?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer_pretty(&mut file, &registry)?;
    file.write_all(b"\n")?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(())
}
