use crate::shell::digest;
use anyhow::{bail, ensure, Context, Result};
use kageha_browser_client::Client;
use kageha_contracts::execution::Control;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    fs::{File, OpenOptions},
    io::{self, Read},
    os::fd::AsRawFd,
    os::unix::{
        fs::{MetadataExt, OpenOptionsExt},
        net::UnixListener,
    },
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
    time::{Duration, Instant},
};
use url::Url;
use uuid::Uuid;
use yohaku::{
    client::{read_message, write_message, Reply},
    ledger::{now_ms, Ledger, Phase, Run},
};

const REQUEST_LIMIT: usize = 64 * 1024;
const NATIVE_DEADLINE: Duration = Duration::from_millis(2500);
const GRANT_TTL_MS: u64 = 5000;
pub(super) const SANDBOX_SOCKET: &str = "/tmp/yohaku-browser.sock";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    daemon_state: PathBuf,
    workspace: String,
    target: String,
    origin: String,
    #[serde(default)]
    read_only: bool,
}

pub(super) struct Browser {
    config: Config,
    grant: String,
    active: HashMap<String, Session>,
}

struct Session {
    socket: UnixListener,
    workspace: PathBuf,
    observation: Option<Observation>,
}

struct Observation {
    id: String,
    refs: HashSet<String>,
}

#[derive(Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
enum Operation {
    Observe {},
    ReadText {
        selector: String,
        #[serde(default)]
        include_control_states: bool,
    },
    Click {
        action_id: String,
        observation_id: String,
        target: String,
        expected_text: String,
        expected_selector: String,
    },
    Fill {
        action_id: String,
        observation_id: String,
        target: String,
        text: String,
    },
}

pub(super) fn socket_for(workspace: &Path) -> PathBuf {
    workspace.with_file_name("browser.sock")
}

impl Browser {
    pub(super) fn load(path: &Path, toolchain: Option<&Path>) -> Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        let metadata = file.metadata()?;
        ensure!(
            metadata.is_file()
                && metadata.mode() & 0o077 == 0
                && metadata.uid() == unsafe { libc::geteuid() },
            "The signed-in browser grant must be a worker-owned private file"
        );
        let mut source = String::new();
        file.take(8193).read_to_string(&mut source)?;
        ensure!(
            source.len() <= 8192,
            "The signed-in browser grant is too large"
        );
        let mut config: Config = serde_json::from_str(&source)?;
        ensure!(
            config.daemon_state.is_absolute()
                && !config.workspace.is_empty()
                && !config.target.is_empty(),
            "Invalid signed-in browser configuration"
        );
        ensure!(
            origin(&config.origin)? == config.origin,
            "The browser grant needs an exact HTTP or HTTPS origin"
        );
        config.daemon_state = config.daemon_state.canonicalize()?;
        let grant_file = path.canonicalize()?;
        let system_tools = [
            "/usr/bin",
            "/usr/lib",
            "/usr/share",
            "/bin",
            "/sbin",
            "/lib",
            "/lib64",
        ];
        let overlaps = system_tools
            .into_iter()
            .map(Path::new)
            .chain(toolchain)
            .any(|root| config.daemon_state.starts_with(root) || grant_file.starts_with(root));
        ensure!(
            !overlaps,
            "Keep signed-in browser authority outside the shell toolchain"
        );
        Ok(Self {
            config,
            grant: digest(&source),
            active: HashMap::new(),
        })
    }

    pub(super) fn matches(&self, grant: &str) -> bool {
        self.grant == grant
    }

    pub(super) fn read_only(&self) -> bool {
        self.config.read_only
    }

    pub(super) fn open(&mut self, run: &Run, workspace: &Path) -> Result<()> {
        ensure!(
            run.request.browser_grant.as_deref() == Some(&self.grant),
            "Signed-in browser grant changed"
        );
        if !self.active.contains_key(&run.id) {
            ensure!(
                self.active.is_empty(),
                "The granted signed-in tab is in use"
            );
            let directory_handle =
                File::open(workspace.parent().context("Missing run directory")?)?;
            let path = socket_for(workspace);
            // Bind through the open directory so the on-disk socket can sit below a long state path.
            let bind_path =
                PathBuf::from(format!("/proc/self/fd/{}", directory_handle.as_raw_fd()))
                    .join("browser.sock");
            let socket = crate::worker::listen(&path, &bind_path)?;
            directory_handle.sync_all()?;
            self.active.insert(
                run.id.clone(),
                Session {
                    socket,
                    workspace: workspace.to_owned(),
                    observation: None,
                },
            );
        }
        Ok(())
    }

    pub(super) fn poll(&mut self, ledger: &Ledger) -> Result<()> {
        for (run_id, session) in &mut self.active {
            let (mut connection, _) = match session.socket.accept() {
                Ok(result) => result,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
                Err(error) => return Err(error.into()),
            };
            connection.set_read_timeout(Some(Duration::from_millis(200)))?;
            connection.set_write_timeout(Some(Duration::from_millis(200)))?;
            let reply = match read_message(&connection, REQUEST_LIMIT).and_then(|operation| {
                let run = ledger.status(run_id)?;
                ensure!(
                    run.phase == Phase::Running,
                    "Browser access has ended for this run"
                );
                session.handle(&self.config, ledger, &run, operation)
            }) {
                Ok(data) => Reply::Ok { data },
                Err(error) => Reply::Error {
                    message: format!("{error:#}"),
                },
            };
            let _ = write_message(&mut connection, &reply, REQUEST_LIMIT);
        }
        Ok(())
    }

    pub(super) fn close(&mut self, run: &Run) {
        self.active.remove(&run.id);
    }

    pub(super) fn drain(&self, run: &Run) -> Result<()> {
        ensure!(
            run.request.browser_grant.as_deref() == Some(&self.grant),
            "Signed-in browser grant changed"
        );
        // A different daemon identity can claim only after the existing input
        // journal is idle and its grant is relinquished or expired.
        let actor = format!("yohaku-stop-{}", run.id);
        let mut client = Client::connect_to(
            &self.config.workspace,
            &actor,
            self.config.daemon_state.clone(),
            false,
        )?;
        let cancel = AtomicBool::new(false);
        let control = Control {
            cancelled: &cancel,
            deadline: Some(Instant::now() + NATIVE_DEADLINE),
        };
        let probe = Uuid::new_v4().simple().to_string();
        let grant = client.call_controlled(
            "claim_control",
            json!({"ttl_ms":GRANT_TTL_MS}),
            None,
            &format!("{probe}-claim"),
            &control,
        )?;
        client.call_controlled(
            "release_control",
            json!({}),
            Some(&grant["authority"]),
            &format!("{probe}-release"),
            &control,
        )?;
        Ok(())
    }
}

impl Session {
    fn handle(
        &mut self,
        config: &Config,
        ledger: &Ledger,
        run: &Run,
        operation: Operation,
    ) -> Result<Value> {
        ensure!(
            !config.read_only
                || matches!(
                    operation,
                    Operation::Observe {} | Operation::ReadText { .. }
                ),
            "The signed-in tab grant is read-only"
        );
        let remaining = run.request.deadline_unix_ms.saturating_sub(now_ms()?);
        ensure!(remaining > 0, "Browser grant has expired with the run");
        let cancel = AtomicBool::new(false);
        let control = Control {
            cancelled: &cancel,
            deadline: Some(Instant::now() + NATIVE_DEADLINE.min(Duration::from_millis(remaining))),
        };
        let actor = format!("yohaku-{}", run.id);
        let mut client = Client::connect_to(
            &config.workspace,
            &actor,
            config.daemon_state.clone(),
            false,
        )?;
        let mut selection = client.selection()?;
        if selection["profile"] != "embedded" {
            client.call_controlled("switch_profile",
                json!({"binding_id": selection["binding_id"], "profile": "embedded", "consent": false}),
                None, &Uuid::new_v4().simple().to_string(), &control)?;
            selection = client.selection()?;
        }
        ensure!(
            selection["target_id"] == config.target && selection["profile"] == "embedded",
            "The configured signed-in browser tab is unavailable"
        );
        let tab = selection["tabs"]
            .as_array()
            .and_then(|tabs| tabs.iter().find(|tab| tab["target_id"] == config.target))
            .context("The authorized tab is absent from the browser selection")?;
        check_origin(&tab["url"], &config.origin)?;
        let binding = json!({"browser_id": selection["browser_id"], "target_id": config.target});
        let (action_id, observation_id, target, method, arguments) = match operation {
            Operation::Observe {} => {
                let mut request = binding;
                let first = client.call_controlled(
                    "observe_tab",
                    request.clone(),
                    None,
                    &Uuid::new_v4().simple().to_string(),
                    &control,
                );
                let snapshot = match first {
                    Err(error)
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::BrokenPipe
                                | std::io::ErrorKind::UnexpectedEof
                                | std::io::ErrorKind::ConnectionReset
                        ) || serde_json::from_str::<Value>(&error.to_string())
                            .is_ok_and(|reply| reply["error_code"] == "observation_too_large") =>
                    {
                        request["compact"] = json!(true);
                        let mut retry = Client::connect_to(
                            &config.workspace,
                            &actor,
                            config.daemon_state.clone(),
                            false,
                        )?;
                        retry.call_controlled(
                            "observe_tab",
                            request,
                            None,
                            &Uuid::new_v4().simple().to_string(),
                            &control,
                        )?
                    }
                    result => result?,
                };
                check_origin(&snapshot["url"], &config.origin)?;
                let (observation, result) = scoped_observation(snapshot)?;
                self.observation = Some(observation);
                return Ok(result);
            }
            Operation::ReadText {
                selector,
                include_control_states,
            } => {
                ensure!(
                    !selector.trim().is_empty() && selector.len() <= 512,
                    "Use a CSS selector of up to 512 bytes"
                );
                let mut request = binding;
                request["text_selector"] = json!(selector);
                request["text_origin"] = json!(config.origin);
                if include_control_states {
                    request["text_controls"] = json!(true);
                }
                let result = client.call_controlled(
                    "observe_tab",
                    request,
                    None,
                    &Uuid::new_v4().simple().to_string(),
                    &control,
                )?;
                check_origin(&result["url"], &config.origin)?;
                return Ok(result);
            }
            Operation::Click {
                action_id,
                observation_id,
                target,
                expected_text,
                expected_selector,
            } => {
                ensure!(
                    !expected_text.trim().is_empty()
                        && expected_text.len() <= 512
                        && !expected_selector.trim().is_empty()
                        && expected_selector.len() <= 512,
                    "Click requires a bounded confirmation selector and expected text"
                );
                (
                    action_id,
                    observation_id,
                    target,
                    "click_observed",
                    json!({"expected_text": expected_text, "expected_selector": expected_selector}),
                )
            }
            Operation::Fill {
                action_id,
                observation_id,
                target,
                text,
            } => (
                action_id,
                observation_id,
                target,
                "fill_observed",
                json!({"text": text}),
            ),
        };
        ensure!(
            !action_id.is_empty() && action_id.len() <= 128,
            "Invalid browser action ID"
        );
        let observed = self
            .observation
            .take()
            .context("Observe the authorized tab before sending input")?;
        ensure!(
            observed.id == observation_id && observed.refs.contains(&target),
            "Browser action requires a current main-document reference"
        );
        let pending = ledger.unresolved_effects(&run.id)?;
        ensure!(
            !pending
                .iter()
                .any(|(_, intent)| intent["kind"] == "browser"),
            "A browser action has an unresolved receipt"
        );
        let attempt = digest(&format!("{}:browser:{action_id}", run.id));
        let mut params = binding;
        params["observation_id"] = json!(observation_id);
        params["target"] = json!(target);
        let params_object = params
            .as_object_mut()
            .context("Browser binding is invalid")?;
        params_object.extend(
            arguments
                .as_object()
                .context("Browser arguments are invalid")?
                .clone(),
        );
        let intent = json!({"kind":"browser", "native_request_id": attempt, "target": config.target, "method": method});
        let released = ledger.release(&run.id, &run.attempt_id, &attempt, &intent, || {
            crate::workspace::verify(&self.workspace, run)?;
            let grant = client.call_controlled(
                "claim_control",
                json!({"ttl_ms":GRANT_TTL_MS}),
                None,
                &format!("{attempt}-claim"),
                &control,
            )?;
            let result = client.call_controlled(
                method,
                params,
                Some(&grant["authority"]),
                &attempt,
                &control,
            );
            let release_control = Control {
                cancelled: &cancel,
                deadline: Some(Instant::now() + NATIVE_DEADLINE),
            };
            let mut release = Client::connect_to(
                &config.workspace,
                &actor,
                config.daemon_state.clone(),
                false,
            )?;
            release.call_controlled(
                "release_control",
                json!({}),
                Some(&grant["authority"]),
                &format!("{attempt}-release"),
                &release_control,
            )?;
            Ok(result)
        })?;
        match released {
            Ok(result) => {
                let state = result["receipt"]["state"]
                    .as_str()
                    .context("Browser returned no native receipt")?;
                ensure!(
                    matches!(state, "not_dispatched" | "verified" | "reconciled"),
                    "Browser input outcome requires review"
                );
                let receipt = json!({"native_request_id": attempt, "state": state});
                ledger.record_receipt(&run.id, &attempt, &receipt)?;
                Ok(receipt)
            }
            Err(error) => {
                if serde_json::from_str::<Value>(&error.to_string())
                    .is_ok_and(|error| error["execution_phase"] == "not_dispatched")
                {
                    ledger.record_receipt(
                        &run.id,
                        &attempt,
                        &json!({"native_request_id": attempt, "state": "not_dispatched"}),
                    )?;
                }
                Err(error.into())
            }
        }
    }
}

pub(super) fn origin(value: &str) -> Result<String> {
    let url = Url::parse(value)?;
    ensure!(
        matches!(url.scheme(), "http" | "https")
            && url.username().is_empty()
            && url.password().is_none(),
        "An HTTP or HTTPS document URL without credentials is required"
    );
    Ok(url.origin().ascii_serialization())
}

fn check_origin(value: &Value, allowed: &str) -> Result<()> {
    let url = value
        .as_str()
        .context("The browser did not return the document URL")?;
    if origin(url)? != allowed {
        bail!("The document is outside the granted origin");
    }
    Ok(())
}

fn scoped_observation(snapshot: Value) -> Result<(Observation, Value)> {
    let id = snapshot["observation_id"]
        .as_str()
        .context("The browser returned no observation identity")?
        .to_owned();
    let controls: Vec<_> = snapshot["controls"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|item| item["frame_id"].is_null() && item["secure_input"] != true)
        .filter(|item| item["ref"].as_str().is_some())
        .map(|item| {
            let mut control =
                json!({"ref": item["ref"], "role": item["role"], "name": item["name"]});
            for key in ["checked", "selected"] {
                match &item[key] {
                    Value::Bool(state) => control[key] = json!(state),
                    Value::String(state) if state == "true" || state == "false" => {
                        control[key] = json!(state == "true");
                    }
                    Value::String(state) if key == "checked" && state == "mixed" => {
                        control[key] = json!(state);
                    }
                    _ => {}
                }
            }
            control
        })
        .collect();
    let refs = controls
        .iter()
        .filter_map(|item| item["ref"].as_str().map(str::to_owned))
        .collect();
    let result = json!({"observation_id": id, "url": snapshot["url"], "text": snapshot["text"],
        "controls": controls, "truncated": snapshot["truncated"]});
    Ok((Observation { id, refs }, result))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scoped_observation_keeps_control_state_and_drops_input_values() {
        let (_, result) = scoped_observation(json!({
            "observation_id":"observation", "controls":[
                {"ref":"e1","role":"checkbox","name":"On","checked":"true","value":"private"},
                {"ref":"e2","role":"radio","name":"Off","checked":false},
                {"ref":"e3","role":"option","name":"Chosen","selected":true},
                {"ref":"e4","role":"checkbox","name":"Partial","checked":"mixed","selected":"private"},
                {"ref":"e5","role":"textbox","name":"Filtered","secure_input":true},
                {"ref":"e6","role":"checkbox","name":"Filtered","frame_id":"child","checked":true}
            ]
        })).unwrap();
        assert_eq!(
            result["controls"],
            json!([
                {"ref":"e1","role":"checkbox","name":"On","checked":true},
                {"ref":"e2","role":"radio","name":"Off","checked":false},
                {"ref":"e3","role":"option","name":"Chosen","selected":true},
                {"ref":"e4","role":"checkbox","name":"Partial","checked":"mixed"}
            ])
        );
    }
}
