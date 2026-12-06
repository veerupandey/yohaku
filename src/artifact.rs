use anyhow::{ensure, Context, Result};
use kageha_sandbox::ProcessSandbox;
use sha2::{Digest, Sha256};
use std::{
    fmt,
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process::Stdio,
    thread,
    time::{Duration, Instant},
};
use yohaku::ledger::{now_ms, Run, MAX_ARTIFACT_BYTES};

#[derive(Debug, PartialEq, Eq)]
pub(super) enum RejectedArtifact {
    File,
    FinalText,
}

impl fmt::Display for RejectedArtifact {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("The artifact verifier rejected the candidate")
    }
}

impl std::error::Error for RejectedArtifact {}

pub(super) struct Verifier {
    path: PathBuf,
    pub(super) sha256: String,
}

impl Verifier {
    pub(super) fn open(path: &Path, state: &Path) -> Result<Self> {
        let path = path.canonicalize()?;
        ensure!(
            !path.starts_with(state),
            "Install the verifier outside the worker state directory"
        );
        let metadata = path.metadata()?;
        ensure!(
            metadata.is_file() && metadata.permissions().mode() & 0o111 != 0,
            "The verifier must be executable"
        );
        let sha256 = file_digest(&path)?;
        Ok(Self { path, sha256 })
    }

    fn check(&self, artifact: &Path, manifest: &Path, run: &Run) -> Result<()> {
        ensure!(
            run.request.verifier_sha256.as_deref() == Some(&self.sha256)
                && file_digest(&self.path)? == self.sha256,
            "The admitted verifier executable changed"
        );
        let deadline = run.request.deadline_unix_ms.saturating_sub(now_ms()?);
        ensure!(deadline > 0, "The run deadline elapsed before verification");
        let sandbox = ProcessSandbox {
            read_roots: vec![artifact.into(), manifest.into()],
            ..ProcessSandbox::default()
        };
        let mut command = sandbox.command(
            self.path.to_str().context("Invalid verifier path")?,
            &[
                artifact.to_string_lossy().into_owned(),
                manifest.to_string_lossy().into_owned(),
            ],
        )?;
        let mut child = command
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let end = Instant::now() + Duration::from_millis(deadline.min(3000));
        loop {
            if let Some(status) = child.try_wait()? {
                ensure!(status.success(), RejectedArtifact::File);
                return Ok(());
            }
            if Instant::now() >= end {
                child.kill()?;
                child.wait()?;
                anyhow::bail!("The artifact verifier exceeded its deadline");
            }
            thread::sleep(Duration::from_millis(20));
        }
    }
}

pub(super) fn verify_and_save(
    workspace: &Path,
    run: &Run,
    verifier: Option<&Verifier>,
    answer: Option<&str>,
) -> Result<(String, usize, &'static str)> {
    let candidate = match read_artifact(&workspace.join("result"), None) {
        Ok(bytes) => Ok((bytes, "workspace")),
        Err(error)
            if error
                .downcast_ref::<io::Error>()
                .is_some_and(|error| error.kind() == io::ErrorKind::NotFound) =>
        {
            if let Some(answer) = answer.filter(|answer| !answer.trim().is_empty()) {
                ensure!(
                    answer.len() <= MAX_ARTIFACT_BYTES,
                    "The final answer exceeds the artifact size limit"
                );
                Ok((answer.as_bytes().to_owned(), "answer"))
            } else {
                Err(error)
            }
        }
        Err(error) => Err(error),
    };
    let (bytes, source) = candidate.context("Read the result artifact")?;
    let parent = workspace
        .parent()
        .context("Run state directory is missing")?;
    verify_candidate(run, verifier, parent, &bytes).map_err(|error| {
        if source == "answer"
            && run.request.repository_revision.is_none()
            && error.is::<RejectedArtifact>()
        {
            RejectedArtifact::FinalText.into()
        } else {
            error
        }
    })?;
    save_snapshot(parent.join("verified.result"), &bytes)?;
    Ok((format!("{:x}", Sha256::digest(&bytes)), bytes.len(), source))
}

pub(super) fn check_workspace_result(
    workspace: &Path,
    run: &Run,
    verifier: Option<&Verifier>,
) -> Result<usize> {
    let bytes = read_artifact(&workspace.join("result"), None)
        .context("Put the deliverable in a regular file named result in the workspace")?;
    let parent = workspace
        .parent()
        .context("Run state directory is missing")?;
    verify_candidate(run, verifier, parent, &bytes)?;
    Ok(bytes.len())
}

fn verify_candidate(
    run: &Run,
    verifier: Option<&Verifier>,
    parent: &Path,
    bytes: &[u8],
) -> Result<()> {
    check_digest(bytes, run.request.artifact_sha256.as_deref())?;
    if run.request.review_source.is_some() {
        crate::review::verify(run, bytes)?;
    } else if run.request.artifact_sha256.is_none() {
        let verifier = verifier.context("The admitted artifact verifier is unavailable")?;
        let scratch = tempfile::tempdir_in(parent)?;
        let candidate = scratch.path().join("candidate");
        let manifest = scratch.path().join("request.json");
        std::fs::write(&candidate, bytes)?;
        std::fs::write(&manifest, serde_json::to_vec(run)?)?;
        verifier.check(&candidate, &manifest, run)?;
    }
    Ok(())
}

pub(super) fn save_snapshot(path: PathBuf, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().context("Snapshot directory is missing")?;
    let mut host_copy = tempfile::NamedTempFile::new_in(parent)?;
    host_copy.write_all(bytes)?;
    host_copy.as_file().sync_all()?;
    host_copy.persist(&path)?;
    File::open(parent)?.sync_all()?;
    Ok(())
}

pub(super) fn read_artifact(path: &Path, expected: Option<&str>) -> Result<Vec<u8>> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    ensure!(
        file.metadata()?.is_file(),
        "Expected a regular artifact file"
    );
    let mut data = Vec::new();
    file.take(MAX_ARTIFACT_BYTES as u64 + 1)
        .read_to_end(&mut data)?;
    ensure!(
        data.len() <= MAX_ARTIFACT_BYTES,
        "Artifact exceeds the 16 MiB size limit"
    );
    check_digest(&data, expected)?;
    Ok(data)
}

fn check_digest(bytes: &[u8], expected: Option<&str>) -> Result<()> {
    if let Some(expected) = expected {
        ensure!(
            format!("{:x}", Sha256::digest(bytes)).eq_ignore_ascii_case(expected),
            "Artifact digest mismatch"
        );
    }
    Ok(())
}

fn file_digest(path: &Path) -> Result<String> {
    let mut file = File::open(path)?;
    let mut digest = Sha256::new();
    std::io::copy(&mut file, &mut digest)?;
    Ok(format!("{:x}", digest.finalize()))
}
