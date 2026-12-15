use crate::{
    control::{Request, Status},
    startup::StartupMode,
};
use anyhow::{Context, Result, ensure};
use clap::{Args, Parser, Subcommand, ValueEnum};
use host_agent_core::{
    config::{CredentialStorage, SettingsPatch},
    connection::{endpoint, pairing_code},
};
use std::{
    io::{self, BufRead, IsTerminal, Read},
    path::PathBuf,
};

#[derive(Parser)]
#[command(
    name = "sidekick",
    version,
    about = "Connect this computer to Home Assistant",
    after_help = "With no command, Sidekick starts in the tray. Commands also work while Sidekick is running."
)]
pub struct Cli {
    /// Run without a tray or settings window
    #[arg(long)]
    pub headless: bool,
    #[arg(long, hide = true)]
    pub autostart: bool,
    /// Use an isolated profile in this directory
    #[arg(long, global = true, value_name = "PATH")]
    pub config_dir: Option<PathBuf>,
    /// Print the resulting status as JSON
    #[arg(long, global = true)]
    pub json: bool,
    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Subcommand)]
pub enum Command {
    /// Show connection, permissions, readings and login settings
    Status,
    /// Read or update sensor and control permissions
    Config {
        #[command(subcommand)]
        command: Option<ConfigCommand>,
    },
    /// Pair or re-pair with Home Assistant and wait for approval
    Pair {
        /// Home Assistant HTTPS base URL
        url: String,
        /// Read the one-time code from a pipe instead of prompting
        #[arg(long)]
        code_stdin: bool,
        /// Where to save this pairing. The selection is remembered across restarts
        #[arg(long, value_enum)]
        credential_store: Option<Storage>,
    },
    /// Remove the local pairing and stored device credential
    #[command(visible_alias = "unpair")]
    Disconnect,
    /// Show or change how Sidekick starts at user login
    Startup {
        #[arg(value_enum, default_value = "status")]
        mode: Login,
    },
}

#[derive(Clone, Copy, ValueEnum)]
pub enum Storage {
    /// macOS default. Requires an unlocked Keychain
    #[cfg(target_os = "macos")]
    Keychain,
    /// Windows default
    #[cfg(windows)]
    CredentialManager,
    /// Private unencrypted file (mode 0600). Linux default, opt-in on macOS
    #[cfg(unix)]
    File,
}

#[derive(Subcommand)]
pub enum ConfigCommand {
    /// Display the current settings
    Show,
    /// Change only the specified settings, together in a single save
    Set(Changes),
}

#[derive(Clone, Copy, ValueEnum)]
pub enum Login {
    Status,
    #[value(alias = "on")]
    Tray,
    Headless,
    Off,
}

#[derive(Args)]
#[group(required = true, multiple = true)]
pub struct Changes {
    /// Expose CPU usage
    #[arg(long, value_parser = toggle, value_name = "on|off")]
    cpu: Option<bool>,
    /// Expose RAM usage
    #[arg(long, visible_alias = "ram", value_parser = toggle, value_name = "on|off")]
    memory: Option<bool>,
    /// Expose CPU temperature when available
    #[arg(long, value_parser = toggle, value_name = "on|off")]
    cpu_temperature: Option<bool>,
    /// Expose GPU temperature when available
    #[arg(long, value_parser = toggle, value_name = "on|off")]
    gpu_temperature: Option<bool>,
    /// Share speaker mute state and allow remote mute/unmute
    #[arg(long, value_parser = toggle, value_name = "on|off")]
    audio: Option<bool>,
    /// Allow Home Assistant to shut down this computer
    #[arg(long, value_parser = toggle, value_name = "on|off")]
    shutdown: Option<bool>,
    /// Seconds between samples (1–3600, default 5)
    #[arg(long, visible_alias = "sample-interval", value_name = "SECONDS", value_parser = clap::value_parser!(u64).range(1..=3600))]
    interval: Option<u64>,
}

fn toggle(value: &str) -> Result<bool, String> {
    match value {
        "on" | "true" => Ok(true),
        "off" | "false" => Ok(false),
        _ => Err("use on or off".into()),
    }
}

fn read_code(code_stdin: bool) -> Result<String> {
    let stdin = io::stdin();
    let input = if stdin.is_terminal() {
        ensure!(
            !code_stdin,
            "Pipe the pairing code to --code-stdin or omit the flag for a hidden prompt"
        );
        rpassword::prompt_password("Home Assistant pairing code: ")
            .context("Could not read pairing code")?
    } else {
        let mut line = String::new();
        stdin.lock().take(65).read_line(&mut line)?;
        ensure!(line.len() <= 64, "Pairing code is too long");
        line
    };
    pairing_code(&input)
}

impl Command {
    pub fn request(self) -> Result<Request> {
        Ok(match self {
            Self::Config {
                command: Some(ConfigCommand::Set(c)),
            } => Request::Configure(SettingsPatch {
                cpu: c.cpu,
                memory: c.memory,
                cpu_temperature: c.cpu_temperature,
                gpu_temperature: c.gpu_temperature,
                audio: c.audio,
                shutdown: c.shutdown,
                sample_interval_seconds: c.interval,
            }),
            Self::Config { .. } | Self::Status => Request::Status,
            Self::Pair {
                url,
                code_stdin,
                credential_store,
            } => {
                let url = url.trim().to_owned();
                endpoint(&url, "/api/sidekick/pair", false)?;
                let credential_store = match credential_store {
                    #[cfg(unix)]
                    Some(Storage::File) => CredentialStorage::File,
                    _ => CredentialStorage::Platform,
                };
                Request::Pair {
                    url,
                    code: read_code(code_stdin)?,
                    credential_store,
                }
            }
            Self::Disconnect => Request::Disconnect,
            Self::Startup { mode } => Request::Startup(match mode {
                Login::Status => None,
                Login::Tray => Some(StartupMode::Tray),
                Login::Headless => Some(StartupMode::Headless),
                Login::Off => Some(StartupMode::Off),
            }),
        })
    }
}

pub fn approval(number: &str) {
    eprintln!("Compare {number} with Home Assistant. Approve only if the numbers match.");
}

fn login_mode(mode: Option<StartupMode>) -> &'static str {
    match mode {
        Some(StartupMode::Off) => "off",
        Some(StartupMode::Tray) => "tray",
        Some(StartupMode::Headless) => "headless",
        None => "unavailable",
    }
}

pub fn print_status(s: &Status, json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string(s)?);
        return Ok(());
    }
    let mode = if !s.running {
        "stopped"
    } else if s.headless {
        "headless"
    } else {
        "tray"
    };
    let paired = if s.paired { "paired" } else { "unpaired" };
    println!(
        "Sidekick {} on {} ({mode})",
        s.device.version,
        s.device.name.escape_debug()
    );
    println!(
        "Home Assistant   {paired}  {}",
        s.url.as_deref().unwrap_or_default()
    );
    if s.running {
        println!("Connection       {}", s.connection);
    }
    if let Some(store) = &s.credential_store {
        println!("Credential store {store}");
    }
    println!("Start at login   {}", login_mode(s.startup));
    println!("Sample interval  {} s", s.sample_interval_seconds);
    let e = s.exposure;
    let m = &s.metrics;
    for (label, enabled, reading, unit) in [
        ("CPU usage", e.cpu, m.cpu_percent, "%"),
        ("Memory usage", e.memory, m.memory_percent, "%"),
        (
            "CPU temperature",
            e.cpu_temperature,
            m.cpu_temperature_c,
            " °C",
        ),
        (
            "GPU temperature",
            e.gpu_temperature,
            m.gpu_temperature_c,
            " °C",
        ),
    ] {
        let value = reading
            .map(|n| format!("  {n:.1}{unit}"))
            .unwrap_or_default();
        println!("{label:<17}{}{value}", on_off(enabled));
    }
    let mute = match m.audio_muted {
        Some(true) => "  muted",
        Some(false) => "  unmuted",
        None => "",
    };
    println!("Speaker controls {}{mute}", on_off(e.audio));
    println!("Remote shutdown  {}", on_off(e.shutdown));
    Ok(())
}

fn on_off(enabled: bool) -> &'static str {
    if enabled { "on" } else { "off" }
}
