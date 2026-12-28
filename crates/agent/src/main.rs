#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

mod audio;
mod cli;
mod control;
mod credentials;
mod daemon;
mod metrics;
mod power;
mod settings;
mod startup;
mod tray;

use anyhow::{Context, Result, bail};
use clap::Parser;
use cli::{Action, Cli, RunMode};
use control::Control;
use daemon::Profile;
use host_agent_core::{config::Config, protocol::Identity, service::Agent};
#[cfg(unix)]
use startup::StartupMode;
use startup::boot;
use std::{io::IsTerminal, sync::Arc, time::Duration};

fn main() {
    #[cfg(target_os = "windows")]
    if !std::env::args_os().any(|arg| arg == "--autostart" || arg == "--daemon-child") {
        // A desktop launch has no console. A terminal launch can reuse its parent console.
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
    let terminal = std::io::stdin().is_terminal()
        || std::io::stdout().is_terminal()
        || std::io::stderr().is_terminal()
        || std::env::var_os("SSH_CONNECTION").is_some();
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    let gui = std::env::args_os().len() == 1 && !terminal;
    if let Err(error) = run(Cli::parse(), terminal) {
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

fn run(mut args: Cli, terminal: bool) -> Result<()> {
    // Validate input and prompt for any pairing code before locking the profile.
    let action = args.action(terminal)?;
    #[cfg(unix)]
    if matches!(action, Action::Startup(Some(StartupMode::Boot))) {
        boot::check_account()?;
    }
    #[cfg(unix)]
    if matches!(action, Action::Run(RunMode::Daemon)) {
        rustix::process::setsid().context("Could not detach Sidekick from the terminal")?;
    }
    let profile = Profile::new(args.config_dir)?;
    let runtime = || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
    };
    let mut status = match action {
        Action::Run(mode) => return run_agent(&profile, mode, args.autostart),
        Action::Manage(operation) => runtime()?.block_on(profile.manage(operation))?,
        Action::Request(request) => runtime()?.block_on(profile.request(request))?,
        Action::Startup(mode) => {
            // Only the invoking CLI may request administrator approval. A tray or
            // daemon serving local control requests never changes system services.
            let mut status = runtime()?.block_on(profile.request(control::Request::Status))?;
            #[cfg(target_os = "macos")]
            if mode == Some(StartupMode::Boot)
                && status.credential_store.as_deref() == Some("keychain")
            {
                eprintln!(
                    "Sidekick: The login Keychain may be locked before login. For unattended connections, re-pair with --credential-store file. Storage has not been changed."
                );
            }
            status.startup = Some(boot::configure(&profile, mode)?);
            return cli::print_status(&status, args.json);
        }
    };
    // A boot job passes the full profile path even for the default profile.
    // Check both registrations from the caller's environment, which may
    // differ from the environment of the process serving the request.
    if let Ok(mode) = boot::configure(&profile, None) {
        status.startup = Some(mode);
    }
    cli::print_status(&status, args.json)
}

fn run_agent(profile: &Profile, mode: RunMode, autostart: bool) -> Result<()> {
    let runtime = tokio::runtime::Runtime::new()?;
    // Hold the profile until the control socket and all workers shut down.
    let _lock = if mode == RunMode::Daemon {
        runtime.block_on(profile.wait_for_lock("agent.lock"))?
    } else {
        match profile.agent_lock()? {
            Some(lock) => lock,
            None if mode == RunMode::Tray || autostart => return Ok(()),
            None => bail!("Sidekick is already running for this profile. Use sidekick status"),
        }
    };
    let control = Arc::new(open_profile(profile, Some(mode))?);
    let server = {
        let _guard = runtime.enter();
        control::Server::bind(&profile.dir).context("Could not start local CLI control")?
    };
    let control_task = runtime.spawn(server.serve(control.clone()));
    let audio_watcher = runtime.spawn(control.agent.clone().watch_audio());
    let sampler = runtime.spawn(control.agent.clone().watch_metrics());
    let connection_task = runtime.spawn(control.connector.clone().run());
    if mode != RunMode::Daemon {
        eprintln!("Sidekick started. Use sidekick status to check the connection.");
    }
    let result = if mode == RunMode::Tray {
        settings::run(
            control.agent.clone(),
            control.connector.clone(),
            runtime.handle().clone(),
            profile.clone(),
        )
    } else {
        runtime.block_on(async {
            // A detached Windows process has no console to receive Ctrl+C.
            tokio::select! {
                _ = control.shutdown.notified() => Ok(()),
                result = wait_for_shutdown(), if cfg!(unix) || (mode == RunMode::Foreground && !autostart) => result,
            }
        })
    };
    control_task.abort();
    connection_task.abort();
    sampler.abort();
    audio_watcher.abort();
    runtime.shutdown_timeout(Duration::from_secs(2));
    result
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

fn open_profile(profile: &Profile, mode: Option<RunMode>) -> Result<Control> {
    let dir = &profile.dir;
    let path = dir.join("config.json");
    let config = Config::load_or_create(&path)?;
    let identity = Identity {
        id: config.device_id.to_string(),
        name: sysinfo::System::host_name().unwrap_or_else(|_| "Host".into()),
        os: std::env::consts::OS.into(),
        version: env!("CARGO_PKG_VERSION").into(),
    };
    let agent = Agent::new(
        config,
        path,
        identity,
        Box::new(metrics::HostMetrics::new().context("Could not initialize host metrics")?),
        Arc::new(power::HostPower),
        Arc::new(audio::HostAudio),
    );
    let connector =
        host_agent_core::connection::Connector::new(agent.clone(), credentials::stores(dir), false);
    Ok(Control {
        agent,
        connector,
        profile: profile.clone(),
        mode,
        shutdown: tokio::sync::Notify::new(),
    })
}
