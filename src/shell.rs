use crate::{
    artifact::{check_workspace_result, Verifier},
    knowledge::{self, Knowledge},
    linux::{sandbox_command, Delegation},
    mcp_worker::Mcp,
    workspace,
};
use anyhow::{ensure, Context, Result};
use kageha_contracts::execution::{
    uncertain_stop, Control, DispatchAccess, ToolBinding, ToolCall, ToolContext, ToolPort,
    ToolReply,
};
use kageha_runtime::lifecycle::{RunState, RunStore};
use kageha_workspace::ReadWorkspace;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    io::{self, Read},
    os::fd::AsRawFd,
    path::PathBuf,
    process::{Child, Stdio},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};
use yohaku::{
    client::Meter,
    ledger::{now_ms, Ledger, Phase, Run},
};

const OUTPUT_LIMIT: usize = 16_384;
const POLL: Duration = Duration::from_millis(20);

pub(super) struct Shell {
    pub(super) ledger: Arc<Ledger>,
    pub(super) attempt_store: Arc<dyn RunStore>,
    pub(super) delegation: Delegation,
    pub(super) root: PathBuf,
    pub(super) browser_toolchain: Option<PathBuf>,
    pub(super) browser_client: Option<PathBuf>,
    pub(super) network_available: bool,
    pub(super) specialists: bool,
    pub(super) knowledge: Option<Arc<Knowledge>>,
    pub(super) mcp: Mcp,
    pub(super) verifier: Option<Verifier>,
    pub(super) repository_verifier: Option<Verifier>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Arguments {
    command: String,
    timeout_s: u64,
}

impl Arguments {
    pub(super) fn parse(call: &ToolCall) -> Result<Self> {
        let args: Self = serde_json::from_value(call.arguments.clone())?;
        ensure!(
            !args.command.trim().is_empty() && args.command.len() <= 65_536,
            "Invalid shell command"
        );
        ensure!(
            (1..=7200).contains(&args.timeout_s),
            "Shell timeout must be between 1 and 7200 seconds"
        );
        Ok(args)
    }
}

impl Shell {
    pub(super) fn verifier_for(&self, repository: bool) -> Option<&Verifier> {
        self.repository_verifier
            .as_ref()
            .filter(|_| repository)
            .or(self.verifier.as_ref())
    }

    pub(super) fn pinned_verifier(&self, run: &Run) -> Option<&Verifier> {
        let pin = run.request.verifier_sha256.as_deref()?;
        [self.verifier.as_ref(), self.repository_verifier.as_ref()]
            .into_iter()
            .flatten()
            .find(|verifier| verifier.sha256 == pin)
    }

    pub(super) fn meter(&self, run: &Run) -> Result<Meter> {
        let budget = self.attempt_store.request_budget_snapshot(&run.id)?;
        let active_specialists = if self.specialists {
            Some(
                self.attempt_store
                    .active()?
                    .into_iter()
                    .filter(|child| child.spec.parent.as_deref() == Some(&run.id))
                    .count(),
            )
        } else {
            None
        };
        Ok(Meter {
            deadline_unix_ms: run.request.deadline_unix_ms,
            remaining_wall_ms: run.request.deadline_unix_ms.saturating_sub(now_ms()?),
            model_calls_used: budget["used_model_calls"].as_u64().unwrap_or(0),
            model_calls_limit: run.request.max_model_calls,
            active_specialists,
        })
    }
    pub(super) fn workspace(&self, run: &Run) -> PathBuf {
        self.root.join(&run.id).join("workspace")
    }

    pub(super) fn check_empty(&self, id: &str) -> Result<bool> {
        self.delegation
            .run_scope(id, false)?
            .map_or(Ok(true), |scope| Ok(!scope.populated()?))
    }

    pub(super) fn stop(&self, id: &str) -> Result<()> {
        if let Some(scope) = self.delegation.run_scope(id, false)? {
            scope.stop()?;
            scope.remove()?;
        }
        Ok(())
    }

    fn authorized_run(&self, context: &ToolContext) -> io::Result<Run> {
        let run = self
            .ledger
            .status(&context.session)
            .map_err(io::Error::other)?;
        self.attempt_store
            .find_turn(&context.turn)
            .map_err(io::Error::other)?
            .filter(|attempt| {
                attempt.spec.session == run.id
                    && attempt.spec.id == run.attempt_id
                    && attempt.state == RunState::Running
                    && !attempt.cancel_requested
            })
            .ok_or_else(|| uncertain_stop("The attempt no longer owns this run"))?;
        Ok(run)
    }

    fn specialist_reader(&self, context: &ToolContext) -> io::Result<ReadWorkspace> {
        let child = self
            .attempt_store
            .find_turn(&context.turn)
            .map_err(io::Error::other)?
            .filter(|record| {
                record.spec.session == context.session
                    && record.spec.agent == "specialist"
                    && record.state == RunState::Running
                    && !record.cancel_requested
            })
            .ok_or_else(|| uncertain_stop("The specialist session is unavailable"))?;
        let parent = child
            .spec
            .parent
            .as_deref()
            .ok_or_else(|| uncertain_stop("A specialist needs an owning run"))?;
        let run = self.ledger.status(parent).map_err(io::Error::other)?;
        if run.phase != Phase::Running || child.spec.parent_run.as_deref() != Some(&run.attempt_id)
        {
            return Err(uncertain_stop(
                "The specialist’s lead attempt is no longer active",
            ));
        }
        let workspace = self.workspace(&run);
        workspace::verify(&workspace, &run).map_err(io::Error::other)?;
        ReadWorkspace::new(&workspace)
    }

    fn previous_workspace(&self, run: &Run) -> Option<PathBuf> {
        let source = self.ledger.status(run.request.input_run.as_deref()?).ok()?;
        let old = &source.request;
        let current = &run.request;
        if source.phase != Phase::Succeeded
            || old.repository_revision != current.repository_revision
            || old.repository_fingerprint != current.repository_fingerprint
            || old.browser_grant != current.browser_grant
            || old.mcp_fingerprint != current.mcp_fingerprint
            || (!old.network && current.network)
        {
            return None;
        }
        let workspace = self.workspace(&source);
        workspace::verify(&workspace, &source).ok()?;
        Some(workspace)
    }

    fn command(
        &self,
        run: &Run,
        call: &ToolCall,
        attempt: &str,
        control: &Control<'_>,
    ) -> Result<ToolReply> {
        let args = Arguments::parse(call)?;
        let remaining = run.request.deadline_unix_ms.saturating_sub(now_ms()?);
        ensure!(remaining > 0, "Run deadline elapsed");
        let machine_deadline =
            Instant::now() + Duration::from_millis(remaining.min(args.timeout_s * 1000));
        let mut reads = self.browser_toolchain.as_slice().to_vec();
        let browser_socket = run
            .request
            .browser_grant
            .as_ref()
            .map(|_| crate::browser::socket_for(&self.workspace(run)));
        if let Some(socket) = &browser_socket {
            reads.push(socket.clone());
            reads.extend(self.browser_client.iter().cloned());
        }
        let input = (run.request.input.is_some() || run.request.input_run.is_some())
            .then(|| self.workspace(run).with_file_name("input.snapshot"));
        if let Some(path) = &input {
            reads.push(path.clone());
        }
        let previous = self.previous_workspace(run);
        reads.extend(previous.iter().cloned());
        let references = workspace::references(&self.workspace(run), run);
        reads.extend(references.iter().cloned());
        ensure!(
            !run.request.network || self.network_available,
            "The worker's requested network namespace is unavailable"
        );
        let mut command = sandbox_command(
            &self.workspace(run),
            &args.command,
            &reads,
            run.request.network,
            browser_socket.as_deref(),
        )?;
        if browser_socket.is_some() {
            command.env("YOHAKU_BROWSER_SOCKET", crate::browser::SANDBOX_SOCKET);
            if let Some(client) = &self.browser_client {
                command.env("YOHAKU_BROWSER_CLIENT", client);
            }
        }
        if let Some(path) = input {
            command.env("YOHAKU_INPUT", path);
        }
        if let Some(path) = previous {
            command.env("YOHAKU_PREVIOUS_WORKSPACE", path);
        }
        if let Some(path) = references {
            command.env("YOHAKU_REFERENCES", path);
        }
        if let Some(toolchain) = &self.browser_toolchain {
            command.env("YOHAKU_BROWSER_TOOLCHAIN", toolchain);
            command.env("PLAYWRIGHT_BROWSERS_PATH", toolchain.join("browsers"));
        }
        command.stdout(Stdio::piped()).stderr(Stdio::piped());

        let effect_id = digest(&format!("{}:{}", attempt, call.id));
        let intent = json!({"kind": "shell", "attempt": attempt, "call_id": call.id, "command_sha256": digest(&args.command)});
        let launched = self
            .ledger
            .release(&run.id, attempt, &effect_id, &intent, || {
                workspace::verify(&self.workspace(run), run)?;
                let scope = self
                    .delegation
                    .run_scope(&run.id, true)?
                    .context("Create run scope")?;
                scope.prepare(&mut command)?;
                control.check()?;
                Ok(command
                    .spawn()
                    .context("Spawn command inside the run's cgroup")?)
            });
        let mut child = launched
            .map_err(|e| uncertain_stop(format!("Shell dispatch could not be verified: {e:#}")))?;
        let mut evidence = match collect(&mut child, control, machine_deadline) {
            Ok(evidence) => evidence,
            Err(error) => {
                // An interrupted foreground shell can leave descendants. The worker
                // checks the whole cgroup before allowing continuation or completion.
                let _ = child.kill();
                let _ = child.wait();
                return Err(uncertain_stop(format!(
                    "Shell outcome could not be verified: {error:#}"
                ))
                .into());
            }
        };
        self.ledger
            .record_receipt(&run.id, &effect_id, &evidence)
            .map_err(|e| uncertain_stop(format!("Shell receipt publication failed: {e:#}")))?;
        if let Ok(meter) = self.meter(run) {
            evidence["meter"] = json!(meter);
        }
        Ok(ToolReply::success(evidence.to_string()))
    }
}

impl ToolPort for Shell {
    fn discover(&self) -> io::Result<Vec<Value>> {
        Ok(vec![
            json!({"type":"function","function": {
                "name":"shell", "description":"Run a Bash command in the run workspace with bounded output.",
                "parameters":{"type":"object","properties":{
                    "command":{"type":"string"},"timeout_s":{"type":"integer","minimum":1,"maximum":7200}
                },"required":["command","timeout_s"],"additionalProperties":false}
            }}),
            json!({"type":"function","function":{
                "name":"check_result", "description":"Run the delivery check on the workspace file result. Returns whether it passed without publishing the file. Repair any failures before finishing.",
                "parameters":{"type":"object","properties":{},"additionalProperties":false}
            }}),
        ])
    }

    fn discover_in(&self, context: &ToolContext) -> io::Result<Vec<Value>> {
        if context.session.starts_with("worker-") {
            return self.specialist_reader(context)?.discover();
        }
        let run = self
            .ledger
            .status(&context.session)
            .map_err(io::Error::other)?;
        let mut tools = self.discover()?;
        if !run.request.mcp_defaults || self.knowledge.is_none() {
            tools.extend(self.mcp.discover(&run)?);
        }
        if let Some(knowledge) = &self.knowledge {
            tools.extend(knowledge.run_tools(!run.request.mcp_servers.is_empty()));
        }
        Ok(tools)
    }

    fn binding(&self, context: &ToolContext, call: &ToolCall) -> io::Result<ToolBinding> {
        if call.name == "read_file" {
            return self.specialist_reader(context)?.binding(context, call);
        }
        if matches!(call.name.as_str(), "shell" | "check_result") {
            return Ok(ToolBinding {
                binding: "tools.default".into(),
                generation: 1,
                resource: call.name.clone(),
                class: if call.name == "shell" {
                    kageha_contracts::policy::ActionClass::Mutation
                } else {
                    kageha_contracts::policy::ActionClass::ReadOnly
                },
                detail: if call.name == "shell" {
                    "Run shell in the configured tool binding".into()
                } else {
                    "Check the result file in the run workspace".into()
                },
                fingerprint: String::new(),
            });
        }
        let run = self.authorized_run(context)?;
        if knowledge::read_tool(&call.name) && self.knowledge.is_some() {
            return Ok(ToolBinding {
                binding: "tools.knowledge".into(),
                generation: 1,
                resource: call.name.clone(),
                class: kageha_contracts::policy::ActionClass::ReadOnly,
                detail: "Read this worker's private knowledge or admitted capability catalog"
                    .into(),
                fingerprint: String::new(),
            });
        }
        let resolved = Mcp::resolve(call)?;
        self.mcp
            .tools(&run, &resolved.name)?
            .binding(context, &resolved)
    }

    fn dispatch_access_in(
        &self,
        context: &ToolContext,
        call: &ToolCall,
    ) -> io::Result<DispatchAccess> {
        if call.name == "read_file" {
            return self.specialist_reader(context)?.dispatch_access(call);
        }
        if matches!(call.name.as_str(), "shell" | "check_result") {
            return Ok(DispatchAccess::Exclusive);
        }
        let run = self.authorized_run(context)?;
        if knowledge::read_tool(&call.name) && self.knowledge.is_some() {
            return Ok(DispatchAccess::Resource(String::new()));
        }
        let resolved = Mcp::resolve(call)?;
        self.mcp
            .tools(&run, &resolved.name)?
            .dispatch_access_in(context, &resolved)
    }

    fn accepts_unlisted(&self, _: &str) -> Option<bool> {
        Some(false)
    }

    fn execute(&self, _: &ToolCall, _: &Control<'_>) -> io::Result<ToolReply> {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "A Yohaku run binding is required",
        ))
    }

    fn execute_in(
        &self,
        context: &ToolContext,
        call: &ToolCall,
        control: &Control<'_>,
    ) -> io::Result<ToolReply> {
        if call.name == "read_file" {
            return self.specialist_reader(context)?.execute(call, control);
        }
        let run = self.authorized_run(context)?;
        if let Some(knowledge) = &self.knowledge {
            if knowledge::read_tool(&call.name) {
                return Ok(knowledge
                    .run(&self.mcp, &run, context, call, control)
                    .unwrap_or_else(ToolReply::failure));
            }
        }
        if call.name == "check_result" {
            if call.arguments != json!({}) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "check_result takes no arguments",
                ));
            }
            control.check()?;
            let response = match check_workspace_result(
                &self.workspace(&run),
                &run,
                self.pinned_verifier(&run),
            ) {
                Ok(bytes) => json!({"verified": true, "bytes": bytes}),
                Err(error) => json!({"verified": false, "reason": format!("{error:#}")}),
            };
            control.check()?;
            return Ok(ToolReply::success(response.to_string()));
        }
        if call.name != "shell" {
            let resolved = Mcp::resolve(call)?;
            return self
                .mcp
                .execute(&self.ledger, &run, context, &resolved, control);
        }
        let result = self.command(&run, call, &run.attempt_id, control);
        result.map_err(|error| match error.downcast::<io::Error>() {
            Ok(error) => error,
            Err(error) => io::Error::other(error),
        })
    }

    fn execute_authorized_in(
        &self,
        context: &ToolContext,
        call: &ToolCall,
        authority: &ToolBinding,
        control: &Control<'_>,
    ) -> io::Result<ToolReply> {
        if call.name == "read_file" {
            return self
                .specialist_reader(context)?
                .execute_authorized_in(context, call, authority, control);
        }
        if self.binding(context, call)? != *authority {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Tool authority changed before dispatch",
            ));
        }
        self.execute_in(context, call, control)
    }
}

pub(super) fn digest(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

fn collect(child: &mut Child, control: &Control<'_>, deadline: Instant) -> Result<Value> {
    let mut stdout = child.stdout.take().context("Open stdout")?;
    let mut stderr = child.stderr.take().context("Open stderr")?;
    nonblocking(&stdout)?;
    nonblocking(&stderr)?;
    let mut out = Output::default();
    let mut err = Output::default();
    loop {
        control.check()?;
        ensure!(Instant::now() < deadline, "Shell deadline elapsed");
        out.drain(&mut stdout)?;
        err.drain(&mut stderr)?;
        if let Some(status) = child.try_wait()? {
            out.drain(&mut stdout)?;
            err.drain(&mut stderr)?;
            return Ok(
                json!({"status": status.to_string(), "exit_code": status.code(),
                "stdout": String::from_utf8_lossy(&out.bytes), "stderr": String::from_utf8_lossy(&err.bytes),
                "output_truncated": out.truncated || err.truncated}),
            );
        }
        thread::sleep(POLL);
    }
}

fn nonblocking(file: &impl AsRawFd) -> io::Result<()> {
    let fd = file.as_raw_fd();
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags == -1 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[derive(Default)]
struct Output {
    bytes: Vec<u8>,
    truncated: bool,
}

impl Output {
    fn drain(&mut self, stream: &mut impl Read) -> io::Result<()> {
        let mut chunk = [0; 4096];
        for _ in 0..16 {
            let size = match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(size) => size,
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                Err(err) => return Err(err),
            };
            let available = size.min(OUTPUT_LIMIT - self.bytes.len());
            self.bytes.extend_from_slice(&chunk[..available]);
            self.truncated |= available < size;
        }
        Ok(())
    }
}
