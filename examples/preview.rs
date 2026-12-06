use anyhow::{ensure, Context, Result};
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use yohaku::{
    client::Client,
    ledger::{Phase, StartRequest},
};

fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let socket = PathBuf::from(args.next().context("Pass the worker socket path")?);
    let id = args.next().context("Pass a run ID or --start")?;
    let id = id.to_str().context("Run ID must be UTF-8")?;
    let client = Client::new(socket);
    if id == "--start" {
        let fields: Vec<_> = args
            .map(|field| {
                field
                    .into_string()
                    .ok()
                    .context("Start fields must be UTF-8")
            })
            .collect::<Result<_>>()?;
        let [key, deadline, task, artifact_sha256] = fields.as_slice() else {
            anyhow::bail!("After --start, pass a request key, deadline in Unix milliseconds, task, and artifact SHA-256");
        };
        let run = client.start(
            key,
            StartRequest {
                task: task.clone(),
                input_sha256: format!("{:x}", Sha256::digest(task.as_bytes())),
                deadline_unix_ms: deadline.parse().context("Parse the run deadline")?,
                max_model_calls: 8,
                artifact_sha256: Some(artifact_sha256.clone()),
                verifier_sha256: None,
                browser_grant: None,
                away_controls: false,
                network: false,
                input: None,
                repository_revision: None,
                repository_fingerprint: None,
                model_fingerprint: None,
                mcp_servers: Vec::new(),
                mcp_defaults: false,
                mcp_fingerprint: None,
                review_source: None,
                input_run: None,
                reference_images: Vec::new(),
            },
        )?;
        println!("{}", run.id);
        return Ok(());
    }
    ensure!(
        args.next().is_none(),
        "Pass only the socket path and run ID"
    );
    let run = client.status(id)?;
    println!("{}", serde_json::to_string_pretty(&run)?);
    println!("{}", serde_json::to_string(&client.meter(id)?)?);
    let mut cursor = 0;
    loop {
        let events = client.events(id, cursor)?;
        if events.is_empty() {
            break;
        }
        for event in events {
            cursor = event.cursor;
            println!("{}", serde_json::to_string(&event)?);
        }
    }
    if run.phase == Phase::Succeeded {
        println!(
            "Verified artifact size: {} bytes",
            client.artifact(id)?.len()
        );
    }
    Ok(())
}
