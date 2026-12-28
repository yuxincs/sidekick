//! Local configuration shared by one-shot commands and the running agent.
//! The profile lock always has one writer. No TCP listener or remote actions.
#[cfg(unix)]
#[path = "control/unix.rs"]
mod platform;
#[cfg(windows)]
#[path = "control/windows.rs"]
mod platform;
#[cfg(windows)]
pub(crate) use platform::current_user_sid;

use crate::{
    cli::RunMode,
    daemon::Profile,
    startup::{NativeStartup, StartupControl, StartupMode, boot},
};
use anyhow::{Context, Result, bail, ensure};
use host_agent_core::{
    config::{CredentialStorage, Exposure, SettingsPatch},
    connection::{Connector, PairingEvent, PairingObserver, endpoint},
    protocol::{Identity, Metrics},
    service::Agent,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    task::JoinSet,
    time::timeout,
};
use uuid::Uuid;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Request {
    Status,
    Stop,
    Configure(SettingsPatch),
    Pair {
        url: String,
        code: String,
        #[serde(default)]
        credential_store: CredentialStorage,
    },
    Disconnect,
    Startup(Option<StartupMode>),
}

// Explicit allowlist. Only report the storage type, never the credential or its identifier.
#[derive(Serialize, Deserialize)]
pub struct Status {
    pub device: Identity,
    pub running: bool,
    pub headless: bool,
    pub pid: Option<u32>,
    pub paired: bool,
    pub credential_store: Option<String>,
    pub url: Option<String>,
    pub connection: String,
    pub exposure: Exposure,
    pub metrics: Metrics,
    pub sample_interval_seconds: u64,
    pub startup: Option<StartupMode>,
}

pub struct Control {
    pub agent: Arc<Agent>,
    pub connector: Arc<Connector>,
    pub profile: Profile,
    pub mode: Option<RunMode>,
    pub shutdown: tokio::sync::Notify,
}

impl Control {
    pub async fn execute(
        &self,
        request: Request,
        observer: impl PairingObserver,
    ) -> Result<Status> {
        let startup = || NativeStartup::new(self.profile.config_override.as_deref());
        match request {
            Request::Status => {}
            Request::Stop => {
                ensure!(
                    self.mode != Some(RunMode::Tray),
                    "This profile is running in the tray. Quit it from the tray first"
                );
                ensure!(
                    !self.connector.is_pairing(),
                    "Finish or cancel pairing before stopping Sidekick"
                );
            }
            Request::Configure(patch) => self.agent.configure(patch)?,
            Request::Pair {
                url,
                code,
                credential_store,
            } => {
                self.connector
                    .pair_interactive(url, code, credential_store, observer)
                    .await?;
            }
            Request::Disconnect => self.connector.disconnect().await?,
            Request::Startup(mode) => {
                // Older CLI clients can change login settings over IPC. Never
                // elevate or enable a second startup job on their behalf.
                let startup = startup()?;
                if let Some(mode) = mode {
                    if matches!(mode, StartupMode::Tray | StartupMode::Headless) {
                        boot::ensure_login_allowed(&self.profile.dir)?;
                    }
                    startup.set_mode(mode)?;
                }
                return Ok(self.status(Some(startup.mode()?)));
            }
        }
        // A restricted login environment must not block pairing or other settings.
        Ok(self.status(startup().and_then(|s| s.mode()).ok()))
    }

    fn status(&self, startup: Option<StartupMode>) -> Status {
        let snapshot = self.agent.subscribe().borrow().clone();
        let enrollment = self.agent.enrollment();
        Status {
            device: snapshot.device,
            running: self.mode.is_some(),
            headless: matches!(self.mode, Some(RunMode::Foreground | RunMode::Daemon)),
            pid: self.mode.map(|_| std::process::id()),
            paired: enrollment.is_some(),
            credential_store: enrollment
                .as_ref()
                .map(|e| crate::credentials::storage_name(e.credential_store).to_owned()),
            url: enrollment
                .map(|e| e.url)
                .filter(|url| endpoint(url, "", false).is_ok()),
            connection: if self.mode.is_some() {
                self.connector.subscribe().borrow().phase.clone()
            } else {
                "stopped".into()
            },
            exposure: snapshot.exposure,
            metrics: snapshot.metrics,
            sample_interval_seconds: self.agent.sample_interval_seconds(),
            startup,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Address {
    id: Uuid,
    pid: u32,
}

#[derive(Serialize, Deserialize)]
enum Reply {
    Approval(String),
    FileFallback {
        reason: String,
        timeout_seconds: u64,
    },
    Status(Box<Status>),
    Error(String),
}

const MAX_FRAME: usize = 16 * 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(5);

async fn read<T: DeserializeOwned>(stream: &mut (impl AsyncRead + Unpin)) -> Result<T> {
    let size = stream.read_u32().await? as usize;
    ensure!(size <= MAX_FRAME, "Oversized Sidekick control message");
    let mut data = vec![0; size];
    stream.read_exact(&mut data).await?;
    serde_json::from_slice(&data).context("Invalid Sidekick control message")
}

async fn write(stream: &mut (impl AsyncWrite + Unpin), message: &impl Serialize) -> Result<()> {
    let data = serde_json::to_vec(message)?;
    ensure!(
        data.len() <= MAX_FRAME,
        "Oversized Sidekick control message"
    );
    timeout(IO_TIMEOUT, async {
        stream.write_u32(data.len() as u32).await?;
        stream.write_all(&data).await?;
        stream.flush().await
    })
    .await??;
    Ok(())
}

pub struct Server {
    listener: platform::Listener,
    path: PathBuf,
}

impl Server {
    // Called only by the process holding the exclusive profile lock.
    pub fn bind(dir: &Path) -> Result<Self> {
        let address = Address {
            id: Uuid::new_v4(),
            pid: std::process::id(),
        };
        let listener = platform::Listener::bind(address.id)?;
        let path = dir.join("control.json");
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        serde_json::to_writer(&mut file, &address)?;
        file.persist(&path)?;
        Ok(Self { listener, path })
    }

    pub async fn serve(mut self, control: Arc<Control>) {
        let mut clients = JoinSet::new();
        loop {
            tokio::select! {
                Some(_) = clients.join_next(), if !clients.is_empty() => {},
                result = self.listener.accept(), if clients.len() < 16 => {
                    match result {
                        Ok(stream) => { clients.spawn(serve_one(control.clone(), stream)); }
                        Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
                    }
                }
            }
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

struct Relay<'a, T>(&'a mut T);

impl<T: AsyncRead + AsyncWrite + Unpin + Send> PairingObserver for Relay<'_, T> {
    async fn observe(&mut self, event: PairingEvent) -> bool {
        match event {
            PairingEvent::Approval(number) => {
                if write(self.0, &Reply::Approval(number)).await.is_ok() {
                    // EOF cancels unapproved pairing if the CLI disappears.
                    let _ = self.0.read_u8().await;
                }
                false
            }
            PairingEvent::FileFallback {
                reason,
                timeout_seconds,
            } => {
                let prompt = Reply::FileFallback {
                    reason,
                    timeout_seconds,
                };
                write(self.0, &prompt).await.is_ok() && read::<bool>(self.0).await.unwrap_or(false)
            }
        }
    }
}

async fn serve_one(
    control: Arc<Control>,
    mut stream: impl AsyncRead + AsyncWrite + Unpin + Send,
) -> Result<()> {
    let request = timeout(IO_TIMEOUT, read(&mut stream)).await??;
    let stopping = matches!(request, Request::Stop);
    let result = control.execute(request, Relay(&mut stream)).await;
    let stop = stopping && result.is_ok();
    let reply = match result {
        Ok(status) => Reply::Status(Box::new(status)),
        Err(error) => Reply::Error(error.to_string()),
    };
    write(&mut stream, &reply).await?;
    // Windows named pipes use overlapped I/O. Keep the server end open until
    // the client consumes the response and closes its end.
    #[cfg(windows)]
    let _ = timeout(IO_TIMEOUT, stream.read_u8()).await;
    if stop {
        control.shutdown.notify_one();
    }
    Ok(())
}

pub async fn connect(dir: &Path) -> Result<impl AsyncRead + AsyncWrite + Unpin + use<>> {
    let file = fs::File::open(dir.join("control.json"))?;
    let address: Address = serde_json::from_reader(std::io::Read::take(file, 256))?;
    Ok(timeout(
        Duration::from_secs(3),
        platform::connect(address.id, address.pid),
    )
    .await??)
}

pub async fn remote(
    mut stream: impl AsyncRead + AsyncWrite + Unpin,
    request: Request,
    mut observer: impl PairingObserver,
) -> Result<Status> {
    let pairing = matches!(request, Request::Pair { .. });
    let can_offer_file = matches!(
        request,
        Request::Pair {
            credential_store: CredentialStorage::Platform,
            ..
        }
    );
    write(&mut stream, &request).await?;
    let mut prompted = false;
    let mut compared = false;
    let mut reply: Reply = timeout(
        Duration::from_secs(if pairing { 40 } else { 10 }),
        read(&mut stream),
    )
    .await
    .context("Timed out waiting for Sidekick")??;
    loop {
        match reply {
            Reply::Status(status) => return Ok(*status),
            Reply::Error(message) => bail!("{message}"),
            Reply::Approval(number) => {
                ensure!(
                    pairing
                        && !compared
                        && number.len() == 6
                        && number.bytes().all(|c| c.is_ascii_digit()),
                    "Invalid pairing confirmation"
                );
                compared = true;
                reply = tokio::select! {
                    biased;
                    _ = observer.observe(PairingEvent::Approval(number)) => bail!("Pairing cancelled"),
                    result = timeout(Duration::from_secs(360), read(&mut stream)) => result.context("Timed out waiting for approval")??,
                };
            }
            Reply::FileFallback {
                reason,
                timeout_seconds,
            } => {
                ensure!(
                    can_offer_file && !prompted && (1..=120).contains(&timeout_seconds),
                    "Invalid credential storage prompt"
                );
                prompted = true;
                let consent = timeout(
                    Duration::from_secs(timeout_seconds),
                    observer.observe(PairingEvent::FileFallback {
                        reason,
                        timeout_seconds,
                    }),
                )
                .await
                .context("File storage confirmation timed out")?;
                write(&mut stream, &consent).await?;
                reply = timeout(Duration::from_secs(40), read(&mut stream))
                    .await
                    .context("Timed out waiting for Sidekick")??;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::duplex;

    #[tokio::test]
    async fn invalid_or_oversized_commands_are_rejected_before_dispatch() {
        let (mut client, mut server) = duplex(256);
        for invalid in [
            serde_json::json!({"Configure": {"device_id": "another computer"}}),
            serde_json::json!({"Configure": {"cpu": true, "enrollment": null}}),
            serde_json::json!({"Pair": {"url": "https://ha", "code": "x", "token": "x"}}),
            serde_json::json!({"Action": "shutdown"}),
        ] {
            write(&mut client, &invalid).await.unwrap();
            assert!(read::<Request>(&mut server).await.is_err());
        }
        client.write_u32(u32::MAX).await.unwrap();
        drop(client);
        let error = read::<Request>(&mut server).await.err().unwrap();
        assert!(error.to_string().contains("Oversized"));
    }

    #[tokio::test]
    async fn only_the_pairing_client_can_confirm_a_file_fallback_once() {
        let pair = |credential_store| Request::Pair {
            url: "https://ha".into(),
            code: String::new(),
            credential_store,
        };
        for request in [
            Request::Status,
            pair(CredentialStorage::File),
            pair(CredentialStorage::Platform),
        ] {
            let (client, mut server) = duplex(512);
            let eligible = matches!(
                request,
                Request::Pair {
                    credential_store: CredentialStorage::Platform,
                    ..
                }
            );
            let mut count = 0;
            let exchange = async {
                let _ = read::<Request>(&mut server).await.unwrap();
                let prompt = || PairingEvent::FileFallback {
                    reason: "Keychain locked".into(),
                    timeout_seconds: 120,
                };
                let mut relay = Relay(&mut server);
                assert_eq!(relay.observe(prompt()).await, eligible);
                if eligible {
                    assert!(!relay.observe(prompt()).await);
                }
            };
            let command = remote(client, request, |event| {
                assert!(matches!(event, PairingEvent::FileFallback { .. }));
                count += 1;
                std::future::ready(true)
            });
            let (result, ()) = tokio::join!(command, exchange);
            assert!(result.is_err());
            assert_eq!(count, usize::from(eligible));
        }
    }

    #[tokio::test]
    async fn only_a_valid_pairing_reply_can_prompt_for_approval() {
        for (request, number) in [
            (Request::Status, "123456"),
            (
                Request::Pair {
                    url: "https://ha".into(),
                    code: String::new(),
                    credential_store: CredentialStorage::Platform,
                },
                "12345a",
            ),
        ] {
            let (client, mut server) = duplex(256);
            write(&mut server, &Reply::Approval(number.into()))
                .await
                .unwrap();
            let result = remote(client, request, async |_| panic!("unexpected comparison")).await;
            assert!(result.is_err());
        }
    }
}
