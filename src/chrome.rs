use anyhow::{ensure, Context, Result};
use kageha_browser_client::Client;
use serde_json::{json, Value};
use std::{
    fs::{File, OpenOptions},
    io::{Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
};
use uuid::Uuid;

pub(super) fn prepare(directory: &Path, url: &str, workspace: &str, path: &Path) -> Result<()> {
    let _ = crate::browser::origin(url)?;
    ensure!(!workspace.is_empty(), "Specify a Kageha workspace ID");
    let active_port = directory.join("DevToolsActivePort");
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&active_port)
        .context("Open Chrome's DevToolsActivePort after enabling remote debugging")?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file() && metadata.uid() == unsafe { libc::geteuid() },
        "Chrome's DevToolsActivePort must be owned by the current user"
    );
    let mut endpoint = String::new();
    file.take(1025).read_to_string(&mut endpoint)?;
    ensure!(
        endpoint.len() <= 1024,
        "Chrome's debugger endpoint is too large"
    );
    let (port, socket) = endpoint
        .split_once('\n')
        .context("Read Chrome's debugger endpoint")?;
    let port: u16 = port.trim().parse().context("Read Chrome's debugger port")?;
    ensure!(port > 0, "Chrome's debugger port must be nonzero");
    let id = socket
        .trim()
        .strip_prefix("/devtools/browser/")
        .context("Expected a browser debugger endpoint")?;
    let id = Uuid::parse_str(id).context("Read Chrome's browser debugger identifier")?;
    write_private_json(
        path,
        &json!({
            "workspace_id": workspace,
            "endpoints": {"embedded": format!("ws://127.0.0.1:{port}/devtools/browser/{id}")},
            "embedded_chrome_url": url::Url::parse(url)?.as_str(),
        }),
    )?;
    Ok(())
}

pub(super) fn attach(
    state: &Path,
    url: &str,
    workspace: &str,
    path: &Path,
    read_only: bool,
) -> Result<String> {
    let origin = crate::browser::origin(url)?;
    let url = url::Url::parse(url)?;
    ensure!(
        !path.exists(),
        "Choose a new path for the private browser grant"
    );
    let state = state.canonicalize()?;
    let mut client = Client::connect_to(workspace, "yohaku-operator", state.clone(), false)?;
    let selection = client.selection()?;
    eprintln!("Approve the requested connection in Chrome.");
    client
        .call_user_interactive(
            "switch_profile",
            json!({"profile": "embedded", "binding_id": selection["binding_id"], "consent": true}),
            None,
        )
        .context("Attach the configured Chrome tab")?;
    let selected = client.selection()?;
    let target = selected["target_id"]
        .as_str()
        .context("Chrome did not select a tab")?;
    let tab = selected["tabs"]
        .as_array()
        .and_then(|tabs| match tabs.as_slice() {
            [tab] => Some(tab),
            _ => None,
        })
        .context("Expected one approved Chrome tab")?;
    ensure!(
        selected["profile"] == "embedded"
            && tab["target_id"] == target
            && tab["url"] == url.as_str(),
        "The selected Chrome tab does not match the requested URL"
    );
    write_private_json(
        path,
        &json!({
            "daemon_state": state, "workspace": workspace, "target": target, "origin": origin,
            "read_only": read_only,
        }),
    )
}

fn write_private_json(path: &Path, value: &Value) -> Result<String> {
    let directory = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut temporary = tempfile::NamedTempFile::new_in(directory)?;
    let source = serde_json::to_string_pretty(value)?;
    temporary.write_all(source.as_bytes())?;
    temporary.as_file().sync_all()?;
    temporary
        .persist_noclobber(path)
        .context("Write the private browser configuration")?;
    File::open(directory)?.sync_all()?;
    Ok(crate::shell::digest(&source))
}
