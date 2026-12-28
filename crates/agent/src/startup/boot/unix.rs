//! Install a system job for the calling account. Only the OS file and service
//! management tools run with sudo. Never run the agent or open a profile as root.
use super::{BootControl, Registration, check_account};
use anyhow::{Context, Result, ensure};
use std::{
    fs,
    io::{self, Seek, Write},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

pub(super) struct NativeBoot {
    path: PathBuf,
    executable: String,
    profile: String,
    uid: u32,
}

impl NativeBoot {
    pub(super) fn new(executable: &str, profile: &str) -> Result<Self> {
        let uid = rustix::process::getuid().as_raw();
        #[cfg(target_os = "macos")]
        let path = Path::new("/Library/LaunchDaemons").join(format!("{}.plist", label(uid)));
        #[cfg(target_os = "linux")]
        let path = Path::new("/etc/systemd/system").join(format!("sidekick-{uid}.service"));
        Ok(Self {
            path,
            executable: executable.into(),
            profile: profile.into(),
            uid,
        })
    }

    #[cfg(target_os = "macos")]
    fn definition(&self) -> Result<String> {
        // Do not use $USER or $LOGNAME to select a system job's identity.
        let output = Command::new("/usr/bin/id").arg("-un").output()?;
        ensure!(
            output.status.success(),
            "Cannot determine the Sidekick account"
        );
        let user = std::str::from_utf8(&output.stdout)?.trim_end_matches('\n');
        ensure!(
            !user.is_empty() && user != "root" && !user.chars().any(char::is_control),
            "Invalid account for boot startup"
        );
        let dirs = directories::BaseDirs::new().context("No home directory")?;
        let home = super::super::startup_path(dirs.home_dir())?;
        Ok(launch_daemon(
            self.uid,
            user,
            home,
            &self.executable,
            &self.profile,
        ))
    }

    #[cfg(target_os = "linux")]
    fn definition(&self) -> Result<String> {
        Ok(systemd_unit(self.uid, &self.executable, &self.profile))
    }

    fn installed(&self) -> Result<bool> {
        let meta = match self.path.symlink_metadata() {
            Ok(meta) => meta,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e.into()),
        };
        Ok(meta.is_file()
            && meta.uid() == 0
            && meta.mode() & 0o022 == 0
            && fs::read(&self.path)? == self.definition()?.as_bytes())
    }

    #[cfg(target_os = "linux")]
    fn systemctl(&self, action: &str) -> Result<()> {
        let name = self.path.file_name().context("Invalid unit name")?;
        let mut cmd = sudo("/usr/bin/systemctl");
        cmd.arg(action).arg(name);
        run(cmd)
    }

    fn install(&self) -> Result<()> {
        // Use an unlinked, regular file as stdin so there is no user-writable
        // source path for a privileged process to follow after approval.
        let mut input = tempfile::tempfile()?;
        input.write_all(self.definition()?.as_bytes())?;
        input.rewind()?;
        let mut cmd = sudo("/usr/bin/install");
        #[cfg(target_os = "macos")]
        cmd.arg("-S"); // Write the complete plist before renaming it into place.
        cmd.args(["-o", "0", "-g", "0", "-m", "0644", "/dev/stdin"])
            .arg(&self.path)
            .stdin(input);
        run(cmd)?;
        ensure!(
            self.installed()?,
            "Could not verify the installed Sidekick service"
        );
        Ok(())
    }

    fn remove(&self) -> Result<()> {
        ensure!(
            self.installed()?,
            "The Sidekick service changed before removal"
        );
        let mut cmd = sudo("/bin/rm");
        cmd.arg(&self.path);
        run(cmd)
    }
}

fn sudo(program: &str) -> Command {
    let mut cmd = Command::new("/usr/bin/sudo");
    cmd.args(["--", program])
        .stdin(Stdio::null())
        .stdout(Stdio::null());
    cmd
}

fn run(mut cmd: Command) -> Result<()> {
    let result = cmd
        .status()
        .context("Boot registration requires sudo and the native service manager")?;
    ensure!(
        result.success(),
        "Could not update Sidekick boot registration ({result}). Administrator approval is required."
    );
    Ok(())
}

impl BootControl for NativeBoot {
    #[cfg(target_os = "macos")]
    fn state(&self) -> Result<Registration> {
        Ok(if self.installed()? {
            Registration::Installed { enabled: true }
        } else {
            Registration::Absent
        })
    }

    #[cfg(target_os = "linux")]
    fn state(&self) -> Result<Registration> {
        if !self.installed()? {
            return Ok(Registration::Absent);
        }
        let name = self.path.file_name().context("Invalid unit name")?;
        let link = self
            .path
            .with_file_name("multi-user.target.wants")
            .join(name);
        let enabled = match link.canonicalize() {
            Ok(target) => target == self.path.canonicalize()?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => false,
            Err(e) => return Err(e.into()),
        };
        Ok(Registration::Installed { enabled })
    }

    fn set_enabled(&self, enabled: bool) -> Result<()> {
        check_account()?;
        let installed = self.installed()?;
        if !enabled {
            if installed {
                #[cfg(target_os = "linux")]
                self.systemctl("disable")?;
                self.remove()?;
            }
            return Ok(());
        }
        #[cfg(target_os = "linux")]
        ensure!(
            Path::new("/run/systemd/system").is_dir() && Path::new("/usr/bin/systemctl").is_file(),
            "Start at boot requires systemd. Other service managers can run sidekick --foreground."
        );
        if !installed {
            ensure!(
                self.path
                    .symlink_metadata()
                    .is_err_and(|e| e.kind() == io::ErrorKind::NotFound),
                "Another profile or program owns {}. Disable its startup first.",
                self.path.display()
            );
            self.install()?;
        }
        #[cfg(target_os = "linux")]
        if let Err(e) = self.systemctl("enable") {
            if !installed {
                self.remove()
                    .context("Could not remove the unregistered systemd unit")?;
            }
            return Err(e);
        }
        Ok(())
    }
}

#[cfg(any(test, target_os = "macos"))]
fn label(uid: u32) -> String {
    format!("{}.boot.{uid}", super::super::ID)
}

#[cfg(any(test, target_os = "macos"))]
fn launch_daemon(uid: u32, user: &str, home: &str, executable: &str, profile: &str) -> String {
    use super::super::{launch_plist, xml_text};
    let settings = format!(
        "<key>UserName</key><string>{}</string>\n<key>EnvironmentVariables</key><dict><key>HOME</key><string>{}</string></dict>",
        xml_text(user),
        xml_text(home)
    );
    launch_plist(&label(uid), executable, Some(profile), true, &settings)
}

#[cfg(any(test, target_os = "linux"))]
fn systemd_unit(uid: u32, executable: &str, profile: &str) -> String {
    // The ':' prefix suppresses environment expansion. Specifiers and
    // systemd.syntax string escapes still apply even inside quoted paths.
    let program = format!(":{executable}");
    let command = super::super::startup_arguments(&program, Some(profile), true, |path| {
        let quoted = path
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('%', "%%");
        format!("\"{quoted}\"")
    })
    .join(" ");
    format!(
        "[Unit]\nDescription=Sidekick\nAfter=network.target\n\n[Service]\nType=exec\nUser={uid}\nExecStart={command}\n\n[Install]\nWantedBy=multi-user.target\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_daemon_belongs_to_the_user_without_a_desktop_session() {
        let exe = "/Applications/Sidekick & Tools.app/Contents/MacOS/sidekick";
        let dir = "/Users/李/A <profile> 'test'";
        let xml = launch_daemon(501, "user", "/Users/李 & Co", exe, dir);
        let plist = plist::Value::from_reader(io::Cursor::new(xml)).unwrap();
        let job = plist.as_dictionary().unwrap();
        assert_eq!(job["UserName"].as_string(), Some("user"));
        assert_eq!(job["Label"].as_string(), Some(label(501).as_str()));
        assert_eq!(
            job["EnvironmentVariables"].as_dictionary().unwrap()["HOME"].as_string(),
            Some("/Users/李 & Co")
        );
        assert_eq!(job["RunAtLoad"].as_boolean(), Some(true));
        assert!(!job.contains_key("LimitLoadToSessionType"));
        assert!(!job.contains_key("KeepAlive"));
        let args: Vec<_> = job["ProgramArguments"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s.as_string().unwrap())
            .collect();
        assert_eq!(
            args,
            [exe, "--autostart", "--headless", "--config-dir", dir]
        );
    }

    #[test]
    fn systemd_runs_as_the_account_and_treats_arguments_as_literals() {
        let unit = systemd_unit(1001, "/opt/shared apps/sidekick", r#"/home/a/$x "%n" \dir"#);
        assert!(unit.contains("\nUser=1001\n"));
        assert!(unit.contains(r#"ExecStart=":/opt/shared apps/sidekick" --autostart --headless --config-dir "/home/a/$x \"%%n\" \\dir""#));
        assert!(unit.contains("WantedBy=multi-user.target"));
        assert!(!unit.contains("Restart="));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn systemd_accepts_the_generated_unit_without_installing_it() {
        let analyzer = Path::new("/usr/bin/systemd-analyze");
        if !analyzer.is_file() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let executable = dir.path().join("Sidekick test");
        std::os::unix::fs::symlink("/bin/true", &executable).unwrap();
        let unit = dir.path().join("sidekick-test.service");
        fs::write(
            &unit,
            systemd_unit(
                rustix::process::getuid().as_raw(),
                executable.to_str().unwrap(),
                "/home/李/$profile %n",
            ),
        )
        .unwrap();
        let output = Command::new(analyzer)
            .args(["verify", "--man=no"])
            .arg(&unit)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }
}
