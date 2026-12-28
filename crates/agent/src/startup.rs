//! Per-user desktop login registration. Boot registration is CLI-only.
pub mod boot;

use anyhow::{Context, Result, ensure};
#[cfg(not(target_os = "windows"))]
use std::path::PathBuf;
use std::{io, path::Path};

const ID: &str = "dev.HostAgent.HostAgent";
#[cfg(target_os = "windows")]
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StartupMode {
    Off,
    Tray,
    Headless,
    Boot,
}

pub trait StartupControl {
    fn mode(&self) -> Result<StartupMode>;
    fn set_mode(&self, mode: StartupMode) -> Result<()>;

    fn is_enabled(&self) -> Result<bool> {
        Ok(self.mode()? != StartupMode::Off)
    }

    fn set_enabled(&self, enabled: bool) -> Result<()> {
        self.set_mode(if enabled {
            StartupMode::Tray
        } else {
            StartupMode::Off
        })
    }
}

pub struct NativeStartup {
    #[cfg(not(target_os = "windows"))]
    path: PathBuf,
    tray: String,
    headless: String,
}

fn startup_path(path: &Path) -> Result<&str> {
    ensure!(path.is_absolute(), "Startup requires an absolute path");
    let value = path.to_str().context("Startup requires a UTF-8 path")?;
    ensure!(
        !value.chars().any(char::is_control),
        "Startup path contains control characters"
    );
    #[cfg(target_os = "windows")]
    ensure!(
        !value.contains('"'),
        "Invalid quote in Windows startup path"
    );
    Ok(value)
}

fn executable() -> Result<String> {
    let path = std::env::current_exe()?.canonicalize()?;
    let executable = startup_path(&path)?;
    #[cfg(target_os = "macos")]
    ensure!(
        !executable.contains("/AppTranslocation/") && !executable.starts_with("/Volumes/"),
        "Move Sidekick to Applications before enabling automatic startup"
    );
    Ok(executable.to_owned())
}

impl NativeStartup {
    pub fn new(config_dir: Option<&Path>) -> Result<Self> {
        let executable = executable()?;
        let config_dir = config_dir.map(startup_path).transpose()?;
        #[cfg(not(target_os = "windows"))]
        let dirs = directories::BaseDirs::new().context("No user directory")?;
        #[cfg(target_os = "macos")]
        let registration = launch_agent;
        #[cfg(target_os = "linux")]
        let registration = desktop_entry;
        #[cfg(target_os = "windows")]
        let registration = windows_command;
        Ok(Self {
            #[cfg(target_os = "macos")]
            path: dirs
                .home_dir()
                .join("Library/LaunchAgents")
                .join(format!("{ID}.plist")),
            #[cfg(target_os = "linux")]
            path: dirs
                .config_dir()
                .join("autostart")
                .join(format!("{ID}.desktop")),
            tray: registration(&executable, config_dir, false),
            headless: registration(&executable, config_dir, true),
        })
    }
}

impl StartupControl for NativeStartup {
    fn mode(&self) -> Result<StartupMode> {
        match self.read() {
            Ok(content) if content == self.tray => Ok(StartupMode::Tray),
            Ok(content) if content == self.headless => Ok(StartupMode::Headless),
            Ok(_) => Ok(StartupMode::Off),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(StartupMode::Off),
            Err(error) => Err(error.into()),
        }
    }

    fn set_mode(&self, mode: StartupMode) -> Result<()> {
        match mode {
            StartupMode::Boot => anyhow::bail!("Use sidekick startup boot from the command line"),
            StartupMode::Tray => self.write(&self.tray),
            StartupMode::Headless => self.write(&self.headless),
            // One registration per user. Leave another profile's entry alone.
            StartupMode::Off if self.mode()? == StartupMode::Off => Ok(()),
            StartupMode::Off => match self.remove() {
                Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error.into()),
                _ => Ok(()),
            },
        }
    }
}

#[cfg(not(target_os = "windows"))]
impl NativeStartup {
    fn read(&self) -> io::Result<String> {
        std::fs::read_to_string(&self.path)
    }

    fn write(&self, content: &str) -> Result<()> {
        atomic_write(&self.path, content.as_bytes())
    }

    fn remove(&self) -> io::Result<()> {
        std::fs::remove_file(&self.path)
    }
}

#[cfg(target_os = "windows")]
impl NativeStartup {
    fn read(&self) -> io::Result<String> {
        use winreg::{RegKey, enums::HKEY_CURRENT_USER};
        RegKey::predef(HKEY_CURRENT_USER)
            .open_subkey(RUN_KEY)?
            .get_value(ID)
    }

    fn write(&self, content: &str) -> Result<()> {
        use winreg::{RegKey, enums::HKEY_CURRENT_USER};
        validate_windows_command(content)?;
        let (key, _) = RegKey::predef(HKEY_CURRENT_USER).create_subkey(RUN_KEY)?;
        key.set_value(ID, &content)?;
        Ok(())
    }

    fn remove(&self) -> io::Result<()> {
        use winreg::{
            RegKey,
            enums::{HKEY_CURRENT_USER, KEY_SET_VALUE},
        };
        RegKey::predef(HKEY_CURRENT_USER)
            .open_subkey_with_flags(RUN_KEY, KEY_SET_VALUE)?
            .delete_value(ID)
    }
}

#[cfg(any(test, not(target_os = "windows")))]
fn atomic_write(path: &Path, data: &[u8]) -> Result<()> {
    use std::io::Write;
    let parent = path.parent().context("Startup path needs a parent")?;
    std::fs::create_dir_all(parent)?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    file.write_all(data)?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(())
}

fn startup_arguments(
    path: &str,
    config_dir: Option<&str>,
    headless: bool,
    encode: impl Fn(&str) -> String,
) -> Vec<String> {
    let mut args = vec![encode(path), "--autostart".into()];
    if headless {
        args.push("--headless".into());
    }
    if let Some(dir) = config_dir {
        args.push("--config-dir".into());
        args.push(encode(dir));
    }
    args
}

#[cfg(any(test, target_os = "windows"))]
fn windows_command(path: &str, config_dir: Option<&str>, headless: bool) -> String {
    windows_arguments(path, config_dir, headless).join(" ")
}

#[cfg(any(test, target_os = "windows"))]
fn windows_arguments(path: &str, config_dir: Option<&str>, headless: bool) -> Vec<String> {
    startup_arguments(path, config_dir, headless, |path| {
        // Double trailing backslashes before the closing quote (e.g. a drive root).
        let trailing = &path[path.trim_end_matches('\\').len()..];
        format!("\"{path}{trailing}\"")
    })
}

#[cfg(any(test, target_os = "windows"))]
fn validate_windows_command(command: &str) -> Result<()> {
    ensure!(
        command.encode_utf16().count() <= 260,
        "Windows limits login commands to 260 characters. Use a shorter executable or config path."
    );
    Ok(())
}

#[cfg(any(test, target_os = "macos", windows))]
fn xml_text(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

#[cfg(any(test, target_os = "macos"))]
fn launch_agent(path: &str, config_dir: Option<&str>, headless: bool) -> String {
    launch_plist(
        ID,
        path,
        config_dir,
        headless,
        "<key>LimitLoadToSessionType</key><string>Aqua</string>",
    )
}

#[cfg(any(test, target_os = "macos"))]
fn launch_plist(
    label: &str,
    path: &str,
    config_dir: Option<&str>,
    headless: bool,
    settings: &str,
) -> String {
    let arguments =
        startup_arguments(path, config_dir, headless, xml_text).join("</string><string>");
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>Label</key><string>{label}</string>
<key>ProgramArguments</key><array><string>{arguments}</string></array>
<key>RunAtLoad</key><true/>
{settings}
</dict></plist>
"#
    )
}

#[cfg(any(test, target_os = "linux"))]
fn desktop_entry(path: &str, config_dir: Option<&str>, headless: bool) -> String {
    // Exec quoting is parsed after .desktop string unescaping (two escaping levels).
    let command = startup_arguments(path, config_dir, headless, |path| {
        let quoted = path
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('`', "\\`")
            .replace('$', "\\$")
            .replace('%', "%%")
            .replace('\\', "\\\\");
        format!("\"{quoted}\"")
    })
    .join(" ");
    format!(
        "[Desktop Entry]\nType=Application\nName=Sidekick\nExec={command}\nTerminal=false\nX-GNOME-Autostart-enabled=true\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registration_rejects_ambiguous_or_multiline_paths() {
        assert!(startup_path(Path::new("relative")).is_err());
        let absolute = std::env::temp_dir().join("config\nmore");
        assert!(startup_path(&absolute).is_err());
    }

    #[test]
    fn mac_registration_is_valid_xml_and_preserves_special_paths() {
        let path = "/Applications/A & B <test>/Sidekick.app/Contents/MacOS/sidekick";
        let value =
            plist::Value::from_reader(std::io::Cursor::new(launch_agent(path, None, false)))
                .unwrap();
        let dictionary = value.as_dictionary().unwrap();
        let arguments = dictionary["ProgramArguments"].as_array().unwrap();
        assert_eq!(arguments.len(), 2);
        assert_eq!(arguments[0].as_string(), Some(path));
        assert_eq!(arguments[1].as_string(), Some("--autostart"));
        assert_eq!(dictionary["RunAtLoad"].as_boolean(), Some(true));
        assert!(!dictionary.contains_key("KeepAlive")); // Quit must stay quit for this login session.
    }

    #[test]
    fn mac_headless_arguments_keep_the_config_directory_intact() {
        let path = "/Applications/Sidekick.app/Contents/MacOS/sidekick";
        let config = "/Users/李/Sidekick's \"A & B\" <dir>";
        let xml = launch_agent(path, Some(config), true);
        let value = plist::Value::from_reader(std::io::Cursor::new(xml)).unwrap();
        let arguments = value.as_dictionary().unwrap()["ProgramArguments"]
            .as_array()
            .unwrap()
            .iter()
            .map(|arg| arg.as_string().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            arguments,
            [path, "--autostart", "--headless", "--config-dir", config]
        );
    }

    #[test]
    fn windows_paths_are_quoted_and_have_only_the_startup_flag() {
        assert_eq!(
            windows_command(r"C:\Users\A B\Sidekick\sidekick.exe", None, false),
            r#""C:\Users\A B\Sidekick\sidekick.exe" --autostart"#
        );
    }

    #[test]
    fn windows_handles_extended_paths_and_a_trailing_backslash() {
        assert_eq!(
            windows_command(r"\\?\C:\A B\sidekick.exe", Some(r"\\?\C:\李 家\"), true),
            r#""\\?\C:\A B\sidekick.exe" --autostart --headless --config-dir "\\?\C:\李 家\\""#
        );
    }

    #[test]
    fn windows_checks_the_entire_command_in_utf16_units() {
        assert!(validate_windows_command(&"🦀".repeat(130)).is_ok());
        assert!(validate_windows_command(&format!("{}a", "🦀".repeat(130))).is_err());
    }

    #[test]
    fn linux_exec_uses_both_desktop_escaping_levels() {
        let entry = desktop_entry("/home/a b/$cash%/back`tick/sidekick", None, false);
        let exec = entry
            .lines()
            .find_map(|line| line.strip_prefix("Exec="))
            .unwrap();
        // First pass: .desktop string escaping. Second pass: quoted argument escaping.
        let desktop_unescaped = exec.replace("\\\\", "\\");
        let argument = desktop_unescaped
            .strip_prefix('"')
            .unwrap()
            .strip_suffix("\" --autostart")
            .unwrap();
        let decoded = argument
            .replace("\\$", "$")
            .replace("\\`", "`")
            .replace("%%", "%");
        assert_eq!(decoded, "/home/a b/$cash%/back`tick/sidekick");
    }

    #[test]
    fn linux_headless_escapes_the_config_directory_too() {
        let entry = desktop_entry("/opt/sidekick", Some(r#"/home/李 "quoted" $name%\"#), true);
        let expected = concat!(
            r#"Exec="/opt/sidekick" --autostart --headless --config-dir "#,
            r#""/home/李 \\"quoted\\" \\$name%%\\\\""#
        );
        assert!(entry.lines().any(|line| line == expected));
    }

    #[test]
    fn atomic_registration_replaces_old_content() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("autostart/agent.desktop");
        atomic_write(&file, b"old path").unwrap();
        atomic_write(&file, b"new path").unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"new path");
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn enabling_and_disabling_use_only_a_temporary_registration() {
        let dir = tempfile::tempdir().unwrap();
        let registration = NativeStartup {
            path: dir.path().join("login/agent"),
            tray: "test".into(),
            headless: "test --headless".into(),
        };
        assert!(!registration.is_enabled().unwrap());
        registration.set_enabled(true).unwrap();
        assert_eq!(registration.mode().unwrap(), StartupMode::Tray);
        registration.set_mode(StartupMode::Headless).unwrap();
        assert_eq!(registration.mode().unwrap(), StartupMode::Headless);
        assert!(registration.is_enabled().unwrap());
        registration.set_enabled(false).unwrap();
        registration.set_enabled(false).unwrap();
        assert!(!registration.is_enabled().unwrap());
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn disabling_keeps_another_profiles_login_item() {
        let dir = tempfile::tempdir().unwrap();
        let profile = |config| NativeStartup {
            path: dir.path().join("login/agent"),
            tray: desktop_entry("/opt/sidekick", config, false),
            headless: desktop_entry("/opt/sidekick", config, true),
        };
        let first = profile(Some("/home/李/config"));
        let other = profile(None);
        first.set_mode(StartupMode::Headless).unwrap();
        assert_eq!(other.mode().unwrap(), StartupMode::Off);
        other.set_mode(StartupMode::Off).unwrap();
        assert_eq!(first.mode().unwrap(), StartupMode::Headless);
    }
}
