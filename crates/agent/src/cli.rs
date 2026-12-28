use crate::{
    control::{Request, Status},
    metrics::Reading,
    startup::StartupMode,
};
use anyhow::{Context, Result, ensure};
use clap::{Args, Parser, Subcommand, ValueEnum};
use host_agent_core::{
    config::{CredentialStorage, SettingsPatch},
    connection::{PairingEvent, endpoint, pairing_code},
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
    after_help = "Launching from a terminal starts the daemon. Opening the desktop app starts the tray."
)]
pub struct Cli {
    /// Start the background daemon (same as start)
    #[arg(long, conflicts_with_all = ["tray", "daemon_child"])]
    pub headless: bool,
    /// Register headless startup before login at the next boot (same as startup boot)
    #[arg(long)]
    pub start_on_boot: bool,
    /// Run without the tray and keep the process attached to this terminal
    #[arg(long, conflicts_with_all = ["tray", "autostart", "daemon_child"])]
    pub foreground: bool,
    /// Open the desktop app from a terminal
    #[arg(long, conflicts_with_all = ["autostart", "daemon_child"])]
    pub tray: bool,
    #[arg(long, hide = true, conflicts_with = "autostart")]
    pub daemon_child: bool,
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
    /// Start the background daemon, or show its status if already running
    Start,
    /// Shut down the headless agent for this profile
    Stop,
    /// Stop the headless agent and start a new daemon with this executable
    Restart,
    /// Show connection, permissions, readings and startup settings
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
    /// Show or change how Sidekick starts at boot or desktop login
    Startup {
        #[arg(value_enum, default_value = "status")]
        mode: Startup,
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
pub enum Startup {
    /// Show the current startup mode
    Status,
    /// Open the tray at desktop login
    #[value(alias = "on")]
    Tray,
    /// Start without a tray at desktop login
    Headless,
    /// Start without a tray at system boot, before login (requires administrator approval)
    Boot,
    /// Disable automatic startup for this profile without stopping the running agent
    Off,
}

#[derive(Args)]
#[group(required = true, multiple = true)]
pub struct Changes {
    /// Expose CPU usage
    #[arg(long, value_parser = toggle, value_name = "on|off")]
    cpu: Option<bool>,
    /// Expose used RAM in bytes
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Operation {
    Start,
    Stop,
    Restart,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunMode {
    Tray,
    Foreground,
    Daemon,
}

pub enum Action {
    Run(RunMode),
    Manage(Operation),
    Request(Request),
    Startup(Option<StartupMode>),
}

impl Cli {
    pub fn action(&mut self, terminal: bool) -> Result<Action> {
        if self.start_on_boot {
            ensure!(
                self.command.is_none(),
                "Use --start-on-boot without a command"
            );
            self.command = Some(Command::Startup {
                mode: Startup::Boot,
            });
        }
        let Some(command) = self.command.take() else {
            // The OS supervises its own process. Do not detach
            // from that manager or recursively spawn from a daemon child.
            let action = if self.daemon_child {
                Action::Run(RunMode::Daemon)
            } else if self.foreground || (self.autostart && self.headless) {
                Action::Run(RunMode::Foreground)
            } else if self.headless || (terminal && !self.autostart && !self.tray) {
                Action::Manage(Operation::Start)
            } else {
                Action::Run(RunMode::Tray)
            };
            ensure!(
                !self.json || self.headless && matches!(action, Action::Manage(_)),
                "Use sidekick status --json to print the current settings"
            );
            return Ok(action);
        };
        ensure!(
            !self.headless
                && !self.tray
                && !self.autostart
                && !self.foreground
                && !self.daemon_child,
            "Choose a launch mode or a command separately"
        );
        Ok(Action::Request(match command {
            Command::Start => return Ok(Action::Manage(Operation::Start)),
            Command::Stop => return Ok(Action::Manage(Operation::Stop)),
            Command::Restart => return Ok(Action::Manage(Operation::Restart)),
            Command::Config {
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
            Command::Config { .. } | Command::Status => Request::Status,
            Command::Pair {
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
            Command::Disconnect => Request::Disconnect,
            Command::Startup { mode } => {
                return Ok(Action::Startup(match mode {
                    Startup::Status => None,
                    Startup::Tray => Some(StartupMode::Tray),
                    Startup::Headless => Some(StartupMode::Headless),
                    Startup::Boot => Some(StartupMode::Boot),
                    Startup::Off => Some(StartupMode::Off),
                }));
            }
        }))
    }
}

fn affirmative(line: &str) -> bool {
    // EOF or a truncated response is never consent.
    line.ends_with('\n') && matches!(line.trim().to_ascii_lowercase().as_str(), "yes" | "y")
}

pub async fn pairing_event(event: PairingEvent) -> bool {
    match event {
        PairingEvent::Approval(number) => {
            eprintln!("Compare {number} with Home Assistant. Approve only if the numbers match.");
            let _ = tokio::signal::ctrl_c().await;
            false
        }
        PairingEvent::FileFallback {
            timeout_seconds, ..
        } => {
            if !io::stdin().is_terminal() || !io::stderr().is_terminal() {
                return false;
            }
            eprintln!("Sidekick couldn't use macOS Keychain.");
            eprint!(
                "Save the device token in a private, unencrypted file instead? ({timeout_seconds}s) [y/N] "
            );
            // A blocked terminal read must not hold up shutdown on timeout.
            let (tx, rx) = tokio::sync::oneshot::channel();
            std::thread::spawn(move || {
                let mut line = String::new();
                let yes =
                    io::stdin().lock().take(64).read_line(&mut line).is_ok() && affirmative(&line);
                let _ = tx.send(yes);
            });
            tokio::select! {
                choice = rx => choice.unwrap_or(false),
                _ = tokio::signal::ctrl_c() => false,
            }
        }
    }
}

fn startup_mode(mode: Option<StartupMode>) -> &'static str {
    match mode {
        Some(StartupMode::Off) => "off",
        Some(StartupMode::Tray) => "tray (at login)",
        Some(StartupMode::Headless) => "headless (at login)",
        Some(StartupMode::Boot) => "boot (headless, before login)",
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
    if let Some(pid) = s.pid {
        println!("Process ID       {pid}");
    }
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
    println!("Startup          {}", startup_mode(s.startup));
    println!("Sample interval  {} s", s.sample_interval_seconds);
    let e = s.exposure;
    let m = &s.metrics;
    for (label, enabled, reading) in [
        ("CPU usage", e.cpu, m.cpu_percent.map(Reading::Percent)),
        ("Memory usage", e.memory, m.memory_bytes.map(Reading::Bytes)),
        (
            "CPU temperature",
            e.cpu_temperature,
            m.cpu_temperature_c.map(Reading::Celsius),
        ),
        (
            "GPU temperature",
            e.gpu_temperature,
            m.gpu_temperature_c.map(Reading::Celsius),
        ),
    ] {
        let value = reading.map(|n| format!("  {n}")).unwrap_or_default();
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boot_registration_runs_in_the_invoking_cli() {
        for args in [vec!["--start-on-boot"], vec!["startup", "boot"]] {
            let mut cli = Cli::parse_from(
                ["sidekick", "--config-dir", "some profile", "--json"]
                    .into_iter()
                    .chain(args),
            );
            assert!(matches!(
                cli.action(true).unwrap(),
                Action::Startup(Some(StartupMode::Boot))
            ));
            assert_eq!(cli.config_dir, Some(PathBuf::from("some profile")));
            assert!(cli.json);
        }
        for flag in [
            "--daemon-child",
            "--autostart",
            "--headless",
            "--foreground",
            "--tray",
        ] {
            let mut cli = Cli::parse_from(["sidekick", "--start-on-boot", flag]);
            assert!(cli.action(false).is_err());
        }
        let mut cli = Cli::parse_from(["sidekick", "startup", "off"]);
        assert!(matches!(
            cli.action(false).unwrap(),
            Action::Startup(Some(StartupMode::Off))
        ));
    }

    #[test]
    fn launch_defaults_follow_the_invoking_interface() {
        let action = |args: &[&str], terminal| {
            Cli::parse_from(["sidekick"].into_iter().chain(args.iter().copied()))
                .action(terminal)
                .unwrap()
        };
        assert!(matches!(
            action(&[], true),
            Action::Manage(Operation::Start)
        ));
        assert!(matches!(action(&[], false), Action::Run(RunMode::Tray)));
        assert!(matches!(
            action(&["--tray"], true),
            Action::Run(RunMode::Tray)
        ));
        assert!(matches!(
            action(&["--autostart"], true),
            Action::Run(RunMode::Tray)
        ));
        assert!(matches!(
            action(&["--headless"], false),
            Action::Manage(Operation::Start)
        ));
        for flag in ["--foreground", "--autostart"] {
            assert!(matches!(
                action(&["--headless", flag], true),
                Action::Run(RunMode::Foreground)
            ));
        }
    }

    #[test]
    fn only_explicit_terminal_confirmation_allows_file_storage() {
        for text in ["y\n", "Yes\n", " YES \r\n"] {
            assert!(affirmative(text));
        }
        for text in [
            "",
            "\n",
            "N\n",
            "yes",
            "ok\n",
            "yes please\n",
            "yesterday\n",
        ] {
            assert!(!affirmative(text));
        }
    }
}
