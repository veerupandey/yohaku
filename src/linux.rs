use anyhow::{anyhow, bail, ensure, Context, Result};
use kageha_sandbox::ProcessSandbox;
use std::{
    ffi::CStr,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    mem::MaybeUninit,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{fs::OpenOptionsExt, process::CommandExt},
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};
use uuid::Uuid;

const CGROUP2_SUPER_MAGIC: libc::c_long = 0x6367_7270;
const WAIT_INTERVAL: Duration = Duration::from_millis(25);
const FIXTURE_DEADLINE: Duration = Duration::from_secs(8);

pub(super) struct Delegation {
    path: PathBuf,
    fd: File,
}

impl Delegation {
    pub(super) fn for_worker(root: Option<&Path>, state: &Path) -> Result<Self> {
        let membership = fs::read_to_string("/proc/self/cgroup")?;
        let current = membership
            .lines()
            .find_map(|line| line.strip_prefix("0::/"))
            .filter(|relative| !relative.is_empty())
            .map(|relative| Path::new("/sys/fs/cgroup").join(relative))
            .context("Start the worker inside a delegated cgroup v2 service")?
            .canonicalize()?;
        let delegation = Self::open(root.unwrap_or(&current))?;
        ensure!(
            current.starts_with(&delegation.path),
            "The worker must run inside its delegated cgroup"
        );
        let binding = state.join("delegation");
        match fs::read(&binding) {
            Ok(previous) => ensure!(
                previous == delegation.path.as_os_str().as_encoded_bytes(),
                "The worker state is bound to a different delegated cgroup"
            ),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let mut file = tempfile::NamedTempFile::new_in(state)?;
                file.write_all(delegation.path.as_os_str().as_encoded_bytes())?;
                file.as_file().sync_all()?;
                file.persist_noclobber(binding)?;
                File::open(state)?.sync_all()?;
            }
            Err(error) => return Err(error.into()),
        }
        Ok(delegation)
    }

    pub(super) fn open(path: &Path) -> Result<Self> {
        let path = path
            .canonicalize()
            .with_context(|| format!("Find delegated cgroup {}", path.display()))?;
        let fd = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&path)
            .with_context(|| format!("Open delegated cgroup {}", path.display()))?;
        let mut stat = MaybeUninit::<libc::statfs>::uninit();
        if unsafe { libc::fstatfs(fd.as_raw_fd(), stat.as_mut_ptr()) } == -1 {
            return Err(io::Error::last_os_error()).context("Inspect delegated cgroup filesystem");
        }
        ensure!(
            unsafe { stat.assume_init() }.f_type == CGROUP2_SUPER_MAGIC,
            "{} is not on a cgroup v2 filesystem",
            path.display()
        );
        Ok(Self { path, fd })
    }

    fn create_scope(&self) -> Result<Scope<'_>> {
        self.scope(Uuid::new_v4(), true, true)?
            .context("The new scope is missing")
    }

    pub(super) fn run_scope(&self, id: &str, create: bool) -> Result<Option<Scope<'_>>> {
        self.scope(Uuid::parse_str(id)?, create, false)
    }

    fn scope(&self, id: Uuid, create: bool, ephemeral: bool) -> Result<Option<Scope<'_>>> {
        let name = std::ffi::CString::new(format!("yohaku-{id}"))?;
        let mut created = false;
        if create {
            created = unsafe { libc::mkdirat(self.fd.as_raw_fd(), name.as_ptr(), 0o700) } == 0;
            if !created {
                let error = io::Error::last_os_error();
                if ephemeral || error.kind() != io::ErrorKind::AlreadyExists {
                    return Err(error).with_context(|| {
                        format!("Create a run scope under {}", self.path.display())
                    });
                }
            }
        }
        let fd = match open_at(&self.fd, &name, libc::O_RDONLY | libc::O_DIRECTORY) {
            Ok(fd) => fd,
            Err(error) if !create && error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                if created {
                    unsafe {
                        libc::unlinkat(self.fd.as_raw_fd(), name.as_ptr(), libc::AT_REMOVEDIR)
                    };
                }
                return Err(error).context("Open the newly created run scope");
            }
        };
        let scope = Scope {
            root: self,
            name,
            fd,
            ephemeral,
        };
        if created {
            ensure!(
                !scope.populated()?,
                "New run scope unexpectedly contains processes"
            );
        }
        Ok(Some(scope))
    }
}

pub(super) struct Scope<'a> {
    root: &'a Delegation,
    name: std::ffi::CString,
    fd: File,
    ephemeral: bool,
}

impl Scope<'_> {
    pub(super) fn prepare(&self, command: &mut Command) -> Result<()> {
        let membership = open_at(&self.fd, c"cgroup.procs", libc::O_WRONLY)
            .context("Open run scope membership for placement before exec")?;
        // In the child between fork and exec, use only async-signal-safe calls.
        // Writing zero to cgroup.procs enrolls the calling process itself.
        unsafe {
            command.pre_exec(move || {
                let result = libc::write(membership.as_raw_fd(), b"0".as_ptr().cast(), 1);
                if result == 1 {
                    Ok(())
                } else if result < 0 {
                    Err(io::Error::last_os_error())
                } else {
                    Err(io::Error::from_raw_os_error(libc::EIO))
                }
            });
        }
        Ok(())
    }

    pub(super) fn populated(&self) -> Result<bool> {
        let mut events = String::new();
        open_at(&self.fd, c"cgroup.events", libc::O_RDONLY)?
            .take(4096)
            .read_to_string(&mut events)
            .context("Read protected process scope state")?;
        match events
            .lines()
            .find_map(|line| line.strip_prefix("populated "))
        {
            Some("0") => Ok(false),
            Some("1") => Ok(true),
            _ => bail!("Process scope did not report valid population state"),
        }
    }

    pub(super) fn stop(&self) -> Result<()> {
        open_at(&self.fd, c"cgroup.kill", libc::O_WRONLY)?
            .write_all(b"1")
            .context("Terminate the run's entire cgroup")?;
        self.wait_empty(FIXTURE_DEADLINE)
    }

    fn wait_empty(&self, timeout: Duration) -> Result<()> {
        let deadline = Instant::now() + timeout;
        while self.populated()? {
            if Instant::now() >= deadline {
                bail!("The process scope is still populated");
            }
            thread::sleep(WAIT_INTERVAL);
        }
        Ok(())
    }

    pub(super) fn remove(&self) -> io::Result<()> {
        if unsafe {
            libc::unlinkat(
                self.root.fd.as_raw_fd(),
                self.name.as_ptr(),
                libc::AT_REMOVEDIR,
            )
        } == -1
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

impl Drop for Scope<'_> {
    fn drop(&mut self) {
        // Kernel cgroups cannot be removed while populated. Remove only our child.
        if self.ephemeral {
            let _ = self.remove();
        }
    }
}

fn open_at(directory: &File, name: &CStr, flags: libc::c_int) -> io::Result<File> {
    let fd = unsafe {
        libc::openat(
            directory.as_raw_fd(),
            name.as_ptr(),
            flags | libc::O_CLOEXEC | libc::O_NOFOLLOW,
        )
    };
    if fd < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(unsafe { File::from_raw_fd(fd) })
    }
}

pub(super) fn sandbox_command(
    workspace: &Path,
    script: &str,
    read_roots: &[PathBuf],
    network: bool,
    browser_socket: Option<&Path>,
) -> Result<Command> {
    let sandbox = ProcessSandbox {
        write_roots: vec![workspace.into()],
        read_roots: read_roots.to_vec(),
        network,
        ..ProcessSandbox::default()
    };
    let shell = sandbox.command("/bin/bash", &["-c".into(), script.into()])?;
    let mut command = if network || browser_socket.is_some() {
        let arguments: Vec<_> = shell.get_args().collect();
        let boundary = arguments
            .iter()
            .position(|argument| *argument == "--")
            .context("The sandbox did not provide a command boundary")?;
        let mut scoped = if network {
            let mut rootlesskit = Command::new("/usr/bin/rootlesskit");
            rootlesskit.args([
                "--net=slirp4netns",
                "--disable-host-loopback",
                "--copy-up=/etc",
                "--",
            ]);
            rootlesskit.arg(shell.get_program());
            rootlesskit
        } else {
            Command::new(shell.get_program())
        };
        scoped.args(&arguments[..boundary]);
        if network {
            // Resolve this inside RootlessKit, after it replaces the host's stub DNS.
            scoped.args(["--ro-bind", "/etc/resolv.conf", "/etc/resolv.conf"]);
        }
        if let Some(socket) = browser_socket {
            scoped
                .arg("--ro-bind")
                .arg(socket)
                .arg(crate::browser::SANDBOX_SOCKET);
        }
        scoped.args(&arguments[boundary..]);
        scoped
    } else {
        shell
    };
    command
        .current_dir(workspace)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", workspace)
        .stdin(Stdio::null());
    Ok(command)
}

pub(super) fn preflight(cgroup_root: &Path) -> Result<()> {
    let delegation = Delegation::open(cgroup_root)?;
    qualify(&delegation, false)?;
    println!("Preflight passed. Sandbox write verified and process scope empty.");
    Ok(())
}

pub(super) fn qualify(delegation: &Delegation, network: bool) -> Result<()> {
    let scope = delegation.create_scope()?;
    let workspace = tempfile::tempdir()?;
    let mut command = sandbox_command(
        workspace.path(),
        "printf ready > preflight.result",
        &[],
        network,
        None,
    )?;
    scope.prepare(&mut command)?;
    let mut child = ChildGuard(
        command
            .spawn()
            .context("Start a sandboxed Linux preflight command")?,
    );
    let started = Instant::now();
    let result = (|| {
        let status = loop {
            if let Some(status) = child.0.try_wait()? {
                break status;
            }
            ensure!(
                started.elapsed() < FIXTURE_DEADLINE,
                "Sandboxed preflight exceeded its deadline"
            );
            thread::sleep(WAIT_INTERVAL);
        };
        ensure!(status.success(), "Sandboxed preflight failed with {status}");
        scope.wait_empty(FIXTURE_DEADLINE)?;
        ensure!(
            fs::read(workspace.path().join("preflight.result"))? == b"ready",
            "Sandboxed preflight did not produce the expected workspace artifact"
        );
        Ok(())
    })();
    if let Err(error) = result {
        scope
            .stop()
            .with_context(|| format!("Cleanup after failed preflight: {error:#}"))?;
        return Err(error);
    }
    scope
        .stop()
        .context("Verify cgroup.kill for the delegated worker")?;
    Ok(())
}

pub(super) fn verify_stop(cgroup_root: &Path) -> Result<()> {
    let delegation = Delegation::open(cgroup_root)?;
    let scope = delegation.create_scope()?;
    let workspace = tempfile::tempdir()?;
    let mut control = ChildGuard(Command::new("/bin/sleep").arg("30").spawn()?);
    let mut command = sandbox_command(
        workspace.path(),
        r#"setsid /bin/bash -c 'trap "" TERM; printf detached > child.ready; exec /bin/sleep 30' &
wait"#,
        &[],
        false,
        None,
    )?;
    scope.prepare(&mut command)?;
    let mut child = ChildGuard(command.spawn().context("Start sandboxed Stop fixture")?);
    let started = Instant::now();
    let result = (|| loop {
        if fs::read(workspace.path().join("child.ready"))
            .as_deref()
            .is_ok_and(|data| data == b"detached")
        {
            ensure!(
                scope.populated()?,
                "Detached fixture child did not remain in the run scope"
            );
            break Ok(());
        }
        if child.0.try_wait()?.is_some() || started.elapsed() >= FIXTURE_DEADLINE {
            break Err(anyhow!("Detached fixture child never became ready"));
        }
        thread::sleep(WAIT_INTERVAL);
    })();
    scope.stop()?;
    child.0.wait()?;
    result?;
    ensure!(
        control.0.try_wait()?.is_none(),
        "Stopping the run affected an unrelated process"
    );
    println!("Stop verified. The run cgroup is empty and the unrelated process survived.");
    Ok(())
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
