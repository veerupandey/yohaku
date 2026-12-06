use anyhow::{ensure, Context, Result};
use std::{
    ffi::OsStr,
    fs::File,
    io::{Seek, Write},
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};
use yohaku::{client::Client, ledger::Phase};

pub(crate) fn apply(client: &Client, run_id: &str, directory: &Path, check: bool) -> Result<()> {
    let run = client.status(run_id)?;
    ensure!(
        run.phase == Phase::Succeeded,
        "Run {run_id} has no verified result"
    );
    let revision = run
        .request
        .repository_revision
        .as_deref()
        .context("The run has no pinned Git revision")?;
    let mut root = git(directory);
    let output = checked(
        root.args(["rev-parse", "--show-toplevel"]).output(),
        "Find the Git checkout",
    )?;
    let root = PathBuf::from(OsStr::from_bytes(
        output.stdout.strip_suffix(b"\n").unwrap_or(&output.stdout),
    ));
    check_revision(&root, revision)?;

    let mut patch = tempfile::tempfile().context("Store the verified patch for Git")?;
    patch.write_all(&client.artifact(run_id)?)?;
    let mut verify = git(&root);
    apply_with(
        &mut patch,
        verify.args(["apply", "--check"]),
        "Check the verified patch",
    )?;
    if check {
        println!("The patch applies cleanly to {}.", root.display());
        return Ok(());
    }

    check_revision(&root, revision)?;
    let mut apply = git(&root);
    apply_with(&mut patch, apply.arg("apply"), "Apply the verified patch")?;
    println!(
        "Applied the patch to {}. Review it with git diff.",
        root.display()
    );
    Ok(())
}

fn git(directory: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .args(["--no-pager", "-C"])
        .arg(directory)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_INDEX_FILE");
    command
}

fn check_revision(root: &Path, revision: &str) -> Result<()> {
    let output = checked(
        git(root).args(["rev-parse", "--verify", "HEAD"]).output(),
        "Read the checkout revision",
    )?;
    let head = std::str::from_utf8(&output.stdout)?.trim();
    ensure!(
        head.eq_ignore_ascii_case(revision),
        "The checkout is at {head}. This patch is pinned to {revision}"
    );
    Ok(())
}

fn apply_with(patch: &mut File, command: &mut Command, action: &str) -> Result<()> {
    patch.rewind()?;
    checked(
        command
            .args(["--", "-"])
            .stdin(Stdio::from(patch.try_clone()?))
            .output(),
        action,
    )?;
    Ok(())
}

fn checked(output: std::io::Result<Output>, action: &str) -> Result<Output> {
    let output = output.with_context(|| format!("{action} with git"))?;
    ensure!(
        output.status.success(),
        "{action} failed. {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(output)
}
