#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

mod audio;
mod cli;
mod control;
mod credentials;
mod metrics;
mod power;
mod settings;
mod startup;
mod tray;

use anyhow::{Context, Result, bail};
use clap::Parser;
use cli::Cli;
use control::Control;
use directories::ProjectDirs;
use fs2::FileExt;
use host_agent_core::{config::Config, protocol::Identity, service::Agent};
use std::{
    fs::{File, OpenOptions},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

fn main() {
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    let gui = std::env::args_os().len() == 1;
    #[cfg(target_os = "windows")]
    if !gui && !std::env::args_os().any(|arg| arg == "--autostart") {
        // A GUI executable stays console-free, while explicit CLI use can attach to its parent.
        #[expect(
            unsafe_code,
            reason = "Attach the Windows GUI executable to its parent console"
        )]
        // SAFETY: ATTACH_PARENT_PROCESS is the documented sentinel process ID;
        // AttachConsole takes no borrowed pointers and may safely fail if no parent console exists.
        unsafe {
            windows_sys::Win32::System::Console::AttachConsole(
                windows_sys::Win32::System::Console::ATTACH_PARENT_PROCESS,
            );
        }
    }
    if let Err(error) = run(Cli::parse()) {
        eprintln!("Sidekick: {error:#}");
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        if gui {
            show_error(&format!("Sidekick could not start:\n{error:#}"));
        }
        std::process::exit(1);
    }
}

#[cfg(target_os = "windows")]
#[expect(unsafe_code, reason = "Windows native error-dialog FFI")]
fn show_error(message: &str) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};
    let text: Vec<u16> = message.encode_utf16().chain(Some(0)).collect();
    let title: Vec<u16> = "Sidekick".encode_utf16().chain(Some(0)).collect();
    // SAFETY: Both UTF-16 strings are null-terminated and remain alive until the
    // synchronous dialog returns. A null owner window and these flags are valid.
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            text.as_ptr(),
            title.as_ptr(),
            MB_OK | MB_ICONERROR,
        );
    }
}

#[cfg(target_os = "macos")]
fn show_error(message: &str) {
    use objc2::MainThreadMarker;
    use objc2_app_kit::{NSAlert, NSApplication, NSApplicationActivationPolicy};
    use objc2_foundation::NSString;
    let mtm = MainThreadMarker::new().expect("Application starts on the main thread");
    NSApplication::sharedApplication(mtm)
        .setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    let alert = NSAlert::new(mtm);
    alert.setMessageText(&NSString::from_str("Sidekick"));
    alert.setInformativeText(&NSString::from_str(message));
    alert.runModal();
}

fn run(args: Cli) -> Result<()> {
    if args.command.is_some() && (args.headless || args.autostart) {
        bail!("Use --headless separately to run Sidekick after configuring it");
    }
    if args.command.is_none() && args.json {
        bail!("Use sidekick status --json to print the current settings");
    }
    // Validate all input and prompt for a code before taking the profile lock.
    let request = args.command.map(cli::Command::request).transpose()?;
    let dir = match &args.config_dir {
        Some(path) => path.clone(),
        None => ProjectDirs::from("dev", "HostAgent", "HostAgent")
            .context("No user config directory")?
            .config_dir()
            .to_owned(),
    };
    std::fs::create_dir_all(&dir).context("Could not create the Sidekick profile directory")?;
    let config_override = args.config_dir.map(|_| dir.canonicalize()).transpose()?;
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join("agent.lock"))?;

    if let Some(request) = request {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let status = runtime.block_on(async {
            // A starting agent may still be publishing its address. Another
            // one-shot command may also briefly own the lock. Retry only before
            // submission so a pairing or settings change is never replayed.
            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            loop {
                if try_lock(&lock)? {
                    let local = open_profile(&dir, config_override, false, false)?;
                    return local.execute(request, async |number| {
                        cli::approval(&number);
                        let _ = tokio::signal::ctrl_c().await;
                    }).await;
                }
                match control::connect(&dir).await {
                    Ok(stream) => return control::remote(stream, request, cli::approval).await,
                    Err(error) if tokio::time::Instant::now() >= deadline => {
                        return Err(error).context("This profile is busy. Wait for any pending command, or restart the running copy with the updated Sidekick binary");
                    }
                    Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
                }
            }
        })?;
        return cli::print_status(&status, args.json);
    }

    if !try_lock(&lock)? {
        if args.headless && !args.autostart {
            bail!("Sidekick is already running for this profile. Use sidekick status");
        }
        return Ok(());
    }

    let profile = Arc::new(open_profile(&dir, config_override, true, args.headless)?);
    let runtime = tokio::runtime::Runtime::new()?;
    let server = {
        let _guard = runtime.enter();
        control::Server::bind(&dir).context("Could not start local CLI control")?
    };
    let control_task = runtime.spawn(server.serve(profile.clone()));
    let audio_watcher = runtime.spawn(profile.agent.clone().watch_audio());
    let sampler = runtime.spawn(profile.agent.clone().watch_metrics());
    let connection_task = runtime.spawn(profile.connector.clone().run());
    eprintln!("Sidekick started. Use sidekick status to check the connection.");
    let result = if args.headless {
        runtime.block_on(wait_for_shutdown())
    } else {
        settings::run(
            profile.agent.clone(),
            profile.connector.clone(),
            runtime.handle().clone(),
            profile.config_override.clone(),
        )
    };
    control_task.abort();
    connection_task.abort();
    sampler.abort();
    audio_watcher.abort();
    runtime.shutdown_timeout(Duration::from_secs(2));
    result
}

fn try_lock(lock: &File) -> Result<bool> {
    match lock.try_lock_exclusive() {
        Ok(()) => Ok(true),
        Err(error) if error.raw_os_error() == fs2::lock_contended_error().raw_os_error() => {
            Ok(false)
        }
        Err(error) => Err(error).context("Could not lock agent config"),
    }
}

async fn wait_for_shutdown() -> Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut terminate = signal(SignalKind::terminate())?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result?,
            _ = terminate.recv() => {}
        }
    }
    #[cfg(windows)]
    tokio::signal::ctrl_c().await?;
    Ok(())
}

fn open_profile(
    dir: &Path,
    config_override: Option<PathBuf>,
    running: bool,
    headless: bool,
) -> Result<Control> {
    let path = dir.join("config.json");
    let config = Config::load_or_create(&path)?;
    let identity = Identity {
        id: config.device_id.to_string(),
        name: sysinfo::System::host_name().unwrap_or_else(|| "Host".into()),
        os: std::env::consts::OS.into(),
        version: env!("CARGO_PKG_VERSION").into(),
    };
    let agent = Agent::new(
        config,
        path,
        identity,
        Box::new(metrics::HostMetrics::new()),
        Arc::new(power::HostPower),
        Arc::new(audio::HostAudio),
    );
    let connector = host_agent_core::connection::Connector::new(
        agent.clone(),
        credentials::store(dir.to_owned()),
        false,
    );
    Ok(Control {
        agent,
        connector,
        config_override,
        running,
        headless,
    })
}
