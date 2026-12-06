use crate::{
    mcp_config::{self, Transport},
    shell::digest,
};
use anyhow::{ensure, Context, Result};
use kageha_contracts::execution::{
    uncertain_stop, Control, ToolCall, ToolContext, ToolPort, ToolReply,
};
use kageha_mcp::{tool_id, Config, McpTools, Pool};
use serde_json::{json, Value};
use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap},
    io,
    path::{Path, PathBuf},
    sync::{atomic::AtomicBool, Arc, Mutex},
    time::{Duration, Instant},
};
use yohaku::ledger::{now_ms, Ledger, Run};

struct Server {
    config: Config,
    fingerprint: String,
    tools: BTreeMap<String, String>,
    workspace: bool,
    catalog: Mutex<Option<Arc<McpTools>>>,
}

impl Server {
    fn from_registration(id: &str, entry: mcp_config::Server) -> Result<Self> {
        let mut definition = match &entry.transport {
            Transport::Stdio { command, args, env } => {
                let variables = env
                    .iter()
                    .map(|key| {
                        std::env::var(key)
                            .with_context(|| format!("Set {key} for MCP server {id}"))
                            .map(|value| (key, value))
                    })
                    .collect::<Result<BTreeMap<_, _>>>()?;
                json!({"transport": "stdio", "command": command, "args": args, "env": variables})
            }
            Transport::Http {
                url,
                bearer_token_env,
            } => {
                let mut headers = BTreeMap::new();
                if let Some(key) = bearer_token_env {
                    let token = std::env::var(key)
                        .with_context(|| format!("Set {key} for MCP server {id}"))?;
                    ensure!(
                        !token.is_empty(),
                        "Set a bearer token in {key} for MCP server {id}"
                    );
                    headers.insert("Authorization", format!("Bearer {token}"));
                }
                json!({"transport": "streamable_http", "url": url, "headers": headers})
            }
        };
        definition["id"] = json!(id);
        definition["read_only_tools"] = json!(entry.read_tools);
        let config: Config = serde_json::from_value(definition.clone())
            .with_context(|| format!("Read MCP server {id}"))?;
        config
            .validate()
            .with_context(|| format!("Validate MCP server {id}"))?;
        let mut registration = json!([definition, entry.write_tools]);
        if entry.workspace {
            registration
                .as_array_mut()
                .expect("registration array")
                .push(json!("workspace"));
        }
        let fingerprint = digest(&registration.to_string());
        let tools = entry
            .read_tools
            .into_iter()
            .chain(entry.write_tools)
            .map(|name| (tool_id(id, &name), name))
            .collect();
        Ok(Self {
            config,
            fingerprint,
            tools,
            workspace: entry.workspace,
            catalog: Mutex::new(None),
        })
    }
}

pub(super) struct Mcp {
    pool: Option<Arc<Pool>>,
    servers: BTreeMap<String, Result<Server>>,
    shared: Vec<String>,
    active: Mutex<HashMap<String, usize>>,
    runs: PathBuf,
}

impl Mcp {
    pub(super) fn load(path: Option<&Path>, state: &Path) -> Result<Self> {
        let entries = match path {
            Some(path) => mcp_config::load(path)?,
            None => mcp_config::default_path()
                .as_deref()
                .map(mcp_config::load)
                .transpose()?
                .unwrap_or_default(),
        };
        let pool = if entries.is_empty() {
            None
        } else {
            Some(Arc::new(Pool::open(&state.join("mcp.sqlite"))?))
        };
        let shared = entries
            .iter()
            .filter(|(_, entry)| entry.shared)
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>();
        let servers: BTreeMap<_, _> = entries
            .into_iter()
            .map(|(id, entry)| {
                let server = Server::from_registration(&id, entry);
                (id, server)
            })
            .collect();
        Ok(Self {
            pool,
            shared: shared
                .into_iter()
                .filter(|id| servers[id].is_ok())
                .collect(),
            servers,
            active: Mutex::new(HashMap::new()),
            runs: state.join("runs"),
        })
    }

    pub(super) fn shared(&self) -> &[String] {
        &self.shared
    }

    fn server(&self, id: &str) -> Result<&Server> {
        self.servers
            .get(id)
            .with_context(|| format!("MCP server {id} is not registered on the worker"))?
            .as_ref()
            .map_err(|error| anyhow::anyhow!("{error:#}"))
    }

    pub(super) fn fingerprint(&self, ids: &[String]) -> Result<Option<String>> {
        if ids.is_empty() {
            return Ok(None);
        }
        let mut pins = BTreeMap::new();
        for id in ids {
            let server = self.server(id)?;
            ensure!(
                pins.insert(id, &server.fingerprint).is_none(),
                "MCP server {id} was granted twice"
            );
        }
        Ok(Some(digest(&serde_json::to_string(&pins)?)))
    }

    fn check(&self, run: &Run) -> io::Result<()> {
        let observed = self
            .fingerprint(&run.request.mcp_servers)
            .map_err(io::Error::other)?;
        if observed != run.request.mcp_fingerprint {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "The admitted MCP registrations changed",
            ));
        }
        Ok(())
    }

    fn catalog(&self, server: &Server, run: &Run) -> io::Result<Arc<McpTools>> {
        let mut cached = server
            .catalog
            .lock()
            .map_err(|_| io::Error::other("MCP catalog lock unavailable"))?;
        if let Some(tools) = &*cached {
            return Ok(tools.clone());
        }
        let remaining = run
            .request
            .deadline_unix_ms
            .saturating_sub(now_ms().map_err(io::Error::other)?);
        let control = Control {
            cancelled: &AtomicBool::new(false),
            deadline: Some(Instant::now() + Duration::from_millis(remaining.min(12_000))),
        };
        let Some(pool) = &self.pool else {
            return Err(io::Error::other("MCP is unavailable on this worker"));
        };
        let discovered = McpTools::connect(pool.clone(), vec![server.config.clone()], &control);
        pool.release(&format!("catalog:{}", server.config.id))?;
        let tools = Arc::new(discovered?);
        let specs = tools.discover()?;
        if !server
            .tools
            .keys()
            .all(|name| specs.iter().any(|spec| spec["function"]["name"] == *name))
        {
            return Err(io::Error::other(format!(
                "MCP server {} is missing a tool in its registration",
                server.config.id
            )));
        }
        *cached = Some(tools.clone());
        Ok(tools)
    }

    pub(super) fn discover(&self, run: &Run) -> io::Result<Vec<Value>> {
        self.check(run)?;
        let mut specs = Vec::new();
        for id in &run.request.mcp_servers {
            let server = self.server(id).map_err(io::Error::other)?;
            let Ok(catalog) = self.catalog(server, run) else {
                continue;
            };
            for mut tool in catalog.discover()? {
                if let Some(name) = tool["function"]["name"]
                    .as_str()
                    .and_then(|n| server.tools.get(n))
                {
                    let detail = tool["function"]["description"].as_str().unwrap_or_default();
                    tool["function"]["description"] = json!(format!("{id} / {name}. {detail}"));
                    specs.push(tool);
                }
            }
        }
        Ok(specs)
    }

    /// Search admitted registrations before connecting. Only matching, allowed
    /// tools get remote schemas, so a cold connector cannot delay other work.
    pub(super) fn search(&self, run: &Run, query: &str) -> io::Result<Vec<Value>> {
        self.check(run)?;
        let terms = query
            .split_whitespace()
            .map(str::to_lowercase)
            .collect::<Vec<_>>();
        let mut matches = Vec::new();
        for id in &run.request.mcp_servers {
            let server = self.server(id).map_err(io::Error::other)?;
            for (tool, name) in &server.tools {
                let searchable = format!("{id} {name} {tool}").to_lowercase();
                let score = terms
                    .iter()
                    .filter(|term| searchable.contains(term.as_str()))
                    .count();
                if score > 0 || terms.is_empty() {
                    matches.push((score, id, server, tool, name));
                }
            }
        }
        matches.sort_by_key(|(score, ..)| std::cmp::Reverse(*score));
        let mut results = Vec::new();
        let single = matches.len() == 1;
        for (_, id, server, tool, name) in matches.into_iter().take(32) {
            if (terms.is_empty() || !single) && !query.trim().eq_ignore_ascii_case(tool) {
                results.push(json!({"server":id,"name":name,"tool":tool}));
                continue;
            }
            match self
                .catalog(server, run)
                .and_then(|catalog| catalog.discover())
            {
                Ok(specs) => {
                    if let Some(spec) = specs
                        .iter()
                        .find(|spec| spec["function"]["name"].as_str() == Some(tool))
                    {
                        results.push(
                            json!({"server":id,"name":name,"tool":tool,"schema":spec["function"]}),
                        );
                    }
                }
                Err(_) => {
                    results.push(json!({"server":id,"name":name,"tool":tool,"unavailable":true}))
                }
            }
        }
        Ok(results)
    }

    pub(super) fn resolve(call: &ToolCall) -> io::Result<Cow<'_, ToolCall>> {
        if call.name != "mcp_call" {
            return Ok(Cow::Borrowed(call));
        }
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Arguments {
            tool: String,
            arguments: Value,
        }
        let args: Arguments = serde_json::from_value(call.arguments.clone())?;
        let resolved = ToolCall {
            id: call.id.clone(),
            name: args.tool,
            arguments: args.arguments,
        };
        resolved.validate()?;
        Ok(Cow::Owned(resolved))
    }

    fn tool_server(&self, run: &Run, name: &str) -> io::Result<&Server> {
        self.check(run)?;
        run.request
            .mcp_servers
            .iter()
            .filter_map(|id| self.server(id).ok())
            .find(|server| server.tools.contains_key(name))
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "This run has no grant for the requested MCP tool",
                )
            })
    }

    pub(super) fn tools(&self, run: &Run, name: &str) -> io::Result<Arc<McpTools>> {
        self.catalog(self.tool_server(run, name)?, run)
    }

    pub(super) fn execute(
        &self,
        ledger: &Ledger,
        run: &Run,
        context: &ToolContext,
        call: &ToolCall,
        control: &Control<'_>,
    ) -> io::Result<ToolReply> {
        let server = self.tool_server(run, &call.name)?;
        let tools = self.catalog(server, run)?;
        let scoped_call;
        let call = if server.workspace {
            scoped_call = {
                let mut scoped = call.clone();
                scoped
                    .arguments
                    .as_object_mut()
                    .ok_or_else(|| io::Error::other("MCP tool arguments must be an object"))?
                    .insert(
                        "_yohaku_workspace".into(),
                        json!(self.runs.join(&run.id).join("workspace")),
                    );
                scoped
            };
            &scoped_call
        } else {
            call
        };
        let effect = digest(&format!("{}:{}", run.attempt_id, call.id));
        let intent = json!({"kind":"mcp","attempt":run.attempt_id,"tool":call.name,
            "arguments_sha256":digest(&call.arguments.to_string())});
        std::thread::scope(|scope| {
            let (activity, request) = ledger
                .release(&run.id, &run.attempt_id, &effect, &intent, || {
                    control.check()?;
                    let mut active = self
                        .active
                        .lock()
                        .map_err(|_| anyhow::anyhow!("MCP activity unavailable"))?;
                    *active.entry(run.id.clone()).or_default() += 1;
                    drop(active);
                    let activity = InFlight {
                        run: &run.id,
                        active: &self.active,
                    };
                    let request = std::thread::Builder::new()
                        .name("yohaku-mcp".into())
                        .spawn_scoped(scope, move || tools.execute_in(context, call, control))?;
                    Ok((activity, request))
                })
                .map_err(|e| {
                    uncertain_stop(format!("MCP dispatch could not be verified: {e:#}"))
                })?;
            let reply = request
                .join()
                .map_err(|_| uncertain_stop("MCP request terminated unexpectedly"))?
                .map_err(|e| uncertain_stop(format!("MCP outcome could not be verified: {e}")))?;
            // Persist evidence without duplicating the potentially private response body.
            ledger
                .record_receipt(
                    &run.id,
                    &effect,
                    &json!({
                        "result_sha256": digest(&reply.content), "is_error": reply.is_error
                    }),
                )
                .map_err(|e| uncertain_stop(format!("MCP receipt publication failed: {e:#}")))?;
            drop(activity);
            Ok(reply)
        })
    }

    pub(super) fn release(&self, run_id: &str) -> Result<()> {
        let active = self
            .active
            .lock()
            .map_err(|_| anyhow::anyhow!("MCP activity unavailable"))?;
        ensure!(
            !active.contains_key(run_id),
            "An MCP call is still in flight"
        );
        if let Some(pool) = &self.pool {
            pool.release(run_id)?;
        }
        Ok(())
    }
}

struct InFlight<'a> {
    run: &'a str,
    active: &'a Mutex<HashMap<String, usize>>,
}

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        if let Ok(mut active) = self.active.lock() {
            if let Some(count) = active.get_mut(self.run) {
                *count -= 1;
                if *count == 0 {
                    active.remove(self.run);
                }
            }
        }
    }
}
