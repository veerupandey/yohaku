use crate::{
    artifact::{read_artifact, save_snapshot},
    shell::digest,
};
use anyhow::{ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
};
use yohaku::{chat::saved_image, ledger::Run};

const MAX_ARCHIVE_BYTES: u64 = 256 * 1024 * 1024;

pub(super) struct Repository {
    path: PathBuf,
    pub(super) fingerprint: String,
}

#[derive(Debug, Deserialize, Serialize)]
pub(super) struct Binding {
    device: u64,
    inode: u64,
    input_sha256: String,
    pub(super) repository_revision: Option<String>,
    pub(super) archive_sha256: Option<String>,
}

impl Repository {
    pub(super) fn open(path: &Path, state: &Path) -> Result<Self> {
        let path = path.canonicalize()?;
        ensure!(
            !path.starts_with(state) && !state.starts_with(&path),
            "Keep the granted repository separate from the worker state"
        );
        ensure!(
            path.join(".git").exists(),
            "Configure the root of a Git checkout"
        );
        let fingerprint = repository_fingerprint(&path)?;
        let repository = Self { path, fingerprint };
        let output = repository
            .git()
            .args(["rev-parse", "--show-toplevel"])
            .output()?;
        ensure!(
            output.status.success()
                && String::from_utf8(output.stdout)?.trim()
                    == repository
                        .path
                        .to_str()
                        .context("Invalid repository path")?,
            "Git could not verify the configured checkout root"
        );
        Ok(repository)
    }

    pub(super) fn verify_revision(&self, revision: &str) -> Result<()> {
        ensure!(
            matches!(revision.len(), 40 | 64) && revision.bytes().all(|b| b.is_ascii_hexdigit()),
            "Provide a full Git commit ID"
        );
        ensure!(
            repository_fingerprint(&self.path)? == self.fingerprint,
            "The configured repository was replaced"
        );
        let object = format!("{revision}^{{commit}}");
        let output = self
            .git()
            .args(["rev-parse", "--verify", "--end-of-options", &object])
            .output()?;
        ensure!(
            output.status.success()
                && String::from_utf8(output.stdout)?
                    .trim()
                    .eq_ignore_ascii_case(revision),
            "The selected commit is unavailable in the configured repository"
        );
        Ok(())
    }

    fn git(&self) -> Command {
        let mut command = Command::new("/usr/bin/timeout");
        command
            .args(["--kill-after=1s", "30s", "/usr/bin/git", "--no-pager", "-C"])
            .arg(&self.path)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::null())
            .stderr(Stdio::null());
        command
    }

    fn materialize(&self, revision: &str, workspace: &Path, staging: &Path) -> Result<String> {
        self.verify_revision(revision)?;
        let mut archive = tempfile::tempfile_in(staging)?;
        let mut child = self
            .git()
            .args(["archive", "--format=tar", revision])
            .stdout(Stdio::piped())
            .spawn()?;
        let stdout = child.stdout.take().context("Open Git archive stream")?;
        let copied = io::copy(&mut stdout.take(MAX_ARCHIVE_BYTES + 1), &mut archive);
        if !matches!(copied, Ok(bytes) if bytes <= MAX_ARCHIVE_BYTES) {
            let _ = child.kill();
        }
        let status = child.wait()?;
        ensure!(
            copied? <= MAX_ARCHIVE_BYTES,
            "The Git snapshot exceeds 256 MiB"
        );
        ensure!(status.success(), "Git could not export the pinned commit");
        archive.rewind()?;
        let mut hasher = Sha256::new();
        io::copy(&mut archive, &mut hasher)?;
        let archive_sha256 = format!("{:x}", hasher.finalize());
        archive.rewind()?;
        let mut archive = tar::Archive::new(archive);
        for entry in archive.entries()? {
            let mut entry = entry?;
            let kind = entry.header().entry_type();
            // Git records the commit ID in a global PAX header, which is metadata.
            if kind.is_pax_global_extensions() {
                continue;
            }
            let path = entry.path()?;
            let first = path.components().next();
            ensure!(
                matches!(first, Some(Component::Normal(name)) if name != "result" && name != ".git"),
                "The checkout contains a reserved or invalid workspace path"
            );
            ensure!(
                kind.is_file() || kind.is_dir() || kind.is_symlink(),
                "Only files, directories and symlinks are allowed in Git snapshots"
            );
            ensure!(
                entry.unpack_in(workspace)?,
                "A Git archive entry escaped the workspace"
            );
        }
        sync_directory(workspace)?;
        Ok(archive_sha256)
    }
}

pub(super) fn prepare(
    workspace: &Path,
    run: &Run,
    repository: Option<&Repository>,
) -> Result<Binding> {
    let target = workspace
        .parent()
        .context("Run workspace is missing its state directory")?;
    if target.try_exists()? {
        return verify(workspace, run);
    }
    let parent = target.parent().context("Run state is missing its parent")?;
    let stage = tempfile::tempdir_in(parent)?;
    let folder = stage.path().join("workspace");
    fs::DirBuilder::new().mode(0o700).create(&folder)?;
    if let Some(input) = &run.request.input {
        save_snapshot(stage.path().join("input.snapshot"), input)?;
    }
    if let Some(source) = &run.request.input_run {
        let bytes = read_artifact(
            &parent.join(source).join("verified.result"),
            Some(&run.request.input_sha256),
        )
        .context("Read the previous verified result")?;
        save_snapshot(stage.path().join("input.snapshot"), &bytes)?;
    }
    if let Some(path) = references(&folder, run) {
        fs::DirBuilder::new().mode(0o700).create(&path)?;
        for image in reference_files(run) {
            let (name, source) = image?;
            let bytes = match source {
                ReferenceImage::Saved(checksum) => read_artifact(
                    &parent.with_file_name("chat-images").join(checksum),
                    Some(checksum),
                )?,
                ReferenceImage::Preview(data) => STANDARD.decode(data)?,
            };
            save_snapshot(path.join(name), &bytes)?;
        }
    }
    let archive_sha256 = if let Some(revision) = &run.request.repository_revision {
        let repository = repository.context("The admitted Git checkout is unavailable")?;
        ensure!(
            run.request.repository_fingerprint.as_deref() == Some(&repository.fingerprint),
            "The granted repository binding changed before import"
        );
        Some(repository.materialize(revision, &folder, stage.path())?)
    } else {
        None
    };
    let metadata = open_workspace(&folder)?.metadata()?;
    let binding = Binding {
        device: metadata.dev(),
        inode: metadata.ino(),
        input_sha256: run.request.input_sha256.clone(),
        repository_revision: run.request.repository_revision.clone(),
        archive_sha256,
    };
    save_snapshot(
        stage.path().join("workspace.binding"),
        &serde_json::to_vec(&binding)?,
    )?;
    fs::rename(stage.path(), target)?;
    File::open(parent)?.sync_all()?;
    Ok(binding)
}

pub(super) fn verify(workspace: &Path, run: &Run) -> Result<Binding> {
    let binding = File::open(workspace.with_file_name("workspace.binding"))
        .context("The admitted workspace binding is missing")?;
    let binding: Binding = serde_json::from_reader(binding.take(8192))?;
    let metadata = open_workspace(workspace)?.metadata()?;
    ensure!(
        binding.device == metadata.dev()
            && binding.inode == metadata.ino()
            && binding.input_sha256 == run.request.input_sha256
            && binding.repository_revision == run.request.repository_revision
            && binding.archive_sha256.is_some() == binding.repository_revision.is_some(),
        "The admitted workspace binding changed"
    );
    if let Some(input) = &run.request.input {
        let mut snapshot = Vec::new();
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(workspace.with_file_name("input.snapshot"))?
            .take(input.len() as u64 + 1)
            .read_to_end(&mut snapshot)?;
        ensure!(&snapshot == input, "The admitted input snapshot changed");
    }
    if run.request.input_run.is_some() {
        read_artifact(
            &workspace.with_file_name("input.snapshot"),
            Some(&run.request.input_sha256),
        )
        .context("The previous result snapshot changed")?;
    }
    if let Some(path) = references(workspace, run) {
        open_workspace(&path)?;
        ensure!(
            fs::read_dir(&path)?.count() == run.request.reference_images.len(),
            "The reference image set changed"
        );
        for image in reference_files(run) {
            let (name, source) = image?;
            let snapshot = path.join(name);
            match source {
                ReferenceImage::Saved(checksum) => {
                    read_artifact(&snapshot, Some(checksum))
                        .context("A reference image changed")?;
                }
                ReferenceImage::Preview(data) => ensure!(
                    read_artifact(&snapshot, None)? == STANDARD.decode(data)?,
                    "A reference image changed"
                ),
            }
        }
    }
    Ok(binding)
}

pub(super) fn references(workspace: &Path, run: &Run) -> Option<PathBuf> {
    (!run.request.reference_images.is_empty()).then(|| workspace.with_file_name("references"))
}

pub(super) fn save_reference(runs: &Path, bytes: &[u8]) -> Result<String> {
    let extension = if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        "jpg"
    } else if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        "png"
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        "webp"
    } else {
        anyhow::bail!("Original references must be PNG, JPEG, or WebP images");
    };
    let checksum = format!("{:x}", Sha256::digest(bytes));
    let directory = runs.with_file_name("chat-images");
    fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(&directory)?;
    save_snapshot(directory.join(&checksum), bytes)?;
    Ok(format!("saved-image:{extension}:{checksum}"))
}

enum ReferenceImage<'a> {
    Saved(&'a str),
    Preview(&'a str),
}

fn reference_files(run: &Run) -> impl Iterator<Item = Result<(String, ReferenceImage<'_>)>> + '_ {
    run.request
        .reference_images
        .iter()
        .enumerate()
        .map(|(index, image)| {
            if let Some((extension, checksum)) = saved_image(image) {
                return Ok((
                    format!("image-{}.{extension}", index + 1),
                    ReferenceImage::Saved(checksum),
                ));
            }
            let (header, data) = image.split_once(',').context("Invalid reference image")?;
            let extension = match header {
                "data:image/jpeg;base64" => "jpg",
                "data:image/png;base64" => "png",
                _ => anyhow::bail!("Unsupported reference image format"),
            };
            Ok((
                format!("image-{}.{extension}", index + 1),
                ReferenceImage::Preview(data),
            ))
        })
}

fn repository_fingerprint(path: &Path) -> Result<String> {
    let identity = open_workspace(path)?.metadata()?;
    let git = fs::metadata(path.join(".git"))?;
    Ok(digest(&format!(
        "{}\n{}\n{}\n{}\n{}",
        path.display(),
        identity.dev(),
        identity.ino(),
        git.dev(),
        git.ino()
    )))
}

fn open_workspace(path: &Path) -> Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
        .context("Open the admitted workspace directory")
}

fn sync_directory(path: &Path) -> Result<()> {
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_dir() {
            sync_directory(&entry.path())?;
        } else if kind.is_file() {
            File::open(entry.path())?.sync_all()?;
        }
    }
    File::open(path)?.sync_all()?;
    Ok(())
}
