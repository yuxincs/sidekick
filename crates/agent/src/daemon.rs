//! A launcher owns daemon.lock across a whole start, stop or restart. The
//! long-lived process separately holds agent.lock until its workers have exited.
use crate::{
    cli::{self, Operation},
    control::{self, Request, Status},
    open_profile,
};
use anyhow::{Context, Result, bail, ensure};
use directories::ProjectDirs;
use fs2::FileExt;
use std::{
    fs::{File, OpenOptions},
    io::{Read, Seek},
    path::PathBuf,
    process::{Child, Command, Stdio},
    time::Duration,
};
use tokio::time::{Instant, sleep, timeout};

const RETRY: Duration = Duration::from_millis(30);
const TRANSITION: Duration = Duration::from_secs(10);

#[cfg(windows)]
#[expect(
    unsafe_code,
    reason = "Prevent the detached process from inheriting CLI handles"
)]
fn prepare_windows_daemon(command: &mut Command) -> Result<()> {
    use std::os::windows::{io::AsRawHandle, process::CommandExt};
    use windows_sys::Win32::{
        Foundation::{HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation},
        System::Threading::{CREATE_NEW_PROCESS_GROUP, DETACHED_PROCESS},
    };

    // Command redirects the child's standard streams, but Windows also copies
    // other inheritable handles. An extra copy of stdout or stderr keeps a
    // caller capturing CLI output waiting for EOF until the daemon exits.
    for handle in [
        std::io::stdin().as_raw_handle(),
        std::io::stdout().as_raw_handle(),
        std::io::stderr().as_raw_handle(),
    ] {
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            continue;
        }
        // SAFETY: These are the launcher's live standard handles. Only the
        // inheritance flag changes; ownership and I/O remain with the launcher.
        if unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) } == 0 {
            return Err(std::io::Error::last_os_error())
                .context("Could not detach Sidekick's standard handles");
        }
    }
    command.creation_flags(CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS);
    Ok(())
}

#[derive(Clone)]
pub struct Profile {
    pub dir: PathBuf,
    pub config_override: Option<PathBuf>,
}

impl Profile {
    pub fn new(custom: Option<PathBuf>) -> Result<Self> {
        let dir = match custom.as_ref() {
            Some(path) => path.clone(),
            None => ProjectDirs::from("dev", "HostAgent", "HostAgent")
                .context("No user config directory")?
                .config_dir()
                .to_owned(),
        };
        std::fs::create_dir_all(&dir).context("Could not create the Sidekick profile directory")?;
        let dir = dir.canonicalize()?;
        Ok(Self {
            config_override: custom.map(|_| dir.clone()),
            dir,
        })
    }

    fn try_lock(&self, name: &str) -> Result<Option<File>> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.dir.join(name))?;
        match file.try_lock_exclusive() {
            Ok(()) => Ok(Some(file)),
            Err(e) if e.raw_os_error() == fs2::lock_contended_error().raw_os_error() => Ok(None),
            Err(e) => Err(e).context("Could not lock the Sidekick profile"),
        }
    }

    pub fn agent_lock(&self) -> Result<Option<File>> {
        self.try_lock("agent.lock")
    }

    pub async fn wait_for_lock(&self, name: &str) -> Result<File> {
        timeout(TRANSITION, async {
            loop {
                if let Some(lock) = self.try_lock(name)? {
                    return Ok(lock);
                }
                sleep(RETRY).await;
            }
        })
        .await
        .context("Timed out waiting for the previous Sidekick process")?
    }

    // Retry only before submission. Never replay a configuration command.
    pub async fn request(&self, request: Request) -> Result<Status> {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let Some(_lock) = self.agent_lock()? {
                let local = open_profile(self, None)?;
                return local.execute(request, cli::pairing_event).await;
            }
            match control::connect(&self.dir).await {
                Ok(stream) => return control::remote(stream, request, cli::pairing_event).await,
                Err(error) if Instant::now() >= deadline => {
                    return Err(error).context("This profile is busy. Wait for any pending command, or restart the running copy with the updated Sidekick binary");
                }
                Err(_) => sleep(RETRY).await,
            }
        }
    }

    pub async fn manage(&self, operation: Operation) -> Result<Status> {
        let _guard = self.wait_for_lock("daemon.lock").await?;
        let status = self.request(Request::Status).await?;
        if status.running {
            ensure!(
                status.headless,
                "Sidekick is running in the tray. Quit it from the tray first"
            );
            if operation == Operation::Start {
                return Ok(status);
            }
            // Use the OS-authenticated control channel. A stale PID in the
            // address file is never sufficient authority to signal a process.
            ensure!(
                status.pid.is_some(),
                "Quit the older Sidekick process manually before using daemon commands"
            );
            self.request(Request::Stop).await?;
            let _stopped = self.wait_for_lock("agent.lock").await?;
            if operation == Operation::Stop {
                return open_profile(self, None)?
                    .execute(Request::Status, cli::pairing_event)
                    .await;
            }
        } else if operation == Operation::Stop {
            return Ok(status);
        }
        self.launch().await
    }

    async fn launch(&self) -> Result<Status> {
        let mut command = Command::new(std::env::current_exe()?);
        // An anonymous file captures early errors without keeping the launching
        // terminal, SSH channel or any redirected output pipes open.
        let mut errors = tempfile::tempfile_in(&self.dir)?;
        command
            .arg("--daemon-child")
            .current_dir(&self.dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(errors.try_clone()?);
        if let Some(path) = &self.config_override {
            command.arg("--config-dir").arg(path);
        }
        #[cfg(windows)]
        prepare_windows_daemon(&mut command)?;
        let mut child = command
            .spawn()
            .context("Could not start the Sidekick daemon")?;
        let result = timeout(TRANSITION, self.ready(&mut child, &mut errors)).await;
        if let Ok(Ok(status)) = result {
            return Ok(status);
        }
        // Only a child we just created can be terminated on a failed launch.
        if child.try_wait()?.is_none() {
            let _ = child.kill();
            let _ = child.wait();
        }
        result.context("Sidekick daemon did not become ready in time")?
    }

    async fn ready(&self, child: &mut Child, errors: &mut File) -> Result<Status> {
        loop {
            if let Some(exit) = child.try_wait()? {
                errors.rewind()?;
                let mut details = String::new();
                errors.take(4096).read_to_string(&mut details)?;
                bail!(
                    "Sidekick exited during startup ({exit}). {}",
                    details.trim()
                );
            }
            if let Ok(stream) = control::connect(&self.dir).await {
                let status = control::remote(stream, Request::Status, cli::pairing_event).await?;
                ensure!(
                    status.pid == Some(child.id()) && status.headless && status.running,
                    "Another process started Sidekick for this profile"
                );
                ensure!(
                    child.try_wait()?.is_none(),
                    "Sidekick exited during startup"
                );
                return Ok(status);
            }
            sleep(RETRY).await;
        }
    }
}
